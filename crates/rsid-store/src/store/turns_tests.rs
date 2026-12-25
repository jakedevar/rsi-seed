use super::*;
use crate::store::manager_actions::OperatorPause;
use crate::test_support::test_session;
use rsi_common::types::{ConversationEvent, EventType, Role, SessionStatus};
use std::path::PathBuf;

fn make_event(session_id: Uuid, sequence: i32, event_type: EventType) -> ConversationEvent {
    ConversationEvent {
        id: 0,
        session_id,
        sequence,
        event_type,
        role: (event_type == EventType::Message).then_some(Role::Assistant),
        content: format!("event-{sequence}"),
        tool_name: None,
        tool_input: None,
        created_at: Utc::now(),
        offload_id: None,
        tool_use_id: None,
        metadata: None,
    }
}

fn insert_metric(store: &Store, session_id: Uuid, turn_number: i32) {
    store
        .conn
        .execute(
            "INSERT INTO turn_metrics (session_id, turn_number, input_tokens, output_tokens, created_at)
             VALUES (?1, ?2, 10, 5, ?3)",
            rusqlite::params![session_id.to_string(), turn_number, Utc::now().to_rfc3339()],
        )
        .unwrap();
}

fn error_code(err: &E) -> Option<&str> {
    match err {
        E::StructuredRpc { data, .. } => data.get("code").and_then(|v| v.as_str()),
        _ => None,
    }
}

#[test]
fn session_resume_summary_matches_full_loads_across_states() {
    let store = Store::open_in_memory().unwrap();
    let sid = Uuid::new_v4();
    let mut session = test_session(sid, PathBuf::from("/var/tmp/turns-summary"));
    session.status = SessionStatus::Completed;
    store.insert_session(&session).unwrap();

    assert_eq!(
        store.session_resume_summary(sid).unwrap(),
        SessionResumeSummary(1, false, 0)
    );

    store
        .insert_event(&make_event(sid, 0, EventType::System))
        .unwrap();
    store
        .insert_event(&make_event(sid, 1, EventType::Thinking))
        .unwrap();
    store
        .insert_event(&make_event(sid, 2, EventType::ToolResult))
        .unwrap();
    assert_eq!(
        store.session_resume_summary(sid).unwrap(),
        SessionResumeSummary(3, false, 0)
    );

    store
        .insert_event(&make_event(sid, 5, EventType::ToolUse))
        .unwrap();
    insert_metric(&store, sid, 1);
    insert_metric(&store, sid, 4);
    insert_metric(&store, sid, 2);

    let summary = store.session_resume_summary(sid).unwrap();
    let events = store.load_events(sid).unwrap();
    let max_turn: i32 = store
        .conn
        .query_row(
            "SELECT COALESCE(MAX(turn_number), 0) FROM turn_metrics WHERE session_id = ?1",
            [sid.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(summary.0, events.last().map_or(0, |e| e.sequence) + 1);
    assert_eq!(
        summary.1,
        events
            .iter()
            .any(|e| matches!(e.event_type, EventType::Message | EventType::ToolUse))
    );
    assert_eq!(summary.2, max_turn);
    assert_eq!(summary, SessionResumeSummary(6, true, 4));

    let sid2 = Uuid::new_v4();
    let mut session2 = test_session(sid2, PathBuf::from("/var/tmp/turns-summary-2"));
    session2.status = SessionStatus::Completed;
    store.insert_session(&session2).unwrap();
    store
        .insert_event(&make_event(sid2, 3, EventType::Message))
        .unwrap();
    assert_eq!(
        store.session_resume_summary(sid2).unwrap(),
        SessionResumeSummary(4, true, 0)
    );
}

#[test]
fn durable_continue_key_parsing_and_fail_closed_corruption() {
    let inv = Uuid::new_v4();
    let accepted = json!({
        "state": "accepted",
        "fingerprint": "fp-a",
        "invocation_id": inv,
    })
    .to_string();
    assert_eq!(
        parse_durable_continue_key(&accepted, "fp-a").unwrap(),
        Some(inv)
    );
    let conflict = parse_durable_continue_key(&accepted, "fp-b").unwrap_err();
    assert_eq!(
        error_code(&conflict),
        Some("continue_idempotency_key_conflict")
    );

    let released = json!({"state": "released"}).to_string();
    assert_eq!(parse_durable_continue_key(&released, "fp-a").unwrap(), None);

    for corrupt in [
        "{not-json",
        "{}",
        r#"{"state":"unknown"}"#,
        r#"{"state":"accepted","fingerprint":"fp-a","invocation_id":"not-a-uuid"}"#,
        r#"{"state":"accepted","fingerprint":"","invocation_id":"00000000-0000-0000-0000-000000000001"}"#,
        r#"{"state":"accepted","fingerprint":"fp-a","invocation_id":"00000000-0000-0000-0000-000000000000"}"#,
    ] {
        let err = parse_durable_continue_key(corrupt, "fp-a").unwrap_err();
        assert_eq!(
            error_code(&err),
            Some("continue_key_corrupt"),
            "expected continue_key_corrupt for {corrupt}"
        );
    }
}

#[test]
fn commit_continue_attempt_atomic_commit_and_rollback() {
    let mut store = Store::open_in_memory().unwrap();
    let sid = Uuid::new_v4();
    let prior_inv = Uuid::new_v4();
    let next_inv = Uuid::new_v4();
    let mut session = test_session(sid, PathBuf::from("/var/tmp/turns-tx"));
    session.status = SessionStatus::Completed;
    session.model = Some("claude-opus-4-6".into());
    session.effort = None;
    session.stop_reason = Some("prior_done".into());
    store.insert_session(&session).unwrap();
    store
        .set_session_model_invocation(sid, Some(prior_inv))
        .unwrap();
    store.set_operator_pause(sid, OperatorPause::Hard).unwrap();
    store
        .insert_event(&make_event(sid, 1, EventType::Message))
        .unwrap();

    store
        .conn
        .execute_batch(
            "CREATE TRIGGER abort_ev BEFORE INSERT ON conversation_events
             BEGIN SELECT RAISE(ABORT, 'tx_abort'); END;",
        )
        .unwrap();
    let req = ContinueAttempt {
        ids: (sid, next_inv, Some(prior_inv)),
        expected: (Some("claude-opus-4-6".into()), None),
        target: (Some("claude-opus-4-6".into()), Some("max".into())),
        query: "follow up".into(),
        key: Some(("k1".into(), "fp-1".into())),
        message_id: None,
        answer: None,
    };
    assert!(matches!(
        store.commit_continue_attempt(&req),
        ContinueCommit::RolledBack(_)
    ));
    let row = store.get_session(sid).unwrap().unwrap();
    assert_eq!(row.status, SessionStatus::Completed);
    assert_eq!(row.effort, None);
    assert_eq!(row.stop_reason.as_deref(), Some("prior_done"));
    assert_eq!(
        store.session_model_invocation_id(sid).unwrap(),
        Some(prior_inv)
    );
    assert_eq!(store.get_operator_pause(sid).unwrap(), OperatorPause::Hard);
    assert_eq!(
        store.check_durable_continue_key(sid, "k1", "fp-1").unwrap(),
        None
    );
    assert_eq!(store.load_events(sid).unwrap().len(), 1);
    assert!(!store.probe_continue_attempt_committed(&req).unwrap());

    store.conn.execute_batch("DROP TRIGGER abort_ev;").unwrap();
    assert!(matches!(
        store.commit_continue_attempt(&req),
        ContinueCommit::Committed(Ok(2))
    ));
    let row = store.get_session(sid).unwrap().unwrap();
    assert_eq!(row.status, SessionStatus::Starting);
    assert_eq!(row.effort.as_deref(), Some("max"));
    assert_eq!(row.stop_reason, None);
    assert_eq!(row.terminal_reason, None);
    assert_eq!(
        store.session_model_invocation_id(sid).unwrap(),
        Some(next_inv)
    );
    assert_eq!(store.get_operator_pause(sid).unwrap(), OperatorPause::None);
    assert_eq!(
        store.check_durable_continue_key(sid, "k1", "fp-1").unwrap(),
        Some(next_inv)
    );
    let events = store.load_events(sid).unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].sequence, 2);
    assert_eq!(events[1].role, Some(Role::User));
    assert_eq!(events[1].content, "follow up");
    assert!(store.probe_continue_attempt_committed(&req).unwrap());

    // Key check precedes status check even when session is Starting.
    let third_inv = Uuid::new_v4();
    let replay_req = ContinueAttempt {
        ids: (sid, third_inv, Some(prior_inv)),
        key: Some(("k1".into(), "fp-1".into())),
        expected: (Some("claude-opus-4-6".into()), None),
        target: (Some("claude-opus-4-6".into()), Some("max".into())),
        query: "follow up".into(),
        message_id: None,
        answer: None,
    };
    assert!(matches!(
        store.commit_continue_attempt(&replay_req),
        ContinueCommit::Replayed(id) if id == next_inv
    ));
    let conflict_req = ContinueAttempt {
        key: Some(("k1".into(), "fp-other".into())),
        ..replay_req
    };
    match store.commit_continue_attempt(&conflict_req) {
        ContinueCommit::RolledBack(err) => {
            assert_eq!(error_code(&err), Some("continue_idempotency_key_conflict"));
        }
        _ => panic!("expected conflict refusal"),
    }
}

#[test]
fn commit_continue_attempt_rechecks_status_binding_choice_and_corrupt_key() {
    let mut store = Store::open_in_memory().unwrap();
    let sid = Uuid::new_v4();
    let prior_inv = Uuid::new_v4();
    let next_inv = Uuid::new_v4();
    let mut session = test_session(sid, PathBuf::from("/var/tmp/turns-checks"));
    session.status = SessionStatus::Completed;
    store.insert_session(&session).unwrap();
    store
        .set_session_model_invocation(sid, Some(prior_inv))
        .unwrap();

    store
        .set_daemon_setting(&continue_setting_key(sid, "bad"), "{corrupt")
        .unwrap();
    let base = || ContinueAttempt {
        ids: (sid, next_inv, Some(prior_inv)),
        expected: (None, None),
        target: (None, None),
        query: "hi".into(),
        key: None,
        message_id: None,
        answer: None,
    };
    match store.commit_continue_attempt(&ContinueAttempt {
        key: Some(("bad".into(), "fp".into())),
        ..base()
    }) {
        ContinueCommit::RolledBack(err) => {
            assert_eq!(error_code(&err), Some("continue_key_corrupt"));
        }
        _ => panic!("expected continue_key_corrupt"),
    }

    match store.commit_continue_attempt(&ContinueAttempt {
        ids: (sid, next_inv, Some(Uuid::new_v4())),
        ..base()
    }) {
        ContinueCommit::RolledBack(err) => {
            assert_eq!(error_code(&err), Some("session_turn_active"));
        }
        _ => panic!("expected binding mismatch refusal"),
    }

    assert!(matches!(
        store.commit_continue_attempt(&ContinueAttempt {
            expected: (Some("other".into()), None),
            ..base()
        }),
        ContinueCommit::RolledBack(E::Store(_))
    ));

    store
        .update_session_status(sid, SessionStatus::WaitingApproval)
        .unwrap();
    match store.commit_continue_attempt(&base()) {
        ContinueCommit::RolledBack(err) => {
            assert_eq!(error_code(&err), Some("session_turn_active"));
        }
        _ => panic!("expected non-resumable refusal"),
    }
}

fn deny_tx_ops(store: &mut Store, deny_commit: bool, deny_rollback: bool) {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization, TransactionOperation};
    store.conn.flush_prepared_statement_cache();
    store
        .conn
        .authorizer(Some(move |ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Transaction {
                operation: TransactionOperation::Unknown,
            } if deny_commit => Authorization::Deny,
            AuthAction::Transaction {
                operation: TransactionOperation::Rollback,
            } if deny_rollback => Authorization::Deny,
            _ => Authorization::Allow,
        }))
        .unwrap();
}

fn clear_authorizer(store: &mut Store) {
    use rusqlite::hooks::{AuthContext, Authorization};
    store
        .conn
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
        .unwrap();
    store.conn.flush_prepared_statement_cache();
}

fn seed_resumable(store: &Store) -> (Uuid, Uuid, Uuid) {
    let (sid, prior_inv, next_inv) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let mut session = test_session(sid, PathBuf::from("/var/tmp/turns-dual"));
    session.status = SessionStatus::Completed;
    store.insert_session(&session).unwrap();
    store
        .set_session_model_invocation(sid, Some(prior_inv))
        .unwrap();
    store.set_operator_pause(sid, OperatorPause::Hard).unwrap();
    store
        .insert_event(&make_event(sid, 1, EventType::Message))
        .unwrap();
    (sid, prior_inv, next_inv)
}

#[test]
fn dual_failure_wedged_in_memory_never_commits_or_trusts_uncommitted_reads() {
    let mut store = Store::open_in_memory().unwrap();
    let (sid, prior_inv, next_inv) = seed_resumable(&store);
    let req = ContinueAttempt {
        ids: (sid, next_inv, Some(prior_inv)),
        expected: (None, None),
        target: (None, None),
        query: "wedged-mem".into(),
        key: Some(("k-mem".into(), "fp-mem".into())),
        message_id: None,
        answer: None,
    };

    // 1. COMMIT denied AND ROLLBACK denied: !is_autocommit() stays true on :memory:.
    //    Must return Ambiguous (never Committed) and refuse all outside-T reads.
    deny_tx_ops(&mut store, true, true);
    match store.commit_continue_attempt(&req) {
        ContinueCommit::Ambiguous(E::Store(msg)) => {
            assert!(msg.contains("writer transaction still active"), "{msg}");
        }
        other => panic!(
            "expected Ambiguous on wedged :memory:, got {}",
            match other {
                ContinueCommit::Committed(_) => "Committed",
                ContinueCommit::Replayed(_) => "Replayed",
                ContinueCommit::RolledBack(_) => "RolledBack",
                ContinueCommit::Ambiguous(_) => "Ambiguous",
            }
        ),
    }
    assert!(!store.conn.is_autocommit());
    assert!(
        matches!(store.check_durable_continue_key(sid, "k-mem", "fp-mem"), Err(E::Store(m)) if m.contains("writer transaction still active"))
    );
    assert!(
        matches!(store.probe_continue_attempt_committed(&req), Err(E::Store(m)) if m.contains("writer transaction still active"))
    );

    clear_authorizer(&mut store);
    store.conn.execute_batch("ROLLBACK").unwrap();
    assert!(store.conn.is_autocommit());
    assert_eq!(
        store.session_model_invocation_id(sid).unwrap(),
        Some(prior_inv)
    );
    assert_eq!(
        store
            .check_durable_continue_key(sid, "k-mem", "fp-mem")
            .unwrap(),
        None
    );

    // 2. Partial T aborts AFTER UPDATE sessions, and ROLLBACK also fails -> must return Ambiguous.
    store
        .conn
        .execute_batch(
            "CREATE TRIGGER abort_ev_mem BEFORE INSERT ON conversation_events
             BEGIN SELECT RAISE(ABORT, 'partial_t_abort'); END;",
        )
        .unwrap();
    deny_tx_ops(&mut store, false, true);
    match store.commit_continue_attempt(&req) {
        ContinueCommit::Ambiguous(E::Store(msg)) => {
            assert!(msg.contains("writer transaction still active"), "{msg}");
        }
        _ => panic!("expected Ambiguous on partial-T rollback failure"),
    }
    assert!(!store.conn.is_autocommit());
    assert!(
        matches!(store.probe_continue_attempt_committed(&req), Err(E::Store(m)) if m.contains("writer transaction still active"))
    );
    assert!(
        matches!(store.check_durable_continue_key(sid, "k-mem", "fp-mem"), Err(E::Store(m)) if m.contains("writer transaction still active"))
    );

    clear_authorizer(&mut store);
    store
        .conn
        .execute_batch("ROLLBACK; DROP TRIGGER abort_ev_mem;")
        .unwrap();
    assert!(matches!(
        store.commit_continue_attempt(&req),
        ContinueCommit::Committed(Ok(2))
    ));
}

#[test]
fn dual_failure_on_disk_retires_poisoned_writer_and_probes_committed_state() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("seed.db")).unwrap();
    let (sid, prior_inv, next_inv) = seed_resumable(&store);
    let (sess_tx, sess_rx) = std::sync::mpsc::channel();
    let (ev_tx, ev_rx) = std::sync::mpsc::channel();
    store.observe_session_rows(
        move |rowid| {
            let _ = sess_tx.send(rowid);
        },
        move |rowid| {
            let _ = ev_tx.send(rowid);
        },
    );
    let req = ContinueAttempt {
        ids: (sid, next_inv, Some(prior_inv)),
        expected: (None, None),
        target: (None, None),
        query: "wedged-disk".into(),
        key: Some(("k-disk".into(), "fp-disk".into())),
        message_id: None,
        answer: None,
    };

    // 1. COMMIT denied AND ROLLBACK denied on disk: commit_continue_attempt retires the poisoned
    //    writer connection via open_existing_recovery, reads committed disk state (false), and
    //    returns RolledBack (never Committed) with a recovered autocommit connection.
    deny_tx_ops(&mut store, true, true);
    assert!(matches!(
        store.commit_continue_attempt(&req),
        ContinueCommit::RolledBack(_)
    ));
    assert!(
        store.conn.is_autocommit(),
        "poisoned on-disk writer must be replaced by a fresh autocommit connection"
    );
    assert_eq!(
        store.get_session(sid).unwrap().unwrap().status,
        SessionStatus::Completed
    );
    assert_eq!(
        store.session_model_invocation_id(sid).unwrap(),
        Some(prior_inv)
    );
    assert_eq!(store.get_operator_pause(sid).unwrap(), OperatorPause::Hard);
    assert_eq!(
        store
            .check_durable_continue_key(sid, "k-disk", "fp-disk")
            .unwrap(),
        None
    );
    assert!(!store.probe_continue_attempt_committed(&req).unwrap());

    // 2. Partial T fails after UPDATE sessions AND ROLLBACK fails on disk: retires poisoned writer,
    //    never mistakes uncommitted UPDATE sessions for Committed.
    store
        .conn
        .execute_batch(
            "CREATE TRIGGER abort_ev_disk BEFORE INSERT ON conversation_events
             BEGIN SELECT RAISE(ABORT, 'partial_disk_abort'); END;",
        )
        .unwrap();
    deny_tx_ops(&mut store, false, true);
    assert!(matches!(
        store.commit_continue_attempt(&req),
        ContinueCommit::RolledBack(_)
    ));
    assert!(store.conn.is_autocommit());
    assert_eq!(
        store.session_model_invocation_id(sid).unwrap(),
        Some(prior_inv)
    );
    assert_eq!(
        store
            .check_durable_continue_key(sid, "k-disk", "fp-disk")
            .unwrap(),
        None
    );

    // 3. Drain any rolled-back candidate rowids, drop the trigger, and verify the exact same key
    //    commits cleanly AND fires both live sessions + conversation_events observers.
    while sess_rx.try_recv().is_ok() {}
    while ev_rx.try_recv().is_ok() {}
    store
        .conn
        .execute_batch("DROP TRIGGER abort_ev_disk;")
        .unwrap();
    assert!(matches!(
        store.commit_continue_attempt(&req),
        ContinueCommit::Committed(Ok(2))
    ));
    let sess_rowids: Vec<i64> = std::iter::from_fn(|| sess_rx.try_recv().ok()).collect();
    let ev_rowids: Vec<i64> = std::iter::from_fn(|| ev_rx.try_recv().ok()).collect();
    assert!(
        !sess_rowids.is_empty(),
        "sessions observer must still fire after writer connection retirement"
    );
    assert!(
        !ev_rowids.is_empty(),
        "conversation_events observer must still fire after writer connection retirement"
    );
    let observed_ev = store
        .load_event_by_id(*ev_rowids.last().unwrap())
        .unwrap()
        .expect("committed event readable by observed rowid");
    assert_eq!(observed_ev.session_id, sid);
    assert_eq!(observed_ev.sequence, 2);
    assert_eq!(observed_ev.role, Some(Role::User));
    assert_eq!(observed_ev.content, "wedged-disk");
    assert_eq!(
        store.get_session(sid).unwrap().unwrap().status,
        SessionStatus::Starting
    );
    assert_eq!(store.get_operator_pause(sid).unwrap(), OperatorPause::None);
    assert_eq!(
        store
            .check_durable_continue_key(sid, "k-disk", "fp-disk")
            .unwrap(),
        Some(next_inv)
    );
}

#[test]
fn commit_continue_attempt_for_mail_marks_effect_possible_atomically_and_respects_pause() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("mail-t.db")).unwrap();
    let (sid, prior_inv, next_inv) = seed_resumable(&store);
    let msg = store
        .queue_operator_message(sid, "queued mail body", "k-mail-t")
        .unwrap();
    let claimed = store.claim_operator_message(sid).unwrap().unwrap();
    assert_eq!(claimed.id, msg.id);
    assert_eq!(claimed.state, "dispatching");

    let req = ContinueAttempt {
        ids: (sid, next_inv, Some(prior_inv)),
        expected: (None, None),
        target: (Some("claude-opus-4-6".into()), Some("high".into())),
        query: "delivered-with-header".into(),
        key: None,
        message_id: Some(msg.id),
        answer: None,
    };

    // 1. Paused session refuses mail T without clearing pause or advancing state.
    match store.commit_continue_attempt(&req) {
        ContinueCommit::RolledBack(err) => assert_eq!(error_code(&err), Some("operator_paused")),
        _ => panic!("expected paused refusal"),
    }
    assert_eq!(store.get_operator_pause(sid).unwrap(), OperatorPause::Hard);
    assert_eq!(
        store.list_operator_messages(sid).unwrap()[0].state,
        "dispatching"
    );
    assert!(!store.probe_continue_attempt_committed(&req).unwrap());

    // 2. Unpause, then abort T on conversation_events insert -> rolls back cleanly.
    store.set_operator_pause(sid, OperatorPause::None).unwrap();
    store
        .conn
        .execute_batch(
            "CREATE TRIGGER abort_mail_t BEFORE INSERT ON conversation_events
             BEGIN SELECT RAISE(ABORT, 'mail_t_rollback'); END;",
        )
        .unwrap();
    assert!(matches!(
        store.commit_continue_attempt(&req),
        ContinueCommit::RolledBack(_)
    ));
    assert_eq!(
        store.get_session(sid).unwrap().unwrap().status,
        SessionStatus::Completed
    );
    assert_eq!(
        store.session_model_invocation_id(sid).unwrap(),
        Some(prior_inv)
    );
    assert_eq!(
        store.list_operator_messages(sid).unwrap()[0].state,
        "dispatching"
    );
    assert_eq!(store.load_events(sid).unwrap().len(), 1);
    assert!(!store.probe_continue_attempt_committed(&req).unwrap());

    // 3. Dual failure on disk retires wedged writer without false commit.
    deny_tx_ops(&mut store, false, true);
    assert!(matches!(
        store.commit_continue_attempt(&req),
        ContinueCommit::RolledBack(_)
    ));
    assert!(store.conn.is_autocommit());
    assert_eq!(
        store.list_operator_messages(sid).unwrap()[0].state,
        "dispatching"
    );

    // 4. Drop trigger: T commits Starting + inv + effect_possible + attributed User event atomically.
    store
        .conn
        .execute_batch("DROP TRIGGER abort_mail_t;")
        .unwrap();
    assert!(matches!(
        store.commit_continue_attempt(&req),
        ContinueCommit::Committed(Ok(2))
    ));
    let row = store.get_session(sid).unwrap().unwrap();
    assert_eq!(row.status, SessionStatus::Starting);
    assert_eq!(row.model.as_deref(), Some("claude-opus-4-6"));
    assert_eq!(row.effort.as_deref(), Some("high"));
    assert_eq!(
        store.session_model_invocation_id(sid).unwrap(),
        Some(next_inv)
    );
    assert_eq!(
        store.list_operator_messages(sid).unwrap()[0].state,
        "effect_possible"
    );
    let events = store.load_events(sid).unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].role, Some(Role::User));
    assert_eq!(events[1].content, "queued mail body");
    assert_eq!(
        events[1]
            .metadata
            .as_deref()
            .and_then(|m| m.get("operator_message_id"))
            .and_then(|v| v.as_str()),
        Some(msg.id.to_string().as_str())
    );
    assert!(store.probe_continue_attempt_committed(&req).unwrap());

    // 5. probe_continue_attempt_committed correlates (session_id, invocation_id, effect_possible message_id):
    let probe_req = |inv, mid| ContinueAttempt {
        ids: (sid, inv, Some(prior_inv)),
        expected: (None, None),
        target: (Some("claude-opus-4-6".into()), Some("high".into())),
        query: "delivered-with-header".into(),
        key: None,
        message_id: Some(mid),
        answer: None,
    };
    // (a) Wrong invocation_id with already effect_possible message -> false.
    assert!(
        !store
            .probe_continue_attempt_committed(&probe_req(Uuid::new_v4(), msg.id))
            .unwrap()
    );

    // (b) Matching invocation_id with a claimed message still in dispatching -> false.
    let (disp_sid, disp_prior, disp_inv) = seed_resumable(&store);
    let disp_msg = store
        .queue_operator_message(disp_sid, "still dispatching msg", "k-mail-t-disp")
        .unwrap();
    let _ = store.claim_operator_message(disp_sid).unwrap().unwrap();
    store
        .conn
        .execute(
            "UPDATE sessions SET model_invocation_id = ?1 WHERE id = ?2",
            rusqlite::params![disp_inv.to_string(), disp_sid.to_string()],
        )
        .unwrap();
    let disp_probe = ContinueAttempt {
        ids: (disp_sid, disp_inv, Some(disp_prior)),
        expected: (None, None),
        target: (Some("claude-opus-4-6".into()), Some("high".into())),
        query: "delivered-with-header".into(),
        key: None,
        message_id: Some(disp_msg.id),
        answer: None,
    };
    assert!(!store.probe_continue_attempt_committed(&disp_probe).unwrap());

    // (c) Matching invocation_id with an effect_possible message belonging to another session -> false.
    let (other_sid, _, _) = seed_resumable(&store);
    let other_msg = store
        .queue_operator_message(other_sid, "other session mail", "k-mail-t-other")
        .unwrap();
    let _ = store.claim_operator_message(other_sid).unwrap().unwrap();
    store
        .mark_operator_message_effect_possible(other_msg.id)
        .unwrap();
    assert!(
        !store
            .probe_continue_attempt_committed(&probe_req(next_inv, other_msg.id))
            .unwrap()
    );
}

fn seed_waiting_question(store: &Store) -> (Uuid, Uuid, Uuid, Uuid, Value) {
    use rsi_common::types::{PendingQuestion, QuestionItem, SessionProvider};
    let sid = Uuid::new_v4();
    let prior_inv = Uuid::new_v4();
    let next_inv = Uuid::new_v4();
    let mut session = test_session(sid, PathBuf::from("/var/tmp/turns-answer"));
    session.provider = SessionProvider::Claude;
    session.status = SessionStatus::WaitingApproval;
    session.claude_session_id = Some("native-ans".into());
    store.insert_session(&session).unwrap();
    store
        .conn
        .execute(
            "UPDATE sessions SET model_invocation_id = ?1 WHERE id = ?2",
            rusqlite::params![prior_inv.to_string(), sid.to_string()],
        )
        .unwrap();
    let q = PendingQuestion {
        questions: vec![QuestionItem {
            question: "Deploy to staging?".into(),
            header: "Deploy".into(),
            options: vec![],
            multi_select: false,
        }],
    };
    let ask = ConversationEvent {
        id: 0,
        session_id: sid,
        sequence: 1,
        event_type: EventType::ToolUse,
        role: Some(Role::Assistant),
        content: String::new(),
        tool_name: Some("AskUserQuestion".into()),
        tool_input: Some(Box::new(json!(q))),
        created_at: Utc::now(),
        offload_id: None,
        tool_use_id: Some("toolu_q1".into()),
        metadata: None,
    };
    store
        .publish_pending_question_event(&ask, None, &q)
        .unwrap();
    let target = store.pending_question_target(sid).unwrap().unwrap();
    let pub_id: Uuid = target["publication_id"].as_str().unwrap().parse().unwrap();
    (sid, prior_inv, next_inv, pub_id, target)
}

#[test]
fn answer_attempt_atomic_t_clears_wait_pauses_mail_and_replays_in_disjoint_namespace() {
    let mut store = Store::open_in_memory().unwrap();
    let (sid, prior_inv, next_inv, pub_id, target) = seed_waiting_question(&store);

    // Trigger abort on User event insert rolls back everything atomically.
    store
        .conn
        .execute_batch(
            "CREATE TRIGGER abort_ans_ev BEFORE INSERT ON conversation_events
             BEGIN SELECT RAISE(ABORT, 'ans_tx_abort'); END;",
        )
        .unwrap();
    let req = ContinueAttempt {
        ids: (sid, next_inv, Some(prior_inv)),
        expected: (None, None),
        target: (Some("claude-opus-4-6".into()), Some("high".into())),
        query: "My answer to your question: Staging".into(),
        key: Some((format!("answer:{pub_id}"), "fp-staging".into())),
        message_id: None,
        answer: Some(AnswerTarget {
            publication_id: pub_id,
            expected_target: target.clone(),
        }),
    };
    assert!(matches!(
        store.commit_continue_attempt(&req),
        ContinueCommit::RolledBack(_)
    ));
    assert_eq!(
        store.get_session(sid).unwrap().unwrap().status,
        SessionStatus::WaitingApproval
    );
    assert!(store.pending_question_target(sid).unwrap().is_some());
    assert_eq!(store.get_operator_pause(sid).unwrap(), OperatorPause::None);
    assert_eq!(
        store
            .check_durable_answer_key(sid, pub_id, "fp-staging")
            .unwrap(),
        None
    );

    // Drop trigger: T commits Starting + clears wait + sets answer_hold + inserts User + Accepted.
    store
        .conn
        .execute_batch("DROP TRIGGER abort_ans_ev;")
        .unwrap();
    assert!(matches!(
        store.commit_continue_attempt(&req),
        ContinueCommit::Committed(Ok(2))
    ));
    let row = store.get_session(sid).unwrap().unwrap();
    assert_eq!(row.status, SessionStatus::Starting);
    assert!(row.pending_question.is_none());
    assert_eq!(store.pending_question_target(sid).unwrap(), None);
    assert_eq!(store.get_operator_pause(sid).unwrap(), OperatorPause::Hard);
    assert_eq!(
        store
            .check_durable_answer_key(sid, pub_id, "fp-staging")
            .unwrap(),
        Some(next_inv)
    );
    assert!(store.probe_continue_attempt_committed(&req).unwrap());

    // Public ContinueSession key `"answer:<pub_id>"` lives in a disjoint namespace.
    assert_eq!(
        store
            .check_durable_continue_key(sid, &format!("answer:{pub_id}"), "fp-staging")
            .unwrap(),
        None
    );

    // Replay returns original invocation even while Starting/Running or parked on Q2.
    let third_inv = Uuid::new_v4();
    let replay_req = ContinueAttempt {
        ids: (sid, third_inv, Some(prior_inv)),
        expected: (None, None),
        target: (Some("claude-opus-4-6".into()), Some("high".into())),
        query: "My answer to your question: Staging".into(),
        key: Some((format!("answer:{pub_id}"), "fp-staging".into())),
        message_id: None,
        answer: Some(AnswerTarget {
            publication_id: pub_id,
            expected_target: target.clone(),
        }),
    };
    assert!(matches!(
        store.commit_continue_attempt(&replay_req),
        ContinueCommit::Replayed(id) if id == next_inv
    ));

    // Changed response text for same (sid, pub_id) conflicts.
    let conflict_req = ContinueAttempt {
        key: Some((format!("answer:{pub_id}"), "fp-prod".into())),
        ..replay_req
    };
    match store.commit_continue_attempt(&conflict_req) {
        ContinueCommit::RolledBack(err) => {
            assert_eq!(error_code(&err), Some("continue_idempotency_key_conflict"));
        }
        _ => panic!("expected continue_idempotency_key_conflict"),
    }

    // Clean completion with clear_hold=true lifts answer_hold; explicit hard pause is preserved.
    store
        .settle_session_turn(sid, SessionStatus::Completed, None, true)
        .unwrap();
    assert_eq!(store.get_operator_pause(sid).unwrap(), OperatorPause::None);
    store.set_operator_pause(sid, OperatorPause::Hard).unwrap();
    store
        .settle_session_turn(sid, SessionStatus::Completed, None, true)
        .unwrap();
    assert_eq!(store.get_operator_pause(sid).unwrap(), OperatorPause::Hard);
}

#[test]
fn answer_attempt_rejects_stale_target_sql_error_and_clears_stray_question_on_continue_t() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    let mut store = Store::open_in_memory().unwrap();
    let (sid, prior_inv, next_inv, pub_id, mut wrong_target) = seed_waiting_question(&store);
    wrong_target["publication_epoch"] = json!(999);
    let stale_req = ContinueAttempt {
        ids: (sid, next_inv, Some(prior_inv)),
        expected: (None, None),
        target: (None, None),
        query: "My answer to your question: Yes".into(),
        key: Some((format!("answer:{pub_id}"), "fp-yes".into())),
        message_id: None,
        answer: Some(AnswerTarget {
            publication_id: pub_id,
            expected_target: wrong_target,
        }),
    };
    match store.commit_continue_attempt(&stale_req) {
        ContinueCommit::RolledBack(err) => {
            assert_eq!(error_code(&err), Some("question_publication_stale"));
        }
        _ => panic!("expected question_publication_stale"),
    }
    assert_eq!(
        store.get_session(sid).unwrap().unwrap().status,
        SessionStatus::WaitingApproval
    );

    // SQL read error on pending_question_publications aborts T fail-closed without clearing wait.
    let valid_target = store.pending_question_target(sid).unwrap().unwrap();
    store.conn.flush_prepared_statement_cache();
    store
        .conn
        .authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read {
                table_name: "pending_question_publications",
                ..
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }))
        .unwrap();
    let valid_req = ContinueAttempt {
        answer: Some(AnswerTarget {
            publication_id: pub_id,
            expected_target: valid_target,
        }),
        ..stale_req
    };
    assert!(matches!(
        store.commit_continue_attempt(&valid_req),
        ContinueCommit::RolledBack(E::Database(_))
    ));
    store
        .conn
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
        .unwrap();
    store.conn.flush_prepared_statement_cache();
    assert_eq!(
        store.get_session(sid).unwrap().unwrap().status,
        SessionStatus::WaitingApproval
    );
    assert!(store.pending_question_target(sid).unwrap().is_some());

    // F22: non-wait settlement atomically clears pending_question_json and publications.
    store
        .settle_session_turn(sid, SessionStatus::Failed, None, false)
        .unwrap();
    assert!(
        store
            .get_session(sid)
            .unwrap()
            .unwrap()
            .pending_question
            .is_none()
    );
    assert_eq!(store.pending_question_target(sid).unwrap(), None);
}
