//! #9761: what a turn says about its own failure, and the event types the
//! daemon does not know.
//!
//! A reason is kept only from a failure that ends the turn: the provider's own
//! terminal error, or else how it exited, with the last lines of its stderr
//! when the model had produced nothing yet. The text is shown, never read to
//! decide anything: the class comes from the event's typed fields.

use std::collections::BTreeMap;

use rsi_common::process_error::{metadata, redact};
use rsi_common::types::{ConversationEvent, EventType};
use rsid_core::terminal_cause::PROVIDER_ERROR_PREFIX;
use rsid_store::store_support::provider_defaults::HARNESS_PROVIDER_STOP_REASON_PREFIX;
use serde_json::Value;
use uuid::Uuid;

use crate::claude::StreamEvent;
use crate::provider::UNRECOGNIZED_PROVIDER_EVENT;

/// The most characters of one reason that are kept: its head and tail.
const TEXT_MAX_CHARS: usize = 4096;
/// The most lines of stderr a reason keeps.
const STDERR_LINES_MAX: usize = 20;
/// The longest class, source or event type name that is kept.
const NAME_MAX_CHARS: usize = 64;
/// The most unknown event types one turn names; the rest are only counted.
const UNKNOWN_TYPES_MAX: usize = 16;

const PROVIDER_EXIT: &str = "provider_exit";
const UNCLASSIFIED: &str = "unclassified";
/// Codex logs its tools' failures under this target. They are not its own.
const TOOL_LOG_TARGET: &str = "codex_core::tools";
/// Stream events that only a model's own output produces.
const MODEL_OUTPUT_EVENTS: [&str; 6] = [
    "assistant",
    "user",
    "tool_use",
    "tool_result",
    "thinking",
    "stream_event",
];

/// Why a turn failed, redacted and bounded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderFailure {
    /// The `provider_error:<class>` stop reason this failure gives a session.
    pub stop_reason: String,
    source: String,
    text: String,
}

impl ProviderFailure {
    /// The provider's own terminal error.
    fn reported(data: &Value) -> Self {
        let raw = match data.get("error").or_else(|| data.get("message")) {
            Some(Value::String(text)) => text.clone(),
            Some(value) => value
                .get("message")
                .and_then(Value::as_str)
                .map_or_else(|| value.to_string(), str::to_string),
            None => String::new(),
        };
        Self {
            stop_reason: stop_reason_of(data),
            source: name(data, "source").unwrap_or_else(|| "provider".into()),
            text: bounded(redact(&raw).trim()),
        }
    }

    /// The `System` row that keeps this reason in the session's record.
    pub fn row(&self, session_id: Uuid, sequence: &mut i32) -> ConversationEvent {
        let class = self
            .stop_reason
            .strip_prefix(PROVIDER_ERROR_PREFIX)
            .unwrap_or(&self.stop_reason);
        let text = if self.text.is_empty() {
            "the provider gave no reason"
        } else {
            &self.text
        };
        let mut row = system_row(
            session_id,
            sequence,
            format!("provider error {class} ({}): {text}", self.source),
        );
        row.metadata = Some(Box::new(metadata(&self.source, true, &self.stop_reason)));
        row
    }
}

/// A printable name from the event's `key`.
fn name(data: &Value, key: &str) -> Option<String> {
    let name = data.get(key)?.as_str()?;
    let plain = !name.is_empty()
        && name.len() <= NAME_MAX_CHARS
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    (plain && redact(name) == name).then(|| name.to_string())
}

/// The class the provider's typed fields state.
fn stop_reason_of(data: &Value) -> String {
    let class = name(data, "error_class");
    if let (Some("harness"), Some(class), Some(detail)) = (
        data.get("source").and_then(Value::as_str),
        class.as_deref(),
        name(data, "detail_code"),
    ) {
        return format!("{HARNESS_PROVIDER_STOP_REASON_PREFIX}{class}:{detail}");
    }
    format!(
        "{PROVIDER_ERROR_PREFIX}{}",
        class.as_deref().unwrap_or(UNCLASSIFIED)
    )
}

/// The last lines of `stderr` that are the provider's own: a tool's log record
/// and the lines that continue it are left out.
fn stderr_tail(stderr: &str) -> String {
    let text = redact(stderr);
    let mut in_tool_record = false;
    let mut lines = Vec::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let starts_record = line.starts_with("Error")
            || line.get(..5).is_some_and(|start| {
                start.ends_with('-') && start[..4].bytes().all(|b| b.is_ascii_digit())
            });
        if line.contains(TOOL_LOG_TARGET) {
            in_tool_record = true;
        } else if starts_record {
            in_tool_record = false;
        }
        if !in_tool_record {
            lines.push(line);
        }
    }
    lines[lines.len().saturating_sub(STDERR_LINES_MAX)..].join("\n")
}

fn bounded(text: &str) -> String {
    let count = text.chars().count();
    if count <= TEXT_MAX_CHARS {
        return text.to_string();
    }
    let kept = TEXT_MAX_CHARS / 2;
    let head: String = text.chars().take(kept).collect();
    let tail: String = text.chars().skip(count - kept).collect();
    format!(
        "{head}\n[... {} characters omitted ...]\n{tail}",
        count - 2 * kept
    )
}

fn system_row(session_id: Uuid, sequence: &mut i32, content: String) -> ConversationEvent {
    *sequence += 1;
    ConversationEvent {
        id: 0,
        session_id,
        sequence: *sequence,
        event_type: EventType::System,
        role: None,
        content: format!("[{}] {content}", rsi_common::identity::DAEMON_BINARY),
        tool_name: None,
        tool_input: None,
        created_at: chrono::Utc::now(),
        offload_id: None,
        tool_use_id: None,
        metadata: None,
    }
}

/// What one turn's stream has said so far about going wrong.
#[derive(Debug, Default)]
pub struct TurnDiagnostics {
    reported: Option<ProviderFailure>,
    stderr: String,
    model_output: bool,
    unknown: BTreeMap<String, u64>,
    unnamed: u64,
}

impl TurnDiagnostics {
    pub fn observe(&mut self, event: &StreamEvent) {
        if MODEL_OUTPUT_EVENTS.contains(&event.event_type.as_str()) {
            self.model_output = true;
        }
        if event.event_type != "process_error" {
            return;
        }
        if event.data.get("terminal").and_then(Value::as_bool) == Some(true) {
            self.reported = Some(ProviderFailure::reported(&event.data));
        } else if event.data.get("source").and_then(Value::as_str) == Some("stderr")
            && let Some(text) = event.data.get("error").and_then(Value::as_str)
        {
            self.stderr.push_str(text);
            self.stderr.push('\n');
        }
    }

    /// Why the turn failed. Ask only for a turn that failed on its own: one
    /// that was interrupted or ran out of time has no provider reason.
    #[must_use]
    pub fn failure(&self, exit_code: Option<i32>) -> Option<ProviderFailure> {
        if let Some(reported) = &self.reported {
            return Some(reported.clone());
        }
        let stderr = if self.model_output {
            String::new()
        } else {
            stderr_tail(&self.stderr)
        };
        let exit = match exit_code {
            Some(0) if stderr.is_empty() => return None,
            None if stderr.is_empty() => return None,
            Some(code) => format!("the provider exited with code {code}"),
            None => "the provider ended with no exit code".to_string(),
        };
        let text = if stderr.is_empty() {
            exit
        } else {
            format!("{exit}\n{stderr}")
        };
        Some(ProviderFailure {
            stop_reason: format!("{PROVIDER_ERROR_PREFIX}{PROVIDER_EXIT}"),
            source: "exit".into(),
            text: bounded(&text),
        })
    }

    /// Count one event whose type the daemon does not know.
    pub fn unrecognized(&mut self, event: &StreamEvent) {
        let raw = if event.event_type == UNRECOGNIZED_PROVIDER_EVENT {
            event.data.get("type").and_then(Value::as_str).unwrap_or("")
        } else {
            &event.event_type
        };
        let name: String = redact(raw).chars().take(NAME_MAX_CHARS).collect();
        if let Some(count) = self.unknown.get_mut(&name) {
            *count += 1;
        } else if self.unknown.len() < UNKNOWN_TYPES_MAX {
            tracing::warn!(event_type = %name, "unrecognized stream event type");
            self.unknown.insert(name, 1);
        } else {
            self.unnamed += 1;
        }
    }

    /// One row per unknown event type, with how often the turn sent it.
    pub fn unrecognized_rows(
        &self,
        session_id: Uuid,
        sequence: &mut i32,
    ) -> Vec<ConversationEvent> {
        let events = |count: u64| if count == 1 { "event" } else { "events" };
        let named = self.unknown.iter().map(|(name, &count)| {
            format!(
                "unrecognized stream event type {name:?} ({count} {})",
                events(count)
            )
        });
        let unnamed = (self.unnamed > 0).then(|| {
            format!(
                "unrecognized stream event types beyond the first {UNKNOWN_TYPES_MAX} \
                 ({} {})",
                self.unnamed,
                events(self.unnamed)
            )
        });
        named
            .chain(unnamed)
            .map(|content| system_row(session_id, sequence, content))
            .collect()
    }
}
