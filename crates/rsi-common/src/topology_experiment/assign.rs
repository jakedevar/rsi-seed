//! Recorded assignment at dispatch (#7217 S2, invariants I3, I4 and I5).
//!
//! [`assign`] is a pure, integer-only function of an [`AssignInputsV1`]: the
//! experiment's frozen configuration, the per-arm readings the daemon took
//! from the store, the trailing-window counts, the guard readings and a
//! SHA-256 of the seed and the Issue id. The daemon writes the inputs and the
//! decision together under [`EXPERIMENT_INPUT_KEY`] in the execution's
//! `input_json` when it accepts the execution, so any later reader (the ledger
//! replay audit, the TUI) recomputes every decision from its record alone.
//!
//! Enrolment is decided before an arm is drawn (I3): whether an Issue is
//! enrolled never depends on the arm it would get.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{ArmRoleV1, ArmStatusV1, ExperimentPolicyV1, ExperimentStateV1, IssueClassV1};

/// The reserved execution input key that carries the assignment record. The
/// executor strips it from node inputs; an agent request may not supply it.
pub const EXPERIMENT_INPUT_KEY: &str = "_rsi_experiment";
/// Experimental arms take at most this share of dispatches, in basis points
/// (I3). An experiment may set a lower cap, never a higher one.
pub const MAX_EXPERIMENT_SHARE_BP: u32 = 3000;
/// No Issue is enrolled while a QA red is at least this old (I4).
pub const QA_RED_PAUSE_SECS: i64 = 21_600;
/// No Issue is enrolled while the median queue wait exceeds this (I4).
pub const QUEUE_WAIT_PAUSE_SECS: i64 = 10_800;
/// The trailing window of the share-cap counts.
pub const SHARE_WINDOW_SECS: i64 = 7 * 86_400;
/// The trailing window of the median queue wait.
pub const QUEUE_WAIT_WINDOW_SECS: i64 = 86_400;
/// The hash domain tag.
pub const HASH_DOMAIN: &str = "rsi-xp-v1";
/// The record version.
pub const ASSIGNMENT_RECORD_VERSION: u32 = 1;

/// Why an arm cannot be drawn although its configured status may be `live`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArmHoldV1 {
    /// The variant was revoked, or its topology row is archived (I6).
    ArmRevoked,
    /// The variant's parent digest is not the parent's current shipped digest.
    ParentDrift,
    /// The dispatching seat's grant lacks one of the arm's launches.
    LaunchNotGranted,
}

/// One arm as frozen in the experiment plus what the daemon read for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArmReadingV1 {
    pub arm: String,
    pub role: ArmRoleV1,
    pub digest: String,
    pub weight_bp: u32,
    /// The arm's state in `arm_state_json` when the decision was taken.
    pub status: ArmStatusV1,
    /// A hold the daemon found, or `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold: Option<ArmHoldV1>,
    /// Executions already assigned to this arm (stored counts).
    pub assigned: u32,
}

/// The trailing-window counts of the project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShareWindowV1 {
    /// RFC3339 start of the window.
    pub since: String,
    /// Issue-bearing executions of the project created in the window.
    pub dispatched: u32,
    /// Of those, the ones enrolled in a variant arm.
    pub experimental: u32,
}

/// The guard readings and the constants they were judged against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuardReadingsV1 {
    /// Age of the first red QA run after the newest green one; 0 when green.
    pub qa_red_age_secs: i64,
    /// Median of `COALESCE(admitted_at, now) - enqueued_at` over the trailing
    /// 24 h of entries; 0 when there were none.
    pub median_queue_wait_secs: i64,
    pub qa_red_pause_secs: i64,
    pub queue_wait_pause_secs: i64,
}

impl GuardReadingsV1 {
    /// Readings judged against the shipped constants.
    #[must_use]
    pub const fn new(qa_red_age_secs: i64, median_queue_wait_secs: i64) -> Self {
        Self {
            qa_red_age_secs,
            median_queue_wait_secs,
            qa_red_pause_secs: QA_RED_PAUSE_SECS,
            queue_wait_pause_secs: QUEUE_WAIT_PAUSE_SECS,
        }
    }
}

/// Every input of [`assign`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssignInputsV1 {
    pub v: u32,
    pub experiment_id: Uuid,
    pub config_digest: String,
    pub experiment_state: ExperimentStateV1,
    pub experiment_class: IssueClassV1,
    pub seed: String,
    pub policy: ExperimentPolicyV1,
    /// The experiment's own cap; the effective cap is never above
    /// [`MAX_EXPERIMENT_SHARE_BP`].
    pub max_share_bp: u32,
    pub max_per_arm: u32,
    pub arms: Vec<ArmReadingV1>,
    pub issue_id: Uuid,
    pub issue_number: i64,
    /// The Issue's class, `None` when it has no class label or is excluded.
    #[serde(default)]
    pub issue_class: Option<IssueClassV1>,
    /// Why the Issue is excluded from every experiment (section 5), or `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excluded: Option<String>,
    pub window: ShareWindowV1,
    pub guards: GuardReadingsV1,
}

/// Why an Issue is not enrolled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotEnrolledV1 {
    NoRunningExperiment,
    Excluded,
    ClassMismatch,
    QaRedOver6h,
    QueueWaitOver180m,
    ShareCap,
    ArmsExhausted,
    ArmRevoked,
    ParentDrift,
    LaunchNotGranted,
}

impl NotEnrolledV1 {
    /// The stable code.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoRunningExperiment => "no_running_experiment",
            Self::Excluded => "excluded",
            Self::ClassMismatch => "class_mismatch",
            Self::QaRedOver6h => "qa_red_over_6h",
            Self::QueueWaitOver180m => "queue_wait_over_180m",
            Self::ShareCap => "share_cap",
            Self::ArmsExhausted => "arms_exhausted",
            Self::ArmRevoked => "arm_revoked",
            Self::ParentDrift => "parent_drift",
            Self::LaunchNotGranted => "launch_not_granted",
        }
    }
}

/// The decision [`assign`] returns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssignDecisionV1 {
    pub enrolled: bool,
    /// The drawn arm, when enrolled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arm: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<ArmRoleV1>,
    /// Why not, when not enrolled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<NotEnrolledV1>,
}

impl AssignDecisionV1 {
    const fn not(reason: NotEnrolledV1) -> Self {
        Self {
            enrolled: false,
            arm: None,
            role: None,
            reason: Some(reason),
        }
    }

    /// Whether the decision sends the Issue to a variant arm.
    #[must_use]
    pub fn experimental(&self) -> bool {
        self.enrolled && self.role == Some(ArmRoleV1::Variant)
    }
}

/// The record written under [`EXPERIMENT_INPUT_KEY`]: every input, the
/// decision, when it was taken, and the control's resolved review policy that
/// the execution is governed by (I2).
///
/// Inputs and decision are flattened into one object, so `experiment_id`,
/// `enrolled`, `arm` and `role` sit at the top level where the store's
/// execution-experiment index and the count queries read them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExperimentAssignmentV1 {
    #[serde(flatten)]
    pub inputs: AssignInputsV1,
    #[serde(flatten)]
    pub decision: AssignDecisionV1,
    pub assigned_at: String,
    /// Filled by the daemon when it accepts the execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_review_policy: Option<String>,
}

impl ExperimentAssignmentV1 {
    /// Whether the stored decision is what [`assign`] gives for the stored
    /// inputs (the replay audit).
    #[must_use]
    pub fn replays(&self) -> bool {
        assign(&self.inputs) == self.decision
    }
}

/// `SHA-256("rsi-xp-v1" ‖ seed ‖ ":" ‖ issue_uuid_lowercase)`, first 8 bytes,
/// big-endian.
#[must_use]
pub fn hash_prefix(seed: &str, issue_id: Uuid) -> u64 {
    let mut hasher = Sha256::new();
    hasher.update(HASH_DOMAIN.as_bytes());
    hasher.update(seed.as_bytes());
    hasher.update(b":");
    hasher.update(
        issue_id
            .hyphenated()
            .to_string()
            .to_ascii_lowercase()
            .as_bytes(),
    );
    let digest = hasher.finalize();
    let mut prefix = [0u8; 8];
    prefix.copy_from_slice(&digest[..8]);
    u64::from_be_bytes(prefix)
}

/// The share-cap check (I3), conservative: it counts this Issue as
/// experimental before any arm is drawn.
#[must_use]
pub fn within_share_cap(window: &ShareWindowV1, max_share_bp: u32) -> bool {
    let cap = u64::from(max_share_bp.min(MAX_EXPERIMENT_SHARE_BP));
    (u64::from(window.experimental) + 1) * 10_000 <= cap * (u64::from(window.dispatched) + 1)
}

/// The pure assignment function (I5).
#[must_use]
pub fn assign(inputs: &AssignInputsV1) -> AssignDecisionV1 {
    if inputs.experiment_state != ExperimentStateV1::Running {
        return AssignDecisionV1::not(NotEnrolledV1::NoRunningExperiment);
    }
    if inputs.excluded.is_some() {
        return AssignDecisionV1::not(NotEnrolledV1::Excluded);
    }
    if inputs.issue_class != Some(inputs.experiment_class) {
        return AssignDecisionV1::not(NotEnrolledV1::ClassMismatch);
    }
    if inputs.guards.qa_red_age_secs >= inputs.guards.qa_red_pause_secs {
        return AssignDecisionV1::not(NotEnrolledV1::QaRedOver6h);
    }
    if inputs.guards.median_queue_wait_secs > inputs.guards.queue_wait_pause_secs {
        return AssignDecisionV1::not(NotEnrolledV1::QueueWaitOver180m);
    }
    if !within_share_cap(&inputs.window, inputs.max_share_bp) {
        return AssignDecisionV1::not(NotEnrolledV1::ShareCap);
    }
    let open =
        |arm: &&ArmReadingV1| arm.status == ArmStatusV1::Live && arm.assigned < inputs.max_per_arm;
    let drawable: Vec<&ArmReadingV1> = inputs
        .arms
        .iter()
        .filter(open)
        .filter(|arm| arm.hold.is_none() && arm.weight_bp > 0)
        .collect();
    if !drawable.iter().any(|arm| arm.role == ArmRoleV1::Variant) {
        // Name a variant arm's hold (a revoked arm is also paused) before plain
        // exhaustion.
        let held = inputs
            .arms
            .iter()
            .filter(|arm| arm.role == ArmRoleV1::Variant)
            .find_map(|arm| arm.hold);
        return AssignDecisionV1::not(match held {
            Some(ArmHoldV1::ParentDrift) => NotEnrolledV1::ParentDrift,
            Some(ArmHoldV1::ArmRevoked) => NotEnrolledV1::ArmRevoked,
            Some(ArmHoldV1::LaunchNotGranted) => NotEnrolledV1::LaunchNotGranted,
            None => NotEnrolledV1::ArmsExhausted,
        });
    }
    let total: u64 = drawable.iter().map(|arm| u64::from(arm.weight_bp)).sum();
    let u = hash_prefix(&inputs.seed, inputs.issue_id);
    // pick = (u * W) >> 64, in [0, W).
    let pick = u64::try_from((u128::from(u) * u128::from(total)) >> 64).unwrap_or(0);
    let mut cumulative = 0u64;
    for arm in &drawable {
        cumulative += u64::from(arm.weight_bp);
        if pick < cumulative {
            return AssignDecisionV1 {
                enrolled: true,
                arm: Some(arm.arm.clone()),
                role: Some(arm.role),
                reason: None,
            };
        }
    }
    AssignDecisionV1::not(NotEnrolledV1::ArmsExhausted)
}

#[cfg(test)]
#[path = "assign_tests.rs"]
mod tests;
