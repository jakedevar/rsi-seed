//! #7250: which grant layer a project manager's launch authority is missing
//! an entry from, and what a PM grant removes from its parent's grant.
//!
//! A project manager's effective launches are its own saved list (the "PM
//! grant"; empty inherits) intersected, live, with every ancestor portfolio
//! node's effective launches: the node grant's `allowed_launches` narrowed by
//! its `project_policy.allowed_launches`
//! ([`crate::grant_narrowing::portfolio_effective_launches`]). One refusal
//! code (`manager_v2_launch_not_granted`) covers every layer, so these reads
//! name the layer to edit. They never admit or refuse anything themselves.

use crate::grant_narrowing::{intersect_launches, portfolio_effective_launches};
use crate::harness_manager_v2::{ManagerLaunchChoiceV2, ManagerPolicyV2};
use crate::portfolio_nodes::GLOBAL_TIER_LABEL;

/// One ancestor portfolio node as the launch gate reads it, root first.
#[derive(Debug, Clone, Copy)]
pub struct AncestorGrantLayerV1<'a> {
    /// The node id, as text.
    pub node: &'a str,
    /// The node's display tier label (`global` for the global manager).
    pub tier: &'a str,
    /// The node grant's own `allowed_launches`.
    pub allowed_launches: &'a [ManagerLaunchChoiceV2],
    /// The node grant's project policy (its `allowed_launches` narrows the
    /// grant's list inside covered projects when non-empty).
    pub policy: &'a ManagerPolicyV2,
}

/// The first layer, root first, whose list does not admit a launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MissingLaunchLayerV1 {
    /// The node grant's own `allowed_launches` lacks it.
    NodeGrant { node: String, tier: String },
    /// The node grant lists it, but its non-empty
    /// `project_policy.allowed_launches` narrows it out.
    NodeProjectPolicy {
        node: String,
        tier: String,
        policy: usize,
    },
    /// Every ancestor admits it; the PM grant's own non-empty saved list
    /// (with the project's provider grants) does not.
    PmGrant { saved: usize },
    /// Every layer admits it on its own, but no single entry is common to all
    /// of them, so the intersection drops it.
    NoCommonEntry,
}

fn layer_name(node: &str, tier: &str) -> String {
    if tier == GLOBAL_TIER_LABEL {
        format!("the global grant (portfolio node {node})")
    } else {
        format!("the portfolio node grant (node {node}, tier {tier})")
    }
}

impl MissingLaunchLayerV1 {
    /// The refusal clause naming the requested launch, the layer and the edit
    /// that would admit it.
    #[must_use]
    pub fn message(&self, launch: &ManagerLaunchChoiceV2) -> String {
        let requested = launch.display();
        match self {
            Self::NodeGrant { node, tier } => format!(
                "requested {requested} is missing from {}: add it to that node's allowed_launches",
                layer_name(node, tier)
            ),
            Self::NodeProjectPolicy { node, tier, policy } => format!(
                "requested {requested} is in {} but missing from its \
                 project_policy.allowed_launches ({policy} entries): add it there or clear that list",
                layer_name(node, tier)
            ),
            Self::PmGrant { saved } => format!(
                "requested {requested} is granted by every parent layer but missing from the PM \
                 grant (this project's saved manager policy, {saved} entries): add it to the PM \
                 grant or clear the PM list to inherit the parent grant"
            ),
            Self::NoCommonEntry => format!(
                "requested {requested} is listed by every grant layer, but no single entry is \
                 common to all of them: list one exact entry at every layer"
            ),
        }
    }
}

/// #7250: the first layer, root first then the PM grant, that does not admit
/// `launch`. `pm` is the PM grant's own saved list plus any provider-grant
/// entries; an empty `pm` inherits and lacks nothing. `None` when no layer
/// grants anything at all (no ancestor and an empty PM list: the caller's
/// "no launch choices" hint already says so).
#[must_use]
pub fn first_layer_missing_launch<'a, I>(
    launch: &ManagerLaunchChoiceV2,
    ancestors: I,
    pm: &[ManagerLaunchChoiceV2],
) -> Option<MissingLaunchLayerV1>
where
    I: IntoIterator<Item = AncestorGrantLayerV1<'a>>,
{
    let admits = |list: &[ManagerLaunchChoiceV2]| list.iter().any(|entry| entry.allows(launch));
    let mut any_ancestor = false;
    for layer in ancestors {
        any_ancestor = true;
        if !admits(layer.allowed_launches) {
            return Some(MissingLaunchLayerV1::NodeGrant {
                node: layer.node.to_string(),
                tier: layer.tier.to_string(),
            });
        }
        if !admits(&portfolio_effective_launches(
            layer.allowed_launches,
            layer.policy,
        )) {
            return Some(MissingLaunchLayerV1::NodeProjectPolicy {
                node: layer.node.to_string(),
                tier: layer.tier.to_string(),
                policy: layer.policy.allowed_launches.len(),
            });
        }
    }
    if !pm.is_empty() && !admits(pm) {
        return Some(MissingLaunchLayerV1::PmGrant { saved: pm.len() });
    }
    (any_ancestor || !pm.is_empty()).then_some(MissingLaunchLayerV1::NoCommonEntry)
}

/// #7250: what a PM grant's own saved list removes from the launches its
/// parent grants admit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PmGrantNarrowingV1 {
    /// How many entries the parent grants admit.
    pub parent: usize,
    /// The parent entries the PM list shares nothing with.
    pub removed: Vec<ManagerLaunchChoiceV2>,
}

impl PmGrantNarrowingV1 {
    /// One line for the grant page.
    #[must_use]
    pub fn message(&self) -> String {
        format!(
            "PM grant present: narrows its parent grant, removing {} of {} entries: {} (an empty \
             PM list inherits the parent grant)",
            self.removed.len(),
            self.parent,
            self.removed
                .iter()
                .map(ManagerLaunchChoiceV2::display)
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

/// The launches every live portfolio node covering `project` admits,
/// intersected the way the daemon resolves a manager's effective launches
/// (`manager_effective_launches`); `None` when no node covers the project.
/// #7250: moved here from the TUI so the grant page and the policy editor
/// share one read.
#[must_use]
pub fn ancestor_launches_of(
    nodes: &[crate::portfolio_nodes::PortfolioNodeV1],
    project: uuid::Uuid,
) -> Option<Vec<ManagerLaunchChoiceV2>> {
    let mut launches: Option<Vec<ManagerLaunchChoiceV2>> = None;
    for node in nodes
        .iter()
        .filter(|node| node.state == "active" && node.grant.project_ids.contains(&project))
    {
        let effective =
            portfolio_effective_launches(&node.grant.allowed_launches, &node.grant.project_policy);
        launches = Some(match launches {
            Some(current) => intersect_launches(&current, &effective),
            None => effective,
        });
    }
    launches
}

/// #7250: the parent entries a non-empty PM list removes. `parent` is what
/// the live ancestor grants admit (`None`: no ancestor restricts, so there is
/// nothing to narrow). `None` when the PM list is empty (it inherits) or
/// removes nothing.
#[must_use]
pub fn pm_grant_narrowing(
    pm: &[ManagerLaunchChoiceV2],
    parent: Option<&[ManagerLaunchChoiceV2]>,
) -> Option<PmGrantNarrowingV1> {
    let parent = parent?;
    if pm.is_empty() {
        return None;
    }
    let removed: Vec<ManagerLaunchChoiceV2> = parent
        .iter()
        .filter(|entry| intersect_launches(std::slice::from_ref(*entry), pm).is_empty())
        .cloned()
        .collect();
    (!removed.is_empty()).then(|| PmGrantNarrowingV1 {
        parent: parent.len(),
        removed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::SessionProvider;

    fn launch(provider: SessionProvider, model: &str) -> ManagerLaunchChoiceV2 {
        ManagerLaunchChoiceV2 {
            provider,
            model: model.into(),
            effort: None,
        }
    }

    fn opus() -> ManagerLaunchChoiceV2 {
        launch(SessionProvider::Claude, "claude-opus-5-5")
    }

    fn sonnet() -> ManagerLaunchChoiceV2 {
        launch(SessionProvider::Claude, "claude-sonnet-5")
    }

    fn harness() -> ManagerLaunchChoiceV2 {
        launch(SessionProvider::Harness, "harness-model")
    }

    fn layer<'a>(
        node: &'a str,
        tier: &'a str,
        allowed_launches: &'a [ManagerLaunchChoiceV2],
        policy: &'a ManagerPolicyV2,
    ) -> AncestorGrantLayerV1<'a> {
        AncestorGrantLayerV1 {
            node,
            tier,
            allowed_launches,
            policy,
        }
    }

    /// A launch the global grant never listed names the global grant, even
    /// when a PM grant lacks it too (root first).
    #[test]
    fn a_launch_absent_from_the_global_grant_names_the_global_grant() {
        let open = ManagerPolicyV2::default();
        let gm = vec![opus(), sonnet()];
        let missing = first_layer_missing_launch(
            &harness(),
            [layer("gm-1", "global", &gm, &open)],
            &[opus()],
        )
        .expect("a layer lacks it");
        assert_eq!(
            missing,
            MissingLaunchLayerV1::NodeGrant {
                node: "gm-1".into(),
                tier: "global".into()
            }
        );
        assert_eq!(
            missing.message(&harness()),
            "requested Harness/harness-model/any effort is missing from the global grant (portfolio node \
             gm-1): add it to that node's allowed_launches"
        );
    }

    /// A launch the parent grants but the PM grant's own list removes names
    /// the PM grant and the remedy.
    #[test]
    fn a_launch_removed_by_the_pm_grant_names_the_pm_grant() {
        let open = ManagerPolicyV2::default();
        let gm = vec![opus(), sonnet(), harness()];
        let missing = first_layer_missing_launch(
            &harness(),
            [layer("gm-1", "global", &gm, &open)],
            &[opus(), sonnet()],
        )
        .expect("a layer lacks it");
        assert_eq!(missing, MissingLaunchLayerV1::PmGrant { saved: 2 });
        assert!(
            missing.message(&harness()).contains(
                "missing from the PM grant (this project's saved manager policy, 2 entries)"
            ),
            "{}",
            missing.message(&harness())
        );
    }

    /// An intermediate node and a node's project policy are named as their
    /// own layers.
    #[test]
    fn a_portfolio_node_and_a_project_policy_are_named_as_layers() {
        let open = ManagerPolicyV2::default();
        let gm = vec![opus(), sonnet(), harness()];
        let mid = vec![opus(), sonnet()];
        let missing = first_layer_missing_launch(
            &harness(),
            [
                layer("gm-1", "global", &gm, &open),
                layer("mid-1", "swarm", &mid, &open),
            ],
            &[],
        )
        .expect("a layer lacks it");
        assert_eq!(
            missing.message(&harness()),
            "requested Harness/harness-model/any effort is missing from the portfolio node grant (node \
             mid-1, tier swarm): add it to that node's allowed_launches"
        );
        let mut narrowing = ManagerPolicyV2::default();
        narrowing.allowed_launches = vec![opus()];
        let missing =
            first_layer_missing_launch(&sonnet(), [layer("gm-1", "global", &gm, &narrowing)], &[])
                .expect("the project policy lacks it");
        assert_eq!(
            missing,
            MissingLaunchLayerV1::NodeProjectPolicy {
                node: "gm-1".into(),
                tier: "global".into(),
                policy: 1
            }
        );
        // A disjoint project policy list falls back to the grant's list
        // (portfolio_effective_launches), so it removes nothing.
        let mut disjoint = ManagerPolicyV2::default();
        disjoint.allowed_launches = vec![launch(SessionProvider::Codex, "gpt")];
        assert_eq!(
            first_layer_missing_launch(&sonnet(), [layer("gm-1", "global", &gm, &disjoint)], &[]),
            Some(MissingLaunchLayerV1::NoCommonEntry)
        );
    }

    /// With no ancestor and an empty PM list nothing grants anything; the
    /// caller's existing hint covers it.
    #[test]
    fn nothing_granted_at_any_layer_names_no_layer() {
        assert_eq!(first_layer_missing_launch(&opus(), [], &[]), None);
        assert_eq!(
            first_layer_missing_launch(&opus(), [], &[sonnet()]),
            Some(MissingLaunchLayerV1::PmGrant { saved: 1 })
        );
    }

    /// The grant page line: a PM list narrower than its parent names the
    /// removed parent entries; an empty PM list or one that removes nothing
    /// reports nothing.
    #[test]
    fn a_pm_grant_narrower_than_its_parent_names_the_removed_entries() {
        let parent = vec![opus(), sonnet(), harness()];
        let narrowing = pm_grant_narrowing(&[opus()], Some(&parent)).expect("the PM list narrows");
        assert_eq!(narrowing.parent, 3);
        assert_eq!(narrowing.removed, vec![sonnet(), harness()]);
        assert_eq!(
            narrowing.message(),
            "PM grant present: narrows its parent grant, removing 2 of 3 entries: \
             Claude/claude-sonnet-5/any effort, Harness/harness-model/any effort (an empty PM list inherits the \
             parent grant)"
        );
        assert_eq!(pm_grant_narrowing(&[], Some(&parent)), None);
        assert_eq!(pm_grant_narrowing(&parent, Some(&parent)), None);
        assert_eq!(pm_grant_narrowing(&[opus()], None), None);
    }
}
