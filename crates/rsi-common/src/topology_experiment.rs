//! #8630: the variant registry; the appointed manager or the operator decides each variant.
//!
//! A *variant* is the current shipped parent starter plus a typed patch. The
//! daemon builds the definition from the patch; a proposer never writes graph
//! JSON, so review, land, gate and command nodes, reviewer triples,
//! `independence`, test filters, `close_issue` and every edge between those
//! nodes are the parent's own bytes. The patch space is node parameters only:
//!
//! * `params`: provider, model and effort of existing **session** nodes;
//! * `plan_first`: one no-commit session node before `implement`, with
//!   daemon-owned instruction text (the proposer chooses only its launch).

use serde::{Deserialize, Serialize};
use uuid::Uuid;

// #7217 S2: experiments and recorded assignment at dispatch; S3: the ledger.
pub mod assign;
pub mod experiments;
pub mod ledger;
pub use assign::*;
pub use experiments::*;
pub use ledger::*;

/// The operator-only variant RPCs (never in an agent catalog).
pub const TOPOLOGY_VARIANT_OPERATOR_METHODS: [&str; 2] =
    ["TopologyVariantList", "TopologyVariantDecide"];

/// Every variant name starts with this; the schema enforces it.
pub const VARIANT_NAME_PREFIX: &str = "xp-";
/// Longest variant name (bytes); the schema enforces it.
pub const VARIANT_NAME_MAX_BYTES: usize = 64;
/// Longest decision note (bytes); the schema enforces it.
pub const VARIANT_NOTE_MAX_BYTES: usize = 2000;
/// Most nodes one `params` patch may change.
pub const VARIANT_PATCH_MAX_NODES: usize = 8;
/// Longest model, provider or effort text in a patch (bytes).
pub const VARIANT_LAUNCH_FIELD_MAX_BYTES: usize = 96;
/// Default and maximum page size of a variant list.
pub const VARIANT_LIST_DEFAULT: u32 = 50;
pub const VARIANT_LIST_MAX: u32 = 200;

/// Where a variant is in its life. Only `Approved` may be assigned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VariantStateV1 {
    Proposed,
    Approved,
    Rejected,
    Revoked,
}

impl VariantStateV1 {
    /// The stored `state` column value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Proposed => "proposed",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Revoked => "revoked",
        }
    }

    /// Inverse of [`Self::as_str`].
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "proposed" => Some(Self::Proposed),
            "approved" => Some(Self::Approved),
            "rejected" => Some(Self::Rejected),
            "revoked" => Some(Self::Revoked),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VariantDecisionV1 {
    /// `proposed -> approved`: the digest may be assigned.
    Approve,
    /// `proposed -> rejected`: terminal.
    Reject,
    /// `approved -> revoked`: terminal; the topology row is archived.
    Revoke,
}

/// An explicit provider, model and effort.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VariantLaunchV1 {
    pub provider: String,
    pub model: String,
    pub effort: String,
}

/// One session node's launch change. Absent fields keep the parent's value;
/// at least one must be set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VariantNodeLaunchV1 {
    pub node: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

/// The typed patch over a shipped parent starter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "shape", rename_all = "snake_case", deny_unknown_fields)]
pub enum VariantPatchV1 {
    /// Change the launch of existing session nodes.
    Params { nodes: Vec<VariantNodeLaunchV1> },
    /// Add one no-commit planning session before `implement`; optionally
    /// change `implement`'s launch.
    PlanFirst {
        plan: VariantLaunchV1,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        implement: Option<VariantLaunchV1>,
    },
}

impl VariantPatchV1 {
    /// The `shape` tag, for summaries.
    #[must_use]
    pub const fn shape(&self) -> &'static str {
        match self {
            Self::Params { .. } => "params",
            Self::PlanFirst { .. } => "plan_first",
        }
    }

    /// One short line naming what the patch changes.
    #[must_use]
    pub fn summary(&self) -> String {
        fn launch(provider: &str, model: &str, effort: &str) -> String {
            format!("{provider}/{model}/{effort}")
        }
        match self {
            Self::Params { nodes } => {
                let changes: Vec<String> = nodes
                    .iter()
                    .map(|node| {
                        let mut parts = Vec::new();
                        if let Some(provider) = &node.provider {
                            parts.push(format!("provider={provider}"));
                        }
                        if let Some(model) = &node.model {
                            parts.push(format!("model={model}"));
                        }
                        if let Some(effort) = &node.effort {
                            parts.push(format!("effort={effort}"));
                        }
                        format!("{} {}", node.node, parts.join(" "))
                    })
                    .collect();
                format!("params: {}", changes.join("; "))
            }
            Self::PlanFirst { plan, implement } => {
                let mut text = format!(
                    "plan_first: plan {}",
                    launch(&plan.provider, &plan.model, &plan.effort)
                );
                if let Some(implement) = implement {
                    text.push_str(&format!(
                        "; implement {}",
                        launch(&implement.provider, &implement.model, &implement.effort)
                    ));
                }
                text
            }
        }
    }

    /// Bounds a decoded patch must satisfy before the daemon builds from it.
    ///
    /// # Errors
    /// A stable code naming the problem.
    pub fn validate(&self) -> Result<(), &'static str> {
        let field_ok = |text: &str| {
            !text.is_empty()
                && text.len() <= VARIANT_LAUNCH_FIELD_MAX_BYTES
                && !text.chars().any(char::is_control)
        };
        let launch_ok = |launch: &VariantLaunchV1| {
            field_ok(&launch.provider) && field_ok(&launch.model) && field_ok(&launch.effort)
        };
        match self {
            Self::Params { nodes } => {
                if nodes.is_empty() || nodes.len() > VARIANT_PATCH_MAX_NODES {
                    return Err("variant_patch_invalid_nodes");
                }
                for node in nodes {
                    let fields = [&node.provider, &node.model, &node.effort];
                    if !field_ok(&node.node)
                        || fields.iter().all(|field| field.is_none())
                        || fields
                            .iter()
                            .any(|field| field.as_deref().is_some_and(|text| !field_ok(text)))
                    {
                        return Err("variant_patch_invalid_launch");
                    }
                }
                let mut seen = std::collections::HashSet::new();
                if !nodes.iter().all(|node| seen.insert(node.node.as_str())) {
                    return Err("variant_patch_duplicate_node");
                }
                Ok(())
            }
            Self::PlanFirst { plan, implement } => {
                if launch_ok(plan) && implement.as_ref().is_none_or(launch_ok) {
                    Ok(())
                } else {
                    Err("variant_patch_invalid_launch")
                }
            }
        }
    }
}

/// One registry row as read by the operator and the managers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopologyVariantV1 {
    pub id: Uuid,
    pub project_id: Uuid,
    pub name: String,
    /// Canonical digest of the built definition.
    pub definition_digest: String,
    pub parent_starter: String,
    /// The parent's shipped digest when the variant was built.
    pub parent_digest: String,
    /// Whether the parent's shipped digest is still `parent_digest`; a
    /// drifted variant must be proposed again.
    pub parent_current: bool,
    pub patch: VariantPatchV1,
    /// One line naming what the patch changes.
    pub summary: String,
    pub state: VariantStateV1,
    #[serde(default)]
    pub proposed_by_session_id: Option<Uuid>,
    pub proposed_at: String,
    #[serde(default)]
    pub decided_at: Option<String>,
    // #8630: the deciding manager session; None is the operator.
    #[serde(default)]
    pub decided_by_session_id: Option<Uuid>,
    #[serde(default)]
    pub decision_note: Option<String>,
    /// The operator-owned topology row created on approval.
    #[serde(default)]
    pub topology_id: Option<Uuid>,
    pub row_version: i64,
}

/// Operator `TopologyVariantList` and manager `AgentTopologyVariantList`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TopologyVariantListRequestV1 {
    /// A project; the operator's list omits it for every project. A manager's
    /// list is always its own project's.
    #[serde(default)]
    pub project_id: Option<Uuid>,
    #[serde(default)]
    pub state: Option<VariantStateV1>,
    #[serde(default)]
    pub limit: Option<u32>,
}

impl TopologyVariantListRequestV1 {
    /// # Errors
    /// `variant_invalid_limit` when the limit is outside `1..=VARIANT_LIST_MAX`.
    pub fn validated_limit(&self) -> Result<u32, &'static str> {
        match self.limit {
            None => Ok(VARIANT_LIST_DEFAULT),
            Some(limit) if (1..=VARIANT_LIST_MAX).contains(&limit) => Ok(limit),
            Some(_) => Err("variant_invalid_limit"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopologyVariantListResultV1 {
    pub variants: Vec<TopologyVariantV1>,
}

/// Operator-only `TopologyVariantDecide`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TopologyVariantDecideRequestV1 {
    pub variant_id: Uuid,
    pub decision: VariantDecisionV1,
    /// The `row_version` the operator read; a stale value is refused.
    pub expected_row_version: i64,
    #[serde(default)]
    pub note: Option<String>,
}

impl TopologyVariantDecideRequestV1 {
    /// # Errors
    /// `variant_note_too_long` or `variant_note_invalid`.
    pub fn validate(&self) -> Result<(), &'static str> {
        match self.note.as_deref() {
            Some(note) if note.len() > VARIANT_NOTE_MAX_BYTES => Err("variant_note_too_long"),
            Some(note) if note.contains('\0') => Err("variant_note_invalid"),
            _ => Ok(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopologyVariantDecideResultV1 {
    pub variant: TopologyVariantV1,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum AgentTopologyVariantRequestV1 {
    Propose {
        /// `xp-` followed by letters, digits, `-` or `_`, at most 64 bytes.
        name: String,
        /// One of `issue-pipeline`, `issue-pipeline-reviewed`,
        /// `issue-pipeline-post-review`.
        parent_starter: String,
        patch: VariantPatchV1,
    },
    List {
        #[serde(default)]
        state: Option<VariantStateV1>,
        #[serde(default)]
        limit: Option<u32>,
    },
    Decide {
        variant_id: Uuid,
        decision: VariantDecisionV1,
        expected_row_version: i64,
        #[serde(default)]
        note: Option<String>,
    },
}

impl AgentTopologyVariantRequestV1 {
    /// # Errors
    /// A stable code naming the malformed field.
    pub fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::Propose { name, patch, .. } => {
                let body = name.strip_prefix(VARIANT_NAME_PREFIX);
                let name_ok = name.len() <= VARIANT_NAME_MAX_BYTES
                    && body.is_some_and(|body| {
                        !body.is_empty()
                            && body
                                .chars()
                                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                    });
                if !name_ok {
                    return Err("variant_invalid_name");
                }
                patch.validate()
            }
            Self::List { limit, .. } => match limit {
                Some(limit) if !(1..=VARIANT_LIST_MAX).contains(limit) => {
                    Err("variant_invalid_limit")
                }
                _ => Ok(()),
            },
            Self::Decide { note, .. } => match note.as_deref() {
                Some(note) if note.len() > VARIANT_NOTE_MAX_BYTES => Err("variant_note_too_long"),
                Some(note) if note.contains('\0') => Err("variant_note_invalid"),
                _ => Ok(()),
            },
        }
    }
}

/// `AgentTopologyVariant` result: the filed or deduplicated variant (one
/// entry) for `propose`, a newest-first page for `list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentTopologyVariantResultV1 {
    pub variants: Vec<TopologyVariantV1>,
    #[serde(default)]
    pub deduplicated: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_round_trips_and_refuses_unknown_fields() {
        let patch: VariantPatchV1 = serde_json::from_str(
            r#"{"shape":"params","nodes":[{"node":"implement","effort":"medium"}]}"#,
        )
        .unwrap();
        assert_eq!(patch.validate(), Ok(()));
        assert_eq!(patch.summary(), "params: implement effort=medium");
        assert!(
            serde_json::from_str::<VariantPatchV1>(
                r#"{"shape":"params","nodes":[{"node":"land","step":{"kind":"land"}}]}"#
            )
            .is_err()
        );
        assert!(serde_json::from_str::<VariantPatchV1>(r#"{"shape":"graph","nodes":[]}"#).is_err());
    }

    #[test]
    fn patch_bounds_are_typed() {
        let node = |name: &str| VariantNodeLaunchV1 {
            node: name.into(),
            provider: None,
            model: None,
            effort: Some("low".into()),
        };
        assert_eq!(
            VariantPatchV1::Params { nodes: vec![] }.validate(),
            Err("variant_patch_invalid_nodes")
        );
        assert_eq!(
            VariantPatchV1::Params {
                nodes: vec![VariantNodeLaunchV1 {
                    effort: None,
                    ..node("implement")
                }]
            }
            .validate(),
            Err("variant_patch_invalid_launch")
        );
        assert_eq!(
            VariantPatchV1::Params {
                nodes: vec![node("fix"), node("fix")]
            }
            .validate(),
            Err("variant_patch_duplicate_node")
        );
    }

    #[test]
    fn propose_name_must_be_an_xp_name() {
        let patch = VariantPatchV1::PlanFirst {
            plan: VariantLaunchV1 {
                provider: "claude".into(),
                model: "claude-opus-5-5".into(),
                effort: "high".into(),
            },
            implement: None,
        };
        for (name, ok) in [
            ("xp-plan-first", true),
            ("plan-first", false),
            ("xp-", false),
            ("xp-bad name", false),
        ] {
            let request = AgentTopologyVariantRequestV1::Propose {
                name: name.into(),
                parent_starter: "issue-pipeline".into(),
                patch: patch.clone(),
            };
            assert_eq!(request.validate().is_ok(), ok, "{name}");
        }
        let list: AgentTopologyVariantRequestV1 =
            serde_json::from_str(r#"{"action":"list","state":"approved","limit":5}"#).unwrap();
        assert_eq!(list.validate(), Ok(()));
        assert!(
            serde_json::from_str::<AgentTopologyVariantRequestV1>(
                r#"{"action":"list","name":"x"}"#
            )
            .is_err()
        );
    }

    #[test]
    fn decide_decodes_every_decision_and_bounds_its_note() {
        for decision in ["approve", "reject", "revoke"] {
            let request: AgentTopologyVariantRequestV1 =
                serde_json::from_value(serde_json::json!({
                    "action": "decide",
                    "variant_id": Uuid::from_u128(7),
                    "decision": decision,
                    "expected_row_version": 1,
                    "note": "measured"
                }))
                .unwrap();
            assert_eq!(request.validate(), Ok(()), "{decision}");
        }
        let long = AgentTopologyVariantRequestV1::Decide {
            variant_id: Uuid::from_u128(7),
            decision: VariantDecisionV1::Approve,
            expected_row_version: 1,
            note: Some("x".repeat(VARIANT_NOTE_MAX_BYTES + 1)),
        };
        assert_eq!(long.validate(), Err("variant_note_too_long"));
        assert!(
            serde_json::from_value::<AgentTopologyVariantRequestV1>(serde_json::json!({
                "action": "decide",
                "variant_id": Uuid::from_u128(7),
                "decision": "approve"
            }))
            .is_err()
        );
    }

    #[test]
    fn state_strings_match_the_schema() {
        for state in [
            VariantStateV1::Proposed,
            VariantStateV1::Approved,
            VariantStateV1::Rejected,
            VariantStateV1::Revoked,
        ] {
            assert_eq!(VariantStateV1::parse(state.as_str()), Some(state));
            assert_eq!(
                serde_json::to_value(state).unwrap(),
                serde_json::json!(state.as_str())
            );
        }
    }
}
