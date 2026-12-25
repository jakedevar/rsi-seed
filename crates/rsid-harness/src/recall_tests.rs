//! #7515: the recall archive and what a reset hands it.

use super::*;
use crate::compaction_reset::ResetRecord;
use crate::types::ToolCall;

fn call(id: &str, name: &str, arguments: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: arguments.into(),
        hosted: false,
        hosted_result: None,
    }
}

fn calling(content: &str, calls: Vec<ToolCall>) -> ChatMessage {
    let mut message = ChatMessage::assistant(content);
    message.tool_calls = calls;
    message
}

/// A grep exchange, an answer, then a read exchange.
fn exchange() -> Vec<ChatMessage> {
    vec![
        calling("looking", vec![call("c1", "grep", r#"{"pattern":"PORT"}"#)]),
        ChatMessage::tool_result("c1", "src/net.rs:12: const PORT: u16 = 4417;"),
        ChatMessage::assistant("The port is 4417."),
        calling("", vec![call("c2", "read_file", r#"{"path":"a.rs"}"#)]),
        ChatMessage::tool_result("c2", "fn a() {}\nfn b() {}"),
    ]
}

#[test]
fn dropped_messages_become_numbered_events_that_name_their_tool() {
    let archive = RecallArchive::new();
    assert_eq!(archive.held(), None);
    let span = archive.absorb(&exchange()).expect("archived");
    assert_eq!(span, EventSpan { first: 1, last: 5 });
    assert_eq!(archive.held(), Some(span));

    let events = archive.read(1, 5).unwrap();
    assert_eq!(
        events[0].text,
        "looking\n[tool call grep {\"pattern\":\"PORT\"}]"
    );
    assert_eq!(events[1].origin(), "event 2 (tool result: grep)");
    assert_eq!(events[2].origin(), "event 3 (assistant)");
    // An assistant message with no text keeps its call.
    assert_eq!(events[3].text, "[tool call read_file {\"path\":\"a.rs\"}]");
    assert_eq!(events[4].origin(), "event 5 (tool result: read_file)");

    // A second reset continues the numbering; a message with no text takes none.
    let more = [ChatMessage::assistant("  "), ChatMessage::user("next: 9")];
    assert_eq!(archive.absorb(&more), Some(EventSpan { first: 6, last: 6 }));
    assert_eq!(archive.read(6, 6).unwrap()[0].origin(), "event 6 (user)");
    assert_eq!(archive.absorb(&[ChatMessage::assistant("")]), None);
}

#[test]
fn a_range_reads_what_is_held_and_says_why_the_rest_is_not() {
    let empty = RecallArchive::new();
    assert_eq!(empty.read(1, 9), Err(NotHeld::Empty));

    // A range that overlaps the held events returns the held part.
    let archive = RecallArchive::new();
    archive.absorb(&exchange());
    let overlap = archive.read(4, 40).unwrap();
    assert_eq!(
        overlap.iter().map(|event| event.event).collect::<Vec<_>>(),
        [4, 5]
    );
    assert_eq!(archive.read(6, 9), Err(NotHeld::NotArchived { last: 5 }));

    // A bounded archive lets the oldest events go and says where it starts.
    let small = RecallArchive::resuming(0, 40);
    small.absorb(&exchange());
    let held = small.held().unwrap();
    assert!(held.first > 1, "{held:?}");
    assert_eq!(held.last, 5);
    assert_eq!(
        small.read(1, 1),
        Err(NotHeld::Evicted {
            first_held: held.first
        })
    );

    // A continued session never reuses an earlier run's numbers.
    let resumed = RecallArchive::resuming(57, ARCHIVE_CAP_BYTES);
    assert_eq!(
        resumed.read(1, 57),
        Err(NotHeld::EarlierRun { first_held: 58 })
    );
    assert_eq!(
        resumed.absorb(&exchange()),
        Some(EventSpan {
            first: 58,
            last: 62
        })
    );
    assert_eq!(
        resumed.read(12, 14),
        Err(NotHeld::EarlierRun { first_held: 58 })
    );
}

#[test]
fn a_search_returns_matching_lines_with_their_event_and_counts_the_rest() {
    let archive = RecallArchive::new();
    archive.absorb(&exchange());
    let pattern = Regex::new("(?i)port").unwrap();
    let (hits, omitted) = archive.search(&pattern, None, 10);
    assert_eq!(omitted, 0);
    assert_eq!(
        hits.iter()
            .map(|hit| (hit.event, hit.line))
            .collect::<Vec<_>>(),
        [(1, 2), (2, 1), (3, 1)]
    );
    assert_eq!(hits[1].origin, "event 2 (tool result: grep)");
    assert_eq!(hits[1].text, "src/net.rs:12: const PORT: u16 = 4417;");

    let (hits, omitted) = archive.search(&pattern, None, 1);
    assert_eq!((hits.len(), omitted), (1, 2));
    let within = Some(EventSpan { first: 3, last: 5 });
    let (hits, _) = archive.search(&pattern, within, 10);
    assert_eq!(hits.iter().map(|hit| hit.event).collect::<Vec<_>>(), [3]);
}

/// The history a reset rebuilds from, and what it leaves.
fn reset_pair() -> (Vec<ChatMessage>, Vec<ChatMessage>) {
    let mut before = vec![
        ChatMessage::system("system"),
        ChatMessage::user("TASK: find the port"),
    ];
    before.extend(exchange());
    before.push(ChatMessage::user("LATER: keep the old API"));
    before.push(ChatMessage::user(format!(
        "{} write the recap",
        crate::compaction_reset::RECAP_PROMPT_PREFIX
    )));
    let after = vec![
        ChatMessage::system("system"),
        ChatMessage::user("TASK: find the port"),
        ChatMessage::user("LATER: keep the old API"),
        ChatMessage::system("[Conversation summary: recap]"),
    ];
    (before, after)
}

#[test]
fn only_what_the_reset_dropped_is_archived() {
    let (before, after) = reset_pair();
    let dropped = dropped_messages(&before, &after);
    // The system prompt, the kept instructions and the recap prompt are not
    // archived; the five dropped messages are, in order.
    let texts: Vec<&str> = dropped
        .iter()
        .map(|message| message.content.as_str())
        .collect();
    let expected: Vec<String> = exchange()
        .into_iter()
        .map(|message| message.content)
        .collect();
    assert_eq!(texts, expected);

    // A message a compaction rewrote is archived as it was.
    let mut cut = before.clone();
    cut.pop();
    cut[3] = ChatMessage::tool_result("c1", "[cut]");
    let dropped = dropped_messages(&before, &cut);
    assert_eq!(dropped.len(), 1);
    assert_eq!(dropped[0].content, "src/net.rs:12: const PORT: u16 = 4417;");
}

#[test]
fn an_archived_reset_names_its_events_in_the_summary_and_on_the_record() {
    let (before, mut history) = reset_pair();
    let mut record = CompactionRecord {
        summary: Some("recap".into()),
        kept_messages: 0,
        messages_before: before.len(),
        tokens_before: 0,
        fallback: None,
        cut_tool_results: 0,
        archived_events: None,
        cut_newest_tool_results: 0,
        reset: Some(ResetRecord {
            applied: true,
            ..ResetRecord::default()
        }),
    };
    let archive = RecallArchive::new();
    let span = archive_compaction(&archive, &before, &mut history, &mut record);
    assert_eq!(span, Some(EventSpan { first: 1, last: 5 }));

    // The live marker and the persisted summary carry the same pointer.
    let note = pointer_note(EventSpan { first: 1, last: 5 }, archive.held().unwrap());
    assert!(note.contains("archived as events 1-5."), "{note}");
    assert_eq!(
        record.summary.as_deref(),
        Some(&*format!("recap\n\n{note}"))
    );
    assert_eq!(history.len(), 4);
    assert_eq!(
        history[3].content,
        format!("[Conversation summary: recap\n\n{note}]")
    );
    let reset = serde_json::to_value(record.reset.as_ref().unwrap()).unwrap();
    assert_eq!(
        reset["archived_events"],
        serde_json::json!({"first": 1, "last": 5})
    );
    let archived = record.archived_events.as_ref().unwrap();
    assert_eq!(
        (archived.first, archived.last, archived.keys.len()),
        (1, 5, 5)
    );
    assert!(
        archived.keys.iter().any(|key| key.starts_with("r:")),
        "{archived:?}"
    );

    // A later reset names its own events and what the archive still holds.
    let later = pointer_note(
        EventSpan { first: 6, last: 9 },
        EventSpan { first: 3, last: 9 },
    );
    assert!(
        later.contains("archived as events 6-9 (the archive holds events 3-9)."),
        "{later}"
    );

    // A reset that dropped nothing with text changes nothing.
    let (_, mut unchanged) = reset_pair();
    let same = unchanged.clone();
    let mut record = CompactionRecord {
        summary: Some("recap".into()),
        reset: Some(ResetRecord::default()),
        ..record
    };
    assert_eq!(
        archive_compaction(&archive, &same, &mut unchanged, &mut record),
        None
    );
    assert_eq!(record.summary.as_deref(), Some("recap"));
    let reset = serde_json::to_value(record.reset.as_ref().unwrap()).unwrap();
    assert_eq!(reset.get("archived_events"), None);
}

/// #7664: a Tier 1 fallback keeps a tail of assistant messages that carry a
/// call and no text. The dropped calls are told from the kept one by their
/// call ids, so each dropped call is archived with its result and the kept
/// exchange is not.
#[test]
fn a_fallback_tail_of_textless_calls_stays_and_the_dropped_calls_are_archived_7664() {
    let mut before = vec![ChatMessage::system("system"), ChatMessage::user("TASK")];
    for n in 1..=3 {
        before.push(calling(
            "",
            vec![call(
                &format!("c{n}"),
                "read_file",
                &format!(r#"{{"path":"f{n}.rs"}}"#),
            )],
        ));
        before.push(ChatMessage::tool_result(
            format!("c{n}"),
            format!("contents of f{n}"),
        ));
    }
    let mut history = before.clone();
    let mut record =
        crate::compaction::truncate_middle(&mut history, 2, before.len(), 0, "summary_failed");
    // The fallback kept the system prompt, the task and the newest exchange.
    let kept: Vec<&str> = history
        .iter()
        .map(|message| message.content.as_str())
        .collect();
    assert_eq!(kept, ["system", "TASK", "", "contents of f3"]);

    let archive = RecallArchive::new();
    let span = archive_compaction(&archive, &before, &mut history, &mut record);
    assert_eq!(span, Some(EventSpan { first: 1, last: 4 }));
    let events = archive.read(1, 4).unwrap();
    let archived: Vec<(String, &str)> = events
        .iter()
        .map(|event| (event.origin(), event.text.as_str()))
        .collect();
    assert_eq!(
        archived,
        [
            (
                "event 1 (assistant)".to_string(),
                r#"[tool call read_file {"path":"f1.rs"}]"#
            ),
            (
                "event 2 (tool result: read_file)".to_string(),
                "contents of f1"
            ),
            (
                "event 3 (assistant)".to_string(),
                r#"[tool call read_file {"path":"f2.rs"}]"#
            ),
            (
                "event 4 (tool result: read_file)".to_string(),
                "contents of f2"
            ),
        ]
    );
    // The kept exchange is still the end of the live history.
    let tail = &history[history.len() - 2..];
    assert_eq!(tail[0].tool_calls[0].id, "c3");
    assert_eq!(tail[1].tool_call_id.as_deref(), Some("c3"));
    assert_eq!(tail[1].content, "contents of f3");
}

/// #7664: a kept message that reads the same as an earlier dropped one stays
/// kept, and so does everything kept before it.
#[test]
fn a_kept_message_that_repeats_a_dropped_one_is_archived_once_7664() {
    let before = vec![
        ChatMessage::system("system"),
        ChatMessage::user("TASK"),
        ChatMessage::assistant("ok"),
        ChatMessage::user("NEXT"),
        ChatMessage::assistant("ok"),
    ];
    let after = vec![
        ChatMessage::system("system"),
        ChatMessage::user("TASK"),
        ChatMessage::system("[Conversation summary: recap]"),
        ChatMessage::user("NEXT"),
        ChatMessage::assistant("ok"),
    ];
    let dropped = dropped_messages(&before, &after);
    let texts: Vec<&str> = dropped
        .iter()
        .map(|message| message.content.as_str())
        .collect();
    assert_eq!(texts, ["ok"]);
}

#[test]
fn a_cut_kept_result_names_the_recall_event_that_holds_it_whole_7958() {
    let stored = rsi_common::spill::build_stub("abcd1234/3", "shell", Some(0), "built\n");
    let outputs = [
        format!("{} PORT 4417 {}", "a".repeat(5_000), "b".repeat(5_000)),
        format!("{stored}\n\n{}", "n".repeat(5_000)),
        "z".repeat(20_000),
    ];
    let mut before = vec![ChatMessage::system("system"), ChatMessage::user("TASK")];
    for (n, output) in outputs.iter().enumerate() {
        let id = format!("c{n}");
        before.push(calling("", vec![call(&id, "read_file", "{}")]));
        before.push(ChatMessage::tool_result(id, output.clone()));
    }
    let markers = |history: &[ChatMessage]| -> Vec<String> {
        history
            .iter()
            .flat_map(|message| message.content.lines())
            .filter_map(|line| line.strip_prefix("[... "))
            .filter_map(|line| line.split_once(" bytes ").map(|(_, note)| note.to_string()))
            .collect()
    };

    let mut history = before.clone();
    let mut record = crate::compaction::truncate_below_target(
        &mut history,
        6,
        before.len(),
        0,
        "summary_failed",
        1,
        0,
        crate::compaction::CutTrigger::Reset(8_000),
    );
    assert_eq!(record.cut_tool_results, 2, "{record:?}");
    let archive = RecallArchive::new();
    let span = archive_compaction(&archive, &before, &mut history, &mut record);
    assert_eq!(span, Some(EventSpan { first: 1, last: 4 }));
    assert_eq!(
        markers(&history),
        [
            "of this tool result cut by context compaction (reset threshold 8000 conversation \
             tokens); recover with read_output {\"handle\":\"abcd1234/3\"}; per-result limit \
             2000 bytes ...]",
            "of this tool result cut by context compaction (reset threshold 8000 conversation \
             tokens); recover with recall {\"events\":\"4\"}; per-result limit 8000 bytes ...]",
        ]
    );
    assert_eq!(archive.read(4, 4).unwrap()[0].text, outputs[2]);

    let mut history = before.clone();
    crate::compaction::shrink_oversized_tool_results(&mut history, 8_000);
    let archive = RecallArchive::resuming(40, ARCHIVE_CAP_BYTES);
    archive_compaction(&archive, &before, &mut history, &mut record);
    assert_eq!(
        markers(&history),
        [
            "of tool output truncated after a context overflow; recover with recall \
             {\"events\":\"41\"}; per-result limit 8000 bytes ...]",
            "of tool output truncated after a context overflow; recover with recall \
             {\"events\":\"42\"}; per-result limit 8000 bytes ...]",
        ]
    );
    assert_eq!(archive.read(41, 41).unwrap()[0].text, outputs[0]);
    assert_eq!(archive.read(42, 42).unwrap()[0].text, outputs[2]);
}
