use super::*;
use crate::store::manager_actions::OperatorPause;
use crate::store::tests::make_test_session;
use rsi_common::types::SessionStatus;

#[test]
fn replay_lookup_precedes_session_eligibility_and_conflicts_on_changed_content_part7() {
    let mut store = Store::open_in_memory().unwrap();
    let mut session = make_test_session();
    session.status = SessionStatus::Running;
    let sid = session.id;
    store.insert_session(&session).unwrap();

    let orig = store
        .queue_operator_message(sid, "original body", "k-part7-replay")
        .unwrap();
    let edited = store.edit_operator_message(orig.id, "edited body").unwrap();
    assert_eq!(edited.content, "edited body");
    assert_eq!(edited.original_content, "original body");

    // Archive and delete the session: replay still returns existing row without error or reset.
    for status in [SessionStatus::Archived, SessionStatus::Deleted] {
        store.update_session_status(sid, status).unwrap();
        let found = store
            .replay_operator_message(sid, "original body", "k-part7-replay")
            .unwrap()
            .expect("replay receipt");
        assert_eq!(found.id, orig.id);
        assert_eq!(found.content, "edited body");
        assert_eq!(found.state, "queued");

        let err = store
            .replay_operator_message(sid, "different body", "k-part7-replay")
            .unwrap_err();
        match err {
            DaemonError::StructuredRpc { rpc_code, data, .. } => {
                assert_eq!(rpc_code, rsi_common::rpc::INVALID_PARAMS);
                assert_eq!(data["code"], "operator_message_idempotency_conflict");
            }
            other => panic!("expected structured conflict error, got {other:?}"),
        }
    }
}

#[test]
fn mark_operator_message_uncertain_never_requeues_dispatching_part7() {
    let mut store = Store::open_in_memory().unwrap();
    let mut session = make_test_session();
    session.status = SessionStatus::Completed;
    let sid = session.id;
    store.insert_session(&session).unwrap();

    let msg = store
        .queue_operator_message(sid, "dup mail", "k-part7-dup")
        .unwrap();
    let claimed = store.claim_operator_message(sid).unwrap().unwrap();
    assert_eq!(claimed.id, msg.id);
    assert_eq!(claimed.state, "dispatching");

    store.mark_operator_message_uncertain(msg.id).unwrap();
    let rows = store.list_operator_messages(sid).unwrap();
    assert_eq!(rows[0].state, "uncertain");
    assert!(store.claim_operator_message(sid).unwrap().is_none());
}

#[test]
fn next_terminal_operator_message_session_skips_paused_sessions_part7() {
    let mut store = Store::open_in_memory().unwrap();
    for i in 0..20 {
        let mut paused = make_test_session();
        paused.status = SessionStatus::Completed;
        let pid = paused.id;
        store.insert_session(&paused).unwrap();
        store
            .queue_operator_message(pid, &format!("paused-{i}"), &format!("k-p-{i}"))
            .unwrap();
        store.set_operator_pause(pid, OperatorPause::Hard).unwrap();
    }
    let mut playable = make_test_session();
    playable.status = SessionStatus::Completed;
    let playable_id = playable.id;
    store.insert_session(&playable).unwrap();
    store
        .queue_operator_message(playable_id, "playable-21", "k-playable-21")
        .unwrap();

    assert_eq!(
        store
            .next_terminal_operator_message_session_excluding(&[])
            .unwrap(),
        Some(playable_id)
    );
}

#[test]
fn settle_session_and_operator_message_is_atomic_part7() {
    let mut store = Store::open_in_memory().unwrap();
    let mut session = make_test_session();
    session.status = SessionStatus::Running;
    let sid = session.id;
    store.insert_session(&session).unwrap();

    let msg = store
        .queue_operator_message(sid, "atomic settle", "k-atomic")
        .unwrap();
    let _ = store.claim_operator_message(sid).unwrap().unwrap();
    store.mark_operator_message_effect_possible(msg.id).unwrap();

    // Failing the status update rolls back operator_message delivery too.
    store
        .conn
        .execute_batch(
            "CREATE TRIGGER deny_complete BEFORE UPDATE OF status ON sessions
             WHEN NEW.status = 'Completed'
             BEGIN SELECT RAISE(ABORT, 'denied'); END;",
        )
        .unwrap();
    assert!(
        store
            .settle_session_and_operator_message(
                sid,
                SessionStatus::Completed,
                Some((msg.id, true))
            )
            .is_err()
    );
    assert_eq!(
        store.get_session(sid).unwrap().unwrap().status,
        SessionStatus::Running
    );
    assert_eq!(
        store.list_operator_messages(sid).unwrap()[0].state,
        "effect_possible"
    );

    store
        .conn
        .execute_batch("DROP TRIGGER deny_complete;")
        .unwrap();

    // Failing the second write (operator_messages update) rolls back the first write (sessions.status) too!
    store
        .conn
        .execute_batch(
            "CREATE TRIGGER deny_msg_deliver BEFORE UPDATE OF state ON operator_messages
             WHEN NEW.state = 'delivered'
             BEGIN SELECT RAISE(ABORT, 'msg_denied'); END;",
        )
        .unwrap();
    assert!(
        store
            .settle_session_and_operator_message(
                sid,
                SessionStatus::Completed,
                Some((msg.id, true))
            )
            .is_err()
    );
    assert_eq!(
        store.get_session(sid).unwrap().unwrap().status,
        SessionStatus::Running,
        "first write (sessions.status) must roll back when operator_messages update fails"
    );
    assert_eq!(
        store.list_operator_messages(sid).unwrap()[0].state,
        "effect_possible"
    );
    store
        .conn
        .execute_batch("DROP TRIGGER deny_msg_deliver;")
        .unwrap();

    store
        .settle_session_and_operator_message(sid, SessionStatus::Completed, Some((msg.id, true)))
        .unwrap();
    assert_eq!(
        store.get_session(sid).unwrap().unwrap().status,
        SessionStatus::Completed
    );
    let rows = store.list_operator_messages(sid).unwrap();
    assert_eq!(rows[0].state, "delivered");
    assert!(rows[0].delivered_at.is_some());
}
