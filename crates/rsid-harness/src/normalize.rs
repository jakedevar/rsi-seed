//! Repair incomplete tool exchanges before sending conversation history to a provider.

use super::types::{ChatMessage, MessageRole};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct RepairCount {
    pub synthesized: usize,
    pub dropped: usize,
}

/// How many repaired messages a report names; the rest are only counted (#1246).
pub const MAX_REPAIR_DETAILS: usize = 8;

/// What the repair did to one message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairAction {
    Dropped,
    Synthesized,
}

/// Why a message was repaired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairReason {
    /// A tool result whose call id matches no assistant tool call.
    OrphanResult,
    /// A second result for a call id that already had one; the first is kept.
    DuplicateResult,
    /// An assistant tool call with no result; an "aborted" error result was added.
    MissingResultSynthesized,
}

impl RepairAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dropped => "dropped",
            Self::Synthesized => "synthesized",
        }
    }
}

impl RepairReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OrphanResult => "orphan_result",
            Self::DuplicateResult => "duplicate_result",
            Self::MissingResultSynthesized => "missing_result_synthesized",
        }
    }
}

/// One repaired message: what happened, to which role and call, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairDetail {
    pub action: RepairAction,
    pub role: MessageRole,
    pub tool_call_id: String,
    /// The owning call's tool name when a call with that id exists.
    pub tool_name: Option<String>,
    pub reason: RepairReason,
}

impl RepairDetail {
    /// The JSON the `history_repaired` stream event carries for this entry.
    pub fn to_json(&self) -> Value {
        json!({
            "action": self.action.as_str(),
            "role": match self.role {
                MessageRole::System => "system",
                MessageRole::User => "user",
                MessageRole::Assistant => "assistant",
                MessageRole::Tool => "tool",
            },
            "tool_call_id": self.tool_call_id,
            "tool_name": self.tool_name,
            "reason": self.reason.as_str(),
        })
    }
}

/// Counts plus the bounded per-message detail of one repair pass.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RepairReport {
    pub counts: RepairCount,
    /// The first [`MAX_REPAIR_DETAILS`] repairs in the order they were made.
    pub details: Vec<RepairDetail>,
}

impl RepairReport {
    /// Every repair made, named or not.
    pub fn total(&self) -> usize {
        self.counts.synthesized + self.counts.dropped
    }

    fn record(&mut self, detail: RepairDetail) {
        match detail.action {
            RepairAction::Dropped => self.counts.dropped += 1,
            RepairAction::Synthesized => self.counts.synthesized += 1,
        }
        if self.details.len() < MAX_REPAIR_DETAILS {
            self.details.push(detail);
        }
    }

    /// The `history_repaired` event payload. The two counts keep their old
    /// keys for existing readers; `total` and `details` are additive.
    pub fn event_data(&self) -> Value {
        json!({
            "synthesized": self.counts.synthesized,
            "dropped": self.counts.dropped,
            "total": self.total(),
            "details": self.details.iter().map(RepairDetail::to_json).collect::<Vec<_>>(),
        })
    }

    /// One bounded line for the tracing log.
    pub fn summary(&self) -> String {
        let named = self
            .details
            .iter()
            .map(|d| {
                format!(
                    "{} {} {} ({})",
                    d.action.as_str(),
                    d.tool_call_id,
                    d.tool_name.as_deref().unwrap_or("unknown tool"),
                    d.reason.as_str()
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        let hidden = self.total().saturating_sub(self.details.len());
        if hidden == 0 {
            named
        } else {
            format!("{named}; +{hidden} more")
        }
    }
}

/// Model-note decision (#1246): the model is deliberately NOT sent a note when
/// a message is dropped. A dropped message is a tool result with no owning call
/// in the history (the model never issued that call, so it is not waiting on
/// anything) or a duplicate of a result already kept. A missing result is the
/// case the model can see: the synthesized `aborted` error result is its
/// signal. A note would insert a message into the conversation, changing its
/// semantics and the provider prefix on every repaired turn, so the repair
/// stays visible to the operator (System row, event metadata, tracing).
///
/// Algorithm adapted from OpenAI Codex CLI (Apache-2.0), codex-rs/core/src/context_manager/normalize.rs @ f5f08c54.
#[allow(clippy::doc_markdown)] // Keep the required upstream attribution verbatim.
pub fn normalize_history(history: &mut Vec<ChatMessage>) -> RepairCount {
    normalize_history_report(history).counts
}

/// [`normalize_history`] plus the bounded per-message detail of what changed.
pub fn normalize_history_report(history: &mut Vec<ChatMessage>) -> RepairReport {
    let call_names: HashMap<String, String> = history
        .iter()
        .flat_map(|message| {
            message
                .tool_calls
                .iter()
                .map(|call| (call.id.clone(), call.name.clone()))
        })
        .collect();
    let mut seen_results = HashSet::new();
    let mut report = RepairReport::default();
    let mut filtered = Vec::with_capacity(history.len());

    for message in history.drain(..) {
        if message.role == MessageRole::Tool {
            let call_id = message.tool_call_id.as_deref().unwrap_or_default();
            let reason = if !call_names.contains_key(call_id) {
                tracing::warn!(call_id, "dropping orphan tool result");
                Some(RepairReason::OrphanResult)
            } else if !seen_results.insert(call_id.to_owned()) {
                Some(RepairReason::DuplicateResult)
            } else {
                None
            };
            if let Some(reason) = reason {
                report.record(RepairDetail {
                    action: RepairAction::Dropped,
                    role: message.role,
                    tool_call_id: call_id.to_owned(),
                    tool_name: call_names.get(call_id).cloned(),
                    reason,
                });
                continue;
            }
        }
        filtered.push(message);
    }

    let mut results: HashMap<String, ChatMessage> = filtered
        .iter()
        .filter(|message| message.role == MessageRole::Tool)
        .filter_map(|message| {
            message
                .tool_call_id
                .as_ref()
                .map(|call_id| (call_id.clone(), message.clone()))
        })
        .collect();
    let mut repaired = Vec::with_capacity(filtered.len());
    for message in filtered {
        if message.role == MessageRole::Tool {
            continue;
        }
        if message.role == MessageRole::Assistant {
            let calls = message.tool_calls.clone();
            repaired.push(message);
            for call in calls {
                if let Some(result) = results.remove(&call.id) {
                    repaired.push(result);
                } else {
                    report.record(RepairDetail {
                        action: RepairAction::Synthesized,
                        role: MessageRole::Tool,
                        tool_call_id: call.id.clone(),
                        tool_name: Some(call.name.clone()),
                        reason: RepairReason::MissingResultSynthesized,
                    });
                    repaired.push(ChatMessage::tool_error_result(call.id, "aborted"));
                }
            }
        } else {
            repaired.push(message);
        }
    }
    *history = repaired;
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ToolCall;

    fn assistant(ids: &[&str]) -> ChatMessage {
        let mut message = ChatMessage::assistant("calling");
        message.tool_calls = ids
            .iter()
            .map(|id| ToolCall {
                id: (*id).into(),
                name: "test".into(),
                arguments: "{}".into(),
                hosted: false,
                hosted_result: None,
            })
            .collect();
        message
    }

    fn signature(history: &[ChatMessage]) -> Vec<(MessageRole, String, Option<String>)> {
        history
            .iter()
            .map(|m| (m.role, m.content.clone(), m.tool_call_id.clone()))
            .collect()
    }

    #[test]
    fn orphan_call_gets_aborted_result_after_assistant() {
        let mut history = vec![assistant(&["a"]), ChatMessage::user("next")];
        assert_eq!(normalize_history(&mut history).synthesized, 1);
        assert_eq!(history[1].tool_call_id.as_deref(), Some("a"));
        assert_eq!(history[1].content, "aborted");
        assert!(history[1].is_error);
        assert_eq!(history[2].content, "next");
    }

    #[test]
    fn orphan_result_is_dropped() {
        let mut history = vec![ChatMessage::tool_result("lost", "output")];
        assert_eq!(normalize_history(&mut history).dropped, 1);
        assert!(history.is_empty());
    }

    #[test]
    fn parallel_calls_with_all_results_are_kept_in_order() {
        // #1049: a valid parallel exchange — one assistant message, several
        // results, each id paired — must survive repair untouched.
        let mut history = vec![
            assistant(&["call_a", "call_b"]),
            ChatMessage::tool_result("call_a", "first"),
            ChatMessage::tool_result("call_b", "second"),
            ChatMessage::user("next"),
        ];
        assert_eq!(normalize_history(&mut history), RepairCount::default());
        assert_eq!(history.len(), 4);
        assert_eq!(history[1].tool_call_id.as_deref(), Some("call_a"));
        assert_eq!(history[2].tool_call_id.as_deref(), Some("call_b"));
    }

    #[test]
    fn parallel_calls_keep_call_order_with_missing_result() {
        let mut history = vec![
            assistant(&["a", "b"]),
            ChatMessage::tool_result("b", "real"),
        ];
        assert_eq!(normalize_history(&mut history).synthesized, 1);
        assert_eq!(history[1].tool_call_id.as_deref(), Some("a"));
        assert_eq!(history[1].content, "aborted");
        assert_eq!(history[2].tool_call_id.as_deref(), Some("b"));
        assert_eq!(history[2].content, "real");
    }

    #[test]
    fn duplicate_result_keeps_first() {
        let mut history = vec![
            assistant(&["a"]),
            ChatMessage::tool_result("a", "first"),
            ChatMessage::tool_result("a", "second"),
        ];
        assert_eq!(normalize_history(&mut history).dropped, 1);
        assert_eq!(history.len(), 2);
        assert_eq!(history[1].content, "first");
    }

    #[test]
    fn normalization_is_idempotent() {
        let mut history = vec![
            assistant(&["a", "b"]),
            ChatMessage::tool_result("b", "real"),
            ChatMessage::tool_result("lost", "orphan"),
        ];
        normalize_history(&mut history);
        let once = signature(&history);
        assert_eq!(normalize_history(&mut history), RepairCount::default());
        assert_eq!(signature(&history), once);
    }

    #[test]
    fn late_error_result_is_relocated_with_error_flag() {
        let mut result = ChatMessage::tool_error_result("a", "failed");
        result.is_error = true;
        let mut history = vec![assistant(&["a"]), ChatMessage::user("middle"), result];

        normalize_history(&mut history);

        assert_eq!(history[1].tool_call_id.as_deref(), Some("a"));
        assert!(history[1].is_error);
        assert_eq!(history[2].content, "middle");
    }

    #[test]
    fn mixed_interleaving_moves_late_result_after_call_block() {
        let mut history = vec![
            ChatMessage::system("system"),
            assistant(&["a", "b"]),
            ChatMessage::tool_result("b", "b real"),
            ChatMessage::user("middle"),
            ChatMessage::tool_result("a", "a real"),
            assistant(&["c"]),
            ChatMessage::user("end"),
        ];
        assert_eq!(normalize_history(&mut history).synthesized, 1);
        assert_eq!(history[0].content, "system");
        assert_eq!(history[1].role, MessageRole::Assistant);
        assert_eq!(history[2].tool_call_id.as_deref(), Some("a"));
        assert_eq!(history[2].content, "a real");
        assert_eq!(history[3].tool_call_id.as_deref(), Some("b"));
        assert_eq!(history[3].content, "b real");
        assert_eq!(history[4].content, "middle");
        assert_eq!(history[6].tool_call_id.as_deref(), Some("c"));
        assert_eq!(history[7].content, "end");
    }

    #[test]
    fn report_names_orphan_result_call_id_and_reason() {
        let mut history = vec![ChatMessage::tool_result("lost", "output")];
        let report = normalize_history_report(&mut history);
        assert_eq!(report.counts.dropped, 1);
        assert_eq!(
            report.details,
            vec![RepairDetail {
                action: RepairAction::Dropped,
                role: MessageRole::Tool,
                tool_call_id: "lost".into(),
                tool_name: None,
                reason: RepairReason::OrphanResult,
            }]
        );
        let data = report.event_data();
        assert_eq!(data["details"][0]["tool_call_id"], "lost");
        assert_eq!(data["details"][0]["reason"], "orphan_result");
        assert_eq!(data["synthesized"], 0);
        assert_eq!(data["dropped"], 1);
        assert_eq!(data["total"], 1);
    }

    #[test]
    fn report_names_duplicate_and_synthesized_with_tool_name() {
        let mut history = vec![
            assistant(&["a", "b"]),
            ChatMessage::tool_result("a", "first"),
            ChatMessage::tool_result("a", "second"),
        ];
        let report = normalize_history_report(&mut history);
        assert_eq!(
            report.counts,
            RepairCount {
                synthesized: 1,
                dropped: 1
            }
        );
        assert_eq!(report.details[0].reason, RepairReason::DuplicateResult);
        assert_eq!(report.details[0].tool_name.as_deref(), Some("test"));
        assert_eq!(report.details[1].action, RepairAction::Synthesized);
        assert_eq!(report.details[1].tool_call_id, "b");
        assert_eq!(
            report.details[1].reason,
            RepairReason::MissingResultSynthesized
        );
    }

    #[test]
    fn report_is_bounded_to_eight_details_plus_total() {
        let mut history: Vec<ChatMessage> = (0..11)
            .map(|i| ChatMessage::tool_result(format!("lost{i}"), "x"))
            .collect();
        let report = normalize_history_report(&mut history);
        assert_eq!(report.counts.dropped, 11);
        assert_eq!(report.details.len(), MAX_REPAIR_DETAILS);
        assert_eq!(report.details[7].tool_call_id, "lost7");
        assert_eq!(report.total(), 11);
        let data = report.event_data();
        assert_eq!(data["details"].as_array().unwrap().len(), 8);
        assert_eq!(data["total"], 11);
        assert!(
            report.summary().ends_with("; +3 more"),
            "{}",
            report.summary()
        );
    }

    #[test]
    fn clean_history_reports_nothing() {
        let mut history = vec![
            assistant(&["a"]),
            ChatMessage::tool_result("a", "ok"),
            ChatMessage::user("next"),
        ];
        let report = normalize_history_report(&mut history);
        assert_eq!(report, RepairReport::default());
        assert_eq!(report.total(), 0);
        assert_eq!(history.len(), 3);
    }
}
