// #1611: the macOS Seatbelt applier of a SessionFsPolicy, the Landlock fence's macOS counterpart.

use std::collections::VecDeque;
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::ptr;
use std::time::{Duration, Instant};

use nix::fcntl::AtFlags;
use nix::libc;
use nix::sys::stat::fstatat;
use rsi_common::worker_fs_isolation::{
    FsGrant, NeverGrantRule, SessionFsPolicy, SocketGrant, is_lexically_normal,
};

pub use crate::landlock::FenceError;
use crate::sbpl::{self, ExecRule, Protected};

unsafe extern "C" {
    fn sandbox_check(
        pid: libc::pid_t,
        operation: *const libc::c_char,
        filter_type: libc::c_int,
        ...
    ) -> libc::c_int;
}

#[must_use]
pub fn already_confined() -> bool {
    // SAFETY: a read-only query of this process's own sandbox state; no operation name or filter argument is passed.
    unsafe { sandbox_check(libc::getpid(), ptr::null(), 0) != 0 }
}

// #1611: the kernel refuses sandbox_apply in a process that already runs under a non-trivial profile, so a fence is only available outside one.
#[must_use]
pub fn available() -> bool {
    !already_confined()
}

// #9791: a sweep that still finds processes after this long gives up and says so.
const REAP_DEADLINE: Duration = Duration::from_secs(5);

/// #9791: SIGKILL every process confined to the goal check that runs the
/// committed files in `source`, and return whether none is left.
///
/// A process group does not hold a check's children: one may leave it, or its
/// session. None can leave the sandbox it inherited, so membership is read from
/// that: sandboxed, may read `source`, may not read its parent. No other
/// profile grants that one directory and not the directory around it. `source`
/// must be an existing canonical directory the check cannot remove or rename.
#[must_use]
pub fn kill_confined_to(source: &Path) -> bool {
    let (Some(Ok(inside)), Some(Ok(outside))) = (
        Some(CString::new(source.as_os_str().as_bytes())),
        source
            .parent()
            .map(|parent| CString::new(parent.as_os_str().as_bytes())),
    ) else {
        return false;
    };
    // The kernel answers "denied" for a path that is not there.
    if !source.is_dir() {
        return false;
    }
    let deadline = Instant::now() + REAP_DEADLINE;
    // Two empty passes: a child born while one pass lists is seen by the next.
    let mut empty_passes = 0;
    while empty_passes < 2 {
        let Some(pids) = all_pids() else {
            return false;
        };
        empty_passes += 1;
        for pid in pids {
            // SAFETY: getpid has no preconditions.
            if pid > 1
                && pid != unsafe { libc::getpid() }
                && sandboxed(pid)
                && may_read(pid, &inside)
                && !may_read(pid, &outside)
            {
                empty_passes = 0;
                // SAFETY: pid is positive, so this signals that one process.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
        if Instant::now() > deadline {
            return false;
        }
    }
    true
}

fn all_pids() -> Option<Vec<libc::pid_t>> {
    // SAFETY: a null buffer asks only for the number of processes.
    let count = unsafe { libc::proc_listallpids(ptr::null_mut(), 0) };
    let mut pids = vec![0; usize::try_from(count).ok()?.checked_mul(2)?];
    let bytes = libc::c_int::try_from(std::mem::size_of_val(pids.as_slice())).ok()?;
    // SAFETY: the buffer is writable for exactly the byte length passed.
    let filled = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    let filled = usize::try_from(filled).ok().filter(|n| *n > 0)?;
    // A full buffer may be a truncated list.
    if filled >= pids.len() {
        return None;
    }
    pids.truncate(filled);
    Some(pids)
}

fn sandboxed(pid: libc::pid_t) -> bool {
    // SAFETY: a read-only query; no operation name or filter argument is passed.
    unsafe { sandbox_check(pid, ptr::null(), 0) == 1 }
}

fn may_read(pid: libc::pid_t, path: &CStr) -> bool {
    const FILTER_PATH: libc::c_int = 1;
    const NO_REPORT: libc::c_int = 0x4000_0000;
    // SAFETY: a read-only query with a static operation name and, for the path
    // filter, one NUL-terminated path that outlives the call.
    unsafe {
        sandbox_check(
            pid,
            c"file-read-data".as_ptr(),
            FILTER_PATH | NO_REPORT,
            path.as_ptr(),
        ) == 0
    }
}

pub struct SeatbeltFence {
    profile: CString,
    missing: Vec<PathBuf>,
    residuals: Vec<String>,
}

impl SeatbeltFence {
    /// #9791: the same profile without its fork deny, for goal checks only.
    /// Fails closed unless the profile carries exactly that one rule.
    pub(crate) fn allowing_fork(mut self) -> Result<Self, FenceError> {
        const DENY_FORK: &str = "(deny process-fork)\n";
        let malformed = || FenceError::Construction("expected one fork deny in the profile".into());
        let text = self.profile.to_str().map_err(|_| malformed())?;
        if text.matches(DENY_FORK).count() != 1 {
            return Err(malformed());
        }
        self.profile = CString::new(text.replacen(DENY_FORK, "", 1)).map_err(|_| malformed())?;
        Ok(self)
    }

    #[allow(clippy::missing_errors_doc)]
    pub fn from_policy(
        policy: &SessionFsPolicy,
        protected: &Protected,
    ) -> Result<Self, FenceError> {
        Self::compose(policy, protected, None, false)
    }

    // #1611: nesting is refused, so a hardened git's exec allowlist (#1608) joins the one session profile instead of a second sandbox_init.
    #[allow(clippy::missing_errors_doc)]
    pub fn compose(
        policy: &SessionFsPolicy,
        protected: &Protected,
        exec_allowlist: Option<&[PathBuf]>,
        hardened_git: bool,
    ) -> Result<Self, FenceError> {
        Self::compose_with_literal_read_dirs(policy, protected, exec_allowlist, hardened_git, &[])
    }

    // #1625: macOS getcwd(3) opens the working directory with O_RDONLY, requiring file-read-data on exact literal dirs without exposing any working-tree files.
    #[allow(clippy::missing_errors_doc)]
    pub(crate) fn compose_with_literal_read_dirs(
        policy: &SessionFsPolicy,
        protected: &Protected,
        exec_allowlist: Option<&[PathBuf]>,
        hardened_git: bool,
        literal_read_dirs: &[PathBuf],
    ) -> Result<Self, FenceError> {
        let mut missing = Vec::new();
        let mut grants = Vec::new();
        for grant in &policy.grants {
            match bound(&grant.path)? {
                Some((path, _)) => grants.push(FsGrant {
                    path,
                    ..grant.clone()
                }),
                None => missing.push(grant.path.clone()),
            }
        }
        let mut unix_sockets = Vec::new();
        for socket in &policy.unix_sockets {
            match bound(&socket.path)? {
                Some((path, _)) => unix_sockets.push(SocketGrant {
                    path,
                    ..socket.clone()
                }),
                None => missing.push(socket.path.clone()),
            }
        }
        let exec = exec_allowlist
            .map(|paths| -> Result<Vec<ExecRule>, FenceError> {
                let mut rules = Vec::new();
                for path in paths {
                    match bound(path)? {
                        Some((path, subtree)) => rules.push(ExecRule { path, subtree }),
                        None => missing.push(path.clone()),
                    }
                }
                Ok(rules)
            })
            .transpose()?;
        let mut literal_dirs = Vec::new();
        for dir in literal_read_dirs {
            let real = validate_literal_read_dir(dir)?;
            if !literal_dirs.contains(&real) {
                literal_dirs.push(real);
            }
        }
        let canonical = SessionFsPolicy {
            grants,
            unix_sockets,
            refused: policy.refused.clone(),
            residuals: policy.residuals.clone(),
        };
        let protected = canonical_protected(protected)?;
        for dir in &literal_dirs {
            if let Some(rule) = protected
                .deny
                .iter()
                .find(|rule| literal_dir_overlaps_protected(dir, rule))
            {
                return Err(FenceError::Construction(format!(
                    "literal read dir {} overlaps protected rule {}",
                    dir.display(),
                    rule.describe()
                )));
            }
        }
        let mut text = sbpl::render(&canonical, &protected, exec.as_deref(), hardened_git)
            .map_err(FenceError::Construction)?;
        if !literal_dirs.is_empty() {
            const UNIX_DENY: &str = "(deny network-outbound (remote unix-socket))\n";
            let insert_at = text.find(UNIX_DENY).ok_or_else(|| {
                FenceError::Construction("rendered profile missing unix-socket deny anchor".into())
            })?;
            let mut extra = String::new();
            for dir in &literal_dirs {
                let quoted = quote_literal_dir(dir)?;
                extra.push_str("(allow file-read-data (literal ");
                extra.push_str(&quoted);
                extra.push_str("))\n");
            }
            text.insert_str(insert_at, &extra);
        }
        let profile = CString::new(text).map_err(|error| {
            FenceError::Construction(format!("the profile is invalid: {error}"))
        })?;
        Ok(Self {
            profile,
            missing,
            residuals: sbpl::residuals(policy),
        })
    }

    #[must_use]
    pub fn missing(&self) -> &[PathBuf] {
        &self.missing
    }

    #[must_use]
    pub fn residuals(&self) -> &[String] {
        &self.residuals
    }

    #[must_use]
    pub fn profile(&self) -> &CStr {
        &self.profile
    }

    // #1616: let Command install the caller's environment and run all hooks before exec.
    #[must_use]
    pub fn command(&self, program: impl AsRef<OsStr>) -> Command {
        use std::os::unix::process::CommandExt;
        let mut command = Command::new("/usr/bin/sandbox-exec");
        command
            .arg("-p")
            .arg(OsStr::from_bytes(self.profile.to_bytes()))
            .arg("--")
            .arg(program);
        let nested = already_confined();
        // SAFETY: the child only checks a captured boolean and returns a raw errno.
        unsafe {
            command.pre_exec(move || {
                if nested {
                    return Err(io::Error::from_raw_os_error(libc::EPERM));
                }
                Ok(())
            });
        }
        command
    }

    #[must_use]
    pub fn tokio_command(&self, program: impl AsRef<OsStr>) -> tokio::process::Command {
        self.command(program).into()
    }
}

enum Purpose {
    Grant,
    Protect,
    Exception,
}

struct Resolution {
    path: PathBuf,
    directory: Option<bool>,
    aliases: Vec<PathBuf>,
}

fn resolve(path: &Path, purpose: Purpose) -> Result<Resolution, FenceError> {
    if !path.to_str().is_some_and(is_lexically_normal) {
        return Err(FenceError::Construction(format!(
            "expected an absolute, normalized path: {}",
            path.display()
        )));
    }
    walk(path, purpose).map_err(|error| {
        FenceError::Construction(format!("cannot resolve {}: {error}", path.display()))
    })
}

fn components(path: &Path) -> impl DoubleEndedIterator<Item = OsString> + '_ {
    path.components().map(|part| part.as_os_str().to_owned())
}

fn open_component(parent: &File, name: &OsStr) -> io::Result<File> {
    let name = CString::new(name.as_bytes())?;
    // SAFETY: name is a single NUL-terminated component. O_SYMLINK opens the link itself, without traversing it.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_CLOEXEC | libc::O_EVTONLY | libc::O_SYMLINK,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new descriptor whose ownership transfers to File.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn read_link(link: &File) -> io::Result<PathBuf> {
    let mut bytes = vec![0u8; libc::PATH_MAX as usize];
    // SAFETY: the buffer is writable for its entire length and the descriptor pins the inspected symlink.
    let count =
        unsafe { libc::freadlink(link.as_raw_fd(), bytes.as_mut_ptr().cast(), bytes.len()) };
    if count < 0 {
        return Err(io::Error::last_os_error());
    }
    if count as usize == bytes.len() {
        return Err(io::Error::from_raw_os_error(libc::ENAMETOOLONG));
    }
    bytes.truncate(count as usize);
    Ok(PathBuf::from(OsString::from_vec(bytes)))
}

// #1616: unresolved symlink tails may still contain dot components when lookup stops or records an alias.
fn with_tail(mut path: PathBuf, pending: &VecDeque<OsString>) -> PathBuf {
    for name in pending {
        if name == ".." {
            path.pop();
        } else if name != "." {
            path.push(name);
        }
    }
    path
}

fn walk(path: &Path, purpose: Purpose) -> io::Result<Resolution> {
    let mut pending: VecDeque<_> = components(path).collect();
    let mut dirs = vec![File::open("/")?];
    let mut resolved = PathBuf::from("/");
    let mut aliases = Vec::new();
    let mut hops = 0;
    while let Some(name) = pending.pop_front() {
        if name == "/" {
            dirs.truncate(1);
            resolved = PathBuf::from("/");
            continue;
        }
        if name == "." {
            continue;
        }
        if name == ".." {
            if resolved.pop() {
                dirs.pop();
            }
            continue;
        }
        let parent = dirs.last().expect("root remains pinned");
        let stat = match fstatat(parent, name.as_os_str(), AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(nix::errno::Errno::ENOENT) => {
                return Ok(Resolution {
                    path: with_tail(resolved.join(name), &pending),
                    directory: None,
                    aliases,
                });
            }
            Err(error) => return Err(error.into()),
        };
        let kind = stat.st_mode & libc::S_IFMT;
        if kind != libc::S_IFLNK && pending.is_empty() {
            resolved.push(name);
            return Ok(Resolution {
                path: resolved,
                directory: Some(kind == libc::S_IFDIR),
                aliases,
            });
        }
        if kind != libc::S_IFLNK && kind != libc::S_IFDIR {
            return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
        }
        let entry = open_component(parent, &name)?;
        let meta = entry.metadata()?;
        if meta.dev() != stat.st_dev as u64 || meta.ino() != stat.st_ino {
            return Err(io::Error::from_raw_os_error(libc::ESTALE));
        }
        if meta.is_dir() {
            resolved.push(name);
            dirs.push(entry);
            continue;
        }
        if !meta.is_symlink() || hops >= 32 {
            return Err(io::Error::from_raw_os_error(libc::ELOOP));
        }
        hops += 1;
        if meta.uid() != 0 {
            match purpose {
                Purpose::Grant => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "symlink not owned by root",
                    ));
                }
                Purpose::Exception => {
                    // #1614: a user-controlled exception could redirect the grant outside the deny.
                    return Ok(Resolution {
                        path: resolved.join(name),
                        directory: None,
                        aliases,
                    });
                }
                Purpose::Protect => {
                    aliases.push(with_tail(resolved.join(&name), &pending));
                }
            }
        }
        for part in components(&read_link(&entry)?).rev() {
            pending.push_front(part);
        }
    }
    Ok(Resolution {
        path: resolved,
        directory: Some(true),
        aliases,
    })
}

fn bound(path: &Path) -> Result<Option<(PathBuf, bool)>, FenceError> {
    let resolved = resolve(path, Purpose::Grant)?;
    Ok(resolved.directory.map(|dir| (resolved.path, dir)))
}

// #1629: fail closed unless dir is an existing, non-symlink, canonical directory.
pub(crate) fn validate_literal_read_dir(dir: &Path) -> Result<PathBuf, FenceError> {
    if !dir.to_str().is_some_and(is_lexically_normal) {
        return Err(FenceError::Construction(format!(
            "expected an absolute, normalized literal read dir: {}",
            dir.display()
        )));
    }
    let meta = std::fs::symlink_metadata(dir).map_err(|error| {
        FenceError::Construction(format!(
            "cannot inspect literal read dir {}: {error}",
            dir.display()
        ))
    })?;
    let file_type = meta.file_type();
    if !file_type.is_dir() || file_type.is_symlink() {
        return Err(FenceError::Construction(format!(
            "literal read dir is not a real directory: {}",
            dir.display()
        )));
    }
    let real = std::fs::canonicalize(dir).map_err(|error| {
        FenceError::Construction(format!(
            "cannot canonicalize literal read dir {}: {error}",
            dir.display()
        ))
    })?;
    if real != *dir || real.as_os_str() != dir.as_os_str() {
        return Err(FenceError::Construction(format!(
            "literal read dir {} resolves to {}; a literal read dir must resolve to itself",
            dir.display(),
            real.display()
        )));
    }
    Ok(real)
}

fn os_eq_ci(a: &OsStr, b: &OsStr) -> bool {
    if a == b {
        return true;
    }
    match (a.to_str(), b.to_str()) {
        (Some(a), Some(b)) => a.to_lowercase() == b.to_lowercase(),
        _ => false,
    }
}

fn strip_prefix_ci<'a>(path: &'a Path, base: &Path) -> Option<Vec<&'a OsStr>> {
    let mut path_parts = path.components();
    for base_part in base.components() {
        let candidate = path_parts.next()?;
        match (candidate, base_part) {
            (Component::RootDir, Component::RootDir) => {}
            (Component::Normal(a), Component::Normal(b)) if os_eq_ci(a, b) => {}
            _ => return None,
        }
    }
    let mut rest = Vec::new();
    for part in path_parts {
        match part {
            Component::Normal(name) => rest.push(name),
            _ => return None,
        }
    }
    Some(rest)
}

// #1629: reject literal file-read-data grants that overlap a Protected deny because narrower file-read-data outranks wildcard file-read* denies in SBPL.
fn literal_dir_overlaps_protected(dir: &Path, rule: &NeverGrantRule) -> bool {
    match rule {
        NeverGrantRule::Exact(path) => {
            strip_prefix_ci(dir, path).is_some_and(|rest| rest.is_empty())
        }
        NeverGrantRule::Subtree { path, except } => {
            strip_prefix_ci(dir, path).is_some() && !except.iter().any(|kept| dir.starts_with(kept))
        }
        NeverGrantRule::NamePrefix {
            dir: parent,
            prefix,
        } => {
            let prefix_lower = prefix.to_lowercase();
            strip_prefix_ci(dir, parent)
                .and_then(|rest| rest.first().copied())
                .and_then(OsStr::to_str)
                .is_some_and(|name| name.to_lowercase().starts_with(&prefix_lower))
        }
        NeverGrantRule::NameContains {
            dir: parent,
            needle,
        } => {
            let needle_lower = needle.to_lowercase();
            strip_prefix_ci(dir, parent)
                .and_then(|rest| rest.first().copied())
                .and_then(OsStr::to_str)
                .is_some_and(|name| name.to_lowercase().contains(&needle_lower))
        }
    }
}

// #1625: quote a normalized directory path for SBPL literal emission, rejecting control characters.
fn quote_literal_dir(path: &Path) -> Result<String, FenceError> {
    let text = path
        .to_str()
        .filter(|text| !text.chars().any(char::is_control))
        .ok_or_else(|| {
            FenceError::Construction(format!("a Seatbelt profile cannot name {}", path.display()))
        })?;
    if !is_lexically_normal(text) {
        return Err(FenceError::Construction(format!(
            "a Seatbelt profile needs an absolute, normalized path: {text}"
        )));
    }
    Ok(format!(
        "\"{}\"",
        text.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

fn protected_paths(path: &Path) -> Result<Vec<PathBuf>, FenceError> {
    let mut resolved = resolve(path, Purpose::Protect)?;
    resolved.aliases.push(resolved.path);
    Ok(resolved.aliases)
}

fn canonical_protected(protected: &Protected) -> Result<Protected, FenceError> {
    let mut result = Protected::default();
    for rule in &protected.deny {
        match rule {
            NeverGrantRule::Subtree { path, except } => {
                let mut kept = Vec::new();
                for item in except {
                    let entry = resolve(item, Purpose::Exception)?;
                    if entry.directory.is_some() {
                        kept.push(entry.path);
                    }
                }
                for path in protected_paths(path)? {
                    let except = kept
                        .iter()
                        .filter(|item| item.starts_with(&path) && **item != path)
                        .cloned()
                        .collect();
                    result.deny.push(NeverGrantRule::Subtree { path, except });
                }
            }
            NeverGrantRule::Exact(path) => {
                result.deny.extend(
                    protected_paths(path)?
                        .into_iter()
                        .map(NeverGrantRule::Exact),
                );
            }
            NeverGrantRule::NamePrefix { dir, prefix } => {
                for dir in protected_paths(dir)? {
                    result.deny.push(NeverGrantRule::NamePrefix { dir, prefix });
                }
            }
            NeverGrantRule::NameContains { dir, needle } => {
                for dir in protected_paths(dir)? {
                    result
                        .deny
                        .push(NeverGrantRule::NameContains { dir, needle });
                }
            }
        }
    }
    for path in &protected.read_only {
        result.read_only.extend(protected_paths(path)?);
    }
    Ok(result)
}

// #1654: write confined-skip markers straight to stderr so libtest output capture never hides them in job logs.
#[cfg(test)]
pub(crate) fn emit_seatbelt_skip(test_name: &str, reason: &str) {
    use std::io::Write as _;
    let _ = writeln!(std::io::stderr(), "seatbelt-skip: {test_name} {reason}");
}

#[cfg(test)]
#[path = "seatbelt_tests.rs"]
mod tests;
