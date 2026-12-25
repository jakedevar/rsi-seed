//! #7521: the shadow decision model at compaction boundaries and its scoring. Nothing here changes a request or a history.

use crate::control_scope::{HOT_CONTROL_TOOLS, MANAGER_HOT_CONTROL_TOOLS};
use crate::recall::pending_events;
use crate::types::{ChatMessage, MessageRole};
use serde::Deserialize;
use std::collections::BTreeSet;
use std::fmt::Write as _;

// #7521: pre-registered before any data: the acting version is proposed only past these.
pub const ACTING_MARGIN: f64 = 0.10;
pub const CONTROL_TOOL_MARGIN: f64 = 0.10;
pub const MIN_SCORED_BOUNDARIES: usize = 30;
pub const MIN_STUDY_CASES: usize = 30;
pub const CONFIDENCE_Z: f64 = 1.645;
pub const PREVIEW_CHARS: usize = 160;
pub const MAX_RECAP_GRADE: u8 = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exchange {
    pub index: usize,
    pub tokens: u64,
    pub event_offset: usize,
    pub event_count: usize,
    pub keys: Vec<String>,
    pub preview: String,
}

fn starts_exchange(previous: Option<&ChatMessage>, message: &ChatMessage) -> bool {
    let Some(previous) = previous else {
        return true;
    };
    match message.role {
        MessageRole::User | MessageRole::System => true,
        MessageRole::Assistant => {
            previous.role == MessageRole::Assistant && previous.tool_calls.is_empty()
        }
        MessageRole::Tool => false,
    }
}

fn preview_of(message: &ChatMessage) -> String {
    let text = if message.content.trim().is_empty() {
        message
            .tool_calls
            .first()
            .map(|call| format!("[tool call {}]", call.name))
            .unwrap_or_default()
    } else {
        message.content.clone()
    };
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    flat.chars().take(PREVIEW_CHARS).collect()
}

#[must_use]
pub fn exchanges(dropped: &[ChatMessage]) -> Vec<Exchange> {
    let mut groups: Vec<Vec<ChatMessage>> = Vec::new();
    for (position, message) in dropped.iter().enumerate() {
        let previous = position.checked_sub(1).map(|at| &dropped[at]);
        if groups.is_empty() || starts_exchange(previous, message) {
            groups.push(Vec::new());
        }
        if let Some(group) = groups.last_mut() {
            group.push(message.clone());
        }
    }
    let mut offset = 0;
    groups
        .into_iter()
        .enumerate()
        .map(|(index, group)| {
            let events = pending_events(&group);
            let exchange = Exchange {
                index,
                tokens: group.iter().map(ChatMessage::estimated_tokens).sum(),
                event_offset: offset,
                event_count: events.len(),
                keys: events.iter().map(|event| event.key().to_string()).collect(),
                preview: group.first().map(preview_of).unwrap_or_default(),
            };
            offset += events.len();
            exchange
        })
        .collect()
}

#[must_use]
pub fn kept_tokens(exchanges: &[Exchange], keep: &BTreeSet<usize>) -> u64 {
    exchanges
        .iter()
        .filter(|exchange| keep.contains(&exchange.index))
        .map(|exchange| exchange.tokens)
        .sum()
}

#[must_use]
pub fn keep_newest(exchanges: &[Exchange], tokens: u64) -> BTreeSet<usize> {
    let mut kept = BTreeSet::new();
    let mut total = 0;
    for exchange in exchanges.iter().rev() {
        if total >= tokens {
            break;
        }
        total += exchange.tokens;
        kept.insert(exchange.index);
    }
    kept
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecapGrade {
    pub score: u8,
    pub missing: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShadowProposal {
    pub keep: BTreeSet<usize>,
    pub recap_grade: Option<RecapGrade>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProposalError {
    NoJson,
    Malformed(String),
    ExchangeOutOfRange(usize),
    GradeOutOfRange(u8),
}

#[derive(Deserialize)]
struct RawProposal {
    keep: Vec<usize>,
    #[serde(default)]
    recap_grade: Option<RawGrade>,
}

#[derive(Deserialize)]
struct RawGrade {
    score: u8,
    #[serde(default)]
    missing: Vec<String>,
}

fn json_object(text: &str) -> Option<&str> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    (end > start).then(|| &text[start..=end])
}

pub fn parse_proposal(text: &str, exchange_count: usize) -> Result<ShadowProposal, ProposalError> {
    let body = json_object(text).ok_or(ProposalError::NoJson)?;
    let raw: RawProposal =
        serde_json::from_str(body).map_err(|error| ProposalError::Malformed(error.to_string()))?;
    if let Some(bad) = raw.keep.iter().find(|index| **index >= exchange_count) {
        return Err(ProposalError::ExchangeOutOfRange(*bad));
    }
    let recap_grade = match raw.recap_grade {
        Some(grade) if !(1..=MAX_RECAP_GRADE).contains(&grade.score) => {
            return Err(ProposalError::GradeOutOfRange(grade.score));
        }
        Some(grade) => Some(RecapGrade {
            score: grade.score,
            missing: grade.missing,
        }),
        None => None,
    };
    Ok(ShadowProposal {
        keep: raw.keep.into_iter().collect(),
        recap_grade,
    })
}

#[must_use]
pub fn shadow_prompt(exchanges: &[Exchange], recap: &str, budget_tokens: u64) -> String {
    let mut prompt = format!(
        "You are a shadow reviewer of a context reset. Nothing you answer is applied.\n\
         Below are the exchanges the reset drops, numbered, each with its size in tokens, and \
         the recap the session wrote. Choose the exchanges the session is most likely to need \
         again, keeping at most {budget_tokens} tokens in total, and grade the recap from 1 \
         (loses what the next steps need) to {MAX_RECAP_GRADE} (loses nothing needed), naming \
         what it lost.\n\
         Answer with one JSON object only: \
         {{\"keep\":[<exchange numbers>],\"recap_grade\":{{\"score\":<1-{MAX_RECAP_GRADE}>,\
         \"missing\":[<short phrases>]}}}}\n\nExchanges:\n"
    );
    for exchange in exchanges {
        let _ = writeln!(
            prompt,
            "{} ({} tokens): {}",
            exchange.index, exchange.tokens, exchange.preview
        );
    }
    let _ = write!(prompt, "\nRecap:\n{recap}\n");
    prompt
}

#[must_use]
pub fn needed_exchanges(
    exchanges: &[Exchange],
    span_first: u64,
    used_events: &[u64],
) -> BTreeSet<usize> {
    exchanges
        .iter()
        .filter(|exchange| {
            let first = span_first + exchange.event_offset as u64;
            let end = first + exchange.event_count as u64;
            used_events
                .iter()
                .any(|number| (first..end).contains(number))
        })
        .map(|exchange| exchange.index)
        .collect()
}

#[must_use]
pub fn coverage(keep: &BTreeSet<usize>, needed: &BTreeSet<usize>) -> Option<f64> {
    if needed.is_empty() {
        return None;
    }
    Some(needed.intersection(keep).count() as f64 / needed.len() as f64)
}

#[derive(Debug, Clone, PartialEq)]
pub struct BoundaryScore {
    pub shadow_coverage: f64,
    pub newest_coverage: f64,
    pub shadow_tokens: u64,
    pub newest_tokens: u64,
    pub needed: usize,
    pub later_recalls: usize,
    pub recap_grade: Option<u8>,
}

#[must_use]
pub fn score_boundary(
    exchanges: &[Exchange],
    proposal: &ShadowProposal,
    span_first: u64,
    used_events: &[u64],
) -> Option<BoundaryScore> {
    let needed = needed_exchanges(exchanges, span_first, used_events);
    let shadow_coverage = coverage(&proposal.keep, &needed)?;
    let shadow_tokens = kept_tokens(exchanges, &proposal.keep);
    let newest = keep_newest(exchanges, shadow_tokens);
    Some(BoundaryScore {
        shadow_coverage,
        newest_coverage: coverage(&newest, &needed)?,
        shadow_tokens,
        newest_tokens: kept_tokens(exchanges, &newest),
        needed: needed.len(),
        later_recalls: used_events.len(),
        recap_grade: proposal.recap_grade.as_ref().map(|grade| grade.score),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    InsufficientData { have: usize, need: usize },
    KeepTheRule,
    ProposeActing,
}

impl Verdict {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Verdict::InsufficientData { .. } => "insufficient data",
            Verdict::KeepTheRule => "keep the simple rule",
            Verdict::ProposeActing => "propose an acting version",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PairedResult {
    pub count: usize,
    pub mean_difference: f64,
    pub lower_bound: f64,
    pub wins: usize,
    pub losses: usize,
    pub verdict: Verdict,
}

#[must_use]
pub fn paired_result(differences: &[f64], margin: f64, min_count: usize) -> PairedResult {
    let count = differences.len();
    let wins = differences.iter().filter(|d| **d > 0.0).count();
    let losses = differences.iter().filter(|d| **d < 0.0).count();
    if count == 0 {
        return PairedResult {
            count,
            mean_difference: 0.0,
            lower_bound: 0.0,
            wins,
            losses,
            verdict: Verdict::InsufficientData {
                have: 0,
                need: min_count,
            },
        };
    }
    let mean = differences.iter().sum::<f64>() / count as f64;
    let variance = if count > 1 {
        differences.iter().map(|d| (d - mean).powi(2)).sum::<f64>() / (count - 1) as f64
    } else {
        0.0
    };
    let lower_bound = mean - CONFIDENCE_Z * (variance / count as f64).sqrt();
    let verdict = if count < min_count {
        Verdict::InsufficientData {
            have: count,
            need: min_count,
        }
    } else if mean >= margin && lower_bound > 0.0 {
        Verdict::ProposeActing
    } else {
        Verdict::KeepTheRule
    };
    PairedResult {
        count,
        mean_difference: mean,
        lower_bound,
        wins,
        losses,
        verdict,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ShadowReport {
    pub boundaries: usize,
    pub paired: PairedResult,
    pub mean_shadow_coverage: f64,
    pub mean_newest_coverage: f64,
    pub mean_grade_without_recalls: Option<f64>,
    pub mean_grade_with_recalls: Option<f64>,
}

fn mean(values: &[f64]) -> Option<f64> {
    (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64)
}

#[must_use]
pub fn shadow_report(boundaries: usize, scores: &[BoundaryScore]) -> ShadowReport {
    let differences: Vec<f64> = scores
        .iter()
        .map(|score| score.shadow_coverage - score.newest_coverage)
        .collect();
    let shadow: Vec<f64> = scores.iter().map(|score| score.shadow_coverage).collect();
    let newest: Vec<f64> = scores.iter().map(|score| score.newest_coverage).collect();
    let grades = |recalled: bool| -> Option<f64> {
        let values: Vec<f64> = scores
            .iter()
            .filter(|score| (score.later_recalls > 0) == recalled)
            .filter_map(|score| score.recap_grade.map(f64::from))
            .collect();
        mean(&values)
    };
    ShadowReport {
        boundaries,
        paired: paired_result(&differences, ACTING_MARGIN, MIN_SCORED_BOUNDARIES),
        mean_shadow_coverage: mean(&shadow).unwrap_or(0.0),
        mean_newest_coverage: mean(&newest).unwrap_or(0.0),
        mean_grade_without_recalls: grades(false),
        mean_grade_with_recalls: grades(true),
    }
}

fn fixed(value: Option<f64>) -> String {
    value.map_or_else(|| "n/a".to_string(), |v| format!("{v:.2}"))
}

#[must_use]
pub fn render_shadow_report(report: &ShadowReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Boundaries observed: {}", report.boundaries);
    let _ = writeln!(
        out,
        "Boundaries scored (the session used dropped events later): {}",
        report.paired.count
    );
    let _ = writeln!(
        out,
        "Mean coverage of what was needed, shadow: {:.2}",
        report.mean_shadow_coverage
    );
    let _ = writeln!(
        out,
        "Mean coverage of what was needed, keep the newest of the same size: {:.2}",
        report.mean_newest_coverage
    );
    let _ = writeln!(
        out,
        "Mean difference {:.3} (margin {ACTING_MARGIN:.2}), one-sided lower bound {:.3}, wins {}, losses {}",
        report.paired.mean_difference,
        report.paired.lower_bound,
        report.paired.wins,
        report.paired.losses
    );
    let _ = writeln!(
        out,
        "Mean recap grade, boundaries with no later recall {}, with later recalls {}",
        fixed(report.mean_grade_without_recalls),
        fixed(report.mean_grade_with_recalls)
    );
    let _ = writeln!(out, "Verdict: {}", report.paired.verdict.label());
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlToolCase {
    pub predicted: Vec<String>,
    pub used: Vec<String>,
}

#[must_use]
pub fn control_tool_prompt(brief: &str, catalog: &[&str]) -> String {
    let mut prompt = String::from(
        "Predict which control tools the session below will call. Nothing you answer is \
         applied. Answer with one JSON object only: {\"tools\":[<tool names from the list>]}\n\n\
         Tools:\n",
    );
    for name in catalog {
        let _ = writeln!(prompt, "{name}");
    }
    let _ = write!(prompt, "\nBrief:\n{brief}\n");
    prompt
}

#[derive(Deserialize)]
struct RawTools {
    tools: Vec<String>,
}

pub fn parse_tool_prediction(text: &str, catalog: &[&str]) -> Result<Vec<String>, ProposalError> {
    let body = json_object(text).ok_or(ProposalError::NoJson)?;
    let raw: RawTools =
        serde_json::from_str(body).map_err(|error| ProposalError::Malformed(error.to_string()))?;
    let mut seen = BTreeSet::new();
    Ok(raw
        .tools
        .into_iter()
        .filter(|name| catalog.contains(&name.as_str()) && seen.insert(name.clone()))
        .collect())
}

#[must_use]
pub fn hot_baseline(size: usize) -> Vec<String> {
    HOT_CONTROL_TOOLS
        .iter()
        .chain(MANAGER_HOT_CONTROL_TOOLS)
        .take(size)
        .map(|name| (*name).to_string())
        .collect()
}

fn tool_recall(chosen: &[String], used: &[String]) -> f64 {
    let used: BTreeSet<&String> = used.iter().collect();
    let hit = chosen.iter().filter(|name| used.contains(name)).count();
    hit as f64 / used.len() as f64
}

#[derive(Debug, Clone, PartialEq)]
pub struct ControlToolReport {
    pub cases: usize,
    pub paired: PairedResult,
    pub mean_model_recall: f64,
    pub mean_baseline_recall: f64,
}

#[must_use]
pub fn control_tool_study(cases: &[ControlToolCase]) -> ControlToolReport {
    let scored: Vec<&ControlToolCase> = cases.iter().filter(|case| !case.used.is_empty()).collect();
    let model: Vec<f64> = scored
        .iter()
        .map(|case| tool_recall(&case.predicted, &case.used))
        .collect();
    let baseline: Vec<f64> = scored
        .iter()
        .map(|case| tool_recall(&hot_baseline(case.predicted.len()), &case.used))
        .collect();
    let differences: Vec<f64> = model.iter().zip(&baseline).map(|(m, b)| m - b).collect();
    ControlToolReport {
        cases: cases.len(),
        paired: paired_result(&differences, CONTROL_TOOL_MARGIN, MIN_STUDY_CASES),
        mean_model_recall: mean(&model).unwrap_or(0.0),
        mean_baseline_recall: mean(&baseline).unwrap_or(0.0),
    }
}

#[must_use]
pub fn render_control_tool_report(report: &ControlToolReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Sessions studied: {}", report.cases);
    let _ = writeln!(
        out,
        "Sessions scored (they called a control tool): {}",
        report.paired.count
    );
    let _ = writeln!(
        out,
        "Mean recall of the tools used, predicted from the brief: {:.2}",
        report.mean_model_recall
    );
    let _ = writeln!(
        out,
        "Mean recall of the tools used, the fixed hot set of the same size: {:.2}",
        report.mean_baseline_recall
    );
    let _ = writeln!(
        out,
        "Mean difference {:.3} (margin {CONTROL_TOOL_MARGIN:.2}), one-sided lower bound {:.3}, wins {}, losses {}",
        report.paired.mean_difference,
        report.paired.lower_bound,
        report.paired.wins,
        report.paired.losses
    );
    let _ = writeln!(out, "Verdict: {}", report.paired.verdict.label());
    out
}

#[cfg(test)]
#[path = "compaction_shadow_tests.rs"]
mod tests;
