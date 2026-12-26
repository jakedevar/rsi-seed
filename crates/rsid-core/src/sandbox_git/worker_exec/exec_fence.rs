// #8573: a key named after a worker-chosen driver or remote cannot be pinned by name, so git is bounded by what it may run.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::Command;
use std::time::Instant;

// #8573: these start ssh, credential helpers and `upload-pack` through a shell, so an exec allowlist cannot bound them.
const TRANSPORT_SUBCOMMANDS: &[&str] = &[
    "clone",
    "credential",
    "fetch",
    "fetch-pack",
    "ls-remote",
    "pull",
    "push",
    "receive-pack",
    "remote",
    "send-pack",
    "submodule",
    "upload-pack",
];

const DEFAULT_PROTOCOLS: &[&str] = &["file", "git", "http", "https", "ssh"];

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) struct Operation<'a> {
    pub program: &'a OsStr,
    pub args: Vec<&'a OsStr>,
    pub env: BTreeMap<OsString, OsString>,
    pub trusted: &'a [(String, String)],
    pub system_config: Option<&'a Path>,
    pub deadline: Instant,
}

// #8573: the half of a disarm that lives on the spawned process rather than in its environment pins.
#[derive(Debug, Default)]
pub struct WorkerExecGuard {
    protocols: Option<String>,
    // #1657: config snapshot verified in pre_exec off Linux when the running git lacks an event-wide hook disable switch.
    #[cfg(all(unix, not(target_os = "linux")))]
    config_snapshot: Option<ConfigSnapshot>,
    #[cfg(target_os = "linux")]
    pins: Option<String>,
    #[cfg(target_os = "linux")]
    allowed: Vec<std::path::PathBuf>,
}

impl WorkerExecGuard {
    // #1657: attach a probe-time config snapshot so pre_exec refuses git if untrusted config drifted after the probe.
    #[cfg(all(unix, not(target_os = "linux")))]
    pub(super) fn set_config_snapshot(&mut self, snapshot: ConfigSnapshot) {
        self.config_snapshot = Some(snapshot);
    }

    /// # Errors
    /// The guard cannot be installed on a kernel that supports it; `command` must then not run.
    pub fn confine(&self, command: &mut Command) -> Result<(), String> {
        if let Some(protocols) = &self.protocols {
            command.env("GIT_ALLOW_PROTOCOL", protocols);
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        if let Some(snapshot) = &self.config_snapshot {
            config_snapshot::confine_config_snapshot(command, snapshot);
        }
        #[cfg(target_os = "linux")]
        {
            if let Some(pins) = &self.pins {
                linux::pin_first_read_config(command, pins)?;
            }
            linux::confine_exec(command, &self.allowed)?;
        }
        Ok(())
    }
}

#[cfg(all(unix, test))]
pub(super) use config_snapshot::confine_config_snapshot;
#[cfg(all(unix, any(not(target_os = "linux"), test)))]
pub(super) use config_snapshot::{ConfigSnapshot, snapshot_dir, snapshot_file};
#[cfg(all(unix, not(target_os = "linux")))]
pub(super) use config_snapshot::{MAX_SNAPSHOT_FILES, PinnedDir, PinnedFile};

fn last_trusted<'a>(trusted: &'a [(String, String)], name: &str) -> Option<&'a str> {
    trusted
        .iter()
        .rev()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

// #8573: git's own protocol allowlist outranks every config scope and refuses a `remote.<n>.vcs` helper by name.
fn allowed_protocols(trusted: &[(String, String)]) -> String {
    let mut names: Vec<&str> = DEFAULT_PROTOCOLS.to_vec();
    names.extend(trusted.iter().filter_map(|(key, _)| {
        key.strip_prefix("protocol.")
            .and_then(|rest| rest.strip_suffix(".allow"))
    }));
    names.sort_unstable();
    names.dedup();
    names.retain(|name| {
        let policy = format!("protocol.{name}.allow");
        last_trusted(trusted, &policy) != Some("never")
    });
    names.join(":")
}

/// # Errors
/// The operation is a work-tree one and git's own program layout cannot be read in time.
pub(super) fn plan(operation: &Operation<'_>) -> Result<WorkerExecGuard, String> {
    let mut guard = WorkerExecGuard::default();
    let transport = operation
        .args
        .first()
        .and_then(|arg| arg.to_str())
        .is_some_and(|subcommand| TRANSPORT_SUBCOMMANDS.contains(&subcommand));
    if transport {
        if !operation.env.contains_key(OsStr::new("GIT_ALLOW_PROTOCOL")) {
            guard.protocols = Some(allowed_protocols(operation.trusted));
        }
        #[cfg(target_os = "linux")]
        {
            guard.pins = Some(linux::remote_pins(operation));
        }
    } else {
        #[cfg(target_os = "linux")]
        {
            guard.allowed = linux::allowlist(operation)?;
        }
    }
    Ok(guard)
}

// #8573: a command disarmed twice must not hand the probe the first pass's pin descriptor, which it does not inherit.
pub(super) fn drop_stale_pins(command: &mut Command) {
    let stale = command.get_envs().any(|(key, value)| {
        key == "GIT_CONFIG_SYSTEM"
            && value
                .and_then(OsStr::to_str)
                .is_some_and(|path| path.starts_with("/proc/self/fd/"))
    });
    if stale {
        command.env_remove("GIT_CONFIG_SYSTEM");
    }
}

// #1657: snapshot untrusted git config files at probe time and fail closed in pre_exec if any file changed before exec.
#[cfg(all(unix, any(not(target_os = "linux"), test)))]
mod config_snapshot {
    use nix::libc;
    use nix::sys::stat::{fstat, lstat};
    use std::ffi::CString;
    use std::io::Read as _;
    use std::os::fd::AsFd as _;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::os::unix::process::CommandExt as _;
    use std::path::Path;
    use std::process::Command;

    #[cfg(not(target_os = "linux"))]
    pub(in super::super) const MAX_SNAPSHOT_FILES: usize = 64;
    const MAX_SNAPSHOT_FILE_BYTES: usize = 1024 * 1024;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(in super::super) struct ConfigSnapshot {
        pub dirs: Vec<PinnedDir>,
        pub files: Vec<PinnedFile>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(in super::super) struct PinnedDir {
        path: CString,
        dev: libc::dev_t,
        ino: libc::ino_t,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(in super::super) struct PinnedFile {
        path: CString,
        state: PinnedFileState,
    }

    impl PinnedFile {
        pub(in super::super) const fn is_missing(&self) -> bool {
            matches!(self.state, PinnedFileState::Missing)
        }

        pub(in super::super) fn is_empty_present(&self) -> bool {
            matches!(&self.state, PinnedFileState::Present { bytes, .. } if bytes.is_empty())
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum PinnedFileState {
        Missing,
        Present {
            dev: libc::dev_t,
            ino: libc::ino_t,
            len: u64,
            bytes: Vec<u8>,
        },
    }

    fn path_cstring(path: &Path) -> Result<CString, String> {
        CString::new(path.as_os_str().as_bytes())
            .map_err(|_| format!("config snapshot path contains NUL: {}", path.display()))
    }

    pub(in super::super) fn snapshot_dir(path: &Path) -> Result<PinnedDir, String> {
        let cpath = path_cstring(path)?;
        let st = lstat(path).map_err(|error| {
            format!(
                "config snapshot directory unreadable ({}): {error}",
                path.display()
            )
        })?;
        if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
            return Err(format!(
                "config snapshot directory is not a real directory: {}",
                path.display()
            ));
        }
        Ok(PinnedDir {
            path: cpath,
            dev: st.st_dev,
            ino: st.st_ino,
        })
    }

    pub(in super::super) fn snapshot_file(path: &Path) -> Result<PinnedFile, String> {
        let cpath = path_cstring(path)?;
        let lst = match lstat(path) {
            Ok(st) => st,
            Err(nix::errno::Errno::ENOENT | nix::errno::Errno::ENOTDIR) => {
                return Ok(PinnedFile {
                    path: cpath,
                    state: PinnedFileState::Missing,
                });
            }
            Err(error) => {
                return Err(format!(
                    "config snapshot file unreadable ({}): {error}",
                    path.display()
                ));
            }
        };
        if (lst.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(format!(
                "config snapshot path is not a regular file: {}",
                path.display()
            ));
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
            .map_err(|error| {
                format!(
                    "config snapshot file open failed ({}): {error}",
                    path.display()
                )
            })?;
        let st = fstat(file.as_fd()).map_err(|error| {
            format!(
                "config snapshot file stat failed ({}): {error}",
                path.display()
            )
        })?;
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG
            || st.st_dev != lst.st_dev
            || st.st_ino != lst.st_ino
        {
            return Err(format!(
                "config snapshot file identity changed during capture: {}",
                path.display()
            ));
        }
        let mut bytes = Vec::new();
        file.take(MAX_SNAPSHOT_FILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| {
                format!(
                    "config snapshot file read failed ({}): {error}",
                    path.display()
                )
            })?;
        if bytes.len() > MAX_SNAPSHOT_FILE_BYTES {
            return Err(format!(
                "config snapshot file exceeds its size cap: {}",
                path.display()
            ));
        }
        let len = u64::try_from(bytes.len())
            .map_err(|_| "config snapshot file length out of range".to_owned())?;
        Ok(PinnedFile {
            path: cpath,
            state: PinnedFileState::Present {
                dev: st.st_dev,
                ino: st.st_ino,
                len,
                bytes,
            },
        })
    }

    pub(in super::super) fn confine_config_snapshot(
        command: &mut Command,
        snapshot: &ConfigSnapshot,
    ) {
        let snapshot = snapshot.clone();
        // #1657: SAFETY: verify_config_snapshot uses only async-signal-safe syscalls and stack memory, and _exit(128) aborts exec on drift.
        unsafe {
            command.pre_exec(move || {
                if !verify_config_snapshot(&snapshot) {
                    libc::_exit(128);
                }
                Ok(())
            });
        }
    }

    fn verify_config_snapshot(snapshot: &ConfigSnapshot) -> bool {
        for dir in &snapshot.dirs {
            let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
            // #1657: SAFETY: `dir.path` is NUL-terminated and `st` is valid writable storage.
            if unsafe { libc::lstat(dir.path.as_ptr(), st.as_mut_ptr()) } != 0 {
                return false;
            }
            // #1657: SAFETY: `lstat` succeeded and initialized `st`.
            let st = unsafe { st.assume_init() };
            if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR
                || st.st_dev != dir.dev
                || st.st_ino != dir.ino
            {
                return false;
            }
        }
        let mut buf = [0_u8; 4096];
        for file in &snapshot.files {
            match &file.state {
                PinnedFileState::Missing => {
                    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
                    // #1657: SAFETY: `file.path` is NUL-terminated and `st` is valid writable storage.
                    if unsafe { libc::lstat(file.path.as_ptr(), st.as_mut_ptr()) } == 0 {
                        return false;
                    }
                    let errno = std::io::Error::last_os_error().raw_os_error();
                    if errno != Some(libc::ENOENT) && errno != Some(libc::ENOTDIR) {
                        return false;
                    }
                }
                PinnedFileState::Present {
                    dev,
                    ino,
                    len,
                    bytes,
                } => {
                    // #1657: SAFETY: `file.path` is NUL-terminated; O_NOFOLLOW refuses symlinks and O_NONBLOCK avoids blocking on FIFOs.
                    let fd = unsafe {
                        libc::open(
                            file.path.as_ptr(),
                            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
                        )
                    };
                    if fd < 0 {
                        return false;
                    }
                    let ok = verify_open_file(fd, *dev, *ino, *len, bytes, &mut buf);
                    // #1657: SAFETY: `fd` was opened above in this child process.
                    unsafe {
                        libc::close(fd);
                    }
                    if !ok {
                        return false;
                    }
                }
            }
        }
        true
    }

    fn verify_open_file(
        fd: libc::c_int,
        expected_dev: libc::dev_t,
        expected_ino: libc::ino_t,
        expected_len: u64,
        expected_bytes: &[u8],
        buf: &mut [u8; 4096],
    ) -> bool {
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // #1657: SAFETY: `fd` is open and `st` is valid writable storage.
        if unsafe { libc::fstat(fd, st.as_mut_ptr()) } != 0 {
            return false;
        }
        // #1657: SAFETY: `fstat` succeeded and initialized `st`.
        let st = unsafe { st.assume_init() };
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG
            || st.st_dev != expected_dev
            || st.st_ino != expected_ino
            || u64::try_from(st.st_size).ok() != Some(expected_len)
        {
            return false;
        }
        let mut offset = 0_usize;
        loop {
            // #1657: SAFETY: `fd` is open and `buf` is valid writable stack storage.
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return false;
            }
            if n == 0 {
                return offset == expected_bytes.len();
            }
            let Ok(count) = usize::try_from(n) else {
                return false;
            };
            let Some(end) = offset.checked_add(count) else {
                return false;
            };
            if end > expected_bytes.len() || buf[..count] != expected_bytes[offset..end] {
                return false;
            }
            offset = end;
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::super::run_probe;
    use super::{Operation, last_trusted};
    use nix::libc;
    use std::collections::HashMap;
    use std::ffi::{OsStr, OsString};
    use std::fmt::Write as _;
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::{Mutex, Once, OnceLock};
    use std::time::Instant;

    const DEFAULT_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

    // #8573: git's `use_shell` set; a value holding none of these is executed directly.
    const SHELL_CHARS: &str = "|&;<>()$`\\\"' \t\n*?[#~=%";

    // #8573: what the neutral pins name (`textconv=cat`) and what an editor pin may.
    const NEUTRAL_PROGRAMS: &[&str] = &["cat", "true"];

    const SIGNING_PROGRAMS: &[&str] = &["gpg", "gpg-agent", "gpgsm", "ssh-keygen"];

    const MAX_PINNED_REMOTES: usize = 16;

    const PT_INTERP: u64 = 3;

    const EXECUTE: u64 = 1 << 0;
    const REFER: u64 = 1 << 13;
    const REFER_MIN_ABI: libc::c_long = 2;
    const CREATE_RULESET_VERSION: u32 = 1;
    const RULE_PATH_BENEATH: u32 = 1;

    // #8573: git keeps the first `uploadpack`/`receivepack` it reads, so the pin must be read before the repository's.
    pub(super) fn remote_pins(operation: &Operation<'_>) -> String {
        let mut remotes = vec!["origin"];
        for arg in operation.args.iter().skip(1).filter_map(|arg| arg.to_str()) {
            if remotes.len() >= MAX_PINNED_REMOTES {
                break;
            }
            if !arg.is_empty()
                && !arg.starts_with('-')
                && !arg.contains('\n')
                && !remotes.contains(&arg)
            {
                remotes.push(arg);
            }
        }
        let mut config = String::new();
        for remote in remotes {
            let _infallible = writeln!(config, "[remote \"{}\"]", escape(remote));
            for (key, fallback) in [
                ("uploadpack", "git-upload-pack"),
                ("receivepack", "git-receive-pack"),
            ] {
                let value = last_trusted(operation.trusted, &format!("remote.{remote}.{key}"))
                    .unwrap_or(fallback);
                let _infallible = writeln!(config, "\t{key} = \"{}\"", escape(value));
            }
        }
        if let Some(system) = operation.system_config.and_then(Path::to_str) {
            let _infallible = writeln!(config, "[include]\n\tpath = \"{}\"", escape(system));
        }
        config
    }

    fn escape(value: &str) -> String {
        value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
            .replace('\t', "\\t")
    }

    // #8573: an unnamed file no other process can rewrite between this pass and git's read.
    pub(super) fn pin_first_read_config(command: &mut Command, pins: &str) -> Result<(), String> {
        // SAFETY: the name is a NUL-terminated literal.
        let fd = unsafe { libc::memfd_create(c"rsi-git-pins".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(format!(
                "the remote pins have no file: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: the syscall returned a new descriptor that nothing else owns.
        let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
        file.write_all(pins.as_bytes())
            .map_err(|error| format!("the remote pins were not written: {error}"))?;
        command
            .env("GIT_CONFIG_SYSTEM", format!("/proc/self/fd/{fd}"))
            .env_remove("GIT_CONFIG_NOSYSTEM");
        // SAFETY: fcntl is async-signal-safe and the closure owns the descriptor until exec.
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(file.as_raw_fd(), libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(())
    }

    fn resolve(program: &OsStr, path: Option<&OsStr>) -> Option<PathBuf> {
        let named = Path::new(program);
        if program.as_bytes().contains(&b'/') {
            // #8573: a relative program resolves inside the work tree, which the worker writes.
            return named
                .is_absolute()
                .then(|| std::fs::canonicalize(named).ok())
                .flatten();
        }
        let path = path.unwrap_or_else(|| OsStr::new(DEFAULT_PATH));
        std::env::split_paths(path)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(named))
            .find(|candidate| {
                std::fs::metadata(candidate)
                    .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            })
            .and_then(|found| std::fs::canonicalize(found).ok())
    }

    fn is_elf(path: &Path) -> bool {
        let mut magic = [0_u8; 4];
        std::fs::File::open(path)
            .and_then(|mut file| file.read_exact(&mut magic))
            .is_ok_and(|()| magic == *b"\x7fELF")
    }

    // #8573: execve opens the ELF loader for execution too, so it needs its own rule.
    fn interpreter(path: &Path) -> Option<PathBuf> {
        let mut file = std::fs::File::open(path).ok()?;
        let mut header = [0_u8; 64];
        file.read_exact(&mut header).ok()?;
        if header[..4] != *b"\x7fELF" {
            return None;
        }
        let (wide, little) = (header[4] == 2, header[5] == 1);
        let number = |bytes: &[u8]| {
            let fold = |total: u64, byte: &u8| (total << 8) | u64::from(*byte);
            if little {
                bytes.iter().rev().fold(0, fold)
            } else {
                bytes.iter().fold(0, fold)
            }
        };
        let (table, stride, count) = if wide {
            (
                number(&header[32..40]),
                number(&header[54..56]),
                number(&header[56..58]),
            )
        } else {
            (
                number(&header[28..32]),
                number(&header[42..44]),
                number(&header[44..46]),
            )
        };
        for index in 0..count {
            let mut entry = [0_u8; 56];
            let size = if wide { 56 } else { 32 };
            file.seek(SeekFrom::Start(table.checked_add(index * stride)?))
                .ok()?;
            file.read_exact(&mut entry[..size]).ok()?;
            if number(&entry[..4]) != PT_INTERP {
                continue;
            }
            let (offset, length) = if wide {
                (number(&entry[8..16]), number(&entry[32..40]))
            } else {
                (number(&entry[4..8]), number(&entry[16..20]))
            };
            let mut name = vec![0_u8; usize::try_from(length).ok().filter(|n| *n <= 4096)?];
            file.seek(SeekFrom::Start(offset)).ok()?;
            file.read_exact(&mut name).ok()?;
            while name.last() == Some(&0) {
                name.pop();
            }
            return std::fs::canonicalize(OsStr::from_bytes(&name)).ok();
        }
        None
    }

    type ExecPaths = Mutex<HashMap<(PathBuf, Option<OsString>), PathBuf>>;

    fn exec_path(
        git: &Path,
        env: &std::collections::BTreeMap<OsString, OsString>,
        deadline: Instant,
    ) -> Result<PathBuf, String> {
        static CACHE: OnceLock<ExecPaths> = OnceLock::new();
        let key = (
            git.to_path_buf(),
            env.get(OsStr::new("GIT_EXEC_PATH")).cloned(),
        );
        let cache = CACHE.get_or_init(ExecPaths::default);
        if let Some(found) = cache.lock().ok().and_then(|map| map.get(&key).cloned()) {
            return Ok(found);
        }
        let mut probe = Command::new(git);
        probe
            .env_clear()
            .envs(env)
            .arg("--exec-path")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut bytes = run_probe(probe, Some(deadline))?;
        while bytes.last() == Some(&b'\n') {
            bytes.pop();
        }
        let found = std::fs::canonicalize(OsStr::from_bytes(&bytes))
            .map_err(|error| format!("git's exec path is unreadable: {error}"))?;
        if let Ok(mut map) = cache.lock() {
            map.insert(key, found.clone());
        }
        Ok(found)
    }

    fn runs_in_a_work_tree_operation(name: &str) -> bool {
        let Some((section, rest)) = name.split_once('.') else {
            return false;
        };
        let (subsection, key) = match rest.rsplit_once('.') {
            Some((subsection, key)) => (Some(subsection), key),
            None => (None, rest),
        };
        matches!(
            (section, subsection, key),
            ("filter", Some(_), "clean" | "smudge" | "process")
                | ("diff", Some(_), "command" | "textconv")
                | ("diff", None, "external")
                | ("merge", Some(_), "driver")
                | ("trailer", Some(_), "command" | "cmd")
                | ("gpg", _, "program" | "defaultkeycommand")
        )
    }

    fn signs_or_verifies(operation: &Operation<'_>) -> bool {
        let truthy = |name: &str| {
            last_trusted(operation.trusted, name).is_some_and(|value| {
                ["", "true", "yes", "on", "1"]
                    .iter()
                    .any(|word| value.eq_ignore_ascii_case(word))
            })
        };
        truthy("commit.gpgsign")
            || truthy("tag.gpgsign")
            || truthy("merge.verifysignatures")
            || operation.args.iter().any(|arg| {
                arg.to_str().is_some_and(|arg| {
                    arg.starts_with("-S")
                        || arg.starts_with("--gpg-sign")
                        || arg == "--verify-signatures"
                        || arg == "verify-commit"
                        || arg == "verify-tag"
                })
            })
    }

    // #8573: empty means unfenced: the daemon or its trusted config needs a shell or a script here, or git is a wrapper.
    pub(super) fn allowlist(operation: &Operation<'_>) -> Result<Vec<PathBuf>, String> {
        let path = operation
            .env
            .get(OsStr::new("PATH"))
            .map(OsString::as_os_str);
        let Some(git) = resolve(operation.program, path).filter(|git| is_elf(git)) else {
            return Ok(Vec::new());
        };
        // #8573: the daemon's own reference hooks are shell scripts.
        if last_trusted(operation.trusted, "core.hookspath")
            .is_some_and(|hooks| !hooks.is_empty() && hooks != "/dev/null")
        {
            return Ok(Vec::new());
        }
        let mut allowed = vec![
            git.clone(),
            exec_path(&git, &operation.env, operation.deadline)?,
        ];
        let effective: HashMap<&str, &str> = operation
            .trusted
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        for (name, value) in effective {
            if value.is_empty() || !runs_in_a_work_tree_operation(name) {
                continue;
            }
            if value.contains(|c: char| SHELL_CHARS.contains(c)) {
                return Ok(Vec::new());
            }
            match resolve(OsStr::new(value), path) {
                Some(program) if !is_elf(&program) => return Ok(Vec::new()),
                Some(program) => allowed.push(program),
                None => {}
            }
        }
        let signing: &[&str] = if signs_or_verifies(operation) {
            SIGNING_PROGRAMS
        } else {
            &[]
        };
        allowed.extend(
            NEUTRAL_PROGRAMS
                .iter()
                .chain(signing)
                .filter_map(|program| resolve(OsStr::new(program), path))
                .filter(|program| is_elf(program)),
        );
        Ok(allowed)
    }

    pub(super) fn confine_exec(command: &mut Command, allowed: &[PathBuf]) -> Result<(), String> {
        let Some(git) = allowed.first() else {
            return Ok(());
        };
        let mut allowed = allowed.to_vec();
        let path = command
            .get_envs()
            .find(|(key, _)| *key == "PATH")
            .map_or_else(
                || rsi_common::identity::env_var_os("PATH"),
                |(_, value)| value.map(OsStr::to_owned),
            );
        // #8573: a scope wrapper is what execve runs first, and it then runs git.
        if let Some(launcher) = resolve(command.get_program(), path.as_deref())
            && launcher != *git
        {
            if !is_elf(&launcher) {
                return Ok(());
            }
            allowed.push(launcher);
        }
        let loaders: Vec<PathBuf> = allowed
            .iter()
            .filter(|entry| entry.is_file())
            .filter_map(|entry| interpreter(entry))
            .collect();
        allowed.extend(loaders);
        allowed.sort();
        allowed.dedup();
        match exec_ruleset(&allowed)? {
            Some(ruleset) => restrict_before_exec(command, ruleset),
            None => {
                static REPORTED: Once = Once::new();
                REPORTED.call_once(|| {
                    tracing::warn!("daemon git in worker trees runs without an exec allowlist");
                });
            }
        }
        Ok(())
    }

    // #8573: handles execution only; refer is granted everywhere because git renames across directories.
    fn exec_ruleset(allowed: &[PathBuf]) -> Result<Option<OwnedFd>, String> {
        // SAFETY: a version query takes a null attribute and size 0.
        let abi = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                std::ptr::null::<u8>(),
                0_usize,
                CREATE_RULESET_VERSION,
            )
        };
        if abi < REFER_MIN_ABI {
            return Ok(None);
        }
        let handled: u64 = EXECUTE | REFER;
        // SAFETY: `handled` is a `landlock_ruleset_attr` of its first field only, sized as passed.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                std::ptr::from_ref(&handled),
                std::mem::size_of::<u64>(),
                0_u32,
            )
        };
        let fd = libc::c_int::try_from(fd)
            .ok()
            .filter(|fd| *fd >= 0)
            .ok_or_else(|| {
                format!(
                    "the exec allowlist was not created: {}",
                    std::io::Error::last_os_error()
                )
            })?;
        // SAFETY: the syscall returned a new descriptor that nothing else owns.
        let ruleset = unsafe { OwnedFd::from_raw_fd(fd) };
        allow(&ruleset, Path::new("/"), REFER)?;
        for path in allowed {
            allow(&ruleset, path, EXECUTE)?;
        }
        Ok(Some(ruleset))
    }

    fn allow(ruleset: &OwnedFd, path: &Path, rights: u64) -> Result<(), String> {
        let refused = |error: std::io::Error| {
            format!("the exec allowlist refused {}: {error}", path.display())
        };
        let handle = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_CLOEXEC)
            .open(path)
            .map_err(refused)?;
        // #8573: `landlock_path_beneath_attr` is packed: u64 rights, then the s32 descriptor.
        let mut rule = [0_u8; 12];
        rule[..8].copy_from_slice(&rights.to_ne_bytes());
        rule[8..].copy_from_slice(&handle.as_raw_fd().to_ne_bytes());
        // SAFETY: `rule` is a valid packed `landlock_path_beneath_attr`.
        let added = unsafe {
            libc::syscall(
                libc::SYS_landlock_add_rule,
                ruleset.as_raw_fd(),
                RULE_PATH_BENEATH,
                rule.as_ptr(),
                0_u32,
            )
        };
        if added != 0 {
            return Err(refused(std::io::Error::last_os_error()));
        }
        Ok(())
    }

    fn restrict_before_exec(command: &mut Command, ruleset: OwnedFd) {
        // SAFETY: raw system calls only, and the closure owns the descriptor until exec.
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let fd = ruleset.as_raw_fd();
                if libc::syscall(libc::SYS_landlock_restrict_self, fd, 0_u32) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
}

#[cfg(test)]
#[path = "exec_fence_tests.rs"]
mod tests;
