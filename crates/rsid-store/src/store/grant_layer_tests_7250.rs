//! #7250: one refusal code (`manager_v2_launch_not_granted`) covers every
//! grant layer of a project manager's launch authority, so the refusal names
//! the requested launch and the first layer, root first then the PM grant,
//! that lacks it. Admission is unchanged: these tests read the message of
//! launches the gate already refuses. Child of the delegation tests for the
//! node fixtures.

use super::*;
use rsi_common::grant_layers::MissingLaunchLayerV1;
use rsi_common::harness_manager::HarnessManagerConfigV1;

fn sonnet() -> ManagerLaunchChoiceV2 {
    ManagerLaunchChoiceV2 {
        provider: SessionProvider::Claude,
        model: "claude-sonnet-5-5".into(),
        effort: Some("high".into()),
    }
}

fn codex() -> ManagerLaunchChoiceV2 {
    ManagerLaunchChoiceV2 {
        provider: SessionProvider::Codex,
        model: "gpt-6-astra".into(),
        effort: Some("high".into()),
    }
}

/// A global node over one project whose grant allows opus and sonnet, and
/// the PM appointed under it.
fn global_with_pm(store: &Store) -> (PortfolioNodeV1, HarnessManagerConfigV1) {
    let a = project(store, "A");
    let (node, seat) = operator_node(store, "global", &[a], None, 0);
    let mut edit = edit_of(&node, "grant-opus-sonnet");
    edit.allowed_launches = vec![launch(), sonnet()];
    let node = create(store, &edit).unwrap();
    appoint(
        store,
        seat,
        &appoint_request(AppointChildTargetV1::Project { project_id: a }, "pm-a"),
    )
    .unwrap();
    (node, store.get_harness_manager(a).unwrap().unwrap())
}

/// Acceptance: a launch of a model absent from the global grant names the
/// global node as the layer missing it, even when the PM grant lacks it too
/// (root first: the PM grant could not admit it anyway).
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_launch_absent_from_the_global_grant_names_the_global_node() {
    let store = Store::open_in_memory().unwrap();
    let (node, pm) = global_with_pm(&store);
    for own in [vec![], vec![launch()]] {
        let denied = refusal(store.manager_launch_policy_gate(&pm, &own, None, &codex()));
        assert!(
            denied.starts_with("manager_v2_launch_not_granted: allowed_launches="),
            "{denied}"
        );
        assert!(
            denied.ends_with(&format!("; {}", missing_from_global(&node, &codex()))),
            "{denied}"
        );
        assert!(
            denied.contains(&format!(
                "requested Codex/gpt-6-astra/high is missing from the global grant (portfolio node {})",
                node.node_id
            )),
            "{denied}"
        );
    }
}

/// Acceptance: a launch the global grant holds but the PM grant's own saved
/// list removes names the PM grant, with the remedy.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_launch_the_pm_grant_removes_names_the_pm_grant() {
    let store = Store::open_in_memory().unwrap();
    let (_, pm) = global_with_pm(&store);
    // Admission is unchanged: the parent grant alone admits sonnet.
    store
        .manager_launch_policy_gate(&pm, &[], None, &sonnet())
        .unwrap();
    let denied = refusal(store.manager_launch_policy_gate(&pm, &[launch()], None, &sonnet()));
    assert!(
        denied.ends_with(&format!(
            "; {}",
            MissingLaunchLayerV1::PmGrant { saved: 1 }.message(&sonnet())
        )),
        "{denied}"
    );
    assert!(
        denied
            .contains("missing from the PM grant (this project's saved manager policy, 1 entries)"),
        "{denied}"
    );
}

/// A global grant whose project policy narrows its list names that project
/// policy as the layer, not the grant.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_launch_the_project_policy_narrows_out_names_the_project_policy() {
    let store = Store::open_in_memory().unwrap();
    let (node, pm) = global_with_pm(&store);
    let mut edit = edit_of(&node, "narrow-project-policy");
    edit.policy.allowed_launches = vec![launch()];
    let node = create(&store, &edit).unwrap();
    let denied = refusal(store.manager_launch_policy_gate(&pm, &[], None, &sonnet()));
    assert!(
        denied.ends_with(&format!(
            "; {}",
            MissingLaunchLayerV1::NodeProjectPolicy {
                node: node.node_id.to_string(),
                tier: "global".into(),
                policy: 1,
            }
            .message(&sonnet())
        )),
        "{denied}"
    );
}
