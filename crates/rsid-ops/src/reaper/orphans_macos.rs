//! macOS settlement orphan scan (#106, hub #3092): the libproc counterpart of
//! the Linux `/proc` walk behind `reap_startup_owned_orphans_at` and
//! `prove_startup_settlement_orphan_scan_readable`. Only the settlement entry
//! points may signal. Recovery admission uses the shared read-only inventory
//! and holds on every survivor or uncertainty, without numeric-PID signaling.
//!
//! A process belongs to a settlement candidate only through the exact RSI
//! stamps in its own environment (`KERN_PROCARGS2`), parsed and authorized by
//! the same code as on Linux, with the same bounds, deadline and two-empty-pass
//! fixed point. The kernel withholds the environment of a platform or hardened
//! binary from other processes; such a process is unproven and never
//! signalled, exactly like a Linux process whose `environ` is unreadable, and
//! the quarantine holder inventory still retains any root it holds.
//!
//! Darwin has no pidfd, so the signal names a numeric pid. It is sent only to
//! a process of this effective uid, after its start time, the exact stamp
//! tuple and its start time again are re-proved immediately before `kill(2)`.
//! Residual [inferred]: the pid could be reused between that last re-proof and
//! the signal; XNU hands out pids in increasing order up to 99 999 before it
//! wraps, so a reuse inside that window needs the whole pid space cycled.

use super::{
    STARTUP_ORPHAN_FIXED_POINT_MAX_PASSES, STARTUP_ORPHAN_POST_KILL_GRACE,
    STARTUP_ORPHAN_POST_KILL_POLL, STARTUP_ORPHAN_PROC_ENTRY_MAX, STARTUP_ORPHAN_STAMP_TUPLE_MAX,
    STARTUP_ORPHAN_TOTAL_DEADLINE, SettlementOrphanReap, StartupAfterScanHook,
    StartupOrphanIdentity, StartupProcessOwnership, StartupStampObservation, UnprovenProcess,
    parse_startup_stamp_observation, run_startup_provider_after_scan_hook,
};
use nix::libc;
use rsid_core::libproc_macos::recovery::{EnvironmentRead, read_environment_classified};
use rsid_core::libproc_macos::{
    credentials, errno, executable, exited, list_pids, process_start, working_directory,
};
use std::time::Instant as StdInstant;

struct ObservedProcess {
    pid: libc::pid_t,
    started_micros: u64,
    stamps: StartupStampObservation,
}

/// One inventory pass: the stamped processes, and the live processes of this
/// uid whose environment the kernel withheld (an errno, or a record with no
/// environment at all) by pid and start time, which the pass can neither prove
/// nor signal (#149).
struct Inventory {
    processes: Vec<ObservedProcess>,
    withheld: Vec<(libc::pid_t, u64)>,
}

/// The environment in Linux layout; withheld processes remain unproven.
pub(super) fn read_environment(pid: libc::pid_t) -> crate::error::Result<Option<Vec<u8>>> {
    read_environment_classified(pid).map(EnvironmentRead::shown)
}

/// Recovery uses read-only admission, never the settlement numeric-PID reaper.
/// A stamped survivor, or an unreadable process linked to `scope`, holds instead
/// of granting a launch; an unreadable process linked to nothing of the cohort
/// is unrelated (`rsid_core::cohort_recovery`, #1142).
pub(super) fn prove_recovery_absent(
    mut ownership: StartupProcessOwnership,
    scope: &rsid_core::cohort_recovery::CohortScope,
    store: Option<&crate::store::Store>,
) -> crate::error::Result<usize> {
    rsid_core::libproc_macos::recovery::prove_absent(scope, |pid, environment, deadline| {
        let stamps = parse_startup_stamp_observation(environment)?;
        if stamps.is_empty() {
            return Ok(false);
        }
        if let Some(store) = store {
            let sessions = stamps
                .session
                .canonical_values
                .iter()
                .copied()
                .collect::<Vec<_>>();
            let invocations = stamps
                .invocation
                .canonical_values
                .iter()
                .copied()
                .collect::<Vec<_>>();
            (ownership.session_ids, ownership.invocation_ids) =
                store.authorize_startup_process_ids(&sessions, &invocations, deadline)?;
        }
        Ok(stamps.authorized_exact_stamp(pid, &ownership)?.is_some())
    })
}

/// One bounded pass over every process of this effective uid that carries an
/// RSI stamp, noting each one whose environment is withheld.
fn scan_inventory(
    self_pid: libc::pid_t,
    self_uid: u32,
    deadline: StdInstant,
) -> crate::error::Result<Inventory> {
    let pids = list_pids().ok_or_else(|| {
        crate::error::DaemonError::Process(format!(
            "startup provider process list failed: errno {}",
            errno()
        ))
    })?;
    if pids.len() > STARTUP_ORPHAN_PROC_ENTRY_MAX {
        return Err(crate::error::DaemonError::Process(
            "startup provider process entry bound exceeded".into(),
        ));
    }
    let mut processes = Vec::new();
    let mut withheld = Vec::new();
    let mut stamp_token_count = 0_usize;
    for pid in pids {
        if StdInstant::now() >= deadline {
            return Err(crate::error::DaemonError::Process(
                "startup provider inventory exceeded its deadline".into(),
            ));
        }
        // pid 0 is the kernel.
        if pid <= 0 || pid == self_pid {
            continue;
        }
        let owner = match credentials(pid) {
            Ok(owner) => owner,
            Err(code) if exited(code) => continue,
            Err(code) => {
                return Err(crate::error::DaemonError::Process(format!(
                    "startup provider process identity failed for pid {pid}: errno {code}"
                )));
            }
        };
        // A zombie cannot act on a settlement root.
        if owner.uid != self_uid || owner.zombie {
            continue;
        }
        let started_micros = match process_start(pid) {
            Ok(start) if start.zombie => continue,
            Ok(start) => start.started_micros,
            Err(code) if exited(code) => continue,
            // No stable identity means no safe report or signal. Preserve
            // uncertainty as recovery admission does; never skip this PID.
            Err(code) => {
                return Err(crate::error::DaemonError::Process(format!(
                    "startup provider process start failed for pid {pid}: errno {code}"
                )));
            }
        };
        let environment = match read_environment_classified(pid)? {
            // The kernel answers for a platform or hardened binary with its
            // arguments and no environment at all (observed: `/bin/sleep`);
            // every process RSI launches has one. Unproven either way (#149).
            EnvironmentRead::Shown(environment) if environment.is_empty() => {
                withheld.push((pid, started_micros));
                continue;
            }
            EnvironmentRead::Shown(environment) => environment,
            EnvironmentRead::Gone => continue,
            EnvironmentRead::Withheld => {
                withheld.push((pid, started_micros));
                continue;
            }
        };
        let stamps = parse_startup_stamp_observation(&environment)?;
        if stamps.is_empty() {
            continue;
        }
        stamp_token_count = stamp_token_count
            .checked_add(stamps.token_count()?)
            .ok_or_else(|| {
                crate::error::DaemonError::Process(
                    "startup provider stamp tuple count overflowed".into(),
                )
            })?;
        if stamp_token_count > STARTUP_ORPHAN_STAMP_TUPLE_MAX
            || processes.len() >= STARTUP_ORPHAN_STAMP_TUPLE_MAX
        {
            return Err(crate::error::DaemonError::Process(format!(
                "startup provider stamp tuple bound exceeded at pid {pid} ({STARTUP_ORPHAN_STAMP_TUPLE_MAX})"
            )));
        }
        processes.push(ObservedProcess {
            pid,
            started_micros,
            stamps,
        });
    }
    Ok(Inventory {
        processes,
        withheld,
    })
}

/// Name the withheld processes of the final inventory pass (#149): the
/// executable and working directory libproc still reports for them. A process
/// that exited or was replaced since the pass is left out; an unreadable path
/// is reported as unknown. Read-only: nothing here signals.
fn describe_unproven(withheld: Vec<(libc::pid_t, u64)>) -> Vec<UnprovenProcess> {
    withheld
        .into_iter()
        .filter_map(|(pid, started_micros)| {
            let executable = executable(pid).ok().flatten();
            let working_directory = working_directory(pid).ok().map(|cwd| cwd.path);
            let same = process_start(pid)
                .is_ok_and(|start| start.started_micros == started_micros && !start.zombie);
            same.then(|| UnprovenProcess {
                pid: pid as u32,
                start_time_micros: started_micros,
                executable,
                working_directory,
            })
        })
        .collect()
}

fn self_identity() -> (libc::pid_t, u32) {
    (
        std::process::id() as libc::pid_t,
        nix::unistd::geteuid().as_raw(),
    )
}

/// The read-only proof fresh settlement takes before durable intent: the
/// inventory is complete and every stamp it carries is well formed.
pub(super) fn prove_scan_readable(ownership: &StartupProcessOwnership) -> crate::error::Result<()> {
    let (self_pid, self_uid) = self_identity();
    let deadline = StdInstant::now() + STARTUP_ORPHAN_TOTAL_DEADLINE;
    for process in scan_inventory(self_pid, self_uid, deadline)?.processes {
        process
            .stamps
            .authorized_exact_stamp(process.pid, ownership)?;
    }
    Ok(())
}

/// Reap the exact-stamped processes of `ownership` to two consecutive complete
/// empty inventories, as the Linux fixed point does. The final pass's withheld
/// processes come back unsignalled as `unproven` (#149).
pub(super) fn reap_owned_orphans(
    ownership: &StartupProcessOwnership,
    mut after_scan_hook: StartupAfterScanHook,
) -> crate::error::Result<SettlementOrphanReap> {
    if ownership.session_ids.len() > crate::store::STARTUP_PROVIDER_CANDIDATE_MAX
        || ownership.invocation_ids.len() > crate::store::STARTUP_PROVIDER_CANDIDATE_MAX
    {
        return Err(crate::error::DaemonError::Process(format!(
            "startup provider candidate bound exceeded ({})",
            crate::store::STARTUP_PROVIDER_CANDIDATE_MAX
        )));
    }
    if ownership.is_empty() {
        return Ok(SettlementOrphanReap::default());
    }
    // Detached-turn adoption reads Linux `/proc`. Refuse rather than signal a turn that
    // may still be adoptable.
    if !ownership.detached_turns.is_empty() {
        return Err(crate::error::DaemonError::Process(
            "detached provider turn protection is unsupported on this platform".into(),
        ));
    }
    let (self_pid, self_uid) = self_identity();
    let deadline = StdInstant::now() + STARTUP_ORPHAN_TOTAL_DEADLINE;
    let mut reaped = 0_usize;
    let mut consecutive_empty_passes = 0_u8;
    for _ in 0..STARTUP_ORPHAN_FIXED_POINT_MAX_PASSES {
        if StdInstant::now() >= deadline {
            return Err(crate::error::DaemonError::Process(
                "startup provider inventory exceeded its deadline".into(),
            ));
        }
        let mut observed = Vec::new();
        let inventory = scan_inventory(self_pid, self_uid, deadline)?;
        for process in inventory.processes {
            if let Some(stamps) = process
                .stamps
                .authorized_exact_stamp(process.pid, ownership)?
            {
                observed.push(StartupOrphanIdentity {
                    pid: process.pid,
                    start_time: process.started_micros,
                    stamps,
                });
            }
        }
        let test_inventory_changed = run_startup_provider_after_scan_hook(&mut after_scan_hook);
        if observed.is_empty() {
            consecutive_empty_passes = if test_inventory_changed {
                0
            } else {
                consecutive_empty_passes.saturating_add(1)
            };
            if consecutive_empty_passes >= 2 {
                return Ok(SettlementOrphanReap {
                    reaped,
                    unproven: describe_unproven(inventory.withheld),
                });
            }
            continue;
        }
        consecutive_empty_passes = 0;
        reaped = reaped
            .checked_add(kill_orphans(observed, ownership, deadline)?)
            .ok_or_else(|| {
                crate::error::DaemonError::Process(
                    "startup provider orphan reap count overflowed".into(),
                )
            })?;
    }
    Err(crate::error::DaemonError::Process(
        "startup provider inventory did not reach a fixed point".into(),
    ))
}

/// The same incarnation is still running: `Ok(true)`. Exited, replaced or a
/// zombie: `Ok(false)`.
fn same_live_incarnation(identity: &StartupOrphanIdentity) -> crate::error::Result<bool> {
    match process_start(identity.pid) {
        Ok(start) => Ok(start.started_micros == identity.start_time && !start.zombie),
        Err(code) if exited(code) => Ok(false),
        Err(code) => Err(crate::error::DaemonError::Process(format!(
            "startup provider start reproof failed for pid {}: errno {code}",
            identity.pid
        ))),
    }
}

fn kill_orphans(
    observed: Vec<StartupOrphanIdentity>,
    ownership: &StartupProcessOwnership,
    overall_deadline: StdInstant,
) -> crate::error::Result<usize> {
    let mut signaled = Vec::new();
    for identity in observed {
        if StdInstant::now() >= overall_deadline {
            return Err(crate::error::DaemonError::Process(
                "startup provider inventory exceeded its deadline".into(),
            ));
        }
        if !same_live_incarnation(&identity)? {
            continue;
        }
        let Some(environment) = read_environment(identity.pid)? else {
            continue;
        };
        let stamps = parse_startup_stamp_observation(&environment)?
            .authorized_exact_stamp(identity.pid, ownership)?;
        if stamps.as_ref() != Some(&identity.stamps) {
            return Err(crate::error::DaemonError::Process(format!(
                "startup provider process {} changed exact ownership tuple before kill",
                identity.pid
            )));
        }
        // The last reproof, immediately before the signal (no pidfd here).
        if !same_live_incarnation(&identity)? {
            continue;
        }
        // #1227: name every process this scan kills, and why.
        let target = rsid_core::process_control::SignalTarget::describe(identity.pid);
        let reason = format!(
            "orphan stamped with session {} (invocation {})",
            identity
                .stamps
                .session_id
                .map_or_else(|| "-".to_string(), |id| id.to_string()),
            identity
                .stamps
                .invocation_id
                .map_or_else(|| "-".to_string(), |id| id.to_string()),
        );
        let record = rsid_core::process_control::SignalRecord {
            pid: identity.pid,
            pgid: None,
            signal: "SIGKILL",
            reason: &reason,
            target: &target,
        };
        let sent = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(identity.pid),
            nix::sys::signal::Signal::SIGKILL,
        );
        rsid_core::process_control::log_signal(
            &record,
            std::panic::Location::caller(),
            &match &sent {
                Ok(()) => "sent".to_string(),
                Err(error) => format!("failed: {error}"),
            },
        );
        match sent {
            Ok(()) => signaled.push(identity),
            Err(nix::errno::Errno::ESRCH) => {}
            Err(error) => {
                return Err(crate::error::DaemonError::Process(format!(
                    "startup provider SIGKILL failed for pid {}: {error}",
                    identity.pid
                )));
            }
        }
    }

    let reaped = signaled.len();
    let deadline = std::cmp::min(
        StdInstant::now() + STARTUP_ORPHAN_POST_KILL_GRACE,
        overall_deadline,
    );
    let mut pending = signaled;
    while !pending.is_empty() && StdInstant::now() < deadline {
        let mut still_live = Vec::new();
        for identity in pending {
            if same_live_incarnation(&identity)? {
                still_live.push(identity);
            }
        }
        pending = still_live;
        if !pending.is_empty() {
            std::thread::sleep(STARTUP_ORPHAN_POST_KILL_POLL);
        }
    }
    if let Some(identity) = pending.first() {
        return Err(crate::error::DaemonError::Process(format!(
            "startup provider orphan remained live after SIGKILL for pid {}",
            identity.pid
        )));
    }
    Ok(reaped)
}

#[cfg(any(test, feature = "test-seam"))]
pub fn stamped_orphan_child_wait() {
    if rsi_common::identity::env_var_os("SEED_TEST_STAMPED_ORPHAN_CHILD").is_none() {
        return;
    }
    std::thread::sleep(std::time::Duration::from_secs(120));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use uuid::Uuid;

    /// Re-executed by the tests below as a stamped child: this ad-hoc-signed
    /// test binary, unlike a platform binary such as `/bin/sleep`, shows its
    /// environment to `KERN_PROCARGS2`.

    #[test]
    fn stamped_orphan_child_helper() {
        super::stamped_orphan_child_wait();
    }

    fn stamped_child(session_id: Uuid) -> super::super::StartupReaperChild {
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "reaper::orphans_macos::tests::stamped_orphan_child_helper",
                "--test-threads=1",
            ])
            .env_remove(rsi_common::identity::ENV_SESSION_ID)
            .env_remove(rsi_common::identity::ENV_MODEL_INVOCATION_ID)
            .env_remove(rsi_common::identity::ENV_PROCESS_OWNERSHIP_NAMESPACE)
            .env_remove(rsi_common::identity::ENV_SOCKET)
            .env("SEED_TEST_STAMPED_ORPHAN_CHILD", "1")
            .env(rsi_common::identity::ENV_SESSION_ID, session_id.to_string())
            .env(
                rsi_common::identity::ENV_SOCKET,
                rsi_common::identity::default_socket_path(),
            )
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("spawn stamped child");
        let child = super::super::StartupReaperChild::unregistered(child);
        child.wait_for_environment(&format!(
            "{}={session_id}",
            rsi_common::identity::ENV_SESSION_ID
        ));
        child
    }

    #[test]
    fn macos_settlement_reaper_kills_only_the_exact_owner() {
        let owner = Uuid::new_v4();
        let other = Uuid::new_v4();
        let mut owned = stamped_child(owner);
        let mut foreign = stamped_child(other);
        let ownership = StartupProcessOwnership::for_sessions(HashSet::from([owner]));
        prove_scan_readable(&ownership).expect("the inventory is readable");
        owned.assert_alive("the read-only proof signals nothing");
        assert_eq!(
            reap_owned_orphans(&ownership, None)
                .expect("reap the exact owner")
                .reaped,
            1
        );
        owned.wait_signalled("exact owner");
        foreign.assert_alive("another Session's process is never signalled");
        assert_eq!(
            reap_owned_orphans(&ownership, None)
                .expect("the fixed point is empty")
                .reaped,
            0
        );
    }

    #[test]
    fn macos_settlement_reaper_refuses_detached_turns_and_empty_ownership_is_inert() {
        let empty = StartupProcessOwnership::for_sessions(HashSet::new());
        assert_eq!(reap_owned_orphans(&empty, None).expect("inert").reaped, 0);
        let owner = Uuid::new_v4();
        let mut ownership = StartupProcessOwnership::for_sessions(HashSet::from([owner]));
        let now = chrono::Utc::now();
        ownership
            .detached_turns
            .push(crate::store::provider_turn_custody::ProviderTurnCustody {
                invocation_id: Uuid::new_v4(),
                session_id: owner,
                spool_dir: std::path::PathBuf::from("/nonexistent-spool"),
                worker_scope: None,
                pid: 1,
                start_time: None,
                boot_id: Uuid::new_v4(),
                stdout_offset: 0,
                state: crate::store::provider_turn_custody::ProviderTurnCustodyState::Live,
                created_at: now,
                updated_at: now,
            });
        let error = reap_owned_orphans(&ownership, None).expect_err("refused");
        assert!(
            error.to_string().contains("unsupported on this platform"),
            "{error}"
        );
    }

    #[test]
    fn a_platform_binary_environment_is_withheld_and_never_proven() {
        let session_id = Uuid::new_v4();
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .env(rsi_common::identity::ENV_SESSION_ID, session_id.to_string())
            .spawn()
            .expect("spawn platform child");
        let pid = child.id() as libc::pid_t;
        std::thread::sleep(std::time::Duration::from_millis(100));
        let environment = read_environment(pid).expect("read or withheld");
        let stamp = format!("{}={session_id}", rsi_common::identity::ENV_SESSION_ID);
        let shown = environment.is_some_and(|environment| {
            environment
                .split(|byte| *byte == 0)
                .any(|variable| variable == stamp.as_bytes())
        });
        let ownership = StartupProcessOwnership::for_sessions(HashSet::from([session_id]));
        let reap = reap_owned_orphans(&ownership, None).expect("reap");
        let reaped = reap.reaped;
        let alive = child.try_wait().expect("probe child").is_none();
        child.kill().ok();
        child.wait().ok();
        // Whatever the kernel shows decides: a shown stamp is reaped, a
        // withheld one leaves the process unproven and untouched.
        assert_eq!(reaped, usize::from(shown));
        assert_eq!(alive, !shown);
        // #149: a withheld one is reported, named by its executable, and
        // still alive when the reap returned.
        if !shown {
            let unproven = reap
                .unproven
                .iter()
                .find(|process| process.pid == pid as u32)
                .expect("the withheld child is reported unproven");
            assert_eq!(
                unproven.executable.as_deref(),
                Some(std::path::Path::new("/bin/sleep"))
            );
        }
    }
}
