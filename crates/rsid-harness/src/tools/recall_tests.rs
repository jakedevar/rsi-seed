//! #7515: the `recall` tool.

use super::*;
use crate::tools::ToolPolicy;
use crate::tools::truncation::finish_tool_result;
use crate::types::{ChatMessage, ToolCall};
use rsi_common::spill::SpillMeta;
use serde_json::json;
use std::fs;
use tokio_util::sync::CancellationToken;

const OWN: &str = "11111111-2222-4333-8444-555555555555";
const OTHER: &str = "11111111-9999-4333-8444-555555555555";

struct Fixture {
    tool: RecallTool,
    archive: Arc<RecallArchive>,
    spill: Arc<SpillConfig>,
    _dir: tempfile::TempDir,
}

fn setup(archive: RecallArchive) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let spill = Arc::new(SpillConfig {
        root: dir.path().to_path_buf(),
        max_bytes: 64,
        max_lines: 4,
        disabled: false,
    });
    let archive = Arc::new(archive);
    Fixture {
        tool: RecallTool::new(Arc::clone(&archive), Arc::clone(&spill)),
        archive,
        spill,
        _dir: dir,
    }
}

fn context(session: &str) -> ToolContext {
    ToolContext {
        session_id: Some(session.parse().unwrap()),
        working_dir: ".".into(),
        cancel: CancellationToken::new(),
        event_sink: None,
        policy: ToolPolicy::default(),
    }
}

async fn recall(fixture: &Fixture, args: Value) -> ToolResult {
    fixture.tool.execute_with_context(args, &context(OWN)).await
}

/// A grep exchange and a note, as a reset would drop them.
fn dropped() -> Vec<ChatMessage> {
    let mut asking = ChatMessage::assistant("checking the port");
    asking.tool_calls = vec![ToolCall {
        id: "c1".into(),
        name: "grep".into(),
        arguments: r#"{"pattern":"PORT"}"#.into(),
        hosted: false,
        hosted_result: None,
    }];
    vec![
        asking,
        ChatMessage::tool_result(
            "c1",
            "src/net.rs:12: const PORT: u16 = 4417;\nsrc/net.rs:40: bind(PORT)",
        ),
        ChatMessage::assistant("Decision: keep port 4417; the old API stays."),
    ]
}

fn first_line(result: &ToolResult) -> &str {
    result.output.lines().next().unwrap_or_default()
}

#[tokio::test]
async fn a_search_finds_a_dropped_fact_and_a_range_reads_it_with_its_origin() {
    let fixture = setup(RecallArchive::new());
    fixture.archive.absorb(&dropped());

    let found = recall(&fixture, json!({"query": "const port"})).await;
    assert!(found.success);
    assert_eq!(
        found.output,
        "[recall status=found origin=events 1-3]\n\
         event 2 (tool result: grep) line 1: src/net.rs:12: const PORT: u16 = 4417;\n\
         [recall: read a hit in context with {\"events\":\"a:b\"}]"
    );

    let range = recall(&fixture, json!({"events": "2:3"})).await;
    assert_eq!(
        range.output,
        "[recall status=found origin=events 2-3]\n\
         --- event 2 (tool result: grep) ---\n\
         src/net.rs:12: const PORT: u16 = 4417;\n\
         src/net.rs:40: bind(PORT)\n\
         --- event 3 (assistant) ---\n\
         Decision: keep port 4417; the old API stays."
    );

    // One event, one line of it; a search inside a range.
    let line = recall(&fixture, json!({"events": "2", "lines": "2:2"})).await;
    assert_eq!(
        line.output,
        "[recall status=found origin=event 2]\n\
         --- event 2 (tool result: grep) ---\n\
         src/net.rs:40: bind(PORT)"
    );
    let scoped = recall(&fixture, json!({"events": "3:", "query": "4417"})).await;
    assert_eq!(
        first_line(&scoped),
        "[recall status=found origin=events 3-3]"
    );
    assert!(
        scoped
            .output
            .contains("event 3 (assistant) line 1: Decision")
    );

    // An invalid regex is searched literally.
    let literal = recall(&fixture, json!({"query": "bind(PORT"})).await;
    assert!(
        literal
            .output
            .contains("event 2 (tool result: grep) line 2: src/net.rs:40: bind(PORT)")
    );
}

#[tokio::test]
async fn what_is_not_there_is_no_match_or_unavailable_never_an_empty_success() {
    let fixture = setup(RecallArchive::new());
    let empty = recall(&fixture, json!({"query": "port"})).await;
    assert!(empty.success);
    assert!(
        empty
            .output
            .starts_with("[recall status=unavailable origin=events]\nNothing is archived"),
        "{}",
        empty.output
    );
    let range = recall(&fixture, json!({"events": "1:9"})).await;
    assert_eq!(
        first_line(&range),
        "[recall status=unavailable origin=events 1-9]"
    );

    fixture.archive.absorb(&dropped());
    let miss = recall(&fixture, json!({"query": "kubernetes"})).await;
    assert!(miss.success);
    assert_eq!(
        first_line(&miss),
        "[recall status=no_match origin=events 1-3]"
    );
    let beyond = recall(&fixture, json!({"events": "7"})).await;
    assert_eq!(
        beyond.output,
        "[recall status=unavailable origin=event 7]\n\
         No such event: the newest archived event is 3."
    );

    // A pointer an earlier run of the session wrote: gone, and said so.
    let resumed = fixture_resumed();
    let stale = recall(&resumed, json!({"events": "1:57"})).await;
    assert_eq!(
        stale.output,
        "[recall status=unavailable origin=events 1-57]\n\
         These events are no longer available: an earlier run of this session archived them \
         and this run's archive starts at event 58."
    );

    // A bounded archive that let its oldest events go.
    let small = setup(RecallArchive::resuming(0, 16));
    small.archive.absorb(&dropped());
    let evicted = recall(&small, json!({"events": "1"})).await;
    assert_eq!(
        evicted.output,
        "[recall status=unavailable origin=event 1]\n\
         These events are no longer available: the archive keeps the newest history and now \
         starts at event 3."
    );
}

fn fixture_resumed() -> Fixture {
    setup(RecallArchive::resuming(
        57,
        crate::recall::ARCHIVE_CAP_BYTES,
    ))
}

fn store(fixture: &Fixture, session: &str, text: &str) -> String {
    let meta = SpillMeta {
        tool: "shell",
        command: None,
        exit: Some(0),
    };
    spill::store(&fixture.spill.root, session, &meta, text.as_bytes()).unwrap()
}

#[tokio::test]
async fn spill_handles_are_isolated_even_when_sessions_share_a_prefix_7717() {
    let fixture = setup(RecallArchive::new());
    let own = store(
        &fixture,
        OWN,
        "build ok\ntest result: 41 passed\nSECRET-A\n",
    );
    let other = store(&fixture, OTHER, "other session output\nSECRET-B\n");
    assert_eq!(own, format!("{OWN}/1"));
    assert_eq!(other, format!("{OTHER}/1"));

    let whole = recall(&fixture, json!({"handle": own})).await;
    assert!(whole.success);
    let header = first_line(&whole);
    assert!(
        header.starts_with(&format!(
            "[recall status=found origin=stored output {own} (shell, stored "
        )),
        "{header}"
    );
    assert!(
        whole
            .output
            .ends_with("build ok\ntest result: 41 passed\nSECRET-A\n")
    );
    let grep = recall(&fixture, json!({"handle": own, "query": "passed"})).await;
    assert!(grep.output.ends_with("2:test result: 41 passed\n"));
    let lines = recall(&fixture, json!({"handle": own, "lines": "1:1"})).await;
    assert!(lines.output.ends_with("]\nbuild ok\n"), "{}", lines.output);
    let miss = recall(&fixture, json!({"handle": own, "query": "kubernetes"})).await;
    assert!(miss.output.contains("status=no_match"));

    // Another session's handle is refused before any read: the result holds
    // the refusal alone.
    let refused = recall(&fixture, json!({"handle": other})).await;
    assert!(refused.success);
    assert_eq!(
        refused.output,
        format!(
            "[recall status=refused origin=stored output {other}]\n\
         recall reads only this session's own history and stored outputs; this handle belongs \
         to another session."
        )
    );
    // The same call from the session that owns it reads it.
    let theirs = fixture
        .tool
        .execute_with_context(json!({"handle": other}), &context(OTHER))
        .await;
    assert!(theirs.output.ends_with("other session output\nSECRET-B\n"));

    // A handle that names a path is refused as malformed; one that expired is
    // unavailable.
    for bad in [
        "../99999999/1",
        "11111111/../../99999999/1",
        "11111111",
        "/etc/passwd",
    ] {
        let result = recall(&fixture, json!({"handle": bad})).await;
        assert!(
            result
                .output
                .starts_with("[recall status=error origin=arguments]\nrecall: bad handle"),
            "{bad}: {}",
            result.output
        );
    }
    let gone = recall(&fixture, json!({"handle": format!("{OWN}/9")})).await;
    assert!(gone.success);
    assert!(
        gone.output.starts_with(&format!(
            "[recall status=unavailable origin=stored output {OWN}/9]\nThis stored output is \
             no longer available"
        )),
        "{}",
        gone.output
    );
}

#[tokio::test]
async fn legacy_spills_require_the_full_owner_in_the_sidecar_7717() {
    let fixture = setup(RecallArchive::new());
    let key = spill::session_key(OWN);
    let handle = store(&fixture, &key, "legacy build output\n");
    let refusal = format!("[recall status=refused origin=stored output {handle}]");
    let ownerless = recall(&fixture, json!({"handle": handle})).await;
    assert_eq!(first_line(&ownerless), refusal);

    fs::write(
        fixture.spill.root.join(&handle).with_extension("json"),
        json!({"session_id": OWN, "tool": "shell", "created_at": "2026-11-23T12:00:00Z"})
            .to_string(),
    )
    .unwrap();
    let other = fixture
        .tool
        .execute_with_context(json!({"handle": handle}), &context(OTHER))
        .await;
    assert_eq!(first_line(&other), refusal);

    let own = recall(&fixture, json!({"handle": handle})).await;
    assert_eq!(
        own.output,
        format!(
            "[recall status=found origin=stored output {handle} (shell, stored 2026-11-23T12:00:00Z)]\nlegacy build output\n"
        )
    );
}

#[cfg(unix)]
#[tokio::test]
async fn symlinked_payload_sidecar_and_session_dir_are_refused_7718() {
    use std::os::unix::fs::symlink;

    let fixture = setup(RecallArchive::new());
    let handle = store(&fixture, OWN, "local output\n");
    let elsewhere = setup(RecallArchive::new());
    let outside_handle = store(&elsewhere, OWN, "external output\n");
    assert_eq!(handle, outside_handle);

    let stored = fixture.spill.root.join(&handle);
    let outside = elsewhere.spill.root.join(&handle);
    for (entry, target) in [
        (stored.with_extension("out"), outside.with_extension("out")),
        (
            stored.with_extension("json"),
            outside.with_extension("json"),
        ),
        (fixture.spill.root.join(OWN), elsewhere.spill.root.join(OWN)),
    ] {
        let backup = entry.with_extension("backup");
        fs::rename(&entry, &backup).unwrap();
        symlink(target, &entry).unwrap();
        let result = recall(&fixture, json!({"handle": handle})).await;
        assert_eq!(
            result.output,
            format!(
                "[recall status=refused origin=stored output {handle}]\nThis stored output could not be safely opened for this session."
            )
        );
        fs::remove_file(&entry).unwrap();
        fs::rename(backup, entry).unwrap();
    }
    let valid = recall(&fixture, json!({"handle": handle})).await;
    assert!(valid.output.ends_with("]\nlocal output\n"));
}

#[tokio::test]
async fn a_long_event_is_cut_by_lines_and_says_how_to_continue() {
    let fixture = setup(RecallArchive::new());
    let long: String = (1..=400)
        .map(|n| format!("line {n} {}\n", "x".repeat(90)))
        .collect();
    fixture.archive.absorb(&[
        ChatMessage::assistant("before"),
        ChatMessage::tool_result("c9", long),
        ChatMessage::assistant("after"),
    ]);

    // The whole range does not fit: the first call stops before the long event.
    let first = recall(&fixture, json!({"events": "1:3"})).await;
    assert!(first.output.len() <= MAX_RECALL_BYTES);
    assert!(
        first.output.ends_with(
            "--- event 1 (assistant) ---\nbefore\n\
             [recall: stopped before event 2; continue with {\"events\":\"2:3\"}]"
        ),
        "{}",
        &first.output[first.output.len().saturating_sub(200)..]
    );

    // Continuing cuts the long event at a line and names the next line.
    let second = recall(&fixture, json!({"events": "2:3"})).await;
    assert_eq!(first_line(&second), "[recall status=found origin=event 2]");
    let shown = second
        .output
        .lines()
        .filter(|line| line.starts_with("line "))
        .count();
    assert!((100..400).contains(&shown), "{shown}");
    let note = format!(
        "[recall: event 2 has 400 lines, showing 1-{shown}; continue with \
         {{\"events\":\"2\",\"lines\":\"{}:\"}}]",
        shown + 1
    );
    assert!(second.output.ends_with(&note), "{note}");

    let rest = recall(
        &fixture,
        json!({"events": "2", "lines": format!("{}:", shown + 1)}),
    )
    .await;
    assert!(rest.output.contains(&format!("\nline {} ", shown + 1)));

    // The registry's output contract leaves a recall answer as it is: an
    // excerpt is never turned back into a stub.
    let finished = finish_tool_result(
        ToolResult {
            success: true,
            output: second.output.clone(),
            error_msg: None,
        },
        &fixture.spill,
        "11111111",
        RECALL_TOOL,
        None,
        1024 * 1024,
        false,
    );
    assert_eq!(finished.output, second.output);
}

#[tokio::test]
async fn malformed_requests_are_refused_with_the_reason() {
    let fixture = setup(RecallArchive::new());
    fixture.archive.absorb(&dropped());
    for (args, reason) in [
        (json!({}), "recall needs `query`, `events` or `handle`"),
        (
            json!({"query": "  "}),
            "recall needs `query`, `events` or `handle`",
        ),
        (
            json!({"events": "1", "handle": "11111111/1"}),
            "recall: pass `handle` or `events`, not both",
        ),
        (
            json!({"events": "0:2"}),
            "recall: bad events '0:2' (expected a:b, a:, :b or a, 1-based)",
        ),
        (
            json!({"events": "1:2", "lines": "1:2"}),
            "recall: `lines` reads inside one event; name a single event",
        ),
        (
            json!({"query": "port", "lines": "1:2"}),
            "recall: `lines` needs `handle` or one event",
        ),
        (
            json!({"query": "x".repeat(MAX_QUERY_BYTES + 1)}),
            "recall: query over 256 bytes",
        ),
        (
            json!({"events": "1", "offset": 4}),
            "recall: `offset` continues one line; pass it with `lines`",
        ),
    ] {
        // An `error` answer is a successful result, so the loop sends it as
        // it is and the status line opens what the model reads (#7664).
        let result = recall(&fixture, args.clone()).await;
        assert!(!result.is_error(), "{args}");
        assert_eq!(
            result.output,
            format!("[recall status=error origin=arguments]\n{reason}"),
            "{args}"
        );
    }
    let unknown = recall(&fixture, json!({"session_id": OTHER, "query": "port"})).await;
    assert!(
        unknown.output.starts_with(
            "[recall status=error origin=arguments]\n\
             invalid recall arguments: unknown field `session_id`"
        ),
        "{}",
        unknown.output
    );
    // An over-long argument is repeated in part, so the answer stays short.
    let long = recall(&fixture, json!({"events": "9".repeat(40_000)})).await;
    assert!(long.output.len() < 300, "{}", long.output.len());
    assert!(
        long.output
            .starts_with("[recall status=error origin=arguments]\nrecall: bad events '999")
    );
}

fn context_with_limit(max_output_bytes: usize) -> ToolContext {
    let mut context = context(OWN);
    context.policy.max_output_bytes = max_output_bytes;
    context
}

/// The call a cut answer's closing note names.
fn continuation(output: &str) -> Option<Value> {
    let call = output
        .lines()
        .last()?
        .strip_prefix("[recall: ")?
        .split_once("; continue with ")?
        .1
        .strip_suffix(']')?;
    Some(serde_json::from_str(call).expect("the note holds a JSON call"))
}

/// Make `first` and then every call the answers name, to the end. Each answer
/// is `found`, fits `limit` whole (status line and note included) and passes
/// the registry's output contract at that limit unchanged.
async fn read_to_end(fixture: &Fixture, first: Value, limit: usize) -> Vec<String> {
    let mut answers = Vec::new();
    let mut next = Some(first);
    while let Some(args) = next {
        assert!(answers.len() < 400, "the continuation never ends: {args}");
        let result = fixture
            .tool
            .execute_with_context(args.clone(), &context_with_limit(limit))
            .await;
        assert!(result.success, "{args}");
        assert!(
            first_line(&result).starts_with("[recall status=found origin="),
            "{args}: {}",
            first_line(&result)
        );
        assert!(
            result.output.len() <= limit,
            "{args}: {} bytes over the limit {limit}",
            result.output.len()
        );
        let finished = finish_tool_result(
            result.clone(),
            &fixture.spill,
            "11111111",
            RECALL_TOOL,
            None,
            limit,
            false,
        );
        assert_eq!(finished.output, result.output, "{args}");
        next = continuation(&result.output);
        answers.push(result.output);
    }
    answers
}

/// The text the answers showed, in order: without status lines, event headers
/// and notes, and with a line cut across answers joined again.
fn shown_text(answers: &[String]) -> String {
    let mut text = String::new();
    for answer in answers {
        for line in answer.lines().skip(1) {
            if line.starts_with("--- event ") || line.starts_with("[recall: ") {
                continue;
            }
            match line.strip_suffix('…') {
                Some(part) => text.push_str(part),
                None => {
                    text.push_str(line);
                    text.push('\n');
                }
            }
        }
    }
    text
}

/// #7664: a line over the limit is cut inside the line and the note names the
/// byte to continue from, so a one-line result comes back whole across calls.
#[tokio::test]
async fn a_line_longer_than_the_limit_is_read_whole_across_calls_7664() {
    let fixture = setup(RecallArchive::new());
    let line = format!("{{\"blob\":\"{}\"}}", "aé😀z".repeat(5_000));
    let text = format!("{line}\ntail line\n");
    fixture
        .archive
        .absorb(&[ChatMessage::tool_result("c1", text.clone())]);
    let handle = store(&fixture, OWN, &text);

    let first = recall(&fixture, json!({"events": "1"})).await;
    let call = continuation(&first.output).expect("a cut answer names its continuation");
    let offset = call["offset"].as_u64().unwrap();
    assert!(
        (15_000..MAX_RECALL_BYTES as u64).contains(&offset),
        "{offset}"
    );
    assert_eq!(first_line(&first), "[recall status=found origin=event 1]");
    assert!(
        first.output.ends_with(&format!(
            "…\n[recall: line 1 of event 1 is {} bytes, shown up to byte {offset}; continue \
             with {{\"events\":\"1\",\"lines\":\"1:\",\"offset\":{offset}}}]",
            line.len()
        )),
        "{}",
        &first.output[first.output.len() - 200..]
    );

    // Both sources, at the default limit and under a small policy limit.
    for limit in [MAX_RECALL_BYTES, 700] {
        let event = read_to_end(&fixture, json!({"events": "1"}), limit).await;
        assert!(event.len() > 2, "{}", event.len());
        assert_eq!(shown_text(&event), text, "event at {limit}");
        let stored = read_to_end(&fixture, json!({"handle": handle}), limit).await;
        assert!(stored.len() > 2, "{}", stored.len());
        assert_eq!(shown_text(&stored), text, "stored output at {limit}");
    }

    // A filtered stored output continues inside the matching line too.
    let filtered = read_to_end(
        &fixture,
        json!({"handle": handle, "query": "BLOB"}),
        MAX_RECALL_BYTES,
    )
    .await;
    let call = continuation(&filtered[0]).unwrap();
    assert_eq!(call["handle"], handle.as_str());
    assert_eq!(call["query"], "BLOB");
    assert_eq!(call["lines"], "1:");
    assert!(call["offset"].as_u64().unwrap() > 15_000);
    assert!(filtered.len() > 2, "{}", filtered.len());

    // `offset` skips that many bytes of the first line of `lines`.
    let part = recall(&fixture, json!({"events": "1", "lines": "2", "offset": 5})).await;
    assert_eq!(
        part.output,
        "[recall status=found origin=event 1]\n--- event 1 (tool result) ---\nline"
    );
}

/// #7664: a cut stored output ends with the call that continues it, a filter
/// on it is case-insensitive as the schema says, and a bounded range keeps its
/// end.
#[tokio::test]
async fn a_cut_stored_output_names_the_call_that_continues_it_7664() {
    let fixture = setup(RecallArchive::new());
    let text: String = (1..=600)
        .map(|n| {
            let kind = if n % 2 == 0 { "EVEN" } else { "odd" };
            format!("row {n} {}\n", kind.repeat(20))
        })
        .collect();
    let handle = store(&fixture, OWN, &text);

    let first = recall(&fixture, json!({"handle": handle})).await;
    let shown = first
        .output
        .lines()
        .filter(|line| line.starts_with("row "))
        .count();
    assert!((100..600).contains(&shown), "{shown}");
    assert!(
        first.output.ends_with(&format!(
            "[recall: stored output {handle} has 600 lines, showing 1-{shown}; continue with \
             {{\"handle\":\"{handle}\",\"lines\":\"{}:\"}}]",
            shown + 1
        )),
        "{}",
        &first.output[first.output.len() - 200..]
    );
    for limit in [MAX_RECALL_BYTES, 700] {
        let whole = read_to_end(&fixture, json!({"handle": handle}), limit).await;
        assert_eq!(shown_text(&whole), text, "at {limit}");
    }

    // The filter matches whatever the case, and its continuation keeps it.
    let even = read_to_end(
        &fixture,
        json!({"handle": handle, "query": "row \\d+ even"}),
        MAX_RECALL_BYTES,
    )
    .await;
    assert!(even.len() > 1);
    let call = continuation(&even[0]).unwrap();
    assert_eq!(call["query"], "row \\d+ even");
    let next: usize = call["lines"]
        .as_str()
        .and_then(|lines| lines.strip_suffix(':'))
        .and_then(|line| line.parse().ok())
        .expect("an open range from the next matching line");
    assert!(
        even[0].ends_with(&format!(
            "[recall: stored output {handle} has more matching lines from line {next} on; \
             continue with {call}]"
        )),
        "{}",
        &even[0][even[0].len() - 200..]
    );
    let expected: String = text
        .lines()
        .enumerate()
        .filter(|(_, line)| line.contains("EVEN"))
        .map(|(index, line)| format!("{}:{line}\n", index + 1))
        .collect();
    assert_eq!(shown_text(&even), expected);

    // A bounded range stops at its end across the continuation.
    let ranged = read_to_end(
        &fixture,
        json!({"handle": handle, "lines": "10:400"}),
        4_096,
    )
    .await;
    let call = continuation(&ranged[0]).unwrap();
    assert!(call["lines"].as_str().unwrap().ends_with(":400"), "{call}");
    let expected: String = text
        .lines()
        .skip(9)
        .take(391)
        .map(|line| format!("{line}\n"))
        .collect();
    assert_eq!(shown_text(&ranged), expected);

    // Lines the output does not have.
    let beyond = recall(&fixture, json!({"handle": handle, "lines": "700:"})).await;
    assert!(
        beyond
            .output
            .ends_with("]\nNo such lines: this stored output has 600 lines."),
        "{}",
        beyond.output
    );
    assert!(first_line(&beyond).starts_with("[recall status=no_match origin=stored output"));
}

/// #7664: a search answer keeps the limit and counts the hits it left out.
#[tokio::test]
async fn a_search_answer_stays_inside_the_limit_and_counts_what_it_left_out_7664() {
    let fixture = setup(RecallArchive::new());
    let wide: String = (1..=30)
        .map(|n| format!("hit {n} {}\n", "😀".repeat(300)))
        .collect();
    fixture
        .archive
        .absorb(&[ChatMessage::tool_result("c1", wide)]);

    let found = recall(&fixture, json!({"query": "hit"})).await;
    assert!(found.output.len() <= MAX_RECALL_BYTES);
    let shown = found
        .output
        .lines()
        .filter(|line| line.starts_with("event 1 (tool result) line "))
        .count();
    assert!((10..MAX_RECALL_HITS).contains(&shown), "{shown}");
    assert!(
        found.output.ends_with(&format!(
            "[recall: {} more matching lines; narrow the query or pass `events`]\n\
             [recall: read a hit in context with {{\"events\":\"a:b\"}}]",
            30 - shown
        )),
        "{}",
        &found.output[found.output.len() - 200..]
    );

    // Under a small policy limit the first hit is still shown, cut to fit.
    let small = fixture
        .tool
        .execute_with_context(json!({"query": "hit"}), &context_with_limit(700))
        .await;
    assert!(small.output.len() <= 700, "{}", small.output.len());
    assert!(
        small.output.starts_with(
            "[recall status=found origin=events 1-1]\nevent 1 (tool result) line 1: hit 1 😀"
        ),
        "{}",
        &small.output[..120]
    );
    assert!(small.output.ends_with(
        "…\n[recall: 29 more matching lines; narrow the query or pass `events`]\n\
         [recall: read a hit in context with {\"events\":\"a:b\"}]"
    ));
}
