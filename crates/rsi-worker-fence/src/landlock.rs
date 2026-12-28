//! The Linux Landlock renderer of a [`SessionFsPolicy`] (hub #6613 slice 1).
//!
//! It generalises `rsi-repo-guards` `candidate_fence.rs` (which stays
//! write-only) to read, write and execute rights: the ruleset handles
//! `EXECUTE`, `READ_FILE`, `READ_DIR` and every write right, so anything no
//! grant names is neither readable nor writable. Rules are `path_beneath`
//! per granted directory or file. Network rights are not handled (the
//! provider needs TCP 443). hub #6679: on ABI 5 or newer device ioctls are
//! handled too (granted only with a read-write grant, so the device files of
//! `SYSTEM_RW_FILES` keep their terminal ioctls), and on ABI 6 or newer
//! signals and abstract Unix sockets are scoped to the domain, so a fenced tree
//! can no longer signal the daemon or other workers. Below ABI 6 the status
//! carries `signals_unscoped`.
//!
//! Every rule is bound to the path the policy names: the renderer reads back
//! the descriptor it opened (`/proc/self/fd`) and refuses a grant that
//! resolves elsewhere, so a symlink planted between the policy and the
//! ruleset cannot redirect a rule (hub #6679). Root-owned system trees
//! (`/bin -> usr/bin`) are the one exception.
//!
//! Fail-closed construction: [`LandlockFence::from_policy`] errors when the
//! kernel cannot enforce the ruleset completely (no Landlock, ABI below 3, a
//! rule the kernel refuses). [`LandlockFence::confine_std`] /
//! [`LandlockFence::confine_tokio`] install a `pre_exec` that sets
//! `PR_SET_NO_NEW_PRIVS` and then calls `landlock_restrict_self`; if either
//! fails the spawn fails, so the child never runs unfenced. The ruleset
//! descriptor is owned by the closure (an `Arc`), so it lives exactly as long
//! as the command that will use it.
//!
//! hub #6636: on ABI 9 or newer the ruleset also handles
//! `LANDLOCK_ACCESS_FS_RESOLVE_UNIX`, the lookup of a pathname Unix socket
//! created outside the domain (`connect`, `sendmsg` with a recipient). No
//! directory or file grant carries it; only the policy's `unix_sockets` do (the
//! daemon socket, the resolver). The user bus, the manager's
//! `systemd/private` socket, the system bus and gpg-agent are therefore denied
//! with `EACCES`, and `systemd-run --user` cannot start a unit outside the
//! worker tree. Sockets the tree creates itself stay connectable (same domain).
//! Below ABI 9 the right does not exist; the status carries `user_bus_reachable`.
//!
//! Where the ruleset is installed matters. A provider launch is `systemd-run
//! --user --scope -- <program>`, and `systemd-run` must reach the user manager
//! to create the scope, so it cannot run inside the domain.
//! [`LandlockFence::confine_scoped`] therefore inserts an exec helper between
//! the scope and the program (`<helper> --worker-fence-exec 200 -- <program>`):
//! the ruleset descriptor is dup'ed to [`HELPER_RULESET_FD`] in the daemon's
//! child, survives `systemd-run`'s `exec` (checked), and [`exec_confined`]
//! installs it in the helper after the scope exists, then execs the program.
//! The helper is the daemon's own binary (hidden mode `rsid
//! --worker-fence-exec`), so there is no second binary to deploy. An unwrapped
//! launch still uses a plain `pre_exec` ([`LandlockFence::confine_tokio`]).
//!
//! Landlock residuals (O3, O11): `stat`, `chmod`, `chown`, `utimes` and xattr
//! calls are not mediated, so the existence of a denied path is visible.
//! Landlock's ptrace rule keeps a confined process from reading
//! `/proc/<pid>/environ` of anything outside its domain (F8), which the canary
//! checks.

mod git_process;
pub use git_process::restrict_git_process;

use std::path::PathBuf;

#[cfg(target_os = "linux")]
use rsi_common::worker_fs_isolation::FsAccess;
use rsi_common::worker_fs_isolation::SessionFsPolicy;

/// #9537. A daemon-owned binding from an authenticated sandbox root to
/// one object directory. Never resolve a worker's alternate to make a rule.
/// Keep the namespace reserved even for a session without a binding.
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod object_stores;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use object_stores::{bind_object_store, reserve_object_stores};
#[cfg(target_os = "macos")]
mod seatbelt_route;

/// Why a fence cannot be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FenceError {
    /// The OS or kernel cannot enforce the fence (typed `unsupported`).
    Unsupported(String),
    /// The ruleset could not be built from the policy.
    Construction(String),
}

impl std::fmt::Display for FenceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(detail) | Self::Construction(detail) => f.write_str(detail),
        }
    }
}

/// A Landlock ruleset built from one policy.
pub struct LandlockFence {
    #[cfg(target_os = "linux")]
    ruleset: std::sync::Arc<std::os::fd::OwnedFd>,
    /// Granted paths that do not exist on this host (skipped: nothing can be
    /// read through a missing path, and a path created later stays denied).
    missing: Vec<PathBuf>,
    #[cfg(target_os = "linux")]
    tty_rights: u64,
    #[cfg(target_os = "linux")]
    private_mounts: Option<std::sync::Arc<mounts::PrivateMounts>>,
    #[cfg(target_os = "macos")]
    seatbelt: crate::seatbelt::SeatbeltFence,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SessionProcess {
    Provider,
    Job,
}

impl LandlockFence {
    /// Build a provider or job fence only after its complete launch policy is known.
    ///
    /// # Errors
    /// The session directory cannot be authenticated or the policy cannot be enforced.
    pub fn for_session(
        policy: &SessionFsPolicy,
        process: SessionProcess,
    ) -> Result<Self, FenceError> {
        #[cfg(target_os = "linux")]
        let tmp = session_tmp::prepare(policy, process)?;
        let fence = Self::from_policy(policy)?;
        #[cfg(target_os = "linux")]
        let fence = fence.with_tmp(tmp)?;
        #[cfg(not(target_os = "linux"))]
        let _ = process;
        Ok(fence)
    }

    /// Granted paths that were absent when the ruleset was built.
    #[must_use]
    pub fn missing(&self) -> &[PathBuf] {
        &self.missing
    }
}

/// The kernel's Landlock ABI, `None` when Landlock is unavailable or the OS
/// is not Linux.
#[must_use]
pub fn kernel_abi() -> Option<i64> {
    #[cfg(target_os = "linux")]
    {
        linux::kernel_abi().ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

// #1613: the one platform-neutral question: can this host build a fence now (Landlock ABI 3, or a macOS process not yet under a Seatbelt profile).
#[must_use]
pub fn available() -> bool {
    #[cfg(target_os = "linux")]
    {
        kernel_abi().is_some_and(|abi| abi >= MIN_ABI)
    }
    #[cfg(target_os = "macos")]
    {
        crate::seatbelt::available()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        false
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl LandlockFence {
    /// Not Linux: the typed unsupported error (F12).
    ///
    /// # Errors
    /// Always.
    pub fn from_policy(_policy: &SessionFsPolicy) -> Result<Self, FenceError> {
        Err(FenceError::Unsupported(format!(
            "{}: the worker filesystem fence needs Linux Landlock (this OS: {})",
            rsi_common::worker_fs_isolation::REASON_UNSUPPORTED,
            std::env::consts::OS
        )))
    }

    pub fn confine_std(&self, _command: &mut std::process::Command) {}

    pub fn confine_tokio(&self, _command: &mut tokio::process::Command) {}

    /// Not Linux: nothing to confine.
    ///
    /// # Errors
    /// Always.
    pub fn confine_scoped(
        &self,
        _scoped: &std::process::Command,
        _helper: &std::path::Path,
    ) -> Result<std::process::Command, FenceError> {
        Err(FenceError::Unsupported(format!(
            "{}: the worker filesystem fence needs Linux Landlock (this OS: {})",
            rsi_common::worker_fs_isolation::REASON_UNSUPPORTED,
            std::env::consts::OS
        )))
    }

    pub fn hand_to_exec_helper(&self, _command: &mut tokio::process::Command) {}

    pub fn isolate_devpts(&mut self) -> Result<(), FenceError> {
        Err(FenceError::Unsupported(format!(
            "{}: a private devpts needs Linux (this OS: {})",
            rsi_common::worker_fs_isolation::REASON_UNSUPPORTED,
            std::env::consts::OS
        )))
    }

    /// # Errors
    /// Always: no Landlock off Linux.
    pub fn run_on_confined_thread<T: Send + 'static>(
        &self,
        _work: impl FnOnce() -> T + Send + 'static,
    ) -> std::io::Result<tokio::sync::oneshot::Receiver<std::io::Result<T>>> {
        Err(std::io::Error::other(format!(
            "{}: the worker filesystem fence needs Linux Landlock (this OS: {})",
            rsi_common::worker_fs_isolation::REASON_UNSUPPORTED,
            std::env::consts::OS
        )))
    }
}

/// The exec helper's `argv[1]` (hub #6636): `<helper> --worker-fence-exec <fd>
/// -- <program> <args>...` installs the ruleset on descriptor `<fd>` and execs
/// the program.
pub const HELPER_FLAG: &str = "--worker-fence-exec";
/// The descriptor number the ruleset travels on from the daemon, through
/// `systemd-run --scope`, to the exec helper.
pub const HELPER_RULESET_FD: i32 = 200;
pub const HELPER_TMP_FLAG: &str = "--private-tmp";
#[cfg(target_os = "linux")]
const HELPER_TMP_FD: i32 = 201;
// Usage: `<helper> --worker-fence-exec 200 [--private-tmp] [--private-devpts <rights>] -- <program> <args>...`
pub const HELPER_DEVPTS_FLAG: &str = "--private-devpts";

/// The exec helper's body: install the ruleset on `fd`, close it, then
/// `exec` `program`. Returns only on failure, and never leaves the program
/// running unfenced: a missing or invalid descriptor, a refused
/// `landlock_restrict_self` and a failed `exec` all return the error.
#[must_use]
pub fn exec_confined(
    fd: i32,
    private_devpts: Option<u64>,
    private_tmp: bool,
    program: &std::ffi::OsStr,
    args: &[std::ffi::OsString],
) -> std::io::Error {
    #[cfg(target_os = "linux")]
    {
        use nix::libc;
        use std::os::fd::{FromRawFd, OwnedFd};
        use std::os::unix::process::CommandExt;
        // SAFETY: a query of the descriptor flags, no side effect.
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
            return std::io::Error::other(format!(
                "ruleset descriptor {fd} is not open: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: `fd` is open (checked above) and this process owns it: the
        // daemon passed it for this helper, nothing else in the process uses it.
        let ruleset = unsafe { OwnedFd::from_raw_fd(fd) };
        // #9025: entered here, after the launcher: from another user namespace it cannot follow the helper's `/proc` link.
        if private_tmp || private_devpts.is_some() {
            let tmp = if private_tmp {
                // SAFETY: the launcher explicitly passed this dedicated descriptor.
                if fd == HELPER_TMP_FD || unsafe { libc::fcntl(HELPER_TMP_FD, libc::F_GETFD) } < 0 {
                    return std::io::Error::from_raw_os_error(libc::EBADF);
                }
                Some(std::sync::Arc::new(unsafe {
                    std::fs::File::from_raw_fd(HELPER_TMP_FD)
                }))
            } else {
                None
            };
            let mounts = mounts::PrivateMounts::new(private_devpts, tmp);
            if let Err(error) = mounts.enter().and_then(|()| mounts.allow(&ruleset)) {
                return std::io::Error::new(error.kind(), format!("private mounts: {error}"));
            }
        }
        if let Err(error) = linux::restrict(&ruleset) {
            return error;
        }
        drop(ruleset);
        std::process::Command::new(program).args(args).exec()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (fd, private_devpts, private_tmp, program, args);
        std::io::Error::other("the worker filesystem fence needs Linux Landlock")
    }
}

#[cfg(target_os = "linux")]
mod mounts;
#[cfg(target_os = "linux")]
mod session_tmp;
#[cfg(target_os = "linux")]
pub use session_tmp::{SessionTmpPin, hold_session_tmp, install_session_tmp, skipped_tmp};

#[cfg(target_os = "linux")]
mod linux {
    use nix::libc;

    pub(super) const EXECUTE: u64 = 1 << 0;
    pub(super) const WRITE_FILE: u64 = 1 << 1;
    pub(super) const READ_FILE: u64 = 1 << 2;
    pub(super) const READ_DIR: u64 = 1 << 3;
    pub(super) const REMOVE_DIR: u64 = 1 << 4;
    pub(super) const REMOVE_FILE: u64 = 1 << 5;
    pub(super) const MAKE_CHAR: u64 = 1 << 6;
    pub(super) const MAKE_DIR: u64 = 1 << 7;
    pub(super) const MAKE_REG: u64 = 1 << 8;
    pub(super) const MAKE_SOCK: u64 = 1 << 9;
    pub(super) const MAKE_FIFO: u64 = 1 << 10;
    pub(super) const MAKE_BLOCK: u64 = 1 << 11;
    pub(super) const MAKE_SYM: u64 = 1 << 12;
    /// ABI 2: re-parenting (rename or link across directories).
    pub(super) const REFER: u64 = 1 << 13;
    /// ABI 3: truncation.
    pub(super) const TRUNCATE: u64 = 1 << 14;
    /// ABI 5: `ioctl` on character and block devices.
    pub(super) const IOCTL_DEV: u64 = 1 << 15;
    /// ABI 9: `connect(2)` to a pathname Unix socket created outside the
    /// domain (hub #6636).
    pub(super) const RESOLVE_UNIX: u64 = 1 << 16;
    /// ABI 6 scopes.
    pub(super) const SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1 << 0;
    pub(super) const SCOPE_SIGNAL: u64 = 1 << 1;
    pub(super) const IOCTL_DEV_MIN_ABI: i64 = 5;

    pub(super) const READ: u64 = EXECUTE | READ_FILE | READ_DIR;
    pub(super) const WRITE: u64 = WRITE_FILE
        | REMOVE_DIR
        | REMOVE_FILE
        | MAKE_CHAR
        | MAKE_DIR
        | MAKE_REG
        | MAKE_SOCK
        | MAKE_FIFO
        | MAKE_BLOCK
        | MAKE_SYM
        | REFER
        | TRUNCATE;
    /// #9525: what a rule for regular files and directories carries; see
    /// `WriteRights::PlainFiles`.
    pub(super) const WRITE_PLAIN: u64 =
        WRITE_FILE | TRUNCATE | MAKE_REG | MAKE_DIR | REMOVE_FILE | REMOVE_DIR;
    /// ABI 4: `handled_access_net`.
    pub(super) const NET_BIND_TCP: u64 = 1 << 0;
    pub(super) const NET_CONNECT_TCP: u64 = 1 << 1;
    pub(super) const NET_MIN_ABI: i64 = 4;
    /// The rights a rule on a non-directory may carry.
    pub(super) const FILE_RIGHTS: u64 = EXECUTE | WRITE_FILE | READ_FILE | TRUNCATE | IOCTL_DEV;

    pub(super) const CREATE_RULESET_VERSION: u32 = 1;
    pub(super) const RULE_PATH_BENEATH: u32 = 1;

    /// The `pre_exec` body: no new privileges, then the ruleset. Only raw,
    /// async-signal-safe system calls; never allocates.
    pub(super) fn restrict(ruleset: &std::os::fd::OwnedFd) -> std::io::Result<()> {
        use std::os::fd::AsRawFd;
        // SAFETY: plain system calls on an owned, open descriptor.
        unsafe {
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::syscall(libc::SYS_landlock_restrict_self, ruleset.as_raw_fd(), 0_u32) != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(())
    }

    pub(super) fn to_helper_fds(
        ruleset: &std::os::fd::OwnedFd,
        tmp: Option<&std::fs::File>,
    ) -> std::io::Result<()> {
        use std::os::fd::AsRawFd;
        // Either source may already occupy one of the destination slots.
        // Save tmp across the ruleset copy, and clear CLOEXEC on both destinations.
        unsafe {
            let mut source = tmp.map(AsRawFd::as_raw_fd);
            if source == Some(super::HELPER_RULESET_FD) {
                let copy = libc::fcntl(
                    super::HELPER_RULESET_FD,
                    libc::F_DUPFD_CLOEXEC,
                    super::HELPER_TMP_FD + 1,
                );
                if copy < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                source = Some(copy);
            }
            for (fd, dest) in [
                (Some(ruleset.as_raw_fd()), super::HELPER_RULESET_FD),
                (source, super::HELPER_TMP_FD),
            ] {
                if let Some(fd) = fd {
                    let copied = if fd == dest {
                        libc::fcntl(fd, libc::F_SETFD, 0)
                    } else {
                        libc::dup2(fd, dest)
                    };
                    if copied < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn kernel_abi() -> std::io::Result<i64> {
        // SAFETY: a version query takes a null attribute and size 0.
        let abi = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                std::ptr::null::<u8>(),
                0_usize,
                CREATE_RULESET_VERSION,
            )
        };
        if abi < 1 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(abi)
    }
}

/// The grant source whose paths may resolve through a symlink: root-owned
/// system trees (`/bin -> usr/bin`), which no worker can replace.
#[cfg(any(target_os = "linux", test))]
const SYSTEM_SOURCE: &str = "system";

#[cfg(target_os = "linux")]
const MIN_ABI: i64 = 3;

/// hub #6679: the rule is bound to the descriptor, so the descriptor must name
/// the policy's path. A grant whose opened path differs (a symlink planted on
/// the way, after the policy was built) is refused, never followed.
#[cfg(target_os = "linux")]
fn bound_to_policy_path(
    handle: &std::fs::File,
    grant: &rsi_common::worker_fs_isolation::FsGrant,
) -> Result<(), FenceError> {
    use std::os::fd::AsRawFd;
    if grant.source == SYSTEM_SOURCE {
        return Ok(());
    }
    let bound =
        std::fs::read_link(format!("/proc/self/fd/{}", handle.as_raw_fd())).map_err(|error| {
            FenceError::Construction(format!(
                "cannot read back granted path {}: {error}",
                grant.path.display()
            ))
        })?;
    if bound == grant.path {
        Ok(())
    } else {
        Err(FenceError::Construction(format!(
            "granted path {} ({}) resolves to {}; a granted path must resolve to itself",
            grant.path.display(),
            grant.source,
            bound.display()
        )))
    }
}

/// Add one `path_beneath` rule of `allowed` rights on `handle`.
#[cfg(target_os = "linux")]
fn add_path_rule(
    ruleset: &std::os::fd::OwnedFd,
    handle: &std::fs::File,
    allowed: u64,
    path: &std::path::Path,
) -> Result<(), FenceError> {
    use nix::libc;
    use std::os::fd::AsRawFd;
    // `struct landlock_path_beneath_attr` is packed: u64 then s32.
    let mut rule = [0_u8; 12];
    rule[..8].copy_from_slice(&allowed.to_ne_bytes());
    rule[8..].copy_from_slice(&handle.as_raw_fd().to_ne_bytes());
    // SAFETY: `rule` is a valid packed `landlock_path_beneath_attr`.
    let added = unsafe {
        libc::syscall(
            libc::SYS_landlock_add_rule,
            ruleset.as_raw_fd(),
            linux::RULE_PATH_BENEATH,
            rule.as_ptr(),
            0_u32,
        )
    };
    if added != 0 {
        return Err(FenceError::Construction(format!(
            "landlock_add_rule refused {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        )));
    }
    Ok(())
}

/// The typed `unsupported` error of this renderer.
#[cfg(target_os = "linux")]
fn unsupported(detail: String) -> FenceError {
    FenceError::Unsupported(format!(
        "{}: {detail}",
        rsi_common::worker_fs_isolation::REASON_UNSUPPORTED
    ))
}

/// One new ruleset that handles `handled_fs` and, when it is not zero,
/// `handled_net`; from ABI 6 it also scopes signals and abstract Unix sockets
/// to the domain. Shared by [`LandlockFence::from_policy`] (network unhandled)
/// and [`LandlockFence::from_rules`]: the one place the ruleset is created.
#[cfg(target_os = "linux")]
fn create_ruleset(
    handled_fs: u64,
    handled_net: u64,
    abi: i64,
) -> Result<std::os::fd::OwnedFd, FenceError> {
    use nix::libc;
    use std::os::fd::{FromRawFd, OwnedFd};
    // `struct landlock_ruleset_attr`: handled_access_fs, then (ABI 4)
    // handled_access_net and (ABI 6) scoped. A shorter prefix is valid.
    let scoped = abi >= rsi_common::worker_fs_isolation::SCOPE_MIN_ABI;
    let mut attr = handled_fs.to_ne_bytes().to_vec();
    if scoped || handled_net != 0 {
        attr.extend_from_slice(&handled_net.to_ne_bytes());
    }
    if scoped {
        attr.extend_from_slice(
            &(linux::SCOPE_ABSTRACT_UNIX_SOCKET | linux::SCOPE_SIGNAL).to_ne_bytes(),
        );
    }
    // SAFETY: `attr` is a valid `landlock_ruleset_attr` prefix and its
    // length is passed.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            attr.as_ptr(),
            attr.len(),
            0_u32,
        )
    };
    if fd < 0 {
        return Err(unsupported(format!(
            "landlock_create_ruleset failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    // SAFETY: the syscall returned a new descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) })
}

/// What a rule of [`LandlockFence::from_rules`] lets a process write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteRights {
    /// Nothing.
    None,
    /// Regular files and directories: open for writing, truncate, create and
    /// remove a file or a directory, rename inside one directory. No link, no
    /// device, socket or pipe, and no rename or hard link across directories.
    PlainFiles,
    /// Every write right (what [`FsAccess::Rw`] carries, without `ioctl`).
    All,
}

/// One `path_beneath` rule of an explicit ruleset (#9525). Unlike a
/// [`SessionFsPolicy`] grant, read and execute are separate: a directory can
/// be readable, and writable, with nothing in it executable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathRule {
    pub path: PathBuf,
    /// Open a file for reading, list a directory.
    pub read: bool,
    /// `execve` of a file (and of the dynamic loader it names).
    pub execute: bool,
    pub write: WriteRights,
    /// A root-owned system tree, whose path may resolve through a link
    /// (`/bin -> usr/bin`). Any other rule must resolve to itself.
    pub system: bool,
}

/// #9525, the arm that fails closed: `command` cannot be started. Its spawn
/// fails in the child, before `exec`, with `EACCES`, whatever the kernel
/// offers. A caller that must confine a process and could not build its
/// ruleset puts this on the command instead of running it unconfined.
#[cfg(unix)]
pub fn refuse_std(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: the closure makes no call at all; it returns a constant error.
    // `pre_exec` is the only way to fail a spawn in the child, and it is an
    // unsafe function: there is no safe wrapper that does not need a ruleset.
    unsafe {
        command.pre_exec(|| Err(std::io::Error::from_raw_os_error(nix::libc::EACCES)));
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl LandlockFence {
    /// Not Linux: the typed unsupported error.
    ///
    /// # Errors
    /// Always.
    pub fn from_rules(_rules: &[PathRule]) -> Result<Self, FenceError> {
        Err(FenceError::Unsupported(format!(
            "{}: an explicit ruleset needs Linux Landlock (this OS: {})",
            rsi_common::worker_fs_isolation::REASON_UNSUPPORTED,
            std::env::consts::OS
        )))
    }

    /// # Errors
    /// Always: no Landlock off Linux, and `work` does not run.
    pub fn run_confined<T: Send>(&self, _work: impl FnOnce() -> T + Send) -> std::io::Result<T> {
        Err(std::io::Error::other(
            "the worker filesystem fence needs Linux Landlock",
        ))
    }

    pub fn confine_std_then(
        &self,
        _command: &mut std::process::Command,
        _check: impl FnMut() -> std::io::Result<()> + Send + Sync + 'static,
    ) {
    }
}

// #1613: macOS routes the same API to the Seatbelt profile; what Seatbelt cannot do (a confined thread, a scope helper, devpts) is a typed refusal.
#[cfg(target_os = "macos")]
fn seatbelt_unsupported(what: &str) -> String {
    format!(
        "{}: {what} on macOS",
        rsi_common::worker_fs_isolation::REASON_UNSUPPORTED
    )
}

#[cfg(target_os = "macos")]
impl LandlockFence {
    fn seatbelt(fence: crate::seatbelt::SeatbeltFence) -> Self {
        Self {
            missing: fence.missing().to_vec(),
            seatbelt: fence,
        }
    }

    fn require_seatbelt() -> Result<(), FenceError> {
        if crate::seatbelt::available() {
            return Ok(());
        }
        Err(FenceError::Unsupported(seatbelt_unsupported(
            "this process already runs under a Seatbelt profile and the kernel refuses a second one",
        )))
    }

    #[allow(clippy::missing_errors_doc)]
    pub fn from_policy(policy: &SessionFsPolicy) -> Result<Self, FenceError> {
        Self::require_seatbelt()?;
        seatbelt_route::from_policy(policy).map(Self::seatbelt)
    }

    #[allow(clippy::missing_errors_doc)]
    pub fn from_rules(rules: &[PathRule]) -> Result<Self, FenceError> {
        Self::require_seatbelt()?;
        seatbelt_route::from_rules(rules).map(Self::seatbelt)
    }

    // #1625: macOS-only variant granting literal file-read-data on canonical working directories for getcwd(3).
    #[allow(clippy::missing_errors_doc)]
    pub fn from_rules_with_cwd_literals(
        rules: &[PathRule],
        cwd_literals: &[PathBuf],
    ) -> Result<Self, FenceError> {
        Self::require_seatbelt()?;
        seatbelt_route::from_rules_with_cwd_literals(rules, cwd_literals).map(Self::seatbelt)
    }

    #[must_use]
    pub fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
        self.seatbelt.command(program)
    }

    #[must_use]
    pub fn tokio_command(&self, program: impl AsRef<std::ffi::OsStr>) -> tokio::process::Command {
        self.seatbelt.tokio_command(program)
    }

    #[must_use]
    pub fn command_then(
        &self,
        program: impl AsRef<std::ffi::OsStr>,
        check: impl FnMut() -> std::io::Result<()> + Send + Sync + 'static,
    ) -> std::process::Command {
        seatbelt_route::command_then(&self.seatbelt, program, check)
    }

    #[allow(clippy::missing_errors_doc)]
    pub fn confine_scoped(
        &self,
        _scoped: &std::process::Command,
        _helper: &std::path::Path,
    ) -> Result<std::process::Command, FenceError> {
        Err(FenceError::Unsupported(seatbelt_unsupported(
            "there is no scope launcher to confine behind; confine the command itself",
        )))
    }

    // #1613: the exec helper exists only on Linux, so a command handed to it cannot start.
    pub fn hand_to_exec_helper(&self, command: &mut tokio::process::Command) {
        // SAFETY: the closure makes no call; it returns a constant error and so fails the spawn before exec.
        unsafe {
            command.pre_exec(|| Err(std::io::Error::from_raw_os_error(nix::libc::ENOTSUP)));
        }
    }

    #[allow(clippy::missing_errors_doc)]
    pub fn isolate_devpts(&mut self) -> Result<(), FenceError> {
        Err(FenceError::Unsupported(seatbelt_unsupported(
            "a private devpts needs Linux",
        )))
    }

    #[allow(clippy::missing_errors_doc)]
    pub fn run_on_confined_thread<T: Send + 'static>(
        &self,
        _work: impl FnOnce() -> T + Send + 'static,
    ) -> std::io::Result<tokio::sync::oneshot::Receiver<std::io::Result<T>>> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            seatbelt_unsupported("a Seatbelt profile confines a whole process, never one thread"),
        ))
    }

    #[allow(clippy::missing_errors_doc)]
    pub fn run_confined<T: Send>(&self, _work: impl FnOnce() -> T + Send) -> std::io::Result<T> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            seatbelt_unsupported("a Seatbelt profile confines a whole process, never one thread"),
        ))
    }
}

#[cfg(target_os = "linux")]
impl LandlockFence {
    /// #9525: build a ruleset from explicit rules. It handles every right
    /// [`Self::from_policy`] handles (read, execute, every write, device
    /// `ioctl` from ABI 5, the lookup of a pathname Unix socket from ABI 9,
    /// the signal and abstract-socket scopes from ABI 6) and, from ABI 4, TCP
    /// bind and connect, for which no rule exists: a process in this domain
    /// opens no TCP connection and connects to no Unix socket it did not make.
    /// What no rule names is neither readable, writable nor executable, and
    /// execute is granted only where a rule says so.
    ///
    /// A rule's path is bound as in [`Self::from_policy`]: it must resolve to
    /// itself unless the rule is `system`. A path that does not exist is
    /// skipped and reported by [`Self::missing`].
    ///
    /// # Errors
    /// [`FenceError::Unsupported`] without Landlock ABI 3;
    /// [`FenceError::Construction`] when a rule cannot be added or its path
    /// resolves elsewhere.
    pub fn from_rules(rules: &[PathRule]) -> Result<Self, FenceError> {
        use nix::libc;
        use std::os::unix::fs::OpenOptionsExt;

        let abi = linux::kernel_abi()
            .map_err(|error| unsupported(format!("the kernel has no usable Landlock ({error})")))?;
        if abi < MIN_ABI {
            return Err(unsupported(format!(
                "Landlock ABI {abi} cannot deny truncation (ABI {MIN_ABI} or newer is required)"
            )));
        }
        let mut handled = linux::READ | linux::WRITE;
        if abi >= linux::IOCTL_DEV_MIN_ABI {
            handled |= linux::IOCTL_DEV;
        }
        if rsi_common::worker_fs_isolation::unix_connect_fenced(Some(abi)) {
            handled |= linux::RESOLVE_UNIX;
        }
        let handled_net = if abi >= linux::NET_MIN_ABI {
            linux::NET_BIND_TCP | linux::NET_CONNECT_TCP
        } else {
            0
        };
        let ruleset = create_ruleset(handled, handled_net, abi)?;
        let mut missing = Vec::new();
        for rule in rules {
            let handle = match std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_PATH | libc::O_CLOEXEC)
                .open(&rule.path)
            {
                Ok(handle) => handle,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    missing.push(rule.path.clone());
                    continue;
                }
                Err(error) => {
                    return Err(FenceError::Construction(format!(
                        "cannot open granted path {}: {error}",
                        rule.path.display()
                    )));
                }
            };
            bound_to_policy_path(
                &handle,
                &rsi_common::worker_fs_isolation::FsGrant {
                    path: rule.path.clone(),
                    access: FsAccess::Ro,
                    source: if rule.system { SYSTEM_SOURCE } else { "rule" }.into(),
                },
            )?;
            let is_dir = handle
                .metadata()
                .map_err(|error| {
                    FenceError::Construction(format!(
                        "cannot stat granted path {}: {error}",
                        rule.path.display()
                    ))
                })?
                .is_dir();
            let mut allowed = match rule.write {
                WriteRights::None => 0,
                WriteRights::PlainFiles => linux::WRITE_PLAIN,
                WriteRights::All => linux::WRITE,
            };
            if rule.read {
                allowed |= linux::READ_FILE | linux::READ_DIR;
            }
            if rule.execute {
                allowed |= linux::EXECUTE;
            }
            if !is_dir {
                allowed &= linux::FILE_RIGHTS;
            }
            if allowed == 0 {
                return Err(FenceError::Construction(format!(
                    "the rule for {} grants nothing",
                    rule.path.display()
                )));
            }
            add_path_rule(&ruleset, &handle, allowed, &rule.path)?;
        }
        Ok(Self {
            ruleset: std::sync::Arc::new(ruleset),
            tty_rights: 0,
            private_mounts: None,
            missing,
        })
    }

    /// Build the ruleset of `policy`. Fails when the kernel cannot enforce it
    /// completely.
    ///
    /// # Errors
    /// [`FenceError::Unsupported`] without Landlock ABI 3;
    /// [`FenceError::Construction`] when a rule cannot be added.
    pub fn from_policy(policy: &SessionFsPolicy) -> Result<Self, FenceError> {
        use nix::libc;
        use std::os::unix::fs::OpenOptionsExt;

        let abi = linux::kernel_abi()
            .map_err(|error| unsupported(format!("the kernel has no usable Landlock ({error})")))?;
        if abi < MIN_ABI {
            return Err(unsupported(format!(
                "Landlock ABI {abi} cannot deny truncation (ABI {} or newer is required)",
                MIN_ABI
            )));
        }
        let mut handled = linux::READ | linux::WRITE;
        if abi >= linux::IOCTL_DEV_MIN_ABI {
            handled |= linux::IOCTL_DEV;
        }
        // hub #6636: from ABI 9 a pathname-socket lookup is a handled right no
        // path rule grants except the policy's `unix_sockets`, so the user bus
        // and `systemd/private` stop being connectable.
        let unix_fenced = rsi_common::worker_fs_isolation::unix_connect_fenced(Some(abi));
        if unix_fenced {
            handled |= linux::RESOLVE_UNIX;
        }
        // Network stays unhandled: the provider needs TCP 443.
        let ruleset = create_ruleset(handled, 0, abi)?;
        let mut missing = Vec::new();
        object_stores::grant(&ruleset, policy)?;
        for grant in &policy.grants {
            let handle = match std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_PATH | libc::O_CLOEXEC)
                .open(&grant.path)
            {
                Ok(handle) => handle,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    missing.push(grant.path.clone());
                    continue;
                }
                Err(error) => {
                    return Err(FenceError::Construction(format!(
                        "cannot open granted path {}: {error}",
                        grant.path.display()
                    )));
                }
            };
            bound_to_policy_path(&handle, grant)?;
            object_stores::check_ordinary_grant(&handle, grant)?;
            let is_dir = handle
                .metadata()
                .map_err(|error| {
                    FenceError::Construction(format!(
                        "cannot stat granted path {}: {error}",
                        grant.path.display()
                    ))
                })?
                .is_dir();
            let mut allowed = match grant.access {
                FsAccess::Ro => linux::READ,
                FsAccess::Rw => linux::READ | linux::WRITE | (handled & linux::IOCTL_DEV),
            };
            if !is_dir {
                allowed &= linux::FILE_RIGHTS;
            }
            add_path_rule(&ruleset, &handle, allowed, &grant.path)?;
        }
        // hub #6636: the sockets the tree may still connect to. Each is a
        // `path_beneath` rule carrying only `RESOLVE_UNIX`; below ABI 9 the
        // right does not exist and the list is informational (the status
        // carries `user_bus_reachable`).
        if unix_fenced {
            for socket in &policy.unix_sockets {
                let handle = match std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_PATH | libc::O_CLOEXEC)
                    .open(&socket.path)
                {
                    Ok(handle) => handle,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        missing.push(socket.path.clone());
                        continue;
                    }
                    Err(error) => {
                        return Err(FenceError::Construction(format!(
                            "cannot open socket {}: {error}",
                            socket.path.display()
                        )));
                    }
                };
                // The same binding rule as a path grant: the rule must name the
                // path the policy named, never what a planted symlink points at.
                bound_to_policy_path(
                    &handle,
                    &rsi_common::worker_fs_isolation::FsGrant {
                        path: socket.path.clone(),
                        access: FsAccess::Ro,
                        source: socket.source.clone(),
                    },
                )?;
                add_path_rule(&ruleset, &handle, linux::RESOLVE_UNIX, &socket.path)?;
            }
        }
        Ok(Self {
            ruleset: std::sync::Arc::new(ruleset),
            tty_rights: linux::READ_FILE
                | linux::READ_DIR
                | linux::WRITE_FILE
                | linux::TRUNCATE
                | (handled & linux::IOCTL_DEV),
            private_mounts: None,
            missing,
        })
    }

    pub(crate) fn with_tmp(
        mut self,
        tmp: Option<std::sync::Arc<std::fs::File>>,
    ) -> Result<Self, FenceError> {
        if let Some(dir) = tmp {
            // At the bind root the sandbox is no longer an ancestor. Repeat
            // only its existing rights on the authenticated source inode.
            add_path_rule(
                &self.ruleset,
                &dir,
                linux::READ | linux::WRITE | (self.tty_rights & linux::IOCTL_DEV),
                std::path::Path::new(".rsi-tmp/tmp"),
            )?;
            self.private_mounts = Some(std::sync::Arc::new(mounts::PrivateMounts::new(
                None,
                Some(dir),
            )));
        }
        Ok(self)
    }

    pub(crate) fn tmp(&self) -> Option<std::sync::Arc<std::fs::File>> {
        self.private_mounts.as_ref()?.tmp.clone()
    }

    /// # Errors
    /// The kernel refused a private devpts instance alongside the session mounts.
    pub fn isolate_devpts(&mut self) -> Result<(), FenceError> {
        let mounts = std::sync::Arc::new(mounts::PrivateMounts::new(
            Some(self.tty_rights),
            self.tmp(),
        ));
        mounts.probe().map_err(|error| {
            FenceError::Unsupported(format!(
                "{}: no private devpts: {error}",
                rsi_common::worker_fs_isolation::REASON_UNSUPPORTED
            ))
        })?;
        self.private_mounts = Some(mounts);
        Ok(())
    }

    fn enter_mounts(&self) -> impl Fn() -> std::io::Result<()> + Send + Sync + 'static + use<> {
        let ruleset = std::sync::Arc::clone(&self.ruleset);
        let mounts = self.private_mounts.clone();
        move || match &mounts {
            Some(mounts) => {
                mounts.enter()?;
                mounts.allow(&ruleset)
            }
            None => Ok(()),
        }
    }

    /// Confine a std command between `fork` and `exec`; the spawn fails if
    /// either call fails.
    pub fn confine_std(&self, command: &mut std::process::Command) {
        use std::os::unix::process::CommandExt;
        let ruleset = std::sync::Arc::clone(&self.ruleset);
        let enter = self.enter_mounts();
        // SAFETY: the closure only performs raw system calls (see `restrict`).
        unsafe {
            command.pre_exec(move || {
                enter()?;
                linux::restrict(&ruleset)
            });
        }
    }

    /// Confine a tokio command between `fork` and `exec`; the spawn fails if
    /// either call fails.
    pub fn confine_tokio(&self, command: &mut tokio::process::Command) {
        let ruleset = std::sync::Arc::clone(&self.ruleset);
        let enter = self.enter_mounts();
        // SAFETY: the closure only performs raw system calls (see `restrict`).
        unsafe {
            command.pre_exec(move || {
                enter()?;
                linux::restrict(&ruleset)
            });
        }
    }

    /// Confine a launch that `systemd-run --scope` wraps (hub #6636): rebuild
    /// `scoped` (`<systemd-run> <options> -- <program> <args>...`) so the
    /// payload becomes `<helper> --worker-fence-exec <fd> -- <program>
    /// <args>...`, and pass the ruleset to the child on [`HELPER_RULESET_FD`].
    /// `systemd-run` therefore runs unfenced (it must reach the user manager to
    /// create the scope) and execs the helper inside the scope, which installs
    /// the ruleset and execs the real program. The program, its args, cwd and
    /// explicit env carry over; the caller re-applies its process group and
    /// stdio. A launch that cannot run the helper fails; nothing runs unfenced.
    ///
    /// # Errors
    /// [`FenceError::Construction`] when `scoped` has no `--` separator.
    pub fn confine_scoped(
        &self,
        scoped: &std::process::Command,
        helper: &std::path::Path,
    ) -> Result<std::process::Command, FenceError> {
        use std::os::unix::process::CommandExt;
        let args: Vec<std::ffi::OsString> = scoped.get_args().map(ToOwned::to_owned).collect();
        let Some(dash) = args.iter().position(|arg| arg == "--") else {
            return Err(FenceError::Construction(
                "a scope-wrapped launch has no `--` before its program".into(),
            ));
        };
        let mut rebuilt = std::process::Command::new(scoped.get_program());
        rebuilt.args(&args[..=dash]);
        rebuilt
            .arg(helper)
            .arg(HELPER_FLAG)
            .arg(HELPER_RULESET_FD.to_string());
        if self.tmp().is_some() {
            rebuilt.arg(HELPER_TMP_FLAG);
        }
        if let Some(rights) = self.private_mounts.as_ref().and_then(|m| m.rights) {
            rebuilt.arg(HELPER_DEVPTS_FLAG).arg(rights.to_string());
        }
        rebuilt.arg("--");
        rebuilt.args(&args[dash + 1..]);
        if let Some(dir) = scoped.get_current_dir() {
            rebuilt.current_dir(dir);
        }
        for (key, value) in scoped.get_envs() {
            match value {
                Some(value) => {
                    rebuilt.env(key, value);
                }
                None => {
                    rebuilt.env_remove(key);
                }
            }
        }
        let ruleset = std::sync::Arc::clone(&self.ruleset);
        let tmp = self.tmp();
        // SAFETY: the closure uses only descriptor syscalls on owned descriptors.
        unsafe {
            rebuilt.pre_exec(move || {
                // `dup2` clears close-on-exec on the copy, so it survives the
                // `exec` of `systemd-run` and its `exec` of the helper.
                linux::to_helper_fds(&ruleset, tmp.as_deref())
            });
        }
        Ok(rebuilt)
    }

    pub fn hand_to_exec_helper(&self, command: &mut tokio::process::Command) {
        let ruleset = std::sync::Arc::clone(&self.ruleset);
        let tmp = self.tmp();
        if tmp.is_some() {
            command.arg(HELPER_TMP_FLAG);
        }
        // SAFETY: the closure uses only descriptor syscalls on owned descriptors.
        unsafe {
            command.pre_exec(move || linux::to_helper_fds(&ruleset, tmp.as_deref()));
        }
    }

    // #7697: Landlock binds the calling thread only, so the thread is spawned for this call and never reused.
    /// # Errors
    /// The thread could not be spawned.
    pub fn run_on_confined_thread<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> std::io::Result<tokio::sync::oneshot::Receiver<std::io::Result<T>>> {
        let ruleset = std::sync::Arc::clone(&self.ruleset);
        let (sender, receiver) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("rsi-wfi-tool".into())
            .spawn(move || {
                let result = match linux::restrict(&ruleset) {
                    Ok(()) => {
                        drop(ruleset);
                        Ok(work())
                    }
                    Err(error) => Err(error),
                };
                let _ = sender.send(result);
            })?;
        Ok(receiver)
    }

    /// #9525: run `work` on a thread of its own that carries this ruleset,
    /// and wait for it. Every process `work` starts inherits the domain,
    /// whoever builds its command: this is how code that makes its own child
    /// processes, out of reach of a `pre_exec`, is held. The thread ends with
    /// the call, so the domain never reaches a pooled thread. `work` itself
    /// runs inside the domain too. Synchronous, and usable from inside an
    /// async function (it blocks as the child processes it runs would).
    ///
    /// # Errors
    /// The thread could not be spawned, the ruleset could not be installed
    /// on it (then `work` did not run), or `work` panicked.
    pub fn run_confined<T: Send>(&self, work: impl FnOnce() -> T + Send) -> std::io::Result<T> {
        let ruleset = std::sync::Arc::clone(&self.ruleset);
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .name("rsi-confined".into())
                .spawn_scoped(scope, move || {
                    linux::restrict(&ruleset)?;
                    drop(ruleset);
                    Ok(work())
                })?
                .join()
                .map_err(|_| std::io::Error::other("the confined thread panicked"))?
        })
    }

    /// Confine a std command and run `check` in the child after the ruleset
    /// is installed and before `exec`. `check` must be async-signal-safe (raw
    /// system calls only); an `Err` from it fails the spawn with that error.
    /// The canary uses this for the socket cases a shell cannot express.
    pub fn confine_std_then(
        &self,
        command: &mut std::process::Command,
        mut check: impl FnMut() -> std::io::Result<()> + Send + Sync + 'static,
    ) {
        use std::os::unix::process::CommandExt;
        let ruleset = std::sync::Arc::clone(&self.ruleset);
        let enter = self.enter_mounts();
        // SAFETY: `restrict` and `check` perform raw system calls only.
        unsafe {
            command.pre_exec(move || {
                enter()?;
                linux::restrict(&ruleset)?;
                check()
            });
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
#[path = "landlock/seatbelt_route_tests.rs"]
mod seatbelt_route_tests;

#[cfg(test)]
mod grant_tests {
    use super::*;
    use rsi_common::worker_fs_isolation::{FsAccess, FsGrant};
    use std::path::Path;
    use std::process::Command;

    pub(super) fn grant(path: &Path, access: FsAccess) -> FsGrant {
        FsGrant {
            path: path.to_path_buf(),
            access,
            source: "test".into(),
        }
    }

    pub(super) fn system() -> Vec<FsGrant> {
        ["/usr", "/bin", "/lib", "/lib64", "/etc"]
            .iter()
            .map(|path| grant(Path::new(path), FsAccess::Ro))
            .chain([grant(Path::new("/dev/null"), FsAccess::Rw)])
            .map(|grant| FsGrant {
                source: SYSTEM_SOURCE.into(),
                ..grant
            })
            .collect()
    }

    pub(super) fn sh(
        fence: &LandlockFence,
        script: &str,
        args: &[&Path],
    ) -> std::process::ExitStatus {
        #[cfg(target_os = "macos")]
        let mut command = fence.command("/bin/sh");
        #[cfg(not(target_os = "macos"))]
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg(script).arg("probe").args(args);
        #[cfg(not(target_os = "macos"))]
        fence.confine_std(&mut command);
        command.status().unwrap()
    }

    // #8792: compiled on every OS so statement F12b can name it; a kernel below the minimum must refuse.
    #[test]
    fn a_fenced_child_reads_and_writes_only_what_the_policy_grants() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (rw, ro, outside) = (root.join("rw"), root.join("ro"), root.join("outside"));
        for path in [&rw, &ro, &outside] {
            std::fs::create_dir_all(path).unwrap();
        }
        std::fs::write(ro.join("file"), "ro\n").unwrap();
        std::fs::write(outside.join("secret"), "secret\n").unwrap();
        let mut grants = system();
        grants.push(grant(&rw, FsAccess::Rw));
        grants.push(grant(&ro, FsAccess::Ro));
        grants.push(grant(&root.join("absent"), FsAccess::Ro));
        let policy = SessionFsPolicy {
            grants,
            ..SessionFsPolicy::default()
        };
        if !available() {
            assert!(matches!(
                LandlockFence::from_policy(&policy),
                Err(FenceError::Unsupported(_))
            ));
            return;
        }
        let fence = LandlockFence::from_policy(&policy).unwrap();
        #[cfg(target_os = "linux")]
        assert_eq!(fence.missing(), &[root.join("absent")]);
        // #1613: macOS has no /lib or /lib64, so those system grants are missing too.
        #[cfg(not(target_os = "linux"))]
        assert_eq!(fence.missing().last(), Some(&root.join("absent")));
        let status = sh(
            &fence,
            r#"cat "$2/file" >/dev/null && echo made > "$1/made" && ! cat "$3/secret" 2>/dev/null && ! ls "$3" >/dev/null 2>&1 && ! (echo x > "$2/new") 2>/dev/null && ! (: > "$3/secret") 2>/dev/null"#,
            &[&rw, &ro, &outside],
        );
        assert!(status.success(), "{status}");
        assert_eq!(std::fs::read_to_string(rw.join("made")).unwrap(), "made\n");
        assert_eq!(
            std::fs::read_to_string(outside.join("secret")).unwrap(),
            "secret\n"
        );
    }

    // #6679: from ABI 6 a fenced tree signals its own children and nothing outside its domain.
    #[test]
    fn a_fenced_tree_cannot_signal_outside_its_domain() {
        if kernel_abi().unwrap_or(0) < rsi_common::worker_fs_isolation::SCOPE_MIN_ABI {
            return;
        }
        let mut outside = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let policy = SessionFsPolicy {
            grants: system(),
            ..SessionFsPolicy::default()
        };
        let fence = LandlockFence::from_policy(&policy).unwrap();
        let pid = outside.id().to_string();
        #[cfg(target_os = "macos")]
        let mut command = fence.command("/bin/sh");
        #[cfg(not(target_os = "macos"))]
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg(
            "kill -TERM \"$1\" 2>/dev/null && exit 1\nsleep 30 & child=$!\nkill -TERM \"$child\" || exit 2\nwait \"$child\" && exit 3\nexit 0\n",
        );
        command.arg("probe").arg(&pid);
        #[cfg(not(target_os = "macos"))]
        fence.confine_std(&mut command);
        let status = command.status().unwrap();
        let still_running = outside.try_wait().unwrap().is_none();
        let _ = outside.kill();
        let _ = outside.wait();
        assert!(still_running, "the outside process was signalled");
        assert!(status.success(), "{status}");
    }
}

/// #9525: the explicit ruleset, where execute does not follow read.
#[cfg(all(test, target_os = "linux"))]
mod rule_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::Command;

    fn rule(path: &Path, read: bool, execute: bool, write: WriteRights) -> PathRule {
        PathRule {
            path: path.to_path_buf(),
            read,
            execute,
            write,
            system: false,
        }
    }

    fn system_rules() -> Vec<PathRule> {
        let mut rules: Vec<PathRule> = ["/usr", "/bin", "/sbin", "/lib", "/lib64"]
            .iter()
            .map(|path| PathRule {
                system: true,
                ..rule(Path::new(path), true, true, WriteRights::None)
            })
            .collect();
        rules.push(PathRule {
            system: true,
            ..rule(Path::new("/etc"), true, false, WriteRights::None)
        });
        rules.push(PathRule {
            system: true,
            ..rule(Path::new("/dev/null"), true, false, WriteRights::All)
        });
        rules
    }

    fn script(path: &Path) {
        std::fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A directory that is readable and writable holds nothing executable; a
    /// plain-files rule makes no link; what no rule names is not readable.
    #[test]
    fn execute_is_granted_only_where_a_rule_says_so() {
        if kernel_abi().unwrap_or(0) < MIN_ABI {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (tree, plain, programs, outside) = (
            root.join("tree"),
            root.join("plain"),
            root.join("programs"),
            root.join("outside"),
        );
        for path in [&tree, &plain, &programs, &outside] {
            std::fs::create_dir_all(path).unwrap();
        }
        script(&tree.join("run"));
        script(&programs.join("run"));
        std::fs::write(outside.join("secret"), "secret\n").unwrap();
        let mut rules = system_rules();
        rules.push(rule(&tree, true, false, WriteRights::All));
        rules.push(rule(&plain, true, false, WriteRights::PlainFiles));
        rules.push(rule(&programs, true, true, WriteRights::None));
        rules.push(rule(&root.join("absent"), true, false, WriteRights::None));
        let fence = LandlockFence::from_rules(&rules).unwrap();
        assert_eq!(fence.missing(), &[root.join("absent")]);
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(
                r#"fail() { echo "$1" >&2; exit 1; }
"$3/run" || fail "a program under an execute rule did not run"
if "$1/run" 2>/dev/null; then fail "a program under a read and write rule ran"; fi
echo made > "$1/made" || fail "write under a tree rule"
ln -s made "$1/link" || fail "a link under a tree rule"
echo made > "$2/made" || fail "write under a plain-files rule"
mkdir "$2/dir" && rmdir "$2/dir" || fail "a directory under a plain-files rule"
if ln -s made "$2/link" 2>/dev/null; then fail "a link under a plain-files rule"; fi
if (echo x > "$3/new") 2>/dev/null; then fail "write under a read and execute rule"; fi
if cat "$4/secret" 2>/dev/null; then fail "read where no rule is"; fi
if (: > "$4/secret") 2>/dev/null; then fail "write where no rule is"; fi
exit 0"#,
            )
            .arg("probe")
            .args([&tree, &plain, &programs, &outside]);
        fence.confine_std(&mut command);
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(outside.join("secret")).unwrap(),
            "secret\n"
        );
    }

    /// A rule that resolves through a link is refused, and an empty ruleset
    /// lets nothing start.
    #[test]
    fn a_rule_through_a_link_is_refused_and_no_rule_starts_nothing() {
        if kernel_abi().unwrap_or(0) < MIN_ABI {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir(root.join("real")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
        let refused =
            LandlockFence::from_rules(&[rule(&root.join("link"), true, false, WriteRights::All)]);
        assert!(
            matches!(&refused, Err(FenceError::Construction(why)) if why.contains("must resolve to itself")),
            "{:?}",
            refused.err()
        );
        let nothing = LandlockFence::from_rules(&[]).unwrap();
        let mut command = Command::new("/bin/true");
        nothing.confine_std(&mut command);
        let error = command.status().unwrap_err();
        assert_eq!(error.raw_os_error(), Some(nix::libc::EACCES));
    }

    /// The thread form: a child made inside `run_confined`, by a command that
    /// carries no `pre_exec`, is in the domain; the calling thread is not.
    #[test]
    fn a_child_of_a_confined_thread_inherits_the_domain() {
        if kernel_abi().unwrap_or(0) < MIN_ABI {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (granted, outside) = (root.join("granted"), root.join("outside"));
        for path in [&granted, &outside] {
            std::fs::create_dir_all(path).unwrap();
        }
        let mut rules = system_rules();
        rules.push(rule(&granted, true, false, WriteRights::All));
        let fence = LandlockFence::from_rules(&rules).unwrap();
        let touch = |path: std::path::PathBuf| {
            Command::new("/bin/sh")
                .arg("-c")
                .arg(r#": > "$1""#)
                .arg("probe")
                .arg(path)
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap()
                .success()
        };
        let (inside, escaped) = fence
            .run_confined(|| (touch(granted.join("made")), touch(outside.join("made"))))
            .unwrap();
        assert!(
            inside,
            "a write under the rule, from a confined thread's child"
        );
        assert!(
            !escaped,
            "a write where no rule is, from a confined thread's child"
        );
        assert!(!outside.join("made").exists());
        // The caller's thread was never confined.
        assert!(touch(outside.join("after")));
    }

    /// The arm that fails closed needs no ruleset at all.
    #[test]
    fn a_refused_command_does_not_start() {
        let mut command = Command::new("/bin/true");
        refuse_std(&mut command);
        let error = command.status().unwrap_err();
        assert_eq!(error.raw_os_error(), Some(nix::libc::EACCES));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::grant_tests::{grant, sh, system};
    use super::*;
    use rsi_common::worker_fs_isolation::FsGrant;
    use std::path::Path;
    use std::process::Command;

    /// A rule the kernel refuses (a file grant with directory rights is
    /// masked, so this proves files work) and a ruleset on a missing path.
    #[test]
    fn file_grants_carry_only_file_rights() {
        if kernel_abi().unwrap_or(0) < MIN_ABI {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let file = root.join("state.json");
        std::fs::write(&file, "{}").unwrap();
        let mut grants = system();
        grants.push(grant(&file, FsAccess::Rw));
        let policy = SessionFsPolicy {
            grants,
            ..SessionFsPolicy::default()
        };
        let fence = LandlockFence::from_policy(&policy).unwrap();
        let status = sh(
            &fence,
            r#"echo '{"a":1}' > "$1" && ! touch "$2/sibling" 2>/dev/null"#,
            &[&file, &root],
        );
        assert!(status.success(), "{status}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{\"a\":1}\n");
        assert!(!root.join("sibling").exists());
    }

    /// The spawn fails when the in-child check fails, so nothing runs
    /// unfenced or unchecked.
    #[test]
    fn a_failing_in_child_check_fails_the_spawn() {
        if kernel_abi().unwrap_or(0) < MIN_ABI {
            return;
        }
        let policy = SessionFsPolicy {
            grants: system(),
            ..SessionFsPolicy::default()
        };
        let fence = LandlockFence::from_policy(&policy).unwrap();
        let mut command = Command::new("/bin/true");
        fence.confine_std_then(&mut command, || {
            Err(std::io::Error::from_raw_os_error(4242))
        });
        let error = command.status().unwrap_err();
        assert_eq!(error.raw_os_error(), Some(4242));
    }

    /// hub #6679: a non-system grant that resolves through a symlink (one
    /// planted after the policy was built) is refused, never followed.
    #[test]
    fn a_grant_redirected_by_a_symlink_is_refused() {
        if kernel_abi().unwrap_or(0) < MIN_ABI {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (sandbox, victim) = (root.join("sandbox"), root.join("victim"));
        std::fs::create_dir_all(&sandbox).unwrap();
        std::fs::create_dir_all(&victim).unwrap();
        std::os::unix::fs::symlink(&victim, sandbox.join(".rsi-tmp")).unwrap();
        let mut grants = system();
        grants.push(grant(&sandbox.join(".rsi-tmp"), FsAccess::Rw));
        let policy = SessionFsPolicy {
            grants,
            ..SessionFsPolicy::default()
        };
        match LandlockFence::from_policy(&policy) {
            Err(FenceError::Construction(detail)) => {
                assert!(detail.contains("must resolve to itself"), "{detail}");
            }
            other => panic!("expected a construction refusal, got {:?}", other.err()),
        }
    }

    fn socket_grant(path: &Path) -> rsi_common::worker_fs_isolation::SocketGrant {
        rsi_common::worker_fs_isolation::SocketGrant {
            path: path.to_path_buf(),
            source: "test".into(),
        }
    }

    const CONNECT_BASE: i32 = 0x5000;

    /// Run a closure in a fenced child between `fork` and `exec` and decode
    /// its flags from the spawn error: bit 0 granted socket connected, bit 1
    /// denied socket connected, bit 2 the denied connect failed `EACCES`, bit 3
    /// the tree's own socket (bind, listen, connect) worked.
    fn connect_flags(fence: &LandlockFence, granted: &Path, denied: &Path, own: &Path) -> i32 {
        use nix::libc;
        let addr = |path: &Path| {
            use std::os::unix::ffi::OsStrExt;
            let bytes = path.as_os_str().as_bytes();
            // SAFETY: an all-zero `sockaddr_un` is a valid value.
            let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
            addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
            for (slot, byte) in addr.sun_path.iter_mut().zip(bytes) {
                *slot = *byte as libc::c_char;
            }
            let len =
                (std::mem::size_of::<libc::sa_family_t>() + bytes.len() + 1) as libc::socklen_t;
            (addr, len)
        };
        let (granted, denied, own) = (addr(granted), addr(denied), addr(own));
        let mut command = Command::new("/bin/true");
        fence.confine_std_then(&mut command, move || {
            // SAFETY: raw socket calls on stack values.
            unsafe {
                let connect = |addr: &(libc::sockaddr_un, libc::socklen_t)| {
                    let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
                    let result = libc::connect(fd, std::ptr::from_ref(&addr.0).cast(), addr.1);
                    let errno = *libc::__errno_location();
                    libc::close(fd);
                    (result == 0, errno)
                };
                let mut flags = 0;
                if connect(&granted).0 {
                    flags |= 1;
                }
                let (denied_ok, errno) = connect(&denied);
                if denied_ok {
                    flags |= 2;
                } else if errno == libc::EACCES {
                    flags |= 4;
                }
                let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
                if libc::bind(fd, std::ptr::from_ref(&own.0).cast(), own.1) == 0
                    && libc::listen(fd, 1) == 0
                    && connect(&own).0
                {
                    flags |= 8;
                }
                libc::close(fd);
                Err(std::io::Error::from_raw_os_error(CONNECT_BASE | flags))
            }
        });
        command.status().unwrap_err().raw_os_error().unwrap() - CONNECT_BASE
    }

    /// hub #6636: on ABI 9 or newer a pathname socket created outside the
    /// domain is connectable only when the policy names it (`EACCES`
    /// otherwise), and a socket the tree creates itself always is; below ABI 9
    /// the connect is unmediated.
    #[test]
    fn a_fenced_child_connects_only_to_granted_sockets() {
        if kernel_abi().unwrap_or(0) < MIN_ABI {
            return;
        }
        let dir = tempfile::Builder::new()
            .prefix("rsi-wfs")
            .tempdir_in("/tmp")
            .or_else(|_| tempfile::tempdir())
            .unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (granted, denied, own) = (
            root.join("g.sock"),
            root.join("d.sock"),
            root.join("o.sock"),
        );
        let _listeners =
            [&granted, &denied].map(|path| std::os::unix::net::UnixListener::bind(path).unwrap());
        let mut grants = system();
        grants.push(grant(&root, FsAccess::Rw));
        let policy = SessionFsPolicy {
            grants,
            unix_sockets: vec![socket_grant(&granted)],
            ..SessionFsPolicy::default()
        };
        let fence = LandlockFence::from_policy(&policy).unwrap();
        let flags = connect_flags(&fence, &granted, &denied, &own);
        assert_eq!(flags & 1, 1, "the granted socket must connect ({flags})");
        assert_eq!(flags & 8, 8, "the tree's own socket must work ({flags})");
        if rsi_common::worker_fs_isolation::unix_connect_fenced(kernel_abi()) {
            assert_eq!(flags & 2, 0, "an unlisted socket connected ({flags})");
            assert_eq!(flags & 4, 4, "the denial must be EACCES ({flags})");
        } else {
            assert_eq!(flags & 2, 2, "below ABI 9 the connect is unmediated");
        }
    }

    /// The residual rule is the kernel's: a rule on a directory or file grant
    /// never carries a socket lookup, so a read-write grant over a directory
    /// holding a socket made by someone else does not make it connectable.
    #[test]
    fn a_directory_grant_does_not_make_foreign_sockets_connectable() {
        if !rsi_common::worker_fs_isolation::unix_connect_fenced(kernel_abi()) {
            return;
        }
        let dir = tempfile::Builder::new()
            .prefix("rsi-wfs")
            .tempdir_in("/tmp")
            .or_else(|_| tempfile::tempdir())
            .unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (foreign, own) = (root.join("f.sock"), root.join("o.sock"));
        let _listener = std::os::unix::net::UnixListener::bind(&foreign).unwrap();
        let mut grants = system();
        grants.push(grant(&root, FsAccess::Rw));
        let policy = SessionFsPolicy {
            grants,
            ..SessionFsPolicy::default()
        };
        let fence = LandlockFence::from_policy(&policy).unwrap();
        let flags = connect_flags(&fence, &foreign, &foreign, &own);
        assert_eq!(
            flags & 3,
            0,
            "a foreign socket under an rw grant connected ({flags})"
        );
        assert_eq!(flags & 8, 8);
    }

    /// hub #6636, the Issue's probe: `systemd-run --user` from inside the
    /// fence fails while the same command succeeds outside it and inside the
    /// same fence once the bus is granted (the positive controls, so the
    /// denial cannot be a missing tool or a missing grant).
    #[test]
    fn systemd_run_user_is_denied_inside_the_fence() {
        if !rsi_common::worker_fs_isolation::unix_connect_fenced(kernel_abi()) {
            return;
        }
        let Some(runtime) = rsi_common::identity::env_var_os("XDG_RUNTIME_DIR").map(PathBuf::from)
        else {
            return;
        };
        let bus = runtime.join("bus");
        if !bus.exists() {
            return;
        }
        let run = |fence: Option<&LandlockFence>| {
            let mut command = Command::new("systemd-run");
            command
                .args([
                    "--user",
                    "--collect",
                    "--wait",
                    "--pipe",
                    "--quiet",
                    "--",
                    "/bin/true",
                ])
                .env("XDG_RUNTIME_DIR", &runtime)
                .env(
                    "DBUS_SESSION_BUS_ADDRESS",
                    format!("unix:path={}", bus.display()),
                )
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            if let Some(fence) = fence {
                fence.confine_std(&mut command);
            }
            command.status().map(|status| status.success())
        };
        if !run(None).unwrap_or(false) {
            eprintln!("no working systemd --user here: skipping");
            return;
        }
        let mut grants = system();
        for path in ["/proc", "/sys", "/run/systemd"] {
            grants.push(FsGrant {
                source: SYSTEM_SOURCE.into(),
                ..grant(Path::new(path), FsAccess::Ro)
            });
        }
        let allowed = SessionFsPolicy {
            grants: grants.clone(),
            unix_sockets: vec![socket_grant(&bus)],
            ..SessionFsPolicy::default()
        };
        let control = LandlockFence::from_policy(&allowed).unwrap();
        if !run(Some(&control)).unwrap_or(false) {
            eprintln!("systemd-run needs more grants than this test gives it: skipping");
            return;
        }
        let denied = SessionFsPolicy {
            grants,
            ..SessionFsPolicy::default()
        };
        let fence = LandlockFence::from_policy(&denied).unwrap();
        assert!(
            !run(Some(&fence)).unwrap_or(false),
            "systemd-run --user started a unit from inside the fence"
        );
    }

    #[test]
    fn helper_copies_both_descriptors_even_when_the_slots_are_reversed() {
        use nix::libc;
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::process::CommandExt;
        let dir = tempfile::tempdir().unwrap();
        let source = std::fs::File::open(dir.path()).unwrap();
        let rule = std::fs::File::open("/dev/null").unwrap();
        let mut child = Command::new("/bin/sh");
        child
            .args([
                "-c",
                "test /proc/self/fd/200 -ef /dev/null && test /proc/self/fd/201 -ef \"$1\"",
                "probe",
            ])
            .arg(dir.path());
        // SAFETY: child-only descriptor copies. The source files are CLOEXEC.
        unsafe {
            child.pre_exec(move || {
                if libc::dup2(source.as_raw_fd(), HELPER_RULESET_FD) < 0
                    || libc::dup2(rule.as_raw_fd(), HELPER_TMP_FD) < 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                let tmp =
                    std::mem::ManuallyDrop::new(std::fs::File::from_raw_fd(HELPER_RULESET_FD));
                let ruleset = std::mem::ManuallyDrop::new(OwnedFd::from_raw_fd(HELPER_TMP_FD));
                linux::to_helper_fds(&ruleset, Some(&tmp))
            });
        }
        assert!(child.status().unwrap().success());
    }

    /// The test binary doubles as the exec helper's payload (see
    /// `the_exec_helper_installs_the_ruleset_after_the_launcher`): when the
    /// marker is set it execs the confined program on descriptor 200 and never
    /// returns; otherwise it is an ordinary, empty test.
    #[test]
    fn exec_helper_entry() {
        if rsi_common::identity::env_var_os("SEED_FENCE_TEST_OPEN_PTY").is_some() {
            let opened = mounts::tests::open_own_pty_slave_by_path();
            std::process::exit(opened.map_or_else(
                |error| {
                    eprintln!("opening the PTY slave by path failed: {error}");
                    98
                },
                |()| 0,
            ));
        }
        if rsi_common::identity::env_var_os("SEED_FENCE_TEST_HELPER").is_none() {
            return;
        }
        let payload = rsi_common::identity::env_var("SEED_FENCE_TEST_PAYLOAD").unwrap();
        let rights = rsi_common::identity::env_var("SEED_FENCE_TEST_DEVPTS")
            .ok()
            .and_then(|rights| rights.parse().ok());
        // #9025: libtest is multithreaded and `rsid`'s helper mode is not; a forked child is single-threaded.
        // SAFETY: the child only confines itself and execs, then leaves with `_exit`.
        let child = unsafe { nix::libc::fork() };
        if child == 0 {
            let error = exec_confined(
                HELPER_RULESET_FD,
                rights,
                false,
                std::ffi::OsStr::new("/bin/sh"),
                &["-c".into(), payload.into(), "probe".into()],
            );
            eprintln!("exec_confined failed: {error}");
            // SAFETY: ends the forked child without running the parent's exit handlers.
            unsafe { nix::libc::_exit(99) };
        }
        let mut status = 0;
        // SAFETY: waits for the child forked above into an owned integer.
        let waited = unsafe { nix::libc::waitpid(child, &mut status, 0) };
        assert_eq!(waited, child, "{}", std::io::Error::last_os_error());
        std::process::exit(if nix::libc::WIFEXITED(status) {
            nix::libc::WEXITSTATUS(status)
        } else {
            97
        });
    }

    /// hub #6636: the launch path end to end. A launcher that stands in for
    /// `systemd-run --scope` runs unfenced; the helper it execs installs the
    /// ruleset from the inherited descriptor, closes it, and execs the payload,
    /// which is then confined. The payload reads a granted file, cannot read an
    /// outside file and no longer holds the ruleset descriptor.
    #[test]
    fn the_exec_helper_installs_the_ruleset_after_the_launcher() {
        use std::os::unix::fs::PermissionsExt;
        if kernel_abi().unwrap_or(0) < MIN_ABI {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (inside, outside) = (root.join("inside"), root.join("outside"));
        for path in [&inside, &outside] {
            std::fs::create_dir_all(path).unwrap();
        }
        std::fs::write(inside.join("file"), "in\n").unwrap();
        std::fs::write(outside.join("secret"), "secret\n").unwrap();
        // Usage: `<script> --worker-fence-exec 200 [--private-devpts <rights>] -- <program> <args>...`
        let test_binary = std::env::current_exe().unwrap();
        let helper = root.join("helper.sh");
        std::fs::write(
            &helper,
            format!(
                "#!/bin/sh\n[ \"$1\" = {HELPER_FLAG} ] && [ \"$2\" = 200 ] || exit 3\n[ -z \"$SEED_FENCE_TEST_RSID\" ] || exec \"$SEED_FENCE_TEST_RSID\" \"$@\"\nshift 2\nrights=\nif [ \"$1\" = {HELPER_DEVPTS_FLAG} ]; then rights=$2; shift 2; fi\n[ \"$1\" = -- ] || exit 3\nshift\nexport SEED_FENCE_TEST_HELPER=1 SEED_FENCE_TEST_DEVPTS=\"$rights\" SEED_FENCE_TEST_PAYLOAD=\"$3\"\nexec '{}' --exact landlock::tests::exec_helper_entry --nocapture --test-threads=1\n",
                test_binary.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        // #9025: production passes a `/proc/<daemon>` link, which a launcher in another user namespace cannot follow.
        let helper_link = std::path::PathBuf::from(format!(
            "/proc/{}/root{}",
            std::process::id(),
            helper.display()
        ));
        let mut grants = system();
        grants.push(grant(&inside, FsAccess::Rw));
        grants.push(FsGrant {
            source: SYSTEM_SOURCE.into(),
            ..grant(Path::new("/dev/ptmx"), FsAccess::Rw)
        });
        // #9025: the payload execs this binary again to open a PTY slave by path.
        grants.push(grant(test_binary.parent().unwrap(), FsAccess::Ro));
        let policy = SessionFsPolicy {
            grants,
            ..SessionFsPolicy::default()
        };
        let mut fence = LandlockFence::from_policy(&policy).unwrap();
        // #9025: the helper's private `/dev/pts` is listed, then a slave in it is opened by path.
        let pty = if fence.isolate_devpts().is_ok() {
            format!(
                "[ \"$(ls /dev/pts)\" = ptmx ] && SEED_FENCE_TEST_OPEN_PTY=1 '{}' --exact landlock::tests::exec_helper_entry --test-threads=1 && ",
                test_binary.display()
            )
        } else {
            eprintln!("skipped the PTY check: this host refuses a private devpts");
            String::new()
        };
        let payload = format!(
            "{pty}cat '{}' >/dev/null && ! cat '{}' 2>/dev/null && [ ! -e /proc/self/fd/200 ] && echo ok > '{}'",
            inside.join("file").display(),
            outside.join("secret").display(),
            inside.join("result").display()
        );
        // The stand-in launcher skips its own options up to `--` and execs the
        // rest, as `systemd-run --scope` does; the second launcher is the real
        // `systemd-run --user --scope` when this host has a user manager, which
        // proves the descriptor survives it and the scope is made unfenced.
        let mut standin = Command::new("/bin/sh");
        standin.args([
            "-c",
            "while [ \"$1\" != -- ]; do shift; done; shift; exec \"$@\"",
            "launcher",
            "--",
        ]);
        let mut launchers = vec![standin];
        let mut real = Command::new("systemd-run");
        real.args(["--user", "--scope", "--quiet", "--collect", "--"]);
        if Command::new("systemd-run")
            .args([
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                "--",
                "/bin/true",
            ])
            .stdin(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
        {
            launchers.push(real);
        }
        for mut launcher in launchers {
            let _ = std::fs::remove_file(inside.join("result"));
            launcher.arg("/bin/sh").arg("-c").arg(&payload);
            let mut confined = fence.confine_scoped(&launcher, &helper_link).unwrap();
            let status = confined.status().unwrap();
            assert!(status.success(), "{:?}: {status}", launcher.get_program());
            assert_eq!(
                std::fs::read_to_string(inside.join("result")).unwrap(),
                "ok\n"
            );
        }
    }

    /// The launcher rebuild is exact: the helper goes right after the first
    /// `--`, everything else (options, program, args, cwd, env) is unchanged,
    /// and a launch without `--` is refused.
    #[test]
    fn confine_scoped_inserts_the_helper_after_the_separator() {
        if kernel_abi().unwrap_or(0) < MIN_ABI {
            return;
        }
        let policy = SessionFsPolicy {
            grants: system(),
            ..SessionFsPolicy::default()
        };
        let fence = LandlockFence::from_policy(&policy).unwrap();
        let mut scoped = Command::new("/usr/bin/systemd-run");
        scoped
            .args([
                "--user",
                "--scope",
                "--unit=u.scope",
                "--",
                "/bin/claude",
                "-p",
                "--",
                "${HOME}",
            ])
            .env("A", "1")
            .env_remove("B")
            .current_dir("/tmp");
        let rebuilt = fence
            .confine_scoped(&scoped, Path::new("/proc/1/exe"))
            .unwrap();
        let args: Vec<_> = rebuilt
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "--user",
                "--scope",
                "--unit=u.scope",
                "--",
                "/proc/1/exe",
                "--worker-fence-exec",
                "200",
                "--",
                "/bin/claude",
                "-p",
                "--",
                "${HOME}"
            ]
        );
        assert_eq!(rebuilt.get_program(), "/usr/bin/systemd-run");
        assert_eq!(rebuilt.get_current_dir(), Some(Path::new("/tmp")));
        let envs: Vec<_> = rebuilt.get_envs().collect();
        assert_eq!(envs.len(), 2);
        let unscoped = Command::new("/bin/claude");
        assert!(matches!(
            fence.confine_scoped(&unscoped, Path::new("/proc/1/exe")),
            Err(FenceError::Construction(_))
        ));
    }
}
