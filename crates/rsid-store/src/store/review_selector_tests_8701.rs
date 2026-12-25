//! #8701: an operator-switched-off provider leaves the effective grant, and the #8623 extra-round selector picks from that live grant, past a candidate an ancestor dropped. Child of the delegation tests for the node fixtures.

use super::*;
use crate::store::manager_reviews::{TopologyExtraRound, TopologyExtraRoundQuery};
use rsi_common::harness_manager::HarnessManagerConfigV1;
use rsi_common::harness_manager_v2::ConfigureHarnessManagerPolicyRequestV2;
use rsi_common::provider_launch_switch::PROVIDER_SWITCHED_OFF;
use rsi_common::types::ReviewIndependence;

fn choice(provider: SessionProvider, model: &str) -> ManagerLaunchChoiceV2 {
    ManagerLaunchChoiceV2 {
        provider,
        model: model.into(),
        effort: Some("high".into()),
    }
}

fn terra() -> ManagerLaunchChoiceV2 {
    choice(SessionProvider::Codex, "gpt-6.1-terra")
}

fn gemini() -> ManagerLaunchChoiceV2 {
    choice(SessionProvider::OpenRouter, "google/gemini-4-carbon")
}

fn granted_pm(
    store: &Store,
    project_id: Uuid,
    launches: &[ManagerLaunchChoiceV2],
) -> (PortfolioNodeV1, HarnessManagerConfigV1) {
    let (node, seat) = operator_node(store, "global", &[project_id], None, 0);
    let mut grant = edit_of(&node, "grant-reviewers");
    grant.allowed_launches = launches.to_vec();
    let node = create(store, &grant).unwrap();
    appoint(
        store,
        seat,
        &appoint_request(AppointChildTargetV1::Project { project_id }, "pm"),
    )
    .unwrap();
    (
        node,
        store.get_harness_manager(project_id).unwrap().unwrap(),
    )
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_switched_off_provider_leaves_the_effective_grant_and_the_gate_names_it_8701() {
    let store = Store::open_in_memory().unwrap();
    let project_id = project(&store, "P");
    let (_, pm) = granted_pm(&store, project_id, &[launch(), terra()]);
    assert_eq!(
        store.manager_effective_launches(&pm, &[]).unwrap(),
        vec![launch(), terra()]
    );

    store
        .set_daemon_setting("provider_launch.codex", "false")
        .unwrap();
    assert_eq!(
        store.manager_effective_launches(&pm, &[]).unwrap(),
        vec![launch()]
    );
    let denied = refusal(store.manager_launch_policy_gate(&pm, &[], None, &terra()));
    assert!(
        denied.starts_with(&format!(
            "manager_v2_launch_not_granted: allowed_launches={}; {PROVIDER_SWITCHED_OFF}: provider Codex",
            serde_json::to_string(&vec![launch()]).unwrap()
        )),
        "{denied}"
    );
    store
        .manager_launch_policy_gate(&pm, &[], None, &launch())
        .unwrap();

    store
        .set_daemon_setting("provider_launch.codex", "true")
        .unwrap();
    store
        .manager_launch_policy_gate(&pm, &[], None, &terra())
        .unwrap();
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn an_ancestor_that_drops_the_first_independent_reviewer_yields_the_next_one_8701() {
    let store = Store::open_in_memory().unwrap();
    let project_id = project(&store, "P");
    let opus = launch();
    let reviewers = vec![terra(), gemini(), opus.clone()];
    let (node, pm) = granted_pm(&store, project_id, &reviewers);
    let saved = store
        .get_harness_manager_policy(project_id)
        .unwrap()
        .unwrap();
    let mut policy = saved.policy.clone();
    policy.allowed_launches = reviewers.clone();
    store
        .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
            project_id,
            expected_scope_version: pm.row_version,
            expected_policy_version: saved.row_version,
            idempotency_key: "pm-own-reviewers".into(),
            policy,
        })
        .unwrap();
    let author = session(&store, Some(project_id));
    store
        .conn
        .execute(
            "UPDATE sessions SET provider='Claude', model='claude-sonnet-5-5' WHERE id=?1",
            [author.to_string()],
        )
        .unwrap();
    let commit = "a".repeat(40);
    let round = |reviewer: &ManagerLaunchChoiceV2| {
        store
            .topology_review_extra_round(&TopologyExtraRoundQuery {
                execution_id: Uuid::new_v4(),
                node_id: "review",
                project_id,
                source_commit: &commit,
                reviewer,
                author_session_id: author,
                extra_contributors: &[],
                independence: ReviewIndependence::VendorFamily,
                closing: false,
            })
            .unwrap()
    };
    assert_eq!(round(&opus), TopologyExtraRound::Closure(terra()));
    assert_eq!(round(&terra()), TopologyExtraRound::SameReviewer);

    let mut narrow = edit_of(&node, "drop-terra");
    narrow.allowed_launches = vec![gemini(), opus.clone()];
    create(&store, &narrow).unwrap();
    assert_eq!(
        store
            .get_harness_manager_policy(project_id)
            .unwrap()
            .unwrap()
            .policy
            .allowed_launches,
        reviewers,
        "the PM's own list still names the dropped reviewer first"
    );
    assert_eq!(round(&opus), TopologyExtraRound::Closure(gemini()));
    assert_eq!(round(&terra()), TopologyExtraRound::Closure(gemini()));
}
