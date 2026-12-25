#![allow(clippy::unwrap_used)]

use super::*;
use rsi_common::types::{IssueActorKindV1, IssueEventPageRequestV1, IssueEventV1};

fn issue(store: &Store) -> Issue {
    store
        .create_issue(&NewIssue {
            project_id: crate::store::d04_test_project_id(),
            title: "andon: x repeated 3× across 2 sessions".into(),
            body: "body".into(),
            labels: Vec::new(),
            priority: Some(2),
            created_by_session_id: None,
            assignee: None,
            idea_id: None,
            source_event_id: None,
            source_finding_ref: None,
        })
        .unwrap()
}

fn events(store: &Store, id: Uuid) -> Vec<IssueEventV1> {
    store
        .list_issue_events_v1(&IssueEventPageRequestV1 {
            project_id: None,
            issue_id: id,
            after_sequence: 0,
            limit: None,
        })
        .unwrap()
        .events
}

fn body(text: &str) -> IssueUpdate {
    IssueUpdate {
        body: Some(text.into()),
        ..IssueUpdate::default()
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn system_forms_record_system_and_operator_forms_keep_operator_9003() {
    let store = Store::open_in_memory().unwrap();
    let created = issue(&store);
    store.update_issue(created.id, &body("hand")).unwrap();
    store
        .update_issue_as_system(created.id, &body("auto"), "rsi:andon:test-edit")
        .unwrap();
    store
        .update_issue_status_as_system(created.id, IssueStatus::Closed, "rsi:andon:test-close")
        .unwrap();
    store
        .update_issue_status(created.id, IssueStatus::Open)
        .unwrap();

    let kinds: Vec<(IssueActorKindV1, Option<String>)> = events(&store, created.id)
        .into_iter()
        .skip(1)
        .map(|event| (event.actor_kind, event.actor_label))
        .collect();
    assert_eq!(
        kinds,
        vec![
            (
                IssueActorKindV1::Operator,
                Some("rsi:Store::update_issue".to_string())
            ),
            (
                IssueActorKindV1::System,
                Some("rsi:andon:test-edit".to_string())
            ),
            (
                IssueActorKindV1::System,
                Some("rsi:andon:test-close".to_string())
            ),
            (
                IssueActorKindV1::Operator,
                Some("rsi:UpdateIssueStatus".to_string())
            ),
        ]
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn home_project_create_issue_refusal_pins_route_message_8726() {
    let store = Store::open_in_memory().unwrap();
    let home = tempfile::tempdir().unwrap();
    store.ensure_home_project(home.path()).unwrap();
    let error = store
        .create_issue(&NewIssue {
            project_id: rsi_common::types::Project::HOME_ID,
            title: "cross-project request".into(),
            body: String::new(),
            labels: Vec::new(),
            priority: None,
            created_by_session_id: None,
            assignee: None,
            idea_id: None,
            source_event_id: None,
            source_finding_ref: None,
        })
        .unwrap_err();
    let DaemonError::InvalidParam(message) = error else {
        panic!("expected InvalidParam, got {error:?}");
    };
    assert_eq!(
        message,
        rsi_common::types::Project::HOME_ISSUE_REFUSED_MESSAGE
    );
    assert!(message.starts_with(rsi_common::types::Project::HOME_ISSUE_REFUSED));
}
