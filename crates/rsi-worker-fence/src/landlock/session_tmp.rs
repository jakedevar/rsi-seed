// The daemon keeps the identity outside the writable checkout. A fresh launch
// must create the child itself. Jobs and later turns must find that same child.
use super::{FenceError, FsAccess, SessionFsPolicy};
use nix::fcntl::{OFlag, open, openat};
use nix::sys::stat::{Mode, mkdirat};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use uuid::Uuid;

// Keep the actual source open while a turn or any of its queued jobs
// can still launch. In particular, unlink cannot recycle the pinned inode.
#[derive(Default)]
pub struct SessionTmpPin(OnceLock<Arc<File>>);

pub fn hold_session_tmp(id: Uuid) -> Arc<SessionTmpPin> {
    static LIVE: OnceLock<Mutex<HashMap<Uuid, Weak<SessionTmpPin>>>> = OnceLock::new();
    let mut live = LIVE
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(pin) = live.get(&id).and_then(Weak::upgrade) {
        return pin;
    }
    live.retain(|_, pin| pin.strong_count() > 0);
    let pin = Arc::<SessionTmpPin>::default();
    live.insert(id, Arc::downgrade(&pin));
    pin
}

static BINDINGS: OnceLock<(PathBuf, PathBuf)> = OnceLock::new();

/// Register the daemon's canonical sandbox base and private records directory.
///
/// # Errors
/// The daemon has already registered a base.
pub fn install_session_tmp(base: &Path, home: &Path) -> io::Result<()> {
    BINDINGS
        .set((base.to_owned(), home.join("daemon.session-tmp")))
        .map_err(|_| io::Error::other("session /tmp already configured"))
}

fn binding(root: &Path) -> Option<(Uuid, PathBuf)> {
    let (base, records) = BINDINGS.get()?;
    let id = root.file_name()?.to_str()?.parse::<uuid::Uuid>().ok()?;
    (root.parent()? == base).then(|| (id, records.join(id.to_string())))
}

pub fn skipped_tmp(root: &Path) -> Option<String> {
    let record = fs::read_to_string(binding(root)?.1).ok()?;
    record.strip_prefix("skip ").map(str::to_owned)
}

const FLAGS: OFlag = OFlag::O_DIRECTORY
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_CLOEXEC);

fn checked_child(parent: &File, name: &str) -> io::Result<File> {
    let file = File::from(openat(parent, name, FLAGS, Mode::empty())?);
    let meta = file.metadata()?;
    if meta.uid() != nix::unistd::geteuid().as_raw()
        || meta.mode() & 0o7777 != 0o700
        || meta.dev() != parent.metadata()?.dev()
    {
        return Err(io::Error::other(format!(
            "expected a private daemon-owned {name} directory on the sandbox disk"
        )));
    }
    Ok(file)
}

fn identity(dir: &File) -> io::Result<String> {
    let meta = dir.metadata()?;
    let created = meta
        .created()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |time| time.as_nanos());
    Ok(format!("{} {} {created}", meta.dev(), meta.ino()))
}

fn conflict(policy: &SessionFsPolicy) -> Option<String> {
    policy
        .grants
        .iter()
        .map(|g| (&g.path, &g.source))
        .chain(policy.unix_sockets.iter().map(|s| (&s.path, &s.source)))
        .find(|(path, _)| path.starts_with("/tmp"))
        .map(|(path, source)| format!("{source} needs {}", path.display()))
}

pub(super) fn prepare(
    policy: &SessionFsPolicy,
    process: super::SessionProcess,
) -> Result<Option<Arc<File>>, FenceError> {
    let Some(root) = policy
        .grants
        .iter()
        .find(|g| g.source == "sandbox" && g.access == FsAccess::Rw)
    else {
        return Ok(None);
    };
    let Some((id, record)) = binding(&root.path) else {
        return Ok(None);
    };
    let pin = hold_session_tmp(id);
    let dir = prepare_at(
        &root.path,
        &record,
        policy,
        process == super::SessionProcess::Job,
        |dir| Arc::new(super::mounts::PrivateMounts::new(None, Some(dir))).probe(),
    )
    .map_err(|error| {
        FenceError::Construction(format!(
            "cannot authenticate private /tmp for {}: {error}",
            root.path.display()
        ))
    })?;
    Ok(dir.map(|dir| pin.0.get_or_init(|| dir).clone()))
}

fn prepare_at(
    root: &Path,
    record: &Path,
    policy: &SessionFsPolicy,
    job: bool,
    probe: impl FnOnce(Arc<File>) -> io::Result<()>,
) -> io::Result<Option<Arc<File>>> {
    let saved = match fs::read_to_string(record) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    if saved
        .as_deref()
        .is_some_and(|text| text.starts_with("skip "))
    {
        return Ok(None);
    }
    if job && saved.is_none() {
        return Err(io::Error::other("missing session /tmp binding"));
    }
    let save = |text: &str| -> io::Result<()> {
        use std::io::Write;
        let parent = record
            .parent()
            .ok_or_else(|| io::Error::other("missing session record directory"))?;
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(parent)?;
        fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(record)?
            .write_all(text.as_bytes())
    };
    if let Some(reason) = conflict(policy) {
        if saved.is_some() {
            return Err(io::Error::other(reason));
        }
        save(&format!("skip {reason}"))?;
        return Ok(None);
    }
    let sandbox = File::from(open(root, FLAGS, Mode::empty())?);
    let scratch = checked_child(&sandbox, rsi_common::identity::SESSION_TEMP_DIR_NAME)?;
    if saved.is_none() {
        mkdirat(&scratch, "tmp", Mode::S_IRWXU)?;
    }
    let dir = Arc::new(checked_child(&scratch, "tmp")?);
    let key = format!("{} {}", identity(&scratch)?, identity(&dir)?);
    if let Some(saved) = saved {
        if saved != key {
            return Err(io::Error::other("session /tmp directory changed"));
        }
    } else {
        if let Err(error) = probe(dir.clone()) {
            save(&format!(
                "skip user and mount namespace probe failed ({error})"
            ))?;
            return Ok(None);
        }
        save(&key)?;
    }
    Ok(Some(dir))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn a_job_refuses_even_a_private_replacement_and_the_pin_survives_the_swap() {
        let root = tempfile::tempdir().unwrap();
        let record = root.path().join("record");
        let scratch = root.path().join(".rsi-tmp");
        let make = |path: &Path| fs::DirBuilder::new().mode(0o700).create(path).unwrap();
        make(&scratch);
        let policy = SessionFsPolicy::default();
        let start = |job| prepare_at(root.path(), &record, &policy, job, |_| Ok(()));
        let pinned = start(false).unwrap().unwrap();
        let id = identity(&pinned).unwrap();
        assert_eq!(identity(&start(true).unwrap().unwrap()).unwrap(), id);
        let child = scratch.join("tmp");
        fs::rename(&child, scratch.join("old")).unwrap();
        make(&child);
        assert!(start(true).is_err());
        assert!(start(false).is_err());
        assert_eq!(identity(&pinned).unwrap(), id);
        fs::rename(&scratch, root.path().join("old")).unwrap();
        symlink(root.path().join("old"), &scratch).unwrap();
        assert!(start(false).is_err());
    }

    #[test]
    fn a_failed_namespace_probe_is_recorded_once_and_a_peer_path_is_no_conflict() {
        let root = tempfile::tempdir().unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(root.path().join(".rsi-tmp"))
            .unwrap();
        let record = root.path().join("record");
        let mut policy = SessionFsPolicy::default();
        policy.grants.push(super::super::grant_tests::grant(
            Path::new("/tmp-other"),
            FsAccess::Ro,
        ));
        let stopped = |_: Arc<File>| Err(io::Error::from_raw_os_error(nix::libc::EPERM));
        assert!(
            prepare_at(root.path(), &record, &policy, false, stopped)
                .unwrap()
                .is_none()
        );
        assert!(
            fs::read_to_string(&record)
                .unwrap()
                .contains("namespace probe failed")
        );
        assert!(
            prepare_at(root.path(), &record, &policy, true, |_| panic!(
                "job reprobed"
            ))
            .unwrap()
            .is_none()
        );
        policy.grants[0].path = "/tmp/tools".into();
        assert!(conflict(&policy).unwrap().contains("/tmp/tools"));
    }

    #[test]
    fn a_required_socket_under_tmp_keeps_the_same_view_for_jobs() {
        let root = tempfile::tempdir().unwrap();
        let record = root.path().join("record");
        let mut policy = SessionFsPolicy::default();
        policy
            .unix_sockets
            .push(rsi_common::worker_fs_isolation::SocketGrant {
                path: "/tmp/daemon.sock".into(),
                source: "daemon_socket".into(),
            });
        assert!(
            prepare_at(root.path(), &record, &policy, false, |_| Ok(()))
                .unwrap()
                .is_none()
        );
        assert!(
            fs::read_to_string(&record)
                .unwrap()
                .contains("daemon_socket needs /tmp/daemon.sock")
        );
        policy.unix_sockets.clear();
        assert!(
            prepare_at(root.path(), &record, &policy, true, |_| Ok(()))
                .unwrap()
                .is_none()
        );
    }
}

#[cfg(test)]
#[test]
fn the_mount_is_fixed_and_nested_user_namespaces_still_obey_landlock() {
    use super::grant_tests::{grant, system};
    use super::{LandlockFence, mounts::PrivateMounts};
    use nix::libc;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let root = tempfile::tempdir().unwrap();
    let tmp = root.path().join("tmp");
    fs::create_dir(&tmp).unwrap();
    let denied = root.path().join("denied");
    fs::write(&denied, "outside").unwrap();
    let denied = CString::new(denied.as_os_str().as_bytes()).unwrap();
    let dir = Arc::new(File::open(&tmp).unwrap());
    let mut grants = system();
    grants.push(grant(&tmp, FsAccess::Rw));
    let policy = SessionFsPolicy {
        grants,
        ..Default::default()
    };
    if !super::available() {
        return;
    }
    let mut fence = LandlockFence::from_policy(&policy).unwrap();
    let probe = Arc::new(PrivateMounts::new(None, Some(dir.clone()))).probe();
    let mounted = probe.is_ok();
    // A broken bind must not decide whether its own assertions run.
    if std::process::Command::new("unshare")
        .args(["--user", "--map-current-user", "--mount", "true"])
        .status()
        .unwrap()
        .success()
    {
        probe.expect("namespaces work but the session /tmp bind failed");
    }
    if mounted {
        fence = fence.with_tmp(Some(dir)).unwrap();
    }
    let mut cmd = std::process::Command::new("/bin/true");
    fence.confine_std_then(&mut cmd, move || {
        // SAFETY: only raw syscalls on prebuilt C strings after fork.
        unsafe {
            if mounted
                && (libc::umount2(c"/tmp".as_ptr(), libc::MNT_DETACH) == 0
                    || libc::mount(
                        c"/".as_ptr(),
                        c"/tmp".as_ptr(),
                        std::ptr::null(),
                        libc::MS_BIND,
                        std::ptr::null(),
                    ) == 0)
            {
                return Err(io::Error::from_raw_os_error(libc::EINVAL));
            }
            if libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::open(denied.as_ptr(), libc::O_RDONLY) >= 0
                || io::Error::last_os_error().raw_os_error() != Some(libc::EACCES)
            {
                return Err(io::Error::from_raw_os_error(libc::EINVAL));
            }
        }
        Ok(())
    });
    match cmd.status() {
        Err(error)
            if !mounted && matches!(error.raw_os_error(), Some(libc::EPERM | libc::ENOSYS)) =>
        {
            eprintln!("nested namespaces unavailable: {error}")
        }
        result => assert!(result.unwrap().success()),
    }
    if !mounted {
        eprintln!("private mount unavailable on this host");
        return;
    }
    assert!(super::grant_tests::sh(&fence, "echo own > /tmp/x", &[]).success());
    assert_eq!(fs::read_to_string(tmp.join("x")).unwrap(), "own\n");
}
