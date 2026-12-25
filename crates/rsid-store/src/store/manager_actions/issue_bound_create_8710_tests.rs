#![allow(clippy::unwrap_used)]

use super::*;
use crate::store::manager_coordinator::tests::fixture;
use rsi_common::harness_manager::HarnessManagerConfigV1;
use rsi_common::harness_manager_v2::{
    AgentManagerControlRequestV2, ManagerActionV2, ManagerCapabilityV2, ManagerFenceV2,
    ManagerLaunchChoiceV2, ManagerPolicyV2,
};
use rsi_common::types::{NewIssue, SessionKind, SessionProvider, SessionStatus};

fn launch() -> ManagerLaunchChoiceV2 {
    ManagerLaunchChoiceV2 {
        provider: SessionProvider::Claude,
        model: "claude-sonnet-4-6".into(),
        effort: None,
    }
}

fn seeded() -> (Store, HarnessManagerConfigV1, tempfile::TempDir) {
    let store = Store::open_in_memory().unwrap();
    let (config, _) = fixture(
        &store,
        ManagerPolicyV2 {
            capabilities: vec![ManagerCapabilityV2::SessionCreate],
            max_created_sessions: 10,
            allowed_launches: vec![launch()],
            ..Default::default()
        },
    );
    let repo = tempfile::tempdir().unwrap();
    for args in [
        vec!["init", "--quiet"],
        vec![
            "-c",
            "user.name=Bound Create",
            "-c",
            "user.email=bound@example.test",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "fixture",
        ],
    ] {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(repo.path())
            .output()
            .unwrap();
        assert!(output.status.success());
    }
    let path = repo.path().to_str().unwrap().to_owned();
    for sql in [
        "UPDATE sessions SET working_dir=?1 WHERE project_id=?2",
        "UPDATE projects SET path=?1 WHERE id=?2",
    ] {
        store
            .conn
            .execute(sql, params![path, config.project_id.to_string()])
            .unwrap();
    }
    (store, config, repo)
}

fn new_issue(store: &Store, project: Uuid, title: &str) -> rsi_common::types::Issue {
    store
        .create_issue(&NewIssue {
            project_id: project,
            title: title.to_owned(),
            body: String::new(),
            priority: None,
            labels: Vec::new(),
            created_by_session_id: None,
            assignee: None,
            idea_id: None,
            source_event_id: None,
            source_finding_ref: None,
        })
        .unwrap()
}

fn create(
    store: &Store,
    config: &HarnessManagerConfigV1,
    key: &str,
    issue: Option<i64>,
) -> Result<rsi_common::harness_manager_v2::ManagerActionReceiptV2> {
    let policy = store
        .get_harness_manager_policy(config.project_id)?
        .unwrap();
    store.enqueue_manager_action(
        ManagerActionOriginV2::Agent {
            caller: config.manager_session_id,
        },
        AgentManagerControlRequestV2::new(
            ManagerFenceV2 {
                scope_version: config.row_version,
                policy_version: policy.row_version,
            },
            key.into(),
            ManagerActionV2::CreateSession {
                required_mcp_connectors: None,
                build_free: false,
                evidence_only: None,
                issue,
                parent_id: config.epic_ids[0],
                kind: SessionKind::Task,
                query: "Implement the Issue.".into(),
                launch: launch(),
                sandbox_source: None,
            },
        ),
    )
}

fn start_worker(store: &Store, config: &HarnessManagerConfigV1, operation: Uuid) -> Uuid {
    let mut worker = crate::test_support::make_test_session();
    worker.project_id = Some(config.project_id);
    worker.status = SessionStatus::Running;
    store.insert_session(&worker).unwrap();
    store
        .conn
        .execute(
            "UPDATE harness_manager_v2_operations SET state='succeeded', target_session_id=?2 WHERE id=?1",
            params![operation.to_string(), worker.id.to_string()],
        )
        .unwrap();
    worker.id
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn a_create_session_naming_an_issue_binds_its_worker_to_that_issue_8710() {
    let (store, config, _repo) = seeded();
    let issue = new_issue(&store, config.project_id, "bound by create_session");
    let receipt = create(&store, &config, "bound", Some(issue.display_number)).unwrap();
    let binding = store
        .manager_action_issue_binding(receipt.operation_id)
        .unwrap()
        .unwrap();
    assert_eq!(binding.issue_id, issue.id);
    assert_eq!(binding.display_number, issue.display_number);
    assert_eq!(binding.review_of, None);
    let replay = create(&store, &config, "bound", Some(issue.display_number)).unwrap();
    assert_eq!(replay.operation_id, receipt.operation_id);
    let worker = start_worker(&store, &config, receipt.operation_id);
    assert_eq!(
        Store::live_issue_binding_for_worker_on(&store.conn, worker).unwrap(),
        Some((config.project_id, issue.id, receipt.operation_id))
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn a_create_session_without_an_issue_stays_unbound_8710() {
    let (store, config, _repo) = seeded();
    let _ = new_issue(&store, config.project_id, "not named");
    let receipt = create(&store, &config, "plain", None).unwrap();
    assert!(
        store
            .manager_action_issue_binding(receipt.operation_id)
            .unwrap()
            .is_none()
    );
    let worker = start_worker(&store, &config, receipt.operation_id);
    assert_eq!(
        Store::live_issue_binding_for_worker_on(&store.conn, worker).unwrap(),
        None
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn a_create_session_naming_an_unavailable_issue_is_refused_8710() {
    let (store, config, _repo) = seeded();
    let archived = new_issue(&store, config.project_id, "archived");
    store
        .conn
        .execute(
            "UPDATE issues SET archived_at=?2 WHERE id=?1",
            params![archived.id.to_string(), now()],
        )
        .unwrap();
    for (key, number) in [("missing", 9_999), ("archived", archived.display_number)] {
        let error = create(&store, &config, key, Some(number)).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("manager_issue_worker_issue_unavailable"),
            "{error}"
        );
    }
    let invalid = ManagerActionV2::CreateSession {
        required_mcp_connectors: None,
        build_free: false,
        evidence_only: None,
        issue: Some(0),
        parent_id: config.epic_ids[0],
        kind: SessionKind::Task,
        query: "x".into(),
        launch: launch(),
        sandbox_source: None,
    };
    assert_eq!(invalid.validate(), Err("manager_v2_invalid_action"));
}
