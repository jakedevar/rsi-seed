//! `OpenAI` Responses wire transformations for Bedrock's bearer-authenticated endpoint:
//! request body, response objects and the SSE stream reader.
//!
//! The daemon adapter owns the credential, the URL and the egress admission; the reader
//! here takes any byte stream.

use crate::errors::{DetailCode, ProviderError, from_http};
use crate::providers::responses_reasoning::{
    OutputLayout, ReplayedItem, reasoning_text, replayed_items,
};
use crate::stream_limits::{
    MAX_RESPONSES_EVENT_BYTES, SseLines, StreamBudget, append_event, bounded_json, limit_error,
};
use crate::types::{
    ChatRequest, ChatResponse, HarnessToolSpecKind, MessageRole, StreamChunk, TokenUsage, ToolCall,
    ToolContentBlock,
};
use futures::{Stream, StreamExt};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// A Responses stream failure: a classified provider error or a plain process message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResponsesError {
    Provider(ProviderError),
    Process(String),
}

impl From<ProviderError> for ResponsesError {
    fn from(error: ProviderError) -> Self {
        Self::Provider(error)
    }
}

/// Whether `model` takes the Responses `tool_search` tool (#7537): the guide
/// admits `gpt-5.4` and later, so a Bedrock id such as
/// `global.openai.gpt-5.6-sol` does and an older or unknown model does not.
#[must_use]
pub fn supports_tool_search(model: &str) -> bool {
    let Some((_, version)) = model.rsplit_once("gpt-") else {
        return false;
    };
    let leading_number = |text: &str| {
        let digits: String = text.chars().take_while(char::is_ascii_digit).collect();
        digits.parse::<u32>().ok()
    };
    let Some(major) = leading_number(version) else {
        return false;
    };
    let minor = version
        .strip_prefix(&major.to_string())
        .and_then(|rest| rest.strip_prefix('.'))
        .and_then(leading_number)
        .unwrap_or(0);
    (major, minor) >= (5, 4)
}

/// One advertised tool as its Responses `tools[]` entry.
fn tool_wire(tool: &crate::types::HarnessToolSpec) -> Value {
    if matches!(tool.kind, HarnessToolSpecKind::ResponsesWebSearch) {
        json!({"type":"web_search"})
    } else if let Some(format) = &tool.freeform {
        json!({
            "type":"custom", "name":tool.name, "description":tool.description,
            "format":format,
        })
    } else {
        json!({
            "type":"function", "name":tool.name, "description":tool.description,
            "parameters":serde_json::from_str::<Value>(&tool.parameters_json)
                .unwrap_or_else(|_| json!({"type":"object"})),
        })
    }
}

/// #7537: the Responses route's own tool search, client-executed. The
/// registry's `tool_search` goes out as `{"type":"tool_search",
/// "execution":"client"}`; each search turn goes back as a `tool_search_call`
/// and a `tool_search_output` whose `tools` carry the full definition of each
/// hit (`defer_loading: true`), the first time a hit is loaded. A tool loaded
/// that way leaves the top-level `tools[]`, where the registry appended it on
/// reveal (#7509), so a reveal never changes the request's leading bytes: the
/// API loads deferred tools at the end of the context. A reveal no search
/// output in the history carries (a compacted search, an accepted call to a
/// scoped-out control) keeps the typed reveal at the end of `tools[]`.
#[derive(Default)]
struct NativeSearch<'a> {
    /// The `tool_search` spec, when the route searches natively.
    spec: Option<&'a crate::types::HarnessToolSpec>,
    /// Ids of the history's `tool_search` calls.
    call_ids: std::collections::HashSet<String>,
    /// The tools each search output loads, by call id, in load order.
    loads: std::collections::HashMap<String, Vec<&'a crate::types::HarnessToolSpec>>,
    /// Every tool a search output loads.
    loaded: std::collections::HashSet<&'a str>,
}

impl<'a> NativeSearch<'a> {
    fn new(request: &'a ChatRequest, enabled: bool) -> Self {
        use crate::tool_reveal::{TOOL_SEARCH, search_result_names};
        let spec = request.tools.iter().find(|tool| {
            tool.name == TOOL_SEARCH
                && matches!(tool.kind, HarnessToolSpecKind::Function)
                && tool.freeform.is_none()
        });
        let Some(spec) = spec.filter(|_| enabled) else {
            return Self::default();
        };
        let mut native = Self {
            spec: Some(spec),
            ..Self::default()
        };
        native.call_ids = request
            .messages
            .iter()
            .flat_map(|message| message.tool_calls.iter())
            .filter(|call| !call.hosted && call.name == TOOL_SEARCH)
            .map(|call| call.id.clone())
            .collect();
        for message in &request.messages {
            let Some(call_id) = message.tool_call_id.as_deref() else {
                continue;
            };
            if message.role != MessageRole::Tool
                || message.is_error
                || !native.call_ids.contains(call_id)
            {
                continue;
            }
            let mut tools = Vec::new();
            for name in search_result_names(&tool_text(message)) {
                let Some(tool) = request.tools.iter().find(|tool| {
                    tool.name == name
                        && tool.name != TOOL_SEARCH
                        && matches!(tool.kind, HarnessToolSpecKind::Function)
                        && tool.freeform.is_none()
                }) else {
                    continue;
                };
                if native.loaded.insert(tool.name.as_str()) {
                    tools.push(tool);
                }
            }
            native.loads.insert(call_id.to_owned(), tools);
        }
        native
    }

    fn is_search_call(&self, call_id: &str) -> bool {
        self.spec.is_some() && self.call_ids.contains(call_id)
    }

    /// The `tool_search_output` answering `call_id`.
    fn output(&self, call_id: &str) -> Value {
        let tools: Vec<Value> = self
            .loads
            .get(call_id)
            .into_iter()
            .flatten()
            .map(|tool| {
                let mut wire = tool_wire(tool);
                wire["defer_loading"] = json!(true);
                wire
            })
            .collect();
        json!({
            "type":"tool_search_output", "execution":"client", "call_id":call_id,
            "status":"completed", "tools":tools,
        })
    }

    /// The top-level `tools[]` entry of `tool`, or `None` when a search
    /// output loads it instead.
    fn top_level(&self, tool: &crate::types::HarnessToolSpec) -> Option<Value> {
        if self.loaded.contains(tool.name.as_str()) {
            return None;
        }
        if self.spec.is_some_and(|spec| std::ptr::eq(spec, tool)) {
            return Some(json!({
                "type":"tool_search", "execution":"client",
                "description":tool.description,
                "parameters":serde_json::from_str::<Value>(&tool.parameters_json)
                    .unwrap_or_else(|_| json!({"type":"object"})),
            }));
        }
        Some(tool_wire(tool))
    }
}

/// A tool message's text blocks joined, the text its output carries.
fn tool_text(message: &crate::types::ChatMessage) -> String {
    message
        .tool_blocks()
        .iter()
        .filter_map(|block| match block {
            ToolContentBlock::Text { text } => Some(text.as_str()),
            ToolContentBlock::ServerToolResult { .. } | ToolContentBlock::Image { .. } => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// One assistant tool call as its Responses input item: a hosted call's
/// recorded item, a `tool_search_call` for a native search (#7537), a
/// `custom_tool_call` for a freeform tool, else a `function_call`.
fn call_item(
    call: &ToolCall,
    custom_call_ids: &std::collections::HashSet<String>,
    search: &NativeSearch<'_>,
) -> Value {
    if call.hosted {
        return call
            .hosted_result
            .clone()
            .unwrap_or_else(|| json!({"type":"web_search_call", "id":call.id}));
    }
    if search.is_search_call(&call.id) {
        let arguments = serde_json::from_str::<Value>(&call.arguments)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        return json!({
            "type":"tool_search_call", "execution":"client", "call_id":call.id,
            "status":"completed", "arguments":arguments,
        });
    }
    if custom_call_ids.contains(&call.id) {
        let patch = serde_json::from_str::<Value>(&call.arguments)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_else(|| call.arguments.clone());
        json!({
            "type":"custom_tool_call", "call_id":call.id,
            "name":call.name, "input":patch,
        })
    } else {
        json!({
            "type":"function_call", "call_id":call.id,
            "name":call.name, "arguments":call.arguments,
        })
    }
}

/// #7510: the Responses field that carries [`RequestCache::session_key`].
pub const PROMPT_CACHE_KEY: &str = "prompt_cache_key";

/// Build the Responses request body, searching natively when the model takes
/// `tool_search` ([`supports_tool_search`], #7537).
pub fn request_body(request: &ChatRequest) -> Value {
    request_body_with(request, supports_tool_search(&request.model))
}

/// Build the Responses request body; `native_search` false keeps the typed
/// reveal (`tool_search` as a plain function) whatever the model.
pub fn request_body_with(request: &ChatRequest, native_search: bool) -> Value {
    let search = NativeSearch::new(request, native_search);
    let mut input = Vec::new();
    let custom_call_ids: std::collections::HashSet<String> = request
        .messages
        .iter()
        .flat_map(|message| message.tool_calls.iter())
        .filter(|call| call.name == "apply_patch")
        .map(|call| call.id.clone())
        .collect();
    let hosted_call_ids: std::collections::HashSet<String> = request
        .messages
        .iter()
        .flat_map(|message| message.tool_calls.iter())
        .filter(|call| call.hosted)
        .map(|call| call.id.clone())
        .collect();
    for message in &request.messages {
        match message.role {
            MessageRole::System | MessageRole::User => input.push(json!({
                "role": if message.role == MessageRole::System { "system" } else { "user" },
                "content": message.content,
            })),
            MessageRole::Assistant => {
                // #7289: a turn that kept its output layout goes back item by
                // item, its reasoning unchanged and in place.
                if let Some(items) = replayed_items(message) {
                    for item in items {
                        match item {
                            ReplayedItem::Reasoning(reasoning) => input.push(reasoning.clone()),
                            ReplayedItem::Text(text) => {
                                if !text.is_empty() {
                                    input.push(json!({"role":"assistant", "content":text}));
                                }
                            }
                            ReplayedItem::Call(call) => {
                                input.push(call_item(call, &custom_call_ids, &search));
                            }
                        }
                    }
                    continue;
                }
                if !message.content.is_empty() {
                    input.push(json!({"role":"assistant", "content":message.content}));
                }
                for call in &message.tool_calls {
                    input.push(call_item(call, &custom_call_ids, &search));
                }
            }
            MessageRole::Tool => {
                let call_id = message.tool_call_id.as_deref().unwrap_or("");
                if hosted_call_ids.contains(call_id) {
                    continue;
                }
                if search.is_search_call(call_id) {
                    input.push(search.output(call_id));
                    continue;
                }
                let blocks = message.tool_blocks();
                let text = tool_text(message);
                if custom_call_ids.contains(call_id) {
                    input.push(json!({
                        "type":"custom_tool_call_output",
                        "call_id":call_id,
                        "output":text,
                    }));
                } else {
                    let output = if message.is_error {
                        json!({"error":{"type":"tool_execution","message":text}})
                            .to_string()
                            .into()
                    } else if blocks
                        .iter()
                        .any(|block| matches!(block, ToolContentBlock::Image { .. }))
                    {
                        Value::Array(
                            blocks
                                .iter()
                                .map(|block| match block {
                                    ToolContentBlock::Text { text } => {
                                        json!({"type":"input_text", "text":text})
                                    }
                                    ToolContentBlock::ServerToolResult { .. } => Value::Null,
                                    ToolContentBlock::Image {
                                        media_type,
                                        data,
                                        detail,
                                        ..
                                    } => {
                                        let mut image = json!({
                                            "type":"input_image",
                                            "image_url":format!("data:{media_type};base64,{data}"),
                                        });
                                        if let Some(detail) = detail {
                                            image["detail"] = json!(detail);
                                        }
                                        image
                                    }
                                })
                                .collect(),
                        )
                    } else {
                        Value::String(text)
                    };
                    input.push(json!({
                        "type":"function_call_output",
                        "call_id":call_id,
                        "output":output,
                    }));
                }
            }
        }
    }
    let tools: Vec<Value> = request
        .tools
        .iter()
        .filter_map(|tool| search.top_level(tool))
        .collect();
    let mut body = json!({
        "model":request.model, "input":input, "stream":request.stream,
        "max_output_tokens":request.max_tokens.unwrap_or(8192),
    });
    if !tools.is_empty() {
        body["tools"] = json!(tools);
    }
    if let Some(effort) = &request.reasoning_effort {
        body["reasoning"] = json!({"effort":effort});
    }
    // #7510: the session's cache-routing key, under the profile's cache hygiene.
    if let Some(key) = &request.cache.session_key {
        body[PROMPT_CACHE_KEY] = json!(key);
    }
    body
}

pub fn usage(value: &Value) -> TokenUsage {
    let input = value
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output = value
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    TokenUsage {
        reported: crate::types::ReportedUsage {
            prompt: value.get("input_tokens").and_then(Value::as_u64).is_some(),
            output: value.get("output_tokens").and_then(Value::as_u64).is_some(),
            cache_creation: crate::sse::cache_write_tokens(value, "input_tokens_details").is_some(),
            cache_read: value
                .pointer("/input_tokens_details/cached_tokens")
                .and_then(Value::as_u64)
                .is_some(),
            reasoning: value
                .pointer("/output_tokens_details/reasoning_tokens")
                .and_then(Value::as_u64)
                .is_some(),
        },
        prompt_tokens: input,
        completion_tokens: output,
        total_tokens: value
            .get("total_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(input.saturating_add(output)),
        cache_read_tokens: value
            .pointer("/input_tokens_details/cached_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cache_creation_tokens: crate::sse::cache_write_tokens(value, "input_tokens_details")
            .unwrap_or(0),
        reasoning_tokens: value
            .pointer("/output_tokens_details/reasoning_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cost_usd: None,
    }
}

/// Classify a Responses `error`/`response.failed` payload.
pub fn response_error(value: &Value) -> ProviderError {
    let response = value.get("response").unwrap_or(value);
    if responses_hit_output_limit(response)
        && response
            .get("output")
            .and_then(Value::as_array)
            .is_some_and(|items| items.iter().any(incomplete_function_call))
    {
        return ProviderError::tool_call_output_cut();
    }
    let error = value
        .get("response")
        .and_then(|response| response.get("error"))
        .or_else(|| value.get("error"))
        .unwrap_or(value);
    let status = error
        .get("status")
        .and_then(Value::as_u64)
        .and_then(|status| u16::try_from(status).ok())
        .unwrap_or_else(|| match error.get("code").and_then(Value::as_str) {
            Some("rate_limit_exceeded" | "rate_limit_error") => 429,
            Some("server_error" | "internal_error") => 500,
            Some("authentication_error" | "invalid_api_key") => 401,
            _ => 400,
        });
    match bounded_json(error, MAX_RESPONSES_EVENT_BYTES) {
        Ok(body) => from_http(status, &body, None),
        Err(_) => limit_error(),
    }
}

fn responses_hit_output_limit(response: &Value) -> bool {
    response
        .pointer("/incomplete_details/reason")
        .and_then(Value::as_str)
        == Some("max_output_tokens")
}

fn function_call_status_incomplete(item: &Value) -> bool {
    matches!(
        item.get("status").and_then(Value::as_str),
        Some("incomplete" | "in_progress")
    )
}

fn incomplete_function_call(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("function_call")
        && (function_call_status_incomplete(item)
            || item
                .get("arguments")
                .and_then(Value::as_str)
                .is_some_and(crate::arguments::tool_arguments_end_early))
}

pub fn output_items(response: &Value) -> (String, Vec<ToolCall>) {
    let mut content = String::new();
    let mut calls = Vec::new();
    if let Some(items) = response.get("output").and_then(Value::as_array) {
        for item in items {
            match item.get("type").and_then(Value::as_str) {
                Some("message") => {
                    if let Some(parts) = item.get("content").and_then(Value::as_array) {
                        for part in parts {
                            if let Some(text) = part.get("text").and_then(Value::as_str) {
                                content.push_str(text);
                            }
                        }
                    }
                }
                Some("function_call") => {
                    if let (Some(id), Some(name)) = (
                        item.get("call_id").and_then(Value::as_str),
                        item.get("name").and_then(Value::as_str),
                    ) {
                        calls.push(ToolCall {
                            id: id.to_owned(),
                            name: name.to_owned(),
                            arguments: item
                                .get("arguments")
                                .and_then(Value::as_str)
                                .unwrap_or("{}")
                                .to_owned(),
                            hosted: false,
                            hosted_result: None,
                        });
                    }
                }
                Some("custom_tool_call") => {
                    if let (Some(id), Some(name)) = (
                        item.get("call_id").and_then(Value::as_str),
                        item.get("name").and_then(Value::as_str),
                    ) {
                        let input = item
                            .get("input")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        calls.push(ToolCall {
                            id: id.to_owned(),
                            name: name.to_owned(),
                            arguments: serde_json::to_string(input).unwrap_or_default(),
                            hosted: false,
                            hosted_result: None,
                        });
                    }
                }
                // #7537: a client-executed search runs the registry's
                // `tool_search`; its arguments arrive as an object.
                Some("tool_search_call") => {
                    if let Some(id) = item.get("call_id").and_then(Value::as_str) {
                        let arguments = match item.get("arguments") {
                            Some(Value::String(text)) => text.clone(),
                            Some(value @ Value::Object(_)) => value.to_string(),
                            _ => "{}".to_owned(),
                        };
                        calls.push(ToolCall {
                            id: id.to_owned(),
                            name: crate::tool_reveal::TOOL_SEARCH.to_owned(),
                            arguments,
                            hosted: false,
                            hosted_result: None,
                        });
                    }
                }
                Some("web_search_call") => {
                    if let Some(id) = item.get("id").and_then(Value::as_str) {
                        calls.push(ToolCall {
                            id: id.to_owned(),
                            name: "web_search".to_owned(),
                            arguments: item
                                .get("action")
                                .map(|action| action.to_string())
                                .unwrap_or_else(|| "{}".to_owned()),
                            hosted: true,
                            hosted_result: Some(item.clone()),
                        });
                    }
                }
                _ => {}
            }
        }
    }
    (content, calls)
}

/// Convert a completed (or failed) Responses object.
pub fn completed_response(response: &Value) -> Result<ChatResponse, ProviderError> {
    if matches!(
        response.get("status").and_then(Value::as_str),
        Some("failed" | "incomplete")
    ) {
        return Err(response_error(&json!({"response":response})));
    }
    let (content, tool_calls) = output_items(response);
    // #7289: the turn's output items in order, when it reasoned.
    let layout = response
        .get("output")
        .and_then(Value::as_array)
        .and_then(|output| OutputLayout::from_output(output));
    Ok(ChatResponse {
        content,
        tool_calls,
        usage: response.get("usage").map(usage).unwrap_or_default(),
        reasoning_content: reasoning_text(layout.as_deref()),
        reasoning_details: layout,
        stop_reason: response
            .get("status")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

/// Read a Responses SSE byte stream into the final response, forwarding text deltas.
pub async fn read_response_stream<S, B, E>(
    byte_stream: S,
    chunks: &mpsc::Sender<StreamChunk>,
    cancel: &CancellationToken,
) -> Result<ChatResponse, ResponsesError>
where
    S: Stream<Item = Result<B, E>>,
    B: AsRef<[u8]>,
{
    read_response_stream_with_budget(byte_stream, chunks, cancel, StreamBudget::default()).await
}

/// [`read_response_stream`] with an explicit aggregate output budget, normally
/// [`StreamBudget::for_max_output_tokens`] of the request (#5993).
pub async fn read_response_stream_with_budget<S, B, E>(
    byte_stream: S,
    chunks: &mpsc::Sender<StreamChunk>,
    cancel: &CancellationToken,
    mut budget: StreamBudget,
) -> Result<ChatResponse, ResponsesError>
where
    S: Stream<Item = Result<B, E>>,
    B: AsRef<[u8]>,
{
    let mut stream = std::pin::pin!(byte_stream);
    let mut lines = SseLines::new(MAX_RESPONSES_EVENT_BYTES);
    let mut event_data = String::new();
    let mut content = String::new();
    let mut calls = Vec::<ToolCall>::new();
    // Call ids seen so far: dedupe is a set lookup, not a scan of `calls`.
    let mut call_ids = std::collections::HashSet::<String>::new();
    let mut pending_function_calls = std::collections::HashSet::<u64>::new();
    // #7289: every finished output item in order, for a completed response
    // whose own `output` is empty.
    let mut layout = OutputLayout::default();
    loop {
        let next = tokio::select! {
            () = cancel.cancelled() => return Err(ResponsesError::Process("Bedrock request cancelled".into())),
            next = stream.next() => next,
        };
        let Some(bytes) = next else { break };
        let bytes = bytes.map_err(|_| ProviderError::transient(DetailCode::StreamDisconnected))?;
        let mut input = bytes.as_ref();
        while !input.is_empty() {
            let Some(raw_line) = lines.next(&mut input)? else {
                break;
            };
            let line = String::from_utf8_lossy(&raw_line);
            let line = line.trim_end_matches(['\r', '\n']);
            if let Some(data) = line.strip_prefix("data:") {
                append_event(&mut event_data, data.trim_start())?;
            } else if line.is_empty() && !event_data.is_empty() {
                let value: Value = serde_json::from_str(&event_data).map_err(|_| {
                    ResponsesError::Process("invalid Bedrock Responses event".into())
                })?;
                event_data.clear();
                let event_type = value.get("type").and_then(Value::as_str);
                let output_index = value.get("output_index").and_then(Value::as_u64);
                match event_type {
                    Some("response.output_text.delta") => {
                        if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                            budget.charge(delta.len())?;
                            content.push_str(delta);
                            let _ = chunks
                                .send(StreamChunk {
                                    delta_text: delta.to_owned(),
                                    tool_call_deltas: Vec::new(),
                                    is_final: false,
                                    usage: None,
                                    stop_reason: None,
                                    warning: None,
                                })
                                .await;
                        }
                    }
                    Some(
                        "response.output_item.added" | "response.function_call_arguments.delta",
                    ) if event_type == Some("response.function_call_arguments.delta")
                        || value.pointer("/item/type").and_then(Value::as_str)
                            == Some("function_call") =>
                    {
                        if let Some(index) = output_index
                            && !pending_function_calls.contains(&index)
                        {
                            budget.charge_entry(0)?;
                            pending_function_calls.insert(index);
                        }
                    }
                    Some("response.output_item.done") => {
                        if let Some(item) = value.get("item") {
                            if let Some(index) = output_index
                                && !function_call_status_incomplete(item)
                            {
                                pending_function_calls.remove(&index);
                            }
                            if let Some(bytes) = layout.push(item) {
                                budget.charge_entry(bytes)?;
                            }
                            let (_, new_calls) = output_items(&json!({"output":[item]}));
                            for call in new_calls {
                                if call_ids.contains(&call.id) {
                                    continue;
                                }
                                budget.charge_entry(
                                    call.id.len() + call.name.len() + call.arguments.len(),
                                )?;
                                call_ids.insert(call.id.clone());
                                calls.push(call);
                            }
                        }
                    }
                    Some("response.completed") => {
                        let response = value.get("response").unwrap_or(&value);
                        let mut result = completed_response(response)?;
                        let output_streamed_only = response
                            .get("output")
                            .and_then(Value::as_array)
                            .is_none_or(Vec::is_empty);
                        if output_streamed_only {
                            let items = std::mem::take(&mut layout).into_items();
                            result.reasoning_content = reasoning_text(items.as_deref());
                            result.reasoning_details = items;
                        }
                        if result.content.is_empty() {
                            result.content = content;
                        }
                        if result.tool_calls.is_empty() {
                            result.tool_calls = calls;
                        }
                        return Ok(result);
                    }
                    Some("response.incomplete") => {
                        let response = value.get("response").unwrap_or(&value);
                        if responses_hit_output_limit(response)
                            && response
                                .get("output")
                                .and_then(Value::as_array)
                                .is_none_or(Vec::is_empty)
                            && (!pending_function_calls.is_empty()
                                || calls.iter().any(|call| {
                                    !call.hosted
                                        && crate::arguments::tool_arguments_end_early(
                                            &call.arguments,
                                        )
                                }))
                        {
                            return Err(ProviderError::tool_call_output_cut().into());
                        }
                        return Err(response_error(&value).into());
                    }
                    Some("response.failed" | "error") => {
                        return Err(response_error(&value).into());
                    }
                    _ => {}
                }
            }
        }
    }
    Err(ProviderError::transient(DetailCode::StreamDisconnected).into())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::tools::HarnessTool;
    use crate::types::{ChatMessage, HarnessToolSpec};

    fn request(messages: Vec<ChatMessage>, stream: bool) -> ChatRequest {
        ChatRequest {
            messages,
            model: "global.openai.gpt-5.6-sol".into(),
            temperature: None,
            max_tokens: Some(128),
            stream,
            reasoning_effort: Some("high".into()),
            tools: vec![HarnessToolSpec {
                name: "shell".into(),
                description: "Run a command".into(),
                parameters_json: r#"{"type":"object","properties":{"command":{"type":"string"}}}"#
                    .into(),
                freeform: None,
                kind: HarnessToolSpecKind::Function,
            }],
            context_editing: false,
            tool_choice_none: false,
            reasoning_max_tokens: None,
            provider_order: None,
            cache: Default::default(),
        }
    }

    #[test]
    fn request_body_uses_custom_wire_for_apply_patch() {
        let mut assistant = ChatMessage::assistant("patching");
        let raw_patch = "*** Begin Patch\n*** End Patch\n";
        assistant.tool_calls.push(ToolCall {
            id: "patch-call".into(),
            name: "apply_patch".into(),
            arguments: serde_json::to_string(raw_patch).unwrap(),
            hosted: false,
            hosted_result: None,
        });
        let request = ChatRequest {
            messages: vec![
                assistant,
                ChatMessage::tool_result_blocks(
                    "patch-call",
                    vec![ToolContentBlock::Text {
                        text: "Applied patch".into(),
                    }],
                    false,
                ),
            ],
            model: "global.openai.gpt-5.6-sol".into(),
            temperature: None,
            max_tokens: Some(128),
            stream: false,
            reasoning_effort: Some("high".into()),
            tools: vec![crate::tools::apply_patch::ApplyPatchTool.to_spec()],
            context_editing: false,
            tool_choice_none: false,
            reasoning_max_tokens: None,
            provider_order: None,
            cache: Default::default(),
        };
        let body = request_body(&request);

        assert_eq!(body["tools"][0]["type"], "custom");
        assert_eq!(body["tools"][0]["format"]["syntax"], "lark");
        assert!(
            body["tools"][0]["format"]["definition"]
                .as_str()
                .unwrap()
                .contains("*** Begin Patch")
        );
        assert_eq!(body["input"][0]["role"], "assistant");
        assert_eq!(body["input"][0]["content"], "patching");
        assert_eq!(body["input"][1]["type"], "custom_tool_call");
        assert_eq!(body["input"][1]["input"], raw_patch);
        assert_eq!(body["input"][2]["type"], "custom_tool_call_output");
        assert_eq!(body["input"][2]["output"], "Applied patch");

        let calls = output_items(&json!({
            "output": [{
                "type": "custom_tool_call",
                "call_id": "patch-call",
                "name": "apply_patch",
                "input": raw_patch
            }]
        }))
        .1;
        assert_eq!(calls[0].name, "apply_patch");
        assert_eq!(
            calls[0].arguments,
            serde_json::to_string(raw_patch).unwrap()
        );
    }

    #[test]
    fn responses_output_items_parse_hosted_web_search_calls() {
        let item = json!({
            "type":"web_search_call",
            "id":"websearch-hosted",
            "status":"completed",
            "action":{"type":"search", "query":"harness hosted tools"}
        });
        let (content, calls) = output_items(&json!({"output":[item]}));

        assert_eq!(content, "");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "websearch-hosted");
        assert_eq!(calls[0].name, "web_search");
        assert!(calls[0].hosted);
        assert_eq!(calls[0].hosted_result.as_ref().unwrap(), &item);
    }

    #[test]
    fn request_body_serializes_text_image_and_error_tool_outputs() {
        let image = crate::test_support::test_png_image_block(Some("low"));
        let ToolContentBlock::Image {
            media_type, data, ..
        } = &image
        else {
            panic!("test image block");
        };
        let body = request_body(&request(
            vec![
                ChatMessage::tool_result("ordinary", "plain text"),
                ChatMessage::tool_result_blocks(
                    "typed-text",
                    vec![ToolContentBlock::Text {
                        text: "typed text".into(),
                    }],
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
                        text: "permission denied".into(),
                    }],
                    true,
                ),
            ],
            false,
        ));

        assert_eq!(
            body["input"],
            json!([
                {"type":"function_call_output", "call_id":"ordinary", "output":"plain text"},
                {"type":"function_call_output", "call_id":"typed-text", "output":"typed text"},
                {"type":"function_call_output", "call_id":"image", "output":[
                    {"type":"input_text", "text":"preview"},
                    {"type":"input_image", "image_url":format!("data:{media_type};base64,{data}"), "detail":"low"},
                ]},
                {"type":"function_call_output", "call_id":"error", "output":
                    r#"{"error":{"message":"permission denied","type":"tool_execution"}}"#},
            ])
        );
    }

    fn function_spec(name: &str, description: &str, parameters: &str) -> HarnessToolSpec {
        HarnessToolSpec {
            name: name.into(),
            description: description.into(),
            parameters_json: parameters.into(),
            freeform: None,
            kind: HarnessToolSpecKind::Function,
        }
    }

    const SEARCH_SCHEMA: &str = r#"{"type":"object","properties":{"query":{"type":"string"}},"required":["query"],"additionalProperties":false}"#;
    const LIST_JOBS_SCHEMA: &str = r#"{"type":"object","properties":{"state":{"type":"string"}}}"#;

    fn search_spec() -> HarnessToolSpec {
        function_spec(
            crate::tool_reveal::TOOL_SEARCH,
            "Find a deferred tool",
            SEARCH_SCHEMA,
        )
    }

    fn list_jobs_spec() -> HarnessToolSpec {
        function_spec("rsi_control_list_jobs", "List jobs", LIST_JOBS_SCHEMA)
    }

    fn call(id: &str, name: &str, arguments: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: arguments.into(),
            hosted: false,
            hosted_result: None,
        }
    }

    /// One session across a reveal, as the registry advertises it (#7509):
    /// before the search, after the search revealed `rsi_control_list_jobs`
    /// (appended to the tools), and after the model called it.
    fn reveal_requests() -> [ChatRequest; 3] {
        let mut before = request(vec![ChatMessage::user("list my jobs")], true);
        before.tools.push(search_spec());
        let mut searching = ChatMessage::assistant("");
        searching
            .tool_calls
            .push(call("search-1", "tool_search", r#"{"query":"jobs"}"#));
        let mut after_search = before.clone();
        after_search.messages.extend([
            searching,
            ChatMessage::tool_result(
                "search-1",
                r#"{"results":[{"name":"rsi_control_list_jobs","server_id":"rsi-control","summary":"List jobs"}],"omitted":0}"#,
            ),
        ]);
        after_search.tools.push(list_jobs_spec());
        let mut calling = ChatMessage::assistant("");
        calling
            .tool_calls
            .push(call("list-1", "rsi_control_list_jobs", "{}"));
        let mut after_call = after_search.clone();
        after_call
            .messages
            .extend([calling, ChatMessage::tool_result("list-1", "[]")]);
        [before, after_search, after_call]
    }

    /// #7537: on a Responses route the reveal goes through the provider's own
    /// client-executed tool search: `tools[]` is byte-identical across the
    /// reveal and each request's input is a prefix of the next one, so the
    /// cached prefix stays whole. The revealed tool's full definition rides in
    /// the `tool_search_output`, deferred.
    #[test]
    fn a_reveal_keeps_the_responses_tools_byte_identical_7537() {
        let bodies = reveal_requests().map(|request| request_body(&request));
        let tools: Vec<String> = bodies
            .iter()
            .map(|body| serde_json::to_string(&body["tools"]).unwrap())
            .collect();
        assert_eq!(tools[0], tools[1], "the reveal changed tools[]");
        assert_eq!(tools[1], tools[2], "the call changed tools[]");
        assert_eq!(
            bodies[0]["tools"],
            json!([
                {"type":"function", "name":"shell", "description":"Run a command",
                 "parameters":{"type":"object","properties":{"command":{"type":"string"}}}},
                {"type":"tool_search", "execution":"client", "description":"Find a deferred tool",
                 "parameters":serde_json::from_str::<Value>(SEARCH_SCHEMA).unwrap()},
            ])
        );
        for pair in bodies.windows(2) {
            let earlier = pair[0]["input"].as_array().unwrap();
            let later = pair[1]["input"].as_array().unwrap();
            assert_eq!(earlier[..], later[..earlier.len()], "input lost its prefix");
        }
        assert_eq!(
            bodies[2]["input"],
            json!([
                {"role":"user", "content":"list my jobs"},
                {"type":"tool_search_call", "execution":"client", "call_id":"search-1",
                 "status":"completed", "arguments":{"query":"jobs"}},
                {"type":"tool_search_output", "execution":"client", "call_id":"search-1",
                 "status":"completed", "tools":[
                    {"type":"function", "name":"rsi_control_list_jobs", "description":"List jobs",
                     "parameters":serde_json::from_str::<Value>(LIST_JOBS_SCHEMA).unwrap(),
                     "defer_loading":true},
                 ]},
                {"type":"function_call", "call_id":"list-1", "name":"rsi_control_list_jobs",
                 "arguments":"{}"},
                {"type":"function_call_output", "call_id":"list-1", "output":"[]"},
            ])
        );
    }

    /// #7537: the typed reveal stays the fallback. A route that lacks the
    /// mechanism (an older model, or a refused one) sends `tool_search` as a
    /// plain function and appends the revealed tool to `tools[]`, as #7509 does.
    #[test]
    fn a_route_without_tool_search_keeps_the_typed_reveal_7537() {
        let [_, after_search, _] = reveal_requests();
        let mut older = after_search.clone();
        older.model = "global.openai.gpt-5.2".into();
        for body in [
            request_body_with(&after_search, false),
            request_body(&older),
        ] {
            let names: Vec<&str> = body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| {
                    assert_eq!(tool["type"], "function", "{tool}");
                    tool["name"].as_str().unwrap()
                })
                .collect();
            assert_eq!(names, ["shell", "tool_search", "rsi_control_list_jobs"]);
            assert_eq!(body["input"][1]["type"], "function_call");
            assert_eq!(body["input"][1]["name"], "tool_search");
            assert_eq!(body["input"][2]["type"], "function_call_output");
        }
    }

    /// #7537: a reveal no visible search output carries (its search was
    /// compacted away, or an accepted call revealed a scoped-out control)
    /// keeps the typed reveal at the end of `tools[]`, and a later search hit
    /// already loaded is not loaded twice.
    #[test]
    fn a_reveal_without_a_search_output_stays_a_typed_reveal_7537() {
        let mut compacted = request(vec![ChatMessage::user("again")], true);
        compacted.tools.extend([search_spec(), list_jobs_spec()]);
        let body = request_body(&compacted);
        assert_eq!(body["tools"][1]["type"], "tool_search");
        assert_eq!(body["tools"][2]["name"], "rsi_control_list_jobs");
        assert_eq!(body["tools"][2]["type"], "function");

        let [_, mut twice, _] = reveal_requests();
        let mut again = ChatMessage::assistant("");
        again
            .tool_calls
            .push(call("search-2", "tool_search", r#"{"query":"list jobs"}"#));
        let second_result = twice.messages[2].content.clone();
        twice
            .messages
            .extend([again, ChatMessage::tool_result("search-2", &second_result)]);
        let body = request_body(&twice);
        assert_eq!(body["input"][2]["tools"].as_array().unwrap().len(), 1);
        assert_eq!(body["input"][4]["type"], "tool_search_output");
        assert_eq!(body["input"][4]["tools"], json!([]));
    }

    #[test]
    fn tool_search_needs_gpt_5_4_or_later_7537() {
        for (model, supported) in [
            ("global.openai.gpt-5.6-sol", true),
            ("openai.gpt-5.4", true),
            ("gpt-6-astra", true),
            ("us.openai.gpt-5.10-mini", true),
            ("openai.gpt-5.2", false),
            ("gpt-5-mini", false),
            ("global.openai.gpt-oss-120b", false),
            ("claude-opus-5-5", false),
        ] {
            assert_eq!(supports_tool_search(model), supported, "{model}");
        }
    }

    /// #7537: the model's `tool_search_call` (arguments as an object) runs the
    /// registry's `tool_search`, from a completed object, a stream, and in
    /// place inside a reasoning layout that replays as a `tool_search_call`.
    #[tokio::test]
    async fn a_tool_search_call_runs_the_registry_search_7537() {
        let item = json!({
            "type":"tool_search_call", "execution":"client", "call_id":"search-9",
            "status":"completed", "arguments":{"query":"jobs"}
        });
        let (_, calls) = output_items(&json!({"output":[item]}));
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "search-9");
        assert_eq!(calls[0].name, crate::tool_reveal::TOOL_SEARCH);
        assert_eq!(
            serde_json::from_str::<Value>(&calls[0].arguments).unwrap(),
            json!({"query":"jobs"})
        );
        assert!(!calls[0].hosted);

        let reasoning = json!({
            "type":"reasoning", "id":"rs_1", "summary":[], "encrypted_content":"gAAAA"
        });
        let text = format!(
            "data: {}\n\ndata: {}\n\ndata: {}\n\n",
            json!({"type":"response.output_item.done", "item":reasoning}),
            json!({"type":"response.output_item.done", "item":item}),
            json!({"type":"response.completed", "response":{"status":"completed", "output":[]}}),
        );
        let streamed = read(&text).await.unwrap();
        assert_eq!(streamed.tool_calls[0].name, "tool_search");
        let mut assistant = ChatMessage::assistant("");
        assistant.tool_calls = streamed.tool_calls.clone();
        assistant.reasoning_details = streamed.reasoning_details.clone();
        let mut next = request(
            vec![
                ChatMessage::user("list my jobs"),
                assistant,
                ChatMessage::tool_result("search-9", r#"{"results":[]}"#),
            ],
            true,
        );
        next.tools.push(search_spec());
        let body = request_body(&next);
        assert_eq!(body["input"][1], reasoning);
        assert_eq!(body["input"][2]["type"], "tool_search_call");
        assert_eq!(body["input"][2]["arguments"], json!({"query":"jobs"}));
        assert_eq!(body["input"][3]["type"], "tool_search_output");
    }

    async fn read(stream_text: &str) -> Result<ChatResponse, ResponsesError> {
        let (tx, mut rx) = mpsc::channel(16);
        let chunks = futures::stream::iter(
            stream_text
                .as_bytes()
                .chunks(7)
                .map(|bytes| Ok::<_, ()>(bytes.to_vec()))
                .collect::<Vec<_>>(),
        );
        let result = read_response_stream(chunks, &tx, &CancellationToken::new()).await;
        drop(tx);
        while rx.try_recv().is_ok() {}
        result
    }

    #[tokio::test]
    async fn stream_reader_assembles_text_tools_and_usage_across_split_chunks() {
        let completed = json!({
            "type": "response.completed",
            "response": {
                "status": "completed",
                "output": [],
                "usage": {"input_tokens": 3, "output_tokens": 4}
            }
        });
        let text = format!(
            "data: {}\n\ndata: {}\n\ndata: {}\n\n",
            json!({"type": "response.output_text.delta", "delta": "hel"}),
            json!({"type": "response.output_item.done", "item": {
                "type": "function_call", "call_id": "c1", "name": "shell", "arguments": "{}"
            }}),
            completed
        );
        let response = read(&text).await.unwrap();
        assert_eq!(response.content, "hel");
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].name, "shell");
        assert_eq!(response.usage.total_tokens, 7);
        assert_eq!(response.stop_reason.as_deref(), Some("completed"));
    }

    #[tokio::test]
    async fn stream_reader_classifies_embedded_failures_and_truncated_streams() {
        let rate_limited = format!(
            "data: {}\n\n",
            json!({"type": "response.failed", "response": {"error": {"code": "rate_limit_exceeded"}}})
        );
        let Err(ResponsesError::Provider(error)) = read(&rate_limited).await else {
            panic!("expected a provider error");
        };
        assert_eq!(error.class, crate::errors::ProviderErrorClass::RateLimited);

        let Err(ResponsesError::Provider(error)) = read("data: {\"type\":\"x\"}\n\n").await else {
            panic!("a stream that never completes is a disconnect");
        };
        assert_eq!(error.detail_code, "stream_disconnected");

        assert_eq!(
            read("data: not json\n\n").await.unwrap_err(),
            ResponsesError::Process("invalid Bedrock Responses event".into())
        );
    }

    /// #7497: Responses reports cache writes under `input_tokens_details`
    /// beside the cached reads. A cold write, a partial warm hit, absent
    /// counters, and the top-level fallback, which is never added to a nested
    /// count.
    #[test]
    fn responses_usage_reads_nested_cache_writes_without_double_counting() {
        let cold = usage(&json!({
            "input_tokens": 12000, "output_tokens": 50, "total_tokens": 12050,
            "input_tokens_details": {"cached_tokens": 0, "cache_write_tokens": 11000}
        }));
        assert_eq!(cold.prompt_tokens, 12000);
        assert_eq!(cold.cache_creation_tokens, 11000);
        assert_eq!(cold.cache_read_tokens, 0);

        let warm = usage(&json!({
            "input_tokens": 12000, "output_tokens": 50,
            "input_tokens_details": {"cached_tokens": 4000, "cache_write_tokens": 7000}
        }));
        assert_eq!(warm.cache_read_tokens, 4000);
        assert_eq!(warm.cache_creation_tokens, 7000);
        assert_eq!(warm.total_tokens, 12050);

        let absent = usage(&json!({"input_tokens": 3, "output_tokens": 4}));
        assert_eq!(absent.cache_creation_tokens, 0);
        assert_eq!(absent.cache_read_tokens, 0);

        let top_level = usage(&json!({
            "input_tokens": 50, "output_tokens": 12, "cache_write_tokens": 3,
            "input_tokens_details": {"cached_tokens": 20}
        }));
        assert_eq!(top_level.cache_creation_tokens, 3);

        let both = usage(&json!({
            "input_tokens": 50, "output_tokens": 12, "cache_write_tokens": 3,
            "input_tokens_details": {"cached_tokens": 20, "cache_write_tokens": 3}
        }));
        assert_eq!(both.cache_creation_tokens, 3);
    }

    /// #7497: both Responses entry points (a nonstreaming completed object and
    /// the streamed `response.completed` event) carry the nested write count.
    #[tokio::test]
    async fn responses_entry_points_carry_the_nested_cache_write() {
        let response = json!({
            "status": "completed",
            "output": [],
            "usage": {
                "input_tokens": 12000, "output_tokens": 50, "total_tokens": 12050,
                "input_tokens_details": {"cached_tokens": 4000, "cache_write_tokens": 7000}
            }
        });
        let nonstreaming = completed_response(&response).unwrap();
        assert_eq!(nonstreaming.usage.cache_creation_tokens, 7000);
        assert_eq!(nonstreaming.usage.cache_read_tokens, 4000);

        let streamed = read(&format!(
            "data: {}\n\n",
            json!({"type": "response.completed", "response": response})
        ))
        .await
        .unwrap();
        assert_eq!(streamed.usage.cache_creation_tokens, 7000);
        assert_eq!(streamed.usage.cache_read_tokens, 4000);
        assert_eq!(streamed.usage.prompt_tokens, 12000);
    }
}
