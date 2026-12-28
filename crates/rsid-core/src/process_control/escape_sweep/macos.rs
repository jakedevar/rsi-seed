//! The macOS shell of the escape sweep (#7310): libproc reads of the daemon
//! uid's process table and an incarnation-fenced SIGKILL. The decisions are
//! [`claim`](super::claim).

use super::claim::{Leader, Marked, Row, claim, is_system_service_path, pid_list};
use crate::libproc_macos::{
    audit_token, executable, exited, list_pids, procargs_environment, process_arguments,
    process_snapshot, signal_audit_token,
};
use nix::libc;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The largest argument record read for the marker; a larger one is unreadable
/// (and so reported as unproven, never skipped).
const ENV_MAX_BYTES: usize = 2 * 1024 * 1024;
/// Table reads one sweep makes at most: a read that owns nothing alive ends it.
const MAX_PASSES: usize = 8;
const PASS_DELAY: Duration = Duration::from_millis(20);
/// Most incarnations one launch records. Beyond it the sweep still owns what it
/// recorded and what the marker, links and groups name, and reports the cut.
const MAX_RECORDED: usize = 4096;

/// What one sweep did and could not prove.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SweepReport {
    /// Processes SIGKILLed (each as the incarnation read in the table).
    pub signalled: usize,
    /// Orphans with a withheld environment set aside as plainly not the worker's (a system
    /// service, or a member of an older session). Counted, not a gap: the report does not claim
    /// to have proven them unrelated beyond that.
    pub set_aside: usize,
    /// Why the sweep cannot claim every descendant is gone: orphans whose
    /// environment is withheld, a survivor, a refused signal, a table that could
    /// not be read or a cut record. `None` only when nothing was left unproven.
    pub coverage_gap: Option<String>,
}

impl SweepReport {
    /// Log the outcome: a warning when coverage is incomplete (never claiming every process gone),
    /// else an info line when something was reaped.
    pub fn log(&self, why: &str) {
        if let Some(gap) = &self.coverage_gap {
            tracing::warn!(
                target: "rsid::signal",
                reason = why,
                signalled = self.signalled,
                set_aside = self.set_aside,
                gap = gap.as_str(),
                "worker descendants: coverage is not complete, not claiming every process gone",
            );
        } else if self.signalled > 0 {
            tracing::info!(
                target: "rsid::signal",
                reason = why,
                signalled = self.signalled,
                "reaped worker descendants that left the process group",
            );
        }
    }
}

/// The incarnations (pid, start micros) one launch's descendants were recorded
/// as while they linked to the leader, shared by every clone of its sweep.
#[derive(Debug, Clone, Default)]
pub(super) struct Recorded {
    seen: Arc<Mutex<BTreeMap<i32, u64>>>,
    cut: Arc<std::sync::atomic::AtomicBool>,
}

impl Recorded {
    fn snapshot(&self) -> Vec<(i32, u64)> {
        let seen = self
            .seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        seen.iter().map(|(pid, started)| (*pid, *started)).collect()
    }
}

/// The run marker a still-live process carries, read from its environment only while its pid
/// names the incarnation that started at `started` (before and after the read). The marker is
/// what a restart loses; a process the daemon did not keep (a shim) still holds it (#7350 W1).
pub(super) fn read_marker(pid: i32, started: u64) -> Result<String, String> {
    let live = |pid: i32| {
        process_snapshot(pid)
            .ok()
            .filter(|snapshot| !snapshot.zombie)
            .filter(|snapshot| snapshot.uid == nix::unistd::Uid::effective().as_raw())
            .map(|snapshot| snapshot.started_micros)
    };
    if live(pid) != Some(started) {
        return Err(format!(
            "process {pid} is gone or is not the incarnation recorded at its custody"
        ));
    }
    let record = process_arguments(pid, ENV_MAX_BYTES)
        .map_err(|code| format!("process {pid}'s arguments could not be read (errno {code})"))?;
    let environment = procargs_environment(&record)
        .filter(|environment| !environment.is_empty())
        .ok_or_else(|| format!("process {pid}'s environment is withheld"))?;
    let prefix = format!("{}=", super::ESCAPE_SWEEP_ENV).into_bytes();
    let marker = environment
        .split(|byte| *byte == 0)
        .find_map(|entry| entry.strip_prefix(prefix.as_slice()))
        .and_then(|value| std::str::from_utf8(value).ok())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("process {pid} carries no sweep marker"))?;
    if live(pid) != Some(started) {
        return Err(format!("process {pid} changed while its marker was read"));
    }
    Ok(marker)
}

fn marker_entry(marker: &str) -> Vec<u8> {
    format!("{}={marker}", super::ESCAPE_SWEEP_ENV).into_bytes()
}

/// `getsid(pid)`, 0 when unreadable (a row whose session cannot be read claims
/// nothing through it).
fn session_of(pid: i32) -> i32 {
    // SAFETY: getsid reads one process's session id.
    unsafe { libc::getsid(pid) }.max(0)
}

/// Every live process of the daemon's uid, each bound to one incarnation: its
/// start time is read before and after its other reads, and a row whose pid
/// named another process in between is dropped. The environment is read only
/// when `marker` is given; the kernel withholds a platform binary's, which
/// marks the row [`Marked::Unreadable`]. The second value counts the processes
/// that could not be read at all.
fn read_table(marker: Option<&[u8]>) -> Result<(Vec<Row>, usize), String> {
    let pids = list_pids().ok_or_else(|| "cannot list the host's processes".to_string())?;
    let uid = nix::unistd::Uid::effective().as_raw();
    let mut rows = Vec::new();
    let mut unreadable = 0_usize;
    for pid in pids.into_iter().filter(|pid| *pid > 1) {
        let first = match process_snapshot(pid) {
            Ok(snapshot) => snapshot,
            Err(code) if exited(code) || code == libc::EPERM => continue,
            Err(_) => {
                unreadable += 1;
                continue;
            }
        };
        if first.uid != uid || first.zombie {
            continue;
        }
        let sid = session_of(pid);
        let marked = match marker {
            None => Marked::Unreadable,
            Some(marker) => match process_arguments(pid, ENV_MAX_BYTES) {
                // An empty environment is what the kernel shows for a process that
                // withholds it; a real process with none is rarer than that.
                Ok(record) => match procargs_environment(&record) {
                    Some(environment) if !environment.is_empty() => {
                        if environment
                            .split(|byte| *byte == 0)
                            .any(|entry| entry == marker)
                        {
                            Marked::Yes
                        } else {
                            Marked::No
                        }
                    }
                    _ => Marked::Unreadable,
                },
                Err(code) if exited(code) => continue,
                Err(_) => Marked::Unreadable,
            },
        };
        // Only an orphan whose environment is withheld can end up unproven, and only it needs
        // to be told apart from what launchd starts on demand.
        let system = marked == Marked::Unreadable
            && executable(pid)
                .ok()
                .flatten()
                .is_some_and(|path| is_system_service_path(&path));
        match process_snapshot(pid) {
            Ok(last) if last.started_micros == first.started_micros && !last.zombie => {
                rows.push(Row {
                    pid,
                    ppid: first.ppid,
                    pgid: first.pgid,
                    sid,
                    started: first.started_micros,
                    marked,
                    system,
                });
            }
            Ok(_) => {}
            Err(code) if exited(code) => {}
            Err(_) => unreadable += 1,
        }
    }
    Ok((rows, unreadable))
}

/// SIGKILL `pid` only as the incarnation that started at `started`: its start
/// is read before and after its audit token, and the kernel delivers through
/// the token to that process alone. Where the host denies the token (task ports
/// are refused inside a sandbox fence), the signal is fenced by a start-time
/// read taken immediately before `kill(2)`; the pid could in theory be given to
/// another process in that window [inferred: pids are handed out in increasing
/// order, so a reuse needs the whole pid space cycled].
fn kill_incarnation(pid: i32, started: u64) -> Result<bool, String> {
    let live = |pid: i32| {
        process_snapshot(pid)
            .ok()
            .filter(|snapshot| !snapshot.zombie)
            .map(|snapshot| snapshot.started_micros)
    };
    if live(pid) != Some(started) {
        return Ok(false);
    }
    match audit_token(pid) {
        Ok(token) => {
            if live(pid) != Some(started) {
                return Ok(false);
            }
            match signal_audit_token(&token, libc::SIGKILL) {
                Ok(()) => Ok(true),
                Err(libc::ESRCH) => Ok(false),
                Err(code) => Err(std::io::Error::from_raw_os_error(code).to_string()),
            }
        }
        Err(_) => {
            if live(pid) != Some(started) {
                return Ok(false);
            }
            // SAFETY: one SIGKILL to a pid whose start time was just re-read.
            if unsafe { libc::kill(pid, libc::SIGKILL) } == 0 {
                Ok(true)
            } else {
                Err(std::io::Error::last_os_error().to_string())
            }
        }
    }
}

fn own_pid() -> i32 {
    i32::try_from(std::process::id()).unwrap_or(0)
}

/// The leader the caller names. `pinned` is the incarnation a re-armed sweep (a turn adopted after a
/// daemon restart) holds for that pid: a pid now naming a process that started at another time is
/// not the leader, so nothing is owned through it.
fn leader_of(pid: Option<i32>, pinned: Option<(i32, u64)>) -> Option<Leader> {
    pid.and_then(|pid| {
        process_snapshot(pid)
            .ok()
            .filter(|snapshot| snapshot.uid == nix::unistd::Uid::effective().as_raw())
            .filter(|snapshot| {
                pinned
                    .is_none_or(|(held, started)| held != pid || snapshot.started_micros == started)
            })
            .map(|snapshot| Leader {
                pid,
                started: snapshot.started_micros,
            })
    })
}

/// Record, from one cheap table read (no environment), every process that links
/// to the leader or to a recorded process, or sits in the group or session of
/// one, so a later sweep can own it after it was orphaned. Drops a recorded
/// incarnation that is gone and leaves no group behind.
pub(super) fn note(
    recorded: &Recorded,
    not_before: u64,
    leader_pid: Option<i32>,
    pinned: Option<(i32, u64)>,
) {
    let Some(leader) = leader_of(leader_pid, pinned) else {
        return;
    };
    let Ok((table, _)) = read_table(None) else {
        return;
    };
    let before = recorded.snapshot();
    let decision = claim(&table, Some(leader), &before, not_before, own_pid());
    let mut seen = recorded
        .seen
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for (pid, started) in decision.owned {
        if pid == leader.pid {
            continue;
        }
        if seen.len() >= MAX_RECORDED && !seen.contains_key(&pid) {
            recorded
                .cut
                .store(true, std::sync::atomic::Ordering::SeqCst);
            continue;
        }
        seen.insert(pid, started);
    }
    seen.retain(|pid, started| {
        table.iter().any(|row| {
            (row.pid == *pid && row.started == *started)
                || ((row.pgid == *pid || row.sid == *pid) && row.started >= *started)
        })
    });
}

/// Own what the table shows and SIGKILL it, repeating until a read owns nothing
/// alive or the passes run out.
pub(super) fn sweep(
    marker: &str,
    recorded: &Recorded,
    not_before: u64,
    leader_pid: Option<i32>,
    pinned: Option<(i32, u64)>,
) -> SweepReport {
    let marker = marker_entry(marker);
    let leader = leader_of(leader_pid, pinned);
    let started_at = Instant::now();
    let mut report = SweepReport::default();
    let mut signalled = std::collections::HashSet::new();
    let mut gaps: Vec<String> = Vec::new();
    let mut set_aside = 0_usize;
    for pass in 0..MAX_PASSES {
        let (table, unreadable) = match read_table(Some(&marker)) {
            Ok(read) => read,
            Err(reason) => {
                gaps.push(reason);
                break;
            }
        };
        let decision = claim(&table, leader, &recorded.snapshot(), not_before, own_pid());
        set_aside = decision.unrelated;
        let unproven_note = |gaps: &mut Vec<String>| {
            if !decision.unproven.is_empty() {
                gaps.push(format!(
                    "{} orphaned process(es) with a withheld environment started after this launch could not be ruled out: pids {}",
                    decision.unproven.len(),
                    pid_list(&decision.unproven)
                ));
            }
            if unreadable > 0 {
                gaps.push(format!("{unreadable} process(es) could not be read at all"));
            }
        };
        if decision.owned.is_empty() {
            unproven_note(&mut gaps);
            break;
        }
        let mut refused = Vec::new();
        for (pid, started) in &decision.owned {
            match kill_incarnation(*pid, *started) {
                Ok(true) => {
                    signalled.insert((*pid, *started));
                }
                Ok(false) => {}
                Err(error) => refused.push(format!("pid {pid}: {error}")),
            }
        }
        if pass + 1 == MAX_PASSES {
            gaps.push(format!(
                "{} process(es) were still alive after SIGKILL: pids {}{}",
                decision.owned.len(),
                pid_list(
                    &decision
                        .owned
                        .iter()
                        .map(|(pid, _)| *pid)
                        .collect::<Vec<_>>()
                ),
                if refused.is_empty() {
                    String::new()
                } else {
                    format!(
                        "; refused: {}",
                        refused
                            .iter()
                            .take(5)
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                }
            ));
            unproven_note(&mut gaps);
            break;
        }
        std::thread::sleep(PASS_DELAY);
    }
    if recorded.cut.load(std::sync::atomic::Ordering::SeqCst) {
        gaps.push(format!(
            "more than {MAX_RECORDED} descendants were seen: the record was cut"
        ));
    }
    report.signalled = signalled.len();
    report.set_aside = set_aside;
    report.coverage_gap = (!gaps.is_empty()).then(|| gaps.join("; "));
    tracing::info!(
        target: "rsid::signal",
        signalled = report.signalled,
        set_aside = report.set_aside,
        elapsed_ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX),
        coverage_gap = report.coverage_gap.as_deref(),
        "macOS escape sweep finished",
    );
    report
}

#[cfg(test)]
mod tests {
    use super::super::EscapeSweep;
    use super::*;
    use crate::process_control::WorkerStopHandle;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};

    fn sleeper() -> Child {
        Command::new("/bin/sleep")
            .arg("600")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep")
    }

    /// The process `pid` still runs (a zombie, or a pid nobody holds, does not).
    fn runs(pid: i32) -> bool {
        process_snapshot(pid).is_ok_and(|snapshot| !snapshot.zombie)
    }

    fn eventually(mut condition: impl FnMut() -> bool, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if condition() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        condition()
    }

    /// #7310: a worker that leaves a background process which left its process
    /// group and was orphaned to launchd. The halt reaps it within 5 s and
    /// leaves an unrelated same-user process alone.
    #[test]
    fn halting_a_worker_reaps_an_orphan_that_left_its_group_and_spares_a_stranger() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("orphan.pid");
        let release = dir.path().join("release");
        let mut stranger = sleeper();
        // `set -m` runs the inner shell in a group of its own; once released the shell exits
        // and the `sleep` it started is orphaned, in neither the worker's group nor linked to
        // the worker. The worker itself keeps running (`exec sleep`). The release is a file,
        // not a fixed delay, so a slow host cannot orphan the `sleep` before it was recorded (N1).
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(
                "set -m; /bin/sh -c '/bin/sleep 600 & echo $! > \"$PID_FILE\"; while [ ! -e \"$RELEASE\" ]; do [ -d \"${RELEASE%/*}\" ] || exit 1; /bin/sleep 0.1; done'; exec /bin/sleep 600",
            )
            .env("PID_FILE", &pid_file)
            .env("RELEASE", &release)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        let sweep = EscapeSweep::arm(&mut command);
        let mut worker = command.spawn().expect("spawn the fake worker");
        let worker_pid = i32::try_from(worker.id()).unwrap();
        let stop =
            WorkerStopHandle::new(Some(worker.id()), None).with_escape_sweep(Some(sweep.clone()));
        // The worker was seen while its shell and the `sleep` still linked to it.
        assert!(eventually(|| pid_file.exists(), Duration::from_secs(10)));
        sweep.note_descendants(nix::unistd::Pid::from_raw(worker_pid));
        std::fs::write(&release, b"go").unwrap();

        let mut orphan = 0;
        assert!(
            eventually(
                || {
                    orphan = std::fs::read_to_string(&pid_file)
                        .ok()
                        .and_then(|text| text.trim().parse().ok())
                        .unwrap_or(0);
                    orphan > 0
                        && process_snapshot(orphan)
                            .is_ok_and(|snapshot| snapshot.ppid == 1 && snapshot.pgid != worker_pid)
                },
                Duration::from_secs(10)
            ),
            "the orphan {orphan} was never orphaned outside the worker's group"
        );
        let stranger_pid = i32::try_from(stranger.id()).unwrap();

        stop.terminate("test halt").unwrap();
        let reaped = eventually(|| !runs(orphan), Duration::from_secs(5));
        let _ = worker.wait();
        let spared = runs(stranger_pid);
        stranger.kill().ok();
        stranger.wait().ok();
        if !reaped {
            // Do not leave a 600 s sleep behind when the assertion fails.
            unsafe { libc::kill(orphan, libc::SIGKILL) };
        }
        assert!(reaped, "the orphan {orphan} survived the halt");
        assert!(spared, "the halt signalled an unrelated process");
    }

    /// #7310, the issue's own shape: the worker leads its own session and starts
    /// `(sleep 600) &`, which the shell orphans to launchd. The halt reaps it.
    #[test]
    fn halting_a_session_leader_worker_reaps_its_orphaned_background_sleep() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("orphan.pid");
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg("(/bin/sleep 600 & echo $! > \"$PID_FILE\"); exec /bin/sleep 600")
            .env("PID_FILE", &pid_file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: the callback makes one async-signal-safe `setsid` call after fork.
        unsafe {
            command.pre_exec(|| {
                nix::unistd::setsid()
                    .map(drop)
                    .map_err(std::io::Error::from)
            });
        }
        let sweep = EscapeSweep::arm(&mut command);
        let mut worker = command.spawn().expect("spawn the fake worker");
        let stop = WorkerStopHandle::new(Some(worker.id()), None).with_escape_sweep(Some(sweep));
        assert!(eventually(|| pid_file.exists(), Duration::from_secs(10)));
        let mut orphan = 0;
        assert!(eventually(
            || {
                orphan = std::fs::read_to_string(&pid_file)
                    .ok()
                    .and_then(|text| text.trim().parse().ok())
                    .unwrap_or(0);
                orphan > 0 && process_snapshot(orphan).is_ok_and(|snapshot| snapshot.ppid == 1)
            },
            Duration::from_secs(10)
        ));
        stop.terminate("test halt").unwrap();
        let reaped = eventually(|| !runs(orphan), Duration::from_secs(5));
        let _ = worker.wait();
        if !reaped {
            unsafe { libc::kill(orphan, libc::SIGKILL) };
        }
        assert!(reaped, "the orphan {orphan} survived the halt");
    }

    /// #7310: the turn ends (the worker exits on its own) with the orphan left
    /// behind; the reap on exit finds what the sweep recorded while it linked, as the leader is
    /// gone. N1 (#7350): the inner shell is held until the sweep has recorded the `sleep`, so the
    /// recording interval and a loaded host cannot race the orphaning.
    #[test]
    fn a_worker_exiting_by_itself_has_its_orphan_reaped_at_turn_end() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("orphan.pid");
        let release = dir.path().join("release");
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg("set -m; /bin/sh -c '/bin/sleep 600 & echo $! > \"$PID_FILE\"; while [ ! -e \"$RELEASE\" ]; do [ -d \"${RELEASE%/*}\" ] || exit 1; /bin/sleep 0.1; done'")
            .env("PID_FILE", &pid_file)
            .env("RELEASE", &release)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        let sweep = EscapeSweep::arm(&mut command);
        let mut tokio_worker = tokio::process::Command::from(command);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let recorded_in_time = runtime.block_on(async {
            let mut worker = tokio_worker.spawn().expect("spawn the fake worker");
            let stop =
                WorkerStopHandle::new(worker.id(), None).with_escape_sweep(Some(sweep.clone()));
            let gate = async {
                let deadline = Instant::now() + Duration::from_secs(30);
                let mut recorded = false;
                while Instant::now() < deadline && !recorded {
                    recorded = std::fs::read_to_string(&pid_file)
                        .ok()
                        .and_then(|text| text.trim().parse::<i32>().ok())
                        .is_some_and(|pid| {
                            sweep
                                .recorded
                                .snapshot()
                                .iter()
                                .any(|(held, _)| *held == pid)
                        });
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                // Release whatever happened, so a failure does not park the worker.
                std::fs::write(&release, b"go").unwrap();
                recorded
            };
            let (status, recorded) = tokio::join!(stop.wait(&mut worker), gate);
            assert!(status.unwrap().success());
            recorded
        });
        let orphan: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let reaped = eventually(|| !runs(orphan), Duration::from_secs(5));
        if !reaped {
            unsafe { libc::kill(orphan, libc::SIGKILL) };
        }
        assert!(
            recorded_in_time,
            "the sweep never recorded the sleep {orphan}"
        );
        assert!(reaped, "the orphan {orphan} survived the worker's turn end");
    }

    /// #7310: a signal is fenced by the start time the table read. A pid whose
    /// process started at another time (the number reused) is never signalled.
    #[test]
    fn a_start_time_that_does_not_match_leaves_the_process_alone() {
        let mut stranger = sleeper();
        let pid = i32::try_from(stranger.id()).unwrap();
        let started = process_snapshot(pid).unwrap().started_micros;
        assert_eq!(kill_incarnation(pid, started + 1), Ok(false));
        assert_eq!(kill_incarnation(pid, started.saturating_sub(1)), Ok(false));
        assert!(runs(pid), "a mismatched start time signalled the process");
        assert_eq!(kill_incarnation(pid, started), Ok(true));
        assert!(stranger.wait().is_ok_and(|status| !status.success()));
    }

    /// #7310: the sweep owns only what carries its run's marker or links to the
    /// leader; a marker of another run, and the daemon itself, are not owned.
    #[test]
    fn a_sweep_never_signals_a_process_carrying_another_runs_marker() {
        let mut other = Command::new("/bin/sleep");
        other
            .arg("600")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let _other_sweep = EscapeSweep::arm(&mut other);
        let mut other = other.spawn().expect("spawn the other run's process");
        let pid = i32::try_from(other.id()).unwrap();
        let mut mine = Command::new("/bin/sleep");
        let sweep = EscapeSweep::arm(&mut mine);
        let report = sweep.sweep_report(None);
        let alive = runs(pid);
        other.kill().ok();
        other.wait().ok();
        assert!(alive, "another run's process was signalled");
        assert_eq!(report.signalled, 0);
    }

    // ---- #7350 W1: a turn adopted after a daemon restart (the surviving-shim case, #1369) ----
    //
    // A shell is a platform binary and withholds its environment, so the surviving "shim" here
    // is this test binary running `park_helper`: it carries the launch marker readably, starts a
    // `sleep` in a group of its own and parks.

    const HELPER_PID_FILE: &str = "SEED_READOPT_HELPER_PID_FILE";
    const HELPER_PATH: &str = "process_control::escape_sweep::macos::tests::park_helper";

    /// Not a test of its own: the body of the surviving shim the tests below spawn. Run on its
    /// own it returns at once.
    #[test]
    fn park_helper() {
        let Some(pid_file) = rsi_common::identity::env_var_os(HELPER_PID_FILE) else {
            return;
        };
        let child = Command::new("/bin/sleep")
            .arg("600")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .expect("spawn the helper's sleep");
        std::fs::write(pid_file, child.id().to_string()).unwrap();
        std::thread::sleep(Duration::from_secs(600));
    }

    /// Spawn the surviving shim armed with a launch marker, and wait for it to publish its
    /// `sleep`'s pid. Returns the shim, the `sleep` pid and the shim's start time.
    fn spawn_shim(dir: &std::path::Path) -> (Child, i32, u64) {
        let pid_file = dir.join("sleep.pid");
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", HELPER_PATH, "--nocapture", "--test-threads=1"])
            .env(HELPER_PID_FILE, &pid_file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        // The marker the daemon that launched the shim armed: it is lost by the restart, and
        // only the shim's own environment still holds it.
        let _lost_with_the_old_daemon = EscapeSweep::arm(&mut command);
        let shim = command.spawn().expect("spawn the surviving shim");
        let mut sleep_pid = 0;
        assert!(
            eventually(
                || {
                    sleep_pid = std::fs::read_to_string(&pid_file)
                        .ok()
                        .and_then(|text| text.trim().parse().ok())
                        .unwrap_or(0);
                    sleep_pid > 0
                },
                Duration::from_secs(30)
            ),
            "the shim never published its sleep"
        );
        let started = process_snapshot(i32::try_from(shim.id()).unwrap())
            .unwrap()
            .started_micros;
        (shim, sleep_pid, started)
    }

    /// W1: the daemon restarts and finds the shim alive. The sweep is re-armed from the shim's
    /// environment; the `sleep` it recorded while linked is reaped when the shim's end is
    /// observed, though its parent died and its own environment is withheld; a stranger is not.
    #[test]
    fn a_readopted_shim_has_what_it_left_behind_reaped_when_it_ends() {
        let dir = tempfile::tempdir().unwrap();
        let (mut shim, sleep_pid, started) = spawn_shim(dir.path());
        let shim_pid = shim.id();
        let sweep = EscapeSweep::readopt(shim_pid, Some(started))
            .expect("the marker is read back from the surviving shim");
        let stop = WorkerStopHandle::new(None, None).with_escape_sweep(Some(sweep));
        let mut stranger = sleeper();
        let stranger_pid = i32::try_from(stranger.id()).unwrap();

        // The adopted turn's poll while the shim runs records its descendants.
        stop.adopted_turn_progress(Some(shim_pid), false);
        // The shim ends on its own and leaves the sleep orphaned to launchd.
        shim.kill().unwrap();
        shim.wait().unwrap();
        assert!(eventually(
            || process_snapshot(sleep_pid).is_ok_and(|snapshot| snapshot.ppid == 1),
            Duration::from_secs(10)
        ));
        stop.adopted_turn_progress(Some(shim_pid), true);

        let reaped = eventually(|| !runs(sleep_pid), Duration::from_secs(5));
        let spared = runs(stranger_pid);
        stranger.kill().ok();
        stranger.wait().ok();
        if !reaped {
            unsafe { libc::kill(sleep_pid, libc::SIGKILL) };
        }
        assert!(reaped, "the shim's sleep {sleep_pid} survived the turn end");
        assert!(spared, "the adopted turn's sweep signalled a stranger");
    }

    /// W1: a force-stop of an adopted turn sweeps as the scope kill does on Linux: the shim,
    /// its provider and the group it started are gone, the stranger is not.
    #[test]
    fn force_stopping_a_readopted_shim_reaps_it_and_its_tree() {
        let dir = tempfile::tempdir().unwrap();
        let (mut shim, sleep_pid, started) = spawn_shim(dir.path());
        let shim_pid = shim.id();
        let sweep = EscapeSweep::readopt(shim_pid, Some(started)).unwrap();
        let mut stranger = sleeper();
        let stranger_pid = i32::try_from(stranger.id()).unwrap();

        let report = sweep.sweep_report(Some(nix::unistd::Pid::from_raw(
            i32::try_from(shim_pid).unwrap(),
        )));
        let gone = shim.wait().is_ok();
        let reaped = eventually(|| !runs(sleep_pid), Duration::from_secs(5));
        let spared = runs(stranger_pid);
        stranger.kill().ok();
        stranger.wait().ok();
        if !reaped {
            unsafe { libc::kill(sleep_pid, libc::SIGKILL) };
        }
        assert!(gone && reaped, "the force-stop left the shim's tree alive");
        assert!(spared, "the force-stop signalled a stranger");
        assert!(report.signalled >= 2, "{report:?}");
    }

    /// #7364: a process carrying the run's marker that descends from the daemon outside the
    /// worker (the daemon's own socket holder or supervisor child) survives the sweep, while an
    /// unrelated marked orphan, reparented to launchd, is still reaped.
    #[test]
    fn a_marked_descendant_of_the_daemon_survives_the_sweep_and_a_marked_orphan_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let exe = std::env::current_exe().unwrap();
        let publish = |name: &str| {
            let mut command = Command::new(&exe);
            command
                .args(["--exact", HELPER_PATH, "--nocapture", "--test-threads=1"])
                .env(HELPER_PID_FILE, dir.path().join(name))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0);
            command
        };
        let wait_pid = |name: &str| {
            let file = dir.path().join(name);
            let mut pid = 0;
            assert!(
                eventually(
                    || {
                        pid = std::fs::read_to_string(&file)
                            .ok()
                            .and_then(|text| text.trim().parse().ok())
                            .unwrap_or(0);
                        pid > 0
                    },
                    Duration::from_secs(30)
                ),
                "the helper {name} never published its sleep"
            );
            pid
        };
        // One run: the marker is on both helpers, the leader is none.
        let mut sentinel = Command::new("/bin/sleep");
        let sweep = EscapeSweep::arm(&mut sentinel);
        let marker = sweep.marker.clone();

        let mut descendant = publish("descendant.pid");
        descendant.env(super::super::ESCAPE_SWEEP_ENV, &marker);
        let mut descendant = descendant.spawn().expect("spawn the daemon's marked child");
        // The orphan is started by a shell that exits at once, so it is reparented to launchd.
        let mut launcher = Command::new("/bin/sh");
        launcher
            .arg("-c")
            .arg(format!(
                "\"{}\" --exact {HELPER_PATH} --nocapture --test-threads=1 &",
                exe.display()
            ))
            .env(HELPER_PID_FILE, dir.path().join("orphan.pid"))
            .env(super::super::ESCAPE_SWEEP_ENV, &marker)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        launcher
            .spawn()
            .expect("spawn the launcher")
            .wait()
            .expect("the launcher exits");
        let descendant_sleep = wait_pid("descendant.pid");
        let orphan_sleep = wait_pid("orphan.pid");
        let orphan = process_snapshot(orphan_sleep).unwrap().ppid;
        assert!(eventually(
            || process_snapshot(orphan).is_ok_and(|snapshot| snapshot.ppid == 1),
            Duration::from_secs(10)
        ));

        let report = sweep.sweep_report(None);
        let orphan_reaped = eventually(|| !runs(orphan), Duration::from_secs(5));
        let descendant_alive = runs(i32::try_from(descendant.id()).unwrap());
        let sleep_alive = runs(descendant_sleep);
        descendant.kill().ok();
        descendant.wait().ok();
        for pid in [descendant_sleep, orphan_sleep, orphan] {
            if runs(pid) {
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
        assert!(
            orphan_reaped,
            "the unrelated marked orphan {orphan} survived"
        );
        assert!(
            descendant_alive && sleep_alive,
            "the daemon's own marked descendant was signalled: {report:?}"
        );
    }

    /// W1: no sweep is armed unless the shim is proven to be the recorded incarnation: a wrong
    /// start time, no start time and an exited shim each say why and arm nothing.
    #[test]
    fn readopting_refuses_an_unproven_shim_and_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let (mut shim, sleep_pid, started) = spawn_shim(dir.path());
        let pid = shim.id();
        let wrong = EscapeSweep::readopt(pid, Some(started + 1)).unwrap_err();
        assert!(wrong.contains("not the incarnation recorded"), "{wrong}");
        let none = EscapeSweep::readopt(pid, None).unwrap_err();
        assert!(none.contains("no start time"), "{none}");
        assert!(EscapeSweep::readopt(pid, Some(started)).is_ok());
        shim.kill().unwrap();
        shim.wait().unwrap();
        let gone = EscapeSweep::readopt(pid, Some(started)).unwrap_err();
        assert!(gone.contains("gone"), "{gone}");
        unsafe { libc::kill(sleep_pid, libc::SIGKILL) };
    }

    /// W1: a re-armed sweep owns nothing through a pid that now names another process.
    #[test]
    fn a_pinned_leader_must_still_be_the_recorded_incarnation() {
        let mut other = sleeper();
        let pid = i32::try_from(other.id()).unwrap();
        let started = process_snapshot(pid).unwrap().started_micros;
        assert!(leader_of(Some(pid), Some((pid, started))).is_some());
        assert!(leader_of(Some(pid), Some((pid, started + 1))).is_none());
        // A pin on another pid does not constrain this one (a launched sweep has none).
        assert!(leader_of(Some(pid), Some((pid + 1, 0))).is_some());
        assert!(leader_of(Some(pid), None).is_some());
        other.kill().ok();
        other.wait().ok();
    }

    // ---- #7350 N2 ----

    /// Not a test of its own: reports whether the marker survives `strip_inherited_marker`.
    #[test]
    fn strip_helper() {
        let Some(out) = rsi_common::identity::env_var_os("SEED_STRIP_HELPER_OUT") else {
            return;
        };
        let before = rsi_common::identity::env_var_os(super::super::ESCAPE_SWEEP_ENV).is_some();
        crate::process_control::strip_inherited_marker();
        let after = rsi_common::identity::env_var_os(super::super::ESCAPE_SWEEP_ENV).is_some();
        std::fs::write(out, format!("{before}:{after}")).unwrap();
    }

    /// N2: a process that inherited a launch marker has it removed at startup.
    #[test]
    fn an_inherited_marker_is_stripped_from_the_process_environment() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "process_control::escape_sweep::macos::tests::strip_helper",
                "--test-threads=1",
            ])
            .env("SEED_STRIP_HELPER_OUT", &out)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let _ = EscapeSweep::arm(&mut command);
        assert!(command.status().unwrap().success());
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "true:false");
    }
}
