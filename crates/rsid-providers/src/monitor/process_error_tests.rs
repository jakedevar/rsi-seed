//! #9761: a stand-in provider CLI behind the real adapters, and the rows the
//! daemon stores for what it sent. This runs inside a confined worker, unlike
//! the daemon tests in `seedd`.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rsi_common::types::{ConversationEvent, EventType, SessionProvider};
use rsid_store::model_control::CliExecutionCapability;
use rsid_store::model_control::registry::RuntimeExecutionRoute;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::claude::{ClaudeClient, LaunchConfig, StreamEvent};
use crate::codex::CodexClient;
use crate::config::{Config, RuntimeConfig};
use crate::monitor::process_error::{ProcessError, TurnDiagnostics};
use crate::monitor::stream_rows::convert_recognized_stream_event;

fn install(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn launch_config(dir: &Path, provider: SessionProvider) -> LaunchConfig {
    LaunchConfig {
        working_dir: Some(dir.to_path_buf()),
        provider: Some(provider),
        inject_harness_preamble: false,
        ..LaunchConfig::for_query("PONG")
    }
}

/// Every event the Codex adapter forwards from one run of `script`.
async fn codex_stream(script: &str) -> Vec<StreamEvent> {
    let dir = tempfile::tempdir().unwrap();
    let helper = install(dir.path(), "helper", "#!/bin/sh\nexit 0\n");
    let binary = install(dir.path(), "codex", script);
    let client = CodexClient::with_paths_for_test(
        binary,
        helper,
        RuntimeConfig::from_config(&Config::default()),
    );
    let (mut process, mut events) = client
        .launch(
            &launch_config(dir.path(), SessionProvider::Codex),
            CliExecutionCapability::for_test(RuntimeExecutionRoute::CodexCli),
        )
        .unwrap();
    let mut seen = Vec::new();
    while let Some(event) = events.recv().await {
        seen.push(event);
    }
    let _ = process.wait().await;
    seen
}

/// Every event the Claude adapter forwards from one run of `script`.
async fn claude_stream(script: &str) -> Vec<StreamEvent> {
    let dir = tempfile::tempdir().unwrap();
    let binary = install(dir.path(), "claude", script);
    let (mut process, mut events) = ClaudeClient::with_binary_path_for_test(binary)
        .launch(
            &launch_config(dir.path(), SessionProvider::Claude),
            CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
        )
        .unwrap();
    let mut seen = Vec::new();
    while let Some(event) = events.recv().await {
        seen.push(event);
    }
    let _ = process.wait().await;
    seen
}

fn stored_rows(stream: &[StreamEvent]) -> Vec<ConversationEvent> {
    let (session_id, mut sequence) = (Uuid::new_v4(), 0);
    stream
        .iter()
        .filter_map(|event| convert_recognized_stream_event(event, session_id, &mut sequence))
        .flatten()
        .collect()
}

fn error_event(data: Value) -> StreamEvent {
    StreamEvent {
        event_type: "process_error".into(),
        data,
    }
}

fn row(data: Value) -> ConversationEvent {
    ProcessError::from_stream(&error_event(data)).row(Uuid::nil(), &mut 0)
}

const REFUSED: &str =
    "The 'gpt-6.3-astra' model is not supported when using Codex with a ChatGPT account.";

fn refusing_codex() -> String {
    format!(
        r#"#!/bin/sh
cat >/dev/null
cat <<'EOF'
{{"type":"thread.started","thread_id":"tid-9761"}}
{{"type":"turn.started"}}
{{"type":"turn.failed","error":{{"message":"{REFUSED}"}}}}
EOF
exit 1
"#
    )
}

#[tokio::test]
async fn a_stand_ins_process_error_text_reaches_the_stored_rows() {
    let rows = stored_rows(&codex_stream(&refusing_codex()).await);
    assert!(
        rows.iter().any(|row| row.content.contains(REFUSED)),
        "the provider's reason was thrown away: {rows:#?}"
    );
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_key_in_a_stand_ins_error_reaches_neither_the_rows_nor_the_log() {
    // Built from parts so no key-shaped literal is committed.
    let key = format!("sk-proj-{}", "FaKe0".repeat(8));
    let log = Log::default();
    let writer = log.clone();
    let _capture = rsid_core::test_tracing::set_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish(),
    );
    let script = format!(
        "#!/bin/sh\ncat >/dev/null\n\
         echo 'unexpected status 401 Unauthorized: Incorrect API key provided: {key}' >&2\n\
         echo 'not json {key}'\nexit 1\n"
    );
    let rows = stored_rows(&claude_stream(&script).await);
    let logged = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();

    assert!(logged.contains("Claude CLI stderr"), "{logged}");
    assert!(!logged.contains(&key), "{logged}");
    let stored = serde_json::to_string(&rows).unwrap();
    assert!(!stored.contains(&key), "{stored}");
    let error = rows
        .iter()
        .find(|row| {
            row.content
                .contains("Incorrect API key provided: [REDACTED]")
        })
        .unwrap_or_else(|| panic!("no error row: {rows:#?}"));
    assert!(
        error
            .content
            .contains("provider error provider_auth_invalid")
    );
}

#[test]
fn each_failure_is_named_by_its_class() {
    for (data, class) in [
        (
            json!({"error": "Not logged in · Please run /login"}),
            "provider_login_required",
        ),
        (
            json!({"error": "unexpected status 401 Unauthorized"}),
            "provider_auth_invalid",
        ),
        (json!({"error": REFUSED}), "model_unavailable:gpt-6.3-astra"),
        (
            json!({"error": "sandbox-exec: sandbox_apply: Operation not permitted"}),
            "sandbox_denied",
        ),
        (
            json!({"error": "thread 'main' panicked at src/main.rs:1:1"}),
            "provider_crashed",
        ),
        (
            json!({"error": "limit", "error_class": "codex_usage_limit"}),
            "codex_usage_limit",
        ),
        (
            json!({"error": "pipe", "error_class": "provider_output_read_error"}),
            "provider_output_read_error",
        ),
        (
            json!({"error": "x", "source": "harness", "error_class": "transport",
                "detail_code": "connect"}),
            "harness:transport:connect",
        ),
        (json!({"message": "something else"}), "unclassified"),
        (json!({}), "unclassified"),
    ] {
        assert_eq!(
            ProcessError::from_stream(&error_event(data.clone())).stop_reason,
            format!("provider_error:{class}"),
            "{data}"
        );
    }
}

#[test]
fn the_row_is_a_bounded_visible_system_row_without_credentials() {
    let key = format!("sk-proj-{}", "FaKe0".repeat(8));
    let long = format!("start {key}\u{1b} {} end", "word ".repeat(4000));
    let row = row(json!({"error": long, "source": key, "error_class": key}));

    assert_eq!(row.event_type, EventType::System);
    assert!(row.role.is_none());
    assert!(row.is_provider_health_notice());
    assert!(row.content.chars().count() < 4300, "{}", row.content.len());
    assert!(row.content.contains("characters omitted"));
    assert!(row.content.contains("start [REDACTED] "), "{}", row.content);
    assert!(row.content.ends_with(" end"));
    assert!(!row.content.contains('\u{1b}'));
    let stored = serde_json::to_string(&row).unwrap();
    assert!(!stored.contains(&key), "{stored}");
}

#[test]
fn a_failed_turn_takes_the_class_of_the_error_that_ended_it() {
    let mut turn = TurnDiagnostics::default();
    assert_eq!(turn.stop_reason(None), None);
    turn.observe(&error_event(
        json!({"error": "a warning", "terminal": false}),
    ));
    turn.observe(&error_event(json!({"error": REFUSED, "terminal": true})));
    turn.observe(&error_event(
        json!({"error": "unexpected status 401 Unauthorized", "terminal": false}),
    ));
    turn.observe(&error_event(
        json!({"error": "exit status 1", "terminal": true}),
    ));

    let refused = Some("provider_error:model_unavailable:gpt-6.3-astra".to_string());
    assert_eq!(turn.stop_reason(None), refused);
    assert_eq!(turn.stop_reason(Some("success")), refused);
    assert_eq!(turn.stop_reason(Some("error_during_execution")), refused);
    assert_eq!(turn.stop_reason(Some("provider_budget_exceeded")), None);
}

#[test]
fn an_unknown_event_type_is_counted_and_named_once() {
    let mut turn = TurnDiagnostics::default();
    let event = |event_type: &str, data: Value| StreamEvent {
        event_type: event_type.into(),
        data,
    };
    for _ in 0..3 {
        turn.unrecognized(&event("brand_new_event", json!({})));
    }
    turn.unrecognized(&crate::provider::unrecognized_event("from_an_adapter"));
    for index in 0..20 {
        turn.unrecognized(&event(&format!("z{index:02}"), json!({})));
    }

    let mut sequence = 7;
    let rows = turn.unrecognized_rows(Uuid::nil(), &mut sequence);
    let text: Vec<&str> = rows.iter().map(|row| row.content.as_str()).collect();
    assert_eq!(rows.len(), 17, "{text:#?}");
    assert_eq!(sequence, 24);
    assert!(
        text[0].ends_with("type \"brand_new_event\" (3 events)"),
        "{text:#?}"
    );
    assert!(
        text[1].ends_with("type \"from_an_adapter\" (1 event)"),
        "{text:#?}"
    );
    assert!(
        text[16].ends_with("beyond the first 16 (6 events)"),
        "{text:#?}"
    );
}

#[tokio::test]
async fn a_token_cut_at_8192_bytes_by_the_adapter_leaves_no_part() {
    // Made up, and assembled so no line here has the shape of a credential.
    let token = ["a0AfH6SMB7x9k2", "LmN3pQrStUvWx"].concat();
    let line = format!("{}{token} end of line", "no ".repeat(2726));
    let script = format!("#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{line}'\nexit 1\n");
    let seen = codex_stream(&script).await;

    let all: String = seen.iter().map(|event| event.data.to_string()).collect();
    assert!(all.contains("Failed to parse"), "{all}");
    assert!(!all.contains(&token[..14]), "{all}");
}
