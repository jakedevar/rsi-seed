//! Bounded retry of a spawn that fails `ETXTBSY` (#6385).
//!
//! An execution copy of a verified tool is written and then exec'd at once. A
//! child the daemon forks meanwhile inherits the write descriptor until its own
//! exec, so the exec of the fresh file can fail "Text file busy" (errno 26)
//! although nothing is wrong. The window closes within milliseconds, so a few
//! short retries recover; any other error, and a persistent busy file, is
//! returned unchanged. The bytes exec'd are never touched here.

use std::io;
use std::time::{Duration, Instant};

/// Attempts after the first one.
const RETRIES: u32 = 5;
const FIRST_BACKOFF: Duration = Duration::from_millis(20);
const MAX_BACKOFF: Duration = Duration::from_millis(200);

/// How long a fresh copy may stay open for writing elsewhere before callers
/// stop waiting and rely on [`retry_busy`] (#6395).
pub const SETTLE_BOUND: Duration = Duration::from_secs(3);

/// Wait until no process holds `path` open for writing; `true` once none does.
///
/// This closes the cause of the #6385 race at the copy step. The writer closes
/// its own handle before this runs, but a child the daemon forked meanwhile
/// holds an inherited copy until its exec. Once no writer exists and the
/// writer's handle is closed, no later fork can inherit one (the path is a
/// fresh private file), so every later exec of it is safe.
///
/// On Linux a read lease (`F_SETLEASE`, `F_RDLCK`) is refused (`EAGAIN` or
/// `EBUSY`) while another open file description is writable; it is released at
/// once, and an unprivileged owner may take it. Where the lease cannot be asked
/// (other platforms, a filesystem without leases, a file not ours), this
/// returns `true` immediately and [`retry_busy`] stays the guard.
pub fn wait_for_no_writers(path: &std::path::Path, bound: Duration) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let Ok(file) = std::fs::File::open(path) else {
            return true;
        };
        let deadline = std::time::Instant::now() + bound;
        let mut pause = Duration::from_millis(2);
        loop {
            // SAFETY: `fcntl` on a descriptor `file` owns for this whole call.
            let taken = unsafe {
                nix::libc::fcntl(file.as_raw_fd(), nix::libc::F_SETLEASE, nix::libc::F_RDLCK)
            };
            if taken == 0 {
                // SAFETY: as above; releasing the lease cannot matter if it fails.
                unsafe {
                    nix::libc::fcntl(file.as_raw_fd(), nix::libc::F_SETLEASE, nix::libc::F_UNLCK);
                }
                return true;
            }
            let busy = matches!(
                io::Error::last_os_error().raw_os_error(),
                Some(nix::libc::EAGAIN | nix::libc::EBUSY)
            );
            if !busy {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_millis(50));
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (path, bound);
        true
    }
}

/// The exec target is open for writing elsewhere (`ETXTBSY`).
pub fn is_exec_busy(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::ExecutableFileBusy
}

/// Run `attempt`; while it fails `ETXTBSY`, `pause` and run it again, at most
/// [`RETRIES`] more times with a doubling backoff capped at 200 ms.
pub fn retry_busy<T>(
    attempt: impl FnMut() -> io::Result<T>,
    pause: impl FnMut(Duration),
) -> io::Result<T> {
    retry_busy_before(None, attempt, pause)
}

/// #8570: no attempt starts and no pause runs past the caller's deadline; a refused attempt is `TimedOut`.
pub fn retry_busy_until<T>(
    deadline: Instant,
    attempt: impl FnMut() -> io::Result<T>,
    pause: impl FnMut(Duration),
) -> io::Result<T> {
    retry_busy_before(Some(deadline), attempt, pause)
}

fn retry_busy_before<T>(
    deadline: Option<Instant>,
    mut attempt: impl FnMut() -> io::Result<T>,
    mut pause: impl FnMut(Duration),
) -> io::Result<T> {
    let mut backoff = FIRST_BACKOFF;
    let mut retries = 0;
    loop {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the deadline passed before the spawn",
            ));
        }
        match attempt() {
            Err(error) if is_exec_busy(&error) && retries < RETRIES => {
                retries += 1;
                pause(deadline.map_or(backoff, |deadline| {
                    backoff.min(deadline.saturating_duration_since(Instant::now()))
                }));
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
            outcome => return outcome,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn busy() -> io::Error {
        io::Error::from_raw_os_error(26)
    }

    #[test]
    fn errno_26_is_busy_and_others_are_not() {
        assert!(is_exec_busy(&busy()));
        assert!(!is_exec_busy(&io::Error::from(io::ErrorKind::NotFound)));
    }

    #[test]
    fn a_busy_spawn_is_retried_until_it_succeeds() {
        let mut calls = 0;
        let mut pauses = Vec::new();
        let outcome = retry_busy(
            || {
                calls += 1;
                if calls < 3 { Err(busy()) } else { Ok(calls) }
            },
            |pause| pauses.push(pause),
        );
        assert_eq!(outcome.unwrap(), 3);
        assert_eq!(pauses, [FIRST_BACKOFF, FIRST_BACKOFF * 2]);
    }

    #[test]
    fn a_persistently_busy_spawn_fails_after_the_bound() {
        let mut calls = 0;
        let outcome: io::Result<()> = retry_busy(
            || {
                calls += 1;
                Err(busy())
            },
            |_| {},
        );
        assert!(is_exec_busy(&outcome.unwrap_err()));
        assert_eq!(calls, RETRIES + 1);
    }

    /// A script whose write handle is still open: the fork-inherited writer of
    /// #6385, held here by the test instead of a racing child.
    #[cfg(target_os = "linux")]
    fn script_held_for_writing(dir: &std::path::Path) -> (std::path::PathBuf, std::fs::File) {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("tool");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(b"#!/bin/sh\nexit 0\n").unwrap();
        file.set_permissions(std::fs::Permissions::from_mode(0o500))
            .unwrap();
        (path, file)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_copy_held_for_writing_is_busy_until_the_settle_wait_sees_it_closed() {
        let dir = tempfile::tempdir().unwrap();
        let (path, writer) = script_held_for_writing(dir.path());
        let busy = std::process::Command::new(&path).spawn().unwrap_err();
        assert!(is_exec_busy(&busy), "{busy}");
        assert!(!wait_for_no_writers(&path, Duration::from_millis(30)));

        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(writer);
        });
        assert!(wait_for_no_writers(&path, Duration::from_secs(5)));
        release.join().unwrap();
        let status = std::process::Command::new(&path).status().unwrap();
        assert!(status.success());
    }

    #[test]
    fn a_missing_path_does_not_wait() {
        let dir = tempfile::tempdir().unwrap();
        assert!(wait_for_no_writers(
            &dir.path().join("absent"),
            Duration::from_secs(5)
        ));
    }

    #[test]
    fn a_spent_deadline_starts_no_attempt_8570() {
        let outcome: io::Result<()> = retry_busy_until(
            Instant::now(),
            || panic!("no spawn after the deadline"),
            |_| panic!("no pause after the deadline"),
        );
        assert_eq!(outcome.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn a_busy_retry_stops_at_the_deadline_and_never_pauses_past_it_8570() {
        let deadline = Instant::now() + FIRST_BACKOFF * 2;
        let mut calls = 0;
        let outcome: io::Result<()> = retry_busy_until(
            deadline,
            || {
                calls += 1;
                Err(busy())
            },
            std::thread::sleep,
        );
        assert_eq!(outcome.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(calls < RETRIES + 1, "{calls} attempts");
        assert!(
            Instant::now() < deadline + FIRST_BACKOFF * 15,
            "the retry ran past the deadline"
        );
    }

    #[test]
    fn another_error_is_not_retried() {
        let mut calls = 0;
        let outcome: io::Result<()> = retry_busy(
            || {
                calls += 1;
                Err(io::Error::from(io::ErrorKind::NotFound))
            },
            |_| panic!("only ETXTBSY pauses"),
        );
        assert_eq!(outcome.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(calls, 1);
    }
}
