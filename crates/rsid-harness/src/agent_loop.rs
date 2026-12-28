//! The harness turn loop: compaction, request building, retry, tool batching,
//! repeat-failure recovery and completion-gate sequencing.
//!
//! Everything that needs daemon authority (provider credentials, model-call admission
//! and settlement, the tool registry and its policy, agent mail, worktree digests) is
//! reached through the traits in [`crate::ports`]; this module only sequences them.

use crate::compaction::{
    CompactionLivelockDetector, CompactionPolicy, CompactionRecord, ContextMeasure,
    auto_compact_with_policy, compact_after_overflow, hard_trim,
};
use crate::context_triggers::ContextTriggers;
use crate::errors::{ProviderError, ProviderErrorClass};
use crate::hosted_fallback::{self, HostedFallback};
use crate::instruction_files::{
    CallInstructions, LoadedFile, ProjectInstructions, append_to_result,
};
use crate::normalize::{normalize_history, normalize_history_report};
use crate::ports::{GateDigest, LoopFault, LoopTools, MailBoundary, MailDelivery, ModelPort};
use crate::retry;
use crate::stream::StreamEvent;
use crate::types::*;
use rsi_common::completion_gates::{COMPLETION_GATES_GATE_TURN_BUDGET, CompletionGates};
use rsi_common::model_request_front::CallTelemetry;
use serde_json::json;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

/// Per-run inputs of [`run_loop`].
pub struct LoopParams {
    pub system_prompt: String,
    pub user_query: String,
    pub working_dir: PathBuf,
    pub model: String,
    pub reasoning_effort: Option<String>,
    /// Step budget per turn. The daemon passes the operator's
    /// `harness_max_iterations_per_turn` (default 150) or a clamped per-launch cap.
    pub max_iterations: u32,
    /// #6179: the launch kind the budget was chosen for (`default`,
    /// `issue_worker`, `reviewer`); reported in the turn's `init` receipt.
    pub step_budget_kind: Option<String>,
    /// Context window size for this model.
    pub token_limit: u64,
    /// Prior history for continue/rotation.
    pub conversation_history: Option<Vec<ChatMessage>>,
    /// Absolute live-context budget (#966): history compacts at
    /// `min(75% of token_limit, compact_budget)`.
    pub compact_budget: Option<u64>,
    /// Tier 1 compaction policy (#3199); the default is the built-in behaviour.
    pub compaction: CompactionPolicy,
    pub completion_gates: Option<CompletionGates>,
    pub completion_gates_enabled: bool,
    /// #7510: the profile's cache seam; `Base` sends what it sent before.
    pub cache: crate::profile::CachePreference,
    // #9667: the native id a resumed session must report again; `None` makes a new one per run.
    pub session_tag: Option<String>,
}

/// Stream event carrying one auto-compaction record (#796); persisted as a
/// `Compressed` conversation event.
pub const COMPACTION_STREAM_EVENT: &str = "compaction";

pub const COMPLETION_GATE_STREAM_EVENT: &str = "completion_gate";

const MAX_PARALLEL_TOOL_CALLS: usize = 8;

/// #6381: the failed request a hosted-tool fallback (#5975) restarts as the
/// next step. That step's request is admitted as a retry of it
/// (`retry_of`), exactly like every other in-turn Harness retry, so a
/// reviewer whose first request was rejected keeps the failed root's in-turn
/// retry row and the #6152 review hold sees its live turn.
struct HostedFallbackRetry {
    invocation_id: Option<uuid::Uuid>,
    error: ProviderError,
    message: Option<String>,
}

struct CompletionGateFailure {
    gate_index: usize,
    before_digest: GateDigest,
    after_digest: GateDigest,
    output: String,
    exit_code: Option<i32>,
    timed_out: bool,
}

enum PreparedToolCall {
    Executable {
        args: serde_json::Value,
        repaired: bool,
    },
    Immediate {
        message: ChatMessage,
        is_error: bool,
        emit_use: bool,
        emit_result: bool,
        use_input: serde_json::Value,
    },
    Duplicate {
        source: usize,
        repaired: bool,
        args: serde_json::Value,
    },
}

/// Prompt for the tool-less final iteration (#1039).
const ITERATION_LIMIT_WRAP_UP_PROMPT: &str = "[harness] This is your last permitted step and \
tools are no longer available. Reply now with your final answer, or with a summary of what is \
done and what remains, in the format your task requires.";

/// Refusal code of a call to any other tool on the bounded wrap-up step (#6147).
pub const WRAP_UP_TOOL_REFUSED: &str = "wrap_up_tool_refused";

/// Tools the wrap-up step keeps when the session has them (#6147): publishing the
/// handoff and scheduling a wake. Neither starts unbounded work.
const WRAP_UP_TOOLS: &[&str] = &["rsi_control_update_issue", "schedule_wake"];

/// The [`WRAP_UP_TOOLS`] this session has, by name.
fn wrap_up_tools(tools: &dyn LoopTools) -> Vec<String> {
    tools
        .specs()
        .into_iter()
        .filter(|spec| !spec.kind.is_hosted() && WRAP_UP_TOOLS.contains(&spec.name.as_str()))
        .map(|spec| spec.name)
        .collect()
}

/// Prompt for a wrap-up step that keeps `names` (#6147).
fn bounded_wrap_up_prompt(names: &[String]) -> String {
    let offered = names
        .iter()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(" and ");
    format!(
        "[harness] This is your last permitted step. Only {offered} remain available: publish \
         your handoff now (what is done, what remains and how to resume) and schedule a wake if \
         your work needs one. Any other tool call is refused ({WRAP_UP_TOOL_REFUSED}), and the \
         turn ends after this step."
    )
}

/// Stream event of the Issue handoff gate (#4436): `status` is `reminded` (the
/// one bounded reminder step was opened), `published` (the reminder step
/// published the handoff or armed a wake) or `missing` (the turn settles
/// `handoff_missing`).
pub const HANDOFF_GATE_STREAM_EVENT: &str = "handoff_gate";

/// Typed stop code of an Issue-bound turn that ended without its handoff (#4436).
pub const HANDOFF_MISSING: &str = "handoff_missing";

/// The native tool that publishes an Issue handoff (#4436).
const ISSUE_HANDOFF_TOOL: &str = "rsi_control_update_issue";

/// The native tool that arms a wake; a turn that parks on one is not final (#4436).
const WAKE_TOOL: &str = "schedule_wake";

/// The CLI verb a shell call may use to publish an Issue handoff (#4436).
const ISSUE_HANDOFF_VERB: &str = "AgentUpdateIssue";

/// Longest excerpt of the model's last reply kept in the `handoff_missing` stop.
const HANDOFF_MISSING_EXCERPT_CHARS: usize = 2000;

/// The one reminder step of the Issue handoff gate (#4436); it offers only `names`.
fn handoff_reminder_prompt(names: &[String]) -> String {
    let offered = names
        .iter()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(" and ");
    format!(
        "[harness] handoff gate: this session is bound to an Issue and its brief requires a \
         published handoff, but this turn made no successful `{ISSUE_HANDOFF_TOOL}` call with a \
         `handoff`. Saying it was published does not publish it. Call `{ISSUE_HANDOFF_TOOL}` now \
         with your complete handoff (the bound Issue's `display_number`, any positive \
         `expected_row_version`, a unique `idempotency_key` and `handoff`, and no other field), \
         or arm a wake if your work is waiting on one. This is one bounded step: only {offered} \
         can run, and if it publishes nothing the turn settles `{HANDOFF_MISSING}`."
    )
}

/// What a `compaction_livelock` stop tells the model it resumes with (#6412).
const LIVELOCK_HANDOFF_NOTE: &str = "On resume, publish your handoff first (an Issue-bound \
     session calls `rsi_control_update_issue` with `handoff`) before reading more, and keep \
     reads small.";

/// The same bounded step when auto-compaction livelocks a turn that published
/// nothing (#6412): the turn is ending, so the model publishes what it has.
fn livelock_handoff_prompt(names: &[String]) -> String {
    let reminder = handoff_reminder_prompt(names);
    format!(
        "[harness] compaction stop: auto-compaction could not keep this turn's context under \
         its trigger, so the turn ends after one more step. Publish what you have found so \
         far: {}",
        reminder.trim_start_matches("[harness] handoff gate: ")
    )
}

/// Whether an executed call published a handoff: the native Issue tool with a
/// nonempty `handoff` or `body`, or a shell call that ran the `AgentUpdateIssue`
/// verb with a handoff. The daemon refuses a bound worker's write to any other
/// Issue, so a successful call reached the bound one.
fn publishes_issue_handoff(name: &str, args: &serde_json::Value, raw_arguments: &str) -> bool {
    // A shared (duplicate) call carries no input of its own; read the raw text.
    let parsed;
    let args = if args.is_object() {
        args
    } else {
        parsed = serde_json::from_str::<serde_json::Value>(raw_arguments)
            .unwrap_or(serde_json::Value::Null);
        &parsed
    };
    let nonempty = |field: &str| {
        args.get(field)
            .and_then(serde_json::Value::as_str)
            .is_some_and(|text| !text.trim().is_empty())
    };
    if name == ISSUE_HANDOFF_TOOL {
        return nonempty("handoff") || nonempty("body");
    }
    raw_arguments.contains(ISSUE_HANDOFF_VERB)
        && (raw_arguments.contains("handoff") || raw_arguments.contains("body"))
}

/// Stream event: a model stream failed after output was forwarded, so that
/// partial output is superseded by a retry of the step (#3163).
pub const STREAM_SUPERSEDED_STREAM_EVENT: &str = "stream_superseded";

/// Stream event recording the automatic final-answer retry (#1061).
pub const FINAL_ANSWER_RETRY_STREAM_EVENT: &str = "final_answer_retry";

/// Stream event carrying one model call's measured context occupancy (#1314).
///
/// The turn-end `assistant`/`result` events are the loop's only other usage
/// report, so a session in the middle of a long tool turn (every benchmark
/// task) would show no context fill until the turn ended. The monitor feeds
/// this event to the same live context state the final events update.
pub const CONTEXT_USAGE_STREAM_EVENT: &str = "harness_context_usage";
pub const EVICTION_STREAM_EVENT: &str = "harness_context_eviction";

/// Nudge appended for the one automatic retry of an empty, output-limited
/// final response (#1061).
pub const FINAL_ANSWER_RETRY_PROMPT: &str = "Your last response was empty because it hit the output \
limit. Make no tool calls; write your final answer now, concisely.";

/// Stream event recording a length-stop recovery (#4028): the truncated turn was
/// discarded and the step re-requested with a larger output cap.
pub const LENGTH_ACT_RETRY_STREAM_EVENT: &str = "length_act_retry";

/// Nudge appended when a turn spent its whole output budget reasoning and made
/// no tool call (#4028). The task is not finished; the model must act.
pub const LENGTH_ACT_RETRY_PROMPT: &str = "Your last response hit the output limit while \
reasoning, before any action, and was discarded. The task is not finished. Reason briefly and \
make your next tool call now.";

/// Consecutive length-stop recoveries before the loop falls back to the
/// final-answer retry (#4028). A response with a tool call resets the count.
const LENGTH_ACT_RETRY_LIMIT: u32 = 2;

/// Stream event recording the repeated-failure nudge (#2257).
pub const REPEAT_FAILURE_STREAM_EVENT: &str = "repeat_failure";

/// Identical failures of one call (same tool, arguments and error) in a turn
/// before the model is nudged once (#2257).
const REPEAT_FAILURE_THRESHOLD: u32 = 3;

/// Longest error excerpt quoted in the repeated-failure nudge and event.
const REPEAT_FAILURE_EXCERPT_CHARS: usize = 300;

/// A call that has just failed [`REPEAT_FAILURE_THRESHOLD`] times alike.
struct RepeatFailure {
    name: String,
    count: u32,
    error: String,
}

impl RepeatFailure {
    /// The `[harness]` user message that asks the model to stop repeating.
    fn nudge(&self) -> String {
        format!(
            "[harness] You called `{}` with the same arguments {} times and it failed the same \
             way each time:\n{}\nDo not repeat the call unchanged. Use the error to fix the \
             cause, try a different approach, or tell the user what is blocking you.",
            self.name, self.count, self.error
        )
    }
}

#[derive(Default)]
struct FailureRun {
    error: u64,
    count: u32,
    nudged: bool,
}

/// Counts identical failures of one call across a turn (#2257). A call is its
/// tool name plus raw arguments; a failure is "the same" when its error text
/// matches. A success, or a different error, restarts the count, and one run
/// of failures is nudged once.
#[derive(Default)]
struct RepeatFailureTracker {
    runs: HashMap<u64, FailureRun>,
}

impl RepeatFailureTracker {
    /// Record a settled call: `error` is its error text, or `None` when it
    /// succeeded. Returns the failure to report when this call is the
    /// [`REPEAT_FAILURE_THRESHOLD`]th identical one.
    fn record(
        &mut self,
        name: &str,
        arguments: &str,
        error: Option<&str>,
    ) -> Option<RepeatFailure> {
        let key = hash_tool_call(name, arguments);
        let Some(error) = error else {
            self.runs.remove(&key);
            return None;
        };
        let error_hash = hash_tool_call("", &without_error_spill_handle(error));
        let run = self.runs.entry(key).or_default();
        if run.count == 0 || run.error != error_hash {
            *run = FailureRun {
                error: error_hash,
                count: 0,
                nudged: false,
            };
        }
        run.count += 1;
        if run.count < REPEAT_FAILURE_THRESHOLD || run.nudged {
            return None;
        }
        run.nudged = true;
        let excerpt: String = error
            .trim_start_matches("Error: ")
            .chars()
            .take(REPEAT_FAILURE_EXCERPT_CHARS)
            .collect();
        Some(RepeatFailure {
            name: name.to_string(),
            count: run.count,
            error: excerpt,
        })
    }
}

/// Repair missing or reused IDs before history, execution and result events
/// share them. Reserve valid provider IDs first so generated IDs cannot steal
/// one from a later call. `used` includes earlier turns, even after compaction.
fn synthesize_missing_call_ids(
    calls: &mut [ToolCall],
    run_tag: &str,
    counter: &mut u64,
    used: &mut HashSet<String>,
) -> usize {
    let reserved: HashSet<_> = calls.iter().map(|call| call.id.clone()).collect();
    let mut synthesized = 0;
    for call in calls {
        if !call.id.trim().is_empty() && used.insert(call.id.clone()) {
            continue;
        }
        loop {
            *counter += 1;
            let prefix: String = run_tag.chars().take(8).collect();
            let id = format!("call_{prefix}_{counter}");
            if !reserved.contains(&id) && used.insert(id.clone()) {
                call.id = id;
                break;
            }
        }
        synthesized += 1;
    }
    synthesized
}

/// Output-token ceiling for the final-answer retry call (#1061); the normal
/// per-call ceiling is [`DEFAULT_CALL_MAX_OUTPUT_TOKENS`] or the route's own
/// default when that is larger.
const FINAL_ANSWER_RETRY_MAX_TOKENS: u64 = 32_768;

/// How long the loop waits for the stream forwarder to relay the chunks still
/// queued when a streamed call returns (#2253).
const FORWARD_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

/// Generic per-call output-token ceiling. A route that declares a larger
/// default output budget (Inception Mercury: 16,384, reasoning included)
/// raises it for that route only (#2253).
const DEFAULT_CALL_MAX_OUTPUT_TOKENS: u64 = 8192;
const FABLE_TOOL_STEP_MAX_OUTPUT_TOKENS: u64 = 32_768;

/// The per-call output-token ceiling for `provider`: the generic ceiling, or
/// the route's default output budget when that is larger (#2253).
pub fn call_output_token_cap(provider: &dyn ModelPort) -> u64 {
    call_output_token_cap_for(provider.default_max_output_tokens())
}

fn call_output_token_cap_for(route_default: Option<u32>) -> u64 {
    route_default.map_or(DEFAULT_CALL_MAX_OUTPUT_TOKENS, |route| {
        u64::from(route).max(DEFAULT_CALL_MAX_OUTPUT_TOKENS)
    })
}

fn tool_step_output_token_cap(normal_cap: u64, provider: &str, model: &str) -> u64 {
    if provider == "anthropic" && model == "claude-fable-5-2" {
        normal_cap.max(FABLE_TOOL_STEP_MAX_OUTPUT_TOKENS)
    } else {
        normal_cap
    }
}

/// The output-token ceiling of a length-stop recovery call (#4028): the launch's
/// knob, else the final-answer retry's ceiling.
fn recovery_call_output_cap(recovery_knob: Option<u32>) -> u64 {
    recovery_knob.map_or(FINAL_ANSWER_RETRY_MAX_TOKENS, u64::from)
}

/// The most output tokens any one call of the loop may request on a route with
/// `route_default` output budget: the larger of the normal per-call ceiling, the
/// final-answer retry's (#3350) and the length-stop recovery's (#4028). A spend
/// cap sizes its per-call reserve from this.
#[must_use]
pub fn max_call_output_tokens(route_default: Option<u32>, recovery_knob: Option<u32>) -> u64 {
    call_output_token_cap_for(route_default)
        .max(FINAL_ANSWER_RETRY_MAX_TOKENS)
        .max(FABLE_TOOL_STEP_MAX_OUTPUT_TOKENS)
        .max(recovery_call_output_cap(recovery_knob))
}

/// Reasoning effort for the final-answer retry call (#1061).
pub const FINAL_ANSWER_RETRY_EFFORT: &str = "low";

/// The reasoning effort of a length-stop recovery call (#4028): `low`, unless
/// the launch already asked for less.
fn lowered_effort(configured: Option<&str>) -> String {
    match configured.map(|effort| effort.trim().to_ascii_lowercase()) {
        Some(effort) if matches!(effort.as_str(), "none" | "minimal" | "low") => effort,
        _ => FINAL_ANSWER_RETRY_EFFORT.to_string(),
    }
}

/// Whether a provider stop reason means the output budget ran out (#1061):
/// `length` (OpenAI-compatible, OpenRouter), `max_tokens` (Anthropic),
/// `max_output_tokens` / `incomplete` (Responses API).
pub(crate) fn is_output_limit_stop(reason: Option<&str>) -> bool {
    reason.is_some_and(|reason| {
        matches!(
            reason.trim().to_ascii_lowercase().as_str(),
            "length" | "max_tokens" | "max_output_tokens" | "incomplete"
        )
    })
}

/// Why a harness turn ended without a normal final reply (#1039).
#[derive(Debug, Clone)]
enum HarnessLimitStop {
    /// The iteration budget ran out while the model was still calling tools.
    IterationLimit { max_iterations: u32 },
    /// The model answered with no tool calls and no text.
    EmptyResponse {
        provider_stop_reason: Option<String>,
        reasoning: Option<String>,
    },
    /// Auto-compaction ran `count` times in a row without progress (#6237):
    /// `fallback` is the last one's truncation fallback, `None` when it was a
    /// real summary (#6243).
    CompactionLivelock {
        fallback: Option<String>,
        count: u32,
    },
    /// An Issue-bound turn ended without publishing its handoff, and its one
    /// reminder step published none either (#4436).
    HandoffMissing { last_reply: String },
    NoAnswer {
        provider_stop_reason: Option<String>,
    },
}

impl HarnessLimitStop {
    fn code(&self) -> &'static str {
        match self {
            Self::IterationLimit { .. } => "iteration_limit",
            Self::EmptyResponse { .. } => "empty_response",
            Self::CompactionLivelock { .. } => "compaction_livelock",
            Self::HandoffMissing { .. } => HANDOFF_MISSING,
            Self::NoAnswer { .. } => rsi_common::bench_profile::EVIDENCE_ONLY_NO_ANSWER,
        }
    }

    fn message(&self) -> String {
        match self {
            Self::IterationLimit { max_iterations } => format!(
                "[harness] Stopped: the turn used its {max_iterations}-step budget without a \
                 final reply. Continue the session to resume from the last tool result."
            ),
            Self::EmptyResponse {
                provider_stop_reason,
                reasoning,
            } => {
                let mut text = format!(
                    "[harness] Stopped: the model returned an empty final response \
                     (provider stop reason: {}). Continue the session to retry.",
                    provider_stop_reason.as_deref().unwrap_or("none")
                );
                if let Some(reasoning) = reasoning.as_deref().map(str::trim)
                    && !reasoning.is_empty()
                {
                    let tail: String = reasoning.chars().take(8000).collect();
                    text.push_str("\n\nLast reasoning from the model:\n");
                    text.push_str(&tail);
                }
                text
            }
            Self::CompactionLivelock {
                fallback: Some(fallback),
                count,
            } => format!(
                "[harness] Stopped: auto-compaction had no summary ({fallback}) and fell back \
                 to local truncation {count} times in a row without progress: the context \
                 could not stay under the compaction trigger, or only tool calls already made \
                 this turn ran between truncations. Continue the session to resume from the \
                 kept context. {LIVELOCK_HANDOFF_NOTE}"
            ),
            Self::CompactionLivelock {
                fallback: None,
                count,
            } => format!(
                "[harness] Stopped: auto-compaction summarized the conversation {count} times \
                 in a row without progress: the context could not stay under the compaction \
                 trigger, or only tool calls already made this turn ran between summaries. \
                 Continue the session to resume from the kept context. {LIVELOCK_HANDOFF_NOTE}"
            ),
            Self::NoAnswer {
                provider_stop_reason,
            } => format!(
                "[harness] Stopped: {}: the model used its whole output allowance without an \
                 answer (provider stop reason: {}); an evidence-only session sends one request.",
                rsi_common::bench_profile::EVIDENCE_ONLY_NO_ANSWER,
                provider_stop_reason.as_deref().unwrap_or("none")
            ),
            Self::HandoffMissing { last_reply } => {
                let mut text = format!(
                    "[harness] Stopped: {HANDOFF_MISSING}: this session is bound to an Issue \
                     whose brief requires a published handoff, but the turn ended without a \
                     successful `{ISSUE_HANDOFF_TOOL}` handoff, and the one reminder step \
                     published none. The bound Issue has no handoff from this turn; continue \
                     the session to publish it."
                );
                let excerpt: String = last_reply
                    .trim()
                    .chars()
                    .take(HANDOFF_MISSING_EXCERPT_CHARS)
                    .collect();
                if !excerpt.is_empty() {
                    text.push_str("\n\nLast reply from the model (not published):\n");
                    text.push_str(&excerpt);
                }
                text
            }
        }
    }
}

fn aborted_tool_result() -> ToolResult {
    ToolResult {
        success: false,
        output: String::new(),
        error_msg: Some("Tool execution aborted".to_string()),
    }
}

/// Estimate tokens remaining in the context window.
fn estimate_remaining_tokens(history: &[ChatMessage], token_limit: u64) -> u64 {
    let used: u64 = history.iter().map(|m| m.estimated_tokens()).sum();
    token_limit.saturating_sub(used)
}

/// Hash a tool call for dedup.
fn hash_tool_call(name: &str, arguments: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    name.hash(&mut hasher);
    arguments.hash(&mut hasher);
    hasher.finish()
}

/// Fingerprint of one completed tool exchange: the call and what it returned
/// (#6270). The compaction livelock detector counts a call as new when this
/// differs, so re-reading a file whose content changed is progress.
fn hash_tool_exchange(name: &str, arguments: &str, result: &str, is_error: bool) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    name.hash(&mut hasher);
    arguments.hash(&mut hasher);
    without_error_spill_handle(result).hash(&mut hasher);
    is_error.hash(&mut hasher);
    hasher.finish()
}

// #7993: each spill of the same error text gets a new handle, which is not a new failure.
fn without_error_spill_handle(text: &str) -> Cow<'_, str> {
    text.strip_prefix("Error: ")
        .and_then(|error| error.strip_prefix(rsi_common::spill::STUB_PREFIX))
        .and_then(|stub| stub.split_once(']'))
        .map_or(Cow::Borrowed(text), |(handle, _)| {
            Cow::Owned(text.replace(handle, ""))
        })
}

/// The content blocks of the final-answer `assistant` event: the model's
/// thinking (when it returned any) ahead of its answer text (#3170). The daemon
/// stores the thinking as its own row, which a resumed session rebuilds.
fn final_answer_content(response: &ChatResponse) -> serde_json::Value {
    let mut blocks = Vec::new();
    if let Some(thinking) = response
        .reasoning_content
        .as_deref()
        .filter(|text| !text.trim().is_empty())
    {
        blocks.push(json!({"type": "thinking", "thinking": thinking}));
    }
    blocks.push(json!({"type": "text", "text": response.content}));
    serde_json::Value::Array(blocks)
}

// #1240: the output leads so a spill stub or `rsi refused` prefix stays right after `Error: `.
fn error_with_output(output: &str, error: &str) -> String {
    if output.is_empty() || output.contains(error) {
        return format!("Error: {error}");
    }
    let separator = if output.ends_with('\n') { "" } else { "\n" };
    format!("Error: {output}{separator}{error}")
}

fn tool_result_message(call_id: &str, result: ToolResult) -> ChatMessage {
    let is_error = result.is_error();
    let has_typed_blocks = result.has_typed_blocks();
    let content = if is_error {
        if has_typed_blocks {
            // Typed blocks keep their structure; `error_msg` is set for
            // callers that only read the message.
            result.output
        } else {
            match result.error_msg {
                Some(error) => error_with_output(&result.output, &error),
                None => format!("Error: {}", result.output),
            }
        }
    } else {
        result.output
    };
    if is_error {
        ChatMessage::tool_error_result(call_id, content)
    } else {
        ChatMessage::tool_result(call_id, content)
    }
}

fn hosted_tool_result_message(call: &ToolCall) -> ChatMessage {
    let arguments = serde_json::from_str::<serde_json::Value>(&call.arguments)
        .unwrap_or(serde_json::Value::Null);
    match &call.hosted_result {
        Some(result) => ChatMessage::tool_result_blocks(
            &call.id,
            vec![ToolContentBlock::ServerToolResult {
                result: result.clone(),
            }],
            false,
        ),
        None => ChatMessage::tool_error_result(
            &call.id,
            format!(
                "Error: hosted tool {} returned no result (input: {arguments})",
                call.name
            ),
        ),
    }
}

async fn append_process_notices(
    event_tx: &mpsc::Sender<StreamEvent>,
    history: &mut Vec<ChatMessage>,
    session_tag: &str,
    process_notices: Vec<String>,
) -> Result<(), LoopFault> {
    if process_notices.is_empty() {
        return Ok(());
    }
    let content = process_notices.join("\n");
    event_tx
        .send(StreamEvent {
            event_type: "background_process_notice".into(),
            data: json!({
                "session_id": session_tag,
                "message": content,
            }),
        })
        .await
        .map_err(|_| LoopFault::channel_closed())?;
    history.push(ChatMessage::user(content));
    Ok(())
}
/// #1000: one call's full prompt. Anthropic reports `input_tokens` without
/// cache reads/writes; the OpenAI-compatible providers (chat completions,
/// Responses) report a `prompt_tokens`/`input_tokens` that already includes
/// cached tokens, with `cache_read_tokens` as a subset of it.
fn full_prompt_tokens(provider_name: &str, usage: &TokenUsage) -> u64 {
    if provider_name == "anthropic" {
        usage
            .prompt_tokens
            .saturating_add(usage.cache_creation_tokens)
            .saturating_add(usage.cache_read_tokens)
    } else {
        usage.prompt_tokens
    }
}

/// #7960: the provider cache reads of one call and the rewrite it is the first request after.
struct CacheSample {
    read_tokens: u64,
    read_permille: u64,
    previous_permille: Option<u64>,
    after_rewrite: Option<&'static str>,
}

/// One model call's full prompt and output, as the context-fill numerator.
async fn send_context_usage(
    event_tx: &mpsc::Sender<StreamEvent>,
    session_tag: &str,
    prompt_tokens: u64,
    output_tokens: u64,
    cache: CacheSample,
) -> Result<(), LoopFault> {
    event_tx
        .send(StreamEvent {
            event_type: CONTEXT_USAGE_STREAM_EVENT.into(),
            data: json!({
                "session_id": session_tag,
                "prompt_tokens": prompt_tokens,
                "output_tokens": output_tokens,
                "cache_read_tokens": cache.read_tokens,
                "cache_read_permille": cache.read_permille,
                "previous_cache_read_permille": cache.previous_permille,
                "after_rewrite": cache.after_rewrite,
            }),
        })
        .await
        .map_err(|_| LoopFault::channel_closed())
}

async fn send_eviction(
    event_tx: &mpsc::Sender<StreamEvent>,
    report: &crate::eviction::EvictionReport,
) -> Result<(), LoopFault> {
    tracing::info!(
        evicted = report.evicted_results,
        tokens_before = report.tokens_before,
        tokens_after = report.tokens_after,
        "Harness evicted old tool results"
    );
    event_tx
        .send(StreamEvent {
            event_type: EVICTION_STREAM_EVENT.into(),
            data: json!(report),
        })
        .await
        .map_err(|_| LoopFault::channel_closed())
}

/// #796: persist the compaction boundary so a continued session rebuilds
/// summary plus kept tail, not the full raw transcript.
async fn send_compaction(
    event_tx: &mpsc::Sender<StreamEvent>,
    record: &CompactionRecord,
) -> Result<(), LoopFault> {
    // #974: a local-truncation fallback stays visible to the operator
    // instead of silently failing the turn.
    if let Some(fallback) = record.fallback.as_deref() {
        tracing::warn!(
            fallback,
            messages_before = record.messages_before,
            "Harness auto-compaction used local truncation"
        );
    }
    event_tx
        .send(StreamEvent {
            event_type: COMPACTION_STREAM_EVENT.into(),
            data: json!({
                "summary": record.summary,
                "kept_messages": record.kept_messages,
                "messages_before": record.messages_before,
                "tokens_before": record.tokens_before,
                "fallback": record.fallback,
                "cut_tool_results": record.cut_tool_results,
                "cut_newest_tool_results": record.cut_newest_tool_results,
                // #7487: a reset's own record; null for a summary compaction.
                "reset": record.reset,
                "archived_events": record.archived_events,
            }),
        })
        .await
        .map_err(|_| LoopFault::channel_closed())
}

/// The final-answer `assistant` event of a turn.
async fn send_final_reply(
    event_tx: &mpsc::Sender<StreamEvent>,
    session_tag: &str,
    response: &ChatResponse,
    cumulative_prompt_tokens: u64,
    total_usage: &TokenUsage,
) -> Result<(), LoopFault> {
    event_tx
        .send(StreamEvent {
            event_type: "assistant".into(),
            data: json!({
                "session_id": session_tag,
                "message": {
                    "role": "assistant",
                    "content": final_answer_content(response),
                    // #3170: the structured blocks ride beside the
                    // text so a resumed session can rebuild them.
                    "reasoning_details": response.reasoning_details,
                    "usage": {
                        "prompt_tokens_total": total_usage.reported.prompt.then_some(cumulative_prompt_tokens),
                        "input_tokens": total_usage.reported.prompt.then_some(total_usage.prompt_tokens),
                        "cache_creation_input_tokens": total_usage.reported.cache_creation.then_some(total_usage.cache_creation_tokens),
                        "cache_read_input_tokens": total_usage.reported.cache_read.then_some(total_usage.cache_read_tokens),
                        "output_tokens": total_usage.reported.output.then_some(total_usage.completion_tokens),
                        "reasoning_output_tokens": total_usage.reported.reasoning.then_some(total_usage.reasoning_tokens),
                    },
                },
            }),
        })
        .await
        .map_err(|_| LoopFault::channel_closed())
}

/// One Issue handoff gate event (#4436).
async fn send_handoff_gate(
    event_tx: &mpsc::Sender<StreamEvent>,
    session_tag: &str,
    status: &str,
) -> Result<(), LoopFault> {
    event_tx
        .send(StreamEvent {
            event_type: HANDOFF_GATE_STREAM_EVENT.into(),
            data: json!({
                "session_id": session_tag,
                "status": status,
            }),
        })
        .await
        .map_err(|_| LoopFault::channel_closed())
}

/// The output-token cap for one request over `history`.
#[cfg(test)]
fn request_max_tokens_for(
    history: &[ChatMessage],
    token_limit: u64,
    step_output_cap: u64,
    final_answer_retry_turn: bool,
    length_act_retry_cap: Option<u64>,
) -> u64 {
    request_max_tokens_with_caps(
        history,
        token_limit,
        step_output_cap,
        final_answer_retry_turn.then_some(FINAL_ANSWER_RETRY_MAX_TOKENS),
        length_act_retry_cap,
    )
}

fn request_max_tokens_with_caps(
    history: &[ChatMessage],
    token_limit: u64,
    step_output_cap: u64,
    final_answer_retry_cap: Option<u64>,
    length_act_retry_cap: Option<u64>,
) -> u64 {
    let effective_max_tokens = estimate_remaining_tokens(history, token_limit);
    if let Some(cap) = final_answer_retry_cap {
        effective_max_tokens.min(cap)
    } else if let Some(cap) = length_act_retry_cap {
        // #4028: never below the normal ceiling, so the retry is a real increase.
        effective_max_tokens.min(cap.max(step_output_cap))
    } else {
        effective_max_tokens.min(step_output_cap)
    }
}

/// The tool specs the next request carries before any special-turn filter: the
/// native catalog, with the route's hosted tools in place of native tools of the
/// same name (#2250). After the provider rejects the hosted tools the caller
/// passes `hosted_tools_enabled` false and the native spec stays.
fn next_tool_specs(
    provider: &dyn ModelPort,
    tools: &dyn LoopTools,
    model: &str,
    hosted_tools_enabled: bool,
    triggers: &ContextTriggers,
) -> Vec<HarnessToolSpec> {
    // #7536: a route that loads deferred tools itself declares every hidden
    // tool once, so a reveal never edits the tool list.
    let mut tool_specs = if provider.supports_native_tools() && provider.defers_tool_loading(model)
    {
        tools.deferring_specs()
    } else if provider.supports_native_tools() {
        tools.specs()
    } else {
        Vec::new()
    };
    if hosted_tools_enabled {
        let capabilities = provider.hosted_capabilities(model);
        tool_specs.retain(|spec| !capabilities.names.iter().any(|hosted| *hosted == spec.name));
        tool_specs.extend(tools.filter_hosted_specs(capabilities.specs));
    }
    triggers.annotate(&mut tool_specs);
    tool_specs
}

/// Estimated tokens `specs` put in the context window, for the compaction
/// measure. A deferred definition (#7536) stays out of context until a
/// `tool_reference` loads it, so it is not counted. Every site that sets
/// `ContextMeasure::tool_spec_tokens` measures through this, so the step-start
/// re-measure (#7499) and the reported value agree (#7546).
fn context_tool_spec_tokens(specs: &[HarnessToolSpec]) -> u64 {
    estimated_tool_specs_tokens(
        &specs
            .iter()
            .filter(|spec| spec.kind != HarnessToolSpecKind::Deferred)
            .cloned()
            .collect::<Vec<_>>(),
    )
}

/// Run one harness turn to completion.
pub async fn run_loop(
    provider: &dyn ModelPort,
    tools: Arc<dyn LoopTools>,
    params: LoopParams,
    event_tx: mpsc::Sender<StreamEvent>,
    cancel: CancellationToken,
    agent_mail_boundary: Option<Arc<dyn MailBoundary>>,
) -> Result<(), LoopFault> {
    let LoopParams {
        system_prompt,
        user_query,
        working_dir,
        model,
        reasoning_effort,
        max_iterations,
        step_budget_kind,
        token_limit,
        conversation_history,
        compact_budget,
        compaction,
        completion_gates,
        completion_gates_enabled,
        cache,
        session_tag,
    } = params;
    let cache = crate::cache_hygiene::CacheHygiene::of(cache);
    let session_tag = session_tag.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let _process_turn = tools.process_turn_guard().await;

    // Phase A: Initialize conversation history
    let mut history: Vec<ChatMessage> = Vec::new();
    let resumed = conversation_history.is_some();
    if let Some(prior) = conversation_history {
        history.extend(prior);
        // Ensure user message is appended if we're not just rotating with an empty query.
        if !user_query.trim().is_empty() {
            history.push(ChatMessage::user(&user_query));
        }
    } else {
        if !system_prompt.is_empty() {
            history.push(ChatMessage::system(&system_prompt));
        }
        history.push(ChatMessage::user(&user_query));
    }

    // Emit init event
    event_tx
        .send(StreamEvent {
            event_type: "system".into(),
            data: json!({
                "subtype": "init",
                "session_id": session_tag,
                "model": model,
                // #6179: the turn receipt names its step budget and launch kind.
                "max_iterations": max_iterations,
                "step_budget_kind": step_budget_kind.as_deref().unwrap_or("default"),
            }),
        })
        .await
        .map_err(|_| LoopFault::channel_closed())?;

    // #7512: the repository's instruction files: the launch chain joins the
    // system prompt; nested files are added on first touch below. The load is
    // reported once per session, on its first turn.
    let mut instructions =
        ProjectInstructions::start(tools.project_instructions(), &working_dir, &mut history);
    if let Some(event) = instructions.take_loaded_event("launch")
        && !resumed
    {
        event_tx
            .send(event)
            .await
            .map_err(|_| LoopFault::channel_closed())?;
    }

    let process_notices = tools.take_process_notices().await;
    append_process_notices(&event_tx, &mut history, &session_tag, process_notices).await?;

    let mut total_usage = TokenUsage::default();
    let mut hosted_tools_enabled = !provider.hosted_capabilities(&model).names.is_empty();
    // #6381: set by a hosted-tool fallback, taken by the step it restarts.
    let mut hosted_fallback_retry: Option<HostedFallbackRetry> = None;
    // Cumulative full-prompt tokens across all model calls in this run.
    // Anthropic: prompt_tokens (uncached) + cache_creation + cache_read.
    // OpenAI-compatible: prompt_tokens (already includes cached).
    // Emitted as "prompt_tokens_total" for the monitor.
    let mut cumulative_prompt_tokens: u64 = 0;
    tools.set_context_usage(0, token_limit);
    let static_triggers = ContextTriggers::new(&compaction, token_limit, compact_budget, 0);
    tools.set_context_triggers(&static_triggers);
    // #3166: what the compaction trigger measures besides message text: the
    // provider's own count of its last prompt, and the tool specs.
    let mut context_measure = ContextMeasure {
        tool_spec_tokens: if provider.supports_native_tools() {
            context_tool_spec_tokens(&tools.specs())
        } else {
            0
        },
        ..ContextMeasure::default()
    };

    // #1039: why the turn ended without a normal final reply, so the stream
    // never shows a bare `Completed` with no assistant output.
    let mut limit_stop: Option<HarnessLimitStop> = None;
    let mut replied = false;
    // #1061: an empty final response cut off by the output limit gets one
    // automatic retry inside the same turn. The retry re-runs the current
    // iteration, so it is granted one extra loop step.
    let mut final_answer_retry_spent = false;
    let mut final_answer_retry_pending = false;
    // #4028: a length stop with no tool call discards the turn and re-requests
    // the step (this counts as an ordinary iteration) with a larger output cap
    // and a lower reasoning effort.
    let mut length_act_retries = 0_u32;
    let mut length_act_retry_pending = false;
    let profile_output_caps = provider.output_token_caps();
    let recovery_cap = match (tools.recovery_max_output_tokens(), profile_output_caps) {
        (Some(knob), _) => u64::from(knob),
        (None, Some((_, recovery))) => u64::from(recovery),
        (None, None) => recovery_call_output_cap(None),
    };
    let final_answer_cap = profile_output_caps
        .map_or(FINAL_ANSWER_RETRY_MAX_TOKENS, |(_, recovery)| {
            u64::from(recovery)
        });
    let mut gate_retry_pending = false;
    let mut completion_gate_attempts = 0_u32;
    let mut last_completion_gate_failure: Option<CompletionGateFailure> = None;
    let completion_gates = completion_gates.filter(|gates| !gates.is_empty());
    let gate_iteration_budget = completion_gates.as_ref().map_or(0, |gates| {
        gates
            .max_attempts
            .saturating_mul(COMPLETION_GATES_GATE_TURN_BUDGET)
    });
    let mut ordinary_iterations = 0_u32;
    // #4436: an Issue-bound session whose brief requires a handoff never ends a
    // turn silently without one. A final reply with no successful handoff (and no
    // armed wake) this turn gets one bounded reminder step that offers only the
    // handoff and wake tools; if that step publishes nothing the turn settles
    // `handoff_missing`. A turn that published is unchanged.
    let handoff_gate = tools.requires_issue_handoff()
        && provider.supports_native_tools()
        && tools
            .specs()
            .iter()
            .any(|spec| !spec.kind.is_hosted() && spec.name == ISSUE_HANDOFF_TOOL);
    let mut handoff_published = false;
    let mut wake_armed = false;
    let mut handoff_reminder_spent = false;
    let mut handoff_reminder_pending = false;
    // The final reply the reminder step held back; it is the turn's reply when
    // the reminder step publishes.
    let mut handoff_held_reply: Option<ChatResponse> = None;
    // #2257: failures of one call repeat across the model's steps in a turn,
    // and ids made for calls the provider left unnamed stay unique in the run.
    let mut repeat_failures = RepeatFailureTracker::default();
    let mut synthesized_call_ids = 0_u64;
    // #6237/#6243: a turn must not compact on every step, whether its summaries
    // are denied (truncation) or succeed (a paid summary per step).
    let mut compaction_livelock = CompactionLivelockDetector::default();
    // #6412: the livelock stop held while its handoff step runs.
    let mut livelock_stop: Option<HarnessLimitStop> = None;
    let mut used_call_ids: HashSet<String> = history
        .iter()
        .flat_map(|message| message.tool_calls.iter().map(|call| call.id.clone()))
        .collect();

    // #1250: the last provider diagnostic written this turn; an identical
    // failure repeats it only in the health row, not as another System row.
    let mut last_provider_diagnostic: Option<String> = None;

    // #7504: the previous request's front, so each call records its change;
    // #7529: the first compares against the session's previous turn.
    let mut front_tracker = crate::front::FrontTracker::resuming(tools.previous_front());

    // #7487: the reset mode's recap step and its outcome; a recap step adds
    // one loop step, never an ordinary iteration.
    let mut reset_state = crate::compaction_reset::ResetState::default();
    // #7960: the rewrite the next call follows, and the previous call cache share.
    let mut rewrite_pending: Option<&'static str> = None;
    let mut previous_cache_permille: Option<u64> = None;
    // #7515: opt-in; a reset archives what it drops only when the tools offer
    // `recall` over an archive.
    let recall_archive = tools.recall_archive();
    let mut step_bound = max_iterations
        .saturating_add(2)
        .saturating_add(gate_iteration_budget)
        .saturating_add(u32::from(handoff_gate));
    let mut steps = 0_u32;

    // Phase B: Enter tool-call loop
    'turns: loop {
        if steps >= step_bound {
            break;
        }
        steps += 1;
        let iteration = ordinary_iterations;
        let final_answer_retry_turn = std::mem::take(&mut final_answer_retry_pending);
        let gate_retry_turn = std::mem::take(&mut gate_retry_pending);
        let length_act_retry_turn = std::mem::take(&mut length_act_retry_pending);
        let handoff_reminder_turn = std::mem::take(&mut handoff_reminder_pending);
        if iteration >= max_iterations
            && !gate_retry_turn
            && !final_answer_retry_turn
            && !handoff_reminder_turn
        {
            break;
        }
        if !final_answer_retry_turn && !gate_retry_turn && !handoff_reminder_turn {
            ordinary_iterations = ordinary_iterations.saturating_add(1);
        }
        // 1. Check cancellation (synchronous poll)
        if cancel.is_cancelled() {
            tracing::info!("Agent loop cancelled at iteration {iteration}");
            provider.fail_pending("interrupted").await?;
            break;
        }

        // Fresh cache for each turn (dedup cache)
        let mut seen_tool_calls: HashMap<u64, (String, bool)> = HashMap::new();
        let compaction_focus = tools.take_compaction_focus().await;

        // #7499: measure the tool list the next request carries, so a schema a
        // search revealed on the last step counts before the threshold applies.
        if provider.supports_native_tools() {
            context_measure.tool_spec_tokens = context_tool_spec_tokens(&next_tool_specs(
                provider,
                tools.as_ref(),
                &model,
                hosted_tools_enabled,
                &static_triggers,
            ));
        }
        // #7960: the batched eviction pass runs ahead of Tier 1 and the reset recap.
        if !final_answer_retry_turn
            && !gate_retry_turn
            && !length_act_retry_turn
            && !handoff_reminder_turn
            && livelock_stop.is_none()
            && compaction_focus.is_none()
            && let Some(report) = crate::eviction::evict_tool_results(
                &mut history,
                &compaction,
                token_limit,
                compact_budget,
                &context_measure,
            )
        {
            context_measure.forget_report();
            rewrite_pending = Some("eviction");
            send_eviction(&event_tx, &report).await?;
        }
        // #7487: on a plain step whose conversation reached the reset
        // threshold, this step is the recap step instead of a compaction.
        let reset_recap = (!final_answer_retry_turn
            && !gate_retry_turn
            && !length_act_retry_turn
            && !handoff_reminder_turn
            && livelock_stop.is_none()
            && compaction_focus.is_none())
        .then(|| reset_state.due(&compaction, &history, &context_measure))
        .flatten();
        let reset_ledger = reset_recap
            .as_ref()
            .and_then(|_| tools.plan_ledger())
            .filter(|ledger| !ledger.is_empty());
        // 2. Auto-compaction check; the #6412 handoff step after a livelock
        // runs on the kept context as it is. A recap step's compaction is
        // recorded here, on the step after it.
        let compacted = if let Some(record) = reset_state.record.take() {
            Some(record)
        } else if livelock_stop.is_some() || reset_recap.is_some() {
            None
        } else {
            let before = recall_archive.as_ref().map(|_| history.clone());
            let mut record = auto_compact_with_policy(
                &mut history,
                provider,
                &model,
                token_limit,
                compact_budget,
                compaction_focus.as_deref(),
                &context_measure,
                &compaction,
                &cancel,
            )
            .await
            .map_err(|error| {
                LoopFault::process(format!("Harness auto-compaction failed: {error}"))
            })?;
            if let (Some(archive), Some(before), Some(record)) =
                (&recall_archive, &before, record.as_mut())
            {
                crate::recall::archive_compaction(archive, before, &mut history, record);
            }
            record
        };
        // #796: persist the compaction boundary so a continued session
        // rebuilds summary plus kept tail, not the full raw transcript.
        if let Some(mut record) = compacted {
            // #7512: instruction files the reset dropped ride on its summary.
            instructions.reinstate(&mut history, &mut record);
            // The reported count described the history just rewritten; the
            // ratio learned from it stays, so the check below re-measures the
            // rewritten history in the provider's units (#6246).
            context_measure.forget_report();
            rewrite_pending = Some("compaction");
            send_compaction(&event_tx, &record).await?;
            let under_trigger = crate::compaction_reset::under_trigger(
                &compaction,
                &record,
                &history,
                &context_measure,
                token_limit,
                compact_budget,
            );
            if let Some(count) = compaction_livelock.note_compaction(under_trigger) {
                let stop = HarnessLimitStop::CompactionLivelock {
                    fallback: record.fallback.clone(),
                    count,
                };
                // #6412: an Issue-bound turn that has published nothing gets
                // the one bounded #4436 handoff step before the stop, so it
                // never ends silently.
                if handoff_gate && !handoff_published && !wake_armed && !handoff_reminder_spent {
                    handoff_reminder_spent = true;
                    history.push(ChatMessage::user(rsi_common::daemon_message::wrap(
                        "handoff-gate",
                        &livelock_handoff_prompt(&wrap_up_tools(tools.as_ref())),
                    )));
                    send_handoff_gate(&event_tx, &session_tag, "reminded").await?;
                    livelock_stop = Some(stop);
                    handoff_reminder_pending = true;
                    continue 'turns;
                }
                limit_stop = Some(stop);
                break;
            }
        }
        if cancel.is_cancelled() {
            tracing::info!("Agent loop cancelled after compaction at iteration {iteration}");
            provider.fail_pending("interrupted").await?;
            break;
        }
        // #7487: the recap step asks for the handoff recap inside the live
        // conversation. It is not an ordinary iteration: the step after it
        // runs this iteration again on the reset history.
        if let Some(trigger) = reset_recap
            && let Some(reset) = compaction.reset.as_ref()
        {
            ordinary_iterations = ordinary_iterations.saturating_sub(1);
            step_bound = step_bound.saturating_add(1);
            let mut prompt = crate::compaction_reset::recap_prompt(
                reset,
                trigger,
                reset.recap_tokens(compaction.summary_tokens),
                &history,
            );
            // #7515: with a recall archive the recap may point instead of copy.
            if recall_archive.is_some() {
                prompt.push_str(crate::recall::RECAP_PROMPT_NOTE);
            }
            if let Some(ledger) = &reset_ledger {
                prompt.push_str(&crate::ledger::recap_prompt_note(ledger));
            }
            history.push(ChatMessage::user(prompt));
        }

        // #1039: the last permitted iteration is a tool-less wrap-up so a
        // turn that used its whole budget still ends with a final message.
        let wrap_up_turn = max_iterations > 1
            && iteration + 1 == max_iterations
            && !final_answer_retry_turn
            && !handoff_reminder_turn
            && reset_recap.is_none();
        // #6147: a session that has the handoff and wake tools keeps only those on
        // the wrap-up step, so a worker at the cap can still leave a resumable
        // record. A session without them keeps the tool-less step. The #4436
        // handoff reminder step is bounded the same way.
        let wrap_up_tool_names: Vec<String> =
            if (wrap_up_turn || handoff_reminder_turn) && provider.supports_native_tools() {
                wrap_up_tools(tools.as_ref())
            } else {
                Vec::new()
            };
        if wrap_up_turn {
            history.push(ChatMessage::user(if wrap_up_tool_names.is_empty() {
                ITERATION_LIMIT_WRAP_UP_PROMPT.to_string()
            } else {
                bounded_wrap_up_prompt(&wrap_up_tool_names)
            }));
        }

        // 3. Build ChatRequest
        let repair = normalize_history_report(&mut history);
        if repair.total() != 0 {
            // #1246: name each repaired message (bounded) in the log and event.
            tracing::warn!(
                synthesized = repair.counts.synthesized,
                dropped = repair.counts.dropped,
                repairs = %repair.summary(),
                "repaired conversation history before the provider request"
            );
            event_tx
                .send(StreamEvent {
                    event_type: "history_repaired".into(),
                    data: repair.event_data(),
                })
                .await
                .map_err(|_| LoopFault::channel_closed())?;
        }
        let mut tool_specs = next_tool_specs(
            provider,
            tools.as_ref(),
            &model,
            hosted_tools_enabled,
            &static_triggers,
        );
        context_measure.tool_spec_tokens = context_tool_spec_tokens(&tool_specs);
        // The wrap-up and final-answer turns must not call tools. A route that
        // accepts `tool_choice: "none"` keeps `tools` and says so (#2253), so
        // the history's earlier `tool_calls` stay well formed for it; any
        // other route gets no tools, as before. A bounded wrap-up (#6147) offers
        // only its handoff and wake tools. #7510: under cache hygiene a route
        // with native tools keeps the whole list and tool choice instead, and
        // the loop refuses the calls the step does not allow (below).
        let keep_front = cache.keeps_tools(provider.supports_native_tools());
        let refuse_every_tool = keep_front
            && wrap_up_tool_names.is_empty()
            && (wrap_up_turn || final_answer_retry_turn);
        let keep_effort = cache.retry_keeps_effort(&model);
        let mut tool_choice_none = false;
        if keep_front {
            // The front stays as the previous step sent it.
        } else if !wrap_up_tool_names.is_empty() {
            tool_specs
                .retain(|spec| !spec.kind.is_hosted() && wrap_up_tool_names.contains(&spec.name));
        } else if wrap_up_turn || final_answer_retry_turn {
            if provider.accepts_tool_choice_none() && !tool_specs.is_empty() {
                tool_choice_none = true;
            } else {
                tool_specs.clear();
            }
        }
        let mut step_output_cap = profile_output_caps.map_or_else(
            || call_output_token_cap(provider),
            |(normal, _)| u64::from(normal),
        );
        if !tool_specs.is_empty()
            && !tool_choice_none
            && !refuse_every_tool
            && reset_recap.is_none()
            && profile_output_caps.is_none()
        {
            step_output_cap =
                tool_step_output_token_cap(step_output_cap, &provider.provider_name(), &model);
        }
        let recap_cap = reset_recap
            .and_then(|_| crate::compaction_reset::recap_max_tokens(&compaction, &model));
        let request_max_tokens = |history: &[ChatMessage]| {
            let max_tokens = request_max_tokens_with_caps(
                history,
                token_limit,
                step_output_cap,
                final_answer_retry_turn.then_some(final_answer_cap),
                length_act_retry_turn.then_some(recovery_cap),
            );
            recap_cap.map_or(max_tokens, |cap| max_tokens.min(u64::from(cap))) as u32
        };
        let mut request = ChatRequest {
            messages: history.clone(),
            model: model.clone(),
            temperature: None,
            max_tokens: Some(request_max_tokens(&history)),
            tools: tool_specs,
            stream: provider.supports_streaming(),
            reasoning_effort: if final_answer_retry_turn && !keep_effort {
                Some(FINAL_ANSWER_RETRY_EFFORT.to_string())
            } else if length_act_retry_turn && !keep_effort {
                Some(lowered_effort(reasoning_effort.as_deref()))
            } else {
                reasoning_effort.clone()
            },
            context_editing: tools.context_editing_enabled(),
            tool_choice_none,
            reasoning_max_tokens: None,
            provider_order: None,
            cache: RequestCache {
                one_off_tail: reset_recap.is_some(),
                ..cache.request_cache(&model, &history)
            },
        };

        // 4. Call provider (streaming or blocking)
        let fingerprint_hint = format!(
            "{}:{}:{}:{}",
            request.model,
            request.messages.len(),
            request.max_tokens.unwrap_or_default(),
            request
                .messages
                .last()
                .map(|message| message.content.as_str())
                .unwrap_or_default()
        );
        let mut retry_budget = retry::RetryBudget::default();
        // #6381: a step restarted by a hosted-tool fallback retries the
        // request the provider rejected; any other step starts fresh.
        let fallback_retry = hosted_fallback_retry.take();
        let fallback_restart = fallback_retry.is_some();
        let front_cause = if std::mem::take(&mut reset_state.front_reset) {
            crate::front::FrontCause::Reset
        } else {
            crate::front::FrontCause::of_step(
                final_answer_retry_turn,
                wrap_up_turn || handoff_reminder_turn,
                length_act_retry_turn,
                fallback_restart,
            )
        };
        let (mut prior_invocation_id, mut last_retry_error, mut last_retry_message) =
            match fallback_retry {
                Some(retry) => (retry.invocation_id, Some(retry.error), retry.message),
                None => (None, None, None),
            };
        // #6242: the backoff of a decided retry, waited after the retry is
        // admitted (see below), never between the failure and its admission.
        let mut pending_retry_delay: Option<std::time::Duration> = None;
        let mut claimed_mail: Option<Box<dyn MailDelivery>> = None;
        // #3164: a `context_length_exceeded` costs one compaction and one
        // retry of this step; a second overflow surfaces as the typed error.
        let mut context_retry_spent = false;
        // #6250: the overflow that the next admitted retry must compact for
        // first. Like a backoff (#6242), the compaction runs after the retry
        // is admitted, so the failed request's in-turn retry row exists for
        // the whole compaction call and the #6152 review hold sees the turn.
        let mut pending_overflow: Option<LoopFault> = None;
        let (response, mut admitted) = loop {
            let overflow_suffix = if context_retry_spent {
                ":context_retry"
            } else {
                ""
            };
            let admission = provider
                .admit_primary(
                    &format!(
                        "turn:{iteration}:attempt:{}{overflow_suffix}",
                        retry_budget.attempts()
                    ),
                    &format!(
                        "{fingerprint_hint}:attempt:{}{overflow_suffix}",
                        retry_budget.attempts()
                    ),
                    prior_invocation_id,
                )
                .await;
            let mut admitted = match admission {
                Ok(call) => call,
                Err(fault)
                    if (retry_budget.attempts() > 0 || context_retry_spent || fallback_restart)
                        && !fault
                            .policy_denied_reason()
                            .is_some_and(|r| r.starts_with("ticket_budget_"))
                        && fault.policy_denied_reason().is_some() =>
                {
                    let reason = fault.policy_denied_reason().unwrap_or_default().to_owned();
                    let Some(error) = last_retry_error else {
                        return Err(fault);
                    };
                    tracing::info!(%reason, "model retry policy refused another Harness attempt");
                    // #6225: the message names the limit that refused it.
                    let refusal = retry::admission_refusal_message(
                        &reason,
                        provider.model_is_priced(&model) == Some(false),
                    );
                    tracing::warn!("{refusal}");
                    event_tx
                        .send(StreamEvent {
                            event_type: "system".into(),
                            data: json!({"message": refusal, "session_id": session_tag}),
                        })
                        .await
                        .map_err(|_| LoopFault::channel_closed())?;
                    event_tx
                        .send(StreamEvent {
                            event_type: "provider_error".into(),
                            data: json!({
                                "class": error.class, "http_status": error.http_status,
                                "retry_after_ms": error.retry_after_ms,
                                "detail_code": error.safe_detail_code(), "session_id": session_tag,
                                "error_type": error.error_type, "reason": error.reason(),
                                "provider_message": last_retry_message,
                            }),
                        })
                        .await
                        .map_err(|_| LoopFault::channel_closed())?;
                    return Err(LoopFault::provider(error)
                        .with_provider_message(last_retry_message.as_deref()));
                }
                Err(fault) => return Err(fault),
            };
            // #6242: a retry is admitted BEFORE its backoff, so for the whole
            // delay the store holds the live turn's pending retry (a running
            // `retry_of` row) instead of only the failed request. A reviewer
            // waiting to retry is therefore not taken for a turn that ended. A
            // cancel during the wait settles that admission, so no running row
            // outlives the turn.
            if let Some(delay) = pending_retry_delay.take()
                && !retry::wait(delay, &cancel).await
            {
                admitted.fail("interrupted").await?;
                break 'turns;
            }
            if let Some(overflow) = pending_overflow.take() {
                let before = recall_archive.as_ref().map(|_| history.clone());
                let compacted = compact_after_overflow(
                    &mut history,
                    provider,
                    &model,
                    token_limit,
                    compact_budget,
                    &cancel,
                )
                .await;
                let record = match compacted {
                    Ok(record) => record,
                    Err(error) => {
                        admitted.fail("overflow_compaction_failed").await?;
                        return Err(LoopFault::process(format!(
                            "Harness overflow compaction failed: {error}"
                        )));
                    }
                };
                if cancel.is_cancelled() {
                    admitted.fail("interrupted").await?;
                    break 'turns;
                }
                let Some(mut record) = record else {
                    // Nothing could be removed, so the retry would only
                    // overflow again: it is settled unsent and the overflow
                    // surfaces as the typed error, as before.
                    admitted.fail("overflow_not_compacted").await?;
                    tracing::error!(error = %overflow, iteration, "LLM call failed");
                    if let Some(error) = overflow.provider_error() {
                        event_tx
                            .send(StreamEvent {
                                event_type: "provider_error".into(),
                                data: json!({
                                    "class": error.class,
                                    "http_status": error.http_status,
                                    "retry_after_ms": error.retry_after_ms,
                                    "detail_code": error.safe_detail_code(),
                                    "error_type": error.error_type,
                                    "reason": error.reason(),
                                    "session_id": session_tag,
                                    "provider_message": overflow.provider_message(),
                                }),
                            })
                            .await
                            .map_err(|_| LoopFault::channel_closed())?;
                    }
                    return Err(overflow);
                };
                context_measure.forget_report();
                tracing::warn!(
                    iteration,
                    messages_before = record.messages_before,
                    "provider reported context overflow; compacted and retrying the step once"
                );
                if let (Some(archive), Some(before)) = (&recall_archive, &before) {
                    crate::recall::archive_compaction(archive, before, &mut history, &mut record);
                }
                instructions.reinstate(&mut history, &mut record);
                send_compaction(&event_tx, &record).await?;
                normalize_history(&mut history);
                request.messages = history.clone();
                request.max_tokens = Some(request_max_tokens(&history));
            }
            let model_invocation_id = admitted.invocation_id();
            if iteration > 0 && claimed_mail.is_none() && reset_recap.is_none() {
                if let (Some(boundary), Some(model_invocation_id)) =
                    (&agent_mail_boundary, model_invocation_id)
                {
                    match boundary.claim(model_invocation_id).await {
                        Ok(Some(mut mail)) => {
                            mail.append(&mut history, &mut request);
                            claimed_mail = Some(mail);
                        }
                        Ok(None) => {}
                        Err(error) => tracing::warn!(
                            target: "agent_coordination",
                            session_id = %session_tag,
                            error = %error,
                            "Harness mid-turn mail claim failed; the message stays queued"
                        ),
                    }
                }
            }
            if cancel.is_cancelled() {
                if let Some(mut mail) = claimed_mail.take() {
                    mail.undo_append(&mut history, &mut request);
                    mail.record_rejected("agent_message_cancelled_before_dispatch")
                        .await;
                }
                provider.fail_pending("interrupted").await?;
                break 'turns;
            }
            admitted
                .record_telemetry(&CallTelemetry::Front(
                    front_tracker.observe(&request, front_cause),
                ))
                .await;
            let emitted_chunk = Arc::new(AtomicBool::new(false));

            let response = if provider.supports_streaming() {
                let (chunk_tx, mut chunk_rx) = mpsc::channel::<StreamChunk>(64);
                let event_tx_clone = event_tx.clone();
                let tag = session_tag.clone();
                let emitted = Arc::clone(&emitted_chunk);

                let mut forward_task = tokio::spawn(async move {
                    while let Some(chunk) = chunk_rx.recv().await {
                        emitted.store(true, Ordering::Release);
                        if chunk.warning.is_some() {
                            let warning = crate::sse::PROVIDER_WARNING;
                            let _ = event_tx_clone
                                .send(StreamEvent {
                                    event_type: "system".into(),
                                    data: json!({
                                        "subtype": "provider_warning",
                                        "session_id": tag,
                                        "content": format!("[provider warning] {warning}"),
                                        "warning": warning,
                                    }),
                                })
                                .await;
                        }
                        if !chunk.delta_text.is_empty() {
                            let _ = event_tx_clone
                                .send(StreamEvent {
                                    event_type: "content_block_delta".into(),
                                    data: json!({
                                        "session_id": tag,
                                        "delta": { "type": "text_delta", "text": chunk.delta_text },
                                    }),
                                })
                                .await;
                        }
                    }
                });

                tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        forward_task.abort();
                        let _ = forward_task.await;
                        if let Some(mut mail) = claimed_mail.take() {
                            mail.record_effect_possible().await;
                        }
                        admitted.fail("interrupted").await?;
                        break 'turns;
                    }
                    result = admitted.stream_chat(&request, chunk_tx, &cancel) => {
                        // The provider has dropped its sender, so the forwarder
                        // ends once it has relayed what is queued. Let it, so a
                        // provider warning is never lost to the abort (#2253);
                        // a stuck consumer is cut off after a short bound.
                        if tokio::time::timeout(FORWARD_DRAIN_TIMEOUT, &mut forward_task)
                            .await
                            .is_err()
                        {
                            forward_task.abort();
                            let _ = forward_task.await;
                        }
                        result
                    }
                }
            } else {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        if let Some(mut mail) = claimed_mail.take() {
                            mail.record_effect_possible().await;
                        }
                        admitted.fail("interrupted").await?;
                        break 'turns;
                    }
                    result = admitted.chat(&request) => result,
                }
            };
            if let Some(mut mail) = claimed_mail.take() {
                mail.record_effect_possible().await;
            }

            let response = match response {
                Err(fault) if fault.stream_fallback_reason().is_some() => {
                    let reason = fault
                        .stream_fallback_reason()
                        .unwrap_or_default()
                        .to_owned();
                    let failed_stream_invocation_id = admitted.invocation_id();
                    admitted.fail("stream_fallback_required").await?;
                    tracing::warn!(
                        %reason,
                        iteration,
                        "streaming attempt failed; requesting separately admitted blocking fallback"
                    );
                    if cancel.is_cancelled() {
                        break 'turns;
                    }

                    admitted = provider
                        .admit_primary(
                            &format!("turn:{iteration}:blocking_fallback"),
                            &format!("{fingerprint_hint}:blocking_fallback"),
                            failed_stream_invocation_id,
                        )
                        .await?;

                    let mut fallback_request = request.clone();
                    fallback_request.stream = false;
                    admitted
                        .record_telemetry(&CallTelemetry::Front(
                            front_tracker.observe(&fallback_request, front_cause),
                        ))
                        .await;
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => {
                            admitted.fail("interrupted").await?;
                            break 'turns;
                        }
                        result = admitted.chat(&fallback_request) => result,
                    }
                }
                other => other,
            };

            // 5. On provider error: retry logic
            match response {
                Ok(r) => {
                    last_provider_diagnostic = None;
                    break (r, admitted);
                }
                Err(e) => {
                    let failed_invocation_id = admitted.invocation_id();
                    let provider_error = e.provider_error().cloned();
                    let provider_message = e.provider_message().map(str::to_owned);
                    admitted
                        .fail(
                            provider_error
                                .as_ref()
                                .map_or("provider_call_failed", ProviderError::safe_detail_code),
                        )
                        .await?;
                    if let Some(error) = provider_error.as_ref() {
                        // The health observer's provider_error row only shows
                        // class/status. Persist the safe diagnostic as its own
                        // System row; #1250: an identical diagnostic repeated by
                        // retries within one turn is written once.
                        tracing::warn!(http_status = error.http_status.unwrap_or_default(), reason = %error.reason(), "Harness provider failure");
                        let diagnostic = error.reason();
                        if last_provider_diagnostic.as_deref() != Some(diagnostic.as_str()) {
                            event_tx
                                .send(StreamEvent {
                                    event_type: "system".into(),
                                    data: json!({
                                        "subtype": "provider_diagnostic",
                                        "content": diagnostic,
                                        "session_id": session_tag,
                                    }),
                                })
                                .await
                                .map_err(|_| LoopFault::channel_closed())?;
                            last_provider_diagnostic = Some(diagnostic);
                        }
                    }
                    if let Some(error) = provider_error
                        .as_ref()
                        .filter(|error| error.class == ProviderErrorClass::ContextTooLong)
                        && !context_retry_spent
                        && !cancel.is_cancelled()
                    {
                        // #6250: admit the retry first (top of this loop),
                        // then compact and send it, mirroring #6242: a refresh
                        // during the compaction call sees the failed request's
                        // in-turn retry, not a failed root that ended the turn.
                        context_retry_spent = true;
                        prior_invocation_id = failed_invocation_id;
                        last_retry_error = Some(error.clone());
                        last_retry_message = provider_message.clone();
                        pending_overflow = Some(e);
                        continue;
                    }
                    let hosted_fallback = provider_error
                        .as_ref()
                        .and_then(|error| hosted_fallback::decide(error, &request.tools));
                    // #7638: a rejected recap step restarts, so its prompt leaves the history first.
                    if hosted_fallback.is_some() && reset_recap.is_some() {
                        history.pop_if(|message| crate::compaction_reset::is_recap_prompt(message));
                    }
                    if let Some(HostedFallback::DropTools { rejected }) = &hosted_fallback {
                        // #5975: the Messages API refuses a client tool_result
                        // for a server_tool_use, so nothing enters the
                        // transcript; the operator sees a fixed-text warning.
                        tracing::warn!(
                            iteration,
                            rejected = %rejected.join(","),
                            "provider rejected the hosted tools; retrying without them"
                        );
                        let warning = hosted_fallback::drop_warning(rejected);
                        event_tx
                            .send(StreamEvent {
                                event_type: "system".into(),
                                data: json!({
                                    "subtype": "provider_warning",
                                    "session_id": session_tag,
                                    "content": format!("[provider warning] {warning}"),
                                    "warning": warning,
                                }),
                            })
                            .await
                            .map_err(|_| LoopFault::channel_closed())?;
                        hosted_tools_enabled = false;
                        hosted_fallback_retry = provider_error.map(|error| HostedFallbackRetry {
                            invocation_id: failed_invocation_id,
                            error,
                            message: provider_message,
                        });
                        continue 'turns;
                    }
                    if let Some(HostedFallback::RecordFailedCall { name }) = hosted_fallback {
                        let failed_call = ToolCall {
                            id: format!("hosted-{name}-failed"),
                            name: name.clone(),
                            arguments: "{}".to_string(),
                            hosted: true,
                            hosted_result: None,
                        };
                        let mut assistant = ChatMessage::assistant("");
                        assistant.tool_calls.push(failed_call.clone());
                        history.push(assistant);
                        history.push(ChatMessage::tool_error_result(
                            &failed_call.id,
                            format!("Error: hosted tool {name} was rejected by the provider"),
                        ));
                        event_tx
                            .send(StreamEvent {
                                event_type: "tool_use".into(),
                                data: json!({
                                    "session_id": session_tag,
                                    "name": failed_call.name,
                                    "input": {},
                                    "id": failed_call.id,
                                }),
                            })
                            .await
                            .map_err(|_| LoopFault::channel_closed())?;
                        event_tx
                            .send(StreamEvent {
                                event_type: "tool_result".into(),
                                data: json!({
                                    "session_id": session_tag,
                                    "content": format!("Error: hosted tool {name} was rejected by the provider"),
                                    "name": failed_call.name,
                                    "tool_use_id": failed_call.id,
                                    "is_error": true,
                                    "metadata": serde_json::Value::Null,
                                }),
                            })
                            .await
                            .map_err(|_| LoopFault::channel_closed())?;
                        hosted_tools_enabled = false;
                        hosted_fallback_retry = provider_error.map(|error| HostedFallbackRetry {
                            invocation_id: failed_invocation_id,
                            error,
                            message: provider_message,
                        });
                        continue 'turns;
                    }
                    // A failure before any output retries inside the time
                    // budget; one after output was forwarded restarts the step
                    // from the same pre-call history (#3163).
                    let mid_stream = emitted_chunk.load(Ordering::Acquire);
                    // #6333: a server-side outage that spent those budgets
                    // keeps waiting inside a bounded outage window instead.
                    let retry_decision = provider_error.as_ref().and_then(|error| {
                        retry_budget
                            .next_delay(error, mid_stream)
                            .map(|delay| (delay, false))
                            .or_else(|| retry_budget.outage_delay(error).map(|delay| (delay, true)))
                    });
                    if let Some(error) = provider_error.as_ref()
                        && let Some((delay, outage)) = retry_decision
                    {
                        if mid_stream {
                            // The partial output is dropped: nothing of it
                            // enters `history`, and consumers are told to
                            // discard what they already saw.
                            event_tx
                                .send(StreamEvent {
                                    event_type: STREAM_SUPERSEDED_STREAM_EVENT.into(),
                                    data: json!({
                                        "session_id": session_tag,
                                        "class": error.class,
                                        "detail_code": error.safe_detail_code(),
                                        "http_status": error.http_status,
                                        "error_type": error.error_type,
                                        "reason": error.reason(),
                                        "retry": retry_budget.attempts() + 1,
                                        "max_stream_retries": retry::MAX_STREAM_RETRIES,
                                    }),
                                })
                                .await
                                .map_err(|_| LoopFault::channel_closed())?;
                        }
                        if cancel.is_cancelled() {
                            break 'turns;
                        }
                        if outage {
                            // #6333: each outage wait is recorded, and taken
                            // BEFORE the retry is admitted so no model-call row
                            // stays running for minutes (#6250). The wait is
                            // bounded by `OUTAGE_WINDOW` and by the session's
                            // cancel; the same request is then re-sent.
                            // #6345: the window opens only after the step
                            // admitted a per-request retry (`outage_delay`),
                            // so the failed request's in-turn retry row keeps
                            // the #6152 review hold live through this wait.
                            let message = format!(
                                "[harness] provider outage ({}): waiting {} s before retry {} ({} of {} s outage window used)",
                                error.safe_detail_code(),
                                delay.as_secs(),
                                retry_budget.attempts() + 1,
                                retry_budget.outage_waited().as_secs(),
                                retry::OUTAGE_WINDOW.as_secs(),
                            );
                            tracing::warn!("{message}");
                            event_tx
                                .send(StreamEvent {
                                    event_type: "system".into(),
                                    data: json!({"message": message, "session_id": session_tag}),
                                })
                                .await
                                .map_err(|_| LoopFault::channel_closed())?;
                            retry_budget.record_outage(delay);
                            if !retry::wait(delay, &cancel).await {
                                break 'turns;
                            }
                        } else {
                            // #6242: the delay is waited once the retry is
                            // admitted, at the top of this loop.
                            retry_budget.record(delay, mid_stream);
                            pending_retry_delay = Some(delay);
                        }
                        prior_invocation_id = failed_invocation_id;
                        last_retry_error = Some(error.clone());
                        last_retry_message = provider_message.clone();
                        continue;
                    }
                    // #6225: a retryable failure this request's budget no
                    // longer retries says which bound stopped it.
                    if let Some(spent) = provider_error
                        .as_ref()
                        .and_then(|error| retry_budget.spent_message(error, mid_stream))
                    {
                        tracing::warn!("{spent}");
                        event_tx
                            .send(StreamEvent {
                                event_type: "system".into(),
                                data: json!({"message": spent, "session_id": session_tag}),
                            })
                            .await
                            .map_err(|_| LoopFault::channel_closed())?;
                    }
                    // #6333: a server-side error that survived every retry of
                    // this one request is persistent for that request (the
                    // provider's or its content's). Record which request: model,
                    // attempts, size and digests, never content.
                    let persistent_failure = provider_error
                        .as_ref()
                        .filter(|error| {
                            matches!(
                                error.class,
                                crate::errors::ProviderErrorClass::Transient
                                    | crate::errors::ProviderErrorClass::Overloaded
                            ) && retry_budget.attempts() > 0
                        })
                        .map(|error| {
                            let fp = retry::request_fingerprint(&request.messages);
                            json!({
                                "detail_code": error.safe_detail_code(),
                                "model": request.model,
                                "attempts": retry_budget.attempts() + 1,
                                "outage_waited_secs": retry_budget.outage_waited().as_secs(),
                                "request_messages": fp.messages,
                                "request_bytes": fp.bytes,
                                "request_digest": fp.digest,
                                "first_user_prompt_bytes": fp.first_user_bytes,
                                "first_user_prompt_digest": fp.first_user_digest,
                                "tools": request.tools.len(),
                            })
                        });
                    if let Some(persistent) = &persistent_failure {
                        let message = format!(
                            "[harness] request persistently failing: {} on {} after {} attempts (request {} bytes in {} messages, digest {}; first prompt {} bytes, digest {})",
                            persistent["detail_code"].as_str().unwrap_or_default(),
                            request.model,
                            persistent["attempts"],
                            persistent["request_bytes"],
                            persistent["request_messages"],
                            persistent["request_digest"].as_str().unwrap_or_default(),
                            persistent["first_user_prompt_bytes"],
                            persistent["first_user_prompt_digest"]
                                .as_str()
                                .unwrap_or_default(),
                        );
                        tracing::warn!("{message}");
                        event_tx
                            .send(StreamEvent {
                                event_type: "system".into(),
                                data: json!({"message": message, "session_id": session_tag}),
                            })
                            .await
                            .map_err(|_| LoopFault::channel_closed())?;
                    }
                    tracing::error!(error = %e, iteration, "LLM call failed");

                    event_tx
                        .send(StreamEvent {
                            event_type: if provider_error.is_some() {
                                "provider_error"
                            } else {
                                "system"
                            }
                            .into(),
                            data: provider_error.map_or_else(
                                || {
                                    json!({
                                        "subtype": "error",
                                        "error": e.to_string(),
                                        "session_id": session_tag,
                                    })
                                },
                                |error| {
                                    let mut data = json!({
                                        "class": error.class,
                                        "http_status": error.http_status,
                                        "retry_after_ms": error.retry_after_ms,
                                        "detail_code": error.safe_detail_code(),
                                        "error_type": error.error_type,
                                        "reason": error.reason(),
                                        "session_id": session_tag,
                                        "provider_message": provider_message,
                                    });
                                    if let Some(persistent) = persistent_failure {
                                        data["persistent_failure"] = persistent;
                                    }
                                    data
                                },
                            ),
                        })
                        .await
                        .map_err(|_| LoopFault::channel_closed())?;

                    return Err(e);
                }
            }
        };

        if !response.tool_calls.is_empty() {
            let called = response.tool_calls.iter().map(|call| call.name.clone());
            admitted
                .record_telemetry(&CallTelemetry::CalledTools(called.collect()))
                .await;
        }
        admitted.complete(&response.usage).await?;

        // Track tokens and retain whether the provider supplied each counter.
        total_usage.reported.prompt |=
            response.usage.reported.prompt || response.usage.prompt_tokens > 0;
        total_usage.reported.output |=
            response.usage.reported.output || response.usage.completion_tokens > 0;
        total_usage.reported.cache_creation |=
            response.usage.reported.cache_creation || response.usage.cache_creation_tokens > 0;
        total_usage.reported.cache_read |=
            response.usage.reported.cache_read || response.usage.cache_read_tokens > 0;
        total_usage.reported.reasoning |=
            response.usage.reported.reasoning || response.usage.reasoning_tokens > 0;
        total_usage.prompt_tokens = response.usage.prompt_tokens;
        total_usage.completion_tokens += response.usage.completion_tokens;
        total_usage.cache_creation_tokens = response.usage.cache_creation_tokens;
        total_usage.cache_read_tokens = response.usage.cache_read_tokens;
        total_usage.reasoning_tokens += response.usage.reasoning_tokens;
        total_usage.total_tokens = total_usage.prompt_tokens + total_usage.completion_tokens;
        cumulative_prompt_tokens = cumulative_prompt_tokens.saturating_add(full_prompt_tokens(
            &provider.provider_name(),
            &response.usage,
        ));
        let reported_prompt_tokens = full_prompt_tokens(&provider.provider_name(), &response.usage);
        tools.set_context_usage(reported_prompt_tokens, token_limit);
        let cache_permille =
            crate::eviction::cache_read_permille(&response.usage, reported_prompt_tokens);
        send_context_usage(
            &event_tx,
            &session_tag,
            reported_prompt_tokens,
            response.usage.completion_tokens,
            CacheSample {
                read_tokens: response.usage.cache_read_tokens,
                read_permille: cache_permille,
                previous_permille: previous_cache_permille,
                after_rewrite: rewrite_pending.take(),
            },
        )
        .await?;
        previous_cache_permille = Some(cache_permille);
        // `history` is still the request this response answers: the assistant
        // message is appended below, and later messages count as appended
        // since this call.
        context_measure.record_report(reported_prompt_tokens, &history);
        tools.set_context_triggers(&ContextTriggers::new(
            &compaction,
            token_limit,
            compact_budget,
            context_measure.conversation_tokens(&history),
        ));

        // #7487: the recap step ends here. Its tool calls are refused, never
        // run; the recap rebuilds the history, or Tier 1 compacts it, and the
        // next step records the compaction.
        if let Some(trigger) = reset_recap {
            // #7515: what the recap step is about to drop, for the archive.
            let before_reset = recall_archive.as_ref().map(|_| history.clone());
            let mut record = crate::compaction_reset::complete_recap(
                &mut history,
                &response,
                trigger,
                iteration,
                &compaction,
                provider,
                &model,
                token_limit,
                &context_measure,
                &cancel,
            )
            .await
            .map_err(|error| {
                LoopFault::process(format!("Harness context reset failed: {error}"))
            })?;
            if let (Some(ledger), Some(record)) = (&reset_ledger, record.as_mut()) {
                let note = crate::ledger::summary_note(ledger);
                crate::compaction::append_to_summary(&mut history, record, &note);
            }
            if let (Some(archive), Some(before), Some(record)) =
                (&recall_archive, &before_reset, record.as_mut())
            {
                crate::recall::archive_compaction(archive, before, &mut history, record);
            }
            if let (Some(before), Some(record)) = (&before_reset, record.as_mut()) {
                crate::compaction_shadow_capture::capture_reset(
                    &*tools, before, &history, record, &cancel,
                )
                .await;
            }
            reset_state.settle(record);
            continue 'turns;
        }

        if is_output_limit_stop(response.stop_reason.as_deref())
            && response.tool_calls.iter().any(|call| {
                !call.hosted && crate::arguments::tool_arguments_end_early(&call.arguments)
            })
        {
            return Err(LoopFault::provider(ProviderError::tool_call_output_cut()));
        }

        // 6. Parse tool calls
        if !response.tool_calls.is_empty() {
            length_act_retries = 0;
        }
        if response.tool_calls.is_empty() {
            // #4436: the one handoff reminder step answered without a call, so
            // nothing was published: settle typed, never silently.
            if handoff_reminder_turn {
                let held = handoff_held_reply.take();
                let last_reply = if response.content.trim().is_empty() {
                    held.map(|reply| reply.content).unwrap_or_default()
                } else {
                    response.content.clone()
                };
                send_handoff_gate(&event_tx, &session_tag, "missing").await?;
                limit_stop = Some(HarnessLimitStop::HandoffMissing { last_reply });
                break;
            }
            // #4028: a length stop with no text and no tool call is a forced stop
            // mid-task, not the end of the work. Discard the truncated turn and
            // re-request the step with a larger cap, a lower effort and a nudge to
            // act. The tool-less wrap-up and final-answer calls are exempt.
            if response.content.trim().is_empty()
                && !wrap_up_turn
                && !final_answer_retry_turn
                && length_act_retries < LENGTH_ACT_RETRY_LIMIT
                && !provider.single_request()
                && is_output_limit_stop(response.stop_reason.as_deref())
            {
                length_act_retries += 1;
                length_act_retry_pending = true;
                history.push(ChatMessage::user(LENGTH_ACT_RETRY_PROMPT));
                event_tx
                    .send(StreamEvent {
                        event_type: LENGTH_ACT_RETRY_STREAM_EVENT.into(),
                        data: json!({
                            "session_id": session_tag,
                            "provider_stop_reason": response.stop_reason,
                            "attempt": length_act_retries,
                            "completion_tokens": response.usage.completion_tokens,
                            "reasoning_tokens": response.usage.reasoning_tokens,
                        }),
                    })
                    .await
                    .map_err(|_| LoopFault::channel_closed())?;
                continue 'turns;
            }
            // Compose final reply
            if response.content.trim().is_empty()
                && !final_answer_retry_spent
                && !provider.single_request()
                && is_output_limit_stop(response.stop_reason.as_deref())
            {
                // #1061: the last call spent its whole output budget on
                // reasoning. Retry once inside this turn, while the tool
                // results are still in context, with a final-answer nudge.
                final_answer_retry_spent = true;
                final_answer_retry_pending = true;
                history.push(ChatMessage::user(FINAL_ANSWER_RETRY_PROMPT));
                event_tx
                    .send(StreamEvent {
                        event_type: FINAL_ANSWER_RETRY_STREAM_EVENT.into(),
                        data: json!({
                            "session_id": session_tag,
                            "provider_stop_reason": response.stop_reason,
                        }),
                    })
                    .await
                    .map_err(|_| LoopFault::channel_closed())?;
                continue 'turns;
            }
            if response.content.trim().is_empty() {
                // #1039: an empty final response is not a completion. Surface
                // what the model did return (its reasoning) so the operator and
                // the parent see a clear terminal reason.
                limit_stop = Some(
                    if provider.single_request()
                        && is_output_limit_stop(response.stop_reason.as_deref())
                    {
                        HarnessLimitStop::NoAnswer {
                            provider_stop_reason: response.stop_reason.clone(),
                        }
                    } else {
                        HarnessLimitStop::EmptyResponse {
                            provider_stop_reason: response.stop_reason.clone(),
                            reasoning: response.reasoning_content.clone(),
                        }
                    },
                );
            } else {
                if let Some(gates) = completion_gates.as_ref() {
                    if !completion_gates_enabled {
                        event_tx
                            .send(StreamEvent {
                                event_type: COMPLETION_GATE_STREAM_EVENT.into(),
                                data: json!({
                                    "session_id": session_tag,
                                    "gate": null,
                                    "status": "disabled",
                                    "attempt": 0,
                                    "exit": null,
                                    "tree_digest": null,
                                    "tree_digest_after": null,
                                    "skipped": false,
                                    "output": "",
                                    "timed_out": false,
                                }),
                            })
                            .await
                            .map_err(|_| LoopFault::channel_closed())?;
                    } else if completion_gate_attempts >= gates.max_attempts {
                        let failure = last_completion_gate_failure.as_ref();
                        event_tx
                            .send(StreamEvent {
                                event_type: COMPLETION_GATE_STREAM_EVENT.into(),
                                data: json!({
                                    "session_id": session_tag,
                                    "gate": failure.map(|failure| gates.gates[failure.gate_index].name.as_str()),
                                    "status": "exhausted",
                                    "attempt": gates.max_attempts,
                                    "exit": failure.and_then(|failure| failure.exit_code),
                                    "tree_digest": failure.and_then(|failure| failure.before_digest.event_value()),
                                    "tree_digest_after": failure.and_then(|failure| failure.after_digest.event_value()),
                                    "skipped": false,
                                    "output": failure.map_or("", |failure| failure.output.as_str()),
                                    "timed_out": failure.is_some_and(|failure| failure.timed_out),
                                }),
                            })
                            .await
                            .map_err(|_| LoopFault::channel_closed())?;
                        replied = true;
                        break;
                    } else {
                        let before_digest =
                            tools.worktree_digest(&working_dir).map_err(|error| {
                                LoopFault::process(format!(
                                    "Harness completion gate digest failed: {error}"
                                ))
                            })?;
                        if let Some(failure) = last_completion_gate_failure.as_ref()
                            && (before_digest.matches(&failure.before_digest)
                                || before_digest.matches(&failure.after_digest))
                        {
                            completion_gate_attempts += 1;
                            event_tx
                                .send(StreamEvent {
                                    event_type: COMPLETION_GATE_STREAM_EVENT.into(),
                                    data: json!({
                                        "session_id": session_tag,
                                        "gate": gates.gates[failure.gate_index].name,
                                        "status": "skipped",
                                        "attempt": completion_gate_attempts,
                                        "exit": failure.exit_code,
                                        "tree_digest": before_digest.event_value(),
                                        "tree_digest_after": failure.after_digest.event_value(),
                                        "skipped": true,
                                        "output": failure.output,
                                        "timed_out": failure.timed_out,
                                    }),
                                })
                                .await
                                .map_err(|_| LoopFault::channel_closed())?;
                            let reason = if failure.timed_out {
                                "timed out".to_string()
                            } else {
                                format!(
                                    "exit {}",
                                    failure
                                        .exit_code
                                        .map_or("unknown".to_string(), |code| code.to_string())
                                )
                            };
                            let feedback = format!(
                                "completion gate `{}` did not run again because the worktree was \
                                 unchanged after the previous failure ({reason}).\n\n{}",
                                gates.gates[failure.gate_index].name, failure.output,
                            );
                            history.push(ChatMessage::user(rsi_common::daemon_message::wrap(
                                "completion-gate",
                                &feedback,
                            )));
                            gate_retry_pending = true;
                            continue 'turns;
                        }

                        let mut failed = None;
                        for (gate_index, gate) in gates.gates.iter().enumerate() {
                            let outcome = tools
                                .execute_completion_gate(gate, &working_dir, &cancel)
                                .await;
                            if outcome.cancelled {
                                break 'turns;
                            }
                            if !outcome.success {
                                failed = Some((gate_index, outcome));
                                break;
                            }
                        }

                        if let Some((gate_index, outcome)) = failed {
                            let after_digest =
                                tools.worktree_digest(&working_dir).map_err(|error| {
                                    LoopFault::process(format!(
                                        "Harness completion gate digest failed: {error}"
                                    ))
                                })?;
                            completion_gate_attempts += 1;
                            let failure = CompletionGateFailure {
                                gate_index,
                                before_digest: before_digest.clone(),
                                after_digest: after_digest.clone(),
                                output: outcome.output.clone(),
                                exit_code: outcome.exit_code,
                                timed_out: outcome.timed_out,
                            };
                            let reason = if outcome.timed_out {
                                "timed out".to_string()
                            } else {
                                format!(
                                    "exit {}",
                                    outcome
                                        .exit_code
                                        .map_or("unknown".to_string(), |code| code.to_string())
                                )
                            };
                            let feedback = format!(
                                "completion gate `{}` failed ({reason}). Fix the failure and try \
                                 to finish again; this gate will be rechecked at the next final reply.\n\n{}",
                                gates.gates[gate_index].name, outcome.output,
                            );
                            event_tx
                                .send(StreamEvent {
                                    event_type: COMPLETION_GATE_STREAM_EVENT.into(),
                                    data: json!({
                                        "session_id": session_tag,
                                        "gate": gates.gates[gate_index].name,
                                        "status": "failed",
                                        "attempt": completion_gate_attempts,
                                        "exit": outcome.exit_code,
                                        "tree_digest": before_digest.event_value(),
                                        "tree_digest_after": after_digest.event_value(),
                                        "skipped": false,
                                        "output": outcome.output,
                                        "timed_out": outcome.timed_out,
                                    }),
                                })
                                .await
                                .map_err(|_| LoopFault::channel_closed())?;
                            history.push(ChatMessage::user(rsi_common::daemon_message::wrap(
                                "completion-gate",
                                &feedback,
                            )));
                            last_completion_gate_failure = Some(failure);
                            gate_retry_pending = true;
                            continue 'turns;
                        }

                        event_tx
                            .send(StreamEvent {
                                event_type: COMPLETION_GATE_STREAM_EVENT.into(),
                                data: json!({
                                    "session_id": session_tag,
                                    "gate": null,
                                    "status": "passed",
                                    "attempt": completion_gate_attempts,
                                    "exit": 0,
                                    "tree_digest": before_digest.event_value(),
                                    "tree_digest_after": null,
                                    "skipped": false,
                                    "output": "",
                                    "timed_out": false,
                                }),
                            })
                            .await
                            .map_err(|_| LoopFault::channel_closed())?;
                    }
                }
                // #4436: a final reply with no handoff and no armed wake this
                // turn gets the one bounded reminder step; the reply is held
                // until that step settles.
                if handoff_gate && !handoff_published && !wake_armed && !handoff_reminder_spent {
                    handoff_reminder_spent = true;
                    history.push(ChatMessage {
                        role: MessageRole::Assistant,
                        content: response.content.clone(),
                        tool_call_id: None,
                        is_error: false,
                        tool_calls: Vec::new(),
                        reasoning: response.reasoning_content.clone(),
                        reasoning_details: response.reasoning_details.clone(),
                    });
                    history.push(ChatMessage::user(rsi_common::daemon_message::wrap(
                        "handoff-gate",
                        &handoff_reminder_prompt(&wrap_up_tools(tools.as_ref())),
                    )));
                    send_handoff_gate(&event_tx, &session_tag, "reminded").await?;
                    handoff_held_reply = Some(response);
                    handoff_reminder_pending = true;
                    continue 'turns;
                }
                send_final_reply(
                    &event_tx,
                    &session_tag,
                    &response,
                    cumulative_prompt_tokens,
                    &total_usage,
                )
                .await?;
            }
            replied = limit_stop.is_none();
            break; // Complete
        }

        // 7. Execute tool calls
        // #2257/#6028: repair IDs once before every consumer sees the call.
        let mut tool_calls = response.tool_calls.clone();
        let synthesized = synthesize_missing_call_ids(
            &mut tool_calls,
            &session_tag,
            &mut synthesized_call_ids,
            &mut used_call_ids,
        );
        if synthesized != 0 {
            tracing::warn!(
                session_id = %session_tag,
                synthesized,
                "Harness model returned missing or duplicate tool call ids; synthesized replacements"
            );
        }
        let assistant_msg = ChatMessage {
            role: MessageRole::Assistant,
            content: response.content.clone(),
            tool_call_id: None,
            is_error: false,
            tool_calls: tool_calls.clone(),
            // #3170: keep the model's own thinking with the step so a route that
            // wants it back can replay it on the next request of this chain.
            reasoning: response.reasoning_content.clone(),
            reasoning_details: response.reasoning_details.clone(),
        };
        history.push(assistant_msg);

        let mut repeat_nudges: Vec<RepeatFailure> = Vec::new();
        let mut call_index = 0;
        while call_index < tool_calls.len() {
            let first_call = &tool_calls[call_index];
            let sequential = tools
                .execution_mode(&first_call.name)
                .is_none_or(|mode| mode == crate::tools::ToolExecutionMode::Sequential);
            let batch_limit = if sequential {
                1
            } else {
                MAX_PARALLEL_TOOL_CALLS
            };
            let batch_start = call_index;
            call_index += 1;
            while call_index < tool_calls.len() && call_index - batch_start < batch_limit {
                let next_call = &tool_calls[call_index];
                let next_sequential = tools
                    .execution_mode(&next_call.name)
                    .is_none_or(|mode| mode == crate::tools::ToolExecutionMode::Sequential);
                if next_sequential != sequential {
                    break;
                }
                call_index += 1;
            }

            let batch = &tool_calls[batch_start..call_index];
            if sequential {
                seen_tool_calls.clear();
            }
            let mut prepared: Vec<PreparedToolCall> = Vec::with_capacity(batch.len());
            let mut batch_sources: HashMap<u64, usize> = HashMap::new();
            for tc in batch {
                // #6147: the bounded wrap-up step runs only its handoff and wake
                // tools; anything else the model calls is refused, not started.
                // #7510: a step that kept its tools for the cache refuses the same
                // way (every client tool on a tool-less step); a hosted call has
                // already run at the provider and is kept.
                if !tc.hosted
                    && (refuse_every_tool || !wrap_up_tool_names.is_empty())
                    && !wrap_up_tool_names.contains(&tc.name)
                {
                    prepared.push(PreparedToolCall::Immediate {
                        message: ChatMessage::tool_error_result(
                            &tc.id,
                            format!(
                                "Error: {WRAP_UP_TOOL_REFUSED}: `{}` is not available on the \
                                 {}; {}",
                                tc.name,
                                if handoff_reminder_turn {
                                    "handoff reminder step"
                                } else if final_answer_retry_turn {
                                    "final-answer step"
                                } else {
                                    "last permitted step"
                                },
                                if wrap_up_tool_names.is_empty() {
                                    "no tool can run".to_string()
                                } else {
                                    format!("only {} can run", wrap_up_tool_names.join(" and "))
                                }
                            ),
                        ),
                        is_error: true,
                        emit_use: true,
                        emit_result: true,
                        use_input: serde_json::from_str(&tc.arguments)
                            .unwrap_or(serde_json::Value::Null),
                    });
                    continue;
                }
                let fingerprint = hash_tool_call(&tc.name, &tc.arguments);
                let cacheable = !tc.hosted
                    && tools
                        .execution_mode(&tc.name)
                        .is_some_and(|mode| mode == crate::tools::ToolExecutionMode::ParallelSafe);
                if cacheable && let Some(source) = batch_sources.get(&fingerprint) {
                    if let PreparedToolCall::Immediate {
                        message, is_error, ..
                    } = &prepared[*source]
                    {
                        prepared.push(PreparedToolCall::Immediate {
                            message: message.clone(),
                            is_error: *is_error,
                            emit_use: false,
                            emit_result: false,
                            use_input: serde_json::Value::Null,
                        });
                    } else {
                        prepared.push(PreparedToolCall::Duplicate {
                            source: *source,
                            args: match &prepared[*source] {
                                PreparedToolCall::Executable { args, .. } => args.clone(),
                                _ => unreachable!("batch source is executable or immediate"),
                            },
                            repaired: matches!(
                                prepared[*source],
                                PreparedToolCall::Executable { repaired: true, .. }
                            ),
                        });
                    }
                    continue;
                }

                if tc.hosted {
                    // #792: the provider ran a hosted call; the session policy
                    // still decides whether its result is admitted. A denied or
                    // over-budget call settles as a visible tool-error row.
                    let denial = tools.admit_hosted_call(&tc.name).err();
                    let message = if let Some(text) = denial {
                        ChatMessage::tool_error_result(&tc.id, format!("Error: {text}"))
                    } else {
                        if let Some(result) = &tc.hosted_result {
                            tools.record_hosted_result_bytes(result.to_string().len());
                        }
                        hosted_tool_result_message(tc)
                    };
                    let is_error = message.is_error;
                    let use_input = serde_json::from_str::<serde_json::Value>(&tc.arguments)
                        .unwrap_or(serde_json::Value::Null);
                    prepared.push(PreparedToolCall::Immediate {
                        message,
                        is_error,
                        emit_use: true,
                        emit_result: true,
                        use_input,
                    });
                    batch_sources.insert(fingerprint, prepared.len() - 1);
                    continue;
                }

                if cacheable
                    && let Some((cached_result, is_error)) = seen_tool_calls.get(&fingerprint)
                {
                    let message = if *is_error {
                        ChatMessage::tool_error_result(&tc.id, cached_result)
                    } else {
                        ChatMessage::tool_result(&tc.id, cached_result)
                    };
                    prepared.push(PreparedToolCall::Immediate {
                        message,
                        is_error: *is_error,
                        emit_use: false,
                        emit_result: false,
                        use_input: serde_json::Value::Null,
                    });
                    if cacheable {
                        batch_sources.insert(fingerprint, prepared.len() - 1);
                    }
                    continue;
                }

                if tc.name.trim().is_empty() {
                    // #2257: a call with no name cannot run; say so, and list
                    // what the model can call, instead of a bare parse error.
                    prepared.push(PreparedToolCall::Immediate {
                        message: ChatMessage::tool_error_result(
                            &tc.id,
                            format!("Error: {}", tools.unknown_tool_message(&tc.name)),
                        ),
                        is_error: true,
                        emit_use: true,
                        emit_result: true,
                        use_input: serde_json::from_str(&tc.arguments)
                            .unwrap_or(serde_json::Value::Null),
                    });
                    continue;
                }

                let parse = if rsi_common::canvas::is_publish_tool(&tc.name) {
                    rsi_common::canvas::ValidatedCanvas::from_json(&tc.arguments)
                        .map_err(|error| error.code().to_string())
                        .and_then(|_| {
                            serde_json::from_str(&tc.arguments)
                                .map_err(|_| "invalid_content".to_string())
                        })
                        .map(|value| crate::arguments::ParsedToolArguments {
                            value,
                            repaired: false,
                        })
                } else {
                    crate::arguments::parse_tool_arguments(&tc.arguments)
                };
                let parsed = match parse {
                    Ok(parsed) => parsed,
                    Err(message) => {
                        // Surface a parse error the model can act on instead of
                        // letting an empty object fail a schema "missing field".
                        let message = if tc.name == crate::recall::RECALL_TOOL {
                            tool_result_message(
                                &tc.id,
                                crate::tools::recall::argument_error(&message),
                            )
                        } else {
                            ChatMessage::tool_error_result(&tc.id, format!("Error: {message}"))
                        };
                        prepared.push(PreparedToolCall::Immediate {
                            is_error: message.is_error,
                            message,
                            emit_use: true,
                            emit_result: true,
                            use_input: serde_json::Value::Null,
                        });
                        if cacheable {
                            batch_sources.insert(fingerprint, prepared.len() - 1);
                        }
                        continue;
                    }
                };
                let repaired = parsed.repaired;
                let mut args = parsed.value;
                if let Some(schema) = tools.parameters_json(&tc.name)
                    && let Ok(schema) = serde_json::from_str::<serde_json::Value>(&schema)
                {
                    crate::arguments::coerce_with_schema(&mut args, &schema);
                }
                if cacheable {
                    batch_sources.insert(fingerprint, prepared.len());
                }
                prepared.push(PreparedToolCall::Executable { args, repaired });
            }

            // #7512: a first read in a directory with instruction files shows
            // them with its result; a first write there returns them instead
            // of running, so the model reads them before writing.
            instructions.begin_batch();
            let mut instruction_notes: Vec<Option<Vec<LoadedFile>>> = vec![None; prepared.len()];
            for (index, call) in prepared.iter_mut().enumerate() {
                let PreparedToolCall::Executable { args, .. } = call else {
                    continue;
                };
                match instructions.on_call(&batch[index].name, args, &history) {
                    CallInstructions::None => {}
                    CallInstructions::Append(files) => instruction_notes[index] = Some(files),
                    CallInstructions::DeferWrite(text) => {
                        let use_input = args.clone();
                        *call = PreparedToolCall::Immediate {
                            message: ChatMessage::tool_error_result(&batch[index].id, text),
                            is_error: true,
                            emit_use: true,
                            emit_result: true,
                            use_input,
                        };
                    }
                }
            }

            let mut tasks = JoinSet::new();
            let mut results: Vec<Option<ToolResult>> = vec![None; prepared.len()];
            for (index, call) in prepared.iter().enumerate() {
                let (args, execute) = match call {
                    PreparedToolCall::Executable { args, .. } => (args, true),
                    PreparedToolCall::Duplicate { args, .. } => (args, false),
                    PreparedToolCall::Immediate { .. } => continue,
                };
                let tc = &batch[index];
                event_tx
                    .send(StreamEvent {
                        event_type: "tool_use".into(),
                        data: json!({
                            "session_id": session_tag,
                            "name": tc.name,
                            "input": if rsi_common::canvas::is_publish_tool(&tc.name) { serde_json::Value::Null } else { args.clone() },
                            // Join key for pairing this call with its result.
                            "id": tc.id,
                        }),
                    })
                    .await
                    .map_err(|_| LoopFault::channel_closed())?;

                // A duplicate shares execution, but its own ID/input must be
                // persisted before any batch result, just like the live call
                // message. Otherwise replay sees an orphan or splits the batch.
                if !execute {
                    continue;
                }
                let tools = Arc::clone(&tools);
                let name = tc.name.clone();
                let args = args.clone();
                let working_dir = working_dir.clone();
                let cancel = cancel.clone();
                let event_tx = event_tx.clone();
                tasks.spawn(async move {
                    let result = tools
                        .execute(&name, args, &working_dir, &cancel, event_tx)
                        .await;
                    (index, result)
                });
            }

            while let Some(joined) = tasks.join_next().await {
                if let Ok((index, result)) = joined {
                    results[index] = Some(result);
                }
            }

            let cancelled = cancel.is_cancelled();
            // #7966: this step's successful results, so a file one of them shows is not appended.
            let batch_reads: Vec<(&str, &str)> = batch
                .iter()
                .zip(&results)
                .filter_map(|(call, result)| {
                    let result = result.as_ref().filter(|result| result.success)?;
                    Some((call.arguments.as_str(), result.output.as_str()))
                })
                .collect();
            for (index, call) in prepared.into_iter().enumerate() {
                let tc = &batch[index];
                // #7512: the result a repeat of this read reuses, without the
                // instruction files it showed once.
                let mut reusable_content: Option<String> = None;
                let (result_message, is_error, emit_use, emit_result, use_input) = match call {
                    PreparedToolCall::Executable { args, repaired } => {
                        let result = results[index].clone().unwrap_or_else(aborted_tool_result);
                        let mut message = tool_result_message(&tc.id, result);
                        if repaired && !message.has_typed_tool_blocks() {
                            message.content.push('\n');
                            message.content.push_str(crate::arguments::REPAIR_NOTE);
                        }
                        if let Some(note) = instruction_notes[index]
                            .take()
                            .and_then(|files| instructions.read_note(files, &batch_reads))
                        {
                            reusable_content = Some(message.content.clone());
                            append_to_result(&mut message, &note);
                        }
                        let is_error = message.is_error;
                        // #2279: the spawn loop already announced this call; announcing
                        // it again would emit two `tool_use` events for one id.
                        (message, is_error, false, true, args)
                    }
                    PreparedToolCall::Immediate {
                        message,
                        is_error,
                        emit_use,
                        emit_result,
                        use_input,
                    } => (message, is_error, emit_use, emit_result, use_input),
                    PreparedToolCall::Duplicate {
                        source, repaired, ..
                    } => {
                        let result = results[source].clone().unwrap_or_else(aborted_tool_result);
                        let mut message = tool_result_message(&tc.id, result);
                        if repaired && !message.has_typed_tool_blocks() {
                            message.content.push('\n');
                            message.content.push_str(crate::arguments::REPAIR_NOTE);
                        }
                        let is_error = message.is_error;
                        (message, is_error, false, true, serde_json::Value::Null)
                    }
                };

                // #4436: a successful handoff publication or armed wake this
                // turn satisfies the Issue handoff gate.
                if handoff_gate && !tc.hosted && !cancelled && !is_error {
                    if publishes_issue_handoff(&tc.name, &use_input, &tc.arguments) {
                        handoff_published = true;
                    }
                    if tc.name == WAKE_TOOL {
                        wake_armed = true;
                    }
                }
                // #6270: a repeat is the same call returning the same result, so
                // the livelock detector fingerprints the result too; a read of
                // changed content is progress, not a strike.
                compaction_livelock.note_tool_call(hash_tool_exchange(
                    &tc.name,
                    &tc.arguments,
                    &result_message.content,
                    is_error,
                ));
                if !tc.hosted
                    && !cancelled
                    && let Some(repeat) = repeat_failures.record(
                        &tc.name,
                        &tc.arguments,
                        is_error
                            .then(|| result_message.visible_tool_text())
                            .as_deref(),
                    )
                {
                    repeat_nudges.push(repeat);
                }

                if emit_use
                    && event_tx
                        .send(StreamEvent {
                            event_type: "tool_use".into(),
                            data: json!({
                                "session_id": session_tag,
                                "name": tc.name,
                                "input": if rsi_common::canvas::is_publish_tool(&tc.name) { serde_json::Value::Null } else { use_input },
                                // Join key for pairing this call with its result.
                                "id": tc.id,
                            }),
                        })
                        .await
                        .is_err()
                {
                    return Err(LoopFault::channel_closed());
                }
                if emit_result {
                    let result_metadata = result_message.event_metadata();
                    let result_text = result_message.visible_tool_text();
                    event_tx
                        .send(StreamEvent {
                            event_type: "tool_result".into(),
                            data: json!({
                                "session_id": session_tag,
                                "content": result_text,
                                "name": tc.name,
                                "tool_use_id": tc.id,
                                "is_error": is_error,
                                "metadata": result_metadata,
                            }),
                        })
                        .await
                        .map_err(|_| LoopFault::channel_closed())?;
                }
                if tools
                    .execution_mode(&tc.name)
                    .is_some_and(|mode| mode == crate::tools::ToolExecutionMode::ParallelSafe)
                {
                    seen_tool_calls.insert(
                        hash_tool_call(&tc.name, &tc.arguments),
                        (
                            reusable_content.unwrap_or_else(|| result_message.content.clone()),
                            is_error,
                        ),
                    );
                }
                history.push(result_message);
            }
            if let Some(event) = instructions.take_loaded_event("first_access") {
                event_tx
                    .send(event)
                    .await
                    .map_err(|_| LoopFault::channel_closed())?;
            }

            if cancelled {
                provider.fail_pending("interrupted").await?;
                break 'turns;
            }
        }

        // #4436: the handoff reminder step is one bounded step. Its tools ran;
        // the turn now ends with the held reply, or settles `handoff_missing`.
        if handoff_reminder_turn {
            let held = handoff_held_reply.take();
            if handoff_published || wake_armed {
                send_handoff_gate(&event_tx, &session_tag, "published").await?;
                if let Some(reply) = held.as_ref() {
                    send_final_reply(
                        &event_tx,
                        &session_tag,
                        reply,
                        cumulative_prompt_tokens,
                        &total_usage,
                    )
                    .await?;
                }
                replied = true;
                // #6412: a livelocked turn still settles `compaction_livelock`.
                if let Some(stop) = livelock_stop.take() {
                    limit_stop = Some(stop);
                }
            } else {
                send_handoff_gate(&event_tx, &session_tag, "missing").await?;
                limit_stop = Some(HarnessLimitStop::HandoffMissing {
                    last_reply: held.map(|reply| reply.content).unwrap_or_default(),
                });
            }
            break 'turns;
        }

        // #2257: the same call failed the same way three times; say so once,
        // after every result of this step so the call/result pairs stay intact.
        for repeat in repeat_nudges {
            event_tx
                .send(StreamEvent {
                    event_type: REPEAT_FAILURE_STREAM_EVENT.into(),
                    data: json!({
                        "session_id": session_tag,
                        "name": repeat.name,
                        "count": repeat.count,
                        "error": repeat.error,
                    }),
                })
                .await
                .map_err(|_| LoopFault::channel_closed())?;
            history.push(ChatMessage::user(repeat.nudge()));
        }

        let process_notices = tools.take_process_notices().await;
        append_process_notices(&event_tx, &mut history, &session_tag, process_notices).await?;

        let len_before_trim = history.len();
        hard_trim(&mut history, 200); // safety backstop
        if history.len() != len_before_trim {
            context_measure.forget_report();
        }
    }

    // Every non-error exit other than a reply or a cancellation is the
    // iteration budget running out mid tool loop.
    if limit_stop.is_none() && !replied && !cancel.is_cancelled() {
        limit_stop = Some(HarnessLimitStop::IterationLimit { max_iterations });
    }
    if let Some(stop) = limit_stop.as_ref() {
        tracing::warn!(
            session_id = %session_tag,
            stop_reason = stop.code(),
            "Harness turn ended without a final reply"
        );
        event_tx
            .send(StreamEvent {
                event_type: "assistant".into(),
                data: json!({
                    "session_id": session_tag,
                    "message": {
                        "role": "assistant",
                        "content": [{"type": "text", "text": stop.message()}],
                        "usage": {
                            "prompt_tokens_total": total_usage.reported.prompt.then_some(cumulative_prompt_tokens),
                            "input_tokens": total_usage.reported.prompt.then_some(total_usage.prompt_tokens),
                            "cache_creation_input_tokens": total_usage.reported.cache_creation.then_some(total_usage.cache_creation_tokens),
                            "cache_read_input_tokens": total_usage.reported.cache_read.then_some(total_usage.cache_read_tokens),
                            "output_tokens": total_usage.reported.output.then_some(total_usage.completion_tokens),
                            "reasoning_output_tokens": total_usage.reported.reasoning.then_some(total_usage.reasoning_tokens),
                        },
                    },
                }),
            })
            .await
            .map_err(|_| LoopFault::channel_closed())?;
    }

    // Phase C & D: Emit final result
    event_tx
        .send(StreamEvent {
            event_type: "result".into(),
            data: json!({
                "subtype": "turn_completed",
                "stop_reason": limit_stop.as_ref().map_or("end_turn", HarnessLimitStop::code),
                "session_id": session_tag,
                "usage": {
                    "prompt_tokens_total": total_usage.reported.prompt.then_some(cumulative_prompt_tokens),
                    "input_tokens": total_usage.reported.prompt.then_some(total_usage.prompt_tokens),
                    "cache_creation_input_tokens": total_usage.reported.cache_creation.then_some(total_usage.cache_creation_tokens),
                    "cache_read_input_tokens": total_usage.reported.cache_read.then_some(total_usage.cache_read_tokens),
                    "output_tokens": total_usage.reported.output.then_some(total_usage.completion_tokens),
                    "reasoning_output_tokens": total_usage.reported.reasoning.then_some(total_usage.reasoning_tokens),
                },
            }),
        })
        .await
        .map_err(|_| LoopFault::channel_closed())?;

    Ok(())
}

#[cfg(test)]
mod tool_content_tests {
    use super::*;

    #[test]
    fn block_result_survives_loop_handoff_without_exposing_image_in_event_text() {
        let message = tool_result_message(
            "image",
            ToolResult::from_blocks(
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
                true,
            ),
        );
        assert!(message.is_error);
        assert_eq!(message.tool_blocks().len(), 2);
        assert_eq!(message.visible_tool_text(), "preview\n[image: image/png]");
        assert!(!message.visible_tool_text().contains("aGVsbG8="));

        let legacy = tool_result_message(
            "failure",
            ToolResult {
                success: false,
                output: String::new(),
                error_msg: Some("failed".into()),
            },
        );
        assert_eq!(legacy.content, "Error: failed");
    }

    fn failed(output: &str, error_msg: Option<&str>) -> ChatMessage {
        tool_result_message(
            "shell",
            ToolResult {
                success: false,
                output: output.into(),
                error_msg: error_msg.map(Into::into),
            },
        )
    }

    #[test]
    fn a_failing_command_shows_its_output_before_the_status_1240() {
        let message = failed("boom\n", Some("Exit code: 3"));
        assert!(message.is_error);
        assert_eq!(message.content, "Error: boom\nExit code: 3");

        let unterminated = failed("boom", Some("Exit code: 3"));
        assert_eq!(unterminated.content, "Error: boom\nExit code: 3");
    }

    #[test]
    fn an_error_without_output_or_status_keeps_its_old_text_1240() {
        assert_eq!(
            failed("", Some("Exit code: 3")).content,
            "Error: Exit code: 3"
        );
        assert_eq!(failed("only output", None).content, "Error: only output");
        assert_eq!(
            failed("Exit code: 3\nboom", Some("Exit code: 3")).content,
            "Error: Exit code: 3"
        );
    }

    #[test]
    fn typed_blocks_and_successes_are_unchanged_1240() {
        let typed = tool_result_message(
            "typed",
            ToolResult::from_blocks(
                vec![ToolContentBlock::Text {
                    text: "preview".into(),
                }],
                true,
            ),
        );
        assert_eq!(typed.visible_tool_text(), "preview");

        let ok = tool_result_message(
            "ok",
            ToolResult {
                success: true,
                output: "fine".into(),
                error_msg: Some("ignored".into()),
            },
        );
        assert!(!ok.is_error);
        assert_eq!(ok.content, "fine");
    }

    #[test]
    fn a_spill_stub_output_stays_leading_and_its_handle_stays_out_of_the_fingerprint_1240() {
        let stub = |n: u32| {
            format!(
                "[rsi-spill k/{n}] shell exit=? 9000B 90 lines\nboom\nfull: rsi-spill show k/{n}"
            )
        };
        let first = failed(&stub(1), Some("Exit code: 2")).content;
        let second = failed(&stub(2), Some("Exit code: 2")).content;
        assert!(first.starts_with("Error: [rsi-spill k/1]"), "{first}");
        assert!(first.ends_with("\nExit code: 2"), "{first}");
        assert_eq!(
            hash_tool_exchange("shell", "a", &first, true),
            hash_tool_exchange("shell", "a", &second, true)
        );
    }

    #[test]
    fn a_guard_refusal_output_keeps_leading_the_error_1240() {
        let content = failed(
            "rsi refused broad kill: use your own PID\n",
            Some("Exit code: 1"),
        )
        .content;
        assert!(content.starts_with("Error: rsi refused "), "{content}");
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    fn fail(tracker: &mut RepeatFailureTracker, args: &str, error: &str) -> Option<RepeatFailure> {
        tracker.record("read_file", args, Some(error))
    }

    #[test]
    fn the_third_identical_failure_nudges_once() {
        let mut tracker = RepeatFailureTracker::default();
        assert!(fail(&mut tracker, "{\"path\":\"a\"}", "Error: no such file").is_none());
        assert!(fail(&mut tracker, "{\"path\":\"a\"}", "Error: no such file").is_none());
        let repeat = fail(&mut tracker, "{\"path\":\"a\"}", "Error: no such file")
            .expect("the third identical failure is reported");
        assert_eq!(repeat.name, "read_file");
        assert_eq!(repeat.count, REPEAT_FAILURE_THRESHOLD);
        assert_eq!(repeat.error, "no such file");
        assert!(
            repeat
                .nudge()
                .starts_with("[harness] You called `read_file`")
        );
        // Further identical failures stay quiet.
        for _ in 0..5 {
            assert!(fail(&mut tracker, "{\"path\":\"a\"}", "Error: no such file").is_none());
        }
    }

    #[test]
    fn a_different_call_error_or_a_success_restarts_the_count() {
        let mut tracker = RepeatFailureTracker::default();
        // Different arguments are different calls.
        for args in ["a", "b", "c", "d"] {
            assert!(fail(&mut tracker, args, "Error: boom").is_none());
        }
        // A different error restarts the run.
        assert!(fail(&mut tracker, "a", "Error: boom").is_none());
        assert!(fail(&mut tracker, "a", "Error: other").is_none());
        assert!(fail(&mut tracker, "a", "Error: boom").is_none());
        // A success in between restarts it too.
        assert!(fail(&mut tracker, "e", "Error: boom").is_none());
        assert!(fail(&mut tracker, "e", "Error: boom").is_none());
        assert!(tracker.record("read_file", "e", None).is_none());
        assert!(fail(&mut tracker, "e", "Error: boom").is_none());
        // And after a restart, three more alike are reported once more.
        assert!(fail(&mut tracker, "e", "Error: boom").is_none());
        assert!(fail(&mut tracker, "e", "Error: boom").is_some());
        // The tool name is part of the call.
        assert!(tracker.record("grep", "e", Some("Error: boom")).is_none());
    }

    #[test]
    fn a_spilled_error_repeats_across_handles_but_not_across_text_7993() {
        let stub = |n: u32, line: &str| {
            format!(
                "Error: [rsi-spill k/{n}] probe exit=? 9000B 90 lines\n{line}\n\
                 full: read_output {{\"handle\":\"k/{n}\"}}"
            )
        };
        let mut tracker = RepeatFailureTracker::default();
        assert!(fail(&mut tracker, "a", &stub(1, "no such table")).is_none());
        assert!(fail(&mut tracker, "a", &stub(2, "no such table")).is_none());
        let repeat = fail(&mut tracker, "a", &stub(3, "no such table")).expect("reported");
        assert!(repeat.error.contains("k/3"), "{}", repeat.error);
        assert!(fail(&mut tracker, "b", &stub(4, "no such table")).is_none());
        assert!(fail(&mut tracker, "b", &stub(5, "no such column")).is_none());
        assert!(fail(&mut tracker, "b", &stub(6, "no such table")).is_none());
        assert_eq!(
            hash_tool_exchange("probe", "a", &stub(1, "no such table"), true),
            hash_tool_exchange("probe", "a", &stub(2, "no such table"), true),
        );
    }

    #[test]
    fn the_nudge_quotes_a_bounded_error_excerpt() {
        let mut tracker = RepeatFailureTracker::default();
        let long = format!("Error: {}", "x".repeat(2 * REPEAT_FAILURE_EXCERPT_CHARS));
        assert!(fail(&mut tracker, "a", &long).is_none());
        assert!(fail(&mut tracker, "a", &long).is_none());
        let repeat = fail(&mut tracker, "a", &long).expect("reported");
        assert_eq!(repeat.error.chars().count(), REPEAT_FAILURE_EXCERPT_CHARS);
    }

    fn call(id: &str) -> ToolCall {
        ToolCall {
            id: id.to_string(),
            name: "read_file".to_string(),
            arguments: "{}".to_string(),
            hosted: false,
            hosted_result: None,
        }
    }

    #[test]
    fn only_calls_without_an_id_get_one_and_ids_never_repeat() {
        let mut counter = 0;
        let mut used = HashSet::new();
        let mut calls = vec![call("call_9"), call(""), call("  "), call("call_10")];
        let made =
            synthesize_missing_call_ids(&mut calls, "0123456789abcdef", &mut counter, &mut used);
        assert_eq!(made, 2);
        assert_eq!(calls[0].id, "call_9");
        assert_eq!(calls[1].id, "call_01234567_1");
        assert_eq!(calls[2].id, "call_01234567_2");
        assert_eq!(calls[3].id, "call_10");
        // A later step continues the counter.
        let mut later = vec![call("")];
        synthesize_missing_call_ids(&mut later, "0123456789abcdef", &mut counter, &mut used);
        assert_eq!(later[0].id, "call_01234567_3");
    }

    #[test]
    fn repaired_ids_avoid_history_and_later_provider_ids_and_are_stable() {
        let mut counter = 0;
        let mut used = HashSet::from(["old".into(), "call_01234567_2".into()]);
        let mut calls = vec![
            call("old"),
            call(""),
            call("call_01234567_1"),
            call("same"),
            call("same"),
        ];
        assert_eq!(
            synthesize_missing_call_ids(&mut calls, "01234567", &mut counter, &mut used),
            3
        );
        let ids: Vec<_> = calls.iter().map(|call| call.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "call_01234567_3",
                "call_01234567_4",
                "call_01234567_1",
                "same",
                "call_01234567_5"
            ]
        );
        // Replaying the same input with the same history produces the same IDs.
        let mut replay = vec![
            call("old"),
            call(""),
            call("call_01234567_1"),
            call("same"),
            call("same"),
        ];
        synthesize_missing_call_ids(
            &mut replay,
            "01234567",
            &mut 0,
            &mut HashSet::from(["old".into(), "call_01234567_2".into()]),
        );
        assert_eq!(
            serde_json::to_value(calls).unwrap(),
            serde_json::to_value(replay).unwrap()
        );
    }

    #[test]
    fn test_estimate_remaining_tokens() {
        let history = vec![
            ChatMessage::system("sys prompt"),      // ~3 tokens
            ChatMessage::user("hello world"),       // ~3 tokens
            ChatMessage::assistant("hi there guy"), // ~3 tokens
        ];
        let remaining = estimate_remaining_tokens(&history, 100);
        // Total estimated ~9 tokens, so remaining should be ~91
        assert!(remaining > 80);
        assert!(remaining < 100);
    }

    /// #1000: one call's full prompt. Anthropic reports input without cache;
    /// OpenAI-compatible providers already include cached tokens.
    #[test]
    fn full_prompt_tokens_counts_cached_tokens_once_per_provider_shape() {
        let usage = TokenUsage {
            prompt_tokens: 1_000,
            completion_tokens: 50,
            total_tokens: 1_050,
            cache_creation_tokens: 200,
            cache_read_tokens: 700,
            reasoning_tokens: 0,
            cost_usd: None,
            ..TokenUsage::default()
        };
        assert_eq!(full_prompt_tokens("anthropic", &usage), 1_900);
        assert_eq!(full_prompt_tokens("openai_responses", &usage), 1_000);
        assert_eq!(full_prompt_tokens("openai", &usage), 1_000);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod port_tests {
    use super::*;
    use crate::compaction::{CompactionError, SummaryOutcome, SummaryTransport};
    use crate::errors::DetailCode;
    use crate::ports::{Admission, GateOutcome, HostedCapabilities};
    use async_trait::async_trait;
    use std::any::Any;
    use std::collections::VecDeque;
    use std::path::Path;
    use std::sync::Mutex;
    use std::time::Duration;
    use uuid::Uuid;

    /// #6242: the scripted model's `admit`/`send` steps, in order, with their instants.
    type Journal = Arc<Mutex<Vec<(&'static str, tokio::time::Instant)>>>;

    /// Scripted model: each admission pops the next call result and records settlement.
    struct ScriptedModel {
        results: Mutex<VecDeque<Result<ChatResponse, LoopFault>>>,
        /// Streaming models send each call's partial text before its result.
        partials: Option<Mutex<VecDeque<Vec<String>>>>,
        requests: Arc<Mutex<Vec<ChatRequest>>>,
        settled: Arc<Mutex<Vec<String>>>,
        /// #6242: `admit` and `send` steps with their (paused-clock) instants.
        journal: Journal,
        /// #6243: the summary every compaction call returns; `None` denies it.
        summary: Option<String>,
        /// #7504: every front an admission recorded, in order.
        fronts: Arc<Mutex<Vec<CallTelemetry>>>,
        single_request: bool,
        output_token_caps: Option<(u32, u32)>,
    }

    struct ScriptedAdmission {
        partial: Vec<String>,
        result: Option<Result<ChatResponse, LoopFault>>,
        requests: Arc<Mutex<Vec<ChatRequest>>>,
        settled: Arc<Mutex<Vec<String>>>,
        journal: Journal,
        fronts: Arc<Mutex<Vec<CallTelemetry>>>,
    }

    #[async_trait]
    impl SummaryTransport for ScriptedModel {
        async fn summarize(
            &self,
            _request: &ChatRequest,
            _key: &str,
            _transcript: &str,
            _cancel: &CancellationToken,
        ) -> Result<SummaryOutcome, CompactionError> {
            // #6250: compaction calls join the admit/send journal.
            self.journal
                .lock()
                .unwrap()
                .push(("summarize", tokio::time::Instant::now()));
            Ok(self
                .summary
                .clone()
                .map_or(SummaryOutcome::PolicyDenied, SummaryOutcome::Summary))
        }
    }

    #[async_trait]
    impl ModelPort for ScriptedModel {
        fn model_is_priced(&self, model: &str) -> Option<bool> {
            Some(model != "unpriced-model")
        }
        fn provider_name(&self) -> String {
            "openai".into()
        }
        fn supports_native_tools(&self) -> bool {
            true
        }
        fn supports_streaming(&self) -> bool {
            self.partials.is_some()
        }
        fn accepts_tool_choice_none(&self) -> bool {
            false
        }
        fn default_max_output_tokens(&self) -> Option<u32> {
            None
        }
        fn output_token_caps(&self) -> Option<(u32, u32)> {
            self.output_token_caps
        }
        fn hosted_capabilities(&self, model: &str) -> HostedCapabilities {
            use crate::route_capabilities::RouteCapabilities;
            let route = match model {
                MESSAGES_HOSTED_MODEL => RouteCapabilities::anthropic_messages(true, model, true),
                RESPONSES_HOSTED_MODEL => RouteCapabilities::responses(),
                _ => return HostedCapabilities::default(),
            };
            HostedCapabilities {
                names: route.hosted_names(),
                specs: route.hosted_specs(),
            }
        }
        /// #7546: the `deferring-model` route loads deferred tools itself.
        fn defers_tool_loading(&self, model: &str) -> bool {
            model == "deferring-model"
        }
        fn single_request(&self) -> bool {
            self.single_request
        }
        async fn admit_primary(
            &self,
            _dedup: &str,
            _fingerprint: &str,
            _retry_of: Option<Uuid>,
        ) -> Result<Box<dyn Admission>, LoopFault> {
            let result = self.results.lock().unwrap().pop_front();
            if result.is_none() {
                return Err(LoopFault::new(
                    crate::ports::FaultKind::PolicyDenied("budget policy denied admission".into()),
                    "budget policy denied admission",
                ));
            }
            let partial = self
                .partials
                .as_ref()
                .and_then(|partials| partials.lock().unwrap().pop_front())
                .unwrap_or_default();
            self.journal
                .lock()
                .unwrap()
                .push(("admit", tokio::time::Instant::now()));
            Ok(Box::new(ScriptedAdmission {
                partial,
                result,
                requests: Arc::clone(&self.requests),
                settled: Arc::clone(&self.settled),
                journal: Arc::clone(&self.journal),
                fronts: Arc::clone(&self.fronts),
            }))
        }
        async fn fail_pending(&self, _class: &str) -> Result<(), LoopFault> {
            Ok(())
        }
    }

    #[async_trait]
    impl Admission for ScriptedAdmission {
        fn invocation_id(&self) -> Option<Uuid> {
            None
        }
        async fn chat(&mut self, request: &ChatRequest) -> Result<ChatResponse, LoopFault> {
            self.journal
                .lock()
                .unwrap()
                .push(("send", tokio::time::Instant::now()));
            self.requests.lock().unwrap().push(request.clone());
            self.result.take().expect("one send per admission")
        }
        async fn stream_chat(
            &mut self,
            request: &ChatRequest,
            chunks: mpsc::Sender<StreamChunk>,
            _cancel: &CancellationToken,
        ) -> Result<ChatResponse, LoopFault> {
            for text in std::mem::take(&mut self.partial) {
                let _ = chunks
                    .send(StreamChunk {
                        delta_text: text,
                        tool_call_deltas: Vec::new(),
                        is_final: false,
                        usage: None,
                        stop_reason: None,
                        warning: None,
                    })
                    .await;
            }
            self.chat(request).await
        }
        async fn fail(self: Box<Self>, class: &str) -> Result<(), LoopFault> {
            self.settled.lock().unwrap().push(format!("fail:{class}"));
            Ok(())
        }
        async fn complete(self: Box<Self>, _usage: &TokenUsage) -> Result<(), LoopFault> {
            self.settled.lock().unwrap().push("complete".into());
            Ok(())
        }
        async fn record_telemetry(&mut self, telemetry: &CallTelemetry) {
            self.fronts.lock().unwrap().push(telemetry.clone());
        }
    }

    #[derive(Default)]
    struct EchoTools {
        hosted_denial: Option<&'static str>,
        /// Specs the model is offered (#6147); empty offers none.
        specs: Vec<HarnessToolSpec>,
        /// Names of the calls that reached `execute`, in order.
        executed: Mutex<Vec<String>>,
        /// Bytes of padding appended to every result, to model large reads (#6237).
        output_pad: usize,
        /// #6270: every result carries the call's ordinal, so an identical call
        /// returns changed content (a file edited between reads).
        vary_output: bool,
        /// #4436: the session is bound to an Issue that requires a handoff.
        requires_handoff: bool,
        /// #4436: tools whose calls fail (a refused control).
        refused: Vec<&'static str>,
        /// #7499: once a call to the named tool ran, `specs` also offers this
        /// spec (a tool a search revealed).
        reveals: Option<(&'static str, HarnessToolSpec)>,
        /// #7546: hidden tools a deferring route declares after `specs`.
        deferred: Vec<HarnessToolSpec>,
        /// #7512: the instruction-file mode; `None` keeps the trait default.
        instruction_mode: Option<crate::instruction_files::InstructionMode>,
        /// #7515: the recall archive and the `recall` tool over it.
        recall: Option<(
            Arc<crate::recall::RecallArchive>,
            crate::tools::recall::RecallTool,
        )>,
        ledger: Option<crate::ledger::PlanLedger>,
        triggers: Mutex<Vec<ContextTriggers>>,
        shadow_reply: Option<String>,
        shadow_prompts: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl LoopTools for EchoTools {
        async fn process_turn_guard(&self) -> Box<dyn Any + Send + Sync> {
            Box::new(())
        }
        async fn take_process_notices(&self) -> Vec<String> {
            Vec::new()
        }
        fn set_context_usage(&self, _used: u64, _limit: u64) {}
        fn set_context_triggers(&self, triggers: &ContextTriggers) {
            self.triggers.lock().unwrap().push(*triggers);
        }
        async fn take_compaction_focus(&self) -> Option<String> {
            None
        }
        fn specs(&self) -> Vec<HarnessToolSpec> {
            let mut specs = self.specs.clone();
            if let Some((trigger, spec)) = &self.reveals
                && self
                    .executed
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|name| name == trigger)
            {
                specs.push(spec.clone());
            }
            specs
        }
        fn deferring_specs(&self) -> Vec<HarnessToolSpec> {
            let mut specs = self.specs();
            specs.extend(self.deferred.iter().cloned());
            specs
        }
        fn filter_hosted_specs(&self, specs: Vec<HarnessToolSpec>) -> Vec<HarnessToolSpec> {
            specs
        }
        fn context_editing_enabled(&self) -> bool {
            false
        }
        fn requires_issue_handoff(&self) -> bool {
            self.requires_handoff
        }
        fn project_instructions(&self) -> crate::instruction_files::InstructionMode {
            self.instruction_mode
                .unwrap_or(crate::instruction_files::InstructionMode::None)
        }
        async fn shadow_review(&self, prompt: &str, _cancel: &CancellationToken) -> Option<String> {
            self.shadow_prompts.lock().unwrap().push(prompt.to_string());
            self.shadow_reply.clone()
        }
        fn recall_archive(&self) -> Option<Arc<crate::recall::RecallArchive>> {
            self.recall.as_ref().map(|(archive, _)| Arc::clone(archive))
        }
        fn plan_ledger(&self) -> Option<crate::ledger::PlanLedger> {
            self.ledger.clone()
        }
        fn execution_mode(&self, name: &str) -> Option<crate::tools::ToolExecutionMode> {
            match name {
                "echo" => Some(crate::tools::ToolExecutionMode::Sequential),
                "recall" => Some(crate::tools::ToolExecutionMode::ParallelSafe),
                "parallel_echo" => Some(crate::tools::ToolExecutionMode::ParallelSafe),
                "live_echo" => Some(crate::tools::ToolExecutionMode::ParallelUncached),
                _ => None,
            }
        }
        fn admit_hosted_call(&self, _name: &str) -> Result<(), String> {
            self.hosted_denial.map_or(Ok(()), |text| Err(text.into()))
        }
        fn record_hosted_result_bytes(&self, _bytes: usize) {}
        fn unknown_tool_message(&self, name: &str) -> String {
            format!("Unknown tool: {name}.")
        }
        fn parameters_json(&self, _name: &str) -> Option<String> {
            None
        }
        async fn execute(
            &self,
            name: &str,
            args: serde_json::Value,
            _working_dir: &Path,
            _cancel: &CancellationToken,
            _events: mpsc::Sender<StreamEvent>,
        ) -> ToolResult {
            let ordinal = {
                let mut executed = self.executed.lock().unwrap();
                executed.push(name.to_string());
                executed.len()
            };
            if self.refused.contains(&name) {
                return ToolResult {
                    success: false,
                    output: String::new(),
                    error_msg: Some(format!("{name} refused")),
                };
            }
            if let (crate::recall::RECALL_TOOL, Some((_, tool))) = (name, &self.recall) {
                use crate::tools::HarnessTool;
                return tool.execute(args, _working_dir).await;
            }
            ToolResult {
                success: true,
                output: format!(
                    "echo {args}{}{}",
                    if self.vary_output {
                        format!(" #{ordinal}")
                    } else {
                        String::new()
                    },
                    "x".repeat(self.output_pad)
                ),
                error_msg: None,
            }
        }
        async fn execute_completion_gate(
            &self,
            _gate: &rsi_common::completion_gates::CompletionGate,
            _working_dir: &Path,
            _cancel: &CancellationToken,
        ) -> GateOutcome {
            GateOutcome {
                success: true,
                output: String::new(),
                exit_code: Some(0),
                timed_out: false,
                cancelled: false,
            }
        }
        fn worktree_digest(&self, _working_dir: &Path) -> Result<GateDigest, String> {
            Ok(GateDigest::unbounded())
        }
    }

    fn response(content: &str, calls: Vec<ToolCall>) -> ChatResponse {
        ChatResponse {
            content: content.into(),
            tool_calls: calls,
            usage: TokenUsage::default(),
            reasoning_content: None,
            reasoning_details: None,
            stop_reason: Some("stop".into()),
        }
    }

    pub(crate) fn params() -> LoopParams {
        LoopParams {
            system_prompt: "system".into(),
            user_query: "go".into(),
            working_dir: PathBuf::from("."),
            model: "test-model".into(),
            reasoning_effort: None,
            max_iterations: 5,
            step_budget_kind: None,
            token_limit: 100_000,
            conversation_history: None,
            compact_budget: None,
            compaction: CompactionPolicy::default(),
            completion_gates: None,
            completion_gates_enabled: true,
            cache: Default::default(),
            session_tag: None,
        }
    }

    /// #7512 acceptance: a write into a crate with its own instruction file sees that file
    /// first (the write is held back once, the file is its result), a later read there shows
    /// nothing again, and the front of the conversation stays identical after launch.
    #[tokio::test]
    async fn a_write_into_a_crate_with_its_own_file_sees_it_first_and_the_front_holds_7512() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir(repo.path().join(".git")).unwrap();
        std::fs::write(repo.path().join("AGENTS.md"), "ROOT RULE: small diffs.\n").unwrap();
        std::fs::create_dir_all(repo.path().join("crates/x/src")).unwrap();
        std::fs::write(
            repo.path().join("crates/x/AGENTS.md"),
            "CRATE RULE: no rsid.\n",
        )
        .unwrap();
        let call = |id: &str, name: &str, arguments: serde_json::Value| ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: arguments.to_string(),
            hosted: false,
            hosted_result: None,
        };
        let write = json!({"path": "crates/x/src/new.rs", "content": "fn x() {}"});
        let read = json!({"path": "crates/x/src/new.rs"});
        let tools = Arc::new(EchoTools {
            instruction_mode: Some(crate::instruction_files::InstructionMode::Nested),
            ..EchoTools::default()
        });
        let mut params = params();
        params.working_dir = repo.path().to_path_buf();
        let (outcome, events, requests, _settled) = run_script_with_tools(
            vec![
                Ok(response("", vec![call("w1", "write_file", write.clone())])),
                Ok(response("", vec![call("w2", "write_file", write)])),
                Ok(response("", vec![call("r1", "read_file", read)])),
                Ok(response("done", Vec::new())),
            ],
            None,
            params,
            tools.clone(),
        )
        .await;
        outcome.unwrap();

        // The first write never ran; the second did.
        assert_eq!(*tools.executed.lock().unwrap(), ["write_file", "read_file"]);
        let held = requests[1].messages.last().unwrap();
        assert!(held.is_error);
        assert!(held.content.contains("not applied"), "{}", held.content);
        assert!(
            held.content
                .contains("<project_instructions path=\"crates/x/AGENTS.md\">")
        );
        assert!(held.content.contains("CRATE RULE: no rsid."));
        let written = requests[2].messages.last().unwrap();
        assert!(!written.is_error);
        assert!(!written.content.contains("CRATE RULE"));
        let reread = requests[3].messages.last().unwrap();
        assert!(
            !reread.content.contains("CRATE RULE"),
            "shown once per session"
        );

        // The root file joins the system prompt at launch, and the front never changes.
        let front = &requests[0].messages[..2];
        assert_eq!(front[0].role, MessageRole::System);
        assert!(front[0].content.starts_with("system\n\n"));
        assert!(
            front[0]
                .content
                .contains("<project_instructions path=\"AGENTS.md\">")
        );
        assert!(front[0].content.contains("ROOT RULE: small diffs."));
        assert!(!front[0].content.contains("CRATE RULE"));
        for request in &requests[1..] {
            assert_eq!(request.messages[0].content, front[0].content);
            assert_eq!(request.messages[1].content, front[1].content);
        }

        // Each load is one visible System row: the launch chain, then the crate file.
        let loads: Vec<String> = events
            .iter()
            .filter(|event| event.data["subtype"] == "project_instructions")
            .map(|event| event.data["content"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(loads.len(), 2, "{loads:?}");
        assert!(loads[0].contains("launch") && loads[0].contains("AGENTS.md ("));
        assert!(loads[1].contains("first_access") && loads[1].contains("crates/x/AGENTS.md"));
    }

    type RunOutput = (
        Result<(), LoopFault>,
        Vec<StreamEvent>,
        Vec<ChatRequest>,
        Vec<String>,
    );

    #[tokio::test]
    async fn harness_result_distinguishes_missing_usage_from_reported_zero() {
        for reported in [false, true] {
            let mut answer = response("done", Vec::new());
            answer.usage.reported.prompt = reported;
            answer.usage.reported.output = reported;
            let (outcome, events, _, _) = run(vec![Ok(answer)]).await;
            outcome.unwrap();
            let result = events
                .iter()
                .find(|event| event.event_type == "result")
                .unwrap();
            assert_eq!(
                result.data["usage"]["input_tokens"].as_u64(),
                reported.then_some(0)
            );
            assert_eq!(
                result.data["usage"]["output_tokens"].as_u64(),
                reported.then_some(0)
            );
        }
    }

    async fn run(results: Vec<Result<ChatResponse, LoopFault>>) -> RunOutput {
        run_script(results, None).await
    }

    /// A streaming model: each call sends its partial text, then fails or succeeds.
    async fn run_streaming(script: Vec<(Vec<&str>, Result<ChatResponse, LoopFault>)>) -> RunOutput {
        let (partials, results): (Vec<_>, Vec<_>) = script
            .into_iter()
            .map(|(partial, result)| {
                (
                    partial.into_iter().map(str::to_owned).collect::<Vec<_>>(),
                    result,
                )
            })
            .unzip();
        run_script(results, Some(partials)).await
    }

    async fn run_script(
        results: Vec<Result<ChatResponse, LoopFault>>,
        partials: Option<Vec<Vec<String>>>,
    ) -> RunOutput {
        run_script_with(results, partials, params()).await
    }

    pub(crate) async fn run_script_with(
        results: Vec<Result<ChatResponse, LoopFault>>,
        partials: Option<Vec<Vec<String>>>,
        params: LoopParams,
    ) -> RunOutput {
        run_script_with_tools(results, partials, params, Arc::new(EchoTools::default())).await
    }

    async fn run_script_with_tools(
        results: Vec<Result<ChatResponse, LoopFault>>,
        partials: Option<Vec<Vec<String>>>,
        params: LoopParams,
        tools: Arc<dyn LoopTools>,
    ) -> RunOutput {
        let (output, _journal) =
            run_journaled(results, partials, params, tools, CancellationToken::new()).await;
        output
    }

    /// `run_script_with_tools` under a caller's cancel token, also returning the
    /// model's admit/send journal (#6242).
    async fn run_journaled(
        results: Vec<Result<ChatResponse, LoopFault>>,
        partials: Option<Vec<Vec<String>>>,
        params: LoopParams,
        tools: Arc<dyn LoopTools>,
        cancel: CancellationToken,
    ) -> (RunOutput, Vec<(&'static str, tokio::time::Instant)>) {
        run_journaled_summarizing(results, partials, params, tools, cancel, None).await
    }

    /// `run_journaled` with a model whose compaction summaries return `summary`
    /// (#6243); `None` denies them.
    async fn run_journaled_summarizing(
        results: Vec<Result<ChatResponse, LoopFault>>,
        partials: Option<Vec<Vec<String>>>,
        params: LoopParams,
        tools: Arc<dyn LoopTools>,
        cancel: CancellationToken,
        summary: Option<String>,
    ) -> (RunOutput, Vec<(&'static str, tokio::time::Instant)>) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let settled = Arc::new(Mutex::new(Vec::new()));
        let journal: Journal = Arc::new(Mutex::new(Vec::new()));
        let model = ScriptedModel {
            results: Mutex::new(results.into()),
            partials: partials.map(|partials| Mutex::new(partials.into())),
            requests: Arc::clone(&requests),
            settled: Arc::clone(&settled),
            journal: Arc::clone(&journal),
            summary,
            fronts: Arc::default(),
            single_request: false,
            output_token_caps: None,
        };
        let (tx, mut rx) = mpsc::channel(256);
        let outcome = run_loop(&model, tools, params, tx, cancel, None).await;
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        let requests = requests.lock().unwrap().clone();
        let settled = settled.lock().unwrap().clone();
        let journal = journal.lock().unwrap().clone();
        ((outcome, events, requests, settled), journal)
    }

    async fn assert_hosted_stored_follow_up(denied: bool, answered: bool) {
        use crate::normalize::RepairCount;
        use rsi_common::types::{ConversationEvent, EventType};

        let id = "srvtoolu_stored_follow_up";
        let provider_result = json!({
            "type": "web_search_tool_result", "tool_use_id": id, "content": []
        });
        let call = ToolCall {
            id: id.into(),
            name: "web_search".into(),
            arguments: "{}".into(),
            hosted: true,
            hosted_result: answered.then_some(provider_result),
        };
        let mut first_params = params();
        first_params.system_prompt.clear();
        let (outcome, events, requests, _) = run_script_with_tools(
            vec![
                Ok(response("", vec![call])),
                Ok(response("done", Vec::new())),
            ],
            None,
            first_params,
            Arc::new(EchoTools {
                hosted_denial: denied.then_some("session policy denied hosted search"),
                ..EchoTools::default()
            }),
        )
        .await;
        outcome.unwrap();

        // Project actual loop events using monitor's persisted-row contract.
        // ToolUse metadata is always null; ToolResult keeps its metadata plus
        // is_error. No hosted marker can survive on the call row today.
        let template: Vec<ConversationEvent> =
            serde_json::from_str(include_str!("fixtures/follow_up_stored_events.json")).unwrap();
        let mut rows = vec![template[0].clone()];
        rows[0].content = "go".into();
        for event in events
            .iter()
            .filter(|event| matches!(event.event_type.as_str(), "tool_use" | "tool_result"))
        {
            let is_use = event.event_type == "tool_use";
            let mut row = template[if is_use { 1 } else { 2 }].clone();
            row.sequence = rows.len() as i32 + 1;
            row.tool_name = event.data["name"].as_str().map(str::to_owned);
            row.tool_use_id = event.data[if is_use { "id" } else { "tool_use_id" }]
                .as_str()
                .map(str::to_owned);
            row.tool_input = is_use.then(|| Box::new(event.data["input"].clone()));
            row.content = event.data["content"].as_str().unwrap_or("").into();
            row.metadata = (!is_use).then(|| {
                let mut metadata = event.data["metadata"]
                    .as_object()
                    .cloned()
                    .unwrap_or_default();
                metadata.insert("is_error".into(), event.data["is_error"].clone());
                Box::new(serde_json::Value::Object(metadata))
            });
            rows.push(row);
        }
        assert_eq!(rows.len(), 3);
        assert_eq!(
            rows[2].metadata.as_ref().unwrap()["is_error"],
            denied || !answered
        );
        if denied {
            assert_eq!(
                rows[2].content,
                "Error: session policy denied hosted search"
            );
        } else if !answered {
            assert_eq!(
                rows[2].content,
                "Error: hosted tool web_search returned no result (input: {})"
            );
        }
        let mut answer = template[9].clone();
        answer.sequence = 4;
        answer.content = "done".into();
        rows.push(answer);

        let mut live_history = requests[1].messages.clone();
        live_history.push(ChatMessage::assistant("done"));
        let mut rebuilt = crate::history::rebuild_history(&rows);
        assert_eq!(normalize_history(&mut rebuilt), RepairCount::default());
        assert_eq!(rebuilt[1].tool_calls[0].hosted, answered && !denied);
        for history in [&mut live_history, &mut rebuilt] {
            history.push(ChatMessage::user("follow up"));
        }
        // Run the second turn from each boundary, then compare the full request
        // bodies. The live path retains the provider's hosted flag; stored error
        // rows intentionally exercise the legacy unmarked representation.
        let mut second_params = params();
        second_params.user_query.clear();
        second_params.conversation_history = Some(live_history);
        let (outcome, _, live, _) = run_script_with(
            vec![Ok(response("next answer", Vec::new()))],
            None,
            second_params,
        )
        .await;
        outcome.unwrap();
        let mut second_params = params();
        second_params.user_query.clear();
        second_params.conversation_history = Some(rebuilt);
        let (outcome, _, replay, _) = run_script_with(
            vec![Ok(response("next answer", Vec::new()))],
            None,
            second_params,
        )
        .await;
        outcome.unwrap();
        let wire = |request: &ChatRequest| {
            crate::providers::anthropic::build_request_body(request, false, false)
        };
        assert_eq!(wire(&replay[0]), wire(&live[0]));
        if denied || !answered {
            let mut expected = live[0].clone();
            expected.messages = vec![
                ChatMessage::user("go"),
                ChatMessage::assistant("done"),
                ChatMessage::user("follow up"),
            ];
            assert_eq!(wire(&replay[0]), wire(&expected));
        } else {
            assert_eq!(
                wire(&replay[0])["messages"][1]["content"][0]["type"],
                "server_tool_use"
            );
            assert_eq!(
                wire(&replay[0])["messages"][1]["content"][1]["type"],
                "web_search_tool_result"
            );
        }
        // A result without its call remains a genuine orphan after rebuilding.
        rows.retain(|row| row.event_type != EventType::ToolUse);
        assert_eq!(
            normalize_history(&mut crate::history::rebuild_history(&rows)),
            RepairCount {
                synthesized: 0,
                dropped: 1
            }
        );
    }

    #[tokio::test]
    async fn policy_denied_hosted_stored_follow_up_matches_live_wire() {
        // The provider supplied a result, but policy admits only a client error.
        assert_hosted_stored_follow_up(true, true).await;
    }

    #[tokio::test]
    async fn missing_hosted_result_stored_follow_up_matches_live_wire() {
        assert_hosted_stored_follow_up(false, false).await;
    }

    #[tokio::test]
    async fn answered_hosted_stored_follow_up_matches_live_wire() {
        assert_hosted_stored_follow_up(false, true).await;
    }

    /// #7517: identical uncached parallel calls each run, in one step and again in a later one.
    #[tokio::test]
    async fn an_uncached_parallel_call_is_never_answered_from_an_earlier_one_7517() {
        let call = |id: &str| ToolCall {
            id: id.into(),
            name: "live_echo".into(),
            arguments: r#"{"text":"fixture"}"#.into(),
            hosted: false,
            hosted_result: None,
        };
        let tools = Arc::new(EchoTools::default());
        let (outcome, ..) = run_script_with_tools(
            vec![
                Ok(response("", vec![call("first"), call("beside")])),
                Ok(response("", vec![call("later")])),
                Ok(response("done", Vec::new())),
            ],
            None,
            params(),
            Arc::clone(&tools) as Arc<dyn LoopTools>,
        )
        .await;
        outcome.unwrap();
        let executed = tools.executed.lock().unwrap().clone();
        assert_eq!(executed, ["live_echo", "live_echo", "live_echo"]);
    }

    #[tokio::test]
    async fn in_batch_duplicate_stored_rows_rebuild_without_drops() {
        use crate::normalize::RepairCount;
        use rsi_common::types::{ConversationEvent, EventType};
        let calls = ["original", "duplicate"].map(|id| ToolCall {
            id: id.into(),
            name: "parallel_echo".into(),
            arguments: r#"{"text":"fixture"}"#.into(),
            hosted: false,
            hosted_result: None,
        });
        let (outcome, emitted, requests, _) = run(vec![
            Ok(response("", calls.to_vec())),
            Ok(response("done", Vec::new())),
        ])
        .await;
        outcome.unwrap();
        let exchanges: Vec<_> = emitted
            .iter()
            .filter(|event| matches!(event.event_type.as_str(), "tool_use" | "tool_result"))
            .collect();
        assert_eq!(
            exchanges
                .iter()
                .map(|event| event.event_type.as_str())
                .collect::<Vec<_>>(),
            vec!["tool_use", "tool_use", "tool_result", "tool_result"]
        );
        // Project the real emitted events using monitor's stored-row contract:
        // tool_use.id/input, tool_result.tool_use_id/content/metadata + is_error.
        let template: Vec<ConversationEvent> =
            serde_json::from_str(include_str!("fixtures/follow_up_stored_events.json")).unwrap();
        let mut rows = vec![template[0].clone()];
        rows[0].content = "go".into();
        for (index, event) in exchanges.iter().enumerate() {
            let is_use = event.event_type == "tool_use";
            let mut row = template[if is_use { 1 } else { 2 }].clone();
            row.sequence = index as i32 + 2;
            row.tool_name = event.data["name"].as_str().map(str::to_owned);
            row.tool_use_id = event.data[if is_use { "id" } else { "tool_use_id" }]
                .as_str()
                .map(str::to_owned);
            row.tool_input = is_use.then(|| Box::new(event.data["input"].clone()));
            row.content = event.data["content"].as_str().unwrap_or("").into();
            row.metadata = (!is_use).then(|| {
                let mut metadata = event.data["metadata"]
                    .as_object()
                    .cloned()
                    .unwrap_or_default();
                metadata.insert("is_error".into(), event.data["is_error"].clone());
                Box::new(serde_json::Value::Object(metadata))
            });
            rows.push(row);
        }
        let mut answer = template[9].clone();
        answer.sequence = 6;
        answer.content = "done".into();
        rows.push(answer);
        let mut follow_up = rows[0].clone();
        follow_up.sequence = 7;
        follow_up.content = "follow up".into();
        rows.push(follow_up);
        let mut before = rows.clone();
        before.retain(|event| {
            !(event.event_type == EventType::ToolUse
                && event.tool_use_id.as_deref() == Some("duplicate"))
        });
        assert_eq!(
            normalize_history(&mut crate::history::rebuild_history(&before)),
            RepairCount {
                synthesized: 0,
                dropped: 1
            }
        );
        let mut rebuilt = crate::history::rebuild_history(&rows);
        assert_eq!(normalize_history(&mut rebuilt), RepairCount::default());
        assert_eq!(rebuilt[1].tool_calls.len(), 2);
        assert_eq!(rebuilt[1].tool_calls[1].arguments, calls[1].arguments);
        let mut live = requests[1].clone();
        live.messages
            .retain(|message| message.role != MessageRole::System);
        live.messages.push(ChatMessage::assistant("done"));
        live.messages.push(ChatMessage::user("follow up"));
        let mut replay = live.clone();
        replay.messages = rebuilt;
        assert_eq!(
            crate::providers::anthropic::build_request_body(&replay, false, false),
            crate::providers::anthropic::build_request_body(&live, false, false)
        );
        // Exercise all three healthy exchange shapes together at the same
        // second-turn boundary, retaining the actual stored hosted metadata.
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("fixtures/hosted_stored_events.json")).unwrap();
        let mut extra = Vec::new();
        for kind in ["hosted", "rejected"] {
            let stored: Vec<ConversationEvent> =
                serde_json::from_value(fixture[kind].clone()).unwrap();
            extra.extend_from_slice(&stored[1..3]);
        }
        rows.splice(1..1, extra);
        for (index, row) in rows.iter_mut().enumerate() {
            row.sequence = index as i32 + 1;
        }
        assert_eq!(
            normalize_history(&mut crate::history::rebuild_history(&rows)),
            RepairCount::default()
        );
    }

    #[tokio::test]
    async fn mercury_duplicate_ids_replay_keeps_results_paired_on_follow_up() {
        // Reconstructed, not a raw capture: #6028 observed web_search IDs;
        // Inception's ToolCallDelta documents id/type on the first chunk per
        // index, then nullable IDs and incremental arguments. Split names use
        // the Mercury handling in merge_tool_name (#2253).
        // https://docs.inceptionlabs.ai/api-reference/chat/create-a-chat-completion
        let fixture = include_str!("fixtures/mercury_duplicate_tool_ids.sse");
        let (tx, _rx) = mpsc::channel(32);
        let parsed = crate::sse::read_openai_sse_stream(
            futures::stream::iter([Ok::<_, std::io::Error>(fixture.as_bytes().to_vec())]),
            &tx,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        let calls = crate::providers::openai_api::convert_tool_calls(parsed.tool_calls);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].name, "web_search");
        assert_eq!(calls[1].name, "web_search");
        let (outcome, events, requests, _) = run(vec![
            Ok(response("", calls.clone())),
            // Mercury may reuse a name as ID in a later model response too.
            Ok(response("", calls)),
            Ok(response("Weather found.", Vec::new())),
        ])
        .await;
        outcome.unwrap();
        assert_eq!(requests.len(), 3);
        let mut ids = std::collections::HashSet::new();
        let history = &requests[2].messages;
        for assistant in history.iter().filter(|m| !m.tool_calls.is_empty()) {
            for call in &assistant.tool_calls {
                assert!(ids.insert(call.id.clone()), "duplicate ID: {}", call.id);
                let results: Vec<_> = history
                    .iter()
                    .filter(|m| {
                        m.role == MessageRole::Tool
                            && m.tool_call_id.as_deref() == Some(call.id.as_str())
                    })
                    .collect();
                assert_eq!(results.len(), 1, "one result per call");
                assert_eq!(
                    events
                        .iter()
                        .filter(|event| {
                            event.event_type == "tool_result"
                                && event.data["tool_use_id"] == call.id
                        })
                        .count(),
                    1,
                    "persisted result uses the same ID"
                );
            }
        }
        assert_eq!(ids.len(), 4);
        let body = crate::providers::openai_api::build_request_body(
            &requests[2],
            &crate::providers::openai_api::ChatCompletionsWire {
                merge_system_into_user: false,
                native_tools: true,
                max_tokens_field: "max_tokens",
                tool_choice_none: true,
                disable_streaming: false,
                openrouter_reasoning: false,
                replay_reasoning: false,
                reasoning_effort_wire: &|_| None,
            },
        );
        let messages = body["messages"].as_array().unwrap();
        for id in &ids {
            assert_eq!(
                messages
                    .iter()
                    .filter(|m| m["role"] == "tool" && m["tool_call_id"] == *id)
                    .count(),
                1
            );
            assert_eq!(
                messages
                    .iter()
                    .filter_map(|m| m["tool_calls"].as_array())
                    .flatten()
                    .filter(|call| call["id"] == *id)
                    .count(),
                1
            );
        }
        let mut normalized = history.clone();
        normalize_history(&mut normalized);
        assert_eq!(
            normalized.len(),
            history.len(),
            "all calls/results survive repair"
        );
    }

    #[tokio::test]
    async fn malformed_recall_json_returns_the_status_line_to_the_model_7719() {
        let tools = Arc::new(EchoTools {
            specs: vec![function_spec(crate::recall::RECALL_TOOL)],
            ..EchoTools::default()
        });
        let call = ToolCall {
            arguments: r#"{"query":"unfinished"#.into(),
            ..named_call("r1", crate::recall::RECALL_TOOL)
        };
        let (outcome, _, requests, _) = run_script_with_tools(
            vec![
                Ok(response("", vec![call])),
                Ok(response("done", Vec::new())),
            ],
            None,
            params(),
            tools.clone(),
        )
        .await;
        outcome.unwrap();
        let result = requests[1].messages.last().unwrap();
        assert_eq!(result.tool_call_id.as_deref(), Some("r1"));
        assert_eq!(result.role, MessageRole::Tool);
        assert!(!result.is_error);
        assert!(
            result
                .content
                .starts_with("[recall status=error origin=arguments]\ninvalid tool arguments:"),
            "{result:?}"
        );
        assert!(tools.executed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_tool_call_turn_runs_the_tool_and_feeds_its_result_to_the_next_request() {
        let call = ToolCall {
            id: "c1".into(),
            name: "echo".into(),
            arguments: r#"{"a":1}"#.into(),
            hosted: false,
            hosted_result: None,
        };
        let (outcome, events, requests, settled) = run(vec![
            Ok(response("", vec![call])),
            Ok(response("all done", Vec::new())),
        ])
        .await;
        outcome.unwrap();
        assert_eq!(settled, ["complete", "complete"]);
        assert_eq!(requests.len(), 2);
        let second = &requests[1].messages;
        let tool = second.last().expect("tool result is the last message");
        assert_eq!(tool.role, MessageRole::Tool);
        assert_eq!(tool.tool_call_id.as_deref(), Some("c1"));
        assert!(tool.content.starts_with("echo "));
        let kinds: Vec<&str> = events.iter().map(|e| e.event_type.as_str()).collect();
        assert!(kinds.contains(&"tool_use"));
        assert!(kinds.contains(&"tool_result"));
        assert_eq!(kinds.last(), Some(&"result"));
        let assistant = events
            .iter()
            .rev()
            .find(|event| event.event_type == "assistant")
            .expect("final assistant event");
        assert_eq!(assistant.data["message"]["content"][0]["text"], "all done");
    }

    /// #1314: each model call reports its full prompt as a context-usage event
    /// the moment the call returns, so a session mid-turn has a context fill
    /// before its turn-end `assistant`/`result` usage arrives.
    #[tokio::test]
    async fn each_model_call_reports_its_prompt_before_the_turn_ends() {
        let call = ToolCall {
            id: "c1".into(),
            name: "echo".into(),
            arguments: r#"{"a":1}"#.into(),
            hosted: false,
            hosted_result: None,
        };
        let usage = |prompt_tokens, completion_tokens| TokenUsage {
            prompt_tokens,
            completion_tokens,
            total_tokens: prompt_tokens + completion_tokens,
            ..TokenUsage::default()
        };
        let mut first = response("", vec![call]);
        first.usage = usage(1_000, 40);
        let mut second = response("all done", Vec::new());
        second.usage = usage(1_800, 60);
        let (outcome, events, _requests, _settled) = run(vec![Ok(first), Ok(second)]).await;
        outcome.unwrap();

        let reports: Vec<(u64, u64)> = events
            .iter()
            .filter(|event| event.event_type == CONTEXT_USAGE_STREAM_EVENT)
            .map(|event| {
                (
                    event.data["prompt_tokens"].as_u64().expect("prompt"),
                    event.data["output_tokens"].as_u64().expect("output"),
                )
            })
            .collect();
        assert_eq!(reports, [(1_000, 40), (1_800, 60)]);
        let first_report = events
            .iter()
            .position(|event| event.event_type == CONTEXT_USAGE_STREAM_EVENT)
            .expect("first report");
        let tool_use = events
            .iter()
            .position(|event| event.event_type == "tool_use")
            .expect("tool call");
        let turn_end = events
            .iter()
            .position(|event| event.event_type == "result")
            .expect("turn end");
        assert!(
            first_report < tool_use && tool_use < turn_end,
            "the first call reports while the turn is still running"
        );
    }

    /// #6179: the turn's `init` receipt names its step budget and launch kind.
    #[tokio::test]
    async fn the_init_receipt_names_the_step_budget_and_its_launch_kind() {
        for (kind, expected) in [(Some("issue_worker"), "issue_worker"), (None, "default")] {
            let params = LoopParams {
                max_iterations: 600,
                step_budget_kind: kind.map(str::to_string),
                ..params()
            };
            let (outcome, events, _requests, _settled) =
                run_script_with(vec![Ok(response("done", Vec::new()))], None, params).await;
            outcome.unwrap();
            let init = events
                .iter()
                .find(|event| event.event_type == "system" && event.data["subtype"] == "init")
                .expect("init receipt");
            assert_eq!(init.data["max_iterations"], 600);
            assert_eq!(init.data["step_budget_kind"], expected);
        }
    }

    #[tokio::test]
    async fn an_exhausted_iteration_budget_ends_with_the_limit_message() {
        let call = |n: u32| ToolCall {
            id: format!("c{n}"),
            name: "echo".into(),
            arguments: format!(r#"{{"n":{n}}}"#),
            hosted: false,
            hosted_result: None,
        };
        // Five steps: four tool-calling steps and a wrap-up step that still calls a tool.
        let results = (0..5).map(|n| Ok(response("", vec![call(n)]))).collect();
        let (outcome, events, _requests, _settled) = run(results).await;
        outcome.unwrap();
        let result = events.last().expect("result event");
        assert_eq!(result.event_type, "result");
        assert_eq!(result.data["stop_reason"], "iteration_limit");
    }

    fn function_spec(name: &str) -> HarnessToolSpec {
        HarnessToolSpec {
            name: name.into(),
            description: String::new(),
            parameters_json: "{}".into(),
            freeform: None,
            kind: HarnessToolSpecKind::Function,
        }
    }

    fn named_call(id: &str, name: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: format!(r#"{{"id":"{id}"}}"#),
            hosted: false,
            hosted_result: None,
        }
    }

    /// #6147: a turn at the step cap gets one bounded wrap-up step that offers only
    /// the handoff and wake tools. Both run; any other call on that step is refused,
    /// and no model call follows it.
    #[tokio::test]
    async fn a_turn_at_the_step_cap_can_publish_its_handoff_and_schedule_a_wake_then_stops() {
        let tools = Arc::new(EchoTools {
            specs: vec![
                function_spec("read_file"),
                function_spec("rsi_control_update_issue"),
                function_spec("schedule_wake"),
            ],
            ..EchoTools::default()
        });
        // max_iterations is 5: four reading steps, then the wrap-up step.
        let mut results: Vec<Result<ChatResponse, LoopFault>> = (0..4)
            .map(|n| {
                Ok(response(
                    "",
                    vec![named_call(&format!("r{n}"), "read_file")],
                ))
            })
            .collect();
        results.push(Ok(response(
            "",
            vec![
                named_call("handoff", "rsi_control_update_issue"),
                named_call("wake", "schedule_wake"),
                named_call("late", "read_file"),
            ],
        )));
        // Only requested if the loop ran past the cap.
        results.push(Ok(response("past the cap", Vec::new())));
        let (outcome, events, requests, _settled) =
            run_script_with_tools(results, None, params(), tools.clone()).await;
        outcome.unwrap();

        assert_eq!(
            requests.len(),
            5,
            "no model call runs past the wrap-up step"
        );
        assert_eq!(requests[3].tools.len(), 3, "ordinary steps keep every tool");
        let wrap_up = &requests[4];
        let offered: Vec<&str> = wrap_up
            .tools
            .iter()
            .map(|spec| spec.name.as_str())
            .collect();
        assert_eq!(offered, ["rsi_control_update_issue", "schedule_wake"]);
        assert!(!wrap_up.tool_choice_none);
        let prompt = &wrap_up.messages.last().expect("wrap-up prompt").content;
        assert!(prompt.contains("last permitted step"));
        assert!(prompt.contains("rsi_control_update_issue"));
        assert!(prompt.contains("schedule_wake"));

        let executed = tools.executed.lock().unwrap().clone();
        assert_eq!(
            executed,
            [
                "read_file",
                "read_file",
                "read_file",
                "read_file",
                "rsi_control_update_issue",
                "schedule_wake",
            ]
        );
        let late = events
            .iter()
            .find(|event| event.event_type == "tool_result" && event.data["tool_use_id"] == "late")
            .expect("the refused call still gets a result");
        assert_eq!(late.data["is_error"], true);
        assert!(
            late.data["content"]
                .as_str()
                .unwrap()
                .contains(WRAP_UP_TOOL_REFUSED)
        );
        let result = events.last().expect("result event");
        assert_eq!(result.event_type, "result");
        assert_eq!(result.data["stop_reason"], "iteration_limit");
    }

    /// #6147: a session without the handoff and wake tools keeps the tool-less
    /// wrap-up step (#1039).
    #[tokio::test]
    async fn a_wrap_up_without_handoff_tools_offers_no_tools() {
        let tools = Arc::new(EchoTools {
            specs: vec![function_spec("read_file")],
            ..EchoTools::default()
        });
        let mut results: Vec<Result<ChatResponse, LoopFault>> = (0..4)
            .map(|n| {
                Ok(response(
                    "",
                    vec![named_call(&format!("r{n}"), "read_file")],
                ))
            })
            .collect();
        results.push(Ok(response("summary", Vec::new())));
        let (outcome, _events, requests, _settled) =
            run_script_with_tools(results, None, params(), tools).await;
        outcome.unwrap();
        assert_eq!(requests.len(), 5);
        assert_eq!(requests[3].tools.len(), 1);
        assert!(requests[4].tools.is_empty());
        let prompt = &requests[4].messages.last().expect("wrap-up prompt").content;
        assert_eq!(prompt, ITERATION_LIMIT_WRAP_UP_PROMPT);
    }

    /// #7504: every admitted call records its front and every response with calls
    /// records the tools it called; the deliberate wrap-up narrowing is the one
    /// front change after the first request, named with its cause.
    #[tokio::test]
    async fn each_call_records_its_front_and_the_wrap_up_change_names_its_cause() {
        use rsi_common::model_request_front::FrontChange;
        let tools = Arc::new(EchoTools {
            specs: vec![function_spec("read_file")],
            ..EchoTools::default()
        });
        let mut results: Vec<Result<ChatResponse, LoopFault>> = (0..4)
            .map(|n| {
                Ok(response(
                    "",
                    vec![named_call(&format!("r{n}"), "read_file")],
                ))
            })
            .collect();
        results.push(Ok(response("summary", Vec::new())));
        let fronts = Arc::new(Mutex::new(Vec::new()));
        let model = ScriptedModel {
            results: Mutex::new(results.into()),
            partials: None,
            requests: Arc::new(Mutex::new(Vec::new())),
            settled: Arc::new(Mutex::new(Vec::new())),
            journal: Arc::new(Mutex::new(Vec::new())),
            summary: None,
            fronts: Arc::clone(&fronts),
            single_request: false,
            output_token_caps: None,
        };
        let (tx, _rx) = mpsc::channel(256);
        run_loop(&model, tools, params(), tx, CancellationToken::new(), None)
            .await
            .unwrap();
        let recorded = fronts.lock().unwrap().clone();
        let called = recorded
            .iter()
            .filter(|telemetry| {
                **telemetry == CallTelemetry::CalledTools(vec!["read_file".to_string()])
            })
            .count();
        assert_eq!(called, 4, "each read_file response records its call");
        let fronts: Vec<_> = recorded
            .into_iter()
            .filter_map(|telemetry| match telemetry {
                CallTelemetry::Front(front) => Some(front),
                CallTelemetry::CalledTools(_) => None,
            })
            .collect();
        let changes: Vec<Option<FrontChange>> = fronts.iter().map(|f| f.change).collect();
        assert_eq!(
            changes,
            [
                Some(FrontChange::Initial),
                None,
                None,
                None,
                Some(FrontChange::WrapUp)
            ]
        );
        let counts: Vec<u32> = fronts.iter().map(|f| f.tool_count).collect();
        assert_eq!(counts, [1, 1, 1, 1, 0]);
        assert_eq!(fronts[0].tool_names, Some(vec!["read_file".to_string()]));
        assert_eq!(fronts[4].tool_names, Some(Vec::new()));
        assert_ne!(fronts[3].fingerprint, fronts[4].fingerprint);
    }

    /// #4436: a well-formed bound-worker handoff call.
    fn handoff_call(id: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: ISSUE_HANDOFF_TOOL.into(),
            arguments: json!({
                "display_number": 4436,
                "expected_row_version": 1,
                "idempotency_key": id,
                "handoff": "PIPELINE HANDOFF — REVIEW:\nREVIEW verdict=APPROVE",
            })
            .to_string(),
            hosted: false,
            hosted_result: None,
        }
    }

    /// #4436: an Issue-bound session with the handoff, wake and one work tool.
    fn bound_tools(refused: Vec<&'static str>) -> Arc<EchoTools> {
        Arc::new(EchoTools {
            specs: vec![
                function_spec("read_file"),
                function_spec(ISSUE_HANDOFF_TOOL),
                function_spec(WAKE_TOOL),
            ],
            requires_handoff: true,
            refused,
            ..EchoTools::default()
        })
    }

    fn handoff_gate_statuses(events: &[StreamEvent]) -> Vec<String> {
        events
            .iter()
            .filter(|event| event.event_type == HANDOFF_GATE_STREAM_EVENT)
            .map(|event| {
                event.data["status"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect()
    }

    fn final_reply_text(events: &[StreamEvent]) -> String {
        let reply = events
            .iter()
            .rev()
            .find(|event| event.event_type == "assistant")
            .expect("a final assistant reply");
        reply.data["message"]["content"]
            .as_array()
            .expect("content blocks")
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect()
    }

    const CLAIMED: &str = "I've published the review to Issue #6251 with an APPROVE verdict.";

    /// #4436 acceptance: a bound turn that ends with prose only, never calling the
    /// handoff tool, gets exactly one bounded reminder step; a reminder that is
    /// prose again settles `handoff_missing` and makes no further model call.
    #[tokio::test]
    async fn a_prose_only_bound_turn_gets_one_reminder_then_settles_handoff_missing() {
        let tools = bound_tools(Vec::new());
        let results = vec![
            Ok(response(CLAIMED, Vec::new())),
            Ok(response("Done, the handoff is published.", Vec::new())),
            // Only requested if the gate reminded twice.
            Ok(response("third call", Vec::new())),
        ];
        let (outcome, events, requests, _settled) =
            run_script_with_tools(results, None, params(), tools.clone()).await;
        outcome.unwrap();

        assert_eq!(requests.len(), 2, "exactly one reminder step");
        let reminder = &requests[1];
        let offered: Vec<&str> = reminder
            .tools
            .iter()
            .map(|spec| spec.name.as_str())
            .collect();
        assert_eq!(offered, [ISSUE_HANDOFF_TOOL, WAKE_TOOL]);
        let prompt = &reminder.messages.last().expect("reminder prompt").content;
        assert!(prompt.contains("handoff gate"), "{prompt}");
        assert!(prompt.contains(HANDOFF_MISSING), "{prompt}");
        let claim = &reminder.messages[reminder.messages.len() - 2];
        assert_eq!(claim.role, MessageRole::Assistant);
        assert_eq!(claim.content, CLAIMED);

        assert_eq!(handoff_gate_statuses(&events), ["reminded", "missing"]);
        let text = final_reply_text(&events);
        assert!(text.contains(HANDOFF_MISSING), "{text}");
        assert!(text.contains("Done, the handoff is published."), "{text}");
        let result = events.last().expect("result event");
        assert_eq!(result.event_type, "result");
        assert_eq!(result.data["stop_reason"], HANDOFF_MISSING);
        assert!(tools.executed.lock().unwrap().is_empty());
    }

    /// #4436 acceptance: when the reminder step publishes, the turn ends with the
    /// model's held reply as an ordinary `end_turn`, with no further model call.
    #[tokio::test]
    async fn a_reminder_step_that_publishes_ends_the_turn_with_the_held_reply() {
        let tools = bound_tools(Vec::new());
        let results = vec![
            Ok(response(CLAIMED, Vec::new())),
            Ok(response("", vec![handoff_call("late-handoff")])),
            Ok(response("past the reminder", Vec::new())),
        ];
        let (outcome, events, requests, _settled) =
            run_script_with_tools(results, None, params(), tools.clone()).await;
        outcome.unwrap();

        assert_eq!(
            requests.len(),
            2,
            "the reminder step is the last model call"
        );
        assert_eq!(*tools.executed.lock().unwrap(), [ISSUE_HANDOFF_TOOL]);
        assert_eq!(handoff_gate_statuses(&events), ["reminded", "published"]);
        assert_eq!(final_reply_text(&events), CLAIMED);
        let result = events.last().expect("result event");
        assert_eq!(result.data["stop_reason"], "end_turn");
    }

    /// #4436: a bound turn that published its handoff settles exactly as before:
    /// no reminder, no gate event, `end_turn` with the model's reply.
    #[tokio::test]
    async fn a_bound_turn_that_published_its_handoff_is_unchanged() {
        let tools = bound_tools(Vec::new());
        let results = vec![
            Ok(response("", vec![handoff_call("handoff")])),
            Ok(response(CLAIMED, Vec::new())),
            Ok(response("past the reply", Vec::new())),
        ];
        let (outcome, events, requests, _settled) =
            run_script_with_tools(results, None, params(), tools).await;
        outcome.unwrap();

        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].tools.len(), 3, "no bounded step");
        assert!(handoff_gate_statuses(&events).is_empty());
        assert_eq!(final_reply_text(&events), CLAIMED);
        assert_eq!(events.last().unwrap().data["stop_reason"], "end_turn");
    }

    /// #4436: a turn that parks on an armed wake is not final; it is not reminded.
    #[tokio::test]
    async fn a_bound_turn_that_armed_a_wake_is_not_reminded() {
        let tools = bound_tools(Vec::new());
        let results = vec![
            Ok(response("", vec![named_call("wake", WAKE_TOOL)])),
            Ok(response("Waiting on the scoped_test job.", Vec::new())),
        ];
        let (outcome, events, requests, _settled) =
            run_script_with_tools(results, None, params(), tools).await;
        outcome.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(handoff_gate_statuses(&events).is_empty());
        assert_eq!(events.last().unwrap().data["stop_reason"], "end_turn");
    }

    /// #4436: a session with no live Issue binding keeps today's turn: a
    /// prose-only reply ends it at once.
    #[tokio::test]
    async fn an_unbound_session_is_not_gated() {
        let tools = Arc::new(EchoTools {
            specs: vec![function_spec(ISSUE_HANDOFF_TOOL), function_spec(WAKE_TOOL)],
            ..EchoTools::default()
        });
        let results = vec![
            Ok(response(CLAIMED, Vec::new())),
            Ok(response("second call", Vec::new())),
        ];
        let (outcome, events, requests, _settled) =
            run_script_with_tools(results, None, params(), tools).await;
        outcome.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(handoff_gate_statuses(&events).is_empty());
        assert_eq!(final_reply_text(&events), CLAIMED);
        assert_eq!(events.last().unwrap().data["stop_reason"], "end_turn");
    }

    /// #4436: a refused handoff call is not a publication, and the reminder step
    /// runs only the handoff and wake tools; a reminder whose handoff is refused
    /// again settles `handoff_missing`.
    #[tokio::test]
    async fn a_refused_handoff_is_not_a_publication() {
        let tools = bound_tools(vec![ISSUE_HANDOFF_TOOL]);
        let results = vec![
            Ok(response("", vec![handoff_call("first")])),
            Ok(response(CLAIMED, Vec::new())),
            Ok(response(
                "",
                vec![handoff_call("again"), named_call("work", "read_file")],
            )),
            Ok(response("past the reminder", Vec::new())),
        ];
        let (outcome, events, requests, _settled) =
            run_script_with_tools(results, None, params(), tools.clone()).await;
        outcome.unwrap();

        assert_eq!(requests.len(), 3);
        assert_eq!(
            *tools.executed.lock().unwrap(),
            [ISSUE_HANDOFF_TOOL, ISSUE_HANDOFF_TOOL]
        );
        let work = events
            .iter()
            .find(|event| event.event_type == "tool_result" && event.data["tool_use_id"] == "work")
            .expect("the refused call still gets a result");
        assert!(
            work.data["content"]
                .as_str()
                .unwrap()
                .contains(WRAP_UP_TOOL_REFUSED)
        );
        assert_eq!(handoff_gate_statuses(&events), ["reminded", "missing"]);
        let text = final_reply_text(&events);
        assert!(text.contains(CLAIMED), "{text}");
        assert_eq!(events.last().unwrap().data["stop_reason"], HANDOFF_MISSING);
    }

    #[test]
    fn handoff_publication_is_read_from_the_tool_input_or_the_cli_verb() {
        let handoff = json!({"display_number": 1, "handoff": "text"});
        assert!(publishes_issue_handoff(ISSUE_HANDOFF_TOOL, &handoff, ""));
        // A shared (duplicate) call reads its raw arguments.
        assert!(publishes_issue_handoff(
            ISSUE_HANDOFF_TOOL,
            &serde_json::Value::Null,
            &handoff.to_string()
        ));
        let assignee_only = json!({"display_number": 1, "assignee": "me", "handoff": " "});
        assert!(!publishes_issue_handoff(
            ISSUE_HANDOFF_TOOL,
            &assignee_only,
            ""
        ));
        let shell = r#"{"command":"seed-rpc AgentUpdateIssue --params '{\"display_number\":1,\"handoff\":\"x\"}'"}"#;
        assert!(publishes_issue_handoff("shell", &json!({}), shell));
        assert!(!publishes_issue_handoff(
            "shell",
            &json!({}),
            r#"{"command":"ls"}"#
        ));
    }

    fn length_stop(content: &str) -> ChatResponse {
        ChatResponse {
            stop_reason: Some("length".into()),
            reasoning_content: Some("thinking".into()),
            ..response(content, Vec::new())
        }
    }

    #[tokio::test]
    async fn the_loop_reports_a_tool_call_cut_at_the_output_limit() {
        for stop_reason in ["max_tokens", "length"] {
            let call = ToolCall {
                arguments: r#"{"text":"unfinished"#.into(),
                ..echo_call(1)
            };
            let stopped = ChatResponse {
                stop_reason: Some(stop_reason.into()),
                ..response("", vec![call])
            };
            let (outcome, _, requests, settled) =
                run(vec![Ok(stopped), Ok(response("done", Vec::new()))]).await;
            let error = outcome.unwrap_err();
            let provider = error.provider_error().unwrap();
            assert_eq!(provider.detail_code, "tool_call_output_cut");
            assert!(provider.reason().contains(
                "output cut at max_tokens inside a tool call; retry with a shorter argument or a file"
            ));
            assert_eq!(requests.len(), 1);
            assert_eq!(settled, ["complete"]);
        }
    }

    /// #4028: a length stop with no tool call is a forced stop mid-task. The
    /// truncated turn is discarded and the step re-requested with a larger cap,
    /// a lower effort and a nudge to act; the next call's tool call continues
    /// the task.
    #[tokio::test]
    async fn a_length_stop_with_no_tool_call_continues_the_loop() {
        let mut first = length_stop("");
        first.usage.completion_tokens = 8192;
        first.usage.reasoning_tokens = 8192;
        let params = LoopParams {
            reasoning_effort: Some("high".into()),
            ..params()
        };
        let (outcome, events, requests, _settled) = run_script_with(
            vec![
                Ok(first),
                Ok(response("", vec![echo_call(1)])),
                Ok(response("all done", Vec::new())),
            ],
            None,
            params,
        )
        .await;
        outcome.unwrap();
        assert_eq!(requests.len(), 3);
        // Call 1 is the normal call.
        assert_eq!(requests[0].max_tokens, Some(8192));
        assert_eq!(requests[0].reasoning_effort.as_deref(), Some("high"));
        // Call 2 recovers: larger cap, lower effort, nudge, truncated turn gone.
        assert_eq!(requests[1].max_tokens, Some(32_768));
        assert_eq!(requests[1].reasoning_effort.as_deref(), Some("low"));
        let nudge = requests[1].messages.last().expect("nudge");
        assert_eq!(nudge.role, MessageRole::User);
        assert_eq!(nudge.content, LENGTH_ACT_RETRY_PROMPT);
        assert!(
            !requests[1]
                .messages
                .iter()
                .any(|message| message.role == MessageRole::Assistant)
        );
        // The tool call ran, and the task went on to a normal final answer.
        assert_eq!(
            requests[2].messages.last().map(|m| m.role),
            Some(MessageRole::Tool)
        );
        assert_eq!(requests[2].max_tokens, Some(8192));
        assert_eq!(requests[2].reasoning_effort.as_deref(), Some("high"));
        let retries: Vec<_> = events
            .iter()
            .filter(|event| event.event_type == LENGTH_ACT_RETRY_STREAM_EVENT)
            .collect();
        assert_eq!(retries.len(), 1);
        assert_eq!(retries[0].data["attempt"], 1);
        assert_eq!(retries[0].data["reasoning_tokens"], 8192);
        assert!(
            !events
                .iter()
                .any(|event| event.event_type == FINAL_ANSWER_RETRY_STREAM_EVENT)
        );
        let assistant = events
            .iter()
            .rev()
            .find(|event| event.event_type == "assistant")
            .expect("final assistant event");
        assert_eq!(assistant.data["message"]["content"][0]["text"], "all done");
        let result = events.last().expect("result event");
        assert_eq!(result.data["stop_reason"], "end_turn");
    }

    // #9142: a single-request session ends on an output-limit stop with a typed reason and sends no second request.
    #[tokio::test]
    async fn a_single_request_session_ends_no_answer_on_an_output_limit_stop_9142() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let model = ScriptedModel {
            results: Mutex::new(vec![Ok(length_stop("")), Ok(response("late", Vec::new()))].into()),
            partials: None,
            requests: Arc::clone(&requests),
            settled: Arc::new(Mutex::new(Vec::new())),
            journal: Arc::new(Mutex::new(Vec::new())),
            summary: None,
            fronts: Arc::default(),
            single_request: true,
            output_token_caps: None,
        };
        let (tx, mut rx) = mpsc::channel(256);
        run_loop(
            &model,
            Arc::new(EchoTools::default()),
            params(),
            tx,
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert_eq!(requests.lock().unwrap().len(), 1);
        assert!(events.iter().all(|e| {
            e.event_type != LENGTH_ACT_RETRY_STREAM_EVENT
                && e.event_type != FINAL_ANSWER_RETRY_STREAM_EVENT
        }));
        let result = events.last().expect("result event");
        assert_eq!(
            result.data["stop_reason"],
            rsi_common::bench_profile::EVIDENCE_ONLY_NO_ANSWER
        );
    }

    // #9671: profile output caps control normal, length-stop recovery and final-answer retry calls, including values below 8,192 or above 32,768.
    #[tokio::test]
    async fn profile_output_token_caps_govern_normal_recovery_and_final_answer_calls_9671() {
        for (caps, expected_normal, expected_recovery) in [
            ((713, 713), 713, 713),
            ((4_096, 16_384), 4_096, 16_384),
            ((8_192, 65_536), 8_192, 65_536),
        ] {
            let requests = Arc::new(Mutex::new(Vec::new()));
            let model = ScriptedModel {
                results: Mutex::new(
                    vec![
                        Ok(length_stop("")),
                        Ok(length_stop("")),
                        Ok(length_stop("")),
                        Ok(response("done", Vec::new())),
                    ]
                    .into(),
                ),
                partials: None,
                requests: Arc::clone(&requests),
                settled: Arc::new(Mutex::new(Vec::new())),
                journal: Arc::new(Mutex::new(Vec::new())),
                summary: None,
                fronts: Arc::default(),
                single_request: false,
                output_token_caps: Some(caps),
            };
            let (tx, _rx) = mpsc::channel(256);
            run_loop(
                &model,
                Arc::new(EchoTools::default()),
                params(),
                tx,
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
            let sent = requests.lock().unwrap();
            assert_eq!(sent.len(), 4, "{caps:?}");
            assert_eq!(sent[0].max_tokens, Some(expected_normal), "{caps:?}");
            assert_eq!(sent[1].max_tokens, Some(expected_recovery), "{caps:?}");
            assert_eq!(sent[2].max_tokens, Some(expected_recovery), "{caps:?}");
            assert_eq!(sent[3].max_tokens, Some(expected_recovery), "{caps:?}");
        }
    }

    /// #4028: recoveries are bounded; a tool call resets the count, and once the
    /// act retries are spent the #1061 final-answer retry takes over.
    #[tokio::test]
    async fn length_recoveries_are_bounded_then_fall_back_to_the_final_answer_retry() {
        let (outcome, events, requests, _settled) = run(vec![
            Ok(response("", vec![echo_call(1)])),
            Ok(length_stop("")),
            Ok(length_stop("")),
            Ok(length_stop("")),
            Ok(response("the answer", Vec::new())),
        ])
        .await;
        outcome.unwrap();
        assert_eq!(requests.len(), 5);
        let count = |kind: &str| events.iter().filter(|e| e.event_type == kind).count();
        assert_eq!(count(LENGTH_ACT_RETRY_STREAM_EVENT), 2);
        assert_eq!(count(FINAL_ANSWER_RETRY_STREAM_EVENT), 1);
        assert_eq!(
            requests[4].messages.last().map(|m| m.content.as_str()),
            Some(FINAL_ANSWER_RETRY_PROMPT)
        );

        // A tool call between two length stops resets the count.
        let (outcome, events, requests, _settled) = run_script_with(
            vec![
                Ok(length_stop("")),
                Ok(length_stop("")),
                Ok(response("", vec![echo_call(1)])),
                Ok(length_stop("")),
                Ok(response("", vec![echo_call(2)])),
                Ok(response("done", Vec::new())),
            ],
            None,
            LoopParams {
                max_iterations: 10,
                ..params()
            },
        )
        .await;
        outcome.unwrap();
        assert_eq!(requests.len(), 6);
        assert_eq!(
            events
                .iter()
                .filter(|e| e.event_type == LENGTH_ACT_RETRY_STREAM_EVENT)
                .count(),
            3
        );
        assert!(
            !events
                .iter()
                .any(|e| e.event_type == FINAL_ANSWER_RETRY_STREAM_EVENT)
        );
    }

    /// #4028: a length stop that still produced text is a reply, not a lost turn.
    #[tokio::test]
    async fn a_length_stop_with_text_still_ends_the_turn() {
        let (outcome, events, requests, _settled) =
            run(vec![Ok(length_stop("partial answer"))]).await;
        outcome.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(
            !events
                .iter()
                .any(|e| e.event_type == LENGTH_ACT_RETRY_STREAM_EVENT)
        );
    }

    #[test]
    fn the_recovery_cap_follows_the_knob_and_the_spend_reserve_covers_it() {
        let history = vec![ChatMessage::user("go")];
        let normal_cap = call_output_token_cap_for(None);
        assert_eq!(
            request_max_tokens_for(&history, 100_000, normal_cap, false, None),
            8192
        );
        assert_eq!(
            request_max_tokens_for(&history, 100_000, normal_cap, false, Some(65_536)),
            65_536
        );
        // Never below the normal ceiling, and never past the remaining window.
        assert_eq!(
            request_max_tokens_for(&history, 100_000, normal_cap, false, Some(1024)),
            8192
        );
        assert!(request_max_tokens_for(&history, 20_000, normal_cap, false, Some(65_536)) < 20_000);
        assert_eq!(max_call_output_tokens(None, None), 32_768);
        assert_eq!(max_call_output_tokens(None, Some(65_536)), 65_536);
        assert_eq!(max_call_output_tokens(Some(16_384), Some(2048)), 32_768);
        assert_eq!(lowered_effort(Some("high")), "low");
        assert_eq!(lowered_effort(None), "low");
        assert_eq!(lowered_effort(Some("minimal")), "minimal");
    }

    #[test]
    fn fable_messages_tool_steps_get_more_output_within_the_reserved_cap() {
        let history = vec![ChatMessage::user("go")];
        let normal_cap = call_output_token_cap_for(None);
        let fable_cap = tool_step_output_token_cap(normal_cap, "anthropic", "claude-fable-5-2");
        assert_eq!(fable_cap, 32_768);
        assert_eq!(
            request_max_tokens_for(&history, 100_000, fable_cap, false, None),
            fable_cap
        );
        assert!(request_max_tokens_for(&history, 20_000, fable_cap, false, None) < 20_000);
        assert!(fable_cap <= max_call_output_tokens(None, None));
        assert_eq!(
            tool_step_output_token_cap(normal_cap, "openai", "claude-fable-5-2"),
            normal_cap
        );
        assert_eq!(
            tool_step_output_token_cap(normal_cap, "anthropic", "claude-haiku-4-5"),
            normal_cap
        );
    }
    #[tokio::test]
    async fn a_non_retryable_provider_failure_is_reported_and_returned_unchanged() {
        let error = ProviderError {
            class: crate::errors::ProviderErrorClass::Auth,
            http_status: Some(401),
            retry_after_ms: None,
            detail_code: DetailCode::InvalidKey,
            error_type: None,
            safe_phrase: None,
        };
        let (outcome, events, requests, settled) =
            run(vec![Err(LoopFault::provider(error.clone())
                .with_provider_message(Some(
                    "messages.3.content.1: rejected prompt `private prompt echoed by the provider`",
                )))])
            .await;
        let fault = outcome.unwrap_err();
        assert_eq!(fault.provider_error(), Some(&error));
        assert_eq!(requests.len(), 1);
        assert_eq!(settled, ["fail:invalid_key"]);
        let reported = events
            .iter()
            .find(|event| event.event_type == "provider_error")
            .expect("provider_error event");
        assert_eq!(reported.data["detail_code"], "invalid_key");
        assert_eq!(
            reported.data["provider_message"],
            "messages.3.content.1: rejected prompt <quoted>"
        );
        assert_eq!(
            fault.provider_message(),
            Some("messages.3.content.1: rejected prompt <quoted>")
        );
    }

    fn long_history_params(pairs: usize) -> LoopParams {
        let mut history = vec![ChatMessage::system("system"), ChatMessage::user("the task")];
        for n in 0..pairs {
            history.push(ChatMessage::assistant(&format!("step {n}")));
            history.push(ChatMessage::user(&format!("continue {n}")));
        }
        LoopParams {
            conversation_history: Some(history),
            ..params()
        }
    }

    fn compactions(events: &[StreamEvent]) -> usize {
        events
            .iter()
            .filter(|event| event.event_type == COMPACTION_STREAM_EVENT)
            .count()
    }

    fn echo_call(n: u32) -> ToolCall {
        ToolCall {
            id: format!("c{n}"),
            name: "echo".into(),
            arguments: format!(r#"{{"n":{n}}}"#),
            hosted: false,
            hosted_result: None,
        }
    }

    fn tool_history_params(exchanges: usize, evict: bool) -> LoopParams {
        let mut history = vec![ChatMessage::system("system"), ChatMessage::user("the task")];
        for n in 0..exchanges {
            let mut call = ChatMessage::assistant("");
            call.tool_calls.push(ToolCall {
                id: format!("h{n}"),
                name: "read_file".into(),
                arguments: "{}".into(),
                hosted: false,
                hosted_result: None,
            });
            history.push(call);
            history.push(ChatMessage::tool_result(format!("h{n}"), "x".repeat(3_200)));
        }
        let mut compaction = CompactionPolicy::default().with_evict(evict);
        if let Some(config) = compaction.evict.as_mut() {
            config.keep_recent_results = 2;
            config.min_clear_tokens = 200;
        }
        LoopParams {
            conversation_history: Some(history),
            compact_budget: Some(10_000),
            compaction,
            ..params()
        }
    }

    fn events_of<'a>(events: &'a [StreamEvent], kind: &str) -> Vec<&'a StreamEvent> {
        events
            .iter()
            .filter(|event| event.event_type == kind)
            .collect()
    }

    /// #7960: one pass stubs the oldest results, never the calls, and the usage events report cache share.
    #[tokio::test]
    async fn eviction_stubs_old_results_once_ahead_of_tier_one_and_reports_cache_share_7960() {
        let mut first = response("", vec![echo_call(1)]);
        first.usage.prompt_tokens = 5_000;
        first.usage.cache_read_tokens = 4_000;
        let mut second = response("done", Vec::new());
        second.usage.prompt_tokens = 5_100;
        second.usage.cache_read_tokens = 4_080;
        let (outcome, events, requests, _settled) = run_script_with(
            vec![Ok(first), Ok(second)],
            None,
            tool_history_params(8, true),
        )
        .await;
        outcome.unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(compactions(&events), 0);
        let sent = &requests[0].messages;
        let stubs: Vec<usize> = (0..sent.len())
            .filter(|&at| sent[at].content.starts_with(crate::eviction::STUB_PREFIX))
            .collect();
        assert!(stubs.len() >= 2, "{stubs:?}");
        assert_eq!(stubs[0], 3, "the oldest result goes first");
        assert!(sent[2].tool_calls.len() == 1, "calls are never touched");
        assert_eq!(sent[0].content, "system");
        assert_eq!(events_of(&events, EVICTION_STREAM_EVENT).len(), 1);
        let usage = events_of(&events, CONTEXT_USAGE_STREAM_EVENT);
        assert_eq!(usage.len(), 2);
        assert_eq!(usage[0].data["after_rewrite"], "eviction");
        assert_eq!(usage[0].data["cache_read_permille"], 800);
        assert!(usage[0].data["previous_cache_read_permille"].is_null());
        assert!(usage[1].data["after_rewrite"].is_null());
        assert_eq!(usage[1].data["previous_cache_read_permille"], 800);
    }

    /// #7960: without the switch the loop keeps every result and reports no rewrite.
    #[tokio::test]
    async fn without_the_evict_switch_every_result_is_kept_7960() {
        let (outcome, events, requests, _settled) = run_script_with(
            vec![Ok(response("done", Vec::new()))],
            None,
            tool_history_params(8, false),
        )
        .await;
        outcome.unwrap();
        assert!(
            requests[0]
                .messages
                .iter()
                .all(|m| !m.content.starts_with(crate::eviction::STUB_PREFIX))
        );
        assert!(events_of(&events, EVICTION_STREAM_EVENT).is_empty());
    }

    /// #3166: the provider's reported prompt tokens drive the trigger even when
    /// the text estimate is tiny.
    #[tokio::test]
    async fn provider_reported_prompt_tokens_over_the_budget_trigger_compaction() {
        for (reported, expected) in [(2_000, 0), (12_000, 1)] {
            let mut first = response("", vec![echo_call(1)]);
            first.usage.prompt_tokens = reported;
            let mut params = long_history_params(30);
            params.compact_budget = Some(10_000);
            let (outcome, events, requests, _settled) = run_script_with(
                vec![Ok(first), Ok(response("done", Vec::new()))],
                None,
                params,
            )
            .await;
            outcome.unwrap();
            assert_eq!(requests.len(), 2);
            assert_eq!(
                compactions(&events),
                expected,
                "reported {reported} against a 10k budget"
            );
            if expected == 1 {
                assert!(requests[1].messages.len() < requests[0].messages.len());
            }
        }
    }

    /// #7499: a large schema revealed by a search after the provider's report is
    /// in the next step's compaction preflight. The reported prefix sits under the
    /// trigger; the unchanged roster stays under it, and the expanded one is over.
    #[tokio::test]
    async fn a_schema_revealed_by_search_counts_in_the_next_preflight_7499() {
        for (reveal, expected) in [(false, 0), (true, 1)] {
            let mut first = response("", vec![echo_call(1)]);
            first.usage.prompt_tokens = 8_000;
            let mut params = long_history_params(30);
            params.compact_budget = Some(10_000);
            let large = HarnessToolSpec {
                description: "d".repeat(16_000),
                ..function_spec("mcp__docs__large")
            };
            let tools = EchoTools {
                specs: vec![function_spec("echo")],
                reveals: reveal.then_some(("echo", large)),
                ..EchoTools::default()
            };
            let (outcome, events, requests, _settled) = run_script_with_tools(
                vec![Ok(first), Ok(response("done", Vec::new()))],
                None,
                params,
                Arc::new(tools),
            )
            .await;
            outcome.unwrap();
            assert_eq!(requests.len(), 2);
            assert_eq!(compactions(&events), expected, "revealed {reveal}");
            assert_eq!(requests[1].tools.len(), 1 + usize::from(reveal));
        }
    }

    /// #7546: a deferring route sends a large deferred catalog, which the
    /// provider keeps out of context, so the compaction check does not count it.
    /// One deferred schema (about 4k tokens) would put the reported 8k prefix
    /// over the 10k budget as growth on the second step; four would also put
    /// the first step's estimate over it.
    #[tokio::test]
    async fn a_deferred_catalog_stays_out_of_the_compaction_measure_7546() {
        let deferred = |n: usize| HarnessToolSpec {
            description: "d".repeat(16_000),
            kind: HarnessToolSpecKind::Deferred,
            ..function_spec(&format!("mcp__docs__hidden_{n}"))
        };
        for catalog in [1, 4] {
            let mut first = response("", vec![echo_call(1)]);
            first.usage.prompt_tokens = 8_000;
            let mut params = long_history_params(30);
            params.model = "deferring-model".into();
            params.compact_budget = Some(10_000);
            let tools = EchoTools {
                specs: vec![function_spec("echo")],
                deferred: (0..catalog).map(deferred).collect(),
                ..EchoTools::default()
            };
            let (outcome, events, requests, _settled) = run_script_with_tools(
                vec![Ok(first), Ok(response("done", Vec::new()))],
                None,
                params,
                Arc::new(tools),
            )
            .await;
            outcome.unwrap();
            assert_eq!(requests.len(), 2);
            assert_eq!(compactions(&events), 0, "deferred catalog of {catalog}");
            for request in &requests {
                assert_eq!(request.tools.len(), 1 + catalog);
                assert_eq!(request.tools[catalog].kind, HarnessToolSpecKind::Deferred);
            }
            assert!(requests[1].messages.len() > requests[0].messages.len());
        }
    }

    /// #7546: after a report the live count does not grow with the deferred
    /// catalog the next request carries.
    #[test]
    fn live_tokens_after_a_report_ignore_the_deferred_catalog_7546() {
        let history = long_history_params(30).conversation_history.unwrap();
        let catalog = |hidden: usize| {
            let mut specs = vec![function_spec("echo")];
            specs.extend((0..hidden).map(|n| HarnessToolSpec {
                description: "d".repeat(16_000),
                kind: HarnessToolSpecKind::Deferred,
                ..function_spec(&format!("hidden_{n}"))
            }));
            specs
        };
        let mut measure = ContextMeasure {
            tool_spec_tokens: context_tool_spec_tokens(&catalog(0)),
            ..ContextMeasure::default()
        };
        measure.record_report(8_000, &history);
        let reported = measure.live_tokens(&history);
        assert_eq!(reported, 8_000);
        for hidden in [1, 4, 32] {
            measure.tool_spec_tokens = context_tool_spec_tokens(&catalog(hidden));
            assert_eq!(measure.live_tokens(&history), reported, "{hidden} hidden");
        }
    }

    /// #3199: the policy on `LoopParams` reaches the loop's trigger and its kept
    /// tail; the default policy leaves a 62-message history alone.
    #[tokio::test]
    async fn the_loop_compacts_under_its_params_policy() {
        let run = |compaction: CompactionPolicy| async move {
            let mut params = long_history_params(30);
            params.compaction = compaction;
            let (outcome, events, requests, _settled) =
                run_script_with(vec![Ok(response("done", Vec::new()))], None, params).await;
            outcome.unwrap();
            (compactions(&events), requests[0].messages.len())
        };
        let (count, full) = run(CompactionPolicy::default()).await;
        assert_eq!(count, 0);
        assert!(full >= 62, "{full}");
        let (count, sent) = run(CompactionPolicy {
            message_trigger: 40,
            keep_recent: 6,
            ..CompactionPolicy::default()
        })
        .await;
        assert_eq!(count, 1);
        // system, the task, the latest instruction or summary, then the kept tail.
        assert!(
            sent <= 3 + 6 + 2,
            "{sent} of {full} messages sent after compaction"
        );
    }

    /// #3166: an edit-heavy history (large tool-call arguments, short content)
    /// compacts at the budget on the first step, before any provider report.
    #[tokio::test]
    async fn an_edit_heavy_history_compacts_at_the_budget() {
        let mut history = vec![ChatMessage::system("system"), ChatMessage::user("the task")];
        for n in 0..30 {
            let mut assistant = ChatMessage::assistant("");
            assistant.tool_calls.push(ToolCall {
                id: format!("h{n}"),
                name: "apply_patch".into(),
                arguments: "p".repeat(4_000),
                hosted: false,
                hosted_result: None,
            });
            history.push(assistant);
            history.push(ChatMessage::tool_result(format!("h{n}"), "ok"));
        }
        let mut params = params();
        params.conversation_history = Some(history);
        params.compact_budget = Some(20_000);
        let (outcome, events, requests, _settled) =
            run_script_with(vec![Ok(response("done", Vec::new()))], None, params).await;
        outcome.unwrap();
        assert_eq!(compactions(&events), 1);
        assert!(requests[0].messages.len() < 62);
    }

    /// A reader that reads `path(step)` each step, each result about 1.5k
    /// tokens, under a 4k compaction budget with summaries denied (#6237).
    async fn denied_summary_reader(path: impl Fn(u32) -> String, steps: u32) -> RunOutput {
        compacting_reader(path, steps, None).await
    }

    /// `denied_summary_reader` whose compaction summaries return `summary`
    /// (#6243); `None` denies them.
    async fn compacting_reader(
        path: impl Fn(u32) -> String,
        steps: u32,
        summary: Option<&str>,
    ) -> RunOutput {
        compacting_reader_with(path, steps, summary, false).await
    }

    /// `compacting_reader` whose results change per call when `vary_output`
    /// (#6270): the same arguments return different content each time.
    async fn compacting_reader_with(
        path: impl Fn(u32) -> String,
        steps: u32,
        summary: Option<&str>,
        vary_output: bool,
    ) -> RunOutput {
        let results = (0..steps)
            .map(|n| {
                Ok(response(
                    "",
                    vec![ToolCall {
                        id: format!("read{n}"),
                        name: "echo".into(),
                        arguments: format!(r#"{{"path":"{}"}}"#, path(n)),
                        hosted: false,
                        hosted_result: None,
                    }],
                ))
            })
            .chain(std::iter::once(Ok(response("done", Vec::new()))))
            .collect();
        let mut params = params();
        params.max_iterations = steps + 5;
        params.compact_budget = Some(4_000);
        params.compaction = CompactionPolicy {
            keep_recent: 4,
            ..CompactionPolicy::default()
        };
        let tools = Arc::new(EchoTools {
            output_pad: 6_000,
            vary_output,
            ..EchoTools::default()
        });
        let (output, _journal) = run_journaled_summarizing(
            results,
            None,
            params,
            tools,
            CancellationToken::new(),
            summary.map(str::to_string),
        )
        .await;
        output
    }

    /// #6237: with summaries denied, a turn whose truncations are followed only
    /// by calls it already made ends typed `compaction_livelock` within a
    /// bounded number of steps instead of re-reading the same file every step.
    #[tokio::test]
    async fn repeated_truncation_without_new_calls_ends_the_turn_typed() {
        let (outcome, events, requests, _settled) =
            denied_summary_reader(|_| "src/same.rs".to_string(), 30).await;
        outcome.unwrap();
        let result = events.last().expect("result event");
        assert_eq!(result.event_type, "result");
        assert_eq!(result.data["stop_reason"], "compaction_livelock");
        let fallbacks: Vec<_> = events
            .iter()
            .filter(|event| event.event_type == COMPACTION_STREAM_EVENT)
            .collect();
        assert!(
            fallbacks
                .iter()
                .all(|event| event.data["fallback"] == "policy_denied")
        );
        // One productive truncation, then the limit of unproductive ones.
        assert_eq!(
            fallbacks.len(),
            1 + crate::compaction::COMPACTION_LIVELOCK_LIMIT as usize
        );
        assert!(requests.len() <= 12, "{} model calls", requests.len());
        let stop_text = events
            .iter()
            .rev()
            .find(|event| event.event_type == "assistant")
            .and_then(|event| event.data["message"]["content"][0]["text"].as_str())
            .expect("the typed stop message");
        assert!(stop_text.contains("policy_denied"), "{stop_text}");
    }

    /// #6412: the #6237 same-file reader as an Issue-bound session (handoff
    /// and wake tools, a handoff required) whose summaries are denied.
    async fn livelocked_bound_reader(
        results: Vec<Result<ChatResponse, LoopFault>>,
    ) -> (RunOutput, Arc<EchoTools>) {
        let mut params = params();
        params.max_iterations = results.len() as u32 + 5;
        params.compact_budget = Some(4_000);
        params.compaction = CompactionPolicy {
            keep_recent: 4,
            ..CompactionPolicy::default()
        };
        let tools = Arc::new(EchoTools {
            specs: vec![
                function_spec("echo"),
                function_spec(ISSUE_HANDOFF_TOOL),
                function_spec(WAKE_TOOL),
            ],
            requires_handoff: true,
            output_pad: 6_000,
            ..EchoTools::default()
        });
        let (output, _journal) = run_journaled_summarizing(
            results,
            None,
            params,
            tools.clone(),
            CancellationToken::new(),
            None,
        )
        .await;
        (output, tools)
    }

    /// #6412 acceptance 2: a bound turn that livelocks with its summaries
    /// denied and nothing published gets the one bounded handoff step before
    /// the stop. A step that publishes settles `compaction_livelock` with the
    /// handoff on the Issue; one that does not settles `handoff_missing`.
    #[tokio::test]
    async fn a_livelocked_bound_turn_gets_one_handoff_step_before_the_stop() {
        let reads = || -> Vec<Result<ChatResponse, LoopFault>> {
            (0..30)
                .map(|n| {
                    Ok(response(
                        "",
                        vec![ToolCall {
                            id: format!("read{n}"),
                            name: "echo".into(),
                            arguments: r#"{"path":"src/same.rs"}"#.into(),
                            hosted: false,
                            hosted_result: None,
                        }],
                    ))
                })
                .collect()
        };
        let ((outcome, events, requests, _settled), _tools) =
            livelocked_bound_reader(reads()).await;
        outcome.unwrap();
        assert_eq!(handoff_gate_statuses(&events), ["reminded", "missing"]);
        assert_eq!(events.last().unwrap().data["stop_reason"], HANDOFF_MISSING);
        let step = requests.last().expect("the handoff step");
        let offered: Vec<&str> = step.tools.iter().map(|spec| spec.name.as_str()).collect();
        assert_eq!(offered, [ISSUE_HANDOFF_TOOL, WAKE_TOOL]);
        let prompt = &step.messages.last().expect("handoff prompt").content;
        assert!(prompt.contains("compaction stop"), "{prompt}");
        assert!(prompt.contains(ISSUE_HANDOFF_TOOL), "{prompt}");

        // The same turn, with the step answering by publishing.
        let at = requests.len() - 1;
        let mut script = reads();
        script[at] = Ok(response("", vec![handoff_call("livelock-handoff")]));
        let ((outcome, events, requests, _settled), tools) = livelocked_bound_reader(script).await;
        outcome.unwrap();
        assert_eq!(requests.len(), at + 1, "the handoff step is the last call");
        assert_eq!(
            tools.executed.lock().unwrap().last().map(String::as_str),
            Some(ISSUE_HANDOFF_TOOL)
        );
        assert_eq!(handoff_gate_statuses(&events), ["reminded", "published"]);
        let result = events.last().expect("result event");
        assert_eq!(result.data["stop_reason"], "compaction_livelock");
        let text = final_reply_text(&events);
        assert!(text.contains("policy_denied"), "{text}");
        assert!(text.contains(LIVELOCK_HANDOFF_NOTE), "{text}");
    }

    /// #6237: the same budget with a new file each step is progress: the
    /// truncation lands under the trigger, never re-fires on the next step,
    /// and the turn ends with the model's reply.
    #[tokio::test]
    async fn truncation_with_new_reads_keeps_progress_and_never_refires_at_once() {
        let (outcome, events, requests, _settled) =
            denied_summary_reader(|n| format!("src/file{n}.rs"), 16).await;
        outcome.unwrap();
        let result = events.last().expect("result event");
        assert_eq!(result.data["stop_reason"], "end_turn");
        assert_eq!(requests.len(), 17);
        let fallbacks = compactions(&events);
        assert!(fallbacks >= 3, "{fallbacks} truncations");
        // Each request after a truncation measures under the 4k trigger, and
        // the request right after it was not compacted again.
        let sizes: Vec<u64> = requests
            .iter()
            .map(|request| {
                request
                    .messages
                    .iter()
                    .map(ChatMessage::estimated_tokens)
                    .sum()
            })
            .collect();
        let mut shrinks = 0;
        for (idx, pair) in sizes.windows(2).enumerate() {
            if pair[1] < pair[0] {
                shrinks += 1;
                assert!(
                    pair[1] < 4_000,
                    "step {idx} landed at {} {sizes:?}",
                    pair[1]
                );
                if let Some(next) = sizes.get(idx + 2) {
                    assert!(
                        *next > pair[1],
                        "re-fired right after step {idx}: {sizes:?}"
                    );
                }
            }
        }
        assert_eq!(shrinks, fallbacks, "{sizes:?}");
    }

    /// #6243: summaries that succeed but follow only calls the turn already
    /// made end the turn typed `compaction_livelock` too, instead of a paid
    /// summary every other step.
    #[tokio::test]
    async fn repeated_summaries_without_new_calls_end_the_turn_typed() {
        let (outcome, events, requests, _settled) =
            compacting_reader(|_| "src/same.rs".to_string(), 30, Some("the summary")).await;
        outcome.unwrap();
        let result = events.last().expect("result event");
        assert_eq!(result.data["stop_reason"], "compaction_livelock");
        let summaries: Vec<_> = events
            .iter()
            .filter(|event| event.event_type == COMPACTION_STREAM_EVENT)
            .collect();
        assert!(summaries.iter().all(
            |event| event.data["summary"] == "the summary" && event.data["fallback"].is_null()
        ));
        assert_eq!(
            summaries.len(),
            1 + crate::compaction::COMPACTION_LIVELOCK_LIMIT as usize
        );
        assert!(requests.len() <= 12, "{} model calls", requests.len());
        let stop_text = events
            .iter()
            .rev()
            .find(|event| event.event_type == "assistant")
            .and_then(|event| event.data["message"]["content"][0]["text"].as_str())
            .expect("the typed stop message");
        assert!(
            stop_text.contains("summarized the conversation"),
            "{stop_text}"
        );
    }

    /// #6270: a model that polls one file whose content changes between reads
    /// is making progress: no strike, so the turn ends with its reply whether
    /// the compactions were summaries or truncations.
    #[tokio::test]
    async fn rereading_one_file_whose_content_changed_is_never_a_livelock() {
        for summary in [Some("the summary"), None] {
            let (outcome, events, requests, _settled) =
                compacting_reader_with(|_| "src/same.rs".to_string(), 16, summary, true).await;
            outcome.unwrap();
            let result = events.last().expect("result event");
            assert_eq!(result.data["stop_reason"], "end_turn", "{summary:?}");
            assert_eq!(requests.len(), 17, "{summary:?}");
            assert!(compactions(&events) >= 3, "{summary:?}");
        }
    }

    #[test]
    fn a_tool_exchange_fingerprint_follows_the_result_not_only_the_call() {
        let call = |result: &str, is_error| hash_tool_exchange("read_file", "{}", result, is_error);
        assert_eq!(call("a", false), call("a", false), "a true repeat");
        assert_ne!(call("a", false), call("b", false), "changed content");
        assert_ne!(call("a", false), call("a", true), "an error is not a read");
        assert_ne!(
            hash_tool_exchange("read_file", "{}", "a", false),
            hash_tool_exchange("read_file", "{\"p\":1}", "a", false)
        );
    }

    /// #6243: with summaries that succeed and a new file each step, every
    /// summary lands under the trigger, no two consecutive steps summarize,
    /// and the turn ends with the model's reply.
    #[tokio::test]
    async fn summaries_with_new_reads_never_refire_on_the_next_step() {
        let (outcome, events, requests, _settled) =
            compacting_reader(|n| format!("src/file{n}.rs"), 16, Some("the summary")).await;
        outcome.unwrap();
        let result = events.last().expect("result event");
        assert_eq!(result.data["stop_reason"], "end_turn");
        assert_eq!(requests.len(), 17);
        let summaries = compactions(&events);
        assert!(summaries >= 3, "{summaries} summaries");
        let sizes: Vec<u64> = requests
            .iter()
            .map(|request| {
                request
                    .messages
                    .iter()
                    .map(ChatMessage::estimated_tokens)
                    .sum()
            })
            .collect();
        let mut shrinks = 0;
        for (idx, pair) in sizes.windows(2).enumerate() {
            if pair[1] < pair[0] {
                shrinks += 1;
                assert!(
                    pair[1] < 4_000,
                    "step {idx} landed at {} {sizes:?}",
                    pair[1]
                );
                if let Some(next) = sizes.get(idx + 2) {
                    assert!(
                        *next > pair[1],
                        "re-fired right after step {idx}: {sizes:?}"
                    );
                }
            }
        }
        assert_eq!(shrinks, summaries, "{sizes:?}");
    }

    fn context_overflow() -> LoopFault {
        provider_failure(
            crate::errors::ProviderErrorClass::ContextTooLong,
            Some(400),
            None,
            DetailCode::ContextTooLong,
        )
    }

    #[tokio::test]
    async fn a_context_overflow_compacts_once_and_retries_the_step() {
        let (outcome, events, requests, settled) = run_script_with(
            vec![Err(context_overflow()), Ok(response("done", Vec::new()))],
            None,
            long_history_params(30),
        )
        .await;
        outcome.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].messages.len() < requests[0].messages.len());
        assert_eq!(settled, ["fail:context_too_long", "complete"]);
        let compactions: Vec<_> = events
            .iter()
            .filter(|event| event.event_type == COMPACTION_STREAM_EVENT)
            .collect();
        assert_eq!(compactions.len(), 1, "one persisted compaction record");
        assert_eq!(compactions[0].data["fallback"], "force_compact");
        assert!(
            requests[1]
                .messages
                .iter()
                .any(|message| message.content == "the task"),
            "the original task survives the emergency compaction"
        );
        assert!(
            !events
                .iter()
                .any(|event| event.event_type == "provider_error")
        );
    }

    #[tokio::test]
    async fn a_second_context_overflow_in_the_same_step_fails_with_the_typed_reason() {
        let (outcome, events, requests, settled) = run_script_with(
            vec![Err(context_overflow()), Err(context_overflow())],
            None,
            long_history_params(30),
        )
        .await;
        let fault = outcome.unwrap_err();
        assert_eq!(
            fault.provider_error().map(|error| error.class),
            Some(crate::errors::ProviderErrorClass::ContextTooLong)
        );
        assert_eq!(requests.len(), 2, "exactly one retry");
        assert_eq!(settled, ["fail:context_too_long", "fail:context_too_long"]);
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == COMPACTION_STREAM_EVENT)
                .count(),
            1
        );
        let reported = events
            .iter()
            .find(|event| event.event_type == "provider_error")
            .expect("provider_error event");
        assert_eq!(reported.data["class"], "context_too_long");
    }

    fn history_with_huge_tool_result(pairs: usize) -> LoopParams {
        let mut history = vec![ChatMessage::system("system"), ChatMessage::user("the task")];
        for n in 0..pairs {
            history.push(ChatMessage::assistant(&format!("step {n}")));
            history.push(ChatMessage::user(&format!("continue {n}")));
        }
        let mut call_message = ChatMessage::assistant("");
        call_message.tool_calls.push(ToolCall {
            id: "big".into(),
            name: "echo".into(),
            arguments: "{}".into(),
            hosted: false,
            hosted_result: None,
        });
        history.push(call_message);
        history.push(ChatMessage::tool_result("big", "x".repeat(200_000)));
        LoopParams {
            conversation_history: Some(history),
            ..params()
        }
    }

    fn request_chars(request: &ChatRequest) -> usize {
        request.messages.iter().map(|m| m.content.len()).sum()
    }

    /// #3357: a short history compacts nothing, but the overflow retry still
    /// shrinks the huge recent tool result.
    #[tokio::test]
    async fn an_overflow_with_a_huge_tool_result_in_a_short_history_retries_smaller() {
        let (outcome, events, requests, settled) = run_script_with(
            vec![Err(context_overflow()), Ok(response("done", Vec::new()))],
            None,
            history_with_huge_tool_result(0),
        )
        .await;
        outcome.unwrap();
        assert_eq!(requests.len(), 2, "exactly one retry");
        assert!(request_chars(&requests[1]) < request_chars(&requests[0]));
        assert!(request_chars(&requests[1]) < 50_000);
        assert_eq!(settled, ["fail:context_too_long", "complete"]);
        let compactions: Vec<_> = events
            .iter()
            .filter(|event| event.event_type == COMPACTION_STREAM_EVENT)
            .collect();
        assert_eq!(compactions.len(), 1);
        assert_eq!(compactions[0].data["fallback"], "tool_output_truncated");
    }

    /// #3357: the huge result sits in the verbatim tail of a long history.
    #[tokio::test]
    async fn an_overflow_with_a_huge_tool_result_in_the_kept_tail_retries_smaller() {
        let (outcome, events, requests, settled) = run_script_with(
            vec![Err(context_overflow()), Ok(response("done", Vec::new()))],
            None,
            history_with_huge_tool_result(30),
        )
        .await;
        outcome.unwrap();
        assert_eq!(requests.len(), 2, "exactly one retry");
        assert!(request_chars(&requests[1]) < request_chars(&requests[0]));
        assert!(request_chars(&requests[1]) < 50_000);
        assert_eq!(settled, ["fail:context_too_long", "complete"]);
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == COMPACTION_STREAM_EVENT)
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn a_second_overflow_after_shrinking_a_tool_result_still_fails_typed() {
        let (outcome, _events, requests, settled) = run_script_with(
            vec![Err(context_overflow()), Err(context_overflow())],
            None,
            history_with_huge_tool_result(0),
        )
        .await;
        let fault = outcome.unwrap_err();
        assert_eq!(
            fault.provider_error().map(|error| error.class),
            Some(crate::errors::ProviderErrorClass::ContextTooLong)
        );
        assert_eq!(requests.len(), 2, "exactly one retry");
        assert_eq!(settled, ["fail:context_too_long", "fail:context_too_long"]);
    }

    #[tokio::test]
    async fn a_context_overflow_with_nothing_to_compact_is_not_retried() {
        let (outcome, events, requests, settled) = run(vec![
            Err(context_overflow()),
            Ok(response("never", Vec::new())),
        ])
        .await;
        let fault = outcome.unwrap_err();
        assert_eq!(
            fault.provider_error().map(|error| error.class),
            Some(crate::errors::ProviderErrorClass::ContextTooLong)
        );
        assert_eq!(requests.len(), 1, "the retry is never sent");
        // #6250: the retry admitted before compacting is settled unsent, so
        // no admitted row outlives the turn.
        assert_eq!(
            settled,
            ["fail:context_too_long", "fail:overflow_not_compacted"]
        );
        let reported = events
            .iter()
            .find(|event| event.event_type == "provider_error")
            .expect("the overflow still surfaces as the typed provider_error");
        assert_eq!(reported.data["class"], "context_too_long");
    }

    /// #6250: the overflow retry is admitted BEFORE the compaction call and
    /// sent after it, as a backoff retry is (#6242). For the whole compaction
    /// the store therefore holds the failed request's in-turn retry (a
    /// `retry_of` row), which the #6152 review hold counts as the live turn;
    /// before, a refresh during the compaction saw a failed root alone.
    #[tokio::test]
    async fn an_overflow_retry_is_admitted_before_the_compaction_and_sent_after_it_6250() {
        let ((outcome, events, requests, settled), journal) = run_journaled(
            vec![Err(context_overflow()), Ok(response("done", Vec::new()))],
            None,
            long_history_params(30),
            Arc::new(EchoTools::default()),
            CancellationToken::new(),
        )
        .await;
        outcome.unwrap();
        let steps: Vec<_> = journal.iter().map(|(step, _)| *step).collect();
        assert_eq!(steps, ["admit", "send", "admit", "summarize", "send"]);
        assert_eq!(requests.len(), 2);
        assert!(requests[1].messages.len() < requests[0].messages.len());
        assert_eq!(settled, ["fail:context_too_long", "complete"]);
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == COMPACTION_STREAM_EVENT)
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn a_transient_failure_is_retried_with_a_new_admission() {
        tokio::time::pause();
        let transient = LoopFault::provider(ProviderError::transient(DetailCode::ServerError));
        let (outcome, _events, requests, settled) =
            run(vec![Err(transient), Ok(response("recovered", Vec::new()))]).await;
        outcome.unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(settled, ["fail:server_error", "complete"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_retry_keeps_the_http_provider_message() {
        let error = crate::errors::from_http(503, "{}", None);
        let (outcome, events, _, _) = run(vec![Err(
            LoopFault::provider(error).with_provider_message(Some("upstream capacity exhausted"))
        )])
        .await;
        let fault = outcome.unwrap_err();
        assert_eq!(
            fault.provider_message(),
            Some("upstream capacity exhausted")
        );
        let event = events
            .iter()
            .find(|event| event.event_type == "provider_error")
            .unwrap();
        assert_eq!(
            event.data["provider_message"],
            "upstream capacity exhausted"
        );
        assert_eq!(event.data["class"], "overloaded");
        assert_eq!(event.data["http_status"], 503);
    }

    #[tokio::test]
    async fn provider_status_and_safe_excerpt_are_session_visible_before_retry() {
        let error = crate::sse::stream_error_event(&json!({
            "status": 400, "type": "invalid_request_error",
            "message": "tool_call_id web_search not found: sk-FAKE-TEST"
        }));
        let (outcome, events, _, _) = run(vec![Err(LoopFault::provider(error))]).await;
        assert!(outcome.is_err());
        let diagnostic = events
            .iter()
            .find(|event| {
                event.event_type == "system" && event.data["subtype"] == "provider_diagnostic"
            })
            .unwrap();
        assert_eq!(
            diagnostic.data["content"],
            "Provider request failed (HTTP 400, invalid_request_error). Tool result has no matching tool call ID."
        );
    }

    fn provider_failure(
        class: crate::errors::ProviderErrorClass,
        status: Option<u16>,
        retry_after_ms: Option<u64>,
        detail: DetailCode,
    ) -> LoopFault {
        LoopFault::provider(ProviderError {
            class,
            http_status: status,
            retry_after_ms,
            detail_code: detail,
            error_type: None,
            safe_phrase: None,
        })
    }

    fn overloaded() -> LoopFault {
        provider_failure(
            crate::errors::ProviderErrorClass::Overloaded,
            Some(503),
            None,
            DetailCode::ProviderOverloaded,
        )
    }

    fn superseded(events: &[StreamEvent]) -> Vec<&StreamEvent> {
        events
            .iter()
            .filter(|event| event.event_type == STREAM_SUPERSEDED_STREAM_EVENT)
            .collect()
    }

    /// #3163: a burst of five 503s used to exhaust the four retries.
    #[tokio::test(start_paused = true)]
    async fn five_overloaded_responses_then_a_success_completes_the_step() {
        let mut results: Vec<_> = (0..5).map(|_| Err(overloaded())).collect();
        results.push(Ok(response("recovered", Vec::new())));
        let (outcome, events, requests, settled) = run(results).await;
        outcome.unwrap();
        assert_eq!(requests.len(), 6);
        assert_eq!(
            settled,
            [
                "fail:provider_overloaded",
                "fail:provider_overloaded",
                "fail:provider_overloaded",
                "fail:provider_overloaded",
                "fail:provider_overloaded",
                "complete"
            ]
        );
        assert!(superseded(&events).is_empty(), "no output was streamed");
    }

    fn diagnostics(events: &[StreamEvent]) -> Vec<String> {
        events
            .iter()
            .filter(|event| {
                event.event_type == "system" && event.data["subtype"] == "provider_diagnostic"
            })
            .map(|event| event.data["content"].as_str().unwrap().to_owned())
            .collect()
    }

    /// #1250 item 3: a retried burst writes one diagnostic row per distinct
    /// failure, not one per attempt.
    #[tokio::test(start_paused = true)]
    async fn a_retry_burst_writes_one_diagnostic_row_per_distinct_failure_1250() {
        let mut results: Vec<_> = (0..4).map(|_| Err(overloaded())).collect();
        results.push(Err(rate_limited_for(0)));
        results.push(Err(rate_limited_for(0)));
        results.push(Ok(response("recovered", Vec::new())));
        let (outcome, events, requests, _) = run(results).await;
        outcome.unwrap();
        assert_eq!(requests.len(), 7);
        assert_eq!(
            diagnostics(&events),
            [
                "Provider request failed (HTTP 503, other).",
                "Provider request failed (HTTP 429, other).",
            ]
        );
    }

    /// #3163: retries are sized by time (about two minutes), then the
    /// provider failure surfaces.
    #[tokio::test(start_paused = true)]
    async fn a_failure_burst_is_retried_for_about_two_minutes_then_surfaces() {
        let started = tokio::time::Instant::now();
        // A rate limit is retryable but not a server-side outage (#6333).
        let results = (0..64).map(|_| Err(rate_limited_for(0))).collect();
        let (outcome, events, requests, _settled) = run(results).await;
        let fault = outcome.unwrap_err();
        assert_eq!(
            fault
                .provider_error()
                .map(|error| error.detail_code.as_str()),
            Some("rate_limited")
        );
        assert!(requests.len() > 5, "{}", requests.len());
        assert!(requests.len() < 64, "the budget ends the retries");
        let elapsed = started.elapsed();
        assert!(elapsed >= retry::REQUEST_RETRY_BUDGET, "{elapsed:?}");
        assert!(
            elapsed <= retry::REQUEST_RETRY_BUDGET + retry::MAX_BACKOFF,
            "{elapsed:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| event.event_type == "provider_error")
        );
    }

    fn bad_gateway() -> LoopFault {
        provider_failure(
            crate::errors::ProviderErrorClass::Transient,
            Some(502),
            None,
            DetailCode::ServerError,
        )
    }

    fn outage_messages(events: &[StreamEvent]) -> Vec<&str> {
        events
            .iter()
            .filter(|event| event.event_type == "system")
            .filter_map(|event| event.data["message"].as_str())
            .filter(|message| message.starts_with("[harness] provider outage"))
            .collect()
    }

    /// #6333: a 502 burst that spends the 120 s request budget does not end the
    /// turn; the loop waits inside the outage window, records each wait and
    /// resumes the same step once the provider answers.
    #[tokio::test(start_paused = true)]
    async fn a_502_burst_past_the_request_budget_is_waited_out_and_the_turn_completes() {
        let started = tokio::time::Instant::now();
        let mut results: Vec<_> = (0..14).map(|_| Err(bad_gateway())).collect();
        results.push(Ok(response("recovered", Vec::new())));
        let (outcome, events, requests, settled) = run(results).await;
        outcome.unwrap();
        assert_eq!(requests.len(), 15);
        assert_eq!(settled.last().map(String::as_str), Some("complete"));
        assert!(started.elapsed() >= retry::REQUEST_RETRY_BUDGET);
        assert!(
            started.elapsed() < retry::REQUEST_RETRY_BUDGET + retry::OUTAGE_WINDOW,
            "{:?}",
            started.elapsed()
        );
        let waits = outage_messages(&events);
        assert!(!waits.is_empty());
        assert!(
            waits.iter().all(|m| m.contains("server_error")),
            "{waits:?}"
        );
        // Every request of the same step carries the same messages.
        assert!(
            requests
                .windows(2)
                .all(|pair| pair[0].messages.len() == pair[1].messages.len())
        );
    }

    /// #6333: a provider that stays down past the outage window ends the turn
    /// with the typed provider error, within the bounded total.
    #[tokio::test(start_paused = true)]
    async fn a_502_that_outlasts_the_outage_window_ends_the_turn_with_the_typed_error() {
        let started = tokio::time::Instant::now();
        let results = (0..256).map(|_| Err(bad_gateway())).collect();
        let (outcome, events, requests, _settled) = run(results).await;
        let fault = outcome.unwrap_err();
        assert_eq!(
            fault
                .provider_error()
                .map(|error| error.detail_code.as_str()),
            Some("server_error")
        );
        assert!(requests.len() < 256, "the window ends the retries");
        let elapsed = started.elapsed();
        let bound = retry::REQUEST_RETRY_BUDGET + retry::OUTAGE_WINDOW;
        assert!(elapsed >= bound, "{elapsed:?}");
        assert!(elapsed <= bound + retry::MAX_BACKOFF, "{elapsed:?}");
        assert!(!outage_messages(&events).is_empty());
        assert!(events.iter().any(|event| {
            event.data["message"] == "[harness] retry refused: provider outage window spent"
        }));
        let terminal = events
            .iter()
            .find(|event| event.event_type == "provider_error")
            .expect("a terminal provider_error event");
        // The failing request is named by model, attempts, size and digests.
        let persistent = &terminal.data["persistent_failure"];
        assert_eq!(persistent["detail_code"], "server_error");
        assert_eq!(
            persistent["attempts"].as_u64(),
            Some(requests.len() as u64),
            "{persistent}"
        );
        assert!(persistent["model"].as_str().is_some_and(|m| !m.is_empty()));
        assert!(persistent["request_bytes"].as_u64().is_some_and(|n| n > 0));
        assert_eq!(
            persistent["request_digest"].as_str().map(str::len),
            Some(16)
        );
        assert!(events.iter().any(|event| {
            event.data["message"].as_str().is_some_and(|m| {
                m.starts_with("[harness] request persistently failing: server_error")
            })
        }));
    }

    /// #6333: a non-transient error (auth) keeps ending the turn at once.
    #[tokio::test(start_paused = true)]
    async fn an_auth_error_still_ends_the_turn_immediately() {
        let started = tokio::time::Instant::now();
        let unauthorized = || {
            provider_failure(
                crate::errors::ProviderErrorClass::Auth,
                Some(401),
                None,
                DetailCode::InvalidKey,
            )
        };
        let results = (0..8).map(|_| Err(unauthorized())).collect();
        let (outcome, events, requests, _settled) = run(results).await;
        assert!(outcome.is_err());
        assert_eq!(requests.len(), 1);
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert!(outage_messages(&events).is_empty());
        let terminal = events
            .iter()
            .find(|event| event.event_type == "provider_error")
            .expect("a terminal provider_error event");
        assert!(terminal.data.get("persistent_failure").is_none());
    }

    /// #6333: a cancel during an outage wait ends the turn there.
    #[tokio::test(start_paused = true)]
    async fn a_cancel_during_an_outage_wait_ends_the_turn() {
        let cancel = CancellationToken::new();
        let results = (0..64).map(|_| Err(bad_gateway())).collect();
        let canceller = {
            let cancel = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(retry::REQUEST_RETRY_BUDGET + Duration::from_secs(20)).await;
                cancel.cancel();
            })
        };
        let ((_outcome, events, requests, _settled), _journal) = run_journaled(
            results,
            None,
            params(),
            Arc::new(EchoTools::default()),
            cancel,
        )
        .await;
        canceller.await.unwrap();
        assert!(requests.len() < 64);
        assert!(!outage_messages(&events).is_empty());
    }

    /// #3163: a `Retry-After` above the old 60 s cap is waited out, not cut short.
    #[tokio::test(start_paused = true)]
    async fn a_retry_after_above_the_old_cap_is_waited_in_full() {
        let started = tokio::time::Instant::now();
        let limited = provider_failure(
            crate::errors::ProviderErrorClass::RateLimited,
            Some(429),
            Some(120_000),
            DetailCode::RateLimited,
        );
        let (outcome, _events, requests, _settled) =
            run(vec![Err(limited), Ok(response("ok", Vec::new()))]).await;
        outcome.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(started.elapsed() >= Duration::from_secs(120));
    }

    fn rate_limited_for(retry_after_ms: u64) -> LoopFault {
        provider_failure(
            crate::errors::ProviderErrorClass::RateLimited,
            Some(429),
            Some(retry_after_ms),
            DetailCode::RateLimited,
        )
    }

    /// #6242: a retry is admitted before its backoff and sent after it, so
    /// for the whole delay the store already holds the turn's pending retry
    /// (the running `retry_of` row the #6152 review hold reads), never only
    /// the failed request.
    #[tokio::test(start_paused = true)]
    async fn a_retry_is_admitted_before_its_backoff_and_sent_after_it_6242() {
        let started = tokio::time::Instant::now();
        let ((outcome, _events, requests, settled), journal) = run_journaled(
            vec![
                Err(rate_limited_for(30_000)),
                Ok(response("ok", Vec::new())),
            ],
            None,
            params(),
            Arc::new(EchoTools::default()),
            CancellationToken::new(),
        )
        .await;
        outcome.unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(settled, ["fail:rate_limited", "complete"]);
        let steps: Vec<_> = journal.iter().map(|(step, _)| *step).collect();
        assert_eq!(steps, ["admit", "send", "admit", "send"]);
        let delay = Duration::from_secs(30);
        let (_, retry_admitted) = journal[2];
        let (_, retry_sent) = journal[3];
        assert!(
            retry_admitted < started + delay,
            "the retry is admitted at the failure, before the backoff"
        );
        assert!(
            retry_sent >= retry_admitted + delay,
            "the retry is sent only once the backoff has passed"
        );
    }

    /// #6242: a turn cancelled during the backoff ends there: the retry it
    /// already admitted settles `interrupted` and is never sent, so no
    /// running row outlives the turn to hold a review live.
    #[tokio::test(start_paused = true)]
    async fn a_turn_cancelled_during_the_backoff_settles_its_admitted_retry_6242() {
        let cancel = CancellationToken::new();
        let canceller = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            canceller.cancel();
        });
        let ((_outcome, _events, requests, settled), journal) = run_journaled(
            vec![
                Err(rate_limited_for(30_000)),
                Ok(response("ok", Vec::new())),
            ],
            None,
            params(),
            Arc::new(EchoTools::default()),
            cancel,
        )
        .await;
        assert_eq!(requests.len(), 1, "the retry is never sent");
        assert_eq!(settled, ["fail:rate_limited", "fail:interrupted"]);
        let steps: Vec<_> = journal.iter().map(|(step, _)| *step).collect();
        assert_eq!(steps, ["admit", "send", "admit"]);
    }

    /// #3163: a stream that dies after a chunk restarts the step from the
    /// same history and supersedes the partial output.
    #[tokio::test(start_paused = true)]
    async fn a_stream_that_drops_after_one_chunk_is_retried_and_supersedes_the_partial() {
        let dropped = LoopFault::provider(ProviderError::transient(DetailCode::StreamDisconnected));
        let (outcome, events, requests, settled) = run_streaming(vec![
            (vec!["par"], Err(dropped)),
            (vec!["full answer"], Ok(response("full answer", Vec::new()))),
        ])
        .await;
        outcome.unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].messages.len(), requests[1].messages.len());
        assert_eq!(
            requests[0].messages.last().map(|m| m.content.clone()),
            requests[1].messages.last().map(|m| m.content.clone())
        );
        assert_eq!(settled, ["fail:stream_disconnected", "complete"]);
        let marks = superseded(&events);
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].data["detail_code"], "stream_disconnected");
        // The marker comes after the partial text and before the retry's text.
        let kinds: Vec<(usize, &str)> = events
            .iter()
            .enumerate()
            .filter_map(|(at, event)| match event.event_type.as_str() {
                "content_block_delta" => Some((at, event.data["delta"]["text"].as_str()?)),
                STREAM_SUPERSEDED_STREAM_EVENT => Some((at, "<superseded>")),
                _ => None,
            })
            .collect();
        let texts: Vec<&str> = kinds.iter().map(|(_, text)| *text).collect();
        assert_eq!(texts, ["par", "<superseded>", "full answer"]);
        let assistant = events
            .iter()
            .rev()
            .find(|event| event.event_type == "assistant")
            .expect("final assistant event");
        assert_eq!(
            assistant.data["message"]["content"][0]["text"],
            "full answer"
        );
    }

    /// #3163: an idle-timeout cut-off and an upstream error event retry the same way.
    #[tokio::test(start_paused = true)]
    async fn an_idle_stream_and_an_upstream_error_event_are_retried() {
        let idle = LoopFault::provider(ProviderError::transient(DetailCode::StreamIdleTimeout));
        let upstream = provider_failure(
            crate::errors::ProviderErrorClass::Overloaded,
            None,
            None,
            DetailCode::StreamOverloaded,
        );
        let (outcome, events, requests, settled) = run_streaming(vec![
            (vec!["a"], Err(idle)),
            (vec!["b"], Err(upstream)),
            (vec!["c"], Ok(response("c", Vec::new()))),
        ])
        .await;
        outcome.unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            settled,
            [
                "fail:stream_idle_timeout",
                "fail:stream_overloaded",
                "complete"
            ]
        );
        let details: Vec<&str> = superseded(&events)
            .iter()
            .map(|event| event.data["detail_code"].as_str().unwrap())
            .collect();
        assert_eq!(details, ["stream_idle_timeout", "stream_overloaded"]);
    }

    /// #3163: stream retries are bounded; the sixth failure leaves the stream
    /// retry budget. A stream cut is a server-side error, so since #6333 the
    /// bounded outage window then carries it on, and only the window's end
    /// surfaces the failure.
    #[tokio::test(start_paused = true)]
    async fn stream_retries_are_bounded() {
        let script = (0..64)
            .map(|_| {
                (
                    vec!["x"],
                    Err(LoopFault::provider(ProviderError::transient(
                        DetailCode::StreamDisconnected,
                    ))),
                )
            })
            .collect();
        let (outcome, events, requests, _settled) = run_streaming(script).await;
        assert!(outcome.is_err());
        let retries = usize::try_from(retry::MAX_STREAM_RETRIES).unwrap();
        assert!(requests.len() > retries + 1, "the outage window continues");
        assert!(requests.len() < 64, "the window ends the retries");
        assert_eq!(superseded(&events).len(), requests.len() - 1);
        assert!(
            events
                .iter()
                .any(|event| event.event_type == "provider_error")
        );
    }

    /// #7487: in reset mode the conversation crossing the absolute threshold
    /// gets one recap step inside the live conversation (the same history
    /// prefix and tools, so it reads the cache; its tool call refused), then
    /// the turn continues from system + task + recap, records the reset and
    /// names the reset on the next request's front, and finishes its task.
    #[tokio::test]
    async fn a_reset_turn_recaps_in_the_live_conversation_and_finishes_7487() {
        use rsi_common::compaction_policy::ResetCompaction;
        use rsi_common::model_request_front::FrontChange;
        let tools = Arc::new(EchoTools {
            specs: vec![function_spec("echo")],
            output_pad: 8_000,
            ..EchoTools::default()
        });
        let mut results: Vec<Result<ChatResponse, LoopFault>> = (0..4)
            .map(|n| Ok(response("", vec![named_call(&format!("r{n}"), "echo")])))
            .collect();
        let recap = "## Objective\nEcho four files.\n## Remaining plan\nSay done.";
        results.push(Ok(response(recap, vec![named_call("refused", "echo")])));
        results.push(Ok(response("done", Vec::new())));
        let fronts = Arc::new(Mutex::new(Vec::new()));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let model = ScriptedModel {
            results: Mutex::new(results.into()),
            partials: None,
            requests: Arc::clone(&requests),
            settled: Arc::new(Mutex::new(Vec::new())),
            journal: Arc::new(Mutex::new(Vec::new())),
            summary: Some("never asked".into()),
            fronts: Arc::clone(&fronts),
            single_request: false,
            output_token_caps: None,
        };
        let mut params = params();
        params.max_iterations = 10;
        params.compaction = CompactionPolicy {
            reset: Some(ResetCompaction::at(8_000)),
            ..CompactionPolicy::default()
        };
        let (tx, mut rx) = mpsc::channel(256);
        run_loop(
            &model,
            tools.clone(),
            params,
            tx,
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        let requests = requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 6);
        let shape = |messages: &[ChatMessage]| -> Vec<(MessageRole, String)> {
            messages
                .iter()
                .map(|message| (message.role, message.content.clone()))
                .collect()
        };
        let names = |request: &ChatRequest| -> Vec<String> {
            request.tools.iter().map(|spec| spec.name.clone()).collect()
        };

        // The recap request is the previous history plus the recap prompt,
        // with the same tools and settings.
        let (before, recap_request) = (&requests[3], &requests[4]);
        let prefix = before.messages.len();
        assert_eq!(
            shape(&recap_request.messages[..prefix]),
            shape(&before.messages)
        );
        assert_eq!(recap_request.messages.len(), prefix + 3);
        assert!(crate::compaction_reset::is_recap_prompt(
            recap_request.messages.last().unwrap()
        ));
        assert_eq!(names(recap_request), names(before));
        assert_eq!(recap_request.tool_choice_none, before.tool_choice_none);
        assert_eq!(recap_request.reasoning_effort, before.reasoning_effort);

        // Its tool call never ran; the turn went on from system + task + recap.
        assert_eq!(*tools.executed.lock().unwrap(), ["echo"; 4]);
        let after = shape(&requests[5].messages);
        assert_eq!(after.len(), 3, "{after:?}");
        assert_eq!(after[0], (MessageRole::System, "system".to_string()));
        assert_eq!(after[1], (MessageRole::User, "go".to_string()));
        assert_eq!(after[2].0, MessageRole::System);
        assert!(
            after[2]
                .1
                .starts_with("[Conversation summary: Handoff recap")
        );
        assert!(after[2].1.contains(recap));

        let compaction = events
            .iter()
            .find(|event| event.event_type == COMPACTION_STREAM_EVENT)
            .expect("the reset is recorded");
        assert_eq!(compaction.data["kept_messages"], 0);
        assert_eq!(compaction.data["fallback"], serde_json::Value::Null);
        let reset = &compaction.data["reset"];
        assert_eq!(reset["applied"], true);
        assert_eq!(reset["threshold_tokens"], 8_000);
        assert_eq!(reset["refused_tool_calls"], 1);
        assert_eq!(reset["turn_index"], 4);
        assert_eq!(reset["recap_bytes"], recap.len());
        assert!(reset["conversation_tokens_before"].as_u64().unwrap() >= 8_000);

        // The front is unchanged for the recap; the next request names the reset.
        let changes: Vec<Option<FrontChange>> = fronts
            .lock()
            .unwrap()
            .iter()
            .filter_map(|telemetry| match telemetry {
                CallTelemetry::Front(front) => Some(front.change),
                CallTelemetry::CalledTools(_) => None,
            })
            .collect();
        assert_eq!(
            changes,
            [
                Some(FrontChange::Initial),
                None,
                None,
                None,
                None,
                Some(FrontChange::Reset)
            ]
        );
        let reply = events
            .iter()
            .rev()
            .find(|event| event.event_type == "assistant")
            .and_then(|event| event.data["message"]["content"][0]["text"].as_str())
            .expect("the final reply");
        assert_eq!(reply, "done");
    }

    const MESSAGES_HOSTED_MODEL: &str = "hosted-model";
    const RESPONSES_HOSTED_MODEL: &str = "global.openai.gpt-5.6-sol";

    /// #7638: a reset turn on a route with hosted tools; `rejected` fails the first recap request.
    async fn hosted_reset_turn(
        model_id: &str,
        rejected: Option<LoopFault>,
    ) -> (Vec<ChatRequest>, Vec<CallTelemetry>, Vec<StreamEvent>) {
        use rsi_common::compaction_policy::ResetCompaction;
        let tools = Arc::new(EchoTools {
            specs: vec![function_spec("echo")],
            output_pad: 8_000,
            ..EchoTools::default()
        });
        let mut results: Vec<Result<ChatResponse, LoopFault>> = (0..3)
            .map(|n| Ok(response("", vec![named_call(&format!("r{n}"), "echo")])))
            .collect();
        let parallel = vec![named_call("r3", "echo"), named_call("r4", "echo")];
        results.push(Ok(response("", parallel)));
        results.extend(rejected.map(Err));
        results.push(Ok(response("## Objective\nEcho.", Vec::new())));
        results.push(Ok(response("done", Vec::new())));
        let fronts = Arc::new(Mutex::new(Vec::new()));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let model = ScriptedModel {
            results: Mutex::new(results.into()),
            partials: None,
            requests: Arc::clone(&requests),
            settled: Arc::new(Mutex::new(Vec::new())),
            journal: Arc::new(Mutex::new(Vec::new())),
            summary: Some("never asked".into()),
            fronts: Arc::clone(&fronts),
            single_request: false,
            output_token_caps: None,
        };
        let mut params = params();
        params.model = model_id.into();
        params.cache = crate::profile::CachePreference::Hygiene;
        params.max_iterations = 10;
        params.compaction = CompactionPolicy {
            reset: Some(ResetCompaction::at(8_000)),
            ..CompactionPolicy::default()
        };
        let (tx, mut rx) = mpsc::channel(256);
        run_loop(&model, tools, params, tx, CancellationToken::new(), None)
            .await
            .unwrap();
        let events = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        let requests = requests.lock().unwrap().clone();
        let fronts = fronts.lock().unwrap().clone();
        (requests, fronts, events)
    }

    /// #7638: the recap wire body is the previous one, markers included, plus the last exchange and the prompt.
    #[tokio::test]
    async fn a_recap_request_reuses_the_previous_steps_cache_breakpoints_7638() {
        use rsi_common::model_request_front::FrontChange;
        let (requests, fronts, events) = hosted_reset_turn(MESSAGES_HOSTED_MODEL, None).await;
        assert_eq!(requests.len(), 6);
        let body = |request: &ChatRequest| {
            crate::providers::anthropic::build_request_body(request, false, true)
        };
        let (before, recap) = (body(&requests[3]), body(&requests[4]));
        let bytes = |value: &serde_json::Value| serde_json::to_string(value).unwrap();
        let tool_names: Vec<&str> = (recap["tools"].as_array().unwrap().iter())
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(tool_names, ["echo", "web_search", "web_fetch"]);
        let settings = |body: &serde_json::Value| {
            let mut body = body.clone();
            let object = body.as_object_mut().unwrap();
            object.remove("messages");
            object.remove("max_tokens");
            bytes(&body)
        };
        assert_eq!(settings(&recap), settings(&before));

        let sent = before["messages"].as_array().unwrap();
        let resent = recap["messages"].as_array().unwrap();
        for (index, message) in sent.iter().enumerate() {
            assert_eq!(bytes(&resent[index]), bytes(message), "message {index}");
        }
        assert!(bytes(sent.last().unwrap()).contains("cache_control"));
        let appended = &resent[sent.len()..];
        assert_eq!(appended.len(), 4, "the calls, two results and the prompt");
        assert_eq!(appended[0]["role"], "assistant");
        let prompt = appended[3]["content"][0]["text"].as_str().unwrap();
        assert!(prompt.starts_with(crate::compaction_reset::RECAP_PROMPT_PREFIX));
        for message in appended {
            assert!(!bytes(message).contains("cache_control"), "{message}");
        }
        let markers = |body: &serde_json::Value| bytes(body).matches("cache_control").count();
        assert_eq!(markers(&recap), markers(&before));
        assert_eq!(markers(&recap), 3);

        let changes: Vec<Option<FrontChange>> = (fronts.iter())
            .filter_map(|telemetry| match telemetry {
                CallTelemetry::Front(front) => Some(front.change),
                CallTelemetry::CalledTools(_) => None,
            })
            .collect();
        assert_eq!(changes[4], None, "the recap keeps the front: {changes:?}");
        assert_eq!(changes[5], Some(FrontChange::Reset));
        let reset = &(events.iter())
            .find(|event| event.event_type == COMPACTION_STREAM_EVENT)
            .expect("the reset is recorded")
            .data["reset"];
        assert_eq!(reset["applied"], true);
        assert_eq!(reset["hosted_tool_calls"], 0);

        let after = body(&requests[5]);
        let newest = after["messages"].as_array().unwrap().last().unwrap();
        assert!(bytes(newest).contains("cache_control"), "{newest}");
    }

    #[tokio::test]
    async fn a_responses_recap_keeps_the_previous_steps_wire_prefix_7957() {
        use crate::providers::openai_responses::{PROMPT_CACHE_KEY, request_body};
        use rsi_common::model_request_front::FrontChange;
        use serde_json::json;

        let (requests, fronts, events) = hosted_reset_turn(RESPONSES_HOSTED_MODEL, None).await;
        assert_eq!(requests.len(), 6);
        let (mut before, mut recap) = (request_body(&requests[3]), request_body(&requests[4]));
        assert_eq!(recap["tools"][0]["name"], "echo");
        assert_eq!(recap["tools"][1], json!({"type": "web_search"}));
        assert!(
            recap[PROMPT_CACHE_KEY]
                .as_str()
                .is_some_and(|key| key.starts_with("rsi-"))
        );
        let before_input = before.as_object_mut().unwrap().remove("input").unwrap();
        let recap_input = recap.as_object_mut().unwrap().remove("input").unwrap();
        before.as_object_mut().unwrap().remove("max_output_tokens");
        recap.as_object_mut().unwrap().remove("max_output_tokens");
        assert_eq!(recap, before);

        let sent = before_input.as_array().unwrap();
        let resent = recap_input.as_array().unwrap();
        assert_eq!(&resent[..sent.len()], sent);
        let appended = &resent[sent.len()..];
        assert_eq!(appended.len(), 5);
        assert_eq!(appended[0]["type"], "function_call");
        assert_eq!(appended[3]["type"], "function_call_output");
        assert_eq!(appended[4]["role"], "user");
        assert!(
            appended[4]["content"]
                .as_str()
                .unwrap()
                .starts_with(crate::compaction_reset::RECAP_PROMPT_PREFIX)
        );

        let changes: Vec<Option<FrontChange>> = fronts
            .iter()
            .filter_map(|telemetry| match telemetry {
                CallTelemetry::Front(front) => Some(front.change),
                CallTelemetry::CalledTools(_) => None,
            })
            .collect();
        assert_eq!(
            changes,
            [
                Some(FrontChange::Initial),
                None,
                None,
                None,
                None,
                Some(FrontChange::Reset)
            ]
        );
        let compaction = events
            .iter()
            .find(|event| event.event_type == COMPACTION_STREAM_EVENT)
            .expect("the reset is recorded");
        assert_eq!(compaction.data["reset"]["applied"], true);
    }

    /// #7638: a recap step whose hosted tools the provider rejects restarts with one prompt and still resets.
    #[tokio::test]
    async fn a_rejected_recap_step_restarts_with_one_prompt_7638() {
        let rejection = crate::errors::from_http(
            400,
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"tools.1: web_fetch_20250910 is not supported"}}"#,
            None,
        );
        let (requests, _fronts, events) =
            hosted_reset_turn(MESSAGES_HOSTED_MODEL, Some(LoopFault::provider(rejection))).await;
        assert_eq!(requests.len(), 7);
        let prompts = |request: &ChatRequest| {
            (request.messages.iter())
                .filter(|message| crate::compaction_reset::is_recap_prompt(message))
                .count()
        };
        assert_eq!(prompts(&requests[4]), 1);
        assert_eq!(prompts(&requests[5]), 1);
        assert!(requests[5].cache.one_off_tail);
        let names: Vec<&str> = (requests[5].tools.iter())
            .map(|spec| spec.name.as_str())
            .collect();
        assert_eq!(names, ["echo"]);
        assert_eq!(prompts(&requests[6]), 0);
        let reset = &(events.iter())
            .find(|event| event.event_type == COMPACTION_STREAM_EVENT)
            .expect("the reset is recorded")
            .data["reset"];
        assert_eq!(reset["applied"], true);
    }

    #[tokio::test]
    async fn a_reset_turn_tells_the_tools_its_triggers_and_budgets_read_file_7966() {
        let tools = Arc::new(EchoTools {
            specs: vec![function_spec("read_file")],
            ..EchoTools::default()
        });
        let mut params = params();
        params.compaction.reset = Some(rsi_common::compaction_policy::ResetCompaction::at(36_000));
        let (outcome, _, requests, _) = run_script_with_tools(
            vec![
                Ok(response("", vec![named_call("r1", "read_file")])),
                Ok(response("done", Vec::new())),
            ],
            None,
            params,
            tools.clone(),
        )
        .await;
        outcome.unwrap();

        for request in &requests {
            let description = &request.tools[0].description;
            assert!(
                description.contains("starts at 36000 conversation tokens"),
                "{description}"
            );
        }
        assert_eq!(
            requests[0].tools[0].description,
            requests[1].tools[0].description
        );
        let triggers = tools.triggers.lock().unwrap();
        let reset = triggers.last().and_then(|status| status.reset).unwrap();
        assert_eq!(reset.threshold_conversation_tokens, 36_000);
        assert_eq!(
            triggers.last().unwrap().compaction.threshold_live_tokens,
            75_000
        );
    }

    fn reset_header(events: &[StreamEvent]) -> String {
        let reset = &(events.iter())
            .find(|event| event.event_type == COMPACTION_STREAM_EVENT)
            .expect("the reset is recorded")
            .data["reset"];
        let notice = crate::compaction_reset::trigger_notice(
            reset["conversation_tokens_before"].as_u64().unwrap(),
            reset["threshold_tokens"].as_u64().unwrap(),
        );
        format!("{}\n{notice}", crate::compaction_reset::RECAP_HEADER)
    }

    /// #7515: one reset turn of four large echo results, then whatever
    /// `after_reset` scripts. With `recall` the tools offer the `recall` tool
    /// over an archive. Returns the requests, the events and the executed calls.
    async fn reset_turn_7515(
        recall: bool,
        recap: &str,
        after_reset: Vec<ChatResponse>,
    ) -> (Vec<ChatRequest>, Vec<StreamEvent>, Vec<String>) {
        reset_turn_with_ledger(recall, None, recap, after_reset).await
    }

    async fn reset_turn_with_ledger(
        recall: bool,
        ledger: Option<crate::ledger::PlanLedger>,
        recap: &str,
        after_reset: Vec<ChatResponse>,
    ) -> (Vec<ChatRequest>, Vec<StreamEvent>, Vec<String>) {
        let (requests, events, executed, _) =
            reset_turn_shadowed(recall, ledger, None, recap, after_reset).await;
        (requests, events, executed)
    }

    async fn reset_turn_shadowed(
        recall: bool,
        ledger: Option<crate::ledger::PlanLedger>,
        shadow_reply: Option<String>,
        recap: &str,
        after_reset: Vec<ChatResponse>,
    ) -> (Vec<ChatRequest>, Vec<StreamEvent>, Vec<String>, Vec<String>) {
        use rsi_common::compaction_policy::ResetCompaction;
        let archive = Arc::new(crate::recall::RecallArchive::new());
        // Never written: the turn reads events only.
        let spill = Arc::new(rsi_common::spill::SpillConfig {
            root: std::env::temp_dir().join("rsid-harness-recall-loop-test"),
            max_bytes: rsi_common::spill::DEFAULT_MAX_BYTES,
            max_lines: rsi_common::spill::DEFAULT_MAX_LINES,
            disabled: false,
        });
        let mut specs = vec![function_spec("echo")];
        if recall {
            specs.push(function_spec("recall"));
        }
        let tools = Arc::new(EchoTools {
            specs,
            output_pad: 8_000,
            vary_output: true,
            recall: recall.then(|| {
                (
                    Arc::clone(&archive),
                    crate::tools::recall::RecallTool::new(Arc::clone(&archive), spill),
                )
            }),
            ledger,
            shadow_reply,
            ..EchoTools::default()
        });
        let mut results: Vec<Result<ChatResponse, LoopFault>> = (0..4)
            .map(|n| Ok(response("", vec![named_call(&format!("r{n}"), "echo")])))
            .collect();
        results.push(Ok(response(recap, Vec::new())));
        results.extend(after_reset.into_iter().map(Ok));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let model = ScriptedModel {
            results: Mutex::new(results.into()),
            partials: None,
            requests: Arc::clone(&requests),
            settled: Arc::new(Mutex::new(Vec::new())),
            journal: Arc::new(Mutex::new(Vec::new())),
            summary: Some("never asked".into()),
            fronts: Arc::new(Mutex::new(Vec::new())),
            single_request: false,
            output_token_caps: None,
        };
        let mut params = params();
        params.max_iterations = 10;
        params.compaction = CompactionPolicy {
            reset: Some(ResetCompaction::at(8_000)),
            ..CompactionPolicy::default()
        };
        let (tx, mut rx) = mpsc::channel(256);
        run_loop(
            &model,
            tools.clone(),
            params,
            tx,
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        let requests = requests.lock().unwrap().clone();
        let executed = tools.executed.lock().unwrap().clone();
        let prompts = tools.shadow_prompts.lock().unwrap().clone();
        (requests, events, executed, prompts)
    }

    /// #8155: an applied reset records the shadow proposal and sends the request a run without the port sends.
    #[tokio::test]
    async fn an_applied_reset_records_the_shadow_proposal_8155() {
        let recap = "## Objective\nEcho four files.\n## Remaining plan\nSay done.";
        let shadow_of = |events: &[StreamEvent]| {
            events
                .iter()
                .find(|event| event.event_type == COMPACTION_STREAM_EVENT)
                .expect("the reset is recorded")
                .data["reset"]["shadow"]
                .clone()
        };
        let done = || vec![response("done", Vec::new())];

        let (plain, events, _, prompts) =
            reset_turn_shadowed(true, None, None, recap, done()).await;
        assert_eq!(shadow_of(&events), serde_json::Value::Null);
        assert_eq!(prompts.len(), 1);

        let reply = r#"{"keep":[0],"recap_grade":{"score":4,"missing":["file names"]}}"#;
        let (shadowed, events, _, prompts) =
            reset_turn_shadowed(true, None, Some(reply.into()), recap, done()).await;
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].contains("Exchanges:\n0 ("), "{}", prompts[0]);
        assert!(prompts[0].contains("Echo four files."));
        let shadow = shadow_of(&events);
        assert_eq!(shadow["span_first"], json!(1));
        assert_eq!(shadow["keep"], json!([0]));
        assert_eq!(shadow["recap_grade"], json!(4));
        assert_eq!(shadow["missing"], json!(["file names"]));
        assert_eq!(shadow["exchanges"][0]["event_count"], json!(8));
        assert_eq!(shadow["failure"], serde_json::Value::Null);
        let history = |requests: &[ChatRequest]| {
            requests[5]
                .messages
                .iter()
                .map(|message| message.content.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(history(&shadowed), history(&plain));

        let (_, events, _, _) =
            reset_turn_shadowed(true, None, Some("no idea".into()), recap, done()).await;
        let shadow = shadow_of(&events);
        assert_eq!(shadow["failure"], json!("no_json"));
        assert_eq!(shadow["keep"], json!([]));

        let (_, events, _, prompts) =
            reset_turn_shadowed(false, None, Some(reply.into()), recap, done()).await;
        assert!(prompts.is_empty());
        assert_eq!(shadow_of(&events), serde_json::Value::Null);
    }

    /// #7515: reset alone against reset plus recall, on a turn that needs a
    /// value only a dropped tool result held. Without an archive the reset is
    /// the #7487 one, byte for byte. With one, the recap prompt says recall
    /// exists, the recap names the archived events, and the model finds the
    /// dropped result by search and reads it back by its event number.
    #[tokio::test]
    async fn after_a_reset_recall_reads_back_a_dropped_tool_result_7515() {
        use crate::compaction_reset::is_recap_prompt;
        use crate::recall::{EventSpan, RECAP_PROMPT_NOTE, pointer_note};
        let recap = "## Objective\nEcho four files.\n## Remaining plan\nSay done.";
        let recall_call = |id: &str, arguments: &str| ToolCall {
            id: id.into(),
            name: "recall".into(),
            arguments: arguments.into(),
            hosted: false,
            hosted_result: None,
        };
        let reset_of = |events: &[StreamEvent]| {
            events
                .iter()
                .find(|event| event.event_type == COMPACTION_STREAM_EVENT)
                .expect("the reset is recorded")
                .data["reset"]
                .clone()
        };

        // Reset alone: the recap prompt and the reset history are unchanged.
        let (requests, events, _) =
            reset_turn_7515(false, recap, vec![response("done", Vec::new())]).await;
        assert_eq!(requests.len(), 6);
        let prompt = requests[4].messages.last().unwrap();
        assert!(is_recap_prompt(prompt));
        assert!(
            prompt
                .content
                .ends_with("under a section with nothing to report.")
        );
        assert_eq!(
            requests[5].messages[2].content,
            format!(
                "[Conversation summary: {}\n\n{recap}]",
                reset_header(&events)
            )
        );
        assert_eq!(reset_of(&events).get("archived_events"), None);

        // Reset plus recall.
        let (requests, events, executed) = reset_turn_7515(
            true,
            recap,
            vec![
                response("", vec![recall_call("q1", r##"{"query":"#3x"}"##)]),
                response("", vec![recall_call("q2", r#"{"events":"6"}"#)]),
                response("done", Vec::new()),
            ],
        )
        .await;
        assert_eq!(requests.len(), 8);
        let prompt = requests[4].messages.last().unwrap();
        assert!(is_recap_prompt(prompt));
        assert!(prompt.content.ends_with(RECAP_PROMPT_NOTE));

        // Four calls and four results were dropped and archived as events 1-8.
        let span = EventSpan { first: 1, last: 8 };
        let after = &requests[5].messages;
        assert_eq!(after.len(), 3);
        assert_eq!(
            after[2].content,
            format!(
                "[Conversation summary: {}\n\n{recap}\n\n{}]",
                reset_header(&events),
                pointer_note(span, span)
            )
        );
        assert_eq!(
            reset_of(&events)["archived_events"],
            json!({"first": 1, "last": 8})
        );

        // The search names the event; the range read returns it with its origin.
        let hit = requests[6].messages.last().unwrap();
        assert_eq!(hit.role, MessageRole::Tool);
        assert!(
            hit.content.starts_with(
                "[recall status=found origin=events 1-8]\n\
                 event 6 (tool result: echo) line 1: echo {\"id\":\"r2\"} #3xxx"
            ),
            "{}",
            &hit.content[..hit.content.len().min(200)]
        );
        let read = requests[7].messages.last().unwrap();
        assert!(
            read.content.starts_with(
                "[recall status=found origin=event 6]\n\
                 --- event 6 (tool result: echo) ---\n\
                 echo {\"id\":\"r2\"} #3xxx"
            ),
            "{}",
            &read.content[..read.content.len().min(200)]
        );
        assert!(read.content.len() > 8_000, "the whole result came back");
        assert_eq!(
            executed,
            ["echo", "echo", "echo", "echo", "recall", "recall"]
        );
        let reply = events
            .iter()
            .rev()
            .find(|event| event.event_type == "assistant")
            .and_then(|event| event.data["message"]["content"][0]["text"].as_str())
            .expect("the final reply");
        assert_eq!(reply, "done");
    }

    #[tokio::test]
    async fn a_reset_seeds_its_recap_with_the_plan_ledger_and_carries_it_word_for_word_7515() {
        use crate::compaction_reset::is_recap_prompt;
        use crate::ledger::{PlanLedger, recap_prompt_note, summary_note};
        let recap = "## Objective\nEcho four files.";
        let ledger = PlanLedger {
            objective: "Echo four files and report".into(),
            facts: vec!["r2 printed #3xxx".into()],
            rules: vec!["Never push main".into()],
            pointers: vec!["src/net.rs:12".into()],
            ..PlanLedger::default()
        };
        let (requests, events, _) = reset_turn_with_ledger(
            false,
            Some(ledger.clone()),
            recap,
            vec![response("done", Vec::new())],
        )
        .await;
        assert_eq!(requests.len(), 6);
        let prompt = requests[4].messages.last().unwrap();
        assert!(is_recap_prompt(prompt));
        assert!(prompt.content.ends_with(&recap_prompt_note(&ledger)));
        assert!(prompt.content.contains("Rules:\n- Never push main"));

        let summary = format!(
            "{}\n\n{recap}\n\n{}",
            reset_header(&events),
            summary_note(&ledger)
        );
        assert_eq!(
            requests[5].messages[2].content,
            format!("[Conversation summary: {summary}]")
        );
        let compaction = events
            .iter()
            .find(|event| event.event_type == COMPACTION_STREAM_EVENT)
            .expect("the reset is recorded");
        assert_eq!(compaction.data["summary"], json!(summary));

        let (requests, events, _) = reset_turn_with_ledger(
            false,
            Some(PlanLedger::default()),
            recap,
            vec![response("done", Vec::new())],
        )
        .await;
        assert_eq!(
            requests[5].messages[2].content,
            format!(
                "[Conversation summary: {}\n\n{recap}]",
                reset_header(&events)
            )
        );
    }

    fn hygiene(model: &str) -> LoopParams {
        LoopParams {
            model: model.into(),
            reasoning_effort: Some("high".into()),
            cache: crate::profile::CachePreference::Hygiene,
            ..params()
        }
    }

    /// #7510: under cache hygiene every request carries the session key, and the
    /// bounded wrap-up step keeps the whole tool list (the front stays whole); a
    /// call outside the handoff and wake tools is still refused, never run.
    #[tokio::test]
    async fn hygiene_keeps_the_wrap_up_front_whole_and_still_refuses_other_tools() {
        let tools = Arc::new(EchoTools {
            specs: vec![
                function_spec("read_file"),
                function_spec("rsi_control_update_issue"),
                function_spec("schedule_wake"),
            ],
            ..EchoTools::default()
        });
        let mut results: Vec<Result<ChatResponse, LoopFault>> = (0..4)
            .map(|n| {
                Ok(response(
                    "",
                    vec![named_call(&format!("r{n}"), "read_file")],
                ))
            })
            .collect();
        results.push(Ok(response(
            "",
            vec![
                named_call("handoff", "rsi_control_update_issue"),
                named_call("late", "read_file"),
            ],
        )));
        let (outcome, events, requests, _settled) =
            run_script_with_tools(results, None, hygiene("gpt-5.6"), tools.clone()).await;
        outcome.unwrap();
        assert_eq!(requests.len(), 5);
        let key = requests[0]
            .cache
            .session_key
            .clone()
            .expect("a session key");
        for request in &requests {
            assert_eq!(request.cache.session_key.as_ref(), Some(&key));
            assert!(!request.cache.one_off);
            assert!(!request.tool_choice_none);
        }
        let names = |request: &ChatRequest| -> Vec<String> {
            request.tools.iter().map(|spec| spec.name.clone()).collect()
        };
        assert_eq!(
            names(&requests[4]),
            names(&requests[3]),
            "the wrap-up front is unchanged"
        );
        assert_eq!(requests[4].tools.len(), 3);
        let executed = tools.executed.lock().unwrap().clone();
        assert_eq!(
            executed.last().map(String::as_str),
            Some("rsi_control_update_issue")
        );
        assert_eq!(executed.len(), 5);
        let late = events
            .iter()
            .find(|event| event.event_type == "tool_result" && event.data["tool_use_id"] == "late")
            .expect("the refused call gets a result");
        assert_eq!(late.data["is_error"], true);
        assert!(
            late.data["content"]
                .as_str()
                .unwrap()
                .contains(WRAP_UP_TOOL_REFUSED)
        );
    }

    /// #7510: a tool-less wrap-up keeps its tools under hygiene and refuses every
    /// client call; the base profile still clears the tools (#1039) and sends no key.
    #[tokio::test]
    async fn hygiene_keeps_a_tool_less_wrap_up_front_and_refuses_every_call() {
        let script = || {
            let mut results: Vec<Result<ChatResponse, LoopFault>> = (0..4)
                .map(|n| {
                    Ok(response(
                        "",
                        vec![named_call(&format!("r{n}"), "read_file")],
                    ))
                })
                .collect();
            results.push(Ok(response(
                "summary",
                vec![named_call("late", "read_file")],
            )));
            results
        };
        let tools = || {
            Arc::new(EchoTools {
                specs: vec![function_spec("read_file")],
                ..EchoTools::default()
            })
        };
        let kept = tools();
        let (outcome, events, requests, _settled) =
            run_script_with_tools(script(), None, hygiene("gpt-5.6"), kept.clone()).await;
        outcome.unwrap();
        assert_eq!(requests.len(), 5);
        assert_eq!(requests[4].tools.len(), 1);
        assert!(!requests[4].tool_choice_none);
        assert_eq!(
            kept.executed.lock().unwrap().len(),
            4,
            "the late call never runs"
        );
        let late = events
            .iter()
            .find(|event| event.event_type == "tool_result" && event.data["tool_use_id"] == "late")
            .expect("the refused call gets a result");
        let content = late.data["content"].as_str().unwrap();
        assert!(content.contains(WRAP_UP_TOOL_REFUSED) && content.contains("no tool can run"));

        let (outcome, _events, requests, _settled) =
            run_script_with_tools(script(), None, params(), tools()).await;
        outcome.unwrap();
        assert!(requests[4].tools.is_empty());
        assert!(
            requests
                .iter()
                .all(|request| request.cache == RequestCache::default())
        );
    }

    /// #7510: a length-stop retry keeps the effort under hygiene where the effort
    /// is part of the cached prefix (an Anthropic model) and lowers it elsewhere.
    #[tokio::test]
    async fn hygiene_retries_keep_the_effort_only_where_it_is_cached() {
        for (model, retry_effort) in [("claude-opus-5-5", "high"), ("gpt-5.6", "low")] {
            let (outcome, _events, requests, _settled) = run_script_with(
                vec![
                    Ok(length_stop("")),
                    Ok(response("", vec![echo_call(1)])),
                    Ok(response("all done", Vec::new())),
                ],
                None,
                hygiene(model),
            )
            .await;
            outcome.unwrap();
            assert_eq!(
                requests[0].reasoning_effort.as_deref(),
                Some("high"),
                "{model}"
            );
            assert_eq!(
                requests[1].reasoning_effort.as_deref(),
                Some(retry_effort),
                "{model}"
            );
            assert_eq!(requests[1].max_tokens, Some(32_768), "{model}");
        }
    }
}
