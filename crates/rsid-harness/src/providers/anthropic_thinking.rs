//! #7281: the model's thinking blocks on the Anthropic Messages route.
//!
//! The API asks for an assistant turn's thinking blocks to come back unchanged
//! on later requests (each `thinking` block with its `signature`, each
//! `redacted_thinking` block with its `data`), in their place among the turn's
//! text and tool calls; a dropped block makes the model re-plan the step. The
//! reader keeps a turn's content blocks in order ([`ContentLayout`]) in
//! `ChatMessage::reasoning_details`; the request builder replays them
//! ([`replayed_blocks`]).
//!
//! The layout holds each thinking block verbatim and each text block's text;
//! a tool call is a marker (`{"type": "tool_use", "id": ...}`) for the
//! message's own `ToolCall`, so its input is stored once. A layout that no
//! longer matches its message (its text or calls changed) is not replayed:
//! the message goes out as text and calls alone, never with thinking placed
//! against content it was not produced with.
//!
//! A signed block also binds the conversation before it, so any history edit
//! (compaction, a cut tool result) strips thinking from the whole history
//! (`compaction::strip_replayed_thinking`); removing all of it keeps later
//! blocks valid. As a safety net for an edit this misses, a request that
//! replays thinking on a Claude adaptive-thinking route asks the API to drop
//! a block whose prefix changed instead of refusing the request
//! ([`binding_thinking_config`], beta [`THINKING_BINDING_BETA`]).

use crate::types::{ChatMessage, ToolCall};
use serde_json::{Value, json};

/// The beta that lets a request set `thinking.block_binding`.
pub const THINKING_BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";

/// One assistant response's content blocks in order, recorded while it streams.
#[derive(Debug, Default)]
pub struct ContentLayout {
    blocks: Vec<Value>,
    /// The block a delta extends: a thinking or text block.
    current: Option<usize>,
    has_thinking: bool,
}

/// Bytes a string field of `value` holds.
fn field_len(value: Option<&Value>, name: &str) -> usize {
    value
        .and_then(|value| value.get(name))
        .and_then(Value::as_str)
        .map_or(0, str::len)
}

fn field(value: &Value, name: &str) -> String {
    value
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

impl ContentLayout {
    /// Record a `content_block_start`; returns the bytes it holds beyond what
    /// the stream reader already charges for the block.
    pub fn start(&mut self, block: Option<&Value>) -> usize {
        self.current = None;
        let block_type = block
            .and_then(|block| block.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("");
        match block_type {
            "thinking" => {
                let block = block.cloned().unwrap_or_default();
                self.has_thinking = true;
                self.current = Some(self.blocks.len());
                self.blocks.push(json!({
                    "type": "thinking",
                    "thinking": field(&block, "thinking"),
                    "signature": field(&block, "signature"),
                }));
                field_len(Some(&block), "thinking") + field_len(Some(&block), "signature")
            }
            "redacted_thinking" => {
                let block = block.cloned().unwrap_or_default();
                self.has_thinking = true;
                let bytes = field_len(Some(&block), "data");
                self.blocks.push(block);
                bytes
            }
            // The reader keeps a text block's deltas only, so does the layout.
            "text" => {
                self.current = Some(self.blocks.len());
                self.blocks.push(json!({"type": "text", "text": ""}));
                0
            }
            "tool_use" | "server_tool_use" => {
                self.blocks.push(json!({
                    "type": block_type,
                    "id": block.map(|block| field(block, "id")).unwrap_or_default(),
                }));
                0
            }
            _ => 0,
        }
    }

    /// Extend the current thinking block with a `thinking_delta` or
    /// `signature_delta`; returns the bytes added.
    pub fn extend(&mut self, delta_type: &str, delta: &Value) -> usize {
        let key = match delta_type {
            "thinking_delta" => "thinking",
            "signature_delta" => "signature",
            _ => return 0,
        };
        let Some(text) = delta.get(key).and_then(Value::as_str) else {
            return 0;
        };
        let Some(block) = self.current.and_then(|index| self.blocks.get_mut(index)) else {
            return 0;
        };
        if block["type"] != "thinking" {
            return 0;
        }
        if let Some(Value::String(old)) = block.get_mut(key) {
            old.push_str(text);
        }
        text.len()
    }

    /// Extend the current text block with a `text_delta` the reader already
    /// charged.
    pub fn extend_text(&mut self, text: &str) {
        if let Some(block) = self.current.and_then(|index| self.blocks.get_mut(index))
            && block["type"] == "text"
            && let Some(Value::String(old)) = block.get_mut("text")
        {
            old.push_str(text);
        }
    }

    /// Record a `content_block_stop`.
    pub fn stop(&mut self) {
        self.current = None;
    }

    /// The blocks, when the response held thinking; `None` otherwise, so a
    /// response without thinking is stored and sent exactly as before.
    pub fn into_blocks(self) -> Option<Vec<Value>> {
        self.has_thinking.then_some(self.blocks)
    }

    /// The layout of a non-streamed response's `content` array.
    pub fn from_content(content: &[Value]) -> Option<Vec<Value>> {
        let mut layout = Self::default();
        for block in content {
            match block.get("type").and_then(Value::as_str) {
                Some("thinking" | "redacted_thinking") => {
                    layout.has_thinking = true;
                    layout.blocks.push(block.clone());
                }
                Some("text") => layout
                    .blocks
                    .push(json!({"type": "text", "text": field(block, "text")})),
                Some(kind @ ("tool_use" | "server_tool_use")) => layout
                    .blocks
                    .push(json!({"type": kind, "id": field(block, "id")})),
                _ => {}
            }
        }
        layout.into_blocks()
    }
}

/// Whether `details` is an Anthropic content layout: it holds a thinking block.
/// Chat Completions reasoning details (`reasoning.text`, ...) never do.
pub fn is_content_layout(details: &[Value]) -> bool {
    details.iter().any(|block| {
        matches!(
            block.get("type").and_then(Value::as_str),
            Some("thinking" | "redacted_thinking")
        )
    })
}

/// The readable thinking text of a layout, for the transcript's thinking row;
/// `None` when the API returned none (an omitted display or redacted blocks).
pub fn thinking_text(layout: Option<&[Value]>) -> Option<String> {
    let text = layout?
        .iter()
        .filter(|block| block["type"] == "thinking")
        .filter_map(|block| block["thinking"].as_str())
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    (!text.is_empty()).then_some(text)
}

/// One block of a replayed assistant turn.
pub enum ReplayedBlock<'a> {
    /// A thinking or redacted thinking block, sent back unchanged.
    Thinking(&'a Value),
    /// A text block.
    Text(&'a str),
    /// The message's own tool call at this place.
    Call(&'a ToolCall),
}

/// `msg`'s content blocks in the order the model produced them, thinking
/// included, or `None` when it carries no layout or the layout no longer
/// matches it: its text blocks must spell the message text, and its markers
/// must name each of the message's tool calls exactly once.
pub fn replayed_blocks(msg: &ChatMessage) -> Option<Vec<ReplayedBlock<'_>>> {
    let layout = msg.reasoning_details.as_deref()?;
    if !is_content_layout(layout) {
        return None;
    }
    let mut blocks = Vec::with_capacity(layout.len());
    let mut text = String::new();
    let mut seen = std::collections::HashSet::new();
    for block in layout {
        match block.get("type").and_then(Value::as_str) {
            Some("thinking" | "redacted_thinking") => blocks.push(ReplayedBlock::Thinking(block)),
            Some("text") => {
                let part = block.get("text").and_then(Value::as_str)?;
                text.push_str(part);
                blocks.push(ReplayedBlock::Text(part));
            }
            Some("tool_use" | "server_tool_use") => {
                let id = block.get("id").and_then(Value::as_str)?;
                let call = msg.tool_calls.iter().find(|call| call.id == id)?;
                if !seen.insert(id) {
                    return None;
                }
                blocks.push(ReplayedBlock::Call(call));
            }
            _ => return None,
        }
    }
    (text == msg.content && seen.len() == msg.tool_calls.len()).then_some(blocks)
}

/// `thinking: {type: adaptive}`, with the drop-instead-of-refuse binding
/// control when the request replays thinking (`binding`).
pub fn binding_thinking_config(binding: bool) -> Value {
    if binding {
        json!({
            "type": "adaptive",
            "block_binding": {"prefix_mismatch_behavior": "drop_block"},
        })
    } else {
        json!({"type": "adaptive"})
    }
}

/// Whether a built Messages body carries `thinking.block_binding`, which needs
/// [`THINKING_BINDING_BETA`] (a header on the direct API, `anthropic_beta` in a
/// Bedrock body).
pub fn uses_thinking_binding(body: &Value) -> bool {
    body.pointer("/thinking/block_binding").is_some()
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::providers::anthropic::{
        MessagesWire, bedrock_body, build_request_body_with, convert_tool_calls,
        parse_chat_response,
    };
    use crate::types::{ChatRequest, ChatResponse, MessageRole};
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    const SIGNATURE: &str = "EqQBCgIYAhIM1gbcDa9GJwZA2b3hGgxBdjrkzLoky3dl1pkiMOYds";
    const REDACTED: &str = "EmwKAhgBEgy3va3pzix/LafPsn4aDFIT2Xlxh0L5L8rLVyIwxtE3rAFBa8cr3qpP";

    /// A recorded-shape Messages stream of one interleaved tool step: a
    /// summarized thinking block (two deltas, then its signature), progress
    /// text, a tool call, a redacted thinking block and a second tool call.
    fn interleaved_stream_events() -> Vec<Value> {
        vec![
            json!({"type": "message_start", "message": {"usage": {"input_tokens": 40}}}),
            json!({"type": "content_block_start", "index": 0,
                "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "thinking_delta", "thinking": "Read the config "}}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "thinking_delta", "thinking": "before editing."}}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "signature_delta", "signature": SIGNATURE}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "content_block_start", "index": 1,
                "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 1,
                "delta": {"type": "text_delta", "text": "Checking the "}}),
            json!({"type": "content_block_delta", "index": 1,
                "delta": {"type": "text_delta", "text": "config."}}),
            json!({"type": "content_block_stop", "index": 1}),
            json!({"type": "content_block_start", "index": 2,
                "content_block": {"type": "tool_use", "id": "toolu_01", "name": "read", "input": {}}}),
            json!({"type": "content_block_delta", "index": 2,
                "delta": {"type": "input_json_delta", "partial_json": "{\"path\":\"a.toml\"}"}}),
            json!({"type": "content_block_stop", "index": 2}),
            json!({"type": "content_block_start", "index": 3,
                "content_block": {"type": "redacted_thinking", "data": REDACTED}}),
            json!({"type": "content_block_stop", "index": 3}),
            json!({"type": "content_block_start", "index": 4,
                "content_block": {"type": "tool_use", "id": "toolu_02", "name": "read", "input": {}}}),
            json!({"type": "content_block_delta", "index": 4,
                "delta": {"type": "input_json_delta", "partial_json": "{\"path\":\"b.toml\"}"}}),
            json!({"type": "content_block_stop", "index": 4}),
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"},
                "usage": {"output_tokens": 90}}),
            json!({"type": "message_stop"}),
        ]
    }

    /// The same response as one non-streamed Messages body.
    fn interleaved_message_body() -> Value {
        json!({
            "content": [
                {"type": "thinking", "thinking": "Read the config before editing.",
                    "signature": SIGNATURE},
                {"type": "text", "text": "Checking the config."},
                {"type": "tool_use", "id": "toolu_01", "name": "read",
                    "input": {"path": "a.toml"}},
                {"type": "redacted_thinking", "data": REDACTED},
                {"type": "tool_use", "id": "toolu_02", "name": "read",
                    "input": {"path": "b.toml"}},
            ],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 40, "output_tokens": 90},
        })
    }

    fn expected_layout() -> Vec<Value> {
        vec![
            json!({"type": "thinking", "thinking": "Read the config before editing.",
                "signature": SIGNATURE}),
            json!({"type": "text", "text": "Checking the config."}),
            json!({"type": "tool_use", "id": "toolu_01"}),
            json!({"type": "redacted_thinking", "data": REDACTED}),
            json!({"type": "tool_use", "id": "toolu_02"}),
        ]
    }

    /// The assistant content the next request must carry for that step.
    fn expected_replayed_content() -> Value {
        json!([
            {"type": "thinking", "thinking": "Read the config before editing.",
                "signature": SIGNATURE},
            {"type": "text", "text": "Checking the config."},
            {"type": "tool_use", "id": "toolu_01", "name": "read",
                "input": {"path": "a.toml"}},
            {"type": "redacted_thinking", "data": REDACTED},
            {"type": "tool_use", "id": "toolu_02", "name": "read",
                "input": {"path": "b.toml"}},
        ])
    }

    fn sse(events: &[Value]) -> impl futures::Stream<Item = Result<Vec<u8>, std::io::Error>> {
        let mut out = String::new();
        for event in events {
            let kind = event["type"].as_str().unwrap_or_default();
            out.push_str(&format!("event: {kind}\ndata: {event}\n\n"));
        }
        futures::stream::iter(vec![Ok(out.into_bytes())])
    }

    async fn streamed(events: &[Value]) -> ChatResponse {
        let (tx, _rx) = mpsc::channel(64);
        let (content, calls, usage, stop_reason, layout) =
            crate::sse::read_anthropic_sse_stream(sse(events), &tx, &CancellationToken::new())
                .await
                .unwrap();
        ChatResponse {
            content,
            tool_calls: convert_tool_calls(calls),
            usage,
            reasoning_content: thinking_text(layout.as_deref()),
            reasoning_details: layout,
            stop_reason,
        }
    }

    /// The history the loop keeps after that step: the task, the assistant
    /// step (as `agent_loop` stores it) and both tool results.
    fn history_after(response: &ChatResponse) -> Vec<ChatMessage> {
        vec![
            ChatMessage::system("launch instructions"),
            ChatMessage::user("update the configs"),
            ChatMessage {
                role: MessageRole::Assistant,
                content: response.content.clone(),
                tool_call_id: None,
                is_error: false,
                tool_calls: response.tool_calls.clone(),
                reasoning: response.reasoning_content.clone(),
                reasoning_details: response.reasoning_details.clone(),
            },
            ChatMessage::tool_result("toolu_01", "a = 1"),
            ChatMessage::tool_result("toolu_02", "b = 2"),
        ]
    }

    fn request(model: &str, effort: Option<&str>, messages: Vec<ChatMessage>) -> ChatRequest {
        ChatRequest {
            messages,
            model: model.into(),
            temperature: None,
            max_tokens: Some(4096),
            tools: Vec::new(),
            stream: true,
            reasoning_effort: effort.map(str::to_owned),
            context_editing: false,
            tool_choice_none: false,
            reasoning_max_tokens: None,
            provider_order: None,
            cache: Default::default(),
        }
    }

    fn wire(adaptive_thinking: bool, replay_thinking: bool) -> MessagesWire {
        MessagesWire {
            context_editing_active: false,
            adaptive_thinking,
            replay_thinking,
        }
    }

    #[tokio::test]
    async fn a_stream_keeps_thinking_signatures_and_redacted_blocks_in_order() {
        let response = streamed(&interleaved_stream_events()).await;
        assert_eq!(response.content, "Checking the config.");
        assert_eq!(response.reasoning_details, Some(expected_layout()));
        assert_eq!(
            response.reasoning_content.as_deref(),
            Some("Read the config before editing.")
        );
        let ids: Vec<&str> = response.tool_calls.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["toolu_01", "toolu_02"]);
    }

    #[test]
    fn a_non_streamed_response_keeps_the_same_layout() {
        let response = parse_chat_response(&interleaved_message_body());
        assert_eq!(response.reasoning_details, Some(expected_layout()));
        assert_eq!(
            response.reasoning_content.as_deref(),
            Some("Read the config before editing.")
        );
    }

    /// A response with no thinking stores no layout, so its turn is sent
    /// exactly as before; an omitted display (empty thinking text) still keeps
    /// the signed block.
    #[tokio::test]
    async fn only_a_response_with_thinking_keeps_a_layout() {
        let plain: Vec<Value> = interleaved_stream_events()
            .into_iter()
            .filter(|event| !matches!(event["index"].as_u64(), Some(0 | 3)))
            .collect();
        let response = streamed(&plain).await;
        assert_eq!(response.reasoning_details, None);
        assert_eq!(response.reasoning_content, None);

        let omitted: Vec<Value> = interleaved_stream_events()
            .into_iter()
            .filter(|event| event["delta"]["type"] != "thinking_delta")
            .collect();
        let response = streamed(&omitted).await;
        let layout = response.reasoning_details.expect("signed blocks kept");
        assert_eq!(
            layout[0],
            json!({"type": "thinking", "thinking": "", "signature": SIGNATURE})
        );
        assert_eq!(response.reasoning_content, None);
    }

    /// The next request of the chain carries the step back exactly: thinking
    /// unchanged and in place, the tool calls in their positions, and the
    /// drop-instead-of-refuse binding control (with and without an effort).
    #[tokio::test]
    async fn the_next_request_replays_the_step_with_its_thinking_in_place() {
        for response in [
            streamed(&interleaved_stream_events()).await,
            parse_chat_response(&interleaved_message_body()),
        ] {
            for effort in [Some("high"), None] {
                let body = build_request_body_with(
                    &request("claude-opus-5-5", effort, history_after(&response)),
                    &wire(true, true),
                );
                assert_eq!(body["messages"][1]["role"], "assistant");
                assert_eq!(body["messages"][1]["content"], expected_replayed_content());
                assert_eq!(
                    body["thinking"],
                    json!({"type": "adaptive",
                        "block_binding": {"prefix_mismatch_behavior": "drop_block"}}),
                    "{effort:?}"
                );
                assert!(uses_thinking_binding(&body));
                let bedrock = bedrock_body(body);
                assert_eq!(bedrock["anthropic_beta"], json!([THINKING_BINDING_BETA]));
            }
        }
    }

    /// A thinking-budget model takes its blocks back too, under its own
    /// `thinking` shape (the binding control is adaptive-only).
    #[tokio::test]
    async fn a_budget_model_replays_thinking_without_the_binding_control() {
        let response = streamed(&interleaved_stream_events()).await;
        let body = build_request_body_with(
            &request("claude-haiku-4-5", Some("high"), history_after(&response)),
            &wire(false, true),
        );
        assert_eq!(body["messages"][1]["content"], expected_replayed_content());
        assert_eq!(
            body["thinking"],
            json!({"type": "enabled", "budget_tokens": 8192})
        );
        assert!(bedrock_body(body).get("anthropic_beta").is_none());
    }

    /// A layout that no longer matches its message, a route that does not
    /// replay, and a request with no thinking to replay all go out as text and
    /// calls alone, with no binding control.
    #[tokio::test]
    async fn a_stale_or_unreplayed_layout_sends_no_thinking() {
        let response = streamed(&interleaved_stream_events()).await;
        let without_thinking = json!([
            {"type": "text", "text": "Checking the config."},
            {"type": "tool_use", "id": "toolu_01", "name": "read",
                "input": {"path": "a.toml"}},
            {"type": "tool_use", "id": "toolu_02", "name": "read",
                "input": {"path": "b.toml"}},
        ]);

        let mut edited = history_after(&response);
        edited[2].content = "Checking the configs.".into();
        let mut dropped_call = history_after(&response);
        dropped_call[2].tool_calls.pop();
        dropped_call.pop();
        for (label, history, replay) in [
            ("edited text", edited, true),
            ("not replayed", history_after(&response), false),
        ] {
            let body = build_request_body_with(
                &request("claude-opus-5-5", Some("high"), history.clone()),
                &wire(true, replay),
            );
            let content = &body["messages"][1]["content"];
            assert!(
                content.as_array().unwrap().iter().all(
                    |block| block["type"] != "thinking" && block["type"] != "redacted_thinking"
                ),
                "{label}: {content}"
            );
            assert_eq!(body["thinking"], json!({"type": "adaptive"}), "{label}");
            assert!(!uses_thinking_binding(&body), "{label}");
        }
        let body = build_request_body_with(
            &request("claude-opus-5-5", Some("high"), dropped_call),
            &wire(true, true),
        );
        assert!(!uses_thinking_binding(&body));
        let body = build_request_body_with(
            &request("claude-opus-5-5", None, history_after(&response)),
            &wire(true, false),
        );
        assert_eq!(body["messages"][1]["content"], without_thinking);
        assert!(body.get("thinking").is_none());
    }

    /// A compaction rewrites history, so every kept turn's thinking is
    /// dropped: the compacted request replays none and needs no control.
    #[tokio::test]
    async fn a_compaction_strips_thinking_from_every_kept_turn() {
        let response = streamed(&interleaved_stream_events()).await;
        let mut history = history_after(&response);
        history.extend(history_after(&response).into_iter().skip(1));
        crate::compaction::compact_in_place(
            &mut history,
            5,
            Some(ChatMessage::system("[Conversation summary: s]")),
        );
        assert!(history.iter().all(|m| m.reasoning_details.is_none()));
        let body = build_request_body_with(
            &request("claude-opus-5-5", Some("high"), history),
            &wire(true, true),
        );
        assert!(!body.to_string().contains(SIGNATURE));
        assert!(!body.to_string().contains(REDACTED));
        assert!(!uses_thinking_binding(&body));

        let mut cut = history_after(&response);
        cut[3].content = "x".repeat(10_000);
        assert_eq!(
            crate::compaction::shrink_oversized_tool_results(&mut cut, 100),
            1
        );
        assert!(cut[2].reasoning_details.is_none());
    }

    /// Only a final answer's layout is stored, never the tool steps' before
    /// it, so a resumed session replays no Messages thinking; Chat
    /// Completions reasoning details still come back.
    #[test]
    fn a_resumed_history_replays_no_messages_thinking() {
        use rsi_common::types::{ConversationEvent, EventType, Role};
        let row =
            |sequence: i32, role: Role, content: &str, metadata: Option<Value>| ConversationEvent {
                id: i64::from(sequence),
                session_id: uuid::Uuid::nil(),
                sequence,
                event_type: EventType::Message,
                role: Some(role),
                created_at: chrono::Utc::now(),
                content: content.into(),
                tool_name: None,
                tool_input: None,
                offload_id: None,
                tool_use_id: None,
                metadata: metadata.map(Box::new),
            };
        let chat_details = json!([{"type": "reasoning.text", "text": "t", "index": 0}]);
        let history = crate::history::rebuild_history(&[
            row(1, Role::User, "task", None),
            row(
                2,
                Role::Assistant,
                "Checking the config.",
                Some(json!({"reasoning_details": [expected_layout()[0], expected_layout()[1]]})),
            ),
            row(3, Role::User, "next", None),
            row(
                4,
                Role::Assistant,
                "done",
                Some(json!({"reasoning_details": chat_details})),
            ),
        ]);
        assert_eq!(history[1].reasoning_details, None);
        assert_eq!(
            history[3].reasoning_details,
            chat_details.as_array().cloned()
        );
    }

    /// A Messages layout is never sent to a Chat Completions route.
    #[tokio::test]
    async fn a_chat_completions_route_never_receives_a_messages_layout() {
        let response = streamed(&interleaved_stream_events()).await;
        let mut history = history_after(&response);
        history.truncate(3);
        let body = crate::providers::openai_api::build_request_body(
            &request("deepseek/deepseek-v4", None, history),
            &crate::providers::openai_api::ChatCompletionsWire {
                merge_system_into_user: false,
                native_tools: true,
                max_tokens_field: "max_tokens",
                tool_choice_none: false,
                disable_streaming: false,
                openrouter_reasoning: true,
                replay_reasoning: true,
                reasoning_effort_wire: &|_| None,
            },
        );
        let assistant = &body["messages"][2];
        assert!(assistant.get("reasoning_details").is_none(), "{assistant}");
        assert_eq!(assistant["reasoning"], "Read the config before editing.");
    }
}
