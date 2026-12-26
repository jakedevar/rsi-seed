#[cfg(unix)]
use std::os::fd::AsFd;
#[cfg(unix)]
use std::sync::{Arc, Condvar, Mutex};
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
const POLL_INTERVAL: Duration = Duration::from_millis(500);
#[cfg(unix)]
const FORCE_EXIT_GRACE: Duration = Duration::from_secs(2);

pub struct TerminalWatchdog {
    #[cfg(unix)]
    rx: Option<tokio::sync::watch::Receiver<bool>>,
    #[cfg(unix)]
    shutdown: Option<Arc<(Mutex<bool>, Condvar)>>,
}

impl TerminalWatchdog {
    pub fn start() -> Self {
        #[cfg(unix)]
        {
            let Some(tty) = WatchedTty::open() else {
                return Self {
                    rx: None,
                    shutdown: None,
                };
            };
            Self::start_for_tty(tty, POLL_INTERVAL, FORCE_EXIT_GRACE, || {
                std::process::exit(0);
            })
        }
        #[cfg(not(unix))]
        {
            Self {}
        }
    }

    #[cfg(unix)]
    fn start_for_tty(
        tty: WatchedTty,
        poll_interval: Duration,
        force_exit_grace: Duration,
        on_force_exit: impl FnOnce() + Send + 'static,
    ) -> Self {
        let poll_supported = poll_terminal_flags(tty.as_fd())
            .is_ok_and(|revents| !revents.contains(rustix::event::PollFlags::NVAL));
        let (tx, rx) = tokio::sync::watch::channel(false);
        let shutdown = Arc::new((Mutex::new(false), Condvar::new()));
        let thread_shutdown = Arc::clone(&shutdown);

        // #8735: crossterm's Unix reader loops forever on dead PTY EOF/EIO; watch the tty off-runtime.
        let spawned = std::thread::Builder::new()
            .name("rsi-tty-watchdog".to_string())
            .spawn(move || {
                watch_tty_loop(
                    &tty,
                    poll_supported,
                    poll_interval,
                    force_exit_grace,
                    &tx,
                    &thread_shutdown,
                    on_force_exit,
                );
            });

        match spawned {
            Ok(_) => Self {
                rx: Some(rx),
                shutdown: Some(shutdown),
            },
            Err(error) => {
                tracing::warn!(%error, "failed to spawn terminal watchdog thread");
                Self {
                    rx: None,
                    shutdown: None,
                }
            }
        }
    }

    pub async fn closed(&mut self) {
        #[cfg(unix)]
        {
            match self.rx.as_mut() {
                Some(rx) => {
                    if rx.wait_for(|&gone| gone).await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
                None => std::future::pending().await,
            }
        }
        #[cfg(not(unix))]
        {
            std::future::pending().await
        }
    }
}

#[cfg(unix)]
impl Drop for TerminalWatchdog {
    fn drop(&mut self) {
        if let Some(shutdown) = &self.shutdown {
            let (lock, cvar) = &**shutdown;
            *lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
            cvar.notify_all();
        }
    }
}

#[cfg(unix)]
enum WatchedTty {
    Stdin,
    File(std::fs::File),
}

#[cfg(unix)]
impl WatchedTty {
    fn open() -> Option<Self> {
        if rustix::termios::isatty(rustix::stdio::stdin()) {
            return Some(Self::Stdin);
        }
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .ok()
            .map(Self::File)
    }

    fn as_fd(&self) -> rustix::fd::BorrowedFd<'_> {
        match self {
            Self::Stdin => rustix::stdio::stdin(),
            Self::File(file) => file.as_fd(),
        }
    }
}

#[cfg(unix)]
fn wait_for_stop(shutdown: &(Mutex<bool>, Condvar), duration: Duration) -> bool {
    let (lock, cvar) = shutdown;
    let guard = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (guard, _) = cvar
        .wait_timeout_while(guard, duration, |stopped| !*stopped)
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *guard
}

#[cfg(unix)]
fn watch_tty_loop(
    tty: &WatchedTty,
    poll_supported: bool,
    poll_interval: Duration,
    force_exit_grace: Duration,
    tx: &tokio::sync::watch::Sender<bool>,
    shutdown: &(Mutex<bool>, Condvar),
    on_force_exit: impl FnOnce(),
) {
    loop {
        if terminal_is_gone(tty.as_fd(), poll_supported) {
            tracing::info!("controlling terminal closed; requesting TUI exit");
            let _ = tx.send(true);
            if !wait_for_stop(shutdown, force_exit_grace) {
                tracing::warn!(
                    grace_ms = force_exit_grace.as_millis(),
                    "TUI did not exit within grace period after terminal close; forcing exit"
                );
                on_force_exit();
            }
            return;
        }
        if wait_for_stop(shutdown, poll_interval) {
            return;
        }
    }
}

#[cfg(unix)]
fn poll_terminal_flags(
    fd: rustix::fd::BorrowedFd<'_>,
) -> Result<rustix::event::PollFlags, rustix::io::Errno> {
    let zero = rustix::event::Timespec::default();
    let mut poll_fd = [rustix::event::PollFd::from_borrowed_fd(
        fd,
        rustix::event::PollFlags::IN,
    )];
    loop {
        match rustix::event::poll(&mut poll_fd, Some(&zero)) {
            Ok(_) => return Ok(poll_fd[0].revents()),
            Err(rustix::io::Errno::INTR) => {}
            Err(err) => return Err(err),
        }
    }
}

#[cfg(unix)]
fn tcgetattr_alive(fd: rustix::fd::BorrowedFd<'_>) -> bool {
    loop {
        match rustix::termios::tcgetattr(fd) {
            Ok(_) => return true,
            Err(rustix::io::Errno::INTR) => {}
            Err(_) => return false,
        }
    }
}

#[cfg(unix)]
fn terminal_is_gone(fd: rustix::fd::BorrowedFd<'_>, poll_supported: bool) -> bool {
    if !tcgetattr_alive(fd) {
        return true;
    }
    if !poll_supported {
        return false;
    }
    match poll_terminal_flags(fd) {
        Ok(revents) => revents.intersects(
            rustix::event::PollFlags::HUP
                | rustix::event::PollFlags::ERR
                | rustix::event::PollFlags::NVAL,
        ),
        Err(rustix::io::Errno::BADF) => true,
        Err(_) => false,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use portable_pty::{PtySize, native_pty_system};
    use std::error::Error;
    use std::sync::atomic::{AtomicBool, Ordering};

    type TestResult = Result<(), Box<dyn Error>>;

    fn open_pty_slave_file()
    -> Result<(Box<dyn portable_pty::MasterPty + Send>, std::fs::File), Box<dyn Error>> {
        let pty_system = native_pty_system();
        let pair = pty_system.openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        let name = pair
            .master
            .tty_name()
            .ok_or("pty master missing slave tty name")?;
        let slave_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(name)?;
        drop(pair.slave);
        Ok((pair.master, slave_file))
    }

    #[test]
    fn terminal_is_gone_tracks_pty_master_lifetime() -> TestResult {
        let (master, slave) = open_pty_slave_file()?;
        assert!(!terminal_is_gone(slave.as_fd(), true));
        drop(master);
        let gone = (0..200).any(|attempt| {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(10));
            }
            terminal_is_gone(slave.as_fd(), true)
        });
        assert!(
            gone,
            "the slave did not report the hang-up within two seconds of the master's drop"
        );
        Ok(())
    }

    #[tokio::test]
    async fn watchdog_signals_closed_and_skips_force_exit_when_dropped_in_grace() -> TestResult {
        let (master, slave) = open_pty_slave_file()?;
        let forced = Arc::new(AtomicBool::new(false));
        let forced_flag = Arc::clone(&forced);
        let mut watchdog = TerminalWatchdog::start_for_tty(
            WatchedTty::File(slave),
            Duration::from_millis(20),
            Duration::from_millis(300),
            move || {
                forced_flag.store(true, Ordering::SeqCst);
            },
        );

        assert!(
            tokio::time::timeout(Duration::from_millis(80), watchdog.closed())
                .await
                .is_err()
        );

        drop(master);
        tokio::time::timeout(Duration::from_secs(1), watchdog.closed()).await?;
        drop(watchdog);

        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(!forced.load(Ordering::SeqCst));
        Ok(())
    }

    #[tokio::test]
    async fn watchdog_forces_exit_when_event_loop_stays_wedged() -> TestResult {
        let (master, slave) = open_pty_slave_file()?;
        let (forced_tx, forced_rx) = tokio::sync::oneshot::channel();
        let watchdog = TerminalWatchdog::start_for_tty(
            WatchedTty::File(slave),
            Duration::from_millis(20),
            Duration::from_millis(100),
            move || {
                let _ = forced_tx.send(());
            },
        );

        drop(master);
        tokio::time::timeout(Duration::from_secs(1), forced_rx).await??;
        drop(watchdog);
        Ok(())
    }

    #[tokio::test]
    async fn watchdog_stops_cleanly_while_terminal_is_alive() -> TestResult {
        let (_master, slave) = open_pty_slave_file()?;
        let forced = Arc::new(AtomicBool::new(false));
        let forced_flag = Arc::clone(&forced);
        let watchdog = TerminalWatchdog::start_for_tty(
            WatchedTty::File(slave),
            Duration::from_millis(20),
            Duration::from_millis(50),
            move || {
                forced_flag.store(true, Ordering::SeqCst);
            },
        );
        drop(watchdog);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!forced.load(Ordering::SeqCst));
        Ok(())
    }
}
