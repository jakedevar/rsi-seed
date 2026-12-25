//! The outcome ledger of a topology experiment (#7217 S3).
//!
//! One [`ExperimentLedgerRowV1`] per enrolled execution, derived on read from
//! the rows that already exist (node attempts, topology events, queue entries,
//! jobs, model invocations); no ledger table. A value the store cannot supply
//! is `None` with a typed reason in `unavailable`, never 0.
//!
//! [`summarize`] is pure: it turns the rows into one [`ArmLedgerSummaryV1`] per
//! arm and evaluates the section 7.4 rules of the research report against the
//! control (the A/A envelope, and the A/B promote and stop rules). The rules
//! only report; a manager records the decision with `conclude`, whose evidence
//! is this summary.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{ArmRoleV1, ExperimentArmV1, ExperimentKindV1, ExperimentStateV1};

/// Most execution ids an audit names.
pub const LEDGER_AUDIT_MAX_IDS: usize = 20;
/// Per-execution costs below this are read as this in the geometric mean, so a
/// zero-cost row cannot make the mean zero.
pub const LEDGER_COST_FLOOR_USD: f64 = 0.01;
/// Promote rule 3: P(clean rate at least control - 0.10) must reach 0.90.
pub const PROMOTE_CLEAN_MARGIN: f64 = 0.10;
pub const PROMOTE_CLEAN_PROBABILITY: f64 = 0.90;
/// Stop rule 5: P(clean rate below control - 0.15) at 0.95 after 15 executions.
pub const STOP_CLEAN_MARGIN: f64 = 0.15;
pub const STOP_CLEAN_PROBABILITY: f64 = 0.95;
pub const STOP_MIN_SETTLED: u32 = 15;
/// What this ledger does not evaluate yet; a reader must not take their
/// absence for a clean record.
pub const LEDGER_UNEVALUATED: [&str; 3] = ["qa_red_attribution", "revert", "automatic_arm_pause"];

const POSTERIOR_GRID: usize = 2000;

/// How much of the ledger a read returns.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LedgerFieldsV1 {
    /// The per-arm summary and the audits.
    #[default]
    Summary,
    /// Also one row per enrolled execution.
    Full,
}

/// Where an execution's model cost came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostSourceV1 {
    /// Every session's model invocations were all costed.
    Invocations,
    /// Every session's own `cost_usd`.
    Sessions,
    /// Some sessions of each.
    Mixed,
}

/// One enrolled execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExperimentLedgerRowV1 {
    pub execution_id: Uuid,
    pub issue_number: i64,
    pub arm: String,
    pub role: ArmRoleV1,
    /// The execution's status.
    pub status: String,
    /// Succeeded, failed or cancelled.
    pub settled: bool,
    pub assigned_at: String,
    /// Wall time of the session and review attempts that ran, less their
    /// build-admission and on-call waits.
    pub node_active_secs: i64,
    pub build_wait_secs: i64,
    pub on_call_wait_secs: i64,
    /// `node_waiting_on_decision` events.
    pub on_call_questions: u32,
    /// Sum over the execution's gate entries of `admitted_at - enqueued_at`
    /// (an entry that ended without admission waited until it ended).
    #[serde(default)]
    pub queue_wait_secs: Option<i64>,
    /// Sum of `finished_at - admitted_at` over admitted entries.
    #[serde(default)]
    pub gate_wall_secs: Option<i64>,
    pub gate_entries: u32,
    pub published: bool,
    #[serde(default)]
    pub landed_sha: Option<String>,
    #[serde(default)]
    pub model_cost_usd: Option<f64>,
    #[serde(default)]
    pub cost_source: Option<CostSourceV1>,
    pub scoped_test_runs: u32,
    pub scoped_test_red_runs: u32,
    pub scoped_test_secs: i64,
    /// Typed refusal codes of the land attempts and the gate entries.
    #[serde(default)]
    pub refusals: Vec<String>,
    /// A repair-class node ran (`repair*`, `pre_fix`, `pre_land_repair*`).
    pub repair_attempted: bool,
    /// A `pre_review`, `repair_review` or `pre_land_review*` node ran.
    pub review_route: bool,
    /// Published, no repair-class node, no refused or failed entry and no
    /// on-call question; `None` until the execution settles.
    #[serde(default)]
    pub clean_landing: Option<bool>,
    /// Why a `None` value above is missing.
    #[serde(default)]
    pub unavailable: Vec<String>,
}

/// The noise envelope of report section 7.4 at one per-arm sample size.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EnvelopeV1 {
    pub per_arm: u32,
    pub cost_ratio_low: f64,
    pub cost_ratio_high: f64,
    pub scoped_test_runs_delta: f64,
    pub clean_points: u32,
}

/// The envelope that applies to `per_arm` settled executions in each arm:
/// the largest tabulated size not above it, `None` below 20.
#[must_use]
pub const fn envelope_for(per_arm: u32) -> Option<EnvelopeV1> {
    let (per_arm, low, high, runs, points) = match per_arm {
        80.. => (80, 0.72, 1.36, 0.36, 8),
        40.. => (40, 0.63, 1.59, 0.53, 12),
        20.. => (20, 0.53, 1.95, 0.75, 15),
        _ => return None,
    };
    Some(EnvelopeV1 {
        per_arm,
        cost_ratio_low: low,
        cost_ratio_high: high,
        scoped_test_runs_delta: runs,
        clean_points: points,
    })
}

/// One arm, with its comparison to the control (variant arms only).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArmLedgerSummaryV1 {
    pub arm: String,
    pub role: ArmRoleV1,
    pub enrolled: u32,
    pub settled: u32,
    /// Settled executions whose cost is available.
    pub cost_n: u32,
    #[serde(default)]
    pub geo_mean_cost_usd: Option<f64>,
    #[serde(default)]
    pub cost_ratio: Option<f64>,
    pub clean_landings: u32,
    #[serde(default)]
    pub clean_rate: Option<f64>,
    /// P(clean rate at least control - 0.10), Beta(1,1) priors.
    #[serde(default)]
    pub p_clean_noninferior: Option<f64>,
    /// P(clean rate below control - 0.15).
    #[serde(default)]
    pub p_clean_inferior: Option<f64>,
    #[serde(default)]
    pub scoped_test_runs_per_execution: Option<f64>,
    #[serde(default)]
    pub scoped_test_runs_delta: Option<f64>,
    #[serde(default)]
    pub on_call_questions_per_execution: Option<f64>,
    #[serde(default)]
    pub median_node_active_secs: Option<i64>,
    #[serde(default)]
    pub median_queue_wait_secs: Option<i64>,
    #[serde(default)]
    pub median_gate_wall_secs: Option<i64>,
    /// The envelope at the smaller of this arm's and the control's settled
    /// counts.
    #[serde(default)]
    pub envelope: Option<EnvelopeV1>,
    /// A/A: cost ratio, clean-rate difference and `scoped_test` runs all
    /// inside the envelope (rule 1).
    #[serde(default)]
    pub inside_envelope: Option<bool>,
    /// A/B or holdout: rule 3's cost, clean and `scoped_test` terms hold.
    /// Attributed QA reds and reverts are not evaluated here
    /// ([`LEDGER_UNEVALUATED`]).
    #[serde(default)]
    pub promote_rules_met: Option<bool>,
    /// A/B or holdout: rule 5's clean-rate stop term holds.
    #[serde(default)]
    pub stop_rule_met: Option<bool>,
}

/// The replay and counts audits (I5); both must be 0 for a run to count.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerAuditsV1 {
    /// Assignment records read, enrolled or not.
    pub records: u32,
    /// Records whose stored decision is not what `assign` gives for their
    /// stored inputs, or that do not decode.
    pub replay_mismatches: u32,
    /// Records whose per-arm or window counts differ from the executions
    /// created before their `assigned_at`.
    pub counts_mismatches: u32,
    /// The first mismatching executions.
    #[serde(default)]
    pub mismatched_execution_ids: Vec<Uuid>,
}

/// One experiment's ledger.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TopologyExperimentLedgerV1 {
    pub experiment_id: Uuid,
    pub name: String,
    pub kind: ExperimentKindV1,
    pub state: ExperimentStateV1,
    pub evaluated_at: String,
    pub arms: Vec<ArmLedgerSummaryV1>,
    pub audits: LedgerAuditsV1,
    /// Every enrolled execution, oldest first; empty for `fields: summary`.
    #[serde(default)]
    pub rows: Vec<ExperimentLedgerRowV1>,
    /// What this ledger does not evaluate ([`LEDGER_UNEVALUATED`]).
    #[serde(default)]
    pub unevaluated: Vec<String>,
}

/// Operator-only `TopologyExperimentLedger`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TopologyExperimentLedgerRequestV1 {
    pub experiment_id: Uuid,
    #[serde(default)]
    pub fields: LedgerFieldsV1,
}

/// Geometric mean of `costs`, each floored at [`LEDGER_COST_FLOOR_USD`].
#[must_use]
pub fn geometric_mean(costs: &[f64]) -> Option<f64> {
    if costs.is_empty() {
        return None;
    }
    let sum: f64 = costs
        .iter()
        .map(|cost| cost.max(LEDGER_COST_FLOOR_USD).ln())
        .sum();
    #[allow(clippy::cast_precision_loss)]
    Some((sum / costs.len() as f64).exp())
}

/// The median; the lower-middle mean for an even count.
#[must_use]
pub fn median(mut values: Vec<i64>) -> Option<i64> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let middle = values.len() / 2;
    Some(if values.len() % 2 == 1 {
        values[middle]
    } else {
        (values[middle - 1] + values[middle]) / 2
    })
}

/// Normalized Beta(1 + clean, 1 + n - clean) masses on a fixed grid of
/// midpoints, so the result is the same on every platform's IEEE doubles.
fn beta_masses(clean: u32, n: u32) -> Vec<f64> {
    let a = f64::from(clean);
    let b = f64::from(n.saturating_sub(clean));
    #[allow(clippy::cast_precision_loss)]
    let grid = POSTERIOR_GRID as f64;
    let logs: Vec<f64> = (0..POSTERIOR_GRID)
        .map(|i| {
            #[allow(clippy::cast_precision_loss)]
            let x = (i as f64 + 0.5) / grid;
            a * x.ln() + b * (1.0 - x).ln()
        })
        .collect();
    let top = logs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let weights: Vec<f64> = logs.iter().map(|log| (log - top).exp()).collect();
    let total: f64 = weights.iter().sum();
    weights.into_iter().map(|w| w / total).collect()
}

/// P(arm clean rate >= control clean rate - `margin`) under independent
/// Beta(1,1) priors, integrated on a fixed grid.
#[must_use]
pub fn p_clean_at_least(
    arm_clean: u32,
    arm_n: u32,
    control_clean: u32,
    control_n: u32,
    margin: f64,
) -> f64 {
    let arm = beta_masses(arm_clean, arm_n);
    let control = beta_masses(control_clean, control_n);
    // suffix[j] = P(arm grid point index >= j).
    let mut suffix = vec![0.0; POSTERIOR_GRID + 1];
    for j in (0..POSTERIOR_GRID).rev() {
        suffix[j] = suffix[j + 1] + arm[j];
    }
    #[allow(clippy::cast_precision_loss)]
    let grid = POSTERIOR_GRID as f64;
    control
        .iter()
        .enumerate()
        .map(|(i, mass)| {
            #[allow(clippy::cast_precision_loss)]
            let threshold = (i as f64 + 0.5) / grid - margin;
            // x_j >= threshold  <=>  j >= threshold * grid - 0.5
            let first = (threshold * grid - 0.5).ceil();
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let first = if first <= 0.0 {
                0
            } else {
                (first as usize).min(POSTERIOR_GRID)
            };
            mass * suffix[first]
        })
        .sum()
}

struct ArmTotals {
    enrolled: u32,
    settled: u32,
    costs: Vec<f64>,
    clean: u32,
    runs: u32,
    questions: u32,
    node: Vec<i64>,
    queue: Vec<i64>,
    gate: Vec<i64>,
}

fn totals(arm: &str, rows: &[ExperimentLedgerRowV1]) -> ArmTotals {
    let mut totals = ArmTotals {
        enrolled: 0,
        settled: 0,
        costs: Vec::new(),
        clean: 0,
        runs: 0,
        questions: 0,
        node: Vec::new(),
        queue: Vec::new(),
        gate: Vec::new(),
    };
    for row in rows.iter().filter(|row| row.arm == arm) {
        totals.enrolled += 1;
        if !row.settled {
            continue;
        }
        totals.settled += 1;
        totals.costs.extend(row.model_cost_usd);
        totals.clean += u32::from(row.clean_landing == Some(true));
        totals.runs += row.scoped_test_runs;
        totals.questions += row.on_call_questions;
        totals.node.push(row.node_active_secs);
        totals.queue.extend(row.queue_wait_secs);
        totals.gate.extend(row.gate_wall_secs);
    }
    totals
}

fn per_execution(count: u32, settled: u32) -> Option<f64> {
    (settled > 0).then(|| f64::from(count) / f64::from(settled))
}

/// The per-arm summary and the section 7.4 rule evaluation against the
/// control arm. Only settled executions are compared.
#[must_use]
pub fn summarize(
    kind: ExperimentKindV1,
    arms: &[ExperimentArmV1],
    rows: &[ExperimentLedgerRowV1],
) -> Vec<ArmLedgerSummaryV1> {
    let control = arms
        .iter()
        .find(|arm| arm.role == ArmRoleV1::Control)
        .map(|arm| totals(&arm.arm, rows));
    let control_mean = control
        .as_ref()
        .and_then(|totals| geometric_mean(&totals.costs));
    arms.iter()
        .map(|arm| {
            let own = totals(&arm.arm, rows);
            let mean = geometric_mean(&own.costs);
            let runs = per_execution(own.runs, own.settled);
            let mut summary = ArmLedgerSummaryV1 {
                arm: arm.arm.clone(),
                role: arm.role,
                enrolled: own.enrolled,
                settled: own.settled,
                cost_n: u32::try_from(own.costs.len()).unwrap_or(u32::MAX),
                geo_mean_cost_usd: mean,
                cost_ratio: None,
                clean_landings: own.clean,
                clean_rate: per_execution(own.clean, own.settled),
                p_clean_noninferior: None,
                p_clean_inferior: None,
                scoped_test_runs_per_execution: runs,
                scoped_test_runs_delta: None,
                on_call_questions_per_execution: per_execution(own.questions, own.settled),
                median_node_active_secs: median(own.node.clone()),
                median_queue_wait_secs: median(own.queue.clone()),
                median_gate_wall_secs: median(own.gate.clone()),
                envelope: None,
                inside_envelope: None,
                promote_rules_met: None,
                stop_rule_met: None,
            };
            let Some(control) = control.as_ref().filter(|_| arm.role == ArmRoleV1::Variant) else {
                return summary;
            };
            summary.cost_ratio = mean.zip(control_mean).map(|(own, base)| own / base);
            summary.scoped_test_runs_delta = runs
                .zip(per_execution(control.runs, control.settled))
                .map(|(own, base)| own - base);
            if own.settled > 0 && control.settled > 0 {
                summary.p_clean_noninferior = Some(p_clean_at_least(
                    own.clean,
                    own.settled,
                    control.clean,
                    control.settled,
                    PROMOTE_CLEAN_MARGIN,
                ));
                summary.p_clean_inferior = Some(
                    1.0 - p_clean_at_least(
                        own.clean,
                        own.settled,
                        control.clean,
                        control.settled,
                        STOP_CLEAN_MARGIN,
                    ),
                );
            }
            let paired = own.settled.min(control.settled);
            summary.envelope = envelope_for(paired);
            evaluate_rules(kind, &mut summary, control, paired);
            summary
        })
        .collect()
}

fn evaluate_rules(
    kind: ExperimentKindV1,
    summary: &mut ArmLedgerSummaryV1,
    control: &ArmTotals,
    paired: u32,
) {
    let clean_delta = summary
        .clean_rate
        .zip(per_execution(control.clean, control.settled))
        .map(|(own, base)| own - base);
    match kind {
        ExperimentKindV1::Aa => {
            summary.inside_envelope = summary.envelope.and_then(|envelope| {
                let (ratio, clean, runs) = (
                    summary.cost_ratio?,
                    clean_delta?,
                    summary.scoped_test_runs_delta?,
                );
                Some(
                    (envelope.cost_ratio_low..=envelope.cost_ratio_high).contains(&ratio)
                        && clean.abs() * 100.0 <= f64::from(envelope.clean_points)
                        && runs.abs() <= envelope.scoped_test_runs_delta,
                )
            });
        }
        ExperimentKindV1::Ab | ExperimentKindV1::Holdout => {
            // Rule 3 at n=40 (n=80 tightens it); a holdout confirms on its
            // fixed 20 + 20 with the n=40 thresholds (rule 4).
            let minimum = if kind == ExperimentKindV1::Ab { 40 } else { 20 };
            if paired >= minimum {
                let (max_ratio, max_runs) = if paired >= 80 {
                    (0.72, 0.35)
                } else {
                    (0.63, 0.5)
                };
                summary.promote_rules_met = Some(
                    summary.cost_ratio.is_some_and(|ratio| ratio <= max_ratio)
                        && summary
                            .p_clean_noninferior
                            .is_some_and(|p| p >= PROMOTE_CLEAN_PROBABILITY)
                        && summary
                            .scoped_test_runs_delta
                            .is_some_and(|delta| delta <= max_runs),
                );
            }
            if summary.settled >= STOP_MIN_SETTLED {
                summary.stop_rule_met = summary
                    .p_clean_inferior
                    .map(|p| p >= STOP_CLEAN_PROBABILITY);
            }
        }
    }
}

#[cfg(test)]
#[path = "ledger_tests.rs"]
mod tests;
