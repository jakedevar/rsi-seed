//! The actual receipt/confirmation and startup state predicates run on Linux
//! too. Only the process scan and verified boot identity are supplied here;
//! the CLI and production Linux inventory remain platform-specific.
use super::super::*;
use crate::process_recovery;

pub(super) fn records(store: &Store, sql: &str) -> Vec<Vec<String>> {
    let mut query = store.conn.prepare(sql).unwrap();
    let columns = query.column_count();
    query
        .query_map([], |row| {
            (0..columns)
                .map(|i| row.get_ref(i).map(|v| format!("{v:?}")))
                .collect()
        })
        .unwrap()
        .collect::<std::result::Result<_, _>>()
        .unwrap()
}

pub(super) fn startup_requires_proof(store: &Store) -> bool {
    let tx = store.conn.unchecked_transaction().unwrap();
    let settled = legacy::settled_sessions(store, None).unwrap();
    let needs_proof =
        process_recovery::needs_cohort_proof_with_attestations(store, None, &settled).unwrap();
    let rows = process_recovery::holding_rows_with_attestations(store, None, &settled).unwrap();
    assert_eq!(needs_proof, !rows.is_empty());
    tx.rollback().unwrap();
    needs_proof
}

#[test]
fn audit_256_confirms_but_257_is_typed_refused_and_restart_remains_clear() {
    let scratch = crate::test_support::disk_backed_tempdir("attest-audit-limit");
    let database = scratch.path().join("fixture.db");
    let store = Store::open_test_fixture(&database).unwrap();
    let mut session = rsid_store::test_support::test_session(Uuid::new_v4(), scratch.path().into());
    session.status = rsi_common::types::SessionStatus::Running;
    store.insert_session(&session).unwrap();
    let historical = admit(&store, session.id);
    store
        .set_session_model_invocation(session.id, Some(historical))
        .unwrap();
    assert!(
        store
            .record_restart_intent(session.id, Uuid::new_v4())
            .unwrap()
    );
    store
        .complete_model_invocation(historical, &Default::default())
        .unwrap();
    store
        .set_session_model_invocation(session.id, None)
        .unwrap();
    let boot = Uuid::new_v4();
    let reviewed = snapshot_selected_at_boot(&store, vec![], Some(session.id), boot).unwrap();
    let tx = store.conn.unchecked_transaction().unwrap();
    let audit = confirm_snapshot_at_boot(
        &store,
        &tx,
        &reviewed.digest,
        &reviewed,
        || Ok(vec![]),
        || Some(boot),
    )
    .unwrap();
    // Stale matching evidence consumes this session's allowance too.
    let mut stale = audit;
    stale["legacy_settlement"]["state_digest"] = "stale".into();
    for _ in 0..254 {
        Store::insert_recovery_absence_attestation_in_tx(
            &tx,
            Uuid::new_v4(),
            &stale,
            "2026-11-02T00:00:00.000000000Z",
        )
        .unwrap();
    }
    tx.commit().unwrap();
    store.conn.execute(
        "UPDATE daemon_restart_intents SET updated_at='2026-11-02T01:00:00.000000000Z' WHERE session_id=?1",
        [session.id.to_string()],
    ).unwrap();
    assert!(startup_requires_proof(&store));
    let reviewed = snapshot_selected_at_boot(&store, vec![], Some(session.id), boot).unwrap();
    let tx = store.conn.unchecked_transaction().unwrap();
    confirm_snapshot_at_boot(
        &store,
        &tx,
        &reviewed.digest,
        &reviewed,
        || Ok(vec![]),
        || Some(boot),
    )
    .unwrap();
    tx.commit().unwrap();
    let audit_sql = "SELECT * FROM daemon_settings WHERE key GLOB 'recovery_absence_attestation:*' ORDER BY key";
    let audits = records(&store, audit_sql);
    assert_eq!(audits.len(), 256);
    let journals = records(&store, "SELECT * FROM daemon_restart_intents ORDER BY id");
    assert_eq!(journals.len(), 1);
    let sessions = records(&store, "SELECT * FROM sessions ORDER BY id");
    let tx = store.conn.unchecked_transaction().unwrap();
    let error = confirm_snapshot_at_boot(
        &store,
        &tx,
        &reviewed.digest,
        &reviewed,
        || panic!("capacity must refuse before process scanning or settlement"),
        || Some(boot),
    )
    .unwrap_err();
    let DaemonError::StructuredRpc { data, .. } = error else {
        panic!("expected typed audit capacity refusal, got {error}");
    };
    assert_eq!(data["code"], "recovery_attestation_audit_limit");
    assert_eq!(data["session_id"], session.id.to_string());
    assert_eq!(data["limit"], 256);
    assert_eq!(data["retryable"], false);
    tx.rollback().unwrap();
    assert_eq!(records(&store, audit_sql), audits);
    drop(store);

    let store = Store::open(&database).unwrap();
    assert!(!startup_requires_proof(&store));
    assert_eq!(records(&store, audit_sql), audits);
    assert_eq!(
        records(&store, "SELECT * FROM daemon_restart_intents ORDER BY id"),
        journals
    );
    assert_eq!(
        records(&store, "SELECT * FROM sessions ORDER BY id"),
        sessions
    );

    // A newly reviewed, changed obligation at capacity is refused as well.
    store.conn.execute(
        "UPDATE daemon_restart_intents SET updated_at='2026-11-02T02:00:00.000000000Z' WHERE session_id=?1",
        [session.id.to_string()],
    ).unwrap();
    let reviewed = snapshot_selected_at_boot(&store, vec![], Some(session.id), boot).unwrap();
    let tx = store.conn.unchecked_transaction().unwrap();
    assert!(matches!(confirm_snapshot_at_boot(
        &store, &tx, &reviewed.digest, &reviewed, || Ok(vec![]), || Some(boot),
    ), Err(DaemonError::StructuredRpc { data, .. }) if data["code"] == "recovery_attestation_audit_limit"));
    tx.rollback().unwrap();
    assert_eq!(records(&store, audit_sql), audits);
}

#[test]
fn confirmed_unbound_restart_survives_normal_store_reopen_without_new_admission() {
    let scratch = crate::test_support::disk_backed_tempdir("attest-reopen");
    let database = scratch.path().join("fixture.db");
    let receipt_path = scratch.path().join("review.json");
    let store = Store::open_test_fixture(&database).unwrap();
    let mut session = rsid_store::test_support::test_session(Uuid::new_v4(), scratch.path().into());
    session.status = rsi_common::types::SessionStatus::Running;
    store.insert_session(&session).unwrap();
    let historical = admit(&store, session.id);
    store
        .set_session_model_invocation(session.id, Some(historical))
        .unwrap();
    assert!(
        store
            .record_restart_intent(session.id, Uuid::new_v4())
            .unwrap()
    );
    store
        .complete_model_invocation(historical, &Default::default())
        .unwrap();
    let detached = admit(&store, session.id);
    store
        .set_session_model_invocation(session.id, None)
        .unwrap();
    let journals = records(&store, "SELECT * FROM daemon_restart_intents ORDER BY id");
    let history = records(
        &store,
        "SELECT * FROM model_invocations WHERE status='completed' ORDER BY id",
    );
    assert!(startup_requires_proof(&store));
    drop(store);

    // Offline recovery does not run normal Store initialization.
    let store = Store::open_existing_recovery(&database, false).unwrap();
    let boot = Uuid::new_v4();
    let reviewed = snapshot_selected_at_boot(&store, vec![], Some(session.id), boot).unwrap();
    receipt::write_receipt(&receipt_path, &reviewed).unwrap();
    let reviewed = receipt::read_receipt(&receipt_path, &reviewed.digest).unwrap();
    drop(store);
    let store = Store::open_existing_recovery(&database, true).unwrap();
    let tx = store.conn.unchecked_transaction().unwrap();
    let audit = confirm_snapshot_at_boot(
        &store,
        &tx,
        &reviewed.digest,
        &reviewed,
        || Ok(vec![]),
        || Some(boot),
    )
    .unwrap();
    tx.commit().unwrap();
    assert_eq!(
        audit["legacy_settlement"]["session_id"],
        session.id.to_string()
    );
    assert!(!startup_requires_proof(&store));
    let settled_invocations = records(&store, "SELECT * FROM model_invocations ORDER BY id");
    assert_eq!(settled_invocations.len(), 2);
    let audits = records(
        &store,
        "SELECT * FROM daemon_settings WHERE key GLOB 'recovery_absence_attestation:*' ORDER BY key",
    );
    let settled_session = records(&store, "SELECT * FROM sessions ORDER BY id");
    assert_eq!(
        records(
            &store,
            "SELECT * FROM model_invocations WHERE status='completed' ORDER BY id"
        ),
        history
    );
    let completed: (String, String) = store
        .conn
        .query_row(
            "SELECT status,error_class FROM model_invocations WHERE id=?1",
            [detached.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        completed,
        ("failed".into(), "operator_attested_absence".into())
    );
    let active: i64 = store
        .conn
        .query_row(
            "SELECT coalesce(sum(active_count),0) FROM model_budget_counters",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(active, 0);
    drop(store);

    // Normal startup opens the Store before either process inventory boundary.
    for _ in 0..2 {
        let store = Store::open(&database).unwrap();
        assert!(
            !startup_requires_proof(&store),
            "confirmed restart must remain released at normal startup"
        );
        assert_eq!(store.session_model_invocation_id(session.id).unwrap(), None);
        assert_eq!(
            records(&store, "SELECT * FROM sessions ORDER BY id"),
            settled_session
        );
        assert_eq!(
            records(&store, "SELECT * FROM model_invocations ORDER BY id"),
            settled_invocations
        );
        assert_eq!(
            records(&store, "SELECT * FROM daemon_restart_intents ORDER BY id"),
            journals
        );
        assert_eq!(
            records(
                &store,
                "SELECT * FROM daemon_settings WHERE key GLOB 'recovery_absence_attestation:*' ORDER BY key"
            ),
            audits
        );
        #[cfg(not(target_os = "macos"))]
        assert!(
            process_recovery::needs_cohort_proof(&store, None).unwrap(),
            "Linux retains its independent inventory requirement"
        );
    }
    let store = Store::open(&database).unwrap();
    store.conn.execute("UPDATE daemon_restart_intents SET updated_at='2026-11-02T01:00:00.000000000Z' WHERE session_id=?1", [session.id.to_string()]).unwrap();
    assert!(
        startup_requires_proof(&store),
        "changed journal invalidates exact-state evidence"
    );
    let edited_journals = records(&store, "SELECT * FROM daemon_restart_intents ORDER BY id");
    drop(store);
    for _ in 0..2 {
        let store = Store::open(&database).unwrap();
        assert!(
            startup_requires_proof(&store),
            "stale evidence still requires recovery proof"
        );
        assert_eq!(
            store.session_model_invocation_id(session.id).unwrap(),
            None,
            "a genuine attestation keeps its session unbound after state edits"
        );
        assert_eq!(
            records(&store, "SELECT * FROM sessions ORDER BY id"),
            settled_session
        );
        assert_eq!(
            records(&store, "SELECT * FROM model_invocations ORDER BY id"),
            settled_invocations
        );
        assert_eq!(
            records(&store, "SELECT * FROM daemon_restart_intents ORDER BY id"),
            edited_journals
        );
        assert_eq!(
            records(
                &store,
                "SELECT * FROM daemon_settings WHERE key GLOB 'recovery_absence_attestation:*' ORDER BY key"
            ),
            audits
        );
    }
}
pub(super) fn admit(store: &Store, session: Uuid) -> Uuid {
    use rsi_common::model_control::{InvocationOwner, ModelInvocationPurpose, ModelTier};
    use rsid_store::model_control::{ExpectedUsage, ModelAdmissionRequest};
    let purpose = ModelInvocationPurpose::SessionLaunchFresh;
    let invocation = Uuid::new_v4();
    let request = ModelAdmissionRequest {
        explicit_endpoint: false,
        purpose,
        provider: Some("Codex".into()),
        model: Some("gpt-5.4".into()),
        backend: Some("Codex".into()),
        effort: Some("high".into()),
        trigger: "test".into(),
        owner: InvocationOwner {
            session_id: Some(session),
            ..Default::default()
        },
        dedup_key: Some(invocation.to_string()),
        request_fingerprint: None,
        parent_invocation_id: None,
        retry_of_invocation_id: None,
        expected_usage: Some(ExpectedUsage {
            input_tokens: 100,
            output_tokens: 40,
            cache_creation_tokens: 10,
            cache_read_tokens: 5,
            reasoning_tokens: 20,
            embedding_input_count: 0,
            wall_time_ms: 100,
        }),
        baseline_input_tokens: 0,
        baseline_output_tokens: 0,
        baseline_cache_creation_tokens: 0,
        baseline_cache_read_tokens: 0,
        baseline_reasoning_tokens: 0,
        baseline_embedding_input_count: 0,
        baseline_wall_time_ms: 0,
    };
    assert_eq!(
        store
            .admit_model_invocation(
                invocation,
                *rsid_store::model_control::registry::lookup(purpose).unwrap(),
                ModelTier::Premium,
                &request
            )
            .unwrap(),
        rsid_store::store::StoreAdmissionOutcome::Admitted(invocation)
    );
    invocation
}
