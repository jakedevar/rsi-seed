//! #1258: a connection is a local operator only on positive evidence (installed client, complete ssh-free walk).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub type FileId = (u64, u64);

pub trait ProcView {
    fn stat(&self, pid: i32) -> Option<String>;
    fn exe_link(&self, pid: i32) -> Option<PathBuf>;
    fn exe_file_id(&self, pid: i32) -> Option<FileId>;
    fn file_id(&self, path: &Path) -> Option<FileId>;
}

const CLIENT_NAMES: [&str; 3] = [
    rsi_common::identity::CLI_BINARY,
    rsi_common::identity::HELPER_RPC,
    "seed-desktop",
];
const SSH_COMMS: [&str; 4] = ["ssh", "sshd", "sshd-session", "sshd-auth"];
const MAX_ANCESTRY_DEPTH: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorClients {
    dir: PathBuf,
}

impl OperatorClients {
    #[must_use]
    pub fn in_dir(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    #[must_use]
    pub fn installed() -> Option<&'static Self> {
        static INSTALLED: std::sync::OnceLock<Option<OperatorClients>> = std::sync::OnceLock::new();
        INSTALLED
            .get_or_init(|| {
                let exe = std::env::current_exe().ok()?;
                let dir = exe.parent()?.canonicalize().ok()?;
                Some(Self::in_dir(dir))
            })
            .as_ref()
    }

    fn runs_installed_client(&self, pid: i32, proc: &impl ProcView) -> bool {
        let Some(exe) = proc.exe_link(pid) else {
            return false;
        };
        let name = exe.file_name().and_then(|name| name.to_str());
        if !name.is_some_and(|name| CLIENT_NAMES.contains(&name)) {
            return false;
        }
        if exe.parent() != Some(self.dir.as_path()) {
            return false;
        }
        match (proc.exe_file_id(pid), proc.file_id(&exe)) {
            (Some(running), Some(installed)) => running == installed,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionOrigin {
    LocalOperator,
    // #9070: the peer process is itself the SSH client or server that carries a paired link's forwarded socket.
    ForwardedLink,
    Remote,
}

fn stat_comm_and_parent(stat: &str) -> Option<(&str, i32)> {
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    let comm = stat.get(open + 1..close)?;
    let parent = stat
        .get(close + 1..)?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()?;
    Some((comm, parent))
}

fn forwards_a_link(pid: i32, proc: &impl ProcView) -> bool {
    proc.stat(pid)
        .as_deref()
        .and_then(stat_comm_and_parent)
        .is_some_and(|(comm, _)| SSH_COMMS.contains(&comm))
}

fn complete_walk_without_ssh(pid: i32, proc: &impl ProcView) -> bool {
    let mut seen = HashSet::new();
    let mut current = pid;
    for _ in 0..MAX_ANCESTRY_DEPTH {
        if !seen.insert(current) {
            return false;
        }
        let stat = proc.stat(current);
        let Some((comm, parent)) = stat.as_deref().and_then(stat_comm_and_parent) else {
            return false;
        };
        if SSH_COMMS.contains(&comm) {
            return false;
        }
        if parent <= 0 {
            return true;
        }
        current = parent;
    }
    false
}

impl ConnectionOrigin {
    #[cfg(target_os = "linux")]
    #[must_use]
    pub fn of_stream(stream: &tokio::net::UnixStream) -> Self {
        use std::os::fd::AsFd;
        let pid = stream.peer_cred().ok().and_then(|cred| cred.pid());
        let pidfd = super::peer_pidfd(stream.as_fd());
        Self::of_peer(pid, pidfd, &live::LiveProc, OperatorClients::installed())
    }

    #[cfg(target_os = "linux")]
    fn of_peer(
        pid: Option<i32>,
        pidfd: super::PeerPidfd,
        proc: &impl ProcView,
        clients: Option<&OperatorClients>,
    ) -> Self {
        let Some(pid) = pid else {
            return Self::Remote;
        };
        let super::PeerPidfd::Open(pidfd) = pidfd else {
            return Self::Remote;
        };
        let origin = Self::classify(pid, proc, clients);
        if super::pidfd_pid(&pidfd) != Some(pid) {
            return Self::Remote;
        }
        origin
    }

    #[cfg(target_os = "macos")]
    #[must_use]
    pub fn of_stream(stream: &tokio::net::UnixStream) -> Self {
        let program = stream
            .peer_cred()
            .ok()
            .and_then(|cred| cred.pid())
            .and_then(program_name);
        match program {
            Some(name) if SSH_COMMS.contains(&name.as_str()) => Self::ForwardedLink,
            _ => Self::Remote,
        }
    }

    #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
    #[must_use]
    pub fn of_stream(_stream: &tokio::net::UnixStream) -> Self {
        Self::Remote
    }

    #[must_use]
    pub fn classify(pid: i32, proc: &impl ProcView, clients: Option<&OperatorClients>) -> Self {
        if pid <= 0 {
            return Self::Remote;
        }
        if forwards_a_link(pid, proc) {
            return Self::ForwardedLink;
        }
        let Some(clients) = clients else {
            return Self::Remote;
        };
        if !clients.runs_installed_client(pid, proc) {
            return Self::Remote;
        }
        if complete_walk_without_ssh(pid, proc) {
            return Self::LocalOperator;
        }
        Self::Remote
    }
}

#[cfg(target_os = "macos")]
fn program_name(pid: i32) -> Option<String> {
    use std::os::unix::ffi::OsStrExt;
    let mut buffer = vec![0_u8; usize::try_from(nix::libc::PROC_PIDPATHINFO_MAXSIZE).ok()?];
    let size = u32::try_from(buffer.len()).ok()?;
    // SAFETY: proc_pidpath writes at most `size` bytes into `buffer`.
    let written = unsafe { nix::libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), size) };
    let path = Path::new(std::ffi::OsStr::from_bytes(
        buffer.get(..usize::try_from(written).ok().filter(|len| *len > 0)?)?,
    ));
    path.file_name()?.to_str().map(str::to_owned)
}

#[cfg(target_os = "linux")]
mod live {
    use super::{FileId, ProcView};
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};

    pub(super) struct LiveProc;

    fn id_of(path: &Path) -> Option<FileId> {
        let metadata = std::fs::metadata(path).ok()?;
        Some((metadata.dev(), metadata.ino()))
    }

    impl ProcView for LiveProc {
        fn stat(&self, pid: i32) -> Option<String> {
            std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()
        }
        fn exe_link(&self, pid: i32) -> Option<PathBuf> {
            std::fs::read_link(format!("/proc/{pid}/exe")).ok()
        }
        fn exe_file_id(&self, pid: i32) -> Option<FileId> {
            id_of(Path::new(&format!("/proc/{pid}/exe")))
        }
        fn file_id(&self, path: &Path) -> Option<FileId> {
            id_of(path)
        }
    }
}

#[cfg(test)]
mod tests;
