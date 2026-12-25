use crate::decision::{
    DecisionBand, DecisionMode, DuplicateAnswer, DuplicatePolicy, DuplicateState,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use uuid::Uuid;

pub const METHOD_REPORT: &str = "GetDecisionReport";
pub const METHOD_REPLAY: &str = "RunDecisionReplay";
pub const DECISION_OPERATOR_METHODS: [&str; 2] = [METHOD_REPORT, METHOD_REPLAY];
pub const SHADOW_MINIMUM: usize = 200;
pub const PRECISION_TARGET: f64 = 0.95;
pub const PRECISION_SAMPLE_MINIMUM: usize = 20;
pub const PRECISION_WINDOW: usize = 100;
pub const REVIEW_SAMPLE: usize = 20;
pub const REPORT_MAX_ROWS: u32 = 20_000;
pub const REPLAY_DEFAULT_ROWS: u32 = 200;
pub const REPLAY_MAX_ROWS: u32 = 500;

const BUCKETS: [f64; 8] = [0.0, 0.5, 0.6, 0.7, 0.8, 0.9, 0.95, 1.0];
const SWEEP: [f64; 8] = [0.5, 0.6, 0.7, 0.8, 0.85, 0.9, 0.95, 0.99];
const DUPLICATE_PHRASES: [&str; 9] = [
    "duplicate",
    "dup of",
    "merged into",
    "covered by",
    "folded into",
    "superseded by",
    "same as",
    "consolidated into",
    "subsumed by",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionAction {
    Filed,
    EvidenceAdded,
    TitleDeduplicated,
    Overflow,
    ModelAttached,
}

impl DecisionAction {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Filed => "filed",
            Self::EvidenceAdded => "evidence_added",
            Self::TitleDeduplicated => "title_deduplicated",
            Self::Overflow => "overflow",
            Self::ModelAttached => "model_attached",
        }
    }
}

// #7218: an open Issue retrieval may offer as a duplicate target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionCandidate {
    pub id: Uuid,
    pub number: i64,
    pub title: String,
}

#[derive(Debug, Clone, Copy)]
pub struct NewDecision<'a> {
    pub kind: &'a str,
    pub project_id: Uuid,
    pub subject_key: &'a str,
    pub state: &'a DuplicateState,
    pub mode: DecisionMode,
    pub holdout: bool,
    pub action: DecisionAction,
    pub action_issue_id: Uuid,
}

// #7218: a model's answer, or the failure code for why there is none.
#[derive(Debug, Clone, Copy)]
pub struct DecisionAnswerWrite<'a> {
    pub model: &'a str,
    pub endpoint: &'a str,
    pub answer: Result<&'a DuplicateAnswer, &'a str>,
    pub band: Option<DecisionBand>,
    pub latency_ms: Option<i64>,
    pub input_tokens: Option<i64>,
    pub cost_usd: Option<f64>,
}

// #7218: logged decisions are read newest first.
#[derive(Debug, Clone, Copy)]
pub struct DecisionQuery<'a> {
    pub kind: &'a str,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub limit: u32,
    pub answered_only: bool,
    pub with_state: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DecisionRow {
    pub record: DecisionRecord,
    pub project_id: Uuid,
    pub state: Option<DuplicateState>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct DecisionRecord {
    pub id: Uuid,
    pub created_at: DateTime<Utc>,
    pub mode: DecisionMode,
    pub holdout: bool,
    pub action: DecisionAction,
    pub action_issue: Option<i64>,
    pub model: Option<String>,
    pub endpoint: Option<String>,
    pub candidates: Vec<i64>,
    pub answer: Option<DuplicateAnswer>,
    pub failure: Option<String>,
    pub outcome: Option<String>,
    pub outcome_note: Option<String>,
}

#[must_use]
pub fn duplicate_target(note: &str) -> Option<Option<i64>> {
    let lower = note.to_ascii_lowercase();
    let Some(at) = DUPLICATE_PHRASES
        .iter()
        .filter_map(|phrase| lower.find(phrase))
        .min()
    else {
        return Some(None);
    };
    let after = &lower[at..];
    let hash = after.find('#').filter(|offset| *offset <= 60)?;
    let digits: String = after[hash + 1..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok().map(Some)
}

impl DecisionRecord {
    // #7218: `None` while the truth is unknown; a model attachment never labels itself.
    #[must_use]
    pub fn truth(&self) -> Option<Option<i64>> {
        match self.action {
            DecisionAction::EvidenceAdded | DecisionAction::TitleDeduplicated => {
                self.action_issue.map(Some)
            }
            DecisionAction::Overflow | DecisionAction::ModelAttached => None,
            DecisionAction::Filed => match self.outcome.as_deref()? {
                "Closed" | "Cancelled" => {
                    duplicate_target(self.outcome_note.as_deref().unwrap_or_default())
                }
                _ => None,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReliabilityRowV1 {
    pub from: f64,
    pub to: f64,
    pub answered: usize,
    pub correct: usize,
    pub accuracy: Option<f64>,
    pub mean_confidence: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThresholdRowV1 {
    pub threshold: f64,
    pub proposed: usize,
    pub correct: usize,
    pub precision: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TimeSplitV1 {
    pub at: Option<DateTime<Utc>>,
    pub fit_rows: usize,
    pub test_rows: usize,
    pub fitted_threshold: Option<f64>,
    pub test: Option<ThresholdRowV1>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewRowV1 {
    pub decision_id: Uuid,
    pub created_at: DateTime<Utc>,
    pub attached_to: i64,
    pub confidence: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecisionReportV1 {
    pub source: String,
    pub models: Vec<String>,
    pub decisions: usize,
    pub with_candidates: usize,
    pub answered: usize,
    pub failures: BTreeMap<String, usize>,
    pub labelled: usize,
    pub duplicates: usize,
    pub retrieved: usize,
    pub accuracy: Option<f64>,
    pub base_rate_accuracy: Option<f64>,
    pub reliability: Vec<ReliabilityRowV1>,
    pub thresholds: Vec<ThresholdRowV1>,
    pub split: TimeSplitV1,
    pub attached_by_model: usize,
    pub review_sample: Vec<ReviewRowV1>,
}

type Labelled<'a> = (&'a DuplicateAnswer, Option<i64>, DateTime<Utc>);

fn ratio(part: usize, whole: usize) -> Option<f64> {
    (whole > 0).then(|| part as f64 / whole as f64)
}

fn at_threshold(rows: &[Labelled<'_>], threshold: f64) -> ThresholdRowV1 {
    let (mut proposed, mut correct) = (0, 0);
    for (answer, truth, _) in rows {
        if answer.choice.is_some() && answer.confidence >= threshold {
            proposed += 1;
            correct += usize::from(answer.choice == *truth);
        }
    }
    ThresholdRowV1 {
        threshold,
        proposed,
        correct,
        precision: ratio(correct, proposed),
    }
}

fn meets_target(row: &ThresholdRowV1) -> bool {
    row.proposed >= PRECISION_SAMPLE_MINIMUM
        && row
            .precision
            .is_some_and(|precision| precision >= PRECISION_TARGET)
}

fn fit_threshold(rows: &[Labelled<'_>]) -> Option<f64> {
    let mut observed: Vec<f64> = rows
        .iter()
        .filter(|(answer, ..)| answer.choice.is_some())
        .map(|(answer, ..)| answer.confidence)
        .collect();
    observed.sort_by(f64::total_cmp);
    observed.dedup();
    observed
        .into_iter()
        .find(|threshold| meets_target(&at_threshold(rows, *threshold)))
}

impl DecisionReportV1 {
    #[must_use]
    pub fn build(
        source: &str,
        records: &[DecisionRecord],
        split_at: Option<DateTime<Utc>>,
    ) -> Self {
        let mut ordered: Vec<&DecisionRecord> = records.iter().collect();
        ordered.sort_by_key(|record| (record.created_at, record.id));
        let mut models: Vec<String> = ordered.iter().filter_map(|r| r.model.clone()).collect();
        models.sort();
        models.dedup();
        let mut failures = BTreeMap::new();
        for failure in ordered.iter().filter_map(|r| r.failure.clone()) {
            *failures.entry(failure).or_insert(0) += 1;
        }
        let mut labelled: Vec<Labelled<'_>> = Vec::new();
        let (mut duplicates, mut retrieved) = (0, 0);
        for record in &ordered {
            let (Some(answer), Some(truth)) = (record.answer.as_ref(), record.truth()) else {
                continue;
            };
            if let Some(target) = truth {
                duplicates += 1;
                retrieved += usize::from(record.candidates.contains(&target));
            }
            labelled.push((answer, truth, record.created_at));
        }
        let reliability = BUCKETS
            .windows(2)
            .map(|edge| {
                let (from, to) = (edge[0], edge[1]);
                let inside: Vec<_> = labelled
                    .iter()
                    .filter(|(answer, ..)| {
                        answer.confidence >= from && (answer.confidence < to || to >= 1.0)
                    })
                    .collect();
                let correct = inside
                    .iter()
                    .filter(|(answer, truth, _)| answer.choice == *truth)
                    .count();
                let sum: f64 = inside.iter().map(|(answer, ..)| answer.confidence).sum();
                ReliabilityRowV1 {
                    from,
                    to,
                    answered: inside.len(),
                    correct,
                    accuracy: ratio(correct, inside.len()),
                    mean_confidence: (!inside.is_empty()).then(|| sum / inside.len() as f64),
                }
            })
            .collect();
        let at = split_at.or_else(|| labelled.get(labelled.len() / 2).map(|row| row.2));
        let boundary = at.map_or(0, |at| labelled.partition_point(|row| row.2 < at));
        let (fit, test) = labelled.split_at(boundary);
        let fitted_threshold = fit_threshold(fit);
        let split = TimeSplitV1 {
            at,
            fit_rows: fit.len(),
            test_rows: test.len(),
            fitted_threshold,
            test: fitted_threshold.map(|threshold| at_threshold(test, threshold)),
        };
        let correct = labelled
            .iter()
            .filter(|(answer, truth, _)| answer.choice == *truth)
            .count();
        let review_sample = ordered
            .iter()
            .rev()
            .filter(|record| record.action == DecisionAction::ModelAttached)
            .filter_map(|record| {
                Some(ReviewRowV1 {
                    decision_id: record.id,
                    created_at: record.created_at,
                    attached_to: record.action_issue?,
                    confidence: record.answer.as_ref().map(|answer| answer.confidence),
                })
            })
            .take(REVIEW_SAMPLE)
            .collect();
        Self {
            source: source.to_string(),
            models,
            decisions: ordered.len(),
            with_candidates: ordered.iter().filter(|r| !r.candidates.is_empty()).count(),
            answered: ordered.iter().filter(|r| r.answer.is_some()).count(),
            failures,
            labelled: labelled.len(),
            duplicates,
            retrieved,
            accuracy: ratio(correct, labelled.len()),
            base_rate_accuracy: ratio(labelled.len() - duplicates, labelled.len()),
            reliability,
            thresholds: SWEEP
                .iter()
                .map(|threshold| at_threshold(&labelled, *threshold))
                .collect(),
            split,
            attached_by_model: ordered
                .iter()
                .filter(|r| r.action == DecisionAction::ModelAttached)
                .count(),
            review_sample,
        }
    }

    #[must_use]
    pub fn markdown(&self) -> String {
        let pct = |value: Option<f64>| {
            value.map_or_else(|| "-".to_string(), |v| format!("{:.1}%", v * 100.0))
        };
        let num = |value: Option<f64>| value.map_or_else(|| "-".to_string(), |v| format!("{v:.3}"));
        let mut out = format!(
            "# Duplicate-at-filing decision report ({})\n\n\
             Models: {}\n\n\
             | Measure | Value |\n|---|---|\n\
             | Decisions | {} |\n| With candidates | {} |\n| Answered | {} |\n\
             | Labelled answers | {} |\n| Labelled duplicates | {} |\n\
             | Duplicate target retrieved | {} |\n| Accuracy | {} |\n\
             | Always-none accuracy | {} |\n| Attached by the model | {} |\n",
            self.source,
            if self.models.is_empty() {
                "none".to_string()
            } else {
                self.models.join(", ")
            },
            self.decisions,
            self.with_candidates,
            self.answered,
            self.labelled,
            self.duplicates,
            self.retrieved,
            pct(self.accuracy),
            pct(self.base_rate_accuracy),
            self.attached_by_model,
        );
        for (failure, count) in &self.failures {
            let _ = writeln!(out, "| No answer: {failure} | {count} |");
        }
        out.push_str(
            "\n## Reliability\n\n| Confidence | Answers | Correct | Accuracy | Mean confidence |\n\
             |---|---|---|---|---|\n",
        );
        for row in &self.reliability {
            let _ = writeln!(
                out,
                "| {:.2}-{:.2} | {} | {} | {} | {} |",
                row.from,
                row.to,
                row.answered,
                row.correct,
                pct(row.accuracy),
                num(row.mean_confidence),
            );
        }
        out.push_str(
            "\n## Attach precision by threshold\n\n\
             | Threshold | Proposed | Correct | Precision |\n|---|---|---|---|\n",
        );
        for row in &self.thresholds {
            let _ = writeln!(
                out,
                "| {:.2} | {} | {} | {} |",
                row.threshold,
                row.proposed,
                row.correct,
                pct(row.precision),
            );
        }
        let _ = write!(
            out,
            "\n## Split by time\n\nSplit at {}; fitted on {} earlier answers, tested on {} later \
             ones. Fitted threshold (precision at least {} on at least {PRECISION_SAMPLE_MINIMUM} \
             proposals): {}.",
            self.split
                .at
                .map_or_else(|| "-".to_string(), |at| at.to_rfc3339()),
            self.split.fit_rows,
            self.split.test_rows,
            pct(Some(PRECISION_TARGET)),
            num(self.split.fitted_threshold),
        );
        if let Some(test) = &self.split.test {
            let _ = write!(
                out,
                " On the later answers: {} of {} proposals correct ({}).",
                test.correct,
                test.proposed,
                pct(test.precision),
            );
        }
        out.push('\n');
        if !self.review_sample.is_empty() {
            out.push_str(
                "\n## Model attachments to review\n\n| Decision | Attached to | Confidence |\n\
                 |---|---|---|\n",
            );
            for row in &self.review_sample {
                let _ = writeln!(
                    out,
                    "| {} | #{} | {} |",
                    row.decision_id,
                    row.attached_to,
                    num(row.confidence),
                );
            }
        }
        out
    }
}

// #7218: the go-live gate: `act` stays `shadow` until this model's shadow answers prove precision.
/// # Errors
/// The reason `act` is held.
pub fn act_gate(records: &[DecisionRecord], policy: &DuplicatePolicy) -> Result<(), &'static str> {
    let threshold = policy.act.ok_or("no_act_threshold")?;
    let mut observed: Vec<&DecisionRecord> = records
        .iter()
        .filter(|record| {
            record.model == policy.model
                && record.endpoint.as_deref() == Some(policy.endpoint.url())
                && record.answer.is_some()
                && record.action != DecisionAction::ModelAttached
        })
        .collect();
    if observed.len() < SHADOW_MINIMUM {
        return Err("shadow_incomplete");
    }
    observed.sort_by_key(|record| std::cmp::Reverse((record.created_at, record.id)));
    let newest: Vec<Labelled<'_>> = observed
        .into_iter()
        .filter_map(|record| {
            let answer = record.answer.as_ref()?;
            (answer.choice.is_some() && answer.confidence >= threshold).then_some((
                answer,
                record.truth()?,
                record.created_at,
            ))
        })
        .take(PRECISION_WINDOW)
        .collect();
    meets_target(&at_threshold(&newest, threshold))
        .then_some(())
        .ok_or("precision_unproven")
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionReportRequestV1 {
    #[serde(default)]
    pub since: Option<DateTime<Utc>>,
    #[serde(default)]
    pub until: Option<DateTime<Utc>>,
    #[serde(default)]
    pub split_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionReplayRequestV1 {
    #[serde(default)]
    pub since: Option<DateTime<Utc>>,
    #[serde(default)]
    pub until: Option<DateTime<Utc>>,
    #[serde(default)]
    pub split_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub remap: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemapComparisonV1 {
    pub compared: usize,
    pub same_choice: usize,
    pub report: DecisionReportV1,
    pub accuracy_delta_points: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecisionReportResultV1 {
    pub report: DecisionReportV1,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remapped: Option<RemapComparisonV1>,
    pub act_gate: String,
    pub markdown: String,
}

impl DecisionReportResultV1 {
    #[must_use]
    pub fn new(
        report: DecisionReportV1,
        remapped: Option<RemapComparisonV1>,
        gate: Result<(), &str>,
    ) -> Self {
        let act_gate = gate.err().unwrap_or("open").to_string();
        let mut markdown = report.markdown();
        if let Some(remap) = &remapped {
            let delta = remap
                .accuracy_delta_points
                .map_or_else(|| "-".to_string(), |points| format!("{points:+.1}"));
            let _ = write!(
                markdown,
                "\n## Remapped option keys\n\n{} answers compared, {} with the same choice, \
                 accuracy {delta} points against the original keys.\n\n{}",
                remap.compared,
                remap.same_choice,
                remap.report.markdown(),
            );
        }
        let _ = writeln!(markdown, "\nAct gate: {act_gate}.");
        Self {
            report,
            remapped,
            act_gate,
            markdown,
        }
    }
}

#[must_use]
pub fn compare_remap(
    original: &[DecisionRecord],
    remapped: &[DecisionRecord],
    split_at: Option<DateTime<Utc>>,
) -> RemapComparisonV1 {
    let answers: BTreeMap<Uuid, &DuplicateAnswer> = original
        .iter()
        .filter_map(|record| Some((record.id, record.answer.as_ref()?)))
        .collect();
    let both: Vec<DecisionRecord> = remapped
        .iter()
        .filter(|record| record.answer.is_some() && answers.contains_key(&record.id))
        .cloned()
        .collect();
    let same_choice = both
        .iter()
        .filter(|record| {
            record.answer.as_ref().map(|a| a.choice) == answers.get(&record.id).map(|a| a.choice)
        })
        .count();
    let paired: Vec<DecisionRecord> = original
        .iter()
        .filter(|record| both.iter().any(|other| other.id == record.id))
        .cloned()
        .collect();
    let before = DecisionReportV1::build("replay", &paired, split_at).accuracy;
    let report = DecisionReportV1::build("replay_remapped", &both, split_at);
    RemapComparisonV1 {
        compared: both.len(),
        same_choice,
        accuracy_delta_points: before
            .zip(report.accuracy)
            .map(|(before, after)| (after - before) * 100.0),
        report,
    }
}

#[cfg(test)]
#[path = "decision_report_tests.rs"]
mod tests;
