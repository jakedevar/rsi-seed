#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
use super::*;
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
use crate::config::{Config, RuntimeConfig};
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
use rsi_common::harness_manager::ConfigureHarnessManagerRequestV1;
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
use rsi_common::types::Project;

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
const CLAUDE: &str = "us.anthropic.claude-opus-5-5";

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
struct World {
    _dir: tempfile::TempDir,
    store: Store,
    project: Uuid,
    caller: Uuid,
    request: AgentManagerControlRequestV2,
    source: VerifiedManagerHandoff,
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
impl World {
    fn new(model: &str, effort: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_test_fixture(&dir.path().join("store.db")).unwrap();
        let project = Uuid::new_v4();
        let stamp = chrono::Utc::now();
        store
            .insert_project(&Project {
                id: project,
                name: "Bedrock succession fixture".into(),
                path: Some(dir.path().to_path_buf()),
                description: None,
                color: Project::DEFAULT_COLOR.into(),
                context_files: None,
                created_at: stamp,
                updated_at: stamp,
            })
            .unwrap();
        let mut predecessor = crate::store::tests::make_test_session();
        predecessor.project_id = Some(project);
        predecessor.working_dir = dir.path().to_path_buf();
        predecessor.status = SessionStatus::Running;
        predecessor.parent_id = None;
        predecessor.session_kind = SessionKind::Standard;
        predecessor.provider = SessionProvider::Claude;
        predecessor.model = Some(CLAUDE.into());
        store.insert_session(&predecessor).unwrap();
        store
            .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
                project_id: project,
                session_id: predecessor.id,
                epic_ids: None,
                group_ids: vec![],
                expected_row_version: 0,
            })
            .unwrap();
        let launch = ManagerLaunchChoiceV2 {
            provider: SessionProvider::Bedrock,
            model: model.into(),
            effort: Some(effort.into()),
        };
        store
            .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
                project_id: project,
                expected_scope_version: 1,
                expected_policy_version: 0,
                idempotency_key: "grant".into(),
                policy: ManagerPolicyV2 {
                    mode: ManagerOperatingModeV2::Execute,
                    capabilities: vec![ManagerCapabilityV2::SelfSuccession],
                    allowed_launches: vec![launch.clone()],
                    max_created_sessions: 3,
                    max_active_sessions: 1,
                    ..Default::default()
                },
            })
            .unwrap();
        let handoff = ManagerCommittedHandoffV2 {
            source_commit: "a".repeat(40),
            relative_path: "handoff.md".into(),
            blob_oid: "b".repeat(40),
        };
        let source =
            VerifiedManagerHandoff::from_authenticated_source(&predecessor, &handoff, None)
                .unwrap();
        let request = AgentManagerControlRequestV2::new(
            ManagerFenceV2 {
                scope_version: 1,
                policy_version: 1,
            },
            "succession".into(),
            ManagerActionV2::SucceedManager {
                expected: store
                    .manager_succession_observation(predecessor.id)
                    .unwrap()
                    .expected,
                launch,
                handoff,
            },
        );
        Self {
            _dir: dir,
            store,
            project,
            caller: predecessor.id,
            request,
            source,
        }
    }

    fn enqueue(&self, runtime: &RuntimeConfig) -> Result<ManagerActionReceiptV2> {
        self.store.enqueue_manager_succession_with_config(
            self.caller,
            &self.request,
            &self.source,
            runtime,
        )
    }

    fn assert_no_candidate(&self) {
        let (sessions, invocations): (u32, u32) = self
            .store
            .conn
            .query_row(
                "SELECT (SELECT count(*) FROM sessions), (SELECT count(*) FROM model_invocations)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((sessions, invocations), (1, 0));
        assert_eq!(
            self.store.get_session(self.caller).unwrap().unwrap().status,
            SessionStatus::Running
        );
        assert_eq!(
            self.store
                .get_harness_manager(self.project)
                .unwrap()
                .unwrap()
                .current_session_id,
            Some(self.caller)
        );
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn freezes_bedrock_runtime_and_preserves_request_and_idempotent_replay() {
    for (route, provider) in [
        ("claude_code", SessionProvider::Claude),
        ("codex_cli", SessionProvider::Claude),
        ("harness", SessionProvider::Harness),
    ] {
        let w = World::new(CLAUDE, "xhigh");
        let runtime = RuntimeConfig::from_config(&Config::default());
        // claude_code is the family spelling; codex_cli is the legacy global one.
        runtime
            .update_field(
                if route == "claude_code" {
                    "api_route.bedrock_claude"
                } else {
                    "api_route.bedrock"
                },
                &json!(route),
            )
            .unwrap();
        let receipt = w.enqueue(&runtime).unwrap();
        let root = w
            .store
            .manager_succession(receipt.operation_id)
            .unwrap()
            .unwrap();
        assert_eq!(root.frozen.launch.provider, provider);
        assert_eq!(root.frozen.launch.model, CLAUDE);
        assert_eq!(
            serde_json::to_value(&root.frozen.request).unwrap(),
            serde_json::to_value(&w.request).unwrap()
        );
        let operation = w
            .store
            .manager_action_operation(receipt.operation_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            operation.context.launch.as_ref().unwrap(),
            &root.frozen.launch
        );
        assert_eq!(
            serde_json::to_value(&operation.context.request).unwrap(),
            serde_json::to_value(&w.request).unwrap()
        );
        w.assert_no_candidate();

        // Replaying after a route/policy change returns the original occurrence.
        runtime
            .update_field("api_route.bedrock", &json!("harness"))
            .unwrap();
        runtime
            .update_field("launch_model_allowlist", &json!(["other-model"]))
            .unwrap();
        let replay = w.enqueue(&runtime).unwrap();
        assert_eq!(replay.operation_id, receipt.operation_id);
        assert!(replay.deduplicated);
        let mut changed = w.request.clone();
        let ManagerActionV2::SucceedManager { launch, .. } = &mut changed.operation else {
            unreachable!()
        };
        launch.provider = provider;
        let error = w
            .store
            .enqueue_manager_succession_with_config(w.caller, &changed, &w.source, &runtime)
            .unwrap_err()
            .to_string();
        assert!(error.contains("manager_v2_idempotency_conflict"), "{error}");
        assert_eq!(
            w.store
                .manager_succession(receipt.operation_id)
                .unwrap()
                .unwrap()
                .frozen
                .launch,
            root.frozen.launch
        );

        // The same alias grant admits the exact executable tuple at the
        // succession authority/resource gate immediately before dispatch.
        w.store
            .update_session_status(w.caller, SessionStatus::Completed)
            .unwrap();
        let action = w
            .store
            .claim_manager_action(Uuid::new_v4())
            .unwrap()
            .unwrap();
        let claim = w.store.claim_manager_succession(&action).unwrap();
        let predecessor = w.store.get_session(w.caller).unwrap().unwrap();
        let proof = ManagerPredecessorSettledWitness::after_checked_drain(
            &predecessor,
            root.frozen.predecessor_invocation_id,
            action.boot_id,
        )
        .unwrap();
        let claim = w
            .store
            .record_manager_succession_predecessor_settled(&claim, &proof)
            .unwrap();
        w.store.manager_succession_effect_gate(&claim).unwrap();
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn bedrock_gpt_keeps_provider_on_both_routes() {
    for route in ["codex_cli", "harness"] {
        let w = World::new("global.openai.gpt-6-sol", "high");
        let runtime = RuntimeConfig::from_config(&Config::default());
        runtime
            .update_field("api_route.bedrock", &json!(route))
            .unwrap();
        let receipt = w.enqueue(&runtime).unwrap();
        assert_eq!(
            w.store
                .manager_succession(receipt.operation_id)
                .unwrap()
                .unwrap()
                .frozen
                .launch
                .provider,
            SessionProvider::Bedrock
        );
        w.assert_no_candidate();
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn enqueue_refuses_invalid_effort_and_operator_policy_before_writes() {
    for (effort, field, value, code) in [
        (
            "invented",
            "api_route.bedrock",
            json!("harness"),
            "manager_succession_launch_invalid",
        ),
        (
            "high",
            "launch_model_allowlist",
            json!(["other-model"]),
            "launch_model_not_allowed",
        ),
        (
            "high",
            "provider_profile",
            json!("aws_only"),
            "provider_profile_refused",
        ),
    ] {
        let w = World::new(CLAUDE, effort);
        let runtime = RuntimeConfig::from_config(&Config::default());
        runtime
            .update_field("api_route.bedrock", &json!("harness"))
            .unwrap();
        runtime.update_field(field, &value).unwrap();
        let changes = w.store.conn.total_changes();
        let error = w.enqueue(&runtime).unwrap_err().to_string();
        assert!(error.contains(code), "{error}");
        assert_eq!(w.store.conn.total_changes(), changes);
        w.assert_no_candidate();
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn legacy_bedrock_anthropic_refuses_before_predecessor_drain_and_at_authority_backstop() {
    let w = World::new(CLAUDE, "high");
    let config = w.store.get_harness_manager(w.project).unwrap().unwrap();
    let candidate = Uuid::new_v4();
    let operation_id = w
        .store
        .seed_manager_action_with_context_for_test(
            &config,
            w.request.operation.clone(),
            ManagerActionStateV2::Queued,
            Some(candidate),
            w.caller,
        )
        .unwrap();
    let operation = w
        .store
        .manager_action_operation(operation_id)
        .unwrap()
        .unwrap();
    let ManagerActionV2::SucceedManager {
        launch, handoff, ..
    } = &operation.context.request.operation
    else {
        unreachable!()
    };
    let frozen = ManagerRootFrozen {
        request: operation.context.request.clone(),
        predecessor: ManagerRootPredecessor::from_session(&w.source.predecessor).unwrap(),
        predecessor_invocation_id: None,
        predecessor_custody: None,
        handoff: handoff.clone(),
        launch: launch.clone(),
    };
    // Simulate an on-disk reservation written by the old enqueue path, using
    // the real action/context seed and respecting frozen-row immutability.
    w.store.conn.execute(
        "INSERT INTO manager_root_successions(operation_id,project_id,manager_session_id,predecessor_session_id,candidate_session_id,launch_attempt_id,model_invocation_id,scope_version,policy_version,authority_epoch,frozen_json,state,row_version,created_at,updated_at)
         VALUES(?1,?2,?3,?3,?4,?5,?6,1,1,?7,?8,'reserved',1,?9,?9)",
        params![operation_id.to_string(), config.project_id.to_string(), w.caller.to_string(), candidate.to_string(), Uuid::new_v4().to_string(), Uuid::new_v4().to_string(), w.store.manager_authority_epoch(config.project_id).unwrap(), serde_json::to_string(&frozen).unwrap(), now()],
    ).unwrap();
    let root = w.store.manager_succession(operation_id).unwrap().unwrap();
    let error = w
        .store
        .manager_succession_authority(&root)
        .unwrap_err()
        .to_string();
    assert!(error.contains("frozen_launch_unrunnable"), "{error}");
    w.assert_no_candidate();
    w.store
        .update_session_status(w.caller, SessionStatus::Completed)
        .unwrap();
    let action = w
        .store
        .claim_manager_action(Uuid::new_v4())
        .unwrap()
        .unwrap();
    let error = w
        .store
        .claim_manager_succession(&action)
        .unwrap_err()
        .to_string();
    assert!(error.contains("frozen_launch_unrunnable"), "{error}");
    let root = w.store.manager_succession(operation_id).unwrap().unwrap();
    assert!(!root.effect_claimed);
    assert!(!root.admission_recorded);
    assert!(
        w.store
            .get_session(root.candidate_session_id)
            .unwrap()
            .is_none()
    );
}
