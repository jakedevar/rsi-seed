//! Offline operator override of a recovery hold, never an absence proof.
//! The lease excludes daemon launches, not arbitrary process births. The
//! operator explicitly attests both the saved baseline and subsequent churn.

#[cfg(target_os = "macos")]
mod inventory;
pub(crate) mod legacy;
mod receipt;

#[cfg(test)]
mod bounded_snapshot_tests;

#[cfg(target_os = "macos")]
use crate::startup_process_identity::{StartupProcessOwnership, parse_startup_stamp_observation};
use receipt::Snapshot;
#[cfg(target_os = "macos")]
use receipt::{read_receipt, write_receipt};
use rsid_core::error::{DaemonError, Result};
#[cfg(target_os = "macos")]
use rsid_core::libproc_macos::recovery::read_environment_classified;
#[cfg(target_os = "macos")]
use rsid_core::libproc_macos::{
    credentials, executable, list_pids, process_start, working_directory,
};
use rsid_store::store::Store;
#[cfg(target_os = "macos")]
use rusqlite::TransactionBehavior;
use rusqlite::params;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
#[cfg(target_os = "macos")]
use std::time::{Duration, Instant};
use uuid::Uuid;

fn refused(detail: impl std::fmt::Display) -> DaemonError {
    DaemonError::Process(format!("recovery_attestation_refused: {detail}"))
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Withheld {
    pid: i32,
    start_time_micros: u64,
    executable: Option<PathBuf>,
    cwd: PathBuf,
}

// Keep ordinary review and durable legacy evidence bound to the same complete
// succession records, including relationships through an owned invocation.
const SUCCESSION_RECORDS: &str = "SELECT * FROM manager_root_successions WHERE ?1 IN (manager_session_id,predecessor_session_id,candidate_session_id) OR model_invocation_id IN (SELECT id FROM model_invocations WHERE session_id=?1 AND invocation_kind='session_lifecycle') ORDER BY operation_id";

/// No state is opened before the lease and legacy incumbent check. Dry-run
/// opens SQLite read-only, and neither mode runs migrations or normal startup.
#[cfg(target_os = "macos")]
pub fn run(
    receipt_path: &Path,
    confirm: Option<&str>,
    attest_churn: bool,
    legacy_session: Option<Uuid>,
) -> Result<()> {
    if rsi_common::identity::env_var_os("SEED_SESSION_TOKEN").is_some() {
        return Err(refused("operator_only"));
    }
    let socket = crate::config::Config::from_env().socket_path;
    let database = socket
        .parent()
        .ok_or_else(|| refused("socket has no parent"))?
        .join(rsi_common::identity::DB_FILENAME);
    let _guard = crate::instance_guard::DaemonInstanceGuard::acquire(&database, &socket)?;
    match std::os::unix::net::UnixStream::connect(&socket) {
        Ok(_) => return Err(refused("live_daemon_socket; stop rsid first")),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) => {}
        Err(error) => return Err(error.into()),
    }
    let store = Store::open_existing_recovery(&database, confirm.is_some())?;
    let tx = rusqlite::Transaction::new_unchecked(
        &store.conn,
        if confirm.is_some() {
            TransactionBehavior::Immediate
        } else {
            TransactionBehavior::Deferred
        },
    )?;
    // The saved receipt, never a later inventory, supplies the reviewed set.
    let snapshot = if let Some(digest) = confirm {
        if !attest_churn {
            return Err(refused("explicit --attest-process-churn required"));
        }
        let reviewed = read_receipt(receipt_path, digest)?;
        if reviewed.legacy_session != legacy_session {
            return Err(refused("receipt legacy session scope mismatch"));
        }
        reviewed
    } else {
        let processes = inventory(&store, &[])?;
        let snapshot = match legacy_session {
            None => snapshot(&store, processes)?,
            Some(session) => snapshot_selected(&store, processes, Some(session))?,
        };
        write_receipt(receipt_path, &snapshot)?;
        snapshot
    };
    println!(
        "{}",
        serde_json::json!({"holding_rows":snapshot.rows,
        "baseline_processes":snapshot.withheld,"digest":snapshot.digest,
        "receipt":receipt_path,"attestation_scope":snapshot.attestation_scope,
        "legacy_session":snapshot.legacy_session,
        "legacy_action":snapshot.legacy_session.map(|_| "Only the explicitly selected legacy session is settled; no historical admission or launch is asserted; journals remain unchanged; unrelated holds remain."),
        "action":receipt::ATTESTATION})
    );
    if let Some(confirm) = confirm {
        let audit = confirm_snapshot(&store, &tx, confirm, &snapshot, || {
            inventory(&store, &snapshot.withheld)
        })?;
        tx.commit()?;
        println!(
            "{}",
            serde_json::json!({"settlement":"operator_attested_absence",
            "audit_storage":"unique_key", "attestation_scope":snapshot.attestation_scope,
            "process_changes":audit["process_changes"], "action":"restart rsid"})
        );
    }
    // Dropping a dry-run's read transaction writes no database state.
    Ok(())
}

#[cfg(target_os = "macos")]
fn inventory(store: &Store, baseline: &[Withheld]) -> Result<Vec<Withheld>> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut pids = list_pids().ok_or_else(|| refused("process inventory unavailable"))?;
    // A missing PID-list entry alone is not evidence that a reviewed process
    // exited. Reinspect every baseline PID, even when it was not listed.
    pids.extend(baseline.iter().map(|p| p.pid));
    pids.sort_unstable();
    pids.dedup();
    if pids.len() > 131_072 {
        return Err(refused("process inventory bound"));
    }
    let mut withheld = Vec::new();
    let mut ownership = StartupProcessOwnership::for_sessions(Default::default());
    ownership.namespaced_session_ids = None;
    for pid in pids {
        if Instant::now() >= deadline {
            return Err(refused("process inventory deadline"));
        }
        if pid <= 0 || pid == std::process::id() as i32 {
            continue;
        }
        if let Some(process) = inventory::observe(
            pid,
            || credentials(pid),
            || process_start(pid),
            || read_environment_classified(pid),
            || {
                (
                    working_directory(pid).ok().map(|cwd| cwd.path),
                    executable(pid).ok().flatten(),
                )
            },
            |environment| authenticate_process(store, &mut ownership, pid, environment, deadline),
        )? {
            withheld.push(process);
        }
    }
    withheld.sort_by_key(|process| (process.pid, process.start_time_micros));
    Ok(withheld)
}

#[cfg(target_os = "macos")]
fn authenticate_process(
    store: &Store,
    ownership: &mut StartupProcessOwnership,
    pid: i32,
    environment: &[u8],
    deadline: Instant,
) -> Result<()> {
    let stamps = parse_startup_stamp_observation(&environment)?;
    let sessions: Vec<_> = stamps.session.canonical_values.iter().copied().collect();
    let invocations: Vec<_> = stamps.invocation.canonical_values.iter().copied().collect();
    (ownership.session_ids, ownership.invocation_ids) =
        store.authorize_startup_process_ids(&sessions, &invocations, deadline)?;
    if stamps.authorized_exact_stamp(pid, &ownership)?.is_some() {
        return Err(refused(format!(
            "authenticated cohort process {pid} is live; stop it first"
        )));
    }
    Ok(())
}

/// Hash complete selected records (including journals and exclusive roots),
/// not merely row IDs. Never print or audit private row contents.
#[cfg(target_os = "macos")]
fn snapshot(store: &Store, withheld: Vec<Withheld>) -> Result<Snapshot> {
    snapshot_selected(store, withheld, None)
}

#[cfg(target_os = "macos")]
fn snapshot_selected(
    store: &Store,
    withheld: Vec<Withheld>,
    legacy_session: Option<Uuid>,
) -> Result<Snapshot> {
    let boot_uuid = rsid_core::os_boot::macos_boot_session_uuid()
        .ok_or_else(|| refused("verified OS boot UUID unavailable"))?;
    snapshot_selected_at_boot(store, withheld, legacy_session, boot_uuid)
}

fn snapshot_selected_at_boot(
    store: &Store,
    withheld: Vec<Withheld>,
    legacy_session: Option<Uuid>,
    boot_uuid: Uuid,
) -> Result<Snapshot> {
    let rows = crate::process_recovery::holding_rows_for(store, legacy_session)?;
    if rows.len() > 256 {
        return Err(refused("holding row bound exceeded"));
    }
    let sessions: BTreeSet<_> = rows
        .iter()
        .map(|row| {
            row["session_id"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| refused("holding row has no session"))
        })
        .collect::<Result<_>>()?;
    let roots = exclusive_roots(store, &sessions)?;
    let mut hasher = Sha256::new();
    hasher.update(b"rsi-offline-recovery-held-state/v3\0");
    let mut bytes = 0;
    if let Some(session) = legacy_session {
        if rows.is_empty() || sessions != BTreeSet::from([session.to_string()]) {
            return Err(refused("selected legacy session has no held obligations"));
        }
        if !legacy::requires_legacy_action(store, session)? {
            return Err(refused(
                "selected session has an admitted matching lifecycle; use ordinary recovery",
            ));
        }
        hasher.update(legacy::fingerprint(store, session)?.as_bytes());
    }
    hash_query(
        store,
        "SELECT * FROM daemon_settings WHERE key IN ('daemon_incarnation_restored_at','daemon_incarnation_restored_os_boot_uuid') ORDER BY key",
        &[],
        &mut hasher,
        &mut bytes,
    )?;
    for session in &sessions {
        for sql in [
            "SELECT * FROM sessions WHERE id=?1 ORDER BY id",
            "SELECT * FROM model_invocations WHERE session_id=?1 AND invocation_kind='session_lifecycle' ORDER BY id",
            "SELECT * FROM provider_turn_custody WHERE session_id=?1 AND state IN ('live','adopted') ORDER BY invocation_id",
            "SELECT * FROM daemon_restart_intents WHERE session_id=?1 ORDER BY id",
            "SELECT * FROM agent_child_relaunch_intents WHERE tip_session_id=?1 ORDER BY request_id",
            // Bind every role, including a held predecessor/manager and an
            // independently held lifecycle. Hash private frozen state only
            // internally, with the same record/byte bounds as other journals.
            SUCCESSION_RECORDS,
            "SELECT * FROM daemon_settings WHERE key GLOB 'recovery_absence_attestation:*' AND json_valid(value) AND json_extract(value,'$.legacy_settlement.session_id')=?1 ORDER BY key",
            "SELECT * FROM sandbox_custody_roots WHERE owner_session_id=?1 OR custody_id IN (SELECT sandbox_custody_id FROM sessions WHERE id=?1) ORDER BY custody_id",
        ] {
            hash_query(store, sql, &[session.as_str()], &mut hasher, &mut bytes)?;
        }
    }
    hasher.update(serde_json::to_vec(&rows)?);
    hasher.update(serde_json::to_vec(&roots)?);
    hasher.update(serde_json::to_vec(&boot_uuid)?);
    let database = match store.conn.path() {
        Some(path) if !path.is_empty() => Path::new(path).canonicalize()?,
        _ => PathBuf::from(":memory:"),
    };
    hasher.update(serde_json::to_vec(&database)?);
    let mut snapshot = Snapshot {
        version: if legacy_session.is_some() { 4 } else { 2 },
        database,
        attestation_scope: receipt::SCOPE.into(),
        boot_uuid,
        rows,
        sessions,
        legacy_session,
        roots,
        withheld,
        state_digest: format!("sha256:{}", hex::encode(hasher.finalize())),
        digest: String::new(),
    };
    snapshot.digest = snapshot.checksum()?;
    Ok(snapshot)
}

fn exclusive_roots(store: &Store, sessions: &BTreeSet<String>) -> Result<BTreeSet<PathBuf>> {
    let mut roots = BTreeSet::new();
    for session in sessions {
        let mut query = store.conn.prepare(
            "SELECT sandbox_root FROM sessions WHERE id=?1 AND sandbox_root IS NOT NULL
             UNION SELECT sandbox_root FROM sandbox_custody_roots WHERE owner_session_id=?1
               OR custody_id IN (SELECT sandbox_custody_id FROM sessions WHERE id=?1)",
        )?;
        for root in query.query_map([session], |row| row.get::<_, String>(0))? {
            roots.insert(normalize_root(Path::new(&root?))?);
        }
    }
    Ok(roots)
}

fn normalize_root(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(refused("exclusive root is not an absolute normalized path"));
    }
    match path.canonicalize() {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // Resolve every existing ancestor, including symlinks, even when
            // the final sandbox was removed. An unreadable ancestor refuses.
            let parent = path
                .parent()
                .ok_or_else(|| refused("unknown root ancestor"))?;
            Ok(normalize_root(parent)?.join(
                path.file_name()
                    .ok_or_else(|| refused("unknown root name"))?,
            ))
        }
        Err(error) => Err(error.into()),
    }
}

/// Resolve an unlinked process cwd like `normalize_root`, but `None` when a
/// component that canonicalize could not find still exists as a name (a
/// dangling symlink, or a name re-used after removal): its lexical spelling
/// cannot be proven to differ from an exclusive root's canonical spelling.
fn resolve_unlinked_cwd(path: &Path) -> Result<Option<PathBuf>> {
    if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(refused("cwd is not an absolute normalized path"));
    }
    match path.canonicalize() {
        Ok(path) => Ok(Some(path)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match std::fs::symlink_metadata(path) {
                Ok(_) => return Ok(None),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            let parent = path
                .parent()
                .ok_or_else(|| refused("unknown cwd ancestor"))?;
            let name = path
                .file_name()
                .ok_or_else(|| refused("unknown cwd name"))?;
            Ok(resolve_unlinked_cwd(parent)?.map(|parent| parent.join(name)))
        }
        Err(error) => Err(error.into()),
    }
}

fn hash_query(
    store: &Store,
    sql: &str,
    args: &[&str],
    hasher: &mut Sha256,
    bytes: &mut usize,
) -> Result<()> {
    let mut query = store.conn.prepare(sql)?;
    let columns = query.column_count();
    let mut records = query.query(rusqlite::params_from_iter(args))?;
    hasher.update(sql.as_bytes());
    let mut count = 0;
    while let Some(row) = records.next()? {
        count += 1;
        if count > 4096 {
            return Err(refused("selected record bound exceeded"));
        }
        let fields: Vec<_> = (0..columns)
            .map(|i| row.get_ref(i).map(|v| format!("{v:?}")))
            .collect::<std::result::Result<_, _>>()?;
        let record = serde_json::to_vec(&fields)?;
        *bytes += record.len();
        if *bytes > 4 * 1024 * 1024 {
            return Err(refused("selected byte bound exceeded"));
        }
        hasher.update((record.len() as u64).to_le_bytes());
        hasher.update(record);
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn confirm_snapshot(
    store: &Store,
    tx: &rusqlite::Transaction<'_>,
    confirm: &str,
    reviewed: &Snapshot,
    scan: impl FnMut() -> Result<Vec<Withheld>>,
) -> Result<Value> {
    confirm_snapshot_at_boot(
        store,
        tx,
        confirm,
        reviewed,
        scan,
        rsid_core::os_boot::macos_boot_session_uuid,
    )
}

fn confirm_snapshot_at_boot(
    store: &Store,
    tx: &rusqlite::Transaction<'_>,
    confirm: &str,
    reviewed: &Snapshot,
    mut scan: impl FnMut() -> Result<Vec<Withheld>>,
    mut current_boot: impl FnMut() -> Option<Uuid>,
) -> Result<Value> {
    if confirm != reviewed.digest || reviewed.checksum()? != reviewed.digest {
        return Err(refused("changed_set; repeat dry run"));
    }
    let boot = current_boot().ok_or_else(|| refused("verified OS boot UUID unavailable"))?;
    if let Some(session) = reviewed.legacy_session {
        // Refuse before preparing any lifecycle/accounting changes. Startup
        // must be able to read every audit a successful confirmation adds.
        legacy::ensure_audit_capacity(store, session)?;
    }
    let fresh = snapshot_selected_at_boot(store, Vec::new(), reviewed.legacy_session, boot)?;
    if fresh.state_digest != reviewed.state_digest {
        return Err(refused("changed held state; repeat dry run"));
    }
    if reviewed.rows.is_empty() {
        return Err(refused("no held recovery cohort"));
    }
    // First scan under the SQLite write lock; every identity is checked again
    // after preparing settlement and immediately before audit/commit.
    let initial_processes = scan()?;
    check_roots(&reviewed.roots, &initial_processes)?;
    let checked_boot =
        current_boot().ok_or_else(|| refused("verified OS boot UUID unavailable"))?;
    if snapshot_selected_at_boot(store, Vec::new(), reviewed.legacy_session, checked_boot)?
        .state_digest
        != reviewed.state_digest
    {
        return Err(refused("changed held state during confirmation"));
    }
    let at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
    for session in &reviewed.sessions {
        // Journals are not rewritten. A mismatched restart obligation cannot
        // be discharged through a different invocation: refuse and roll back.
        let incompatible: bool = store.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM daemon_restart_intents i LEFT JOIN sessions s ON s.id=i.session_id
             WHERE i.session_id=?1 AND i.state IN ('pending','claimed')
               AND (s.model_invocation_id IS NULL OR s.model_invocation_id<>i.invocation_id))",
            [session], |row| row.get(0))?;
        if incompatible && reviewed.legacy_session.is_none() {
            return Err(refused("restart invocation mismatch; journal preserved"));
        }
        let lifecycle: Option<String> = store.conn.query_row(
            "SELECT m.id FROM sessions s LEFT JOIN model_invocations m
               ON m.id=s.model_invocation_id AND m.session_id=s.id AND m.invocation_kind='session_lifecycle'
               AND m.admission_status='admitted' WHERE s.id=?1", [session], |row| row.get(0))?;
        if lifecycle.is_none() && reviewed.legacy_session.is_none() {
            return Err(refused(
                "missing admitted lifecycle; legacy cohort requires separately reviewed recovery",
            ));
        }
        // WaitingApproval can itself be a positively settled lifecycle. Read
        // this before completing open invocations so that history stays put.
        store.conn.execute(
            "UPDATE sessions SET status='Interrupted',updated_at=?2
             WHERE id=?1 AND status IN ('Starting','Running','WaitingApproval')
               AND NOT (status='WaitingApproval' AND EXISTS(SELECT 1 FROM model_invocations m
                 WHERE m.id=sessions.model_invocation_id AND m.session_id=sessions.id
                   AND m.status IN ('completed','failed') AND m.completed_at IS NOT NULL))",
            params![session, at],
        )?;
        let open = {
            let mut query = tx.prepare(
                "SELECT id FROM model_invocations WHERE session_id=?1
                AND invocation_kind='session_lifecycle' AND admission_status='admitted'
                AND status IN ('running','cancellation_requested') ORDER BY id",
            )?;
            query
                .query_map([session], |row| row.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        for invocation in open {
            store.complete_model_invocation_in_tx(
                tx,
                Uuid::parse_str(&invocation).map_err(|_| refused("invalid invocation identity"))?,
                &rsid_store::model_control::InvocationCompletion {
                    error_class: Some("operator_attested_absence".into()),
                    confidence: Some(rsi_common::model_control::ModelUsageConfidence::Unavailable),
                    ..Default::default()
                },
                None,
            )?;
        }
        store.conn.execute(
            "UPDATE provider_turn_custody SET state='abandoned',updated_at=?2
            WHERE session_id=?1 AND state IN ('live','adopted')",
            params![session, at],
        )?;
    }
    let legacy_settlement = reviewed
        .legacy_session
        .map(|session| legacy::prepare_settlement(store, session))
        .transpose()?;
    if legacy_settlement.is_none() && crate::process_recovery::needs_cohort_proof(store, None)? {
        return Err(refused("unsettled cohort remains; transaction rolled back"));
    }
    // Last OS scan after all lifecycle/accounting preparation. No long work or
    // further state reconciliation follows it: only audit INSERT and commit.
    let final_processes = scan()?;
    check_roots(&reviewed.roots, &final_processes)?;
    if current_boot() != Some(reviewed.boot_uuid)
        || exclusive_roots(store, &reviewed.sessions)? != reviewed.roots
    {
        return Err(refused("changed boot or exclusive root"));
    }
    let changes = process_changes(&reviewed.withheld, &final_processes);
    // A unique key in existing storage, in the same transaction as settlement
    // and its accounting. INSERT deliberately refuses an existing key.
    let identities: Vec<_> = reviewed
        .withheld
        .iter()
        .map(|p| {
            serde_json::json!({
        "pid":p.pid,"start_time_micros":p.start_time_micros})
        })
        .collect();
    let audit = serde_json::json!({
        "version":reviewed.version,"settlement":"operator_attested_absence","audit_storage":"unique_key",
        "legacy_settlement":legacy_settlement,
        "digest":reviewed.digest,"actor":"offline_operator","rows":reviewed.rows,
        "state_digest":reviewed.state_digest,"attestation_scope":reviewed.attestation_scope,
        "sessions":reviewed.sessions,"withheld_identities":identities,
        "baseline_processes":reviewed.withheld,"final_processes":final_processes,
        "confirmation_initial_processes":initial_processes,
        "initial_process_changes":process_changes(&reviewed.withheld, &initial_processes),
        "process_changes":changes,"created_at":at
    });
    if serde_json::to_vec(&audit)?.len() > 16 * 1024 * 1024 {
        return Err(refused("audit byte bound"));
    }
    Store::insert_recovery_absence_attestation_in_tx(tx, Uuid::new_v4(), &audit, &at)?;
    Ok(audit)
}

fn check_roots(roots: &BTreeSet<PathBuf>, processes: &[Withheld]) -> Result<()> {
    for process in processes {
        let unknown = || refused(format!("unknown cwd pid {}", process.pid));
        let cwd = match process.cwd.canonicalize() {
            Ok(cwd) => cwd,
            // An unlinked cwd (its directory was removed while the process
            // lives) resolves like a removed root: existing ancestors plus
            // the removed tail, so a holder of a removed root still matches.
            // Any other error stays unproven (#1223).
            //
            // A missing component that still exists as a name (a dangling
            // symlink) cannot be resolved: the kernel recorded the cwd through
            // it while it was live, so its spelling may alias a root's
            // canonical spelling. That is refused, never guessed (hub #6479).
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match resolve_unlinked_cwd(&process.cwd).map_err(|_| unknown())? {
                    Some(cwd) => cwd,
                    None => {
                        return Err(refused(format!(
                            "cwd aliasing unproven pid {}; a dangling symlink in its path \
                             cannot be resolved against the exclusive roots",
                            process.pid
                        )));
                    }
                }
            }
            Err(_) => return Err(unknown()),
        };
        if roots.iter().any(|root| cwd.starts_with(root)) {
            return Err(refused(format!(
                "exclusive_root_holder pid {}; stop it before attesting",
                process.pid
            )));
        }
    }
    Ok(())
}

fn process_changes(baseline: &[Withheld], final_processes: &[Withheld]) -> Value {
    fn identities(processes: &[Withheld]) -> BTreeMap<(i32, u64), &Withheld> {
        processes
            .iter()
            .map(|p| ((p.pid, p.start_time_micros), p))
            .collect()
    }
    let before = identities(baseline);
    let after = identities(final_processes);
    let additions: Vec<_> = after
        .iter()
        .filter(|(id, _)| !before.contains_key(id))
        .map(|(_, p)| p)
        .collect();
    let exits: Vec<_> = before
        .iter()
        .filter(|(id, _)| !after.contains_key(id))
        .map(|(_, p)| p)
        .collect();
    let changed: Vec<_> = after
        .iter()
        .filter_map(|(id, p)| {
            before
                .get(id)
                .filter(|b| *b != p)
                .map(|b| serde_json::json!({"before":b,"after":p}))
        })
        .collect();
    serde_json::json!({"additions":additions,"exits_or_now_foreign":exits,"changes":changed})
}

#[cfg(all(test, target_os = "macos"))]
mod tests;
