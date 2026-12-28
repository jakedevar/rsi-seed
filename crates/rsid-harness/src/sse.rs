//! Server-Sent Events parser for streaming LLM responses.
//!
//! Handles two wire formats:
//! - OpenAI: `data: {json}` with `data: [DONE]` sentinel
//! - Anthropic: `event: TYPE\ndata: {json}` stateful pairs
//!
//! Extracted and generalized from openai.rs:411-552.

use crate::errors::{DetailCode, ProviderError};
use crate::stream_limits::{
    MAX_ANTHROPIC_SSE_LINE_BYTES, MAX_CHAT_SSE_LINE_BYTES, MAX_INDEXED_TOOL_CALLS,
    MAX_STREAM_ERROR_BYTES, SseLines, StreamBudget, bounded_json, limit_error,
};
use crate::types::*;
use futures::{Stream, StreamExt};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Accumulated state for tool call deltas during streaming.
#[derive(Debug, Clone, Default)]
pub struct AccumulatedToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
    pub hosted: bool,
    pub hosted_result: Option<serde_json::Value>,
    pub is_result: bool,
}

/// A provider-reported USD cost from a chat-completions `usage` object
/// (OpenRouter returns `usage.cost`). Only a finite, non-negative number
/// counts; anything else is "not reported", never an estimate.
pub fn reported_cost_usd(usage: &serde_json::Value) -> Option<f64> {
    usage
        .get("cost")
        .and_then(serde_json::Value::as_f64)
        .filter(|cost| cost.is_finite() && *cost >= 0.0)
}

/// #7497: prompt tokens written to the provider's prompt cache. OpenAI
/// Responses and OpenRouter report them nested under the prompt details
/// (`input_tokens_details.cache_write_tokens` on Responses,
/// `prompt_tokens_details.cache_write_tokens` on Chat Completions); a
/// top-level `usage.cache_write_tokens` is read only when the nested counter
/// is absent, never added to it. `None` when neither is reported.
pub fn cache_write_tokens(usage: &serde_json::Value, details: &str) -> Option<u64> {
    usage
        .get(details)
        .and_then(|d| d.get("cache_write_tokens"))
        .and_then(serde_json::Value::as_u64)
        .or_else(|| {
            usage
                .get("cache_write_tokens")
                .and_then(serde_json::Value::as_u64)
        })
}

/// Fold a Chat Completions `usage` object into `usage` (#2253): the prompt and
/// completion counts, a provider-reported cost, and the nested token details
/// (`prompt_tokens_details.cached_tokens` and `.cache_write_tokens`,
/// `completion_tokens_details.reasoning_tokens`). `completion_tokens` already
/// counts reasoning tokens, and `prompt_tokens` already counts cached ones.
pub fn apply_chat_usage(usage: &mut TokenUsage, u: &serde_json::Value) {
    usage.reported.prompt |= u
        .get("prompt_tokens")
        .or_else(|| u.get("input_tokens"))
        .and_then(|v| v.as_u64())
        .is_some();
    usage.reported.output |= u
        .get("completion_tokens")
        .or_else(|| u.get("output_tokens"))
        .and_then(|v| v.as_u64())
        .is_some();
    usage.prompt_tokens = u
        .get("prompt_tokens")
        .or_else(|| u.get("input_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    usage.completion_tokens = usage.completion_tokens.saturating_add(
        u.get("completion_tokens")
            .or_else(|| u.get("output_tokens"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
    );
    usage.total_tokens = usage.prompt_tokens.saturating_add(usage.completion_tokens);
    usage.cost_usd = reported_cost_usd(u).or(usage.cost_usd);
    if let Some(cached) = u
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(serde_json::Value::as_u64)
    {
        usage.reported.cache_read = true;
        usage.cache_read_tokens = cached;
    }
    if let Some(written) = cache_write_tokens(u, "prompt_tokens_details") {
        usage.reported.cache_creation = true;
        usage.cache_creation_tokens = written;
    }
    if let Some(reasoning) = u
        .get("completion_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(serde_json::Value::as_u64)
    {
        usage.reported.reasoning = true;
        usage.reasoning_tokens = reasoning;
    }
}

pub const PROVIDER_WARNING: &str = "The provider reported a request warning.";

/// Report the presence of a warning, never its provider-controlled contents.
pub fn chat_warning(json: &serde_json::Value) -> Option<String> {
    match json.get("warning")? {
        serde_json::Value::String(text) if text.trim().is_empty() => return None,
        serde_json::Value::Null => return None,
        _ => {}
    }
    Some(PROVIDER_WARNING.to_owned())
}

/// Fold one streamed tool-call `name` fragment into the accumulated name
/// (#2253). Providers stream the name in two shapes and the Inception docs do
/// not say which Mercury uses, so both are handled: a name split across chunks
/// (`"get_"`, `"weather"`) is appended, and a name repeated in every chunk
/// (`"get_weather"`, `"get_weather"`) or sent as a growing prefix
/// (`"get_"`, `"get_weather"`) is never doubled.
pub fn merge_tool_name(accumulated: &mut String, fragment: &str) {
    if fragment.is_empty() || accumulated.as_str() == fragment {
        return;
    }
    if fragment.starts_with(accumulated.as_str()) {
        // Empty accumulator, or a cumulative name that grew.
        *accumulated = fragment.to_string();
    } else {
        accumulated.push_str(fragment);
    }
}

/// The payload of one SSE `data` line, with or without the space after the
/// colon (`data: {..}` and `data:{..}` are both valid SSE), or `None` for any
/// other line (#2253).
fn sse_data_payload(line: &str) -> Option<&str> {
    line.strip_prefix("data:").map(str::trim)
}

/// What a Chat Completions stream accumulated.
#[derive(Debug, Default)]
pub struct OpenAiStreamResult {
    pub content: String,
    pub tool_calls: Vec<AccumulatedToolCall>,
    pub usage: TokenUsage,
    pub finish_reason: Option<String>,
    /// The thinking text streamed beside the answer (`reasoning_content` or
    /// `reasoning` deltas, #3170).
    pub reasoning: Option<String>,
    /// The streamed `reasoning_details` blocks, merged by index (#3170).
    pub reasoning_details: Option<Vec<serde_json::Value>>,
}

/// The streamed `reasoning_details` blocks, merged by index (#3170).
///
/// OpenRouter streams each block under an `index`; a later delta with the same
/// index continues it (its text-like fields append, any other field replaces).
/// A block with no index is appended as its own block. A hash index maps each
/// wire index to its block, so merging is linear in the stream, not quadratic
/// in the number of distinct indices (#5993).
#[derive(Debug, Default)]
pub struct ReasoningDetails {
    blocks: Vec<serde_json::Value>,
    by_index: std::collections::HashMap<u64, usize>,
}

impl ReasoningDetails {
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    pub fn into_blocks(self) -> Vec<serde_json::Value> {
        self.blocks
    }

    /// Merge one streamed block, charging `budget` for what it adds.
    pub fn merge(
        &mut self,
        delta: &serde_json::Value,
        budget: &mut StreamBudget,
    ) -> Result<(), ProviderError> {
        let index = delta.get("index").and_then(serde_json::Value::as_u64);
        let existing = index
            .and_then(|index| self.by_index.get(&index).copied())
            .and_then(|position| self.blocks.get_mut(position));
        let (Some(existing), Some(fields)) = (existing, delta.as_object()) else {
            budget.charge_entry(value_bytes(delta))?;
            if let Some(index) = index {
                self.by_index.entry(index).or_insert(self.blocks.len());
            }
            self.blocks.push(delta.clone());
            return Ok(());
        };
        let Some(target) = existing.as_object_mut() else {
            return Ok(());
        };
        for (key, value) in fields {
            budget.charge(key.len().saturating_add(value_bytes(value)))?;
            match (target.get_mut(key), value.as_str()) {
                (Some(serde_json::Value::String(old)), Some(new))
                    if matches!(key.as_str(), "text" | "summary" | "data") =>
                {
                    old.push_str(new);
                }
                _ => {
                    target.insert(key.clone(), value.clone());
                }
            }
        }
        Ok(())
    }
}

/// Bytes a wire value holds: a string's length, else its compact JSON length
/// (the record is already bounded, so this is bounded too).
fn value_bytes(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::String(text) => text.len(),
        other => other.to_string().len(),
    }
}

/// Read an OpenAI-format SSE stream, emitting chunks and accumulating the response.
///
/// Extracted from `openai.rs::read_sse_stream()` with generalized types.
pub async fn read_openai_sse_stream<S, B, E>(
    byte_stream: S,
    chunk_tx: &mpsc::Sender<StreamChunk>,
    cancel: &CancellationToken,
) -> Result<OpenAiStreamResult, ProviderError>
where
    S: Stream<Item = Result<B, E>>,
    B: AsRef<[u8]>,
{
    read_openai_sse_stream_with_budget(byte_stream, chunk_tx, cancel, StreamBudget::default()).await
}

/// [`read_openai_sse_stream`] with an explicit aggregate output budget, normally
/// [`StreamBudget::for_max_output_tokens`] of the request (#5993).
pub async fn read_openai_sse_stream_with_budget<S, B, E>(
    byte_stream: S,
    chunk_tx: &mpsc::Sender<StreamChunk>,
    cancel: &CancellationToken,
    mut budget: StreamBudget,
) -> Result<OpenAiStreamResult, ProviderError>
where
    S: Stream<Item = Result<B, E>>,
    B: AsRef<[u8]>,
{
    let mut content = String::new();
    let mut tool_calls: Vec<AccumulatedToolCall> = Vec::new();
    let mut finish_reason: Option<String> = None;
    let mut usage = TokenUsage::default();
    let mut lines = SseLines::new(MAX_CHAT_SSE_LINE_BYTES);
    let mut complete = false;
    let mut last_warning: Option<String> = None;
    let mut reasoning = String::new();
    let mut reasoning_details = ReasoningDetails::default();
    let finished = |content: String,
                    tool_calls: Vec<AccumulatedToolCall>,
                    usage: TokenUsage,
                    finish_reason: Option<String>,
                    reasoning: String,
                    reasoning_details: ReasoningDetails| OpenAiStreamResult {
        content,
        tool_calls,
        usage,
        finish_reason,
        reasoning: (!reasoning.trim().is_empty()).then_some(reasoning),
        reasoning_details: (!reasoning_details.is_empty()).then(|| reasoning_details.into_blocks()),
    };

    let mut byte_stream = std::pin::pin!(byte_stream);

    loop {
        let chunk = tokio::select! {
            _ = cancel.cancelled() => {
                return Ok(finished(
                    content,
                    tool_calls,
                    usage,
                    Some("cancelled".into()),
                    reasoning,
                    reasoning_details,
                ));
            }
            chunk = byte_stream.next() => chunk,
        };

        let chunk = match chunk {
            Some(Ok(bytes)) => bytes,
            Some(Err(_)) => {
                return Err(stream_disconnect());
            }
            None => break,
        };

        let mut input = chunk.as_ref();
        while !input.is_empty() {
            let Some(raw_line) = lines.next(&mut input)? else {
                break;
            };
            let line = String::from_utf8_lossy(&raw_line);
            let line = line.trim();

            if line.is_empty() || line.starts_with(':') {
                continue;
            }

            let Some(data) = sse_data_payload(line) else {
                continue;
            };

            if data == "[DONE]" {
                complete = true;
                break;
            }

            let json: serde_json::Value = match serde_json::from_str(data) {
                Ok(v) => v,
                Err(_) => continue,
            };

            // An upstream failure reported inside the stream (OpenRouter sends
            // one when the routed provider dies mid-response, #3163).
            if let Some(error) = json.get("error").filter(|error| !error.is_null()) {
                return Err(stream_error_event(error));
            }

            // A provider notice, such as a reset parameter (#2253).
            if let Some(warning) = chat_warning(&json)
                && last_warning.as_deref() != Some(warning.as_str())
            {
                tracing::warn!(%warning, "chat completions provider warning");
                last_warning = Some(warning.clone());
                let _ = chunk_tx
                    .send(StreamChunk {
                        delta_text: String::new(),
                        tool_call_deltas: Vec::new(),
                        is_final: false,
                        usage: None,
                        stop_reason: None,
                        warning: Some(warning),
                    })
                    .await;
            }

            // Extract usage from final chunk
            if let Some(u) = json.get("usage").filter(|u| !u.is_null()) {
                apply_chat_usage(&mut usage, u);
            }

            let Some(choice) = json
                .get("choices")
                .and_then(|c| c.as_array())
                .and_then(|c| c.first())
            else {
                continue;
            };

            if let Some(fr) = choice.get("finish_reason").and_then(|v| v.as_str()) {
                finish_reason = Some(fr.to_string());
            }

            let Some(delta) = choice.get("delta") else {
                continue;
            };

            // Thinking text and structured reasoning blocks (#3170). Kept for
            // replay; never shown as answer text.
            if let Some(text) = ["reasoning_content", "reasoning"]
                .iter()
                .find_map(|key| delta.get(*key).and_then(|v| v.as_str()))
            {
                budget.charge(text.len())?;
                reasoning.push_str(text);
            }
            if let Some(blocks) = delta.get("reasoning_details").and_then(|v| v.as_array()) {
                for block in blocks {
                    reasoning_details.merge(block, &mut budget)?;
                }
            }

            // Text content
            if let Some(text) = delta.get("content").and_then(|v| v.as_str())
                && !text.is_empty()
            {
                budget.charge(text.len())?;
                content.push_str(text);
                let _ = chunk_tx
                    .send(StreamChunk {
                        delta_text: text.to_string(),
                        tool_call_deltas: Vec::new(),
                        is_final: false,
                        usage: None,
                        stop_reason: None,
                        warning: None,
                    })
                    .await;
            }

            // Tool call deltas
            if let Some(tcs) = delta.get("tool_calls").and_then(|v| v.as_array()) {
                let mut deltas = Vec::new();
                for tc_delta in tcs {
                    let idx = tc_delta.get("index").and_then(|v| v.as_u64()).unwrap_or(0);
                    let idx = usize::try_from(idx)
                        .ok()
                        .filter(|idx| *idx < MAX_INDEXED_TOOL_CALLS)
                        .ok_or_else(limit_error)?;
                    while tool_calls.len() <= idx {
                        budget.charge_entry(0)?;
                        tool_calls.push(AccumulatedToolCall::default());
                    }
                    let mut delta = ToolCallDelta {
                        index: idx,
                        id: None,
                        name: None,
                        arguments_delta: String::new(),
                    };
                    // Inception ToolCallDelta: id/type appear on the first
                    // chunk per index; later chunks may carry null/empty IDs.
                    // Keep the first nonempty ID stable for this call (#6028).
                    if let Some(id) = tc_delta.get("id").and_then(|v| v.as_str()) {
                        budget.charge(id.len())?;
                        if !id.trim().is_empty() && tool_calls[idx].id.is_empty() {
                            tool_calls[idx].id = id.to_string();
                            delta.id = Some(id.to_string());
                        }
                    }
                    if let Some(func) = tc_delta.get("function") {
                        if let Some(name) = func.get("name").and_then(|v| v.as_str()) {
                            budget.charge(name.len())?;
                            merge_tool_name(&mut tool_calls[idx].name, name);
                            delta.name = Some(name.to_string());
                        }
                        if let Some(args) = func.get("arguments").and_then(|v| v.as_str()) {
                            budget.charge(args.len())?;
                            tool_calls[idx].arguments.push_str(args);
                            delta.arguments_delta = args.to_string();
                        }
                    }
                    deltas.push(delta);
                }
                if !deltas.is_empty() {
                    let _ = chunk_tx
                        .send(StreamChunk {
                            delta_text: String::new(),
                            tool_call_deltas: deltas,
                            is_final: false,
                            usage: None,
                            stop_reason: None,
                            warning: None,
                        })
                        .await;
                }
            }
        }
    }

    if !complete && finish_reason.is_none() {
        return Err(stream_disconnect());
    }
    Ok(finished(
        content,
        tool_calls,
        usage,
        finish_reason,
        reasoning,
        reasoning_details,
    ))
}

/// Whether a `content_block_start` input is only the placeholder the provider
/// sends before streaming the real input.
fn is_empty_input(input: &serde_json::Value) -> bool {
    match input {
        serde_json::Value::Null => true,
        serde_json::Value::Object(map) => map.is_empty(),
        _ => false,
    }
}

/// Anthropic Messages streaming state shared by the SSE reader (direct API)
/// and the Bedrock event-stream reader. Events arrive in order:
/// - `message_start`: contains model, usage.input_tokens
/// - `content_block_start`: block type (text, tool_use, hosted server tools)
/// - `content_block_delta`: incremental text or tool input JSON
/// - `content_block_stop`: end of block
/// - `message_delta`: stop_reason, usage.output_tokens
/// - `message_stop`: end of message
#[derive(Default)]
pub struct AnthropicStreamState {
    content: String,
    tool_calls: Vec<AccumulatedToolCall>,
    finish_reason: Option<String>,
    usage: TokenUsage,
    complete: bool,
    // Which tool call index a delta extends.
    current_tool_idx: Option<usize>,
    // Aggregate accumulated-output allowance (#5993).
    budget: StreamBudget,
    // The response's content blocks in order, kept when it holds thinking (#7281).
    blocks: crate::providers::anthropic_thinking::ContentLayout,
}

/// What an Anthropic stream accumulated: the text, the tool calls, the usage, the
/// stop reason and, when the response held thinking, its content blocks in order
/// ([`crate::providers::anthropic_thinking::ContentLayout`], #7281).
pub type AnthropicStreamResult = (
    String,
    Vec<AccumulatedToolCall>,
    TokenUsage,
    Option<String>,
    Option<Vec<serde_json::Value>>,
);

impl AnthropicStreamState {
    /// A state whose accumulated output is bounded by `budget` (#5993).
    pub fn with_budget(budget: StreamBudget) -> Self {
        Self {
            budget,
            ..Self::default()
        }
    }

    /// Apply one decoded stream event, leaving `json` intact. Readers that own
    /// the event use [`Self::apply_taking`] instead, which avoids this copy.
    pub async fn apply(
        &mut self,
        event_type: &str,
        json: &serde_json::Value,
        chunk_tx: &mpsc::Sender<StreamChunk>,
    ) -> Result<(), ProviderError> {
        let mut json = json.clone();
        self.apply_taking(event_type, &mut json, chunk_tx).await
    }

    /// Apply one decoded stream event, moving a hosted result block out of
    /// `json` (it is left `null`) rather than cloning it (#5997): a hosted
    /// PDF can be a quarter-gigabyte string.
    pub async fn apply_taking(
        &mut self,
        event_type: &str,
        json: &mut serde_json::Value,
        chunk_tx: &mpsc::Sender<StreamChunk>,
    ) -> Result<(), ProviderError> {
        match event_type {
            "message_start" => {
                // Extract input token usage
                if let Some(u) = json.get("message").and_then(|m| m.get("usage")) {
                    self.usage.reported.prompt |=
                        u.get("input_tokens").and_then(|v| v.as_u64()).is_some();
                    self.usage.reported.cache_creation |= u
                        .get("cache_creation_input_tokens")
                        .and_then(|v| v.as_u64())
                        .is_some();
                    self.usage.reported.cache_read |= u
                        .get("cache_read_input_tokens")
                        .and_then(|v| v.as_u64())
                        .is_some();
                    self.usage.prompt_tokens =
                        u.get("input_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
                    self.usage.cache_creation_tokens = u
                        .get("cache_creation_input_tokens")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    self.usage.cache_read_tokens = u
                        .get("cache_read_input_tokens")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                }
            }
            "content_block_start" => {
                let block = json.get("content_block");
                let block_type = block
                    .and_then(|b| b.get("type"))
                    .and_then(|t| t.as_str())
                    .unwrap_or("")
                    .to_owned();
                let block_type = block_type.as_str();
                self.budget.charge(self.blocks.start(block))?;
                if matches!(block_type, "tool_use" | "server_tool_use") {
                    let field = |name: &str| {
                        block
                            .and_then(|b| b.get(name))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string()
                    };
                    // The start event carries a placeholder `{}` for a streamed
                    // call, and the real input follows as `input_json_delta`
                    // chunks. Keeping the placeholder would concatenate two JSON
                    // values (`{}{"command":...}`) and fail to parse (#6009); only
                    // a non-empty start input is kept as the arguments.
                    let arguments = block
                        .and_then(|b| b.get("input"))
                        .filter(|input| !is_empty_input(input))
                        .map(serde_json::Value::to_string)
                        .unwrap_or_default();
                    let (id, name) = (field("id"), field("name"));
                    self.budget
                        .charge_entry(id.len() + name.len() + arguments.len())?;
                    self.tool_calls.push(AccumulatedToolCall {
                        id,
                        name,
                        arguments,
                        hosted: block_type == "server_tool_use",
                        hosted_result: None,
                        is_result: false,
                    });
                    self.current_tool_idx = Some(self.tool_calls.len() - 1);
                } else if matches!(
                    block_type,
                    "web_search_tool_result" | "web_fetch_tool_result"
                ) {
                    let block = json
                        .get_mut("content_block")
                        .map(serde_json::Value::take)
                        .unwrap_or_default();
                    let id = block
                        .get("tool_use_id")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    // The hosted document itself is not output tokens (it has
                    // its own per-record bound); the entry still costs.
                    self.budget.charge_entry(id.len())?;
                    self.tool_calls.push(AccumulatedToolCall {
                        id,
                        name: String::new(),
                        arguments: String::new(),
                        hosted: true,
                        hosted_result: Some(block),
                        is_result: true,
                    });
                    self.current_tool_idx = None;
                } else {
                    self.current_tool_idx = None;
                }
            }
            "content_block_delta" => {
                let delta = json.get("delta");
                let delta_type = delta
                    .and_then(|d| d.get("type"))
                    .and_then(|t| t.as_str())
                    .unwrap_or("");
                match delta_type {
                    "text_delta" => {
                        if let Some(text) =
                            delta.and_then(|d| d.get("text")).and_then(|t| t.as_str())
                        {
                            self.budget.charge(text.len())?;
                            self.content.push_str(text);
                            self.blocks.extend_text(text);
                            let _ = chunk_tx
                                .send(StreamChunk {
                                    delta_text: text.to_string(),
                                    tool_call_deltas: Vec::new(),
                                    is_final: false,
                                    usage: None,
                                    stop_reason: None,
                                    warning: None,
                                })
                                .await;
                        }
                    }
                    "thinking_delta" | "signature_delta" => {
                        if let Some(delta) = delta {
                            self.budget.charge(self.blocks.extend(delta_type, delta))?;
                        }
                    }
                    "input_json_delta" => {
                        if let Some(idx) = self.current_tool_idx
                            && let Some(partial) = delta
                                .and_then(|d| d.get("partial_json"))
                                .and_then(|p| p.as_str())
                            && let Some(tc) = self.tool_calls.get_mut(idx)
                        {
                            self.budget.charge(partial.len())?;
                            tc.arguments.push_str(partial);
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                self.blocks.stop();
                // A call that streamed no input (a tool with no parameters) is
                // the empty object, never the empty string.
                if let Some(tc) = self
                    .current_tool_idx
                    .and_then(|idx| self.tool_calls.get_mut(idx))
                    && tc.arguments.trim().is_empty()
                {
                    tc.arguments = "{}".to_string();
                }
                self.current_tool_idx = None;
            }
            "message_delta" => {
                if let Some(sr) = json
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(|s| s.as_str())
                {
                    self.finish_reason = Some(sr.to_string());
                }
                if let Some(u) = json.get("usage") {
                    self.usage.reported.output |=
                        u.get("output_tokens").and_then(|v| v.as_u64()).is_some();
                    self.usage.completion_tokens =
                        u.get("output_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
                }
            }
            "message_stop" => {
                self.complete = true;
            }
            _ => {}
        }
        Ok(())
    }

    /// The partial result returned when the caller cancels mid-stream.
    pub fn cancelled(self) -> AnthropicStreamResult {
        (
            self.content,
            self.tool_calls,
            self.usage,
            Some("cancelled".into()),
            self.blocks.into_blocks(),
        )
    }

    /// Final result once the transport ends; a stream that ended before
    /// `message_stop` or a stop reason is a transient disconnect.
    pub fn finish(mut self) -> Result<AnthropicStreamResult, ProviderError> {
        self.usage.total_tokens = self
            .usage
            .prompt_tokens
            .saturating_add(self.usage.completion_tokens)
            .saturating_add(self.usage.cache_creation_tokens)
            .saturating_add(self.usage.cache_read_tokens);
        if !self.complete && self.finish_reason.is_none() {
            return Err(stream_disconnect());
        }
        Ok((
            self.content,
            self.tool_calls,
            self.usage,
            self.finish_reason,
            self.blocks.into_blocks(),
        ))
    }
}

/// Read an Anthropic-format SSE stream (`event: TYPE` + `data: {json}` pairs).
pub async fn read_anthropic_sse_stream<S, B, E>(
    byte_stream: S,
    chunk_tx: &mpsc::Sender<StreamChunk>,
    cancel: &CancellationToken,
) -> Result<AnthropicStreamResult, ProviderError>
where
    S: Stream<Item = Result<B, E>>,
    B: AsRef<[u8]>,
{
    read_anthropic_sse_stream_with_budget(byte_stream, chunk_tx, cancel, StreamBudget::default())
        .await
}

/// [`read_anthropic_sse_stream`] with an explicit aggregate output budget,
/// normally [`StreamBudget::for_max_output_tokens`] of the request (#5993).
pub async fn read_anthropic_sse_stream_with_budget<S, B, E>(
    byte_stream: S,
    chunk_tx: &mpsc::Sender<StreamChunk>,
    cancel: &CancellationToken,
    budget: StreamBudget,
) -> Result<AnthropicStreamResult, ProviderError>
where
    S: Stream<Item = Result<B, E>>,
    B: AsRef<[u8]>,
{
    let mut state = AnthropicStreamState::with_budget(budget);
    let mut lines = SseLines::new(MAX_ANTHROPIC_SSE_LINE_BYTES);
    let mut current_event_type = String::new();
    let mut byte_stream = std::pin::pin!(byte_stream);

    loop {
        let chunk = tokio::select! {
            _ = cancel.cancelled() => return Ok(state.cancelled()),
            chunk = byte_stream.next() => chunk,
        };

        let chunk = match chunk {
            Some(Ok(bytes)) => bytes,
            Some(Err(_)) => {
                return Err(stream_disconnect());
            }
            None => break,
        };

        let mut input = chunk.as_ref();
        while !input.is_empty() {
            let Some(raw_line) = lines.next(&mut input)? else {
                break;
            };
            let line = decode_anthropic_line(&raw_line)?;
            let line = line.trim();

            if line.is_empty() {
                continue;
            }

            // Track event type
            if let Some(et) = line.strip_prefix("event: ") {
                current_event_type = et.trim().to_string();
                continue;
            }

            let data = match line.strip_prefix("data: ") {
                Some(d) => d.trim(),
                None => continue,
            };

            let mut json: serde_json::Value = match serde_json::from_str(data) {
                Ok(v) => v,
                Err(_) => continue,
            };
            // An `error` event (for example `overloaded_error`) is an
            // upstream failure, not a stream to keep reading (#3163).
            if current_event_type == "error"
                || json.get("type").and_then(|t| t.as_str()) == Some("error")
            {
                return Err(stream_error_event(json.get("error").unwrap_or(&json)));
            }
            state
                .apply_taking(&current_event_type, &mut json, chunk_tx)
                .await?;
        }
    }

    state.finish()
}

/// Decode one raw line. Up to the Chat bound the whole line is decoded lossily.
/// Above it (only hosted documents) decoding is strict and borrows: lossy
/// replacement would allocate up to three times a quarter-gigabyte line, and
/// valid JSON from Anthropic never needs it (#5997).
fn decode_anthropic_line(raw: &[u8]) -> Result<std::borrow::Cow<'_, str>, ProviderError> {
    if raw.len() <= MAX_CHAT_SSE_LINE_BYTES {
        return Ok(String::from_utf8_lossy(raw));
    }
    std::str::from_utf8(raw)
        .map(std::borrow::Cow::Borrowed)
        .map_err(|_| limit_error())
}

pub fn stream_disconnect() -> ProviderError {
    ProviderError::transient(DetailCode::StreamDisconnected)
}

/// Classify an error object a provider sent inside an otherwise healthy stream
/// (`{"error": {"code": 502 | "server_error", "type": .., "message": ..}}`).
/// A numeric code reads as the HTTP status it names; a name reads by its
/// wording. An error that says nothing recognisable is treated as a transient
/// upstream failure: the step is retried a bounded number of times.
pub fn stream_error_event(error: &serde_json::Value) -> ProviderError {
    use crate::errors::ProviderErrorClass as Class;
    let Ok(body) = bounded_json(error, MAX_STREAM_ERROR_BYTES) else {
        return limit_error();
    };
    let field = |name: &str| {
        error
            .get(name)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase()
    };
    let message: String = field("message").chars().take(4096).collect();
    if let Some(status) = ["status", "status_code", "http_status", "code"]
        .into_iter()
        .filter_map(|key| error.get(key))
        .find_map(|value| {
            value
                .as_u64()
                .or_else(|| value.as_str()?.parse().ok())
                .and_then(|code| u16::try_from(code).ok())
                .filter(|code| (100..=599).contains(code))
        })
    {
        let mut classified = crate::errors::from_http(status, &body, None);
        if classified.class == Class::BadRequest && matches!(status, 408 | 409 | 425) {
            classified.class = Class::Transient;
            classified.detail_code = DetailCode::StreamError;
        }
        classified.detail_code = classified.detail_code.in_stream();
        return classified;
    }
    let name = format!("{} {} {message}", field("type"), field("code"));
    let has = |terms: &[&str]| terms.iter().any(|term| name.contains(term));
    let (class, detail) = if has(&["rate_limit", "too_many_requests"]) {
        (Class::RateLimited, DetailCode::StreamRateLimited)
    } else if has(&["overloaded"]) {
        (Class::Overloaded, DetailCode::StreamOverloaded)
    } else if has(&["context_length", "context window", "context length"]) {
        (Class::ContextTooLong, DetailCode::StreamContextTooLong)
    } else if has(&["authentication", "invalid_api_key", "permission"]) {
        (Class::Auth, DetailCode::StreamAuthFailed)
    } else if has(&["insufficient_quota", "credit", "billing"]) {
        (Class::CreditExhausted, DetailCode::StreamCreditExhausted)
    } else if has(&["invalid_request"]) {
        (Class::BadRequest, DetailCode::StreamRequestRejected)
    } else {
        (Class::Transient, DetailCode::StreamError)
    };
    ProviderError {
        class,
        http_status: None,
        retry_after_ms: None,
        detail_code: detail,
        error_type: crate::errors::ProviderErrorType::from_body(&body),
        safe_phrase: crate::errors::ProviderErrorPhrase::from_error(error),
    }
}

/// Filter that strips `<think>...</think>` blocks from streaming text.
///
/// Operates char-by-char on delta text, maintaining state across chunks.
/// Used for compatible providers that emit thinking blocks inline.
pub struct ThinkStripFilter {
    inside_think: bool,
    partial_tag: String,
}

impl ThinkStripFilter {
    pub fn new() -> Self {
        Self {
            inside_think: false,
            partial_tag: String::new(),
        }
    }

    /// Process a text delta, returning the filtered text.
    pub fn filter(&mut self, text: &str) -> String {
        let mut output = String::new();
        for ch in text.chars() {
            self.partial_tag.push(ch);

            if self.inside_think {
                if self.partial_tag.ends_with("</think>") {
                    self.inside_think = false;
                    self.partial_tag.clear();
                } else if self.partial_tag.len() > 20 {
                    // If partial_tag gets too long without matching, keep consuming
                    self.partial_tag.drain(..self.partial_tag.len() - 8);
                }
            } else if self.partial_tag.ends_with("<think>") {
                self.inside_think = true;
                self.partial_tag.clear();
            } else if !("<think>".starts_with(&self.partial_tag)) {
                // partial_tag can't become "<think>", flush it
                output.push_str(&self.partial_tag);
                self.partial_tag.clear();
            }
        }
        output
    }
}

impl Default for ThinkStripFilter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn anthropic_line_decoding_is_lossy_small_and_strict_above_the_chat_bound() {
        let small = b"data: {\"t\":\"a\xFFb\"}";
        assert_eq!(
            decode_anthropic_line(small).unwrap(),
            "data: {\"t\":\"a\u{FFFD}b\"}"
        );
        let mut large = vec![b'x'; MAX_CHAT_SSE_LINE_BYTES + 1];
        let borrowed = decode_anthropic_line(&large).unwrap();
        assert!(matches!(borrowed, std::borrow::Cow::Borrowed(_)));
        drop(borrowed);
        large[10] = 0xFF;
        assert_eq!(
            decode_anthropic_line(&large).unwrap_err().detail_code,
            "stream_request_rejected"
        );
        large.truncate(MAX_CHAT_SSE_LINE_BYTES);
        assert!(decode_anthropic_line(&large).is_ok());
    }

    #[test]
    fn openrouter_usage_cost_is_read_verbatim_and_absent_stays_none() {
        let usage =
            serde_json::json!({"prompt_tokens": 10, "completion_tokens": 5, "cost": 0.00042});
        assert_eq!(reported_cost_usd(&usage), Some(0.00042));
        let no_cost = serde_json::json!({"prompt_tokens": 10, "completion_tokens": 5});
        assert_eq!(reported_cost_usd(&no_cost), None);
        let bad = serde_json::json!({"cost": -1.0});
        assert_eq!(reported_cost_usd(&bad), None);
        let null = serde_json::json!({"cost": null});
        assert_eq!(reported_cost_usd(&null), None);
    }

    /// #2253: a tool name streamed as fragments, repeated whole in every
    /// chunk, or grown as a prefix always ends as the one name.
    #[test]
    fn streamed_tool_names_accumulate_in_both_delta_shapes() {
        fn fold(fragments: &[&str]) -> String {
            let mut name = String::new();
            for fragment in fragments {
                merge_tool_name(&mut name, fragment);
            }
            name
        }
        // Shape A: the name is split across chunks.
        assert_eq!(fold(&["get_", "weather"]), "get_weather");
        assert_eq!(fold(&["mcp__docs", "__echo"]), "mcp__docs__echo");
        assert_eq!(fold(&["a", "b", "c"]), "abc");
        // Shape B: the full name rides in every chunk.
        assert_eq!(fold(&["get_weather"]), "get_weather");
        assert_eq!(
            fold(&["get_weather", "get_weather", "get_weather"]),
            "get_weather"
        );
        // A cumulative name that grows is replaced, not doubled.
        assert_eq!(fold(&["get_", "get_weather"]), "get_weather");
        // An empty fragment changes nothing.
        assert_eq!(fold(&["get_weather", ""]), "get_weather");
        assert_eq!(fold(&["", "get_weather"]), "get_weather");
    }

    /// #2253: Chat Completions usage details fill the cached and reasoning
    /// counts; a plain usage object leaves them zero.
    #[test]
    fn chat_usage_details_are_parsed_into_the_settlement_counts() {
        let mut usage = TokenUsage::default();
        apply_chat_usage(
            &mut usage,
            &serde_json::json!({
                "prompt_tokens": 120,
                "completion_tokens": 30,
                "total_tokens": 150,
                "prompt_tokens_details": {"cached_tokens": 64},
                "completion_tokens_details": {"reasoning_tokens": 12}
            }),
        );
        assert_eq!(usage.prompt_tokens, 120);
        assert_eq!(usage.completion_tokens, 30);
        assert_eq!(usage.total_tokens, 150);
        assert_eq!(usage.cache_read_tokens, 64);
        assert_eq!(usage.reasoning_tokens, 12);

        let mut plain = TokenUsage::default();
        apply_chat_usage(
            &mut plain,
            &serde_json::json!({"prompt_tokens": 10, "completion_tokens": 5, "cost": 0.5}),
        );
        assert_eq!(plain.cache_read_tokens, 0);
        assert_eq!(plain.reasoning_tokens, 0);
        assert_eq!(plain.cost_usd, Some(0.5));
        // Null details (some servers send them) are ignored.
        let mut nulls = TokenUsage::default();
        apply_chat_usage(
            &mut nulls,
            &serde_json::json!({
                "prompt_tokens": 1, "completion_tokens": 1,
                "prompt_tokens_details": null, "completion_tokens_details": null
            }),
        );
        assert_eq!(nulls.cache_read_tokens, 0);
    }

    /// #7497: OpenRouter Chat reports cache writes nested beside the cached
    /// reads (the documented `prompt_tokens_details` example). A cold write, a
    /// partial warm hit, absent counters, and the top-level fallback, which is
    /// never added to a nested count.
    #[test]
    fn chat_usage_reads_nested_cache_writes_without_double_counting() {
        let parse = |wire: serde_json::Value| {
            let mut usage = TokenUsage::default();
            apply_chat_usage(&mut usage, &wire);
            usage
        };
        let cold = parse(serde_json::json!({
            "prompt_tokens": 10339, "completion_tokens": 60, "total_tokens": 10399,
            "prompt_tokens_details": {"cached_tokens": 0, "cache_write_tokens": 10318}
        }));
        assert_eq!(cold.prompt_tokens, 10339);
        assert_eq!(cold.cache_creation_tokens, 10318);
        assert_eq!(cold.cache_read_tokens, 0);

        let warm = parse(serde_json::json!({
            "prompt_tokens": 10600, "completion_tokens": 40, "total_tokens": 10640,
            "prompt_tokens_details": {"cached_tokens": 10318, "cache_write_tokens": 261}
        }));
        assert_eq!(warm.cache_read_tokens, 10318);
        assert_eq!(warm.cache_creation_tokens, 261);
        assert_eq!(warm.prompt_tokens, 10600);

        let absent = parse(serde_json::json!({
            "prompt_tokens": 12, "completion_tokens": 3,
            "prompt_tokens_details": {"cached_tokens": 4}
        }));
        assert_eq!(absent.cache_read_tokens, 4);
        assert_eq!(absent.cache_creation_tokens, 0);

        let top_level = parse(serde_json::json!({
            "prompt_tokens": 50, "completion_tokens": 5, "cache_write_tokens": 30
        }));
        assert_eq!(top_level.cache_creation_tokens, 30);

        let both = parse(serde_json::json!({
            "prompt_tokens": 50, "completion_tokens": 5, "cache_write_tokens": 30,
            "prompt_tokens_details": {"cache_write_tokens": 30}
        }));
        assert_eq!(both.cache_creation_tokens, 30);
    }

    /// #7497: the streaming Chat entry point reads the nested write counter
    /// from the final usage chunk.
    #[tokio::test]
    async fn a_streamed_chat_usage_chunk_carries_the_nested_cache_write() {
        let (tx, _rx) = mpsc::channel(32);
        let stream = byte_stream(&[
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10339,\"completion_tokens\":60,\"total_tokens\":10399,\"prompt_tokens_details\":{\"cached_tokens\":0,\"cache_write_tokens\":10318}}}\n\n",
            "data: [DONE]\n\n",
        ]);
        let result = read_openai_sse_stream(stream, &tx, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result.content, "hi");
        assert_eq!(result.usage.prompt_tokens, 10339);
        assert_eq!(result.usage.cache_creation_tokens, 10318);
        assert_eq!(result.usage.cache_read_tokens, 0);
    }

    #[test]
    fn a_top_level_warning_is_read_and_an_empty_one_is_not() {
        assert_eq!(
            chat_warning(&serde_json::json!({"warning": " temperature reset "})),
            Some(PROVIDER_WARNING.to_string())
        );
        assert_eq!(chat_warning(&serde_json::json!({"warning": ""})), None);
        assert_eq!(chat_warning(&serde_json::json!({"warning": null})), None);
        assert_eq!(chat_warning(&serde_json::json!({"choices": []})), None);
        assert_eq!(
            chat_warning(&serde_json::json!({"warning": {"code": "temperature_reset"}})),
            Some(PROVIDER_WARNING.to_string())
        );
    }

    /// #2253: `data:{..}` and `data: {..}` are both SSE data lines.
    #[test]
    fn sse_data_lines_parse_with_or_without_the_space() {
        assert_eq!(sse_data_payload("data: {\"a\":1}"), Some("{\"a\":1}"));
        assert_eq!(sse_data_payload("data:{\"a\":1}"), Some("{\"a\":1}"));
        assert_eq!(sse_data_payload("data:   [DONE]"), Some("[DONE]"));
        assert_eq!(sse_data_payload("event: message"), None);
        assert_eq!(sse_data_payload(": keep-alive"), None);
    }

    #[test]
    fn test_think_strip_filter_no_tags() {
        let mut f = ThinkStripFilter::new();
        assert_eq!(f.filter("hello world"), "hello world");
    }

    #[test]
    fn test_think_strip_filter_strips_block() {
        let mut f = ThinkStripFilter::new();
        let result = f.filter("before<think>hidden</think>after");
        assert!(result.contains("before"));
        assert!(result.contains("after"));
        assert!(!result.contains("hidden"));
    }

    #[test]
    fn test_think_strip_filter_across_chunks() {
        let mut f = ThinkStripFilter::new();
        let r1 = f.filter("pre<think>th");
        let r2 = f.filter("ink</think>post");
        let combined = r1 + &r2;
        assert!(combined.contains("pre"));
        assert!(combined.contains("post"));
        assert!(!combined.contains("think"));
    }

    type Pieces = futures::stream::Iter<std::vec::IntoIter<Result<Vec<u8>, std::io::Error>>>;

    fn byte_stream(pieces: &[&str]) -> Pieces {
        futures::stream::iter(
            pieces
                .iter()
                .map(|piece| Ok(piece.as_bytes().to_vec()))
                .collect::<Vec<_>>(),
        )
    }

    #[tokio::test]
    async fn streamed_reasoning_text_and_details_are_accumulated_for_replay() {
        let (tx, _rx) = mpsc::channel(32);
        let stream = byte_stream(&[
            "data: {\"choices\":[{\"delta\":{\"reasoning\":\"let me \",\"reasoning_details\":[{\"type\":\"reasoning.text\",\"index\":0,\"text\":\"let me \"}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think\",\"reasoning_details\":[{\"type\":\"reasoning.text\",\"index\":0,\"text\":\"think\",\"signature\":\"sig\"}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"answer\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ]);
        let result = read_openai_sse_stream(stream, &tx, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result.content, "answer");
        assert_eq!(result.reasoning.as_deref(), Some("let me think"));
        assert_eq!(
            result.reasoning_details,
            Some(vec![serde_json::json!({
                "type": "reasoning.text",
                "index": 0,
                "text": "let me think",
                "signature": "sig",
            })])
        );
    }

    fn anthropic_sse(events: &[serde_json::Value]) -> Pieces {
        let mut out = String::new();
        for event in events {
            let kind = event["type"].as_str().unwrap_or_default();
            out.push_str(&format!("event: {kind}\ndata: {event}\n\n"));
        }
        futures::stream::iter(vec![Ok(out.into_bytes())])
    }

    /// #6009: a hosted `web_fetch` error result, then a native `shell` call whose
    /// start event carries the placeholder `{}` and whose real input arrives as
    /// `input_json_delta` chunks. The arguments are the streamed object alone, so
    /// they parse; the placeholder is not concatenated in front of them.
    #[tokio::test]
    async fn a_streamed_tool_input_after_an_empty_start_object_parses() {
        let events = [
            serde_json::json!({"type":"message_start","message":{"usage":{"input_tokens":5}}}),
            serde_json::json!({"type":"content_block_start","index":0,"content_block":{
                "type":"server_tool_use","id":"srvtoolu_1","name":"web_fetch","input":{}}}),
            serde_json::json!({"type":"content_block_delta","index":0,"delta":{
                "type":"input_json_delta","partial_json":"{\"url\":\"https://example.test\"}"}}),
            serde_json::json!({"type":"content_block_stop","index":0}),
            serde_json::json!({"type":"content_block_start","index":1,"content_block":{
                "type":"web_fetch_tool_result","tool_use_id":"srvtoolu_1","content":{
                    "type":"web_fetch_tool_result_error","error_code":"too_many_requests"}}}),
            serde_json::json!({"type":"content_block_stop","index":1}),
            serde_json::json!({"type":"content_block_start","index":2,"content_block":{
                "type":"tool_use","id":"toolu_1","name":"shell","input":{}}}),
            serde_json::json!({"type":"content_block_delta","index":2,"delta":{
                "type":"input_json_delta","partial_json":""}}),
            serde_json::json!({"type":"content_block_delta","index":2,"delta":{
                "type":"input_json_delta","partial_json":"{\"command\":"}}),
            serde_json::json!({"type":"content_block_delta","index":2,"delta":{
                "type":"input_json_delta","partial_json":"\"curl x\"}"}}),
            serde_json::json!({"type":"content_block_stop","index":2}),
            serde_json::json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},
                "usage":{"output_tokens":9}}),
            serde_json::json!({"type":"message_stop"}),
        ];
        let (tx, _rx) = mpsc::channel(32);
        let (_, calls, _, stop, _) =
            read_anthropic_sse_stream(anthropic_sse(&events), &tx, &CancellationToken::new())
                .await
                .unwrap();
        assert_eq!(stop.as_deref(), Some("tool_use"));
        let shell = calls.iter().find(|call| call.name == "shell").unwrap();
        assert_eq!(shell.arguments, "{\"command\":\"curl x\"}");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&shell.arguments).unwrap(),
            serde_json::json!({"command": "curl x"})
        );
        let fetch = calls.iter().find(|call| call.name == "web_fetch").unwrap();
        assert_eq!(fetch.arguments, "{\"url\":\"https://example.test\"}");
    }

    /// A tool with no parameters streams no input at all: it is still `{}`.
    #[tokio::test]
    async fn a_streamed_tool_call_with_no_input_deltas_has_empty_object_arguments() {
        let events = [
            serde_json::json!({"type":"message_start","message":{"usage":{"input_tokens":1}}}),
            serde_json::json!({"type":"content_block_start","index":0,"content_block":{
                "type":"tool_use","id":"toolu_1","name":"ping","input":{}}}),
            serde_json::json!({"type":"content_block_stop","index":0}),
            serde_json::json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},
                "usage":{"output_tokens":1}}),
            serde_json::json!({"type":"message_stop"}),
        ];
        let (tx, _rx) = mpsc::channel(8);
        let (_, calls, _, _, _) =
            read_anthropic_sse_stream(anthropic_sse(&events), &tx, &CancellationToken::new())
                .await
                .unwrap();
        assert_eq!(calls[0].arguments, "{}");
    }

    #[tokio::test]
    async fn a_stream_without_reasoning_reports_none() {
        let (tx, _rx) = mpsc::channel(32);
        let stream = byte_stream(&[
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ]);
        let result = read_openai_sse_stream(stream, &tx, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result.reasoning, None);
        assert_eq!(result.reasoning_details, None);
    }

    #[tokio::test]
    async fn an_openrouter_error_chunk_mid_stream_is_a_retryable_upstream_failure() {
        let (tx, mut rx) = mpsc::channel(8);
        let stream = byte_stream(&[
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"par\"}}]}\n\n",
            "data: {\"error\":{\"code\":502,\"message\":\"upstream died\"},\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"error\"}]}\n\n",
        ]);
        let error = read_openai_sse_stream(stream, &tx, &CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(error.class, crate::errors::ProviderErrorClass::Transient);
        assert!(error.retryable());
        assert_eq!(error.detail_code, "stream_server_error");
        assert_eq!(rx.recv().await.unwrap().delta_text, "par");
    }

    #[tokio::test]
    async fn an_anthropic_overloaded_event_is_an_overloaded_failure() {
        let (tx, _rx) = mpsc::channel(8);
        let stream = byte_stream(&[
            "event: content_block_delta\ndata: {\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
            "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n",
        ]);
        let error = read_anthropic_sse_stream(stream, &tx, &CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(error.class, crate::errors::ProviderErrorClass::Overloaded);
        assert!(error.retryable());
    }

    #[test]
    fn stream_error_status_and_diagnostic_excerpt_exclude_provider_values() {
        let error = stream_error_event(&serde_json::json!({
            "status_code": "400", "type": "invalid_request_error",
            "message": "Duplicate tool_call_id: Bearer sk-FAKE-SECRET, query=private"
        }));
        assert_eq!(error.http_status, Some(400));
        assert_eq!(error.class, crate::errors::ProviderErrorClass::BadRequest);
        assert_eq!(
            error.reason(),
            "Provider request failed (HTTP 400, invalid_request_error). Tool call IDs must be unique."
        );
        assert!(error.reason().len() < 160);
    }

    #[tokio::test]
    async fn ignored_tool_id_updates_still_consume_the_stream_budget() {
        let data = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"a\"}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"changed-id\"}]}}]}\n\n",
            "data: [DONE]\n\n",
        );
        let mut budget = StreamBudget::default();
        // One 128-byte entry and a one-byte ID fit, its update does not.
        budget
            .charge(crate::DEFAULT_STREAM_OUTPUT_BYTES - 130)
            .unwrap();
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let error = read_openai_sse_stream_with_budget(
            futures::stream::iter([Ok::<_, std::io::Error>(data.as_bytes())]),
            &tx,
            &CancellationToken::new(),
            budget,
        )
        .await
        .unwrap_err();
        assert_eq!(error.detail_code, DetailCode::StreamRequestRejected);
    }

    #[tokio::test]
    async fn tool_call_id_stays_at_first_nonempty_value_across_chunks() {
        let data = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"\",\"function\":{\"name\":\"web_\",\"arguments\":\"\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"first-id\",\"function\":{\"name\":\"search\",\"arguments\":\"{}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"\"},{\"index\":0,\"id\":null},{\"index\":0,\"id\":\"changed-id\"}]}}]}\n\n",
            "data: [DONE]\n\n",
        );
        let (tx, mut rx) = mpsc::channel(32);
        let result = read_openai_sse_stream(
            futures::stream::iter([Ok::<_, std::io::Error>(data.as_bytes())]),
            &tx,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(result.tool_calls[0].id, "first-id");
        assert_eq!(result.tool_calls[0].name, "web_search");
        assert_eq!(result.tool_calls[0].arguments, "{}");
        let mut ids = Vec::new();
        while let Ok(chunk) = rx.try_recv() {
            ids.extend(
                chunk
                    .tool_call_deltas
                    .into_iter()
                    .filter_map(|delta| delta.id),
            );
        }
        assert_eq!(ids, ["first-id"]);
    }

    #[test]
    fn stream_error_events_classify_by_status_or_wording() {
        use crate::errors::ProviderErrorClass as Class;
        let class = |value: serde_json::Value| stream_error_event(&value).class;
        assert_eq!(class(serde_json::json!({"code": 429})), Class::RateLimited);
        assert_eq!(class(serde_json::json!({"code": 503})), Class::Overloaded);
        assert_eq!(class(serde_json::json!({"code": 408})), Class::Transient);
        assert_eq!(class(serde_json::json!({"code": 400})), Class::BadRequest);
        assert_eq!(class(serde_json::json!({"code": 401})), Class::Auth);
        assert_eq!(
            class(serde_json::json!({"type": "rate_limit_error"})),
            Class::RateLimited
        );
        assert_eq!(
            class(serde_json::json!({"type": "invalid_request_error"})),
            Class::BadRequest
        );
        assert_eq!(
            class(serde_json::json!({"message": "something odd"})),
            Class::Transient
        );
    }
}
