//! #7473: decode `agy --output-format stream-json` (agy 1.5.x) into RSI stream
//! events, shared by the direct reader and the detached turn spool.
//!
//! agy writes one JSON object per line keyed by `event`: `init` (carries the
//! conversation id), `step_update` (user input, agent responses with
//! `text_delta`, tool steps with `tool_info`) and one final `result`
//! (`status`, `response`, `usage`). The conversation id comes from the
//! stream, never from agy's `last_conversations.json`.
use crate::claude::StreamEvent;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// A turn that exits with `status: SUCCESS` and no response text (agy's
/// reported soft-denial failure mode) is a failure, never success.
pub const AGY_EMPTY_RESULT: &str = "agy_empty_result";
/// The stream ended with no `result` event (an unknown flag, a crash, or an
/// input agy ignored).
pub const AGY_NO_RESULT: &str = "agy_no_result";
/// agy reported a non-SUCCESS result.
pub const AGY_TURN_FAILED: &str = "agy_turn_failed";
/// #8786: agy refused the `--model`/`--effort` pair; the same launch always fails, so it is never retried.
pub const AGY_INVALID_MODEL_SELECTION: &str = "agy_invalid_model_selection";

/// One stdout line as a raw event: `event_type` is agy's `event` value and
/// `data` the whole object. A line that is not an agy JSON event becomes a
/// `parse_error`, as for the other CLI adapters.
pub(crate) fn raw_event(line: &str) -> StreamEvent {
    match serde_json::from_str::<Value>(line) {
        Ok(value) => match value.get("event").and_then(Value::as_str) {
            Some(event) => StreamEvent {
                event_type: event.to_string(),
                data: value,
            },
            None => parse_error("agy stream line has no `event` field", line),
        },
        Err(error) => parse_error(&error.to_string(), line),
    }
}

fn parse_error(error: &str, line: &str) -> StreamEvent {
    StreamEvent {
        event_type: "parse_error".into(),
        data: json!({"error": error, "raw_line": line}),
    }
}

/// Per-turn decoding state. Replaying the consumed prefix of a spool through
/// [`AgyStreamDecoder::decode`] rebuilds it after adoption.
#[derive(Default)]
pub(crate) struct AgyStreamDecoder {
    conversation_id: Option<String>,
    /// Text deltas of agent-response steps that have not reached a final state.
    pending_text: BTreeMap<i64, String>,
    /// Tool steps whose `tool_use` was already emitted.
    tools_started: BTreeSet<i64>,
    emitted_text: bool,
    finished: bool,
    /// This turn's usage, summed over its steps: `result.usage` and
    /// `duration_seconds` cover the whole conversation on a resumed turn.
    usage: [Option<u64>; 4],
    // #8844: the summed usage is billing, not occupancy; the last call's prompt is.
    context_input: u64,
    duration_seconds: f64,
}

impl AgyStreamDecoder {
    /// Decode one raw event (see [`raw_event`]); a provider-neutral event such
    /// as `parse_error` or a terminal `process_error` passes through.
    pub(crate) fn decode(&mut self, event: StreamEvent) -> Vec<StreamEvent> {
        let data = &event.data;
        match event.event_type.as_str() {
            "init" => {
                let id = data.get("conversation_id").and_then(Value::as_str);
                if let Some(id) = id.filter(|id| !id.is_empty()) {
                    self.conversation_id = Some(id.to_string());
                }
                vec![StreamEvent {
                    event_type: "system".into(),
                    data: json!({
                        "subtype": "init",
                        "session_id": self.conversation_id,
                        "model": data.pointer("/init/model"),
                        "provider_event_type": "init",
                    }),
                }]
            }
            "step_update" => data
                .get("step_update")
                .map(|step| self.step(step))
                .unwrap_or_default(),
            "result" => {
                let result = data.get("result").cloned().unwrap_or_else(|| json!({}));
                vec![self.result(&result)]
            }
            "parse_error" | "process_error" | "turn_spool_checkpoint" => vec![event],
            _ => Vec::new(),
        }
    }

    /// The stream ended: a turn with no `result` is a typed failure.
    pub(crate) fn finish(&mut self) -> Option<StreamEvent> {
        if self.finished {
            return None;
        }
        self.finished = true;
        Some(self.failure(
            AGY_NO_RESULT,
            "agy exited without a result event".to_string(),
        ))
    }

    fn step(&mut self, step: &Value) -> Vec<StreamEvent> {
        let index = step.get("step_index").and_then(Value::as_i64).unwrap_or(-1);
        let state = step
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let active = state == "ACTIVE";
        if let Some(usage) = step.get("usage") {
            let keys = [
                "input_tokens",
                "output_tokens",
                "thinking_tokens",
                "cache_read_tokens",
            ];
            for (total, key) in self.usage.iter_mut().zip(keys) {
                if let Some(value) = usage.get(key).and_then(Value::as_u64) {
                    *total = Some(total.unwrap_or(0).saturating_add(value));
                }
            }
            let [input, cache_read] = ["input_tokens", "cache_read_tokens"]
                .map(|key| usage.get(key).and_then(Value::as_u64).unwrap_or(0));
            if input + cache_read > 0 {
                self.context_input = input + cache_read;
            }
        }
        if !active {
            let seconds = step.get("duration_seconds").and_then(Value::as_f64);
            self.duration_seconds += seconds.unwrap_or(0.0);
        }
        match step.get("step_type").and_then(Value::as_str) {
            Some("agent_response") => {
                let delta = step.get("text_delta").and_then(Value::as_str);
                let mut text = self.pending_text.remove(&index).unwrap_or_default();
                text.push_str(delta.unwrap_or_default());
                if active {
                    self.pending_text.insert(index, text);
                    return Vec::new();
                }
                self.assistant(text).into_iter().collect()
            }
            Some("tool") => {
                let info = step.get("tool_info").cloned().unwrap_or_else(|| json!({}));
                let name = step
                    .get("tool_name")
                    .or_else(|| info.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("tool");
                let id = format!("agy-step-{index}");
                let mut events = Vec::new();
                if self.tools_started.insert(index) {
                    events.push(StreamEvent {
                        event_type: "tool_use".into(),
                        data: json!({
                            "session_id": self.conversation_id,
                            "id": id,
                            "name": name,
                            "input": info.get("parameters").cloned().unwrap_or_else(|| json!({})),
                            "provider_event_type": "step_update",
                        }),
                    });
                }
                if !active {
                    let content = info.get("output").or_else(|| info.get("error"));
                    events.push(StreamEvent {
                        event_type: "tool_result".into(),
                        data: json!({
                            "session_id": self.conversation_id,
                            "tool_use_id": id,
                            "content": content.and_then(Value::as_str).unwrap_or_default(),
                            "is_error": state != "DONE",
                            "provider_event_type": "step_update",
                        }),
                    });
                }
                events
            }
            _ => Vec::new(),
        }
    }

    fn assistant(&mut self, text: String) -> Option<StreamEvent> {
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        self.emitted_text = true;
        Some(StreamEvent {
            event_type: "assistant".into(),
            data: json!({
                "session_id": self.conversation_id,
                "message": {"role": "assistant", "content": [{"type": "text", "text": text}]},
                "provider_event_type": "step_update",
            }),
        })
    }

    fn result(&mut self, result: &Value) -> StreamEvent {
        self.finished = true;
        if let Some(id) = result
            .get("conversation_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            self.conversation_id = Some(id.to_string());
        }
        let status = result.get("status").and_then(Value::as_str).unwrap_or("");
        let response = result.get("response").and_then(Value::as_str).unwrap_or("");
        if status != "SUCCESS" {
            let error = result
                .get("error")
                .and_then(Value::as_str)
                .filter(|error| !error.is_empty())
                .map_or_else(|| format!("agy result status {status:?}"), str::to_string);
            let class = if error.starts_with("invalid model selection") {
                AGY_INVALID_MODEL_SELECTION
            } else {
                AGY_TURN_FAILED
            };
            return self.failure(class, error);
        }
        if response.trim().is_empty() && !self.emitted_text {
            return self.failure(
                AGY_EMPTY_RESULT,
                "agy reported SUCCESS with an empty response".to_string(),
            );
        }
        let [input, output, thinking, cache_read] = self.usage;
        let mut event = StreamEvent {
            event_type: "result".into(),
            data: json!({
                "session_id": self.conversation_id,
                "subtype": "turn_completed",
                "result": response,
                "duration_ms": (self.duration_seconds * 1000.0) as u64,
                "num_turns": 1,
                "usage": {
                    "input_tokens": input,
                    "output_tokens": output.map(|value| value.saturating_add(thinking.unwrap_or(0))),
                    "cache_read_input_tokens": cache_read,
                },
                "provider_event_type": "result",
            }),
        };
        if self.context_input > 0 {
            event.data["usage"]["context_input_tokens"] = self.context_input.into();
        }
        event
    }

    fn failure(&self, class: &str, error: String) -> StreamEvent {
        StreamEvent {
            event_type: "process_error".into(),
            data: json!({
                "session_id": self.conversation_id,
                "error": error,
                "source": "agy_event",
                "provider_event_type": "result",
                "terminal": true,
                "error_class": class,
            }),
        }
    }
}

#[cfg(test)]
mod tests;
