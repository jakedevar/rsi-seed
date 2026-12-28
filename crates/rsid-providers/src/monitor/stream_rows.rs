//! Provider stream events as stored conversation rows (#9512). Moved whole
//! from `rsid::session::monitor`; `rsid` keeps the hook-ask staging, which
//! writes process-wide state, and calls this for everything else.

use crate::claude::StreamEvent;
use rsi_common::types::{ConversationEvent, EventType, Role};
use uuid::Uuid;

/// Convert a raw stream event to ConversationEvents, reporting whether the
/// event's `type` was recognized at all.
///
/// Returns a Vec because a single assistant stream event may contain both
/// thinking blocks (emitted as EventType::Thinking) and text blocks
/// (emitted as EventType::Message). Empty events are filtered out.
///
/// `None` means the converter has no arm for `stream.event_type` — the
/// caller emits the unrecognized-type diagnostic. `Some(vec![])` means the
/// type IS recognized and simply carried nothing worth persisting; that
/// case must stay silent.
/// #796: a Harness auto-compaction becomes one `Compressed` event: the
/// summary as content (empty when the middle was only truncated) and the
/// kept-tail size in metadata, which the continuation rebuild replays.
fn compaction_event(
    stream: &StreamEvent,
    session_id: Uuid,
    sequence: &mut i32,
) -> ConversationEvent {
    *sequence += 1;
    let mut metadata = serde_json::json!({
        "kept_messages": stream.data.get("kept_messages").cloned().unwrap_or_default(),
        "messages_before": stream.data.get("messages_before").cloned().unwrap_or_default(),
        "tokens_before": stream.data.get("tokens_before").cloned().unwrap_or_default(),
        "summarized": stream.data.get("summary").is_some_and(serde_json::Value::is_string),
        "fallback": stream.data.get("fallback").cloned().unwrap_or(serde_json::Value::Null),
        "cut_tool_results": stream.data.get("cut_tool_results").cloned().unwrap_or_default(),
        "cut_newest_tool_results": stream.data.get("cut_newest_tool_results").cloned().unwrap_or_default(),
        "reset": stream.data.get("reset").cloned().unwrap_or_default(),
    });
    if let Some(span) = stream
        .data
        .get("archived_events")
        .filter(|span| !span.is_null())
    {
        metadata["archived_events"] = span.clone();
    }
    ConversationEvent {
        id: 0,
        session_id,
        sequence: *sequence,
        event_type: EventType::Compressed,
        role: None,
        content: stream
            .data
            .get("summary")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string(),
        tool_name: None,
        tool_input: None,
        created_at: chrono::Utc::now(),
        offload_id: None,
        tool_use_id: None,
        metadata: Some(Box::new(metadata)),
    }
}

pub fn convert_recognized_stream_event(
    stream: &StreamEvent,
    session_id: Uuid,
    sequence: &mut i32,
) -> Option<Vec<ConversationEvent>> {
    // #8739: a hook lifecycle event stores no row; `rsid` stages an asking hook's reason before it calls this.
    if rsi_common::hook_ask::hook_stream_event(&stream.event_type, &stream.data).is_some() {
        return Some(Vec::new());
    }
    // #3177: route-audit events become typed System rows.
    if let Some(event) =
        crate::provider_stream_health::route_audit_event(stream, session_id, sequence)
    {
        return Some(vec![event]);
    }
    if let Some(event) = rsid_harness::launch_events::stored_row(stream, session_id, sequence) {
        return Some(vec![event]);
    }
    let event_type = match stream.event_type.as_str() {
        rsid_harness::agent_loop::COMPLETION_GATE_STREAM_EVENT => {
            *sequence += 1;
            let output = stream
                .data
                .get("output")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let gate = stream
                .data
                .get("gate")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("completion gates");
            return Some(vec![ConversationEvent {
                id: 0,
                session_id,
                sequence: *sequence,
                event_type: EventType::CompletionGate,
                role: None,
                content: output.to_string(),
                tool_name: Some(gate.to_string()),
                tool_input: None,
                created_at: chrono::Utc::now(),
                offload_id: None,
                tool_use_id: None,
                metadata: Some(Box::new(serde_json::json!({
                    "gate": stream.data.get("gate").cloned().unwrap_or_default(),
                    "status": stream.data.get("status").cloned().unwrap_or_default(),
                    "attempt": stream.data.get("attempt").cloned().unwrap_or_default(),
                    "exit": stream.data.get("exit").cloned().unwrap_or_default(),
                    "tree_digest": stream.data.get("tree_digest").cloned().unwrap_or_default(),
                    "tree_digest_after": stream.data.get("tree_digest_after").cloned().unwrap_or_default(),
                    "skipped": stream.data.get("skipped").cloned().unwrap_or_default(),
                    "timed_out": stream.data.get("timed_out").cloned().unwrap_or_default(),
                }))),
            }]);
        }
        rsid_harness::agent_loop::COMPACTION_STREAM_EVENT => {
            return Some(vec![compaction_event(stream, session_id, sequence)]);
        }
        // #5962: the launch's profile selection is a System row.
        rsid_harness::profile::PROFILE_SELECTED_EVENT => {
            let data = &stream.data;
            return Some(vec![rsid_harness::profile::selection_row(
                session_id, sequence, data,
            )]);
        }
        // #1039: the Harness loop repaired an unpaired tool call or result
        // before a provider request. Persist a visible System row so the
        // repair is auditable; the continuation rebuild ignores System rows.
        "history_repaired" => {
            *sequence += 1;
            let count = |key: &str| {
                stream
                    .data
                    .get(key)
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or_default()
            };
            let (synthesized, dropped) = (count("synthesized"), count("dropped"));
            // #1246: the per-message detail is additive; an event without
            // it (older emitter) renders and records exactly as before.
            // The emitter already bounds it; bound again defensively.
            let details: Vec<serde_json::Value> = stream
                .data
                .get("details")
                .and_then(serde_json::Value::as_array)
                .map(|rows| rows.iter().take(8).cloned().collect())
                .unwrap_or_default();
            let total = stream
                .data
                .get("total")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(synthesized + dropped);
            let field = |row: &serde_json::Value, key: &str| {
                row.get(key)
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            };
            let mut content = format!(
                "[harness] repaired conversation history before the next model request: \
                 {synthesized} tool result(s) synthesized, {dropped} message(s) dropped"
            );
            if !details.is_empty() {
                let named: Vec<String> = details
                    .iter()
                    .map(|row| {
                        let action = field(row, "action").unwrap_or_else(|| "repaired".into());
                        let call_id = field(row, "tool_call_id").unwrap_or_default();
                        let tool = field(row, "tool_name");
                        let reason = field(row, "reason").unwrap_or_default();
                        match tool {
                            Some(tool) => format!("{action} {call_id} [{tool}] ({reason})"),
                            None => format!("{action} {call_id} ({reason})"),
                        }
                    })
                    .collect();
                content.push_str(&format!(": {}", named.join("; ")));
                let hidden = (total as usize).saturating_sub(details.len());
                if hidden > 0 {
                    content.push_str(&format!("; +{hidden} more"));
                }
            }
            let mut repaired = serde_json::json!({
                "synthesized": synthesized,
                "dropped": dropped,
            });
            if !details.is_empty() {
                repaired["total"] = serde_json::json!(total);
                repaired["details"] = serde_json::Value::Array(details);
            }
            return Some(vec![ConversationEvent {
                id: 0,
                session_id,
                sequence: *sequence,
                event_type: EventType::System,
                role: None,
                content,
                tool_name: None,
                tool_input: None,
                created_at: chrono::Utc::now(),
                offload_id: None,
                tool_use_id: None,
                metadata: Some(Box::new(serde_json::json!({
                    "history_repaired": repaired,
                }))),
            }]);
        }
        // #1061: the Harness loop retried an empty, output-limited final
        // response once; record it as a visible System row.
        rsid_harness::agent_loop::FINAL_ANSWER_RETRY_STREAM_EVENT => {
            *sequence += 1;
            let provider_stop_reason = stream
                .data
                .get("provider_stop_reason")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("length")
                .to_string();
            return Some(vec![ConversationEvent {
                id: 0,
                session_id,
                sequence: *sequence,
                event_type: EventType::System,
                role: None,
                content: format!(
                    "[harness] the model's final response was empty (provider stop reason: \
                     {provider_stop_reason}); retrying once with a final-answer nudge"
                ),
                tool_name: None,
                tool_input: None,
                created_at: chrono::Utc::now(),
                offload_id: None,
                tool_use_id: None,
                metadata: Some(Box::new(serde_json::json!({
                    "final_answer_retry": { "provider_stop_reason": provider_stop_reason },
                }))),
            }]);
        }
        // #4028: a length stop with no tool call was discarded and the step
        // re-requested; record it as a visible System row.
        rsid_harness::agent_loop::LENGTH_ACT_RETRY_STREAM_EVENT => {
            *sequence += 1;
            let attempt = stream
                .data
                .get("attempt")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(1);
            return Some(vec![ConversationEvent {
                id: 0,
                session_id,
                sequence: *sequence,
                event_type: EventType::System,
                role: None,
                content: format!(
                    "[harness] the model spent its whole output budget reasoning and made no \
                     tool call; the turn is discarded and the step retried (length retry \
                     {attempt})"
                ),
                tool_name: None,
                tool_input: None,
                created_at: chrono::Utc::now(),
                offload_id: None,
                tool_use_id: None,
                metadata: Some(Box::new(serde_json::json!({
                    "length_act_retry": { "attempt": attempt },
                }))),
            }]);
        }
        // #3163: a Harness model stream failed after output was forwarded;
        // the partial output is superseded by a retry of the step.
        rsid_harness::agent_loop::STREAM_SUPERSEDED_STREAM_EVENT => {
            *sequence += 1;
            let detail = stream
                .data
                .get("detail_code")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("stream_disconnected")
                .to_string();
            let retry = stream
                .data
                .get("retry")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_default();
            return Some(vec![ConversationEvent {
                id: 0,
                session_id,
                sequence: *sequence,
                event_type: EventType::System,
                role: None,
                content: format!(
                    "[harness] the model stream failed ({detail}); its partial output is \
                     superseded and the step is retried (stream retry {retry})"
                ),
                tool_name: None,
                tool_input: None,
                created_at: chrono::Utc::now(),
                offload_id: None,
                tool_use_id: None,
                metadata: Some(Box::new(serde_json::json!({
                    "stream_superseded": { "detail_code": detail, "retry": retry },
                }))),
            }]);
        }
        // #2257: the same Harness tool call failed the same way three times
        // and the model was nudged once; record it as a visible System row.
        rsid_harness::agent_loop::REPEAT_FAILURE_STREAM_EVENT => {
            *sequence += 1;
            let name = stream
                .data
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("a tool")
                .to_string();
            let count = stream
                .data
                .get("count")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_default();
            let error = stream
                .data
                .get("error")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string();
            return Some(vec![ConversationEvent {
                id: 0,
                session_id,
                sequence: *sequence,
                event_type: EventType::System,
                role: None,
                content: format!(
                    "[harness] `{name}` failed the same way {count} times in a row; \
                     nudged the model to change approach: {error}"
                ),
                tool_name: None,
                tool_input: None,
                created_at: chrono::Utc::now(),
                offload_id: None,
                tool_use_id: None,
                metadata: Some(Box::new(serde_json::json!({
                    "repeat_failure": { "name": name, "count": count, "error": error },
                }))),
            }]);
        }
        crate::harness_tools::utility::PLAN_STREAM_EVENT => {
            let mut content = stream
                .data
                .get("explanation")
                .and_then(serde_json::Value::as_str)
                .map(|explanation| format!("Plan updated: {explanation}"))
                .unwrap_or_else(|| "Plan updated.".to_string());
            if let Some(plan) = stream
                .data
                .get("plan")
                .and_then(serde_json::Value::as_array)
                && !plan.is_empty()
            {
                for step in plan {
                    if let Some(step_text) = step.get("step").and_then(serde_json::Value::as_str)
                        && let Some(status) = step.get("status").and_then(serde_json::Value::as_str)
                    {
                        content.push_str(&format!("\n- [{status}] {step_text}"));
                    }
                }
            }
            if let Some(notes) = (stream.data.get("notes").and_then(serde_json::Value::as_str))
                .filter(|notes| !notes.is_empty())
            {
                content.push('\n');
                content.push_str(notes);
            }
            *sequence += 1;
            return Some(vec![ConversationEvent {
                id: 0,
                session_id,
                sequence: *sequence,
                event_type: EventType::Plan,
                role: None,
                content,
                tool_name: None,
                tool_input: None,
                created_at: chrono::Utc::now(),
                offload_id: None,
                tool_use_id: None,
                metadata: Some(Box::new(stream.data.clone())),
            }]);
        }
        crate::harness_tools::utility::ROTATION_REQUEST_STREAM_EVENT => {
            return Some(Vec::new());
        }
        // #9761: the provider's own error keeps its text.
        "process_error" => {
            let error = crate::monitor::process_error::ProcessError::from_stream(stream);
            return Some(vec![error.row(session_id, sequence)]);
        }
        // The Codex adapter's own bookkeeping.
        "turn.started"
        | "turn_spool_checkpoint"
        | "codex_token_count"
        | rsi_common::seat_mcp::CODEX_MCP_EVIDENCE_EVENT => return Some(Vec::new()),
        "assistant" => EventType::Message,
        "user" => {
            // CLI "user" events contain tool result echo-backs in verbose mode.
            // Extract tool_result blocks and emit them as ToolResult events.
            let content_value = stream.data.get("message").and_then(|m| m.get("content"));
            if let Some(arr) = content_value.and_then(|v| v.as_array()) {
                let mut events = Vec::new();
                for block in arr {
                    if block.get("type").and_then(|v| v.as_str()) != Some("tool_result") {
                        continue;
                    }
                    let tool_use_id = block
                        .get("tool_use_id")
                        .and_then(|v| v.as_str())
                        .map(String::from);
                    let raw_content = block.get("content");

                    // The CLI emits tool_result content either as a bare
                    // string or as an array of content blocks. The array
                    // shape is the common one for Claude Code, and it used
                    // to be dropped on the floor here.
                    match raw_content.map(flatten_tool_content) {
                        Some(Some(flat)) => {
                            if !flat.text.is_empty() {
                                *sequence += 1;
                                events.push(ConversationEvent {
                                    id: 0,
                                    session_id,
                                    sequence: *sequence,
                                    event_type: EventType::ToolResult,
                                    role: None,
                                    content: flat.text,
                                    tool_name: None,
                                    tool_input: None,
                                    created_at: chrono::Utc::now(),
                                    offload_id: None,
                                    tool_use_id: tool_use_id.clone(),
                                    metadata: block
                                        .get("is_error")
                                        .and_then(|value| value.as_bool())
                                        .map(|is_error| {
                                            Box::new(serde_json::json!({ "is_error": is_error }))
                                        }),
                                });
                            }
                            // Never drop a block we could not render as
                            // text: record it loudly so analysis can see
                            // exactly what arrived.
                            if !flat.unhandled.is_empty() {
                                events.push(unhandled_block_event(
                                    session_id,
                                    sequence,
                                    tool_use_id,
                                    "tool_result content blocks not renderable as text",
                                    &serde_json::Value::Array(flat.unhandled),
                                ));
                            }
                        }
                        // Content present but in a shape we do not model.
                        Some(None) => {
                            let raw = raw_content.cloned().unwrap_or(serde_json::Value::Null);
                            events.push(unhandled_block_event(
                                session_id,
                                sequence,
                                tool_use_id,
                                "tool_result content had unrecognized shape",
                                &raw,
                            ));
                        }
                        // No `content` key at all -- still a real
                        // tool_result we cannot represent; do not vanish it.
                        None => {
                            events.push(unhandled_block_event(
                                session_id,
                                sequence,
                                tool_use_id,
                                "tool_result block had no content field",
                                block,
                            ));
                        }
                    }
                }
                return Some(events);
            }
            return Some(Vec::new());
        }
        "thinking" => EventType::Thinking,
        "tool_use" => EventType::ToolUse,
        "tool_result" => EventType::ToolResult,
        "system" => EventType::System,
        "parse_error" => EventType::System, // Surface parse errors as system events
        // Handled separately, except a schema-validated handoff (#2759):
        // Claude's `structured_output` is the turn's final message, so it
        // becomes the assistant `Message` the topology executor reads,
        // as the canonical handoff block.
        "result" => {
            let Some(payload) = stream
                .data
                .get("structured_output")
                .filter(|value| value.is_object())
            else {
                return Some(Vec::new());
            };
            let content = rsi_common::structured_handoff::render_structured_handoff(payload)
                .unwrap_or_else(|| payload.to_string());
            *sequence += 1;
            return Some(vec![ConversationEvent {
                id: 0,
                session_id,
                sequence: *sequence,
                event_type: EventType::Message,
                role: Some(Role::Assistant),
                content,
                tool_name: None,
                tool_input: None,
                created_at: chrono::Utc::now(),
                offload_id: None,
                tool_use_id: None,
                metadata: Some(Box::new(serde_json::json!({ "structured_output": true }))),
            }]);
        }
        _ => return None,
    };

    let role = stream
        .data
        .get("role")
        .or_else(|| stream.data.get("message").and_then(|m| m.get("role")))
        .and_then(|v| v.as_str())
        .and_then(|r| match r {
            "user" => Some(Role::User),
            "assistant" => Some(Role::Assistant),
            _ => None,
        });

    let content_value = stream
        .data
        .get("content")
        .or_else(|| stream.data.get("message").and_then(|m| m.get("content")));

    // For assistant/user events with content block arrays, separate thinking from text
    if event_type == EventType::Message {
        if let Some(v) = content_value {
            if let Some(arr) = v.as_array() {
                let mut events = Vec::new();

                // Extract thinking blocks
                let thinking: String = arr
                    .iter()
                    .filter_map(|block| {
                        if block.get("type")?.as_str()? == "thinking" {
                            block.get("thinking")?.as_str().map(String::from)
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n");

                if !thinking.is_empty() {
                    *sequence += 1;
                    events.push(ConversationEvent {
                        id: 0,
                        session_id,
                        sequence: *sequence,
                        event_type: EventType::Thinking,
                        role,
                        content: thinking,
                        tool_name: None,
                        tool_input: None,
                        created_at: chrono::Utc::now(),
                        offload_id: None,
                        tool_use_id: None,
                        metadata: None,
                    });
                }

                // Extract text blocks
                let text: String = arr
                    .iter()
                    .filter_map(|block| {
                        if block.get("type")?.as_str()? == "text" {
                            block.get("text")?.as_str().map(String::from)
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n");

                if !text.is_empty() {
                    *sequence += 1;
                    events.push(ConversationEvent {
                        id: 0,
                        session_id,
                        sequence: *sequence,
                        event_type: EventType::Message,
                        role,
                        content: text,
                        tool_name: None,
                        tool_input: None,
                        created_at: chrono::Utc::now(),
                        offload_id: None,
                        tool_use_id: None,
                        // #3170: the route's structured reasoning blocks,
                        // kept verbatim so a resumed session rebuilds them.
                        metadata: stream
                            .data
                            .get("message")
                            .and_then(|m| m.get("reasoning_details"))
                            .filter(|details| details.as_array().is_some_and(|d| !d.is_empty()))
                            .map(|details| {
                                Box::new(serde_json::json!({ "reasoning_details": details }))
                            }),
                    });
                }

                // Extract tool_use blocks. The Claude Code CLI's stream-json format
                // embeds tool calls as {"type":"tool_use","name":...,"input":...}
                // blocks directly in the assistant message's content array (one per
                // parallel tool call), rather than as their own top-level stream
                // event. This branch previously handled only "thinking" and "text"
                // block types and silently dropped every tool_use block here, which
                // undercounted (often to zero) the ToolUse events backing the
                // session-detail "N tool calls" group summary
                // (`ui::height::count_tool_group_run`).
                for block in arr {
                    if block.get("type").and_then(|v| v.as_str()) != Some("tool_use") {
                        continue;
                    }
                    let tool_name = block.get("name").and_then(|v| v.as_str()).map(String::from);
                    let tool_input = block.get("input").cloned().map(Box::new);
                    // Each parallel tool call in this array carries its own
                    // `id`; it is the join key the matching tool_result
                    // echoes back as `tool_use_id`.
                    let tool_use_id = block.get("id").and_then(|v| v.as_str()).map(String::from);
                    *sequence += 1;
                    events.push(ConversationEvent {
                        id: 0,
                        session_id,
                        sequence: *sequence,
                        event_type: EventType::ToolUse,
                        role,
                        content: String::new(),
                        tool_name,
                        tool_input,
                        created_at: chrono::Utc::now(),
                        offload_id: None,
                        tool_use_id,
                        metadata: None,
                    });
                }

                return Some(events);
            }

            // Simple string content -- emit as message if non-empty
            let text = v
                .as_str()
                .map(|s| s.to_string())
                .unwrap_or_else(|| v.to_string());
            if text.is_empty() {
                return Some(Vec::new());
            }
            *sequence += 1;
            return Some(vec![ConversationEvent {
                id: 0,
                session_id,
                sequence: *sequence,
                event_type: EventType::Message,
                role,
                content: text,
                tool_name: None,
                tool_input: None,
                created_at: chrono::Utc::now(),
                offload_id: None,
                tool_use_id: None,
                metadata: None,
            }]);
        }

        // No content at all -- skip
        return Some(Vec::new());
    }

    // Non-message events: extract content normally
    // For thinking events, also check data.message directly
    let content = content_value
        .map(|v| {
            if let Some(s) = v.as_str() {
                s.to_string()
            } else if let Some(arr) = v.as_array() {
                arr.iter()
                    .filter_map(|block| {
                        if block.get("type")?.as_str()? == "text" {
                            block.get("text")?.as_str().map(String::from)
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                v.to_string()
            }
        })
        .or_else(|| {
            // Some providers send thinking message as a string in data.message
            stream
                .data
                .get("message")
                .and_then(|m| m.as_str())
                .map(String::from)
        })
        .or_else(|| {
            // Antigravity (and potentially other providers) store error text in data.error
            stream
                .data
                .get("error")
                .and_then(|e| e.as_str())
                .map(String::from)
        })
        .unwrap_or_default();

    let tool_name = stream
        .data
        .get("name")
        .and_then(|v| v.as_str())
        .map(String::from);
    let tool_input = stream.data.get("input").cloned().map(Box::new);

    // A content-less `system` row carries nothing a reader can see: no
    // text, no tool name, no input. The Claude CLI emits a stream of them
    // (init/status/hook notices) around every tool call, and persisting
    // them buried the transcript in invisible rows AND split tool grouping
    // — the projection ends a batch on any non-groupable row, so a call and
    // its result were separated and every group collapsed to "1 tool call"
    // instead of the Codex-style "N tool calls". Recognized type, nothing
    // worth persisting: return the silent empty vec, and do not burn a
    // sequence number on a row that will not exist.
    if event_type == EventType::System
        && content.is_empty()
        && tool_name.is_none()
        && tool_input.is_none()
    {
        return Some(Vec::new());
    }

    *sequence += 1;
    Some(vec![ConversationEvent {
        id: 0,
        session_id,
        sequence: *sequence,
        event_type,
        role,
        content,
        tool_name,
        tool_input,
        created_at: chrono::Utc::now(),
        offload_id: None,
        // Top-level "tool_use"/"tool_result" stream events (e.g. the
        // synthetic ones the harness agent loop emits) carry the provider
        // tool-call id under `id` and `tool_use_id` respectively.
        tool_use_id: stream
            .data
            .get("tool_use_id")
            .or_else(|| stream.data.get("id"))
            .and_then(|v| v.as_str())
            .map(String::from),
        metadata: (event_type == EventType::ToolResult)
            .then(|| tool_result_event_metadata(stream))
            .flatten()
            .map(Box::new),
    }])
}

/// Emit a loud `System` event for an ingest shape we could not model.
///
/// Ingest never discards silently: an unrepresentable block becomes a
/// visible row carrying the raw JSON verbatim (no truncation) so offline
/// analysis can tell "nothing happened" apart from "we failed to parse it".
fn unhandled_block_event(
    session_id: Uuid,
    sequence: &mut i32,
    tool_use_id: Option<String>,
    reason: &str,
    raw: &serde_json::Value,
) -> ConversationEvent {
    tracing::warn!(%session_id, reason, "unhandled tool block shape at ingest");
    *sequence += 1;
    ConversationEvent {
        id: 0,
        session_id,
        sequence: *sequence,
        event_type: EventType::System,
        role: None,
        content: format!("[ingest] {reason}: {raw}"),
        tool_name: None,
        tool_input: None,
        created_at: chrono::Utc::now(),
        offload_id: None,
        tool_use_id,
        metadata: Some(Box::new(serde_json::json!({
            "ingest_error": reason,
            "raw_block": raw,
        }))),
    }
}

/// Text extracted from a tool_result `content` payload, plus any blocks that
/// could not be rendered as text.
pub(super) struct FlattenedContent {
    pub(super) text: String,
    pub(super) unhandled: Vec<serde_json::Value>,
}

/// Flatten a tool_result `content` payload into text.
///
/// Accepts the two shapes the Claude CLI actually emits: a bare string, or an
/// array of content blocks. Returns `None` for any other shape so the caller
/// can report it loudly rather than dropping it.
pub(super) fn flatten_tool_content(v: &serde_json::Value) -> Option<FlattenedContent> {
    if let Some(s) = v.as_str() {
        return Some(FlattenedContent {
            text: s.to_string(),
            unhandled: Vec::new(),
        });
    }
    let arr = v.as_array()?;
    let mut parts = Vec::new();
    let mut unhandled = Vec::new();
    for block in arr {
        match block.get("type").and_then(|t| t.as_str()) {
            Some("text") => match block.get("text").and_then(|t| t.as_str()) {
                Some(text) => parts.push(text.to_string()),
                None => unhandled.push(block.clone()),
            },
            // Image blocks and any future block type are preserved verbatim
            // for the caller to surface; they are not silently skipped.
            _ => unhandled.push(block.clone()),
        }
    }
    Some(FlattenedContent {
        text: parts.join("\n"),
        unhandled,
    })
}

/// Build persisted tool-result metadata without carrying image payloads.
///
/// The synthetic Harness event provides image references and bounded size
/// metadata separately from its visible text; only that structured metadata is
/// persisted. Legacy events continue to persist only `is_error`.
fn tool_result_event_metadata(stream: &StreamEvent) -> Option<serde_json::Value> {
    let mut metadata = serde_json::Map::new();
    if let Some(is_error) = stream
        .data
        .get("is_error")
        .and_then(serde_json::Value::as_bool)
    {
        metadata.insert("is_error".into(), serde_json::Value::Bool(is_error));
    }
    if let Some(source) = stream
        .data
        .get("metadata")
        .and_then(|value| value.as_object())
    {
        for (key, value) in source {
            if key != "is_error" {
                metadata.insert(key.clone(), value.clone());
            }
        }
    }
    (!metadata.is_empty()).then(|| serde_json::Value::Object(metadata))
}

#[cfg(test)]
mod tool_result_metadata_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn image_tool_result_metadata_persists_reference_without_payload() {
        let stream = StreamEvent {
            event_type: "tool_result".into(),
            data: json!({
                "content": "Viewed /tmp/shot.png (source 4x3, output 4x3).",
                "is_error": false,
                "metadata": {
                    "images": [{
                        "media_type": "image/png",
                        "reference": "/tmp/shot.png",
                        "detail": "high",
                        "width": 4,
                        "height": 3,
                        "base64_chars": 48
                    }]
                }
            }),
        };

        let metadata = tool_result_event_metadata(&stream).expect("metadata");
        assert_eq!(metadata["is_error"], false);
        assert_eq!(metadata["images"][0]["reference"], "/tmp/shot.png");
        assert_eq!(metadata["images"][0]["width"], 4);
        assert_eq!(metadata["images"][0]["base64_chars"], 48);
        let serialized = metadata.to_string();
        assert!(!serialized.contains("data"), "{serialized}");
        assert!(!serialized.contains("base64,"), "{serialized}");
    }
}

#[cfg(test)]
mod convert_tests {
    use super::*;

    #[test]
    fn test_convert_stream_event_message() {
        let stream = StreamEvent {
            event_type: "assistant".to_string(),
            data: serde_json::json!({
                "role": "assistant",
                "content": "Hello, world!"
            }),
        };
        let mut seq = 0;
        let events = convert_recognized_stream_event(&stream, Uuid::new_v4(), &mut seq)
            .expect("the fixture's event type must stay recognized by the converter");
        assert_eq!(events.len(), 1);
        let event = &events[0];

        assert_eq!(event.event_type, EventType::Message);
        assert_eq!(event.role, Some(Role::Assistant));
        assert_eq!(event.content, "Hello, world!");
        assert_eq!(event.sequence, 1);
    }

    /// #1039: `history_repaired` is a recognized Harness event that persists one
    /// visible System row instead of tripping the unrecognized-type diagnostic.
    #[test]
    fn test_convert_stream_event_history_repaired() {
        let stream = StreamEvent {
            event_type: "history_repaired".to_string(),
            data: serde_json::json!({ "synthesized": 2, "dropped": 1 }),
        };
        let mut seq = 4;
        let events = convert_recognized_stream_event(&stream, Uuid::new_v4(), &mut seq)
            .expect("history_repaired must be a recognized stream event");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, EventType::System);
        assert_eq!(events[0].sequence, 5);
        assert!(events[0].content.contains("2 tool result(s) synthesized"));
        assert!(events[0].content.contains("1 message(s) dropped"));
        assert_eq!(
            events[0].metadata.as_deref(),
            Some(&serde_json::json!({ "history_repaired": { "synthesized": 2, "dropped": 1 } }))
        );
    }

    /// #1246: the System row and its metadata name each repaired message (call id,
    /// tool and reason), bounded, and keep the two counts for existing readers.
    #[test]
    fn test_convert_stream_event_history_repaired_names_details() {
        let stream = StreamEvent {
            event_type: "history_repaired".to_string(),
            data: serde_json::json!({
                "synthesized": 0,
                "dropped": 10,
                "total": 10,
                "details": [
                    { "action": "dropped", "role": "tool", "tool_call_id": "lost",
                      "tool_name": null, "reason": "orphan_result" },
                    { "action": "dropped", "role": "tool", "tool_call_id": "dup",
                      "tool_name": "read_file", "reason": "duplicate_result" },
                ],
            }),
        };
        let mut seq = 0;
        let events = convert_recognized_stream_event(&stream, Uuid::new_v4(), &mut seq)
            .expect("history_repaired must be a recognized stream event");
        assert_eq!(events.len(), 1);
        let content = &events[0].content;
        assert!(
            content.contains("0 tool result(s) synthesized"),
            "{content}"
        );
        assert!(content.contains("10 message(s) dropped"), "{content}");
        assert!(
            content.contains("dropped lost (orphan_result)"),
            "{content}"
        );
        assert!(
            content.contains("dropped dup [read_file] (duplicate_result)"),
            "{content}"
        );
        assert!(content.ends_with("; +8 more"), "{content}");
        let metadata = events[0].metadata.as_deref().expect("metadata");
        let repaired = &metadata["history_repaired"];
        assert_eq!(repaired["synthesized"], 0);
        assert_eq!(repaired["dropped"], 10);
        assert_eq!(repaired["total"], 10);
        assert_eq!(repaired["details"][0]["tool_call_id"], "lost");
        assert_eq!(repaired["details"][0]["reason"], "orphan_result");
    }

    /// #1061: the final-answer retry is a recognized Harness event that persists
    /// one visible System row.
    #[test]
    fn test_convert_stream_event_final_answer_retry() {
        let stream = StreamEvent {
            event_type: "final_answer_retry".to_string(),
            data: serde_json::json!({ "provider_stop_reason": "length" }),
        };
        let mut seq = 4;
        let events = convert_recognized_stream_event(&stream, Uuid::new_v4(), &mut seq)
            .expect("final_answer_retry must be a recognized stream event");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, EventType::System);
        assert_eq!(events[0].sequence, 5);
        assert!(events[0].content.contains("retrying once"));
        assert!(events[0].content.contains("provider stop reason: length"));
    }

    /// #3163: a superseded model stream is a recognized Harness event that
    /// persists one visible System row.
    #[test]
    fn test_convert_stream_event_stream_superseded() {
        let stream = StreamEvent {
            event_type: "stream_superseded".to_string(),
            data: serde_json::json!({ "detail_code": "stream_idle_timeout", "retry": 2 }),
        };
        let mut seq = 7;
        let events = convert_recognized_stream_event(&stream, Uuid::new_v4(), &mut seq)
            .expect("stream_superseded must be a recognized stream event");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, EventType::System);
        assert_eq!(events[0].sequence, 8);
        assert!(events[0].content.contains("stream_idle_timeout"));
        assert!(events[0].content.contains("superseded"));
    }

    /// #2257: the repeated-failure nudge is a recognized Harness event that
    /// persists one visible System row.
    #[test]
    fn test_convert_stream_event_repeat_failure() {
        let stream = StreamEvent {
            event_type: "repeat_failure".to_string(),
            data: serde_json::json!({
                "name": "read_file",
                "count": 3,
                "error": "Error reading file: No such file or directory",
            }),
        };
        let mut seq = 4;
        let events = convert_recognized_stream_event(&stream, Uuid::new_v4(), &mut seq)
            .expect("repeat_failure must be a recognized stream event");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, EventType::System);
        assert_eq!(events[0].sequence, 5);
        assert!(
            events[0]
                .content
                .contains("`read_file` failed the same way 3 times")
        );
        assert!(events[0].content.contains("No such file or directory"));
        assert_eq!(
            events[0].metadata.as_deref(),
            Some(&serde_json::json!({
                "repeat_failure": {
                    "name": "read_file",
                    "count": 3,
                    "error": "Error reading file: No such file or directory",
                }
            }))
        );
    }

    #[test]
    fn test_convert_stream_event_tool_use() {
        let stream = StreamEvent {
            event_type: "tool_use".to_string(),
            data: serde_json::json!({
                "name": "read_file",
                "input": {"path": "/tmp/test.txt"}
            }),
        };
        let mut seq = 5;
        let events = convert_recognized_stream_event(&stream, Uuid::new_v4(), &mut seq)
            .expect("the fixture's event type must stay recognized by the converter");
        assert_eq!(events.len(), 1);
        let event = &events[0];

        assert_eq!(event.event_type, EventType::ToolUse);
        assert_eq!(event.tool_name, Some("read_file".to_string()));
        assert!(event.tool_input.is_some());
        assert_eq!(event.sequence, 6);
    }

    #[test]
    fn test_convert_stream_event_content_blocks() {
        let stream = StreamEvent {
            event_type: "assistant".to_string(),
            data: serde_json::json!({
                "message": {
                    "role": "assistant",
                    "content": [
                        {"type": "text", "text": "Line 1"},
                        {"type": "text", "text": "Line 2"}
                    ]
                }
            }),
        };
        let mut seq = 0;
        let events = convert_recognized_stream_event(&stream, Uuid::new_v4(), &mut seq)
            .expect("the fixture's event type must stay recognized by the converter");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].content, "Line 1\nLine 2");
    }

    #[test]
    fn test_convert_stream_event_content_block_tool_use() {
        // Real Claude Code CLI stream-json format: tool calls arrive as
        // {"type":"tool_use", ...} blocks embedded in the assistant message's
        // content array, not as their own top-level "tool_use" stream event.
        // Regression for the dropped-tool_use-block bug (session-detail
        // "N tool calls" undercount).
        let stream = StreamEvent {
            event_type: "assistant".to_string(),
            data: serde_json::json!({
                "message": {
                    "role": "assistant",
                    "content": [
                        {"type": "text", "text": "Let me check that file."},
                        {"type": "tool_use", "id": "toolu_1", "name": "Read", "input": {"path": "/tmp/a.txt"}}
                    ]
                }
            }),
        };
        let mut seq = 0;
        let events = convert_recognized_stream_event(&stream, Uuid::new_v4(), &mut seq)
            .expect("the fixture's event type must stay recognized by the converter");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event_type, EventType::Message);
        assert_eq!(events[0].content, "Let me check that file.");
        assert_eq!(events[1].event_type, EventType::ToolUse);
        assert_eq!(events[1].tool_name, Some("Read".to_string()));
        assert_eq!(
            events[1].tool_input.as_deref(),
            Some(&serde_json::json!({"path": "/tmp/a.txt"}))
        );
    }

    #[test]
    fn test_convert_stream_event_content_block_parallel_tool_use() {
        // Parallel tool calls: multiple tool_use blocks in one content array,
        // no interleaved text. All must convert, in array order.
        let stream = StreamEvent {
            event_type: "assistant".to_string(),
            data: serde_json::json!({
                "message": {
                    "role": "assistant",
                    "content": [
                        {"type": "tool_use", "id": "toolu_1", "name": "Read", "input": {"path": "/a"}},
                        {"type": "tool_use", "id": "toolu_2", "name": "Read", "input": {"path": "/b"}},
                        {"type": "tool_use", "id": "toolu_3", "name": "Read", "input": {"path": "/c"}}
                    ]
                }
            }),
        };
        let mut seq = 0;
        let events = convert_recognized_stream_event(&stream, Uuid::new_v4(), &mut seq)
            .expect("the fixture's event type must stay recognized by the converter");
        assert_eq!(events.len(), 3);
        for (i, ev) in events.iter().enumerate() {
            assert_eq!(ev.event_type, EventType::ToolUse);
            assert_eq!(ev.tool_name, Some("Read".to_string()));
            assert!(ev.tool_input.is_some());
            assert_eq!(ev.sequence, (i as i32) + 1);
        }
    }

    #[test]
    fn test_convert_stream_event_thinking_only() {
        let stream = StreamEvent {
            event_type: "assistant".to_string(),
            data: serde_json::json!({
                "message": {
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": "Let me reason about this..."}
                    ]
                }
            }),
        };
        let mut seq = 0;
        let events = convert_recognized_stream_event(&stream, Uuid::new_v4(), &mut seq)
            .expect("the fixture's event type must stay recognized by the converter");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, EventType::Thinking);
        assert_eq!(events[0].content, "Let me reason about this...");
    }

    #[test]
    fn test_convert_stream_event_thinking_and_text() {
        let stream = StreamEvent {
            event_type: "assistant".to_string(),
            data: serde_json::json!({
                "message": {
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": "Reasoning..."},
                        {"type": "text", "text": "Here is my answer"}
                    ]
                }
            }),
        };
        let mut seq = 0;
        let events = convert_recognized_stream_event(&stream, Uuid::new_v4(), &mut seq)
            .expect("the fixture's event type must stay recognized by the converter");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event_type, EventType::Thinking);
        assert_eq!(events[0].content, "Reasoning...");
        assert_eq!(events[0].sequence, 1);
        assert_eq!(events[1].event_type, EventType::Message);
        assert_eq!(events[1].content, "Here is my answer");
        assert_eq!(events[1].sequence, 2);
    }

    #[test]
    fn test_convert_stream_event_empty_content_skipped() {
        let stream = StreamEvent {
            event_type: "assistant".to_string(),
            data: serde_json::json!({
                "role": "assistant",
                "content": ""
            }),
        };
        let mut seq = 0;
        let events = convert_recognized_stream_event(&stream, Uuid::new_v4(), &mut seq)
            .expect("the fixture's event type must stay recognized by the converter");
        assert!(
            events.is_empty(),
            "Empty string content should produce no events"
        );
    }

    #[test]
    fn test_convert_stream_event_no_content_skipped() {
        let stream = StreamEvent {
            event_type: "assistant".to_string(),
            data: serde_json::json!({
                "role": "assistant"
            }),
        };
        let mut seq = 0;
        let events = convert_recognized_stream_event(&stream, Uuid::new_v4(), &mut seq)
            .expect("the fixture's event type must stay recognized by the converter");
        assert!(
            events.is_empty(),
            "Missing content should produce no events"
        );
    }

    #[test]
    fn test_convert_stream_event_result_returns_empty() {
        let stream = StreamEvent {
            event_type: "result".to_string(),
            data: serde_json::json!({"subtype": "success"}),
        };
        let mut seq = 0;
        let events = convert_recognized_stream_event(&stream, Uuid::new_v4(), &mut seq)
            .expect("the fixture's event type must stay recognized by the converter");

        assert!(events.is_empty());
    }

    #[test]
    fn test_convert_stream_event_tool_result_array_content() {
        // Regression: the Claude Code CLI echoes tool results back as a "user"
        // event whose tool_result block has an ARRAY of content blocks. Ingest
        // used to require a string here and silently dropped every such result.
        let stream = StreamEvent {
            event_type: "user".to_string(),
            data: serde_json::json!({
                "message": {
                    "role": "user",
                    "content": [
                        {
                            "type": "tool_result",
                            "tool_use_id": "toolu_1",
                            "content": [
                                {"type": "text", "text": "line one"},
                                {"type": "text", "text": "line two"}
                            ]
                        }
                    ]
                }
            }),
        };
        let mut seq = 0;
        let events = convert_recognized_stream_event(&stream, Uuid::new_v4(), &mut seq)
            .expect("the fixture's event type must stay recognized by the converter");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, EventType::ToolResult);
        assert_eq!(events[0].content, "line one\nline two");
        assert_eq!(events[0].tool_use_id, Some("toolu_1".to_string()));
    }

    #[test]
    fn test_convert_stream_event_tool_result_string_content_keeps_id() {
        // The pre-existing string shape still works, and now carries the join key.
        let stream = StreamEvent {
            event_type: "user".to_string(),
            data: serde_json::json!({
                "message": {
                    "role": "user",
                    "content": [
                        {"type": "tool_result", "tool_use_id": "toolu_9", "content": "ok"}
                    ]
                }
            }),
        };
        let mut seq = 0;
        let events = convert_recognized_stream_event(&stream, Uuid::new_v4(), &mut seq)
            .expect("the fixture's event type must stay recognized by the converter");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, EventType::ToolResult);
        assert_eq!(events[0].content, "ok");
        assert_eq!(events[0].tool_use_id, Some("toolu_9".to_string()));
    }

    #[test]
    fn test_convert_stream_event_tool_result_preserves_provider_error_flag() {
        for is_error in [true, false] {
            let claude = StreamEvent {
                event_type: "user".to_string(),
                data: serde_json::json!({
                    "message": {"content": [{
                        "type": "tool_result",
                        "tool_use_id": "toolu_1",
                        "content": "tool output",
                        "is_error": is_error,
                    }]}
                }),
            };
            let top_level = StreamEvent {
                event_type: "tool_result".to_string(),
                data: serde_json::json!({"content": "tool output", "is_error": is_error}),
            };
            for stream in [&claude, &top_level] {
                let mut seq = 0;
                let events = convert_recognized_stream_event(stream, Uuid::new_v4(), &mut seq)
                    .expect("tool result stream is recognized");
                assert_eq!(events.len(), 1);
                assert_eq!(events[0].event_type, EventType::ToolResult);
                assert_eq!(events[0].content, "tool output");
                assert_eq!(
                    events[0].metadata.as_deref(),
                    Some(&serde_json::json!({"is_error": is_error}))
                );
            }
        }

        let ordinary = StreamEvent {
            event_type: "tool_result".to_string(),
            data: serde_json::json!({"content": "ordinary output"}),
        };
        let mut seq = 0;
        let events = convert_recognized_stream_event(&ordinary, Uuid::new_v4(), &mut seq)
            .expect("ordinary tool result stream is recognized");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, EventType::ToolResult);
        assert_eq!(events[0].content, "ordinary output");
        assert_eq!(events[0].metadata, None);
    }

    #[test]
    fn test_codex_command_execution_result_error_metadata() {
        for (exit_code, expected_metadata) in [
            (Some(0), Some(serde_json::json!({"is_error": false}))),
            (Some(7), Some(serde_json::json!({"is_error": true}))),
            (None, None),
        ] {
            let mut item = serde_json::json!({
                "type": "command_execution",
                "aggregated_output": "command output",
            });
            if let Some(exit_code) = exit_code {
                item["exit_code"] = serde_json::json!(exit_code);
            }
            let raw = serde_json::json!({"type": "item.completed", "item": item});
            let stream = crate::codex::map_codex_json_to_stream_event(&raw, &mut None)
                .expect("Codex command result is recognized");
            let mut seq = 0;
            let events = convert_recognized_stream_event(&stream, Uuid::new_v4(), &mut seq)
                .expect("top-level tool result is recognized");

            assert_eq!(events.len(), 1);
            assert_eq!(events[0].event_type, EventType::ToolResult);
            assert_eq!(events[0].content, "command output");
            assert_eq!(events[0].metadata.as_deref(), expected_metadata.as_ref());
        }
    }

    #[test]
    fn test_convert_stream_event_tool_result_unparseable_is_loud() {
        // A shape we cannot model must produce a visible System event carrying the
        // raw block, never a silent drop.
        let stream = StreamEvent {
            event_type: "user".to_string(),
            data: serde_json::json!({
                "message": {
                    "role": "user",
                    "content": [
                        {"type": "tool_result", "tool_use_id": "toolu_5", "content": 42},
                        {"type": "tool_result", "tool_use_id": "toolu_6"}
                    ]
                }
            }),
        };
        let mut seq = 0;
        let events = convert_recognized_stream_event(&stream, Uuid::new_v4(), &mut seq)
            .expect("the fixture's event type must stay recognized by the converter");
        assert_eq!(events.len(), 2);
        for ev in &events {
            assert_eq!(ev.event_type, EventType::System);
            assert!(ev.content.contains("[ingest]"), "content: {}", ev.content);
            assert!(ev.metadata.is_some());
        }
        assert_eq!(events[0].tool_use_id, Some("toolu_5".to_string()));
        assert!(events[0].content.contains("42"));
        assert_eq!(events[1].tool_use_id, Some("toolu_6".to_string()));
    }

    #[test]
    fn test_convert_stream_event_tool_result_nontext_blocks_are_loud() {
        // Text blocks are captured AND the non-text block is reported, so nothing
        // in the payload vanishes.
        let stream = StreamEvent {
            event_type: "user".to_string(),
            data: serde_json::json!({
                "message": {
                    "role": "user",
                    "content": [
                        {
                            "type": "tool_result",
                            "tool_use_id": "toolu_7",
                            "content": [
                                {"type": "text", "text": "see image"},
                                {"type": "image", "source": {"type": "base64", "data": "AAAA"}}
                            ]
                        }
                    ]
                }
            }),
        };
        let mut seq = 0;
        let events = convert_recognized_stream_event(&stream, Uuid::new_v4(), &mut seq)
            .expect("the fixture's event type must stay recognized by the converter");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event_type, EventType::ToolResult);
        assert_eq!(events[0].content, "see image");
        assert_eq!(events[0].tool_use_id, Some("toolu_7".to_string()));
        assert_eq!(events[1].event_type, EventType::System);
        assert!(events[1].content.contains("image"));
        assert_eq!(events[1].tool_use_id, Some("toolu_7".to_string()));
    }
}
