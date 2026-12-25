//! #7301: a continuation is authorized against the effective policy that
//! admitted the original launch, never wider. A project manager appointed
//! under a portfolio grant with an empty local list succeeds itself on the
//! grant's launch; a worker a portfolio seat launched under its grant resumes
//! after a job wake although the project manager's own list is narrower; and
//! a grant that drops the launch refuses both with the effective list named.
//! Child of the delegation tests for the node fixtures.

use super::*;
use crate::config::{Config, RuntimeConfig};
use crate::store::manager_resources::tests::attribute;
use crate::store::manager_successions::{ManagerPredecessorSettledWitness, VerifiedManagerHandoff};
use rsi_common::harness_manager_v2::{
    AgentManagerControlRequestV2, ConfigureHarnessManagerPolicyRequestV2, ManagerActionV2,
    ManagerCommittedHandoffV2,
};

const BEDROCK_GPT: &str = "global.openai.gpt-6-sol";

fn bedrock() -> ManagerLaunchChoiceV2 {
    ManagerLaunchChoiceV2 {
        provider: SessionProvider::Bedrock,
        model: BEDROCK_GPT.into(),
        effort: Some("high".into()),
    }
}

/// A root node over `project` whose grant allows `launches`, and its seat.
fn granting_node(
    store: &Store,
    project: Uuid,
    launches: &[ManagerLaunchChoiceV2],
    self_succession: bool,
) -> (PortfolioNodeV1, Uuid) {
    let (node, seat) = operator_node(store, "global", &[project], None, 0);
    let mut edit = edit_of(&node, "grant-launches");
    edit.allowed_launches = launches.to_vec();
    if self_succession {
        edit.policy
            .capabilities
            .push(ManagerCapabilityV2::SelfSuccession);
    }
    (create(store, &edit).unwrap(), seat)
}

fn narrow_to(store: &Store, node: &PortfolioNodeV1, launches: &[ManagerLaunchChoiceV2]) {
    let mut edit = edit_of(node, "narrow-launches");
    edit.allowed_launches = launches.to_vec();
    create(store, &edit).unwrap();
}

fn not_granted(result: Result<()>, effective: &[ManagerLaunchChoiceV2]) {
    let denied = refusal(result);
    assert!(
        denied.starts_with(&format!(
            "manager_v2_launch_not_granted: allowed_launches={}",
            serde_json::to_string(effective).unwrap()
        )),
        "{denied}"
    );
}

/// Acceptance 1 and 3 (external report rsi#244): the PM a global appointed holds an
/// empty local list and inherits the grant's {Claude, Bedrock}. Its
/// self-succession on the Bedrock launch is admitted at enqueue, at the
/// rotation admission's resume gate and at the effect gate right before the
/// successor's provider starts, so the successor runs the same launch. Once
/// the grant drops Bedrock, the same launch is refused with the effective
/// list named.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn an_inheriting_pm_succeeds_itself_on_the_grant_launch_7301() {
    let store = Store::open_in_memory().unwrap();
    let project_id = project(&store, "P");
    let (node, seat) = granting_node(&store, project_id, &[launch(), bedrock()], true);
    let request = appoint_request(AppointChildTargetV1::Project { project_id }, "pm");
    let (appointment, _) = appoint(&store, seat, &request).unwrap();
    let pm = store.get_harness_manager(project_id).unwrap().unwrap();
    let grant = store
        .get_harness_manager_policy(project_id)
        .unwrap()
        .unwrap();
    assert_eq!(grant.policy.allowed_launches, vec![], "the PM inherits");
    assert_eq!(
        store.manager_effective_launches(&pm, &[]).unwrap(),
        vec![launch(), bedrock()]
    );

    let predecessor = store.get_session(appointment.session_id).unwrap().unwrap();
    let handoff = ManagerCommittedHandoffV2 {
        source_commit: "a".repeat(40),
        relative_path: "handoff.md".into(),
        blob_oid: "b".repeat(40),
    };
    let source =
        VerifiedManagerHandoff::from_authenticated_source(&predecessor, &handoff, None).unwrap();
    let succession = AgentManagerControlRequestV2::new(
        ManagerFenceV2 {
            scope_version: pm.row_version,
            policy_version: grant.row_version,
        },
        "succession".into(),
        ManagerActionV2::SucceedManager {
            expected: store
                .manager_succession_observation(predecessor.id)
                .unwrap()
                .expected,
            launch: bedrock(),
            handoff,
        },
    );
    let runtime = RuntimeConfig::from_config(&Config::default());
    let receipt = store
        .enqueue_manager_succession_with_config(predecessor.id, &succession, &source, &runtime)
        .unwrap();
    let root = store
        .manager_succession(receipt.operation_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        root.frozen.launch,
        bedrock(),
        "the successor runs the same launch"
    );
    // The successor's admission (SessionRotateChild) gates the predecessor's
    // lineage with the frozen tuple.
    store
        .manager_resume_launch_gate(predecessor.id, &root.frozen.launch)
        .unwrap();

    // The effect gate the successor's provider dispatch runs.
    store
        .update_session_status(predecessor.id, SessionStatus::Completed)
        .unwrap();
    let action = store.claim_manager_action(Uuid::new_v4()).unwrap().unwrap();
    let claim = store.claim_manager_succession(&action).unwrap();
    let settled = store.get_session(predecessor.id).unwrap().unwrap();
    let proof = ManagerPredecessorSettledWitness::after_checked_drain(
        &settled,
        root.frozen.predecessor_invocation_id,
        action.boot_id,
    )
    .unwrap();
    let claim = store
        .record_manager_succession_predecessor_settled(&claim, &proof)
        .unwrap();
    store.manager_succession_effect_gate(&claim).unwrap();

    // Never wider: a grant that drops Bedrock refuses the same launch, naming
    // the effective list the inheriting PM now has.
    narrow_to(&store, &node, &[launch()]);
    let pm = store.get_harness_manager(project_id).unwrap().unwrap();
    not_granted(
        store.manager_launch_policy_gate(&pm, &[], None, &bedrock()),
        &[launch()],
    );
    assert!(
        store
            .manager_resume_launch_gate(predecessor.id, &bedrock())
            .is_err(),
        "the seat's lineage meets the narrowed grant"
    );
}

/// Acceptance 2 and 3 (external report rsi#249): a worker the global launched in
/// the project under its grant runs Bedrock while the project manager's own
/// list holds only Claude. Its continuation after a job wake is admitted
/// against the grant that admitted it; a worker the PM launched on the same
/// tuple is still refused by the PM's list; and once the grant drops Bedrock
/// the global's worker is refused with the grant's effective list named.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_portfolio_launched_worker_resumes_under_its_admitting_grant_7301() {
    use crate::store::StoreAdmissionOutcome;
    use rsi_common::model_control::ModelInvocationPurpose as Purpose;
    let store = Store::open_in_memory().unwrap();
    let project_id = project(&store, "P");
    let (node, seat) = granting_node(&store, project_id, &[launch(), bedrock()], false);
    appoint(
        &store,
        seat,
        &appoint_request(AppointChildTargetV1::Project { project_id }, "pm"),
    )
    .unwrap();
    // The project narrows its own list below the grant.
    let pm = store.get_harness_manager(project_id).unwrap().unwrap();
    let mut grant = store
        .get_harness_manager_policy(project_id)
        .unwrap()
        .unwrap();
    grant.policy.allowed_launches = vec![launch()];
    store
        .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
            project_id,
            expected_scope_version: pm.row_version,
            expected_policy_version: grant.row_version,
            idempotency_key: "narrow-project".into(),
            policy: grant.policy,
        })
        .unwrap();

    let global = node_authority(&store, seat, project_id).config;
    let worker = launched_at(&store, Uuid::new_v4(), project_id, &bedrock());
    attribute(&store, &global, &worker);
    let pm_worker = launched_at(&store, Uuid::new_v4(), project_id, &bedrock());
    attribute(&store, &pm, &pm_worker);

    // The job wake's continuation: gate and admission.
    store
        .manager_resume_launch_gate(worker.id, &bedrock())
        .unwrap();
    assert!(
        matches!(
            relaunch(&store, &worker, Purpose::SessionContinueResume, None),
            StoreAdmissionOutcome::Admitted(_)
        ),
        "the worker resumes under the grant that admitted it"
    );
    // The PM's own leaf keeps the PM's narrower list.
    not_granted(
        store.manager_resume_launch_gate(pm_worker.id, &bedrock()),
        &[launch()],
    );

    // Never wider: the grant drops Bedrock after the launch.
    narrow_to(&store, &node, &[launch()]);
    not_granted(
        store.manager_resume_launch_gate(worker.id, &bedrock()),
        &[launch()],
    );
    match relaunch(&store, &worker, Purpose::SessionContinueResume, None) {
        StoreAdmissionOutcome::Denied { reason, .. } => {
            assert!(reason.contains("manager_v2_launch_not_granted"), "{reason}");
        }
        other => panic!("a narrowed grant must refuse the continuation, got {other:?}"),
    }
    store
        .manager_resume_launch_gate(worker.id, &launch())
        .unwrap();
}

/// #7372 (#7370 invariant 4): a worker a portfolio node launched in a
/// project with no manager is refused, with an empty effective list naming
/// the node, once that node's grant is revoked or no longer covers the
/// project; revocation is never laxer than narrowing. A worker a project
/// manager launched still meets its project gate.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_worker_whose_admitting_node_is_gone_is_refused_7372() {
    use crate::store::StoreAdmissionOutcome;
    use rsi_common::model_control::ModelInvocationPurpose as Purpose;
    use rsi_common::portfolio_nodes::RevokePortfolioNodeRequestV1;
    // A leaf the node seated by `seat` launched in its PM-less `project`.
    fn node_worker(store: &Store, seat: Uuid, project: Uuid) -> Session {
        let authority = node_authority(store, seat, project);
        let worker = launched_at(store, Uuid::new_v4(), project, &bedrock());
        let operation = store
            .manager_v2_save_receipt(
                &authority.config,
                None,
                authority.grant.row_version,
                "test_creation",
                &Uuid::new_v4().to_string(),
                &serde_json::json!({}),
                &serde_json::json!({}),
            )
            .unwrap();
        store.conn.execute(
            "INSERT INTO harness_manager_v2_entities(session_id,operation_id,project_id,manager_session_id,scope_version,policy_version,kind,created_at)
             VALUES(?1,?2,?3,?4,?5,?6,'Standard',?7)",
            rusqlite::params![worker.id.to_string(), operation.to_string(), project.to_string(),
                authority.config.manager_session_id.to_string(), authority.config.row_version,
                authority.grant.row_version, crate::store::harness_manager_v2::now()],
        ).unwrap();
        store
            .manager_resume_launch_gate(worker.id, &bedrock())
            .unwrap();
        worker
    }
    fn gone(store: &Store, worker: &Session, node: &PortfolioNodeV1, project: Uuid) {
        let denied = refusal(store.manager_resume_launch_gate(worker.id, &bedrock()));
        assert_eq!(
            denied,
            format!(
                "manager_v2_launch_not_granted: allowed_launches=[]; the admitting portfolio node {} no longer grants project {project}",
                node.node_id
            )
        );
        match relaunch(store, worker, Purpose::SessionContinueResume, None) {
            StoreAdmissionOutcome::Denied { reason, .. } => {
                assert!(reason.contains("manager_v2_launch_not_granted"), "{reason}");
            }
            other => panic!("a gone admitting node must refuse the resume, got {other:?}"),
        }
    }

    // Node uncovered: the grant moves to another project.
    let store = Store::open_in_memory().unwrap();
    let project_id = project(&store, "P");
    let elsewhere = project(&store, "Q");
    let (node, seat) = granting_node(&store, project_id, &[launch(), bedrock()], false);
    let worker = node_worker(&store, seat, project_id);
    let mut edit = edit_of(&node, "uncover");
    edit.project_ids = vec![elsewhere];
    create(&store, &edit).unwrap();
    assert!(store.get_harness_manager(project_id).unwrap().is_none());
    gone(&store, &worker, &node, project_id);

    // Node revoked; a PM-launched worker elsewhere keeps its project gate.
    let store = Store::open_in_memory().unwrap();
    let project_id = project(&store, "P");
    let (node, seat) = granting_node(&store, project_id, &[launch(), bedrock()], false);
    let worker = node_worker(&store, seat, project_id);
    let (pm, _) = crate::store::manager_coordinator::tests::fixture(
        &store,
        rsi_common::harness_manager_v2::ManagerPolicyV2 {
            allowed_launches: vec![launch()],
            ..Default::default()
        },
    );
    let pm_worker = launched_at(&store, Uuid::new_v4(), pm.project_id, &launch());
    attribute(&store, &pm, &pm_worker);
    store
        .revoke_portfolio_node(&RevokePortfolioNodeRequestV1 {
            node_id: node.node_id,
            expected_grant_version: node.grant.grant_version,
            expected_authority_epoch: node.authority_epoch,
            idempotency_key: "revoke-admitting-node".into(),
        })
        .unwrap();
    gone(&store, &worker, &node, project_id);
    store
        .manager_resume_launch_gate(pm_worker.id, &launch())
        .unwrap();
    not_granted(
        store.manager_resume_launch_gate(pm_worker.id, &bedrock()),
        &[launch()],
    );
}
