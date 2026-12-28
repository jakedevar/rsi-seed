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
use crate::monitor::process_error::TurnDiagnostics;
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

/// The rows of a turn that failed with this stream and exit code.
fn stored_rows(stream: &[StreamEvent]) -> Vec<ConversationEvent> {
    let (session_id, mut sequence) = (Uuid::new_v4(), 0);
    let mut turn = TurnDiagnostics::default();
    let mut rows = Vec::new();
    for event in stream {
        turn.observe(event);
        rows.extend(
            convert_recognized_stream_event(event, session_id, &mut sequence)
                .into_iter()
                .flatten(),
        );
    }
    rows.extend(
        turn.failure(Some(1))
            .map(|failure| failure.row(session_id, &mut sequence)),
    );
    rows
}

fn error_event(data: Value) -> StreamEvent {
    StreamEvent {
        event_type: "process_error".into(),
        data,
    }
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
    assert!(error.content.contains("provider error provider_exit"));
}

#[test]
fn only_a_failure_that_ends_the_turn_is_kept() {
    let kept = |events: &[StreamEvent], exit_code| {
        let mut turn = TurnDiagnostics::default();
        events.iter().for_each(|event| turn.observe(event));
        turn.failure(exit_code).map(|failure| {
            (
                failure.stop_reason.clone(),
                failure.row(Uuid::nil(), &mut 0).content,
            )
        })
    };
    let warning =
        error_event(json!({"error": "a warning", "source": "codex_event", "terminal": false}));
    let parse = error_event(json!({"error": "bad line", "source": "codex_parse"}));
    let stderr = error_event(json!({"source": "stderr", "error": concat!(
        "Error: not logged in\n",
        "2026-12-27T00:00:00Z ERROR codex_core::tools::router: 401\n",
        "  tool output 401",
    )}));
    let reply = StreamEvent {
        event_type: "assistant".into(),
        data: json!({}),
    };

    // Warnings say nothing; a clean exit with no stderr gives no reason.
    assert_eq!(kept(&[warning.clone(), parse.clone()], Some(0)), None);
    let (reason, text) = kept(&[warning, parse, stderr.clone()], Some(2)).unwrap();
    assert_eq!(reason, "provider_error:provider_exit");
    assert!(
        text.ends_with("exited with code 2\nError: not logged in"),
        "{text}"
    );
    // Once the model has answered, stderr is not the reason.
    let (_, text) = kept(&[reply, stderr.clone()], Some(2)).unwrap();
    assert!(text.ends_with("exited with code 2"), "{text}");
    // The provider's own terminal error wins, with its typed class only.
    let refused = error_event(json!({"error": REFUSED, "terminal": true}));
    let (reason, text) = kept(&[stderr, refused], Some(1)).unwrap();
    assert_eq!(reason, "provider_error:unclassified");
    assert!(text.ends_with(REFUSED), "{text}");
    let limit = error_event(
        json!({"error": "limit", "error_class": "codex_usage_limit", "terminal": true}),
    );
    assert_eq!(
        kept(&[limit], None).unwrap().0,
        "provider_error:codex_usage_limit"
    );
}

#[test]
fn the_row_is_a_bounded_visible_system_row_without_credentials() {
    let key = format!("sk-proj-{}", "FaKe0".repeat(8));
    let long = format!("start {key}\u{1b}[0m {} end", "word ".repeat(4000));
    let mut turn = TurnDiagnostics::default();
    turn.observe(&error_event(
        json!({"error": long, "source": key, "error_class": key, "terminal": true}),
    ));
    let row = turn.failure(Some(1)).unwrap().row(Uuid::nil(), &mut 0);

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
