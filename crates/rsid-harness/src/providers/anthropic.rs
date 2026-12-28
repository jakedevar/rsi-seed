//! Anthropic Messages wire transformations: request body, response body, tool-call join.
//!
//! No credential, transport or network admission lives here: the daemon adapter decides
//! the route (direct or Bedrock) and sends the result.

use super::anthropic_thinking::{
    ReplayedBlock, THINKING_BINDING_BETA, binding_thinking_config, replayed_blocks,
    uses_thinking_binding,
};
use super::input_schema::normalize_input_schema;
use crate::route_capabilities::RouteCapabilities;
use crate::sse::AccumulatedToolCall;
use crate::types::*;
use serde_json::{Value, json};

/// Beta header that enables server-side context editing.
pub const CONTEXT_MANAGEMENT_BETA: &str = "context-management-2025-06-27";
/// Context editing starts only past this prompt size, so a short session
/// never pays a cache write for it.
const CONTEXT_EDIT_TRIGGER_TOKENS: u64 = 100_000;
/// Recent tool use/result pairs that always stay readable.
const CONTEXT_EDIT_KEEP_TOOL_USES: u64 = 8;
/// An edit that clears less than this is skipped: clearing breaks the prompt
/// cache prefix, so it must free enough to be worth the write (bulk, rarely).
const CONTEXT_EDIT_CLEAR_AT_LEAST_TOKENS: u64 = 40_000;

/// The `context_management` request field (names verified against the
/// context-editing docs). Constant for a session, so the request prefix stays
/// cache-stable until the API actually clears.
pub fn context_management_config() -> Value {
    context_management_config_excluding(&[])
}

/// [`context_management_config`] that never clears the uses of the tools named
/// in `exclude_tools`. #7541: a request that declares `tool_search` excludes
/// it, because a cleared search result takes its `tool_reference` blocks, and
/// with them the definitions of the deferred tools it loaded (#7536). The
/// declared tools never change within a session, so the field stays constant
/// and cache-neutral.
pub fn context_management_config_excluding(exclude_tools: &[&str]) -> Value {
    let mut config = json!({
        "edits": [{
            "type": "clear_tool_uses_20250919",
            "trigger": {"type": "input_tokens", "value": CONTEXT_EDIT_TRIGGER_TOKENS},
            "keep": {"type": "tool_uses", "value": CONTEXT_EDIT_KEEP_TOOL_USES},
            "clear_at_least": {"type": "input_tokens", "value": CONTEXT_EDIT_CLEAR_AT_LEAST_TOKENS},
        }]
    });
    if !exclude_tools.is_empty() {
        config["edits"][0]["exclude_tools"] = json!(exclude_tools);
    }
    config
}

/// `anthropic_version` Bedrock requires in the Messages body.
pub const BEDROCK_ANTHROPIC_VERSION: &str = "bedrock-2023-05-31";
/// Whether a request carries server-side context editing: the request opted in and the
/// route takes it (the direct Messages API for a Claude model, never Bedrock; #5962
/// route facts).
pub fn context_editing_active(request: &ChatRequest, route: &RouteCapabilities) -> bool {
    request.context_editing && route.server_context_editing
}

/// Bedrock takes the model from the URL, picks streaming by operation, and requires its
/// own `anthropic_version` in the Messages body. InvokeModel takes a beta in the body's
/// `anthropic_beta`, not a header: the thinking-binding control needs one (#7281).
pub fn bedrock_body(mut body: Value) -> Value {
    let binding = uses_thinking_binding(&body);
    if let Some(object) = body.as_object_mut() {
        if binding {
            object.insert("anthropic_beta".into(), json!([THINKING_BINDING_BETA]));
        }
        object.remove("model");
        object.remove("stream");
        object.insert(
            "anthropic_version".into(),
            Value::String(BEDROCK_ANTHROPIC_VERSION.into()),
        );
    }
    body
}

/// The route facts that shape a Messages body (`RouteCapabilities`, #5962).
#[derive(Debug, Clone, Copy)]
pub struct MessagesWire {
    pub context_editing_active: bool,
    pub adaptive_thinking: bool,
    /// Send an assistant turn's thinking blocks back in place (#7281).
    pub replay_thinking: bool,
}

/// Build the Anthropic-format request body.
///
/// `context_editing_active` and `adaptive_thinking` come from the route's capability
/// facts (`RouteCapabilities`, #5962); this function only shapes the wire body. Every
/// Messages route replays thinking blocks (#7281); [`build_request_body_with`] takes
/// the route's own replay fact.
pub fn build_request_body(
    request: &ChatRequest,
    context_editing_active: bool,
    adaptive_thinking: bool,
) -> Value {
    build_request_body_with(
        request,
        &MessagesWire {
            context_editing_active,
            adaptive_thinking,
            replay_thinking: true,
        },
    )
}

/// [`build_request_body`] for the route facts in `wire`.
pub fn build_request_body_with(request: &ChatRequest, wire: &MessagesWire) -> Value {
    let MessagesWire {
        context_editing_active,
        adaptive_thinking,
        replay_thinking,
    } = *wire;
    let mut replayed_thinking = false;
    // #7279: the leading run of system messages (the launch instructions) is
    // the top-level `system` field, joined in order. A later system message
    // (a compaction summary) stays at its own place in the conversation as
    // user text, so it never displaces the launch instructions.
    let mut system_parts: Vec<&str> = Vec::new();
    let mut conversation_started = false;
    let mut messages = Vec::new();
    // #5975: a hosted call is a `server_tool_use` with a provider-issued id; only
    // the provider's own result block can follow it, never a client
    // `tool_result`. A hosted call without that result (a failed or synthetic
    // one) and any client result naming it are left off the wire.
    let unanswered_hosted = unanswered_hosted_calls(&request.messages);
    let mut inlined_hosted: std::collections::HashSet<String> = std::collections::HashSet::new();
    let hosted_results: std::collections::HashMap<&str, Value> = request
        .messages
        .iter()
        .filter(|msg| msg.role == MessageRole::Tool)
        .filter_map(|msg| {
            let id = msg.tool_call_id.as_deref()?;
            msg.tool_blocks().into_iter().find_map(|block| match block {
                ToolContentBlock::ServerToolResult { result } => Some((id, result)),
                _ => None,
            })
        })
        .collect();
    let deferred = deferred_tool_names(&request.tools);
    let search_calls: std::collections::HashSet<&str> = request
        .messages
        .iter()
        .flat_map(|msg| msg.tool_calls.iter())
        .filter(|call| !call.hosted && call.name == crate::tool_reveal::TOOL_SEARCH)
        .map(|call| call.id.as_str())
        .collect();

    for msg in &request.messages {
        if msg.role == MessageRole::Tool
            && msg
                .tool_call_id
                .as_deref()
                .is_some_and(|id| unanswered_hosted.contains(id))
        {
            continue;
        }
        if msg.role != MessageRole::System {
            conversation_started = true;
        }
        match msg.role {
            MessageRole::System if !conversation_started => {
                if !msg.content.is_empty() {
                    system_parts.push(&msg.content);
                }
            }
            MessageRole::System => {
                if !msg.content.is_empty() {
                    messages.push(json!({
                        "role": "user",
                        "content": [{"type": "text", "text": msg.content}],
                    }));
                }
            }
            MessageRole::User => {
                messages.push(json!({
                    "role": "user",
                    "content": [{"type": "text", "text": msg.content}],
                }));
            }
            MessageRole::Assistant => {
                // #7281: a turn with thinking goes back as the model produced
                // it, thinking blocks unchanged and in place.
                let layout = if replay_thinking {
                    replayed_blocks(msg)
                } else {
                    None
                };
                if msg.tool_calls.is_empty() && layout.is_none() {
                    messages.push(json!({
                        "role": "assistant",
                        "content": msg.content,
                    }));
                } else {
                    let mut content_blocks: Vec<Value> = Vec::new();
                    let mut push_call = |tc: &ToolCall, content_blocks: &mut Vec<Value>| {
                        if unanswered_hosted.contains(tc.id.as_str()) {
                            return;
                        }
                        // The API requires `input` to be an object: text that
                        // does not parse, or parses to null/a scalar, is replayed
                        // as `{}` so our own history never earns a 400 (#6009).
                        // The model learns of the bad input from the tool result.
                        let input: Value = serde_json::from_str(&tc.arguments)
                            .ok()
                            .filter(Value::is_object)
                            .unwrap_or_else(|| json!({}));
                        content_blocks.push(json!({
                            "type": if tc.hosted { "server_tool_use" } else { "tool_use" },
                            "id": tc.id,
                            "name": tc.name,
                            "input": input,
                        }));
                        if tc.hosted
                            && let Some(result) = hosted_results.get(tc.id.as_str())
                        {
                            content_blocks.push(result.clone());
                            inlined_hosted.insert(tc.id.clone());
                        }
                    };
                    match layout {
                        Some(layout) => {
                            for block in layout {
                                match block {
                                    ReplayedBlock::Thinking(block) => {
                                        replayed_thinking = true;
                                        content_blocks.push(block.clone());
                                    }
                                    ReplayedBlock::Text(text) => {
                                        // The API refuses an empty text block.
                                        if !text.is_empty() {
                                            content_blocks
                                                .push(json!({"type": "text", "text": text}));
                                        }
                                    }
                                    ReplayedBlock::Call(tc) => push_call(tc, &mut content_blocks),
                                }
                            }
                        }
                        None => {
                            if !msg.content.is_empty() {
                                content_blocks.push(json!({
                                    "type": "text",
                                    "text": msg.content,
                                }));
                            }
                            for tc in &msg.tool_calls {
                                push_call(tc, &mut content_blocks);
                            }
                        }
                    }
                    if content_blocks.is_empty() {
                        // Only a dropped hosted call was here.
                        continue;
                    }
                    messages.push(json!({
                        "role": "assistant",
                        "content": content_blocks,
                    }));
                }
            }
            MessageRole::Tool => {
                if let Some(block) = msg
                    .tool_blocks()
                    .into_iter()
                    .find(|block| matches!(block, ToolContentBlock::ServerToolResult { .. }))
                    && let ToolContentBlock::ServerToolResult { result } = block
                {
                    if !msg
                        .tool_call_id
                        .as_deref()
                        .is_some_and(|id| inlined_hosted.remove(id))
                    {
                        messages.push(json!({"role": "assistant", "content": [result]}));
                    }
                    continue;
                }
                let content = if msg.has_typed_tool_blocks() {
                    json!(
                        msg.tool_blocks()
                            .into_iter()
                            .map(|block| match block {
                                ToolContentBlock::Text { text } => json!({
                                    "type": "text",
                                    "text": text,
                                }),
                                ToolContentBlock::Image {
                                    media_type, data, ..
                                } => json!({
                                    "type": "image",
                                    "source": {
                                        "type": "base64",
                                        "media_type": media_type,
                                        "data": data,
                                    },
                                }),
                                ToolContentBlock::ServerToolResult { result } => result,
                            })
                            .collect::<Vec<_>>()
                    )
                } else if let Some(blocks) = msg
                    .tool_call_id
                    .as_deref()
                    .filter(|id| !msg.is_error && search_calls.contains(id))
                    .and_then(|_| tool_search_references(&msg.content, &deferred))
                {
                    blocks
                } else {
                    json!(msg.content)
                };
                let mut tool_result = json!({
                    "type": "tool_result",
                    "tool_use_id": msg.tool_call_id.as_deref().unwrap_or(""),
                    "content": content,
                });
                if msg.is_error {
                    tool_result["is_error"] = json!(true);
                }
                messages.push(json!({
                    "role": "user",
                    "content": [tool_result],
                }));
            }
        }
    }

    // Build tools array in Anthropic format
    let mut tools: Vec<Value> = request
        .tools
        .iter()
        .map(|t| match &t.kind {
            HarnessToolSpecKind::Function | HarnessToolSpecKind::Deferred => {
                let schema: Value =
                    serde_json::from_str(&t.parameters_json).unwrap_or(json!({"type": "object"}));
                // #5975: the Messages API refuses a non-object or top-level
                // combinator schema, failing the whole request.
                let schema = normalize_input_schema(schema);
                let mut tool = json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": schema,
                });
                if deferred.contains(t.name.as_str()) {
                    tool["defer_loading"] = json!(true);
                }
                tool
            }
            HarnessToolSpecKind::AnthropicWebSearch { wire_type }
            | HarnessToolSpecKind::AnthropicWebFetch { wire_type } => json!({
                "type": wire_type,
                "name": t.name,
            }),
            HarnessToolSpecKind::ResponsesWebSearch => Value::Null,
        })
        .filter(|tool| !tool.is_null())
        .collect();

    // Explicit ephemeral checkpoints work on both Messages and Bedrock InvokeModel
    // (not Converse's cachePoint shape). At most three: tools, system, latest
    // user/tool result. Derive them afresh on the wire; never edit the transcript.
    // https://platform.claude.com/docs/en/build-with-claude/prompt-caching
    // https://docs.aws.amazon.com/bedrock/latest/userguide/prompt-caching.html
    // #7536: a deferred tool cannot carry the marker (a 400); the last loaded
    // tool does, and the deferred definitions after it never enter the prefix.
    // #7510: a one-off side call places none: nothing would read the entry back.
    let mark = !request.cache.one_off;
    if mark
        && let Some(tool) = tools
            .iter_mut()
            .rev()
            .find(|tool| tool.get("defer_loading").is_none())
    {
        tool["cache_control"] = json!({"type": "ephemeral"});
    }
    // #7638: a one-off tail keeps the previous request's marker, before the newest assistant turn, and writes no entry.
    let marked = if request.cache.one_off_tail {
        messages
            .iter()
            .rposition(|msg| msg["role"] == "assistant")
            .unwrap_or(0)
    } else {
        messages.len()
    };
    if mark
        && let Some(message) = messages[..marked]
            .iter_mut()
            .rev()
            .find(|msg| msg["role"] == "user")
        && let Some(block) = message["content"].as_array_mut().and_then(|b| b.last_mut())
    {
        block["cache_control"] = json!({"type": "ephemeral"});
    }

    let mut body = json!({
        "model": request.model,
        "messages": messages,
        "max_tokens": request.max_tokens.unwrap_or(8192),
    });

    if !system_parts.is_empty() {
        let sys = system_parts.join("\n\n");
        body["system"] = json!([{"type": "text", "text": sys}]);
        if mark {
            body["system"][0]["cache_control"] = json!({"type": "ephemeral"});
        }
    }
    if !tools.is_empty() {
        body["tools"] = json!(tools);
    }
    if !adaptive_thinking {
        if let Some(temp) = request.temperature {
            body["temperature"] = json!(temp);
        }
    }
    if request.stream {
        body["stream"] = json!(true);
    }
    if context_editing_active {
        let declares_search = request.tools.iter().any(|tool| {
            tool.name == crate::tool_reveal::TOOL_SEARCH
                && tool.kind == HarnessToolSpecKind::Function
        });
        body["context_management"] = if declares_search {
            context_management_config_excluding(&[crate::tool_reveal::TOOL_SEARCH])
        } else {
            context_management_config()
        };
    }

    // #7281: a request that replays thinking on an adaptive-thinking route (a
    // current Claude model) asks the API to drop a block whose conversation
    // prefix changed instead of refusing the whole request. Thinking was on
    // when those blocks were produced, so a request without an effort sends
    // adaptive thinking to carry the control.
    let binding = replayed_thinking && adaptive_thinking;
    // Current Claude models use adaptive thinking and output_config effort.
    if let Some(ref effort) = request.reasoning_effort {
        if adaptive_thinking {
            body["thinking"] = binding_thinking_config(binding);
            body["output_config"] = json!({ "effort": effort });
        } else {
            let budget = legacy_thinking_budget(effort);
            body["thinking"] = json!({
                "type": "enabled",
                "budget_tokens": budget,
            });
        }
    } else if binding {
        body["thinking"] = binding_thinking_config(true);
    }

    body
}

/// `thinking.budget_tokens` for an effort on a budget-thinking Claude model.
/// #1386: `xhigh` and `max` never get less than `high` (they fell through to
/// the 4096 default). They stay at the `high` budget because the request does
/// not clamp the budget below `max_tokens`.
fn legacy_thinking_budget(effort: &str) -> u32 {
    match effort {
        "low" => 1024,
        "medium" => 4096,
        "high" | "xhigh" | "max" => 8192,
        _ => 4096,
    }
}

/// Ids of hosted calls in `messages` that no provider result (`ServerToolResult`) answers.
fn unanswered_hosted_calls(messages: &[ChatMessage]) -> std::collections::HashSet<&str> {
    let answered: std::collections::HashSet<&str> = messages
        .iter()
        .filter(|msg| msg.role == MessageRole::Tool)
        .filter(|msg| {
            msg.tool_blocks()
                .iter()
                .any(|block| matches!(block, ToolContentBlock::ServerToolResult { .. }))
        })
        .filter_map(|msg| msg.tool_call_id.as_deref())
        .collect();
    messages
        .iter()
        .flat_map(|msg| msg.tool_calls.iter())
        // #6073: stored calls with plain client errors have no hosted metadata.
        // Anthropic's server-issued IDs retain that identity across rebuilds.
        // Keep this legacy fallback on the Anthropic wire path: other providers
        // may use arbitrary client IDs, and shared history must not infer it.
        .filter(|call| {
            (call.hosted || call.id.starts_with("srvtoolu_"))
                && !answered.contains(call.id.as_str())
        })
        .map(|call| call.id.as_str())
        .collect()
}

/// #7536: the tools this request declares with `defer_loading`: every
/// [`HarnessToolSpecKind::Deferred`] spec, unless no tool would stay loaded
/// (the API refuses a request whose tools are all deferred), in which case
/// they go as ordinary tools.
fn deferred_tool_names(tools: &[HarnessToolSpec]) -> std::collections::HashSet<&str> {
    let loaded = tools.iter().any(|tool| {
        !matches!(
            tool.kind,
            HarnessToolSpecKind::Deferred | HarnessToolSpecKind::ResponsesWebSearch
        )
    });
    tools
        .iter()
        .filter(|tool| loaded && tool.kind == HarnessToolSpecKind::Deferred)
        .map(|tool| tool.name.as_str())
        .collect()
}

/// #7536: a successful `tool_search` result as content blocks: one
/// `tool_reference` for each hit this request declares deferred, so the API
/// expands those definitions in place and `tools[]` never changes. `None`
/// when no hit is deferred: the result stays plain text. A reference to an
/// undeclared tool is a 400, so only declared names are referenced.
///
/// #7603: the references are the whole content, the documented shape of a
/// client-side tool search. The API refuses a `tool_result` that holds a
/// `tool_reference` beside any other block ("Tool definitions/code execution
/// functions cannot be mixed with other content"), so the result's own text
/// (names, summaries, the omitted count) is left off the wire: the expanded
/// definitions say more, and the stored transcript keeps the text.
fn tool_search_references(
    content: &str,
    deferred: &std::collections::HashSet<&str>,
) -> Option<Value> {
    let mut seen = std::collections::HashSet::new();
    let references: Vec<Value> = crate::tool_reveal::search_result_names(content)
        .into_iter()
        .filter(|name| deferred.contains(name.as_str()) && seen.insert(name.clone()))
        .map(|name| json!({"type": "tool_reference", "tool_name": name}))
        .collect();
    if references.is_empty() {
        return None;
    }
    Some(Value::Array(references))
}

/// #7542: `tools` as the typed reveal (#7523, #7509) sends them, for an
/// endpoint that refused `defer_loading`: every loaded tool in order, then each
/// [`HarnessToolSpecKind::Deferred`] spec the transcript revealed
/// ([`crate::tool_reveal::transcript_reveals`]) as an ordinary tool, in reveal
/// order. An unrevealed deferred tool is left out, as the typed reveal leaves it.
#[must_use]
pub fn typed_reveal_tools(
    tools: &[HarnessToolSpec],
    messages: &[ChatMessage],
) -> Vec<HarnessToolSpec> {
    let (mut loaded, deferred): (Vec<_>, Vec<_>) =
        (tools.iter().cloned()).partition(|tool| tool.kind != HarnessToolSpecKind::Deferred);
    for name in crate::tool_reveal::transcript_reveals(messages) {
        if let Some(spec) = deferred.iter().find(|spec| spec.name == name) {
            loaded.push(HarnessToolSpec {
                kind: HarnessToolSpecKind::Function,
                ..spec.clone()
            });
        }
    }
    loaded
}

/// Join streamed tool-call accumulations with their hosted results.
pub fn convert_tool_calls(accumulated: Vec<AccumulatedToolCall>) -> Vec<ToolCall> {
    let (results, calls): (Vec<_>, Vec<_>) = accumulated.into_iter().partition(|tc| tc.is_result);
    let mut calls: Vec<ToolCall> = calls
        .into_iter()
        .map(|tc| ToolCall {
            id: tc.id,
            name: tc.name,
            arguments: tc.arguments,
            hosted: tc.hosted,
            hosted_result: None,
        })
        .collect();
    for result in results {
        if let Some(result_value) = &result.hosted_result {
            if let Some(call) = calls.iter_mut().find(|call| call.id == result.id) {
                call.hosted_result = Some(result_value.clone());
            }
        }
    }
    calls
}

/// Parse a non-streaming Messages response body.
pub fn parse_chat_response(json: &Value) -> ChatResponse {
    // Parse response
    let mut content = String::new();
    let mut tool_calls = Vec::new();
    // #7281: the content blocks in order, when the response held thinking.
    let layout = json
        .get("content")
        .and_then(Value::as_array)
        .and_then(|blocks| super::anthropic_thinking::ContentLayout::from_content(blocks));

    if let Some(blocks) = json.get("content").and_then(|c| c.as_array()) {
        for block in blocks {
            match block.get("type").and_then(|t| t.as_str()) {
                Some("text") => {
                    if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                        content.push_str(text);
                    }
                }
                Some("tool_use") => {
                    tool_calls.push(ToolCall {
                        id: block
                            .get("id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        name: block
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        arguments: block
                            .get("input")
                            .map(|v| v.to_string())
                            .unwrap_or_default(),
                        hosted: false,
                        hosted_result: None,
                    });
                }
                Some("server_tool_use") => {
                    tool_calls.push(ToolCall {
                        id: block
                            .get("id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        name: block
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        arguments: block
                            .get("input")
                            .map(|v| v.to_string())
                            .unwrap_or_default(),
                        hosted: true,
                        hosted_result: None,
                    });
                }
                Some("web_search_tool_result" | "web_fetch_tool_result") => {
                    let id = block
                        .get("tool_use_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if let Some(call) = tool_calls.iter_mut().find(|call| call.id == id) {
                        call.hosted_result = Some(block.clone());
                    }
                }
                _ => {}
            }
        }
    }

    let usage = if let Some(u) = json.get("usage") {
        TokenUsage {
            reported: crate::types::ReportedUsage {
                prompt: u.get("input_tokens").and_then(|v| v.as_u64()).is_some(),
                output: u.get("output_tokens").and_then(|v| v.as_u64()).is_some(),
                cache_creation: u
                    .get("cache_creation_input_tokens")
                    .and_then(|v| v.as_u64())
                    .is_some(),
                cache_read: u
                    .get("cache_read_input_tokens")
                    .and_then(|v| v.as_u64())
                    .is_some(),
                reasoning: false,
            },
            prompt_tokens: u.get("input_tokens").and_then(|v| v.as_u64()).unwrap_or(0),
            completion_tokens: u.get("output_tokens").and_then(|v| v.as_u64()).unwrap_or(0),
            cache_creation_tokens: u
                .get("cache_creation_input_tokens")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            cache_read_tokens: u
                .get("cache_read_input_tokens")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            reasoning_tokens: 0,
            total_tokens: 0, // Computed below
            cost_usd: None,
        }
    } else {
        TokenUsage::default()
    };

    let stop_reason = json
        .get("stop_reason")
        .and_then(|v| v.as_str())
        .map(String::from);

    ChatResponse {
        content,
        tool_calls,
        usage: TokenUsage {
            total_tokens: usage.prompt_tokens
                + usage.completion_tokens
                + usage.cache_creation_tokens
                + usage.cache_read_tokens,
            ..usage
        },
        reasoning_content: super::anthropic_thinking::thinking_text(layout.as_deref()),
        reasoning_details: layout,
        stop_reason,
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::test_support::test_png_image_block;

    fn request(model: &str, effort: Option<&str>) -> ChatRequest {
        ChatRequest {
            messages: vec![ChatMessage::user("test")],
            model: model.to_string(),
            temperature: Some(0.2),
            max_tokens: Some(512),
            tools: Vec::new(),
            stream: false,
            reasoning_effort: effort.map(str::to_string),
            context_editing: false,
            tool_choice_none: false,
            reasoning_max_tokens: None,
            provider_order: None,
            cache: Default::default(),
        }
    }

    fn cache_markers(value: &Value) -> usize {
        match value {
            Value::Object(object) => {
                usize::from(object.contains_key("cache_control"))
                    + object.values().map(cache_markers).sum::<usize>()
            }
            Value::Array(array) => array.iter().map(cache_markers).sum(),
            _ => 0,
        }
    }

    #[test]
    fn completed_hosted_exchange_precedes_native_call_on_continuation() {
        let result = json!({"caller":{"type":"direct"}, "content":{"content":{"source":{"data":"title, channel, bot-protection note", "media_type":"text/plain", "type":"text"}, "title":"NEW DeepSeek Harness -  Super Agent!", "type":"document"}, "retrieved_at":"2026-11-05T02:28:57+00:00", "type":"web_fetch_result", "url":"https://www.youtube.com/watch?v=OrcsMi2-IcM"}, "tool_use_id":"srvtoolu_019yuSDTGwmsyzn8oPSkhuRc", "type":"web_fetch_tool_result"});
        let mut assistant = ChatMessage::assistant("");
        assistant.tool_calls = vec![
            ToolCall {
                id: "srvtoolu_019yuSDTGwmsyzn8oPSkhuRc".into(),
                name: "web_fetch".into(),
                arguments: r#"{"url":"https://www.youtube.com/watch?v=OrcsMi2-IcM"}"#.into(),
                hosted: true,
                hosted_result: Some(result.clone()),
            },
            ToolCall {
                id: "toolu_01EDHyQAVVoWh2k6L7xZEyMs".into(),
                name: "shell".into(),
                arguments: r#"{"command":"which yt-dlp youtube-transcript-api python3; python3 -c \"import youtube_transcript_api\" 2>&1 | tail -1"}"#.into(),
                hosted: false,
                hosted_result: None,
            },
        ];
        let mut request = request("claude-opus-5-5", None);
        request.messages.extend([
            assistant,
            ChatMessage::tool_result_blocks(
                "srvtoolu_019yuSDTGwmsyzn8oPSkhuRc",
                vec![ToolContentBlock::ServerToolResult {
                    result: result.clone(),
                }],
                false,
            ),
            ChatMessage::tool_result("toolu_01EDHyQAVVoWh2k6L7xZEyMs", "/usr/bin/yt-dlp\n/usr/bin/python3\nModuleNotFoundError: No module named 'youtube_transcript_api'\n\n--- stderr ---\nwhich: no youtube-transcript-api in (<PATH>)"),
        ]);
        let body = build_request_body(&request, false, true);
        assert_eq!(
            body["messages"][1]["content"],
            json!([
                {"type":"server_tool_use", "id":"srvtoolu_019yuSDTGwmsyzn8oPSkhuRc", "name":"web_fetch", "input":{"url":"https://www.youtube.com/watch?v=OrcsMi2-IcM"}},
                result,
                {"type":"tool_use", "id":"toolu_01EDHyQAVVoWh2k6L7xZEyMs", "name":"shell", "input":{"command":"which yt-dlp youtube-transcript-api python3; python3 -c \"import youtube_transcript_api\" 2>&1 | tail -1"}}
            ])
        );
        assert_eq!(body["messages"].as_array().unwrap().len(), 3);
        assert_eq!(body["messages"][2]["role"], "user");
        assert_eq!(
            body["messages"][2]["content"][0]["tool_use_id"],
            "toolu_01EDHyQAVVoWh2k6L7xZEyMs"
        );
    }

    #[test]
    fn stable_prefix_and_latest_user_have_ephemeral_breakpoints_on_both_routes() {
        let mut request = request("claude-sonnet-5", None);
        request
            .messages
            .insert(0, ChatMessage::system("Stable instructions"));
        request.tools = ["shell", "read"]
            .into_iter()
            .map(|name| HarnessToolSpec {
                name: name.into(),
                description: format!("Use {name}"),
                parameters_json: r#"{"type":"object"}"#.into(),
                freeform: None,
                kind: HarnessToolSpecKind::Function,
            })
            .collect();
        // A foreign hosted tool is filtered before selecting the tools checkpoint.
        request.tools.push(HarnessToolSpec {
            name: "web_search".into(),
            description: String::new(),
            parameters_json: "{}".into(),
            freeform: None,
            kind: HarnessToolSpecKind::ResponsesWebSearch,
        });
        let direct = build_request_body(&request, false, true);
        for body in [direct.clone(), bedrock_body(direct)] {
            assert_eq!(
                body["system"],
                json!([{
                    "type": "text", "text": "Stable instructions",
                    "cache_control": {"type": "ephemeral"},
                }])
            );
            assert_eq!(body["tools"].as_array().unwrap().len(), 2);
            assert_eq!(
                body["tools"][1]["cache_control"],
                json!({"type":"ephemeral"})
            );
            assert_eq!(
                body["messages"][0]["content"],
                json!([{
                    "type": "text", "text": "test",
                    "cache_control": {"type": "ephemeral"},
                }])
            );
            assert_eq!(cache_markers(&body), 3);
        }
    }

    /// The `tool_reference` names every tool result of `body` carries.
    fn referenced_tools(body: &Value) -> Vec<String> {
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|message| message["content"].as_array().cloned().unwrap_or_default())
            .filter(|block| block["type"] == "tool_result")
            .flat_map(|block| block["content"].as_array().cloned().unwrap_or_default())
            .filter(|block| block["type"] == "tool_reference")
            .map(|block| block["tool_name"].as_str().unwrap().to_string())
            .collect()
    }

    /// #7603, the Messages API rule for a client-side tool search: a
    /// `tool_result` that holds a `tool_reference` holds nothing else (a text
    /// block beside one is a 400, "Tool definitions/code execution functions
    /// cannot be mixed with other content"), and every referenced tool is
    /// declared in `tools[]` with `defer_loading`.
    fn assert_references_stand_alone(body: &Value) {
        let declared: Vec<&str> = (body["tools"].as_array().unwrap().iter())
            .filter(|tool| tool.get("defer_loading") == Some(&json!(true)))
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        for result in (body["messages"].as_array().unwrap().iter())
            .flat_map(|message| message["content"].as_array().cloned().unwrap_or_default())
            .filter(|block| block["type"] == "tool_result")
        {
            let Some(blocks) = result["content"].as_array() else {
                continue;
            };
            if !blocks.iter().any(|block| block["type"] == "tool_reference") {
                continue;
            }
            for block in blocks {
                assert_eq!(block["type"], "tool_reference", "mixed content: {result}");
                assert_eq!(
                    block.as_object().unwrap().len(),
                    2,
                    "a reference is its type and tool_name: {block}"
                );
                let name = block["tool_name"].as_str().unwrap();
                assert!(declared.contains(&name), "{name} is not declared deferred");
            }
        }
    }

    /// #7603 (Mac #1378): with an MCP catalog over the 16 KiB deferral bound,
    /// the `tool_result` answering `tool_search` is exactly the documented
    /// client-side shape, `tool_reference` blocks and nothing else, on both
    /// Messages routes, alone or beside a parallel call's result; the stored
    /// transcript keeps the result's text unchanged.
    #[test]
    fn a_tool_search_result_is_tool_references_alone_over_a_16k_catalog_7603() {
        let catalog: Vec<HarnessToolSpec> = (0..40)
            .map(|index| HarnessToolSpec {
                name: format!("mcp__docs__tool_{index}"),
                description: format!("External MCP tool.\nTool {index}. {}", "x".repeat(400)),
                parameters_json: r#"{"type":"object","properties":{"query":{"type":"string"}}}"#
                    .into(),
                freeform: None,
                kind: HarnessToolSpecKind::Deferred,
            })
            .collect();
        let definition_bytes: usize = (catalog.iter())
            .map(|tool| tool.name.len() + tool.description.len() + tool.parameters_json.len())
            .sum();
        assert!(definition_bytes > crate::tool_search::DEFERRED_DEFINITION_BYTES);
        assert!(crate::tool_search::defer_catalog(
            catalog.len(),
            definition_bytes,
            usize::MAX
        ));

        let function = |name: &str| HarnessToolSpec {
            name: name.into(),
            description: format!("Use {name}"),
            parameters_json: r#"{"type":"object"}"#.into(),
            freeform: None,
            kind: HarnessToolSpecKind::Function,
        };
        let mut request = request("claude-sonnet-5-5", None);
        request.tools = vec![
            function("read_file"),
            function(crate::tool_reveal::TOOL_SEARCH),
        ];
        request.tools.extend(catalog);
        let call = |id: &str, name: &str| ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: "{}".into(),
            hosted: false,
            hosted_result: None,
        };
        // The search the real index returns: names, servers and summaries.
        let index = crate::tool_search::ToolSearchIndex::new(
            (request.tools.iter())
                .filter(|tool| tool.kind == HarnessToolSpecKind::Deferred)
                .map(|tool| ("docs".into(), tool.name.clone(), tool.description.clone())),
        );
        let outcome = index
            .search("mcp__docs__tool_7, mcp__docs__tool_12", None)
            .unwrap();
        let found = serde_json::to_string(&outcome).unwrap();
        let mut search = ChatMessage::assistant("");
        search.tool_calls = vec![
            call("s1", crate::tool_reveal::TOOL_SEARCH),
            call("r1", "read_file"),
        ];
        request.messages.extend([
            search,
            ChatMessage::tool_result("s1", &found),
            ChatMessage::tool_result("r1", "file text"),
        ]);
        let stored = serde_json::to_string(&request.messages).unwrap();

        for body in [
            build_request_body(&request, false, true),
            bedrock_body(build_request_body(&request, false, true)),
        ] {
            let result = &body["messages"][2]["content"][0];
            assert_eq!(result["type"], "tool_result");
            assert_eq!(result["tool_use_id"], "s1");
            assert_eq!(
                result["content"],
                json!([
                    {"type": "tool_reference", "tool_name": "mcp__docs__tool_7"},
                    {"type": "tool_reference", "tool_name": "mcp__docs__tool_12"},
                ])
            );
            assert!(result.get("is_error").is_none());
            assert_references_stand_alone(&body);
            // The search exchange is one tool_use pair and one result block.
            assert_eq!(body["messages"][1]["content"].as_array().unwrap().len(), 2);
            assert_eq!(body["messages"][2]["content"].as_array().unwrap().len(), 1);
            // The parallel call's result stays an ordinary text result and
            // carries the one rolling message checkpoint.
            let other = &body["messages"][3]["content"][0];
            assert_eq!(other["tool_use_id"], "r1");
            assert_eq!(other["content"], json!("file text"));
            assert_eq!(cache_markers(&body["messages"]), 1);
            assert_eq!(other["cache_control"], json!({"type": "ephemeral"}));
            // 2 loaded tools, then the 40 deferred ones, none with a marker.
            let tools = body["tools"].as_array().unwrap();
            assert_eq!(tools.len(), 42);
            assert!(
                (tools[2..].iter()).all(|tool| tool["defer_loading"] == json!(true)
                    && tool.get("cache_control").is_none())
            );
        }
        assert_eq!(serde_json::to_string(&request.messages).unwrap(), stored);

        // The search result as the newest message: the checkpoint sits on the
        // `tool_result` block itself, never inside its content.
        request.messages.pop();
        request.messages[1].tool_calls.pop();
        let body = build_request_body(&request, false, true);
        let result = &body["messages"][2]["content"][0];
        assert_eq!(result["cache_control"], json!({"type": "ephemeral"}));
        assert_eq!(cache_markers(&result["content"]), 0);
        assert_references_stand_alone(&body);
    }

    /// #7541: a compaction that drops the `tool_search` result which loaded a
    /// deferred tool keeps a search exchange whose result still carries that
    /// tool's `tool_reference`, live and in the persisted rebuild alike, while
    /// `tools[]` stays byte-identical; a direct-route request that declares
    /// `tool_search` never lets context editing clear its results.
    #[test]
    fn a_compaction_keeps_the_tool_reference_of_a_revealed_tool_7541() {
        use rsi_common::types::{ConversationEvent, EventType, Role};
        let spec = |name: &str, kind: HarnessToolSpecKind| HarnessToolSpec {
            name: name.into(),
            description: format!("Use {name}"),
            parameters_json: r#"{"type":"object"}"#.into(),
            freeform: None,
            kind,
        };
        let mut request = request("claude-opus-5-5", None);
        request.tools = vec![
            spec("read_file", HarnessToolSpecKind::Function),
            spec(
                crate::tool_reveal::TOOL_SEARCH,
                HarnessToolSpecKind::Function,
            ),
            spec("rsi_control_list_jobs", HarnessToolSpecKind::Deferred),
        ];
        let tools_before =
            serde_json::to_string(&build_request_body(&request, false, true)["tools"]).unwrap();

        // Stored events: task, search revealing a deferred tool, a call to it,
        // a later instruction, then a compaction keeping only that instruction.
        let session_id = uuid::Uuid::nil();
        let event = |sequence: i32, event_type: EventType, content: &str| ConversationEvent {
            id: 0,
            session_id,
            sequence,
            event_type,
            role: None,
            content: content.into(),
            tool_name: None,
            tool_input: None,
            created_at: chrono::Utc::now(),
            offload_id: None,
            tool_use_id: None,
            metadata: None,
        };
        let mut task = event(1, EventType::Message, "go");
        task.role = Some(Role::User);
        let mut search = event(2, EventType::ToolUse, "");
        search.tool_name = Some(crate::tool_reveal::TOOL_SEARCH.into());
        search.tool_use_id = Some("s1".into());
        let mut found = event(
            3,
            EventType::ToolResult,
            r#"{"results":[{"name":"rsi_control_list_jobs","server_id":"rsi-control","summary":"x"}],"omitted":0}"#,
        );
        found.tool_use_id = Some("s1".into());
        let mut list = event(4, EventType::ToolUse, "");
        list.tool_name = Some("rsi_control_list_jobs".into());
        list.tool_use_id = Some("c1".into());
        let mut listed = event(5, EventType::ToolResult, "[]");
        listed.tool_use_id = Some("c1".into());
        let mut later = event(6, EventType::Message, "next");
        later.role = Some(Role::User);
        let mut compaction = event(7, EventType::Compressed, "summary");
        compaction.metadata = Some(Box::new(json!({"kept_messages": 1})));
        let events = vec![task, search, found, list, listed, later, compaction];

        let mut uncompacted = request.clone();
        uncompacted.messages = crate::history::rebuild_history(&events[..6]);
        assert_eq!(
            referenced_tools(&build_request_body(&uncompacted, false, true)),
            ["rsi_control_list_jobs"]
        );

        // The live compaction and the persisted rebuild leave the same history.
        let mut live = uncompacted.messages.clone();
        let tail_start = live.len() - 1;
        crate::compaction::compact_in_place(
            &mut live,
            tail_start,
            Some(ChatMessage::system("[Conversation summary: summary]")),
        );
        let rebuilt = crate::history::rebuild_history(&events);
        assert_eq!(
            serde_json::to_string(&live).unwrap(),
            serde_json::to_string(&rebuilt).unwrap()
        );
        assert_eq!(
            crate::normalize::normalize_history(&mut rebuilt.clone()),
            crate::normalize::RepairCount::default()
        );

        let mut compacted = request.clone();
        compacted.messages = rebuilt;
        for body in [
            build_request_body(&compacted, false, true),
            bedrock_body(build_request_body(&compacted, false, true)),
        ] {
            assert_eq!(referenced_tools(&body), ["rsi_control_list_jobs"]);
            assert_references_stand_alone(&body);
            assert_eq!(serde_json::to_string(&body["tools"]).unwrap(), tools_before);
            // Task, the carried exchange, the summary, then the kept instruction.
            let roles: Vec<&str> = body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .map(|message| message["role"].as_str().unwrap())
                .collect();
            assert_eq!(roles, ["user", "assistant", "user", "user", "user"]);
            assert_eq!(body["messages"][1]["content"][0]["type"], "tool_use");
            assert_eq!(
                body["messages"][1]["content"][0]["name"],
                crate::tool_reveal::TOOL_SEARCH
            );
        }

        // Context editing keeps every `tool_search` use when one is declared.
        let edits = &build_request_body(&compacted, true, true)["context_management"]["edits"];
        assert_eq!(edits[0]["type"], "clear_tool_uses_20250919");
        assert_eq!(
            edits[0]["exclude_tools"],
            json!([crate::tool_reveal::TOOL_SEARCH])
        );
    }

    /// #7536: deferred tools go with `defer_loading` after the loaded ones, the
    /// tools marker stays on the last loaded tool, a `tool_search` hit is a
    /// `tool_reference` (declared deferred names only), and `tools[]` is
    /// byte-identical before and after the reveal on both Messages routes.
    #[test]
    fn a_reveal_is_a_tool_reference_and_leaves_the_tools_unchanged_7536() {
        let spec = |name: &str, kind: HarnessToolSpecKind| HarnessToolSpec {
            name: name.into(),
            description: format!("Use {name}"),
            parameters_json: r#"{"type":"object"}"#.into(),
            freeform: None,
            kind,
        };
        let mut before = request("claude-opus-5-5", None);
        before.tools = vec![
            spec("read_file", HarnessToolSpecKind::Function),
            spec(
                crate::tool_reveal::TOOL_SEARCH,
                HarnessToolSpecKind::Function,
            ),
            spec("mcp__docs__a", HarnessToolSpecKind::Deferred),
            spec("rsi_control_list_jobs", HarnessToolSpecKind::Deferred),
        ];
        let call = |id: &str, name: &str| ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: "{}".into(),
            hosted: false,
            hosted_result: None,
        };
        let mut search = ChatMessage::assistant("");
        search.tool_calls = vec![call("s1", crate::tool_reveal::TOOL_SEARCH)];
        let found = r#"{"results":[{"name":"rsi_control_list_jobs","server_id":"rsi-control","summary":"x"},{"name":"mcp__undeclared","server_id":"docs","summary":"y"}],"omitted":0}"#;
        let mut after = before.clone();
        after
            .messages
            .extend([search, ChatMessage::tool_result("s1", found)]);
        for body in [
            build_request_body(&after, false, true),
            bedrock_body(build_request_body(&after, false, true)),
        ] {
            let tools = body["tools"].as_array().unwrap();
            let deferred: Vec<bool> = tools
                .iter()
                .map(|tool| tool.get("defer_loading") == Some(&json!(true)))
                .collect();
            assert_eq!(deferred, [false, false, true, true]);
            assert_eq!(tools[1]["cache_control"], json!({"type": "ephemeral"}));
            assert_eq!(cache_markers(&body["tools"]), 1);
            let result = &body["messages"][2]["content"][0];
            assert_eq!(result["type"], "tool_result");
            assert_eq!(
                result["content"],
                json!([
                    {"type": "tool_reference", "tool_name": "rsi_control_list_jobs"},
                ])
            );
            assert_references_stand_alone(&body);
        }
        assert_eq!(
            serde_json::to_string(&build_request_body(&before, false, true)["tools"]).unwrap(),
            serde_json::to_string(&build_request_body(&after, false, true)["tools"]).unwrap()
        );

        // A failed search and a non-search result stay plain text.
        let mut failed = after.clone();
        failed.messages.last_mut().unwrap().is_error = true;
        let body = build_request_body(&failed, false, true);
        assert_eq!(body["messages"][2]["content"][0]["content"], json!(found));

        // With no loaded tool left, deferred specs go as ordinary tools and no
        // result references them.
        let mut only_deferred = after;
        only_deferred.tools.drain(..2);
        let body = build_request_body(&only_deferred, false, true);
        assert!(
            body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .all(|t| t.get("defer_loading").is_none())
        );
        assert_eq!(
            body["tools"][1]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert_eq!(body["messages"][2]["content"][0]["content"], json!(found));
    }

    #[test]
    fn rolling_tool_result_breakpoint_is_bounded_on_long_transcripts() {
        let mut request = request("claude-sonnet-5", None);
        request
            .messages
            .insert(0, ChatMessage::system("Stable instructions"));
        request.tools.push(HarnessToolSpec {
            name: "shell".into(),
            description: "Run a command".into(),
            parameters_json: "{}".into(),
            freeform: None,
            kind: HarnessToolSpecKind::Function,
        });
        for turn in 0..80 {
            let id = format!("tool-{turn}");
            let mut assistant = ChatMessage::assistant("Running it");
            assistant.tool_calls.push(ToolCall {
                id: id.clone(),
                name: "shell".into(),
                arguments: "{}".into(),
                hosted: false,
                hosted_result: None,
            });
            request
                .messages
                .extend([assistant, ChatMessage::tool_result(&id, "ok")]);
            let body = build_request_body(&request, false, true);
            let messages = body["messages"].as_array().unwrap();
            let result = &messages.last().unwrap()["content"][0];
            assert_eq!(result["type"], "tool_result");
            assert_eq!(result["tool_use_id"], id);
            assert_eq!(result["cache_control"], json!({"type":"ephemeral"}));
            assert_eq!(cache_markers(&body), 3);
            assert_eq!(cache_markers(&body["messages"]), 1);
        }
    }

    #[test]
    fn growing_turns_keep_prefix_bytes_and_transcript_content_identical() {
        let mut request = request("claude-sonnet-5", None);
        request.tools.push(HarnessToolSpec {
            name: "shell".into(),
            description: "Run a command".into(),
            parameters_json: "{}".into(),
            freeform: None,
            kind: HarnessToolSpecKind::Function,
        });
        request
            .messages
            .insert(0, ChatMessage::system("Stable instructions"));
        let first = build_request_body(&request, false, true);
        let transcript = serde_json::to_vec(&request.messages).unwrap();
        for turn in 0..25 {
            request.messages.extend([
                ChatMessage::assistant("answer"),
                ChatMessage::user(&format!("next {turn}")),
            ]);
            let next = build_request_body(&request, false, true);
            assert_eq!(
                serde_json::to_vec(&first["system"]).unwrap(),
                serde_json::to_vec(&next["system"]).unwrap()
            );
            assert_eq!(
                serde_json::to_vec(&first["tools"]).unwrap(),
                serde_json::to_vec(&next["tools"]).unwrap()
            );
            assert_eq!(
                serde_json::to_vec(&request.messages[..2]).unwrap(),
                transcript
            );
            // cache_control is wire metadata, excluded from Anthropic's cache key.
            // Moving that sole marker must preserve all earlier content bytes.
            let mut before = first["messages"][0].clone();
            before["content"][0]
                .as_object_mut()
                .unwrap()
                .remove("cache_control");
            assert_eq!(
                serde_json::to_vec(&before).unwrap(),
                serde_json::to_vec(&next["messages"][0]).unwrap()
            );
            assert_eq!(cache_markers(&next), 3);
        }
    }

    #[test]
    fn tool_result_error_flag_is_sent_only_for_failures() {
        let mut successful = request("claude-opus-5", None);
        successful.messages = vec![ChatMessage::tool_result("call-1", "ok")];
        let success_body = build_request_body(&successful, false, true);
        assert_eq!(
            success_body["messages"][0]["content"][0],
            json!({
                "type": "tool_result",
                "tool_use_id": "call-1",
                "content": "ok",
                "cache_control": {"type": "ephemeral"}
            })
        );

        let mut failed = request("claude-opus-5", None);
        failed.messages = vec![ChatMessage::tool_error_result("call-1", "Error: failed")];
        let failure_body = build_request_body(&failed, false, true);
        assert_eq!(failure_body["messages"][0]["content"][0]["is_error"], true);
        assert_eq!(
            failure_body["messages"][0]["content"][0]["content"],
            "Error: failed"
        );
    }

    #[test]
    fn typed_tool_results_use_anthropic_content_blocks() {
        let mut request = request("claude-opus-5", None);
        let image = test_png_image_block(Some("low"));
        let ToolContentBlock::Image {
            media_type, data, ..
        } = &image
        else {
            panic!("test image block");
        };
        request.messages = vec![
            ChatMessage::tool_result_blocks(
                "text",
                vec![ToolContentBlock::Text { text: "ok".into() }],
                false,
            ),
            ChatMessage::tool_result_blocks(
                "image",
                vec![
                    ToolContentBlock::Text {
                        text: "preview".into(),
                    },
                    image.clone(),
                ],
                false,
            ),
            ChatMessage::tool_result_blocks(
                "error",
                vec![ToolContentBlock::Text {
                    text: "failed".into(),
                }],
                true,
            ),
        ];
        let body = build_request_body(&request, false, true);
        assert_eq!(
            body["messages"][0]["content"][0]["content"],
            json!([{"type": "text", "text": "ok"}])
        );
        assert_eq!(
            body["messages"][1]["content"][0]["content"],
            json!([
                {"type": "text", "text": "preview"},
                {"type": "image", "source": {
                    "type": "base64", "media_type": media_type, "data": data
                }}
            ])
        );
        assert_eq!(
            body["messages"][2]["content"][0]["content"],
            json!([{"type": "text", "text": "failed"}])
        );
        assert_eq!(body["messages"][2]["content"][0]["is_error"], true);
    }

    #[test]
    fn adaptive_models_send_effort_without_temperature_or_budget() {
        let body = build_request_body(&request("claude-opus-5", Some("xhigh")), false, true);
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert!(body["thinking"].get("budget_tokens").is_none());
        assert_eq!(body["output_config"]["effort"], "xhigh");
        assert!(body.get("temperature").is_none());

        let body = build_request_body(&request("claude-opus-5", None), false, true);
        assert!(body.get("thinking").is_none());
        assert!(body.get("output_config").is_none());
        assert!(body.get("temperature").is_none());
    }

    /// #1386: a higher effort never sends a smaller thinking budget.
    #[test]
    fn legacy_thinking_budget_never_falls_as_effort_rises_1386() {
        let ladder = ["low", "medium", "high", "xhigh", "max"];
        let budgets: Vec<u64> = ladder
            .iter()
            .map(|effort| {
                let body =
                    build_request_body(&request("claude-opus-4-6", Some(effort)), false, false);
                assert_eq!(body["thinking"]["type"], "enabled", "{effort}");
                body["thinking"]["budget_tokens"]
                    .as_u64()
                    .expect("budget is numeric")
            })
            .collect();
        assert!(
            budgets.windows(2).all(|pair| pair[0] <= pair[1]),
            "{budgets:?}"
        );
        // Unchanged levels keep their values; xhigh and max reach high's.
        assert_eq!(budgets, [1024, 4096, 8192, 8192, 8192]);
        // A level outside the ladder keeps the previous default.
        assert_eq!(legacy_thinking_budget("minimal"), 4096);
    }

    #[test]
    fn older_models_keep_legacy_thinking_request_shape() {
        let body = build_request_body(&request("claude-opus-4-6", Some("high")), false, false);

        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["thinking"]["budget_tokens"], 8192);
        assert!(body.get("output_config").is_none());
        let temperature = body["temperature"]
            .as_f64()
            .expect("temperature is numeric");
        assert!((temperature - 0.2).abs() < 1e-6);
    }

    #[test]
    fn context_editing_is_a_constant_field_for_the_direct_claude_route_only() {
        let mut on = request("claude-opus-5-5", None);
        on.context_editing = true;
        let direct = RouteCapabilities::anthropic_messages(true, &on.model, true);
        let bedrock = RouteCapabilities::anthropic_messages(false, &on.model, true);
        assert!(context_editing_active(&on, &direct));
        assert!(!context_editing_active(&on, &bedrock));
        let mut other = on.clone();
        other.model = "gpt-5".into();
        assert!(!context_editing_active(
            &other,
            &RouteCapabilities::anthropic_messages(true, &other.model, false)
        ));
        assert!(!context_editing_active(
            &request("claude-opus-5-5", None),
            &direct
        ));

        let body = build_request_body(&on, true, true);
        assert_eq!(body["context_management"], context_management_config());
        let edit = &body["context_management"]["edits"][0];
        assert_eq!(edit["type"], "clear_tool_uses_20250919");
        assert_eq!(edit["keep"]["type"], "tool_uses");
        assert!(
            build_request_body(&on, false, true)
                .get("context_management")
                .is_none()
        );
    }

    #[test]
    fn bedrock_body_drops_model_and_stream_and_pins_the_bedrock_version() {
        let mut streaming = request("us.anthropic.claude-opus-5-5-v1:0", Some("high"));
        streaming.stream = true;
        let body = bedrock_body(build_request_body(&streaming, false, true));
        assert_eq!(body["anthropic_version"], BEDROCK_ANTHROPIC_VERSION);
        assert!(body.get("model").is_none());
        assert!(body.get("stream").is_none());
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["output_config"]["effort"], "high");
    }

    #[test]
    fn chat_response_joins_hosted_results_and_totals_usage() {
        let response = parse_chat_response(&json!({
            "content": [
                {"type": "text", "text": "a"},
                {"type": "text", "text": "b"},
                {"type": "tool_use", "id": "t1", "name": "shell", "input": {"cmd": "ls"}},
                {"type": "server_tool_use", "id": "s1", "name": "web_search", "input": {"query": "q"}},
                {"type": "web_search_tool_result", "tool_use_id": "s1", "content": []}
            ],
            "usage": {
                "input_tokens": 10, "output_tokens": 5,
                "cache_creation_input_tokens": 2, "cache_read_input_tokens": 3
            },
            "stop_reason": "tool_use"
        }));
        assert_eq!(response.content, "ab");
        assert_eq!(response.tool_calls.len(), 2);
        assert_eq!(response.tool_calls[0].arguments, r#"{"cmd":"ls"}"#);
        assert!(!response.tool_calls[0].hosted);
        assert!(response.tool_calls[1].hosted);
        assert_eq!(
            response.tool_calls[1].hosted_result.as_ref().unwrap()["tool_use_id"],
            "s1"
        );
        assert_eq!(response.usage.total_tokens, 20);
        assert_eq!(response.stop_reason.as_deref(), Some("tool_use"));
    }

    #[test]
    fn streamed_tool_calls_attach_hosted_results_by_id() {
        let calls = convert_tool_calls(vec![
            AccumulatedToolCall {
                id: "s1".into(),
                name: "web_search".into(),
                arguments: "{}".into(),
                hosted: true,
                ..Default::default()
            },
            AccumulatedToolCall {
                id: "s1".into(),
                is_result: true,
                hosted_result: Some(json!({"type": "web_search_tool_result"})),
                ..Default::default()
            },
        ]);
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].hosted_result,
            Some(json!({"type": "web_search_tool_result"}))
        );
    }

    /// #5975: the old hosted-tool fallback recorded a `server_tool_use` with an
    /// invented id and a client `tool_result` for it; the Messages API refuses
    /// that pair by construction. Neither reaches the wire, while a hosted call
    /// the provider answered is still replayed with its own result block.
    #[test]
    fn a_hosted_call_without_a_provider_result_never_reaches_the_wire() {
        let hosted = |id: &str| ToolCall {
            id: id.into(),
            name: "web_search".into(),
            arguments: "{}".into(),
            hosted: true,
            hosted_result: None,
        };
        let mut synthetic = ChatMessage::assistant("");
        synthetic
            .tool_calls
            .push(hosted("hosted-web_search-failed"));
        let mut answered = ChatMessage::assistant("");
        answered.tool_calls.push(hosted("srvtoolu_1"));
        let mut request = request("claude-opus-5-5", None);
        request.messages = vec![
            ChatMessage::user("search"),
            synthetic,
            ChatMessage::tool_error_result(
                "hosted-web_search-failed",
                "Error: hosted tool web_search was rejected by the provider",
            ),
            answered,
            ChatMessage::tool_result_blocks(
                "srvtoolu_1",
                vec![ToolContentBlock::ServerToolResult {
                    result: json!({"type": "web_search_tool_result", "tool_use_id": "srvtoolu_1", "content": []}),
                }],
                false,
            ),
        ];
        let body = build_request_body(&request, false, true);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2, "{messages:#?}");
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[1]["content"][0]["type"], "server_tool_use");
        assert_eq!(messages[1]["content"][1]["type"], "web_search_tool_result");
        assert_eq!(messages[1]["content"][1]["tool_use_id"], "srvtoolu_1");
    }

    #[test]
    fn legacy_hosted_id_fallback_is_anthropic_only_and_keeps_client_calls() {
        use crate::providers::openai_api::{self, ChatCompletionsWire};

        let mut assistant = ChatMessage::assistant("");
        assistant.tool_calls = ["srvtoolu_legacy", "toolu_client"]
            .map(|id| ToolCall {
                id: id.into(),
                name: "web_search".into(),
                arguments: "{}".into(),
                hosted: false,
                hosted_result: None,
            })
            .to_vec();
        let mut request = request("claude-opus-5-5", None);
        request.messages = vec![
            ChatMessage::user("search"),
            assistant,
            ChatMessage::tool_error_result("srvtoolu_legacy", "Error: no hosted result"),
            ChatMessage::tool_error_result("toolu_client", "Error: client tool failed"),
        ];
        let anthropic = build_request_body(&request, false, false);
        assert_eq!(anthropic["messages"].as_array().unwrap().len(), 3);
        assert_eq!(
            anthropic["messages"][1]["content"],
            json!([
                {"type": "tool_use", "id": "toolu_client", "name": "web_search", "input": {}}
            ])
        );
        assert_eq!(
            anthropic["messages"][2]["content"][0]["tool_use_id"],
            "toolu_client"
        );

        // The shared rebuilt values and Chat Completions route retain both IDs.
        let openai = openai_api::build_request_body(
            &request,
            &ChatCompletionsWire {
                merge_system_into_user: false,
                native_tools: true,
                max_tokens_field: "max_tokens",
                tool_choice_none: false,
                disable_streaming: false,
                openrouter_reasoning: false,
                replay_reasoning: false,
                reasoning_effort_wire: &|_| None,
            },
        );
        assert_eq!(
            openai["messages"][1]["tool_calls"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            openai["messages"][1]["tool_calls"][0]["id"],
            "srvtoolu_legacy"
        );
        assert_eq!(openai["messages"][2]["tool_call_id"], "srvtoolu_legacy");
        assert_eq!(openai["messages"][3]["tool_call_id"], "toolu_client");
    }

    /// #6009: `input` must be a JSON object on the wire. Unparseable arguments,
    /// a bare `null`, a scalar, and two concatenated values are all replayed as
    /// `{}`, so our own history never draws a 400; a valid object is untouched.
    #[test]
    fn a_tool_use_input_that_is_not_an_object_is_replayed_as_an_empty_object() {
        let call = |arguments: &str| ToolCall {
            id: "toolu_1".into(),
            name: "shell".into(),
            arguments: arguments.into(),
            hosted: false,
            hosted_result: None,
        };
        for (arguments, expected) in [
            ("{}{\"command\":\"ls\"}", json!({})),
            ("null", json!({})),
            ("\"ls\"", json!({})),
            ("", json!({})),
            ("{\"command\":\"ls\"}", json!({"command": "ls"})),
        ] {
            let mut assistant = ChatMessage::assistant("");
            assistant.tool_calls.push(call(arguments));
            let mut request = request("claude-opus-5-5", None);
            request.messages = vec![
                ChatMessage::user("run"),
                assistant,
                ChatMessage::tool_error_result("toolu_1", "Error: invalid tool arguments"),
            ];
            let body = build_request_body(&request, false, true);
            assert_eq!(
                body["messages"][1]["content"][0]["input"], expected,
                "{arguments:?}"
            );
        }
    }

    /// #5975: a tool whose schema has a top-level combinator is sent with an
    /// object schema the Messages API accepts, beside the untouched others.
    #[test]
    fn a_top_level_combinator_tool_schema_is_sent_as_an_object_schema() {
        let mut request = request("claude-opus-5-5", None);
        request.tools = vec![
            HarnessToolSpec {
                name: "rsi_control_submit_job".into(),
                description: "Run a job".into(),
                parameters_json: json!({
                    "type": "object",
                    "required": ["kind"],
                    "properties": {"kind": {"type": "string"}},
                    "allOf": [{"if": {"properties": {"kind": {"const": "test"}}}, "then": {}}],
                })
                .to_string(),
                freeform: None,
                kind: HarnessToolSpecKind::Function,
            },
            HarnessToolSpec {
                name: "read_file".into(),
                description: "Read".into(),
                parameters_json: r#"{"type":"object","properties":{"path":{"type":"string"}}}"#
                    .into(),
                freeform: None,
                kind: HarnessToolSpecKind::Function,
            },
        ];
        let body = build_request_body(&request, false, true);
        let job = &body["tools"][0]["input_schema"];
        assert_eq!(job["type"], "object");
        assert!(job.get("allOf").is_none());
        assert_eq!(job["required"], json!(["kind"]));
        assert_eq!(
            body["tools"][1]["input_schema"],
            json!({"type": "object", "properties": {"path": {"type": "string"}}})
        );
    }

    /// The text of every message in a Messages body, in order, with its role.
    fn wire_texts(body: &Value) -> Vec<(String, String)> {
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|message| {
                let text = match &message["content"] {
                    Value::String(text) => text.clone(),
                    blocks => blocks
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter_map(|block| block["text"].as_str())
                        .collect(),
                };
                (message["role"].as_str().unwrap().to_owned(), text)
            })
            .collect()
    }

    /// #7279: after a compaction, fresh and resumed alike, `system` still holds
    /// the launch instructions and the summary sits at its own place in the
    /// conversation: after the task, before the newest instruction.
    #[test]
    fn a_compaction_summary_keeps_the_launch_instructions_and_its_place() {
        use crate::test_support::*;
        for (label, history) in compacted_histories() {
            let mut request = request("claude-opus-5-5", None);
            request.messages = history;
            let body = build_request_body(&request, false, true);
            assert_eq!(body["system"][0]["text"], BASE_SENTINEL, "{label}");
            assert_eq!(body["system"].as_array().unwrap().len(), 1, "{label}");
            let texts = wire_texts(&body);
            let position = |needle: &str| {
                texts
                    .iter()
                    .position(|(_, text)| text.contains(needle))
                    .unwrap_or_else(|| panic!("{label}: {needle} in {texts:?}"))
            };
            let summary = position(SUMMARY_SENTINEL);
            assert_eq!(texts[summary].0, "user", "{label}");
            assert_eq!(
                texts[summary].1,
                format!("[Conversation summary: {SUMMARY_SENTINEL}]"),
                "{label}"
            );
            assert!(position(TASK_SENTINEL) < summary, "{label}: {texts:?}");
            assert!(summary < position(LATEST_SENTINEL), "{label}: {texts:?}");
            assert_eq!(texts[0].1, TASK_SENTINEL, "{label}");
        }
    }

    /// #7279: several leading system messages all reach `system`, in order.
    #[test]
    fn leading_system_messages_are_joined_in_order() {
        let mut request = request("claude-opus-5-5", None);
        request.messages = vec![
            ChatMessage::system("first"),
            ChatMessage::system("second"),
            ChatMessage::user("go"),
        ];
        let body = build_request_body(&request, false, true);
        assert_eq!(body["system"][0]["text"], "first\n\nsecond");
        assert_eq!(wire_texts(&body), vec![("user".into(), "go".into())]);
    }
}
