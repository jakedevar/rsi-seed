//! #9586 / #9544 Part 13 (`13 · Questions` / `AnswerQuestion` via `ContinueInput`,
//! publication-UUID binding, atomic `T`, mail pause until clean completion or explicit
//! resume, and `#9551` `F22` clearing stale unanswerable questions).
//!
//! Covers all 8 `#9544` Part 13 blocker regressions + `#9551` `F22` + Terminal `E1`–`E5`
//! wire parity under `worker_fs_isolation = enforce`.
// #1635: enable Part 13 questions/AnswerQuestion/F22 tests on macOS alongside Linux.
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
use rsi_common::ask_user_question_notice::UNDELIVERABLE_CODE;
use rsi_common::rpc::INVALID_PARAMS;
use rsi_common::types::{ConversationEvent, EventType, Role, Session, SessionStatus};
use rsid_store::store::{Store, manager_actions::OperatorPause};
use serde_json::{Value, json};
use support::{
    Instance, StandInGuard, StartsGuard, disk_scratch, enforce_sandbox_available, repository,
};
use uuid::Uuid;

/// Stand-in Claude (`E13`) emitting valid/malformed `AskUserQuestion` streams,
/// headless CLI auto-rejection `tool_result`s, crash/error paths, and resume echoes.
const CLAUDE_P13: &str = r#"#!/bin/sh
set -eu
prompt=""
native="native-p13-1"
prev=""
last=""
for arg in "$@"; do
  if [ "$prev" = "--resume" ]; then native="$arg"; fi
  case "$arg" in --resume=*) native="${arg#--resume=}";; esac
  prev="$arg"
  last="$arg"
done
if [ "$last" = "--" ]; then
  prompt="$(cat)"
else
  prompt="$last"
fi
echo "$$" >> .starts
printf '%s\n' "$prompt" >> .prompts

case "$prompt" in
  *ASK_NO_INIT*)
    echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_no_init","name":"AskUserQuestion","input":{"questions":[{"question":"No init?","header":"NoInit","options":[{"label":"Yes","description":"Yes"}],"multiSelect":false}]}}]}}'
    echo '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"waiting"}'
    exit 0 ;;
  *ASK_WRONG_RESUME_INIT*)
    echo '{"type":"system","subtype":"init","session_id":"wrong-native-id","claude_code_version":"0.0.0-fake"}'
    echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_wrong_init","name":"AskUserQuestion","input":{"questions":[{"question":"Wrong init?","header":"WrongInit","options":[{"label":"Yes","description":"Yes"}],"multiSelect":false}]}}]}}'
    echo '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"waiting","session_id":"wrong-native-id"}'
    exit 0 ;;
esac

printf '{"type":"system","subtype":"init","session_id":"%s","claude_code_version":"0.0.0-fake"}\n' "$native"

case "$prompt" in
  *ASK_BLANK_ID*)
    echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"   ","name":"AskUserQuestion","input":{"questions":[{"question":"Blank id?","header":"Blank","options":[{"label":"Yes","description":"Yes"}],"multiSelect":false}]}}]}}'
    printf '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"done","session_id":"%s"}\n' "$native"
    exit 0 ;;
  *ASK_Q1_HOLD_RELEASE*)
    echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Need target decision."},{"type":"tool_use","id":"toolu_ask_1","name":"AskUserQuestion","input":{"questions":[{"question":"Which deployment target?","header":"Target","options":[{"label":"Staging","description":"Deploy to staging"},{"label":"Prod","description":"Deploy to prod"}],"multiSelect":false}]}}]}}'
    echo '{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_ask_1","is_error":true,"content":"Answer questions?"}]}}'
    while [ ! -e .release ]; do [ -d "$PWD" ] || exit 1; sleep 0.05; done
    printf '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"waiting","session_id":"%s"}\n' "$native"
    exit 0 ;;
  *ASK_Q1_CRASH*)
    echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_crash","name":"AskUserQuestion","input":{"questions":[{"question":"Crash?","header":"Crash","options":[{"label":"Yes","description":"Yes"}],"multiSelect":false}]}}]}}'
    echo '{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_crash","is_error":true,"content":"Answer questions?"}]}}'
    exit 1 ;;
  *ASK_Q1_PROVIDER_ERR*)
    echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_perr","name":"AskUserQuestion","input":{"questions":[{"question":"Err?","header":"Err","options":[{"label":"Yes","description":"Yes"}],"multiSelect":false}]}}]}}'
    printf '{"type":"result","subtype":"error_during_execution","is_error":true,"num_turns":1,"result":"provider boom","session_id":"%s"}\n' "$native"
    exit 0 ;;
  *ASK_Q1_PRESERVE*)
    echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_pres","name":"AskUserQuestion","input":{"questions":[{"question":"Preserved?","header":"Pres","options":[{"label":"Yes","description":"Yes"}],"multiSelect":false}]}}]}}'
    echo '{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_pres","is_error":true,"content":"Answer questions?"}]}}'
    printf '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"waiting","session_id":"%s"}\n' "$native"
    exit 0 ;;
  *ASK_Q1_MIDTURN_USER*)
    echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_mid_user","name":"AskUserQuestion","input":{"questions":[{"question":"Mid-turn superseded?","header":"Mid","options":[{"label":"Yes","description":"Yes"}],"multiSelect":false}]}}]}}'
    echo '{"type":"assistant","role":"user","content":"superseding user mid-turn"}'
    while [ ! -e .release-mid-user ]; do [ -d "$PWD" ] || exit 1; sleep 0.05; done
    printf '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"done","session_id":"%s"}\n' "$native"
    exit 0 ;;
  *ASK_Q1*)
    echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Need target decision."},{"type":"tool_use","id":"toolu_ask_1","name":"AskUserQuestion","input":{"questions":[{"question":"Which deployment target?","header":"Target","options":[{"label":"Staging","description":"Deploy to staging"},{"label":"Prod","description":"Deploy to prod"}],"multiSelect":false}]}}]}}'
    echo '{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_ask_1","is_error":true,"content":"Answer questions?"}]}}'
    printf '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"waiting","session_id":"%s"}\n' "$native"
    exit 0 ;;
  *CHAIN_Q2*)
    echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Got Q1, asking Q2."},{"type":"tool_use","id":"toolu_ask_2","name":"AskUserQuestion","input":{"questions":[{"question":"Run smoke tests?","header":"Verify","options":[{"label":"Yes","description":"Run"},{"label":"No","description":"Skip"}],"multiSelect":false}]}}]}}'
    echo '{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_ask_2","is_error":true,"content":"Answer questions?"}]}}'
    while [ ! -e .release-q2 ]; do [ -d "$PWD" ] || exit 1; sleep 0.05; done
    printf '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"waiting","session_id":"%s"}\n' "$native"
    exit 0 ;;
  *HOLD_ANSWER*)
    echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"answer-running"}]}}'
    while [ ! -e .release-answer ]; do [ -d "$PWD" ] || exit 1; sleep 0.05; done
    printf '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"done","session_id":"%s"}\n' "$native"
    exit 0 ;;
  *ANSWER_ESCALATE_COMPLETED*)
    echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"answer-escalate"}]}}'
    printf '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"done","session_id":"%s"}\n' "$native"
    exec 1>&- 2>&-
    trap '' INT TERM
    sleep 60
    exit 0 ;;
esac

safe_prompt=$(printf '%s' "$prompt" | tr '\r\n' '  ' | sed 's/\\/\\\\/g; s/"/\\"/g')
printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"echo: %s"}]}}\n' "$safe_prompt"
printf '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"done","session_id":"%s"}\n' "$native"
"#;

fn write_master_login(one: &Instance) {
    let master = one.user_home.join(".claude");
    fs::create_dir_all(&master).unwrap();
    fs::write(master.join("settings.json"), "{}").unwrap();
    let login = json!({"claudeAiOauth":{
        "accessToken":"decoy-access", "refreshToken":"decoy-refresh",
        "expiresAt":chrono::Utc::now().timestamp_millis() + 86_400_000,
        "scopes":["user:inference"], "subscriptionType":"max"
    }});
    fs::write(master.join(".credentials.json"), login.to_string()).unwrap();
}

fn instance(base: &Path, name: &str) -> Instance {
    let one = Instance::start(base, name);
    one.install_provider(CLAUDE_P13);
    write_master_login(&one);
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
    // #1635: read working_dir directly from seed.db so sandbox lookup works even while seedd is stopped or tables are temporarily renamed.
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
        .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count())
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

fn launch(one: &Instance, guard: &mut StartsGuard, query: &str) -> Uuid {
    let working_dir = if enforce_sandbox_available() {
        one.work.clone()
    } else {
        // #1635: give each unfenced session its own directory so .starts and .release markers stay isolated per session.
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
    let r = reply(send(
        one,
        "LaunchSession",
        json!({
            "query": query,
            "working_dir": working_dir,
            "provider": "Claude",
            "model": "claude-opus-4-6",
            "effort": "max",
            "tags": ["part13"],
        }),
    ));
    assert!(r.get("error").is_none(), "{r}");
    let sid: Uuid = serde_json::from_value(r["result"]["session_id"].clone()).unwrap();
    guard.track(sandbox(one, sid));
    fallback.disarm();
    sid
}

fn raw_session(one: &Instance, id: Uuid) -> Value {
    one.client()
        .call("GetSession", json!({ "session_id": id }))
        .expect("GetSession")
}

fn wait_status(one: &Instance, id: Uuid, want: SessionStatus) -> Value {
    wait(&format!("status {want:?}"), || {
        serde_json::from_value::<Session>(raw_session(one, id))
            .map(|s| s.status == want)
            .unwrap_or(false)
    });
    raw_session(one, id)
}

fn events(one: &Instance, id: Uuid) -> Vec<ConversationEvent> {
    one.client()
        .read("GetConversation", json!({ "session_id": id }))
}

fn err_code(v: &Value) -> Option<&str> {
    v.get("error")?.get("data")?.get("code")?.as_str()
}

#[test]
fn part13_e1_e5_wire_parity_wrong_publication_validation_and_restart_survival() {
    let scratch = disk_scratch();
    let mut guard = StartsGuard::default();
    let mut one = instance(scratch.path(), "wire");
    guard.set_bin(&one.bin);

    // Launch a session that publishes AskUserQuestion while still Running.
    let sid = launch(&one, &mut guard, "ASK_Q1_HOLD_RELEASE");
    wait("AskUserQuestion event stored while Running", || {
        events(&one, sid).iter().any(|e| {
            e.event_type == EventType::ToolUse && e.tool_name.as_deref() == Some("AskUserQuestion")
        })
    });
    // While still Running, GetSession MUST NOT expose pending_question or publication_id (E2-E4).
    let running_raw = raw_session(&one, sid);
    assert_eq!(running_raw["status"], "Running");
    assert!(running_raw["pending_question"].is_null(), "{running_raw}");
    assert!(
        running_raw["pending_question_publication_id"].is_null(),
        "{running_raw}"
    );
    // AnswerQuestion while Running refuses session_turn_active.
    let active_refusal = reply(send(
        &one,
        "AnswerQuestion",
        json!({
            "session_id": sid,
            "response_text": "Staging",
            "publication_id": Uuid::new_v4(),
        }),
    ));
    assert_eq!(
        err_code(&active_refusal),
        Some("session_turn_active"),
        "{active_refusal}"
    );

    // Release Turn 1 -> parks cleanly in WaitingApproval.
    fs::write(sandbox(&one, sid).join(".release"), b"").unwrap();
    let waiting_raw = wait_status(&one, sid, SessionStatus::WaitingApproval);
    assert!(waiting_raw["pending_question"].is_object(), "{waiting_raw}");
    let pub1: Uuid = waiting_raw["pending_question_publication_id"]
        .as_str()
        .expect("publication_id uuid string")
        .parse()
        .unwrap();
    // ListSessions exposes the exact same pending_question + publication_id atomically.
    let list_raw = one.client().call("ListSessions", Value::Null).unwrap();
    let list_entry = list_raw
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == sid.to_string())
        .unwrap();
    assert_eq!(
        list_entry["pending_question_publication_id"],
        pub1.to_string()
    );
    assert!(list_entry["pending_question"].is_object());

    // Headless CLI auto-rejection ToolResult is tagged with UNDELIVERABLE_CODE + question_pending.
    let rej = events(&one, sid)
        .into_iter()
        .find(|e| {
            e.event_type == EventType::ToolResult && e.tool_use_id.as_deref() == Some("toolu_ask_1")
        })
        .expect("rejection tool_result");
    let meta = rej.metadata.as_deref().unwrap();
    assert_eq!(meta["rsi_code"], UNDELIVERABLE_CODE);
    assert_eq!(meta["question_pending"], true);

    // Sandbox login copy is removed when parked.
    assert!(
        fs::symlink_metadata(sandbox(&one, sid).join(".rsi-tmp/claude-config/.credentials.json"))
            .is_err()
    );

    // answer_wrong_publication + input validation:
    for missing in [
        json!({"session_id": sid, "response_text": "Staging"}),
        json!({"session_id": sid, "response_text": "Staging", "publication_id": null}),
    ] {
        let r = reply(send(&one, "AnswerQuestion", missing));
        assert_eq!(err_code(&r), Some("question_publication_required"), "{r}");
    }
    for bad_text in ["", "   \t\n ", "bad\0nul"] {
        let r = reply(send(
            &one,
            "AnswerQuestion",
            json!({"session_id": sid, "response_text": bad_text, "publication_id": pub1}),
        ));
        assert_eq!(r["error"]["code"], INVALID_PARAMS, "{r}");
    }
    let oversized = "x".repeat(96 * 1024);
    let r_big = reply(send(
        &one,
        "AnswerQuestion",
        json!({"session_id": sid, "response_text": oversized, "publication_id": pub1}),
    ));
    assert_eq!(err_code(&r_big), Some("answer_too_large"), "{r_big}");
    let r_stale = reply(send(
        &one,
        "AnswerQuestion",
        json!({"session_id": sid, "response_text": "Staging", "publication_id": Uuid::new_v4()}),
    ));
    assert_eq!(
        err_code(&r_stale),
        Some("question_publication_stale"),
        "{r_stale}"
    );

    // Stable WaitingApproval + publication_id survive daemon reboot.
    assert!(one.stop().success());
    one.spawn();
    let after_boot = raw_session(&one, sid);
    assert_eq!(after_boot["status"], "WaitingApproval");
    assert_eq!(
        after_boot["pending_question_publication_id"],
        pub1.to_string()
    );

    // answer_ack_before_delivery & E1 wire parity & live_answer_wait:
    // Answer Q1 with CHAIN_Q2 (which asks Q2 and holds until .release-q2).
    let ans1 = reply(send(
        &one,
        "AnswerQuestion",
        json!({
            "session_id": sid,
            "response_text": "CHAIN_Q2 Staging",
            "publication_id": pub1,
        }),
    ));
    assert!(ans1.get("error").is_none(), "{ans1}");
    let inv1: Uuid = ans1["result"]["invocation_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(ans1["result"]["delivery"], "uncertain", "{ans1}");
    assert_eq!(ans1["result"]["replayed"], false, "{ans1}");

    // Exact replay while turn is still Running returns original inv1 with replayed=true, zero 2nd spawn.
    wait("second turn started", || starts(&one, sid) == 2);
    let rep_running = reply(send(
        &one,
        "AnswerQuestion",
        json!({
            "session_id": sid,
            "response_text": "CHAIN_Q2 Staging",
            "publication_id": pub1,
        }),
    ));
    assert_eq!(
        rep_running["result"],
        json!({"invocation_id": inv1, "delivery": "uncertain", "replayed": true}),
        "{rep_running}"
    );
    assert_eq!(starts(&one, sid), 2);

    // Let Q2 park in WaitingApproval with a NEW publication_id.
    fs::write(sandbox(&one, sid).join(".release-q2"), b"").unwrap();
    let q2_raw = wait_status(&one, sid, SessionStatus::WaitingApproval);
    let pub2: Uuid = q2_raw["pending_question_publication_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_ne!(pub2, pub1);

    // Exact replay of Q1 during Q2 STILL returns original inv1 as replayed=true!
    let rep_during_q2 = reply(send(
        &one,
        "AnswerQuestion",
        json!({
            "session_id": sid,
            "response_text": "CHAIN_Q2 Staging",
            "publication_id": pub1,
        }),
    ));
    assert_eq!(
        rep_during_q2["result"],
        json!({"invocation_id": inv1, "delivery": "uncertain", "replayed": true}),
        "{rep_during_q2}"
    );
    assert_eq!(starts(&one, sid), 2);

    // Changed text for Q1 conflicts with continue_idempotency_key_conflict!
    let conflict = reply(send(
        &one,
        "AnswerQuestion",
        json!({
            "session_id": sid,
            "response_text": "different text",
            "publication_id": pub1,
        }),
    ));
    assert_eq!(
        err_code(&conflict),
        Some("continue_idempotency_key_conflict"),
        "{conflict}"
    );

    // Answer Q2 cleanly -> completes.
    let ans2 = reply(send(
        &one,
        "AnswerQuestion",
        json!({
            "session_id": sid,
            "response_text": "Yes",
            "publication_id": pub2,
        }),
    ));
    assert_eq!(ans2["result"]["delivery"], "uncertain", "{ans2}");
    assert_eq!(ans2["result"]["replayed"], false, "{ans2}");
    let done_raw = wait_status(&one, sid, SessionStatus::Completed);
    assert!(done_raw["pending_question"].is_null());
    assert!(done_raw["pending_question_publication_id"].is_null());
    assert_eq!(starts(&one, sid), 3);

    // Non-waiting session refuses question_not_published for an unseen publication_id.
    let non_wait = reply(send(
        &one,
        "AnswerQuestion",
        json!({
            "session_id": sid,
            "response_text": "Too late",
            "publication_id": Uuid::new_v4(),
        }),
    ));
    assert_eq!(
        err_code(&non_wait),
        Some("question_not_published"),
        "{non_wait}"
    );

    // Public ContinueSession key "answer:<pub1>" never collides with AnswerQuestion namespace.
    let cont = reply(send(
        &one,
        "ContinueSession",
        json!({
            "session_id": sid,
            "query": "public continue after answer",
            "idempotency_key": format!("answer:{pub1}"),
        }),
    ));
    assert!(cont.get("error").is_none(), "{cont}");
    wait_status(&one, sid, SessionStatus::Completed);
    assert_eq!(starts(&one, sid), 4);
    assert!(one.stop().success());
}

#[test]
fn part13_answer_crash_replay_rollback_and_mail_pause_ordering() {
    let scratch = disk_scratch();
    let mut guard = StartsGuard::default();
    let mut one = instance(scratch.path(), "crash");
    guard.set_bin(&one.bin);
    let store = Store::open(&one.home.join("seed.db")).unwrap();

    // --- (a) T rollback leaves WaitingApproval + pending_question intact ---
    let sid1 = launch(&one, &mut guard, "ASK_Q1");
    let w1 = wait_status(&one, sid1, SessionStatus::WaitingApproval);
    let pub1: Uuid = w1["pending_question_publication_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    store
        .conn
        .execute_batch(
            "CREATE TRIGGER abort_answer_t BEFORE INSERT ON conversation_events
             WHEN NEW.role = 'User' AND NEW.content LIKE 'My answer to your question:%'
             BEGIN SELECT RAISE(ABORT, 'inject_answer_t_rollback'); END;",
        )
        .unwrap();
    let rolled = reply(send(
        &one,
        "AnswerQuestion",
        json!({"session_id": sid1, "response_text": "Staging", "publication_id": pub1}),
    ));
    assert!(
        rolled.get("error").is_some(),
        "expected T rollback: {rolled}"
    );
    store
        .conn
        .execute_batch("DROP TRIGGER abort_answer_t;")
        .unwrap();
    let still_waiting = raw_session(&one, sid1);
    assert_eq!(still_waiting["status"], "WaitingApproval");
    assert_eq!(
        still_waiting["pending_question_publication_id"],
        pub1.to_string()
    );
    assert_eq!(store.get_operator_pause(sid1).unwrap(), OperatorPause::None);
    assert_eq!(starts(&one, sid1), 1);

    // Queue operator mail while parked; answer cleanly -> mail unblocks AFTER clean completion!
    let m_ok = reply(send(
        &one,
        "QueueOperatorMessage",
        json!({
            "session_id": sid1,
            "content": "mail after clean answer",
            "idempotency_key": "p13-m-clean",
        }),
    ));
    assert_eq!(m_ok["result"]["state"], "queued", "{m_ok}");
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(
        starts(&one, sid1),
        1,
        "queued mail must not overtake parked wait"
    );

    let ok_ans = reply(send(
        &one,
        "AnswerQuestion",
        json!({"session_id": sid1, "response_text": "Staging", "publication_id": pub1}),
    ));
    assert_eq!(ok_ans["result"]["replayed"], false, "{ok_ans}");
    wait(
        "queued mail delivered after clean answer completion",
        || {
            let msgs: Value = one
                .client()
                .call("ListOperatorMessages", json!({"session_id": sid1}))
                .unwrap();
            msgs.as_array()
                .and_then(|a| a.first())
                .and_then(|m| m["state"].as_str())
                == Some("delivered")
        },
    );
    wait_status(&one, sid1, SessionStatus::Completed);
    assert_eq!(starts(&one, sid1), 3);

    // --- (b) T < spawn failure never restores WaitingApproval, keeps mail paused, replays across restart ---
    let sid2 = launch(&one, &mut guard, "ASK_Q1");
    let w2 = wait_status(&one, sid2, SessionStatus::WaitingApproval);
    let pub2: Uuid = w2["pending_question_publication_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let m_held = reply(send(
        &one,
        "QueueOperatorMessage",
        json!({
            "session_id": sid2,
            "content": "must stay paused after failed answer",
            "idempotency_key": "p13-m-held",
        }),
    ));
    assert_eq!(m_held["result"]["state"], "queued", "{m_held}");

    // #1635: fail spawn post-T without provider_cli::resolve falling back to a host claude binary (corrupt login when enforced, broken shebang when unfenced).
    if enforce_sandbox_available() {
        fs::write(
            one.user_home.join(".claude/.credentials.json"),
            "{corrupt-login",
        )
        .unwrap();
    } else {
        one.install_provider("#!/nonexistent/seed-test-interp\n");
    }
    let post_t_fail = reply(send(
        &one,
        "AnswerQuestion",
        json!({"session_id": sid2, "response_text": "Prod", "publication_id": pub2}),
    ));
    assert!(post_t_fail.get("error").is_none(), "{post_t_fail}");
    let inv2: Uuid = post_t_fail["result"]["invocation_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(post_t_fail["result"]["delivery"], "uncertain");
    assert_eq!(post_t_fail["result"]["replayed"], false);

    if enforce_sandbox_available() {
        write_master_login(&one);
    } else {
        one.install_provider(CLAUDE_P13);
    }

    // T is NEVER undone: session settled Interrupted (NOT WaitingApproval), pending_question is NULL, mail stays paused!
    let cut_off = wait_status(&one, sid2, SessionStatus::Interrupted);
    assert!(cut_off["pending_question"].is_null());
    assert!(cut_off["pending_question_publication_id"].is_null());
    assert_eq!(store.get_operator_pause(sid2).unwrap(), OperatorPause::Hard);
    std::thread::sleep(Duration::from_millis(400));
    let msgs_held = one
        .client()
        .call("ListOperatorMessages", json!({"session_id": sid2}))
        .unwrap();
    assert_eq!(
        msgs_held[0]["state"], "queued",
        "mail must stay paused: {msgs_held}"
    );
    assert_eq!(starts(&one, sid2), 1);

    // Across daemon restart: mail STILL paused AND replay returns original inv2 with replayed=true, zero spawn!
    assert!(one.stop().success());
    one.spawn();
    let replay_boot = reply(send(
        &one,
        "AnswerQuestion",
        json!({"session_id": sid2, "response_text": "Prod", "publication_id": pub2}),
    ));
    assert_eq!(
        replay_boot["result"],
        json!({"invocation_id": inv2, "delivery": "uncertain", "replayed": true}),
        "{replay_boot}"
    );
    std::thread::sleep(Duration::from_millis(300));
    let msgs_after_boot = one
        .client()
        .call("ListOperatorMessages", json!({"session_id": sid2}))
        .unwrap();
    assert_eq!(msgs_after_boot[0]["state"], "queued");
    assert_eq!(starts(&one, sid2), 1);

    // Explicit ContinueSession resumes operator pause and allows queued mail to deliver afterward!
    let resume_r = reply(send(
        &one,
        "ContinueSession",
        json!({"session_id": sid2, "query": "explicit operator resume"}),
    ));
    assert!(resume_r.get("error").is_none(), "{resume_r}");
    wait("held mail delivered after explicit resume", || {
        let msgs = one
            .client()
            .call("ListOperatorMessages", json!({"session_id": sid2}))
            .unwrap();
        msgs[0]["state"] == "delivered"
    });
    assert!(one.stop().success());
}

#[test]
fn part13_answer_worker_state_live_wait_and_stop_custody() {
    let scratch = disk_scratch();
    let mut guard = StartsGuard::default();
    let mut one = instance(scratch.path(), "stop");
    guard.set_bin(&one.bin);
    let store = Store::open(&one.home.join("seed.db")).unwrap();

    // 1. live_answer_wait & answer_worker_state & answer_stop_unconfirmed on live answer turn:
    let sid1 = launch(&one, &mut guard, "ASK_Q1");
    let w1 = wait_status(&one, sid1, SessionStatus::WaitingApproval);
    let pub1: Uuid = w1["pending_question_publication_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let ans = reply(send(
        &one,
        "AnswerQuestion",
        json!({"session_id": sid1, "response_text": "HOLD_ANSWER", "publication_id": pub1}),
    ));
    assert_eq!(ans["result"]["delivery"], "uncertain", "{ans}");
    assert_eq!(ans["result"]["replayed"], false, "{ans}");
    wait("answer turn attached and Running", || {
        raw_session(&one, sid1)["status"] == "Running"
            && events(&one, sid1)
                .iter()
                .any(|e| e.content.contains("answer-running"))
    });
    let stop_live = reply(send(
        &one,
        "InterruptSessionNow",
        json!({"session_id": sid1, "confirmation": "INTERRUPT NOW"}),
    ));
    assert_eq!(
        stop_live["result"],
        json!({"cancelled": true}),
        "{stop_live}"
    );
    let after_stop = wait_status(&one, sid1, SessionStatus::Interrupted);
    assert!(after_stop["pending_question"].is_null());
    assert!(after_stop["pending_question_publication_id"].is_null());
    assert_eq!(store.get_operator_pause(sid1).unwrap(), OperatorPause::Hard);

    // 2. InterruptSession on parked WaitingApproval obeys custody & clears pending question wait:
    let sid2 = launch(&one, &mut guard, "ASK_Q1");
    let w2 = wait_status(&one, sid2, SessionStatus::WaitingApproval);
    let pub2: Uuid = w2["pending_question_publication_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    // Active model_invocation blocks parked interrupt fail-closed (answer_stop_unconfirmed).
    let fake_inv = Uuid::new_v4();
    store
        .conn
        .execute(
            "INSERT INTO model_invocations
             (id,purpose,invocation_kind,foreground,paid_risk,admission_status,status,
              provider,model,trigger_source,session_id,policy_snapshot_json,usage_confidence,created_at)
             VALUES(?1,'session.continue.resume','session_lifecycle','foreground','paid_capable',
             'admitted','running','Claude','claude-opus-4-6','test',?2,'{}','unavailable',?3)",
            rusqlite::params![fake_inv.to_string(), sid2.to_string(), chrono::Utc::now().to_rfc3339()],
        )
        .unwrap();
    let unconfirmed = reply(send(&one, "InterruptSession", json!({"session_id": sid2})));
    assert_eq!(
        err_code(&unconfirmed),
        Some("provider_stop_unconfirmed"),
        "{unconfirmed}"
    );
    assert_eq!(raw_session(&one, sid2)["status"], "WaitingApproval");

    store
        .conn
        .execute(
            "UPDATE model_invocations SET status='completed' WHERE id=?1",
            [fake_inv.to_string()],
        )
        .unwrap();
    let ok_stop = reply(send(&one, "InterruptSession", json!({"session_id": sid2})));
    assert!(ok_stop.get("error").is_none(), "{ok_stop}");
    assert_eq!(ok_stop["result"], Value::Null);
    let parked_stopped = raw_session(&one, sid2);
    assert_eq!(parked_stopped["status"], "Interrupted");
    assert!(parked_stopped["pending_question"].is_null());
    assert!(parked_stopped["pending_question_publication_id"].is_null());
    assert_eq!(store.get_operator_pause(sid2).unwrap(), OperatorPause::Hard);
    let after_int_ans = reply(send(
        &one,
        "AnswerQuestion",
        json!({"session_id": sid2, "response_text": "Too late", "publication_id": pub2}),
    ));
    assert_eq!(
        err_code(&after_int_ans),
        Some("question_not_published"),
        "{after_int_ans}"
    );

    // 3. Preserved WaitingApproval refuses startup_recovery_preserved and clears on on-demand recovery:
    let sid3 = launch(&one, &mut guard, "ASK_Q1_PRESERVE");
    let w3 = wait_status(&one, sid3, SessionStatus::WaitingApproval);
    let pub3: Uuid = w3["pending_question_publication_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(one.stop().success());
    // Plant a directory at `.credentials.json` so `session_login_present` sees it and
    // `remove_session_login` fails with EISDIR (preserving sid3 across startup).
    let sid3_sandbox = one.home.join("sandboxes").join(sid3.to_string());
    if !enforce_sandbox_available() {
        // #1635: bind sandbox_root in the stopped DB so startup login-cleanup preservation runs without nested Seatbelt.
        store
            .conn
            .execute(
                "UPDATE sessions SET sandbox_root = ?1 WHERE id = ?2",
                rusqlite::params![sid3_sandbox.to_string_lossy().as_ref(), sid3.to_string()],
            )
            .unwrap();
    }
    let creds_obstacle = sid3_sandbox.join(".rsi-tmp/claude-config/.credentials.json");
    fs::create_dir_all(&creds_obstacle).unwrap();
    one.spawn();
    // Blocker 1B: preserved WaitingApproval sessions MUST project pending_question=null and
    // pending_question_publication_id=null on both GetSession and ListSessions.
    let pres_get = raw_session(&one, sid3);
    assert!(pres_get["pending_question"].is_null(), "{pres_get}");
    assert!(
        pres_get["pending_question_publication_id"].is_null(),
        "{pres_get}"
    );
    let pres_list = one.client().call("ListSessions", Value::Null).unwrap();
    let pres_entry = pres_list
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == sid3.to_string())
        .unwrap();
    assert!(pres_entry["pending_question"].is_null(), "{pres_entry}");
    assert!(
        pres_entry["pending_question_publication_id"].is_null(),
        "{pres_entry}"
    );
    let pres_ans = reply(send(
        &one,
        "AnswerQuestion",
        json!({"session_id": sid3, "response_text": "Blocked", "publication_id": pub3}),
    ));
    assert_eq!(
        err_code(&pres_ans),
        Some("startup_recovery_preserved"),
        "{pres_ans}"
    );
    // Remove obstacle -> on-demand InterruptSession recovers preserved WaitingApproval and clears pending question!
    fs::remove_dir(&creds_obstacle).unwrap();
    let rec = reply(send(&one, "InterruptSession", json!({"session_id": sid3})));
    assert!(rec.get("error").is_none(), "{rec}");
    let rec_row = raw_session(&one, sid3);
    assert_eq!(rec_row["status"], "Interrupted");
    assert!(rec_row["pending_question"].is_null());
    assert!(rec_row["pending_question_publication_id"].is_null());
    assert!(one.stop().success());
}

#[test]
fn part13_parking_guards_lookup_errors_and_f22_stale_clearing() {
    let scratch = disk_scratch();
    let mut guard = StartsGuard::default();
    let mut one = instance(scratch.path(), "guards");
    guard.set_bin(&one.bin);
    let store = Store::open(&one.home.join("seed.db")).unwrap();

    // 1. Blank tool_use_id, missing init native ID, crash, provider error, and mismatched resume init NEVER park WaitingApproval and clear pending_question_json:
    for (prompt, expected_status) in [
        ("ASK_BLANK_ID", SessionStatus::Completed),
        ("ASK_NO_INIT", SessionStatus::Completed),
        ("ASK_Q1_CRASH", SessionStatus::Failed),
        ("ASK_Q1_PROVIDER_ERR", SessionStatus::Failed),
    ] {
        let sid = launch(&one, &mut guard, prompt);
        let row = wait_status(&one, sid, expected_status);
        assert!(row["pending_question"].is_null(), "{prompt}: {row}");
        assert!(
            row["pending_question_publication_id"].is_null(),
            "{prompt}: {row}"
        );
        assert!(
            store
                .get_session(sid)
                .unwrap()
                .unwrap()
                .pending_question
                .is_none(),
            "{prompt}: DB pending_question_json must be NULL"
        );
    }

    // Mismatched resume init native ID never parks WaitingApproval and clears pending_question_json:
    let sid_mis = launch(&one, &mut guard, "normal first turn");
    wait_status(&one, sid_mis, SessionStatus::Completed);
    let cont_mis = reply(send(
        &one,
        "ContinueSession",
        json!({"session_id": sid_mis, "query": "ASK_WRONG_RESUME_INIT"}),
    ));
    assert!(cont_mis.get("error").is_none(), "{cont_mis}");
    let mis_row = wait_status(&one, sid_mis, SessionStatus::Completed);
    assert!(mis_row["pending_question"].is_null(), "{mis_row}");
    assert!(
        store
            .get_session(sid_mis)
            .unwrap()
            .unwrap()
            .pending_question
            .is_none()
    );

    // Failed publication (step 2 event insert fails after step 1 reserve) clears unresolved pending_question_json atomically on Failed exit:
    store
        .conn
        .execute_batch(
            "CREATE TRIGGER fail_q_pub BEFORE INSERT ON conversation_events
             WHEN NEW.tool_name = 'AskUserQuestion'
             BEGIN SELECT RAISE(ABORT, 'inject_pub_fail'); END;",
        )
        .unwrap();
    let sid_pub_fail = launch(&one, &mut guard, "ASK_Q1");
    let pub_fail_row = wait_status(&one, sid_pub_fail, SessionStatus::Failed);
    store
        .conn
        .execute_batch("DROP TRIGGER fail_q_pub;")
        .unwrap();
    assert!(pub_fail_row["pending_question"].is_null(), "{pub_fail_row}");
    assert!(
        store
            .get_session(sid_pub_fail)
            .unwrap()
            .unwrap()
            .pending_question
            .is_none(),
        "failed publication must clear unresolved pending_question_json atomically"
    );

    // 2. publication_read_error_discards_wait & question_lookup_error:
    let sid_err = launch(&one, &mut guard, "ASK_Q1");
    let w_err = wait_status(&one, sid_err, SessionStatus::WaitingApproval);
    let pub_err: Uuid = w_err["pending_question_publication_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    store
        .conn
        .execute_batch("ALTER TABLE pending_question_publications RENAME TO pqp_hidden;")
        .unwrap();
    // GetSession and AnswerQuestion propagate SQL lookup errors fail-closed without discarding wait!
    let get_err = reply(send(&one, "GetSession", json!({"session_id": sid_err})));
    assert!(
        get_err.get("error").is_some(),
        "GetSession must propagate SQL error: {get_err}"
    );
    let ans_err = reply(send(
        &one,
        "AnswerQuestion",
        json!({"session_id": sid_err, "response_text": "Staging", "publication_id": pub_err}),
    ));
    assert!(
        ans_err.get("error").is_some(),
        "AnswerQuestion must propagate SQL error: {ans_err}"
    );
    assert_ne!(
        err_code(&ans_err),
        Some("question_not_published"),
        "{ans_err}"
    );
    store
        .conn
        .execute_batch("ALTER TABLE pqp_hidden RENAME TO pending_question_publications;")
        .unwrap();
    // Live wait is STILL intact!
    let restored = raw_session(&one, sid_err);
    assert_eq!(restored["status"], "WaitingApproval");
    assert_eq!(
        restored["pending_question_publication_id"],
        pub_err.to_string()
    );

    // Mid-turn SQL read error at turn exit preserves fail-closed instead of silently discarding wait:
    let sid_mid = launch(&one, &mut guard, "ASK_Q1_HOLD_RELEASE");
    wait("AskUserQuestion published mid-turn", || {
        store
            .pending_question_target(sid_mid)
            .ok()
            .flatten()
            .is_some()
    });
    store
        .conn
        .execute_batch("ALTER TABLE pending_question_publications RENAME TO pqp_hidden;")
        .unwrap();
    fs::write(sandbox(&one, sid_mid).join(".release"), b"").unwrap();
    wait("mid-turn lookup error preserves fail-closed", || {
        let h: Value = one.client().read("GetHealthStatus", Value::Null);
        h["startup_recovery_preserved_sessions"]
            .as_array()
            .is_some_and(|a| a.iter().any(|p| p["session_id"] == sid_mid.to_string()))
    });
    // Row was NOT silently settled to Completed with pending_question cleared!
    assert_ne!(
        store.get_session(sid_mid).unwrap().unwrap().status,
        SessionStatus::Completed
    );
    assert!(
        store
            .get_session(sid_mid)
            .unwrap()
            .unwrap()
            .pending_question
            .is_some()
    );
    store
        .conn
        .execute_batch("ALTER TABLE pqp_hidden RENAME TO pending_question_publications;")
        .unwrap();
    let rec_mid = reply(send(
        &one,
        "InterruptSession",
        json!({"session_id": sid_mid}),
    ));
    assert!(rec_mid.get("error").is_none(), "{rec_mid}");

    // 3. #9551 F22 (stale_unanswerable_question_cleared):
    // (a) Parked WaitingApproval + store.insert_event(Role::User) IMMEDIATELY clears durable
    // pending_question_json and transitions WaitingApproval -> Completed WITHOUT needing AnswerQuestion!
    let sid_f22_immediate = sid_err;
    let next_seq = events(&one, sid_f22_immediate)
        .last()
        .map_or(1, |e| e.sequence + 1);
    store
        .insert_event(&ConversationEvent {
            id: 0,
            session_id: sid_f22_immediate,
            sequence: next_seq,
            event_type: EventType::Message,
            role: Some(Role::User),
            content: "superseding user message".into(),
            tool_name: None,
            tool_input: None,
            created_at: chrono::Utc::now(),
            offload_id: None,
            tool_use_id: None,
            metadata: None,
        })
        .unwrap();
    let f22_imm_db = store.get_session(sid_f22_immediate).unwrap().unwrap();
    assert_eq!(f22_imm_db.status, SessionStatus::Completed);
    assert!(f22_imm_db.pending_question.is_none());
    assert_eq!(
        store.pending_question_target(sid_f22_immediate).unwrap(),
        None
    );
    let f22_imm_read = raw_session(&one, sid_f22_immediate);
    assert_eq!(f22_imm_read["status"], "Completed");
    assert!(f22_imm_read["pending_question"].is_null(), "{f22_imm_read}");
    assert!(
        f22_imm_read["pending_question_publication_id"].is_null(),
        "{f22_imm_read}"
    );

    // (b) Mid-turn Role::User event via persist_turn_event immediately clears durable pending_question_json
    // in SQLite EVEN WHILE THE TURN IS STILL Running!
    let sid_mid_user = launch(&one, &mut guard, "ASK_Q1_MIDTURN_USER");
    wait("mid-turn User event stored while Running", || {
        events(&one, sid_mid_user)
            .iter()
            .any(|e| e.role == Some(Role::User) && e.content.contains("superseding user mid-turn"))
    });
    let mid_user_db = store.get_session(sid_mid_user).unwrap().unwrap();
    assert_eq!(mid_user_db.status, SessionStatus::Running);
    assert!(
        mid_user_db.pending_question.is_none(),
        "durable pending_question_json must already be NULL mid-turn after Role::User"
    );
    assert_eq!(store.pending_question_target(sid_mid_user).unwrap(), None);
    fs::write(sandbox(&one, sid_mid_user).join(".release-mid-user"), b"").unwrap();
    let mid_user_done = wait_status(&one, sid_mid_user, SessionStatus::Completed);
    assert!(mid_user_done["pending_question"].is_null());

    // (c) Legacy/raw-SQL stranded row (bypassing insert_event) is hidden by GetSession and healed
    // atomically with visible notice by AnswerQuestion, and also healed on startup recovery.
    let sid_f22 = launch(&one, &mut guard, "ASK_Q1");
    let w_f22 = wait_status(&one, sid_f22, SessionStatus::WaitingApproval);
    let pub_f22: Uuid = w_f22["pending_question_publication_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let seq_raw = events(&one, sid_f22).last().map_or(1, |e| e.sequence + 1);
    store
        .conn
        .execute(
            "INSERT INTO conversation_events (session_id,sequence,event_type,role,content,created_at)
             VALUES (?1,?2,'Message','User','legacy raw user',?3)",
            rusqlite::params![sid_f22.to_string(), seq_raw, chrono::Utc::now().to_rfc3339()],
        )
        .unwrap();
    let f22_read = raw_session(&one, sid_f22);
    assert!(f22_read["pending_question"].is_null(), "{f22_read}");
    assert!(
        f22_read["pending_question_publication_id"].is_null(),
        "{f22_read}"
    );
    let f22_ans = reply(send(
        &one,
        "AnswerQuestion",
        json!({"session_id": sid_f22, "response_text": "Stale", "publication_id": pub_f22}),
    ));
    assert_eq!(
        err_code(&f22_ans),
        Some("question_not_published"),
        "{f22_ans}"
    );
    let f22_db = store.get_session(sid_f22).unwrap().unwrap();
    assert_eq!(f22_db.status, SessionStatus::Completed);
    assert!(f22_db.pending_question.is_none());
    assert!(events(&one, sid_f22).iter().any(|e| {
        e.event_type == EventType::System
            && e.content
                .contains("cleared stale unanswerable pending question")
    }));

    // Startup recovery ALSO clears any legacy stranded stale question atomically on reboot.
    let sid_boot_f22 = launch(&one, &mut guard, "ASK_Q1");
    wait_status(&one, sid_boot_f22, SessionStatus::WaitingApproval);
    let seq2 = events(&one, sid_boot_f22)
        .last()
        .map_or(1, |e| e.sequence + 1);
    store
        .conn
        .execute(
            "INSERT INTO conversation_events (session_id,sequence,event_type,role,content,created_at)
             VALUES (?1,?2,'Message','User','legacy raw before reboot',?3)",
            rusqlite::params![sid_boot_f22.to_string(), seq2, chrono::Utc::now().to_rfc3339()],
        )
        .unwrap();
    assert!(one.stop().success());
    one.spawn();
    let boot_cleared = store.get_session(sid_boot_f22).unwrap().unwrap();
    assert_eq!(boot_cleared.status, SessionStatus::Completed);
    assert!(boot_cleared.pending_question.is_none());
    assert!(one.stop().success());
}

#[cfg(target_os = "linux")]
fn write_lease(path: &Path) -> File {
    let f = File::options().write(true).open(path).unwrap();
    let fd = f.as_raw_fd();
    // SAFETY: fd remains open for the duration of the returned File.
    unsafe {
        assert_eq!(libc::fcntl(fd, libc::F_SETLEASE, libc::F_WRLCK), 0);
        assert_eq!(libc::fcntl(fd, libc::F_SETOWN, 0), 0);
    }
    f
}

#[cfg(target_os = "linux")]
fn wait_lease_break(f: &File) {
    wait("kernel lease break", || {
        // SAFETY: f owns an open descriptor.
        unsafe { libc::fcntl(f.as_raw_fd(), libc::F_GETLEASE) == libc::F_RDLCK }
    });
}

#[cfg(target_os = "linux")]
fn gate_free(one: &Instance) {
    one.client()
        .call(
            "UpdateDaemonConfig",
            json!({"field": "worker_fs_isolation", "value": "enforce"}),
        )
        .unwrap();
}

// #1635: relies on Linux-only fcntl(F_SETLEASE) on .git/config to pause Sandboxes::open between validated() and T.
#[cfg(target_os = "linux")]
#[test]
fn part13_pre_admission_interrupt_clears_parked_wait() {
    for immediate in [false, true] {
        let scratch = disk_scratch();
        let mut guard = StartsGuard::default();
        let mut one = instance(
            scratch.path(),
            if immediate { "preint-now" } else { "preint" },
        );
        guard.set_bin(&one.bin);
        let store = Store::open(&one.home.join("seed.db")).unwrap();

        let sid = launch(&one, &mut guard, "ASK_Q1");
        let w = wait_status(&one, sid, SessionStatus::WaitingApproval);
        let pub1: Uuid = w["pending_question_publication_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(starts(&one, sid), 1);

        // Hold workspace open outside G so AnswerQuestion pauses AFTER validated() and BEFORE T.
        let open = write_lease(&one.work.join(".git/config"));
        let ans = send(
            &one,
            "AnswerQuestion",
            json!({
                "session_id": sid,
                "response_text": "Staging",
                "publication_id": pub1,
            }),
        );
        wait_lease_break(&open);

        // Fire InterruptSession / InterruptSessionNow while AnswerQuestion is pre-admission.
        let int = if immediate {
            send(
                &one,
                "InterruptSessionNow",
                json!({"session_id": sid, "confirmation": "INTERRUPT NOW"}),
            )
        } else {
            send(&one, "InterruptSession", json!({"session_id": sid}))
        };
        // Wait until Interrupt has acquired G, recorded pause, cancelled slot, and released G.
        wait("interrupt recorded pause before slot settlement", || {
            store.get_operator_pause(sid).unwrap() == OperatorPause::Hard
        });
        gate_free(&one);

        // Release workspace open -> AnswerQuestion exits PreSpawn(model_invocation_cancelled) before T,
        // and Interrupt MUST clear the parked WaitingApproval wait atomically before returning Ok!
        drop(open);
        let ans_reply = reply(ans);
        assert_eq!(
            err_code(&ans_reply),
            Some("model_invocation_cancelled"),
            "immediate={immediate}: {ans_reply}"
        );
        let int_reply = reply(int);
        assert!(
            int_reply.get("error").is_none(),
            "immediate={immediate}: {int_reply}"
        );

        let db_row = store.get_session(sid).unwrap().unwrap();
        assert_eq!(db_row.status, SessionStatus::Interrupted);
        assert!(db_row.pending_question.is_none());
        assert_eq!(store.pending_question_target(sid).unwrap(), None);
        assert_eq!(store.get_operator_pause(sid).unwrap(), OperatorPause::Hard);
        assert_eq!(starts(&one, sid), 1);

        let get_row = raw_session(&one, sid);
        assert_eq!(get_row["status"], "Interrupted");
        assert!(get_row["pending_question"].is_null());
        assert!(get_row["pending_question_publication_id"].is_null());
        assert!(one.stop().success());
    }
}

#[test]
fn part13_escalated_completed_answer_keeps_mail_hold() {
    let scratch = disk_scratch();
    let mut guard = StartsGuard::default();
    let mut one = instance(scratch.path(), "escalate-hold");
    guard.set_bin(&one.bin);
    let store = Store::open(&one.home.join("seed.db")).unwrap();

    let sid = launch(&one, &mut guard, "ASK_Q1");
    let w = wait_status(&one, sid, SessionStatus::WaitingApproval);
    let pub1: Uuid = w["pending_question_publication_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // Answer with ANSWER_ESCALATE_COMPLETED: emits Success result, closes stdout/stderr, then
    // ignores SIGINT/SIGTERM so settle_provider_process escalates after EXIT_GRACE (30s) and
    // terminal_decision settles Completed (daemon_ended_provider_after_success) with clean == false.
    let ans = reply(send(
        &one,
        "AnswerQuestion",
        json!({
            "session_id": sid,
            "response_text": "ANSWER_ESCALATE_COMPLETED",
            "publication_id": pub1,
        }),
    ));
    assert_eq!(ans["result"]["delivery"], "uncertain", "{ans}");
    assert_eq!(ans["result"]["replayed"], false, "{ans}");

    // Queue operator mail while the answer turn runs.
    let qm = reply(send(
        &one,
        "QueueOperatorMessage",
        json!({
            "session_id": sid,
            "content": "mail held past escalated answer",
            "idempotency_key": "mail-after-escalate",
        }),
    ));
    assert!(qm.get("error").is_none(), "{qm}");
    let msg_id: Uuid = serde_json::from_value(qm["result"]["id"].clone()).unwrap();

    // Wait up to 45s for EXIT_GRACE (30s) + escalate_kill -> Completed.
    let end = Instant::now() + Duration::from_secs(45);
    while Instant::now() < end {
        if store.get_session(sid).unwrap().unwrap().status == SessionStatus::Completed {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(
        store.get_session(sid).unwrap().unwrap().status,
        SessionStatus::Completed
    );
    std::thread::sleep(Duration::from_millis(600));
    // Unclean/escalated settlement MUST keep answer_hold active so queued mail is NOT dispatched!
    assert_eq!(store.get_operator_pause(sid).unwrap(), OperatorPause::Hard);
    assert_eq!(starts(&one, sid), 2);
    let msg_state: String = store
        .conn
        .query_row(
            "SELECT state FROM operator_messages WHERE id=?1",
            [msg_id.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(msg_state, "queued");

    // Explicit ContinueSession clears the hold and lets queued mail dispatch cleanly.
    let cont = reply(send(
        &one,
        "ContinueSession",
        json!({"session_id": sid, "query": "explicit resume"}),
    ));
    assert!(cont.get("error").is_none(), "{cont}");
    wait("queued mail delivered after explicit resume", || {
        store
            .conn
            .query_row(
                "SELECT state FROM operator_messages WHERE id=?1",
                [msg_id.to_string()],
                |r| r.get::<_, String>(0),
            )
            .unwrap()
            == "delivered"
    });
    assert_eq!(starts(&one, sid), 4);
    assert!(one.stop().success());
}
