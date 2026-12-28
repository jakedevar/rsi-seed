//! #9761: what a turn says about its own failure: the provider's
//! `process_error` events and the event types the daemon does not know.

use std::collections::BTreeMap;

use rsi_common::process_error::{metadata, redact};
use rsi_common::types::{ConversationEvent, EventType};
use rsid_core::terminal_cause::PROVIDER_ERROR_PREFIX;
use rsid_store::store_support::provider_defaults::{
    HARNESS_PROVIDER_STOP_REASON_PREFIX, classify_provider_auth_text, model_unavailable_in_text,
    model_unavailable_stop_reason,
};
use serde_json::Value;
use uuid::Uuid;

use crate::claude::StreamEvent;
use crate::codex::{CODEX_STORAGE_FULL_ERROR_CLASS, CODEX_USAGE_LIMIT_ERROR_CLASS};
use crate::provider::UNRECOGNIZED_PROVIDER_EVENT;

/// The most characters of one error text that are kept: its head and tail.
const TEXT_MAX_CHARS: usize = 4096;
/// The longest class, source or event type name that is kept.
const NAME_MAX_CHARS: usize = 64;
/// The most unknown event types one turn names; the rest are only counted.
const UNKNOWN_TYPES_MAX: usize = 16;

const SANDBOX_DENIED: &str = "sandbox_denied";
const PROVIDER_CRASHED: &str = "provider_crashed";
const UNCLASSIFIED: &str = "unclassified";

/// Lowercase text that names a failure no provider classifies itself.
const SANDBOX_MARKERS: [&str; 7] = [
    "operation not permitted",
    "sandbox-exec",
    "sandbox_apply",
    "sandbox denied",
    "denied by sandbox",
    "seatbelt",
    "landlock",
];
const CRASH_MARKERS: [&str; 4] = [
    "panicked at",
    "segmentation fault",
    "fatal runtime error",
    "stack overflow",
];

/// One `process_error`, redacted, bounded and classified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessError {
    /// The `provider_error:<class>` stop reason this error gives a session.
    pub stop_reason: String,
    source: String,
    terminal: bool,
    text: String,
}

impl ProcessError {
    pub fn from_stream(event: &StreamEvent) -> Self {
        let data = &event.data;
        let raw = match data.get("error").or_else(|| data.get("message")) {
            Some(Value::String(text)) => text.clone(),
            Some(value) => value
                .get("message")
                .and_then(Value::as_str)
                .map_or_else(|| value.to_string(), str::to_string),
            None => String::new(),
        };
        // Redact the whole text before it is classified or cut: a class may
        // quote it, and a cut could leave part of a credential.
        let text = redact(&printable(&raw));
        Self {
            stop_reason: stop_reason_of(data, &text),
            source: name(data, "source").unwrap_or_else(|| "provider".into()),
            terminal: data.get("terminal").and_then(Value::as_bool) == Some(true),
            text: bounded(&text),
        }
    }

    fn is_classified(&self) -> bool {
        self.stop_reason.strip_prefix(PROVIDER_ERROR_PREFIX) != Some(UNCLASSIFIED)
    }

    /// The `System` row that keeps this error in the session's record.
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
        row.metadata = Some(Box::new(metadata(
            &self.source,
            self.terminal,
            &self.stop_reason,
        )));
        row
    }
}

/// A known credential-free, printable name from the event's `key`.
fn name(data: &Value, key: &str) -> Option<String> {
    let name = data.get(key)?.as_str()?;
    let plain = !name.is_empty()
        && name.len() <= NAME_MAX_CHARS
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    (plain && redact(name) == name).then(|| name.to_string())
}

/// The class, most specific first: an identity the provider states, then what
/// the text says of the login, the model or the sandbox, then the provider's
/// broader class, then a crash.
fn stop_reason_of(data: &Value, text: &str) -> String {
    let typed = |class: &str| format!("{PROVIDER_ERROR_PREFIX}{class}");
    let class = name(data, "error_class");
    if let Some(class) = class.as_deref()
        && [
            CODEX_USAGE_LIMIT_ERROR_CLASS,
            CODEX_STORAGE_FULL_ERROR_CLASS,
        ]
        .contains(&class)
    {
        return typed(class);
    }
    if let (Some("harness"), Some(class), Some(detail)) = (
        data.get("source").and_then(Value::as_str),
        class.as_deref(),
        name(data, "detail_code"),
    ) {
        return format!("{HARNESS_PROVIDER_STOP_REASON_PREFIX}{class}:{detail}");
    }
    if let Some(auth) = classify_provider_auth_text(text) {
        return auth.stop_reason().to_string();
    }
    if let Some(model) = model_unavailable_in_text(text) {
        return model_unavailable_stop_reason(&model);
    }
    let lower = text.to_ascii_lowercase();
    let says = |markers: &[&str]| markers.iter().any(|marker| lower.contains(marker));
    if says(&SANDBOX_MARKERS) {
        typed(SANDBOX_DENIED)
    } else if let Some(class) = class.as_deref() {
        typed(class)
    } else if says(&CRASH_MARKERS) {
        typed(PROVIDER_CRASHED)
    } else {
        typed(UNCLASSIFIED)
    }
}

fn printable(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect::<String>()
        .trim()
        .to_string()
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
    failure: Option<ProcessError>,
    unknown: BTreeMap<String, u64>,
    unnamed: u64,
}

impl TurnDiagnostics {
    /// Keep the error that best explains the turn: a terminal one over a
    /// warning, then a classified one, then the latest.
    pub fn observe(&mut self, event: &StreamEvent) {
        if event.event_type != "process_error" {
            return;
        }
        let next = ProcessError::from_stream(event);
        let rank = |error: &ProcessError| (error.terminal, error.is_classified());
        if self.failure.as_ref().is_none_or(|f| rank(&next) >= rank(f)) {
            self.failure = Some(next);
        }
    }

    /// The stop reason a failed turn takes from its provider's error, when the
    /// provider's own result named nothing better than `current`.
    pub fn stop_reason(&self, current: Option<&str>) -> Option<String> {
        let failure = self.failure.as_ref()?;
        let replaces = match current {
            None | Some("success") => true,
            Some("error_during_execution") => failure.is_classified(),
            Some(_) => false,
        };
        replaces.then(|| failure.stop_reason.clone())
    }

    /// Count one event whose type the daemon does not know.
    pub fn unrecognized(&mut self, event: &StreamEvent) {
        let raw = if event.event_type == UNRECOGNIZED_PROVIDER_EVENT {
            event.data.get("type").and_then(Value::as_str).unwrap_or("")
        } else {
            &event.event_type
        };
        let name: String = redact(&printable(raw))
            .chars()
            .take(NAME_MAX_CHARS)
            .collect();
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
