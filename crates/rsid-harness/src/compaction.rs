//! Context compaction: the three tiers and the history-rebuild rules.
//!
//! Tier 1 summarizes through a [`SummaryTransport`]: the daemon implements it with
//! model-call admission, settlement and its provider, so this module holds no
//! authority and sees no credential.

use crate::tools::read_output::READ_OUTPUT_TOOL;
use crate::tools::spill_access::split_handle;
use crate::types::{ChatMessage, ChatRequest, ChatResponse, MessageRole, ToolCall};
use async_trait::async_trait;
pub use rsi_common::compaction_policy::CompactionPolicy;
use rsi_common::compaction_policy::{
    DEFAULT_MESSAGE_TRIGGER, SUMMARY_INSTRUCTION_MAX_TOKENS_PLACEHOLDER,
};
use rsi_common::spill::STUB_PREFIX;
use tokio_util::sync::CancellationToken;

/// Longest tool result a transcript line keeps (#3167). A command's exit code
/// and error lines sit at the end of its output, so an over-long result keeps
/// its head and tail plus the salient lines cut from the middle.
pub const TRANSCRIPT_TOOL_RESULT_CHARS: usize = 3_000;
/// Longest user or assistant text a transcript line keeps.
pub const TRANSCRIPT_TEXT_CHARS: usize = 1_500;
/// Longest tool-call argument string a transcript line keeps. The path a call
/// touches leads its arguments.
pub const TRANSCRIPT_TOOL_ARGS_CHARS: usize = 400;
/// Most salient lines recovered from a cut tool result's middle.
const SALIENT_LINES_MAX: usize = 12;
const SALIENT_LINE_CHARS: usize = 240;

fn is_salient_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    ["error", "exit", "fail", "panic", "denied", "not found"]
        .iter()
        .any(|needle| lower.contains(needle))
}

fn truncate_chars(text: &str, max: usize) -> &str {
    &text[..char_floor(text, max)]
}

/// Cut `text` to about `max` bytes: its head and tail, with the salient
/// (error/exit/failure) lines of the cut middle listed between them.
fn truncate_keep_ends(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let head_end = char_floor(text, max / 2);
    let tail_start = char_ceil(text, text.len().saturating_sub(max / 3)).max(head_end);
    let middle = &text[head_end..tail_start];
    let salient: Vec<&str> = middle
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && is_salient_line(line))
        .take(SALIENT_LINES_MAX)
        .map(|line| truncate_chars(line, SALIENT_LINE_CHARS))
        .collect();
    let mut out = String::with_capacity(max + 64);
    out.push_str(&text[..head_end]);
    out.push_str(&format!("\n... [{} bytes cut", middle.len()));
    if salient.is_empty() {
        out.push_str("] ...\n");
    } else {
        out.push_str("; salient lines:\n");
        out.push_str(&salient.join("\n"));
        out.push_str("\n] ...\n");
    }
    out.push_str(&text[tail_start..]);
    out
}

pub fn transcript_line(message: &ChatMessage) -> String {
    let role = match message.role {
        MessageRole::System => "system",
        MessageRole::User => "user",
        MessageRole::Assistant => "assistant",
        MessageRole::Tool => "tool",
    };
    // Image payloads belong in provider history, not the text-only summary.
    let (content, cap) = if message.role == MessageRole::Tool {
        (message.visible_tool_text(), TRANSCRIPT_TOOL_RESULT_CHARS)
    } else {
        (message.content.clone(), TRANSCRIPT_TEXT_CHARS)
    };
    let mut line = format!("[{role}]: {}", truncate_keep_ends(&content, cap));
    // The files an assistant touched and the commands it ran live in its tool
    // calls' arguments, not in its text (#3167).
    for call in &message.tool_calls {
        let args = truncate_chars(&call.arguments, TRANSCRIPT_TOOL_ARGS_CHARS);
        let cut = if args.len() < call.arguments.len() {
            "... [truncated]"
        } else {
            ""
        };
        line.push_str(&format!("\n[tool_call {}]: {args}{cut}", call.name));
    }
    line
}

/// Output budget of the summary call (#3167), derived from the compaction
/// threshold so a larger context budget buys a larger summary: 1/16 of the
/// threshold, between 3000 and 8000 tokens.
pub fn summary_max_tokens(token_limit: u64, budget_tokens: Option<u64>) -> u32 {
    summary_max_tokens_for(&CompactionPolicy::default(), token_limit, budget_tokens)
}

/// [`summary_max_tokens`] under `policy`: its `summary_tokens` when set, else the
/// value derived from the policy's threshold (#3199).
pub fn summary_max_tokens_for(
    policy: &CompactionPolicy,
    token_limit: u64,
    budget_tokens: Option<u64>,
) -> u32 {
    policy.summary_tokens.unwrap_or_else(|| {
        let threshold = policy.threshold_tokens(token_limit, budget_tokens);
        (threshold / 16).clamp(3_000, 8_000) as u32
    })
}

/// Output headroom the summary call gets beyond its summary length on a Claude
/// adaptive-thinking model (#7283): its thinking shares `max_tokens`, so a call
/// capped at the summary length alone could spend it all thinking and return an
/// empty or cut-off summary. The total stays at or under 16,000, a safe cap for
/// a non-streaming Messages request. Other routes keep the summary length: their
/// output caps are not known here, and an empty or cut-off summary is refused
/// either way ([`summary_outcome`]).
pub const SUMMARY_THINKING_HEADROOM_TOKENS: u32 = 8_000;

/// The summary call's `max_tokens` for `model` (#7283): the summary length, plus
/// [`SUMMARY_THINKING_HEADROOM_TOKENS`] on a Claude adaptive-thinking model.
pub fn summary_request_max_tokens(model: &str, summary_tokens: u32) -> u32 {
    if rsi_common::launch_choice::uses_adaptive_thinking(model) {
        summary_tokens.saturating_add(SUMMARY_THINKING_HEADROOM_TOKENS)
    } else {
        summary_tokens
    }
}

/// How a summary call's response ends (#7283): a response cut at its output
/// limit, or one with no text, is a failed summary, so compaction falls back to
/// its local truncation and records why, instead of replacing the middle of the
/// conversation with an empty or half summary.
pub fn summary_outcome(response: &ChatResponse) -> SummaryOutcome {
    if crate::agent_loop::is_output_limit_stop(response.stop_reason.as_deref()) {
        return SummaryOutcome::Failed(format!(
            "summary_truncated: the summary call stopped at its output limit ({})",
            response.stop_reason.as_deref().unwrap_or_default()
        ));
    }
    if response.content.trim().is_empty() {
        return SummaryOutcome::Failed("summary_empty: the summary call returned no text".into());
    }
    SummaryOutcome::Summary(response.content.clone())
}

/// The summary call's system prompt: a fixed structure so the facts an agent
/// needs to continue survive (#3167).
pub fn summary_instruction(max_tokens: u32, focus: Option<&str>) -> String {
    summary_instruction_for(&CompactionPolicy::default(), max_tokens, focus)
}

/// [`summary_instruction`] under `policy`: its `summary_instruction` replaces the
/// built-in text (`{max_tokens}` in it names the summary length), and the focus
/// items are appended either way (#3199).
pub fn summary_instruction_for(
    policy: &CompactionPolicy,
    max_tokens: u32,
    focus: Option<&str>,
) -> String {
    let mut text = match &policy.summary_instruction {
        Some(custom) => custom.replace(
            SUMMARY_INSTRUCTION_MAX_TOKENS_PLACEHOLDER,
            &max_tokens.to_string(),
        ),
        None => default_summary_instruction(max_tokens),
    };
    if let Some(focus) = focus {
        text.push_str(&format!("\nPreserve the following items: {focus}"));
    }
    text
}

pub(crate) const POINTERS_OVER_COPIES_CLAUSE: &str = "Prefer pointers to copies: cite file \
paths with line ranges, stored-output handles and event ranges you can read again instead of \
pasting content.";

fn default_summary_instruction(max_tokens: u32) -> String {
    format!(
        "You are compacting the middle of a long agentic coding session so the \
         agent can continue it. Write a structured summary of at most about {max_tokens} \
         tokens, with exactly these sections, using bullet points and keeping exact \
         paths, commands, exit codes and error messages:\n\
         ## Files touched\nEvery file created, edited, or deleted, with what changed.\n\
         ## Commands run\nEach notable command with its outcome (exit code, key output).\n\
         ## Open errors and failed attempts\nErrors still unresolved, and approaches already tried that failed, so they are not repeated.\n\
         ## Decisions and findings\nKey decisions and facts learned about the code.\n\
         ## Plan and remaining steps\nThe current plan, what is done, and the concrete next steps.\n\
         ## Pointers\nAddresses to read content again: stored-output handles (from `[rsi-spill <handle>]` stubs), recall event ranges, file paths with line ranges and job ids.\n\
         {POINTERS_OVER_COPIES_CLAUSE} Write \"none\" under a section with nothing to report."
    )
}

/// What one auto-compaction replaced (#796). The agent loop persists it as a
/// `Compressed` conversation event so a continued session rebuilds the same
/// summary-plus-tail history instead of the full raw transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionRecord {
    /// The summary that replaced the dropped middle; `None` when the summary
    /// call failed and the middle was only truncated.
    pub summary: Option<String>,
    /// Conversation messages kept verbatim after the summary (the system
    /// prompt is not counted).
    pub kept_messages: usize,
    /// History length, including the system prompt, before compaction.
    pub messages_before: usize,
    /// Estimated history tokens before compaction.
    pub tokens_before: u64,
    /// Why the summary was not produced: `None` for a real summary,
    /// `Some("policy_denied")` / `Some("summary_failed")` when the middle was
    /// only truncated locally (#974).
    pub fallback: Option<String>,
    /// Kept tool results this compaction cut to fit its target (#6268): the
    /// tail it kept is not always the tail the model sees whole.
    pub cut_tool_results: usize,
    /// Of [`Self::cut_tool_results`], those cut by the last stage, which is
    /// the one that reaches the newest exchange's results (the content the
    /// model is acting on).
    pub cut_newest_tool_results: usize,
    /// #7487: what a `reset` compaction did (or why its recap failed and this
    /// record is the Tier 1 fallback); `None` for a summary-mode compaction.
    pub reset: Option<crate::compaction_reset::ResetRecord>,
    // #7515: the recall events this compaction dropped, for the launch replay.
    pub archived_events: Option<crate::recall::ArchivedSpan>,
}

/// How many kept tool results one compaction step cut (#6268).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ToolResultCuts {
    /// Every kept result cut.
    total: usize,
    /// Those cut by the last stage, which reaches the newest exchange.
    newest: usize,
}

/// Number of leading `System` messages (the real system prompt). A resumed
/// history rebuilt from persisted events carries none.
pub fn leading_system_len(history: &[ChatMessage]) -> usize {
    history
        .iter()
        .take_while(|m| m.role == MessageRole::System)
        .count()
}

/// Append `addition` to the summary a compaction just wrote: in the live
/// history's summary marker and in `record`, which is persisted, so a continued
/// session rebuilds the same marker. A compaction that wrote no summary gets a
/// marker holding `addition` alone, ahead of the kept tail.
pub(crate) fn append_to_summary(
    history: &mut Vec<ChatMessage>,
    record: &mut CompactionRecord,
    addition: &str,
) {
    const SUMMARY_PREFIX: &str = "[Conversation summary: ";
    let tail_start = history.len().saturating_sub(record.kept_messages);
    let previous = record.summary.take().filter(|summary| !summary.is_empty());
    let summary = match &previous {
        Some(previous) => format!("{previous}\n\n{addition}"),
        None => addition.to_string(),
    };
    let marker = format!("{SUMMARY_PREFIX}{summary}]");
    let existing = previous.as_ref().and_then(|previous| {
        let old = format!("{SUMMARY_PREFIX}{previous}]");
        history[..tail_start]
            .iter()
            .rposition(|message| message.role == MessageRole::System && message.content == old)
    });
    match existing {
        Some(index) => history[index].content = marker,
        None => history.insert(tail_start, ChatMessage::system(marker)),
    }
    record.summary = Some(summary);
}

/// Indices in `history[head..tail_start]` of the messages compaction must
/// never summarize (#1058): the first user message (the task) and the latest
/// user message (the newest instruction, distinct on a continuation).
pub fn pinned_task_indices(history: &[ChatMessage], head: usize, tail_start: usize) -> Vec<usize> {
    let region = head.min(tail_start)..tail_start;
    let users = || {
        region
            .clone()
            .filter(|&idx| history[idx].role == MessageRole::User)
    };
    let mut pinned: Vec<usize> = users().next().into_iter().collect();
    if let Some(last) = users().last()
        && !pinned.contains(&last)
    {
        pinned.push(last);
    }
    pinned
}

/// The messages compaction would summarize: everything between the system
/// prompt and `tail_start` except the pinned task/instruction messages.
pub fn summarizable(history: &[ChatMessage], tail_start: usize) -> Vec<&ChatMessage> {
    let head = leading_system_len(history);
    let pinned = pinned_task_indices(history, head, tail_start);
    (head.min(tail_start)..tail_start)
        .filter(|idx| !pinned.contains(idx))
        .map(|idx| &history[idx])
        .collect()
}

/// Move a raw keep-recent boundary back onto the assistant message that owns
/// the first kept tool result (#1049). A boundary landing between an
/// assistant's `tool_calls` and their results keeps the results but drops
/// their assistant call, and `normalize_history` then drops the orphaned
/// results too, so the model loses its own tool results on the next request.
/// Parallel exchanges are the common case: one assistant message, several
/// results. Returns `start` unchanged when it does not split an exchange.
pub fn exchange_safe_tail_start(history: &[ChatMessage], start: usize) -> usize {
    let start = start.min(history.len());
    let Some(first_id) = history
        .get(start)
        .filter(|message| message.role == MessageRole::Tool)
        .and_then(|message| message.tool_call_id.clone())
    else {
        return start;
    };
    for idx in (0..start).rev() {
        match history[idx].role {
            MessageRole::Tool => continue,
            MessageRole::Assistant => {
                if history[idx]
                    .tool_calls
                    .iter()
                    .any(|call| call.id == first_id)
                {
                    return idx;
                }
                // Not a well-formed exchange; keep the raw boundary so
                // `normalize_history` still drops genuine orphans.
                return start;
            }
            _ => return start,
        }
    }
    start
}

/// Rebuild `history` as system prompt, pinned task messages (verbatim), an
/// optional `marker` (the summary), then the tail from `tail_start`. Every
/// compaction path and the persisted-history rebuild go through this, so the
/// original task survives however often history is compacted (#1058).
/// Compaction boundaries are exchange-safe, so `normalize_history` only has
/// genuine orphans to repair.
pub fn compact_in_place(
    history: &mut Vec<ChatMessage>,
    tail_start: usize,
    marker: Option<ChatMessage>,
) {
    *history = compacted_copy(history, tail_start, marker);
}

/// [`compact_in_place`] without touching `history`: the rebuilt history.
fn compacted_copy(
    history: &[ChatMessage],
    tail_start: usize,
    marker: Option<ChatMessage>,
) -> Vec<ChatMessage> {
    // #1049: never start the tail between an assistant's tool calls and their
    // results; `normalize_history` would drop the kept results as orphans.
    let tail_start = exchange_safe_tail_start(history, tail_start.min(history.len()));
    let head = leading_system_len(history);
    let pinned = pinned_task_indices(history, head, tail_start);
    compacted_copy_pinned(history, tail_start, marker, &pinned)
}

/// [`compacted_copy`] keeping `pinned` (indices in `history[head..tail_start]`,
/// ascending) verbatim ahead of the marker: the #7487 reset keeps every
/// instruction, not only the task and the latest one.
pub(crate) fn compacted_copy_pinned(
    history: &[ChatMessage],
    tail_start: usize,
    marker: Option<ChatMessage>,
    pinned: &[usize],
) -> Vec<ChatMessage> {
    let head = leading_system_len(history);
    // #7511: skill bodies the dropped messages showed are carried forward.
    let dropped: Vec<usize> = (head.min(tail_start)..tail_start)
        .filter(|idx| !pinned.contains(idx))
        .collect();
    let carried = crate::skills::reattachment(history, head, &dropped, tail_start..history.len());
    let mut rebuilt: Vec<ChatMessage> = history[..head.min(tail_start)].to_vec();
    rebuilt.extend(pinned.iter().map(|&idx| history[idx].clone()));
    // #7541: the reveals of dropped search results ride in one search exchange
    // after the pinned instructions and ahead of the marker, so a user turn
    // always precedes the call and a later turn always answers the exchange.
    if rebuilt
        .iter()
        .any(|message| message.role != MessageRole::System)
        && let Some(exchange) =
            crate::tool_reveal::carried_reveals(history, &dropped, tail_start..history.len())
    {
        rebuilt.extend(exchange);
    }
    rebuilt.extend(marker);
    // Never part of the leading system prompt: it follows a pinned task or marker.
    if rebuilt
        .iter()
        .any(|message| message.role != MessageRole::System)
    {
        rebuilt.extend(carried);
    }
    rebuilt.extend(history[tail_start..].iter().cloned());
    strip_replayed_thinking(&mut rebuilt);
    rebuilt
}

/// Drop the Messages thinking blocks (#7281) and the Responses reasoning items
/// (#7289) from every message. A signed thinking block binds the conversation
/// before it, so once history is rewritten (a compaction, a cut tool result)
/// the kept turns' blocks no longer match; removing all of them keeps the
/// blocks the model writes from here on valid. Responses reasoning is dropped
/// on the same edits, never replayed against a history it was not produced
/// with. Chat Completions reasoning (#3170) is left as it was.
pub fn strip_replayed_thinking(history: &mut [ChatMessage]) {
    for message in history {
        if message
            .reasoning_details
            .as_deref()
            .is_some_and(crate::providers::is_turn_layout)
        {
            message.reasoning_details = None;
        }
    }
}

/// Drop the summarizable middle, keeping the system prompt, the pinned task
/// messages and the last `keep_recent` messages. Shared by the compaction
/// fallback paths.
pub fn truncate_middle(
    history: &mut Vec<ChatMessage>,
    keep_recent: usize,
    messages_before: usize,
    tokens_before: u64,
    fallback: &str,
) -> CompactionRecord {
    let tail_start = exchange_safe_tail_start(history, messages_before - keep_recent);
    compact_in_place(history, tail_start, None);
    CompactionRecord {
        summary: None,
        kept_messages: messages_before - tail_start,
        messages_before,
        tokens_before,
        fallback: Some(fallback.to_string()),
        cut_tool_results: 0,
        archived_events: None,
        cut_newest_tool_results: 0,
        reset: None,
    }
}

/// Share of the token trigger, in percent, that a compaction fired by the token
/// trigger lands at or below: the truncation fallback (#6237) and a real
/// summary (#6243) alike, measured in the provider's units (#6246). The gap is
/// the hysteresis and the margin for a provider count above the estimate: the
/// next steps' results fit under the trigger before compaction fires again.
pub const FALLBACK_TARGET_PERCENT: u64 = 50;
/// Longest earlier tool result a truncation fallback keeps whole once the kept
/// tail alone is over its target (#6237). The newest exchange's results are
/// left whole at this stage.
pub const FALLBACK_KEPT_TOOL_RESULT_CHARS: usize = 2_000;
/// Fewest conversation messages a truncation fallback keeps verbatim when it
/// drops messages to reach its target (#6237); the newest exchange is never cut.
pub const FALLBACK_MIN_KEPT_MESSAGES: usize = 4;

/// Estimated live tokens of `history` with no provider report.
fn estimated_live_tokens(history: &[ChatMessage], overhead_tokens: u64) -> u64 {
    history
        .iter()
        .map(ChatMessage::estimated_tokens)
        .sum::<u64>()
        .saturating_add(overhead_tokens)
}

/// [`truncate_middle`] that lands at or below `target_tokens` (#6237). A kept
/// tail of large tool results can sit above the trigger by itself; truncating
/// to it fired compaction again on the very next step, so every step dropped
/// the agent's earlier findings and it re-read the same files. When the plain
/// `keep_recent` truncation is over the target this, in order, cuts earlier
/// kept tool results to [`FALLBACK_KEPT_TOOL_RESULT_CHARS`], keeps fewer
/// messages (whole exchanges, down to [`FALLBACK_MIN_KEPT_MESSAGES`]), then
/// cuts the newest exchange's results to [`OVERFLOW_TOOL_OUTPUT_MAX_CHARS`].
/// The plain truncation is kept as is when it already fits. The target is in
/// estimate units: `overhead_tokens` counts what every request carries besides
/// the history (the tool specs).
///
/// A continued session rebuilds the kept tail from persisted events, which
/// hold the uncut tool results; its next compaction cuts them again.
#[allow(clippy::too_many_arguments)]
pub fn truncate_below_target(
    history: &mut Vec<ChatMessage>,
    keep_recent: usize,
    messages_before: usize,
    tokens_before: u64,
    fallback: &str,
    target_tokens: u64,
    overhead_tokens: u64,
    trigger: CutTrigger,
) -> CompactionRecord {
    let mut tail_start = exchange_safe_tail_start(history, messages_before - keep_recent);
    let mut candidate = compacted_copy(history, tail_start, None);
    let fits = |candidate: &[ChatMessage]| {
        estimated_live_tokens(candidate, overhead_tokens) <= target_tokens
    };
    let note = format!("{FALLBACK_TOOL_OUTPUT_CUT_NOTE} ({trigger})");
    let mut cuts = ToolResultCuts::default();
    if !fits(&candidate) {
        cuts.total =
            cap_earlier_tool_results(&mut candidate, FALLBACK_KEPT_TOOL_RESULT_CHARS, &note);
    }
    while !fits(&candidate) {
        let Some(next) = next_exchange_start(history, tail_start) else {
            break;
        };
        if messages_before - next < FALLBACK_MIN_KEPT_MESSAGES {
            break;
        }
        tail_start = next;
        candidate = compacted_copy(history, tail_start, None);
        // The candidate is rebuilt, so the earlier stage's count restarts.
        cuts.total =
            cap_earlier_tool_results(&mut candidate, FALLBACK_KEPT_TOOL_RESULT_CHARS, &note);
    }
    if !fits(&candidate) {
        // Earlier results are already under this cap, so the stage cuts the
        // newest exchange's results.
        cuts.newest = shrink_tool_results(&mut candidate, OVERFLOW_TOOL_OUTPUT_MAX_CHARS, &note);
        cuts.total += cuts.newest;
    }
    *history = candidate;
    CompactionRecord {
        summary: None,
        kept_messages: messages_before - tail_start,
        messages_before,
        tokens_before,
        fallback: Some(fallback.to_string()),
        cut_tool_results: cuts.total,
        archived_events: None,
        cut_newest_tool_results: cuts.newest,
        reset: None,
    }
}

/// The first index after `start` that begins a whole exchange: the next
/// message that is not a tool result.
fn next_exchange_start(history: &[ChatMessage], start: usize) -> Option<usize> {
    (start + 1..history.len()).find(|&idx| history[idx].role != MessageRole::Tool)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CutTrigger {
    Tokens(u64),
    Reset(u64),
}

impl std::fmt::Display for CutTrigger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Tokens(tokens) => write!(f, "token trigger {tokens} tokens of live context"),
            Self::Reset(tokens) => write!(f, "reset threshold {tokens} conversation tokens"),
        }
    }
}

/// Note put in place of the middle of a tool result a truncation fallback cut.
const FALLBACK_TOOL_OUTPUT_CUT_NOTE: &str =
    "of this tool result cut by context compaction (no summary was available)";
/// Note put in place of the middle of a kept tool result cut after a summary
/// (#6243).
const SUMMARY_TOOL_OUTPUT_CUT_NOTE: &str =
    "of this tool result cut by context compaction to stay under the trigger";
const OVERFLOW_TOOL_OUTPUT_CUT_NOTE: &str = "of tool output truncated after a context overflow";
const NO_SUMMARY_CLAUSE: &str = " (no summary was available)";
const RESULT_LIMIT_PREFIX: &str = "; per-result limit ";

// #7958: a recoverable address replaces the claim that nothing is available.
fn addressed_cut_note(note: &str, address: &str) -> String {
    let reason = note.replacen(NO_SUMMARY_CLAUSE, "", 1);
    format!("{reason}; recover with {address}")
}

/// Format: `read_output {"handle":"<key>/<n>"}`, from a leading `[rsi-spill <handle>]` stub or the `read_output` call.
fn stored_output_address(text: &str, call: Option<&ToolCall>) -> Option<String> {
    let stub = text
        .strip_prefix("Error: ")
        .unwrap_or(text)
        .strip_prefix(STUB_PREFIX)
        .and_then(|rest| rest.split_once(']'))
        .map(|(handle, _)| handle.to_string());
    let read = || {
        let call = call.filter(|call| call.name == READ_OUTPUT_TOOL)?;
        let arguments: serde_json::Value = serde_json::from_str(&call.arguments).ok()?;
        Some(arguments.get("handle")?.as_str()?.trim().to_string())
    };
    stub.or_else(read)
        .filter(|handle| split_handle(handle).is_some())
        .map(|handle| {
            format!(
                "{READ_OUTPUT_TOOL} {}",
                serde_json::json!({ "handle": handle })
            )
        })
}

// #7958: only a marker that names no address and cuts exactly `original` gains one.
pub(crate) fn address_cut_result(cut: &str, original: &str, address: &str) -> Option<String> {
    [
        FALLBACK_TOOL_OUTPUT_CUT_NOTE,
        SUMMARY_TOOL_OUTPUT_CUT_NOTE,
        OVERFLOW_TOOL_OUTPUT_CUT_NOTE,
    ]
    .into_iter()
    .find_map(|note| {
        let start = format!(" bytes {note}");
        cut.match_indices(&start).find_map(|(at, _)| {
            let (head, bytes) = cut[..at].rsplit_once("\n[... ")?;
            let (details, tail) = cut[at + start.len()..].split_once(" ...]\n")?;
            let (trigger, limit) =
                details.split_at(details.find(RESULT_LIMIT_PREFIX).unwrap_or(details.len()));
            if !(trigger.is_empty() || (trigger.starts_with(" (") && trigger.ends_with(')'))) {
                return None;
            }
            let dropped: usize = bytes.parse().ok()?;
            let cuts_original = original.len() == head.len() + dropped + tail.len()
                && original.starts_with(head)
                && original.ends_with(tail);
            cuts_original.then(|| {
                let note = addressed_cut_note(&format!("{note}{trigger}"), address);
                format!("{head}\n[... {dropped} bytes {note}{limit} ...]\n{tail}")
            })
        })
    })
}

/// Cuts the tool results that precede the newest assistant tool call to
/// `max_chars`; the newest exchange's own results stay whole.
fn cap_earlier_tool_results(history: &mut [ChatMessage], max_chars: usize, note: &str) -> usize {
    let newest_call = history
        .iter()
        .rposition(|message| {
            message.role == MessageRole::Assistant && !message.tool_calls.is_empty()
        })
        .unwrap_or(history.len());
    shrink_tool_results(&mut history[..newest_call], max_chars, note)
}

/// Live-context size at which Tier 1 compaction fires: 75% of the model's
/// window, or the absolute budget when that is lower.
pub fn compaction_threshold_tokens(token_limit: u64, budget_tokens: Option<u64>) -> u64 {
    CompactionPolicy::default().threshold_tokens(token_limit, budget_tokens)
}

/// Message-count backstop for Tier 1 compaction. It sits below `hard_trim`'s
/// 200-message cap so the summarizing path runs first, and far above the old
/// 50: at two messages per tool call, 50 compacted a Harness worker every ~25
/// calls (#1058). Raised from 150 (#3167): 150 messages is about 75 tool calls,
/// so it fired well before the token budget on a worker with the default
/// 150-iteration cap. Real pacing is token-driven (75% of the window or the
/// #966 budget, whichever is lower); this only guards a history of many tiny
/// messages from reaching `hard_trim`, which drops the middle unsummarized.
pub const AUTO_COMPACT_MESSAGE_TRIGGER: usize = DEFAULT_MESSAGE_TRIGGER;

/// How one summary call ended, as reported by the daemon's transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SummaryOutcome {
    /// The provider returned this summary text.
    Summary(String),
    /// Model-call policy denied the call (#974): it was never attempted.
    PolicyDenied,
    /// The call was attempted and failed; the transport has settled it.
    Failed(String),
    /// The turn was cancelled while the call was in flight; the transport settled it.
    Interrupted,
}

/// A failure of the transport itself (admission or settlement), not of the summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionError(pub String);

impl std::fmt::Display for CompactionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CompactionError {}

/// Admits, runs and settles one summary call.
#[async_trait]
pub trait SummaryTransport: Send + Sync {
    /// `admission_key` and `transcript` identify the call for admission; `request` is the
    /// chat request to send when admitted.
    async fn summarize(
        &self,
        request: &ChatRequest,
        admission_key: &str,
        transcript: &str,
        cancel: &CancellationToken,
    ) -> Result<SummaryOutcome, CompactionError>;
}

/// Tier 1 — Auto-compaction
/// Triggers at 75% token usage, at the absolute `budget_tokens` when that is
/// lower (#966: an OpenRouter step costs roughly its live context), or at
/// [`AUTO_COMPACT_MESSAGE_TRIGGER`] messages. Keeps the system prompt, the
/// first user task message and the latest user instruction verbatim (#1058),
/// and the last 20 messages (fewer when the token trigger fired and they would
/// leave the context over [`FALLBACK_TARGET_PERCENT`] of it, #6243), and uses
/// the transport to summarize the rest. Falls back to truncation on error.
/// Returns what it replaced, or `None` when nothing was compacted.
pub async fn auto_compact(
    history: &mut Vec<ChatMessage>,
    transport: &dyn SummaryTransport,
    model: &str,
    token_limit: u64,
    budget_tokens: Option<u64>,
    focus: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Option<CompactionRecord>, CompactionError> {
    auto_compact_measured(
        history,
        transport,
        model,
        token_limit,
        budget_tokens,
        focus,
        &ContextMeasure::default(),
        cancel,
    )
    .await
}

/// What the loop knows about the live context besides the message text
/// (#3166). The trigger prefers the provider's own count of its last prompt
/// (it includes tool-call arguments and the tool specs) over our estimate.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ContextMeasure {
    /// Full prompt tokens the provider reported for its last call; 0 when it
    /// reported none or the history changed under it (after a compaction).
    pub reported_prompt_tokens: u64,
    /// History length of the request that call answered. Messages at or after
    /// this index were appended since.
    pub reported_history_len: usize,
    /// Estimated tokens of the tool specs every request carries; used only by
    /// the fallback estimate, since a reported count already includes them.
    pub tool_spec_tokens: u64,
    /// Provider tokens per estimated token, in thousandths, learned from the
    /// last provider report ([`ContextMeasure::record_report`]) and kept across
    /// [`ContextMeasure::forget_report`] (#6246): a rewritten history is
    /// measured in the provider's units until its next report. 0 means none
    /// learned (1.0).
    pub estimate_scale_permille: u64,
    /// Estimated tokens of the tool specs the reported request carried, set by
    /// [`ContextMeasure::record_report`]; `None` means the same as
    /// [`ContextMeasure::tool_spec_tokens`]. Specs that grew since (a tool
    /// revealed by search, #7499) are not in the reported count, so
    /// [`ContextMeasure::live_tokens`] adds the growth.
    pub reported_tool_spec_tokens: Option<u64>,
}

/// Bounds of [`ContextMeasure::estimate_scale_permille`]. The floor keeps the
/// estimate the least a history can measure; the ceiling keeps a report that
/// counts content the history does not hold from shrinking a compaction to
/// nothing.
const ESTIMATE_SCALE_MIN_PERMILLE: u64 = 1_000;
const ESTIMATE_SCALE_MAX_PERMILLE: u64 = 4_000;

impl ContextMeasure {
    /// Live-context tokens of `history`: the provider-reported prompt tokens
    /// plus an estimate for the messages appended since that call, or, with no
    /// usable report, the estimate of every message plus the tool specs. Both
    /// estimates are in the provider's units (scaled by the learned ratio,
    /// #6246, #6269): a provider that counts tool results above the estimate
    /// does so for the messages appended since its report too, so the trigger
    /// does not fire late between reports.
    pub fn live_tokens(&self, history: &[ChatMessage]) -> u64 {
        if self.report_describes(history) {
            let appended: u64 = history[self.reported_history_len..]
                .iter()
                .map(ChatMessage::estimated_tokens)
                .sum();
            // #7499: schemas advertised since the report, not yet in its count.
            let appended = appended.saturating_add(self.tool_spec_growth());
            return self
                .reported_prompt_tokens
                .saturating_add(scale_estimate(appended, self.stored_scale_permille()));
        }
        scale_estimate(
            estimated_live_tokens(history, self.tool_spec_tokens),
            self.stored_scale_permille(),
        )
    }

    /// #7487: tokens of the fixed front every request repeats (the leading
    /// system prompt and the tool specs), estimated in the provider's units.
    pub fn front_tokens(&self, history: &[ChatMessage]) -> u64 {
        let head = leading_system_len(history);
        let system: u64 = history[..head]
            .iter()
            .map(ChatMessage::estimated_tokens)
            .sum();
        scale_estimate(
            system.saturating_add(self.tool_spec_tokens),
            self.scale_permille(history),
        )
    }

    /// #7487: [`Self::live_tokens`] without the fixed front: the conversation
    /// the reset threshold counts.
    pub fn conversation_tokens(&self, history: &[ChatMessage]) -> u64 {
        self.live_tokens(history)
            .saturating_sub(self.front_tokens(history))
    }

    /// Record the provider's count of the prompt it was sent as `history`, and
    /// learn the provider-to-estimate ratio from it. A call with no count
    /// keeps the ratio learned before.
    pub fn record_report(&mut self, reported_prompt_tokens: u64, history: &[ChatMessage]) {
        self.reported_prompt_tokens = reported_prompt_tokens;
        self.reported_history_len = history.len();
        self.reported_tool_spec_tokens = Some(self.tool_spec_tokens);
        if reported_prompt_tokens > 0 {
            self.estimate_scale_permille = self.scale_permille(history);
        }
    }

    /// Provider tokens per estimated token, in thousandths: from the report
    /// when it describes `history` (only the reported prefix, so messages
    /// appended since and measured by estimate do not dilute it), else the
    /// ratio learned from the last report, clamped to
    /// [`ESTIMATE_SCALE_MIN_PERMILLE`]..=[`ESTIMATE_SCALE_MAX_PERMILLE`].
    pub fn scale_permille(&self, history: &[ChatMessage]) -> u64 {
        if !self.report_describes(history) {
            return self.stored_scale_permille();
        }
        let estimate = estimated_live_tokens(
            &history[..self.reported_history_len],
            self.reported_spec_tokens(),
        )
        .max(1);
        let ratio = u128::from(self.reported_prompt_tokens) * 1_000 / u128::from(estimate);
        u64::try_from(ratio)
            .unwrap_or(u64::MAX)
            .clamp(ESTIMATE_SCALE_MIN_PERMILLE, ESTIMATE_SCALE_MAX_PERMILLE)
    }

    /// The spec tokens the reported request carried.
    fn reported_spec_tokens(&self) -> u64 {
        self.reported_tool_spec_tokens
            .unwrap_or(self.tool_spec_tokens)
    }

    /// Spec tokens the next request carries beyond the reported one; a smaller
    /// list adds nothing (the report stays the conservative count).
    fn tool_spec_growth(&self) -> u64 {
        self.tool_spec_tokens
            .saturating_sub(self.reported_spec_tokens())
    }

    fn stored_scale_permille(&self) -> u64 {
        self.estimate_scale_permille
            .clamp(ESTIMATE_SCALE_MIN_PERMILLE, ESTIMATE_SCALE_MAX_PERMILLE)
    }

    fn report_describes(&self, history: &[ChatMessage]) -> bool {
        self.reported_prompt_tokens > 0 && history.len() >= self.reported_history_len
    }

    /// Forget the provider report: the history it described was rewritten.
    /// The ratio learned from it stays, so the rewritten history is still
    /// measured in the provider's units.
    pub fn forget_report(&mut self) {
        self.reported_prompt_tokens = 0;
        self.reported_history_len = 0;
        self.reported_tool_spec_tokens = None;
    }
}

/// `estimate` in the provider's units at `scale_permille`.
fn scale_estimate(estimate: u64, scale_permille: u64) -> u64 {
    u64::try_from(u128::from(estimate) * u128::from(scale_permille) / 1_000).unwrap_or(u64::MAX)
}

/// `provider_tokens` in estimate units at `scale_permille`.
fn unscale_tokens(provider_tokens: u64, scale_permille: u64) -> u64 {
    u64::try_from(u128::from(provider_tokens) * 1_000 / u128::from(scale_permille.max(1)))
        .unwrap_or(u64::MAX)
}

/// [`auto_compact`] with the live-context [`ContextMeasure`] the agent loop
/// keeps from its provider calls.
#[allow(clippy::too_many_arguments)]
pub async fn auto_compact_measured(
    history: &mut Vec<ChatMessage>,
    transport: &dyn SummaryTransport,
    model: &str,
    token_limit: u64,
    budget_tokens: Option<u64>,
    focus: Option<&str>,
    measure: &ContextMeasure,
    cancel: &CancellationToken,
) -> Result<Option<CompactionRecord>, CompactionError> {
    auto_compact_with_policy(
        history,
        transport,
        model,
        token_limit,
        budget_tokens,
        focus,
        measure,
        &CompactionPolicy::default(),
        cancel,
    )
    .await
}

/// [`auto_compact_measured`] under a [`CompactionPolicy`] (#3199): the policy's
/// trigger, kept messages, window share and summary request replace the
/// built-in values. The default policy is the built-in behaviour.
#[allow(clippy::too_many_arguments)]
pub async fn auto_compact_with_policy(
    history: &mut Vec<ChatMessage>,
    transport: &dyn SummaryTransport,
    model: &str,
    token_limit: u64,
    budget_tokens: Option<u64>,
    focus: Option<&str>,
    measure: &ContextMeasure,
    policy: &CompactionPolicy,
    cancel: &CancellationToken,
) -> Result<Option<CompactionRecord>, CompactionError> {
    compact_for_trigger(
        history,
        transport,
        model,
        token_limit,
        budget_tokens,
        focus,
        measure,
        policy,
        None,
        cancel,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn compact_for_trigger(
    history: &mut Vec<ChatMessage>,
    transport: &dyn SummaryTransport,
    model: &str,
    token_limit: u64,
    budget_tokens: Option<u64>,
    focus: Option<&str>,
    measure: &ContextMeasure,
    policy: &CompactionPolicy,
    reset_threshold: Option<u64>,
    cancel: &CancellationToken,
) -> Result<Option<CompactionRecord>, CompactionError> {
    let message_count = history.len();
    let total_tokens = measure.live_tokens(history);
    let threshold_tokens = policy.threshold_tokens(token_limit, budget_tokens);

    if focus.is_none() && total_tokens < threshold_tokens && message_count < policy.message_trigger
    {
        return Ok(None);
    }

    tracing::info!(
        total_tokens,
        messages = message_count,
        "Auto-compacting conversation history"
    );

    let keep_recent = policy.keep_recent;
    if message_count <= keep_recent + 1 {
        return Ok(None);
    }

    // #6237/#6243/#6246: when the token trigger fired, every compaction step
    // (a summary or the truncation fallback) lands at or under
    // FALLBACK_TARGET_PERCENT of the trigger, measured in the provider's units
    // (the ratio learned from its last report), so the next step does not
    // compact again. Fired by the message count or a focus request below the
    // token trigger, the plain keep_recent tail is kept as before.
    let shaping = (total_tokens >= threshold_tokens).then(|| {
        let halved = |tokens: u64| tokens.saturating_mul(FALLBACK_TARGET_PERCENT) / 100;
        let (tokens, trigger) = match reset_threshold {
            // #7966: halving a budget that holds the fixed front cut every result to its floor.
            Some(reset) => (
                threshold_tokens.min(halved(policy.threshold_tokens(token_limit, None))),
                CutTrigger::Reset(reset),
            ),
            None => (
                halved(threshold_tokens),
                CutTrigger::Tokens(threshold_tokens),
            ),
        };
        ShapeTarget {
            tokens: unscale_tokens(tokens, measure.scale_permille(history)),
            overhead: measure.tool_spec_tokens,
            trigger,
        }
    });
    let summary_tokens = summary_max_tokens_for(policy, token_limit, budget_tokens);

    // #1049: the boundary never splits a tool exchange, so the kept tail is
    // whole and the record's count matches what actually stayed.
    let keep_tail_start = exchange_safe_tail_start(history, message_count - keep_recent);
    // #6243: a kept tail of large tool results can sit over the target by
    // itself; summarize whole exchanges from its front until the tail plus a
    // full-length summary fits.
    let tail_start = match &shaping {
        Some(target) => summary_tail_start(
            history,
            keep_tail_start,
            target.tokens.saturating_sub(u64::from(summary_tokens)),
            target.overhead,
        ),
        None => keep_tail_start,
    };
    let to_summarize = summarizable(history, tail_start);
    if to_summarize.is_empty() {
        return Ok(None);
    }

    let transcript: String = to_summarize
        .iter()
        .map(|m| transcript_line(m))
        .collect::<Vec<_>>()
        .join("\n");

    let summary_instruction = summary_instruction_for(policy, summary_tokens, focus);

    // #7510: a one-off: no later request repeats this transcript, so the route
    // writes no cache entry for it.
    let summary_request = ChatRequest {
        temperature: Some(0.2),
        ..ChatRequest::one_off(
            model,
            vec![
                ChatMessage::system(&summary_instruction),
                ChatMessage::user(&transcript),
            ],
            Some(summary_request_max_tokens(model, summary_tokens)),
        )
    };

    if cancel.is_cancelled() {
        return Ok(None);
    }
    // #974: a policy denial (e.g. paid background work disabled by default in
    // Normal mode) means the summary call is never attempted; fall back to
    // local truncation so the turn keeps going. Other admission errors
    // propagate.
    let outcome = transport
        .summarize(
            &summary_request,
            &format!("messages:{message_count}:tokens:{total_tokens}"),
            &transcript,
            cancel,
        )
        .await?;

    // #7283: an empty summary is a failed one, whatever the transport
    // reported (the daemon transport also refuses a cut-off one).
    let outcome = match outcome {
        SummaryOutcome::Summary(summary) if summary.trim().is_empty() => {
            SummaryOutcome::Failed("summary_empty: the summary call returned no text".into())
        }
        outcome => outcome,
    };
    let summary = match outcome {
        SummaryOutcome::Summary(summary) => summary,
        SummaryOutcome::PolicyDenied => {
            tracing::warn!(
                "Auto-compact summary denied by model-call policy, falling back to truncation"
            );
            return Ok(Some(fallback_truncation(
                history,
                keep_recent,
                message_count,
                total_tokens,
                shaping.as_ref(),
                "policy_denied",
            )));
        }
        SummaryOutcome::Interrupted => return Ok(None),
        SummaryOutcome::Failed(error) => {
            tracing::warn!(%error, "Auto-compact LLM summary failed, falling back to truncation");
            // On LLM failure, fall back to local truncation (just drop the middle)
            return Ok(Some(fallback_truncation(
                history,
                keep_recent,
                message_count,
                total_tokens,
                shaping.as_ref(),
                "summary_failed",
            )));
        }
    };

    // Replace the summarized middle with a single system summary message; the
    // task and latest instruction stay verbatim ahead of it.
    compact_in_place(
        history,
        tail_start,
        Some(ChatMessage::system(&format!(
            "[Conversation summary: {}]",
            summary
        ))),
    );
    // #6243: re-measure what the summary left. Over the target (a long
    // summary, a large pinned task, or a newest exchange that is large by
    // itself) the kept tool results are cut the way the fallback cuts them.
    let cuts = match &shaping {
        Some(target) => cap_kept_results_to_target(history, target),
        None => ToolResultCuts::default(),
    };

    tracing::info!(
        new_len = history.len(),
        cut_tool_results = cuts.total,
        cut_newest_tool_results = cuts.newest,
        "Auto-compaction complete"
    );
    Ok(Some(CompactionRecord {
        summary: Some(summary),
        kept_messages: message_count - tail_start,
        messages_before: message_count,
        tokens_before: total_tokens,
        fallback: None,
        cut_tool_results: cuts.total,
        archived_events: None,
        cut_newest_tool_results: cuts.newest,
        reset: None,
    }))
}

/// Where a compaction fired by the token trigger lands (#6237, #6243): at or
/// under `tokens`, in estimate units already scaled from the provider's count
/// (#6246), with `overhead` estimated tokens of tool specs on every request.
#[derive(Debug, Clone, Copy)]
struct ShapeTarget {
    tokens: u64,
    overhead: u64,
    trigger: CutTrigger,
}

/// The local truncation a denied or failed summary falls back to (#974). When
/// the token trigger fired (`shaping` is set), the truncation lands at or below
/// [`FALLBACK_TARGET_PERCENT`] of the trigger (#6237), so it cannot fire again
/// on the next step. Fired by the message count or a focus request below the
/// token trigger, the plain `keep_recent` truncation already stays under both
/// triggers and is kept unchanged.
fn fallback_truncation(
    history: &mut Vec<ChatMessage>,
    keep_recent: usize,
    message_count: usize,
    total_tokens: u64,
    shaping: Option<&ShapeTarget>,
    fallback: &str,
) -> CompactionRecord {
    let Some(target) = shaping else {
        return truncate_middle(history, keep_recent, message_count, total_tokens, fallback);
    };
    truncate_below_target(
        history,
        keep_recent,
        message_count,
        total_tokens,
        fallback,
        target.tokens,
        target.overhead,
        target.trigger,
    )
}

/// The tail a summary keeps when the token trigger fired (#6243): from
/// `tail_start` (the `keep_recent` boundary), whole exchanges move into the
/// summarized middle until the rebuilt history without the summary fits in
/// `budget` estimated tokens, keeping at least [`FALLBACK_MIN_KEPT_MESSAGES`].
/// The plain boundary is kept when it already fits, so a summary only covers
/// more when the kept tail alone would leave the context over the target.
fn summary_tail_start(
    history: &[ChatMessage],
    mut tail_start: usize,
    budget: u64,
    overhead: u64,
) -> usize {
    let messages = history.len();
    while estimated_live_tokens(&compacted_copy(history, tail_start, None), overhead) > budget {
        let Some(next) = next_exchange_start(history, tail_start) else {
            break;
        };
        if messages - next < FALLBACK_MIN_KEPT_MESSAGES {
            break;
        }
        tail_start = next;
    }
    tail_start
}

/// Cuts kept tool results until `history` fits `target` (#6243): first the
/// results before the newest tool call to [`FALLBACK_KEPT_TOOL_RESULT_CHARS`],
/// then every result to [`OVERFLOW_TOOL_OUTPUT_MAX_CHARS`]. A history that
/// already fits is left alone. Returns how many results each stage cut (#6268).
fn cap_kept_results_to_target(history: &mut [ChatMessage], target: &ShapeTarget) -> ToolResultCuts {
    let note = format!("{SUMMARY_TOOL_OUTPUT_CUT_NOTE} ({})", target.trigger);
    let fits =
        |history: &[ChatMessage]| estimated_live_tokens(history, target.overhead) <= target.tokens;
    let mut cuts = ToolResultCuts::default();
    if fits(history) {
        return cuts;
    }
    cuts.total = cap_earlier_tool_results(history, FALLBACK_KEPT_TOOL_RESULT_CHARS, &note);
    if !fits(history) {
        cuts.newest = shrink_tool_results(history, OVERFLOW_TOOL_OUTPUT_MAX_CHARS, &note);
        cuts.total += cuts.newest;
    }
    cuts
}

/// Consecutive unproductive auto-compactions that end a turn typed
/// `compaction_livelock` (#6237, #6243).
pub const COMPACTION_LIVELOCK_LIMIT: u32 = 3;

/// Detects a turn that keeps compacting without making progress (#6237). An
/// auto-compaction (a truncation fallback or a real summary, #6243) is
/// unproductive when it could not bring the context under the trigger, or when
/// no tool exchange new to this turn (a name, arguments and result not seen
/// before: a read of changed content is progress, #6270) ran
/// since the previous compaction: the agent only re-ran calls it had already
/// made, so compacting again buys nothing (and a summary costs a paid call).
/// A productive compaction restarts the count, so a run of compactions that
/// make no progress ends the turn whether or not the summaries succeed.
#[derive(Debug)]
pub struct CompactionLivelockDetector {
    seen_calls: std::collections::HashSet<u64>,
    new_call_since_compaction: bool,
    consecutive: u32,
}

impl Default for CompactionLivelockDetector {
    fn default() -> Self {
        Self {
            seen_calls: std::collections::HashSet::new(),
            // The turn's first compaction is judged on the trigger alone.
            new_call_since_compaction: true,
            consecutive: 0,
        }
    }
}

impl CompactionLivelockDetector {
    /// Record a completed tool exchange by its fingerprint of name, arguments
    /// and result (#6270).
    pub fn note_tool_call(&mut self, fingerprint: u64) {
        if self.seen_calls.insert(fingerprint) {
            self.new_call_since_compaction = true;
        }
    }

    /// Record one auto-compaction; `under_trigger` is whether the history it
    /// left measures under both compaction triggers. Returns the count of
    /// consecutive unproductive compactions once it reaches
    /// [`COMPACTION_LIVELOCK_LIMIT`].
    pub fn note_compaction(&mut self, under_trigger: bool) -> Option<u32> {
        let productive = under_trigger && self.new_call_since_compaction;
        self.new_call_since_compaction = false;
        self.consecutive = if productive { 0 } else { self.consecutive + 1 };
        (self.consecutive >= COMPACTION_LIVELOCK_LIMIT).then_some(self.consecutive)
    }
}

/// Tier 2 — Force compaction
/// Emergency compaction when context is exhausted. Keeps the system prompt,
/// the pinned task messages (#1058) and the last 4 messages, dropping
/// everything in between. No LLM call.
pub fn force_compact(history: &mut Vec<ChatMessage>) {
    if history.len() <= 5 {
        return;
    }
    let tail_start = history.len() - 4;
    compact_in_place(
        history,
        tail_start,
        Some(ChatMessage::user(
            "[Previous conversation truncated due to context exhaustion]",
        )),
    );
}

/// Focus handed to the summary call when the provider rejected a request as
/// over the context window (#3164).
const OVERFLOW_COMPACTION_FOCUS: &str =
    "the original task, the latest instruction, files changed, and the current state of the work";

/// Compacts after a provider `context_length_exceeded` (#3164). Always
/// compacts, whatever the size estimate says: the provider's count beats ours.
/// The summarizing tier runs first; when it cannot shrink the history (too
/// short, or its summary call failed or was denied and fell back to keeping 20
/// messages) the emergency tier ([`force_compact`]) drops down to the last 4.
/// Returns `None` when nothing could be removed, so a retry would only
/// overflow again.
///
/// The tail kept by either tier is verbatim, so a huge recent tool result
/// would survive and overflow the retry too. After compaction every tool
/// result over [`OVERFLOW_TOOL_OUTPUT_MAX_CHARS`] is cut to its head and tail
/// ([`shrink_oversized_tool_results`]); that alone is a retryable shrink for a
/// history too short to compact (reported with fallback
/// `tool_output_truncated`).
pub async fn compact_after_overflow(
    history: &mut Vec<ChatMessage>,
    transport: &dyn SummaryTransport,
    model: &str,
    token_limit: u64,
    budget_tokens: Option<u64>,
    cancel: &CancellationToken,
) -> Result<Option<CompactionRecord>, CompactionError> {
    let messages_before = history.len();
    let tokens_before: u64 = history.iter().map(|m| m.estimated_tokens()).sum();
    let record = compact_tiers_after_overflow(
        history,
        transport,
        model,
        token_limit,
        budget_tokens,
        cancel,
        messages_before,
        tokens_before,
    )
    .await?;
    if cancel.is_cancelled() {
        return Ok(record);
    }
    let shrunk = shrink_oversized_tool_results(history, OVERFLOW_TOOL_OUTPUT_MAX_CHARS);
    if record.is_none() && shrunk > 0 {
        return Ok(Some(CompactionRecord {
            summary: None,
            kept_messages: history.len() - leading_system_len(history),
            messages_before,
            tokens_before,
            fallback: Some("tool_output_truncated".to_string()),
            cut_tool_results: shrunk,
            archived_events: None,
            cut_newest_tool_results: 0,
            reset: None,
        }));
    }
    Ok(record)
}

/// Longest tool result kept whole on the overflow-retry path.
pub const OVERFLOW_TOOL_OUTPUT_MAX_CHARS: usize = 8_000;

/// Cuts every tool result longer than `max_chars` to its head and tail around
/// a marker, as plain text (typed blocks such as images are dropped from the
/// retained copy). Returns how many messages shrank.
pub fn shrink_oversized_tool_results(history: &mut [ChatMessage], max_chars: usize) -> usize {
    let shrunk = shrink_tool_results(history, max_chars, OVERFLOW_TOOL_OUTPUT_CUT_NOTE);
    if shrunk > 0 {
        // #7281: a cut result is a history edit.
        strip_replayed_thinking(history);
    }
    shrunk
}

/// [`shrink_oversized_tool_results`] with `note` naming why the middle was cut.
fn shrink_tool_results(history: &mut [ChatMessage], max_chars: usize, note: &str) -> usize {
    let mut shrunk = 0;
    for index in 0..history.len() {
        let (earlier, rest) = history.split_at_mut(index);
        let message = &mut rest[0];
        if message.role != MessageRole::Tool || message.content.len() <= max_chars {
            continue;
        }
        let text = message.visible_tool_text();
        let head_len = char_floor(&text, max_chars / 2);
        let tail_start = char_ceil(&text, text.len().saturating_sub(max_chars / 4));
        let cut = if head_len < tail_start {
            let call = message.tool_call_id.as_deref().and_then(|id| {
                earlier
                    .iter()
                    .rev()
                    .flat_map(|earlier| &earlier.tool_calls)
                    .find(|call| call.id == id)
            });
            let note = match stored_output_address(&text, call) {
                Some(address) => addressed_cut_note(note, &address),
                None => note.to_string(),
            };
            format!(
                "{}\n[... {} bytes {note}{RESULT_LIMIT_PREFIX}{max_chars} bytes ...]\n{}",
                &text[..head_len],
                tail_start - head_len,
                &text[tail_start..]
            )
        } else {
            text
        };
        if cut.len() < message.content.len() {
            message.content = cut;
            shrunk += 1;
        }
    }
    shrunk
}

fn char_floor(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn char_ceil(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

#[allow(clippy::too_many_arguments)]
async fn compact_tiers_after_overflow(
    history: &mut Vec<ChatMessage>,
    transport: &dyn SummaryTransport,
    model: &str,
    token_limit: u64,
    budget_tokens: Option<u64>,
    cancel: &CancellationToken,
    messages_before: usize,
    tokens_before: u64,
) -> Result<Option<CompactionRecord>, CompactionError> {
    let record = auto_compact(
        history,
        transport,
        model,
        token_limit,
        budget_tokens,
        Some(OVERFLOW_COMPACTION_FOCUS),
        cancel,
    )
    .await?;
    if cancel.is_cancelled() || record.as_ref().is_some_and(|r| r.fallback.is_none()) {
        return Ok(record);
    }
    let len_after_summary = history.len();
    force_compact(history);
    if history.len() >= len_after_summary {
        return Ok(record);
    }
    Ok(Some(CompactionRecord {
        summary: None,
        kept_messages: 4,
        messages_before,
        tokens_before,
        fallback: Some("force_compact".to_string()),
        cut_tool_results: 0,
        archived_events: None,
        cut_newest_tool_results: 0,
        reset: None,
    }))
}

/// Tier 3 — Hard trim
/// Cap at max_history_messages. Drops oldest messages after the system prompt
/// and the pinned task messages (#1058).
pub fn hard_trim(history: &mut Vec<ChatMessage>, max_messages: usize) {
    if history.len() <= max_messages {
        return;
    }
    // Reserve room for the system prompt and up to two pinned messages.
    let head = leading_system_len(history);
    let tail_len = max_messages.saturating_sub(head + 2).max(1);
    compact_in_place(history, history.len() - tail_len, None);
    history.shrink_to_fit();
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use crate::types::ToolContentBlock;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A scripted transport: the next outcome per call, recording each transcript.
    struct ScriptedTransport {
        calls: AtomicUsize,
        transcripts: Mutex<Vec<String>>,
        requests: Mutex<Vec<ChatRequest>>,
        outcomes: Mutex<VecDeque<SummaryOutcome>>,
    }

    impl ScriptedTransport {
        fn new(outcomes: impl IntoIterator<Item = SummaryOutcome>) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                transcripts: Mutex::new(Vec::new()),
                requests: Mutex::new(Vec::new()),
                outcomes: Mutex::new(outcomes.into_iter().collect()),
            }
        }
    }

    #[async_trait]
    impl SummaryTransport for ScriptedTransport {
        async fn summarize(
            &self,
            request: &ChatRequest,
            _admission_key: &str,
            transcript: &str,
            _cancel: &CancellationToken,
        ) -> Result<SummaryOutcome, CompactionError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.transcripts.lock().unwrap().push(transcript.to_owned());
            let max_tokens = request.max_tokens.expect("a summary output budget");
            assert!((3_000..=8_000).contains(&max_tokens), "{max_tokens}");
            self.requests.lock().unwrap().push(request.clone());
            Ok(self
                .outcomes
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(SummaryOutcome::PolicyDenied))
        }
    }

    #[test]
    fn compaction_transcript_summarizes_image_without_its_payload() {
        let message = ChatMessage::tool_result_blocks(
            "image-call",
            vec![
                ToolContentBlock::Text {
                    text: "preview".into(),
                },
                ToolContentBlock::Image {
                    media_type: "image/png".into(),
                    data: "aGVsbG8=".into(),
                    detail: None,
                    reference: None,
                    width: None,
                    height: None,
                },
            ],
            false,
        );
        assert_eq!(
            transcript_line(&message),
            "[tool]: preview\n[image: image/png]"
        );
        // A cut on a multi-byte character never splits it.
        let unicode = ChatMessage::user(format!(
            "{}é{}",
            "x".repeat(TRANSCRIPT_TEXT_CHARS / 2 - 1),
            "y".repeat(5_000)
        ));
        assert!(transcript_line(&unicode).contains("bytes cut"));
    }

    #[test]
    fn summary_budget_scales_with_the_context_budget_and_stays_bounded() {
        assert_eq!(summary_max_tokens(1_000_000, Some(128_000)), 8_000);
        assert_eq!(summary_max_tokens(1_000_000, Some(64_000)), 4_000);
        assert_eq!(summary_max_tokens(1_000_000, Some(8_000)), 3_000);
        assert_eq!(summary_max_tokens(1_000_000, None), 8_000);
        assert!(summary_max_tokens(200_000, Some(128_000)) > 2_000);
    }

    #[test]
    fn transcript_line_keeps_the_tail_and_salient_lines_of_a_long_tool_result() {
        let mut output = String::from("Compiling rsid v0.1.0\n");
        for idx in 0..400 {
            output.push_str(&format!("   Compiling dep{idx} v1.0.{idx}\n"));
            if idx == 200 {
                output.push_str("error[E0308]: mismatched types in src/lib.rs:42\n");
            }
        }
        output.push_str("test result: FAILED. 3 passed; 1 failed\nexit code: 101");
        let line = transcript_line(&ChatMessage::tool_result("c", output));
        assert!(
            line.len() < TRANSCRIPT_TOOL_RESULT_CHARS + 600,
            "{}",
            line.len()
        );
        assert!(line.ends_with("exit code: 101"));
        assert!(line.contains("error[E0308]: mismatched types in src/lib.rs:42"));
        assert!(line.starts_with("[tool]: Compiling rsid"));
    }

    #[test]
    fn transcript_line_carries_tool_call_arguments_so_touched_paths_survive() {
        let mut call = ChatMessage::assistant("patching");
        call.tool_calls = vec![ToolCall {
            id: "c1".into(),
            name: "apply_patch".into(),
            arguments: format!(
                "*** Update File: crates/foo/src/bar.rs\n{}",
                "+x\n".repeat(1_000)
            ),
            hosted: false,
            hosted_result: None,
        }];
        let line = transcript_line(&call);
        assert!(line.contains("[tool_call apply_patch]: *** Update File: crates/foo/src/bar.rs"));
        assert!(line.ends_with("... [truncated]"));
    }

    /// #3167 offline evaluation, no paid calls: a recorded-shape long session
    /// with a fixed checklist of facts. Every fact must reach the summarizer
    /// (the transcript and the structured instruction asking for it), and the
    /// summary must land in the rebuilt history next to the pinned task.
    #[tokio::test]
    async fn compaction_checklist_facts_reach_the_summarizer() {
        let mut history = vec![
            ChatMessage::system("system"),
            ChatMessage::user("Fix the flaky retry in crates/net/src/retry.rs"),
        ];
        let push_call = |history: &mut Vec<ChatMessage>,
                         idx: usize,
                         name: &str,
                         args: String,
                         out: String,
                         err: bool| {
            let mut assistant = ChatMessage::assistant(format!("step {idx}"));
            assistant.tool_calls = vec![ToolCall {
                id: format!("c{idx}"),
                name: name.into(),
                arguments: args,
                hosted: false,
                hosted_result: None,
            }];
            history.push(assistant);
            history.push(if err {
                ChatMessage::tool_error_result(format!("c{idx}"), out)
            } else {
                ChatMessage::tool_result(format!("c{idx}"), out)
            });
        };
        // Checklist: an edited path, a command with its exit code deep in long
        // output, an error line in the middle of long output, a failed attempt.
        push_call(
            &mut history,
            0,
            "apply_patch",
            "{\"path\":\"crates/net/src/retry.rs\",\"patch\":\"backoff\"}".into(),
            "ok".into(),
            false,
        );
        let mut long = "noise line\n".repeat(600);
        long.push_str("thread 'retry::tests::backs_off' panicked at retry.rs:88\n");
        long.push_str(&"more noise\n".repeat(600));
        long.push_str("test result: FAILED. exit code: 101");
        push_call(
            &mut history,
            1,
            "bash",
            "{\"command\":\"cargo test -p net --lib\"}".into(),
            long,
            true,
        );
        push_call(
            &mut history,
            2,
            "bash",
            "{\"command\":\"cargo clippy -p net\"}".into(),
            "tried approach A: lock-free retry failed".into(),
            true,
        );
        let stored = rsi_common::spill::build_stub(
            "abcd1234/3",
            "shell",
            Some(0),
            &"retry trace line\n".repeat(600),
        );
        push_call(
            &mut history,
            3,
            "bash",
            "{\"command\":\"cargo test -p net -- --nocapture\"}".into(),
            stored,
            false,
        );
        for idx in 4..60 {
            push_call(
                &mut history,
                idx,
                "read",
                format!("{{\"path\":\"f{idx}.rs\"}}"),
                format!("contents {idx}"),
                false,
            );
        }
        let facts = [
            "crates/net/src/retry.rs",
            "cargo test -p net --lib",
            "panicked at retry.rs:88",
            "exit code: 101",
            "lock-free retry failed",
            "[rsi-spill abcd1234/3]",
        ];
        // The scripted summary is what a faithful summarizer writes from that
        // transcript: it carries every checklist fact (#3447), so the test pins
        // that a fact in the summary survives into the record and the rebuilt
        // history, not only that the summarizer was shown it.
        let scripted = format!(
            "## Files touched\n- {}: backoff patch\n\
             ## Commands run\n- `{}`: {}\n\
             ## Open errors and failed attempts\n- {}\n- {}\n\
             ## Pointers\n- {}\n",
            facts[0], facts[1], facts[3], facts[2], facts[4], facts[5]
        );
        let transport = ScriptedTransport::new([SummaryOutcome::Summary(scripted.clone())]);
        let record = auto_compact(
            &mut history,
            &transport,
            "gpt-5.4",
            1_000_000,
            Some(128_000),
            Some("keep the retry task"),
            &CancellationToken::new(),
        )
        .await
        .unwrap()
        .expect("compacted");
        let summary = record.summary.as_deref().expect("a summary");
        assert_eq!(summary, scripted);
        for fact in facts {
            assert!(summary.contains(fact), "record.summary lost {fact:?}");
            assert!(
                history[2].content.contains(fact),
                "rebuilt history lost {fact:?}"
            );
        }
        let transcripts = transport.transcripts.lock().unwrap();
        for fact in facts {
            assert!(transcripts[0].contains(fact), "transcript lost {fact:?}");
        }
        let requests = transport.requests.lock().unwrap();
        let instruction = &requests[0].messages[0].content;
        for section in [
            "Files touched",
            "Commands run",
            "Open errors",
            "Plan and remaining steps",
            "## Pointers",
            "Prefer pointers to copies: cite file paths with line ranges, stored-output handles \
             and event ranges you can read again instead of pasting content.",
        ] {
            assert!(instruction.contains(section), "instruction lacks {section}");
        }
        assert!(instruction.contains("keep the retry task"));
        assert!(
            history
                .iter()
                .all(|message| message.tool_call_id.as_deref() != Some("c3")),
            "the stored-output result was dropped"
        );
        assert_eq!(
            history[1].content,
            "Fix the flaky retry in crates/net/src/retry.rs"
        );
        assert!(
            history[2]
                .content
                .starts_with(&format!("[Conversation summary: {scripted}")),
            "{}",
            history[2].content
        );
    }

    #[test]
    fn a_failed_shell_result_with_a_trailing_status_keeps_its_stored_output_address_1240() {
        let stub = rsi_common::spill::build_stub("abcd1234/3", "shell", Some(2), "built\n");
        let text = format!("Error: {stub}\nExit code: 2");
        assert_eq!(
            stored_output_address(&text, None).as_deref(),
            Some(r#"read_output {"handle":"abcd1234/3"}"#)
        );
    }

    #[test]
    fn a_cut_result_with_a_stored_output_handle_names_it_in_the_marker_7958() {
        let stub = rsi_common::spill::build_stub("abcd1234/3", "shell", Some(0), "built\n");
        let results = [
            ("shell", "{}", format!("{stub}\n\n{}", "n".repeat(5_000))),
            (
                "read_output",
                r#"{"handle":"abcd1234/4","grep":"port"}"#,
                "r".repeat(5_000),
            ),
            ("read_file", r#"{"path":"src/net.rs"}"#, "p".repeat(5_000)),
            ("shell", "{}", "newest".to_string()),
        ];
        let mut history = vec![ChatMessage::system("system"), ChatMessage::user("the task")];
        for (index, (name, arguments, output)) in results.into_iter().enumerate() {
            let mut assistant = ChatMessage::assistant("");
            assistant.tool_calls = vec![ToolCall {
                id: format!("c{index}"),
                name: name.into(),
                arguments: arguments.into(),
                hosted: false,
                hosted_result: None,
            }];
            history.push(assistant);
            history.push(ChatMessage::tool_result(format!("c{index}"), output));
        }
        let messages = history.len();
        let record = truncate_below_target(
            &mut history,
            8,
            messages,
            0,
            "summary_failed",
            2_000,
            0,
            CutTrigger::Tokens(4_000),
        );
        assert_eq!(record.cut_tool_results, 3, "{history:?}");
        let markers: Vec<&str> = history
            .iter()
            .flat_map(|message| message.content.lines())
            .filter_map(|line| line.strip_prefix("[... "))
            .filter_map(|line| line.split_once(" bytes ").map(|(_, note)| note))
            .collect();
        assert_eq!(
            markers,
            [
                "of this tool result cut by context compaction (token trigger 4000 tokens of \
                 live context); recover with read_output {\"handle\":\"abcd1234/3\"}; per-result \
                 limit 2000 bytes ...]",
                "of this tool result cut by context compaction (token trigger 4000 tokens of \
                 live context); recover with read_output {\"handle\":\"abcd1234/4\"}; per-result \
                 limit 2000 bytes ...]",
                "of this tool result cut by context compaction (no summary was available) \
                 (token trigger 4000 tokens of live context); per-result limit 2000 bytes ...]",
            ]
        );
    }

    fn long_history(messages: usize) -> Vec<ChatMessage> {
        let mut history = vec![ChatMessage::system("system"), ChatMessage::user("the task")];
        while history.len() < messages {
            history.push(ChatMessage::assistant(format!("step {}", history.len())));
        }
        history
    }

    /// #3199: the default policy is the pre-policy behaviour: the same trigger
    /// (180 messages), the same 20 kept messages, the same instruction and the
    /// same summary budget, whichever entry point compacts.
    #[tokio::test]
    async fn the_default_policy_is_the_built_in_behaviour() {
        assert_eq!(AUTO_COMPACT_MESSAGE_TRIGGER, 180);
        assert_eq!(
            summary_instruction_for(&CompactionPolicy::default(), 4_000, Some("x")),
            summary_instruction(4_000, Some("x"))
        );
        assert_eq!(
            summary_max_tokens_for(&CompactionPolicy::default(), 1_000_000, Some(128_000)),
            summary_max_tokens(1_000_000, Some(128_000))
        );
        let run = |len: usize, policy: Option<CompactionPolicy>| async move {
            let mut history = long_history(len);
            let transport = ScriptedTransport::new([SummaryOutcome::Summary("S".into())]);
            let record = match policy {
                None => {
                    auto_compact_measured(
                        &mut history,
                        &transport,
                        "m",
                        1_000_000,
                        None,
                        None,
                        &ContextMeasure::default(),
                        &CancellationToken::new(),
                    )
                    .await
                }
                Some(policy) => {
                    auto_compact_with_policy(
                        &mut history,
                        &transport,
                        "m",
                        1_000_000,
                        None,
                        None,
                        &ContextMeasure::default(),
                        &policy,
                        &CancellationToken::new(),
                    )
                    .await
                }
            }
            .unwrap();
            (record, history)
        };
        let (none, _) = run(179, None).await;
        assert_eq!(none, None);
        let (old, old_history) = run(180, None).await;
        let (new, new_history) = run(180, Some(CompactionPolicy::default())).await;
        assert_eq!(old, new);
        let texts = |history: &[ChatMessage]| -> Vec<String> {
            history.iter().map(|m| m.content.clone()).collect()
        };
        assert_eq!(texts(&old_history), texts(&new_history));
        assert_eq!(old.expect("compacted").kept_messages, 20);
    }

    /// #3199: each policy field changes the behaviour it names.
    #[tokio::test]
    async fn a_policy_changes_the_trigger_the_kept_tail_and_the_summary_request() {
        let policy = CompactionPolicy {
            message_trigger: 60,
            keep_recent: 8,
            summary_tokens: Some(4_321),
            summary_instruction: Some("Summarize in {max_tokens} tokens.".into()),
            ..CompactionPolicy::default()
        };
        let compact = |len: usize, focus: Option<&'static str>| {
            let policy = policy.clone();
            async move {
                let mut history = long_history(len);
                let transport = ScriptedTransport::new([SummaryOutcome::Summary("S".into())]);
                let record = auto_compact_with_policy(
                    &mut history,
                    &transport,
                    "m",
                    1_000_000,
                    None,
                    focus,
                    &ContextMeasure::default(),
                    &policy,
                    &CancellationToken::new(),
                )
                .await
                .unwrap();
                let request = transport.requests.lock().unwrap().first().cloned();
                (record, history, request)
            }
        };
        // Below the lowered trigger nothing compacts; at it, it does.
        assert_eq!(compact(59, None).await.0, None);
        let (record, history, request) = compact(60, Some("keep X")).await;
        assert_eq!(compact(60, None).await.0.map(|r| r.kept_messages), Some(8));
        let record = record.expect("compacted at the policy trigger");
        assert_eq!(record.kept_messages, 8);
        // system, the task, the summary, then the 8 kept messages.
        assert_eq!(history.len(), 1 + 1 + 1 + 8);
        let request = request.expect("a summary request");
        assert_eq!(request.max_tokens, Some(4_321));
        assert_eq!(
            request.messages[0].content,
            "Summarize in 4321 tokens.\nPreserve the following items: keep X"
        );
    }

    /// #3199: the window share moves the token threshold.
    #[tokio::test]
    async fn the_window_share_moves_the_token_threshold() {
        let big = "x".repeat(40_000);
        let history = || {
            let mut history = long_history(30);
            history.push(ChatMessage::assistant(&big));
            history
        };
        let run = |percent: u32| {
            let mut history = history();
            async move {
                let policy = CompactionPolicy {
                    window_percent: percent,
                    ..CompactionPolicy::default()
                };
                let transport = ScriptedTransport::new([SummaryOutcome::Summary("S".into())]);
                auto_compact_with_policy(
                    &mut history,
                    &transport,
                    "m",
                    20_000,
                    None,
                    None,
                    &ContextMeasure::default(),
                    &policy,
                    &CancellationToken::new(),
                )
                .await
                .unwrap()
            }
        };
        // ~10k estimated tokens: 75% of 20k = 15k does not fire, 25% = 5k does.
        assert_eq!(run(75).await, None);
        assert!(run(25).await.is_some());
    }

    #[test]
    fn test_hard_trim() {
        let mut history = vec![
            ChatMessage::system("system"),
            ChatMessage::user("msg1"),
            ChatMessage::user("msg2"),
            ChatMessage::user("msg3"),
            ChatMessage::user("msg4"),
            ChatMessage::user("msg5"),
        ];
        hard_trim(&mut history, 5);
        // System prompt, the pinned task (msg1) and latest instruction, tail.
        let contents: Vec<&str> = history.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(history[0].role, MessageRole::System);
        assert_eq!(contents, ["system", "msg1", "msg3", "msg4", "msg5"]);
        assert_eq!(history.capacity(), history.len());
    }

    #[test]
    fn test_force_compact() {
        let mut history = vec![
            ChatMessage::system("system"),
            ChatMessage::user("msg1"),
            ChatMessage::user("msg2"),
            ChatMessage::user("msg3"),
            ChatMessage::user("msg4"),
            ChatMessage::user("msg5"),
            ChatMessage::user("msg6"),
        ];
        force_compact(&mut history);
        // System prompt, task (msg1), latest summarized instruction (msg2),
        // truncation marker, last four.
        assert_eq!(history.len(), 8);
        assert_eq!(history[0].role, MessageRole::System);
        assert_eq!(history[0].content, "system");
        assert_eq!(history[1].content, "msg1");
        assert_eq!(history[2].content, "msg2");
        assert!(history[3].content.contains("truncated"));
        assert_eq!(history[7].content, "msg6");
    }

    #[test]
    fn force_compact_preserves_error_flag_in_retained_history() {
        let mut history = vec![
            ChatMessage::system("system"),
            ChatMessage::user("msg1"),
            ChatMessage::user("msg2"),
            ChatMessage::tool_error_result("call-1", "failed"),
            ChatMessage::user("msg4"),
            ChatMessage::user("msg5"),
            ChatMessage::user("msg6"),
        ];

        force_compact(&mut history);

        let retained_error = history
            .iter()
            .find(|message| message.tool_call_id.as_deref() == Some("call-1"))
            .expect("recent tool error remains in compacted history");
        assert!(retained_error.is_error);
    }

    #[test]
    fn shrink_oversized_tool_results_keeps_head_and_tail_and_leaves_small_results() {
        let huge = format!("HEAD{}TAIL", "x".repeat(50_000));
        let mut history = vec![
            ChatMessage::user("task"),
            ChatMessage::tool_result("big", huge.clone()),
            ChatMessage::tool_error_result("small", "short failure"),
        ];

        let shrunk = shrink_oversized_tool_results(&mut history, 1_000);

        assert_eq!(shrunk, 1);
        assert!(history[1].content.len() < 2_000);
        assert!(history[1].content.starts_with("HEAD"));
        assert!(history[1].content.ends_with("TAIL"));
        assert!(
            history[1]
                .content
                .contains("truncated after a context overflow")
        );
        assert_eq!(history[1].tool_call_id.as_deref(), Some("big"));
        assert_eq!(history[2].content, "short failure");
        assert!(history[2].is_error);
        assert_eq!(shrink_oversized_tool_results(&mut history, 1_000), 0);
    }

    #[test]
    fn shrink_oversized_tool_results_cuts_on_char_boundaries() {
        let mut history = vec![ChatMessage::tool_result("big", "é".repeat(5_000))];
        assert_eq!(shrink_oversized_tool_results(&mut history, 1_001), 1);
        assert!(history[0].content.len() < 5_000);
    }

    #[test]
    fn compaction_threshold_is_the_lower_of_the_window_share_and_the_budget() {
        assert_eq!(compaction_threshold_tokens(1_000_000, None), 750_000);
        assert_eq!(
            compaction_threshold_tokens(1_000_000, Some(128_000)),
            128_000
        );
        // A budget above 75% of a small window never raises the trigger.
        assert_eq!(compaction_threshold_tokens(100_000, Some(128_000)), 75_000);
    }

    fn task_history(task: &str, pairs: usize) -> Vec<ChatMessage> {
        task_history_with_ids(task, pairs, task)
    }

    fn task_history_with_ids(task: &str, pairs: usize, id_prefix: &str) -> Vec<ChatMessage> {
        let mut history = vec![ChatMessage::system("system"), ChatMessage::user(task)];
        for idx in 0..pairs {
            let mut call = ChatMessage::assistant(format!("step {idx}"));
            call.tool_calls = vec![ToolCall {
                id: format!("{id_prefix}-{idx}"),
                name: "read".to_string(),
                arguments: "{}".to_string(),
                hosted: false,
                hosted_result: None,
            }];
            history.push(call);
            history.push(ChatMessage::tool_result(
                format!("{id_prefix}-{idx}"),
                format!("result {idx}"),
            ));
        }
        history
    }

    /// #3170: compaction drops the reasoning of the messages it summarizes; only
    /// the kept tail still carries its own.
    #[test]
    fn compaction_drops_the_reasoning_of_summarized_messages() {
        let mut history = task_history("original task", 30);
        for message in history
            .iter_mut()
            .filter(|m| m.role == MessageRole::Assistant)
        {
            message.reasoning = Some(format!("thinking about {}", message.content));
        }
        let tail_start = history.len() - 20;
        compact_in_place(
            &mut history,
            tail_start,
            Some(ChatMessage::system("[Conversation summary: s]")),
        );
        let kept: Vec<&str> = history
            .iter()
            .filter_map(|m| m.reasoning.as_deref())
            .collect();
        assert_eq!(kept.len(), 10, "only the 10 assistant steps in the tail");
        assert!(
            kept.iter()
                .all(|text| text.starts_with("thinking about step "))
        );
        assert!(!kept.contains(&"thinking about step 0"));
    }

    /// #1058: a continuation's latest user instruction survives compaction
    /// verbatim next to the original task.
    #[test]
    fn compaction_keeps_the_latest_instruction_and_the_task() {
        let mut history = task_history("original task", 30);
        history.push(ChatMessage::user("continuation instruction"));
        history.extend(task_history_with_ids("unused", 30, "later").split_off(2));
        let tail_start = history.len() - 20;
        compact_in_place(
            &mut history,
            tail_start,
            Some(ChatMessage::system("[Conversation summary: s]")),
        );
        let contents: Vec<&str> = history.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(
            &contents[..4],
            [
                "system",
                "original task",
                "continuation instruction",
                "[Conversation summary: s]"
            ]
        );
        assert_eq!(history.len(), 4 + 20);

        let mut trimmed = task_history("original task", 60);
        hard_trim(&mut trimmed, 30);
        assert!(trimmed.len() <= 30);
        assert_eq!(trimmed[1].content, "original task");
    }

    /// #1049: a keep-recent boundary that lands between an assistant's parallel
    /// tool calls and their results must move back to the owning assistant
    /// instead of orphaning the kept results for `normalize_history` to drop.
    /// Evidence session e809ecfc-b621-44c0-8b78-da6dd0063504 lost exactly the
    /// two results of one parallel exchange this way on nearly every
    /// compaction ("0 tool result(s) synthesized, N message(s) dropped").
    #[test]
    fn a_truncation_boundary_never_splits_a_parallel_tool_exchange() {
        let mut history = vec![ChatMessage::system("system"), ChatMessage::user("task")];
        history.extend(task_history_with_ids("unused", 6, "early").split_off(2));
        let mut parallel = ChatMessage::assistant("parallel step");
        parallel.tool_calls = vec![
            ToolCall {
                id: "parallel-a".into(),
                name: "read".to_string(),
                arguments: "{}".to_string(),
                hosted: false,
                hosted_result: None,
            },
            ToolCall {
                id: "parallel-b".into(),
                name: "read".to_string(),
                arguments: "{}".to_string(),
                hosted: false,
                hosted_result: None,
            },
        ];
        history.push(parallel);
        history.push(ChatMessage::tool_result("parallel-a", "result a"));
        history.push(ChatMessage::tool_result("parallel-b", "result b"));
        history.extend(task_history_with_ids("unused", 9, "late").split_off(2));
        // The keep-20 boundary lands exactly on the first parallel result: the
        // pre-fix compaction kept both results and dropped their assistant.
        assert_eq!(history.len(), 35);
        assert_eq!(history[15].role, MessageRole::Tool);
        assert_eq!(history[15].tool_call_id.as_deref(), Some("parallel-a"));

        let before = history.len();
        let record = truncate_middle(&mut history, 20, before, 70_000, "policy_denied");

        use crate::normalize::{RepairCount, normalize_history};
        assert_eq!(
            normalize_history(&mut history),
            RepairCount::default(),
            "valid parallel results are kept"
        );
        let assistant = history
            .iter()
            .find(|m| m.role == MessageRole::Assistant && m.tool_calls.len() == 2)
            .expect("the parallel assistant call survives compaction");
        let ids: Vec<_> = assistant.tool_calls.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["parallel-a", "parallel-b"]);
        for id in ["parallel-a", "parallel-b"] {
            assert!(
                history
                    .iter()
                    .any(|m| m.role == MessageRole::Tool && m.tool_call_id.as_deref() == Some(id)),
                "result {id} survives compaction"
            );
        }
        // The record reports the tail it actually kept, so a continuation's
        // rebuild reproduces the same boundary.
        assert_eq!(record.kept_messages, 21);
    }

    fn parallel_assistant(ids: &[&str]) -> ChatMessage {
        let mut message = ChatMessage::assistant("parallel step");
        message.tool_calls = ids
            .iter()
            .map(|id| ToolCall {
                id: (*id).into(),
                name: "read".to_string(),
                arguments: "{}".to_string(),
                hosted: false,
                hosted_result: None,
            })
            .collect();
        message
    }

    /// #1049 edges: a three-call exchange snaps back to its assistant from
    /// any of its result positions, results listed out of call order still
    /// match, and a boundary on the assistant or a non-result is untouched.
    #[test]
    fn exchange_safe_tail_start_snaps_from_every_result_of_a_parallel_exchange() {
        let history = vec![
            ChatMessage::system("system"),
            ChatMessage::user("task"),
            parallel_assistant(&["a", "b", "c"]),
            ChatMessage::tool_result("c", "third"),
            ChatMessage::tool_result("a", "first"),
            ChatMessage::tool_result("b", "second"),
            ChatMessage::user("next"),
        ];
        for start in [3, 4, 5] {
            assert_eq!(
                exchange_safe_tail_start(&history, start),
                2,
                "start {start}"
            );
        }
        for start in [0, 1, 2, 6, 7, 99] {
            assert_eq!(
                exchange_safe_tail_start(&history, start),
                start.min(history.len()),
                "start {start} does not split an exchange"
            );
        }
    }

    /// A result whose call is not on the nearest assistant is a genuine
    /// orphan: the boundary stays raw so `normalize_history` still drops it.
    #[test]
    fn exchange_safe_tail_start_leaves_true_orphans_for_normalize() {
        let history = vec![
            ChatMessage::user("task"),
            parallel_assistant(&["a"]),
            ChatMessage::tool_result("a", "ok"),
            ChatMessage::tool_result("ghost", "no owner"),
            ChatMessage::user("next"),
        ];
        assert_eq!(exchange_safe_tail_start(&history, 3), 3);
        let unowned = vec![
            ChatMessage::user("task"),
            ChatMessage::user("interleaved"),
            ChatMessage::tool_result("a", "no assistant adjacent"),
        ];
        assert_eq!(exchange_safe_tail_start(&unowned, 2), 2);
    }

    /// The snap is a single backward scan bounded by the exchange: a very wide
    /// parallel exchange grows the tail by its own size only, and the snapped
    /// boundary is a fixed point, so repeated compaction never loops or grows.
    #[test]
    fn exchange_safe_tail_start_is_bounded_and_idempotent() {
        let ids: Vec<String> = (0..64).map(|i| format!("wide-{i}")).collect();
        let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let mut history = vec![ChatMessage::system("system"), ChatMessage::user("task")];
        history.extend(task_history_with_ids("unused", 10, "early").split_off(2));
        history.push(parallel_assistant(&id_refs));
        for id in &ids {
            history.push(ChatMessage::tool_result(id.clone(), "x"));
        }
        let assistant_idx = history.len() - 65;
        let snapped = exchange_safe_tail_start(&history, history.len() - 5);
        assert_eq!(snapped, assistant_idx);
        assert_eq!(exchange_safe_tail_start(&history, snapped), snapped);

        let before = history.len();
        let mut trimmed = history.clone();
        hard_trim(&mut trimmed, 12);
        assert!(
            trimmed.len() < before,
            "compaction still shrinks the history"
        );
        assert!(
            trimmed.len() <= 12 + 64,
            "growth is bounded by the exchange size"
        );
        use crate::normalize::{RepairCount, normalize_history};
        assert_eq!(normalize_history(&mut trimmed), RepairCount::default());
    }

    /// #1058: the message-count trigger is a high backstop below `hard_trim`'s
    /// cap, not a compaction every ~25 tool calls.
    #[tokio::test]
    async fn message_count_trigger_does_not_fire_at_fifty_messages() {
        let mut history = task_history("task", 30);
        assert!(history.len() > 50 && history.len() < AUTO_COMPACT_MESSAGE_TRIGGER);
        let transport = ScriptedTransport::new([]);
        let compacted = auto_compact(
            &mut history,
            &transport,
            "gpt-5.4",
            1_000_000,
            None,
            None,
            &CancellationToken::new(),
        )
        .await
        .expect("no compaction");
        assert!(compacted.is_none());
        assert_eq!(transport.calls.load(Ordering::SeqCst), 0);
        assert!(
            AUTO_COMPACT_MESSAGE_TRIGGER < 200,
            "must stay below hard_trim"
        );
    }

    /// #966: an OpenRouter-sized window (1M) no longer lets live context grow
    /// to 750k first; compaction is attempted once the budget is crossed.
    #[tokio::test]
    async fn auto_compact_fires_at_the_absolute_budget_below_the_window_share() {
        let mut history = vec![ChatMessage::system("system")];
        for idx in 0..30 {
            history.push(ChatMessage::user(format!(
                "message {idx} {}",
                "x".repeat(4_000)
            )));
        }
        let before = history.len();
        for quiet_budget in [None, Some(64_000)] {
            let transport = ScriptedTransport::new([]);
            let compacted = auto_compact(
                &mut history,
                &transport,
                "deepseek/deepseek-v4.1-flash",
                1_000_000,
                quiet_budget,
                None,
                &CancellationToken::new(),
            )
            .await
            .expect("below the trigger nothing is compacted");
            assert!(compacted.is_none());
            assert_eq!(transport.calls.load(Ordering::SeqCst), 0);
        }
        assert_eq!(history.len(), before);

        let transport = ScriptedTransport::new([SummaryOutcome::PolicyDenied]);
        let record = auto_compact(
            &mut history,
            &transport,
            "deepseek/deepseek-v4.1-flash",
            1_000_000,
            Some(20_000),
            None,
            &CancellationToken::new(),
        )
        .await
        .expect("the budget trigger reaches the summary transport")
        .expect("a denied summary still yields a truncation record");
        assert_eq!(record.summary, None);
        assert_eq!(record.fallback.as_deref(), Some("policy_denied"));
        // #6237: 20 kept messages of ~1k tokens sit at the 20k trigger, so the
        // truncation keeps fewer and lands under half of it.
        assert!(record.kept_messages < 20, "{}", record.kept_messages);
        let live: u64 = history.iter().map(ChatMessage::estimated_tokens).sum();
        assert!(live <= 10_000, "landed at {live}");
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
    }

    /// One read-only reviewer step (#6237): a finding, then a `read_file` of
    /// one of six files whose result is about 7k tokens.
    fn reader_step(history: &mut Vec<ChatMessage>, step: usize) {
        let mut assistant = ChatMessage::assistant(format!("finding {step}"));
        assistant.tool_calls.push(ToolCall {
            id: format!("read{step}"),
            name: "read_file".into(),
            arguments: format!(r#"{{"path":"src/f{}.rs"}}"#, step % 6),
            hosted: false,
            hosted_result: None,
        });
        history.push(assistant);
        history.push(ChatMessage::tool_result(
            format!("read{step}"),
            "r".repeat(28_000),
        ));
    }

    fn live_estimate(history: &[ChatMessage]) -> u64 {
        history.iter().map(ChatMessage::estimated_tokens).sum()
    }

    /// Steps of `steps` that directly follow another compacting step.
    fn immediate_refires(steps: &[usize]) -> usize {
        steps
            .windows(2)
            .filter(|pair| pair[1] == pair[0] + 1)
            .count()
    }

    /// #6237 acceptance: a reviewer under a 64k budget whose summaries are
    /// denied and whose reads are ~7k tokens each. The plain keep-20
    /// truncation keeps ~70k, above the trigger, so it fires again on every
    /// step; the fallback now lands under half the trigger and the next
    /// compaction is several steps away.
    #[tokio::test]
    async fn a_denied_summary_with_large_reads_lands_under_the_trigger_with_hysteresis() {
        const BUDGET: u64 = 64_000;
        const STEPS: usize = 40;
        let start = || vec![ChatMessage::system("system"), ChatMessage::user("review")];

        // Before: the plain truncation the fallback used to make.
        let mut old = start();
        let (mut old_steps, mut old_kept) = (Vec::new(), Vec::new());
        for step in 0..STEPS {
            let tokens = live_estimate(&old);
            // The gate `auto_compact` applies: something to drop.
            let summarizes = old.len() > 21
                && !summarizable(&old, exchange_safe_tail_start(&old, old.len() - 20)).is_empty();
            if tokens >= BUDGET && summarizes {
                let before = old.len();
                truncate_middle(&mut old, 20, before, tokens, "policy_denied");
                old_steps.push(step);
                old_kept.push(live_estimate(&old));
            }
            reader_step(&mut old, step);
        }

        // After: the real fallback.
        let mut new = start();
        let (mut new_steps, mut new_kept) = (Vec::new(), Vec::new());
        for step in 0..STEPS {
            let transport = ScriptedTransport::new([SummaryOutcome::PolicyDenied]);
            let record = auto_compact(
                &mut new,
                &transport,
                "deepseek/deepseek-v4.1-flash",
                1_000_000,
                Some(BUDGET),
                None,
                &CancellationToken::new(),
            )
            .await
            .expect("a denied summary falls back");
            if let Some(record) = record {
                assert_eq!(record.fallback.as_deref(), Some("policy_denied"));
                assert_eq!(new[1].content, "review", "the task stays pinned");
                assert_eq!(record.kept_messages, new.len() - 2);
                new_steps.push(step);
                new_kept.push(live_estimate(&new));
            }
            reader_step(&mut new, step);
        }

        eprintln!(
            "#6237 before: {} compactions at steps {old_steps:?}, {} immediate re-fires, \
             kept tokens {old_kept:?}",
            old_steps.len(),
            immediate_refires(&old_steps),
        );
        eprintln!(
            "#6237 after: {} compactions at steps {new_steps:?}, {} immediate re-fires, \
             kept tokens {new_kept:?}",
            new_steps.len(),
            immediate_refires(&new_steps),
        );
        // The defect: every kept tail sits over the trigger and re-fires.
        assert!(old_kept.iter().all(|&kept| kept >= BUDGET), "{old_kept:?}");
        assert_eq!(immediate_refires(&old_steps), old_steps.len() - 1);
        // The fix: every truncation lands at or under half the trigger, the
        // next step never compacts again, and compactions are rare.
        assert!(!new_steps.is_empty());
        assert!(
            new_kept.iter().all(|&kept| kept <= BUDGET / 2),
            "{new_kept:?}"
        );
        assert_eq!(immediate_refires(&new_steps), 0, "{new_steps:?}");
        assert!(
            new_steps.windows(2).all(|pair| pair[1] - pair[0] >= 4),
            "{new_steps:?}"
        );
        assert!(
            new_steps.len() * 4 <= old_steps.len(),
            "{new_steps:?} {old_steps:?}"
        );
    }

    /// The summary text the #6243 tests' transport returns: about 2k tokens.
    fn reviewer_summary() -> String {
        "s".repeat(8_000)
    }

    /// #6243 acceptance: the #6237 reviewer (64k budget, ~7k-token reads)
    /// whose summaries succeed. The plain keep-20 tail held ten reads, ~70k
    /// with the summary, over the trigger, so a paid summary ran on every
    /// step; the summary now covers the exchanges the tail cannot hold, the
    /// result lands under half the trigger and the next summary is steps away.
    #[tokio::test]
    async fn a_summary_with_large_kept_reads_does_not_summarize_on_consecutive_steps() {
        const BUDGET: u64 = 64_000;
        const STEPS: usize = 40;
        let start = || vec![ChatMessage::system("system"), ChatMessage::user("review")];
        let marker =
            || ChatMessage::system(&format!("[Conversation summary: {}]", reviewer_summary()));

        // Before: the kept tail the summary path used to keep.
        let mut old = start();
        let (mut old_steps, mut old_kept) = (Vec::new(), Vec::new());
        for step in 0..STEPS {
            let tokens = live_estimate(&old);
            let tail_start = exchange_safe_tail_start(&old, old.len().saturating_sub(20));
            let summarizes = old.len() > 21 && !summarizable(&old, tail_start).is_empty();
            if tokens >= BUDGET && summarizes {
                compact_in_place(&mut old, tail_start, Some(marker()));
                old_steps.push(step);
                old_kept.push(live_estimate(&old));
            }
            reader_step(&mut old, step);
        }

        // After: the real summary path.
        let mut new = start();
        let (mut new_steps, mut new_kept, mut new_kept_messages) =
            (Vec::new(), Vec::new(), Vec::new());
        for step in 0..STEPS {
            let transport = ScriptedTransport::new([SummaryOutcome::Summary(reviewer_summary())]);
            let record = auto_compact(
                &mut new,
                &transport,
                "deepseek/deepseek-v4.1-flash",
                1_000_000,
                Some(BUDGET),
                None,
                &CancellationToken::new(),
            )
            .await
            .expect("the summary succeeds");
            if let Some(record) = record {
                assert_eq!(record.summary.as_deref(), Some(reviewer_summary().as_str()));
                assert_eq!(record.fallback, None);
                assert_eq!(new[1].content, "review", "the task stays pinned");
                // The summary covered what the tail no longer holds.
                let transcript = transport.transcripts.lock().unwrap().join("\n");
                let first_kept = new
                    .iter()
                    .find(|message| message.role == MessageRole::Assistant)
                    .expect("a kept exchange");
                let first_kept_step: usize = first_kept.content["finding ".len()..]
                    .parse()
                    .expect("a finding step");
                assert!(
                    transcript.contains(&format!("[assistant]: finding {}\n", first_kept_step - 1)),
                    "the exchange before the kept tail was summarized"
                );
                new_steps.push(step);
                new_kept.push(live_estimate(&new));
                new_kept_messages.push(record.kept_messages);
            }
            reader_step(&mut new, step);
        }

        eprintln!(
            "#6243 before: {} summary calls in {STEPS} steps at {old_steps:?}, {} immediate \
             re-fires, kept tokens {old_kept:?}",
            old_steps.len(),
            immediate_refires(&old_steps),
        );
        eprintln!(
            "#6243 after: {} summary calls in {STEPS} steps at {new_steps:?}, {} immediate \
             re-fires, kept tokens {new_kept:?}, kept messages {new_kept_messages:?}",
            new_steps.len(),
            immediate_refires(&new_steps),
        );
        // The defect: every summary leaves the context over the trigger, so
        // the next step summarizes again.
        assert!(old_kept.iter().all(|&kept| kept >= BUDGET), "{old_kept:?}");
        assert_eq!(immediate_refires(&old_steps), old_steps.len() - 1);
        // The fix: no two consecutive steps summarize, each summary lands at
        // or under half the trigger, and summary calls are rare.
        assert!(!new_steps.is_empty());
        assert_eq!(immediate_refires(&new_steps), 0, "{new_steps:?}");
        assert!(
            new_kept.iter().all(|&kept| kept <= BUDGET / 2),
            "{new_kept:?}"
        );
        assert!(
            new_steps.windows(2).all(|pair| pair[1] - pair[0] >= 4),
            "{new_steps:?}"
        );
        assert!(
            new_steps.len() * 4 <= old_steps.len(),
            "{new_steps:?} {old_steps:?}"
        );
        // Moving the boundary was enough: every kept read is whole.
        assert!(
            new.iter()
                .filter(|message| message.role == MessageRole::Tool)
                .all(|message| message.content.len() == 28_000)
        );
    }

    /// A provider whose count of tool results runs 2.5x the estimate (#6246).
    fn dense_provider_count(history: &[ChatMessage], tool_spec_tokens: u64) -> u64 {
        history
            .iter()
            .map(|message| match message.role {
                MessageRole::Tool => message.estimated_tokens() * 5 / 2,
                _ => message.estimated_tokens(),
            })
            .sum::<u64>()
            + tool_spec_tokens
    }

    /// #6246 acceptance: the provider counts tool results well above the
    /// estimate. The loop records each request's count; after one compaction,
    /// a summary or a denied summary's truncation, the provider's next count is
    /// under the trigger and the next step does not compact again.
    #[tokio::test]
    async fn a_provider_count_above_the_estimate_lands_under_the_trigger_after_one_compaction() {
        const BUDGET: u64 = 64_000;
        const STEPS: usize = 40;
        const SPECS: u64 = 1_500;
        for (label, outcome) in [
            ("summary", SummaryOutcome::Summary(reviewer_summary())),
            ("policy_denied", SummaryOutcome::PolicyDenied),
        ] {
            let mut history = vec![ChatMessage::system("system"), ChatMessage::user("review")];
            let mut measure = ContextMeasure {
                tool_spec_tokens: SPECS,
                ..ContextMeasure::default()
            };
            let (mut steps, mut counts_after) = (Vec::new(), Vec::new());
            for step in 0..STEPS {
                let transport = ScriptedTransport::new([outcome.clone()]);
                let record = auto_compact_measured(
                    &mut history,
                    &transport,
                    "deepseek/deepseek-v4.1-flash",
                    1_000_000,
                    Some(BUDGET),
                    None,
                    &measure,
                    &CancellationToken::new(),
                )
                .await
                .expect("the compaction runs");
                let compacted = record.is_some();
                if let Some(record) = record {
                    let summarized = matches!(outcome, SummaryOutcome::Summary(_));
                    assert_eq!(record.summary.is_some(), summarized);
                    assert!(record.tokens_before >= BUDGET);
                    measure.forget_report();
                    // The loop's own re-measure agrees with the provider.
                    let remeasured = measure.live_tokens(&history);
                    assert!(remeasured < BUDGET, "re-measured {remeasured}");
                    steps.push(step);
                }
                // The request: the provider counts the history it is sent.
                let count = dense_provider_count(&history, SPECS);
                if compacted {
                    assert!(count < BUDGET, "{label}: step {step} counted {count}");
                    counts_after.push(count);
                }
                measure.record_report(count, &history);
                reader_step(&mut history, step);
            }
            eprintln!(
                "#6246 {label}: {} compactions in {STEPS} steps at {steps:?}, provider \
                 count after each {counts_after:?}",
                steps.len()
            );
            assert!(steps.len() >= 2, "{steps:?}");
            assert_eq!(immediate_refires(&steps), 0, "{label}: {steps:?}");
            assert!(
                counts_after.iter().all(|&count| count <= BUDGET * 3 / 4),
                "{counts_after:?}"
            );
        }
    }

    /// #6243: what a summary leaves is re-measured; a newest result too large
    /// for the target by itself is cut the way the fallback cuts it.
    #[tokio::test]
    async fn a_summary_cuts_kept_results_that_leave_it_over_the_target() {
        let mut history = vec![ChatMessage::system("system"), ChatMessage::user("review")];
        for step in 0..11 {
            reader_step(&mut history, step);
        }
        let mut assistant = ChatMessage::assistant("finding 11");
        assistant.tool_calls.push(ToolCall {
            id: "read11".into(),
            name: "read_file".into(),
            arguments: r#"{"path":"src/huge.rs"}"#.into(),
            hosted: false,
            hosted_result: None,
        });
        history.push(assistant);
        history.push(ChatMessage::tool_result("read11", "h".repeat(200_000)));
        let transport = ScriptedTransport::new([SummaryOutcome::Summary("s".into())]);
        let record = auto_compact(
            &mut history,
            &transport,
            "m",
            1_000_000,
            Some(32_000),
            None,
            &CancellationToken::new(),
        )
        .await
        .unwrap()
        .expect("over the budget compacts");
        assert_eq!(
            record.cut_newest_tool_results, 1,
            "the newest read was cut (#6268)"
        );
        assert!(record.cut_tool_results >= record.cut_newest_tool_results);
        assert_eq!(record.summary.as_deref(), Some("s"));
        assert_eq!(record.kept_messages, FALLBACK_MIN_KEPT_MESSAGES);
        assert!(
            live_estimate(&history) <= 16_000,
            "{}",
            live_estimate(&history)
        );
        let newest = history.last().expect("the newest result");
        assert!(newest.content.len() <= OVERFLOW_TOOL_OUTPUT_MAX_CHARS + 128);
        assert!(newest.content.contains("to stay under the trigger"));
        use crate::normalize::{RepairCount, normalize_history};
        assert_eq!(normalize_history(&mut history), RepairCount::default());
    }

    /// #6243: a summary fired by the message count below the token trigger
    /// keeps the plain keep_recent tail, as before.
    #[tokio::test]
    async fn a_summary_below_the_token_trigger_keeps_the_plain_tail() {
        let mut history = task_history("task", 100);
        let transport = ScriptedTransport::new([SummaryOutcome::Summary("s".into())]);
        let record = auto_compact(
            &mut history,
            &transport,
            "m",
            1_000_000,
            None,
            None,
            &CancellationToken::new(),
        )
        .await
        .unwrap()
        .expect("the message trigger compacts");
        assert_eq!(record.kept_messages, 20);
    }

    /// #6246: a report teaches the provider-to-estimate ratio of the prefix it
    /// counted (messages appended since do not dilute it), a call with no count
    /// keeps it, and a forgotten report keeps measuring the rewritten history
    /// in the provider's units.
    #[test]
    fn context_measure_learns_the_provider_ratio_and_keeps_it_across_a_rewrite() {
        let mut history = vec![
            ChatMessage::system("s".repeat(4_000)),
            ChatMessage::user("u".repeat(3_600)),
        ];
        let mut measure = ContextMeasure {
            tool_spec_tokens: 100,
            ..ContextMeasure::default()
        };
        // 1000 + 900 + 100 estimated, 3000 counted.
        measure.record_report(3_000, &history);
        assert_eq!(measure.estimate_scale_permille, 1_500);
        history.push(ChatMessage::tool_result("t", "r".repeat(40_000)));
        assert_eq!(measure.scale_permille(&history), 1_500);
        assert_eq!(
            measure.live_tokens(&history),
            18_000,
            "3k reported + 10k appended x 1.5 (#6269)"
        );
        measure.forget_report();
        assert_eq!(measure.live_tokens(&history), 18_000, "12k estimated x 1.5");
        measure.record_report(0, &history);
        assert_eq!(measure.estimate_scale_permille, 1_500);
        measure.record_report(1, &history);
        assert_eq!(
            measure.estimate_scale_permille, 1_000,
            "never below the estimate"
        );
        measure.record_report(1_000_000, &history);
        assert_eq!(measure.estimate_scale_permille, 4_000, "bounded");
    }

    /// #6269: with a live report, messages appended since it are measured in
    /// the provider's units too, so a provider counting tool results above the
    /// estimate triggers compaction between reports, not a step late.
    #[test]
    fn appended_messages_are_scaled_by_the_learned_ratio_under_a_live_report() {
        let mut history = vec![ChatMessage::system("s".repeat(4_000))];
        let mut measure = ContextMeasure::default();
        // 1000 estimated, 2500 counted: 2.5x (the #6246 shape).
        measure.record_report(2_500, &history);
        assert_eq!(measure.estimate_scale_permille, 2_500);
        history.push(ChatMessage::tool_result("t", "r".repeat(40_000)));
        // 10k appended estimated tokens are 25k in the provider's units.
        assert_eq!(measure.live_tokens(&history), 2_500 + 25_000);
        // A report with no learned ratio keeps the plain estimate (1x).
        let unlearned = ContextMeasure {
            reported_prompt_tokens: 2_500,
            reported_history_len: 1,
            ..ContextMeasure::default()
        };
        assert_eq!(unlearned.live_tokens(&history), 2_500 + 10_000);
    }

    /// #6268: a record says how many kept tool results the compaction cut and
    /// how many of those the newest exchange held; one that cut nothing says 0.
    #[tokio::test]
    async fn a_record_counts_the_kept_tool_results_it_cut() {
        let mut history = task_history("task", 100);
        let transport = ScriptedTransport::new([SummaryOutcome::Summary("s".into())]);
        let record = auto_compact(
            &mut history,
            &transport,
            "m",
            1_000_000,
            None,
            None,
            &CancellationToken::new(),
        )
        .await
        .unwrap()
        .expect("the message trigger compacts");
        assert_eq!(
            (record.cut_tool_results, record.cut_newest_tool_results),
            (0, 0)
        );

        let mut history = vec![ChatMessage::system("system"), ChatMessage::user("review")];
        for step in 0..12 {
            reader_step(&mut history, step);
        }
        let transport = ScriptedTransport::new([SummaryOutcome::Failed("boom".into())]);
        let record = auto_compact(
            &mut history,
            &transport,
            "m",
            1_000_000,
            Some(32_000),
            None,
            &CancellationToken::new(),
        )
        .await
        .unwrap()
        .expect("over the budget compacts");
        assert_eq!(record.fallback.as_deref(), Some("summary_failed"));
        assert!(record.cut_tool_results > 0, "{record:?}");
        assert!(record.cut_tool_results >= record.cut_newest_tool_results);
    }

    /// #6237: the fallback cuts earlier tool results first and leaves the
    /// newest exchange's result whole.
    #[test]
    fn truncation_below_target_cuts_earlier_results_and_keeps_the_newest_whole() {
        let mut history = vec![ChatMessage::system("system"), ChatMessage::user("review")];
        for step in 0..12 {
            reader_step(&mut history, step);
        }
        let before = history.len();
        let tokens = live_estimate(&history);
        let record = truncate_below_target(
            &mut history,
            20,
            before,
            tokens,
            "policy_denied",
            32_000,
            0,
            CutTrigger::Tokens(4_000),
        );
        assert_eq!(record.kept_messages, 20);
        assert!(live_estimate(&history) <= 32_000);
        let results: Vec<&ChatMessage> = history
            .iter()
            .filter(|message| message.role == MessageRole::Tool)
            .collect();
        let (newest, earlier) = results.split_last().expect("kept results");
        assert_eq!(newest.content.len(), 28_000);
        assert!(earlier.iter().all(|message| message.content.len() < 2_200
            && message.content.contains("cut by context compaction")));

        // A target below what the cut results allow keeps fewer exchanges,
        // never fewer than the minimum, and every kept result still pairs.
        let mut history = vec![ChatMessage::system("system"), ChatMessage::user("review")];
        for step in 0..12 {
            reader_step(&mut history, step);
        }
        let record = truncate_below_target(
            &mut history,
            20,
            before,
            tokens,
            "policy_denied",
            1_000,
            0,
            CutTrigger::Tokens(4_000),
        );
        assert_eq!(record.kept_messages, FALLBACK_MIN_KEPT_MESSAGES);
        assert_eq!(history.len(), 2 + FALLBACK_MIN_KEPT_MESSAGES);
        use crate::normalize::{RepairCount, normalize_history};
        assert_eq!(normalize_history(&mut history), RepairCount::default());
        let newest = history.last().expect("newest result");
        assert!(newest.content.len() <= OVERFLOW_TOOL_OUTPUT_MAX_CHARS + 128);
    }

    #[test]
    fn the_livelock_detector_counts_only_unproductive_compactions() {
        let mut detector = CompactionLivelockDetector::default();
        detector.note_tool_call(1);
        assert_eq!(detector.note_compaction(true), None, "productive");
        detector.note_tool_call(1);
        assert_eq!(detector.note_compaction(true), None, "a repeat: 1");
        detector.note_tool_call(2);
        assert_eq!(detector.note_compaction(true), None, "a new call: 0");
        assert_eq!(detector.note_compaction(false), None, "over the trigger: 1");
        detector.note_tool_call(3);
        assert_eq!(detector.note_compaction(false), None, "over the trigger: 2");
        assert_eq!(
            detector.note_compaction(true),
            Some(COMPACTION_LIVELOCK_LIMIT),
            "no new call since the last compaction"
        );
        // #6243: a real summary is judged the same way, so summaries that only
        // follow re-run calls end the turn too; a productive one restarts.
        let mut detector = CompactionLivelockDetector::default();
        detector.note_tool_call(7);
        assert_eq!(detector.note_compaction(true), None, "productive summary");
        for repeat in 1..COMPACTION_LIVELOCK_LIMIT {
            detector.note_tool_call(7);
            assert_eq!(detector.note_compaction(true), None, "repeat {repeat}");
        }
        detector.note_tool_call(7);
        assert_eq!(
            detector.note_compaction(true),
            Some(COMPACTION_LIVELOCK_LIMIT)
        );
        detector.note_tool_call(8);
        assert_eq!(detector.note_compaction(true), None, "a new call restarts");
    }

    /// An edit-heavy history: short content, large `apply_patch` arguments.
    fn edit_heavy_history(calls: usize, patch_bytes: usize) -> Vec<ChatMessage> {
        let mut history = vec![ChatMessage::system("system"), ChatMessage::user("task")];
        for idx in 0..calls {
            let mut assistant = ChatMessage::assistant("");
            assistant.tool_calls.push(ToolCall {
                id: format!("call-{idx}"),
                name: "apply_patch".into(),
                arguments: "p".repeat(patch_bytes),
                hosted: false,
                hosted_result: None,
            });
            history.push(assistant);
            history.push(ChatMessage::tool_result(format!("call-{idx}"), "ok"));
        }
        history
    }

    /// #3166: tool-call arguments count toward the trigger, so an edit-heavy
    /// history with tiny text compacts at the budget.
    #[tokio::test]
    async fn auto_compact_counts_tool_call_arguments_at_the_budget() {
        // 40 calls x 4000 bytes = ~40k tokens in arguments, ~0 in content.
        let mut history = edit_heavy_history(40, 4_000);
        let content_only: u64 = history
            .iter()
            .map(|m| (m.content.len() as u64).div_ceil(4))
            .sum();
        assert!(content_only < 100, "content estimate {content_only}");
        assert!(history.len() < AUTO_COMPACT_MESSAGE_TRIGGER);

        let transport = ScriptedTransport::new([]);
        let quiet = auto_compact(
            &mut history,
            &transport,
            "gpt-5.4",
            1_000_000,
            Some(64_000),
            None,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(quiet.is_none(), "below a 64k budget");
        assert_eq!(transport.calls.load(Ordering::SeqCst), 0);

        let transport = ScriptedTransport::new([SummaryOutcome::Summary("s".into())]);
        let record = auto_compact(
            &mut history,
            &transport,
            "gpt-5.4",
            1_000_000,
            Some(30_000),
            None,
            &CancellationToken::new(),
        )
        .await
        .unwrap()
        .expect("tool-call arguments over the budget compact");
        assert_eq!(record.summary.as_deref(), Some("s"));
        assert!(record.tokens_before >= 40_000, "{}", record.tokens_before);
    }

    /// #3166: the provider-reported prompt tokens trigger compaction even
    /// when the text estimate is far below the threshold, and messages
    /// appended since that call are added on top.
    #[tokio::test]
    async fn auto_compact_trusts_provider_reported_prompt_tokens() {
        let mut history = task_history("task", 30);
        let estimate: u64 = history.iter().map(ChatMessage::estimated_tokens).sum();
        assert!(estimate < 1_000, "text estimate {estimate}");
        let reported_len = history.len() - 2;

        let transport = ScriptedTransport::new([]);
        let under = ContextMeasure {
            reported_prompt_tokens: 40_000,
            reported_history_len: reported_len,
            tool_spec_tokens: 0,
            estimate_scale_permille: 0,
            reported_tool_spec_tokens: None,
        };
        let none = auto_compact_measured(
            &mut history,
            &transport,
            "gpt-5.4",
            1_000_000,
            Some(50_000),
            None,
            &under,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(none.is_none(), "reported 40k is under the 50k budget");
        assert_eq!(transport.calls.load(Ordering::SeqCst), 0);

        let transport = ScriptedTransport::new([SummaryOutcome::Summary("s".into())]);
        let over = ContextMeasure {
            reported_prompt_tokens: 60_000,
            ..under
        };
        let record = auto_compact_measured(
            &mut history,
            &transport,
            "gpt-5.4",
            1_000_000,
            Some(50_000),
            None,
            &over,
            &CancellationToken::new(),
        )
        .await
        .unwrap()
        .expect("reported tokens over the budget compact");
        assert!(record.tokens_before >= 60_000);
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
    }

    /// #7499: a schema advertised after the provider's report (a tool revealed by
    /// search) is not in the reported count; the preflight adds the growth, in the
    /// provider's units, without counting the reported specs again.
    #[test]
    fn a_schema_revealed_after_the_report_counts_toward_the_trigger_7499() {
        let mut history = vec![ChatMessage::system("s".repeat(4_000))];
        let mut measure = ContextMeasure {
            tool_spec_tokens: 1_000,
            ..ContextMeasure::default()
        };
        // 1000 text + 1000 specs estimated, 4000 counted: 2x.
        measure.record_report(4_000, &history);
        assert_eq!(measure.estimate_scale_permille, 2_000);
        history.push(ChatMessage::tool_result("t", "r".repeat(400)));
        // Unchanged roster: the reported count plus the appended result.
        assert_eq!(measure.live_tokens(&history), 4_000 + 200);
        // A search revealed a 3000-token schema: it counts once, scaled.
        measure.tool_spec_tokens = 4_000;
        assert_eq!(measure.live_tokens(&history), 4_000 + 200 + 6_000);
        // The calibration still reads the specs the report carried.
        assert_eq!(measure.scale_permille(&history), 2_000);
        // A smaller roster keeps the reported count.
        measure.tool_spec_tokens = 500;
        assert_eq!(measure.live_tokens(&history), 4_000 + 200);
        // The next report includes the new schema; nothing is added twice.
        measure.tool_spec_tokens = 4_000;
        measure.record_report(10_200, &history);
        assert_eq!(measure.live_tokens(&history), 10_200);
    }

    #[test]
    fn context_measure_adds_appended_messages_and_falls_back_without_a_report() {
        let mut history = vec![ChatMessage::system("system"), ChatMessage::user("task")];
        let measure = ContextMeasure {
            reported_prompt_tokens: 10_000,
            reported_history_len: history.len(),
            tool_spec_tokens: 500,
            estimate_scale_permille: 0,
            reported_tool_spec_tokens: None,
        };
        assert_eq!(measure.live_tokens(&history), 10_000);
        history.push(ChatMessage::user("x".repeat(400)));
        assert_eq!(measure.live_tokens(&history), 10_100);

        // A shorter history than the report described invalidates it.
        let shrunk = &history[..1];
        assert_eq!(measure.live_tokens(shrunk), 2 + 500);

        let mut forgotten = measure;
        forgotten.forget_report();
        assert_eq!(forgotten.live_tokens(&history), 2 + 1 + 100 + 500);
        assert_eq!(ContextMeasure::default().live_tokens(&history), 103);
    }

    /// #7283: a summary response cut at its output limit, or with no text, is
    /// a failed summary on every route's stop vocabulary; a whole one is kept.
    #[test]
    fn an_empty_or_cut_off_summary_response_is_a_failed_summary() {
        let response = |content: &str, stop: Option<&str>| ChatResponse {
            content: content.into(),
            tool_calls: Vec::new(),
            usage: Default::default(),
            reasoning_content: None,
            reasoning_details: None,
            stop_reason: stop.map(str::to_owned),
        };
        for stop in ["max_tokens", "length", "max_output_tokens", "incomplete"] {
            let outcome = summary_outcome(&response("## Files touched\n- half", Some(stop)));
            assert!(
                matches!(&outcome, SummaryOutcome::Failed(reason) if reason.starts_with("summary_truncated")),
                "{stop}: {outcome:?}"
            );
        }
        for empty in ["", " \n "] {
            let outcome = summary_outcome(&response(empty, Some("end_turn")));
            assert!(
                matches!(&outcome, SummaryOutcome::Failed(reason) if reason.starts_with("summary_empty")),
                "{outcome:?}"
            );
        }
        assert_eq!(
            summary_outcome(&response("whole summary", Some("end_turn"))),
            SummaryOutcome::Summary("whole summary".into())
        );
        assert_eq!(
            summary_outcome(&response("whole summary", None)),
            SummaryOutcome::Summary("whole summary".into())
        );
    }

    /// #7283: an empty summary from any transport falls back to the local
    /// truncation and is recorded as such; it never becomes the summary.
    #[tokio::test]
    async fn an_empty_summary_falls_back_instead_of_replacing_the_middle() {
        let mut history = task_history("task", 40);
        let transport = ScriptedTransport::new([SummaryOutcome::Summary("  \n".into())]);
        let record = auto_compact(
            &mut history,
            &transport,
            "gpt-5.4",
            1_000_000,
            None,
            Some("force"),
            &CancellationToken::new(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(record.fallback.as_deref(), Some("summary_failed"));
        assert_eq!(record.summary, None);
        assert!(
            history
                .iter()
                .all(|message| !message.content.starts_with("[Conversation summary:")),
            "{history:?}"
        );
    }

    /// #7283: a Claude adaptive-thinking model's summary call gets thinking
    /// headroom beyond the summary length, within a non-streaming cap; other
    /// routes keep the summary length.
    #[test]
    fn the_summary_budget_leaves_room_for_thinking_on_adaptive_models() {
        for model in [
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "us.anthropic.claude-opus-5-5-v1:0",
        ] {
            assert_eq!(summary_request_max_tokens(model, 3_000), 11_000, "{model}");
            assert_eq!(summary_request_max_tokens(model, 8_000), 16_000, "{model}");
        }
        for model in ["gpt-5.4", "deepseek/deepseek-v4.1", "claude-haiku-4-5"] {
            assert_eq!(summary_request_max_tokens(model, 3_000), 3_000, "{model}");
        }
    }

    #[tokio::test]
    async fn failed_and_interrupted_summaries_fall_back_or_leave_history_alone() {
        let mut failed = task_history("task", 40);
        let transport = ScriptedTransport::new([SummaryOutcome::Failed("boom".into())]);
        let record = auto_compact(
            &mut failed,
            &transport,
            "gpt-5.4",
            1_000_000,
            None,
            Some("force"),
            &CancellationToken::new(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(record.fallback.as_deref(), Some("summary_failed"));
        assert_eq!(record.summary, None);

        let mut interrupted = task_history("task", 40);
        let before = interrupted.len();
        let transport = ScriptedTransport::new([SummaryOutcome::Interrupted]);
        let record = auto_compact(
            &mut interrupted,
            &transport,
            "gpt-5.4",
            1_000_000,
            None,
            Some("force"),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(record.is_none());
        assert_eq!(interrupted.len(), before);
    }

    /// #1058: however many times history is compacted, the first user task
    /// message stays verbatim right after the system prompt, and the summary
    /// never carries it back through the summarizer as transcript.
    #[tokio::test]
    async fn forced_compactions_keep_the_original_task_verbatim() {
        let task = "Review commits abc123 and def456; report two findings.";
        for summarize in [false, true] {
            let mut history = task_history(task, 40);
            let transport = ScriptedTransport::new([]);
            for round in 0..6 {
                history
                    .extend(task_history_with_ids("unused", 30, &format!("r{round}")).split_off(2));
                transport.outcomes.lock().unwrap().push_back(if summarize {
                    SummaryOutcome::Summary(format!("summary {round}"))
                } else {
                    SummaryOutcome::PolicyDenied
                });
                let record = auto_compact(
                    &mut history,
                    &transport,
                    "gpt-5.4",
                    1_000_000,
                    None,
                    Some("force a compaction"),
                    &CancellationToken::new(),
                )
                .await
                .unwrap()
                .unwrap();
                assert_eq!(record.summary.is_some(), summarize);
                assert_eq!(history[0].content, "system");
                assert_eq!(history[1].role, MessageRole::User);
                assert_eq!(history[1].content, task, "round {round}");
                let transcripts = transport.transcripts.lock().unwrap();
                assert!(!transcripts.last().unwrap().contains(task));
            }
        }
    }
}
