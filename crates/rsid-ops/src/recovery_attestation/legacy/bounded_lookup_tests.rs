//! Count evidence visited before filtering, including unmatched large bodies.
use super::super::receipt;
use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

fn held(store: &Store, root: &std::path::Path) -> Uuid {
    let id = Uuid::new_v4();
    let directory = root.join(id.to_string());
    std::fs::create_dir(&directory).unwrap();
    let mut session = rsid_store::test_support::test_session(id, directory);
    session.status = rsi_common::types::SessionStatus::Running;
    store.insert_session(&session).unwrap();
    let invocation = super::reopen_tests::admit(store, session.id);
    store
        .set_session_model_invocation(session.id, Some(invocation))
        .unwrap();
    assert!(
        store
            .record_restart_intent(session.id, Uuid::new_v4())
            .unwrap()
    );
    store
        .complete_model_invocation(invocation, &Default::default())
        .unwrap();
    store
        .set_session_model_invocation(session.id, None)
        .unwrap();
    store
        .update_session_status(session.id, rsi_common::types::SessionStatus::Interrupted)
        .unwrap();
    session.id
}

fn audit(store: &Store, session: Uuid, digest: &str, padding: usize) {
    let value = serde_json::json!({
        "version":4, "settlement":"operator_attested_absence", "actor":"offline_operator",
        "attestation_scope":receipt::SCOPE, "sessions":[session],
        "legacy_settlement":{"version":1,"session_id":session,"state_digest":digest},
        "audit_probe":"x".repeat(padding)
    });
    let tx = store.conn.unchecked_transaction().unwrap();
    Store::insert_recovery_absence_attestation_in_tx(
        &tx,
        Uuid::new_v4(),
        &value,
        "2026-11-05T00:00:00.000000000Z",
    )
    .unwrap();
    tx.commit().unwrap();
}

#[derive(Debug)]
struct Work {
    rows: u64,
    bytes: u64,
    instructions: u64,
}

fn lookup(store: &mut Store, expected: &BTreeSet<String>, proof: bool) -> Work {
    let rows = Arc::new(AtomicU64::new(0));
    let bytes = Arc::new(AtomicU64::new(0));
    let instructions = Arc::new(AtomicU64::new(0));
    let (seen_rows, seen_bytes) = (rows.clone(), bytes.clone());
    // Replace the actual prefilter, not the result iterator: every historical
    // body SQLite examines is counted even when no row matches this session.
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
                seen_rows.fetch_add(1, Ordering::Relaxed);
                seen_bytes.fetch_add(raw.len() as u64, Ordering::Relaxed);
                Ok(serde_json::from_str::<serde_json::Value>(raw).is_ok())
            },
        )
        .unwrap();
    let ops = instructions.clone();
    store
        .conn
        .progress_handler(
            1,
            Some(move || {
                ops.fetch_add(1, Ordering::Relaxed);
                false
            }),
        )
        .unwrap();
    let settled = settled_sessions(store, None).unwrap();
    assert_eq!(&settled, expected);
    assert_eq!(
        crate::process_recovery::needs_cohort_proof_with_attestations(store, None, &settled)
            .unwrap(),
        proof
    );
    for row in crate::process_recovery::unattested_holding_rows(store).unwrap() {
        ensure_audit_capacity(
            store,
            Uuid::parse_str(row["session_id"].as_str().unwrap()).unwrap(),
        )
        .unwrap();
    }
    store
        .conn
        .progress_handler(1, None::<fn() -> bool>)
        .unwrap();
    Work {
        rows: rows.load(Ordering::Relaxed),
        bytes: bytes.load(Ordering::Relaxed),
        instructions: instructions.load(Ordering::Relaxed),
    }
}

fn history_does_not_amplify_lookup(current: usize, matching: usize) {
    let scratch = crate::test_support::disk_backed_tempdir("bounded-legacy-evidence");
    let mut store = Store::open_test_fixture(&scratch.path().join("fixture.db")).unwrap();
    let sessions: Vec<_> = (0..current).map(|_| held(&store, scratch.path())).collect();
    let expected: BTreeSet<_> = sessions
        .iter()
        .take(matching)
        .map(|id| id.to_string())
        .collect();
    for session in sessions.iter().take(matching) {
        audit(
            &store,
            *session,
            &fingerprint(&store, *session).unwrap(),
            64 * 1024,
        );
    }
    let before = lookup(&mut store, &expected, matching != current);
    for _ in 0..512 {
        audit(&store, Uuid::new_v4(), "stale", 64 * 1024);
    }
    let after = lookup(&mut store, &expected, matching != current);
    eprintln!("current={current}, matching={matching}: before={before:?}, after={after:?}");
    assert!(
        after.rows <= before.rows + current as u64,
        "visited rows: before={before:?}, after={after:?}"
    );
    assert!(
        after.bytes <= before.bytes + current as u64 * 4096,
        "visited bytes: before={before:?}, after={after:?}"
    );
    assert!(
        after.instructions <= before.instructions + current as u64 * 100,
        "SQLite work: before={before:?}, after={after:?}"
    );
}

#[test]
fn one_current_obligation_does_not_visit_stale_large_audits() {
    history_does_not_amplify_lookup(1, 1);
}

#[test]
fn several_current_obligations_do_not_visit_stale_large_audits() {
    history_does_not_amplify_lookup(4, 2);
}

#[test]
fn no_matching_record_does_not_visit_stale_large_audits() {
    history_does_not_amplify_lookup(1, 0);
}

#[test]
fn lookup_reads_only_covering_index_payloads() {
    let scratch = crate::test_support::disk_backed_tempdir("covering-legacy-evidence");
    let store = Store::open_test_fixture(&scratch.path().join("fixture.db")).unwrap();
    let table_page: i64 = store
        .conn
        .query_row(
            "SELECT rootpage FROM sqlite_master WHERE name='daemon_settings'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    for sql in [EVIDENCE_QUERY, CAPACITY_QUERY] {
        let mut statement = store.conn.prepare(&format!("EXPLAIN {sql}")).unwrap();
        let ops: Vec<(String, i64, i64)> = statement
            .query_map(
                rusqlite::params![Uuid::new_v4().to_string(), AUDIT_LIMIT + 1],
                |row| Ok((row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let table_cursors: BTreeSet<_> = ops
            .iter()
            .filter(|(op, _, page)| op == "OpenRead" && *page == table_page)
            .map(|(_, cursor, _)| *cursor)
            .collect();
        assert!(
            ops.iter()
                .all(|(op, cursor, _)| op != "Column" || !table_cursors.contains(cursor)),
            "table body read: {ops:?}"
        );
        assert!(
            ops.iter().any(|(op, _, _)| op == "SeekGE"),
            "session seek: {ops:?}"
        );
    }
    assert!(matching_audits!().contains(receipt::SCOPE));
}

#[test]
fn historical_257_matching_audits_keep_ordinary_hold_and_preserve_history() {
    let scratch = crate::test_support::disk_backed_tempdir("overflow-legacy-evidence");
    let database = scratch.path().join("fixture.db");
    let store = Store::open_test_fixture(&database).unwrap();
    let session = held(&store, scratch.path());
    audit(&store, session, &fingerprint(&store, session).unwrap(), 0);
    for _ in 0..256 {
        audit(&store, session, "stale", 0);
    }
    let sql = "SELECT * FROM daemon_settings WHERE key GLOB 'recovery_absence_attestation:*' ORDER BY key";
    let before = super::reopen_tests::records(&store, sql);
    assert_eq!(before.len(), 257);
    drop(store);
    let store = Store::open(&database).unwrap();
    assert!(super::reopen_tests::startup_requires_proof(&store));
    assert!(
        matches!(ensure_audit_capacity(&store, session), Err(DaemonError::StructuredRpc { data, .. }) if data["code"] == "recovery_attestation_audit_limit")
    );
    assert_eq!(super::reopen_tests::records(&store, sql), before);
}

#[test]
fn oversized_settlement_keeps_ordinary_hold() {
    let scratch = crate::test_support::disk_backed_tempdir("oversized-legacy-evidence");
    let store = Store::open_test_fixture(&scratch.path().join("fixture.db")).unwrap();
    let session = held(&store, scratch.path());
    audit(&store, session, &"x".repeat(5000), 0);
    assert!(super::reopen_tests::startup_requires_proof(&store));
    assert_eq!(ensure_audit_capacity(&store, session).is_ok(), true);
}

#[test]
fn unavailable_index_fails_closed_without_historical_scan() {
    let scratch = crate::test_support::disk_backed_tempdir("missing-legacy-evidence-index");
    let store = Store::open_test_fixture(&scratch.path().join("fixture.db")).unwrap();
    let session = held(&store, scratch.path());
    audit(&store, session, &fingerprint(&store, session).unwrap(), 0);
    store
        .conn
        .execute_batch("DROP INDEX recovery_legacy_session_evidence;")
        .unwrap();
    assert!(session_is_settled(&store, session).is_err());
    assert!(ensure_audit_capacity(&store, session).is_err());
}
