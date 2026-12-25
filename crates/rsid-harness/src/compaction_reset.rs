//! #7487: the `reset` compaction mode, after arXiv 2611.05306 (End-of-
//! Conversation Compaction).
//!
//! #7487: At the conversation threshold, the loop appends a recap instruction to the live history.
//! #7957: The recap keeps the tool list for cache reuse, refuses client calls and records calls the provider ran.
//! #7487: after the recap step the history
//! restarts as the system prompt, the task and the operator, manager and task
//! instructions word for word, and the recap. Daemon notices (wakes, watch
//! reports, nudges) are not instructions and are not kept (#7547). The kept set
//! is known before the recap step: an instruction the rebuild will drop is named
//! in the recap prompt, which asks the model to restate it if it still applies.
//! Skill bodies (#7511) and instruction files (#7512) are carried as on any
//! compaction. A recap that fails, is cut off or would not leave headroom under
//! the threshold falls back to the Tier 1 summary compaction, landing there.

use crate::compaction::{
    CompactionError, CompactionPolicy, CompactionRecord, ContextMeasure,
    POINTERS_OVER_COPIES_CLAUSE, SummaryTransport, compact_for_trigger, compacted_copy_pinned,
    leading_system_len, summary_request_max_tokens,
};
use crate::types::{ChatMessage, ChatResponse, MessageRole};
use rsi_common::compaction_policy::{
    KEEP_RECENT_MIN, ResetCompaction, SUMMARY_INSTRUCTION_MAX_TOKENS_PLACEHOLDER,
};
use rsi_common::daemon_message::{
    AGENT_MESSAGE_SOURCE, DAEMON_MESSAGE_TAG, daemon_message_body, daemon_message_source,
    neutralize_envelope_boundaries,
};
use serde::Serialize;
use tokio_util::sync::CancellationToken;

/// The start of every recap prompt; loop prompts are never kept as instructions.
pub const RECAP_PROMPT_PREFIX: &str = "[harness] Context reset.";

/// #7638: closes a custom recap instruction, which may not forbid the hosted tools Messages keeps declared.
pub const RECAP_NO_TOOLS_NOTE: &str =
    "\n\nCall no tool while writing it, web search and web fetch included.";

/// Opens the recap the reset history carries, inside the summary marker.
pub const RECAP_HEADER: &str = "Handoff recap written before a context reset. Earlier tool \
output is gone: read files, stored output and events again by the paths and handles below when \
you need them, and find a tool or skill again by its exact name.";

/// Recap failures in one turn after which the turn stops trying to reset and
/// keeps the Tier 1 backstop.
pub const MAX_RESET_FAILURES_PER_TURN: u32 = 2;

/// Share of the threshold, in percent, that instructions besides the task may
/// take in the reset history; older ones beyond it are dropped and counted.
pub const KEPT_INSTRUCTIONS_PERCENT: u64 = 50;

/// #7547: share of the threshold, in percent, an applied reset may leave the
/// conversation at. A rebuild above it would put the next ordinary step back
/// at the threshold (recap, step, recap, ...), so it falls back to Tier 1,
/// which lands at this share instead.
pub const RESET_HEADROOM_PERCENT: u64 = 75;

/// The marker the summary rides in, as every compaction writes it.
const SUMMARY_PREFIX: &str = "[Conversation summary: ";

/// Loop-generated prompts that are not instructions.
const LOOP_PROMPT_SOURCES: [&str; 2] = ["completion-gate", "handoff-gate"];

/// #7547: daemon envelope sources that carry an operator, manager or task
/// instruction: mail from another session (a manager's included), a seat
/// rotation's handoff and a re-issued Issue brief. Every other daemon source
/// (scheduled-wake, terminal-watch, stall-nudge, daemon-restart, ...) is a
/// notice: it is left out of the kept set and its budget, and the recap
/// prompt asks the model to carry what such notices still ask for.
const INSTRUCTION_SOURCES: [&str; 4] = [
    AGENT_MESSAGE_SOURCE,
    "context-succession",
    "context-cap-handoff",
    "issue-recovery",
];

/// Dropped instructions the recap prompt quotes one by one; older ones beyond
/// it are named together by count.
const MAX_NAMED_DROPS: usize = 24;

/// Characters of each dropped instruction the recap prompt quotes.
const EXCERPT_CHARS: usize = 240;

/// The built-in recap instruction: the paper's structured brief, with
/// pointers instead of copies and tools found again by name (#7502 R5). It
/// assumes every instruction is kept; [`recap_prompt`] words it for a reset
/// that drops some.
pub fn default_recap_instruction(max_tokens: u32) -> String {
    recap_instruction_body(
        max_tokens,
        "your task and instructions (kept word for word: do not restate them)",
    )
}

/// What the reset keeps besides the recap, as [`default_recap_instruction`]
/// says it when the rebuild drops older instructions.
const KEPT_SOME: &str = "your task and your newest instructions (kept word for word; the older \
                         ones listed at the end are not kept)";

fn recap_instruction_body(max_tokens: u32, kept: &str) -> String {
    format!(
        "Stop work. Write only a concise handoff recap of at most about {max_tokens} tokens; do \
         not run commands or call tools (a tool call is refused). The conversation will reset to \
         the system prompt, {kept} and this recap. All earlier tool output will be gone. Use \
         exactly these sections, bullet points, exact values:\n\
         ## Objective\nOne line.\n\
         ## Established facts\nExact paths, symbols, commands and observed values you verified. \
         Put unverified ideas apart under \"Unverified\".\n\
         ## Applied changes\nEvery file changed and how.\n\
         ## Verification\nWhat was run and its result.\n\
         ## Dead ends\nApproaches that failed, so they are not repeated.\n\
         ## Remaining plan\nThe next steps and the criteria for done.\n\
         {POINTERS_OVER_COPIES_CLAUSE} Name each tool or skill you \
         found and still need by its exact name; nothing is restored for you. Write \"none\" \
         under a section with nothing to report."
    )
}

#[must_use]
pub fn trigger_notice(conversation_tokens: u64, threshold_tokens: u64) -> String {
    format!(
        "Trigger: the conversation (live context without the system prompt and tool list) \
         reached {conversation_tokens} tokens, at or over this session's reset threshold of \
         {threshold_tokens} tokens."
    )
}

/// The recap step's user message for `history` (the conversation the recap
/// step continues, before the prompt is appended): [`RECAP_PROMPT_PREFIX`], the
/// policy's instruction (`{max_tokens}` in it names the recap length) or the
/// built-in one, then what the rebuild will not carry (#7547). The kept set is
/// the one [`complete_recap`] rebuilds with, computed here first: every
/// instruction it drops is named, with a request to restate those that still
/// apply, and the prompt then never says "do not restate them".
pub fn recap_prompt(
    reset: &ResetCompaction,
    trigger: ResetTrigger,
    max_tokens: u32,
    history: &[ChatMessage],
) -> String {
    let plan = reset_plan(history, reset.threshold_tokens);
    let body = match &reset.recap_instruction {
        Some(custom) => {
            let custom = custom.replace(
                SUMMARY_INSTRUCTION_MAX_TOKENS_PLACEHOLDER,
                &max_tokens.to_string(),
            );
            format!("{custom}{RECAP_NO_TOOLS_NOTE}")
        }
        None if plan.dropped.is_empty() => default_recap_instruction(max_tokens),
        None => recap_instruction_body(max_tokens, KEPT_SOME),
    };
    let notice = trigger_notice(trigger.conversation_tokens, reset.threshold_tokens);
    let mut prompt = format!("{RECAP_PROMPT_PREFIX} {notice} {body}");
    if !plan.dropped.is_empty() {
        prompt.push_str(&dropped_note(history, &plan.dropped));
    }
    if plan.notices > 0 {
        prompt.push_str(
            "\n\nDaemon notices (scheduled wakes, watch and job reports, nudges) are not kept \
             either: carry into the recap anything they asked for that is still open.",
        );
    }
    if has_earlier_recap(history) {
        prompt.push_str(
            "\n\nThis recap replaces the earlier one above: carry forward what it still needs, \
             its \"## Instructions to keep\" included.",
        );
    }
    prompt
}

/// The recap prompt's list of the instructions the rebuild drops, oldest
/// first, newest [`MAX_NAMED_DROPS`] quoted.
fn dropped_note(history: &[ChatMessage], dropped: &[usize]) -> String {
    let quoted = &dropped[dropped.len().saturating_sub(MAX_NAMED_DROPS)..];
    let unquoted = dropped.len() - quoted.len();
    let mut note = format!(
        "\n\nNot kept after the reset: the {} oldest instructions after the task, listed below. \
         This overrides any request above not to restate instructions. Add a section \"## \
         Instructions to keep\" and restate in it, word for word where the wording matters, \
         every one of them that still applies; leave out those done or superseded.",
        dropped.len()
    );
    if unquoted > 0 {
        note.push_str(&format!(
            "\n- The {unquoted} oldest instructions after the task, before those quoted below."
        ));
    }
    for &idx in quoted {
        note.push_str(&format!("\n- {}", excerpt(&history[idx])));
    }
    note
}

/// One line naming `message` in the recap prompt: its daemon source when it
/// came in an envelope, then the start of its text.
fn excerpt(message: &ChatMessage) -> String {
    let source = daemon_message_source(&message.content);
    let text = daemon_message_body(&message.content).map_or(message.content.as_str(), |body| {
        // An envelope's payload follows its fixed notice paragraph.
        body.split_once("\n\n").map_or(body, |(_, payload)| payload)
    });
    let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut line: String = words.chars().take(EXCERPT_CHARS).collect();
    if line.len() < words.len() {
        line.push_str("...");
    }
    let line = neutralize_envelope_boundaries(&line);
    match source {
        Some(source) => format!("[{source}] \"{line}\""),
        None => format!("\"{line}\""),
    }
}

/// Whether `history` already carries a reset's recap marker.
fn has_earlier_recap(history: &[ChatMessage]) -> bool {
    let marker = format!("{SUMMARY_PREFIX}{RECAP_HEADER}");
    history
        .iter()
        .any(|message| message.role == MessageRole::System && message.content.starts_with(&marker))
}

/// The recap step's output cap for `model`: the policy's recap length, plus the
/// thinking headroom a Claude adaptive-thinking model needs (#7283).
pub fn recap_max_tokens(policy: &CompactionPolicy, model: &str) -> Option<u32> {
    let reset = policy.reset.as_ref()?;
    Some(summary_request_max_tokens(
        model,
        reset.recap_tokens(policy.summary_tokens),
    ))
}

/// Why a recap step runs: the conversation reached the threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResetTrigger {
    /// Conversation tokens (the live context without the fixed front).
    pub conversation_tokens: u64,
    /// The whole live context.
    pub live_tokens: u64,
}

/// The reset trigger for `history`: the conversation at or over the threshold,
/// with something besides the instructions to drop.
pub fn due(
    reset: &ResetCompaction,
    history: &[ChatMessage],
    measure: &ContextMeasure,
) -> Option<ResetTrigger> {
    let head = leading_system_len(history);
    let droppable = history[head..]
        .iter()
        .any(|message| message.role != MessageRole::User);
    let conversation_tokens = measure.conversation_tokens(history);
    (droppable && conversation_tokens >= reset.threshold_tokens).then(|| ResetTrigger {
        conversation_tokens,
        live_tokens: measure.live_tokens(history),
    })
}

/// What one reset did, persisted on the compaction row (`reset` in its
/// metadata) so the bench and the outcome ledger can read it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ResetRecord {
    /// The history was rebuilt as system + instructions + recap. `false` when
    /// the recap failed and the record is the Tier 1 fallback's.
    pub applied: bool,
    pub threshold_tokens: u64,
    pub limit_tokens: u64,
    /// Conversation tokens when the recap step started.
    pub conversation_tokens_before: u64,
    /// Conversation and live tokens after the rebuild (estimated, in the
    /// provider's units).
    pub conversation_tokens_after: u64,
    pub tokens_after: u64,
    /// Bytes of the recap the model wrote.
    pub recap_bytes: usize,
    /// The turn's ordinary step at which the reset ran.
    pub turn_index: u32,
    /// Instructions kept word for word (the task included), and older ones
    /// dropped because they exceeded [`KEPT_INSTRUCTIONS_PERCENT`].
    pub kept_instructions: usize,
    pub dropped_instructions: usize,
    /// Tool calls the recap response made; refused, never run.
    pub refused_tool_calls: usize,
    /// #7638: hosted calls the recap response made; the provider ran them.
    pub hosted_tool_calls: usize,
    /// The recap call's usage as the provider reported it.
    pub recap_prompt_tokens: u64,
    pub recap_cache_read_tokens: u64,
    pub recap_cache_creation_tokens: u64,
    pub recap_output_tokens: u64,
    /// Why the recap was not used (`recap_empty`, `recap_truncated`,
    /// `recap_tool_call`, `recap_overrun`: the rebuild would not leave
    /// [`RESET_HEADROOM_PERCENT`] headroom); `None` when applied.
    pub failure: Option<String>,
    /// #7515: the events the dropped conversation was archived as, for
    /// `recall`; absent when the run keeps no recall archive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archived_events: Option<crate::recall::EventSpan>,
    // #8155: the shadow reviewer's proposal at this boundary; nothing acts on it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shadow: Option<crate::compaction_shadow_capture::ShadowCapture>,
}

/// The reset mode's state across the steps of one turn.
#[derive(Debug, Default)]
pub struct ResetState {
    /// A compaction the recap step produced, handed to the next step's
    /// compaction bookkeeping (events, instruction files, livelock).
    pub record: Option<CompactionRecord>,
    /// Recap failures this turn.
    pub failures: u32,
    /// The next request is the first after a reset (#7504 front cause).
    pub front_reset: bool,
}

impl ResetState {
    /// The trigger of a recap step for this step, under `policy`.
    pub fn due(
        &self,
        policy: &CompactionPolicy,
        history: &[ChatMessage],
        measure: &ContextMeasure,
    ) -> Option<ResetTrigger> {
        if self.record.is_some() || self.failures >= MAX_RESET_FAILURES_PER_TURN {
            return None;
        }
        due(policy.reset.as_ref()?, history, measure)
    }

    /// Take the recap step's outcome: an applied reset marks the next request's
    /// front cause; anything else counts as a failure.
    pub fn settle(&mut self, record: Option<CompactionRecord>) {
        let applied = record
            .as_ref()
            .and_then(|record| record.reset.as_ref())
            .is_some_and(|reset| reset.applied);
        if !applied {
            self.failures = self.failures.saturating_add(1);
        }
        self.front_reset = applied;
        self.record = record;
    }
}

/// Whether `message` is the recap step's prompt.
pub fn is_recap_prompt(message: &ChatMessage) -> bool {
    message.role == MessageRole::User && message.content.starts_with(RECAP_PROMPT_PREFIX)
}

/// A user message the loop wrote (a nudge, retry or gate prompt), not an
/// operator, manager or task instruction.
fn is_loop_prompt(message: &ChatMessage) -> bool {
    let text = message.content.trim_start();
    text.starts_with("[harness]")
        || text == crate::agent_loop::LENGTH_ACT_RETRY_PROMPT
        || text == crate::agent_loop::FINAL_ANSWER_RETRY_PROMPT
        || LOOP_PROMPT_SOURCES
            .iter()
            .any(|source| text.starts_with(&format!("<{DAEMON_MESSAGE_TAG} source=\"{source}\">")))
}

/// #7547: a daemon notice (a wake, a watch report, a nudge), not an operator,
/// manager or task instruction: an envelope whose source is not one of
/// [`INSTRUCTION_SOURCES`].
fn is_daemon_notice(message: &ChatMessage) -> bool {
    daemon_message_source(&message.content)
        .is_some_and(|source| !INSTRUCTION_SOURCES.contains(&source))
}

/// The instructions a reset keeps word for word and those it drops, indices
/// into the history, ascending.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstructionPlan {
    /// The task first, then the newest instructions that fit the budget.
    pub kept: Vec<usize>,
    /// Older instructions beyond the budget.
    pub dropped: Vec<usize>,
    /// Daemon notices after the task, left out of the kept set and its budget.
    pub notices: usize,
}

/// The instructions in `history[head..end]` a reset keeps word for word: the
/// task (the first user message) always, then the other operator, manager and
/// task instructions newest first while they fit `budget_tokens`. Loop prompts
/// and daemon notices are not instructions and take none of the budget.
pub fn kept_instructions(
    history: &[ChatMessage],
    head: usize,
    end: usize,
    budget_tokens: u64,
) -> InstructionPlan {
    let users: Vec<usize> = (head.min(end)..end)
        .filter(|&idx| history[idx].role == MessageRole::User && !is_loop_prompt(&history[idx]))
        .collect();
    let Some((&task, rest)) = users.split_first() else {
        return InstructionPlan::default();
    };
    let mut plan = InstructionPlan {
        kept: vec![task],
        ..InstructionPlan::default()
    };
    let mut used = 0_u64;
    for &idx in rest.iter().rev() {
        if is_daemon_notice(&history[idx]) {
            plan.notices += 1;
            continue;
        }
        let cost = history[idx].estimated_tokens();
        if used.saturating_add(cost) <= budget_tokens {
            used += cost;
            plan.kept.push(idx);
        } else {
            plan.dropped.push(idx);
        }
    }
    plan.kept.sort_unstable();
    plan.dropped.sort_unstable();
    plan
}

pub(crate) fn instruction_budget(threshold_tokens: u64) -> u64 {
    threshold_tokens.saturating_mul(KEPT_INSTRUCTIONS_PERCENT) / 100
}

/// The conversation an applied reset may leave: [`RESET_HEADROOM_PERCENT`] of
/// the threshold.
fn headroom_tokens(threshold_tokens: u64) -> u64 {
    threshold_tokens.saturating_mul(RESET_HEADROOM_PERCENT) / 100
}

/// The kept set a reset of the whole of `history` rebuilds with: the one
/// [`recap_prompt`] names before the recap step and [`reset_copy`] keeps after.
pub fn reset_plan(history: &[ChatMessage], threshold_tokens: u64) -> InstructionPlan {
    kept_instructions(
        history,
        leading_system_len(history),
        history.len(),
        instruction_budget(threshold_tokens),
    )
}

/// `history` rebuilt as a reset leaves it: system prompt, the kept
/// instructions, then `marker`. Returns the rebuilt history and the kept and
/// dropped instruction counts.
fn reset_copy(
    history: &[ChatMessage],
    marker: Option<ChatMessage>,
    threshold_tokens: u64,
) -> (Vec<ChatMessage>, usize, usize) {
    let plan = reset_plan(history, threshold_tokens);
    let rebuilt = compacted_copy_pinned(history, history.len(), marker, &plan.kept);
    (rebuilt, plan.kept.len(), plan.dropped.len())
}

/// The persisted-history rebuild of an applied reset (`reset.applied` on the
/// `Compressed` row): the same instructions the live reset kept, then the marker.
pub fn rebuild_in_place(
    messages: &mut Vec<ChatMessage>,
    marker: Option<ChatMessage>,
    threshold_tokens: u64,
) {
    *messages = reset_copy(messages, marker, threshold_tokens).0;
}

/// The recap text of the recap step's response, or why it cannot be used.
/// Tool calls in it are refused either way.
pub fn recap_text(response: &ChatResponse) -> Result<String, &'static str> {
    if crate::agent_loop::is_output_limit_stop(response.stop_reason.as_deref()) {
        return Err("recap_truncated");
    }
    let text = response.content.trim();
    if text.is_empty() {
        return Err(if response.tool_calls.is_empty() {
            "recap_empty"
        } else {
            "recap_tool_call"
        });
    }
    Ok(text.to_string())
}

/// Finish the recap step: drop its prompt, then rebuild `history` as system
/// prompt + instructions + recap, or, when the recap cannot be used, run the
/// Tier 1 summary compaction to land at the reset headroom. Returns the
/// compaction to record; `None` when nothing was compacted.
///
/// # Errors
/// A failure of the summary transport itself (Tier 1 fallback only).
#[allow(clippy::too_many_arguments)]
pub async fn complete_recap(
    history: &mut Vec<ChatMessage>,
    response: &ChatResponse,
    trigger: ResetTrigger,
    turn_index: u32,
    policy: &CompactionPolicy,
    transport: &dyn SummaryTransport,
    model: &str,
    token_limit: u64,
    measure: &ContextMeasure,
    cancel: &CancellationToken,
) -> Result<Option<CompactionRecord>, CompactionError> {
    let Some(reset) = policy.reset.as_ref() else {
        return Ok(None);
    };
    if history.last().is_some_and(is_recap_prompt) {
        history.pop();
    }
    let hosted_tool_calls = response
        .tool_calls
        .iter()
        .filter(|call| call.hosted)
        .count();
    if hosted_tool_calls > 0 {
        tracing::warn!(
            hosted_tool_calls,
            "Harness context reset recap used a provider-hosted tool"
        );
    }
    let mut record = ResetRecord {
        threshold_tokens: reset.threshold_tokens,
        limit_tokens: reset.limit_tokens,
        conversation_tokens_before: trigger.conversation_tokens,
        turn_index,
        refused_tool_calls: response.tool_calls.len() - hosted_tool_calls,
        hosted_tool_calls,
        recap_prompt_tokens: response.usage.prompt_tokens,
        recap_cache_read_tokens: response.usage.cache_read_tokens,
        recap_cache_creation_tokens: response.usage.cache_creation_tokens,
        recap_output_tokens: response.usage.completion_tokens,
        ..ResetRecord::default()
    };
    // The rewritten history is measured by estimate, in the provider's units.
    let mut fresh = *measure;
    fresh.forget_report();
    let messages_before = history.len();
    let failure = match recap_text(response) {
        Ok(recap) => {
            let notice = trigger_notice(trigger.conversation_tokens, reset.threshold_tokens);
            let summary = format!("{RECAP_HEADER}\n{notice}\n\n{recap}");
            let marker = ChatMessage::system(format!("{SUMMARY_PREFIX}{summary}]"));
            let (rebuilt, kept, dropped) =
                reset_copy(history, Some(marker), reset.threshold_tokens);
            let conversation_after = fresh.conversation_tokens(&rebuilt);
            // #7547: an applied reset leaves headroom, so the next ordinary
            // step is not straight back at the threshold.
            if conversation_after <= headroom_tokens(reset.threshold_tokens) {
                record.applied = true;
                record.conversation_tokens_after = conversation_after;
                record.tokens_after = fresh.live_tokens(&rebuilt);
                record.recap_bytes = recap.len();
                record.kept_instructions = kept;
                record.dropped_instructions = dropped;
                *history = rebuilt;
                tracing::info!(
                    conversation_before = trigger.conversation_tokens,
                    conversation_after,
                    recap_bytes = recap.len(),
                    refused_tool_calls = record.refused_tool_calls,
                    "Harness context reset applied"
                );
                return Ok(Some(CompactionRecord {
                    summary: Some(summary),
                    kept_messages: 0,
                    messages_before,
                    tokens_before: trigger.live_tokens,
                    fallback: None,
                    cut_tool_results: 0,
                    archived_events: None,
                    cut_newest_tool_results: 0,
                    reset: Some(record),
                }));
            }
            record.recap_bytes = recap.len();
            "recap_overrun"
        }
        Err(reason) => reason,
    };
    tracing::warn!(
        failure,
        "Harness context reset recap unusable, falling back to Tier 1 compaction"
    );
    record.failure = Some(failure.to_string());
    // Tier 1 lands at the reset headroom (#7547), under the threshold: its
    // budget is the headroom plus the fixed front, which its own measure
    // counts, capped at the live context so it always fires. It keeps the
    // shortest tail: a reset budget holds few messages, often fewer than the
    // summary mode keeps.
    let tier_one = CompactionPolicy {
        keep_recent: KEEP_RECENT_MIN.min(policy.keep_recent),
        ..policy.clone()
    };
    let budget = headroom_tokens(reset.threshold_tokens)
        .saturating_add(fresh.front_tokens(history))
        .min(fresh.live_tokens(history));
    let compacted = compact_for_trigger(
        history,
        transport,
        model,
        token_limit,
        Some(budget),
        None,
        &fresh,
        &tier_one,
        Some(reset.threshold_tokens),
        cancel,
    )
    .await?;
    Ok(compacted.map(|mut compaction| {
        record.conversation_tokens_after = fresh.conversation_tokens(history);
        record.tokens_after = fresh.live_tokens(history);
        compaction.reset = Some(record);
        compaction
    }))
}

/// Whether `history` sits under the trigger that produced `record`, for the
/// compaction livelock detector: a reset's conversation threshold, else Tier 1's.
pub fn under_trigger(
    policy: &CompactionPolicy,
    record: &CompactionRecord,
    history: &[ChatMessage],
    measure: &ContextMeasure,
    token_limit: u64,
    budget_tokens: Option<u64>,
) -> bool {
    let messages_ok = history.len() < policy.message_trigger;
    match (&policy.reset, &record.reset) {
        (Some(reset), Some(_)) => {
            messages_ok && measure.conversation_tokens(history) < reset.threshold_tokens
        }
        _ => {
            messages_ok
                && measure.live_tokens(history)
                    < policy.threshold_tokens(token_limit, budget_tokens)
        }
    }
}

#[cfg(test)]
#[path = "compaction_reset_tests.rs"]
mod tests;
