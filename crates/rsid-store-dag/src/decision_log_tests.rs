use super::*;
use rsi_common::decision::{DecisionBand, DecisionMode, DuplicateAnswer, DuplicateState};
use rsi_common::decision_report::DecisionAction;
use rsi_common::external_report::Redactions;
use rsi_common::types::{IssueStatus, NewIssue, SessionKind};
use rsid_store::test_support::test_session;
use std::path::PathBuf;

fn setup() -> (Store, Uuid) {
    let store = Store::open_in_memory().unwrap();
    let mut ids = Vec::new();
    for kind in [SessionKind::Group, SessionKind::Epic, SessionKind::Task] {
        let id = Uuid::new_v4();
        let mut session = test_session(id, PathBuf::from("/tmp/decision"));
        session.session_kind = kind;
        session.parent_id = ids.last().copied();
        store.insert_session(&session).unwrap();
        ids.push(id);
    }
    store.set_lead_session(ids[1], Some(ids[2])).unwrap();
    (store, ids[2])
}

fn filing(caller: Uuid, title: &str) -> NewIssue {
    NewIssue {
        project_id: rsid_store::store::d04_test_project_id(),
        title: title.into(),
        body: "[observed] the report".into(),
        labels: vec!["bug".into()],
        priority: Some(3),
        created_by_session_id: Some(caller),
        assignee: None,
        idea_id: None,
        source_event_id: None,
        source_finding_ref: None,
    }
}

#[test]
fn a_decision_is_logged_once_answered_once_and_labelled_by_the_later_outcome() {
    let (store, caller) = setup();
    let project = rsid_store::store::d04_test_project_id();
    let older = store.create_issue(&filing(caller, "queue stalls")).unwrap();
    let filed = store
        .create_issue(&filing(caller, "queue stall again"))
        .unwrap();
    let candidates = store.decision_candidates(project).unwrap();
    assert_eq!(
        candidates.iter().map(|c| c.number).collect::<Vec<_>>(),
        [filed.display_number, older.display_number]
    );
    let state = DuplicateState::build(
        &filed.title,
        &filed.body,
        &filed.labels,
        &[(
            older.display_number,
            older.title.clone(),
            older.body.clone(),
        )],
        &Redactions::default(),
    );
    let new = NewDecision {
        kind: "issue_duplicate_at_filing",
        project_id: project,
        subject_key: "filing-1",
        state: &state,
        mode: DecisionMode::Shadow,
        holdout: false,
        action: DecisionAction::Filed,
        action_issue_id: filed.id,
    };
    let id = store.record_decision(&new).unwrap().unwrap();
    assert_eq!(store.record_decision(&new).unwrap(), None);
    let answer = DuplicateAnswer {
        choice: Some(older.display_number),
        confidence: 0.97,
    };
    let write = |answer| DecisionAnswerWrite {
        model: "m",
        endpoint: "http://127.0.0.1:1/d",
        answer,
        band: Some(DecisionBand::Attach),
        latency_ms: Some(120),
        input_tokens: Some(400),
        cost_usd: Some(0.00002),
    };
    store
        .record_decision_answer(id, &write(Ok(&answer)))
        .unwrap();
    store
        .record_decision_answer(id, &write(Err("timeout")))
        .unwrap();
    store
        .agent_update_issue_status(
            caller,
            &rsi_common::rpc::AgentUpdateIssueStatusRequestV1 {
                note: Some(format!("Duplicate of #{}", older.display_number)),
                include_issue: false,
                project_id: None,
                issue_id: Some(filed.id),
                display_number: None,
                status: IssueStatus::Cancelled,
                expected_row_version: filed.row_version,
                idempotency_key: "close-duplicate".into(),
            },
        )
        .unwrap();
    let query = DecisionQuery {
        kind: "issue_duplicate_at_filing",
        since: None,
        until: None,
        limit: 10,
        answered_only: true,
        with_state: true,
    };
    assert_eq!(store.refresh_decision_outcomes(query.kind).unwrap(), 1);
    assert_eq!(store.refresh_decision_outcomes(query.kind).unwrap(), 0);
    let rows = store.decision_rows(&query).unwrap();
    assert_eq!(rows.len(), 1);
    let DecisionRow {
        record,
        state: logged,
        ..
    } = &rows[0];
    assert_eq!(logged.as_ref(), Some(&state));
    assert_eq!(record.answer.as_ref(), Some(&answer));
    assert_eq!(record.failure, None);
    assert_eq!(record.candidates, [older.display_number]);
    assert_eq!(record.action_issue, Some(filed.display_number));
    assert_eq!(record.truth(), Some(Some(older.display_number)));
    assert!(
        store.conn.execute("DELETE FROM decision_log", []).is_err(),
        "decision rows are never deleted"
    );
}
