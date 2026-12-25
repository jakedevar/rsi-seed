//! #6284: a topology review node's reviewer independence comes from its
//! definition. Regression case: execution b4f2dd20 (issue-pipeline, Sonnet
//! implement node, Opus `pre_review` node under `independence: model`) was
//! refused `manager_review_family_conflict: family=anthropic` at reservation,
//! so every dispatch:auto landing that needed a review blocked.
#![allow(clippy::unwrap_used)]

use super::*;
use crate::store::manager_ledger::tests::issue_541_tests::enable_review_policy_launches;
use crate::store::manager_ledger::tests::{Fixture, fixture};
use rsi_common::types::{ReviewIndependence, SessionProvider};

pub(super) const NODE: &str = "pre_review";
pub(super) const SONNET: &str = "claude-sonnet-5-5";
pub(super) const OPUS: &str = "claude-opus-5-5";

pub(super) fn launch(model: &str) -> ManagerLaunchChoiceV2 {
    ManagerLaunchChoiceV2 {
        provider: SessionProvider::Claude,
        model: model.into(),
        effort: Some("high".into()),
    }
}

/// The b4f2dd20 shape: the author is the Sonnet implement node's session.
/// The grant holds Claude launches plus one cheap OpenRouter model (the hub
/// grant), so the default rule reports a family conflict, not exhaustion.
pub(super) fn sonnet_author() -> Fixture {
    let f = fixture();
    f.store
        .conn
        .execute(
            "UPDATE sessions SET model=?2 WHERE id=?1",
            params![f.lead.to_string(), SONNET],
        )
        .unwrap();
    enable_review_policy_launches(
        &f,
        vec![
            launch(SONNET),
            launch(OPUS),
            launch("claude-sonnet-5-5-20261001"),
            ManagerLaunchChoiceV2 {
                provider: SessionProvider::OpenRouter,
                model: "z-ai/glm-5.3-flashx".into(),
                effort: None,
            },
        ],
    );
    f
}

pub(super) fn request(
    f: &Fixture,
    reviewer: &str,
    independence: ReviewIndependence,
) -> (Uuid, TopologyReviewRequest) {
    let execution = Uuid::new_v4();
    (
        execution,
        TopologyReviewRequest {
            execution_id: execution,
            attempt_id: Uuid::new_v4(),
            node_id: NODE.into(),
            execution_name: "issue-pipeline".into(),
            project_id: f.project,
            epic_id: f.epic,
            author_session_id: f.lead,
            source_commit: "8".repeat(40),
            reviewer: launch(reviewer),
            query: "Review the change against its Issue".into(),
            previous_assignment: None,
            extra_contributors: Vec::new(),
            independence,
            closing: false,
        },
    )
}

pub(super) fn assignments(f: &Fixture) -> i64 {
    f.store
        .conn
        .query_row(
            "SELECT count(*) FROM manager_review_assignments",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn model_independence_reserves_an_opus_reviewer_of_a_sonnet_author_b4f2dd20() {
    let f = sonnet_author();
    let (execution, request) = request(&f, OPUS, ReviewIndependence::Model);
    let assignment = f
        .store
        .manager_review_reserve_for_topology(&request)
        .unwrap();
    let (state, json): (String, String) = f
        .store
        .conn
        .query_row(
            "SELECT state,request_json FROM manager_review_assignments WHERE assignment_id=?1",
            [assignment.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(state, "reserved");
    let stored: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(stored["independence"], "model");
    assert_eq!(stored["launch"]["model"], OPUS);
    assert_eq!(stored["topology_attempt_id"], json!(request.attempt_id));
    let config = f.store.get_harness_manager(f.project).unwrap().unwrap();
    let (_, work) = f
        .store
        .manager_v2_work(&config, &topology_review_work_key(execution, NODE))
        .unwrap();
    assert_eq!(work.source_session_id, Some(f.lead));
    // The reviewer launches on the manager's own allocation path.
    assert!(
        f.store
            .allocate_manager_review_assignment(assignment)
            .unwrap()
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn vendor_family_independence_still_refuses_the_same_pair_6284() {
    let f = sonnet_author();
    let (_, request) = request(&f, OPUS, ReviewIndependence::VendorFamily);
    let error = f
        .store
        .manager_review_reserve_for_topology(&request)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("manager_review_family_conflict: family=anthropic"),
        "{error}"
    );
    assert!(error.contains(&f.lead.to_string()), "{error}");
    assert_eq!(assignments(&f), 0);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn model_independence_still_refuses_the_authors_own_model_6284() {
    let f = sonnet_author();
    for reviewer in [SONNET, "claude-sonnet-5-5-20261001"] {
        let (_, request) = request(&f, reviewer, ReviewIndependence::Model);
        let error = f
            .store
            .manager_review_reserve_for_topology(&request)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("manager_review_model_conflict: model=claude-sonnet-5-5"),
            "{reviewer}: {error}"
        );
        assert!(error.contains(&f.lead.to_string()), "{error}");
    }
    assert_eq!(assignments(&f), 0);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn extra_round_skips_subscription_covered_openrouter_and_picks_glm_before_flash_9223() {
    let f = fixture();
    f.store
        .conn
        .execute(
            "UPDATE sessions SET model=?2 WHERE id=?1",
            params![f.lead.to_string(), SONNET],
        )
        .unwrap();
    let choice = |provider, model: &str| ManagerLaunchChoiceV2 {
        provider,
        model: model.into(),
        effort: None,
    };
    let antigravity = choice(SessionProvider::Antigravity, "gemini-4-carbon-high");
    enable_review_policy_launches(
        &f,
        vec![
            launch(SONNET),
            antigravity.clone(),
            choice(SessionProvider::OpenRouter, "google/gemini-4-carbon"),
            choice(SessionProvider::OpenRouter, "deepseek/deepseek-v4.1-flash"),
            choice(SessionProvider::OpenRouter, "z-ai/glm-5.3"),
        ],
    );
    let execution = Uuid::new_v4();
    let commit = "b".repeat(40);
    let round = f
        .store
        .topology_review_extra_round(&TopologyExtraRoundQuery {
            execution_id: execution,
            node_id: NODE,
            project_id: f.project,
            source_commit: &commit,
            reviewer: &launch(OPUS),
            author_session_id: f.lead,
            extra_contributors: &[],
            independence: ReviewIndependence::VendorFamily,
            closing: false,
        })
        .unwrap();
    assert_eq!(
        round,
        TopologyExtraRound::Closure(ManagerLaunchChoiceV2 {
            provider: SessionProvider::Antigravity,
            model: "gemini-4-carbon-high".into(),
            effort: Some("high".into()),
        })
    );

    let mut agy_author =
        crate::test_support::test_session(Uuid::new_v4(), "/tmp/agy-author".into());
    agy_author.project_id = Some(f.project);
    agy_author.provider = SessionProvider::Antigravity;
    agy_author.model = Some("gemini-4-carbon-high".into());
    f.store.insert_session(&agy_author).unwrap();
    let round_after_both = f
        .store
        .topology_review_extra_round(&TopologyExtraRoundQuery {
            execution_id: execution,
            node_id: NODE,
            project_id: f.project,
            source_commit: &commit,
            reviewer: &launch(OPUS),
            author_session_id: f.lead,
            extra_contributors: &[agy_author.id],
            independence: ReviewIndependence::VendorFamily,
            closing: false,
        })
        .unwrap();
    assert_eq!(
        round_after_both,
        TopologyExtraRound::Closure(ManagerLaunchChoiceV2 {
            provider: SessionProvider::OpenRouter,
            model: "z-ai/glm-5.3".into(),
            effort: Some("high".into()),
        })
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn topology_review_releases_hold_enforces_work_key_binding_9252() {
    use crate::store::sandbox_custody::{CustodyCause, NewCustodyRoot, SessionCustodyBinding};
    use rsi_common::harness_manager_v2::{
        AgentSubmitReviewReceiptRequestV1, ManagerReviewVerdictV1,
    };
    use rsi_common::types::{SandboxCleanupState, SandboxKind, SessionKind, SessionStatus};
    let mut f = sonnet_author();
    let (execution, req) = request(&f, OPUS, ReviewIndependence::Model);
    let sha = req.source_commit.clone();
    let assignment = f.store.manager_review_reserve_for_topology(&req).unwrap();
    assert!(
        f.store
            .allocate_synthetic_review_assignment(assignment)
            .unwrap()
    );
    let claim = f
        .store
        .claim_manager_action(Uuid::new_v4())
        .unwrap()
        .unwrap();
    let reviewer_id = claim.operation.receipt.target_session_id.unwrap();
    let custody_id = Uuid::new_v4();
    let invocation_id = Uuid::new_v4();
    let root = std::path::PathBuf::from(format!("/var/tmp/topology-review-9252-{reviewer_id}"));
    let mut reviewer = crate::test_support::test_session(
        reviewer_id,
        std::path::PathBuf::from("/var/tmp/ham-v2-fd23a414"),
    );
    reviewer.project_id = Some(f.project);
    reviewer.parent_id = Some(f.epic);
    reviewer.session_kind = SessionKind::Research;
    reviewer.status = SessionStatus::Starting;
    reviewer.provider = SessionProvider::Claude;
    reviewer.model = Some(OPUS.into());
    reviewer.sandbox_kind = Some(SandboxKind::GitWorktree);
    reviewer.sandbox_root = Some(root.clone());
    reviewer.sandbox_branch = Some(format!("seed/{reviewer_id}"));
    reviewer.sandbox_cleanup_state = Some(SandboxCleanupState::Live);
    f.store
        .insert_session_with_custody(
            &reviewer,
            SessionCustodyBinding::New(NewCustodyRoot {
                custody_id,
                canonical_repo_dir: reviewer.working_dir.to_string_lossy().into_owned(),
                sandbox_root: root.to_string_lossy().into_owned(),
                sandbox_branch: reviewer.sandbox_branch.clone().unwrap(),
                repository_identity: "topology-review-fixture".into(),
                source_commit: sha.clone(),
                cause: CustodyCause::FreshLaunch,
            }),
        )
        .unwrap();
    let stamp = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
    f.store
        .conn
        .execute(
            "INSERT INTO model_invocations
            (id,purpose,invocation_kind,foreground,paid_risk,admission_status,status,
             trigger_source,session_id,project_id,dedup_key,created_at)
         VALUES(?1,'session_continue','session_lifecycle','foreground','paid_capable',
                'admitted','running','manager-review-test',?2,?3,?4,?5)",
            params![
                invocation_id.to_string(),
                reviewer_id.to_string(),
                f.project.to_string(),
                format!("manager.action:{}", claim.id()),
                stamp
            ],
        )
        .unwrap();
    f.store
        .set_session_model_invocation(reviewer_id, Some(invocation_id))
        .unwrap();
    f.store.commit_manager_created_session(&claim).unwrap();
    assert!(
        f.store
            .refresh_manager_review_assignment(assignment)
            .unwrap()
    );
    let submission = AgentSubmitReviewReceiptRequestV1 {
        assignment_id: assignment,
        verdict: ManagerReviewVerdictV1::Accepted,
        findings: Vec::new(),
        idempotency_key: format!("topology-receipt-{assignment}"),
    };
    let observed = f
        .store
        .prepare_manager_review_submission(reviewer_id, &submission)
        .unwrap();
    f.store
        .commit_manager_review_submission(reviewer_id, &submission, &observed)
        .unwrap();
    f.store
        .conn
        .execute(
            "UPDATE sessions SET status='Completed',updated_at=?2 WHERE id=?1",
            params![reviewer_id.to_string(), stamp],
        )
        .unwrap();
    f.store
        .conn
        .execute(
            "UPDATE model_invocations SET status='completed',completed_at=?2 WHERE id=?1",
            params![invocation_id.to_string(), stamp],
        )
        .unwrap();
    assert!(
        f.store
            .topology_review_releases_hold(execution, NODE, assignment, &sha)
            .unwrap()
    );
    assert!(
        !f.store
            .topology_review_releases_hold(Uuid::new_v4(), NODE, assignment, &sha)
            .unwrap()
    );
    assert!(
        !f.store
            .topology_review_releases_hold(execution, "other_node", assignment, &sha)
            .unwrap()
    );
}
