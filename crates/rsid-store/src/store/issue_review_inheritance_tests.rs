#![allow(clippy::unwrap_used)]

use super::*;
use crate::test_support::test_session;
use rsi_common::harness_manager::HarnessManagerConfigV1;
use rsi_common::harness_manager_v2::{
    ManagerActionStateV2, ManagerActionV2, ManagerLaunchChoiceV2,
};
use rsi_common::types::{SessionKind, SessionProvider};
use std::path::PathBuf;

const NOW: &str = "2026-12-08T14:05:21.745310903Z";

fn session(store: &Store, continued_from: Option<Uuid>) -> Uuid {
    let id = Uuid::new_v4();
    let mut row = test_session(id, PathBuf::from("/tmp/inherit"));
    row.continued_from = continued_from;
    store.insert_session(&row).unwrap();
    id
}

fn new_issue(creator: Option<Uuid>, title: &str, labels: &[&str]) -> NewIssue {
    NewIssue {
        project_id: crate::store::d04_test_project_id(),
        title: title.into(),
        body: "body".into(),
        labels: labels.iter().map(|label| (*label).to_owned()).collect(),
        priority: Some(2),
        created_by_session_id: creator,
        assignee: None,
        idea_id: None,
        source_event_id: None,
        source_finding_ref: None,
    }
}

fn source(store: &Store, title: &str, labels: &[&str]) -> Issue {
    store.create_issue(&new_issue(None, title, labels)).unwrap()
}

fn file(
    store: &Store,
    caller: Uuid,
    key: &str,
    labels: &[&str],
    source_issue: Option<u32>,
) -> IdempotentIssueCreate {
    store
        .create_agent_issue_with_kaizen_intake(
            caller,
            Uuid::new_v5(&caller, key.as_bytes()),
            &new_issue(Some(caller), key, labels),
            key,
            false,
            &[],
            source_issue,
        )
        .unwrap()
}

fn node_of(store: &Store, session: Uuid, issue: &Issue) {
    let execution = Uuid::new_v4().to_string();
    let input = serde_json::json!({"issue": {
        "display_number": issue.display_number,
        "project_id": issue.project_id,
    }});
    store
        .conn
        .execute(
            "INSERT INTO topology_executions (id,topology_name_snapshot,workflow_id,definition_json,definition_digest,project_id,requested_by_kind,repo_root,base_commit,custody_plan_json,status,input_json,created_at,updated_at)
             VALUES (?1,'issue-pipeline','wf','{}','d',?2,'manager','/tmp/repo','0000000000000000000000000000000000000000','{}','running',?3,?4,?4)",
            params![execution, issue.project_id.to_string(), input.to_string(), NOW],
        )
        .unwrap();
    store
        .conn
        .execute(
            "INSERT INTO topology_node_attempts (id,execution_id,node_id,iteration,attempt_no,node_kind,status,dedup_key,session_id,input_json,created_at,updated_at)
             VALUES (?1,?2,'implement',0,1,'session','running',?1,?3,'{}',?4,?4)",
            params![Uuid::new_v4().to_string(), execution, session.to_string(), NOW],
        )
        .unwrap();
}

fn launched_for(store: &Store, worker: Uuid, binding: serde_json::Value) {
    let manager = session(store, None);
    let config = HarnessManagerConfigV1 {
        project_id: crate::store::d04_test_project_id(),
        manager_session_id: manager,
        current_session_id: Some(manager),
        epic_ids: vec![],
        scope_mode: Default::default(),
        selected_epic_ids: None,
        group_ids: vec![],
        row_version: 1,
        updated_at: Utc::now(),
    };
    let operation = store
        .seed_manager_action_with_context_for_test(
            &config,
            ManagerActionV2::CreateSession {
                required_mcp_connectors: None,
                build_free: false,
                evidence_only: None,
                issue: None,
                parent_id: manager,
                kind: SessionKind::Task,
                query: "bound work".into(),
                sandbox_source: None,
                launch: ManagerLaunchChoiceV2 {
                    provider: SessionProvider::Codex,
                    model: "fixture".into(),
                    effort: None,
                },
            },
            ManagerActionStateV2::Succeeded,
            Some(worker),
            manager,
        )
        .unwrap();
    store
        .conn
        .execute(
            "UPDATE harness_manager_v2_operations SET payload_json=json_set(payload_json,'$.issue_binding',json(?2)) WHERE id=?1",
            params![operation.to_string(), binding.to_string()],
        )
        .unwrap();
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_topology_node_and_its_rotation_successor_file_with_the_source_review_labels_8695() {
    let store = Store::open_in_memory().unwrap();
    let parent = source(
        &store,
        "parent",
        &[" Review:Required ", "bug", "dispatch:manual"],
    );
    let node = session(&store, None);
    node_of(&store, node, &parent);
    let successor = session(&store, Some(node));
    for (caller, key) in [(node, "child"), (successor, "successor child")] {
        let filed = file(&store, caller, key, &["bug"], None);
        assert_eq!(filed.issue.labels, ["bug", "review:required"], "{key}");
        let stored = store.get_issue(filed.issue.id).unwrap().unwrap();
        assert_eq!(stored.labels, ["bug", "review:required"], "{key}");
    }
    let bystander = session(&store, None);
    assert_eq!(
        file(&store, bystander, "unbound", &["bug"], None)
            .issue
            .labels,
        ["bug"]
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_launched_worker_inherits_from_its_issue_and_the_issue_it_reviews_8695() {
    let store = Store::open_in_memory().unwrap();
    let parent = source(&store, "parent", &["migration", "Security"]);
    let review = source(&store, "review of parent", &["gate-tooling"]);
    let worker = session(&store, None);
    launched_for(&store, worker, serde_json::json!({"issue_id": parent.id}));
    assert_eq!(
        file(&store, worker, "child", &["SECURITY"], None)
            .issue
            .labels,
        ["SECURITY", "migration"]
    );
    let reviewer = session(&store, None);
    launched_for(
        &store,
        reviewer,
        serde_json::json!({"issue_id": review.id, "review_of": parent.display_number}),
    );
    assert_eq!(
        file(&store, reviewer, "finding", &[], None).issue.labels,
        ["gate-tooling", "security", "migration"]
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_named_source_issue_is_inherited_and_a_retry_keeps_the_created_labels_8695() {
    let store = Store::open_in_memory().unwrap();
    let parent = source(&store, "parent", &["credentials"]);
    let caller = session(&store, None);
    let number = u32::try_from(parent.display_number).unwrap();
    let ordinary = file(&store, caller, "ordinary", &[], Some(number));
    let kaizen = file(&store, caller, "kaizen cause", &["kaizen"], Some(number));
    assert_eq!(ordinary.issue.labels, ["credentials"]);
    assert_eq!(kaizen.issue.labels, ["kaizen", "credentials"]);
    store
        .conn
        .execute(
            "UPDATE issues SET labels='[\"security\"]' WHERE id=?1",
            params![parent.id.to_string()],
        )
        .unwrap();
    for (key, labels, first) in [
        ("ordinary", &[][..], &ordinary),
        ("kaizen cause", &["kaizen"][..], &kaizen),
    ] {
        let retried = file(&store, caller, key, labels, Some(number));
        assert!(retried.deduplicated && retried.create_fields_match, "{key}");
        assert_eq!(retried.issue.id, first.issue.id, "{key}");
        assert_eq!(retried.issue.labels, first.issue.labels, "{key}");
    }
}
