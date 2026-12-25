//! Rebuild direct-API Harness history from ordered persisted conversation events.

use rsi_common::types::{ConversationEvent, EventType, Role};
use std::collections::{HashMap, HashSet};

fn hosted_result(event: &ConversationEvent) -> Option<&serde_json::Value> {
    let id = event.tool_use_id.as_deref()?;
    event
        .metadata
        .as_deref()?
        .get("server_tool_results")?
        .as_array()?
        .iter()
        .find(|result| {
            result
                .get("tool_use_id")
                .and_then(serde_json::Value::as_str)
                == Some(id)
        })
}

/// Convert ordered stored events into Harness messages, including tool exchanges.
///
/// A bounded prepass indexes hosted results by their persisted join key. Replay
/// uses the current assistant index, with no backward searches or cross-product.
pub fn rebuild_history(events: &[ConversationEvent]) -> Vec<crate::types::ChatMessage> {
    rebuild(events, None)
}

pub type CompactionObserver<'a> =
    dyn FnMut(&ConversationEvent, &[crate::types::ChatMessage], &[crate::types::ChatMessage]) + 'a;

pub fn rebuild_history_observing(
    events: &[ConversationEvent],
    observe: &mut CompactionObserver<'_>,
) -> Vec<crate::types::ChatMessage> {
    rebuild(events, Some(observe))
}

fn rebuild(
    events: &[ConversationEvent],
    mut observe: Option<&mut CompactionObserver<'_>>,
) -> Vec<crate::types::ChatMessage> {
    use crate::types::{ChatMessage, MessageRole, ToolCall, ToolContentBlock};
    let hosted_results: HashMap<_, _> = events
        .iter()
        .filter(|event| event.event_type == EventType::ToolResult)
        .filter_map(|event| Some((event.tool_use_id.as_deref()?, hosted_result(event)?)))
        .collect();
    let mut used_ids: HashSet<_> = events
        .iter()
        .filter_map(|event| event.tool_use_id.clone())
        .collect();
    let mut failed_ids = HashMap::new();
    let mut messages = Vec::new();
    // #3170: the thinking row the loop stores just ahead of an assistant
    // answer belongs to that answer; a resumed session rebuilds it.
    let mut pending_thinking: Option<String> = None;
    let mut assistant_index: Option<usize> = None;
    for event in events {
        match event.event_type {
            EventType::Thinking => {
                pending_thinking = (!event.content.is_empty()).then(|| event.content.clone());
            }
            EventType::Message => {
                let role = match event.role {
                    Some(Role::User) => MessageRole::User,
                    Some(Role::Assistant) | Some(_) | None => MessageRole::Assistant,
                };
                let thinking = pending_thinking.take();
                let is_assistant = role == MessageRole::Assistant;
                let details = event
                    .metadata
                    .as_deref()
                    .and_then(|metadata| metadata.get("reasoning_details"))
                    .and_then(serde_json::Value::as_array)
                    .filter(|details| !details.is_empty() && is_assistant)
                    // #7281: only a final answer's Anthropic thinking is
                    // stored, not the tool steps' before it, and replaying a
                    // chain with blocks missing from its middle is refused.
                    // A resumed session replays no Messages thinking, nor
                    // Responses reasoning (#7289), stored the same way.
                    .filter(|details| !crate::providers::is_turn_layout(details))
                    .cloned();
                assistant_index = None;
                if !event.content.is_empty()
                    || (is_assistant && (thinking.is_some() || details.is_some()))
                {
                    assistant_index = is_assistant.then_some(messages.len());
                    messages.push(ChatMessage {
                        role,
                        content: event.content.clone(),
                        tool_call_id: None,
                        is_error: false,
                        tool_calls: Vec::new(),
                        reasoning: thinking.filter(|_| is_assistant),
                        reasoning_details: details,
                    });
                }
            }
            EventType::ToolUse => {
                // Harness persists calls separately from assistant text. Keep
                // adjacent calls (parallel batches included) on one assistant.
                // A missing ID/name is corrupt input, not a reason to invent
                // a match: normalize_history still handles genuine orphans.
                let (Some(id), Some(name)) = (&event.tool_use_id, &event.tool_name) else {
                    continue;
                };
                let rejected_hosted = *id == format!("hosted-{name}-failed");
                // Legacy provider rejections reuse the same synthetic ID on each
                // turn. Scope those wire-invisible exchanges to their stored
                // occurrence so normalization keeps every result. Real provider
                // IDs, including genuinely unpaired results, are never invented.
                let replay_id = if rejected_hosted {
                    let mut suffix = 0;
                    let replay_id = loop {
                        let candidate = format!("{id}-replay-{}-{suffix}", event.sequence);
                        if used_ids.insert(candidate.clone()) {
                            break candidate;
                        }
                        suffix += 1;
                    };
                    failed_ids.insert(id.clone(), replay_id.clone());
                    replay_id
                } else {
                    id.clone()
                };
                let result = hosted_results.get(id.as_str()).copied();
                let index = *assistant_index.get_or_insert_with(|| {
                    let index = messages.len();
                    let mut message = ChatMessage::assistant("");
                    message.reasoning = pending_thinking.take();
                    messages.push(message);
                    index
                });
                messages[index].tool_calls.push(ToolCall {
                    id: replay_id,
                    name: name.clone(),
                    arguments: event
                        .tool_input
                        .as_deref()
                        .map_or_else(|| "{}".to_string(), serde_json::Value::to_string),
                    hosted: rejected_hosted || result.is_some(),
                    hosted_result: result.cloned(),
                });
            }
            EventType::ToolResult => {
                assistant_index = None;
                let mut message = ChatMessage {
                    role: MessageRole::Tool,
                    content: event.content.clone(),
                    tool_call_id: event
                        .tool_use_id
                        .as_ref()
                        .map(|id| failed_ids.get(id).unwrap_or(id).clone()),
                    is_error: event
                        .metadata
                        .as_deref()
                        .and_then(|metadata| metadata.get("is_error"))
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false),
                    tool_calls: Vec::new(),
                    reasoning: None,
                    reasoning_details: None,
                };
                if let Some(result) = hosted_result(event) {
                    // The stored visible text is only a placeholder; the live
                    // loop replays the provider's exact server result block.
                    message = ChatMessage::tool_result_blocks(
                        message.tool_call_id.clone().unwrap(),
                        vec![ToolContentBlock::ServerToolResult {
                            result: result.clone(),
                        }],
                        message.is_error,
                    );
                }
                messages.push(message);
            }
            // #796: a persisted compaction boundary replaces everything
            // before its kept tail with the same summary the live loop
            // used. Repeated compactions fold in order, so summaries
            // accumulate exactly as they did in memory.
            EventType::Compressed => {
                assistant_index = None;
                pending_thinking = None;
                let kept = event
                    .metadata
                    .as_deref()
                    .and_then(|metadata| metadata.get("kept_messages"))
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|kept| usize::try_from(kept).ok())
                    .unwrap_or(0);
                // #1058: the first user task message and the latest user
                // instruction stay verbatim ahead of the summary, exactly
                // as the live compaction keeps them. An empty summary is
                // a truncation-only compaction: no summary message.
                let tail_start = messages.len().saturating_sub(kept);
                let marker = (!event.content.is_empty()).then(|| {
                    ChatMessage::system(format!("[Conversation summary: {}]", event.content))
                });
                // #7487: an applied reset kept every instruction, not only the
                // task and the latest one; the rebuild keeps the same ones.
                let reset_threshold = event
                    .metadata
                    .as_deref()
                    .and_then(|metadata| metadata.get("reset"))
                    .filter(|reset| reset["applied"] == serde_json::Value::Bool(true))
                    .and_then(|reset| reset["threshold_tokens"].as_u64());
                let before = observe.as_ref().map(|_| messages.clone());
                match reset_threshold {
                    Some(threshold) => {
                        crate::compaction_reset::rebuild_in_place(&mut messages, marker, threshold);
                    }
                    None => crate::compaction::compact_in_place(&mut messages, tail_start, marker),
                }
                if let (Some(observe), Some(before)) = (observe.as_mut(), before) {
                    observe(event, &before, &messages);
                }
            }
            EventType::Plan => {
                assistant_index = None;
                if !event.content.is_empty() {
                    messages.push(ChatMessage::assistant(event.content.clone()));
                }
            }
            _ => {} // Diagnostics are not provider messages.
        }
    }
    messages
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::normalize::{RepairCount, normalize_history};
    use crate::types::MessageRole;

    // Projection of the actual stored rows of evidence session f41754fa:
    // event order, types, call IDs and tool names are unchanged; prompt, answer,
    // result and argument contents are replaced, and unrelated metadata omitted.
    fn stored_events() -> Vec<ConversationEvent> {
        serde_json::from_str(include_str!("fixtures/follow_up_stored_events.json")).unwrap()
    }

    fn hosted_fixture(kind: &str) -> Vec<ConversationEvent> {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("fixtures/hosted_stored_events.json")).unwrap();
        serde_json::from_value(fixture[kind].clone()).unwrap()
    }

    #[test]
    fn stored_hosted_exchange_restores_exact_provider_result() {
        // Content-redacted live DB rows; the provider error payload, identities,
        // order and metadata shape are unchanged.
        let mut events = hosted_fixture("hosted");
        let mut follow_up = events[0].clone();
        follow_up.sequence = 9;
        events.push(follow_up);
        let mut history = rebuild_history(&events);
        let call = &history[1].tool_calls[0];
        assert!(call.hosted);
        assert_eq!(call.hosted_result.as_ref(), hosted_result(&events[2]));
        assert_eq!(
            history[2].event_metadata().unwrap()["server_tool_results"],
            events[2].metadata.as_ref().unwrap()["server_tool_results"]
        );
        assert_eq!(history[2].visible_tool_text(), events[2].content);
        assert_eq!(normalize_history(&mut history), RepairCount::default());
        assert_eq!(history.last().unwrap().role, MessageRole::User);
        // #6067 already paired these rows (0 drops), but lost hosted wire shape.
        let mut before = history.clone();
        for message in &mut before {
            message.content = message.visible_tool_text();
            for call in &mut message.tool_calls {
                call.hosted = false;
                call.hosted_result = None;
            }
        }
        assert_eq!(normalize_history(&mut before), RepairCount::default());
    }

    #[test]
    fn stored_repeated_provider_rejections_keep_each_exchange() {
        let fixture = hosted_fixture("rejected");
        let mut events = fixture.clone();
        events.extend(fixture.into_iter().map(|mut event| {
            event.sequence += 7;
            event
        }));
        let mut history = rebuild_history(&events);
        let calls: Vec<_> = history
            .iter()
            .flat_map(|message| &message.tool_calls)
            .collect();
        assert_eq!(calls.len(), 2);
        assert!(
            calls
                .iter()
                .all(|call| call.hosted && call.hosted_result.is_none())
        );
        assert_ne!(calls[0].id, calls[1].id);
        let mut before = history.clone();
        for message in &mut before {
            for call in &mut message.tool_calls {
                call.id = "hosted-web_search-failed".into();
                call.hosted = false;
            }
            if message.role == MessageRole::Tool {
                message.tool_call_id = Some("hosted-web_search-failed".into());
            }
        }
        assert_eq!(
            normalize_history(&mut before),
            RepairCount {
                synthesized: 1,
                dropped: 1
            }
        );
        assert_eq!(normalize_history(&mut history), RepairCount::default());
        assert_eq!(
            history
                .iter()
                .filter(|message| message.role == MessageRole::Tool && message.is_error)
                .count(),
            2
        );
    }

    #[test]
    fn hosted_metadata_cannot_manufacture_a_call_or_mismatch_a_result() {
        let mut events = hosted_fixture("hosted");
        // A server result whose real call is missing remains a genuine orphan.
        events.remove(1);
        let mut history = rebuild_history(&events);
        assert_eq!(
            normalize_history(&mut history),
            RepairCount {
                synthesized: 0,
                dropped: 1
            }
        );
        let mut events = hosted_fixture("hosted");
        events[2].metadata.as_mut().unwrap()["server_tool_results"][0]["tool_use_id"] =
            serde_json::json!("different-id");
        let mut history = rebuild_history(&events);
        assert!(!history[1].tool_calls[0].hosted);
        assert_eq!(history[2].content, events[2].content);
        assert_eq!(normalize_history(&mut history), RepairCount::default());
    }

    #[test]
    fn stored_follow_up_preserves_parallel_tool_exchanges() {
        let events = stored_events();
        // Turn 2 starts at sequence 11; its provider request follows sequence 12.
        let mut history = rebuild_history(&events[..12]);
        let calls: Vec<_> = history.iter().flat_map(|m| &m.tool_calls).collect();
        assert_eq!(calls.len(), 4, "all prior assistant calls must be replayed");
        assert_eq!(calls[1].name, "web_fetch");
        assert_eq!(calls[2].name, "web_fetch");
        let parallel = history.iter().find(|m| m.tool_calls.len() == 2).unwrap();
        assert_eq!(
            parallel.tool_calls[0].id,
            events[3].tool_use_id.as_deref().unwrap()
        );
        assert_eq!(
            parallel.tool_calls[1].id,
            events[4].tool_use_id.as_deref().unwrap()
        );
        assert_eq!(
            parallel.tool_calls[0].arguments,
            events[3].tool_input.as_ref().unwrap().to_string()
        );
        assert_eq!(normalize_history(&mut history), RepairCount::default());
        assert_eq!(
            history
                .iter()
                .filter(|m| m.role == MessageRole::Tool)
                .count(),
            4
        );
        for result in history.iter().filter(|m| m.role == MessageRole::Tool) {
            let row = events
                .iter()
                .find(|event| {
                    event.event_type == EventType::ToolResult
                        && event.tool_use_id == result.tool_call_id
                })
                .unwrap();
            assert_eq!(result.content, row.content);
            assert_eq!(
                result.is_error,
                row.metadata.as_ref().unwrap()["is_error"]
                    .as_bool()
                    .unwrap()
            );
        }
        assert_eq!(history.last().unwrap().role, MessageRole::User);
    }

    #[test]
    fn stored_session_repair_counts_before_and_after() {
        let events = stored_events();
        for (prefix, expected_drops) in [(12, 4), (21, 8)] {
            // The pre-fix builder skipped ToolUse rows and used tool_name as
            // the result ID. Reproduce that projection on the same stored rows.
            let mut before: Vec<_> = events[..prefix]
                .iter()
                .filter_map(|row| match row.event_type {
                    EventType::Message => Some(if row.role == Some(Role::User) {
                        crate::types::ChatMessage::user(&row.content)
                    } else {
                        crate::types::ChatMessage::assistant(&row.content)
                    }),
                    EventType::ToolResult => Some(crate::types::ChatMessage::tool_result(
                        row.tool_name.as_deref().unwrap(),
                        &row.content,
                    )),
                    _ => None,
                })
                .collect();
            assert_eq!(
                normalize_history(&mut before),
                RepairCount {
                    synthesized: 0,
                    dropped: expected_drops
                }
            );
            let mut after = rebuild_history(&events[..prefix]);
            assert_eq!(normalize_history(&mut after), RepairCount::default());
            assert_eq!(
                after.iter().flat_map(|m| &m.tool_calls).count(),
                expected_drops
            );
        }
    }

    #[test]
    fn genuine_orphan_still_drops_and_interrupted_call_is_synthesized() {
        let mut events = stored_events();
        events[2].tool_use_id = Some("genuine-orphan".into());
        let mut history = rebuild_history(&events[..12]);
        assert_eq!(
            normalize_history(&mut history),
            RepairCount {
                synthesized: 1,
                dropped: 1
            }
        );
        let repaired = history
            .iter()
            .find(|m| m.tool_call_id == events[1].tool_use_id)
            .unwrap();
        assert_eq!(repaired.content, "aborted");
        assert!(repaired.is_error);
        assert_eq!(history.iter().flat_map(|m| &m.tool_calls).count(), 4);
    }

    #[test]
    fn reasoning_only_assistant_keeps_its_parallel_calls() {
        let mut events = stored_events();
        let mut thinking = events[0].clone();
        thinking.event_type = EventType::Thinking;
        thinking.content = "check both sources".into();
        let mut assistant = events[9].clone();
        assistant.content.clear();
        assistant.metadata = Some(Box::new(serde_json::json!({"reasoning_details": [
            {"type": "reasoning.text", "text": "check both sources"}
        ]})));
        events.splice(3..3, [thinking, assistant]);
        let mut history = rebuild_history(&events[..14]);
        let parallel = history.iter().find(|m| m.tool_calls.len() == 2).unwrap();
        assert_eq!(parallel.reasoning.as_deref(), Some("check both sources"));
        assert_eq!(parallel.reasoning_details.as_ref().unwrap().len(), 1);
        assert_eq!(normalize_history(&mut history), RepairCount::default());
    }

    #[test]
    fn missing_call_identity_does_not_fabricate_a_match() {
        let mut events = stored_events();
        events[1].tool_use_id = None;
        let mut history = rebuild_history(&events[..12]);
        assert_eq!(
            normalize_history(&mut history),
            RepairCount {
                synthesized: 0,
                dropped: 1
            }
        );
        assert_eq!(history.iter().flat_map(|m| &m.tool_calls).count(), 3);
    }

    #[test]
    fn many_exchanges_rebuild_without_searching_prior_calls() {
        let fixture = stored_events();
        let mut events = vec![fixture[0].clone()];
        for index in 0..4096 {
            let id = format!("call_{index}");
            let mut call = fixture[1].clone();
            call.tool_use_id = Some(id.clone());
            let mut result = fixture[2].clone();
            result.tool_use_id = Some(id);
            events.extend([call, result]);
        }
        let mut history = rebuild_history(&events);
        assert_eq!(history.len(), events.len());
        assert_eq!(history.iter().flat_map(|m| &m.tool_calls).count(), 4096);
        assert_eq!(normalize_history(&mut history), RepairCount::default());
    }
}
