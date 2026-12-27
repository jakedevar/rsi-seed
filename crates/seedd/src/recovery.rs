//! #9522 outcome 5 (and #9520 review warning 2 + #9522 review blocker & W2):
//! start-up recovery of sessions and invocations left running by a dead daemon.
//!
//! Decision: **stop, do not adopt.** `seedd` runs no detached turn shim
//! (`turn_detach_enabled` is refused), so a provider that outlived a `SIGKILL`d
//! daemon has no stdout spool or cursor to adopt; leaving it running leaves the
//! session stuck `Running` while an orphaned process may still be writing.
//!
//! Ownership proof before any scope kill (#9522 review blocker):
//! All seed daemons of one user share `seed.slice/seed-workers.slice`, and a
//! worker scope's unit name (`seed-worker-<inv>-<random>.scope`) carries only
//! the invocation UUID, not the home. A daemon started on a copy of a live seed
//! home therefore shares the live invocation UUIDs of the original daemon.
//! Before signalling ANY matching scope with `systemctl --user kill`, recovery
//! inspects every live PID in `<scope>/cgroup.procs` and proves via
//! `/proc/<pid>/environ` (`rsid_ops::startup_process_identity`) that:
//! - at least one live member carries THIS home's exact single
//!   `SEED_PROCESS_OWNERSHIP_NAMESPACE` (derived from this home's socket);
//! - zero members carry a foreign namespace, foreign `SEED_SOCKET`, duplicate
//!   namespace, or unreadable `/proc/<pid>/environ`.
//! Any foreign or unproven scope is NEVER signalled; its invocation and session
//! row are preserved fail-closed.
//!
//! Hard recovery errors vs preserved sessions (#9522 W2):
//! - Hard recovery failures (operator-message reconcile, store reads/writes,
//!   old-harness check, `reap_startup_process_ownership_checked`, persistence
//!   barrier) return `Err`, and `daemon::run` refuses to bind the socket or
//!   serve with one clear stderr line.
//! - Sessions/invocations whose scope is foreign-owned (copied live home),
//!   unstoppable, or unproven (including a `Starting`/`Running` row whose
//!   `model_invocation_id` is `None` unless every live scope in the slice is
//!   proved clear of that `SEED_SESSION_ID`) are preserved fail-closed, named
//!   on stderr and in `GetHealthStatus` (`startup_recovery_preserved_sessions`),
//!   and re-checked on demand via `InterruptSession` / `InterruptSessionNow`
//!   (settling once cleared so `ContinueSession` works without restarting).

#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rsi_common::identity;
use rsi_common::rpc::INVALID_PARAMS;
use rsi_common::types::{EventType, Session, SessionStatus};
use rsid_core::error::{DaemonError, Result};
#[cfg(target_os = "linux")]
use rsid_core::process_control::run_bounded_scope_command;
use rsid_core::process_control::{SignalRecord, SignalTarget, is_worker_scope_unit, log_signal};
use rsid_ops::startup_process_identity::{StartupProcessDomain, parse_startup_stamp_observation};
use rsid_providers::monitor::terminal::{
    ProcessSettlementOutcome, TerminalDecision, TerminalEvidence, TerminalResult,
    TerminalRotationAction, TerminalTurnOutcome, terminal_decision,
};
use rsid_store::store::Store;
use rsid_store::store_support::event_types::MonitorBreakReason;
use serde_json::json;
use uuid::Uuid;

use crate::daemon::{Daemon, PreservedStartupSession};

/// Upper bound on one `systemctl --user kill` call during start-up recovery.
const SCOPE_KILL_TIMEOUT: Duration = Duration::from_secs(10);
/// How long start-up recovery waits for a signalled worker scope to clear.
const SCOPE_CLEAR_GRACE: Duration = Duration::from_secs(5);
const SCOPE_CLEAR_POLL: Duration = Duration::from_millis(50);
/// Upper bound on reading a `/proc/<pid>/environ`, `/proc/<pid>/stat`, or
/// `cgroup.procs` file (matches `rsid-ops::reaper`).
const STARTUP_PROC_MAX_BYTES: usize = 1024 * 1024;

/// Resolve the seed's worker slice cgroup directory from `/proc/self/cgroup`.
/// Returns `None` when the cgroup path cannot be read or lies outside the
/// expected user manager hierarchy (caller fails closed).
#[cfg(target_os = "linux")]
pub(crate) fn seed_worker_slice_dir() -> Option<PathBuf> {
    if identity::old_harness::owns_unit(identity::SLICE_PARENT)
        || identity::old_harness::owns_unit(identity::SLICE_WORKERS)
    {
        return None;
    }
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let manager =
        rsid_ops::process_scope::user_manager_cgroup_root(&cgroup, nix::unistd::getuid().as_raw())
            .ok()?;
    Some(
        manager
            .join(identity::SLICE_PARENT)
            .join(identity::SLICE_WORKERS),
    )
}

/// Bounded file read for `/proc` and cgroup files. Returns `Ok(None)` on
/// `NotFound` races; returns `Err` on `PermissionDenied`, size overflow, or
/// other I/O errors so callers fail closed.
fn read_bounded_file(path: &Path, max_bytes: usize) -> std::io::Result<Option<Vec<u8>>> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut buf = Vec::new();
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{} exceeded {max_bytes} bytes", path.display()),
        ));
    }
    Ok(Some(buf))
}

/// Read the task state character from `/proc/<pid>/stat` (`Ok(None)` if the
/// process exited in the race).
fn proc_task_state(pid: i32) -> std::io::Result<Option<u8>> {
    let path = PathBuf::from(format!("/proc/{pid}/stat"));
    let Some(bytes) = read_bounded_file(&path, 64 * 1024)? else {
        return Ok(None);
    };
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "non-utf8 /proc stat"))?;
    let Some((_, rest)) = text.rsplit_once(')') else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "malformed /proc stat",
        ));
    };
    let state = rest
        .split_whitespace()
        .next()
        .and_then(|s| s.as_bytes().first().copied())
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "missing /proc stat state")
        })?;
    Ok(Some(state))
}

/// Result of proving ownership of one `seed-worker-*.scope` directory from its
/// live members' `/proc/<pid>/environ`.
#[derive(Debug, PartialEq, Eq)]
enum ScopeOwnership {
    /// Scope directory vanished or `cgroup.procs` is readable and empty.
    Empty,
    /// At least one live member carries THIS home's exact single
    /// `SEED_PROCESS_OWNERSHIP_NAMESPACE` (matching socket and expected
    /// invocation if stamped), and zero members are foreign or unreadable.
    OwnedByThisHome,
    /// At least one live member belongs to another seed daemon home (foreign
    /// namespace or foreign socket — e.g. a copied live home). Must NEVER be
    /// signalled by this daemon.
    Foreign(String),
    /// Ownership could not be proved (missing/unreadable `cgroup.procs`,
    /// unreadable `/proc/<pid>/environ`, malformed PID/stamps, or live tasks
    /// with no matching namespace). Must NEVER be signalled by this daemon.
    Unproven(String),
}

/// Inspect `<slice_dir>/<unit>/cgroup.procs` and prove whether every live task
/// in the scope belongs to `domain` (this daemon home's socket namespace).
fn inspect_scope_ownership(
    slice_dir: &Path,
    unit: &str,
    domain: &StartupProcessDomain,
    expected_invocation: Option<Uuid>,
    expected_session: Option<Uuid>,
) -> ScopeOwnership {
    let scope_dir = slice_dir.join(unit);
    let procs_path = scope_dir.join("cgroup.procs");
    let raw_procs = match read_bounded_file(&procs_path, STARTUP_PROC_MAX_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            if !scope_dir.exists() {
                return ScopeOwnership::Empty;
            }
            return ScopeOwnership::Unproven(format!(
                "cgroup.procs missing while scope {unit} exists"
            ));
        }
        Err(error) => {
            return ScopeOwnership::Unproven(format!(
                "cannot read cgroup.procs for {unit}: {error}"
            ));
        }
    };
    let Ok(procs_text) = std::str::from_utf8(&raw_procs) else {
        return ScopeOwnership::Unproven(format!("non-utf8 cgroup.procs in {unit}"));
    };
    let trimmed = procs_text.trim();
    if trimmed.is_empty() {
        return ScopeOwnership::Empty;
    }

    let self_pid = i32::try_from(std::process::id()).unwrap_or(-1);
    let mut owned_matches = 0_usize;
    let mut unproven_live = 0_usize;
    let mut seen_inv = expected_invocation;
    let mut pids = Vec::new();
    for line in trimmed.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(pid) = line.parse::<i32>() else {
            return ScopeOwnership::Unproven(format!("malformed pid {line:?} in {unit}"));
        };
        if pid <= 0 {
            return ScopeOwnership::Unproven(format!("invalid pid {pid} in {unit}"));
        }
        if pid == self_pid {
            return ScopeOwnership::Foreign(format!("scope {unit} contains current daemon pid"));
        }
        pids.push(pid);
    }

    for pid in pids {
        match proc_task_state(pid) {
            Ok(None) => continue, // exited in race
            Ok(Some(state)) if matches!(state, b'Z' | b'X' | b'x') => continue,
            Ok(Some(_)) => {}
            Err(error) => {
                return ScopeOwnership::Unproven(format!(
                    "cannot read /proc/{pid}/stat for {unit}: {error}"
                ));
            }
        }
        let environ_path = PathBuf::from(format!("/proc/{pid}/environ"));
        let environ = match read_bounded_file(&environ_path, STARTUP_PROC_MAX_BYTES) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => continue, // exited in race
            Err(error) => {
                return ScopeOwnership::Unproven(format!(
                    "cannot prove ownership of pid {pid} in {unit}: {error}"
                ));
            }
        };
        let obs = match parse_startup_stamp_observation(&environ) {
            Ok(obs) => obs,
            Err(error) => {
                return ScopeOwnership::Unproven(format!(
                    "malformed ownership stamps on pid {pid} in {unit}: {error}"
                ));
            }
        };
        if obs.namespace.token_count > 1 {
            return ScopeOwnership::Foreign(format!(
                "pid {pid} in {unit} carries duplicate SEED_PROCESS_OWNERSHIP_NAMESPACE"
            ));
        }
        if obs.namespace.token_count == 1 {
            if obs.namespace.values[0] != domain.namespace {
                return ScopeOwnership::Foreign(format!(
                    "pid {pid} in {unit} carries foreign SEED_PROCESS_OWNERSHIP_NAMESPACE (another seed daemon home)"
                ));
            }
            if obs
                .socket
                .values
                .iter()
                .any(|socket| socket != &domain.legacy_socket)
            {
                return ScopeOwnership::Foreign(format!(
                    "pid {pid} in {unit} carries foreign SEED_SOCKET"
                ));
            }
            if obs.invocation.malformed {
                return ScopeOwnership::Unproven(format!(
                    "pid {pid} in {unit} carries malformed SEED_MODEL_INVOCATION_ID"
                ));
            }
            for &inv in &obs.invocation.canonical_values {
                if seen_inv.is_some_and(|exp| inv != exp) {
                    return ScopeOwnership::Foreign(format!(
                        "pid {pid} in {unit} invocation mismatch"
                    ));
                }
                seen_inv = Some(inv);
            }
            if let Some(sid) = expected_session {
                let ok_inv =
                    expected_invocation.is_none() || !obs.invocation.canonical_values.is_empty();
                if obs.session.malformed || obs.session.canonical_values.is_empty() || !ok_inv {
                    return ScopeOwnership::Unproven(format!(
                        "pid {pid} in {unit} missing session/inv stamp"
                    ));
                }
                if obs.session.canonical_values.iter().any(|s| s != &sid) {
                    return ScopeOwnership::Foreign(format!(
                        "pid {pid} in {unit} session stamp != {sid}"
                    ));
                }
            }
            owned_matches += 1;
        } else {
            if obs
                .socket
                .values
                .iter()
                .any(|socket| socket != &domain.legacy_socket)
            {
                return ScopeOwnership::Foreign(format!(
                    "pid {pid} in {unit} carries foreign SEED_SOCKET"
                ));
            }
            unproven_live += 1;
        }
    }

    if unproven_live > 0 {
        return ScopeOwnership::Unproven(format!(
            "live process in {unit} lacks this home's SEED_PROCESS_OWNERSHIP_NAMESPACE"
        ));
    }
    if owned_matches > 0 {
        return ScopeOwnership::OwnedByThisHome;
    }
    // Every PID we saw exited or was a zombie during the scan: re-check if the
    // scope is now genuinely empty.
    match read_bounded_file(&procs_path, STARTUP_PROC_MAX_BYTES) {
        Ok(None) if !scope_dir.exists() => ScopeOwnership::Empty,
        Ok(Some(bytes)) if bytes.iter().all(|b| b.is_ascii_whitespace()) => ScopeOwnership::Empty,
        _ => ScopeOwnership::Unproven(format!(
            "scope {unit} still lists tasks without provable ownership"
        )),
    }
}

/// All worker scope unit names in `slice_dir` (`seed-worker-*.scope`).
/// Returns `Ok(vec![])` when the slice directory does not exist yet.
/// Returns `Err` when `slice_dir` exists but cannot be read (caller fails closed).
fn all_worker_scope_units(slice_dir: &Path) -> std::io::Result<Vec<String>> {
    match std::fs::read_dir(slice_dir) {
        Ok(entries) => {
            let mut units = Vec::new();
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if is_worker_scope_unit(&name) {
                    units.push(name);
                }
            }
            units.sort();
            Ok(units)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

/// Whether a worker scope of this invocation may still hold a process. What
/// cannot be read counts as running.
#[cfg(target_os = "linux")]
pub(crate) fn worker_scope_may_run(invocation_id: Uuid) -> bool {
    let Some(slice) = seed_worker_slice_dir() else {
        return false;
    };
    matching_scope_units(&slice, invocation_id).map_or(true, |units| {
        units
            .iter()
            .any(|unit| !unit_is_clear(&slice, unit).unwrap_or(false))
    })
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn worker_scope_may_run(_invocation_id: Uuid) -> bool {
    false
}

/// All worker scope unit names in `slice_dir` matching `seed-worker-<inv>-*.scope`.
fn matching_scope_units(slice_dir: &Path, invocation_id: Uuid) -> std::io::Result<Vec<String>> {
    let prefix = format!("{}{invocation_id}-", identity::WORKER_UNIT_PREFIX);
    Ok(all_worker_scope_units(slice_dir)?
        .into_iter()
        .filter(|name| name.starts_with(&prefix))
        .collect())
}

/// Whether `slice_dir` has NO live process inside `unit`.
fn unit_is_clear(slice_dir: &Path, unit: &str) -> std::io::Result<bool> {
    let scope_dir = slice_dir.join(unit);
    let procs_path = scope_dir.join("cgroup.procs");
    match std::fs::read_to_string(&procs_path) {
        Ok(contents) => Ok(contents.trim().is_empty()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(!scope_dir.exists()),
        Err(error) => Err(error),
    }
}

/// Validate and SIGKILL one worker scope unit AFTER `inspect_scope_ownership`
/// returned `ScopeOwnership::OwnedByThisHome`.
///
/// Guards enforced before every signal:
/// 1. `identity::check_not_old_harness(home)` and `socket` (home is not old harness).
/// 2. `!identity::old_harness::owns_unit(unit)` (unit never matches `rsi*`/`rsid*`).
/// 3. `is_worker_scope_unit(unit)` (strict `seed-worker-*.scope` shape, safe ASCII).
/// 4. If `expected_invocation` is `Some(inv)`, exact prefix `seed-worker-<inv>-`.
/// 5. Member ownership already proved via `SEED_PROCESS_OWNERSHIP_NAMESPACE`.
#[cfg(target_os = "linux")]
fn stop_proved_worker_scope(
    home: &Path,
    socket: &Path,
    expected_invocation: Option<Uuid>,
    unit: &str,
) -> bool {
    if identity::check_not_old_harness(home).is_err()
        || identity::check_not_old_harness(socket).is_err()
    {
        tracing::error!(
            unit,
            "refusing to stop worker scope: daemon home check failed"
        );
        return false;
    }
    if identity::old_harness::owns_unit(unit) {
        tracing::error!(unit, "refusing to stop worker scope owned by old harness");
        return false;
    }
    if !is_worker_scope_unit(unit) {
        tracing::error!(unit, "refusing to stop non-worker unit");
        return false;
    }
    if let Some(invocation_id) = expected_invocation {
        let expected_prefix = format!("{}{invocation_id}-", identity::WORKER_UNIT_PREFIX);
        if !unit.starts_with(&expected_prefix) {
            tracing::error!(
                unit,
                %invocation_id,
                "refusing to stop unexpected unit name outside this invocation's worker scope"
            );
            return false;
        }
    }
    let target = SignalTarget {
        unit: Some(unit.to_string()),
        comm: None,
    };
    let reason = match expected_invocation {
        Some(invocation_id) => {
            format!(
                "startup recovery of ownership-proved worker scope for invocation {invocation_id}"
            )
        }
        None => format!("startup recovery of ownership-proved worker scope {unit}"),
    };
    let ok = {
        let mut command = std::process::Command::new("/usr/bin/systemctl");
        command
            .args(["--user", "kill", "--kill-whom=all", "--signal=SIGKILL"])
            .arg(unit)
            .env_remove("SEED_SESSION_TOKEN");
        run_bounded_scope_command(&mut command, SCOPE_KILL_TIMEOUT)
    };
    log_signal(
        &SignalRecord {
            pid: 0,
            pgid: None,
            signal: "SIGKILL",
            reason: &reason,
            target: &target,
        },
        std::panic::Location::caller(),
        if ok { "sent" } else { "failed" },
    );
    ok
}

fn wait_unit_clear(slice_dir: &Path, unit: &str, label: &str) -> std::result::Result<(), String> {
    let deadline = Instant::now() + SCOPE_CLEAR_GRACE;
    loop {
        match unit_is_clear(slice_dir, unit) {
            Ok(true) => return Ok(()),
            Ok(false) if Instant::now() < deadline => {
                std::thread::sleep(SCOPE_CLEAR_POLL);
            }
            Ok(false) => {
                return Err(format!(
                    "worker scope {unit} ({label}) could not be confirmed stopped within {} s",
                    SCOPE_CLEAR_GRACE.as_secs()
                ));
            }
            Err(error) => {
                return Err(format!(
                    "worker scope {unit} ({label}) could not be confirmed stopped: {error}"
                ));
            }
        }
    }
}

/// Prove ownership of and stop every worker scope matching `invocation_id` in
/// `slice_dir`, then confirm it cleared.
///
/// Returns `Ok(stopped_count)` when every matching scope is empty or proved
/// owned by this home and confirmed cleared. Returns `Err(reason)` when any
/// matching scope is foreign-owned (copied live home), unproven, or did not
/// clear within `SCOPE_CLEAR_GRACE` (caller preserves fail-closed).
#[cfg(target_os = "linux")]
pub(crate) async fn stop_and_confirm_scope_clear(
    home: PathBuf,
    socket: PathBuf,
    slice_dir: PathBuf,
    invocation_id: Uuid,
) -> std::result::Result<usize, String> {
    tokio::task::spawn_blocking(move || {
        let domain = StartupProcessDomain::for_socket(&socket);
        let units = matching_scope_units(&slice_dir, invocation_id)
            .map_err(|error| format!("cannot inspect worker slice (could not be confirmed stopped): {error}"))?;
        let mut stopped = 0_usize;
        let mut stopped_units = Vec::new();
        for unit in units {
            match inspect_scope_ownership(&slice_dir, &unit, &domain, Some(invocation_id), None) {
                ScopeOwnership::Empty => {}
                ScopeOwnership::OwnedByThisHome => {
                    if !stop_proved_worker_scope(&home, &socket, Some(invocation_id), &unit) {
                        return Err(format!(
                            "worker scope {unit} for invocation {invocation_id} could not be confirmed stopped (systemctl kill failed)"
                        ));
                    }
                    stopped += 1;
                    stopped_units.push(unit);
                }
                ScopeOwnership::Foreign(detail) => {
                    return Err(format!(
                        "worker scope {unit} for invocation {invocation_id} belongs to another daemon home and could not be confirmed stopped for this home: {detail}"
                    ));
                }
                ScopeOwnership::Unproven(detail) => {
                    return Err(format!(
                        "worker scope {unit} for invocation {invocation_id} ownership unproven and could not be confirmed stopped: {detail}"
                    ));
                }
            }
        }
        for unit in stopped_units {
            wait_unit_clear(&slice_dir, &unit, &format!("invocation {invocation_id}"))?;
        }
        Ok(stopped)
    })
    .await
    .map_err(|error| format!("scope stop task failed: {error}"))?
}

/// #9522 W2: prove that no live process in ANY `seed-worker-*.scope` in
/// `slice_dir` carries `SEED_SESSION_ID == session_id`.
///
/// Called for every `Starting`/`Running` row not already preserved by
/// invocation-id scope lookup — covering rows with `model_invocation_id == None`
/// on disk (which `Store::open`'s `repair_unattested_legacy_sessions` may have
/// backfilled with a synthetic UUID unrelated to any live scope name) as well
/// as rows with a stale `sessions.model_invocation_id`.
///
/// If a scope carrying `session_id` is proved owned by THIS home, stops it and
/// confirms clear. If any scope has unreadable members or a foreign-owned
/// member carrying `session_id`, returns `Err(reason)` so the row is preserved.
#[cfg(target_os = "linux")]
pub(crate) async fn prove_session_clear_in_slice(
    home: PathBuf,
    socket: PathBuf,
    slice_dir: PathBuf,
    session_id: Uuid,
) -> std::result::Result<usize, String> {
    tokio::task::spawn_blocking(move || {
        let domain = StartupProcessDomain::for_socket(&socket);
        let units = all_worker_scope_units(&slice_dir)
            .map_err(|error| format!("cannot inspect worker slice for session {session_id}: {error}"))?;
        let mut stopped = 0_usize;
        for unit in units {
            let scope_dir = slice_dir.join(&unit);
            let procs_path = scope_dir.join("cgroup.procs");
            let raw = match read_bounded_file(&procs_path, STARTUP_PROC_MAX_BYTES) {
                Ok(Some(bytes)) => bytes,
                Ok(None) => {
                    if !scope_dir.exists() {
                        continue;
                    }
                    return Err(format!(
                        "session {session_id} could not be confirmed stopped: scope {unit} missing cgroup.procs"
                    ));
                }
                Err(error) => {
                    return Err(format!(
                        "session {session_id} could not be confirmed stopped: cannot read {unit}/cgroup.procs: {error}"
                    ));
                }
            };
            let Ok(text) = std::str::from_utf8(&raw) else {
                return Err(format!(
                    "session {session_id} could not be confirmed stopped: non-utf8 cgroup.procs in {unit}"
                ));
            };
            let mut matches_session = false;
            let mut mixed_session = false;
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let Ok(pid) = line.parse::<i32>() else {
                    return Err(format!(
                        "session {session_id} could not be confirmed stopped: malformed pid in {unit}"
                    ));
                };
                match proc_task_state(pid) {
                    Ok(None) => continue,
                    Ok(Some(state)) if matches!(state, b'Z' | b'X' | b'x') => continue,
                    Ok(Some(_)) => {}
                    Err(error) => {
                        return Err(format!(
                            "session {session_id} could not be confirmed stopped: cannot read /proc/{pid}/stat: {error}"
                        ));
                    }
                }
                let env_path = PathBuf::from(format!("/proc/{pid}/environ"));
                let environ = match read_bounded_file(&env_path, STARTUP_PROC_MAX_BYTES) {
                    Ok(Some(bytes)) => bytes,
                    Ok(None) => continue,
                    Err(error) => {
                        return Err(format!(
                            "session {session_id} could not be confirmed stopped: cannot inspect pid {pid} in {unit}: {error}"
                        ));
                    }
                };
                let obs = parse_startup_stamp_observation(&environ).map_err(|error| {
                    format!(
                        "session {session_id} could not be confirmed stopped: malformed stamps on pid {pid}: {error}"
                    )
                })?;
                if obs.session.malformed {
                    return Err(format!(
                        "session {session_id} could not be confirmed stopped: malformed SEED_SESSION_ID on pid {pid}"
                    ));
                }
                if obs.session.canonical_values.contains(&session_id) {
                    matches_session = true;
                }
                if obs.session.canonical_values.is_empty()
                    || obs.session.canonical_values.iter().any(|s| s != &session_id)
                {
                    mixed_session = true;
                }
            }
            if matches_session {
                if mixed_session {
                    return Err(format!("session {session_id} scope {unit} has mixed session members"));
                }
                let unit_inv = unit
                    .strip_prefix(identity::WORKER_UNIT_PREFIX)
                    .filter(|r| matches!(r.as_bytes().get(36), Some(b'.' | b'-')))
                    .and_then(|r| Uuid::parse_str(&r[..36]).ok());
                match inspect_scope_ownership(&slice_dir, &unit, &domain, unit_inv, Some(session_id)) {
                    ScopeOwnership::Empty => {}
                    ScopeOwnership::OwnedByThisHome => {
                        if !stop_proved_worker_scope(&home, &socket, None, &unit) {
                            return Err(format!(
                                "session {session_id} scope {unit} could not be confirmed stopped"
                            ));
                        }
                        wait_unit_clear(&slice_dir, &unit, &format!("session {session_id}"))?;
                        stopped += 1;
                    }
                    ScopeOwnership::Foreign(detail) => {
                        return Err(format!(
                            "session {session_id} scope {unit} belongs to another daemon home and could not be confirmed stopped: {detail}"
                        ));
                    }
                    ScopeOwnership::Unproven(detail) => {
                        return Err(format!(
                            "session {session_id} scope {unit} ownership unproven and could not be confirmed stopped: {detail}"
                        ));
                    }
                }
            }
        }
        Ok(stopped)
    })
    .await
    .map_err(|error| format!("session scope check failed: {error}"))?
}

// #1633: macOS provider liveness module wired above L700 to stay clear of hub recovery hunks.
#[cfg(target_os = "macos")]
#[path = "recovery_macos.rs"]
pub(crate) mod macos;

#[cfg(not(target_os = "linux"))]
type P = PathBuf;
#[cfg(not(target_os = "linux"))]
type R = std::result::Result<usize, String>;
#[cfg(not(target_os = "linux"))]
pub(crate) fn seed_worker_slice_dir() -> Option<P> {
    Some(P::new())
}
#[cfg(target_os = "macos")]
pub(crate) async fn stop_and_confirm_scope_clear(h: P, s: P, _: P, inv: Uuid) -> R {
    macos::confirm_invocation_clear(h, s, inv).await
}
#[cfg(target_os = "macos")]
pub(crate) async fn prove_session_clear_in_slice(h: P, s: P, _: P, sid: Uuid) -> R {
    macos::confirm_session_clear(h, s, sid).await
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) async fn stop_and_confirm_scope_clear(_: P, _: P, _: P, _: Uuid) -> R {
    Ok(0)
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) async fn prove_session_clear_in_slice(_: P, _: P, _: P, _: Uuid) -> R {
    Ok(0)
}

#[derive(Default)]
struct ActiveInvocations {
    ids: HashSet<Uuid>,
    by_session: HashMap<Uuid, Vec<Uuid>>,
}

/// Group all active/cancelable invocations by session so stale bindings cannot escape.
fn load_active_invocations(store: &rsid_store::store::Store) -> Result<ActiveInvocations> {
    let mut active = ActiveInvocations::default();
    let mut after: Option<String> = None;
    loop {
        let batch = store.list_cancelable_model_invocation_records_batch(256, after.as_deref())?;
        if batch.is_empty() {
            break;
        }
        after = batch.last().map(|record| record.id.to_string());
        for record in batch {
            active.ids.insert(record.id);
            if let Some(id) = record.owner.session_id {
                active.by_session.entry(id).or_default().push(record.id);
            }
        }
    }
    Ok(active)
}

fn cleanup_only(status: SessionStatus) -> bool {
    matches!(
        status,
        SessionStatus::Completed
            | SessionStatus::Failed
            | SessionStatus::Interrupted
            | SessionStatus::WaitingApproval
    )
}

fn is_active_status(status: SessionStatus) -> bool {
    matches!(status, SessionStatus::Starting | SessionStatus::Running)
}

fn owned_inv(db: &Store, sid: Uuid, id: Option<Uuid>) -> Result<Option<Uuid>> {
    let Some(id) = id else { return Ok(None) };
    Ok(match db.load_model_invocation_record(id)? {
        Some(r) if r.owner.session_id != Some(sid) => None,
        _ => Some(id),
    })
}

fn load_session_recovery(
    db: &Store,
    a: &ActiveInvocations,
    sid: Uuid,
    run: bool,
    ext: Option<Uuid>,
) -> Result<(Vec<Uuid>, bool, bool)> {
    let mut invs = a.by_session.get(&sid).cloned().unwrap_or_default();
    if run {
        invs.extend(owned_inv(db, sid, db.session_model_invocation_id(sid)?)?);
    }
    invs.extend(owned_inv(db, sid, ext)?);
    invs.sort_unstable();
    invs.dedup();
    let ev = if run { db.load_events(sid)? } else { vec![] };
    let m = ev
        .iter()
        .any(|e| matches!(e.event_type, EventType::Message | EventType::ToolUse));
    Ok((invs, !ev.is_empty(), m))
}

pub(crate) fn recovery_invocation(
    store: &rsid_store::store::Store,
    session_id: Uuid,
) -> Result<Option<Uuid>> {
    let active = load_active_invocations(store)?
        .by_session
        .get(&session_id)
        .and_then(|ids| ids.first().copied());
    if store
        .get_session(session_id)?
        .is_some_and(|s| cleanup_only(s.status))
    {
        return Ok(active);
    }
    let row = owned_inv(
        store,
        session_id,
        store.session_model_invocation_id(session_id)?,
    )?;
    Ok(active.or(row))
}

/// The sandbox itself is the durable record, including a crash between the
/// two writes. An inspection error requires recovery, never a clean verdict.
fn login_may_remain(base: &Path, session: &Session) -> bool {
    session.sandbox_root.as_deref().is_some_and(|root| {
        crate::launch::checked_login_root(base, session.id, root)
            .and_then(|()| {
                rsid_providers::worker_isolation::claude_config::session_login_present(
                    base, session.id,
                )
            })
            .unwrap_or(true)
    })
}

async fn settle_recovered_session(
    daemon: &Arc<Daemon>,
    mut session: Session,
    any_event: bool,
    meaningful: bool,
) -> Result<Option<SessionStatus>> {
    let session_id = session.id;
    let decision = terminal_decision(TerminalEvidence {
        expected_generation: 1,
        active_generation: Some(1),
        break_reason: MonitorBreakReason::Interrupted,
        received_any_event: any_event,
        received_meaningful_output: meaningful,
        prior_meaningful_output: false,
        current_result: TerminalResult::None,
        process_handle_present: false,
        process_alive: false,
        exit_code: None,
        stream_drained: true,
        settlement: ProcessSettlementOutcome::NoHandle,
        supports_multi_turn: false,
        turn_outcome: TerminalTurnOutcome::NotMultiTurn,
        pending_archive: false,
        stall_interrupted: false,
        interrupt_requested: false,
        pending_question: false,
        provider_exit_stop: false,
        exit_status_unreported: false,
        rotation_action: TerminalRotationAction::None,
    });
    let TerminalDecision::Finalize(finalize) = decision else {
        tracing::error!(%session_id, ?decision, "the terminal decision did not finalize a row left running");
        return Ok(None);
    };
    session.status = finalize.status;
    session.stop_reason = Some("daemon_died_turn_cut_off".to_string());
    crate::launch::settle_row(daemon, &session).await?;
    Ok(Some(finalize.status))
}

/// Run complete start-up recovery BEFORE the daemon binds its socket:
/// 1. Reconcile `operator_messages` (`dispatching` -> `queued`,
///    `effect_possible` -> `uncertain`).
/// 2. Stop ownership-proved surviving worker scopes of this home's invocations
///    and reap any surviving processes stamped with this daemon's ownership
///    namespace. Foreign or unproven scopes are NEVER signalled and stay
///    preserved fail-closed.
/// 3. Settle every `Starting`/`Running` session whose provider is confirmed
///    stopped via the kept `terminal_decision`, and reconcile active model
///    invocations while preserving any whose scope could not be proved cleared.
///
/// Any hard error here propagates to `daemon::run`, which refuses to serve.
pub async fn recover_at_startup(daemon: &Arc<Daemon>) -> Result<()> {
    // 1. Operator messages first: pre-effect claims become retryable `queued`,
    //    post-effect claims become `uncertain` so no message is delivered twice.
    let (retryable_msgs, uncertain_msgs) = daemon
        .write(|store| store.reconcile_operator_messages_at_startup())
        .await?;
    if retryable_msgs > 0 || uncertain_msgs > 0 {
        eprintln!(
            "seedd start-up: reconciled operator messages (requeued={retryable_msgs}, uncertain={uncertain_msgs})"
        );
    }

    // Defensive check before any start-up kill: this home and socket are never
    // inside the old harness's property.
    identity::check_not_old_harness(&daemon.home)
        .map_err(|refusal| DaemonError::Process(refusal.to_string()))?;
    identity::check_not_old_harness(&daemon.listen_path)
        .map_err(|refusal| DaemonError::Process(refusal.to_string()))?;

    // 2. Collect all sessions left Starting/Running AND all active model
    //    invocations (the union covers #9520 review warning 2: crash between
    //    spawn_checked and sessions.status = Running committing).
    let base = daemon.sandboxes.base().to_owned();
    let (left, active_by_session, mut candidate_invocations) = daemon
        .read(move |store| {
            let active = load_active_invocations(store)?;
            let mut left = Vec::new();
            for session in store.load_sessions()? {
                let running = is_active_status(session.status);
                let has_active = active.by_session.contains_key(&session.id);
                if !running
                    && !has_active
                    && !(cleanup_only(session.status) && login_may_remain(&base, &session))
                {
                    continue;
                }
                let (invs, any_event, meaningful) =
                    load_session_recovery(store, &active, session.id, running, None)?;
                left.push((session, invs, any_event, meaningful));
            }
            Ok((left, active.by_session, active.ids))
        })
        .await?;
    for (_, invs, _, _) in &left {
        candidate_invocations.extend(invs.iter().copied());
    }

    // 3a. Prove ownership of and stop surviving worker scopes belonging to THIS
    //     home's candidate invocations inside `seed.slice/seed-workers.slice`.
    let slice_dir = seed_worker_slice_dir();
    let mut preserved: HashSet<Uuid> = HashSet::new();
    let mut preserved_reasons: HashMap<Uuid, String> = HashMap::new();
    let mut scopes_stopped = 0_usize;
    if !candidate_invocations.is_empty() {
        match &slice_dir {
            Some(slice_dir) => {
                for &invocation in &candidate_invocations {
                    match stop_and_confirm_scope_clear(
                        daemon.home.clone(),
                        daemon.listen_path.clone(),
                        slice_dir.clone(),
                        invocation,
                    )
                    .await
                    {
                        Ok(stopped) => scopes_stopped += stopped,
                        Err(reason) => {
                            tracing::warn!(
                                %invocation,
                                %reason,
                                "surviving worker scope could not be confirmed stopped; preserving invocation"
                            );
                            preserved.insert(invocation);
                            preserved_reasons.insert(invocation, reason);
                        }
                    }
                }
            }
            None => {
                let reason =
                    "worker slice cgroup directory is unreadable at start-up; could not be confirmed stopped"
                        .to_string();
                tracing::warn!("{reason}");
                for &invocation in &candidate_invocations {
                    preserved.insert(invocation);
                    preserved_reasons.insert(invocation, reason.clone());
                }
            }
        }
    }

    // 3b. Run the kept ownership-verified `/proc` orphan reaper for this
    //     daemon's exact socket/database namespace (kills any surviving child
    //     carrying `SEED_PROCESS_OWNERSHIP_NAMESPACE` via pidfd + start_time +
    //     environ reproof + `!old_harness::owns_unit`). A hard error here fails
    //     start-up recovery (#9522 W2) rather than silently serving broken rows.
    let mut preserved_sessions: HashMap<Uuid, PreservedStartupSession> = HashMap::new();
    let reaped_orphans = match daemon
        .read(|store| rsid_ops::reaper::reap_startup_process_ownership_checked(store))
        .await
    {
        Ok(reaped) => reaped,
        // #1633: macOS cohort holds preserve affected startup sessions fail-closed rather than aborting boot.
        #[cfg(target_os = "macos")]
        Err(error)
            if macos::hold_startup_cohort_error(
                &error,
                &left,
                &candidate_invocations,
                &mut preserved,
                &mut preserved_reasons,
                &mut preserved_sessions,
            ) =>
        {
            0
        }
        Err(error) => return Err(error),
    };

    // 4. Settle every Starting/Running session whose provider is proved clear,
    //    and explicitly record every preserved session (#9522 W2).
    let mut settled = 0_usize;
    // #1633: fail closed on macOS active invocations or Starting/Running rows missing a provider record and prune settled records.
    #[cfg(target_os = "macos")]
    {
        let current_boot = rsid_core::os_boot::macos_boot_session_uuid();
        let store_boot_changed = daemon
            .read(move |store| {
                rsid_ops::process_recovery::previous_os_boot_is_gone(store, current_boot)
            })
            .await
            .unwrap_or(false);
        tokio::task::block_in_place(|| {
            macos::finish_startup_checks(
                &daemon.home,
                &daemon.listen_path,
                &left,
                &candidate_invocations,
                current_boot,
                store_boot_changed,
                &mut preserved,
                &mut preserved_reasons,
                &mut preserved_sessions,
            );
        });
    }
    let mut to_settle = Vec::new();
    for (session, invs, any_event, meaningful) in left {
        let session_id = session.id;
        #[cfg(target_os = "macos")]
        if preserved_sessions.contains_key(&session_id) {
            continue;
        }
        let rep = invs.first().copied();
        match invs.iter().find(|inv| preserved.contains(inv)).copied() {
            Some(inv) => {
                let reason = preserved_reasons
                    .get(&inv)
                    .cloned()
                    .unwrap_or_else(|| "worker scope could not be confirmed stopped".to_string());
                eprintln!(
                    "seedd start-up: preserved session={session_id} invocation={inv} ({reason}); re-check with InterruptSession once cleared"
                );
                preserved.extend(invs.iter().copied());
                preserved_sessions.insert(
                    session_id,
                    PreservedStartupSession {
                        session_id,
                        invocation_id: Some(inv),
                        reason,
                    },
                );
                continue;
            }
            None => {
                // #9522 W2: prove no live worker scope in the slice carries
                // `SEED_SESSION_ID == session_id` before settling. This covers
                // both `model_invocation_id == None`, rows whose NULL invocation
                // was backfilled by `Store::open`'s `repair_unattested_legacy_sessions`
                // with a synthetic UUID, and rows with a stale invocation pointer.
                let slice_check = match &slice_dir {
                    Some(slice_dir) => {
                        prove_session_clear_in_slice(
                            daemon.home.clone(),
                            daemon.listen_path.clone(),
                            slice_dir.clone(),
                            session_id,
                        )
                        .await
                    }
                    None => Err(
                        "worker slice cgroup directory is unreadable; session could not be confirmed stopped"
                            .to_string(),
                    ),
                };
                match slice_check {
                    Ok(stopped) => scopes_stopped += stopped,
                    Err(reason) => {
                        let inv_label = rep.map_or_else(|| "none".to_string(), |i| i.to_string());
                        eprintln!(
                            "seedd start-up: preserved session={session_id} invocation={inv_label} ({reason}); re-check with InterruptSession once cleared"
                        );
                        preserved.extend(invs.iter().copied());
                        preserved_sessions.insert(
                            session_id,
                            PreservedStartupSession {
                                session_id,
                                invocation_id: rep,
                                reason,
                            },
                        );
                        continue;
                    }
                }
            }
        }

        if crate::launch::remove_sandbox_login_copy(
            daemon,
            session_id,
            rep,
            session.sandbox_root.as_deref(),
        )
        .await
        .is_err()
        {
            preserved.extend(invs.iter().copied());
            continue;
        }
        if is_active_status(session.status) {
            to_settle.push((session, rep, any_event, meaningful));
        }
    }
    let mk = |session_id, invocation_id, reason| PreservedStartupSession {
        session_id,
        invocation_id,
        reason,
    };
    for (sid, invs) in active_by_session {
        if let Some(&inv) = invs.iter().find(|i| preserved.contains(i)) {
            preserved.extend(invs.iter().copied());
            let why = preserved_reasons.get(&inv).cloned().unwrap_or_default();
            preserved_sessions
                .entry(sid)
                .or_insert_with(|| mk(sid, Some(inv), why));
        }
    }

    daemon.persistence.barrier().await?;
    let (reconciled, still_active) = daemon
        .read(move |db| {
            let n = db.reconcile_running_model_invocations_preserving(&preserved)?;
            db.refresh_harness_session_usage(None)?;
            Ok((n, load_active_invocations(db)?))
        })
        .await?;
    for (session, rep, any_event, meaningful) in to_settle {
        let sid = session.id;
        let err = if let Some(still) = still_active.by_session.get(&sid) {
            Some((still.first().copied(), "invocation stayed active".into()))
        } else {
            match settle_recovered_session(daemon, session, any_event, meaningful).await {
                Ok(Some(status)) => {
                    settled += 1;
                    tracing::warn!(session_id = %sid, ?status, "settled session left running");
                    None
                }
                Ok(None) => Some((rep, "terminal_decision did not finalize session".into())),
                Err(error) => Some((rep, error.to_string())),
            }
        };
        if let Some((inv, why)) = err {
            preserved_sessions.insert(sid, mk(sid, inv, why));
        }
    }
    for (sid, still) in still_active.by_session {
        let inv = still.first().copied();
        let why = "invocation stayed active".to_string();
        preserved_sessions
            .entry(sid)
            .or_insert_with(|| mk(sid, inv, why));
    }
    let preserved_ids: HashSet<Uuid> = {
        let mut guard = daemon
            .startup_preserved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (sid, entry) in preserved_sessions {
            guard.entry(sid).or_insert(entry);
        }
        guard.keys().copied().collect()
    };
    daemon
        .write(move |store| {
            for s in store.load_sessions()? {
                if preserved_ids.contains(&s.id)
                    || s.pending_question.is_none()
                    || is_active_status(s.status)
                {
                    continue;
                }
                if s.status == SessionStatus::WaitingApproval {
                    store.clear_stale_pending_question_if_unanswerable(s.id)?;
                } else {
                    store.clear_pending_question_on_non_wait(s.id)?;
                }
            }
            Ok(())
        })
        .await?;
    if settled > 0 || reconciled > 0 || scopes_stopped > 0 || reaped_orphans > 0 {
        eprintln!(
            "seedd start-up: settled {settled} session(s) left running by an earlier daemon, stopped {scopes_stopped} scope(s), reaped {reaped_orphans} orphan(s), closed {reconciled} invocation(s)"
        );
    }
    // #9664: Settle any leftover `state = 'running'` rows in `main.agent_jobs` (if the table
    // #9664: exists) to `'lost'` (`daemon_restart`) BEFORE binding the socket or starting wakes.
    let _ = crate::agent_jobs::recover_running_jobs_at_startup(daemon).await?;
    // #1633: refresh <home>/turns/.macos-boot-uuid after startup recovery completes and before any new turn can be admitted on this boot.
    #[cfg(target_os = "macos")]
    tokio::task::block_in_place(|| {
        macos::refresh_boot_uuid(&daemon.home, rsid_core::os_boot::macos_boot_session_uuid())
    })
    .map_err(DaemonError::Process)?;
    Ok(())
}

pub fn preserved(daemon: &Daemon, session_id: Uuid) -> Option<Option<Uuid>> {
    crate::launch::lock(&daemon.startup_preserved)
        .get(&session_id)
        .map(|p| p.invocation_id)
}

pub fn preserved_session_ids(d: &Daemon) -> Vec<Uuid> {
    crate::launch::lock(&d.startup_preserved)
        .keys()
        .copied()
        .collect()
}

/// #9522 W2: on-demand recovery for a session preserved fail-closed at start-up
/// (called by `InterruptSession` / `InterruptSessionNow` when the session has
/// no live turn of this daemon).
///
/// Re-checks scope ownership and liveness without restarting `seedd`:
/// - If the scope is now clear (or owned by this home, in which case it is
///   stopped and confirmed clear): settles the session `Interrupted`
///   (`daemon_died_turn_cut_off`), closes its invocation, removes it from
///   `startup_preserved`, and returns so `ContinueSession` works.
/// - If the scope is STILL live and foreign-owned or unstoppable: leaves the
///   foreign/live scope untouched and returns a structured RPC refusal
///   (`startup_recovery_preserved`).
pub async fn try_recover_preserved_session(
    daemon: &Arc<Daemon>,
    stop: &crate::lifecycle::Interrupt,
    expected: Option<Uuid>,
    left: &mut Duration,
) -> Result<()> {
    let session_id = stop.session_id;
    let gate = stop.gate(daemon, left).await?;
    let conflict = || DaemonError::StructuredRpc {
        rpc_code: INVALID_PARAMS,
        message: format!("session_turn_active: recovery of {session_id} is busy or superseded"),
        data: json!({ "code": "session_turn_active" }),
    };
    // Share the launch/continue reservation through both the reaper and
    // settlement. A losing interrupt must not retarget a newer generation.
    let reservation =
        crate::launch::Turns::reserve(daemon, session_id, daemon.shutdown.child_token())
            .ok_or_else(conflict)?;
    if preserved(daemon, session_id) != Some(expected) {
        return Err(conflict());
    }
    let loaded = daemon
        .read(move |store| {
            let Some(session) = store.get_session(session_id)? else {
                return Ok(None);
            };
            let active = load_active_invocations(store)?;
            let running = is_active_status(session.status);
            let (invs, any_event, meaningful) =
                load_session_recovery(store, &active, session_id, running, expected)?;
            Ok(Some((session, invs, any_event, meaningful)))
        })
        .await?;
    let (session, invs, any_event, meaningful) = loaded.ok_or_else(conflict)?;
    stop.pause(daemon).await?;
    drop(gate);

    let Some(slice_dir) = tokio::task::block_in_place(seed_worker_slice_dir) else {
        let detail = "worker slice cgroup directory is unreadable".to_string();
        return Err(DaemonError::StructuredRpc {
            rpc_code: INVALID_PARAMS,
            message: format!("startup_recovery_preserved: {detail}"),
            data: json!({ "code": "startup_recovery_preserved", "detail": detail, "pause_recorded": true }),
        });
    };

    let (h, s) = (daemon.home.clone(), daemon.listen_path.clone());
    let check: std::result::Result<(), String> = async {
        for inv in invs {
            stop_and_confirm_scope_clear(h.clone(), s.clone(), slice_dir.clone(), inv).await?;
        }
        prove_session_clear_in_slice(h, s, slice_dir, session_id).await?;
        Ok(())
    }
    .await;
    if let Err(reason) = check {
        let _gate = stop.gate(daemon, left).await?;
        let mut guard = daemon
            .startup_preserved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.insert(
            session_id,
            PreservedStartupSession {
                session_id,
                invocation_id: expected,
                reason: reason.clone(),
            },
        );
        return Err(DaemonError::StructuredRpc {
            rpc_code: INVALID_PARAMS,
            message: format!("startup_recovery_preserved: {reason}"),
            data: json!({ "code": "startup_recovery_preserved", "detail": reason, "pause_recorded": true }),
        });
    }

    // #9522 review 2 BLOCKER (`ondemand_recovery_reaper_kills_live_turns`):
    // run ONLY the session-scoped runtime reaper (`namespaced_session_ids =
    // Some({session_id})`), NEVER the boot-wide reaper
    // (`reap_startup_process_ownership_checked`, which uses
    // `namespaced_session_ids = None` and would SIGKILL every other live turn
    // of this serving daemon).
    tokio::task::spawn_blocking(move || {
        rsid_ops::reaper::reap_capacity_orphans_checked(session_id)
    })
    .await
    .map_err(|error| DaemonError::Process(format!("session orphan reaper task: {error}")))??;

    crate::launch::remove_login(daemon, &session, expected).await?;
    let _gate = stop.gate(daemon, left).await?;
    if preserved(daemon, session_id) != Some(expected) {
        return Err(conflict());
    }
    daemon.persistence.barrier().await?;
    // #9551 F2b & silent_ledger_noop: close all running invocations for `session_id` first.
    let close_all = move |db: &Store| {
        let a = load_active_invocations(db)?;
        let mut others = a.ids;
        for inv in a.by_session.get(&session_id).into_iter().flatten() {
            others.remove(inv);
        }
        db.reconcile_running_model_invocations_preserving(&others)?;
        db.refresh_harness_session_usage(Some(session_id))?;
        if load_active_invocations(db)?
            .by_session
            .contains_key(&session_id)
        {
            return Err(DaemonError::Store("invocation stayed active".into()));
        }
        Ok(())
    };
    daemon.read(close_all).await?;
    if is_active_status(session.status) || session.status == SessionStatus::WaitingApproval {
        if settle_recovered_session(daemon, session, any_event, meaningful)
            .await?
            .is_none()
        {
            return Err(DaemonError::Process(format!(
                "terminal_decision did not finalize preserved session {session_id}"
            )));
        }
    } else if session.pending_question.is_some() {
        daemon
            .write(move |db| db.clear_pending_question_on_non_wait(session_id))
            .await?;
    }
    {
        let mut guard = daemon
            .startup_preserved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.remove(&session_id);
    }
    drop(reservation);
    Ok(())
}
