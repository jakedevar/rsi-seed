//! #7515 slice 2: the recall archive and tool one session launch gets.
//! #7515: numbering continues after the stored rows, so an old pointer reads unavailable.
//! #7515 slice 3: the archive is replayed from the session's own stored rows, so pointers survive a restart.

use crate::recall::{
    ARCHIVE_CAP_BYTES, ArchivedSpan, PendingEvent, RecallArchive, dropped_messages, pending_events,
};
use crate::tools::recall::RecallTool;
use rsi_common::spill::SpillConfig;
use rsi_common::types::{ConversationEvent, EventType};
use std::sync::Arc;
use uuid::Uuid;

#[must_use]
pub fn archived_through(events: &[ConversationEvent]) -> u64 {
    events
        .iter()
        .filter(|event| event.event_type == EventType::Compressed)
        .filter_map(|event| event.metadata.as_deref())
        .flat_map(|metadata| {
            ["/reset/archived_events/last", "/archived_events/last"].map(|pointer| {
                metadata
                    .pointer(pointer)
                    .and_then(serde_json::Value::as_u64)
            })
        })
        .flatten()
        .max()
        .unwrap_or(0)
}

fn recorded(event: &ConversationEvent) -> Option<ArchivedSpan> {
    let value = event.metadata.as_deref()?.get("archived_events")?;
    let span: ArchivedSpan = serde_json::from_value(value.clone()).ok()?;
    let count = span.last.checked_sub(span.first)?.checked_add(1)?;
    (span.first > 0 && u64::try_from(span.keys.len()).ok() == Some(count)).then_some(span)
}

fn align(
    span: &ArchivedSpan,
    pending: Vec<PendingEvent>,
) -> (Vec<(u64, PendingEvent)>, Vec<PendingEvent>) {
    let mut numbered = Vec::new();
    let mut unmatched = Vec::new();
    let mut cursor = 0;
    for event in pending {
        match span.keys[cursor..]
            .iter()
            .position(|key| key == event.key())
        {
            Some(offset) => {
                numbered.push((span.first + (cursor + offset) as u64, event));
                cursor += offset + 1;
            }
            None => unmatched.push(event),
        }
    }
    (numbered, unmatched)
}

// #7515: a matched key keeps its recorded number; the rest number after every recorded one.
#[must_use]
pub fn restore(
    session_id: Option<Uuid>,
    events: &[ConversationEvent],
    cap_bytes: usize,
) -> RecallArchive {
    let own: Vec<ConversationEvent>;
    let rows = if events
        .iter()
        .all(|event| Some(event.session_id) == session_id)
    {
        events
    } else {
        own = events
            .iter()
            .filter(|event| Some(event.session_id) == session_id)
            .cloned()
            .collect();
        &own
    };
    let archive = RecallArchive::resuming(0, cap_bytes);
    let mut renumbered = Vec::new();
    crate::history::rebuild_history_observing(rows, &mut |row, before, after| {
        let pending = pending_events(&dropped_messages(before, after));
        match recorded(row).filter(|span| span.first >= archive.next_number()) {
            Some(span) => {
                let (numbered, unmatched) = align(&span, pending);
                archive.absorb_numbered(numbered);
                archive.reserve_through(span.last);
                renumbered.extend(unmatched);
            }
            None => renumbered.extend(pending),
        }
    });
    archive.reserve_through(archived_through(rows));
    archive.absorb_pending(renumbered);
    archive
}

#[must_use]
pub fn for_launch(
    session_id: Option<Uuid>,
    events: &[ConversationEvent],
    spill: Arc<SpillConfig>,
) -> (Arc<RecallArchive>, RecallTool) {
    let archive = Arc::new(restore(session_id, events, ARCHIVE_CAP_BYTES));
    let tool = RecallTool::new(Arc::clone(&archive), spill);
    (archive, tool)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::compaction::CompactionRecord;
    use crate::recall::EventSpan;
    use crate::tools::HarnessTool;
    use crate::types::ChatMessage;
    use rsi_common::types::Role;
    use serde_json::json;

    fn row(sequence: i32, event_type: EventType, metadata: serde_json::Value) -> ConversationEvent {
        ConversationEvent {
            id: i64::from(sequence),
            session_id: uuid::Uuid::nil(),
            sequence,
            event_type,
            role: None,
            created_at: chrono::Utc::now(),
            content: "recap".to_owned(),
            tool_name: None,
            tool_input: None,
            offload_id: None,
            tool_use_id: None,
            metadata: Some(Box::new(metadata)),
        }
    }

    fn spill() -> (tempfile::TempDir, Arc<SpillConfig>) {
        let dir = tempfile::tempdir().unwrap();
        let config = Arc::new(SpillConfig {
            root: dir.path().to_path_buf(),
            max_bytes: 8 * 1024,
            max_lines: 200,
            disabled: false,
        });
        (dir, config)
    }

    #[test]
    fn archived_through_is_the_largest_recorded_event_of_the_compaction_rows() {
        let reset = |last: u64| json!({"reset": {"applied": true, "archived_events": {"first": 1, "last": last}}});
        assert_eq!(archived_through(&[]), 0);
        let events = [
            row(1, EventType::Compressed, reset(8)),
            row(2, EventType::Compressed, json!({"kept_messages": 20})),
            row(
                3,
                EventType::Compressed,
                json!({"reset": {"applied": true}}),
            ),
            row(
                4,
                EventType::Compressed,
                json!({"reset": {"applied": false, "archived_events": {"first": 9, "last": 21}}}),
            ),
            row(5, EventType::Message, reset(400)),
        ];
        assert_eq!(archived_through(&events), 21);
        assert_eq!(archived_through(&events[..3]), 8);
    }

    #[tokio::test]
    async fn a_continued_launch_numbers_after_the_stored_rows_and_its_tool_reads_its_archive() {
        let (_dir, spill) = spill();
        let stored = [row(
            1,
            EventType::Compressed,
            json!({"reset": {"applied": true, "archived_events": {"first": 1, "last": 8}}}),
        )];
        let (archive, tool) = for_launch(Some(Uuid::nil()), &stored, spill);
        let span = archive.absorb(&[
            ChatMessage::user("the token is 4411"),
            ChatMessage::assistant("noted"),
        ]);
        assert_eq!(span, Some(EventSpan { first: 9, last: 10 }));
        let found = tool
            .execute(json!({"query": "4411"}), std::path::Path::new("."))
            .await;
        assert!(
            found.output.starts_with("[recall status=found") && found.output.contains("event 9"),
            "{found:?}"
        );
        let earlier = tool
            .execute(json!({"events": "3:4"}), std::path::Path::new("."))
            .await;
        assert!(
            earlier.output.starts_with("[recall status=unavailable"),
            "{earlier:?}"
        );
        let (fresh, _) = for_launch(Some(Uuid::nil()), &[], self::spill().1);
        assert_eq!(
            fresh.absorb(&[ChatMessage::user("first")]),
            Some(EventSpan { first: 1, last: 1 })
        );
    }

    fn stored(session: Uuid, sequence: i32, event_type: EventType) -> ConversationEvent {
        ConversationEvent {
            session_id: session,
            metadata: None,
            content: String::new(),
            ..row(sequence, event_type, json!({}))
        }
    }

    fn said(session: Uuid, sequence: i32, role: Role, text: &str) -> ConversationEvent {
        ConversationEvent {
            role: Some(role),
            content: text.to_owned(),
            ..stored(session, sequence, EventType::Message)
        }
    }

    fn called(session: Uuid, sequence: i32, id: &str, name: &str) -> ConversationEvent {
        ConversationEvent {
            tool_use_id: Some(id.to_owned()),
            tool_name: Some(name.to_owned()),
            tool_input: Some(Box::new(json!({"path": format!("{id}.rs")}))),
            ..stored(session, sequence, EventType::ToolUse)
        }
    }

    fn answered(session: Uuid, sequence: i32, id: &str, text: &str) -> ConversationEvent {
        ConversationEvent {
            tool_use_id: Some(id.to_owned()),
            content: text.to_owned(),
            metadata: Some(Box::new(json!({"is_error": false}))),
            ..stored(session, sequence, EventType::ToolResult)
        }
    }

    fn compressed(session: Uuid, sequence: i32, record: &CompactionRecord) -> ConversationEvent {
        let mut metadata = json!({"kept_messages": record.kept_messages});
        if let Some(span) = &record.archived_events {
            metadata["archived_events"] = serde_json::to_value(span).unwrap();
        }
        ConversationEvent {
            content: record.summary.clone().unwrap_or_default(),
            metadata: Some(Box::new(metadata)),
            ..stored(session, sequence, EventType::Compressed)
        }
    }

    fn record() -> CompactionRecord {
        CompactionRecord {
            summary: Some("summary".into()),
            kept_messages: 0,
            messages_before: 0,
            tokens_before: 0,
            fallback: None,
            cut_tool_results: 0,
            cut_newest_tool_results: 0,
            reset: None,
            archived_events: None,
        }
    }

    fn live_compaction(rows: &[ConversationEvent], archive: &RecallArchive) -> CompactionRecord {
        let mut before = vec![ChatMessage::system("system prompt")];
        before.extend(crate::history::rebuild_history(rows));
        let mut history = before.clone();
        let tail_start = history.len();
        let marker = ChatMessage::system("[Conversation summary: summary]");
        crate::compaction::compact_in_place(&mut history, tail_start, Some(marker));
        let mut record = record();
        crate::recall::archive_compaction(archive, &before, &mut history, &mut record)
            .expect("the compaction dropped the tool exchanges");
        record
    }

    fn texts(archive: &RecallArchive, first: u64, last: u64) -> Vec<(u64, String)> {
        let events = archive.read(first, last).expect("held");
        events
            .into_iter()
            .map(|event| (event.event, event.text))
            .collect()
    }

    #[test]
    fn a_restart_restores_a_tier_one_compaction_under_the_numbers_it_recorded_7515() {
        let own = Uuid::new_v4();
        let foreign = Uuid::new_v4();
        let mut rows = vec![
            said(own, 1, Role::User, "TASK: find the port"),
            called(own, 2, "c1", "read_file"),
            answered(own, 3, "c1", "const PORT: u16 = 4417;"),
            said(foreign, 4, Role::User, "foreign secret 9999"),
            called(own, 5, "c2", "grep"),
            answered(own, 6, "c2", "host = alpha"),
            said(own, 7, Role::User, "now fix it"),
        ];
        let mine: Vec<_> = rows
            .iter()
            .filter(|r| r.session_id == own)
            .cloned()
            .collect();
        let live = RecallArchive::resuming(10, ARCHIVE_CAP_BYTES);
        let record = live_compaction(&mine, &live);
        assert_eq!(
            record.archived_events.as_ref().map(ArchivedSpan::span),
            Some(EventSpan {
                first: 11,
                last: 14
            })
        );
        rows.push(compressed(own, 8, &record));

        let restored = restore(Some(own), &rows, ARCHIVE_CAP_BYTES);
        assert_eq!(texts(&restored, 11, 14), texts(&live, 11, 14));
        assert_eq!(restored.next_number(), 15);
        assert_eq!(archived_through(&rows), 14);

        let other = restore(Some(foreign), &rows, ARCHIVE_CAP_BYTES);
        assert_eq!(other.held(), None);
    }

    #[tokio::test]
    async fn recall_never_reads_another_sessions_stored_rows_7515() {
        let own = Uuid::new_v4();
        let foreign = Uuid::new_v4();
        let rows = vec![
            said(own, 1, Role::User, "TASK"),
            said(foreign, 2, Role::User, "foreign secret 9999"),
            called(own, 3, "c1", "read_file"),
            answered(own, 4, "c1", "own value 4417"),
            said(own, 5, Role::User, "go on"),
            compressed(foreign, 6, &record()),
            compressed(own, 7, &record()),
        ];
        let (_dir, spill) = spill();
        let (_, tool) = for_launch(Some(own), &rows, spill);
        let ask = |query: &str| tool.execute(json!({"query": query}), std::path::Path::new("."));
        let own_hit = ask("4417").await;
        assert!(
            own_hit.output.starts_with("[recall status=found"),
            "{own_hit:?}"
        );
        let foreign_hit = ask("9999").await;
        assert!(
            foreign_hit.output.starts_with("[recall status=no_match"),
            "{foreign_hit:?}"
        );

        let (_dir, spill) = self::spill();
        let (_, nobody) = for_launch(None, &rows, spill);
        let unowned = nobody
            .execute(json!({"query": "4417"}), std::path::Path::new("."))
            .await;
        assert!(
            unowned.output.starts_with("[recall status=unavailable"),
            "{unowned:?}"
        );
    }

    #[tokio::test]
    async fn an_unmatched_or_unrecorded_event_is_renumbered_never_misread_7515() {
        let own = Uuid::new_v4();
        let mut rows = vec![
            said(own, 1, Role::User, "TASK"),
            called(own, 2, "a1", "shell"),
            answered(own, 3, "a1", "old listing"),
            said(own, 4, Role::User, "go on"),
            compressed(own, 5, &record()),
            called(own, 6, "c1", "read_file"),
            answered(own, 7, "c1", "port 4417"),
            said(own, 8, Role::User, "again"),
        ];
        let live = RecallArchive::new();
        let mut record = live_compaction(&rows, &live);
        let span = record.archived_events.as_mut().unwrap();
        let at = span.keys.iter().position(|key| key == "c:c1").unwrap();
        span.keys.insert(at + 1, "u:000000000000".into());
        span.last += 1;
        let (call, last) = (span.first + at as u64, span.last);
        rows.push(compressed(own, 9, &record));

        let (_dir, spill) = spill();
        let (archive, tool) = for_launch(Some(own), &rows, spill);
        let read =
            |events: String| tool.execute(json!({"events": events}), std::path::Path::new("."));
        let called = read(call.to_string()).await;
        assert!(called.output.contains("[tool call read_file"), "{called:?}");
        let gap = read((call + 1).to_string()).await;
        assert!(
            gap.output.starts_with("[recall status=unavailable")
                && gap.output.contains("could not be restored"),
            "{gap:?}"
        );
        let result = read((call + 2).to_string()).await;
        assert!(result.output.contains("port 4417"), "{result:?}");
        let older = tool
            .execute(json!({"query": "old listing"}), std::path::Path::new("."))
            .await;
        assert!(
            older.output.starts_with("[recall status=found")
                && older.output.contains(&format!("event {}", last + 2)),
            "{older:?}"
        );
        assert_eq!(archive.held().map(|held| held.first), Some(1));
    }
}
