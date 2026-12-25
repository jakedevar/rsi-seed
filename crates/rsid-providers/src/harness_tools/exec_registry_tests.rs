//! #7427: npm/Yarn registry auth values never reach the model through the
//! Harness `exec_command` and `shell` tools, however reads split them and
//! wherever the head/tail cut falls. Fixture values only; the fixture trees
//! live in fresh temporary directories.

use super::*;
use rsi_common::credential_file_guard::REGISTRY_CREDENTIAL_MARKER;

/// A fixture registry value, assembled from parts; never a real token. It
/// shares no 8-byte window with the marker or the fixture paths.
fn fixture_value() -> String {
    ["fx7427", "q9Zk", "W3vN", "p0Lm"].join("-")
}

/// No 8-byte window of `value` survives in `rendered`.
fn assert_no_fragment(rendered: &str, value: &str, case: &str) {
    let leaked = value
        .as_bytes()
        .windows(8)
        .any(|window| rendered.as_bytes().windows(8).any(|seen| seen == window));
    assert!(
        !leaked,
        "{case}: rendered output kept a fragment of the value: {rendered:?}"
    );
}

fn render(stream: &[u8], capacity: usize, bearer: Option<&str>, chunk: usize) -> String {
    let mut buffer = HeadTailBuffer::redacting(capacity, bearer);
    for piece in stream.chunks(chunk) {
        buffer.push(piece);
    }
    buffer.finish();
    buffer.render()
}

/// A tree a recursive grep reaches: `.npmrc` at the root and in a package.
fn fixture_tree(value: &str) -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("fixture dir");
    std::fs::write(root.path().join(".npmrc"), format!("_authToken={value}\n")).unwrap();
    std::fs::create_dir(root.path().join("pkg")).unwrap();
    std::fs::write(
        root.path().join("pkg/.npmrc"),
        format!("//registry.example/:_authToken={value}\nalways-auth=true\n"),
    )
    .unwrap();
    std::fs::write(root.path().join("pkg/notes.txt"), "no credential here\n").unwrap();
    root
}

fn context_in(working_dir: &Path, max_output_bytes: usize) -> ToolContext {
    ToolContext {
        session_id: None,
        working_dir: working_dir.to_path_buf(),
        cancel: CancellationToken::new(),
        event_sink: None,
        policy: rsid_harness::tools::ToolPolicy {
            max_output_bytes,
            ..rsid_harness::tools::ToolPolicy::default()
        },
    }
}

/// The head cut and the tail cut land inside the value at every offset and
/// every read size: no fragment of it is rendered, with or without the
/// session bearer pass in front.
#[test]
fn head_tail_buffer_never_renders_a_registry_value_fragment() {
    let value = fixture_value();
    let bearer = uuid::Uuid::new_v4().simple().to_string();
    let line = format!("./.npmrc:_authToken={value}\n");
    // Capacity 64: a 32-byte head and a 32-byte tail around the marker.
    for pre in 0..48 {
        for post in [0, 1, 5, 17, 31, 40] {
            let stream = format!("{}{line}{}", "p".repeat(pre), "z".repeat(post));
            for chunk in [1, 2, 3, 7, 64, 8192] {
                for secret in [None, Some(bearer.as_str())] {
                    let rendered = render(stream.as_bytes(), 64, secret, chunk);
                    assert_no_fragment(
                        &rendered,
                        &value,
                        &format!("pre {pre} post {post} chunk {chunk}"),
                    );
                }
            }
        }
    }
    // Uncut, the line keeps its key and gets the marker; the bearer beside it
    // is still redacted.
    let stream = format!("token {bearer}\n{line}");
    for chunk in [1, 5, 8192] {
        let rendered = render(stream.as_bytes(), 4096, Some(&bearer), chunk);
        assert!(
            rendered
                == format!("token [REDACTED]\n./.npmrc:_authToken={REGISTRY_CREDENTIAL_MARKER}\n"),
            "chunk {chunk}: {rendered:?}"
        );
    }
}

/// A line still being written is held only while it may hold a value; the
/// exited snapshot shows it redacted, and a later read completes it.
#[tokio::test]
async fn an_exited_snapshot_redacts_a_held_registry_line() {
    let value = fixture_value();
    let state = ProcessState::with_meta(None, None, String::new(), 4096, 4096, None);
    let push = |bytes: String| {
        let state = Arc::clone(&state);
        async move { state.output.lock().await.stdout.push(bytes.as_bytes()) }
    };
    push("ready\nx:_authToken=".to_string()).await;
    push(value[..12].to_string()).await;
    assert!(state.snapshot().await.output == "ready\n");
    state.exit_code.store(0, Ordering::Release);
    let settled = state.snapshot().await.output;
    assert!(
        settled == format!("ready\nx:_authToken={REGISTRY_CREDENTIAL_MARKER}"),
        "{settled:?}"
    );
    push(format!("{}\ndone", &value[12..])).await;
    let settled = state.snapshot().await.output;
    assert!(
        settled == format!("ready\nx:_authToken={REGISTRY_CREDENTIAL_MARKER}\ndone"),
        "{settled:?}"
    );
}

/// End to end: `grep -r _authToken .` over a tree holding `.npmrc` returns the
/// marker to the model at every output budget, including budgets whose head
/// or tail cut falls inside a value.
#[tokio::test]
async fn exec_recursive_grep_returns_the_registry_marker() {
    let value = fixture_value();
    let tree = fixture_tree(&value);
    let registry = default_process_registry();
    for budget in [24, 32, 40, 52, 64, 4096] {
        let result = ExecCommandTool::new(Arc::clone(&registry), None, None, None)
            .execute_with_context(
                json!({"cmd": "grep -r _authToken .", "yield_time_ms": 10000, "max_output_tokens": budget}),
                &context_in(tree.path(), 4096),
            )
            .await;
        let text = result_text(&result);
        let value_json: Value = serde_json::from_str(&text).expect("typed JSON result");
        let output = value_json["output"].as_str().expect("output text");
        assert!(
            value_json["exit_code"] == 0,
            "budget {budget}: {value_json}"
        );
        assert_no_fragment(&text, &value, &format!("budget {budget}"));
        if budget == 4096 {
            assert!(
                output.contains(&format!(
                    "./.npmrc:_authToken={REGISTRY_CREDENTIAL_MARKER}\n"
                )),
                "{output:?}"
            );
            assert!(
                output.contains(&format!(
                    "./pkg/.npmrc://registry.example/:_authToken={REGISTRY_CREDENTIAL_MARKER}\n"
                )),
                "{output:?}"
            );
        }
    }
    registry.shutdown_processes().await;
}

/// The same on a terminal: the PTY reader feeds the same redacting buffer.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn exec_tty_recursive_grep_returns_the_registry_marker() {
    let value = fixture_value();
    let tree = fixture_tree(&value);
    let registry = default_process_registry();
    let result = ExecCommandTool::new(Arc::clone(&registry), None, None, None)
        .execute_with_context(
            json!({"cmd": "grep -r _authToken .", "tty": true, "yield_time_ms": 10000}),
            &context_in(tree.path(), 4096),
        )
        .await;
    let text = result_text(&result);
    let value_json: Value = serde_json::from_str(&text).expect("typed JSON result");
    if value_json["error_code"] == "tty_unavailable" {
        registry.shutdown_processes().await;
        return;
    }
    assert_no_fragment(&text, &value, "tty");
    let output = value_json["output"].as_str().expect("output text");
    assert!(output.contains(REGISTRY_CREDENTIAL_MARKER), "{output:?}");
    registry.shutdown_processes().await;
}

/// The one-shot `shell` tool redacts the captured output before it is
/// truncated or returned.
#[tokio::test]
async fn shell_recursive_grep_returns_the_registry_marker() {
    let value = fixture_value();
    let tree = fixture_tree(&value);
    for budget in [60, 4096] {
        let result = super::super::shell::ShellTool::default()
            .execute_with_context(
                json!({"command": "grep -r _authToken . && grep -r _authToken . >&2 && exit 3"}),
                &context_in(tree.path(), budget),
            )
            .await;
        assert_no_fragment(&result.output, &value, &format!("budget {budget}"));
        if budget == 4096 {
            assert!(
                result.output.contains(&format!(
                    "./.npmrc:_authToken={REGISTRY_CREDENTIAL_MARKER}\n"
                )),
                "{:?}",
                result.output
            );
            let stderr = result
                .output
                .split("--- stderr ---")
                .nth(1)
                .expect("stderr part");
            assert!(
                stderr.contains(REGISTRY_CREDENTIAL_MARKER),
                "{:?}",
                result.output
            );
        }
    }
}
