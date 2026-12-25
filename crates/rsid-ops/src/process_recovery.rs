//! Distinguish recovery of lost process custody from ordinary, durably settled
//! lifecycle operation. No OS absence is inferred here. Durable non-entry of a
//! manager successor is separate evidence from process settlement. A normal monitor only
//! completes its lifecycle invocation after process settlement and stream drain;
//! restart reconciliation uses different error classes and cannot satisfy this.

use rsid_core::error::Result;
use rsid_store::store::Store;
use uuid::Uuid;

fn is_seed_baseline(store: &Store) -> Result<bool> {
    use rusqlite::OptionalExtension;
    // #1640: seed baseline DBs stamp SEED_SCHEMA_BASELINE_VERSION_KEY and omit retired legacy schema.
    Ok(store
        .conn
        .query_row(
            "SELECT 1 FROM daemon_settings WHERE key=?1",
            [rsid_store::store::SEED_SCHEMA_BASELINE_VERSION_KEY],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

fn attested_sessions(
    store: &Store,
    session: Option<Uuid>,
) -> Result<std::collections::BTreeSet<String>> {
    #[cfg(target_os = "macos")]
    {
        // #1640: seed baseline omits the legacy recovery_legacy_session_evidence index.
        if is_seed_baseline(store)? {
            return Ok(Default::default());
        }
        crate::recovery_attestation::legacy::settled_sessions(store, session)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (store, session);
        Ok(Default::default())
    }
}

/// This is only valid before startup admits a new provider cohort. The marker
/// advances atomically at restore, before any new session can launch.
pub fn previous_os_boot_is_gone(store: &Store, current: Option<Uuid>) -> Result<bool> {
    use rsid_store::daemon_restart_persistence::{
        INCARNATION_RESTORED_OS_BOOT_KEY, WATCHDOG_INCARNATION_RESTORED_AT_KEY,
    };
    use rusqlite::OptionalExtension;
    let previous: Option<String> = store
        .conn
        .query_row(
            "SELECT b.value FROM daemon_settings b JOIN daemon_settings t ON t.key=?2
         WHERE b.key=?1 AND length(t.value)>0",
            [
                INCARNATION_RESTORED_OS_BOOT_KEY,
                WATCHDOG_INCARNATION_RESTORED_AT_KEY,
            ],
            |row| row.get(0),
        )
        .optional()?;
    Ok(
        match (
            previous.and_then(|text| Uuid::parse_str(&text).ok()),
            current,
        ) {
            (Some(old), Some(new)) => !old.is_nil() && !new.is_nil() && old != new,
            _ => false,
        },
    )
}

/// Bounded, non-content identities for diagnostic-only startup health.
pub fn holding_rows(store: &Store) -> Result<Vec<serde_json::Value>> {
    holding_rows_for(store, None)
}

pub(crate) fn holding_rows_for(
    store: &Store,
    session: Option<Uuid>,
) -> Result<Vec<serde_json::Value>> {
    let _read = if store.conn.is_autocommit() {
        Some(store.conn.unchecked_transaction()?)
    } else {
        None
    };
    let attested = attested_sessions(store, session)?;
    holding_rows_with_attestations(store, session, &attested)
}

/// Select current obligations before consulting any historical legacy audit.
/// The caller owns the consistent transaction used for evidence validation.
#[cfg(any(target_os = "macos", all(test, unix)))]
pub(crate) fn unattested_holding_rows(store: &Store) -> Result<Vec<serde_json::Value>> {
    holding_rows_with_attestations(store, None, &Default::default())
}

pub(crate) fn holding_rows_with_attestations(
    store: &Store,
    session: Option<Uuid>,
    attested: &std::collections::BTreeSet<String>,
) -> Result<Vec<serde_json::Value>> {
    let sql = if is_seed_baseline(store)? {
        // #1640: query only Seed-owned tables; omit retired succession and intent arms.
        format!(
            "SELECT kind,id,session_id FROM (
          SELECT 'session' kind,s.id,s.id session_id FROM sessions s
            WHERE s.session_kind NOT IN ('Group','Epic')
              AND s.status IN ('Starting','Running','WaitingApproval') AND NOT EXISTS({SETTLED})
          UNION ALL SELECT 'lifecycle',m.id,m.session_id FROM model_invocations m
            WHERE m.invocation_kind='session_lifecycle' AND m.admission_status='admitted'
              AND m.status IN ('running','cancellation_requested')
          UNION ALL SELECT 'provider_turn_custody',c.invocation_id,c.session_id
            FROM provider_turn_custody c WHERE c.state IN ('live','adopted')
        ) WHERE (?1 IS NULL OR session_id=?1)
          AND NOT (kind='session' AND session_id IN (SELECT value FROM json_each(?2)))
          ORDER BY kind,id LIMIT 257"
        )
    } else {
        format!(
            "WITH {NOT_STARTED} SELECT kind,id,session_id FROM (
          SELECT 'session' kind,s.id,s.id session_id FROM sessions s
            WHERE s.session_kind NOT IN ('Group','Epic')
              AND s.status IN ('Starting','Running','WaitingApproval') AND NOT EXISTS({SETTLED})
              AND NOT EXISTS(SELECT 1 FROM not_started n WHERE n.session_id=s.id)
          UNION ALL SELECT 'lifecycle',m.id,m.session_id FROM model_invocations m
            WHERE m.invocation_kind='session_lifecycle' AND m.admission_status='admitted'
              AND m.status IN ('running','cancellation_requested')
              AND NOT EXISTS(SELECT 1 FROM not_started n WHERE n.session_id=m.session_id AND n.invocation_id=m.id)
          UNION ALL SELECT 'provider_turn_custody',c.invocation_id,c.session_id
            FROM provider_turn_custody c WHERE c.state IN ('live','adopted')
          UNION ALL SELECT 'restart_intent',i.id,i.session_id FROM daemon_restart_intents i
            WHERE i.state IN ('pending','claimed') AND NOT EXISTS(SELECT 1 FROM sessions s
              WHERE s.id=i.session_id AND s.model_invocation_id=i.invocation_id AND EXISTS({SETTLED}))
          UNION ALL SELECT 'relaunch_intent',i.request_id,i.tip_session_id FROM agent_child_relaunch_intents i
            WHERE i.state='intent' AND NOT EXISTS(SELECT 1 FROM sessions s
              WHERE s.id=i.tip_session_id AND EXISTS({SETTLED}))
        ) WHERE (?1 IS NULL OR session_id=?1)
          AND NOT (kind IN ('session','restart_intent','relaunch_intent')
            AND session_id IN (SELECT value FROM json_each(?2)))
          ORDER BY kind,id LIMIT 257"
        )
    };
    let mut query = store.conn.prepare(&sql)?;
    Ok(query
        .query_map(
            rusqlite::params![
                session.map(|s| s.to_string()),
                serde_json::to_string(&attested)?
            ],
            |row| {
                Ok(serde_json::json!({
                    "kind": row.get::<_, String>(0)?, "id": row.get::<_, String>(1)?,
                    "session_id": row.get::<_, Option<String>>(2)?,
                }))
            },
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?)
}

const SETTLED: &str = "SELECT 1 FROM model_invocations m
    WHERE m.id=s.model_invocation_id AND m.session_id=s.id
      AND m.invocation_kind='session_lifecycle' AND m.admission_status='admitted'
      AND m.completed_at IS NOT NULL
      AND s.status IN ('Completed','Archived','Interrupted','Failed','WaitingApproval','Deleted')
      AND ((m.status='completed' AND m.error_class IS NULL)
        OR (m.status='failed' AND m.error_class IN ('interrupted','waiting_approval','failed','deleted'))
        OR (m.status='failed' AND m.error_class='operator_attested_absence'))";

// Share this exact non-entry predicate with the startup diagnostic inventory.
// ?1 is NULL for global startup, or the continued Session at runtime.
const NOT_STARTED: &str = "not_started AS (
            SELECT r.candidate_session_id AS session_id, r.model_invocation_id AS invocation_id
            FROM manager_root_successions r
            LEFT JOIN sessions s ON s.id=r.candidate_session_id
            LEFT JOIN model_invocations m ON m.id=r.model_invocation_id
            WHERE r.effect_claimed=0
              AND NOT EXISTS(SELECT 1 FROM model_invocations other
                WHERE other.session_id=r.candidate_session_id AND other.id<>r.model_invocation_id
                  AND other.invocation_kind='session_lifecycle' AND other.admission_status='admitted')
              AND (s.id IS NULL OR s.model_invocation_id=r.model_invocation_id)
              AND (m.id IS NULL OR (m.session_id=r.candidate_session_id
                AND m.invocation_kind='session_lifecycle' AND m.admission_status='admitted'))
              AND ((?1 IS NULL AND r.state IN ('executing','cleanup_required'))
                OR (r.state='failed' AND r.reason='provider_not_started'
                  AND (s.id IS NULL OR s.status='Failed')
                  AND (m.id IS NULL OR (m.status='failed' AND m.completed_at IS NOT NULL
                    AND m.error_class='manager_succession_provider_not_started'))))
        )";

/// `None` selects startup's pending recovery cohort. A session selects a
/// continuation: missing/legacy evidence is uncertain, never settled. Open
/// invocation, detached custody and recovery journals override a normal terminal
/// record. This SELECT takes one consistent read snapshot and writes nothing.
pub fn needs_cohort_proof(store: &Store, session: Option<Uuid>) -> Result<bool> {
    let _read = if store.conn.is_autocommit() {
        Some(store.conn.unchecked_transaction()?)
    } else {
        None
    };
    let attested = attested_sessions(store, session)?;
    needs_cohort_proof_with_attestations(store, session, &attested)
}

pub(crate) fn needs_cohort_proof_with_attestations(
    store: &Store,
    session: Option<Uuid>,
    attested: &std::collections::BTreeSet<String>,
) -> Result<bool> {
    let sql = if is_seed_baseline(store)? {
        // #1640: evaluate only Seed-owned arms; omit retired succession and intent tables.
        format!(
            "SELECT
          (?1 IS NOT NULL
            AND ?1 NOT IN (SELECT value FROM json_each(?2))
            AND NOT EXISTS(SELECT 1 FROM sessions s WHERE s.id=?1
              AND (s.session_kind IN ('Group','Epic') OR EXISTS({SETTLED}))))
          OR EXISTS(SELECT 1 FROM sessions s
            WHERE (?1 IS NULL OR s.id=?1) AND s.session_kind NOT IN ('Group','Epic')
              AND s.id NOT IN (SELECT value FROM json_each(?2))
              AND s.status IN ('Starting','Running','WaitingApproval') AND NOT EXISTS({SETTLED}))
          OR EXISTS(SELECT 1 FROM model_invocations m
            WHERE (?1 IS NULL OR m.session_id=?1) AND m.invocation_kind='session_lifecycle'
              AND m.admission_status='admitted' AND m.status IN ('running','cancellation_requested'))
          OR EXISTS(SELECT 1 FROM provider_turn_custody c
            WHERE (?1 IS NULL OR c.session_id=?1) AND c.state IN ('live','adopted'))"
        )
    } else {
        format!(
            // At startup there are no tracked writers: an unclaimed one-use
            // succession effect cannot have entered a provider, even if its owner
            // died before cleanup. Let startup reach the journal reconciler. At
            // runtime require the distinct completed non-entry settlement instead.
            // Additional invocations, live turn custody and recovery intents below
            // still require proof; this exemption covers only the exact root tuple.
            "WITH {NOT_STARTED} SELECT
          (?1 IS NOT NULL AND NOT EXISTS(SELECT 1 FROM not_started n WHERE n.session_id=?1)
            AND ?1 NOT IN (SELECT value FROM json_each(?2))
            AND NOT EXISTS(SELECT 1 FROM sessions s WHERE s.id=?1
              AND (s.session_kind IN ('Group','Epic') OR EXISTS({SETTLED}))))
          OR EXISTS(SELECT 1 FROM sessions s
            WHERE (?1 IS NULL OR s.id=?1) AND s.session_kind NOT IN ('Group','Epic')
              AND s.id NOT IN (SELECT value FROM json_each(?2))
              AND s.status IN ('Starting','Running','WaitingApproval') AND NOT EXISTS({SETTLED})
              AND NOT EXISTS(SELECT 1 FROM not_started n WHERE n.session_id=s.id))
          OR EXISTS(SELECT 1 FROM model_invocations m
            WHERE (?1 IS NULL OR m.session_id=?1) AND m.invocation_kind='session_lifecycle'
              AND m.admission_status='admitted' AND m.status IN ('running','cancellation_requested')
              AND NOT EXISTS(SELECT 1 FROM not_started n WHERE n.session_id=m.session_id AND n.invocation_id=m.id))
          OR EXISTS(SELECT 1 FROM provider_turn_custody c
            WHERE (?1 IS NULL OR c.session_id=?1) AND c.state IN ('live','adopted'))
          OR EXISTS(SELECT 1 FROM daemon_restart_intents i
            WHERE (?1 IS NULL OR i.session_id=?1) AND i.state IN ('pending','claimed')
              AND i.session_id NOT IN (SELECT value FROM json_each(?2))
              AND NOT EXISTS(SELECT 1 FROM sessions s WHERE s.id=i.session_id
                AND s.model_invocation_id=i.invocation_id AND EXISTS({SETTLED})))
          OR EXISTS(SELECT 1 FROM agent_child_relaunch_intents i
            WHERE (?1 IS NULL OR i.tip_session_id=?1) AND i.state='intent'
              AND i.tip_session_id NOT IN (SELECT value FROM json_each(?2))
              AND NOT EXISTS(SELECT 1 FROM sessions s WHERE s.id=i.tip_session_id AND EXISTS({SETTLED})))"
        )
    };
    Ok(store.conn.query_row(
        &sql,
        rusqlite::params![
            session.map(|id| id.to_string()),
            serde_json::to_string(&attested)?
        ],
        |row| row.get(0),
    )?)
}

/// When the live or adopted provider turns of `session` (every session when
/// `None`) were launched, in microseconds since the epoch. A row that holds the
/// kernel start time of its shim names the launch itself (macOS, hub #6304);
/// the row timestamp is written after the spawn, so the earlier of the two
/// bounds the launch.
fn custody_launch_micros(store: &Store, session: Option<&str>) -> Result<Option<u64>> {
    let mut query = store.conn.prepare(
        "SELECT created_at, start_time FROM provider_turn_custody
         WHERE (?1 IS NULL OR session_id=?1) AND state IN ('live','adopted')",
    )?;
    let rows = query
        .query_map(rusqlite::params![session], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows
        .into_iter()
        .filter_map(|(created, start)| {
            let created = chrono::DateTime::parse_from_rfc3339(&created)
                .ok()
                .and_then(|at| u64::try_from(at.timestamp_micros()).ok());
            let kernel = start
                .filter(|_| cfg!(target_os = "macos"))
                .and_then(|start| u64::try_from(start).ok());
            [created, kernel].into_iter().flatten().min()
        })
        .min())
}

/// What the recovery proof needs to know about the cohort it is proving absent
/// (#1142): when it was first launched, which provider launches the store
/// recorded, and the roots its sessions work in. `None` selects startup's
/// whole pending cohort; a session selects that continuation.
///
/// The start bound is `None` (no process is excluded by age) unless every
/// in-scope session names a launch time itself, through an open lifecycle
/// invocation or live turn custody, and no restart or relaunch intent is
/// pending, because an intent carries no launch time.
pub fn cohort_scope(
    store: &Store,
    session: Option<Uuid>,
) -> Result<rsid_core::cohort_recovery::CohortScope> {
    use rsid_core::cohort_recovery::{Anchor, CohortScope};
    let scope = session.map(|id| id.to_string());
    let micros = |text: Option<String>| -> Option<u64> {
        let parsed = chrono::DateTime::parse_from_rfc3339(&text?).ok()?;
        u64::try_from(parsed.timestamp_micros()).ok()
    };
    // Outer None: nothing seen yet. Inner None: a launch time is unknown.
    let mut earliest: Option<Option<u64>> = None;
    let note = |launch: Option<u64>, earliest: &mut Option<Option<u64>>| {
        *earliest = match (launch, *earliest) {
            (None, _) | (Some(_), Some(None)) => Some(None),
            (Some(at), Some(Some(best))) => Some(Some(best.min(at))),
            (Some(at), None) => Some(Some(at)),
        };
    };
    let pending_intents: i64 = if is_seed_baseline(store)? {
        // #1640: seed baseline omits retired restart and relaunch intent tables.
        0
    } else {
        store.conn.query_row(
            "SELECT (SELECT COUNT(*) FROM daemon_restart_intents
                     WHERE state IN ('pending','claimed') AND (?1 IS NULL OR session_id=?1))
                  + (SELECT COUNT(*) FROM agent_child_relaunch_intents
                     WHERE state='intent' AND (?1 IS NULL OR tip_session_id=?1))",
            rusqlite::params![scope],
            |row| row.get(0),
        )?
    };
    if pending_intents > 0 {
        note(None, &mut earliest);
    }
    let open_launch = "SELECT MIN(created_at) FROM model_invocations
        WHERE session_id=?1 AND invocation_kind='session_lifecycle' AND admission_status='admitted'
          AND status IN ('running','cancellation_requested')";
    let sessions_sql = format!(
        "SELECT s.id, s.sandbox_root, r.sandbox_root, o.sandbox_root FROM sessions s
         LEFT JOIN sandbox_custody_roots r ON r.custody_id=s.sandbox_custody_id
         LEFT JOIN sandbox_custody_roots o ON o.owner_session_id=s.id
         WHERE s.session_kind NOT IN ('Group','Epic')
           AND ((?1 IS NOT NULL AND s.id=?1) OR (?1 IS NULL AND NOT EXISTS({SETTLED})))
         ORDER BY s.id LIMIT 4096"
    );
    let rows = {
        let mut query = store.conn.prepare(&sessions_sql)?;
        query
            .query_map(rusqlite::params![scope], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    [
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ],
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?
    };
    let shared_parents = shared_root_parents();
    let mut roots = std::collections::BTreeSet::new();
    for (id, exclusive) in &rows {
        for root in exclusive.iter().flatten() {
            let path = std::path::PathBuf::from(root);
            if !rsid_core::cohort_recovery::is_shared_root(&path, &shared_parents) {
                roots.insert(path);
            }
        }
        let open: Option<String> = store.conn.query_row(open_launch, [id], |row| row.get(0))?;
        let custody = custody_launch_micros(store, Some(id))?;
        let launch = [micros(open), custody].into_iter().flatten().min();
        note(launch, &mut earliest);
    }
    // Launches of sessions outside the proof's own predicate still count.
    let extra: Option<String> = store.conn.query_row(
        "SELECT MIN(at) FROM (
           SELECT created_at AS at FROM model_invocations
             WHERE (?1 IS NULL OR session_id=?1) AND invocation_kind='session_lifecycle'
               AND admission_status='admitted' AND status IN ('running','cancellation_requested')
)",
        rusqlite::params![scope],
        |row| row.get(0),
    )?;
    if let Some(at) = micros(extra) {
        note(Some(at), &mut earliest);
    }
    if let Some(at) = custody_launch_micros(store, scope.as_deref())? {
        note(Some(at), &mut earliest);
    }
    let anchors = {
        let mut query = store.conn.prepare(
            "SELECT pid, start_time FROM provider_turn_custody
             WHERE (?1 IS NULL OR session_id=?1) AND state IN ('live','adopted')
             ORDER BY invocation_id LIMIT 4096",
        )?;
        query
            .query_map(rusqlite::params![scope], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Option<i64>>(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?
            .into_iter()
            .filter_map(|(pid, start)| {
                Anchor::from_custody(pid, start.and_then(|start| u64::try_from(start).ok()))
            })
            .collect::<Vec<_>>()
    };
    Ok(CohortScope {
        earliest_launch_micros: earliest.flatten(),
        anchors,
        roots: roots.into_iter().collect(),
    })
}

fn shared_root_parents() -> Vec<std::path::PathBuf> {
    let mut parents = Vec::new();
    for path in [
        rsi_common::identity::env_var_os("HOME").map(std::path::PathBuf::from),
        Some(std::env::temp_dir()),
    ]
    .into_iter()
    .flatten()
    .filter(|path| path.is_absolute())
    {
        if let Ok(resolved) = path.canonicalize() {
            parents.push(resolved);
        }
        parents.push(path);
    }
    parents
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cohort_scope_binds_anchors_and_the_launch_bound_to_the_recorded_kernel_start() {
        let store = Store::open_in_memory().unwrap();
        let session =
            rsid_store::test_support::test_session(Uuid::new_v4(), "/shared/project".into());
        store.insert_session(&session).unwrap();
        let invocation = Uuid::new_v4();
        store
            .conn
            .execute(
                "INSERT INTO model_invocations
                 (id,purpose,invocation_kind,foreground,paid_risk,admission_status,status,trigger_source,session_id,created_at)
                 VALUES(?1,'session.launch','session','foreground','paid','admitted','running','launch_session',?2,?3)",
                rusqlite::params![
                    invocation.to_string(),
                    session.id.to_string(),
                    "2026-01-01T00:00:10.000000000Z"
                ],
            )
            .unwrap();
        let kernel_start = 1_767_225_600_000_000_u64; // 2026-01-01T00:00:00Z
        store
            .insert_provider_turn_custody(
                &rsid_store::store::provider_turn_custody::NewProviderTurnCustody {
                    invocation_id: invocation,
                    session_id: session.id,
                    spool_dir: "/fixture/spool".into(),
                    worker_scope: None,
                    pid: 4242,
                    start_time: Some(kernel_start),
                    boot_id: Uuid::new_v4(),
                },
            )
            .unwrap();
        let scope = cohort_scope(&store, Some(session.id)).unwrap();
        let macos = cfg!(target_os = "macos");
        assert_eq!(
            scope.anchors,
            vec![rsid_core::cohort_recovery::Anchor {
                pid: 4242,
                started_micros: macos.then_some(kernel_start),
            }]
        );
        // The row stamp is written after the spawn; the kernel start names the
        // launch where the platform recorded it.
        let earliest = scope.earliest_launch_micros.expect("a custody launch time");
        if macos {
            assert_eq!(earliest, kernel_start);
        } else {
            assert!(earliest >= kernel_start);
        }
    }

    struct WithheldTable {
        cwds: std::collections::BTreeMap<i32, std::path::PathBuf>,
    }

    impl rsid_core::cohort_recovery::ProcessTable for WithheldTable {
        fn inventory(&mut self) -> rsid_core::error::Result<Vec<i32>> {
            Ok(self.cwds.keys().copied().collect())
        }
        fn owner(
            &mut self,
            _: i32,
        ) -> rsid_core::cohort_recovery::Seen<rsid_core::cohort_recovery::Owner> {
            rsid_core::cohort_recovery::Seen::Live(rsid_core::cohort_recovery::Owner {
                uid: 501,
                zombie: false,
            })
        }
        fn identity(
            &mut self,
            pid: i32,
        ) -> rsid_core::cohort_recovery::Seen<rsid_core::cohort_recovery::ProcessIdentity> {
            if !self.cwds.contains_key(&pid) {
                return rsid_core::cohort_recovery::Seen::Gone;
            }
            rsid_core::cohort_recovery::Seen::Live(rsid_core::cohort_recovery::ProcessIdentity {
                uid: 501,
                started_micros: u64::MAX / 2,
                zombie: false,
                ppid: 1,
                pgid: pid,
            })
        }
        fn environment(
            &mut self,
            _: i32,
        ) -> rsid_core::error::Result<rsid_core::cohort_recovery::EnvironmentRead> {
            Ok(rsid_core::cohort_recovery::EnvironmentRead::Withheld)
        }
        fn working_directory(&mut self, pid: i32) -> Option<std::path::PathBuf> {
            self.cwds.get(&pid).cloned()
        }
        fn executable(&mut self, pid: i32) -> String {
            format!("/fixture/exe-{pid}")
        }
    }

    fn home_fixture() -> std::path::PathBuf {
        super::shared_root_parents()
            .into_iter()
            .next()
            .expect("an absolute HOME or temp dir")
    }

    fn insert_held_session(
        store: &Store,
        working_dir: std::path::PathBuf,
        sandbox_root: Option<std::path::PathBuf>,
    ) -> Uuid {
        let mut session = rsid_store::test_support::test_session(Uuid::new_v4(), working_dir);
        session.status = rsi_common::types::SessionStatus::Running;
        session.sandbox_root = sandbox_root;
        store.insert_session(&session).unwrap();
        session.id
    }

    #[test]
    fn cohort_scope_roots_only_exclusive_roots_never_a_shared_home_working_dir() {
        let store = Store::open_in_memory().unwrap();
        let home = home_fixture();
        insert_held_session(&store, home.clone(), None);
        let scope = cohort_scope(&store, None).unwrap();
        assert_eq!(scope.roots, Vec::<std::path::PathBuf>::new());
        let sandbox = home.join(".rsi/sandboxes/fixture-1538");
        insert_held_session(&store, home.clone(), Some(sandbox.clone()));
        insert_held_session(&store, home.join("project"), Some(home.clone()));
        let scope = cohort_scope(&store, None).unwrap();
        assert_eq!(scope.roots, vec![sandbox]);
    }

    #[test]
    fn withheld_processes_under_a_shared_working_dir_do_not_hold_the_proof() {
        let store = Store::open_in_memory().unwrap();
        let home = home_fixture();
        insert_held_session(&store, home.clone(), None);
        insert_held_session(
            &store,
            home.clone(),
            Some(home.join(".rsi/sandboxes/fixture-1538")),
        );
        let scope = cohort_scope(&store, None).unwrap();
        assert!(scope.anchors.is_empty());
        let mut table = WithheldTable {
            cwds: (100..400).map(|pid| (pid, home.join("project"))).collect(),
        };
        table.cwds.insert(400, home.clone());
        let started = std::time::Instant::now();
        let proved = rsid_core::cohort_recovery::prove_absent_in(
            &mut table,
            501,
            0,
            started + std::time::Duration::from_secs(10),
            &scope,
            |_, _, _| Ok(false),
        )
        .unwrap();
        assert_eq!(proved, 0);
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn a_withheld_process_inside_a_sandbox_root_still_holds_with_the_working_directory_link() {
        let store = Store::open_in_memory().unwrap();
        let home = home_fixture();
        let sandbox = home.join(".rsi/sandboxes/fixture-1538");
        insert_held_session(&store, home.clone(), Some(sandbox.clone()));
        let scope = cohort_scope(&store, None).unwrap();
        let mut table = WithheldTable {
            cwds: [(100, home.clone()), (700, sandbox.join("target"))]
                .into_iter()
                .collect(),
        };
        let error = rsid_core::cohort_recovery::prove_absent_in(
            &mut table,
            501,
            0,
            std::time::Instant::now() + std::time::Duration::from_secs(10),
            &scope,
            |_, _, _| Ok(false),
        )
        .unwrap_err()
        .to_string();
        for part in [
            "environment unproven for pid 700",
            "/fixture/exe-700",
            "a working directory inside a cohort session root",
        ] {
            assert!(error.contains(part), "{part}: {error}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_libproc_proof_passes_for_a_home_working_dir_session_with_no_live_cohort() {
        let store = Store::open_in_memory().unwrap();
        let home =
            std::path::PathBuf::from(rsi_common::identity::env_var_os("HOME").expect("HOME"));
        insert_held_session(&store, home, None);
        let scope = cohort_scope(&store, None).unwrap();
        assert_eq!(scope.roots, Vec::<std::path::PathBuf>::new());
        let started = std::time::Instant::now();
        let proved = rsid_core::libproc_macos::recovery::prove_absent(&scope, |_, _, _| Ok(false));
        let elapsed = started.elapsed();
        eprintln!(
            "#1538 libproc proof with a $HOME working_dir session: {proved:?} in {elapsed:?}"
        );
        assert_eq!(proved.unwrap(), 0);
        assert!(elapsed < std::time::Duration::from_secs(5), "{elapsed:?}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_restore_records_the_kernel_boot_uuid_beside_the_restore_timestamp() {
        let store = Store::open_in_memory().unwrap();
        let current =
            rsid_core::os_boot::macos_boot_session_uuid().expect("verified Darwin boot UUID");
        store
            .consume_watchdog_recovery_at_restore(Uuid::new_v4(), &Default::default())
            .unwrap();
        let saved: String = store
            .conn
            .query_row(
                "SELECT value FROM daemon_settings WHERE key=?1",
                [rsid_store::daemon_restart_persistence::INCARNATION_RESTORED_OS_BOOT_KEY],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(saved, current.to_string());
        assert!(!previous_os_boot_is_gone(&store, Some(current)).unwrap());
        assert!(previous_os_boot_is_gone(&store, Some(Uuid::new_v4())).unwrap());
    }

    #[test]
    fn boot_fence_requires_two_verified_different_boots_and_a_restore_marker() {
        use rsid_store::daemon_restart_persistence::{
            INCARNATION_RESTORED_OS_BOOT_KEY, WATCHDOG_INCARNATION_RESTORED_AT_KEY,
        };
        let store = Store::open_in_memory().unwrap();
        let old = Uuid::new_v4();
        let new = Uuid::new_v4();
        assert!(!previous_os_boot_is_gone(&store, Some(new)).unwrap());
        store
            .conn
            .execute(
                "INSERT INTO daemon_settings(key,value,updated_at) VALUES(?1,?2,'2026-11-01T00:00:00.000000000Z')",
                rusqlite::params![INCARNATION_RESTORED_OS_BOOT_KEY, old.to_string()],
            )
            .unwrap();
        assert!(!previous_os_boot_is_gone(&store, Some(new)).unwrap());
        store.conn.execute("INSERT INTO daemon_settings(key,value,updated_at) VALUES(?1,'2026-11-01T00:00:00.000000000Z','2026-11-01T00:00:00.000000000Z')",
            [WATCHDOG_INCARNATION_RESTORED_AT_KEY]).unwrap();
        assert!(previous_os_boot_is_gone(&store, Some(new)).unwrap());
        for current in [None, Some(old), Some(Uuid::nil())] {
            assert!(!previous_os_boot_is_gone(&store, current).unwrap());
        }
        for invalid in ["", "unknown", "00000000-0000-0000-0000-000000000000"] {
            store
                .conn
                .execute(
                    "UPDATE daemon_settings SET value=?1 WHERE key=?2",
                    [invalid, INCARNATION_RESTORED_OS_BOOT_KEY],
                )
                .unwrap();
            assert!(!previous_os_boot_is_gone(&store, Some(new)).unwrap());
        }
    }

    #[test]
    fn diagnostics_name_the_same_unsettled_session_as_the_proof_predicate() {
        let store = Store::open_in_memory().unwrap();
        let mut session = rsid_store::test_support::test_session(Uuid::new_v4(), "/fixture".into());
        session.status = rsi_common::types::SessionStatus::Running;
        store.insert_session(&session).unwrap();
        assert!(needs_cohort_proof(&store, None).unwrap());
        let rows = holding_rows(&store).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["session_id"], session.id.to_string());
        let diagnostics = crate::startup_recovery::diagnostics(&store);
        assert_eq!(diagnostics["holding_rows"], serde_json::json!(rows));
        assert!(
            diagnostics["remedy"]
                .as_str()
                .unwrap()
                .contains("rsid --attest-recovery-absent")
        );
    }

    #[test]
    fn seed_baseline_empty_db_needs_no_proof_and_has_empty_holding_rows_and_scope() {
        let store = Store::open_seed_in_memory().unwrap();
        assert!(is_seed_baseline(&store).unwrap());
        assert!(!needs_cohort_proof(&store, None).unwrap());
        assert!(holding_rows(&store).unwrap().is_empty());
        let scope = cohort_scope(&store, None).unwrap();
        assert!(scope.roots.is_empty());
        assert!(scope.anchors.is_empty());
        assert_eq!(scope.earliest_launch_micros, None);
    }

    #[test]
    fn seed_baseline_unsettled_session_lifecycle_and_custody_require_proof_and_bind_scope() {
        let store = Store::open_seed_in_memory().unwrap();
        let sid = Uuid::new_v4();
        let inv = Uuid::new_v4();
        let boot = Uuid::new_v4();
        let stamp = "2026-01-01T00:00:10.000000000Z";
        let kernel_start = 1_767_225_600_000_000_u64;
        // #1640: insert directly with seed baseline columns to exercise the Seed-only SQL paths.
        store
            .conn
            .execute(
                "INSERT INTO sessions (id,provider,query,working_dir,status,created_at,updated_at,model_invocation_id)
                 VALUES (?1,'Claude','seed test','/shared/project','Running',?2,?2,?3)",
                rusqlite::params![sid.to_string(), stamp, inv.to_string()],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO model_invocations
                 (id,purpose,invocation_kind,foreground,paid_risk,admission_status,status,trigger_source,session_id,created_at)
                 VALUES (?1,'session.launch','session_lifecycle','foreground','paid','admitted','running','launch_session',?2,?3)",
                rusqlite::params![inv.to_string(), sid.to_string(), stamp],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO provider_turn_custody
                 (invocation_id,session_id,spool_dir,pid,start_time,boot_id,stdout_offset,state,created_at,updated_at)
                 VALUES (?1,?2,'/fixture/seed-spool',4242,?3,?4,0,'live',?5,?5)",
                rusqlite::params![
                    inv.to_string(),
                    sid.to_string(),
                    i64::try_from(kernel_start).unwrap(),
                    boot.to_string(),
                    stamp
                ],
            )
            .unwrap();

        assert!(needs_cohort_proof(&store, None).unwrap());
        assert!(needs_cohort_proof(&store, Some(sid)).unwrap());

        let expected = vec![
            serde_json::json!({
                "kind": "lifecycle",
                "id": inv.to_string(),
                "session_id": sid.to_string(),
            }),
            serde_json::json!({
                "kind": "provider_turn_custody",
                "id": inv.to_string(),
                "session_id": sid.to_string(),
            }),
            serde_json::json!({
                "kind": "session",
                "id": sid.to_string(),
                "session_id": sid.to_string(),
            }),
        ];
        assert_eq!(holding_rows(&store).unwrap(), expected);
        assert_eq!(holding_rows_for(&store, Some(sid)).unwrap(), expected);
        assert!(
            holding_rows_for(&store, Some(Uuid::new_v4()))
                .unwrap()
                .is_empty()
        );

        let macos = cfg!(target_os = "macos");
        for scope in [
            cohort_scope(&store, None).unwrap(),
            cohort_scope(&store, Some(sid)).unwrap(),
        ] {
            assert_eq!(
                scope.anchors,
                vec![rsid_core::cohort_recovery::Anchor {
                    pid: 4242,
                    started_micros: macos.then_some(kernel_start),
                }]
            );
            let earliest = scope.earliest_launch_micros.expect("a launch bound");
            if macos {
                assert_eq!(earliest, kernel_start);
            } else {
                assert!(earliest >= kernel_start);
            }
        }
    }

    #[test]
    fn legacy_open_in_memory_is_not_seed_baseline() {
        let store = Store::open_in_memory().unwrap();
        assert!(!is_seed_baseline(&store).unwrap());
    }
}
