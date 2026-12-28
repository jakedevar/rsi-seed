//! A session's Seed tool server, started by a stand-in CLI from the
//! configuration its real counterpart reads. The daemon and the server are the
//! plain bundle programs: a test-seam build does not check its home.

#![cfg(unix)]

#[cfg(target_os = "linux")]
mod support;

#[path = "../src/tool_server.rs"]
mod tool_server;

use std::fs;
#[cfg(target_os = "linux")]
use std::path::Path;
#[cfg(target_os = "linux")]
use std::time::Instant;

use rsi_common::identity;
#[cfg(target_os = "linux")]
use rsi_common::types::{ConversationEvent, EventType, Session, SessionProvider, SessionStatus};
#[cfg(target_os = "linux")]
use serde_json::{Value, json};
#[cfg(target_os = "linux")]
use support::bundle::stage_bundle;
#[cfg(target_os = "linux")]
use support::{DAEMON_WAIT, Instance, disk_scratch, git, repository, staged};
#[cfg(target_os = "linux")]
use uuid::Uuid;

/// Stands in for `claude`, `codex` and `agy`. It starts the configured server
/// with its own environment and the entry's `env` on top, as `agy` 1.6.4 does,
/// keeps none of its stderr, calls one tool and says what came back. A sandbox
/// holding `moved-home` gets the server a `HOME` inside the seed home.
#[cfg(target_os = "linux")]
const STAND_IN: &str = r#"#!/bin/sh
case "${1:-}" in
  --help) echo '--output-format --input-format --dangerously-skip-permissions --print-timeout --model --effort --conversation'; exit 0 ;;
  --version) echo 'codex-cli 0.1.0'; exit 0 ;;
  models) exit 0 ;;
esac
name=$(basename "$0")
entry=
case "$name" in
  claude)
    prev= last=
    for arg in "$@"; do
      [ "$prev" != --mcp-config ] || entry=$(printf '%s' "$arg" | jq -c '.mcpServers["seed-agent"]')
      prev=$arg last=$arg
    done
    [ "$last" != -- ] || cat >/dev/null ;;
  agy)
    cat >/dev/null
    entry=$(jq -c '.mcpServers["seed-agent"]' "$HOME/.gemini/config/mcp_config.json") ;;
  codex)
    cat >/dev/null
    program= arguments=
    for arg in "$@"; do
      case "$arg" in
        mcp_servers.seed-agent.command=*) program=${arg#*=} ;;
        mcp_servers.seed-agent.args=*) arguments=${arg#*=} ;;
      esac
    done
    entry=$(jq -nc --argjson command "$program" --argjson args "$arguments" '{command:$command,args:$args}') ;;
esac
moved=
[ ! -e moved-home ] || moved="HOME=$PWD/.rsi-tmp/moved"
eval "set -- $(printf '%s' "$entry" | jq -r --arg moved "$moved" \
  '[(.env // {} | to_entries[] | "\(.key)=\(.value)"), ($moved | select(. != "")), .command] + .args | @sh')"
reply=$(printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"rsi_control_get_status","arguments":{}}}' \
  | env "$@" 2>/dev/null)
status=$?
text=$(printf '%s\n' "$reply" | jq -r 'select(.id == 2) | .result.content[0].text')
[ -n "$text" ] || text="no answer, the tool server exited $status"
case "$name" in
  claude)
    echo '{"type":"system","subtype":"init","session_id":"claude-tool","model":"fake-model","claude_code_version":"0.0.0-fake"}'
    jq -nc --arg text "$text" '{type:"assistant",message:{role:"assistant",content:[{type:"text",text:$text}]}}'
    echo '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"done","session_id":"claude-tool"}' ;;
  agy)
    echo '{"event":"init","conversation_id":"agy-tool","init":{"model":"gemini-4-neon-medium"}}'
    jq -nc --arg text "$text" '{event:"step_update",step_update:{step_index:0,step_type:"agent_response",state:"DONE",text_delta:$text}}'
    echo '{"event":"result","result":{"conversation_id":"agy-tool","status":"SUCCESS","response":"done","num_turns":1}}' ;;
  codex)
    thread=c637e97a-e1da-4004-8e2a-ff4b63abfa40
    codex_home="${CODEX_HOME:-$HOME/.codex}"
    mkdir -p "$codex_home/sessions"
    printf '{"type":"session_meta","payload":{"id":"%s","cwd":"%s"}}\n' "$thread" "$PWD" \
      > "$codex_home/sessions/rollout-$thread.jsonl"
    printf '{"type":"thread.started","thread_id":"%s"}\n' "$thread"
    echo '{"type":"turn.started"}'
    jq -nc --arg text "$text" '{type:"item.completed",item:{type:"agent_message",text:$text}}'
    echo '{"type":"turn.completed","usage":{"input_tokens":5,"output_tokens":2}}' ;;
esac
"#;

#[cfg(target_os = "linux")]
const CLAUDE: (SessionProvider, &str) = (SessionProvider::Claude, "claude-opus-4-6");
#[cfg(target_os = "linux")]
const CODEX: (SessionProvider, &str) = (SessionProvider::Codex, "gpt-5.4");
#[cfg(target_os = "linux")]
const ANTIGRAVITY: (SessionProvider, &str) = (SessionProvider::Antigravity, "gemini-4-neon-medium");

/// A fenced daemon from a staged bundle, with the stand-ins and decoy logins.
#[cfg(target_os = "linux")]
fn daemon(scratch: &Path) -> Instance {
    let bundle = stage_bundle(scratch);
    let one = Instance::start_program(scratch, "tools", bundle.join(identity::DAEMON_BINARY));
    one.install_provider(STAND_IN);
    for name in ["codex", "agy"] {
        fs::copy(one.bin.join("claude"), one.bin.join(name)).expect("stand-in");
        staged::ready(&one.bin.join(name));
    }
    let expiry = chrono::Utc::now().timestamp_millis() + 86_400_000;
    let claude = json!({"claudeAiOauth": {
        "accessToken": "decoy", "refreshToken": "decoy", "expiresAt": expiry,
        "scopes": ["user:inference"], "subscriptionType": "max"
    }});
    for (file, text) in [
        (".claude/.credentials.json", claude.to_string()),
        (
            ".gemini/antigravity-cli/antigravity-oauth-token",
            r#"{"token":{"access_token":"stand-in","expiry":"2099-01-01T00:00:00Z"}}"#.into(),
        ),
        (".codex/auth.json", "{}".into()),
    ] {
        let path = one.user_home.join(file);
        fs::create_dir_all(path.parent().expect("parent")).expect("login dir");
        fs::write(path, text).expect("decoy login");
    }
    let health: Value = one.client().read("GetHealthStatus", Value::Null);
    assert_eq!(health["worker_fs_isolation"]["mode"], "enforce");
    one
}

/// Run one session to its end and return what it recorded.
#[cfg(target_os = "linux")]
fn session(
    one: &Instance,
    (provider, model): (SessionProvider, &str),
    repo: &Path,
) -> Vec<ConversationEvent> {
    let launched = one
        .client()
        .call(
            "LaunchSession",
            json!({"query": "call one tool", "working_dir": repo,
                   "provider": provider, "model": model, "tags": ["tool-server"]}),
        )
        .expect("LaunchSession");
    let id: Uuid = serde_json::from_value(launched["session_id"].clone()).expect("session id");
    let deadline = Instant::now() + DAEMON_WAIT;
    loop {
        let row: Session = one.client().read("GetSession", json!({"session_id": id}));
        if row.status == SessionStatus::Completed {
            break;
        }
        assert!(
            Instant::now() < deadline && row.status != SessionStatus::Failed,
            "{provider:?} session is {:?} ({:?}):\n{}",
            row.status,
            row.stop_reason,
            one.stderr()
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    one.client()
        .read("GetConversation", json!({"session_id": id}))
}

/// What the stand-in was told by its tool server.
#[cfg(target_os = "linux")]
fn answer(events: &[ConversationEvent]) -> Value {
    events
        .iter()
        .find_map(|event| {
            serde_json::from_str::<Value>(&event.content)
                .ok()
                .filter(|value| value["code"].is_string())
        })
        .unwrap_or_else(|| panic!("no tool answer: {events:#?}"))
}

#[cfg(target_os = "linux")]
#[test]
fn a_fenced_antigravity_tool_call_is_answered_as_a_claude_one() {
    let scratch = disk_scratch();
    let one = daemon(scratch.path());
    let repo = repository(&one.work);
    let claude = answer(&session(&one, CLAUDE, &repo));
    let agy = answer(&session(&one, ANTIGRAVITY, &repo));
    // The fixture has no systemd, so no provider gets a worker scope and the
    // daemon may refuse the call by its peer. Only a server that started,
    // reached the socket and sent the session's token is told so by the daemon.
    assert!(
        claude["code"] == "accepted"
            || claude["error"]["data"]["code"] == "tokened_unrestricted_refused",
        "{claude}"
    );
    assert_eq!(
        (&agy["code"], &agy["error"]),
        (&claude["code"], &claude["error"]),
        "{agy}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn why_a_tool_server_refused_to_start_is_recorded_in_the_session() {
    let scratch = disk_scratch();
    let one = daemon(scratch.path());
    let repo = repository(&one.work);
    fs::write(repo.join("moved-home"), "").expect("marker");
    git(&repo, &["add", "moved-home"]);
    git(&repo, &["commit", "-q", "-m", "move the server's home"]);
    for provider in [CLAUDE, CODEX, ANTIGRAVITY] {
        let events = session(&one, provider, &repo);
        let recorded: Vec<&str> = events
            .iter()
            .filter(|event| event.event_type == EventType::System)
            .map(|event| event.content.as_str())
            .filter(|content| content.contains("refusing to start"))
            .collect();
        assert_eq!(recorded.len(), 1, "{provider:?}: {events:#?}");
        assert!(
            recorded[0].contains("tool server seed-agent")
                && recorded[0].contains("contains the old harness's home"),
            "{provider:?}: {}",
            recorded[0]
        );
    }
}

#[test]
fn a_refusal_record_is_taken_once_as_one_line_and_no_link_is_followed() {
    let root = tempfile::tempdir().expect("sandbox root");
    let temp = identity::session_temp_root(root.path());
    fs::create_dir_all(&temp).expect("session temp");
    let record = temp.join(identity::REFUSAL_RECORD_FILENAME);
    let take = || tool_server::take_refusal(root.path());
    assert_eq!(take(), None);

    fs::write(&record, "why\u{1b}[2J it refused\nsecond line\n").expect("record");
    assert_eq!(take().as_deref(), Some("why[2J it refused"));
    assert!(!record.exists(), "a record is reported once");

    fs::write(&record, "x".repeat(10_000)).expect("long record");
    assert_eq!(take().map(|line| line.len()), Some(4096));

    let other = root.path().join("not-for-the-session");
    fs::write(&other, "kept").expect("other file");
    std::os::unix::fs::symlink(&other, &record).expect("planted link");
    assert_eq!(take(), None);
    assert_eq!(fs::read_to_string(&other).expect("other file"), "kept");

    nix::unistd::mkfifo(&record, nix::sys::stat::Mode::S_IRWXU).expect("pipe");
    assert_eq!(take(), None);
    fs::remove_dir(&temp).expect("empty session temp");
}

#[test]
fn a_refusal_in_a_linked_session_temp_directory_is_left_alone() {
    let root = tempfile::tempdir().expect("sandbox root");
    let outside = tempfile::tempdir().expect("separate directory");
    let record = outside.path().join(identity::REFUSAL_RECORD_FILENAME);
    fs::write(&record, "outside").expect("outside record");
    let temp = identity::session_temp_root(root.path());
    std::os::unix::fs::symlink(outside.path(), &temp).expect("linked session temp");

    let result = tool_server::take_refusal(root.path());
    fs::remove_file(temp).expect("remove directory link");
    assert_eq!(result, None);
    assert_eq!(
        fs::read_to_string(record).expect("outside record"),
        "outside"
    );
}
