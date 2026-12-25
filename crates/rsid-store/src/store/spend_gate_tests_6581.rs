//! #6581: the resource gate walks the scoped spend (the whole ledger history,
//! ~100-130 ms per walk on the live hub under the Store lock) only for a
//! policy with a spend cap. With a cap, the verdict is still decided by the
//! full-lineage total (#6541, #6567) the resource snapshot reports: refused
//! at the cap, admitted below it. Child of the delegation tests for the
//! portfolio node fixtures.

use super::*;
use crate::store::manager_resources::tests::attribute;
use rsi_common::harness_manager::HarnessManagerConfigV1;
use rsi_common::harness_manager_v2::ConfigureHarnessManagerPolicyRequestV2;

/// Receipted rotation edges in one lineage, parented under the selected Epic
/// as production parents them (#6597), well past the retired 64-edge wall.
const LINEAGE: u32 = 120;

/// Scoped spend walks run so far on this connection (test seam).
fn spend_reads(store: &Store) -> u64 {
    store.manager_intent_idle.borrow().scoped_spend_reads
}

fn known_spend(store: &Store, config: &HarnessManagerConfigV1) -> f64 {
    let snapshot = store.manager_v2_resource_snapshot(config).unwrap();
    assert_eq!(
        snapshot["unknown_spend_observations"].as_u64(),
        Some(0),
        "{snapshot}"
    );
    snapshot["known_spend_usd"].as_f64().unwrap()
}

/// One completed rotation lineage under the Epic whose segment `i` cost `i`.
/// Returns the lineage's total cost.
fn rotation_lineage(store: &Store, config: &HarnessManagerConfigV1, lead: &Session) -> f64 {
    let mut origin = lead.clone();
    origin.id = Uuid::new_v4();
    origin.parent_id = Some(config.epic_ids[0]);
    origin.session_kind = SessionKind::Standard;
    origin.continued_from = None;
    origin.rotation_depth = 0;
    origin.cost_usd = Some(0.0);
    origin.status = SessionStatus::Completed;
    store.insert_session(&origin).unwrap();
    attribute(store, config, &origin);
    let mut tip = origin;
    for cost in 1..=LINEAGE {
        let mut next = tip.clone();
        next.id = Uuid::new_v4();
        next.continued_from = Some(tip.id);
        next.rotation_depth += 1;
        next.cost_usd = Some(f64::from(cost));
        store.insert_session(&next).unwrap();
        store
            .update_session_status(tip.id, SessionStatus::Archived)
            .unwrap();
        assert!(
            store
                .record_harness_manager_rotation(tip.id, next.id)
                .unwrap()
        );
        tip = next;
    }
    f64::from(LINEAGE * (LINEAGE + 1) / 2)
}

fn set_project_cap(store: &Store, config: &HarnessManagerConfigV1, cap: Option<f64>) {
    let mut grant = store
        .get_harness_manager_policy(config.project_id)
        .unwrap()
        .unwrap();
    grant.policy.max_spend_usd = cap;
    store
        .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
            project_id: config.project_id,
            expected_scope_version: config.row_version,
            expected_policy_version: grant.row_version,
            idempotency_key: Uuid::new_v4().to_string(),
            policy: grant.policy,
        })
        .unwrap();
}

/// Re-grant `node` with `cap` (a new grant and epoch for it only).
fn set_node_cap(store: &Store, node: &PortfolioNodeV1, cap: Option<f64>) -> PortfolioNodeV1 {
    let mut edit = super::tests::edit_of(node, &format!("cap-{}", Uuid::new_v4()));
    edit.policy.max_spend_usd = cap;
    // Capping an uncapped node is a reduction the operator confirms.
    store
        .configure_portfolio_node_confirmed(
            &edit,
            PortfolioGrantor::Operator,
            "operator:test",
            true,
        )
        .unwrap()
}

/// The session gate of `lead`'s next model call and the spend walks it ran.
fn gate(store: &Store, lead: &Session) -> (Result<()>, u64) {
    let before = spend_reads(store);
    let verdict = store.manager_v2_resource_gate_for_session(lead.id, lead.provider);
    (verdict, spend_reads(store) - before)
}

fn assert_spend_exhausted(verdict: Result<()>) {
    let error = verdict.unwrap_err().to_string();
    assert!(error.contains("manager_v2_spend_exhausted"), "{error}");
}

/// No portfolio node: the plain (unattributed) gate of the project manager.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn the_plain_gate_walks_spend_only_under_a_cap_and_refuses_at_the_full_lineage_total_6581() {
    let store = Store::open_in_memory().unwrap();
    let (config, lead) =
        crate::store::manager_coordinator::tests::fixture(&store, ManagerPolicyV2::default());
    assert!(
        store
            .portfolio_chain_heads(config.project_id)
            .unwrap()
            .is_empty()
    );
    let base = known_spend(&store, &config);
    let lineage = rotation_lineage(&store, &config, &lead);
    let known = known_spend(&store, &config);
    // Every segment of the 120-edge lineage is counted, none twice.
    assert_eq!(known - base, lineage);

    set_project_cap(&store, &config, None);
    let (verdict, walks) = gate(&store, &lead);
    verdict.unwrap();
    assert_eq!(walks, 0, "an uncapped policy never walks the spend");

    set_project_cap(&store, &config, Some(known));
    let (verdict, walks) = gate(&store, &lead);
    assert_spend_exhausted(verdict);
    assert_eq!(walks, 1);

    set_project_cap(&store, &config, Some(known + 0.5));
    let (verdict, walks) = gate(&store, &lead);
    verdict.unwrap();
    assert_eq!(walks, 1);
    // The snapshot still reports the spend whatever the cap.
    set_project_cap(&store, &config, None);
    assert_eq!(known_spend(&store, &config), known);
}

/// A portfolio node covers the project: the project manager's own policy and
/// the node's coverage policy are each charged, and each walks its own
/// scoped spend only when it has a cap.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn the_charged_gates_walk_spend_only_under_their_caps_and_refuse_at_the_charged_total_6581() {
    let store = Store::open_in_memory().unwrap();
    let (config, lead) = crate::store::manager_coordinator::tests::fixture(
        &store,
        ManagerPolicyV2 {
            max_active_sessions: 4,
            ..Default::default()
        },
    );
    let (node, seat) = node_with(&store, "top", &[config.project_id], None, 0, |p| {
        p.max_active_sessions = 4;
        p.max_spend_usd = None;
    });
    let base = known_spend(&store, &config);
    let lineage = rotation_lineage(&store, &config, &lead);
    let project_known = known_spend(&store, &config);
    assert_eq!(project_known - base, lineage);
    let node_known = known_spend(
        &store,
        &node_authority(&store, seat, config.project_id).config,
    );
    assert!(
        node_known >= lineage,
        "the node is charged the whole lineage"
    );

    let (verdict, walks) = gate(&store, &lead);
    verdict.unwrap();
    assert_eq!(walks, 0, "neither policy has a cap");

    // The node's cap at exactly its charged total refuses.
    let node = set_node_cap(&store, &node, Some(node_known));
    let node_config = node_authority(&store, seat, config.project_id).config;
    assert_eq!(known_spend(&store, &node_config), node_known);
    let (verdict, walks) = gate(&store, &lead);
    assert_spend_exhausted(verdict);
    assert_eq!(walks, 1, "only the capped node walks");

    // The project manager's cap at its charged total refuses before the node.
    set_project_cap(&store, &config, Some(project_known));
    let (verdict, walks) = gate(&store, &lead);
    assert_spend_exhausted(verdict);
    assert_eq!(walks, 1, "the project check refuses first");

    // Both caps above their totals: both walk and the call is admitted.
    set_project_cap(&store, &config, Some(project_known + 0.5));
    let node = set_node_cap(&store, &node, Some(node_known + 0.5));
    let (verdict, walks) = gate(&store, &lead);
    verdict.unwrap();
    assert_eq!(walks, 2);
    assert_eq!(
        known_spend(
            &store,
            &node_authority(&store, seat, config.project_id).config
        ),
        node_known
    );
    set_node_cap(&store, &node, None);
    let (verdict, walks) = gate(&store, &lead);
    verdict.unwrap();
    assert_eq!(walks, 1, "only the project manager's cap walks");
}
