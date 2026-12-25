use super::*;
use crate::test_support::{disk_backed_tempdir, make_test_session};
use rsi_common::types::SessionStatus;
use rusqlite::OptionalExtension;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use uuid::Uuid;

fn repair_work(stale: usize) -> (u64, u64, u64) {
    let scratch = disk_backed_tempdir("bounded-schema-repair");
    let mut store = Store::open_test_fixture(&scratch.path().join("fixture.db")).unwrap();
    let mut matched = make_test_session();
    matched.status = SessionStatus::Completed;
    let mut unmatched = matched.clone();
    unmatched.id = Uuid::new_v4();
    for session in [&matched, &unmatched] {
        store.insert_session(session).unwrap();
    }
    for session in std::iter::once(matched.id).chain((0..stale).map(|_| Uuid::new_v4())) {
        let audit = serde_json::json!({
            "version":4,"settlement":"operator_attested_absence","actor":"offline_operator",
            "attestation_scope":"baseline_and_all_process_churn_through_commit","sessions":[session],
            "legacy_settlement":{"version":1,"session_id":session,"state_digest":format!("sha256:{}", "0".repeat(64))},
            "padding":"x".repeat(64 * 1024)
        });
        store
            .set_daemon_setting(
                &format!("recovery_absence_attestation:{}", Uuid::new_v4()),
                &audit.to_string(),
            )
            .unwrap();
    }
    // Fail immediately if the repair tries to rewrite retained evidence.
    store.conn.execute_batch("CREATE TEMP TRIGGER immutable_audits BEFORE UPDATE ON daemon_settings
        WHEN OLD.key GLOB 'recovery_absence_attestation:*' BEGIN SELECT RAISE(ABORT,'immutable audit'); END;
        CREATE TEMP TRIGGER retained_audits BEFORE DELETE ON daemon_settings
        WHEN OLD.key GLOB 'recovery_absence_attestation:*' BEGIN SELECT RAISE(ABORT,'retained audit'); END;").unwrap();
    let rows = Arc::new(AtomicU64::new(0));
    let bytes = Arc::new(AtomicU64::new(0));
    let instructions = Arc::new(AtomicU64::new(0));
    let (r, b) = (rows.clone(), bytes.clone());
    store
        .conn
        .create_scalar_function(
            "json_valid",
            1,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8
                | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC
                | rusqlite::functions::FunctionFlags::SQLITE_INNOCUOUS,
            move |ctx| {
                let raw = ctx.get_raw(0).as_str()?;
                r.fetch_add(1, Ordering::Relaxed);
                b.fetch_add(raw.len() as u64, Ordering::Relaxed);
                Ok(serde_json::from_str::<serde_json::Value>(raw).is_ok())
            },
        )
        .unwrap();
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
    store.init_schema().unwrap();
    store
        .conn
        .progress_handler(1, None::<fn() -> bool>)
        .unwrap();
    assert_eq!(store.session_model_invocation_id(matched.id).unwrap(), None);
    assert!(
        store
            .session_model_invocation_id(unmatched.id)
            .unwrap()
            .is_some()
    );
    (
        rows.load(Ordering::Relaxed),
        bytes.load(Ordering::Relaxed),
        instructions.load(Ordering::Relaxed),
    )
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn repair_does_not_visit_stale_large_audits() {
    let before = repair_work(0);
    let after = repair_work(512);
    eprintln!("repair (rows, bytes, instructions): before={before:?}, after={after:?}");
    assert!(
        after.2 <= before.2 + 200,
        "SQLite work: before={before:?}, after={after:?}"
    );
    assert!(
        after.0 <= before.0 + 2,
        "visited rows: before={before:?}, after={after:?}"
    );
    assert!(
        after.1 <= before.1 + 8192,
        "visited bytes: before={before:?}, after={after:?}"
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn pre_index_upgrade_preserves_recorded_legacy_evidence_and_backfills_unmatched() {
    let scratch = disk_backed_tempdir("repair-before-v199");
    let database = scratch.path().join("fixture.db");
    let store = Store::open_test_fixture(&database).unwrap();
    let mut historical = make_test_session();
    historical.status = SessionStatus::Completed;
    store.insert_session(&historical).unwrap();
    store.init_schema().unwrap();
    assert!(
        store
            .session_model_invocation_id(historical.id)
            .unwrap()
            .is_some()
    );
    store
        .set_session_model_invocation(historical.id, None)
        .unwrap();
    let mut unbackfilled = historical.clone();
    unbackfilled.id = Uuid::new_v4();
    let mut unmatched = unbackfilled.clone();
    unmatched.id = Uuid::new_v4();
    for session in [&unbackfilled, &unmatched] {
        store.insert_session(session).unwrap();
    }
    let mut audits = Vec::new();
    for session in [historical.id, unbackfilled.id] {
        let audit = padded_escaped_audit(session);
        let key = format!("recovery_absence_attestation:{}", Uuid::new_v4());
        store.set_daemon_setting(&key, &audit).unwrap();
        audits.push((key, audit));
    }
    // V198 is unchanged except for V199's additive index; replay its actual
    // migration through Store::open, rather than manufacturing an index here.
    store
        .conn
        .execute_batch(&format!(
            "DROP INDEX recovery_legacy_session_evidence;
             DROP TRIGGER manager_review_assignments_v121_forward;
             {};
             PRAGMA user_version=198;",
            super::super::manager_review_continuation::REVIEW_FORWARD_WIDENED_SQL
        ))
        .unwrap();
    drop(store);
    for _ in 0..2 {
        let store = Store::open(&database).unwrap();
        assert_eq!(
            store.session_model_invocation_id(historical.id).unwrap(),
            None
        );
        assert_eq!(
            store.session_model_invocation_id(unbackfilled.id).unwrap(),
            None
        );
        assert!(
            store
                .session_model_invocation_id(unmatched.id)
                .unwrap()
                .is_some()
        );
        for (key, audit) in &audits {
            assert_eq!(
                store.get_daemon_setting(key).unwrap().as_deref(),
                Some(audit.as_str())
            );
        }
        // Each recorded settlement spans over 5 KiB of body text, yet its
        // covering projection stays well below V199's 4096-byte NULL sentinel.
        let projected: usize = store
            .conn
            .query_row(
                "SELECT count(*) FROM daemon_settings WHERE key GLOB 'recovery_absence_attestation:*'
                 AND length(value)>5000
                 AND length(CAST(json_extract(value,'$.legacy_settlement') AS BLOB)) BETWEEN 1 AND 1024",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(projected, 2);
    }
}

/// A strictly shaped legacy audit whose settlement is whitespace-padded and
/// whose every key and string character is a \u escape: the largest rendering
/// a valid recorded settlement can have.
fn padded_escaped_audit(session: Uuid) -> String {
    let escape = |text: &str| -> String {
        text.chars()
            .map(|c| format!("\\u{:04x}", c as u32))
            .collect()
    };
    let digest = format!("sha256:{}", "0".repeat(64));
    let settlement = format!(
        "{{{pad}\"{}\":1,\"{}\":\"{}\",\"{}\":\"{}\"}}",
        escape("version"),
        escape("session_id"),
        escape(&session.to_string()),
        escape("state_digest"),
        escape(&digest),
        pad = " ".repeat(5000),
    );
    format!(
        "{{\"version\":4,\"settlement\":\"operator_attested_absence\",\"actor\":\"offline_operator\",\
         \"attestation_scope\":\"baseline_and_all_process_churn_through_commit\",\
         \"sessions\":[\"{session}\"],\"legacy_settlement\":{settlement}}}"
    )
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn backfill_filter_seeks_covering_index_without_reading_bodies() {
    let scratch = disk_backed_tempdir("repair-filter-plan");
    let store = Store::open_test_fixture(&scratch.path().join("fixture.db")).unwrap();
    let table_page: i64 = store
        .conn
        .query_row(
            "SELECT rootpage FROM sqlite_master WHERE name='daemon_settings'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let sql = format!("EXPLAIN SELECT id FROM sessions WHERE {UNATTESTED_LEGACY_SESSION}");
    let mut statement = store.conn.prepare(&sql).unwrap();
    let ops: Vec<(String, i64, i64)> = statement
        .query_map([], |row| Ok((row.get(1)?, row.get(2)?, row.get(3)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let table_cursors: Vec<i64> = ops
        .iter()
        .filter(|(op, _, page)| op == "OpenRead" && *page == table_page)
        .map(|(_, cursor, _)| *cursor)
        .collect();
    assert!(
        ops.iter()
            .all(|(op, cursor, _)| op != "Column" || !table_cursors.contains(cursor)),
        "audit body read: {ops:?}"
    );
    let index_page: i64 = store
        .conn
        .query_row(
            "SELECT rootpage FROM sqlite_master WHERE name='recovery_legacy_session_evidence'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let index_cursors: Vec<i64> = ops
        .iter()
        .filter(|(op, _, page)| op == "OpenRead" && *page == index_page)
        .map(|(_, cursor, _)| *cursor)
        .collect();
    assert!(
        ops.iter()
            .any(|(op, cursor, _)| op == "SeekGE" && index_cursors.contains(cursor)),
        "session key must be sought, not scanned: {ops:?}"
    );
}

fn legacy_evidence_index_sql(store: &Store) -> Option<String> {
    store
        .conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='index' AND name='recovery_legacy_session_evidence'",
            [],
            |row| row.get(0),
        )
        .optional()
        .unwrap()
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn rebuilt_index_matches_v199_stored_sql() {
    let scratch = disk_backed_tempdir("repair-index-ddl");
    let store = Store::open(&scratch.path().join("fresh.db")).unwrap();
    let v199 = legacy_evidence_index_sql(&store).expect("V199 creates the index");
    assert_eq!(
        LEGACY_EVIDENCE_INDEX_DDL.replacen("CREATE INDEX IF NOT EXISTS ", "CREATE INDEX ", 1),
        v199
    );
}

/// #6124: a V199+ database that lost the derived index still opens, gets the
/// index back with V199's exact SQL and keeps recorded legacy sessions unbound.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn open_rebuilds_missing_index_and_keeps_recorded_sessions_unbound() {
    let scratch = disk_backed_tempdir("repair-missing-index");
    let database = scratch.path().join("fixture.db");
    let store = Store::open_test_fixture(&database).unwrap();
    let v199_sql = legacy_evidence_index_sql(&store).expect("V199 creates the index");
    let mut historical = make_test_session();
    historical.status = SessionStatus::Completed;
    store.insert_session(&historical).unwrap();
    store.init_schema().unwrap();
    store
        .set_session_model_invocation(historical.id, None)
        .unwrap();
    let mut unbackfilled = historical.clone();
    unbackfilled.id = Uuid::new_v4();
    let mut unmatched = historical.clone();
    unmatched.id = Uuid::new_v4();
    for session in [&unbackfilled, &unmatched] {
        store.insert_session(session).unwrap();
    }
    for session in [historical.id, unbackfilled.id] {
        let key = format!("recovery_absence_attestation:{}", Uuid::new_v4());
        store
            .set_daemon_setting(&key, &padded_escaped_audit(session))
            .unwrap();
    }
    // The database stays at the current head: only the derived index is gone.
    store
        .conn
        .execute_batch("DROP INDEX recovery_legacy_session_evidence;")
        .unwrap();
    let head: i32 = store
        .conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert!(head >= 199);
    drop(store);
    for _ in 0..2 {
        let store = Store::open(&database).expect("a missing derived index must not fail open");
        assert_eq!(
            legacy_evidence_index_sql(&store).as_deref(),
            Some(v199_sql.as_str())
        );
        assert_eq!(
            store.session_model_invocation_id(historical.id).unwrap(),
            None
        );
        assert_eq!(
            store.session_model_invocation_id(unbackfilled.id).unwrap(),
            None
        );
        assert!(
            store
                .session_model_invocation_id(unmatched.id)
                .unwrap()
                .is_some()
        );
    }
}
