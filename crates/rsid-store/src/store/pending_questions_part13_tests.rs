use super::*;
use crate::store::manager_actions::OperatorPause;
use rsi_common::types::{QuestionItem, Role, Session, SessionProvider, SessionStatus};
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

fn make_session(store: &Store, status: SessionStatus) -> Session {
    let mut session = crate::test_support::test_session(
        Uuid::new_v4(),
        std::path::PathBuf::from("/var/tmp/question-p13"),
    );
    session.provider = SessionProvider::Claude;
    session.status = status;
    session.claude_session_id = Some("native-p13".into());
    store.insert_session(&session).unwrap();
    session
}

fn sample_question() -> PendingQuestion {
    PendingQuestion {
        questions: vec![QuestionItem {
            question: "Proceed with staging?".into(),
            header: "Target".into(),
            options: vec![],
            multi_select: false,
        }],
    }
}

fn ask_event(session_id: Uuid, sequence: i32, tool_id: &str) -> ConversationEvent {
    ConversationEvent {
        id: 0,
        session_id,
        sequence,
        event_type: EventType::ToolUse,
        role: Some(Role::Assistant),
        created_at: Utc::now(),
        content: String::new(),
        tool_name: Some("AskUserQuestion".into()),
        tool_input: Some(Box::new(json!(sample_question()))),
        offload_id: None,
        tool_use_id: Some(tool_id.into()),
        metadata: None,
    }
}

fn user_event(session_id: Uuid, sequence: i32, content: &str) -> ConversationEvent {
    ConversationEvent {
        id: 0,
        session_id,
        sequence,
        event_type: EventType::Message,
        role: Some(Role::User),
        created_at: Utc::now(),
        content: content.into(),
        tool_name: None,
        tool_input: None,
        offload_id: None,
        tool_use_id: None,
        metadata: None,
    }
}

fn deny_publications_read(store: &mut Store) {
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
}

fn clear_authorizer(store: &mut Store) {
    store
        .conn
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
        .unwrap();
    store.conn.flush_prepared_statement_cache();
}

fn insert_raw_user_event(store: &Store, session_id: Uuid, sequence: i32, content: &str) {
    store
        .conn
        .execute(
            "INSERT INTO conversation_events (session_id,sequence,event_type,role,content,created_at)
             VALUES (?1,?2,'Message','User',?3,?4)",
            params![session_id.to_string(), sequence, content, Utc::now().to_rfc3339()],
        )
        .unwrap();
}

#[test]
fn f22_insert_user_event_clears_durable_wait_atomically() {
    let store = Store::open_in_memory().unwrap();
    // 1. Parked WaitingApproval: superseding Role::User immediately clears pending_question_json,
    // retires publication to 'cleared', and settles WaitingApproval -> Completed atomically.
    let sid = make_session(&store, SessionStatus::WaitingApproval).id;
    store
        .publish_pending_question_event(&ask_event(sid, 2, "ask-parked"), None, &sample_question())
        .unwrap();
    // Earlier-sequence backfill (< question sequence 2) does NOT clear the newer question.
    store
        .insert_event(&user_event(sid, 1, "backfill before question"))
        .unwrap();
    assert!(store.pending_question_target(sid).unwrap().is_some());
    assert_eq!(
        store.get_session(sid).unwrap().unwrap().status,
        SessionStatus::WaitingApproval
    );

    // Superseding Role::User at sequence >= question sequence clears wait atomically.
    store
        .insert_event(&user_event(sid, 3, "superseding user"))
        .unwrap();
    let row = store.get_session(sid).unwrap().unwrap();
    assert_eq!(row.status, SessionStatus::Completed);
    assert!(row.pending_question.is_none());
    assert_eq!(store.pending_question_target(sid).unwrap(), None);
    let pub_state: String = store
        .conn
        .query_row(
            "SELECT state FROM pending_question_publications WHERE session_id=?1",
            [sid.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(pub_state, "cleared");

    // 2. Active Running turn: superseding Role::User clears pending_question_json & publication
    // immediately inside the event tx while preserving Running status.
    let sid_run = make_session(&store, SessionStatus::Running).id;
    store
        .publish_pending_question_event(&ask_event(sid_run, 1, "ask-mid"), None, &sample_question())
        .unwrap();
    store
        .insert_event(&user_event(sid_run, 2, "mid-turn user"))
        .unwrap();
    let run_row = store.get_session(sid_run).unwrap().unwrap();
    assert_eq!(run_row.status, SessionStatus::Running);
    assert!(run_row.pending_question.is_none());
    assert_eq!(store.pending_question_target(sid_run).unwrap(), None);
}

#[test]
fn nul_tool_use_id_stays_unresolved_and_unanswerable() {
    let store = Store::open_in_memory().unwrap();
    let sid = make_session(&store, SessionStatus::WaitingApproval).id;
    store
        .publish_pending_question_event(&ask_event(sid, 1, "ask\0nul"), None, &sample_question())
        .unwrap();
    let err = store.pending_question_target(sid).unwrap_err();
    assert!(is_unanswerable_question_error(&err), "{err}");
    assert!(!store.has_bound_pending_question_strict(sid).unwrap());
}

#[test]
fn read_projection_exposes_publication_only_for_bound_waiting_and_propagates_sql_error() {
    let mut store = Store::open_in_memory().unwrap();
    let sid = make_session(&store, SessionStatus::Running).id;
    store
        .publish_pending_question_event(&ask_event(sid, 1, "ask-1"), None, &sample_question())
        .unwrap();
    let target = store.pending_question_target(sid).unwrap().unwrap();
    let pub_id: Uuid = target["publication_id"].as_str().unwrap().parse().unwrap();

    // Non-WaitingApproval hides pending_question and publication_id.
    let mut running = store.get_session(sid).unwrap().unwrap();
    assert!(running.pending_question.is_some());
    assert_eq!(
        store
            .pending_question_publication_id_for_read(&mut running)
            .unwrap(),
        None
    );
    assert!(running.pending_question.is_none());

    // Bound WaitingApproval exposes both atomically.
    store
        .update_session_status(sid, SessionStatus::WaitingApproval)
        .unwrap();
    let mut waiting = store.get_session(sid).unwrap().unwrap();
    assert_eq!(
        store
            .pending_question_publication_id_for_read(&mut waiting)
            .unwrap(),
        Some(pub_id)
    );
    assert_eq!(waiting.pending_question, Some(sample_question()));

    // SQL read error propagates fail-closed instead of hiding a live wait.
    deny_publications_read(&mut store);
    let mut waiting_err = store.get_session(sid).unwrap().unwrap();
    assert!(
        store
            .pending_question_publication_id_for_read(&mut waiting_err)
            .is_err()
    );
    assert!(store.has_bound_pending_question_strict(sid).is_err());
    clear_authorizer(&mut store);

    // Legacy/raw-SQL stranded User event makes it stale -> read hides both.
    insert_raw_user_event(&store, sid, 2, "later user");
    let mut stale = store.get_session(sid).unwrap().unwrap();
    assert_eq!(
        store
            .pending_question_publication_id_for_read(&mut stale)
            .unwrap(),
        None
    );
    assert!(stale.pending_question.is_none());
}

#[test]
fn f22_clear_stale_unanswerable_question_is_atomic_and_respects_sql_errors() {
    let mut store = Store::open_in_memory().unwrap();
    let sid = make_session(&store, SessionStatus::WaitingApproval).id;
    store
        .publish_pending_question_event(&ask_event(sid, 1, "ask-f22"), None, &sample_question())
        .unwrap();

    // Valid bound wait is untouched.
    assert!(
        !store
            .clear_stale_pending_question_if_unanswerable(sid)
            .unwrap()
    );
    assert!(store.pending_question_target(sid).unwrap().is_some());

    // SQL error aborts fail-closed without clearing.
    deny_publications_read(&mut store);
    assert!(
        store
            .clear_stale_pending_question_if_unanswerable(sid)
            .is_err()
    );
    clear_authorizer(&mut store);
    assert!(store.pending_question_target(sid).unwrap().is_some());

    // Legacy/raw-SQL User event supersedes question -> F22 heals atomically + emits visible notice.
    insert_raw_user_event(&store, sid, 2, "superseded");
    assert!(
        store
            .clear_stale_pending_question_if_unanswerable(sid)
            .unwrap()
    );
    let row = store.get_session(sid).unwrap().unwrap();
    assert_eq!(row.status, SessionStatus::Completed);
    assert!(row.pending_question.is_none());
    assert_eq!(store.pending_question_target(sid).unwrap(), None);
    let events = store.load_events(sid).unwrap();
    assert!(
        events.iter().any(|e| {
            e.event_type == EventType::System
                && e.content
                    .contains("cleared stale unanswerable pending question")
        }),
        "expected visible F22 system notice: {events:#?}"
    );
}

#[test]
fn interrupt_waiting_approval_checks_custody_and_clears_wait_atomically() {
    let store = Store::open_in_memory().unwrap();
    let sid = make_session(&store, SessionStatus::WaitingApproval).id;
    store
        .publish_pending_question_event(&ask_event(sid, 1, "ask-int"), None, &sample_question())
        .unwrap();

    // Active model_invocation blocks parked interrupt fail-closed.
    let inv = Uuid::new_v4();
    store
        .conn
        .execute(
            "INSERT INTO model_invocations
             (id,purpose,invocation_kind,foreground,paid_risk,admission_status,status,
              provider,model,trigger_source,session_id,policy_snapshot_json,usage_confidence,created_at)
             VALUES(?1,'session.continue.resume','session_lifecycle','foreground','paid_capable',
             'admitted','running','Claude','claude-opus-4-6','test',?2,'{}','unavailable',?3)",
            params![inv.to_string(), sid.to_string(), Utc::now().to_rfc3339()],
        )
        .unwrap();
    let err = store
        .interrupt_waiting_approval(sid, OperatorPause::Hard)
        .unwrap_err();
    match err {
        DaemonError::StructuredRpc { data, .. } => {
            assert_eq!(data["code"], "provider_stop_unconfirmed");
        }
        other => panic!("expected provider_stop_unconfirmed, got {other:?}"),
    }
    assert_eq!(
        store.get_session(sid).unwrap().unwrap().status,
        SessionStatus::WaitingApproval
    );

    // Once invocation closes, parked interrupt atomically pauses + clears + settles Interrupted.
    store
        .conn
        .execute(
            "UPDATE model_invocations SET status='completed' WHERE id=?1",
            [inv.to_string()],
        )
        .unwrap();
    assert!(
        store
            .interrupt_waiting_approval(sid, OperatorPause::Hard)
            .unwrap()
    );
    let row = store.get_session(sid).unwrap().unwrap();
    assert_eq!(row.status, SessionStatus::Interrupted);
    assert_eq!(row.stop_reason.as_deref(), Some("operator_interrupted"));
    assert!(row.pending_question.is_none());
    assert_eq!(store.pending_question_target(sid).unwrap(), None);
    assert_eq!(store.get_operator_pause(sid).unwrap(), OperatorPause::Hard);

    // Repeating on non-WaitingApproval is a no-op false.
    assert!(
        !store
            .interrupt_waiting_approval(sid, OperatorPause::Hard)
            .unwrap()
    );
}
