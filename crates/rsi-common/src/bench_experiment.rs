//! #5962 slice 3: the profile experiment comparator.
//!
//! [`crate::bench_record::compare`] refuses two records whose effective inputs differ, which is
//! right for an ordinary compare and stays so. A Harness profile experiment differs on purpose
//! in exactly one thing: the profile the trials ran under (base against one family, chosen by
//! the run config's `[profile]`, on one built artifact). [`experiment_compare`] accepts that
//! pair and nothing looser:
//!
//! * Every input of the observation must be identical: dataset pin, tasks and image digests,
//!   evaluator and adapter, model, effort, route, sampling (budget and loop knobs included) but
//!   the profile key, timeouts, `k`, split, host, concurrency, harness source, the deployed
//!   build (run and every trial), the tool, policy, loop and overlay digests and, task by task,
//!   `harness_version_hash`.
//! * Each arm must carry profile evidence that is the declared profile, chosen explicitly
//!   (`bench_explicit`), named in its sampling, carried by every valid trial, and that
//!   reproduces the arm's recorded `effective_inputs.prompt` from the shared base prompt. So the
//!   one effective-input difference is proven to be the profile and nothing else.
//! * Receipts must be complete (exactly `k` rows per task, every valid trial with a session) and
//!   clean (no suspected solution lookup, no trial outside the declared split).
//!
//! Slice 4 (the first prompt-seam profile, `deep_seek:2`): a profile may add text after the
//! Harness base system prompt. `harness_version_hash` hashes the launch's own system prompt
//! (the supplemental part) and the task query, not the Harness base or a profile addendum, so
//! it still has to match task by task: it proves both arms gave each task the same
//! instruction and launch text. The profile's text difference is attributed with evidence
//! instead: the arm's profile evidence carries the addendum digest, which is folded into the
//! profile's effective digest and into the recorded `effective_inputs.prompt` that the evidence
//! must reproduce. Evidence that drops, invents or alters the addendum digest therefore fails
//! the reproduction check, and an accepted experiment reports the addendum as an allowed delta
//! (`profile.prompt_addendum_digest`). Two arms that declare the same prompt text are
//! accepted with no such delta.
//!
//! Every violation is reported, not only the first. An accepted experiment carries both full
//! fingerprints, the allowed deltas, per-arm cost evidence (never an inferred price) and the
//! paired statistics of `compare`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde::Serialize;

use crate::bench_profile::BenchProfileChoice;
use crate::bench_record::{
    BenchError, BenchRunRecord, Comparison, FingerprintInputs, ProfileEvidence, paired_comparison,
};

/// The selection reason an arm's profile evidence must carry.
pub const EXPLICIT_SELECTION: &str = "bench_explicit";
/// The splits an experiment may be declared on.
pub const EXPERIMENT_SPLITS: [&str; 4] = ["search", "calibration", "smoke", "held_out"];
/// The most violations of one kind listed before the rest are counted.
const MAX_LISTED: usize = 8;

/// What the experimenter predeclared: the two profiles and the split.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExperimentDeclaration {
    pub baseline: BenchProfileChoice,
    pub candidate: BenchProfileChoice,
    pub split: String,
}

/// One reason an experiment is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Refusal {
    pub field: String,
    pub detail: String,
}

/// One difference an experiment allows and reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Delta {
    pub field: String,
    pub baseline: String,
    pub candidate: String,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ExperimentError {
    #[error(transparent)]
    Record(#[from] BenchError),
    #[error("profile experiment refused ({} violation(s)): {}", .0.len(), render_refusals(.0))]
    Refused(Vec<Refusal>),
}

fn render_refusals(refusals: &[Refusal]) -> String {
    let mut out = String::new();
    for (index, refusal) in refusals.iter().enumerate() {
        if index > 0 {
            out.push_str("; ");
        }
        let _ = write!(out, "{}: {}", refusal.field, refusal.detail);
    }
    out
}

/// Spend and usage of one arm. Cost spans every attempted trial, valid or not.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CostEvidence {
    pub attempted_trials: u64,
    pub cached_tokens: u64,
    pub failure_causes: BTreeMap<String, u64>,
    pub invalid_trials: u64,
    pub output_tokens: u64,
    pub passed_trials: u64,
    pub prompt_tokens: u64,
    pub reasoning_tokens: u64,
    /// The sum of the recorded trial costs. A lower bound when `unpriced_trials > 0`.
    pub recorded_usd: f64,
    /// Trials that used tokens but recorded no cost: their spend is unknown and is never
    /// inferred, so every per-trial and per-success figure below is withheld.
    pub unpriced_trials: u64,
    pub usd_per_attempted_trial: Option<f64>,
    pub usd_per_success: Option<f64>,
    pub usd_per_valid_trial: Option<f64>,
    pub valid_trials: u64,
    pub wall_ms: u64,
}

#[allow(clippy::cast_precision_loss)]
fn cost_evidence(record: &BenchRunRecord) -> CostEvidence {
    let mut cost = CostEvidence {
        attempted_trials: 0,
        cached_tokens: 0,
        failure_causes: BTreeMap::new(),
        invalid_trials: 0,
        output_tokens: 0,
        passed_trials: 0,
        prompt_tokens: 0,
        reasoning_tokens: 0,
        recorded_usd: 0.0,
        unpriced_trials: 0,
        usd_per_attempted_trial: None,
        usd_per_success: None,
        usd_per_valid_trial: None,
        valid_trials: 0,
        wall_ms: 0,
    };
    for trial in &record.trials {
        cost.attempted_trials += 1;
        cost.recorded_usd += trial.cost_usd;
        cost.prompt_tokens += trial.prompt_tokens;
        cost.cached_tokens += trial.cached_tokens;
        cost.output_tokens += trial.output_tokens;
        cost.reasoning_tokens += trial.reasoning_tokens;
        cost.wall_ms += trial.wall_ms;
        let tokens = trial.prompt_tokens + trial.output_tokens + trial.reasoning_tokens;
        if tokens > 0 && trial.cost_usd <= 0.0 {
            cost.unpriced_trials += 1;
        }
        if trial.is_valid() {
            cost.valid_trials += 1;
            cost.passed_trials += u64::from(trial.passed);
        } else {
            cost.invalid_trials += 1;
        }
        let cause = trial.failure_cause.as_deref().filter(|c| !c.is_empty());
        if let Some(cause) = cause.or(trial.exception_type.as_deref().filter(|c| !c.is_empty())) {
            *cost.failure_causes.entry(cause.to_string()).or_default() += 1;
        }
    }
    if cost.unpriced_trials == 0 {
        let per = |n: u64| (n > 0).then(|| cost.recorded_usd / n as f64);
        cost.usd_per_attempted_trial = per(cost.attempted_trials);
        cost.usd_per_valid_trial = per(cost.valid_trials);
        cost.usd_per_success = per(cost.passed_trials);
    }
    cost
}

/// One arm of an accepted experiment: its identity in full and its cost.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExperimentArm {
    pub build_sha: String,
    pub config_digest: String,
    pub cost: CostEvidence,
    pub fingerprint_inputs: FingerprintInputs,
    pub harness_build_digest: String,
    pub observation_fingerprint: String,
    pub profile: ProfileEvidence,
}

/// An accepted profile experiment.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Experiment {
    /// Every field that differs between the arms; each is one the profile explains.
    pub allowed_deltas: Vec<Delta>,
    pub baseline: ExperimentArm,
    pub candidate: ExperimentArm,
    pub comparison: Comparison,
    pub declaration: ExperimentDeclaration,
}

/// Collects violations, listing at most [`MAX_LISTED`] per field prefix.
#[derive(Default)]
struct Refusals {
    items: Vec<Refusal>,
    overflow: BTreeMap<String, usize>,
}

impl Refusals {
    fn push(&mut self, field: impl Into<String>, detail: impl Into<String>) {
        self.items.push(Refusal {
            field: field.into(),
            detail: detail.into(),
        });
    }

    /// A per-trial violation of `kind`: listed up to the cap, then only counted.
    fn push_trial(&mut self, kind: &str, field: String, detail: String) {
        let listed = self
            .items
            .iter()
            .filter(|r| r.field.ends_with(&format!(".{kind}")))
            .count();
        if listed < MAX_LISTED {
            self.push(field, detail);
        } else {
            *self.overflow.entry(kind.to_string()).or_default() += 1;
        }
    }

    fn finish(mut self) -> Vec<Refusal> {
        for (kind, more) in self.overflow {
            self.items.push(Refusal {
                field: format!("trials.{kind}"),
                detail: format!("{more} more trial(s) not listed"),
            });
        }
        self.items
    }
}

fn addendum_label(evidence: &ProfileEvidence) -> String {
    evidence
        .prompt_addendum_digest
        .clone()
        .unwrap_or_else(|| "none".to_string())
}

fn json(value: &impl Serialize) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

fn version_hashes(record: &BenchRunRecord) -> BTreeMap<&str, BTreeSet<&str>> {
    let mut map: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for t in &record.trials {
        map.entry(t.task.as_str())
            .or_default()
            .insert(t.harness_version_hash.as_str());
    }
    map
}

/// The fields that must be identical between the arms, as comparable strings.
fn invariants(record: &BenchRunRecord) -> Vec<(&'static str, String)> {
    let run = &record.run;
    let mut sampling = run.sampling.clone();
    sampling.remove("profile");
    let mut tasks = run.tasks.clone();
    tasks.sort();
    tasks.dedup();
    vec![
        ("dataset_repo", run.dataset_repo.clone()),
        ("dataset_commit", run.dataset_commit.clone()),
        ("tasks", json(&tasks)),
        ("image_digests", json(&run.image_digests)),
        ("harbor_version", run.harbor_version.clone()),
        ("adapter_tree_hash", run.adapter_tree_hash.clone()),
        ("model", run.model.clone()),
        ("effort", run.effort.clone()),
        ("route", run.route.clone()),
        ("sampling (without profile)", json(&sampling)),
        ("timeouts", json(&run.timeouts)),
        ("k", run.k.to_string()),
        ("split", run.split.clone()),
        ("host", run.host.clone()),
        ("concurrency", run.concurrency.to_string()),
        ("harness_source_digest", run.harness_source_digest.clone()),
        ("build_sha", run.build_sha.clone()),
        (
            "effective_inputs.tool_spec",
            run.effective_inputs.tool_spec.clone(),
        ),
        (
            "effective_inputs.policy",
            run.effective_inputs.policy.clone(),
        ),
        (
            "effective_inputs.loop_knobs",
            run.effective_inputs.loop_knobs.clone(),
        ),
        (
            "effective_inputs.overlay",
            run.effective_inputs.overlay.clone(),
        ),
    ]
}

/// The checks one arm must pass on its own: its profile evidence against the declaration,
/// and complete, clean receipts.
fn check_arm(
    arm: &str,
    record: &BenchRunRecord,
    declared: &BenchProfileChoice,
    split: &str,
    refusals: &mut Refusals,
) {
    let run = &record.run;
    if run.split != split {
        refusals.push(
            format!("{arm}.split"),
            format!("declared {split}, recorded {}", run.split),
        );
    }
    if crate::harness_source_digest::is_unavailable(&run.harness_source_digest) {
        refusals.push(
            format!("{arm}.harness_source_digest"),
            format!("unavailable ({})", run.harness_source_digest),
        );
    }
    let declared_json = serde_json::to_value(declared).unwrap_or_default();
    if run.sampling.get("profile") != Some(&declared_json) {
        refusals.push(
            format!("{arm}.sampling.profile"),
            format!(
                "declared {declared}, the run config named {}",
                run.sampling
                    .get("profile")
                    .map_or_else(|| "none".to_string(), ToString::to_string)
            ),
        );
    }
    let evidence = run.profile.as_ref();
    match evidence {
        None => refusals.push(
            format!("{arm}.profile"),
            "the record carries no profile evidence".to_string(),
        ),
        Some(evidence) => {
            if evidence.family != declared.family || evidence.revision != declared.revision {
                refusals.push(
                    format!("{arm}.profile"),
                    format!("declared {declared}, ran {}", evidence.id()),
                );
            }
            if evidence.selection_reason.as_deref() != Some(EXPLICIT_SELECTION) {
                refusals.push(
                    format!("{arm}.profile.selection_reason"),
                    format!(
                        "{} is not {EXPLICIT_SELECTION}",
                        evidence.selection_reason.as_deref().unwrap_or("unrecorded")
                    ),
                );
            }
            let reproduced = evidence.prompt_component_digest();
            if reproduced != run.effective_inputs.prompt {
                refusals.push(
                    format!("{arm}.effective_inputs.prompt"),
                    format!(
                        "recorded {} does not reproduce from the profile evidence ({reproduced})",
                        run.effective_inputs.prompt
                    ),
                );
            }
        }
    }
    let mut rows: BTreeMap<&str, u32> = BTreeMap::new();
    for trial in &record.trials {
        *rows.entry(trial.task.as_str()).or_default() += 1;
        let at = format!("{arm}.trials[{}#{}]", trial.task, trial.attempt);
        if trial.build_sha != run.build_sha {
            refusals.push_trial(
                "build_sha",
                format!("{at}.build_sha"),
                format!("{} is not the run's {}", trial.build_sha, run.build_sha),
            );
        }
        if trial.suspected_solution_lookup {
            refusals.push_trial(
                "suspected_solution_lookup",
                format!("{at}.suspected_solution_lookup"),
                "the trace reached a Terminal-Bench source".to_string(),
            );
        }
        if (trial.split == "held_out") != (split == "held_out") {
            refusals.push_trial(
                "split",
                format!("{at}.split"),
                format!("a {} trial in a {split} experiment", trial.split),
            );
        }
        let ran_under = trial.profile_digest.as_deref();
        let expected = evidence.map(|e| e.effective_digest.as_str());
        if trial.session_id.is_some() || trial.is_valid() {
            if trial.session_id.is_none() {
                refusals.push_trial(
                    "session_id",
                    format!("{at}.session_id"),
                    "a valid trial with no session".to_string(),
                );
            }
            if ran_under != expected {
                refusals.push_trial(
                    "profile_digest",
                    format!("{at}.profile_digest"),
                    format!(
                        "ran under {}, the run's profile is {}",
                        ran_under.unwrap_or("no recorded profile"),
                        expected.unwrap_or("unrecorded")
                    ),
                );
            }
        }
    }
    let tasks: BTreeSet<&str> = run.tasks.iter().map(String::as_str).collect();
    for task in tasks
        .iter()
        .copied()
        .chain(rows.keys().copied())
        .collect::<BTreeSet<_>>()
    {
        let n = rows.get(task).copied().unwrap_or(0);
        if n != run.k || !tasks.contains(task) {
            refusals.push_trial(
                "rows",
                format!("{arm}.trials[{task}].rows"),
                if tasks.contains(task) {
                    format!("{n} row(s), k is {}", run.k)
                } else {
                    format!("{n} row(s) for a task the run does not list")
                },
            );
        }
    }
}

/// Accepts `baseline` and `candidate` as one paired profile experiment under `declaration`
/// (see the module docs for every invariant), then runs the paired statistics of
/// [`crate::bench_record::compare`] with `seed`.
///
/// # Errors
/// [`ExperimentError::Record`] for a record that fails [`BenchRunRecord::validate`] or for the
/// paired statistics' own refusals; [`ExperimentError::Refused`] listing every violation.
pub fn experiment_compare(
    baseline: &BenchRunRecord,
    candidate: &BenchRunRecord,
    declaration: &ExperimentDeclaration,
    seed: u64,
) -> Result<Experiment, ExperimentError> {
    baseline.validate()?;
    candidate.validate()?;
    let mut refusals = Refusals::default();
    if !EXPERIMENT_SPLITS.contains(&declaration.split.as_str()) {
        refusals.push(
            "declaration.split",
            format!(
                "{} is not one of {}",
                declaration.split,
                EXPERIMENT_SPLITS.join(", ")
            ),
        );
    }
    if declaration.baseline == declaration.candidate {
        refusals.push(
            "declaration",
            format!(
                "both arms declare {}: an experiment compares two profiles (use compare)",
                declaration.baseline
            ),
        );
    }
    for ((field, a), (_, b)) in invariants(baseline).into_iter().zip(invariants(candidate)) {
        if a != b {
            refusals.push(field, format!("baseline {a}, candidate {b}"));
        }
    }
    check_arm(
        "baseline",
        baseline,
        &declaration.baseline,
        &declaration.split,
        &mut refusals,
    );
    check_arm(
        "candidate",
        candidate,
        &declaration.candidate,
        &declaration.split,
        &mut refusals,
    );
    if let (Some(a), Some(b)) = (&baseline.run.profile, &candidate.run.profile)
        && (a.base_prompt_version, &a.base_prompt_digest)
            != (b.base_prompt_version, &b.base_prompt_digest)
    {
        refusals.push(
            "profile.base_prompt",
            format!(
                "baseline v{} {}, candidate v{} {}",
                a.base_prompt_version,
                a.base_prompt_digest,
                b.base_prompt_version,
                b.base_prompt_digest
            ),
        );
    }
    let (hashes_a, hashes_b) = (version_hashes(baseline), version_hashes(candidate));
    for (task, x) in &hashes_a {
        if let Some(y) = hashes_b.get(task)
            && x != y
        {
            let join = |set: &BTreeSet<&str>| set.iter().copied().collect::<Vec<_>>().join(",");
            refusals.push(
                format!("harness_version_hash[{task}]"),
                format!("baseline {}, candidate {}", join(x), join(y)),
            );
        }
    }
    let refusals = refusals.finish();
    let (Some(profile_a), Some(profile_b), true) = (
        baseline.run.profile.clone(),
        candidate.run.profile.clone(),
        refusals.is_empty(),
    ) else {
        return Err(ExperimentError::Refused(refusals));
    };
    let comparison = paired_comparison(baseline, candidate, seed)?;
    let (a, b) = (&baseline.run, &candidate.run);
    let allowed_deltas = [
        (
            "effective_inputs.prompt",
            &a.effective_inputs.prompt,
            &b.effective_inputs.prompt,
        ),
        (
            "harness_build_digest",
            &a.harness_build_digest,
            &b.harness_build_digest,
        ),
        ("config_digest", &a.config_digest, &b.config_digest),
        (
            "observation_fingerprint",
            &a.observation_fingerprint,
            &b.observation_fingerprint,
        ),
    ]
    .into_iter()
    .map(|(field, x, y)| (field, x.clone(), y.clone()))
    .chain([
        (
            "sampling.profile",
            declaration.baseline.to_string(),
            declaration.candidate.to_string(),
        ),
        // #5962 slice 4: the prompt text a profile adds, by digest ("none" when it adds none).
        (
            "profile.prompt_addendum_digest",
            addendum_label(&profile_a),
            addendum_label(&profile_b),
        ),
    ])
    .filter(|(_, x, y)| x != y)
    .map(|(field, baseline, candidate)| Delta {
        field: field.to_string(),
        baseline,
        candidate,
    })
    .collect();
    let arm = |record: &BenchRunRecord, profile: ProfileEvidence| ExperimentArm {
        build_sha: record.run.build_sha.clone(),
        config_digest: record.run.config_digest.clone(),
        cost: cost_evidence(record),
        fingerprint_inputs: record.fingerprint_inputs(),
        harness_build_digest: record.run.harness_build_digest.clone(),
        observation_fingerprint: record.run.observation_fingerprint.clone(),
        profile,
    };
    Ok(Experiment {
        allowed_deltas,
        baseline: arm(baseline, profile_a),
        candidate: arm(candidate, profile_b),
        comparison,
        declaration: declaration.clone(),
    })
}

#[cfg(test)]
#[path = "bench_experiment_tests.rs"]
mod tests;
