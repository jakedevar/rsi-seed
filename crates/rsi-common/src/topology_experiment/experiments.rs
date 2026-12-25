//! Topology experiments (#7217 S2): the frozen configuration, the lifecycle
//! requests a manager sends (`AgentTopologyExperiment`) and the operator's
//! control (`TopologyExperimentList`, `TopologyExperimentControl`) and ledger
//! (`TopologyExperimentLedger`, S3).
//!
//! An experiment names one control arm (the parent starter's current shipped
//! digest) and one or more variant arms (operator-approved registry digests),
//! with fixed integer weights. Its seed, arms, weights, caps, class and parent
//! are frozen once it leaves `draft` (I7); only the per-arm state changes. The
//! daemon draws the seed at create (#7385): a caller who knows which Issues are
//! open could otherwise try seeds until those Issues hash to the arm it wants.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::assign::{GuardReadingsV1, MAX_EXPERIMENT_SHARE_BP, NotEnrolledV1};

/// The operator-only experiment RPCs (never in an agent catalog).
pub const TOPOLOGY_EXPERIMENT_OPERATOR_METHODS: [&str; 3] = [
    "TopologyExperimentList",
    "TopologyExperimentControl",
    "TopologyExperimentLedger",
];
/// Most arms one experiment may name.
pub const EXPERIMENT_MAX_ARMS: usize = 8;
/// The weights of an experiment's arms add up to this.
pub const EXPERIMENT_WEIGHT_TOTAL_BP: u32 = 10_000;
/// Longest arm name (bytes).
pub const EXPERIMENT_ARM_MAX_BYTES: usize = 32;
/// Longest experiment name (bytes); the schema enforces it.
pub const EXPERIMENT_NAME_MAX_BYTES: usize = 80;
/// Per-arm count bounds; the schema enforces them.
pub const EXPERIMENT_PER_ARM_MAX: u32 = 200;
/// Longest conclusion note (bytes).
pub const EXPERIMENT_NOTE_MAX_BYTES: usize = 2000;
/// Most recent decisions an experiment summary carries.
pub const EXPERIMENT_RECENT_DECISIONS: usize = 10;

macro_rules! string_enum {
    ($(#[$meta:meta])* $name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name { $($variant),+ }

        impl $name {
            /// The stored string.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }

            /// Inverse of [`Self::as_str`].
            #[must_use]
            pub fn parse(text: &str) -> Option<Self> {
                match text { $($text => Some(Self::$variant),)+ _ => None }
            }
        }
    };
}

string_enum!(
    /// `aa` (two identical graphs), `ab`, or a confirmation `holdout`.
    ExperimentKindV1 { Aa => "aa", Ab => "ab", Holdout => "holdout" }
);
string_enum!(
    /// The Issue class an experiment draws from; the sensitive class is never
    /// an experiment class (the schema forbids it too).
    IssueClassV1 { Interface => "interface", Ordinary => "ordinary" }
);
string_enum!(
    /// The allocation policy; only fixed weights today.
    ExperimentPolicyV1 { Fixed => "fixed" }
);
string_enum!(
    /// An arm is the control (the shipped starter) or a variant.
    ArmRoleV1 { Control => "control", Variant => "variant" }
);
string_enum!(
    /// Whether an arm enrols.
    ArmStatusV1 { Live => "live", Paused => "paused", Stopped => "stopped" }
);
string_enum!(
    /// Where an experiment is in its life.
    ExperimentStateV1 {
        Draft => "draft",
        Running => "running",
        Paused => "paused",
        Stopped => "stopped",
        Concluded => "concluded",
    }
);
string_enum!(
    /// What a conclusion records.
    ExperimentOutcomeV1 { Promote => "promote", Stop => "stop", Inconclusive => "inconclusive" }
);

/// One arm of the frozen configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExperimentArmV1 {
    /// Letters, digits, `-` or `_`, at most 32 bytes, unique in the experiment.
    pub arm: String,
    pub role: ArmRoleV1,
    /// The control's digest may be omitted on create: the daemon fills the
    /// parent's current shipped digest. A variant names an approved digest.
    #[serde(default)]
    pub digest: Option<String>,
    pub weight_bp: u32,
}

/// One arm's mutable state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArmStateV1 {
    pub status: ArmStatusV1,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// The create request's configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExperimentConfigV1 {
    pub name: String,
    pub kind: ExperimentKindV1,
    pub parent_starter: String,
    pub issue_class: IssueClassV1,
    #[serde(default = "fixed")]
    pub policy: ExperimentPolicyV1,
    pub arms: Vec<ExperimentArmV1>,
    pub max_share_bp: u32,
    pub min_per_arm: u32,
    pub max_per_arm: u32,
}

const fn fixed() -> ExperimentPolicyV1 {
    ExperimentPolicyV1::Fixed
}

impl ExperimentConfigV1 {
    /// Bounds that need no store.
    ///
    /// # Errors
    /// A stable code naming the problem.
    pub fn validate(&self) -> Result<(), &'static str> {
        let printable = |text: &str| !text.chars().any(char::is_control);
        if self.name.is_empty()
            || self.name.len() > EXPERIMENT_NAME_MAX_BYTES
            || !printable(&self.name)
        {
            return Err("experiment_invalid_name");
        }
        if self.max_share_bp > MAX_EXPERIMENT_SHARE_BP {
            return Err("experiment_share_cap_exceeded");
        }
        if self.min_per_arm == 0
            || self.max_per_arm > EXPERIMENT_PER_ARM_MAX
            || self.min_per_arm > self.max_per_arm
        {
            return Err("experiment_invalid_per_arm");
        }
        if self.arms.len() < 2 || self.arms.len() > EXPERIMENT_MAX_ARMS {
            return Err("experiment_invalid_arms");
        }
        let mut names = std::collections::HashSet::new();
        for arm in &self.arms {
            let name_ok = !arm.arm.is_empty()
                && arm.arm.len() <= EXPERIMENT_ARM_MAX_BYTES
                && arm
                    .arm
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
            if !name_ok || !names.insert(arm.arm.as_str()) {
                return Err("experiment_invalid_arms");
            }
            if arm.role == ArmRoleV1::Variant && arm.digest.is_none() {
                return Err("experiment_variant_digest_required");
            }
        }
        let controls = self
            .arms
            .iter()
            .filter(|arm| arm.role == ArmRoleV1::Control)
            .count();
        if controls != 1 {
            return Err("experiment_control_count");
        }
        let total: u64 = self.arms.iter().map(|arm| u64::from(arm.weight_bp)).sum();
        if total != u64::from(EXPERIMENT_WEIGHT_TOTAL_BP) {
            return Err("experiment_invalid_weights");
        }
        Ok(())
    }
}

/// One assignment as summarized for the TUI and the list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExperimentDecisionSummaryV1 {
    pub execution_id: Uuid,
    pub issue_number: i64,
    pub enrolled: bool,
    #[serde(default)]
    pub arm: Option<String>,
    #[serde(default)]
    pub reason: Option<NotEnrolledV1>,
    pub assigned_at: String,
}

/// One experiment as read by the operator and the managers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopologyExperimentV1 {
    pub id: Uuid,
    pub project_id: Uuid,
    pub name: String,
    pub kind: ExperimentKindV1,
    pub parent_starter: String,
    pub issue_class: IssueClassV1,
    pub seed: String,
    pub policy: ExperimentPolicyV1,
    pub arms: Vec<ExperimentArmV1>,
    pub max_share_bp: u32,
    pub min_per_arm: u32,
    pub max_per_arm: u32,
    pub arm_state: BTreeMap<String, ArmStateV1>,
    pub state: ExperimentStateV1,
    pub config_digest: String,
    pub created_by_kind: String,
    #[serde(default)]
    pub created_by_session_id: Option<Uuid>,
    pub created_at: String,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub ended_at: Option<String>,
    #[serde(default)]
    pub decision: Option<serde_json::Value>,
    pub row_version: i64,
    /// Executions assigned per arm (stored counts).
    #[serde(default)]
    pub assigned: BTreeMap<String, u32>,
    /// The newest decisions, newest first, at most ten.
    #[serde(default)]
    pub recent_decisions: Vec<ExperimentDecisionSummaryV1>,
}

/// A manager's `AgentTopologyExperiment`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum AgentTopologyExperimentRequestV1 {
    /// File a `draft`; the same configuration returns the stored draft.
    Create { config: ExperimentConfigV1 },
    Start {
        experiment_id: Uuid,
        #[serde(default)]
        expected_row_version: Option<i64>,
    },
    Pause {
        experiment_id: Uuid,
        #[serde(default)]
        expected_row_version: Option<i64>,
    },
    Resume {
        experiment_id: Uuid,
        #[serde(default)]
        expected_row_version: Option<i64>,
    },
    Stop {
        experiment_id: Uuid,
        #[serde(default)]
        expected_row_version: Option<i64>,
    },
    /// Record the promote-or-stop decision; `evidence` is the ledger summary
    /// (slice S3) the decision rests on.
    Conclude {
        experiment_id: Uuid,
        outcome: ExperimentOutcomeV1,
        #[serde(default)]
        arm: Option<String>,
        note: String,
        #[serde(default)]
        evidence: Option<serde_json::Value>,
        #[serde(default)]
        expected_row_version: Option<i64>,
    },
    List {
        #[serde(default)]
        state: Option<ExperimentStateV1>,
        #[serde(default)]
        limit: Option<u32>,
    },
    /// The outcome ledger (S3): per-arm summary, rule flags and audits;
    /// `fields: full` adds one row per enrolled execution.
    Ledger {
        experiment_id: Uuid,
        #[serde(default)]
        fields: super::LedgerFieldsV1,
    },
}

impl AgentTopologyExperimentRequestV1 {
    /// # Errors
    /// A stable code naming the malformed field.
    pub fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::Create { config } => config.validate(),
            Self::Conclude { note, .. } => {
                if note.is_empty() || note.len() > EXPERIMENT_NOTE_MAX_BYTES || note.contains('\0')
                {
                    Err("experiment_invalid_note")
                } else {
                    Ok(())
                }
            }
            Self::List { limit, .. } => match limit {
                Some(limit) if !(1..=super::VARIANT_LIST_MAX).contains(limit) => {
                    Err("experiment_invalid_limit")
                }
                _ => Ok(()),
            },
            Self::Start { .. }
            | Self::Pause { .. }
            | Self::Resume { .. }
            | Self::Stop { .. }
            | Self::Ledger { .. } => Ok(()),
        }
    }
}

/// `AgentTopologyExperiment` result: the touched experiment (one entry), a
/// newest-first page for `list`, or the experiment and its ledger for `ledger`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentTopologyExperimentResultV1 {
    pub experiments: Vec<TopologyExperimentV1>,
    #[serde(default)]
    pub deduplicated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ledger: Option<super::TopologyExperimentLedgerV1>,
}

/// Operator-only `TopologyExperimentList`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TopologyExperimentListRequestV1 {
    /// A project; omitted for every project.
    #[serde(default)]
    pub project_id: Option<Uuid>,
    #[serde(default)]
    pub state: Option<ExperimentStateV1>,
    #[serde(default)]
    pub limit: Option<u32>,
}

/// The current guard readings of one project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectGuardsV1 {
    pub project_id: Uuid,
    pub guards: GuardReadingsV1,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopologyExperimentListResultV1 {
    pub experiments: Vec<TopologyExperimentV1>,
    /// The guard readings now, one per project listed.
    #[serde(default)]
    pub guards: Vec<ProjectGuardsV1>,
}

/// The operator's control actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExperimentControlActionV1 {
    Pause,
    Resume,
    Stop,
}

/// Operator-only `TopologyExperimentControl`: pause, resume or stop any
/// experiment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TopologyExperimentControlRequestV1 {
    pub experiment_id: Uuid,
    pub action: ExperimentControlActionV1,
    #[serde(default)]
    pub expected_row_version: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopologyExperimentControlResultV1 {
    pub experiment: TopologyExperimentV1,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arm(name: &str, role: ArmRoleV1, weight_bp: u32) -> ExperimentArmV1 {
        ExperimentArmV1 {
            arm: name.into(),
            role,
            digest: (role == ArmRoleV1::Variant).then(|| format!("sha256:{name}")),
            weight_bp,
        }
    }

    fn config() -> ExperimentConfigV1 {
        ExperimentConfigV1 {
            name: "aa ordinary".into(),
            kind: ExperimentKindV1::Aa,
            parent_starter: "issue-pipeline".into(),
            issue_class: IssueClassV1::Ordinary,
            policy: ExperimentPolicyV1::Fixed,
            arms: vec![
                arm("control", ArmRoleV1::Control, 5000),
                arm("twin", ArmRoleV1::Variant, 5000),
            ],
            max_share_bp: 3000,
            min_per_arm: 20,
            max_per_arm: 20,
        }
    }

    #[test]
    fn config_bounds_are_typed() {
        assert_eq!(config().validate(), Ok(()));
        let cases: [(fn(&mut ExperimentConfigV1), &str); 6] = [
            (|c| c.max_share_bp = 3001, "experiment_share_cap_exceeded"),
            (|c| c.min_per_arm = 21, "experiment_invalid_per_arm"),
            (|c| c.arms[1].weight_bp = 4000, "experiment_invalid_weights"),
            (
                |c| c.arms[1].role = ArmRoleV1::Control,
                "experiment_control_count",
            ),
            (
                |c| c.arms[1].arm = "control".into(),
                "experiment_invalid_arms",
            ),
            (
                |c| c.arms[1].digest = None,
                "experiment_variant_digest_required",
            ),
        ];
        for (mutate, code) in cases {
            let mut changed = config();
            mutate(&mut changed);
            assert_eq!(changed.validate(), Err(code));
        }
    }

    /// #7385 F6: the daemon draws the seed; a create that names one does not
    /// decode, so no caller can pick the hash that assigns known Issues.
    #[test]
    fn a_caller_supplied_seed_does_not_decode() {
        let mut value = serde_json::to_value(config()).unwrap();
        assert!(serde_json::from_value::<ExperimentConfigV1>(value.clone()).is_ok());
        value["seed"] = "chosen-by-the-caller".into();
        assert!(serde_json::from_value::<ExperimentConfigV1>(value.clone()).is_err());
        let create = serde_json::json!({"action": "create", "config": value});
        assert!(serde_json::from_value::<AgentTopologyExperimentRequestV1>(create).is_err());
    }

    #[test]
    fn sensitive_class_and_unknown_actions_do_not_decode() {
        let mut value = serde_json::to_value(config()).unwrap();
        value["issue_class"] = "sensitive".into();
        assert!(serde_json::from_value::<ExperimentConfigV1>(value).is_err());
        assert!(
            serde_json::from_str::<AgentTopologyExperimentRequestV1>(
                r#"{"action":"promote","experiment_id":"00000000-0000-4000-8000-000000000001"}"#
            )
            .is_err()
        );
        let list: AgentTopologyExperimentRequestV1 =
            serde_json::from_str(r#"{"action":"list","state":"running"}"#).unwrap();
        assert_eq!(list.validate(), Ok(()));
        let ledger: AgentTopologyExperimentRequestV1 = serde_json::from_str(
            r#"{"action":"ledger","experiment_id":"00000000-0000-4000-8000-000000000001"}"#,
        )
        .unwrap();
        assert!(matches!(
            ledger,
            AgentTopologyExperimentRequestV1::Ledger {
                fields: crate::topology_experiment::LedgerFieldsV1::Summary,
                ..
            }
        ));
        assert_eq!(ledger.validate(), Ok(()));
    }

    #[test]
    fn state_strings_match_the_schema() {
        for state in [
            ExperimentStateV1::Draft,
            ExperimentStateV1::Running,
            ExperimentStateV1::Paused,
            ExperimentStateV1::Stopped,
            ExperimentStateV1::Concluded,
        ] {
            assert_eq!(ExperimentStateV1::parse(state.as_str()), Some(state));
            assert_eq!(serde_json::to_value(state).unwrap(), state.as_str());
        }
    }
}
