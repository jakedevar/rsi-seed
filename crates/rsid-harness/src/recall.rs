//! #7515: recall over the session's own history, slice 1.
//!
//! A `reset` compaction (#7487) drops every earlier tool result. With a
//! [`RecallArchive`] the loop keeps what the reset dropped as numbered events,
//! names their range in the recap the next request carries, and the `recall`
//! tool ([`crate::tools::recall`]) searches or range-reads them and reads the
//! session's own stored outputs by handle.
//!
//! The archive is opt-in: the loop archives only when
//! [`LoopTools::recall_archive`](crate::ports::LoopTools::recall_archive)
//! returns one, and a run without it sends the same requests as before. It is
//! held in memory by the run that owns it, so it belongs to one session by
//! construction and is bounded by [`ARCHIVE_CAP_BYTES`], oldest events first
//! out. It holds only text the conversation already carried.

use crate::compaction::{CompactionRecord, leading_system_len};
use crate::types::{ChatMessage, MessageRole};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

/// The tool's name.
pub const RECALL_TOOL: &str = "recall";

/// Most bytes of event text one archive holds; the oldest events leave first.
pub const ARCHIVE_CAP_BYTES: usize = 8 * 1024 * 1024;

/// Appended to the recap prompt when the run has an archive, so the recap
/// points instead of copying. It rides the appended suffix, never the cached
/// prefix.
pub const RECAP_PROMPT_NOTE: &str = "\n\nAfter the reset the `recall` tool can search and \
range-read everything this reset drops and read this session's stored outputs by their handle. \
For detail you may need again, write the pointer (a stored-output handle, a phrase to search \
for, a file path with lines) instead of copying the content.";

/// A closed range of archived event numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct EventSpan {
    pub first: u64,
    pub last: u64,
}

/// Format: `keys[i]` names event `first + i`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchivedSpan {
    pub first: u64,
    pub last: u64,
    pub keys: Vec<String>,
}

impl ArchivedSpan {
    #[must_use]
    pub fn span(&self) -> EventSpan {
        EventSpan {
            first: self.first,
            last: self.last,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingEvent {
    role: MessageRole,
    tool: Option<String>,
    text: String,
    key: String,
}

/// Format: `r:<call id>` (tool result), `c:<first call id>` (calls tools), `<role letter>:<12 hex of SHA-256(text)>`.
fn event_key(message: &ChatMessage, text: &str) -> String {
    if message.role == MessageRole::Tool
        && let Some(id) = message.tool_call_id.as_deref()
    {
        return format!("r:{id}");
    }
    if let Some(call) = message.tool_calls.first() {
        return format!("c:{}", call.id);
    }
    let letter = match message.role {
        MessageRole::User => 'u',
        MessageRole::Assistant => 'a',
        MessageRole::System => 's',
        MessageRole::Tool => 't',
    };
    let hash: String = Sha256::digest(text.as_bytes())
        .iter()
        .take(6)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{letter}:{hash}")
}

#[must_use]
pub fn pending_events(dropped: &[ChatMessage]) -> Vec<PendingEvent> {
    let mut callers: HashMap<&str, &str> = HashMap::new();
    let mut pending = Vec::new();
    for message in dropped {
        for call in &message.tool_calls {
            callers.insert(call.id.as_str(), call.name.as_str());
        }
        let text = event_text(message);
        if text.trim().is_empty() {
            continue;
        }
        let tool = message
            .tool_call_id
            .as_deref()
            .and_then(|id| callers.get(id))
            .map(ToString::to_string);
        pending.push(PendingEvent {
            role: message.role,
            tool,
            key: event_key(message, &text),
            text,
        });
    }
    pending
}

impl PendingEvent {
    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }
}

/// One archived message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchivedEvent {
    /// The event's number: 1-based, in conversation order, never reused.
    pub event: u64,
    pub role: MessageRole,
    /// For a tool result, the tool that produced it, when its call was
    /// archived with it.
    pub tool: Option<String>,
    pub text: String,
}

impl ArchivedEvent {
    /// Where the text came from, as every excerpt names it.
    #[must_use]
    pub fn origin(&self) -> String {
        let kind = match (self.role, &self.tool) {
            (MessageRole::Tool, Some(tool)) => format!("tool result: {tool}"),
            (MessageRole::Tool, None) => "tool result".to_string(),
            (MessageRole::Assistant, _) => "assistant".to_string(),
            (MessageRole::User, _) => "user".to_string(),
            (MessageRole::System, _) => "system".to_string(),
        };
        format!("event {} ({kind})", self.event)
    }
}

/// Why a requested range holds nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotHeld {
    /// Nothing was archived in this run yet.
    Empty,
    /// The events were archived and have left the bounded archive.
    Evicted {
        first_held: u64,
    },
    /// The numbers are below this run's first event: an earlier run of the
    /// session archived them and its archive is gone.
    EarlierRun {
        first_held: u64,
    },
    /// The numbers are above the newest archived event.
    NotArchived {
        last: u64,
    },
    Unrestored,
}

/// One matching line of a search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecallHit {
    pub origin: String,
    pub event: u64,
    /// 1-based line inside the event.
    pub line: usize,
    pub text: String,
}

#[derive(Debug)]
struct Inner {
    events: VecDeque<ArchivedEvent>,
    /// The first number this run assigns.
    start: u64,
    /// The next number to assign.
    next: u64,
    bytes: usize,
    cap_bytes: usize,
    evicted_through: u64,
}

/// The messages compactions dropped in one run of one session, as numbered
/// events.
#[derive(Debug)]
pub struct RecallArchive {
    inner: Mutex<Inner>,
}

impl Default for RecallArchive {
    fn default() -> Self {
        Self::new()
    }
}

impl RecallArchive {
    #[must_use]
    pub fn new() -> Self {
        Self::resuming(0, ARCHIVE_CAP_BYTES)
    }

    /// An archive for a continued session whose earlier runs numbered events
    /// up to `archived_through` (the `last` of the newest
    /// `reset.archived_events` on the session's compaction rows), holding at
    /// most `cap_bytes`. Numbers are then never reused, so a pointer an earlier
    /// recap wrote resolves to "no longer available", never to another event.
    #[must_use]
    pub fn resuming(archived_through: u64, cap_bytes: usize) -> Self {
        let start = archived_through.saturating_add(1);
        Self {
            inner: Mutex::new(Inner {
                events: VecDeque::new(),
                start,
                next: start,
                bytes: 0,
                cap_bytes,
                evicted_through: 0,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Archive `dropped` in order and return the numbers they took; `None`
    /// when no message carried text.
    pub fn absorb(&self, dropped: &[ChatMessage]) -> Option<EventSpan> {
        self.absorb_pending(pending_events(dropped))
    }

    pub fn absorb_pending(&self, pending: Vec<PendingEvent>) -> Option<EventSpan> {
        let first = self.next_number();
        let numbered = pending
            .into_iter()
            .enumerate()
            .map(|(index, event)| (first + index as u64, event));
        self.absorb_numbered(numbered.collect());
        let next = self.next_number();
        (next > first).then(|| EventSpan {
            first,
            last: next - 1,
        })
    }

    pub fn absorb_numbered(&self, numbered: Vec<(u64, PendingEvent)>) {
        let mut inner = self.lock();
        for (
            event,
            PendingEvent {
                role, tool, text, ..
            },
        ) in numbered
        {
            if event < inner.next {
                continue;
            }
            inner.next = event + 1;
            inner.bytes += text.len();
            inner.events.push_back(ArchivedEvent {
                event,
                role,
                tool,
                text,
            });
        }
        // The newest event always stays, whatever its size.
        while inner.bytes > inner.cap_bytes && inner.events.len() > 1 {
            if let Some(evicted) = inner.events.pop_front() {
                inner.bytes -= evicted.text.len();
                inner.evicted_through = evicted.event;
            }
        }
    }

    #[must_use]
    pub fn next_number(&self) -> u64 {
        self.lock().next
    }

    pub fn reserve_through(&self, through: u64) {
        let mut inner = self.lock();
        inner.next = inner.next.max(through.saturating_add(1));
    }

    /// The events held now.
    #[must_use]
    pub fn held(&self) -> Option<EventSpan> {
        let inner = self.lock();
        Some(EventSpan {
            first: inner.events.front()?.event,
            last: inner.events.back()?.event,
        })
    }

    /// The held events numbered `first..=last`, or why none is held.
    ///
    /// # Errors
    /// [`NotHeld`] when the archive holds no event of the range.
    pub fn read(&self, first: u64, last: u64) -> Result<Vec<ArchivedEvent>, NotHeld> {
        let inner = self.lock();
        let found: Vec<ArchivedEvent> = inner
            .events
            .iter()
            .filter(|event| (first..=last).contains(&event.event))
            .cloned()
            .collect();
        if !found.is_empty() {
            return Ok(found);
        }
        let first_held = inner.events.front().map(|event| event.event);
        Err(if last < inner.start {
            NotHeld::EarlierRun {
                first_held: first_held.unwrap_or(inner.start),
            }
        } else if inner.next == inner.start {
            NotHeld::Empty
        } else if first >= inner.next {
            NotHeld::NotArchived {
                last: inner.next - 1,
            }
        } else if let Some(first_held) = first_held.filter(|_| last <= inner.evicted_through) {
            NotHeld::Evicted { first_held }
        } else {
            NotHeld::Unrestored
        })
    }

    /// The lines matching `pattern` in the held events (of `within` when
    /// given), oldest first, at most `limit`, and how many more matched.
    #[must_use]
    pub fn search(
        &self,
        pattern: &Regex,
        within: Option<EventSpan>,
        limit: usize,
    ) -> (Vec<RecallHit>, usize) {
        let inner = self.lock();
        let mut hits = Vec::new();
        let mut omitted = 0;
        for event in &inner.events {
            if within.is_some_and(|span| !(span.first..=span.last).contains(&event.event)) {
                continue;
            }
            for (index, line) in event.text.lines().enumerate() {
                if !pattern.is_match(line) {
                    continue;
                }
                if hits.len() < limit {
                    hits.push(RecallHit {
                        origin: event.origin(),
                        event: event.event,
                        line: index + 1,
                        text: line.to_string(),
                    });
                } else {
                    omitted += 1;
                }
            }
        }
        (hits, omitted)
    }
}

/// The text an event keeps of `message`: what the model saw, and the calls an
/// assistant message made. Thinking text is not kept.
fn event_text(message: &ChatMessage) -> String {
    let mut text = if message.role == MessageRole::Tool {
        message.visible_tool_text()
    } else {
        message.content.clone()
    };
    for call in &message.tool_calls {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&format!("[tool call {} {}]", call.name, call.arguments));
    }
    text
}

/// The same message: its role, text, the call it answers and the calls it
/// makes. Two assistant messages with no text differ by their calls (#7664).
fn same_message(left: &ChatMessage, right: &ChatMessage) -> bool {
    left.role == right.role
        && left.tool_call_id == right.tool_call_id
        && left.content == right.content
        && left.tool_calls.len() == right.tool_calls.len()
        && left
            .tool_calls
            .iter()
            .zip(&right.tool_calls)
            .all(|(l, r)| l.id == r.id && l.name == r.name && l.arguments == r.arguments)
}

/// The messages of `before`, after its leading system prompt, that `after` no
/// longer carries as they were, in order. A message a compaction rewrote (a cut
/// tool result) counts as dropped, so the archive keeps it whole.
///
/// A compaction keeps messages in their order and adds its own (the summary
/// marker, carried exchanges), so each message of `after` is matched to the
/// earliest message of `before` not yet passed: every kept message finds its
/// match, and one `after` added finds none and moves nothing.
#[must_use]
pub fn dropped_messages(before: &[ChatMessage], after: &[ChatMessage]) -> Vec<ChatMessage> {
    let body = &before[leading_system_len(before)..];
    let mut kept = vec![false; body.len()];
    let mut cursor = 0;
    for message in after {
        if let Some(offset) = body[cursor..]
            .iter()
            .position(|earlier| same_message(earlier, message))
        {
            kept[cursor + offset] = true;
            cursor += offset + 1;
        }
    }
    body.iter()
        .zip(kept)
        .filter(|(message, kept)| !kept && !crate::compaction_reset::is_recap_prompt(message))
        .map(|(message, _)| message.clone())
        .collect()
}

/// The line the recap carries for an archived span.
#[must_use]
pub fn pointer_note(span: EventSpan, held: EventSpan) -> String {
    // Earlier resets' events stay recallable, and the oldest may have left.
    let held_now = if held == span {
        String::new()
    } else {
        format!(" (the archive holds events {}-{})", held.first, held.last)
    };
    format!(
        "[harness] Recall: the conversation this reset dropped is archived as events {}-{}\
         {held_now}. Search it with `{RECALL_TOOL}` {{\"query\":\"...\"}}, read a range with \
         {{\"events\":\"a:b\"}}, and read a stored output with {{\"handle\":\"...\"}}. Recall \
         returns what was said or observed then: check the file or run the command again when \
         it may have changed since.",
        span.first, span.last
    )
}

// #7958: a kept tool result the compaction cut names the event that holds it whole.
fn address_cut_results(history: &mut [ChatMessage], pending: &[PendingEvent], first: u64) {
    for message in history {
        if message.role != MessageRole::Tool {
            continue;
        }
        let Some(id) = message.tool_call_id.as_deref() else {
            continue;
        };
        let key = format!("r:{id}");
        let addressed = (first..)
            .zip(pending)
            .filter(|(_, event)| event.key == key)
            .find_map(|(number, event)| {
                let arguments = serde_json::json!({ "events": number.to_string() });
                let address = format!("{RECALL_TOOL} {arguments}");
                crate::compaction::address_cut_result(&message.content, &event.text, &address)
            });
        if let Some(content) = addressed {
            message.content = content;
        }
    }
}

/// After the recap step compacted `before` into `history`: archive what was
/// dropped, name the events in the compaction summary (in the live history and
/// in `record`, which is persisted, so a continued session rebuilds the same
/// marker) and record the span on the reset's record.
pub fn archive_compaction(
    archive: &RecallArchive,
    before: &[ChatMessage],
    history: &mut Vec<ChatMessage>,
    record: &mut CompactionRecord,
) -> Option<EventSpan> {
    let pending = pending_events(&dropped_messages(before, history));
    address_cut_results(history, &pending, archive.next_number());
    let keys = pending
        .iter()
        .map(|event| event.key().to_string())
        .collect();
    let span = archive.absorb_pending(pending)?;
    let held = archive.held().unwrap_or(span);
    crate::compaction::append_to_summary(history, record, &pointer_note(span, held));
    if let Some(reset) = record.reset.as_mut() {
        reset.archived_events = Some(span);
    }
    record.archived_events = Some(ArchivedSpan {
        first: span.first,
        last: span.last,
        keys,
    });
    Some(span)
}

#[cfg(test)]
#[path = "recall_tests.rs"]
mod tests;
