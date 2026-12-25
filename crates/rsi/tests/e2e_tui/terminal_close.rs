#[cfg(unix)]
use super::*;
#[cfg(unix)]
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
#[cfg(unix)]
use std::io::Read;
#[cfg(unix)]
use std::os::fd::BorrowedFd;

#[cfg(unix)]
struct PtyChildGuard {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    exited: bool,
}

#[cfg(unix)]
impl PtyChildGuard {
    fn new(child: Box<dyn portable_pty::Child + Send + Sync>) -> Self {
        Self {
            child,
            exited: false,
        }
    }

    fn try_wait(&mut self) -> E2eResult<Option<portable_pty::ExitStatus>> {
        let status = self
            .child
            .try_wait()
            .map_err(|error| test_error(format!("try_wait failed: {error}")))?;
        if status.is_some() {
            self.exited = true;
        }
        Ok(status)
    }
}

#[cfg(unix)]
impl Drop for PtyChildGuard {
    fn drop(&mut self) {
        if self.exited {
            return;
        }
        if let Some(pid) = self
            .child
            .process_id()
            .and_then(|raw| i32::try_from(raw).ok())
            .and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(unix)]
fn drain_ready_master(master_raw_fd: i32, reader: &mut dyn Read) {
    // SAFETY: caller holds `pair.master` open across this poll.
    let borrowed = unsafe { BorrowedFd::borrow_raw(master_raw_fd) };
    let timeout = rustix::event::Timespec {
        tv_sec: 0,
        tv_nsec: 20_000_000,
    };
    let mut poll_fd = [rustix::event::PollFd::from_borrowed_fd(
        borrowed,
        rustix::event::PollFlags::IN,
    )];
    if rustix::event::poll(&mut poll_fd, Some(&timeout)).is_ok()
        && poll_fd[0].revents().contains(rustix::event::PollFlags::IN)
    {
        let mut buf = [0u8; 4096];
        let _ = reader.read(&mut buf);
    }
}

#[cfg(unix)]
fn read_tui_log(home_dir: &Path) -> String {
    fs::read_to_string(
        home_dir
            .join(rsi_common::identity::HOME_DIR_NAME)
            .join("tui.log"),
    )
    .unwrap_or_default()
}

#[cfg(unix)]
fn run_terminal_close_case(
    label: &str,
    cmd: CommandBuilder,
    require_watchdog_log: bool,
) -> E2eResult<()> {
    let temp = tempfile::Builder::new()
        .prefix("rsi-term-close-")
        .tempdir_in("/tmp")?;
    let home_dir = temp.path().join("home");
    fs::create_dir(&home_dir)?;
    let draw_stats = temp.path().join("draw-stats.json");
    let socket_path = temp.path().join("missing-daemon.sock");

    let mut cmd = cmd;
    cmd.env("HOME", &home_dir);
    cmd.env(rsi_common::identity::ENV_DAEMON_SOCKET_PATH, &socket_path);
    cmd.env("SEED_DRAW_STATS_FILE", &draw_stats);
    cmd.env(rsi_common::identity::ENV_SESSION_TOKEN, "");
    cmd.env("TERM", "xterm-256color");
    cmd.env("LANG", "C.UTF-8");

    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|error| test_error(format!("{label}: openpty failed: {error}")))?;
    let child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|error| test_error(format!("{label}: spawn failed: {error}")))?;
    drop(pair.slave);
    let mut child = PtyChildGuard::new(child);

    let master_raw_fd = pair
        .master
        .as_raw_fd()
        .ok_or_else(|| test_error(format!("{label}: master PTY missing raw fd")))?;
    let mut reader = pair
        .master
        .try_clone_reader()
        .map_err(|error| test_error(format!("{label}: clone master reader failed: {error}")))?;

    let ready_deadline = Instant::now() + Duration::from_secs(10);
    while !draw_stats.exists() {
        if let Some(status) = child.try_wait()? {
            return Err(test_error(format!(
                "{label}: exited before entering event loop with {status:?}\ntui.log:\n{}",
                read_tui_log(&home_dir)
            )));
        }
        if Instant::now() >= ready_deadline {
            return Err(test_error(format!(
                "{label}: TUI never wrote draw stats within 10s\ntui.log:\n{}",
                read_tui_log(&home_dir)
            )));
        }
        drain_ready_master(master_raw_fd, reader.as_mut());
    }

    drop(reader);
    drop(pair.master);

    let exit_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait()? {
            let log = read_tui_log(&home_dir);
            if status.exit_code() != 0 {
                return Err(test_error(format!(
                    "{label}: expected exit code 0 after terminal close, got {} ({status:?})\ntui.log:\n{log}",
                    status.exit_code(),
                )));
            }
            if !log.contains("rsi TUI exited cleanly") && !log.contains("forcing exit") {
                return Err(test_error(format!(
                    "{label}: expected clean or forced-watchdog exit in tui.log\ntui.log:\n{log}"
                )));
            }
            if require_watchdog_log
                && !log.contains("controlling terminal closed; requesting TUI exit")
            {
                return Err(test_error(format!(
                    "{label}: expected watchdog log line in tui.log\ntui.log:\n{log}"
                )));
            }
            return Ok(());
        }
        if Instant::now() >= exit_deadline {
            return Err(test_error(format!(
                "{label}: TUI stayed alive for 5s after terminal close\ntui.log:\n{}",
                read_tui_log(&home_dir)
            )));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[cfg(unix)]
#[test]
fn test_e2e_terminal_close_session_leader_exits_cleanly() -> E2eResult<()> {
    if std::env::var("RSI_E2E").unwrap_or_default() != "1" {
        return Ok(());
    }
    let cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_seed"));
    run_terminal_close_case("session-leader", cmd, false)
}

#[cfg(unix)]
#[test]
fn test_e2e_terminal_close_hup_ignored_parent_exits_cleanly() -> E2eResult<()> {
    if std::env::var("RSI_E2E").unwrap_or_default() != "1" {
        return Ok(());
    }
    let mut cmd = CommandBuilder::new("/bin/sh");
    cmd.args(["-c", "trap '' HUP; \"$1\"", "_", env!("CARGO_BIN_EXE_seed")]);
    run_terminal_close_case("hup-ignored-parent", cmd, false)
}

#[cfg(unix)]
#[test]
fn test_e2e_terminal_close_hup_ignored_stdout_dev_null_exits_cleanly() -> E2eResult<()> {
    if std::env::var("RSI_E2E").unwrap_or_default() != "1" {
        return Ok(());
    }
    let mut cmd = CommandBuilder::new("/bin/sh");
    cmd.args([
        "-c",
        "trap '' HUP; \"$1\" >/dev/null",
        "_",
        env!("CARGO_BIN_EXE_seed"),
    ]);
    run_terminal_close_case("hup-ignored-stdout-dev-null", cmd, true)
}
