use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

fn settlement_work(stale: usize, matched: bool) -> u64 {
    let mut w = World::new(false);
    let action = w.enqueue("bounded-cleanup");
    let claim = w.claim(&action);
    w.admit(&claim);
    w.store
        .recover_manager_actions_startup(Uuid::new_v4())
        .unwrap();
    let root = w
        .store
        .manager_succession(action.operation_id)
        .unwrap()
        .unwrap();
    w.store
        .complete_model_invocation(root.model_invocation_id, &Default::default())
        .unwrap();
    for session in (0..stale)
        .map(|_| Uuid::new_v4())
        .chain(matched.then_some(root.candidate_session_id))
    {
        // V2 multi-session evidence is deliberately outside the V199 index.
        w.store
            .set_daemon_setting(
                &format!("recovery_absence_attestation:{}", Uuid::new_v4()),
                &serde_json::json!({"version":2,"settlement":"operator_attested_absence",
                "sessions":[Uuid::new_v4(),session],"padding":"x".repeat(64 * 1024)})
                .to_string(),
            )
            .unwrap();
    }
    let instructions = Arc::new(AtomicU64::new(0));
    let counter = instructions.clone();
    w.store
        .conn
        .progress_handler(
            1,
            Some(move || {
                counter.fetch_add(1, Ordering::Relaxed);
                false
            }),
        )
        .unwrap();
    let receipt = w
        .store
        .settle_manager_succession(
            &root,
            &ManagerSuccessionCleanupWitness::after_checked_settlement(&root),
        )
        .unwrap();
    w.store
        .conn
        .progress_handler(1, None::<fn() -> bool>)
        .unwrap();
    assert_eq!(
        receipt.outcome.as_deref(),
        Some(if matched {
            "manager_successor_operator_attested_absence"
        } else {
            "manager_successor_checked_settlement"
        })
    );
    instructions.load(Ordering::Relaxed)
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn settlement_does_not_visit_stale_large_audits() {
    for matched in [false, true] {
        let before = settlement_work(0, matched);
        let after = settlement_work(512, matched);
        eprintln!("settlement matched={matched}: before={before}, after={after}");
        assert!(
            after <= before + 100,
            "SQLite work: before={before}, after={after}"
        );
    }
}

/// The settlement reader's predicate before #874, kept verbatim as the oracle
/// every recorded audit shape must still agree with.
const FORMER_ATTESTED_SQL: &str = "SELECT EXISTS(SELECT 1 FROM daemon_settings d,
     json_each(CASE WHEN json_valid(d.value) THEN d.value ELSE '{}' END,'$.sessions') s
     WHERE d.key GLOB 'recovery_absence_attestation:*'
       AND json_extract(CASE WHEN json_valid(d.value) THEN d.value ELSE '{}' END,'$.settlement')='operator_attested_absence'
       AND s.value=?1)";

/// (former verdict, current settlement verdict) for `session`.
fn verdicts(store: &Store, session: &str) -> (bool, bool) {
    let ask = |sql: &str| {
        store
            .conn
            .query_row(sql, [session], |row| row.get::<_, bool>(0))
            .unwrap()
    };
    (ask(FORMER_ATTESTED_SQL), ask(ATTESTED_ABSENCE_MEMBER_SQL))
}

fn audit_key() -> String {
    format!("recovery_absence_attestation:{}", Uuid::new_v4())
}

fn attested(sessions: serde_json::Value) -> String {
    serde_json::json!({"version":2,"settlement":"operator_attested_absence","sessions":sessions})
        .to_string()
}

/// (label, key, value, attested) for one session: matched and unmatched v2
/// multi-session, v4 single-session and malformed or foreign shapes.
fn audit_shapes(s: &str) -> Vec<(&'static str, String, String, bool)> {
    let other = Uuid::new_v4().to_string();
    vec![
        (
            "v2 multi-session, later member",
            audit_key(),
            attested(serde_json::json!([other, s])),
            true,
        ),
        (
            "v4 single-session",
            audit_key(),
            serde_json::json!({"version":4,"actor":"offline_operator",
            "settlement":"operator_attested_absence","sessions":[s],
            "attestation_scope":"baseline_and_all_process_churn_through_commit",
            "legacy_settlement":{"version":1,"session_id":s}})
            .to_string(),
            true,
        ),
        (
            "duplicate member",
            audit_key(),
            attested(serde_json::json!([s, s])),
            true,
        ),
        (
            "scalar sessions",
            audit_key(),
            attested(serde_json::json!(s)),
            true,
        ),
        (
            "object sessions",
            audit_key(),
            attested(serde_json::json!({"a": s})),
            true,
        ),
        (
            "escaped member",
            audit_key(),
            format!(
                r#"{{"settlement":"operator_attested_absence","sessions":["\u{:04x}{}"]}}"#,
                s.as_bytes()[0],
                &s[1..]
            ),
            true,
        ),
        (
            "other settlement",
            audit_key(),
            serde_json::json!({"settlement":"checked_settlement","sessions":[s]}).to_string(),
            false,
        ),
        (
            "nested settlement",
            audit_key(),
            serde_json::json!({"evidence":{
            "settlement":"operator_attested_absence"},"sessions":[s]})
            .to_string(),
            false,
        ),
        (
            "malformed json",
            audit_key(),
            format!(r#"{{"settlement":"operator_attested_absence","sessions":["{s}"]"#),
            false,
        ),
        (
            "nested member",
            audit_key(),
            attested(serde_json::json!([[s]])),
            false,
        ),
        (
            "member as object key",
            audit_key(),
            format!(r#"{{"settlement":"operator_attested_absence","sessions":{{"{s}":1}}}}"#),
            false,
        ),
        (
            "uppercase member",
            audit_key(),
            attested(serde_json::json!([s.to_uppercase()])),
            false,
        ),
        (
            "no sessions",
            audit_key(),
            serde_json::json!({
            "settlement":"operator_attested_absence","session":s})
            .to_string(),
            false,
        ),
        (
            "outside the audit key range",
            format!("recovery_absence_attestations:{}", Uuid::new_v4()),
            attested(serde_json::json!([s])),
            false,
        ),
    ]
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn attested_membership_matches_the_former_predicate_for_every_audit_shape() {
    let store = Store::open_in_memory().unwrap();
    let mut seen = [0, 0];
    for _ in 0..2 {
        let s = Uuid::new_v4().to_string();
        for (label, key, value, expected) in audit_shapes(&s) {
            let other = Uuid::new_v4().to_string();
            store.set_daemon_setting(&key, &value).unwrap();
            assert_eq!(verdicts(&store, &s), (expected, expected), "{label}");
            assert_eq!(
                verdicts(&store, &other),
                (false, false),
                "{label}: unmatched"
            );
            // Clear before the next shape so each verdict is that shape's own.
            store
                .conn
                .execute("DELETE FROM daemon_settings WHERE key=?1", [&key])
                .unwrap();
            assert_eq!(verdicts(&store, &s), (false, false), "{label}: deleted");
            seen[usize::from(expected)] += 1;
        }
    }
    assert_eq!(seen, [16, 12]);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn attested_membership_follows_every_audit_write_path() {
    let store = Store::open_in_memory().unwrap();
    let s = Uuid::new_v4().to_string();
    let key = audit_key();
    let matched = attested(serde_json::json!([Uuid::new_v4().to_string(), s]));
    let unmatched = attested(serde_json::json!([Uuid::new_v4().to_string()]));
    let check = |label: &str, expected: bool| {
        assert_eq!(verdicts(&store, &s), (expected, expected), "{label}");
    };
    let replace = |value: &str| {
        store
            .conn
            .execute(
                "INSERT OR REPLACE INTO daemon_settings(key,value,updated_at) VALUES(?1,?2,?3)",
                params![key, value, now()],
            )
            .unwrap();
    };
    let rename = |from: &str, to: &str| {
        store
            .conn
            .execute("UPDATE daemon_settings SET key=?2 WHERE key=?1", [from, to])
            .unwrap();
    };
    store.set_daemon_setting(&key, &matched).unwrap();
    check("insert", true);
    store.set_daemon_setting(&key, &unmatched).unwrap();
    check("upsert to an unmatched value", false);
    replace(&matched);
    check("replace with a matched value", true);
    // REPLACE fires no DELETE trigger without recursive_triggers.
    replace(&unmatched);
    check("replace with an unmatched value", false);
    store.set_daemon_setting(&key, &matched).unwrap();
    rename(&key, "unrelated_setting");
    check("renamed out of the audit key range", false);
    rename("unrelated_setting", &key);
    check("renamed into the audit key range", true);
    store
        .conn
        .execute("DELETE FROM daemon_settings WHERE key=?1", [&key])
        .unwrap();
    check("delete", false);
    let audit: serde_json::Value = serde_json::from_str(&matched).unwrap();
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate).unwrap();
    Store::insert_recovery_absence_attestation_in_tx(&tx, Uuid::new_v4(), &audit, &now()).unwrap();
    check("offline audit inside its transaction", true);
    tx.rollback().unwrap();
    check("rolled-back offline audit", false);
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate).unwrap();
    Store::insert_recovery_absence_attestation_in_tx(&tx, Uuid::new_v4(), &audit, &now()).unwrap();
    tx.commit().unwrap();
    check("committed offline audit", true);
}

/// hub #6131: an UPSERT runs its triggers under OR ABORT, which overrides the
/// trigger's OR IGNORE, so an existing audit whose sessions repeat a member
/// must still write exactly one member row per session.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn attested_membership_upsert_tolerates_repeated_members() {
    let store = Store::open_in_memory().unwrap();
    let s = Uuid::new_v4().to_string();
    let escaped = format!(r#""\u{:04x}{}""#, s.as_bytes()[0], &s[1..]);
    let repeats = [
        ("repeated array member", attested(serde_json::json!([s, s]))),
        (
            "repeated object member",
            attested(serde_json::json!({"a": s, "b": s})),
        ),
        (
            "escaped twin",
            format!(r#"{{"settlement":"operator_attested_absence","sessions":["{s}",{escaped}]}}"#),
        ),
    ];
    for (label, value) in repeats {
        let key = audit_key();
        let before = attested(serde_json::json!([Uuid::new_v4().to_string()]));
        store.set_daemon_setting(&key, &before).unwrap();
        for round in ["upsert", "repeated upsert"] {
            store
                .set_daemon_setting(&key, &value)
                .unwrap_or_else(|e| panic!("{label} {round}: {e}"));
            let rows: i64 = store
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM recovery_attestation_session_members WHERE session_id=?1 AND audit_key=?2",
                    [&s, &key],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(rows, 1, "{label} {round}: member rows");
            assert_eq!(verdicts(&store, &s), (true, true), "{label} {round}");
        }
        store
            .conn
            .execute("DELETE FROM daemon_settings WHERE key=?1", [&key])
            .unwrap();
    }
}

fn audit_write_work(stale: usize) -> u64 {
    let mut store = Store::open_in_memory().unwrap();
    for _ in 0..stale {
        let padded = serde_json::json!({"version":2,"settlement":"operator_attested_absence",
            "sessions":[Uuid::new_v4(),Uuid::new_v4()],"padding":"x".repeat(64 * 1024)});
        store
            .set_daemon_setting(&audit_key(), &padded.to_string())
            .unwrap();
    }
    let audit = serde_json::from_str(&attested(serde_json::json!([Uuid::new_v4()]))).unwrap();
    let instructions = Arc::new(AtomicU64::new(0));
    let counter = instructions.clone();
    store
        .conn
        .progress_handler(
            1,
            Some(move || {
                counter.fetch_add(1, Ordering::Relaxed);
                false
            }),
        )
        .unwrap();
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate).unwrap();
    Store::insert_recovery_absence_attestation_in_tx(&tx, Uuid::new_v4(), &audit, &now()).unwrap();
    tx.commit().unwrap();
    store
        .conn
        .progress_handler(1, None::<fn() -> bool>)
        .unwrap();
    instructions.load(Ordering::Relaxed)
}

/// The membership triggers seek the written audit by key; they never revisit
/// retained history.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn audit_write_does_not_visit_stale_large_audits() {
    let before = audit_write_work(0);
    let after = audit_write_work(512);
    eprintln!("audit write: before={before}, after={after}");
    assert!(
        after <= before + 100,
        "SQLite work: before={before}, after={after}"
    );
}

/// V200's six derived membership objects (#6132), as (type, name).
const MEMBER_OBJECTS: [(&str, &str); 6] = [
    ("table", "recovery_attestation_session_members"),
    ("index", "recovery_attestation_session_members_audit"),
    ("view", "recovery_attestation_session_member_source"),
    ("trigger", "recovery_attestation_members_insert"),
    ("trigger", "recovery_attestation_members_update"),
    ("trigger", "recovery_attestation_members_delete"),
];

fn member_object_sql(conn: &rusqlite::Connection) -> Vec<Option<String>> {
    use rusqlite::OptionalExtension;
    MEMBER_OBJECTS
        .iter()
        .map(|(kind, name)| {
            conn.query_row(
                "SELECT sql FROM sqlite_master WHERE type=?1 AND name=?2",
                [kind, name],
                |row| row.get(0),
            )
            .optional()
            .unwrap()
        })
        .collect()
}

/// The open-time repair's copy of V200's DDL stores exactly what V200 stores.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn repaired_member_ddl_matches_v200_stored_sql() {
    let v200 = member_object_sql(&Store::open_in_memory().unwrap().conn);
    assert!(v200.iter().all(Option::is_some), "V200 creates all six");
    let blank = rusqlite::Connection::open_in_memory().unwrap();
    blank
        .execute_batch(
            "CREATE TABLE daemon_settings(key TEXT PRIMARY KEY, value TEXT, updated_at TEXT);",
        )
        .unwrap();
    blank
        .execute_batch(crate::store::model_control_schema::ATTESTATION_MEMBER_DDL)
        .unwrap();
    assert_eq!(member_object_sql(&blank), v200);
}

/// #6132: a V200+ database that lost any one derived membership object still
/// opens, gets it back with V200's exact SQL, and every session's member verdict
/// equals the former json_each scan, including writes a lost trigger missed.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn open_rebuilds_each_missing_member_object_with_former_verdicts() {
    let v200 = member_object_sql(&Store::open_in_memory().unwrap().conn);
    for (kind, name) in MEMBER_OBJECTS {
        let scratch = crate::test_support::disk_backed_tempdir("repair-member-object");
        let database = scratch.path().join("fixture.db");
        let store = Store::open_test_fixture(&database).unwrap();
        // One session per recorded audit shape, so each verdict is its own.
        let mut seeded: Vec<(String, String)> = (0..audit_shapes("x").len())
            .map(|i| {
                let s = Uuid::new_v4().to_string();
                let (_, key, value, _) = audit_shapes(&s).swap_remove(i);
                store.set_daemon_setting(&key, &value).unwrap();
                (s, key)
            })
            .collect();
        store
            .conn
            .execute_batch(&format!("DROP {kind} {name};"))
            .unwrap();
        let fresh = Uuid::new_v4().to_string();
        if kind == "trigger" {
            // An insert, an upsert to an unmatched value and a delete: each lost
            // trigger misses one, leaving its members absent or stale.
            store
                .set_daemon_setting(&audit_key(), &attested(serde_json::json!([fresh])))
                .unwrap();
            let unmatched = attested(serde_json::json!([Uuid::new_v4().to_string()]));
            store.set_daemon_setting(&seeded[0].1, &unmatched).unwrap();
            store
                .conn
                .execute("DELETE FROM daemon_settings WHERE key=?1", [&seeded[1].1])
                .unwrap();
        }
        seeded.push((fresh, String::new()));
        drop(store);
        for round in 0..2 {
            let store = Store::open(&database)
                .unwrap_or_else(|e| panic!("{kind} {name} missing, open {round}: {e}"));
            assert_eq!(member_object_sql(&store.conn), v200, "{name} round {round}");
            let mut attested_sessions = 0;
            for (s, _) in &seeded {
                let (former, current) = verdicts(&store, s);
                assert_eq!(current, former, "{name} round {round}: session {s}");
                attested_sessions += usize::from(former);
            }
            assert!(
                attested_sessions >= 5,
                "{name}: {attested_sessions} attested"
            );
            store.set_daemon_setting("unrelated_setting", "1").unwrap();
        }
    }
}
