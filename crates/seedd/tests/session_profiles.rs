//! #9764: session launch profiles on the built daemon with stand-in provider
//! CLIs: the arguments each profile sends, refusals that name the profiles a
//! provider has, and a profile stored with its session row and kept across a
//! restart. The stand-ins load no AGENTS.md; only a real session shows that.

mod support;

use std::fs;
#[cfg(target_os = "linux")]
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use rsi_common::rpc::INVALID_PARAMS;
#[cfg(target_os = "linux")]
use rsi_common::rpc::{RpcError, RpcRequest, RpcResponse};
use rsi_common::types::{SessionProvider, SessionStatus};
use serde_json::{Value, json};
use support::bundle::stage_bundle;
use support::{Client, Instance, disk_scratch, git, repository, scratch, staged};
use uuid::Uuid;

const RECORDING_STAND_IN: &str = r#"#!/bin/sh
set -eu
name="$(basename "$0")"
case "${1:-}" in
  auth) echo '{"loggedIn":true,"authMethod":"stand-in"}'; exit 0 ;;
  --help) echo '--output-format --input-format --dangerously-skip-permissions --print-timeout --model --effort --conversation'; exit 0 ;;
  --version) echo 'codex-cli 0.180.0'; exit 0 ;;
  models) exit 0 ;;
esac
dir="$(dirname "$0")"
count_file="$dir/calls-$name"
n=$(($(cat "$count_file" 2>/dev/null || echo 0) + 1))
echo "$n" > "$count_file"
printf '%s\0' "$@" > "$dir/argv-$name-$n.bin"

case "$name" in
  claude)
    native="claude-native-${SEED_SESSION_ID:-1}"
    prev=""
    last=""
    for arg in "$@"; do
      if [ "$prev" = "--resume" ]; then native="$arg"; fi
      case "$arg" in --resume=*) native="${arg#--resume=}";; esac
      prev="$arg"
      last="$arg"
    done
    if [ "$last" = "--" ]; then
      cat >/dev/null
    fi
    printf '{"type":"system","subtype":"init","session_id":"%s","model":"fake-model","claude_code_version":"0.0.0-fake"}\n' "$native"
    printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"claude-ok-%s"}]}}\n' "$n"
    printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":5,"num_turns":1,"total_cost_usd":0.001,"result":"done","session_id":"%s"}\n' "$native"
    ;;
  codex)
    stdin_text="$(cat)"
    printf '%s' "$stdin_text" > "$dir/stdin-codex-$n.txt"
    thread="c637e97a-e1da-4004-8e2a-ff4b63abfa40"
    if [ "${1:-}" = "exec" ] && [ "${2:-}" = "resume" ]; then
      thread="${3:-$thread}"
    fi
    codex_home="${CODEX_HOME:-$HOME/.codex}"
    mkdir -p "$codex_home/sessions"
    printf '{"type":"session_meta","payload":{"id":"%s","cwd":"%s"}}\n' "$thread" "$PWD" \
      > "$codex_home/sessions/rollout-$thread.jsonl"
    printf '{"type":"thread.started","thread_id":"%s"}\n' "$thread"
    echo '{"type":"turn.started"}'
    printf '{"type":"item.completed","item":{"type":"agent_message","text":"codex-ok-%s"}}\n' "$n"
    echo '{"type":"turn.completed","usage":{"input_tokens":5,"output_tokens":2}}'
    ;;
  agy)
    cat >/dev/null
    conv="agy-native-${SEED_SESSION_ID:-1}"
    for arg in "$@"; do
      case "$arg" in --conversation=*) conv="${arg#--conversation=}";; esac
    done
    printf '{"event":"init","conversation_id":"%s","init":{"model":"gemini-4-neon-medium"}}\n' "$conv"
    printf '{"event":"step_update","step_update":{"step_index":0,"step_type":"agent_response","state":"DONE","text_delta":"agy-ok-%s"}}\n' "$n"
    printf '{"event":"result","result":{"conversation_id":"%s","status":"SUCCESS","response":"done","num_turns":1}}\n' "$conv"
    ;;
esac
"#;

fn run_unfenced(client: &mut Client) {
    client
        .call(
            "UpdateDaemonConfig",
            json!({ "field": "worker_fs_isolation", "value": "off" }),
        )
        .expect("worker_fs_isolation off");
}

fn install_all_stand_ins(one: &Instance) {
    one.install_provider(RECORDING_STAND_IN);
    for cli in ["codex", "agy"] {
        let dest = one.bin.join(cli);
        fs::copy(one.bin.join("claude"), &dest).expect("copy stand-in");
        staged::ready(&dest);
    }
}

fn read_argv(one: &Instance, cli: &str, call: u32) -> Vec<String> {
    let raw = fs::read(one.bin.join(format!("argv-{cli}-{call}.bin")))
        .unwrap_or_else(|err| panic!("read argv-{cli}-{call}.bin: {err}"));
    if raw.is_empty() {
        return Vec::new();
    }
    let trimmed = raw.strip_suffix(b"\0").unwrap_or(&raw);
    trimmed
        .split(|&b| b == 0)
        .map(|slice| String::from_utf8(slice.to_vec()).expect("utf-8 arg"))
        .collect()
}

fn calls_count(one: &Instance, cli: &str) -> u32 {
    fs::read_to_string(one.bin.join(format!("calls-{cli}")))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

fn wait_settled(client: &mut Client, session_id: Uuid) -> Value {
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        let raw = client
            .call("GetSession", json!({ "session_id": session_id }))
            .expect("GetSession");
        let status: SessionStatus =
            serde_json::from_value(raw["status"].clone()).expect("valid SessionStatus");
        if status == SessionStatus::Completed {
            return raw;
        }
        assert!(
            status != SessionStatus::Failed && Instant::now() < deadline,
            "session {session_id} settled unexpectedly: {raw}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn workspace_root() -> PathBuf {
    Path::new(rsi_common::manifest_dir!())
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .to_path_buf()
}

#[test]
fn unknown_profile_is_refused_with_known_names_at_launch() {
    if support::skip_if_already_seatbelt_confined(
        "unknown_profile_is_refused_with_known_names_at_launch",
    ) {
        return;
    }
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let one = Instance::start(&base, "prof-unknown");
    install_all_stand_ins(&one);
    let mut client = one.client();
    run_unfenced(&mut client);

    for (provider, model) in [
        (SessionProvider::Claude, "fake-model"),
        (SessionProvider::Codex, "gpt-5.4"),
        (SessionProvider::Antigravity, "gemini-4-neon-medium"),
    ] {
        let err = client
            .call(
                "LaunchSession",
                json!({
                    "query": "should not start",
                    "working_dir": one.work,
                    "provider": provider,
                    "model": model,
                    "profile": "bogus-profile",
                    "tags": ["profile-check"],
                }),
            )
            .expect_err("unknown profile must be refused");
        assert_eq!(err.code, INVALID_PARAMS, "{provider:?}: {err:?}");
        assert!(
            err.message.contains("bogus-profile")
                && err.message.contains("default")
                && err.message.contains("lean"),
            "refusal for {provider:?} must name unknown and known profiles, got: {}",
            err.message
        );
    }

    let harness_err = client
        .call(
            "LaunchSession",
            json!({
                "query": "should not start",
                "working_dir": one.work,
                "provider": SessionProvider::Harness,
                "model": "z-ai/glm-5.3-flash",
                "profile": "bogus-harness",
                "tags": ["profile-check"],
            }),
        )
        .expect_err("unknown profile on Harness must be refused");
    assert_eq!(harness_err.code, INVALID_PARAMS, "{harness_err:?}");
    assert!(
        harness_err.message.contains("bogus-harness") && harness_err.message.contains("default"),
        "Harness refusal must name known profiles, got: {}",
        harness_err.message
    );

    assert_eq!(calls_count(&one, "claude"), 0);
    assert_eq!(calls_count(&one, "codex"), 0);
    assert_eq!(calls_count(&one, "agy"), 0);
}

/// The complete arguments of a first and a continued turn of each provider CLI,
/// with this run's paths and ids named by what they are.
fn default_arguments(base: &Path, name: &str, profile: Option<&str>) -> Value {
    let bundle = base.join("bundle");
    let mut one =
        Instance::start_program(base, name, bundle.join(rsi_common::identity::DAEMON_BINARY));
    install_all_stand_ins(&one);
    let mut client = one.client();
    run_unfenced(&mut client);
    let mut recorded = serde_json::Map::new();
    for (provider, cli, model) in [
        (SessionProvider::Claude, "claude", "claude-sonnet-4-6"),
        (SessionProvider::Codex, "codex", "gpt-5.4"),
        (SessionProvider::Antigravity, "agy", "gemini-4-neon-medium"),
    ] {
        let mut request = json!({ "query": "hello default", "working_dir": one.work,
            "provider": provider, "model": model, "tags": ["profile-default"] });
        if let Some(profile) = profile {
            request["profile"] = json!(profile);
        }
        let launched = client.call("LaunchSession", request).expect("launch");
        let id: Uuid = serde_json::from_value(launched["session_id"].clone()).expect("uuid");
        wait_settled(&mut client, id);
        client
            .call(
                "ContinueSession",
                json!({ "session_id": id, "query": "hello again" }),
            )
            .expect("continue");
        wait_settled(&mut client, id);
        for call in [1, 2] {
            let argv: Vec<String> = read_argv(&one, cli, call)
                .iter()
                .map(|arg| {
                    let mut arg = arg
                        .replace(one.root.to_str().unwrap(), "<instance>")
                        .replace(bundle.to_str().unwrap(), "<bundle>")
                        .replace(&id.to_string(), "<session>");
                    // Codex's trust hash covers the hook command, bundle path included.
                    if let Some(at) = arg.find("sha256:") {
                        arg.replace_range(at..at + "sha256:".len() + 64, "<hook hash>");
                    }
                    arg
                })
                .collect();
            recorded.insert(format!("{cli} turn {call}"), json!(argv));
        }
    }
    drop(client);
    assert!(one.stop().success(), "{}", one.stderr());
    Value::Object(recorded)
}

/// `default_arguments.json` holds what the commit before profiles (c62fa3b)
/// recorded with this same function.
#[test]
fn default_arguments_are_those_from_before_profiles() {
    if support::skip_if_already_seatbelt_confined(
        "default_arguments_are_those_from_before_profiles",
    ) {
        return;
    }
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    stage_bundle(&base);
    let before: Value =
        serde_json::from_str(include_str!("fixtures/default_arguments.json")).expect("recording");
    for (name, profile) in [("omitted", None), ("named", Some("default"))] {
        let now = default_arguments(&base, name, profile);
        assert_eq!(now, before, "{name}: {now:#}");
    }
}

#[test]
fn lean_persists_across_restart_and_continue() {
    if support::skip_if_already_seatbelt_confined("lean_persists_across_restart_and_continue") {
        return;
    }
    let scratch = disk_scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let bundle = stage_bundle(&base);
    let mut one = Instance::start_program(
        &base,
        "prof-lifecycle",
        bundle.join(rsi_common::identity::DAEMON_BINARY),
    );
    install_all_stand_ins(&one);
    let mut client = one.client();
    run_unfenced(&mut client);

    // 1. Codex and Antigravity `lean` pass each official CLI's supported lean flags.
    let mut codex_lean_id = None;
    for (provider, cli, model) in [
        (SessionProvider::Codex, "codex", "gpt-5.4"),
        (SessionProvider::Antigravity, "agy", "gemini-4-neon-medium"),
    ] {
        let id_lean: Uuid = serde_json::from_value(
            client
                .call(
                    "LaunchSession",
                    json!({
                        "query": "hello lean provider",
                        "working_dir": one.work,
                        "provider": provider,
                        "model": model,
                        "profile": "lean",
                        "tags": ["profile-lean"],
                    }),
                )
                .expect("launch lean")["session_id"]
                .clone(),
        )
        .expect("uuid");
        let row_lean = wait_settled(&mut client, id_lean);
        assert_eq!(row_lean["profile"], "lean");
        let lean_argv = read_argv(&one, cli, 1);
        if cli == "codex" {
            codex_lean_id = Some(id_lean);
            assert!(
                lean_argv
                    .windows(2)
                    .any(|w| w == ["--web-search", "disabled"]),
                "Codex lean must disable web search: {lean_argv:?}"
            );
            assert!(
                lean_argv.iter().any(|a| a == "--no-subagents"),
                "Codex lean fresh turn must pass --no-subagents: {lean_argv:?}"
            );
            assert!(
                lean_argv.iter().any(|a| a == "--no-read-memories"),
                "Codex lean fresh turn must pass --no-read-memories: {lean_argv:?}"
            );
            assert!(
                lean_argv
                    .windows(2)
                    .any(|w| w == ["-c", "skills.bundled.enabled=false"]),
                "Codex lean must disable bundled skills: {lean_argv:?}"
            );
            assert!(
                lean_argv
                    .iter()
                    .any(|a| a.starts_with("mcp_servers.seed-agent.args=")
                        && a.contains("--on-demand")),
                "Codex lean must use on-demand Seed MCP args: {lean_argv:?}"
            );
        } else {
            assert!(
                lean_argv.iter().any(|a| a == "--disable-slash-commands"),
                "Antigravity lean must pass --disable-slash-commands: {lean_argv:?}"
            );
        }
    }

    // 2. Claude `lean` sends exactly the four tools and the short prompt, leaves the project's
    //    AGENTS.md to the CLI, and keeps `lean` across restart + continue.
    let repo_parent = base.join("lean-project");
    fs::create_dir_all(&repo_parent).expect("create repo_parent");
    let repo = repository(&repo_parent);
    let agents_body = "# Repo Agents Rules\nRun focused checks before committing.\n";
    fs::write(repo.join("AGENTS.md"), agents_body).expect("write repo AGENTS.md");
    git(&repo, &["add", "AGENTS.md"]);
    git(&repo, &["commit", "-q", "-m", "add AGENTS.md"]);

    let lean_id: Uuid = serde_json::from_value(
        client
            .call(
                "LaunchSession",
                json!({
                    "query": "lean turn 1",
                    "working_dir": repo,
                    "provider": SessionProvider::Claude,
                    "model": "fake-model",
                    "profile": "lean",
                    "tags": ["profile-lean"],
                }),
            )
            .expect("launch claude lean")["session_id"]
            .clone(),
    )
    .expect("uuid");
    let lean_row = wait_settled(&mut client, lean_id);
    assert_eq!(lean_row["profile"], "lean", "{lean_row}");

    let list: Vec<Value> = client.read("ListSessions", json!({}));
    let listed_lean = list
        .iter()
        .find(|s| s["id"].as_str() == Some(&lean_id.to_string()))
        .expect("lean session in ListSessions");
    assert_eq!(listed_lean["profile"], "lean");

    let check_claude_lean_argv = |argv: &[String], label: &str| {
        let tools_flags: Vec<&String> = argv.iter().filter(|a| a.starts_with("--tools")).collect();
        assert_eq!(
            tools_flags,
            vec!["--tools=Bash,Read,Edit,Write"],
            "{label}: expected exact four tools, got {argv:?}"
        );
        let sys = argv
            .iter()
            .find_map(|a| a.strip_prefix("--system-prompt="))
            .unwrap_or_else(|| panic!("{label}: missing --system-prompt= in {argv:?}"));
        assert!(
            sys.contains("Bash, Read, Edit and Write") && !sys.contains("Repo Agents Rules"),
            "{label}: expected the short prompt alone, got: {sys}"
        );
        assert!(
            !argv.iter().any(|a| a.starts_with("--setting-sources")),
            "{label}: lean Claude must keep the settings sources of `default`: {argv:?}"
        );
        let mcp_idx = argv
            .iter()
            .position(|a| a == "--mcp-config")
            .unwrap_or_else(|| panic!("{label}: missing --mcp-config in {argv:?}"));
        let mcp_json: Value =
            serde_json::from_str(&argv[mcp_idx + 1]).expect("valid --mcp-config json");
        let mcp_args = mcp_json["mcpServers"]["seed-agent"]["args"]
            .as_array()
            .expect("seed-agent args array");
        assert!(
            mcp_args.iter().any(|v| v.as_str() == Some("--seed"))
                && mcp_args.iter().any(|v| v.as_str() == Some("--on-demand")),
            "{label}: expected --seed and --on-demand in mcp args, got {mcp_args:?}"
        );
    };

    let lean_turn1_argv = read_argv(&one, "claude", 1);
    check_claude_lean_argv(&lean_turn1_argv, "turn 1");

    // Restart seedd on the same home and verify record + continued turn keep `lean`.
    drop(client);
    assert!(one.stop().success(), "clean SIGTERM stop before restart");
    one.spawn();
    let mut client = one.client();

    let after_restart = client
        .call("GetSession", json!({ "session_id": lean_id }))
        .expect("GetSession after restart");
    assert_eq!(
        after_restart["profile"], "lean",
        "restarted daemon must keep stored profile: {after_restart}"
    );

    client
        .call(
            "ContinueSession",
            json!({
                "session_id": lean_id,
                "query": "lean turn 2 after restart",
            }),
        )
        .expect("ContinueSession after restart");
    let after_continue = wait_settled(&mut client, lean_id);
    assert_eq!(after_continue["profile"], "lean");

    let lean_turn2_argv = read_argv(&one, "claude", 2);
    assert!(
        lean_turn2_argv.iter().any(|a| a.starts_with("--resume=")),
        "turn 2 must pass --resume: {lean_turn2_argv:?}"
    );
    check_claude_lean_argv(&lean_turn2_argv, "turn 2 after restart");

    // Verify Codex `lean` also survives restart + `ContinueSession` (keeping resume-compatible flags).
    let codex_lean_id = codex_lean_id.expect("codex lean session id");
    client
        .call(
            "ContinueSession",
            json!({
                "session_id": codex_lean_id,
                "query": "codex lean turn 2 after restart",
            }),
        )
        .expect("ContinueSession codex lean after restart");
    let codex_after_continue = wait_settled(&mut client, codex_lean_id);
    assert_eq!(codex_after_continue["profile"], "lean");
    let codex_turn2_argv = read_argv(&one, "codex", 2);
    assert_eq!(
        &codex_turn2_argv[..2],
        ["exec", "resume"],
        "{codex_turn2_argv:?}"
    );
    assert!(
        codex_turn2_argv
            .windows(2)
            .any(|w| w == ["--web-search", "disabled"]),
        "Codex lean resume must keep --web-search disabled: {codex_turn2_argv:?}"
    );
    assert!(
        codex_turn2_argv
            .windows(2)
            .any(|w| w == ["-c", "skills.bundled.enabled=false"]),
        "Codex lean resume must keep bundled skills off: {codex_turn2_argv:?}"
    );
    assert!(
        codex_turn2_argv
            .iter()
            .any(|a| a.starts_with("mcp_servers.seed-agent.args=") && a.contains("--on-demand")),
        "Codex lean resume must keep on-demand Seed MCP args: {codex_turn2_argv:?}"
    );
    assert!(
        !codex_turn2_argv
            .iter()
            .any(|a| a == "--no-subagents" || a == "--no-read-memories"),
        "Codex exec resume must omit fresh-only --no-subagents/--no-read-memories: {codex_turn2_argv:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn run_session_sh_selects_profile_refuses_unknown_and_exercises_on_demand_control_tools() {
    let scratch = disk_scratch();
    let bundle = stage_bundle(scratch.path());
    let repo = repository(&scratch.path().join("repo"));

    let script = workspace_root().join("scripts/seed/run-session.sh");
    let runs_dir = scratch.path().join("runs");
    fs::create_dir_all(&runs_dir).expect("create runs");
    fs::set_permissions(&runs_dir, fs::Permissions::from_mode(0o700)).expect("chmod runs");

    let base_cmd = || {
        let mut cmd = Command::new(&script);
        cmd.env_remove("SEED_HOME")
            .env_remove("SEED_SOCKET")
            .env_remove("SEED_DAEMON_SOCKET_PATH")
            .env_remove("SEED_SANDBOX_BASE")
            .env_remove("SEED_SESSION_TOKEN")
            .env_remove("SEED_SESSION_ID")
            .env("LANG", "C.UTF-8")
            .env("SEED_RUN_TMPDIR", &runs_dir);
        cmd
    };

    // 1. Unknown --profile is refused with known names.
    let bad = base_cmd()
        .args([
            "--stand-in",
            "--bundle",
            bundle.to_str().unwrap(),
            "--project-dir",
            repo.to_str().unwrap(),
            "--prompt",
            "PONG",
            "--profile",
            "not-a-profile",
        ])
        .output()
        .expect("run unknown --profile");
    assert!(!bad.status.success(), "unknown --profile must fail");
    let bad_stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(
        bad_stderr.contains("not-a-profile")
            && bad_stderr.contains("default")
            && bad_stderr.contains("lean"),
        "expected unknown + known profile names on stderr, got:\n{bad_stderr}"
    );

    // 2. `--profile lean` reaches the fenced provider and exposes compact on-demand Seed tools.
    let provider_path = scratch.path().join("lean-probe-claude");
    fs::write(
        &provider_path,
        r##"#!/bin/sh
set -eu
case "${1:-}" in
  auth) echo '{"loggedIn":true,"authMethod":"stand-in"}'; exit 0 ;;
  --version) echo '0.0.0 (stand-in)'; exit 0 ;;
esac
tools_arg=""
mcp_entry=""
prev=""
last=""
for arg in "$@"; do
  [ "$prev" != "--mcp-config" ] || mcp_entry=$(printf '%s' "$arg" | jq -c '.mcpServers["seed-agent"]')
  case "$arg" in
    --tools=*) tools_arg="${arg#--tools=}" ;;
  esac
  prev="$arg"
  last="$arg"
done
[ "$last" != "--" ] || cat >/dev/null
eval "set -- $(printf '%s' "$mcp_entry" | jq -r '[.command] + .args | @sh')"
mcp_out=$(printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' \
  | "$@" 2>/dev/null)
list_line=$(printf '%s\n' "$mcp_out" | jq -c 'select(.id == 2) | .result.tools')
list_count=$(printf '%s' "$list_line" | jq 'length')
list_bytes=$(printf '%s' "$list_line" | wc -c | tr -d '[:space:]')
summary="tools=$tools_arg mcp_count=$list_count mcp_bytes=$list_bytes"
id="22222222-3333-4444-8555-666666666666"
printf '{"type":"system","subtype":"init","session_id":"%s","model":"stand-in"}\n' "$id"
jq -nc --arg t "$summary" '{type:"assistant",message:{role:"assistant",content:[{type:"text",text:$t}]}}'
printf '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"usage":{"input_tokens":10,"output_tokens":4},"result":"done","session_id":"%s"}\n' "$id"
"##,
    )
    .expect("write stand-in provider");
    fs::set_permissions(&provider_path, fs::Permissions::from_mode(0o700)).expect("chmod");
    staged::ready(&provider_path);

    let lean_out = base_cmd()
        .args([
            "--stand-in",
            "--stand-in-provider",
            provider_path.to_str().unwrap(),
            "--bundle",
            bundle.to_str().unwrap(),
            "--project-dir",
            repo.to_str().unwrap(),
            "--prompt",
            "PONG",
            "--profile",
            "lean",
            "--timeout",
            "45",
        ])
        .output()
        .expect("run --profile lean");
    assert_eq!(
        lean_out.status.code(),
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&lean_out.stdout),
        String::from_utf8_lossy(&lean_out.stderr)
    );
    let lean_json: Value =
        serde_json::from_slice(&lean_out.stdout).expect("valid run-session JSON");
    assert_eq!(lean_json["profile"], "lean", "{lean_json}");
    let reply = lean_json["last_reply"].as_str().expect("last_reply");
    assert!(
        reply.contains("tools=Bash,Read,Edit,Write") && reply.contains("mcp_count=2"),
        "unexpected lean probe reply: {reply}"
    );
}

/// Holds its first turn open so the test can speak as that session, then
/// answers each later call at once.
#[cfg(target_os = "linux")]
const PARENT_STAND_IN: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
case "${1:-}" in
  auth) echo '{"loggedIn":true,"authMethod":"stand-in"}'; exit 0 ;;
esac
printf '{"type":"system","subtype":"init","session_id":"native-%s","model":"fake-model","claude_code_version":"0.0.0-fake"}\n' "$SEED_SESSION_ID"
if mkdir "$dir/held" 2>/dev/null; then
  printf '%s' "$SEED_MODEL_INVOCATION_ID" > "$dir/parent-inv"
  printf '%s' "$SEED_SESSION_TOKEN" > "$dir/parent-token.tmp"
  mv "$dir/parent-token.tmp" "$dir/parent-token"
  while [ ! -e "$dir/parent-release" ]; do [ -d "$dir" ] || exit 1; sleep 0.05; done
fi
printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":5,"num_turns":1,"total_cost_usd":0.001,"result":"done","session_id":"native-%s"}\n' "$SEED_SESSION_ID"
"#;

#[cfg(target_os = "linux")]
const OPERATOR_CGROUP: &str = "0::/\n";

/// A running `lean` root session the test can call the daemon as.
#[cfg(target_os = "linux")]
struct LeanParent {
    one: Instance,
    client: Client,
    db: rusqlite::Connection,
    view: PathBuf,
    id: Uuid,
    token: String,
    cgroup: String,
}

#[cfg(target_os = "linux")]
impl LeanParent {
    fn start(base: &Path, name: &str, in_repository: bool) -> Self {
        let view = base.join(name).join("peer-cgroup");
        fs::create_dir_all(view.parent().unwrap()).expect("instance directory");
        fs::write(&view, OPERATOR_CGROUP).expect("peer cgroup");
        let one = Instance::start(base, name);
        one.install_provider(PARENT_STAND_IN);
        let work = if in_repository {
            repository(&one.work.join("checkout"))
        } else {
            one.work.clone()
        };
        let mut client = one.client();
        run_unfenced(&mut client);
        let id = launch_lean(&mut client, &work, "parent").expect("launch the parent");
        let token = wait_for("the parent's token", || {
            fs::read_to_string(one.bin.join("parent-token")).ok()
        });
        let invocation = fs::read_to_string(one.bin.join("parent-inv")).expect("invocation");
        let prefix = format!("{}{invocation}-", rsi_common::identity::WORKER_UNIT_PREFIX);
        let unit = wait_for("the parent's unit", || {
            one.stderr().lines().find_map(|line| {
                let rest = &line[line.find(&prefix)?..];
                Some(rest[..rest.find(".scope")? + ".scope".len()].to_string())
            })
        });
        let cgroup = format!("0::/{}/{unit}\n", rsi_common::identity::SLICE_WORKERS);
        let db = rusqlite::Connection::open(one.home.join("seed.db")).expect("seed.db");
        db.busy_timeout(Duration::from_secs(10))
            .expect("busy timeout");
        Self {
            one,
            client,
            db,
            view,
            id,
            token,
            cgroup,
        }
    }

    fn spawn_helper(&self, query: &str) -> RpcResponse {
        fs::write(&self.view, &self.cgroup).expect("worker cgroup");
        let mut stream =
            std::os::unix::net::UnixStream::connect(&self.one.socket).expect("connect");
        let request = RpcRequest {
            jsonrpc: "2.0".into(),
            id: Some(json!(1)),
            method: "AgentSpawnChild".into(),
            params: json!({ "query": query, "idempotency_key": query }),
            session_token: Some(self.token.clone().into()),
            operator_key: None,
        };
        writeln!(stream, "{}", serde_json::to_string(&request).expect("json")).expect("send");
        let mut reply = String::new();
        BufReader::new(stream).read_line(&mut reply).expect("reply");
        fs::write(&self.view, OPERATOR_CGROUP).expect("operator cgroup");
        serde_json::from_str(reply.trim()).expect("response")
    }

    /// The stored profile of the session started with `query`: `None` without
    /// a session row, `Some(None)` for a row whose profile is missing.
    fn stored(&self, query: &str) -> Option<Option<String>> {
        use rusqlite::OptionalExtension as _;
        self.db
            .query_row(
                "SELECT (SELECT value FROM daemon_settings
                          WHERE key = 'seed_session_profile:' || sessions.id)
                   FROM sessions WHERE query = ?1",
                [query],
                |row| row.get(0),
            )
            .optional()
            .expect("stored profile")
    }

    fn finish(mut self) {
        fs::write(self.one.bin.join("parent-release"), "go\n").expect("release the parent");
        wait_settled(&mut self.client, self.id);
        drop(self.client);
        assert!(self.one.stop().success(), "{}", self.one.stderr());
    }
}

#[cfg(target_os = "linux")]
fn launch_lean(client: &mut Client, dir: &Path, query: &str) -> Result<Uuid, RpcError> {
    client
        .call(
            "LaunchSession",
            json!({ "query": query, "working_dir": dir, "model": "fake-model",
                "profile": "lean", "tags": ["profile-stored"] }),
        )
        .map(|reply| serde_json::from_value(reply["session_id"].clone()).expect("uuid"))
}

#[cfg(target_os = "linux")]
fn wait_for<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(found) = probe() {
            return found;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// #9764: the daemon can die between any two commits of a launch. Failing the
/// write of the profile, and then the first write after the session row, shows
/// what each of those moments leaves behind.
#[cfg(target_os = "linux")]
#[test]
fn a_session_row_and_its_profile_are_stored_together_or_not_at_all() {
    let scratch = disk_scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut wrong = Vec::new();
    for (name, in_repository) in [("plain", false), ("sandboxed", true)] {
        let mut parent = LeanParent::start(&base, name, in_repository);
        let work = if in_repository {
            parent.one.work.join("checkout")
        } else {
            parent.one.work.clone()
        };
        for (moment, trigger, expected) in [
            (
                "the profile cannot be written",
                "CREATE TRIGGER stop_launch BEFORE INSERT ON daemon_settings
                 WHEN NEW.key LIKE 'seed_session_profile:%'
                 BEGIN SELECT RAISE(ABORT, 'stopped by the test'); END;",
                None,
            ),
            (
                "the launch stops after its row",
                "CREATE TRIGGER stop_launch BEFORE INSERT ON seed_session_launch_provenance
                 BEGIN SELECT RAISE(ABORT, 'stopped by the test'); END;",
                Some(Some("lean".to_string())),
            ),
        ] {
            parent.db.execute_batch(trigger).expect("trigger");
            let (root, helper) = (format!("{moment}: root"), format!("{moment}: helper"));
            launch_lean(&mut parent.client, &work, &root).expect_err("the root cannot start");
            let refused = parent.spawn_helper(&helper);
            assert!(
                refused.error.is_some(),
                "the helper cannot start: {refused:?}"
            );
            parent
                .db
                .execute_batch("DROP TRIGGER stop_launch")
                .expect("drop trigger");
            for query in [root, helper] {
                let stored = parent.stored(&query);
                if stored != expected {
                    wrong.push(format!(
                        "{name}, {query}: {stored:?}, expected {expected:?}"
                    ));
                }
            }
        }
        parent.finish();
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// #9764: `AgentSpawnChild` refuses `Harness` by name, so a helper only gets
/// there from a caller whose own row says so, which the test writes.
#[cfg(target_os = "linux")]
#[test]
fn a_helper_is_refused_when_its_provider_lacks_the_callers_profile() {
    let scratch = disk_scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let parent = LeanParent::start(&base, "helper", true);
    let made = || {
        let rows: i64 = parent
            .db
            .query_row("SELECT count(*) FROM sessions", [], |row| row.get(0))
            .expect("count sessions");
        let sandboxes = fs::read_dir(parent.one.home.join("sandboxes"))
            .expect("sandboxes")
            .count();
        (rows, sandboxes)
    };
    let before = made();
    let set_provider = |provider: &str| {
        parent
            .db
            .execute(
                "UPDATE sessions SET provider = ?1 WHERE id = ?2",
                [provider, &parent.id.to_string()],
            )
            .expect("change the provider");
    };
    set_provider("Harness");
    let refused = parent.spawn_helper("helper").error.expect("a refusal");
    set_provider("Claude");
    assert_eq!(
        refused.data.as_ref().map(|data| &data["code"]),
        Some(&json!("unknown_session_profile")),
        "{refused:?}"
    );
    assert!(
        refused.message.contains("`lean`") && refused.message.contains("known profiles: default"),
        "{refused:?}"
    );
    assert_eq!(made(), before, "a refused helper left something behind");
    parent.finish();
}
