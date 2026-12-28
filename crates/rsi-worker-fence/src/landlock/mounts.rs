// #9025: opening a PTY slave by path (Go) needs a `/dev/pts` rule, so the tree gets its own instance, never the host's.

use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::sync::Arc;

use nix::fcntl::{AT_FDCWD, OFlag, OpenHow, ResolveFlag, openat2};
use nix::libc;
use nix::sys::stat::fstat;

const DEVPTS: &CStr = c"/dev/pts";

pub(super) struct PrivateMounts {
    uid_map: String,
    gid_map: String,
    pub(super) rights: Option<u64>,
    pub(super) tmp: Option<Arc<File>>,
    source: Option<CString>,
}

impl PrivateMounts {
    pub(super) fn new(rights: Option<u64>, tmp: Option<Arc<File>>) -> Self {
        // SAFETY: plain queries of the process credentials.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        Self {
            uid_map: format!("{uid} {uid} 1\n"),
            gid_map: format!("{gid} {gid} 1\n"),
            rights,
            source: tmp.as_ref().and_then(|dir| {
                let path = std::fs::read_link(format!("/proc/self/fd/{}", dir.as_raw_fd())).ok()?;
                CString::new(path.as_os_str().as_bytes()).ok()
            }),
            tmp,
        }
    }

    pub(super) fn probe(self: &Arc<Self>) -> io::Result<()> {
        use std::os::unix::process::CommandExt;
        let entering = Arc::clone(self);
        let mut probe = std::process::Command::new("/bin/sh");
        probe
            .args(["-c", ":"])
            .env_clear()
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        // SAFETY: enter performs raw system calls only.
        unsafe {
            probe.pre_exec(move || entering.enter());
        }
        let status = probe.status()?;
        if !status.success() {
            return Err(io::Error::other(format!(
                "the namespace probe ended {status}"
            )));
        }
        Ok(())
    }

    fn with_tmp_source(&self, bind: impl FnOnce(&CStr) -> io::Result<()>) -> io::Result<()> {
        let Some(pin) = &self.tmp else {
            return Ok(());
        };
        // The pin belongs to the parent's mount namespace. Resolve a local
        // descriptor without following links, and let only the pin authorize it.
        let stale = || io::Error::from_raw_os_error(libc::ESTALE);
        let path = self.source.as_deref().ok_or_else(stale)?;
        let how = OpenHow::new()
            .flags(OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC)
            .resolve(ResolveFlag::RESOLVE_NO_SYMLINKS);
        let local = openat2(AT_FDCWD, path, how)?;
        let old = fstat(pin.as_ref())?;
        let new = fstat(&local)?;
        if (old.st_dev, old.st_ino) != (new.st_dev, new.st_ino) {
            return Err(stale());
        }
        // No allocation between fork and exec. Keep local open through mount.
        let mut source = [0_u8; 32];
        write!(&mut source[..], "/proc/self/fd/{}", local.as_raw_fd())?;
        bind(CStr::from_bytes_until_nul(&source).map_err(|_| stale())?)
    }

    // #9025: `unshare` of a user namespace needs a single-threaded caller: a forked child or the helper.
    pub(super) fn enter(&self) -> io::Result<()> {
        // SAFETY: plain system calls with constant, NUL-terminated arguments.
        unsafe {
            check(libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS))?;
            write_proc(c"/proc/self/setgroups", b"deny")?;
            write_proc(c"/proc/self/uid_map", self.uid_map.as_bytes())?;
            write_proc(c"/proc/self/gid_map", self.gid_map.as_bytes())?;
            check(libc::mount(
                std::ptr::null(),
                c"/".as_ptr(),
                std::ptr::null(),
                libc::MS_REC | libc::MS_PRIVATE,
                std::ptr::null(),
            ))?;
            self.with_tmp_source(|source| {
                check(libc::mount(
                    source.as_ptr(),
                    c"/tmp".as_ptr(),
                    std::ptr::null(),
                    libc::MS_BIND,
                    std::ptr::null(),
                ))
            })?;
            if self.rights.is_some() {
                check(libc::mount(
                    c"devpts".as_ptr(),
                    DEVPTS.as_ptr(),
                    c"devpts".as_ptr(),
                    libc::MS_NOSUID | libc::MS_NOEXEC,
                    c"newinstance,ptmxmode=0666,mode=600".as_ptr().cast(),
                ))?;
            }
            // A user namespace starts with a full set of capabilities. Drop all
            // three sets before Landlock, including for a daemon running as uid 0.
            let header = [0x2008_0522_u32, 0]; // _LINUX_CAPABILITY_VERSION_3, self
            let empty = [0_u32; 6];
            if libc::syscall(libc::SYS_capset, header.as_ptr(), empty.as_ptr()) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }

    pub(super) fn allow(&self, ruleset: &OwnedFd) -> io::Result<()> {
        let Some(rights) = self.rights else {
            return Ok(());
        };
        // SAFETY: `rule` is a packed `landlock_path_beneath_attr` naming an open descriptor.
        unsafe {
            let fd = libc::open(
                DEVPTS.as_ptr(),
                libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
            );
            check(fd)?;
            let directory = OwnedFd::from_raw_fd(fd);
            let mut rule = [0_u8; 12];
            rule[..8].copy_from_slice(&rights.to_ne_bytes());
            rule[8..].copy_from_slice(&directory.as_raw_fd().to_ne_bytes());
            if libc::syscall(
                libc::SYS_landlock_add_rule,
                ruleset.as_raw_fd(),
                super::linux::RULE_PATH_BENEATH,
                rule.as_ptr(),
                0_u32,
            ) != 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn write_proc(path: &CStr, bytes: &[u8]) -> io::Result<()> {
    // SAFETY: `path` is NUL-terminated and `bytes` outlives the call.
    unsafe {
        let fd = libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
        check(fd)?;
        let file = OwnedFd::from_raw_fd(fd);
        let written = libc::write(file.as_raw_fd(), bytes.as_ptr().cast(), bytes.len());
        if written < 0 {
            return Err(io::Error::last_os_error());
        }
        if written.unsigned_abs() != bytes.len() {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::grant_tests::{grant, system};
    use super::super::{LandlockFence, MIN_ABI, SYSTEM_SOURCE, kernel_abi};
    use rsi_common::worker_fs_isolation::{FsAccess, FsGrant, SessionFsPolicy};
    use std::path::Path;
    use std::process::Command;

    #[test]
    fn tmp_bind_source_belongs_to_the_new_mount_namespace() {
        use super::*;
        use std::os::unix::process::CommandExt;
        let tmp = tempfile::tempdir().unwrap();
        let pin = Arc::new(File::open(tmp.path()).unwrap());
        let mounts = PrivateMounts::new(None, Some(pin));
        let mut child = Command::new("/bin/true");
        child.current_dir(tmp.path());
        // SAFETY: compare the bind source with the kernel-remapped cwd using
        // only syscalls. This works even where writing uid_map is denied.
        unsafe {
            child.pre_exec(move || {
                if libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS) < 0 {
                    return match io::Error::last_os_error().raw_os_error() {
                        Some(libc::EPERM | libc::ENOSYS | libc::EINVAL) => Ok(()),
                        _ => Err(io::Error::last_os_error()),
                    };
                }
                let location = |path: &CStr| {
                    let mut stat = std::mem::zeroed::<libc::statx>();
                    check(libc::statx(
                        libc::AT_FDCWD,
                        path.as_ptr(),
                        0,
                        libc::STATX_MNT_ID | libc::STATX_INO,
                        &mut stat,
                    ))?;
                    Ok::<_, io::Error>((stat.stx_mnt_id, stat.stx_ino))
                };
                mounts.with_tmp_source(|source| {
                    if location(source)? != location(c".")? {
                        return Err(io::Error::from_raw_os_error(libc::EXDEV));
                    }
                    Ok(())
                })
            });
        }
        assert!(child.status().unwrap().success());
    }

    #[test]
    fn a_swapped_directory_aborts_before_the_bind() {
        use super::*;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("tmp");
        std::fs::create_dir(&dir).unwrap();
        let pin = Arc::new(File::open(&dir).unwrap());
        let mounts = PrivateMounts::new(None, Some(pin));
        std::fs::rename(&dir, root.path().join("old")).unwrap();
        std::fs::create_dir(&dir).unwrap();
        assert!(
            mounts
                .with_tmp_source(|_| panic!("replaced directory reached bind"))
                .is_err()
        );
    }

    // #9025: opens the slave by path, as Go's PTY allocator does; a new instance numbers it 0.
    pub(in crate::landlock) fn open_own_pty_slave_by_path() -> std::io::Result<()> {
        use nix::libc;
        // SAFETY: raw system calls on NUL-terminated paths and descriptors this child owns.
        unsafe {
            let flags = libc::O_RDWR | libc::O_NOCTTY;
            let master = libc::open(c"/dev/ptmx".as_ptr(), flags);
            let (unlocked, mut number): (libc::c_int, libc::c_uint) = (0, 0);
            if master < 0
                || libc::ioctl(master, libc::TIOCSPTLCK, &unlocked) != 0
                || libc::ioctl(master, libc::TIOCGPTN, &mut number) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            let mut path = *b"/dev/pts/\0\0\0\0\0\0\0";
            let digits = number.checked_ilog10().unwrap_or(0) as usize + 1;
            for place in 0..digits.min(6) {
                path[9 + digits - 1 - place] =
                    b'0' + (number / 10_u32.pow(place as u32) % 10) as u8;
            }
            if libc::open(path.as_ptr().cast(), flags) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if number != 0 {
                return Err(std::io::Error::from_raw_os_error(libc::EEXIST));
            }
        }
        Ok(())
    }

    // #9025: without the private instance the host's `/dev/pts` stays withheld.
    #[test]
    fn a_private_devpts_opens_the_trees_own_pty_slave_by_path() {
        if kernel_abi().unwrap_or(0) < MIN_ABI {
            return;
        }
        let mut grants = system();
        grants.push(FsGrant {
            source: SYSTEM_SOURCE.into(),
            ..grant(Path::new("/dev/ptmx"), FsAccess::Rw)
        });
        let policy = SessionFsPolicy {
            grants,
            ..SessionFsPolicy::default()
        };
        let mut fence = LandlockFence::from_policy(&policy).unwrap();
        let run = |fence: &LandlockFence| {
            let mut command = Command::new("/bin/true");
            fence.confine_std_then(&mut command, open_own_pty_slave_by_path);
            command.status()
        };
        let denied = run(&fence).unwrap_err();
        assert_eq!(denied.raw_os_error(), Some(nix::libc::EACCES));
        if let Err(error) = fence.isolate_devpts() {
            eprintln!("skipped: this host refuses a private devpts: {error}");
            return;
        }
        assert!(run(&fence).unwrap().success());
    }
}
