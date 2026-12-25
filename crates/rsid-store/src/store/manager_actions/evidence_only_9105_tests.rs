#![allow(clippy::unwrap_used)]

use super::*;
use crate::store::manager_coordinator::tests::fixture;
use rsi_common::bench_profile::EvidenceOnly;
use rsi_common::harness_manager::HarnessManagerConfigV1;
use rsi_common::harness_manager_v2::{
    AgentManagerControlRequestV2, ManagerActionV2, ManagerCapabilityV2, ManagerFenceV2,
    ManagerLaunchChoiceV2, ManagerPolicyV2, ManagerSandboxSourceV1,
};
use rsi_common::types::{SessionKind, SessionProvider};

fn allowed() -> ManagerLaunchChoiceV2 {
    ManagerLaunchChoiceV2 {
        provider: SessionProvider::OpenRouter,
        model: "m".into(),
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
            allowed_launches: vec![allowed()],
            ..Default::default()
        },
    );
    let repo = tempfile::tempdir().unwrap();
    for args in [
        vec!["init", "--quiet"],
        vec![
            "-c",
            "user.name=Evidence Only",
            "-c",
            "user.email=evidence@example.test",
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

fn operation(
    config: &HarnessManagerConfigV1,
    launch: ManagerLaunchChoiceV2,
    allowance: u64,
) -> ManagerActionV2 {
    ManagerActionV2::CreateSession {
        required_mcp_connectors: None,
        build_free: true,
        evidence_only: Some(EvidenceOnly {
            max_call_micro_usd: allowance,
        }),
        issue: None,
        parent_id: config.epic_ids[0],
        kind: SessionKind::Task,
        query: "the prompt".into(),
        launch,
        sandbox_source: None,
    }
}

fn submit(
    store: &Store,
    config: &HarnessManagerConfigV1,
    caller: Uuid,
    key: &str,
    operation: ManagerActionV2,
) -> Result<rsi_common::harness_manager_v2::ManagerActionReceiptV2> {
    let policy = store
        .get_harness_manager_policy(config.project_id)?
        .unwrap();
    store.enqueue_manager_action(
        ManagerActionOriginV2::Agent { caller },
        AgentManagerControlRequestV2::new(
            ManagerFenceV2 {
                scope_version: config.row_version,
                policy_version: policy.row_version,
            },
            key.into(),
            operation,
        ),
    )
}

fn journalled(store: &Store) -> i64 {
    store
        .conn
        .query_row(
            "SELECT count(*) FROM harness_manager_v2_operations",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn a_manager_evidence_only_create_inside_its_policy_is_journalled_with_its_allowance_9105() {
    let (store, config, _repo) = seeded();
    let before = journalled(&store);
    let manager = config.manager_session_id;
    let receipt = submit(
        &store,
        &config,
        manager,
        "k",
        operation(&config, allowed(), 77),
    )
    .unwrap();
    let stored = store
        .manager_action_operation(receipt.operation_id)
        .unwrap()
        .unwrap();
    let ManagerActionV2::CreateSession { evidence_only, .. } = stored.context.request.operation
    else {
        panic!("a create_session");
    };
    assert_eq!(
        evidence_only,
        Some(EvidenceOnly {
            max_call_micro_usd: 77
        })
    );

    let replay = submit(
        &store,
        &config,
        manager,
        "k",
        operation(&config, allowed(), 77),
    )
    .unwrap();
    assert_eq!(replay.operation_id, receipt.operation_id);
    assert!(
        submit(
            &store,
            &config,
            manager,
            "k",
            operation(&config, allowed(), 78)
        )
        .is_err()
    );
    assert_eq!(journalled(&store), before + 1);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn a_manager_evidence_only_create_outside_its_policy_or_widening_it_launches_nothing_9105() {
    let (store, config, _repo) = seeded();
    let manager = config.manager_session_id;
    let before = journalled(&store);
    let other_model = ManagerLaunchChoiceV2 {
        model: "dearer".into(),
        ..allowed()
    };
    let other_provider = ManagerLaunchChoiceV2 {
        provider: SessionProvider::Claude,
        ..allowed()
    };
    let mut with_issue = operation(&config, allowed(), 5);
    let mut with_source = operation(&config, allowed(), 5);
    if let ManagerActionV2::CreateSession { issue, .. } = &mut with_issue {
        *issue = Some(1);
    }
    if let ManagerActionV2::CreateSession { sandbox_source, .. } = &mut with_source {
        *sandbox_source = Some(ManagerSandboxSourceV1::Commit("0".repeat(40)));
    }
    for (key, operation, code) in [
        ("model", operation(&config, other_model, 5), None),
        (
            "provider",
            operation(&config, other_provider, 5),
            Some("evidence_only_conflict:provider"),
        ),
        ("issue", with_issue, Some("evidence_only_conflict:issue")),
        (
            "allowance",
            operation(&config, allowed(), 1 << 63),
            Some("evidence_only_conflict:max_call_micro_usd"),
        ),
        (
            "source",
            with_source,
            Some("evidence_only_conflict:sandbox_source"),
        ),
    ] {
        let error = submit(&store, &config, manager, key, operation).unwrap_err();
        if let Some(code) = code {
            assert!(error.to_string().contains(code), "{key}: {error}");
        }
    }
    assert_eq!(journalled(&store), before);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn a_session_without_manager_authority_cannot_start_an_evidence_only_session_9105() {
    let (store, config, _repo) = seeded();
    let mut worker = crate::test_support::make_test_session();
    worker.project_id = Some(config.project_id);
    store.insert_session(&worker).unwrap();
    let before = journalled(&store);
    for caller in [worker.id, Uuid::new_v4()] {
        submit(
            &store,
            &config,
            caller,
            "k",
            operation(&config, allowed(), 5),
        )
        .unwrap_err();
    }
    assert_eq!(journalled(&store), before);
}
