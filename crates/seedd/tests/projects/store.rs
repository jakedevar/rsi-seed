//! Exercise real process death and foreground timeout on production seedd.
//! No daemon hooks. Inotify observes init. A Linux lease on the donor's
//! loose blob stalls the producer without stopping the daemon or using CPU.
use super::*;
use nix::libc;
use nix::poll::{PollFd, PollFlags, poll};
use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

fn pending(daemon: &Instance, project: Uuid) -> UnixStream {
    let mut socket = UnixStream::connect(&daemon.socket).unwrap();
    let request = daemon.operator_request(
        "LaunchSession",
        launch(Some(project), None, &Uuid::new_v4().to_string()),
    );
    writeln!(socket, "{}", serde_json::to_string(&request).unwrap()).unwrap();
    socket
}

#[track_caller]
fn within(mut ready: impl FnMut() -> bool) {
    let end = Instant::now() + support::DAEMON_WAIT;
    while !ready() {
        assert!(Instant::now() < end, "store did not reach expected state");
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct Lease(fs::File);

impl Lease {
    fn on(blob: &Path) -> Self {
        let file = fs::File::open(blob).unwrap();
        let fd = file.as_raw_fd();
        // Linux F_SETSIG. The lease notification is ignored. F_GETLEASE
        // reports the requested break when Git tries to open the blob.
        const SET_SIGNAL: libc::c_int = 10;
        // SAFETY: both fcntl operations take scalar arguments on this open fd.
        unsafe {
            assert_eq!(libc::fcntl(fd, SET_SIGNAL, libc::SIGURG), 0);
            assert_eq!(
                libc::fcntl(fd, libc::F_SETLEASE, libc::F_WRLCK),
                0,
                "{}",
                std::io::Error::last_os_error()
            );
        }
        Self(file)
    }

    #[track_caller]
    fn wait_for_reader(&self) {
        within(|| {
            // SAFETY: F_GETLEASE needs only this live file descriptor.
            let requested = unsafe { libc::fcntl(self.0.as_raw_fd(), libc::F_GETLEASE) };
            // A reader asks for a downgrade, a writer for a complete break.
            assert_ne!(requested, -1);
            requested == libc::F_RDLCK || requested == libc::F_UNLCK
        });
    }
}

// Only direct children of the test daemon. Remember their proc directories
// so a killed daemon cannot pass by merely releasing its directory lock.
fn git_children(pid: u32) -> Vec<PathBuf> {
    let mut children = Vec::new();
    for task in fs::read_dir(format!("/proc/{pid}/task")).unwrap().flatten() {
        let ids = fs::read_to_string(task.path().join("children")).unwrap_or_default();
        for child in ids.split_whitespace() {
            let path = PathBuf::from(format!("/proc/{child}"));
            if fs::read_to_string(path.join("comm"))
                .unwrap_or_default()
                .trim()
                == "git"
            {
                children.push(path);
            }
        }
    }
    children
}

#[test]
fn interrupted_store_and_background_launch_retry() {
    let scratch = disk_scratch();
    let mut daemon = Instance::start(scratch.path(), "recovery");
    daemon.install_provider(FENCED_CLAUDE);
    let first = repository(&daemon.root.join("first"));
    let other = repository(&daemon.root.join("other"));
    let mut client = daemon.client();
    let id = create(&mut client, "cold", &first).id;
    let second = create(&mut client, "second", &other).id;
    let head = git(&first, &["rev-parse", "HEAD"]);
    let blob = git(&first, &["rev-parse", "HEAD:README.md"]);
    let blob = first.join(".git/objects").join(&blob[..2]).join(&blob[2..]);
    let key =
        rsid_store::sandbox::git_worktree::private_layout::object_store::key(&first.join(".git"))
            .unwrap();
    let stores = daemon.home.join("object-stores");
    let dir = stores.join(key);
    let roots = daemon.home.join("sandboxes");
    assert_eq!(
        fs::read_dir(&stores).unwrap().count(),
        0,
        "registration prepared a store"
    );
    assert_eq!(fs::read_dir(&roots).unwrap().count(), 0);
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let events = Inotify::init(InitFlags::IN_CLOEXEC | InitFlags::IN_NONBLOCK).unwrap();
    events.add_watch(&dir, AddWatchFlags::IN_CREATE).unwrap();
    let first_request = pending(&daemon, id);
    let mut wait = [PollFd::new(events.as_fd(), PollFlags::POLLIN)];
    assert_eq!(
        poll(
            &mut wait,
            nix::poll::PollTimeout::try_from(support::DAEMON_WAIT).unwrap()
        )
        .unwrap(),
        1
    );
    daemon.kill_hard();
    drop(first_request);
    let repo = dir.join("repo");
    assert!(!repo.exists());
    assert!(
        fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .any(|p| p.file_name().to_string_lossy().starts_with("init-"))
    );
    assert_eq!(fs::read_dir(&roots).unwrap().count(), 0);

    daemon.spawn();
    let lease = Lease::on(&blob);
    let transfer = pending(&daemon, id);
    lease.wait_for_reader();
    assert!(repo.is_dir());
    let children = git_children(daemon.pid());
    assert!(children.len() >= 2, "both transfer children: {children:?}");
    daemon.kill_hard();
    drop(transfer);
    within(|| {
        children.iter().all(|path| {
            fs::read_to_string(path.join("status"))
                .map_or(true, |status| status.contains("State:\tZ"))
        })
    });
    drop(lease);
    assert_eq!(fs::read_dir(&roots).unwrap().count(), 0);

    daemon.spawn();
    let lease = Lease::on(&blob);
    let mut client = daemon.client();
    let mut cold = daemon.client();
    let other_session = std::thread::scope(|scope| {
        let stalled = scope.spawn(move || {
            let start = Instant::now();
            refused(
                &mut cold,
                "LaunchSession",
                launch(Some(id), None, "cold"),
                "repository_store_preparing",
            );
            let elapsed = start.elapsed();
            assert!(
                elapsed >= Duration::from_secs(5) && elapsed < Duration::from_secs(9),
                "{elapsed:?}"
            );
        });
        lease.wait_for_reader();
        let other_session: LaunchSessionResult =
            client.read("LaunchSession", launch(Some(second), None, "independent"));
        assert!(
            !stalled.is_finished(),
            "another repository waited for cold preparation"
        );
        stalled.join().unwrap();
        other_session.session_id
    });
    assert_eq!(fs::read_dir(&roots).unwrap().count(), 1);
    assert!(roots.join(other_session.to_string()).is_dir());
    let lock = fs::File::open(&dir).unwrap();
    assert!(matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock)));
    drop(lease);
    within(|| lock.try_lock().is_ok());
    // Completion before retry. Retain the lock to force the read-only path.
    git(&repo, &["cat-file", "-e", &head]);
    let retry: LaunchSessionResult = client.read("LaunchSession", launch(Some(id), None, "retry"));
    drop(lock);
    wait_for(&mut client, retry.session_id, SessionStatus::Completed);
    wait_for(&mut client, other_session, SessionStatus::Completed);
    assert_eq!(fs::read_dir(&roots).unwrap().count(), 2);
    assert!(daemon.stop().success());
}
