//! #7289: the model's reasoning items on the `OpenAI` Responses route.
//!
//! The Responses guide asks a stateless tool loop to pass a turn's `reasoning`
//! output items back unchanged, in their original order among the turn's
//! messages and function calls; a dropped item makes the model re-plan the
//! step. Bedrock's endpoint keeps a response by default (`store` true) and the
//! items carry `encrypted_content` by default, so an item goes back exactly as
//! the API returned it. The reader keeps a turn's output items in order
//! ([`OutputLayout`]) in `ChatMessage::reasoning_details`; the request builder
//! replays them ([`replayed_items`]). The same shape as the Messages route's
//! thinking blocks (#7281, `anthropic_thinking`).
//!
//! The layout holds each reasoning item verbatim and each message item's text;
//! a call is a marker (`{"type": "function_call", "call_id": ...}`,
//! `custom_tool_call` and `tool_search_call` likewise,
//! `{"type": "web_search_call", "id": ...}`) for
//! the message's own `ToolCall`, so its arguments are stored once. A layout
//! that no longer matches its message (its text or calls changed) is not
//! replayed: the message goes out as text and calls alone, never with
//! reasoning placed against content it was not produced with. A history edit
//! (compaction, a cut tool result) strips the layouts like the Messages one
//! (`compaction::strip_replayed_thinking`).

use crate::types::{ChatMessage, ToolCall};
use serde_json::{Value, json};

/// One Responses turn's output items in order.
#[derive(Debug, Default)]
pub struct OutputLayout {
    items: Vec<Value>,
    has_reasoning: bool,
}

fn str_field<'a>(value: &'a Value, name: &str) -> &'a str {
    value.get(name).and_then(Value::as_str).unwrap_or_default()
}

/// The `text` of each part of a reasoning item's `summary` or `content` list.
fn part_texts<'a>(item: &'a Value, list: &str) -> impl Iterator<Item = &'a str> {
    item.get(list)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|part| part.get("text").and_then(Value::as_str))
}

impl OutputLayout {
    /// Record one output item. Returns the bytes a reasoning item holds, for
    /// the stream budget, or `None` for any other item (the reader already
    /// charges a message's text deltas and each call).
    pub fn push(&mut self, item: &Value) -> Option<usize> {
        match item.get("type").and_then(Value::as_str) {
            Some("reasoning") => {
                self.has_reasoning = true;
                self.items.push(item.clone());
                Some(
                    str_field(item, "encrypted_content").len()
                        + part_texts(item, "summary").map(str::len).sum::<usize>()
                        + part_texts(item, "content").map(str::len).sum::<usize>(),
                )
            }
            Some("message") => {
                let text: String = item
                    .get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect();
                self.items.push(json!({"type": "message", "text": text}));
                None
            }
            // #7537: a client-executed `tool_search_call` is a call by `call_id` too.
            Some("tool_search_call") => {
                if let Some(call_id) = item.get("call_id").and_then(Value::as_str) {
                    self.items
                        .push(json!({"type": "tool_search_call", "call_id": call_id}));
                }
                None
            }
            Some(kind @ ("function_call" | "custom_tool_call")) => {
                if item.get("name").and_then(Value::as_str).is_some() {
                    self.items
                        .push(json!({"type": kind, "call_id": str_field(item, "call_id")}));
                }
                None
            }
            Some("web_search_call") => {
                if let Some(id) = item.get("id").and_then(Value::as_str) {
                    self.items
                        .push(json!({"type": "web_search_call", "id": id}));
                }
                None
            }
            _ => None,
        }
    }

    /// The items, when the turn held reasoning; `None` otherwise, so a turn
    /// without reasoning is stored and sent exactly as before.
    pub fn into_items(self) -> Option<Vec<Value>> {
        self.has_reasoning.then_some(self.items)
    }

    /// The layout of a completed response's `output` array.
    pub fn from_output(output: &[Value]) -> Option<Vec<Value>> {
        let mut layout = Self::default();
        for item in output {
            layout.push(item);
        }
        layout.into_items()
    }
}

/// Whether `details` is a Responses output layout: it holds a `reasoning`
/// item. Chat Completions details (`reasoning.text`, ...) and a Messages
/// layout (`thinking`, ...) never do.
pub fn is_output_layout(details: &[Value]) -> bool {
    details
        .iter()
        .any(|item| item.get("type").and_then(Value::as_str) == Some("reasoning"))
}

/// The readable reasoning of a layout (each item's summary, or its reasoning
/// text when it has no summary), for the transcript's thinking row.
pub fn reasoning_text(layout: Option<&[Value]>) -> Option<String> {
    let mut parts = Vec::new();
    for item in layout?.iter().filter(|item| item["type"] == "reasoning") {
        let summary: Vec<&str> = part_texts(item, "summary").collect();
        if summary.is_empty() {
            parts.extend(part_texts(item, "content"));
        } else {
            parts.extend(summary);
        }
    }
    let text = parts
        .into_iter()
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    (!text.is_empty()).then_some(text)
}

/// One item of a replayed assistant turn.
pub enum ReplayedItem<'a> {
    /// A reasoning item, sent back unchanged.
    Reasoning(&'a Value),
    /// A message item's text.
    Text(&'a str),
    /// The message's own tool call at this place.
    Call(&'a ToolCall),
}

/// `msg`'s output items in the order the model produced them, reasoning
/// included, or `None` when it carries no Responses layout or the layout no
/// longer matches it: its message texts must spell the message text, and its
/// markers must name each of the message's tool calls exactly once.
pub fn replayed_items(msg: &ChatMessage) -> Option<Vec<ReplayedItem<'_>>> {
    let layout = msg.reasoning_details.as_deref()?;
    if !is_output_layout(layout) {
        return None;
    }
    let mut items = Vec::with_capacity(layout.len());
    let mut text = String::new();
    let mut seen = std::collections::HashSet::new();
    for item in layout {
        let id_field = match item.get("type").and_then(Value::as_str) {
            Some("reasoning") => {
                items.push(ReplayedItem::Reasoning(item));
                continue;
            }
            Some("message") => {
                let part = item.get("text").and_then(Value::as_str)?;
                text.push_str(part);
                items.push(ReplayedItem::Text(part));
                continue;
            }
            Some("function_call" | "custom_tool_call" | "tool_search_call") => "call_id",
            Some("web_search_call") => "id",
            _ => return None,
        };
        let id = item.get(id_field).and_then(Value::as_str)?;
        let call = msg.tool_calls.iter().find(|call| call.id == id)?;
        if !seen.insert(id) {
            return None;
        }
        items.push(ReplayedItem::Call(call));
    }
    (text == msg.content && seen.len() == msg.tool_calls.len()).then_some(items)
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::providers::openai_responses::{
        completed_response, read_response_stream, request_body,
    };
    use crate::types::{ChatRequest, ChatResponse, MessageRole};
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    const ENCRYPTED: &str = "gAAAAABpYm9vdC1yZWFzb25pbmctb25lLWVuY3J5cHRlZA==";
    const ENCRYPTED_2: &str = "gAAAAABpYm9vdC1yZWFzb25pbmctdHdvLWVuY3J5cHRlZA==";

    /// A recorded-shape Responses turn of one interleaved tool step: a
    /// summarized reasoning item, progress text, a call, a second reasoning
    /// item with no summary and a second call.
    fn interleaved_output() -> Vec<Value> {
        vec![
            json!({"type": "reasoning", "id": "rs_01", "encrypted_content": ENCRYPTED,
                "summary": [{"type": "summary_text", "text": "Read the config before editing."}]}),
            json!({"type": "message", "id": "msg_01", "role": "assistant", "status": "completed",
                "content": [{"type": "output_text", "text": "Checking the config.",
                    "annotations": []}]}),
            json!({"type": "function_call", "id": "fc_01", "call_id": "call_01", "name": "read",
                "arguments": "{\"path\":\"a.toml\"}", "status": "completed"}),
            json!({"type": "reasoning", "id": "rs_02", "encrypted_content": ENCRYPTED_2,
                "summary": []}),
            json!({"type": "function_call", "id": "fc_02", "call_id": "call_02", "name": "read",
                "arguments": "{\"path\":\"b.toml\"}", "status": "completed"}),
        ]
    }

    fn completed_body(output: Vec<Value>) -> Value {
        json!({"status": "completed", "output": output,
            "usage": {"input_tokens": 40, "output_tokens": 90}})
    }

    /// The SSE stream of that turn; `completed_output` is what the closing
    /// `response.completed` repeats (the full output, or nothing).
    fn stream_text(completed_output: Vec<Value>) -> String {
        let mut events = vec![
            json!({"type": "response.output_item.added", "output_index": 0,
                "item": {"type": "reasoning", "id": "rs_01", "summary": []}}),
            json!({"type": "response.reasoning_summary_text.delta", "item_id": "rs_01",
                "output_index": 0, "delta": "Read the config "}),
        ];
        for (index, item) in interleaved_output().into_iter().enumerate() {
            if item["type"] == "message" {
                for delta in ["Checking the ", "config."] {
                    events.push(json!({"type": "response.output_text.delta",
                        "output_index": index, "delta": delta}));
                }
            }
            events.push(json!({"type": "response.output_item.done",
                "output_index": index, "item": item}));
        }
        events.push(json!({"type": "response.completed",
            "response": completed_body(completed_output)}));
        events
            .iter()
            .map(|event| {
                format!(
                    "event: {}\ndata: {event}\n\n",
                    event["type"].as_str().unwrap()
                )
            })
            .collect()
    }

    async fn streamed(text: &str) -> ChatResponse {
        let (tx, _rx) = mpsc::channel(64);
        let bytes = futures::stream::iter(
            text.as_bytes()
                .chunks(11)
                .map(|chunk| Ok::<_, ()>(chunk.to_vec()))
                .collect::<Vec<_>>(),
        );
        read_response_stream(bytes, &tx, &CancellationToken::new())
            .await
            .unwrap()
    }

    fn expected_layout() -> Vec<Value> {
        let output = interleaved_output();
        vec![
            output[0].clone(),
            json!({"type": "message", "text": "Checking the config."}),
            json!({"type": "function_call", "call_id": "call_01"}),
            output[3].clone(),
            json!({"type": "function_call", "call_id": "call_02"}),
        ]
    }

    /// The assistant input items the next request must carry for that step.
    fn expected_replayed_input() -> Vec<Value> {
        let output = interleaved_output();
        vec![
            output[0].clone(),
            json!({"role": "assistant", "content": "Checking the config."}),
            json!({"type": "function_call", "call_id": "call_01", "name": "read",
                "arguments": "{\"path\":\"a.toml\"}"}),
            output[3].clone(),
            json!({"type": "function_call", "call_id": "call_02", "name": "read",
                "arguments": "{\"path\":\"b.toml\"}"}),
        ]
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
            ChatMessage::tool_result("call_01", "a = 1"),
            ChatMessage::tool_result("call_02", "b = 2"),
        ]
    }

    fn request(messages: Vec<ChatMessage>) -> ChatRequest {
        ChatRequest {
            messages,
            model: "global.openai.gpt-5.6-sol".into(),
            temperature: None,
            max_tokens: Some(4096),
            tools: Vec::new(),
            stream: true,
            reasoning_effort: Some("high".into()),
            context_editing: false,
            tool_choice_none: false,
            reasoning_max_tokens: None,
            provider_order: None,
            cache: Default::default(),
        }
    }

    fn assistant_input(body: &Value) -> Vec<Value> {
        // input[0] system, input[1] user; the step runs until its tool outputs.
        body["input"].as_array().unwrap()[2..]
            .iter()
            .take_while(|item| item["type"] != "function_call_output")
            .cloned()
            .collect()
    }

    async fn every_capture() -> Vec<(&'static str, ChatResponse)> {
        vec![
            (
                "stream, completed output",
                streamed(&stream_text(interleaved_output())).await,
            ),
            (
                "stream, items only",
                streamed(&stream_text(Vec::new())).await,
            ),
            (
                "non-streamed",
                completed_response(&completed_body(interleaved_output())).unwrap(),
            ),
        ]
    }

    #[tokio::test]
    async fn every_capture_keeps_reasoning_items_in_order_with_the_calls() {
        for (label, response) in every_capture().await {
            assert_eq!(response.content, "Checking the config.", "{label}");
            assert_eq!(
                response.reasoning_details,
                Some(expected_layout()),
                "{label}"
            );
            assert_eq!(
                response.reasoning_content.as_deref(),
                Some("Read the config before editing."),
                "{label}"
            );
            let ids: Vec<&str> = response.tool_calls.iter().map(|c| c.id.as_str()).collect();
            assert_eq!(ids, ["call_01", "call_02"], "{label}");
        }
    }

    /// The next request of the chain carries the step back exactly: each
    /// reasoning item unchanged (its encrypted content included) in front of
    /// the item it led to, then the tool outputs.
    #[tokio::test]
    async fn the_next_request_replays_the_step_with_its_reasoning_in_place() {
        for (label, response) in every_capture().await {
            let body = request_body(&request(history_after(&response)));
            assert_eq!(assistant_input(&body), expected_replayed_input(), "{label}");
            let input = body["input"].as_array().unwrap();
            assert_eq!(input.len(), 2 + 5 + 2, "{label}");
            assert_eq!(input[7]["call_id"], "call_01", "{label}");
            assert_eq!(input[8]["call_id"], "call_02", "{label}");
        }
    }

    /// A turn without reasoning stores no layout, so it is sent exactly as
    /// before.
    #[test]
    fn only_a_turn_with_reasoning_keeps_a_layout() {
        let plain: Vec<Value> = interleaved_output()
            .into_iter()
            .filter(|item| item["type"] != "reasoning")
            .collect();
        let response = completed_response(&completed_body(plain)).unwrap();
        assert_eq!(response.reasoning_details, None);
        assert_eq!(response.reasoning_content, None);
        let body = request_body(&request(history_after(&response)));
        assert_eq!(
            assistant_input(&body),
            vec![
                expected_replayed_input()[1].clone(),
                expected_replayed_input()[2].clone(),
                expected_replayed_input()[4].clone(),
            ]
        );
    }

    /// A layout that no longer matches its message goes out as text and
    /// calls alone, with no reasoning.
    #[test]
    fn a_stale_layout_sends_no_reasoning() {
        let response = completed_response(&completed_body(interleaved_output())).unwrap();
        let mut edited = history_after(&response);
        edited[2].content = "Checking the configs.".into();
        let mut dropped_call = history_after(&response);
        dropped_call[2].tool_calls.pop();
        dropped_call.pop();
        for (label, history) in [("edited text", edited), ("dropped call", dropped_call)] {
            let body = request_body(&request(history));
            assert!(
                assistant_input(&body)
                    .iter()
                    .all(|item| item["type"] != "reasoning"),
                "{label}: {body}"
            );
            assert!(!body.to_string().contains(ENCRYPTED), "{label}");
        }
    }

    /// A compaction or a cut tool result rewrites history, so every kept
    /// turn's reasoning is dropped.
    #[test]
    fn a_history_edit_strips_reasoning_from_every_kept_turn() {
        let response = completed_response(&completed_body(interleaved_output())).unwrap();
        let mut history = history_after(&response);
        history.extend(history_after(&response).into_iter().skip(1));
        crate::compaction::compact_in_place(
            &mut history,
            5,
            Some(ChatMessage::system("[Conversation summary: s]")),
        );
        assert!(history.iter().all(|m| m.reasoning_details.is_none()));
        let body = request_body(&request(history));
        assert!(!body.to_string().contains(ENCRYPTED));
        assert!(!body.to_string().contains(ENCRYPTED_2));

        let mut cut = history_after(&response);
        cut[3].content = "x".repeat(10_000);
        assert_eq!(
            crate::compaction::shrink_oversized_tool_results(&mut cut, 100),
            1
        );
        assert!(cut[2].reasoning_details.is_none());
    }

    /// Only a final answer's layout is stored, never the tool steps' before
    /// it, so a resumed session replays no Responses reasoning.
    #[test]
    fn a_resumed_history_replays_no_responses_reasoning() {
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
        let history = crate::history::rebuild_history(&[
            row(1, Role::User, "task", None),
            row(
                2,
                Role::Assistant,
                "Checking the config.",
                Some(json!({"reasoning_details": [expected_layout()[0], expected_layout()[1]]})),
            ),
        ]);
        assert_eq!(history[1].content, "Checking the config.");
        assert_eq!(history[1].reasoning_details, None);
    }

    /// A Responses layout is never sent to a Chat Completions or Messages
    /// route, and a Messages layout never reaches the Responses wire.
    #[test]
    fn no_other_route_receives_a_responses_layout() {
        let response = completed_response(&completed_body(interleaved_output())).unwrap();
        let history = history_after(&response);
        let chat = crate::providers::openai_api::build_request_body(
            &request(history.clone()),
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
        let assistant = &chat["messages"][2];
        assert!(assistant.get("reasoning_details").is_none(), "{assistant}");
        assert_eq!(assistant["reasoning"], "Read the config before editing.");

        let messages = crate::providers::anthropic::build_request_body_with(
            &request(history.clone()),
            &crate::providers::anthropic::MessagesWire {
                context_editing_active: false,
                adaptive_thinking: true,
                replay_thinking: true,
            },
        );
        assert!(!messages.to_string().contains(ENCRYPTED), "{messages}");

        let mut foreign = history;
        foreign[2].reasoning_details = Some(vec![
            json!({"type": "thinking", "thinking": "t", "signature": "s"}),
            json!({"type": "text", "text": "Checking the config."}),
        ]);
        let body = request_body(&request(foreign));
        assert!(!body.to_string().contains("signature"), "{body}");
    }
}
