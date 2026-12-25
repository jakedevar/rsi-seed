use std::{
    fs,
    io::{BufRead, BufReader, Write},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    time::Duration,
};

struct Actor(Child);

impl Drop for Actor {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

const BUSY_RETRIES: u32 = 40;
const BUSY_PAUSE: Duration = Duration::from_millis(25);

fn retry_busy<T>(
    mut attempt: impl FnMut() -> std::io::Result<T>,
    pause: Duration,
) -> std::io::Result<T> {
    let mut retries = 0;
    loop {
        match attempt() {
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && retries < BUSY_RETRIES =>
            {
                retries += 1;
                std::thread::sleep(pause);
            }
            other => return other,
        }
    }
}

fn manager_actor(prompt: &str) -> (tempfile::TempDir, Actor, Receiver<String>) {
    let dir = tempfile::tempdir().unwrap();
    let binary = dir
        .path()
        .join(format!("codex{}", std::env::consts::EXE_SUFFIX));
    fs::copy(env!("CARGO_BIN_EXE_rsi-fixture-manager-preset"), &binary).unwrap();
    // #8329: a sibling test thread's fork can hold the copy's write fd until it execs.
    let mut child = retry_busy(
        || {
            Command::new(&binary)
                .arg("exec")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
        },
        BUSY_PAUSE,
    )
    .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(prompt.as_bytes())
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if tx.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    (dir, Actor(child), rx)
}

fn event(events: &Receiver<String>) -> serde_json::Value {
    serde_json::from_str(&events.recv_timeout(Duration::from_secs(5)).unwrap()).unwrap()
}

#[test]
fn manager_child_stays_live_until_test_releases_confirmed_action() {
    let (dir, mut child, events) = manager_actor("Manager preset child fixture");
    assert_eq!(event(&events)["type"], "thread.started");
    assert_eq!(
        events.recv_timeout(Duration::from_millis(250)),
        Err(RecvTimeoutError::Timeout),
        "child must wait for the test's confirmation release"
    );
    assert_eq!(child.0.try_wait().unwrap(), None);
    fs::write(dir.path().join("manager-child.release"), "confirmed").unwrap();
    assert_eq!(event(&events)["type"], "item.completed");
    assert_eq!(event(&events)["type"], "turn.completed");
    assert_eq!(
        events.recv_timeout(Duration::from_secs(5)),
        Err(RecvTimeoutError::Disconnected)
    );
    assert!(child.0.wait().unwrap().success());
}

#[test]
fn busy_spawn_is_retried_until_the_executable_is_free() {
    let mut busy_left = 3;
    let mut calls = 0;
    let result = retry_busy(
        || {
            calls += 1;
            if busy_left > 0 {
                busy_left -= 1;
                Err(std::io::Error::from(std::io::ErrorKind::ExecutableFileBusy))
            } else {
                Ok(calls)
            }
        },
        Duration::ZERO,
    );
    assert_eq!(result.unwrap(), 4);
}

#[test]
fn busy_spawn_that_never_clears_is_returned_after_bounded_retries() {
    let mut calls = 0;
    let result: std::io::Result<()> = retry_busy(
        || {
            calls += 1;
            Err(std::io::Error::from(std::io::ErrorKind::ExecutableFileBusy))
        },
        Duration::ZERO,
    );
    assert_eq!(
        result.unwrap_err().kind(),
        std::io::ErrorKind::ExecutableFileBusy
    );
    assert_eq!(calls, BUSY_RETRIES + 1);
}

#[test]
fn other_spawn_errors_are_not_retried() {
    let mut calls = 0;
    let result: std::io::Result<()> = retry_busy(
        || {
            calls += 1;
            Err(std::io::Error::from(std::io::ErrorKind::NotFound))
        },
        Duration::ZERO,
    );
    assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::NotFound);
    assert_eq!(calls, 1);
}

#[test]
fn unrelated_manager_fixture_turn_completes_without_release() {
    let (_dir, mut child, events) = manager_actor("An unrelated fixture turn");
    assert_eq!(event(&events)["type"], "thread.started");
    assert_eq!(event(&events)["type"], "item.completed");
    assert_eq!(event(&events)["type"], "turn.completed");
    assert_eq!(
        events.recv_timeout(Duration::from_secs(5)),
        Err(RecvTimeoutError::Disconnected)
    );
    assert!(child.0.wait().unwrap().success());
}
