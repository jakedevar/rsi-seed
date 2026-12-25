//! Hub #7263: the private-sandbox ingest reads the worker-writable object
//! store only through a git child confined to what the worker could already
//! read.
//!
//! The hub ingest used to run `git fetch <sandbox>/.git` in the hub (and until
//! hub #7467 the merge queue's `ingest_source_locked` still did). The
//! local fetch's `upload-pack` then read the sandbox's object store with the
//! daemon's full read access, so whatever that store pointed at (a symlinked
//! pack or loose object, an alternates line written after the daemon checked
//! the file) reached the hub, and from there origin. File checks cannot close
//! that: git follows the store at use time.
//!
//! The ingest is now these steps:
//!
//! 1. **Count and pack, fenced.** The ingest (hub #7404, every caller since
//!    #7439) first counts
//!    what the hub lacks (`git rev-list --objects --count`/`--disk-usage`) and
//!    refuses it over its bound before anything is written. Then `git
//!    pack-objects --revs` packs it. Both run with a daemon-made scratch
//!    repository as `GIT_DIR` and object directory and the sandbox's store
//!    (then the hub's) as alternates, under a Landlock ruleset that grants read
//!    on the system trees, the git binary, the sandbox's `.git/objects` and the
//!    hub's `.git/objects` (the worker's own read set for these stores), and
//!    write on the scratch directory alone. Whatever git follows (an
//!    alternates file, a symlink, a racing rewrite), it can open only files
//!    the worker could already read; any other object is unreadable and the
//!    pack fails. The sandbox's config, refs and `commondir` are never read.
//! 2. **Fetch from the scratch, unfenced.** The daemon checks the scratch store
//!    holds only plain files and no alternates (nothing but the daemon and the
//!    fenced child, which has exited, can write it), names the hub store as
//!    its one alternate (for the objects the pack left out), and the hub
//!    fetches the commit from it with the usual connectivity check, git's fsck
//!    and `index-pack --strict` (hub #7404).
//!
//! Without Landlock (another OS, or a kernel below ABI 3) no worker can be
//! fenced under `worker_fs_isolation = enforce` either (its launch fails
//! closed), so a worker already reads the whole store; the pack then runs
//! unfenced, which is no weaker than the worker itself. A ruleset that cannot
//! be built where Landlock exists (a symlinked `.git/objects`, say) refuses the
//! ingest.

use super::super::{
    ProcessLimits, allocation_git_timeout, capture_bounded_with_limits, git_command,
};
use crate::error::{DaemonError, Result};
use rsi_common::worker_fs_isolation::{FsAccess, FsGrant, SYSTEM_RO, SessionFsPolicy};
use rsi_worker_fence::landlock::{FenceError, LandlockFence};
use rsid_core::sandbox_git::harden_command;
use std::path::{Path, PathBuf};

/// Prefix of the scratch repositories the ingest makes in the hub's `.git`.
pub(super) const SCRATCH_PREFIX: &str = "rsi-ingest-";

/// The most entries the scratch store check walks: a pack, its index and
/// reverse index, plus the few files `git init` writes.
const SCRATCH_ENTRY_CAP: usize = 256;

#[cfg(target_os = "macos")]
pub(super) fn store_command(fence: Option<&LandlockFence>) -> std::process::Command {
    let Some(fence) = fence else {
        return git_command();
    };
    let mut command = fence.command("git");
    rsid_core::sandbox_git::harden_ancestry(&mut command);
    // #1616: the private read and a daemon git domain cannot install two Seatbelt profiles.
    if super::super::daemon_git_hook_installed() {
        rsi_worker_fence::landlock::refuse_std(&mut command);
    }
    command
}

fn process(why: impl std::fmt::Display) -> DaemonError {
    DaemonError::Process(format!("private sandbox ingest: {why}"))
}

/// Bound of a fenced command's stdin (its revision list: the commit and one
/// line per hub base) and of the hub's base listing (hub #7404 counts against
/// every remote-tracking ref; the RSI hub has a few thousand).
pub(super) const BASE_LIST_BYTES: usize = 16 << 20;

/// The scratch repository one ingest counts and packs through, removed on
/// drop. Every git command that reads the sandbox's store runs from here,
/// confined by `fence` (module doc).
pub(super) struct Scratch {
    dir: tempfile::TempDir,
    /// The canonical scratch path (what the fence grants).
    path: PathBuf,
    root: PathBuf,
    /// `GIT_ALTERNATE_OBJECT_DIRECTORIES` of the fenced commands: the sandbox's
    /// store, then the hub's (so a base resolves whatever the sandbox's own
    /// alternates file says).
    alternates: std::ffi::OsString,
    hub_objects: PathBuf,
    fence: Option<LandlockFence>,
}

impl Scratch {
    pub(super) fn path(&self) -> &Path {
        self.dir.path()
    }

    /// Make the scratch repository for an ingest of `commit` from the private
    /// sandbox at `root` into `hub` (the hub worktree whose `.git/objects` is the
    /// sandbox's alternate), and build the fence.
    ///
    /// # Errors
    /// The scratch cannot be made, or the fence cannot be built where Landlock
    /// exists (a symlinked `.git/objects`, say).
    pub(super) fn create(root: &Path, hub: &Path, commit: &str) -> Result<Self> {
        let root = std::fs::canonicalize(root).map_err(process)?;
        let hub_git_dir = std::fs::canonicalize(hub).map_err(process)?.join(".git");
        sweep_stale(&hub_git_dir);
        let dir = tempfile::Builder::new()
            .prefix(SCRATCH_PREFIX)
            .tempdir_in(&hub_git_dir)
            .map_err(process)?;
        let path = std::fs::canonicalize(dir.path()).map_err(process)?;
        let format = if commit.len() == 64 { "sha256" } else { "sha1" };
        init_scratch(&path, format)?;
        let sandbox_objects = root.join(".git").join("objects");
        let hub_objects = hub_git_dir.join("objects");
        let alternates = std::env::join_paths([&sandbox_objects, &hub_objects])
            .map_err(|why| process(format!("object directory paths: {why}")))?;
        let policy = ingest_policy(&sandbox_objects, &hub_objects, &path, &git_exec_roots());
        let fence = match LandlockFence::from_policy(&policy) {
            Ok(fence) => Some(fence),
            Err(FenceError::Unsupported(why)) => {
                tracing::debug!(%why, "private sandbox ingest reads unfenced: no Landlock");
                None
            }
            Err(FenceError::Construction(why)) => {
                return Err(process(format!(
                    "cannot confine the read of {} to the worker's read set: {why}",
                    root.display()
                )));
            }
        };
        Ok(Self {
            dir,
            path,
            root,
            alternates,
            hub_objects,
            fence,
        })
    }

    /// One fenced git command over the scratch repository with the sandbox's
    /// store as alternate, `revs` on its stdin. Returns its trimmed stdout.
    fn fenced_git(&self, args: &[&str], revs: &str, label: &str) -> Result<String> {
        #[cfg(target_os = "macos")]
        let mut command = store_command(self.fence.as_ref());
        #[cfg(not(target_os = "macos"))]
        let mut command = git_command();
        command
            .current_dir(&self.path)
            .env("GIT_DIR", &self.path)
            .env("GIT_OBJECT_DIRECTORY", self.path.join("objects"))
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &self.alternates)
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_WORK_TREE")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_OPTIONAL_LOCKS", "0")
            // A worker-written bitmap or multi-pack index can only make the
            // answer wrong (the fetch's connectivity check then refuses the
            // pack), never readable beyond the fence; still, walk the objects.
            .args([
                "-c",
                "pack.useBitmaps=false",
                "-c",
                "core.multiPackIndex=false",
            ])
            .args(args);
        harden_command(&mut command);
        #[cfg(not(target_os = "macos"))]
        if let Some(fence) = &self.fence {
            fence.confine_std(&mut command);
        }
        let limits = ProcessLimits {
            execution_timeout: allocation_git_timeout(),
            max_stdin_bytes: BASE_LIST_BYTES,
            ..ProcessLimits::default()
        };
        let output =
            capture_bounded_with_limits(&mut command, label, Some(revs.as_bytes()), limits)?;
        if !output.status.success() {
            let step = args.first().copied().unwrap_or_default();
            return Err(process(format!(
                "`git {step}` of the sandbox {} failed (an object the worker cannot read is unreadable here too): {}",
                self.root.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    // #9027: a walk of a missing commit exits before reading its bases, seen only as a broken pipe.
    pub(super) fn holds(&self, commit: &str) -> Result<bool> {
        let answer = self.fenced_git(
            &["cat-file", "--batch-check"],
            &format!("{commit}\n"),
            "private sandbox ingest presence",
        )?;
        Ok(!answer.ends_with(" missing"))
    }

    /// Hub #7404 under the fence: `git rev-list --objects <measure>` (`--count`
    /// or `--disk-usage`) of `commit` minus what `bases` reach, before anything
    /// is written.
    ///
    /// # Errors
    /// The walk fails or answers something other than a number.
    pub(super) fn count(&self, commit: &str, bases: &[String], measure: &str) -> Result<u64> {
        let text = self.fenced_git(
            &["rev-list", "--objects", measure, "--stdin"],
            &revs_input(commit, bases),
            "private sandbox ingest count",
        )?;
        text.parse().map_err(|_| {
            DaemonError::Process(format!(
                "`git rev-list {measure}` answered {text:?}, not a number"
            ))
        })
    }

    /// Pack `commit` minus what `bases` reach into the scratch store, check its
    /// shape, then name the hub's store as its one alternate for the hub fetch.
    ///
    /// # Errors
    /// The pack fails (an object outside the worker's read set is unreadable),
    /// or the scratch store holds anything but plain files.
    pub(super) fn pack(&self, commit: &str, bases: &[String]) -> Result<()> {
        let base_name = self.path.join("objects").join("pack").join("pack");
        let base_name = base_name
            .to_str()
            .ok_or_else(|| process("the scratch path is not UTF-8"))?;
        self.fenced_git(
            &["pack-objects", "--revs", "-q", base_name],
            &revs_input(commit, bases),
            "private sandbox ingest pack",
        )?;
        refuse_unexpected_scratch(&self.path.join("objects"))?;
        // The pack leaves out what `bases` reach, so the hub's fetch walks those
        // parents in the hub's own store: named after the check (the
        // private-layout hub store is not a worker write root).
        let info = self.path.join("objects").join("info");
        std::fs::create_dir_all(&info).map_err(process)?;
        std::fs::write(
            info.join("alternates"),
            format!("{}\n", self.hub_objects.display()),
        )
        .map_err(process)
    }
}

/// The revision list of a walk of `commit` minus `bases`.
fn revs_input(commit: &str, bases: &[String]) -> String {
    let mut input = format!("{commit}\n");
    for base in bases {
        input.push_str(&format!("^{base}\n"));
    }
    input
}

/// Remove scratch repositories an interrupted ingest left in `hub_git_dir`.
/// The caller holds the hub's repository mutation lock, so none is in use.
fn sweep_stale(hub_git_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(hub_git_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let stale = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(SCRATCH_PREFIX))
            && entry.file_type().is_ok_and(|kind| kind.is_dir());
        if stale {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// `git init --bare` of the scratch repository (unfenced: it reads nothing of
/// the sandbox).
fn init_scratch(path: &Path, format: &str) -> Result<()> {
    let mut command = git_command();
    command
        .current_dir(path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env_remove("GIT_DIR")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .args(["init", "-q", "--bare", &format!("--object-format={format}")])
        .arg(path);
    harden_command(&mut command);
    let limits = ProcessLimits {
        execution_timeout: allocation_git_timeout(),
        ..ProcessLimits::default()
    };
    let output =
        capture_bounded_with_limits(&mut command, "private sandbox ingest init", None, limits)?;
    if output.status.success() {
        Ok(())
    } else {
        Err(process(format!(
            "`git init` of the scratch repository failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

/// The ruleset of the fenced pack: the system trees and the git binary
/// read-only, both object stores read-only, the scratch read-write.
pub(super) fn ingest_policy(
    sandbox_objects: &Path,
    hub_objects: &Path,
    scratch: &Path,
    git_roots: &[PathBuf],
) -> SessionFsPolicy {
    let mut policy = object_read_policy(sandbox_objects, hub_objects, git_roots);
    policy.grants.push(FsGrant {
        path: scratch.to_owned(),
        access: FsAccess::Rw,
        source: "ingest_scratch".into(),
    });
    policy
}

pub(super) fn object_read_policy(
    sandbox_objects: &Path,
    hub_objects: &Path,
    git_roots: &[PathBuf],
) -> SessionFsPolicy {
    let grant = |path: &Path, access: FsAccess, source: &str| FsGrant {
        path: path.to_path_buf(),
        access,
        source: source.to_owned(),
    };
    let mut grants: Vec<FsGrant> = SYSTEM_RO
        .iter()
        .map(|path| grant(Path::new(path), FsAccess::Ro, "system"))
        .collect();
    // Git opens `/dev/null` read-write to sanitize its descriptors; the
    // worker holds the same device grant.
    grants.push(grant(Path::new("/dev/null"), FsAccess::Rw, "system"));
    grants.extend(
        git_roots
            .iter()
            .map(|path| grant(path, FsAccess::Ro, "git_binary")),
    );
    grants.push(grant(sandbox_objects, FsAccess::Ro, "sandbox_objects"));
    grants.push(grant(hub_objects, FsAccess::Ro, "hub_objects"));
    SessionFsPolicy {
        grants,
        ..SessionFsPolicy::default()
    }
}

/// The directories the fenced git must execute from when they lie outside the
/// system trees: the canonical directory of the `git` on `PATH` and its exec
/// path (a user-local or Nix install). Daemon-owned paths, never the
/// sandbox's.
pub(super) fn git_exec_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let on_path = rsi_common::identity::env_var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join("git"))
            .find(|candidate| candidate.is_file())
    });
    if let Some(dir) = on_path
        .and_then(|binary| std::fs::canonicalize(binary).ok())
        .and_then(|binary| binary.parent().map(Path::to_path_buf))
    {
        roots.push(dir);
    }
    let mut command = git_command();
    command.arg("--exec-path");
    if let Ok(output) = capture_bounded_with_limits(
        &mut command,
        "git exec path",
        None,
        ProcessLimits::default(),
    ) && output.status.success()
        && let Ok(dir) = std::fs::canonicalize(String::from_utf8_lossy(&output.stdout).trim())
    {
        roots.push(dir);
    }
    roots.retain(|dir| !SYSTEM_RO.iter().any(|system| dir.starts_with(system)));
    roots.sort();
    roots.dedup();
    roots
}

/// The scratch store after the fenced pack may hold plain directories and
/// files only, and no alternates: the unfenced hub fetch then reads nothing
/// but what the fenced child wrote.
pub(super) fn refuse_unexpected_scratch(objects: &Path) -> Result<()> {
    for name in ["alternates", "http-alternates"] {
        if std::fs::symlink_metadata(objects.join("info").join(name)).is_ok() {
            return Err(process(format!(
                "the scratch store {} holds an `info/{name}` file",
                objects.display()
            )));
        }
    }
    let mut pending = vec![(objects.to_path_buf(), 0_usize)];
    let mut seen = 0_usize;
    while let Some((dir, depth)) = pending.pop() {
        for entry in std::fs::read_dir(&dir).map_err(process)? {
            let entry = entry.map_err(process)?;
            seen += 1;
            if seen > SCRATCH_ENTRY_CAP {
                return Err(process(format!(
                    "the scratch store {} holds more than {SCRATCH_ENTRY_CAP} entries",
                    objects.display()
                )));
            }
            let kind = entry.file_type().map_err(process)?;
            if kind.is_dir() && depth < 2 {
                pending.push((entry.path(), depth + 1));
            } else if !kind.is_file() {
                return Err(process(format!(
                    "the scratch store entry {} is not a plain file",
                    entry.path().display()
                )));
            }
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// The unfenced hub fetch reads the scratch store only when it holds
    /// plain files and no alternates.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
    #[test]
    fn the_scratch_store_holds_only_plain_files_7263() {
        let temp = tempfile::tempdir().unwrap();
        let objects = temp.path().join("objects");
        std::fs::create_dir_all(objects.join("pack")).unwrap();
        std::fs::create_dir_all(objects.join("info")).unwrap();
        std::fs::write(objects.join("pack/pack-1.pack"), "p").unwrap();
        refuse_unexpected_scratch(&objects).expect("plain files pass");

        std::os::unix::fs::symlink("/etc/hostname", objects.join("pack/pack-2.pack")).unwrap();
        let error = refuse_unexpected_scratch(&objects).unwrap_err();
        assert!(error.to_string().contains("not a plain file"), "{error}");
        std::fs::remove_file(objects.join("pack/pack-2.pack")).unwrap();

        std::fs::write(objects.join("info/alternates"), "/elsewhere\n").unwrap();
        let error = refuse_unexpected_scratch(&objects).unwrap_err();
        assert!(error.to_string().contains("info/alternates"), "{error}");
    }

    /// The fenced pack may write only its scratch: both object stores and the
    /// git binary are read-only, and nothing of the sandbox beyond its
    /// `.git/objects` is granted.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
    #[test]
    fn the_ingest_policy_writes_only_the_scratch_7263() {
        let policy = ingest_policy(
            Path::new("/s/.git/objects"),
            Path::new("/h/.git/objects"),
            Path::new("/h/.git/rsi-ingest-x"),
            &[PathBuf::from("/opt/git/bin")],
        );
        let access = |path: &str| {
            policy
                .grants
                .iter()
                .find(|grant| grant.path == Path::new(path))
                .map(|grant| grant.access)
        };
        assert_eq!(access("/s/.git/objects"), Some(FsAccess::Ro));
        assert_eq!(access("/h/.git/objects"), Some(FsAccess::Ro));
        assert_eq!(access("/opt/git/bin"), Some(FsAccess::Ro));
        assert_eq!(access("/h/.git/rsi-ingest-x"), Some(FsAccess::Rw));
        let writable: Vec<&Path> = policy
            .grants
            .iter()
            .filter(|grant| grant.access == FsAccess::Rw)
            .map(|grant| grant.path.as_path())
            .collect();
        assert_eq!(
            writable,
            [Path::new("/dev/null"), Path::new("/h/.git/rsi-ingest-x")]
        );
        assert!(policy.unix_sockets.is_empty());
    }
}
