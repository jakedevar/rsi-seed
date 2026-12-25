//! hub #5502: the daemon side of the one sccache server that owns the shared
//! agent cache (`rsid_leaf::sccache_owner` has the protocol).
//!
//! When `agent_build_sccache_cache_gib` changes (operator `UpdateDaemonConfig`,
//! manager `ProposeDaemonSetting`) or the daemon starts with a cap no finished
//! transition has applied yet, the daemon publishes the cap and, off the async
//! threads, waits until no cached compile is active, stops the running server
//! and waits for its process to exit. The next cached compile starts the one
//! new server with the published cap; it trims the directory to that cap.

use rsid_core::build_slice;
use rsid_leaf::sccache_owner::{self, ServerControl, TransitionOutcome};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long a transition waits for active cached compiles to end. New compiles
/// bypass the cache meanwhile, so only compiles already running hold it.
const DRAIN: Duration = Duration::from_secs(60 * 60);
/// How long a stopped server gets to exit on its own: sccache waits up to 30 s
/// for open connections before it exits.
const EXIT_GRACE: Duration = Duration::from_secs(45);
/// How long a signalled server gets after each signal.
#[cfg(target_os = "linux")]
const SIGNAL_GRACE: Duration = Duration::from_secs(10);
const EXIT_POLL: Duration = Duration::from_millis(100);
/// #5532: how long `sccache --stop-server` may take. It normally returns in
/// about 100 ms; its client waits for the reply with no deadline of its own.
const STOP_COMMAND_LIMIT: Duration = Duration::from_secs(20);
const STOP_POLL: Duration = Duration::from_millis(20);
/// How long a finished stop command's stderr is waited for.
const STDERR_DRAIN: Duration = Duration::from_secs(1);
/// The most stderr kept from a stop command.
const STDERR_LIMIT: usize = 4096;

/// Publish `gib` and, unless a finished transition already applied it, hand
/// the shared cache to a server with that cap in the background. Only the user's own hub daemon does this: a
/// throwaway daemon (a fixture, a test) leaves the user's cache alone.
pub(crate) fn publish_and_transfer(gib: u32, reason: &'static str) {
    if let Some(refusal) = build_slice::write_refusal() {
        tracing::debug!(reason, refusal, "sccache cap left to the hub daemon");
        return;
    }
    let home = rsi_common::identity::home();
    let slot_root = home.join("build-slots");
    let cache_dirs = rsid_core::build_volume::worker_cache_directories(&home);
    if let Err(error) = sccache_owner::publish_cap(&slot_root, gib) {
        tracing::warn!(reason, gib, %error, "could not publish the sccache cap");
        return;
    }
    // A cap already handed over needs nothing; one whose earlier transition
    // did not finish (drain timeout, failed stop, daemon exit) is retried.
    if !sccache_owner::transfer_pending(&slot_root, &cache_dirs) {
        return;
    }
    tracing::info!(
        reason,
        gib,
        "sccache cap published; handing the shared cache over"
    );
    tokio::task::spawn_blocking(move || {
        let mut control = SccacheServers {
            program: which::which("sccache").ok(),
            stop_limit: STOP_COMMAND_LIMIT,
        };
        match sccache_owner::transfer_ownership(&slot_root, &cache_dirs, DRAIN, &mut control) {
            Ok(TransitionOutcome::Stopped { servers }) => tracing::info!(
                reason,
                gib,
                servers,
                "sccache cap transition done; the next cached compile starts the new server"
            ),
            Ok(TransitionOutcome::DrainTimedOut) => tracing::warn!(
                reason,
                gib,
                drain_secs = DRAIN.as_secs(),
                "cached compiles did not end; the running sccache server keeps its old cap \
                 until the next daemon start or cap change retries the handover"
            ),
            Err(error) => tracing::warn!(reason, gib, %error, "sccache cap transition failed"),
        }
    });
}

/// The installed sccache servers on the shared directory.
struct SccacheServers {
    program: Option<PathBuf>,
    stop_limit: Duration,
}

impl ServerControl for SccacheServers {
    fn listening(&mut self, socket: &Path) -> bool {
        sccache_owner::socket_accepts(socket)
    }

    fn stop(&mut self, socket: &Path) -> std::io::Result<()> {
        #[cfg(target_os = "linux")]
        let pid = sccache_owner::server_pid(socket).filter(|pid| is_sccache(*pid));
        let mut unanswered = false;
        if let Some(program) = &self.program {
            // #5532: bounded, so a wedged server that accepts the stop request
            // and never answers cannot hold the transition locks forever.
            match run_stop_command(program, socket, self.stop_limit) {
                StopCommand::Succeeded => {}
                StopCommand::Failed { status, stderr } => tracing::warn!(
                    socket = %socket.display(),
                    %status,
                    %stderr,
                    "sccache --stop-server failed"
                ),
                StopCommand::TimedOut => {
                    unanswered = true;
                    tracing::warn!(
                        socket = %socket.display(),
                        limit_secs = self.stop_limit.as_secs_f64(),
                        "sccache --stop-server did not return in time; it was killed"
                    );
                }
                StopCommand::NotRun(error) => {
                    tracing::warn!(%error, "could not run sccache --stop-server");
                }
            }
        }
        #[cfg(target_os = "linux")]
        if let Some(pid) = pid {
            // A server that never answered the stop will not exit on its own:
            // escalate against the verified sccache pid at once.
            let grace = if unanswered {
                Duration::ZERO
            } else {
                EXIT_GRACE
            };
            return wait_for_exit(pid, grace);
        }
        if unanswered {
            return Err(std::io::Error::other(format!(
                "the sccache server on {} did not answer --stop-server within {:?} and its \
                 process could not be verified; the cap stays pending",
                socket.display(),
                self.stop_limit
            )));
        }
        wait_until_not_accepting(socket)
    }
}

/// The outcome of one bounded `sccache --stop-server` (#5532).
#[derive(Debug)]
enum StopCommand {
    Succeeded,
    Failed {
        status: std::process::ExitStatus,
        stderr: String,
    },
    /// It did not exit within the limit; it was killed and reaped.
    TimedOut,
    NotRun(std::io::Error),
}

fn run_stop_command(program: &Path, socket: &Path, limit: Duration) -> StopCommand {
    let mut command = std::process::Command::new(program);
    command
        .arg("--stop-server")
        .env("SCCACHE_SERVER_UDS", socket)
        .env(
            "SCCACHE_DIR",
            socket.parent().expect("cache socket has a parent"),
        );
    run_bounded(command, limit)
}

/// Run `command` for at most `limit`: past it the child is killed and reaped.
/// Its stderr is read by a helper thread into a bounded buffer, so a pipe a
/// descendant keeps open never blocks the caller either: after the exit the
/// caller waits at most [`STDERR_DRAIN`] for the rest.
fn run_bounded(mut command: std::process::Command, limit: Duration) -> StopCommand {
    use std::io::Read;
    use std::sync::{Arc, Mutex, mpsc};
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return StopCommand::NotRun(error),
    };
    let captured = Arc::new(Mutex::new(Vec::new()));
    let (done_tx, done_rx) = mpsc::channel::<()>();
    if let Some(mut pipe) = child.stderr.take() {
        let captured = Arc::clone(&captured);
        std::thread::spawn(move || {
            let mut chunk = [0_u8; 1024];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        let mut buffer = captured.lock().unwrap_or_else(|e| e.into_inner());
                        let room = STDERR_LIMIT.saturating_sub(buffer.len());
                        buffer.extend_from_slice(&chunk[..read.min(room)]);
                    }
                }
            }
            let _ = done_tx.send(());
        });
    }
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(STOP_POLL),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return StopCommand::TimedOut;
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return StopCommand::NotRun(error);
            }
        }
    };
    if status.success() {
        return StopCommand::Succeeded;
    }
    let _ = done_rx.recv_timeout(STDERR_DRAIN);
    let stderr = {
        let buffer = captured.lock().unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(&buffer).trim().to_string()
    };
    StopCommand::Failed { status, stderr }
}

/// Whether `pid` runs sccache (never signal anything else).
#[cfg(target_os = "linux")]
fn is_sccache(pid: i32) -> bool {
    pid != std::process::id() as i32
        && std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .is_ok_and(|comm| comm.trim().starts_with("sccache"))
}

fn poll_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(EXIT_POLL);
    }
}

/// Wait for the server process to exit; a server stuck in shutdown is ended
/// (no cached compile is active, so only an unfinished cache write is lost,
/// and the next server removes its temporary file).
#[cfg(target_os = "linux")]
fn wait_for_exit(pid: i32, grace: Duration) -> std::io::Result<()> {
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;
    let exited = || sccache_owner::process_exited(pid);
    if poll_until(grace, exited) {
        return Ok(());
    }
    for signal in [Signal::SIGTERM, Signal::SIGKILL] {
        tracing::warn!(
            pid,
            ?signal,
            "sccache server did not exit after --stop-server"
        );
        let _ = kill(Pid::from_raw(pid), signal);
        if poll_until(SIGNAL_GRACE, exited) {
            return Ok(());
        }
    }
    Err(std::io::Error::other(format!(
        "sccache server {pid} did not exit"
    )))
}

/// Without the server's pid: wait until it stops accepting, then for the
/// connection drain sccache allows itself before it exits.
fn wait_until_not_accepting(socket: &Path) -> std::io::Result<()> {
    if !poll_until(EXIT_GRACE, || !sccache_owner::socket_accepts(socket)) {
        return Err(std::io::Error::other(format!(
            "sccache server on {} is still accepting",
            socket.display()
        )));
    }
    std::thread::sleep(Duration::from_secs(31));
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn gone(pid: i32) -> bool {
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_err()
    }

    fn read_pid(path: &Path) -> i32 {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(pid) = std::fs::read_to_string(path)
                .ok()
                .and_then(|text| text.trim().parse().ok())
            {
                return pid;
            }
            assert!(Instant::now() < deadline, "no pid in {}", path.display());
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// #5532: a stop command that never returns is killed and reaped at the
    /// limit instead of blocking the caller.
    #[test]
    fn a_stop_command_that_hangs_is_killed_and_reaped_at_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let mut command = std::process::Command::new("sh");
        command.arg("-c").arg(format!(
            "echo $$ > '{}'; exec sleep 600",
            pid_file.display()
        ));
        let started = Instant::now();
        let outcome = run_bounded(command, Duration::from_secs(2));
        assert!(matches!(outcome, StopCommand::TimedOut), "{outcome:?}");
        assert!(started.elapsed() < Duration::from_secs(30));
        let pid = read_pid(&pid_file);
        assert!(gone(pid), "the hung stop command {pid} was reaped");
    }

    /// A failed stop reports its stderr, and a descendant that keeps the
    /// stderr pipe open does not block the caller.
    #[test]
    fn a_failed_stop_reports_its_stderr_even_when_a_descendant_holds_the_pipe() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("descendant");
        let mut command = std::process::Command::new("sh");
        command.arg("-c").arg(format!(
            "sleep 600 & echo $! > '{}'; echo refused >&2; exit 3",
            pid_file.display()
        ));
        let started = Instant::now();
        let outcome = run_bounded(command, Duration::from_secs(30));
        let descendant = read_pid(&pid_file);
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(descendant),
            nix::sys::signal::Signal::SIGKILL,
        );
        assert!(started.elapsed() < Duration::from_secs(30));
        match outcome {
            StopCommand::Failed { status, stderr } => {
                assert_eq!(status.code(), Some(3));
                assert_eq!(stderr, "refused");
            }
            other => panic!("{other:?}"),
        }
    }

    /// The handover's stop against a server that accepts and never answers
    /// (here an unverifiable listener owned by the test) with a stop client
    /// that hangs: it returns a bounded error instead of holding the locks.
    #[test]
    fn stopping_a_wedged_server_with_a_hanging_stop_client_fails_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("server.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let pid_file = dir.path().join("pid");
        let program = dir.path().join("sccache");
        // Written by a child process, so no descriptor open for writing is
        // inherited by a concurrent spawn (ETXTBSY).
        let wrote = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!(
                "printf '#!/bin/sh\\necho $$ > \"%s\"\\nexec sleep 600\\n' '{}' > '{}' && chmod +x '{}'",
                pid_file.display(),
                program.display(),
                program.display()
            ))
            .status()
            .unwrap();
        assert!(wrote.success());
        let mut control = SccacheServers {
            program: Some(program),
            stop_limit: Duration::from_secs(2),
        };
        assert!(control.listening(&socket));
        let started = Instant::now();
        let error = control.stop(&socket).expect_err("a bounded failure");
        assert!(started.elapsed() < Duration::from_secs(30));
        assert!(
            error.to_string().contains("did not answer --stop-server"),
            "{error}"
        );
        let pid = read_pid(&pid_file);
        assert!(gone(pid), "the hung stop client {pid} was reaped");
    }
}
