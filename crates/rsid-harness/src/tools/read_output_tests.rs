// #7665: read_output reads only the calling session's own stored outputs.

use super::*;
use crate::tools::ToolPolicy;
use rsi_common::spill::SpillMeta;
use serde_json::json;
use tokio_util::sync::CancellationToken;

const OWN: &str = "11111111-2222-4333-8444-555555555555";
const OTHER: &str = "11111111-9999-4333-8444-555555555555";

struct Fixture {
    tool: ReadOutputTool,
    root: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

fn setup() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let config = Arc::new(SpillConfig {
        root: dir.path().to_path_buf(),
        max_bytes: 64,
        max_lines: 4,
        disabled: false,
    });
    Fixture {
        tool: ReadOutputTool::new(config),
        root: dir.path().to_path_buf(),
        _dir: dir,
    }
}

fn store(fixture: &Fixture, session: &str, text: &str) -> String {
    let meta = SpillMeta {
        tool: "shell",
        command: None,
        exit: Some(0),
    };
    spill::store(&fixture.root, session, &meta, text.as_bytes()).unwrap()
}

fn context(session: Option<&str>) -> ToolContext {
    ToolContext {
        session_id: session.map(|id| id.parse().unwrap()),
        working_dir: ".".into(),
        cancel: CancellationToken::new(),
        event_sink: None,
        policy: ToolPolicy::default(),
    }
}

async fn read_as(fixture: &Fixture, session: Option<&str>, args: Value) -> ToolResult {
    fixture
        .tool
        .execute_with_context(args, &context(session))
        .await
}

fn refusal_text(handle: &str) -> String {
    format!(
        "[recall status=refused origin=stored output {handle}]\n\
         read_output reads only this session's own history and stored outputs; this handle \
         belongs to another session."
    )
}

#[tokio::test]
async fn own_handle_is_read_with_range_and_grep_unchanged_7665() {
    let fixture = setup();
    let own = store(
        &fixture,
        OWN,
        "build ok\ntest result: 41 passed\nSECRET-A\n",
    );
    assert_eq!(own, format!("{OWN}/1"));

    let whole = read_as(&fixture, Some(OWN), json!({"handle": own})).await;
    assert!(whole.success);
    assert_eq!(whole.output, "build ok\ntest result: 41 passed\nSECRET-A\n");
    let grep = read_as(
        &fixture,
        Some(OWN),
        json!({"handle": own, "grep": "passed"}),
    )
    .await;
    assert_eq!(grep.output, "2:test result: 41 passed\n");
    let range = read_as(&fixture, Some(OWN), json!({"handle": own, "range": "1:1"})).await;
    assert_eq!(range.output, "build ok\n");
    let miss = read_as(&fixture, Some(OWN), json!({"handle": own, "grep": "nope"})).await;
    assert_eq!(miss.output, "(no lines matched)");
}

#[tokio::test]
async fn a_line_over_the_limit_is_read_whole_by_following_its_offsets_7967() {
    let fixture = setup();
    let line: String = (0..20_000).map(|n| format!("{n:05}é;")).collect();
    assert!(line.len() > 150_000);
    let own = store(&fixture, OWN, &format!("header\n{line}\n"));

    let first = read_as(&fixture, Some(OWN), json!({"handle": own})).await;
    assert_eq!(
        first.output,
        "header\n[read_output: showing 1 of 2 lines; narrow with range or grep]"
    );

    let mut rebuilt = String::new();
    let mut offset = None;
    for _ in 0..20 {
        let mut args = json!({"handle": own, "range": "2:2"});
        if let Some(offset) = offset {
            args["offset"] = json!(offset);
        }
        let part = read_as(&fixture, Some(OWN), args).await;
        assert!(part.success, "{part:?}");
        assert!(part.output.len() <= MAX_READ_OUTPUT_BYTES);
        let Some((text, note)) = part.output.rsplit_once("\n[read_output: bytes ") else {
            rebuilt.push_str(&part.output);
            offset = None;
            break;
        };
        rebuilt.push_str(text);
        let (_, next) = note.rsplit_once("continue with offset ").unwrap();
        let next: usize = next.trim_end_matches(']').parse().unwrap();
        assert_eq!(next, rebuilt.len());
        offset = Some(next);
    }
    assert_eq!(offset, None, "the last part carries no note");
    assert_eq!(rebuilt, format!("{line}\n"));

    let past = read_as(
        &fixture,
        Some(OWN),
        json!({"handle": own, "range": "2:2", "offset": rebuilt.len()}),
    )
    .await;
    assert_eq!(
        past.output,
        format!(
            "(no text at offset {}; the selection ends there)",
            rebuilt.len()
        )
    );
}

#[tokio::test]
async fn a_foreign_handle_or_a_missing_session_is_refused_7665() {
    let fixture = setup();
    let own = store(&fixture, OWN, "own output\n");
    let other = store(&fixture, OTHER, "other session output\nSECRET-B\n");

    let foreign = read_as(&fixture, Some(OWN), json!({"handle": other})).await;
    assert!(foreign.success);
    assert_eq!(foreign.output, refusal_text(&other));

    let legacy_of_other = store(&fixture, "deadbeef", "legacy other output\n");
    let guessed = read_as(&fixture, Some(OWN), json!({"handle": legacy_of_other})).await;
    assert_eq!(guessed.output, refusal_text(&legacy_of_other));

    let anonymous = read_as(&fixture, None, json!({"handle": own})).await;
    assert_eq!(anonymous.output, refusal_text(&own));
    let without_context = fixture
        .tool
        .execute(json!({"handle": own}), Path::new("."))
        .await;
    assert_eq!(without_context.output, refusal_text(&own));

    let theirs = read_as(&fixture, Some(OTHER), json!({"handle": other})).await;
    assert_eq!(theirs.output, "other session output\nSECRET-B\n");
}

#[tokio::test]
async fn malformed_and_expired_handles_are_not_reads_7665() {
    let fixture = setup();
    for bad in ["../99999999/1", "11111111", "/etc/passwd"] {
        let result = read_as(&fixture, Some(OWN), json!({"handle": bad})).await;
        assert!(!result.success, "{bad}");
        assert!(result.error_msg.unwrap().starts_with("bad handle"));
    }
    let gone = read_as(&fixture, Some(OWN), json!({"handle": format!("{OWN}/9")})).await;
    assert!(
        gone.output.starts_with(&format!(
            "[recall status=unavailable origin=stored output {OWN}/9]"
        )),
        "{}",
        gone.output
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_symlinked_payload_or_session_dir_is_refused_7665() {
    use std::os::unix::fs::symlink;

    let fixture = setup();
    let handle = store(&fixture, OWN, "local output\n");
    let elsewhere = setup();
    let outside_handle = store(&elsewhere, OWN, "external output\n");
    assert_eq!(handle, outside_handle);

    let stored = fixture.root.join(&handle);
    let outside = elsewhere.root.join(&handle);
    for (entry, target) in [
        (stored.with_extension("out"), outside.with_extension("out")),
        (fixture.root.join(OWN), elsewhere.root.join(OWN)),
    ] {
        let backup = entry.with_extension("backup");
        std::fs::rename(&entry, &backup).unwrap();
        symlink(target, &entry).unwrap();
        let result = read_as(&fixture, Some(OWN), json!({"handle": handle})).await;
        assert_eq!(
            result.output,
            format!(
                "[recall status=refused origin=stored output {handle}]\n\
                 This stored output could not be safely opened for this session."
            )
        );
        std::fs::remove_file(&entry).unwrap();
        std::fs::rename(backup, entry).unwrap();
    }
    let valid = read_as(&fixture, Some(OWN), json!({"handle": handle})).await;
    assert_eq!(valid.output, "local output\n");
}
