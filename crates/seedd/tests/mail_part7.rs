//! #9580 (Part 7 + Astra 6.3 folded fixes). Enforce-socket regressions for:
//! - Atomic `T` for queued operator mail (rollback vs pre-spawn vs post-spawn vs SIGKILL crash),
//! - `QueueOperatorMessage` replay & conflict check before eligibility + `Duplicate` -> `uncertain`,
//! - `queued_delivery_starvation`: >16 held (paused/preserved/live) sessions never starve #17+,
//! - `F9` `false_delivery` proof across Claude (small argv + large stdin), Codex (`resume -` + `\n`),
//!   and Antigravity (`agy` JSON stdin), plus missing/mismatched native ID & broken stdin -> `uncertain`,
//! - Astra 6.3 Fix (a) current-turn meaningful-output check without `TerminalResult::Success`,
//! - Astra 6.3 Fix (b) zero old-harness orchestration preambles in `seedd` launches across all 3 CLIs.
// #1635: enable Part 7 mail tests on macOS alongside Linux.
#![cfg(any(target_os = "linux", target_os = "macos"))]

mod support;

use std::fs;
#[cfg(target_os = "linux")]
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use nix::libc;
use rsi_common::rpc::INVALID_PARAMS;
use rsi_common::types::{ConversationEvent, Role, SandboxKind, SessionProvider, SessionStatus};
use rsid_store::store::{Store, manager_actions::OperatorPause};
use serde_json::{Value, json};
use support::{
    Instance, StandInGuard, StartsGuard, disk_scratch, enforce_sandbox_available, repository,
};
use uuid::Uuid;

const CLAUDE_P7: &str = r#"#!/bin/sh
set -eu
prompt=""
last=""
for arg in "$@"; do
  last="$arg"
done
if [ "$last" = "--" ]; then
  prompt="$(cat)"
else
  prompt="$last"
fi
echo "$$" >> .starts
printf '%s\n' "$@" > .last.argv
printf '%s' "$prompt" > .last.prompt
case "$prompt" in
  *BREAK_STDIN*)
    exec <&-
    sleep 0.05
    echo '{"type":"system","subtype":"init","session_id":"native-p7","claude_code_version":"0.0.0-fake"}'
    echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"fake-ok"}]}}'
    echo '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"ok","session_id":"native-p7"}'
    exit 0 ;;
  *NO_INIT*)
    echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"no-init-ok"}]}}'
    echo '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"ok"}'
    exit 0 ;;
  *WRONG_NATIVE*)
    echo '{"type":"system","subtype":"init","session_id":"wrong-native-99","claude_code_version":"0.0.0-fake"}'
    echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"wrong-id"}]}}'
    echo '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"ok","session_id":"wrong-native-99"}'
    exit 0 ;;
  *ZERO_EVENTS*)
    exit 0 ;;
  *INIT_ONLY_NO_RESULT*)
    echo '{"type":"system","subtype":"init","session_id":"native-p7","claude_code_version":"0.0.0-fake"}'
    exit 0 ;;
esac
echo '{"type":"system","subtype":"init","session_id":"native-p7","claude_code_version":"0.0.0-fake"}'
echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"ok"}]}}'
case "$prompt" in
  *HOLD*) while [ ! -e .release ]; do [ -d "$PWD" ] || exit 1; sleep 0.05; done ;;
  *PRESERVE*)
    m="rsi"".db"
    : > "$m" ;;
esac
echo '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"ok","session_id":"native-p7"}'
"#;

const MULTI_P7: &str = r#"#!/bin/sh
set -eu
case "${1:-}" in
  --help) echo '--output-format --input-format --dangerously-skip-permissions --print-timeout --model --effort --conversation'; exit 0 ;;
  --version) echo 'codex-cli 0.1.0'; exit 0 ;;
esac
echo "$$" >> .starts
printf '%s\n' "$@" > .last.argv
case "$0" in
  */agy)
    if [ -n "${GEMINI_SYSTEM_MD:-}" ] && [ -r "$GEMINI_SYSTEM_MD" ]; then
      cp "$GEMINI_SYSTEM_MD" .last.sys
    fi
    if [ -f .break-stdin ]; then
      exec <&-
      sleep 0.05
    else
      cat > .last.stdin
    fi
    echo '{"event":"init","conversation_id":"agy-p7","init":{"model":"gemini-4-neon-medium"}}'
    echo '{"event":"step_update","step_update":{"step_index":0,"step_type":"agent_response","state":"DONE","text_delta":"agy-ok"}}'
    echo '{"event":"result","result":{"conversation_id":"agy-p7","status":"SUCCESS","response":"agy-ok","num_turns":1}}' ;;
  */codex)
    if [ -f .break-stdin ]; then
      exec <&-
      sleep 0.05
    else
      cat > .last.stdin
    fi
    thread=c637e97a-e1da-4004-8e2a-ff4b63abfa40
    codex_home="${CODEX_HOME:-$HOME/.codex}"
    if [ "${2:-}" != "resume" ]; then
      mkdir -p "$codex_home/sessions"
      printf '{"type":"session_meta","payload":{"id":"%s","cwd":"%s"}}\n' "$thread" "$PWD" \
        > "$codex_home/sessions/rollout-$thread.jsonl"
    fi
    printf '{"type":"thread.started","thread_id":"%s"}\n' "$thread"
    echo '{"type":"turn.started"}'
    echo '{"type":"item.completed","item":{"type":"agent_message","text":"codex-ok"}}'
    if [ -f .codex-turn-failed ]; then
      echo '{"type":"turn.failed","error":{"message":"codex explicit turn failure"}}'
      exit 0
    fi
    echo '{"type":"turn.completed","usage":{"input_tokens":5,"output_tokens":2}}' ;;
  */claude)
    last=""
    for arg in "$@"; do last="$arg"; done
    if [ "$last" = "--" ]; then
      if [ -f .break-stdin ]; then
        exec <&-
        sleep 0.05
      else
        cat > .last.stdin
      fi
    fi
    echo '{"type":"system","subtype":"init","session_id":"claude-p7","claude_code_version":"0.0.0-fake"}'
    echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"claude-ok"}]}}'
    echo '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"claude-ok","session_id":"claude-p7"}' ;;
esac
"#;

fn write_logins(one: &Instance) {
    let claude = one.user_home.join(".claude");
    fs::create_dir_all(&claude).unwrap();
    fs::write(claude.join("settings.json"), "{}").unwrap();
    let login = json!({"claudeAiOauth":{
        "accessToken":"decoy-access", "refreshToken":"decoy-refresh",
        "expiresAt":chrono::Utc::now().timestamp_millis() + 86_400_000,
        "scopes":["user:inference"], "subscriptionType":"max"
    }});
    fs::write(claude.join(".credentials.json"), login.to_string()).unwrap();

    let agy = one.user_home.join(".gemini/antigravity-cli");
    fs::create_dir_all(&agy).unwrap();
    fs::write(
        agy.join("antigravity-oauth-token"),
        r#"{"token":{"access_token":"stand-in","expiry":"2099-01-01T00:00:00Z"}}"#,
    )
    .unwrap();

    let codex = one.user_home.join(".codex");
    fs::create_dir_all(&codex).unwrap();
    fs::write(codex.join("auth.json"), "{}").unwrap();
    fs::write(
        codex.join("config.toml"),
        "model_reasoning_effort = \"high\"\n",
    )
    .unwrap();
}

fn instance(base: &Path, name: &str, script: &str) -> Instance {
    let one = Instance::start(base, name);
    one.install_provider(script);
    for bin in ["codex", "agy"] {
        fs::copy(one.bin.join("claude"), one.bin.join(bin)).unwrap();
        support::staged::ready(&one.bin.join(bin));
    }
    write_logins(&one);
    if enforce_sandbox_available() {
        repository(&one.work);
        let health: Value = one.client().read("GetHealthStatus", Value::Null);
        assert_eq!(health["worker_fs_isolation"]["mode"], "enforce");
    } else {
        // #1635: confined macOS test runners forbid nested Seatbelt profiles; run unfenced in plain per-session directories.
        one.client()
            .call(
                "UpdateDaemonConfig",
                json!({"field": "worker_fs_isolation", "value": "off"}),
            )
            .unwrap();
        let health: Value = one.client().read("GetHealthStatus", Value::Null);
        assert_eq!(health["worker_fs_isolation"]["mode"], "off");
    }
    one
}

fn sandbox(one: &Instance, id: Uuid) -> PathBuf {
    if enforce_sandbox_available() {
        return one.home.join("sandboxes").join(id.to_string());
    }
    // #1635: read working_dir directly from seed.db so sandbox lookup works even while seedd is stopped.
    let conn = rusqlite::Connection::open(one.home.join("seed.db")).unwrap();
    let dir: String = conn
        .query_row(
            "SELECT working_dir FROM sessions WHERE id = ?1",
            [id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    PathBuf::from(dir)
}

fn starts(one: &Instance, id: Uuid) -> usize {
    fs::read_to_string(sandbox(one, id).join(".starts"))
        .map(|s| s.lines().count())
        .unwrap_or(0)
}

fn wait(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while Instant::now() < end {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out waiting for {what}");
}

fn send(one: &Instance, method: &str, params: Value) -> UnixStream {
    let mut s = UnixStream::connect(&one.socket).unwrap();
    writeln!(
        s,
        "{}",
        serde_json::to_string(&one.operator_request(method, params)).unwrap()
    )
    .unwrap();
    s
}

fn reply(s: UnixStream) -> Value {
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

fn launch(
    one: &Instance,
    guard: &mut StartsGuard,
    provider: SessionProvider,
    model: &str,
    effort: Option<&str>,
    query: &str,
    system_prompt: Option<&str>,
) -> Uuid {
    let working_dir = if enforce_sandbox_available() {
        one.work.clone()
    } else {
        // #1635: give each unfenced session its own directory so .starts and .last.* artifacts stay isolated per session.
        let dir = one.work.join(format!("s-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    };
    // #1637: register tempdir/sandbox fallback cleanup and arm StandInGuard before dispatching LaunchSession.
    guard.set_bin(&one.bin);
    if enforce_sandbox_available() {
        guard.track_sandbox_root(one.home.join("sandboxes"));
    } else {
        guard.track(working_dir.clone());
    }
    let mut fallback = StandInGuard::arm_bin(&one.bin);
    let mut params = json!({
        "query": query,
        "working_dir": working_dir,
        "provider": provider,
        "model": model,
        "tags": ["part7"],
    });
    if let Some(e) = effort {
        params["effort"] = json!(e);
    }
    if let Some(sp) = system_prompt {
        params["system_prompt"] = json!(sp);
    }
    let r = reply(send(one, "LaunchSession", params));
    assert!(r.get("error").is_none(), "{r}");
    let sid: Uuid = serde_json::from_value(r["result"]["session_id"].clone()).unwrap();
    guard.track(sandbox(one, sid));
    fallback.disarm();
    sid
}

fn launch_claude(one: &Instance, guard: &mut StartsGuard, query: &str) -> Uuid {
    launch(
        one,
        guard,
        SessionProvider::Claude,
        "claude-opus-4-6",
        Some("high"),
        query,
        None,
    )
}

fn settled(one: &Instance, store: &Store, id: Uuid, want: SessionStatus) {
    let end = Instant::now() + Duration::from_secs(20);
    while Instant::now() < end {
        if store.get_session(id).unwrap().map(|s| s.status) == Some(want) {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let row = store.get_session(id).unwrap();
    let msgs = store.list_operator_messages(id).unwrap_or_default();
    panic!(
        "timed out waiting for {id} status {want:?}; row={row:?}; msgs={msgs:?};\nseedd stderr:\n{}",
        one.stderr()
    );
}

fn queue_mail(one: &Instance, sid: Uuid, content: &str, key: &str) -> Value {
    let r = reply(send(
        one,
        "QueueOperatorMessage",
        json!({"session_id": sid, "content": content, "idempotency_key": key}),
    ));
    assert!(r.get("error").is_none(), "{r}");
    r["result"].clone()
}

fn list_mail(one: &Instance, sid: Uuid) -> Vec<Value> {
    one.client()
        .read("ListOperatorMessages", json!({"session_id": sid}))
}

fn wait_mail_state(one: &Instance, sid: Uuid, msg_id: &str, want: &str) {
    wait(&format!("mail {msg_id} -> {want}"), || {
        list_mail(one, sid)
            .iter()
            .find(|m| m["id"].as_str() == Some(msg_id))
            .is_some_and(|m| m["state"].as_str() == Some(want))
    });
}

#[cfg(target_os = "linux")]
fn lease(path: &Path) -> File {
    let file = File::options().write(true).open(path).unwrap();
    // SAFETY: valid open fd; set write lease first, then clear owner so lease break does not SIGIO.
    unsafe {
        assert_eq!(
            libc::fcntl(file.as_raw_fd(), libc::F_SETLEASE, libc::F_WRLCK),
            0
        );
        assert_eq!(libc::fcntl(file.as_raw_fd(), libc::F_SETOWN, 0), 0);
    }
    file
}

#[cfg(target_os = "linux")]
fn wait_lease_broken(file: &File) {
    wait("kernel lease break", || {
        // SAFETY: valid open fd; F_GETLEASE takes no argument.
        unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLEASE) == libc::F_RDLCK }
    });
}

#[test]
fn mail_t_crash_edges_rollback_prespawn_postspawn_and_sigkill_under_enforce() {
    let scratch = disk_scratch();
    let mut guard = StartsGuard::default();
    let mut one = instance(scratch.path(), "mail-t-edges", CLAUDE_P7);
    guard.set_bin(&one.bin);
    let store = Store::open(&one.home.join("seed.db")).unwrap();

    let sid = launch_claude(&one, &mut guard, "turn-1");
    settled(&one, &store, sid, SessionStatus::Completed);
    let prior_inv = store.session_model_invocation_id(sid).unwrap().unwrap();
    let prior_events = store.load_events(sid).unwrap().len();
    assert_eq!(starts(&one, sid), 1);

    // (a) T rollback leaves queued mail `queued` (not effect_possible), session Completed, unappended.
    store
        .conn
        .execute_batch(
            "CREATE TRIGGER abort_mail_t BEFORE INSERT ON conversation_events
             BEGIN SELECT RAISE(ABORT, 'mail_t_rollback_injected'); END;",
        )
        .unwrap();
    let m1 = queue_mail(&one, sid, "rollback-then-deliver", "k-t-a");
    let m1_id = m1["id"].as_str().unwrap().to_string();
    wait("m1 requeued with hold_reason after T rollback", || {
        list_mail(&one, sid).iter().any(|m| {
            m["id"].as_str() == Some(&m1_id)
                && m["state"] == "queued"
                && m["hold_reason"]
                    .as_str()
                    .is_some_and(|r| r.contains("mail_t_rollback_injected"))
        })
    });
    assert_eq!(
        store.get_session(sid).unwrap().unwrap().status,
        SessionStatus::Completed
    );
    assert_eq!(
        store.session_model_invocation_id(sid).unwrap(),
        Some(prior_inv)
    );
    assert_eq!(store.load_events(sid).unwrap().len(), prior_events);
    assert_eq!(starts(&one, sid), 1);

    // Drop trigger + notify via config touch -> m1 delivers cleanly.
    store
        .conn
        .execute_batch("DROP TRIGGER abort_mail_t;")
        .unwrap();
    let mode_value = if enforce_sandbox_available() {
        "enforce"
    } else {
        "off"
    };
    let _ = one.client().call(
        "UpdateDaemonConfig",
        json!({"field": "worker_fs_isolation", "value": mode_value}),
    );
    wait_mail_state(&one, sid, &m1_id, "delivered");
    settled(&one, &store, sid, SessionStatus::Completed);
    assert_eq!(starts(&one, sid), 2);

    // (b1) T commits effect_possible + Starting + User event, then pre-spawn failure
    //      settles Interrupted + uncertain (never requeues to queued, never delivered).
    if enforce_sandbox_available() {
        fs::write(
            one.user_home.join(".claude/.credentials.json"),
            "{corrupt-login",
        )
        .unwrap();
    } else {
        // #1635: keep claude executable with a broken shebang so execve fails post-T without provider_cli::resolve falling back to /opt/homebrew/bin/claude.
        one.install_provider("#!/nonexistent/seed-test-interp\n");
    }
    let m2 = queue_mail(&one, sid, "post-t-prespawn-fail", "k-t-b1");
    let m2_id = m2["id"].as_str().unwrap().to_string();
    let m2_behind = queue_mail(&one, sid, "held-behind-b1", "k-t-b1-next");
    let m2_behind_id = m2_behind["id"].as_str().unwrap().to_string();
    wait_mail_state(&one, sid, &m2_id, "uncertain");
    settled(&one, &store, sid, SessionStatus::Interrupted);
    assert_eq!(starts(&one, sid), 2, "provider never spawned after T");
    assert_eq!(
        list_mail(&one, sid)
            .iter()
            .find(|m| m["id"].as_str() == Some(&m2_behind_id))
            .unwrap()["state"],
        "queued"
    );
    if enforce_sandbox_available() {
        write_logins(&one);
    } else {
        one.install_provider(CLAUDE_P7);
    }
    let _ = reply(send(
        &one,
        "WithdrawOperatorMessage",
        json!({"message_id": m2_id}),
    ));
    wait_mail_state(&one, sid, &m2_behind_id, "delivered");
    settled(&one, &store, sid, SessionStatus::Completed);
    assert_eq!(starts(&one, sid), 3);

    // #1635: sub-step (b2) relies on Linux-only fcntl(F_SETLEASE) on settings.json to pause between T and spawn.
    #[cfg(target_os = "linux")]
    {
        let gate = lease(&one.user_home.join(".claude/settings.json"));
        let m3 = queue_mail(&one, sid, "sigkill-between-t-and-spawn", "k-t-b2");
        let m3_id = m3["id"].as_str().unwrap().to_string();
        wait_lease_broken(&gate);
        one.kill_hard();
        drop(gate);
        assert_eq!(
            store.get_session(sid).unwrap().unwrap().status,
            SessionStatus::Starting
        );
        assert_eq!(
            store
                .list_operator_messages(sid)
                .unwrap()
                .iter()
                .find(|m| m.id.to_string() == m3_id)
                .unwrap()
                .state,
            "effect_possible"
        );
        assert_eq!(starts(&one, sid), 3);

        one.spawn();
        assert_eq!(
            store.get_session(sid).unwrap().unwrap().status,
            SessionStatus::Interrupted
        );
        assert_eq!(
            store
                .get_session(sid)
                .unwrap()
                .unwrap()
                .stop_reason
                .as_deref(),
            Some("daemon_died_turn_cut_off")
        );
        wait_mail_state(&one, sid, &m3_id, "uncertain");
        assert_eq!(starts(&one, sid), 3);
        let _ = reply(send(
            &one,
            "WithdrawOperatorMessage",
            json!({"message_id": m3_id}),
        ));
    }

    // (b3) Post-spawn Starting -> Running failure settles uncertain (never delivered) and blocks next.
    store
        .conn
        .execute_batch(
            "CREATE TRIGGER deny_running BEFORE UPDATE OF status ON sessions
             WHEN NEW.status = 'Running'
             BEGIN SELECT RAISE(ABORT, 'post_spawn_running_denied'); END;",
        )
        .unwrap();
    let m4 = queue_mail(&one, sid, "post-spawn-running-fail", "k-t-b3");
    let m4_id = m4["id"].as_str().unwrap().to_string();
    let m5 = queue_mail(&one, sid, "blocked-behind-b3", "k-t-b3-next");
    let m5_id = m5["id"].as_str().unwrap().to_string();
    wait_mail_state(&one, sid, &m4_id, "uncertain");
    settled(&one, &store, sid, SessionStatus::Interrupted);
    store
        .conn
        .execute_batch("DROP TRIGGER deny_running;")
        .unwrap();
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(
        list_mail(&one, sid)
            .iter()
            .find(|m| m["id"].as_str() == Some(&m5_id))
            .unwrap()["state"],
        "queued"
    );
    let _ = reply(send(
        &one,
        "WithdrawOperatorMessage",
        json!({"message_id": m4_id}),
    ));
    wait_mail_state(&one, sid, &m5_id, "delivered");
    settled(&one, &store, sid, SessionStatus::Completed);
    assert!(one.stop().success());
}

#[test]
fn queue_operator_message_replay_before_eligibility_and_duplicate_to_uncertain() {
    let scratch = disk_scratch();
    let mut guard = StartsGuard::default();
    let mut one = instance(scratch.path(), "replay-dup", CLAUDE_P7);
    guard.set_bin(&one.bin);
    let store = Store::open(&one.home.join("seed.db")).unwrap();

    // 1. Replay before eligibility across paused, Archived, Deleted, and NULL claude_session_id.
    let sid = launch_claude(&one, &mut guard, "HOLD initial");
    // #1635: wait for init and .starts so InterruptSessionNow does not SIGKILL CLAUDE_P7 before it logs its start.
    wait("running", || {
        store
            .get_session(sid)
            .unwrap()
            .is_some_and(|s| s.status == SessionStatus::Running && s.claude_session_id.is_some())
            && starts(&one, sid) == 1
    });
    let orig = queue_mail(&one, sid, "orig-content", "k-replay-1");
    let orig_id = orig["id"].as_str().unwrap().to_string();
    let edited = reply(send(
        &one,
        "EditOperatorMessage",
        json!({"message_id": orig_id, "content": "edited-content"}),
    ));
    assert_eq!(edited["result"]["content"], "edited-content");

    let stop = reply(send(
        &one,
        "InterruptSessionNow",
        json!({"session_id": sid, "confirmation": "INTERRUPT NOW"}),
    ));
    assert_eq!(stop["result"], json!({"cancelled": true}));
    settled(&one, &store, sid, SessionStatus::Interrupted);
    assert_eq!(store.get_operator_pause(sid).unwrap(), OperatorPause::Hard);

    // Replay while paused must return existing row without clearing pause or dispatching.
    let rep_paused = queue_mail(&one, sid, "orig-content", "k-replay-1");
    assert_eq!(rep_paused["id"], orig["id"]);
    assert_eq!(rep_paused["content"], "edited-content");
    assert_eq!(rep_paused["state"], "queued");
    assert_eq!(store.get_operator_pause(sid).unwrap(), OperatorPause::Hard);
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(starts(&one, sid), 1);

    // Replay while Archived, Deleted, and Failed with NULL claude_session_id still returns existing row.
    for (status, clear_native) in [
        (SessionStatus::Archived, false),
        (SessionStatus::Deleted, false),
        (SessionStatus::Failed, true),
    ] {
        store.update_session_status(sid, status).unwrap();
        if clear_native {
            store
                .conn
                .execute(
                    "UPDATE sessions SET claude_session_id = NULL WHERE id = ?1",
                    [sid.to_string()],
                )
                .unwrap();
        }
        let rep = queue_mail(&one, sid, "orig-content", "k-replay-1");
        assert_eq!(rep["id"], orig["id"], "replay on {status:?}");
        assert_eq!(rep["state"], "queued");

        let conflict = reply(send(
            &one,
            "QueueOperatorMessage",
            json!({"session_id": sid, "content": "mutated-content", "idempotency_key": "k-replay-1"}),
        ));
        assert_eq!(conflict["error"]["code"], INVALID_PARAMS, "{conflict}");
        assert_eq!(
            conflict["error"]["data"]["code"], "operator_message_idempotency_conflict",
            "{conflict}"
        );
    }

    // 2. AdmissionDecision::Duplicate on mail dispatch marks `dispatching` -> `uncertain` directly
    //    (NEVER requeuing to `queued` and NEVER marking `delivered`).
    let sid2 = launch_claude(&one, &mut guard, "HOLD turn-1");
    // #1635: wait for init and .starts so InterruptSessionNow does not SIGKILL CLAUDE_P7 before it logs its start.
    wait("sid2 running", || {
        store
            .get_session(sid2)
            .unwrap()
            .is_some_and(|s| s.status == SessionStatus::Running && s.claude_session_id.is_some())
            && starts(&one, sid2) == 1
    });
    let m_dup = queue_mail(&one, sid2, "will-hit-duplicate", "k-dup-mail");
    let m_dup_id = m_dup["id"].as_str().unwrap().to_string();
    let m_after = queue_mail(&one, sid2, "behind-duplicate", "k-after-dup");
    let m_after_id = m_after["id"].as_str().unwrap().to_string();
    let stop2 = reply(send(
        &one,
        "InterruptSessionNow",
        json!({"session_id": sid2, "confirmation": "INTERRUPT NOW"}),
    ));
    assert_eq!(stop2["result"], json!({"cancelled": true}));
    settled(&one, &store, sid2, SessionStatus::Interrupted);
    assert_eq!(store.get_operator_pause(sid2).unwrap(), OperatorPause::Hard);

    // Pre-consume the exact model_invocations dedup key + request_fingerprint for m_dup
    // via ContinueSession (which completes cleanly AND lifts the pause so the dispatcher claims m_dup).
    let m_dup_delivered = format!(
        "[message written {}]\nwill-hit-duplicate",
        m_dup["created_at"].as_str().unwrap()
    );
    let pre = reply(send(
        &one,
        "ContinueSession",
        json!({
            "session_id": sid2,
            "query": m_dup_delivered,
            "idempotency_key": format!("opmsg:{m_dup_id}"),
        }),
    ));
    assert!(pre.get("error").is_none(), "{pre}");
    wait_mail_state(&one, sid2, &m_dup_id, "uncertain");
    assert_eq!(
        starts(&one, sid2),
        2,
        "Duplicate mail must not spawn a 3rd turn"
    );
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(
        list_mail(&one, sid2)
            .iter()
            .find(|m| m["id"].as_str() == Some(&m_after_id))
            .unwrap()["state"],
        "queued",
        "m_after must stay queued behind uncertain m_dup"
    );

    // Dismissing uncertain m_dup unblocks m_after cleanly.
    let _ = reply(send(
        &one,
        "WithdrawOperatorMessage",
        json!({"message_id": m_dup_id}),
    ));
    wait_mail_state(&one, sid2, &m_after_id, "delivered");
    settled(&one, &store, sid2, SessionStatus::Completed);
    assert_eq!(starts(&one, sid2), 3);
    assert!(one.stop().success());
}

#[test]
fn queued_delivery_starvation_over_16_held_sessions_does_not_block_playable_17th() {
    let scratch = disk_scratch();
    let mut guard = StartsGuard::default();
    let mut one = instance(scratch.path(), "starvation", CLAUDE_P7);
    guard.set_bin(&one.bin);
    let mut store = Store::open(&one.home.join("seed.db")).unwrap();

    // Launch playable session first so we can clone its valid Session row shape for older held sessions.
    let playable_sid = launch_claude(&one, &mut guard, "turn-1-playable");
    settled(&one, &store, playable_sid, SessionStatus::Completed);
    let template = store.get_session(playable_sid).unwrap().unwrap();

    // Seed 18 held sessions (> 16 cap) covering all 4 hold categories:
    //   - 8 paused Completed sessions (excluded in SQL),
    //   - 6 backoff Completed sessions (pre-T deferral -> dispatcher backoff),
    //   - 2 preserved Completed sessions (startup_recovery_preserved_sessions),
    //   - 2 live/occupied HOLD Running sessions (Turns::live_session_ids).
    let mut paused_ids = Vec::new();
    for i in 0..8 {
        let sid = Uuid::new_v4();
        let mut s = template.clone();
        s.id = sid;
        s.title = Some(format!("paused-{i}"));
        s.status = SessionStatus::Completed;
        s.claude_session_id = Some(format!("native-paused-{i}"));
        s.sandbox_root = None;
        store.insert_session(&s).unwrap();
        store.set_operator_pause(sid, OperatorPause::Hard).unwrap();
        store
            .queue_operator_message(sid, &format!("held-paused-{i}"), &format!("k-paused-{i}"))
            .unwrap();
        paused_ids.push(sid);
    }

    let mut preserved_ids = Vec::new();
    if enforce_sandbox_available() {
        for i in 0..2 {
            let sid = launch_claude(&one, &mut guard, &format!("PRESERVE held-pres-{i}"));
            wait(
                "session listed in startup_recovery_preserved_sessions",
                || {
                    let health: Value = one.client().read("GetHealthStatus", Value::Null);
                    health["startup_recovery_preserved_sessions"]
                        .as_array()
                        .is_some_and(|arr| arr.iter().any(|e| e["session_id"] == json!(sid)))
                },
            );
            store
                .update_session_status(sid, SessionStatus::Completed)
                .unwrap();
            store
                .queue_operator_message(sid, &format!("held-pres-{i}"), &format!("k-pres-{i}"))
                .unwrap();
            preserved_ids.push(sid);
        }
    } else {
        // #1635: trigger startup login-cleanup preservation via stopped-DB sandbox_root obstacle so preserved sessions work without nested Seatbelt.
        for i in 0..2 {
            let sid = launch_claude(&one, &mut guard, &format!("turn-pres-{i}"));
            settled(&one, &store, sid, SessionStatus::Completed);
            preserved_ids.push(sid);
        }
        assert!(one.stop().success());
        for &sid in &preserved_ids {
            let root = one.home.join("sandboxes").join(sid.to_string());
            let obstacle = root.join(".rsi-tmp/claude-config/.credentials.json");
            fs::create_dir_all(&obstacle).unwrap();
            store
                .conn
                .execute(
                    "UPDATE sessions SET sandbox_root = ?1 WHERE id = ?2",
                    rusqlite::params![root.to_string_lossy().as_ref(), sid.to_string()],
                )
                .unwrap();
        }
        one.spawn();
        wait(
            "preserved sessions listed in startup_recovery_preserved_sessions",
            || {
                let health: Value = one.client().read("GetHealthStatus", Value::Null);
                health["startup_recovery_preserved_sessions"]
                    .as_array()
                    .is_some_and(|arr| {
                        preserved_ids
                            .iter()
                            .all(|sid| arr.iter().any(|e| e["session_id"] == json!(sid)))
                    })
            },
        );
        for (i, &sid) in preserved_ids.iter().enumerate() {
            store
                .queue_operator_message(sid, &format!("held-pres-{i}"), &format!("k-pres-{i}"))
                .unwrap();
        }
    }

    let expected_backoff_reason = if enforce_sandbox_available() {
        "worker_fs_isolation_unsupported"
    } else {
        // #1635: under worker_fs_isolation=off, an incomplete sandbox tuple triggers pre-T dispatcher backoff without needing enforce mode.
        "sandbox_custody:tuple_incomplete"
    };
    let mut backoff_ids = Vec::new();
    for i in 0..6 {
        let sid = Uuid::new_v4();
        let mut s = template.clone();
        s.id = sid;
        s.title = Some(format!("backoff-{i}"));
        s.status = SessionStatus::Completed;
        s.claude_session_id = Some(format!("native-backoff-{i}"));
        s.sandbox_kind = if enforce_sandbox_available() {
            None
        } else {
            Some(SandboxKind::GitWorktree)
        };
        s.sandbox_root = None;
        s.sandbox_branch = None;
        s.sandbox_cleanup_state = None;
        store.insert_session(&s).unwrap();
        store
            .queue_operator_message(sid, &format!("held-backoff-{i}"), &format!("k-backoff-{i}"))
            .unwrap();
        backoff_ids.push(sid);
    }
    wait("all 6 backoff sessions deferred with hold_reason", || {
        backoff_ids.iter().all(|sid| {
            store
                .list_operator_messages(*sid)
                .unwrap()
                .first()
                .is_some_and(|m| {
                    m.state == "queued" && m.hold_reason.as_deref() == Some(expected_backoff_reason)
                })
        })
    });

    let mut live_ids = Vec::new();
    for i in 0..2 {
        let sid = launch_claude(&one, &mut guard, &format!("HOLD live-{i}"));
        wait("live session running", || {
            store.get_session(sid).unwrap().map(|s| s.status) == Some(SessionStatus::Running)
        });
        let _ = queue_mail(&one, sid, &format!("held-live-{i}"), &format!("k-live-{i}"));
        live_ids.push(sid);
    }

    // Re-wait for backoff sessions after live queue notifications so backoff is armed before queueing #19.
    wait("backoff re-armed", || {
        backoff_ids.iter().all(|sid| {
            store
                .list_operator_messages(*sid)
                .unwrap()
                .first()
                .is_some_and(|m| m.state == "queued" && m.hold_reason.is_some())
        })
    });

    // Session #19 is playable: insert mail directly (preserving dispatcher backoff map!)
    // so the next dispatcher pass must exclude all 18 held sessions (8 paused + 6 backoff + 2 preserved + 2 live)
    // before counting the 16-session cap and deliver #19 cleanly!
    let m19 = store
        .queue_operator_message(playable_sid, "playable-19-mail", "k-play-19")
        .unwrap();
    let m19_id = m19.id.to_string();

    wait_mail_state(&one, playable_sid, &m19_id, "delivered");
    settled(&one, &store, playable_sid, SessionStatus::Completed);
    assert_eq!(starts(&one, playable_sid), 2);

    // Paused, preserved, and live held sessions never even claim their queued mail.
    for sid in paused_ids.into_iter().chain(preserved_ids).chain(live_ids) {
        assert_eq!(
            store.list_operator_messages(sid).unwrap()[0].state,
            "queued",
            "held session {sid} mail must remain queued"
        );
    }
    // Backoff sessions may briefly re-check pre-T when playable_sid's completion notifies
    // the dispatcher, and must return to `queued` (never `effect_possible` or `delivered`).
    wait("backoff sessions remain queued with hold_reason", || {
        backoff_ids.iter().all(|sid| {
            let m = &store.list_operator_messages(*sid).unwrap()[0];
            assert_ne!(m.state, "delivered");
            assert_ne!(m.state, "effect_possible");
            assert_ne!(m.state, "uncertain");
            m.state == "queued" && m.hold_reason.as_deref() == Some(expected_backoff_reason)
        })
    });
    assert!(one.stop().success());
}

#[test]
fn f9_false_delivery_proof_across_claude_codex_and_agy() {
    let scratch = disk_scratch();
    let mut guard = StartsGuard::default();
    let mut one = instance(scratch.path(), "f9-proof", CLAUDE_P7);
    guard.set_bin(&one.bin);
    let store = Store::open(&one.home.join("seed.db")).unwrap();

    // --- 1. Claude negative F9 proofs: missing native ID, mismatched native ID, broken large stdin ---
    let sid = launch_claude(&one, &mut guard, "turn-1");
    settled(&one, &store, sid, SessionStatus::Completed);

    // 1a. Missing native ID (no init event) -> uncertain!
    let m_no_init = queue_mail(&one, sid, "NO_INIT payload", "k-no-init");
    let m_no_init_id = m_no_init["id"].as_str().unwrap().to_string();
    wait_mail_state(&one, sid, &m_no_init_id, "uncertain");
    let _ = reply(send(
        &one,
        "WithdrawOperatorMessage",
        json!({"message_id": m_no_init_id}),
    ));

    // 1b. Mismatched native ID -> uncertain!
    let m_wrong = queue_mail(&one, sid, "WRONG_NATIVE payload", "k-wrong-native");
    let m_wrong_id = m_wrong["id"].as_str().unwrap().to_string();
    wait_mail_state(&one, sid, &m_wrong_id, "uncertain");
    assert_eq!(
        store
            .get_session(sid)
            .unwrap()
            .unwrap()
            .claude_session_id
            .as_deref(),
        Some("native-p7"),
        "mismatched resume init must not overwrite stored native id"
    );
    let _ = reply(send(
        &one,
        "WithdrawOperatorMessage",
        json!({"message_id": m_wrong_id}),
    ));

    // 1c. Claude small argv (`-- <query>`) with matching native ID -> delivered!
    let m_argv_ok = queue_mail(&one, sid, "SMALL_ARGV_OK", "k-argv-ok");
    let m_argv_ok_id = m_argv_ok["id"].as_str().unwrap().to_string();
    wait_mail_state(&one, sid, &m_argv_ok_id, "delivered");
    settled(&one, &store, sid, SessionStatus::Completed);
    let argv_lines: Vec<String> = fs::read_to_string(sandbox(&one, sid).join(".last.argv"))
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    let sep = argv_lines.iter().rposition(|a| a == "--").unwrap();
    assert!(argv_lines[sep + 1..].join("\n").contains("SMALL_ARGV_OK"));

    // --- 2. Multi-provider F9 transport proofs ---
    one.install_provider(MULTI_P7);
    for bin in ["codex", "agy"] {
        fs::copy(one.bin.join("claude"), one.bin.join(bin)).unwrap();
        support::staged::ready(&one.bin.join(bin));
    }

    // 2a. Large Claude (>96 KiB) stdin via ContinueSession: valid -> Completed, broken stdin -> Failed.
    let claude_sid = launch(
        &one,
        &mut guard,
        SessionProvider::Claude,
        "claude-opus-4-6",
        Some("high"),
        "turn-1",
        None,
    );
    settled(&one, &store, claude_sid, SessionStatus::Completed);
    let large_claude = format!("LARGE_CLAUDE_{}", "x".repeat(100 * 1024));
    let ok_c = reply(send(
        &one,
        "ContinueSession",
        json!({"session_id": claude_sid, "query": large_claude}),
    ));
    assert!(ok_c.get("error").is_none(), "{ok_c}");
    settled(&one, &store, claude_sid, SessionStatus::Completed);
    assert_eq!(
        fs::read_to_string(sandbox(&one, claude_sid).join(".last.argv"))
            .unwrap()
            .lines()
            .last(),
        Some("--")
    );
    assert_eq!(
        fs::read_to_string(sandbox(&one, claude_sid).join(".last.stdin")).unwrap(),
        large_claude
    );
    fs::write(sandbox(&one, claude_sid).join(".break-stdin"), b"1").unwrap();
    let bad_c = reply(send(
        &one,
        "ContinueSession",
        json!({"session_id": claude_sid, "query": large_claude}),
    ));
    assert!(bad_c.get("error").is_none(), "{bad_c}");
    settled(&one, &store, claude_sid, SessionStatus::Failed);
    fs::remove_file(sandbox(&one, claude_sid).join(".break-stdin")).unwrap();

    // 2b. Codex (`exec resume <id> -` + trailing `\n`) and Antigravity (`agy` JSON stdin)
    //     queued mail with 65,536-byte content (delivered payload > 64 KiB Linux pipe buffer):
    //     valid stdin -> delivered, broken stdin -> uncertain + Failed!
    for (provider, model, effort) in [
        (SessionProvider::Codex, "gpt-5.4", Some("high")),
        (SessionProvider::Antigravity, "gemini-4-neon-medium", None),
    ] {
        let psid = launch(&one, &mut guard, provider, model, effort, "turn-1", None);
        settled(&one, &store, psid, SessionStatus::Completed);

        // Valid full transport + matching native ID + clean Completed -> delivered!
        let ok_prefix = format!("valid-{provider:?}-");
        let ok_body = format!("{ok_prefix}{}", "v".repeat(65_536 - ok_prefix.len()));
        let ok_msg = queue_mail(&one, psid, &ok_body, &format!("k-ok-{provider:?}"));
        let ok_id = ok_msg["id"].as_str().unwrap().to_string();
        wait_mail_state(&one, psid, &ok_id, "delivered");
        settled(&one, &store, psid, SessionStatus::Completed);

        if provider == SessionProvider::Codex {
            let argv = fs::read_to_string(sandbox(&one, psid).join(".last.argv")).unwrap();
            let lines: Vec<&str> = argv.lines().collect();
            assert_eq!(lines[0], "exec");
            assert_eq!(lines[1], "resume");
            assert_eq!(lines[3], "-");
            let stdin = fs::read_to_string(sandbox(&one, psid).join(".last.stdin")).unwrap();
            assert!(
                stdin.ends_with('\n'),
                "codex resume stdin must end with newline"
            );

            // Codex matching thread ID + valid stdin + assistant output + turn.failed + exit 0
            // MUST finalize Failed and settle queued mail `uncertain` (NEVER `delivered`)!
            fs::write(sandbox(&one, psid).join(".codex-turn-failed"), b"1").unwrap();
            let tf_msg = queue_mail(&one, psid, "codex-turn-failed-body", "k-codex-turn-failed");
            let tf_id = tf_msg["id"].as_str().unwrap().to_string();
            wait_mail_state(&one, psid, &tf_id, "uncertain");
            settled(&one, &store, psid, SessionStatus::Failed);
            fs::remove_file(sandbox(&one, psid).join(".codex-turn-failed")).unwrap();
            let _ = reply(send(
                &one,
                "WithdrawOperatorMessage",
                json!({"message_id": tf_id}),
            ));
        }

        // Broken stdin write/EOF -> settles uncertain (NEVER delivered)!
        fs::write(sandbox(&one, psid).join(".break-stdin"), b"1").unwrap();
        let bad_prefix = format!("broken-{provider:?}-");
        let bad_body = format!("{bad_prefix}{}", "z".repeat(65_536 - bad_prefix.len()));
        let bad_msg = queue_mail(&one, psid, &bad_body, &format!("k-bad-{provider:?}"));
        let bad_id = bad_msg["id"].as_str().unwrap().to_string();
        wait_mail_state(&one, psid, &bad_id, "uncertain");
        settled(&one, &store, psid, SessionStatus::Failed);
        fs::remove_file(sandbox(&one, psid).join(".break-stdin")).unwrap();
    }
    assert!(one.stop().success());
}

#[test]
fn astra_6_3_current_turn_meaningful_output_and_seedd_preamble_strip() {
    let scratch = disk_scratch();
    let mut guard = StartsGuard::default();
    let mut one = instance(scratch.path(), "astra-p7", CLAUDE_P7);
    guard.set_bin(&one.bin);
    let store = Store::open(&one.home.join("seed.db")).unwrap();

    // --- Astra (a): continued turn emitting 0 events or 0 meaningful output without Result::Success -> Failed ---
    let sid = launch_claude(&one, &mut guard, "turn-1-meaningful");
    settled(&one, &store, sid, SessionStatus::Completed);

    // Turn 2: ContinueSession emits 0 events and exits 0 -> Failed (NOT Completed despite turn 1 output!).
    let c2 = reply(send(
        &one,
        "ContinueSession",
        json!({"session_id": sid, "query": "ZERO_EVENTS"}),
    ));
    assert!(c2.get("error").is_none(), "{c2}");
    settled(&one, &store, sid, SessionStatus::Failed);

    // Turn 3: QueueOperatorMessage emits init only (0 assistant/tool output, no result) and exits 0 -> Failed + uncertain!
    let m3 = queue_mail(&one, sid, "INIT_ONLY_NO_RESULT", "k-init-only");
    let m3_id = m3["id"].as_str().unwrap().to_string();
    wait_mail_state(&one, sid, &m3_id, "uncertain");
    settled(&one, &store, sid, SessionStatus::Failed);

    // --- Astra (b): seedd launches across Claude, Codex, and Antigravity contain ZERO old-harness preamble strings ---
    one.install_provider(MULTI_P7);
    for bin in ["codex", "agy"] {
        fs::copy(one.bin.join("claude"), one.bin.join(bin)).unwrap();
        support::staged::ready(&one.bin.join(bin));
    }
    let forbidden = [
        "AgentGetAuthorityCatalog",
        "RSI orchestration backend policy",
        "AGENT_CONTROL_FRAME",
        "DAEMON_MESSAGE_CONVENTION",
        "/spawn_child",
        "AgentSpawnChild",
        "AgentScheduleWake",
    ];

    for (provider, model, effort, explicit_sys) in [
        (
            SessionProvider::Claude,
            "claude-opus-4-6",
            Some("high"),
            None,
        ),
        (
            SessionProvider::Claude,
            "claude-opus-4-6",
            Some("high"),
            Some("explicit-claude-system"),
        ),
        (SessionProvider::Codex, "gpt-5.4", Some("high"), None),
        (
            SessionProvider::Codex,
            "gpt-5.4",
            Some("high"),
            Some("explicit-codex-system"),
        ),
        (
            SessionProvider::Antigravity,
            "gemini-4-neon-medium",
            None,
            None,
        ),
        (
            SessionProvider::Antigravity,
            "gemini-4-neon-medium",
            None,
            Some("explicit-agy-system"),
        ),
    ] {
        let query = format!("clean-query-{provider:?}-{}", explicit_sys.is_some());
        let psid = launch(
            &one,
            &mut guard,
            provider,
            model,
            effort,
            &query,
            explicit_sys,
        );
        settled(&one, &store, psid, SessionStatus::Completed);

        let sb = sandbox(&one, psid);
        let argv = fs::read_to_string(sb.join(".last.argv")).unwrap_or_default();
        let stdin = fs::read_to_string(sb.join(".last.stdin")).unwrap_or_default();
        let sys = fs::read_to_string(sb.join(".last.sys")).unwrap_or_default();
        let combined = format!("{argv}\n{stdin}\n{sys}");
        for marker in forbidden {
            assert!(
                !combined.contains(marker),
                "{provider:?} leaked old-harness preamble marker {marker:?}:\n{combined}"
            );
        }
        match provider {
            SessionProvider::Codex => {
                let expected = match explicit_sys {
                    Some(sp) => format!("{sp}\n\n{query}\n"),
                    None => format!("{query}\n"),
                };
                assert_eq!(stdin, expected, "codex stdin must contain only user inputs");
            }
            SessionProvider::Claude => {
                assert!(argv.contains(&query));
                if let Some(sp) = explicit_sys {
                    assert!(argv.contains(&format!("--system-prompt={sp}")));
                } else {
                    assert!(!argv.contains("--system-prompt="));
                }
            }
            SessionProvider::Antigravity => {
                let parsed: Value = serde_json::from_str(stdin.trim()).unwrap();
                assert_eq!(parsed["message"]["content"], query);
                if let Some(sp) = explicit_sys {
                    assert_eq!(sys, sp);
                } else {
                    assert!(sys.is_empty());
                }
            }
            _ => unreachable!(),
        }
    }
    let transcript: Vec<ConversationEvent> = one
        .client()
        .read("GetConversation", json!({"session_id": sid}));
    assert!(transcript.iter().any(|e| e.role == Some(Role::User)));
    assert!(one.stop().success());
}
