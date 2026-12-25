//! #1258: positive local authority for the operator connection.

use super::*;
use std::collections::HashMap;

const INSTALL: &str = "/home/op/.rsi/install";

#[derive(Default)]
struct FakeProc {
    stats: HashMap<i32, String>,
    exes: HashMap<i32, PathBuf>,
    exe_ids: HashMap<i32, FileId>,
    files: HashMap<PathBuf, FileId>,
}

impl ProcView for FakeProc {
    fn stat(&self, pid: i32) -> Option<String> {
        self.stats.get(&pid).cloned()
    }
    fn exe_link(&self, pid: i32) -> Option<PathBuf> {
        self.exes.get(&pid).cloned()
    }
    fn exe_file_id(&self, pid: i32) -> Option<FileId> {
        self.exe_ids.get(&pid).copied()
    }
    fn file_id(&self, path: &Path) -> Option<FileId> {
        self.files.get(path).copied()
    }
}

impl FakeProc {
    fn process(mut self, pid: i32, comm: &str, parent: i32) -> Self {
        self.stats
            .insert(pid, format!("{pid} ({comm}) S {parent} {pid} {pid} 0 -1"));
        self
    }

    fn running(mut self, pid: i32, exe: &str, id: FileId) -> Self {
        self.exes.insert(pid, PathBuf::from(exe));
        self.exe_ids.insert(pid, id);
        self
    }

    fn installed(mut self, name: &str, id: FileId) -> Self {
        self.files.insert(Path::new(INSTALL).join(name), id);
        self
    }
}

fn clients() -> OperatorClients {
    OperatorClients::in_dir(INSTALL)
}

fn terminal_chain(peer_comm: &str) -> FakeProc {
    FakeProc::default()
        .process(300, peer_comm, 250)
        .process(250, "bash", 20)
        .process(20, "foot", 1)
        .process(1, "systemd", 0)
        .installed("seed", (1, 10))
        .installed("seed-rpc", (1, 11))
        .installed("seed-desktop", (1, 12))
}

fn classify(proc: &FakeProc) -> ConnectionOrigin {
    ConnectionOrigin::classify(300, proc, Some(&clients()))
}

#[test]
fn an_install_location_rsi_rpc_with_a_clean_complete_walk_is_the_local_operator() {
    for (name, id) in [
        ("seed-rpc", (1, 11)),
        ("seed", (1, 10)),
        ("seed-desktop", (1, 12)),
    ] {
        let proc = terminal_chain(name).running(300, &format!("{INSTALL}/{name}"), id);
        assert_eq!(classify(&proc), ConnectionOrigin::LocalOperator, "{name}");
    }
}

#[test]
fn a_peer_that_is_the_ssh_forwarder_itself_is_a_forwarded_link_9070() {
    for forwarder in ["ssh", "sshd", "sshd-session", "sshd-auth"] {
        let proc = terminal_chain(forwarder);
        assert_eq!(
            classify(&proc),
            ConnectionOrigin::ForwardedLink,
            "{forwarder}"
        );
        assert_eq!(
            ConnectionOrigin::classify(300, &proc, None),
            ConnectionOrigin::ForwardedLink,
            "{forwarder} needs no installed client"
        );
    }
}

#[test]
fn a_peer_that_is_not_an_install_location_client_is_remote() {
    let outside = terminal_chain("seed-rpc").running(300, "/tmp/seed-rpc", (1, 11));
    assert_eq!(classify(&outside), ConnectionOrigin::Remote);
    let other_tool =
        terminal_chain("socat").running(300, &format!("{INSTALL}/seed-agent-mcp"), (1, 13));
    assert_eq!(classify(&other_tool), ConnectionOrigin::Remote);
    let nested =
        terminal_chain("seed-rpc").running(300, &format!("{INSTALL}/sub/seed-rpc"), (1, 11));
    assert_eq!(classify(&nested), ConnectionOrigin::Remote);
}

#[test]
fn the_process_name_never_grants_local_authority() {
    let proc = terminal_chain("seed-rpc").running(300, "/usr/bin/nc", (3, 5));
    assert_eq!(classify(&proc), ConnectionOrigin::Remote);
}

#[test]
fn a_replaced_or_deleted_install_binary_is_remote() {
    let replaced = terminal_chain("seed-rpc").running(300, &format!("{INSTALL}/seed-rpc"), (1, 77));
    assert_eq!(classify(&replaced), ConnectionOrigin::Remote);
    let deleted =
        terminal_chain("seed-rpc").running(300, &format!("{INSTALL}/seed-rpc (deleted)"), (1, 11));
    assert_eq!(classify(&deleted), ConnectionOrigin::Remote);
}

#[test]
fn a_client_below_an_ssh_daemon_or_client_is_remote() {
    for ancestor in ["sshd", "sshd-session", "sshd-auth", "ssh"] {
        let proc = FakeProc::default()
            .process(300, "seed-rpc", 250)
            .process(250, "bash", 200)
            .process(200, ancestor, 1)
            .installed("seed-rpc", (1, 11))
            .running(300, &format!("{INSTALL}/seed-rpc"), (1, 11));
        assert_eq!(classify(&proc), ConnectionOrigin::Remote, "{ancestor}");
    }
}

#[test]
fn an_incomplete_walk_is_remote() {
    let unreadable_parent = FakeProc::default()
        .process(300, "seed-rpc", 250)
        .installed("seed-rpc", (1, 11))
        .running(300, &format!("{INSTALL}/seed-rpc"), (1, 11));
    assert_eq!(classify(&unreadable_parent), ConnectionOrigin::Remote);

    let looped = FakeProc::default()
        .process(300, "seed-rpc", 250)
        .process(250, "bash", 240)
        .process(240, "sh", 250)
        .installed("seed-rpc", (1, 11))
        .running(300, &format!("{INSTALL}/seed-rpc"), (1, 11));
    assert_eq!(classify(&looped), ConnectionOrigin::Remote);

    let mut deep = FakeProc::default().installed("seed-rpc", (1, 11)).running(
        300,
        &format!("{INSTALL}/seed-rpc"),
        (1, 11),
    );
    deep = deep.process(300, "seed-rpc", 1000);
    for pid in 1000..1100 {
        deep = deep.process(pid, "sh", pid + 1);
    }
    deep = deep.process(1100, "init-ish", 1);
    assert_eq!(classify(&deep), ConnectionOrigin::Remote);

    let unreadable_exe = terminal_chain("seed-rpc");
    assert_eq!(classify(&unreadable_exe), ConnectionOrigin::Remote);
}

#[test]
fn no_known_install_directory_or_no_peer_pid_is_remote() {
    let proc = terminal_chain("seed-rpc").running(300, &format!("{INSTALL}/seed-rpc"), (1, 11));
    assert_eq!(
        ConnectionOrigin::classify(300, &proc, None),
        ConnectionOrigin::Remote
    );
    assert_eq!(
        ConnectionOrigin::classify(0, &proc, Some(&clients())),
        ConnectionOrigin::Remote
    );
}

fn client_chain_to_init(init_comm: &str) -> FakeProc {
    FakeProc::default()
        .process(300, "seed-rpc", 250)
        .process(250, "bash", 20)
        .process(20, "foot", 1)
        .process(1, init_comm, 0)
        .installed("seed-rpc", (1, 11))
        .running(300, &format!("{INSTALL}/seed-rpc"), (1, 11))
}

#[test]
fn a_walk_that_reaches_an_ordinary_pid_1_is_the_local_operator() {
    assert_eq!(
        classify(&client_chain_to_init("systemd")),
        ConnectionOrigin::LocalOperator
    );
}

#[test]
fn an_ssh_daemon_as_pid_1_makes_the_connection_remote() {
    for init in ["sshd", "sshd-session", "sshd-auth", "ssh"] {
        assert_eq!(
            classify(&client_chain_to_init(init)),
            ConnectionOrigin::Remote,
            "{init}"
        );
    }
}

#[test]
fn an_unreadable_or_unparsable_pid_1_makes_the_connection_remote() {
    let mut unreadable = client_chain_to_init("systemd");
    unreadable.stats.remove(&1);
    assert_eq!(classify(&unreadable), ConnectionOrigin::Remote);

    let mut unparsable = client_chain_to_init("systemd");
    unparsable.stats.insert(1, "garbage".into());
    assert_eq!(classify(&unparsable), ConnectionOrigin::Remote);
}

#[test]
fn a_peer_that_is_pid_1_itself_is_examined() {
    let proc = FakeProc::default()
        .process(1, "sshd", 0)
        .installed("seed-rpc", (1, 11))
        .running(1, &format!("{INSTALL}/seed-rpc"), (1, 11));
    assert_eq!(
        ConnectionOrigin::classify(1, &proc, Some(&clients())),
        ConnectionOrigin::ForwardedLink
    );
}

#[cfg(target_os = "linux")]
mod production_entry {
    use super::*;
    use crate::rpc_peer_scope::{PeerPidfd, peer_pidfd};
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;

    fn own_pid() -> i32 {
        i32::try_from(std::process::id()).expect("pid")
    }

    fn own_installed_client() -> FakeProc {
        FakeProc::default()
            .process(own_pid(), "seed-rpc", 250)
            .process(250, "bash", 20)
            .process(20, "foot", 1)
            .process(1, "systemd", 0)
            .installed("seed-rpc", (1, 11))
            .running(own_pid(), &format!("{INSTALL}/seed-rpc"), (1, 11))
    }

    #[tokio::test]
    async fn a_real_peer_that_is_not_an_installed_client_is_remote_through_of_stream() {
        let (ours, _theirs) = tokio::net::UnixStream::pair().expect("pair");
        assert_eq!(ConnectionOrigin::of_stream(&ours), ConnectionOrigin::Remote);
    }

    #[tokio::test]
    async fn a_real_connect_to_a_listener_from_a_non_client_is_remote_through_of_stream() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("origin.sock");
        let listener = tokio::net::UnixListener::bind(&path).expect("bind");
        let _client = tokio::net::UnixStream::connect(&path)
            .await
            .expect("connect");
        let (accepted, _) = listener.accept().await.expect("accept");
        assert_eq!(
            ConnectionOrigin::of_stream(&accepted),
            ConnectionOrigin::Remote
        );
    }

    #[test]
    fn a_confirmed_installed_client_peer_is_the_local_operator() {
        let (ours, _theirs) = UnixStream::pair().expect("pair");
        let pidfd = peer_pidfd(ours.as_fd());
        if !matches!(pidfd, PeerPidfd::Open(_)) {
            eprintln!("SO_PEERPIDFD unavailable on this kernel: residual path");
            return;
        }
        let origin = ConnectionOrigin::of_peer(
            Some(own_pid()),
            pidfd,
            &own_installed_client(),
            Some(&clients()),
        );
        assert_eq!(origin, ConnectionOrigin::LocalOperator);
    }

    #[test]
    fn a_valid_pid_without_pidfd_confirmation_is_remote() {
        let proc = own_installed_client();
        for pidfd in [PeerPidfd::Unsupported, PeerPidfd::Refused] {
            let origin = ConnectionOrigin::of_peer(Some(own_pid()), pidfd, &proc, Some(&clients()));
            assert_eq!(origin, ConnectionOrigin::Remote);
        }
    }

    #[test]
    fn a_pidfd_that_names_another_process_is_remote() {
        let (ours, _theirs) = UnixStream::pair().expect("pair");
        let pidfd = peer_pidfd(ours.as_fd());
        if !matches!(pidfd, PeerPidfd::Open(_)) {
            return;
        }
        let other = own_pid() + 1;
        let proc = FakeProc::default()
            .process(other, "seed-rpc", 1)
            .process(1, "systemd", 0)
            .installed("seed-rpc", (1, 11))
            .running(other, &format!("{INSTALL}/seed-rpc"), (1, 11));
        let origin = ConnectionOrigin::of_peer(Some(other), pidfd, &proc, Some(&clients()));
        assert_eq!(origin, ConnectionOrigin::Remote);
    }

    #[test]
    fn no_pid_or_no_install_directory_is_remote_before_the_pidfd_matters() {
        let (ours, _theirs) = UnixStream::pair().expect("pair");
        let proc = own_installed_client();
        let origin =
            ConnectionOrigin::of_peer(None, peer_pidfd(ours.as_fd()), &proc, Some(&clients()));
        assert_eq!(origin, ConnectionOrigin::Remote);
        let origin =
            ConnectionOrigin::of_peer(Some(own_pid()), peer_pidfd(ours.as_fd()), &proc, None);
        assert_eq!(origin, ConnectionOrigin::Remote);
    }
}
