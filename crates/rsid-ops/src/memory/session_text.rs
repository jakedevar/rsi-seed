use std::path::PathBuf;

use rsi_common::types::ConversationEvent;
use uuid::Uuid;

use super::files::hash_text;
use super::types::{MemoryFileEntry, MemorySource};

/// Result of extracting text from a session's conversation events.
/// Carries the extracted text, line map, and file entry metadata
/// needed for indexing.
pub struct SessionTextEntry {
    /// Memory file entry metadata for the sync engine.
    pub entry: MemoryFileEntry,
    /// Extracted plaintext content (one line per qualifying message event).
    pub content: String,
    /// Maps each content line (0-indexed) to the event sequence number.
    pub line_map: Vec<u32>,
}

/// #6891: the transcript text lives beside the dreamer that shares it.
pub use crate::observation_text::extract_session_text;

/// Build a MemoryFileEntry for a session's extracted text.
///
/// Extracts text from the session's events, computes a content hash
/// (incorporating the line map for change detection), and returns
/// the entry with a synthetic path of `sessions/{session_id}`.
///
/// `project_id` is the session's project scope (denormalized into the
/// memory index so search can filter by project without joining back to
/// the main session store). `None` means the session has no project.
///
/// Returns `None` if the session has no qualifying message events.
pub fn build_session_entry(
    session_id: Uuid,
    project_id: Option<Uuid>,
    events: &[ConversationEvent],
) -> Option<SessionTextEntry> {
    let (text, line_map) = extract_session_text(events)?;

    let line_map_str = line_map
        .iter()
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let hash_input = format!("{}\n{}", text, line_map_str);
    let hash = hash_text(&hash_input);

    let path = format!("sessions/{}", session_id);

    let mtime_ms = events
        .iter()
        .map(|e| e.created_at.timestamp_millis())
        .max()
        .unwrap_or(0);

    let entry = MemoryFileEntry {
        path: path.clone(),
        abs_path: PathBuf::from(&path),
        mtime_ms,
        size: text.len() as i64,
        hash,
        source: MemorySource::Sessions,
        project_id,
        // Set by the sync loop, which holds the probe result; this builder only
        // sees already-loaded events.
        watermark: None,
    };

    Some(SessionTextEntry {
        entry,
        content: text,
        line_map,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use rsi_common::types::{EventType, Role};

    fn make_event(
        sequence: i32,
        event_type: EventType,
        role: Option<Role>,
        content: &str,
    ) -> ConversationEvent {
        ConversationEvent {
            id: 0,
            session_id: Uuid::nil(),
            sequence,
            event_type,
            role,
            content: content.to_string(),
            tool_name: None,
            tool_input: None,
            created_at: Utc::now(),
            offload_id: None,
            tool_use_id: None,
            metadata: None,
        }
    }

    // --- build_session_entry tests ---

    #[test]
    fn test_build_session_entry_basic() {
        let id = Uuid::new_v4();
        let events = vec![
            make_event(1, EventType::Message, Some(Role::User), "hello"),
            make_event(2, EventType::Message, Some(Role::Assistant), "world"),
        ];
        let entry = build_session_entry(id, None, &events).unwrap();
        assert_eq!(entry.entry.source, MemorySource::Sessions);
        assert!(!entry.content.is_empty());
        assert_eq!(entry.line_map.len(), 2);
        assert_eq!(entry.entry.size, entry.content.len() as i64);
    }

    #[test]
    fn test_build_session_entry_no_messages() {
        let id = Uuid::new_v4();
        let events = vec![make_event(1, EventType::ToolUse, None, "tool")];
        assert!(build_session_entry(id, None, &events).is_none());
    }

    #[test]
    fn test_build_session_entry_hash_includes_line_map() {
        let id = Uuid::new_v4();
        // Same text content but different sequence numbers -> different hashes
        let events1 = vec![
            make_event(1, EventType::Message, Some(Role::User), "hello"),
            make_event(2, EventType::Message, Some(Role::Assistant), "world"),
        ];
        let events2 = vec![
            make_event(10, EventType::Message, Some(Role::User), "hello"),
            make_event(20, EventType::Message, Some(Role::Assistant), "world"),
        ];
        let entry1 = build_session_entry(id, None, &events1).unwrap();
        let entry2 = build_session_entry(id, None, &events2).unwrap();
        // Same content text, but line maps differ -> hashes differ
        assert_eq!(entry1.content, entry2.content);
        assert_ne!(entry1.entry.hash, entry2.entry.hash);
    }

    #[test]
    fn test_build_session_entry_path_format() {
        let id = Uuid::new_v4();
        let events = vec![make_event(1, EventType::Message, Some(Role::User), "x")];
        let entry = build_session_entry(id, None, &events).unwrap();
        assert_eq!(entry.entry.path, format!("sessions/{}", id));
    }
}
