//! #7473: Antigravity launch tests with a fake agy that serves the real agy
//! 1.5.13 `--help` text and the captured fixture streams under `fixtures/`.
use super::stream::AGY_EMPTY_RESULT;
use super::*;
use serde_json::Value;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use tempfile::TempDir;

const HELP_1_5_13: &str = include_str!("fixtures/help-1.5.13.txt");
const TURN: &str = include_str!("fixtures/turn.ndjson");
const RESUME: &str = include_str!("fixtures/resume.ndjson");
const EMPTY_RESULT: &str = include_str!("fixtures/empty_result.ndjson");

fn test_launch_config(query: &str) -> LaunchConfig {
    LaunchConfig {
        completion_gates: None,
        query: query.to_string(),
        title: None,
        agent_role: None,
        epic_spawn_ordinal: None,
        working_dir: None,
        provider: None,
        model: None,
        configured_context_window: None,
        max_turns: None,
        system_prompt: None,
        resume_session_id: None,
        session_kind: None,
        project_id: None,
        rsi_session_id: None,
        rsi_socket: None,
        rsi_session_token: None,
        continued_from: None,
        openai_base_url: None,
        openai_api_key: None,
        disable_deferred_tool_loading: false,
        conversation_history: None,
        workflow_id: None,
        workflow_id_override: None,
        max_retries: None,
        group_id: None,
        parent_id: None,
        effort: None,
        issue_identifier: None,
        issue_url: None,
        issue_tracker_id: None,
        scheduled_job_id: None,
        model_invocation_owner: None,
        model_invocation_dedup_key: None,
        model_invocation_request_fingerprint: None,
        skip_project_model_default: false,
        tool_policy: None,
        model_invocation_purpose:
            rsi_common::model_control::ModelInvocationPurpose::SessionLaunchFresh,
        sandbox: None,
        cargo_target_dir: None,
        execution_scratch: None,
        is_eval: false,
        skip_context_pipeline: false,
        capability_class: None,
        tags: vec![],
        topology_node_id: None,
        topology_iteration: 0,
        structured_handoff: false,
        exec_target: rsi_common::exec_target::ExecTarget::Host,
        bench_profile: None,
        loop_knobs: rsi_common::bench_profile::LoopKnobs::default(),
        inject_harness_preamble: true,
        seed_agent_tools: false,
    }
}

fn kinds(events: &[StreamEvent]) -> Vec<&str> {
    events
        .iter()
        .map(|event| event.event_type.as_str())
        .collect()
}

/// A fake agy: `--help` prints `help` (as agy does, on stderr); a turn records
/// argv, stdin and environment, then prints `stream`.
#[cfg(unix)]
fn install_fake_agy(dir: &std::path::Path, help: &str, stream: &str) -> PathBuf {
    let binary_path = dir.join("agy");
    fs::write(dir.join("help.txt"), help).unwrap();
    fs::write(dir.join("stream.ndjson"), stream).unwrap();
    fs::write(
        &binary_path,
        r#"#!/usr/bin/env bash
set -euo pipefail
fixture_dir="${0%/*}"
if [[ "${1:-}" == "--help" ]]; then cat "$fixture_dir/help.txt" >&2; exit 0; fi
: > "$fixture_dir/agy_args.bin"
for arg in "$@"; do
  printf '%s\0' "$arg" >> "$fixture_dir/agy_args.bin"
done
printf '%s' "${GEMINI_SYSTEM_MD:-}" > "$fixture_dir/agy_gemini_system_md.txt"
printf '%s|%s|%s|%s|%s' "${CARGO_TARGET_DIR:-}" "${TMPDIR:-}" "${SEED_PROCESS_OWNERSHIP_NAMESPACE:-}" "${SEED_SESSION_ID:-}" "${SEED_MODEL_INVOCATION_ID:-}" > "$fixture_dir/agy_exec_env.txt"
cat > "$fixture_dir/agy_stdin.txt"
cat "$fixture_dir/stream.ndjson"
"#,
    )
    .expect("write fake agy");
    let mut perms = fs::metadata(&binary_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&binary_path, perms).unwrap();
    binary_path
}

fn read_nul_args(dir: &std::path::Path) -> Vec<String> {
    let bytes = fs::read(dir.join("agy_args.bin")).expect("read captured args");
    bytes
        .split(|b| *b == 0)
        .filter(|arg| !arg.is_empty())
        .map(|arg| String::from_utf8(arg.to_vec()).expect("utf8 arg"))
        .collect()
}

/// The prompt agy read: the `content` of the one stream-json stdin message.
fn stdin_prompt(dir: &std::path::Path) -> String {
    let stdin = fs::read_to_string(dir.join("agy_stdin.txt")).expect("read captured stdin");
    assert_eq!(stdin.lines().count(), 1, "one stdin message: {stdin:?}");
    let message: Value = serde_json::from_str(stdin.trim_end()).expect("stdin is JSON");
    assert_eq!(message["event"], "user");
    message["message"]["content"]
        .as_str()
        .expect("string content")
        .to_string()
}

#[cfg(unix)]
async fn run_fake(dir: &std::path::Path, stream: &str, config: &LaunchConfig) -> Vec<StreamEvent> {
    let client = AgyClient {
        binary_path: install_fake_agy(dir, HELP_1_5_13, stream),
        runtime_config: None,
    };
    let (mut process, mut rx) = client
        .launch(
            config,
            CliExecutionCapability::for_test(RuntimeExecutionRoute::AntigravityCli),
        )
        .expect("launch fake agy");
    assert!(process.wait().await.expect("wait fake agy").success());
    let mut events = Vec::new();
    while let Some(event) = rx.recv().await {
        events.push(event);
    }
    events
}

#[test]
fn test_agy_client_availability() {
    // Documents behavior without asserting (Antigravity may or may not be installed)
    println!("Antigravity CLI available: {}", AgyClient::is_available());
}

#[tokio::test]
async fn test_discover_models_returns_entries() {
    // A binary that cannot run falls back to the static list.
    let client = AgyClient {
        runtime_config: None,
        binary_path: PathBuf::new(),
    };
    let models = client.discover_models().await;
    assert_eq!(models.len(), FALLBACK_MODELS.len());
    assert_eq!(models[0].0, "gemini-3.8-flash-low");
    assert!(
        models.iter().all(|(id, _)| !id.starts_with("claude-")),
        "Antigravity is Gemini-only — no Claude models should appear in the static list"
    );
}

#[test]
fn parse_models_reads_the_agy_models_listing() {
    let out = "Fetching available models...\ngemini-3.8-flash-low\tGemini 3.8 Flash (Low)\n\
               claude-opus-5-5-high\tClaude Opus 5.5 (High)\n\
               gpt-oss-120b-medium\tGPT-OSS 120B (Medium)\n";
    assert_eq!(
        parse_models(out),
        vec![
            (
                "gemini-3.8-flash-low".to_string(),
                "Gemini 3.8 Flash (Low)".to_string()
            ),
            (
                "gpt-oss-120b-medium".to_string(),
                "GPT-OSS 120B (Medium)".to_string()
            ),
        ]
    );
}

#[test]
fn agy_1_5_13_help_lists_every_required_flag() {
    assert_eq!(missing_flags(HELP_1_5_13), Vec::<&str>::new());
    let without = HELP_1_5_13.replace("--input-format", "--other-format");
    assert_eq!(missing_flags(&without), vec!["--input-format"]);
}

#[cfg(unix)]
#[tokio::test]
async fn launch_streams_the_turn_and_sends_the_prompt_on_stdin() {
    let block = "<docregblock>\n\
/spawn_child kind=Bug tags=e2e\n\
QUERY:\n\
worker prompt body\n\
</docregblock>";
    let directive = rsid_ops::spawn_directive::SpawnDirective::parse(block)
        .unwrap()
        .unwrap();
    let tmp = TempDir::new().expect("tempdir");
    let workdir = tmp.path().join("work");
    fs::create_dir_all(&workdir).expect("create workdir");
    let mut config = test_launch_config(&directive.query);
    config.working_dir = Some(workdir.clone());
    config.system_prompt = Some("assembled worker preamble".to_string());

    let events = run_fake(tmp.path(), TURN, &config).await;
    assert_eq!(
        kinds(&events),
        ["system", "tool_use", "tool_result", "assistant", "result"]
    );
    assert_eq!(stdin_prompt(tmp.path()), "worker prompt body");
    let args = read_nul_args(tmp.path());
    assert_eq!(
        args,
        [
            "--output-format",
            "stream-json",
            "--input-format",
            "stream-json",
            "--dangerously-skip-permissions",
            "--print-timeout",
            "60m",
        ]
    );
    let system_md =
        PathBuf::from(fs::read_to_string(tmp.path().join("agy_gemini_system_md.txt")).unwrap());
    let expected_system_md = workdir.join(".gemini").join("system.md");
    assert_eq!(system_md, expected_system_md);
    assert_eq!(
        fs::read_to_string(&expected_system_md).unwrap(),
        "assembled worker preamble"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn antigravity_resume_launch_passes_conversation_model_and_effort() {
    let tmp = TempDir::new().expect("tempdir");
    let mut config = test_launch_config("next turn");
    config.model = Some("gemini-3.8-flash-low".to_string());
    config.effort = Some("xhigh".to_string());
    config.resume_session_id = Some("ac29c5fc-1c8f-496d-b8e1-8f24508f50b6".to_string());

    let events = run_fake(tmp.path(), RESUME, &config).await;
    assert_eq!(kinds(&events), ["system", "assistant", "result"]);
    let args = read_nul_args(tmp.path());
    assert!(args.contains(&"--conversation=ac29c5fc-1c8f-496d-b8e1-8f24508f50b6".to_string()));
    assert!(args.contains(&"--model=gemini-3.8-flash-low".to_string()));
    assert!(!args.iter().any(|arg| arg.starts_with("--effort")));
    assert_eq!(stdin_prompt(tmp.path()), "next turn");
}

/// #8786: agy refuses `--effort` beside a model id that encodes an effort.
#[cfg(unix)]
#[tokio::test]
async fn antigravity_suffixed_model_never_sends_a_conflicting_effort_8786() {
    let tmp = TempDir::new().expect("tempdir");
    let mut config = test_launch_config("review");
    config.model = Some("gemini-4-neon-xhigh".to_string());
    config.effort = Some("high".to_string());
    run_fake(tmp.path(), TURN, &config).await;
    let args = read_nul_args(tmp.path());
    assert!(args.contains(&"--model=gemini-4-neon-xhigh".to_string()));
    assert!(!args.iter().any(|arg| arg.starts_with("--effort")));
}

#[test]
fn launch_effort_passes_effort_only_beside_a_model_without_one_8786() {
    assert_eq!(
        launch_effort(Some("gemini-4-neon-xhigh"), Some("high")),
        None
    );
    assert_eq!(
        launch_effort(Some("gemini-4-neon-high"), Some("high")),
        None
    );
    assert_eq!(
        launch_effort(Some("gemini-4-neon"), Some("high")),
        Some("high")
    );
    assert_eq!(launch_effort(None, Some("low")), Some("low"));
    assert_eq!(effort_in_model_id("Gemini-4-Neon-XHigh"), Some("xhigh"));
    assert_eq!(effort_in_model_id(" gemini-4-neon-high "), Some("high"));
    assert_eq!(
        launch_effort(Some(" Gemini-4-Neon-HIGH"), Some("high")),
        None
    );
    assert_eq!(launch_effort(Some("gemini-4-neon-xhigh"), None), None);
    for model in crate::agy::FALLBACK_MODELS.iter().map(|(id, _)| *id) {
        assert!(effort_in_model_id(model).is_some(), "{model}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn antigravity_exit_zero_empty_result_settles_as_typed_failure() {
    let tmp = TempDir::new().expect("tempdir");
    let events = run_fake(tmp.path(), EMPTY_RESULT, &test_launch_config("x")).await;
    assert_eq!(kinds(&events), ["system", "process_error"]);
    assert_eq!(events[1].data["error_class"], AGY_EMPTY_RESULT);
}

/// #4509: a pinned manager effort is one Antigravity takes, and a suffixed model id omits it (#8786).
#[cfg(unix)]
#[tokio::test]
async fn antigravity_launch_names_the_effort_pinned_under_a_ceiling() {
    let tmp = TempDir::new().expect("tempdir");
    let pinned = rsi_common::harness_manager_v2::ManagerLaunchChoiceV2 {
        provider: rsi_common::types::SessionProvider::Antigravity,
        model: "gemini-3.6-flash-high".into(),
        effort: None,
    }
    .pinned_under(Some("max"));
    assert_eq!(pinned.effort.as_deref(), Some("high"));
    let mut config = test_launch_config("pinned");
    config.model = Some(pinned.model.clone());
    config.effort = pinned.effort;
    run_fake(tmp.path(), TURN, &config).await;
    assert!(
        !read_nul_args(tmp.path())
            .iter()
            .any(|arg| arg.starts_with("--effort"))
    );
}

#[cfg(unix)]
#[tokio::test]
async fn antigravity_unsuffixed_model_keeps_the_requested_effort_8786() {
    let tmp = TempDir::new().expect("tempdir");
    let mut config = test_launch_config("plain");
    config.model = Some("gemini-3.5-flash".to_string());
    config.effort = Some("high".to_string());
    run_fake(tmp.path(), TURN, &config).await;
    assert!(read_nul_args(tmp.path()).contains(&"--effort=high".to_string()));
}

#[cfg(unix)]
#[tokio::test]
async fn antigravity_prompts_reach_stdin_verbatim_and_never_argv() {
    for prompt in [
        "---\ndate: test\n---\n# Handoff",
        "-x",
        "--help",
        "\"quoted\"\n\ttab",
    ] {
        let tmp = TempDir::new().expect("tempdir");
        run_fake(tmp.path(), TURN, &test_launch_config(prompt)).await;
        assert_eq!(stdin_prompt(tmp.path()), prompt);
        assert!(!read_nul_args(tmp.path()).iter().any(|arg| arg == prompt));
    }
}

#[cfg(unix)]
#[test]
fn antigravity_launch_rejects_unsupported_effort() {
    let tmp = TempDir::new().expect("tempdir");
    let client = AgyClient {
        binary_path: install_fake_agy(tmp.path(), HELP_1_5_13, TURN),
        runtime_config: None,
    };
    let mut config = test_launch_config("next turn");
    config.effort = Some("ultra".to_string());

    assert!(matches!(
        client.launch(
            &config,
            CliExecutionCapability::for_test(RuntimeExecutionRoute::AntigravityCli),
        ),
        Err(DaemonError::InvalidParam(message))
            if message == "Antigravity effort must be low, medium, high, xhigh, or max"
    ));
}

/// #7473: a CLI whose `--help` lacks a flag the adapter passes refuses the
/// launch with a typed error naming the flag; no turn is started.
#[cfg(unix)]
#[tokio::test]
async fn unsupported_cli_refuses_with_the_missing_flag_named() {
    let tmp = TempDir::new().expect("tempdir");
    let old_help = HELP_1_5_13.replace("--input-format", "--plain");
    let client = AgyClient {
        binary_path: install_fake_agy(tmp.path(), &old_help, TURN),
        runtime_config: None,
    };
    let refusal = client
        .launch(
            &test_launch_config("x"),
            CliExecutionCapability::for_test(RuntimeExecutionRoute::AntigravityCli),
        )
        .err()
        .expect("refused");
    let DaemonError::Process(message) = refusal else {
        panic!("expected a Process refusal, got {refusal:?}");
    };
    assert!(
        message.starts_with("agy_cli_unsupported: missing_flag=--input-format:"),
        "{message}"
    );
    assert!(tmp.path().join("help.txt").exists());
    assert!(
        !tmp.path().join("agy_args.bin").exists(),
        "no turn may start on an unsupported CLI"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn antigravity_launch_stamps_authenticated_execution_environment() {
    use rsid_store::sandbox::execution_scratch::SandboxExecutionScratch;

    let fixture_base = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap().join("target"))
        .join("slice8-agy-provider-fixtures");
    fs::create_dir_all(&fixture_base).unwrap();
    let root = tempfile::Builder::new()
        .prefix("scratch-")
        .tempdir_in(&fixture_base)
        .unwrap();
    let scratch = SandboxExecutionScratch::prepare_for_test(root.path()).unwrap();
    let tmp = tempfile::Builder::new()
        .prefix("agy-provider-")
        .tempdir_in(&fixture_base)
        .unwrap();
    let binary_path = install_fake_agy(tmp.path(), HELP_1_5_13, TURN);
    let client = AgyClient {
        binary_path,
        runtime_config: None,
    };
    let session_id = uuid::Uuid::new_v4();
    let mut config = test_launch_config("scratch");
    config.working_dir = Some(root.path().to_path_buf());
    config.rsi_session_id = Some(session_id);
    config.execution_scratch = Some(scratch.clone());
    let (mut process, _) = client
        .launch(
            &config,
            CliExecutionCapability::for_test(RuntimeExecutionRoute::AntigravityCli),
        )
        .unwrap();
    assert!(process.wait().await.unwrap().success());
    let values = fs::read_to_string(tmp.path().join("agy_exec_env.txt")).unwrap();
    let parts: Vec<_> = values.split('|').collect();
    assert_eq!(parts[0], scratch.target().display().to_string());
    assert_eq!(parts[1], scratch.temp().display().to_string());
    assert_eq!(
        parts[2],
        rsi_common::identity::process_ownership_namespace()
    );
    assert_eq!(parts[3], session_id.to_string());
    assert!(!parts[4].is_empty());

    let ordinary_root = tempfile::Builder::new()
        .prefix("ordinary-")
        .tempdir_in(&fixture_base)
        .unwrap();
    let mut ordinary = test_launch_config("ordinary");
    ordinary.working_dir = Some(ordinary_root.path().to_path_buf());
    ordinary.rsi_session_id = Some(session_id);
    let (mut process, _) = client
        .launch(
            &ordinary,
            CliExecutionCapability::for_test(RuntimeExecutionRoute::AntigravityCli),
        )
        .unwrap();
    assert!(process.wait().await.unwrap().success());
    let values = fs::read_to_string(tmp.path().join("agy_exec_env.txt")).unwrap();
    let parts: Vec<_> = values.split('|').collect();
    assert_eq!(
        parts[0],
        std::env::var(rsi_common::identity::ENV_CARGO_TARGET_DIR).unwrap_or_default()
    );
    assert_eq!(
        parts[1],
        std::env::var(rsi_common::identity::ENV_TMPDIR).unwrap_or_default()
    );
    // Every rsi-launched provider process carries the daemon's ownership
    // namespace, even on an ordinary (non-scratch) launch. Compare with the
    // namespace the launcher stamps, not the caller's ambient variable,
    // which is empty outside an rsi session (#881).
    assert_eq!(
        parts[2],
        rsi_common::identity::process_ownership_namespace()
    );
    assert_eq!(parts[3], session_id.to_string());
    assert!(!parts[4].is_empty());
}

/// #7473 live smoke: one short real turn with a Flash model and one resume
/// turn, through the real agy CLI signed in on this host. Spends Antigravity
/// quota, so it runs only by hand:
/// `cargo test -p rsid-providers --lib -- --exact agy::tests::live_agy_turn_and_resume --ignored`.
#[tokio::test]
#[ignore = "live: spends the operator's Antigravity quota (#7473)"]
async fn live_agy_turn_and_resume() {
    let client = AgyClient::new().expect("agy installed");
    let dir = TempDir::new().unwrap();
    let mut config = test_launch_config("Reply with exactly one word: pong");
    config.working_dir = Some(dir.path().to_path_buf());
    config.model = Some("gemini-3.8-flash".to_string());
    config.effort = Some("low".to_string());
    let turn = |config: LaunchConfig| {
        let client = client.clone();
        async move {
            let execution = CliExecutionCapability::for_test(RuntimeExecutionRoute::AntigravityCli);
            let (mut process, mut rx) = client.launch(&config, execution).expect("launch");
            let mut events = Vec::new();
            while let Some(event) = rx.recv().await {
                println!("{} {}", event.event_type, event.data);
                events.push(event);
            }
            assert!(process.wait().await.unwrap().success());
            events
        }
    };
    let first = turn(config.clone()).await;
    let id = first[0].data["session_id"]
        .as_str()
        .expect("conversation id")
        .to_string();
    let result = first.last().unwrap();
    assert_eq!(result.event_type, "result", "{first:?}");
    assert!(result.data["usage"]["input_tokens"].as_u64().unwrap() > 0);
    assert!(first.iter().any(|event| event.event_type == "assistant"));

    config.query = "Repeat the single word you replied with last time.".to_string();
    config.resume_session_id = Some(id.clone());
    let second = turn(config).await;
    let result = second.last().unwrap();
    assert_eq!(result.event_type, "result", "{second:?}");
    assert_eq!(result.data["session_id"], id.as_str());
    let text = second
        .iter()
        .filter(|event| event.event_type == "assistant")
        .map(|event| event.data["message"]["content"][0]["text"].to_string())
        .collect::<String>();
    assert!(text.to_lowercase().contains("pong"), "{text}");
}
