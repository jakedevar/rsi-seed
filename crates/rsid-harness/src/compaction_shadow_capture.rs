//! #8155: live capture of the shadow proposal (#7521) at applied resets, and its scoring from stored rows.

use crate::compaction::CompactionRecord;
use crate::compaction_reset::instruction_budget;
use crate::compaction_shadow::{
    BoundaryScore, Exchange, ProposalError, RecapGrade, ShadowProposal, exchanges, parse_proposal,
    render_shadow_report, score_boundary, shadow_prompt, shadow_report,
};
use crate::ports::LoopTools;
use crate::recall::{RECALL_TOOL, dropped_messages};
use crate::types::ChatMessage;
use rsi_common::types::{ConversationEvent, EventType};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredExchange {
    pub index: usize,
    pub tokens: u64,
    pub event_offset: usize,
    pub event_count: usize,
}

/// Format: the `shadow` object of a reset row's metadata (`reset.shadow`); `failure` set means no usable keep set.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShadowCapture {
    pub span_first: u64,
    pub exchanges: Vec<StoredExchange>,
    pub keep: Vec<usize>,
    #[serde(default)]
    pub recap_grade: Option<u8>,
    #[serde(default)]
    pub missing: Vec<String>,
    #[serde(default)]
    pub failure: Option<String>,
}

fn stored(exchanges: &[Exchange]) -> Vec<StoredExchange> {
    exchanges
        .iter()
        .map(|exchange| StoredExchange {
            index: exchange.index,
            tokens: exchange.tokens,
            event_offset: exchange.event_offset,
            event_count: exchange.event_count,
        })
        .collect()
}

fn failure_label(error: &ProposalError) -> &'static str {
    match error {
        ProposalError::NoJson => "no_json",
        ProposalError::Malformed(_) => "malformed",
        ProposalError::ExchangeOutOfRange(_) => "exchange_out_of_range",
        ProposalError::GradeOutOfRange(_) => "grade_out_of_range",
    }
}

pub async fn capture(
    tools: &dyn LoopTools,
    dropped: &[ChatMessage],
    recap: &str,
    span_first: u64,
    budget_tokens: u64,
    cancel: &CancellationToken,
) -> Option<ShadowCapture> {
    let groups = exchanges(dropped);
    if groups.is_empty() || cancel.is_cancelled() {
        return None;
    }
    let prompt = shadow_prompt(&groups, recap, budget_tokens);
    let text = tools.shadow_review(&prompt, cancel).await?;
    let mut capture = ShadowCapture {
        span_first,
        exchanges: stored(&groups),
        ..ShadowCapture::default()
    };
    match parse_proposal(&text, groups.len()) {
        Ok(proposal) => {
            capture.keep = proposal.keep.into_iter().collect();
            if let Some(grade) = proposal.recap_grade {
                capture.recap_grade = Some(grade.score);
                capture.missing = grade.missing;
            }
        }
        Err(error) => capture.failure = Some(failure_label(&error).to_string()),
    }
    Some(capture)
}

pub async fn capture_reset(
    tools: &dyn LoopTools,
    before: &[ChatMessage],
    history: &[ChatMessage],
    record: &mut CompactionRecord,
    cancel: &CancellationToken,
) {
    let (Some(span), Some(summary)) = (&record.archived_events, &record.summary) else {
        return;
    };
    let Some(reset) = record.reset.as_ref().filter(|reset| reset.applied) else {
        return;
    };
    let dropped = dropped_messages(before, history);
    let budget = instruction_budget(reset.threshold_tokens);
    let captured = capture(tools, &dropped, summary, span.first, budget, cancel).await;
    if let (Some(captured), Some(reset)) = (captured, record.reset.as_mut()) {
        tracing::info!(
            kept = captured.keep.len(),
            failure = ?captured.failure,
            "Harness shadow review recorded (#8155)"
        );
        reset.shadow = Some(captured);
    }
}

fn captured_shadow(row: &ConversationEvent) -> Option<ShadowCapture> {
    if row.event_type != EventType::Compressed {
        return None;
    }
    let value = row.metadata.as_deref()?.pointer("/reset/shadow")?;
    serde_json::from_value(value.clone()).ok()
}

#[must_use]
pub fn recalled_numbers(row: &ConversationEvent, through: u64) -> Vec<u64> {
    if row.event_type != EventType::ToolUse || row.tool_name.as_deref() != Some(RECALL_TOOL) {
        return Vec::new();
    }
    let Some(spec) = row
        .tool_input
        .as_deref()
        .and_then(|input| input.get("events"))
        .and_then(serde_json::Value::as_str)
    else {
        return Vec::new();
    };
    let Ok((first, last)) = rsi_common::spill::parse_range(spec) else {
        return Vec::new();
    };
    let first = u64::try_from(first).unwrap_or(u64::MAX);
    let last = u64::try_from(last).unwrap_or(u64::MAX).min(through);
    (first..=last).collect()
}

#[must_use]
pub fn boundary_scores(rows: &[ConversationEvent]) -> (usize, Vec<BoundaryScore>) {
    let mut boundaries = 0;
    let mut scores = Vec::new();
    for (position, row) in rows.iter().enumerate() {
        let Some(capture) = captured_shadow(row).filter(|capture| capture.failure.is_none()) else {
            continue;
        };
        boundaries += 1;
        let groups: Vec<Exchange> = capture
            .exchanges
            .iter()
            .map(|exchange| Exchange {
                index: exchange.index,
                tokens: exchange.tokens,
                event_offset: exchange.event_offset,
                event_count: exchange.event_count,
                keys: Vec::new(),
                preview: String::new(),
            })
            .collect();
        let events: u64 = capture
            .exchanges
            .iter()
            .map(|exchange| exchange.event_count as u64)
            .sum();
        let through = (capture.span_first + events).saturating_sub(1);
        let used: Vec<u64> = rows[position + 1..]
            .iter()
            .filter(|later| later.sequence > row.sequence)
            .flat_map(|later| recalled_numbers(later, through))
            .collect();
        let proposal = ShadowProposal {
            keep: capture.keep.iter().copied().collect(),
            recap_grade: capture.recap_grade.map(|score| RecapGrade {
                score,
                missing: capture.missing.clone(),
            }),
        };
        if let Some(score) = score_boundary(&groups, &proposal, capture.span_first, &used) {
            scores.push(score);
        }
    }
    (boundaries, scores)
}

#[must_use]
pub fn render_report(sessions: &[Vec<ConversationEvent>]) -> String {
    let mut boundaries = 0;
    let mut scores = Vec::new();
    for rows in sessions {
        let (count, session_scores) = boundary_scores(rows);
        boundaries += count;
        scores.extend(session_scores);
    }
    render_shadow_report(&shadow_report(boundaries, &scores))
}

#[cfg(test)]
#[path = "compaction_shadow_capture_tests.rs"]
mod tests;
