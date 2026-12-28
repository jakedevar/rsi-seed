//! #9522 outcomes 1 to 7 and #9520 review warnings 1 to 3, driving the built
//! `seedd` binary over its socket and reading every answer into the terminal's
//! wire types (`crates/rsi-tui-base/src/client.rs` at `54767c1d6148`).

mod support;

#[cfg(target_os = "linux")]
use std::io::Write;
#[cfg(target_os = "linux")]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rsi_common::model_control::ModelControlStatusReport;
use rsi_common::rpc::{ConversationBatchResponse, INVALID_PARAMS};
use rsi_common::types::{
    ConversationEvent, EventType, Role, Session, SessionProvider, SessionStatus, UsageStats,
};
use serde_json::{Value, json};
use support::{Client, Instance, disk_scratch, repository, scratch};
#[cfg(target_os = "linux")]
use support::{FAKE_CLAUDE, old_harness_env};
use uuid::Uuid;

/// Exact terminal wire type (`crates/rsi-tui-base/src/client.rs:47-65`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
struct OperatorMessageRebindView {
    from_session_id: Uuid,
    to_session_id: Uuid,
    reason: String,
    at: String,
}

/// Exact terminal wire type (`crates/rsi-tui-base/src/client.rs:47-65`) read by
/// `QueueOperatorMessage` (:2393), `ListOperatorMessages` (:2443),
/// `EditOperatorMessage` (:2456) and `WithdrawOperatorMessage` (:2470).
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[allow(dead_code)]
struct OperatorMessageView {
    id: Uuid,
    session_id: Uuid,
    content: String,
    state: String,
    created_at: String,
    updated_at: String,
    delivered_at: Option<String>,
    #[serde(default)]
    undeliverable_reason: Option<String>,
    #[serde(default)]
    hold_reason: Option<String>,
    #[serde(default)]
    hold_since: Option<String>,
    #[serde(default)]
    original_session_id: Option<Uuid>,
    #[serde(default)]
    rebinds: Vec<OperatorMessageRebindView>,
}

const BEDROCK_OPUS: &str = "us.anthropic.claude-opus-5-5-v1:0";

fn launch_params_with_model(query: &str, working_dir: &Path, model: &str) -> Value {
    json!({
        "query": query,
        "title": null,
        "working_dir": working_dir,
        "provider": SessionProvider::Claude,
        "model": model,
        "system_prompt": null,
        "session_kind": null,
        "project_id": null,
        "max_retries": null,
        "effort": null,
        "parent_id": null,
        "sandbox": null,
        "tags": ["seed-lifecycle"],
        "workflow_id": null,
        "workflow_id_override": null,
    })
}

fn launch(client: &mut Client, query: &str, working_dir: &Path) -> Uuid {
    launch_with_model(client, query, working_dir, "fake-model")
}

fn launch_with_model(client: &mut Client, query: &str, working_dir: &Path, model: &str) -> Uuid {
    #[derive(serde::Deserialize)]
    struct LaunchSessionResult {
        session_id: Uuid,
    }
    client
        .read::<LaunchSessionResult>(
            "LaunchSession",
            launch_params_with_model(query, working_dir, model),
        )
        .session_id
}

fn run_unfenced(client: &mut Client) {
    client
        .call(
            "UpdateDaemonConfig",
            json!({ "field": "worker_fs_isolation", "value": "off" }),
        )
        .expect("worker_fs_isolation off");
}

fn session(client: &mut Client, session_id: Uuid) -> Session {
    client.read("GetSession", json!({ "session_id": session_id }))
}

fn poll(client: &mut Client, session_id: Uuid, since: Option<i32>) -> Vec<ConversationEvent> {
    let batch: ConversationBatchResponse = client.read(
        "GetConversationsSince",
        json!({ "requests": [{ "session_id": session_id, "since_sequence": since }] }),
    );
    batch
        .conversations
        .into_iter()
        .next()
        .expect("entry")
        .events
}

fn wait_for<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(found) = probe() {
            return found;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_for_status(client: &mut Client, session_id: Uuid, status: SessionStatus) -> Session {
    wait_for(&format!("{session_id} to be {status:?}"), || {
        let session = session(client, session_id);
        (session.status == status).then_some(session)
    })
}

fn read_file(dir: &Path, name: &str) -> String {
    std::fs::read_to_string(dir.join(name)).unwrap_or_else(|error| panic!("{name}: {error}"))
}

fn provider_calls(bin: &Path) -> u32 {
    std::fs::read_to_string(bin.join("calls"))
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0)
}

#[cfg(target_os = "linux")]
fn process_alive(pid_str: &str) -> bool {
    let pid = pid_str.trim();
    if pid.is_empty() {
        return false;
    }
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    !stat
        .rfind(')')
        .and_then(|idx| stat[idx + 1..].split_whitespace().next())
        .is_some_and(|state| matches!(state, "Z" | "X"))
}

// #1623: macOS has no /proc; probe process liveness with kill(pid, 0).
#[cfg(not(target_os = "linux"))]
fn process_alive(pid_str: &str) -> bool {
    let Ok(pid) = pid_str.trim().parse::<nix::libc::pid_t>() else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 checks process existence without delivering a signal.
    let alive = unsafe { nix::libc::kill(pid, 0) == 0 };
    alive || std::io::Error::last_os_error().raw_os_error() == Some(nix::libc::EPERM)
}

fn messages(events: &[ConversationEvent], role: Role) -> Vec<&str> {
    events
        .iter()
        .filter(|event| event.event_type == EventType::Message && event.role == Some(role))
        .map(|event| event.content.as_str())
        .collect()
}

/// Outcome 1: `QueueOperatorMessage` (to running and idle sessions),
/// `ListOperatorMessages`, `EditOperatorMessage`, `WithdrawOperatorMessage`,
/// idempotent replay, and delivery-once across daemon restart.
#[test]
fn operator_messages_queue_edit_withdraw_deliver_idle_and_across_restart() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "opmsg");
    let mut client = one.client();
    run_unfenced(&mut client);

    // 1. Queue while turn 1 runs, test replay/conflict/list/edit/withdraw.
    let session_id = launch(&mut client, "FAKE_CLAUDE_HOLD turn 1", &one.work);
    wait_for("turn 1 running", || {
        (poll(&mut client, session_id, None).len() >= 3).then_some(())
    });

    // client.rs:2393
    let m1: OperatorMessageView = client.read(
        "QueueOperatorMessage",
        json!({
            "session_id": session_id,
            "content": "first queued",
            "idempotency_key": "k-op-1",
        }),
    );
    assert_eq!(m1.session_id, session_id);
    assert_eq!(m1.state, "queued");
    assert_eq!(m1.content, "first queued");
    assert!(m1.delivered_at.is_none());

    // Exact replay returns the same message id.
    let m1_replay: OperatorMessageView = client.read(
        "QueueOperatorMessage",
        json!({
            "session_id": session_id,
            "content": "first queued",
            "idempotency_key": "k-op-1",
        }),
    );
    assert_eq!(m1_replay.id, m1.id);

    // Same key with different content is refused.
    let conflict = client
        .call(
            "QueueOperatorMessage",
            json!({
                "session_id": session_id,
                "content": "different body",
                "idempotency_key": "k-op-1",
            }),
        )
        .expect_err("reused key with different content");
    assert_eq!(conflict.code, INVALID_PARAMS);

    let m2: OperatorMessageView = client.read(
        "QueueOperatorMessage",
        json!({
            "session_id": session_id,
            "content": "to withdraw",
            "idempotency_key": "k-op-2",
        }),
    );

    // client.rs:2443
    let listed: Vec<OperatorMessageView> =
        client.read("ListOperatorMessages", json!({ "session_id": session_id }));
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].id, m1.id);
    assert_eq!(listed[1].id, m2.id);

    // client.rs:2456
    let m1_edited: OperatorMessageView = client.read(
        "EditOperatorMessage",
        json!({ "message_id": m1.id, "content": "edited first queued" }),
    );
    assert_eq!(m1_edited.id, m1.id);
    assert_eq!(m1_edited.content, "edited first queued");
    assert_eq!(m1_edited.state, "queued");

    // client.rs:2470
    let m2_withdrawn: OperatorMessageView =
        client.read("WithdrawOperatorMessage", json!({ "message_id": m2.id }));
    assert_eq!(m2_withdrawn.id, m2.id);
    assert_eq!(m2_withdrawn.state, "withdrawn");
    assert!(
        client
            .call(
                "EditOperatorMessage",
                json!({ "message_id": m2.id, "content": "too late" }),
            )
            .is_err(),
        "withdrawn message cannot be edited"
    );

    // Release turn 1: m1 becomes turn 2 automatically; m2 is never sent.
    std::fs::write(one.bin.join("release"), b"").expect("release");
    wait_for("m1 delivered and turn 2 settled", || {
        let msgs: Vec<OperatorMessageView> =
            client.read("ListOperatorMessages", json!({ "session_id": session_id }));
        let delivered = msgs
            .iter()
            .find(|m| m.id == m1.id)
            .is_some_and(|m| m.state == "delivered" && m.delivered_at.is_some());
        (delivered && session(&mut client, session_id).status == SessionStatus::Completed)
            .then_some(())
    });
    assert_eq!(provider_calls(&one.bin), 2);
    let transcript: Vec<ConversationEvent> =
        client.read("GetConversation", json!({ "session_id": session_id }));
    assert_eq!(messages(&transcript, Role::User), ["edited first queued"]);
    assert!(
        messages(&transcript, Role::Assistant)
            .iter()
            .any(|text| text.contains("done (call 2):") && text.contains("edited first queued")),
        "{transcript:?}"
    );

    // 2. Sent to an IDLE session: starts turn 3 immediately.
    let m3: OperatorMessageView = client.read(
        "QueueOperatorMessage",
        json!({
            "session_id": session_id,
            "content": "idle follow-up",
            "idempotency_key": "k-op-3",
        }),
    );
    assert_eq!(m3.state, "queued");
    wait_for("idle message m3 delivered and turn 3 settled", || {
        let msgs: Vec<OperatorMessageView> =
            client.read("ListOperatorMessages", json!({ "session_id": session_id }));
        let delivered = msgs
            .iter()
            .find(|m| m.id == m3.id)
            .is_some_and(|m| m.state == "delivered");
        (delivered && session(&mut client, session_id).status == SessionStatus::Completed)
            .then_some(())
    });
    assert_eq!(provider_calls(&one.bin), 3);

    // 3. Queued message survives clean daemon stop and is delivered ONCE across restarts.
    std::fs::remove_file(one.bin.join("release")).expect("re-arm hold");
    client
        .call(
            "ContinueSession",
            json!({ "session_id": session_id, "query": "FAKE_CLAUDE_HOLD turn 4" }),
        )
        .expect("continue turn 4");
    wait_for("turn 4 running", || {
        (provider_calls(&one.bin) == 4
            && session(&mut client, session_id).status == SessionStatus::Running)
            .then_some(())
    });
    let m4: OperatorMessageView = client.read(
        "QueueOperatorMessage",
        json!({
            "session_id": session_id,
            "content": "deliver after restart",
            "idempotency_key": "k-op-4",
        }),
    );
    assert_eq!(m4.state, "queued");
    drop(client);
    assert!(one.stop().success());

    // Restart with release armed: m4 must be delivered once as turn 5.
    std::fs::write(one.bin.join("release"), b"").expect("release");
    one.spawn();
    let mut client = one.client();
    wait_for("m4 delivered after restart", || {
        let msgs: Vec<OperatorMessageView> =
            client.read("ListOperatorMessages", json!({ "session_id": session_id }));
        let delivered = msgs
            .iter()
            .find(|m| m.id == m4.id)
            .is_some_and(|m| m.state == "delivered");
        (delivered && session(&mut client, session_id).status == SessionStatus::Completed)
            .then_some(())
    });
    assert_eq!(provider_calls(&one.bin), 5);

    // Restart a second time: m4 must NOT be delivered twice.
    drop(client);
    assert!(one.stop().success());
    one.spawn();
    let mut client = one.client();
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(
        session(&mut client, session_id).status,
        SessionStatus::Completed
    );
    let msgs: Vec<OperatorMessageView> =
        client.read("ListOperatorMessages", json!({ "session_id": session_id }));
    assert_eq!(
        msgs.iter()
            .find(|m| m.id == m4.id)
            .map(|m| m.state.as_str()),
        Some("delivered")
    );
    assert_eq!(
        provider_calls(&one.bin),
        5,
        "a delivered operator message ran a second time after restart"
    );
    assert!(one.stop().success());
}

/// Outcome 2: `InterruptSession` (graceful SIGINT + escalation to SIGKILL when
/// SIGINT is trapped) and `InterruptSessionNow` (confirmation check + immediate
/// kill), keeping queued messages neither lost nor delivered into the
/// interrupted turn.
#[test]
fn interrupt_session_and_interrupt_now_stop_provider_and_preserve_queued_message() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "interrupt");
    let mut client = one.client();
    run_unfenced(&mut client);

    // --- InterruptSession with a provider that traps SIGINT -> must escalate to SIGKILL ---
    let session_id = launch(
        &mut client,
        "FAKE_CLAUDE_TRAP_INT FAKE_CLAUDE_HOLD trapped",
        &one.work,
    );
    wait_for("turn 1 running", || {
        (poll(&mut client, session_id, None).len() >= 3).then_some(())
    });
    let pid1 = read_file(&one.bin, "pid-1.txt");
    assert!(process_alive(&pid1), "stand-in 1 must be alive");

    // Queue a message while the turn runs.
    let queued: OperatorMessageView = client.read(
        "QueueOperatorMessage",
        json!({
            "session_id": session_id,
            "content": "keep me safe across interrupt",
            "idempotency_key": "k-int-1",
        }),
    );
    assert_eq!(queued.state, "queued");

    // Refuses pause_level = "none".
    let bad_pause = client
        .call(
            "InterruptSession",
            json!({ "session_id": session_id, "pause_level": "none" }),
        )
        .expect_err("none pause level refused");
    assert_eq!(bad_pause.code, INVALID_PARAMS);

    // client.rs:1999: InterruptSession stops the turn and settles it Interrupted.
    let reply = client
        .call(
            "InterruptSession",
            json!({ "session_id": session_id, "pause_level": "soft" }),
        )
        .expect("InterruptSession succeeds");
    assert_eq!(reply, Value::Null);
    assert!(
        !process_alive(&pid1),
        "provider pid {pid1} stayed alive after InterruptSession settled the row"
    );
    let settled = session(&mut client, session_id);
    assert_eq!(settled.status, SessionStatus::Interrupted, "{settled:?}");
    assert_eq!(settled.stop_reason.as_deref(), Some("operator_interrupted"));
    // Give the dispatcher a moment: the queued message MUST remain queued
    // (neither lost nor delivered into the interrupted turn or auto-dispatched).
    std::thread::sleep(Duration::from_millis(350));
    assert_eq!(provider_calls(&one.bin), 1);
    let listed: Vec<OperatorMessageView> =
        client.read("ListOperatorMessages", json!({ "session_id": session_id }));
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, queued.id);
    assert_eq!(listed[0].state, "queued");
    // Still editable because it was not lost or dispatched.
    let edited: OperatorMessageView = client.read(
        "EditOperatorMessage",
        json!({ "message_id": queued.id, "content": "edited after interrupt" }),
    );
    assert_eq!(edited.content, "edited after interrupt");

    // Interrupting an already-settled session is refused cleanly.
    let already_settled = client
        .call(
            "InterruptSession",
            json!({ "session_id": session_id, "pause_level": "hard" }),
        )
        .expect_err("already settled");
    assert_eq!(already_settled.code, INVALID_PARAMS);
    assert_eq!(
        already_settled.data.expect("data")["code"],
        "session_not_running"
    );

    // Explicit ContinueSession clears the operator pause; when turn 2 settles,
    // the preserved queued message becomes turn 3.
    std::fs::write(one.bin.join("release"), b"").expect("release");
    client
        .call(
            "ContinueSession",
            json!({ "session_id": session_id, "query": "resume after interrupt" }),
        )
        .expect("continue clears pause");
    wait_for("queued message delivered after explicit continue", || {
        let msgs: Vec<OperatorMessageView> =
            client.read("ListOperatorMessages", json!({ "session_id": session_id }));
        let delivered = msgs
            .iter()
            .find(|m| m.id == queued.id)
            .is_some_and(|m| m.state == "delivered");
        (delivered && session(&mut client, session_id).status == SessionStatus::Completed)
            .then_some(())
    });
    assert_eq!(provider_calls(&one.bin), 3);

    // --- InterruptSessionNow (client.rs:2483) ---
    std::fs::remove_file(one.bin.join("release")).expect("re-arm hold");
    client
        .call(
            "ContinueSession",
            json!({ "session_id": session_id, "query": "FAKE_CLAUDE_TRAP_INT FAKE_CLAUDE_HOLD now" }),
        )
        .expect("start turn 4");
    wait_for("turn 4 running", || {
        (provider_calls(&one.bin) == 4
            && session(&mut client, session_id).status == SessionStatus::Running)
            .then_some(())
    });
    let pid4 = read_file(&one.bin, "pid-4.txt");
    assert!(process_alive(&pid4));

    // Wrong confirmation refused.
    let wrong = client
        .call(
            "InterruptSessionNow",
            json!({ "session_id": session_id, "confirmation": "wrong" }),
        )
        .expect_err("wrong confirmation");
    assert_eq!(wrong.code, INVALID_PARAMS);
    assert!(
        process_alive(&pid4),
        "refused interrupt must not kill provider"
    );

    // Exact confirmation kills immediately (skipping SIGINT grace).
    let started = Instant::now();
    let now_reply = client
        .call(
            "InterruptSessionNow",
            json!({ "session_id": session_id, "confirmation": "INTERRUPT NOW" }),
        )
        .expect("InterruptSessionNow succeeds");
    assert_eq!(now_reply, json!({ "cancelled": true }));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "InterruptSessionNow should not wait out graceful SIGINT window"
    );
    assert!(
        !process_alive(&pid4),
        "provider pid {pid4} stayed alive after InterruptSessionNow"
    );
    let settled = session(&mut client, session_id);
    assert_eq!(settled.status, SessionStatus::Interrupted);
    assert_eq!(settled.stop_reason.as_deref(), Some("operator_interrupted"));
    assert!(one.stop().success());
}

/// Outcome 3 & #9522 W4:
/// - Defaults: `stall_timeout_running_secs = 1800`, `turn_max_duration_secs = 0`
///   (no whole-turn limit unless the operator sets one);
/// - Live `UpdateDaemonConfig` changes bounds without restart and persists across restart;
/// - Idle bound is suspended while a tool call (`ToolUse` -> `ToolResult`) is in flight;
/// - Idle and wall bounds interrupt gracefully with `SIGINT` first (before `SIGKILL`
///   escalation) so the provider can flush its session file;
/// - Stream activity (`content_block_delta`) resets the idle bound while an optional
///   whole-turn wall bound still cuts an endlessly chattering turn.
#[test]
fn turn_bounds_cut_hanging_turn_and_allow_active_stream_until_wall_bound() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "bounds");
    let mut client = one.client();
    run_unfenced(&mut client);

    // 0. Check defaults: idle 1800s, tool-in-flight bound 0 (off), whole-turn wall bound 0 (off).
    let cfg = client
        .call("GetDaemonConfig", Value::Null)
        .expect("get config");
    assert_eq!(cfg["stall_timeout_running_secs"], 1800);
    assert_eq!(cfg["tool_in_flight_timeout_secs"], 0);
    assert_eq!(cfg["turn_max_duration_secs"], 0);

    // Change idle bound to 2s LIVE via UpdateDaemonConfig (no restart!).
    client
        .call(
            "UpdateDaemonConfig",
            json!({ "field": "stall_timeout_running_secs", "value": 2 }),
        )
        .expect("set live idle bound");

    // 1. Long-running tool in flight (`ToolUse` without `ToolResult`) must NOT
    //    be cut by the 2s idle bound.
    let tool_id = launch(&mut client, "FAKE_CLAUDE_TOOL_HOLD long build", &one.work);
    wait_for("tool_use observed", || {
        let events = poll(&mut client, tool_id, None);
        events
            .iter()
            .any(|e| e.event_type == EventType::ToolUse)
            .then_some(())
    });
    let tool_pid = read_file(&one.bin, "pid-1.txt");
    std::thread::sleep(Duration::from_millis(2800));
    assert_eq!(
        session(&mut client, tool_id).status,
        SessionStatus::Running,
        "a turn with a tool in flight must not be cut by the 2s idle bound"
    );
    assert!(process_alive(&tool_pid));
    std::fs::write(one.bin.join("release_tool"), b"").expect("release tool");
    wait_for_status(&mut client, tool_id, SessionStatus::Completed);
    std::fs::remove_file(one.bin.join("release_tool")).expect("re-arm release_tool");

    // 1b. #9522 review 2 miscount fix: an unnamed ToolUse followed by a
    //     ToolResult with an untracked non-empty id must NOT decrement the
    //     unnamed counter or re-arm the 2s idle bound while the tool runs.
    let untracked_tool_id = launch(
        &mut client,
        "FAKE_CLAUDE_TOOL_UNTRACKED_RESULT unnamed tool with stray result",
        &one.work,
    );
    wait_for("unnamed tool_use + untracked tool_result observed", || {
        let events = poll(&mut client, untracked_tool_id, None);
        events
            .iter()
            .any(|e| e.event_type == EventType::ToolResult)
            .then_some(())
    });
    let untracked_pid = read_file(&one.bin, "pid-2.txt");
    std::thread::sleep(Duration::from_millis(2800));
    assert_eq!(
        session(&mut client, untracked_tool_id).status,
        SessionStatus::Running,
        "an untracked ToolResult id must not re-arm the idle bound while an unnamed tool runs"
    );
    assert!(process_alive(&untracked_pid));
    std::fs::write(one.bin.join("release_tool"), b"").expect("release unnamed tool");
    wait_for_status(&mut client, untracked_tool_id, SessionStatus::Completed);
    std::fs::remove_file(one.bin.join("release_tool")).expect("re-arm release_tool");

    // 1c. #9522 review 2: opt-in live `tool_in_flight_timeout_secs` cuts a hung
    //     tool gracefully (SIGINT -> SIGKILL) and persists; resetting to 0 turns it off.
    client
        .call(
            "UpdateDaemonConfig",
            json!({ "field": "tool_in_flight_timeout_secs", "value": 2 }),
        )
        .expect("set live tool-in-flight bound");
    let hung_tool = launch(
        &mut client,
        "FAKE_CLAUDE_TOOL_HOLD FAKE_CLAUDE_LOG_INT_STUBBORN hung tool",
        &one.work,
    );
    wait_for("hung tool running", || {
        let events = poll(&mut client, hung_tool, None);
        events
            .iter()
            .any(|e| e.event_type == EventType::ToolUse)
            .then_some(())
    });
    let hung_tool_pid = read_file(&one.bin, "pid-3.txt");
    let settled_tool = wait_for_status(&mut client, hung_tool, SessionStatus::Failed);
    assert_eq!(
        settled_tool.stop_reason.as_deref(),
        Some("turn_tool_in_flight_timeout")
    );
    assert!(!process_alive(&hung_tool_pid));
    assert_eq!(
        read_file(&one.bin, "sigint-seen-3.txt"),
        "sigint",
        "tool-in-flight bound must send SIGINT before SIGKILL"
    );
    let tool_events = poll(&mut client, hung_tool, None);
    assert!(
        tool_events.iter().any(
            |e| e.event_type == EventType::System && e.content.contains("tool-in-flight bound")
        ),
        "{tool_events:?}"
    );
    // Persist non-zero value across restart check below, then test idle/wall bounds.
    client
        .call(
            "UpdateDaemonConfig",
            json!({ "field": "tool_in_flight_timeout_secs", "value": 0 }),
        )
        .expect("reset tool-in-flight bound to 0");

    // 2a. Silent hanging stand-in cut by the 2s stream idle bound receives
    //     SIGINT first (and exits cleanly without needing SIGKILL).
    let hung_graceful = launch(
        &mut client,
        "FAKE_CLAUDE_HOLD FAKE_CLAUDE_LOG_INT silent hang",
        &one.work,
    );
    wait_for("hung graceful running", || {
        (poll(&mut client, hung_graceful, None).len() >= 3).then_some(())
    });
    let hung_pid_4 = read_file(&one.bin, "pid-4.txt");
    let settled = wait_for_status(&mut client, hung_graceful, SessionStatus::Failed);
    assert_eq!(settled.stop_reason.as_deref(), Some("turn_idle_timeout"));
    assert!(!process_alive(&hung_pid_4));
    assert_eq!(
        read_file(&one.bin, "sigint-seen-4.txt"),
        "sigint",
        "idle bound must send SIGINT before SIGKILL"
    );
    let events = poll(&mut client, hung_graceful, None);
    assert!(
        events
            .iter()
            .any(|e| e.event_type == EventType::System && e.content.contains("stream idle bound")),
        "{events:?}"
    );

    // 2b. Stubborn silent stand-in that traps SIGINT still sees SIGINT first
    //     and is then escalated to SIGKILL.
    let hung_stubborn = launch(
        &mut client,
        "FAKE_CLAUDE_HOLD FAKE_CLAUDE_LOG_INT_STUBBORN stubborn hang",
        &one.work,
    );
    wait_for("hung stubborn running", || {
        (poll(&mut client, hung_stubborn, None).len() >= 3).then_some(())
    });
    let hung_pid_5 = read_file(&one.bin, "pid-5.txt");
    let settled = wait_for_status(&mut client, hung_stubborn, SessionStatus::Failed);
    assert_eq!(settled.stop_reason.as_deref(), Some("turn_idle_timeout"));
    assert!(
        !process_alive(&hung_pid_5),
        "stubborn hanging provider pid {hung_pid_5} stayed alive after idle escalation"
    );
    assert_eq!(
        read_file(&one.bin, "sigint-seen-5.txt"),
        "sigint",
        "idle bound must send SIGINT before escalating to SIGKILL"
    );

    // 3. Set optional whole-turn bound = 5s and tool-in-flight bound = 120s live
    //    via UpdateDaemonConfig and verify persisted settings survive restart
    //    (not overwritten by Config::from_env!).
    client
        .call(
            "UpdateDaemonConfig",
            json!({ "updates": [
                { "field": "turn_max_duration_secs", "value": 5 },
                { "field": "tool_in_flight_timeout_secs", "value": 120 },
            ] }),
        )
        .expect("set live wall and tool-in-flight bounds");
    drop(client);
    assert!(one.stop().success());
    one.spawn();
    let mut client = one.client();
    let cfg_restarted = client
        .call("GetDaemonConfig", Value::Null)
        .expect("get config after restart");
    assert_eq!(cfg_restarted["stall_timeout_running_secs"], 2);
    assert_eq!(cfg_restarted["tool_in_flight_timeout_secs"], 120);
    assert_eq!(cfg_restarted["turn_max_duration_secs"], 5);

    // Actively streaming stand-in (`content_block_delta` every 0.35s) stays
    // alive past the 2s idle bound and is cut at 5s by the persisted wall bound,
    // receiving SIGINT before escalation.
    let active_id = launch(
        &mut client,
        "FAKE_CLAUDE_CHATTER FAKE_CLAUDE_LOG_INT_STUBBORN chatter",
        &one.work,
    );
    wait_for("chattering turn running", || {
        (poll(&mut client, active_id, None).len() >= 3).then_some(())
    });
    let active_pid = read_file(&one.bin, "pid-6.txt");
    std::thread::sleep(Duration::from_millis(2800));
    assert_eq!(
        session(&mut client, active_id).status,
        SessionStatus::Running,
        "an actively streaming turn was falsely cut by the 2s idle bound"
    );
    assert!(process_alive(&active_pid));

    let settled = wait_for_status(&mut client, active_id, SessionStatus::Failed);
    assert_eq!(settled.stop_reason.as_deref(), Some("turn_wall_timeout"));
    assert!(
        !process_alive(&active_pid),
        "chattering provider pid {active_pid} stayed alive after wall timeout"
    );
    assert_eq!(
        read_file(&one.bin, "sigint-seen-6.txt"),
        "sigint",
        "wall bound must send SIGINT before escalating to SIGKILL"
    );
    let events = poll(&mut client, active_id, None);
    assert!(
        events
            .iter()
            .any(|e| e.event_type == EventType::System && e.content.contains("whole-turn bound")),
        "{events:?}"
    );
    assert!(one.stop().success());
}

/// Outcome 4 + #9520 review warnings (1) and (3):
/// - Mid-turn event store error explicitly stops the provider before Failed;
/// - `start_continued_turn` post-spawn error stops the spawned provider,
///   restores session status, closes invocation, and retains the used key (#9545);
/// - `serve()` aborting an in-flight `ContinueSession` after `STOP_GRACE`
///   kills the spawned provider via `ProcessTerminateGuard` (warning 3).
#[test]
fn event_store_error_stops_provider_and_closes_post_spawn_error_and_abort_windows() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "errors");
    let mut client = one.client();
    run_unfenced(&mut client);
    let db_path = one.home.join("seed.db");

    // --- Outcome 4: mid-turn event store failure kills provider BEFORE Failed ---
    let mid_id = launch(
        &mut client,
        "FAKE_CLAUDE_TWO_STAGE mid-turn fail",
        &one.work,
    );
    wait_for("two-stage turn reached first hold", || {
        (poll(&mut client, mid_id, None).len() >= 3).then_some(())
    });
    let pid1 = read_file(&one.bin, "pid-1.txt");
    assert!(process_alive(&pid1));

    {
        let conn = rusqlite::Connection::open(&db_path).expect("open seed.db");
        conn.execute_batch(
            "CREATE TRIGGER test_abort_event_insert BEFORE INSERT ON conversation_events
             BEGIN SELECT RAISE(ABORT, 'injected_event_store_failure'); END;",
        )
        .expect("create trigger");
    }
    // Release stage 1 so stand-in emits one more assistant message and then holds forever on stage 2.
    std::fs::write(one.bin.join("release1"), b"").expect("release1");
    let failed = wait_for_status(&mut client, mid_id, SessionStatus::Failed);
    assert!(
        failed
            .stop_reason
            .as_deref()
            .is_some_and(|r| r.starts_with("event_store_failed:")),
        "{:?}",
        failed.stop_reason
    );
    assert!(
        !process_alive(&pid1),
        "provider pid {pid1} stayed alive after mid-turn event store error"
    );
    let mc: ModelControlStatusReport =
        client.read("GetModelControlStatus", json!({ "recent_limit": 8 }));
    assert!(mc.active_invocations.is_empty(), "{mc:?}");

    {
        let conn = rusqlite::Connection::open(&db_path).expect("open seed.db");
        conn.execute_batch("DROP TRIGGER test_abort_event_insert;")
            .expect("drop trigger");
    }

    // --- Review warning (1): ContinueSession post-spawn insert_event fails -> provider killed ---
    std::fs::write(one.bin.join("release"), b"").expect("release");
    let cont_id = launch(&mut client, "turn 1 clean", &one.work);
    wait_for_status(&mut client, cont_id, SessionStatus::Completed);
    std::fs::remove_file(one.bin.join("release")).expect("re-arm hold");

    {
        let conn = rusqlite::Connection::open(&db_path).expect("open seed.db");
        conn.execute_batch(
            "CREATE TRIGGER test_abort_continue_insert BEFORE UPDATE OF status ON sessions
             WHEN NEW.status = 'Running'
             BEGIN SELECT RAISE(ABORT, 'injected_continue_post_spawn_failure'); END;",
        )
        .expect("create trigger");
    }
    let err = client
        .call(
            "ContinueSession",
            json!({
                "session_id": cont_id,
                "query": "FAKE_CLAUDE_HOLD post-spawn error",
                "idempotency_key": "warn1-key",
            }),
        )
        .expect_err("post-spawn mark-running must fail ContinueSession");
    let edata = err.data.as_ref().expect("structured data");
    assert_eq!(edata["code"], "turn_attempt_uncertain", "{err:?}");
    assert_eq!(edata["replayed"], false, "{err:?}");
    let warn1_inv = edata["invocation_id"].as_str().expect("inv").to_string();
    assert!(
        err.message.contains("injected_continue_post_spawn_failure"),
        "{}",
        err.message
    );
    let calls_after_fail = provider_calls(&one.bin);
    if let Ok(pid3) = std::fs::read_to_string(one.bin.join("pid-3.txt")) {
        assert!(
            !process_alive(pid3.trim()),
            "review warning 1: provider pid {pid3} was stranded alive after post-spawn ContinueSession error"
        );
    }
    assert_eq!(
        session(&mut client, cont_id).status,
        SessionStatus::Interrupted,
        "Part 6: post-T failure settles cut-off Interrupted instead of restoring prior Completed"
    );
    let mc: ModelControlStatusReport =
        client.read("GetModelControlStatus", json!({ "recent_limit": 8 }));
    assert!(mc.active_invocations.is_empty(), "{mc:?}");

    // Clear the fault. Replay reports turn_attempt_uncertain without sending twice.
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open seed.db");
        conn.execute_batch("DROP TRIGGER test_abort_continue_insert;")
            .expect("drop trigger");
    }
    std::fs::write(one.bin.join("release"), b"").expect("release");
    let replay = client
        .call(
            "ContinueSession",
            json!({
                "session_id": cont_id,
                "query": "FAKE_CLAUDE_HOLD post-spawn error",
                "idempotency_key": "warn1-key",
            }),
        )
        .expect_err("replay returns turn_attempt_uncertain after DB error clears");
    let rdata = replay.data.expect("structured data");
    assert_eq!(rdata["code"], "turn_attempt_uncertain");
    assert_eq!(rdata["invocation_id"], warn1_inv);
    assert_eq!(rdata["replayed"], true);
    assert_eq!(provider_calls(&one.bin), calls_after_fail);
    client
        .call(
            "ContinueSession",
            json!({
                "session_id": cont_id,
                "query": "fresh send after error",
                "idempotency_key": "warn1-new",
            }),
        )
        .expect("new key can launch");
    wait_for_status(&mut client, cont_id, SessionStatus::Completed);

    // --- Review warning (3): serve() aborts in-flight ContinueSession after STOP_GRACE ---
    // Hold an exclusive SQLite lock right as the next stand-in spawns so `after_spawn` /
    // post-spawn blocks past STOP_GRACE (5s) while SIGTERM shuts down `seedd`.
    std::fs::remove_file(one.bin.join("release")).expect("re-arm hold");
    let abort_call = provider_calls(&one.bin) + 1;
    let pid_abort_name = format!("pid-{abort_call}.txt");
    let pid5_path = one.bin.join(&pid_abort_name);
    let db_for_lock = db_path.clone();
    let daemon_pid = one.pid();
    let locker = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !pid5_path.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(pid5_path.exists(), "abort stand-in never spawned");
        let conn = rusqlite::Connection::open(&db_for_lock).expect("open for exclusive lock");
        // Acquire exclusive write lock so post-spawn persistence / recheck blocks past STOP_GRACE (5s).
        let _ = conn.execute_batch("BEGIN EXCLUSIVE;");
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(daemon_pid as i32),
            nix::sys::signal::Signal::SIGTERM,
        )
        .expect("SIGTERM seedd");
        // Keep the lock past STOP_GRACE (5s) so `serve()` aborts the connection task.
        std::thread::sleep(Duration::from_secs(6));
        let _ = conn.execute_batch("ROLLBACK;");
    });

    // Fire ContinueSession on a separate connection; it may error or close when aborted.
    let socket_for_call = one.socket.clone();
    let caller = std::thread::spawn(move || {
        let mut c = Client::connect(&socket_for_call);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = c.call(
                "ContinueSession",
                json!({
                    "session_id": cont_id,
                    "query": "FAKE_CLAUDE_HOLD abort during post-spawn",
                }),
            );
        }));
    });

    locker.join().expect("locker thread");
    let _ = caller.join();
    drop(client);
    // Reap seedd (SIGTERM was already sent by locker).
    let status = one.wait_exit(Duration::from_secs(30));
    assert!(status.success(), "seedd exit: {status}: {}", one.stderr());
    let pid5 = read_file(&one.bin, &pid_abort_name);
    wait_for(
        "review warning 3: aborted post-spawn provider to be dead",
        || (!process_alive(&pid5)).then_some(()),
    );
}

#[cfg(target_os = "linux")]
#[test]
fn staged_start_waits_for_inherited_writer() {
    let scratch = scratch();
    let program = scratch.path().join("program");
    std::fs::copy("/bin/true", &program).unwrap();
    let writer = std::fs::OpenOptions::new()
        .write(true)
        .open(&program)
        .unwrap();
    // The child holds the inherited write descriptor until we close its stdin.
    let mut holder = Command::new("/bin/cat")
        .stdin(Stdio::piped())
        .stdout(writer)
        .spawn()
        .unwrap();
    let mut attempts = 0;
    let started = support::staged::start(|| {
        attempts += 1;
        let result = Command::new(&program).spawn();
        if attempts == 1 {
            drop(holder.stdin.take());
            assert_eq!(
                result.as_ref().unwrap_err().kind(),
                std::io::ErrorKind::ExecutableFileBusy
            );
        }
        result
    });
    assert!(holder.wait().unwrap().success());
    assert!(
        started
            .expect("start staged program")
            .wait()
            .unwrap()
            .success()
    );
}

#[cfg(target_os = "linux")]
fn wait_socket(dir: &Path) {
    let pid = read_file(dir, "daemon.pid");
    let sock = dir.join("home/daemon.sock");
    support::wait_for_socket(&sock, &dir.join("seedd.stderr"), || {
        (!process_alive(&pid)).then(|| format!("pid {}", pid.trim()))
    });
}

#[cfg(target_os = "linux")]
#[test]
fn socket_wait_reports_early_exit() {
    let scratch = scratch();
    let dir = scratch.path();
    let mut child = Command::new("/bin/sh")
        .args(["-c", "echo 'stand-in failed before listen' >&2; exit 1"])
        .stderr(std::fs::File::create(dir.join("seedd.stderr")).unwrap())
        .spawn()
        .unwrap();
    std::fs::write(dir.join("daemon.pid"), child.id().to_string()).unwrap();
    assert!(!child.wait().unwrap().success());
    let panic = std::panic::catch_unwind(|| wait_socket(dir)).expect_err("dead daemon");
    let message = panic.downcast_ref::<String>().expect("startup diagnostic");
    assert!(
        message.contains("seedd exited before listening"),
        "{message}"
    );
    assert!(
        message.contains("stand-in failed before listen"),
        "{message}"
    );
}

/// Outcome 5 + #9520 review warning (2):
/// Inside one shared masked `bwrap` user+mount namespace (so restarted `seedd`
/// shares the user namespace with the killed `seedd`'s children, matching real
/// production and masked proof runs):
/// 1. Hard-killing `seedd` A with a turn in flight leaves its provider alive and
///    its worker scope present; restarting `seedd` A stops that worker scope and
///    kills the provider, settles the session `Interrupted` (`daemon_died_turn_cut_off`),
///    and leaves sibling `seedd` B's live turn untouched.
/// 2. Review warning (2): if `seedd` dies while a new invocation is `running` in
///    `model_invocations` and `sessions.status` is still its prior settled
///    `Completed` state, restart still stops its provider and reconciles the
///    invocation (and preserves it if its scope cannot be confirmed stopped).
#[cfg(target_os = "linux")]
#[test]
fn startup_recovery_stops_live_provider_and_closes_warning_2_without_touching_sibling_daemon() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");

    // Copy seedd out before masking `/srv/rsi-build` (where cargo targets live).
    let seedd_bin = base.join("seedd-bin");
    std::fs::copy(env!("CARGO_BIN_EXE_seedd"), &seedd_bin).expect("copy seedd");
    std::fs::set_permissions(&seedd_bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    support::staged::ready(&seedd_bin);

    // Prepare fake cgroup-view and scope-aware systemd-run / systemctl stubs.
    let cgroup_view = base.join("cgroup-view");
    let slice_dir = cgroup_view
        .join(rsi_common::identity::SLICE_PARENT)
        .join(rsi_common::identity::SLICE_WORKERS);
    std::fs::create_dir_all(&slice_dir).expect("slice dir");
    let limits = {
        let (high, max) = rsi_common::worker_memory::default_limits_mib();
        rsid_ops::process_scope::WorkerScopeLimits::new(high, max, 0, 20).expect("limits")
    };
    for (file, value) in limits.expected_files() {
        std::fs::write(slice_dir.join(file), format!("{value}\n")).expect("slice limit");
    }
    std::fs::write(
        slice_dir.join("memory.events"),
        "low 0\nhigh 0\nmax 0\noom 0\noom_kill 0\n",
    )
    .expect("memory.events");

    let scope_log = base.join("systemctl.log");
    let systemd_run_stub = base.join("systemd-run.stub");
    let systemctl_stub = base.join("systemctl.stub");
    let systemd_run_body = format!(
        r#"#!/bin/sh
[ "${{1:-}}" != --version ] || {{ echo "systemd 257 (seedd test stub)"; exit 0; }}
unit=""
while [ "$1" != -- ]; do
  case "$1" in --unit=*) unit="${{1#--unit=}}";; esac
  shift
done
shift
if [ -n "$unit" ]; then
  sdir="{slice}/$unit"
  mkdir -p "$sdir"
  trap '' INT
  # Model a scope with a private process group so a stop also kills the hold's sleep.
  setsid "$@" &
  child=$!
  printf '%s\n' "$child" > "$sdir/cgroup.procs"
  wait "$child"
  rc=$?
  rm -rf "$sdir"
  exit "$rc"
fi
exec "$@"
"#,
        slice = slice_dir.display()
    );
    let systemctl_body = format!(
        r#"#!/bin/sh
printf '%s\n' "$*" >> "{log}"
case "$*" in
  *"--user kill"*)
    for arg in "$@"; do unit="$arg"; done
    sdir="{slice}/$unit"
    if [ -d "$sdir" ] && [ ! -e "$sdir/.unstoppable" ]; then
      if [ -f "$sdir/cgroup.procs" ]; then
        while read -r p; do
          if [ -n "$p" ]; then
            /bin/kill -KILL -- "-$p" || exit 1
            i=0
            while kill -0 "$p" 2>/dev/null && [ "$i" -lt 40 ]; do
              sleep 0.05
              i=$((i + 1))
            done
          fi
        done < "$sdir/cgroup.procs"
      fi
      rm -rf "$sdir"
    fi
    ;;
esac
exit 0
"#,
        log = scope_log.display(),
        slice = slice_dir.display()
    );
    std::fs::write(&systemd_run_stub, systemd_run_body).expect("write systemd-run stub");
    std::fs::write(&systemctl_stub, systemctl_body).expect("write systemctl stub");
    std::fs::set_permissions(&systemd_run_stub, std::fs::Permissions::from_mode(0o755))
        .expect("chmod");
    std::fs::set_permissions(&systemctl_stub, std::fs::Permissions::from_mode(0o755))
        .expect("chmod");
    support::staged::ready(&systemd_run_stub);
    support::staged::ready(&systemctl_stub);

    // Set up homes A and B.
    for name in ["a", "b"] {
        let dir = base.join(name);
        std::fs::create_dir_all(dir.join("work")).expect("work");
        std::fs::create_dir_all(dir.join("bin")).expect("bin");
        let fake = dir.join("bin/claude");
        std::fs::write(&fake, FAKE_CLAUDE).expect("fake claude");
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        support::staged::ready(&fake);
    }

    let cgroup_text = std::fs::read_to_string("/proc/self/cgroup").expect("cgroup");
    let uid = nix::unistd::getuid().as_raw();
    let manager_cgroup =
        rsid_ops::process_scope::user_manager_cgroup_root(&cgroup_text, uid).expect("manager");

    // A small command-driven controller running inside ONE shared `bwrap`
    // namespace so restarted `seedd` shares the exact user namespace with its
    // dead predecessor's children.
    let ctl_script = base.join("controller.sh");
    let ctl_body = controller_script(&base, &seedd_bin);
    std::fs::write(&ctl_script, ctl_body).expect("controller");

    let mut bwrap = Command::new("/usr/bin/bwrap");
    bwrap
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1")
        .env("HOME", base.join("fake-user-home"));
    std::fs::create_dir_all(base.join("fake-user-home")).expect("fake home");
    for (k, v) in old_harness_env() {
        bwrap.env(k, v);
    }
    bwrap.args(["--unshare-user", "--dev-bind", "/", "/"]);
    if let Some(real_home) = std::env::var_os("HOME").map(PathBuf::from) {
        let old_home = real_home.join([".r", "si"].concat());
        let old_repo = real_home.join(["r", "si"].concat());
        let cargo_dir = real_home.join(".cargo");
        for mask in [
            old_home,
            old_repo,
            cargo_dir,
            PathBuf::from(["/srv/", "rsi-build"].concat()),
        ] {
            if mask.is_dir() {
                bwrap.arg("--tmpfs").arg(&mask);
            }
        }
    }
    bwrap
        .arg("--bind")
        .arg(&cgroup_view)
        .arg(&manager_cgroup)
        .arg("--bind")
        .arg(&systemd_run_stub)
        .arg("/usr/bin/systemd-run")
        .arg("--bind")
        .arg(&systemctl_stub)
        .arg("/usr/bin/systemctl")
        .arg("--")
        .arg("/bin/sh")
        .arg(&ctl_script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());

    let mut host = bwrap.spawn().expect("spawn bwrap controller");
    let mut ctl_in = host.stdin.take().expect("stdin");
    let mut ctl_out = std::io::BufReader::new(host.stdout.take().expect("stdout"));
    let mut send_ctl = |line: &str| {
        use std::io::BufRead;
        writeln!(ctl_in, "{line}").expect("write ctl");
        ctl_in.flush().expect("flush ctl");
        let mut reply = String::new();
        ctl_out.read_line(&mut reply).expect("read ctl reply");
        reply
    };

    let a_dir = base.join("a");
    let b_dir = base.join("b");
    let a_sock = a_dir.join("home/daemon.sock");
    let b_sock = b_dir.join("home/daemon.sock");

    let wait_for_a_scope = |inv: Uuid, pid_file: &str| {
        let prefix = format!("seed-worker-{inv}-");
        let pid_path = a_dir.join("bin").join(pid_file);
        wait_for(&format!("provider in {prefix}*.scope"), || {
            let pid = std::fs::read_to_string(&pid_path).ok()?;
            let leader = nix::unistd::Pid::from_raw(pid.trim().parse().ok()?);
            if nix::unistd::getpgid(Some(leader)).ok()? != leader {
                return None;
            }
            for entry in std::fs::read_dir(&slice_dir).expect("read slice") {
                let entry = entry.expect("scope entry");
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with(&prefix) && name.ends_with(".scope") {
                    let procs = std::fs::read_to_string(entry.path().join("cgroup.procs")).ok()?;
                    if procs.lines().any(|p| p == pid.trim()) {
                        return Some(pid);
                    }
                }
            }
            None
        })
    };

    // Start both A and B inside the shared masked namespace.
    assert!(send_ctl("start a").starts_with("STARTED a "));
    assert!(send_ctl("start b").starts_with("STARTED b "));
    wait_socket(&a_dir);
    wait_socket(&b_dir);

    let mut client_a = Client::connect(&a_sock);
    let mut client_b = Client::connect(&b_sock);
    run_unfenced(&mut client_a);
    run_unfenced(&mut client_b);

    // Launch a holding turn on BOTH A and B.
    let sid_a = launch(
        &mut client_a,
        "FAKE_CLAUDE_HOLD daemon A turn",
        &a_dir.join("work"),
    );
    let sid_b = launch(
        &mut client_b,
        "FAKE_CLAUDE_HOLD daemon B turn",
        &b_dir.join("work"),
    );
    wait_for("A and B turns running", || {
        (poll(&mut client_a, sid_a, None).len() >= 3 && poll(&mut client_b, sid_b, None).len() >= 3)
            .then_some(())
    });
    let mc_a: ModelControlStatusReport =
        client_a.read("GetModelControlStatus", json!({ "recent_limit": 8 }));
    let inv_a = mc_a.active_invocations[0].record.id;
    let pid_a = wait_for_a_scope(inv_a, "pid-1.txt");
    let pid_b = read_file(&b_dir.join("bin"), "pid-1.txt");
    assert!(process_alive(&pid_a) && process_alive(&pid_b));

    // Hard-kill A! Its provider pid_a stays alive; B keeps running.
    drop(client_a);
    assert!(send_ctl("kill9 a").starts_with("KILLED a "));
    assert!(
        process_alive(&pid_a),
        "provider A should still be alive right after SIGKILL"
    );

    // Restart A: Outcome 5 stops scope A + kills pid_a, settles sid_a, does NOT touch B!
    assert!(send_ctl("start a").starts_with("STARTED a "));
    wait_socket(&a_dir);
    let mut client_a = Client::connect(&a_sock);

    wait_for("provider A stopped by startup recovery", || {
        (!process_alive(&pid_a)).then_some(())
    });
    let settled_a = session(&mut client_a, sid_a);
    assert_eq!(
        settled_a.status,
        SessionStatus::Interrupted,
        "{settled_a:?}"
    );
    assert_eq!(
        settled_a.stop_reason.as_deref(),
        Some("daemon_died_turn_cut_off")
    );
    let mc_a_after: ModelControlStatusReport =
        client_a.read("GetModelControlStatus", json!({ "recent_limit": 8 }));
    assert!(mc_a_after.active_invocations.is_empty(), "{mc_a_after:?}");
    let log = std::fs::read_to_string(&scope_log).unwrap_or_default();
    assert!(
        log.contains(&format!("seed-worker-{inv_a}-")),
        "expected systemctl kill for A's worker scope in log:\n{log}"
    );
    // Sibling daemon B is completely untouched!
    assert!(
        process_alive(&pid_b),
        "startup recovery on daemon A killed sibling daemon B's provider!"
    );
    assert_eq!(session(&mut client_b, sid_b).status, SessionStatus::Running);

    // --- Review warning (2): crash between spawn_checked and update_status(Running) ---
    // Turn 1 settles Completed; turn 2 spawns (active model_invocation inv_2 + live pid_a2),
    // then SIGKILL A and revert sessions.status to 'Completed' to simulate dying before
    // update_status(Running) commits.
    std::fs::write(a_dir.join("bin/release"), b"").expect("release");
    let w2_sid = launch(&mut client_a, "warn2 turn 1", &a_dir.join("work"));
    wait_for_status(&mut client_a, w2_sid, SessionStatus::Completed);
    std::fs::remove_file(a_dir.join("bin/release")).expect("re-arm hold");
    client_a
        .call(
            "ContinueSession",
            json!({ "session_id": w2_sid, "query": "FAKE_CLAUDE_HOLD warn2 turn 2" }),
        )
        .expect("continue warn2");
    wait_for("warn2 turn 2 running", || {
        (provider_calls(&a_dir.join("bin")) == 3
            && session(&mut client_a, w2_sid).status == SessionStatus::Running)
            .then_some(())
    });
    let mc_w2: ModelControlStatusReport =
        client_a.read("GetModelControlStatus", json!({ "recent_limit": 8 }));
    let inv_w2 = mc_w2
        .active_invocations
        .iter()
        .find(|i| i.record.owner.session_id == Some(w2_sid))
        .expect("active inv_w2")
        .record
        .id;
    let pid_w2 = wait_for_a_scope(inv_w2, "pid-3.txt");
    assert!(process_alive(&pid_w2));
    drop(client_a);
    assert!(send_ctl("kill9 a").starts_with("KILLED a "));
    assert!(process_alive(&pid_w2));

    // Simulate dying BEFORE `update_status(Running)` committed: `sessions.status` is still Completed!
    {
        let store =
            rsid_store::store::Store::open(&a_dir.join("home/seed.db")).expect("open A store");
        store
            .update_session_status(w2_sid, SessionStatus::Completed)
            .expect("revert status to Completed");
    }

    // Restart A: recovery must find inv_w2 from `model_invocations`, stop its scope + kill pid_w2,
    // and close inv_w2!
    assert!(send_ctl("start a").starts_with("STARTED a "));
    wait_socket(&a_dir);
    let mut client_a = Client::connect(&a_sock);
    wait_for(
        "review warning 2: provider stopped even though sessions.status was Completed",
        || (!process_alive(&pid_w2)).then_some(()),
    );
    let mc_w2_after: ModelControlStatusReport =
        client_a.read("GetModelControlStatus", json!({ "recent_limit": 8 }));
    assert!(
        mc_w2_after.active_invocations.is_empty(),
        "inv_w2 should be closed after its provider was stopped: {mc_w2_after:?}"
    );
    let log = std::fs::read_to_string(&scope_log).unwrap_or_default();
    assert!(
        log.contains(&format!("seed-worker-{inv_w2}-")),
        "expected systemctl kill for inv_w2:\n{log}"
    );

    // Fail-closed half of review warning 2: if a scope for an active invocation
    // cannot be confirmed stopped while sessions.status is Completed, the
    // invocation MUST remain preserved (not closed out from under the scope).
    let inv_stuck = Uuid::new_v4();
    {
        let conn = rusqlite::Connection::open(a_dir.join("home/seed.db")).expect("open A db");
        // Re-mark inv_w2 as running to stand in for a live unstoppable invocation.
        conn.execute(
            "UPDATE model_invocations SET status = 'running', completed_at = NULL WHERE id = ?1",
            [inv_w2.to_string()],
        )
        .expect("reopen inv_w2");
    }
    let stuck_scope = slice_dir.join(format!("seed-worker-{inv_w2}-{inv_stuck}.scope"));
    std::fs::create_dir_all(&stuck_scope).expect("stuck scope");
    std::fs::write(stuck_scope.join(".unstoppable"), b"").expect("unstoppable marker");
    std::fs::write(stuck_scope.join("cgroup.procs"), "999999\n").expect("live pid marker");
    drop(client_a);
    assert!(send_ctl("stop a").starts_with("STOPPED a "));
    assert!(send_ctl("start a").starts_with("STARTED a "));
    wait_socket(&a_dir);
    let mut client_a = Client::connect(&a_sock);
    let mc_stuck: ModelControlStatusReport =
        client_a.read("GetModelControlStatus", json!({ "recent_limit": 8 }));
    assert!(
        mc_stuck
            .active_invocations
            .iter()
            .any(|i| i.record.id == inv_w2),
        "review warning 2 fail-closed: unstoppable scope's invocation must be preserved: {mc_stuck:?}"
    );

    // Clean up both daemons and the stuck scope.
    std::fs::remove_dir_all(&stuck_scope).expect("cleanup stuck scope");
    std::fs::write(b_dir.join("bin/release"), b"").expect("release B");
    drop(client_a);
    drop(client_b);
    assert!(send_ctl("stop a").starts_with("STOPPED a "));
    assert!(send_ctl("stop b").starts_with("STOPPED b "));
    let _ = writeln!(ctl_in, "quit");
    let _ = ctl_in.flush();
    drop(ctl_in);
    let _ = host.wait();
}

#[cfg(target_os = "linux")]
#[test]
fn a_holding_stand_in_ends_with_its_directory_9732() {
    for (prompt, present) in [
        ("FAKE_CLAUDE_HOLD", &[] as &[&str]),
        ("FAKE_CLAUDE_TOOL_HOLD", &[]),
        ("FAKE_CLAUDE_TOOL_UNTRACKED_RESULT", &[]),
        ("FAKE_CLAUDE_TWO_STAGE", &[]),
        ("FAKE_CLAUDE_TWO_STAGE", &["release1"]),
        ("FAKE_CLAUDE_CHATTER", &[]),
    ] {
        support::assert_hold_ends_with_its_directory("claude", FAKE_CLAUDE, &[prompt], present);
    }
    support::assert_hold_ends_with_its_directory(
        "claude",
        support::FENCED_CLAUDE,
        &["FAKE_CLAUDE_HOLD"],
        &[],
    );
}

/// Outcome 6B: the 6 live-turn result-output tests ported from
/// `rsid::session::monitor::result_output_tests` (#7763), driving the built
/// `seedd` binary over its socket and verifying `turn_metrics`, `GetSession`,
/// `model_invocations` ledger/pricing, and `GetUsageStats`.
#[test]
fn result_output_live_turn_accounting_ported_from_old_monitor() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start_with_env(
        &base,
        "usage",
        vec![
            ("AWS_REGION".to_string(), "us-east-1".to_string()),
            (
                "AWS_BEARER_TOKEN_BEDROCK".to_string(),
                "test-bedrock-token".to_string(),
            ),
        ],
    );
    let mut client = one.client();
    run_unfenced(&mut client);
    let db_path = one.home.join("seed.db");

    let assistant_block = |id: &str, cache_read: u64, output: u64| {
        json!({"type": "assistant", "message": {
            "id": id,
            "model": BEDROCK_OPUS,
            "content": [{"type": "text", "text": "synthetic"}],
            "usage": {
                "input_tokens": 3,
                "cache_creation_input_tokens": 100,
                "cache_read_input_tokens": cache_read,
                "output_tokens": output
            }
        }})
    };
    let assistant_block_by_ttl = |id: &str, m5: u64, h1: u64, cache_read: u64| {
        json!({"type": "assistant", "message": {
            "id": id,
            "model": BEDROCK_OPUS,
            "content": [{"type": "text", "text": "synthetic"}],
            "usage": {
                "input_tokens": 3,
                "cache_creation_input_tokens": m5 + h1,
                "cache_read_input_tokens": cache_read,
                "output_tokens": 1,
                "cache_creation": {
                    "ephemeral_5m_input_tokens": m5,
                    "ephemeral_1h_input_tokens": h1
                }
            }
        }})
    };
    let assistant_block_undivided = |id: &str, cache_creation: u64, output: u64| {
        json!({"type": "assistant", "message": {
            "id": id,
            "model": BEDROCK_OPUS,
            "content": [{"type": "text", "text": "synthetic"}],
            "usage": {
                "input_tokens": 3,
                "cache_creation_input_tokens": cache_creation,
                "cache_read_input_tokens": 0,
                "output_tokens": output
            }
        }})
    };
    let invocation_result = |output: u64, thinking: u64| {
        json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "num_turns": 2,
            "duration_ms": 1_000,
            "usage": {
                "input_tokens": 6,
                "cache_creation_input_tokens": 200,
                "cache_read_input_tokens": 3_000,
                "output_tokens": output,
                "output_tokens_details": {"thinking_tokens": thinking}
            },
            "modelUsage": {BEDROCK_OPUS: {"outputTokens": output, "contextWindow": 200_000}}
        })
    };
    let invocation_result_by_ttl = |output: u64, m5: u64, h1: u64| {
        json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "num_turns": 2,
            "duration_ms": 1_000,
            "usage": {
                "input_tokens": 6,
                "cache_creation_input_tokens": m5 + h1,
                "cache_read_input_tokens": 3_000,
                "output_tokens": output,
                "cache_creation": {
                    "ephemeral_5m_input_tokens": m5,
                    "ephemeral_1h_input_tokens": h1
                }
            },
            "modelUsage": {BEDROCK_OPUS: {"outputTokens": output, "contextWindow": 200_000}}
        })
    };
    let write_script = |name: &str, lines: &[Value]| {
        let mut body = String::new();
        for line in lines {
            body.push_str(&serde_json::to_string(line).expect("json"));
            body.push('\n');
        }
        std::fs::write(one.bin.join(name), body).expect("write script");
    };
    let settled_usage = |session_id: Uuid, offset: usize| {
        let conn = rusqlite::Connection::open(&db_path).expect("open db");
        let mut stmt = conn
            .prepare(
                "SELECT input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens,
                        cache_creation_5m_tokens, cache_creation_1h_tokens, estimated_cost_usd
                 FROM model_invocations WHERE session_id = ?1 ORDER BY created_at ASC",
            )
            .expect("prepare");
        let rows: Vec<(
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<f64>,
        )> = stmt
            .query_map([session_id.to_string()], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            })
            .expect("query")
            .map(Result::unwrap)
            .collect();
        rows[offset]
    };
    let list_price = |purpose: &str,
                      settled: (
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<f64>,
    )| {
        let tok = |v: Option<i64>| v.map(|n| n as u64);
        rsid_store::model_control::resolve_cost(
            "Claude",
            Some(BEDROCK_OPUS),
            Some(purpose),
            &rsid_store::model_control::call_control::ModelCallUsage {
                input_tokens: tok(settled.0),
                output_tokens: tok(settled.1),
                cache_creation_tokens: tok(settled.2),
                cache_read_tokens: tok(settled.3),
                cache_creation_5m_tokens: tok(settled.4),
                cache_creation_1h_tokens: tok(settled.5),
                ..Default::default()
            },
        )
        .usd()
        .expect("resolved price")
    };
    let load_turn_metrics = |session_id: Uuid| {
        let conn = rusqlite::Connection::open(&db_path).expect("open db");
        let mut stmt = conn
            .prepare(
                "SELECT turn_number, output_tokens, thinking_tokens, cache_read_tokens,
                        cache_creation_tokens, cache_creation_5m_tokens, cache_creation_1h_tokens
                 FROM turn_metrics WHERE session_id = ?1 ORDER BY turn_number ASC",
            )
            .expect("prepare");
        stmt.query_map([session_id.to_string()], |row| {
            Ok((
                row.get::<_, i32>(0)?,
                row.get::<_, u64>(1)?,
                row.get::<_, u64>(2)?,
                row.get::<_, u64>(3)?,
                row.get::<_, u64>(4)?,
                row.get::<_, u64>(5)?,
                row.get::<_, u64>(6)?,
            ))
        })
        .expect("query")
        .map(Result::unwrap)
        .collect::<Vec<_>>()
    };

    // Case 1: bedrock_result_output_reaches_turn_metrics_session_and_fleet_once_7763
    write_script(
        "s1.jsonl",
        &[
            assistant_block("msg_1", 0, 2),
            assistant_block("msg_1", 0, 2),
            assistant_block("msg_2", 3_000, 1),
            assistant_block("msg_1", 0, 2),
            invocation_result(1_800, 250),
        ],
    );
    let s1 = launch_with_model(
        &mut client,
        "FAKE_CLAUDE_SCRIPT=s1.jsonl",
        &one.work,
        BEDROCK_OPUS,
    );
    let s1_row = wait_for_status(&mut client, s1, SessionStatus::Completed);
    let m1 = load_turn_metrics(s1);
    let outputs: Vec<u64> = m1.iter().map(|r| r.1).collect();
    assert_eq!(
        outputs,
        [2, 1_798],
        "one row per call; last takes shortfall"
    );
    assert_eq!(m1.iter().map(|r| r.2).sum::<u64>(), 250);
    assert_eq!(m1.iter().map(|r| r.3).sum::<u64>(), 3_000);
    assert_eq!(s1_row.total_output_tokens, Some(1_800));
    assert_eq!(settled_usage(s1, 0).1, Some(1_800));
    let usage: UsageStats = client.read("GetUsageStats", json!({ "project_id": null }));
    assert_eq!(usage.total_output_tokens, 1_800);

    // Case 2: bedrock_cache_writes_by_ttl_reach_turn_metrics_session_ledger_and_price_7763
    write_script(
        "s2.jsonl",
        &[
            assistant_block_by_ttl("msg_1", 0, 4_000, 0),
            assistant_block_by_ttl("msg_1", 0, 4_000, 0),
            assistant_block_by_ttl("msg_2", 100, 600, 3_000),
            invocation_result_by_ttl(1_800, 100, 4_600),
        ],
    );
    let s2 = launch_with_model(
        &mut client,
        "FAKE_CLAUDE_SCRIPT=s2.jsonl",
        &one.work,
        BEDROCK_OPUS,
    );
    let s2_row = wait_for_status(&mut client, s2, SessionStatus::Completed);
    let m2 = load_turn_metrics(s2);
    let by_ttl: Vec<(u64, u64)> = m2.iter().map(|r| (r.5, r.6)).collect();
    assert_eq!(by_ttl, [(0, 4_000), (100, 600)]);
    assert_eq!(s2_row.total_cache_creation_tokens, Some(4_700));
    assert_eq!(
        (
            s2_row.cache_creation_5m_tokens,
            s2_row.cache_creation_1h_tokens
        ),
        (Some(100), Some(4_600))
    );
    let u2 = settled_usage(s2, 0);
    assert_eq!(
        (u2.2, u2.3, u2.4, u2.5),
        (Some(4_700), Some(3_000), Some(100), Some(4_600))
    );
    assert!((u2.6.expect("priced") - list_price("session.launch.fresh", u2)).abs() < 1e-12);

    // Case 3: a_result_fills_in_a_partial_stream_on_turn_session_and_ledger_7763
    write_script(
        "s3.jsonl",
        &[
            assistant_block_undivided("msg_1", 100, 2),
            assistant_block_undivided("msg_1", 100, 2),
            assistant_block_undivided("msg_2", 100, 1),
            invocation_result_by_ttl(1_800, 50, 450),
        ],
    );
    let s3 = launch_with_model(
        &mut client,
        "FAKE_CLAUDE_SCRIPT=s3.jsonl",
        &one.work,
        BEDROCK_OPUS,
    );
    let s3_row = wait_for_status(&mut client, s3, SessionStatus::Completed);
    let m3 = load_turn_metrics(s3);
    let rows3: Vec<(u64, u64, u64)> = m3.iter().map(|r| (r.4, r.5, r.6)).collect();
    assert_eq!(rows3, [(100, 0, 0), (400, 0, 0)]);
    assert_eq!(
        (
            s3_row.total_cache_creation_tokens,
            s3_row.cache_creation_5m_tokens,
            s3_row.cache_creation_1h_tokens
        ),
        (Some(500), Some(50), Some(450))
    );
    let u3 = settled_usage(s3, 0);
    assert_eq!((u3.2, u3.4, u3.5), (Some(500), Some(50), Some(450)));
    assert!((u3.6.expect("priced") - list_price("session.launch.fresh", u3)).abs() < 1e-12);

    // Case 4: result_only_launch_and_resume_settle_measured_and_priced_7763
    write_script("s4a.jsonl", &[invocation_result_by_ttl(300, 0, 7_411)]);
    write_script("s4b.jsonl", &[invocation_result(700, 0)]);
    let s4 = launch_with_model(
        &mut client,
        "FAKE_CLAUDE_SCRIPT=s4a.jsonl",
        &one.work,
        BEDROCK_OPUS,
    );
    let s4_first = wait_for_status(&mut client, s4, SessionStatus::Completed);
    let u4a = settled_usage(s4, 0);
    assert_eq!(
        (u4a.0, u4a.1, u4a.2, u4a.3, u4a.4, u4a.5),
        (
            Some(6 + 7_411 + 3_000),
            Some(300),
            Some(7_411),
            Some(3_000),
            Some(0),
            Some(7_411)
        )
    );
    assert!((u4a.6.expect("priced") - list_price("session.launch.fresh", u4a)).abs() < 1e-12);
    assert_eq!(s4_first.total_prompt_tokens, Some(6 + 7_411 + 3_000));

    client
        .call(
            "ContinueSession",
            json!({ "session_id": s4, "query": "FAKE_CLAUDE_SCRIPT=s4b.jsonl" }),
        )
        .expect("resume s4");
    wait_for("s4 resume completed", || {
        (session(&mut client, s4).total_output_tokens == Some(1_000)
            && session(&mut client, s4).status == SessionStatus::Completed)
            .then_some(())
    });
    let u4b = settled_usage(s4, 1);
    assert_eq!(
        (u4b.0, u4b.1, u4b.2, u4b.3, u4b.4, u4b.5),
        (
            Some(6 + 200 + 3_000),
            Some(700),
            Some(200),
            Some(3_000),
            Some(0),
            Some(0)
        )
    );
    assert!((u4b.6.expect("priced") - list_price("session.continue.resume", u4b)).abs() < 1e-12);
    assert_eq!(
        session(&mut client, s4).total_prompt_tokens,
        Some(6 + 7_411 + 3_000 + 6 + 200 + 3_000)
    );

    // Case 5: a_result_with_only_a_ttl_split_prices_its_uncached_input_and_writes_7763
    write_script(
        "s5.jsonl",
        &[json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "num_turns": 1,
            "duration_ms": 1_000,
            "usage": {
                "input_tokens": 100,
                "cache_read_input_tokens": 0,
                "output_tokens": 10,
                "cache_creation": {"ephemeral_1h_input_tokens": 400}
            }
        })],
    );
    let s5 = launch_with_model(
        &mut client,
        "FAKE_CLAUDE_SCRIPT=s5.jsonl",
        &one.work,
        BEDROCK_OPUS,
    );
    let s5_row = wait_for_status(&mut client, s5, SessionStatus::Completed);
    let u5 = settled_usage(s5, 0);
    assert_eq!(
        (u5.0, u5.1, u5.2, u5.3.unwrap_or(0), u5.5),
        (Some(500), Some(10), Some(400), 0, Some(400))
    );
    assert!((u5.6.expect("priced") - list_price("session.launch.fresh", u5)).abs() < 1e-12);
    assert_eq!(s5_row.total_prompt_tokens, Some(500));
    assert_eq!(s5_row.cache_creation_1h_tokens, Some(400));

    // Case 6: a_live_result_with_zero_output_is_priced_not_unmeasured_7763
    write_script(
        "s6.jsonl",
        &[json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "num_turns": 1,
            "duration_ms": 1_000,
            "usage": {
                "input_tokens": 100,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0,
                "output_tokens": 0
            }
        })],
    );
    let s6 = launch_with_model(
        &mut client,
        "FAKE_CLAUDE_SCRIPT=s6.jsonl",
        &one.work,
        BEDROCK_OPUS,
    );
    let s6_row = wait_for_status(&mut client, s6, SessionStatus::Completed);
    let u6 = settled_usage(s6, 0);
    assert_eq!((u6.0, u6.1), (Some(100), Some(0)));
    assert!(u6.6.expect("priced") > 0.0);
    assert!((u6.6.unwrap() - list_price("session.launch.fresh", u6)).abs() < 1e-12);
    assert_eq!(
        (s6_row.total_prompt_tokens, s6_row.total_output_tokens),
        (Some(100), Some(0))
    );

    assert!(one.stop().success());
}

/// Outcome 7: a continued turn is admitted once per key across daemon restarts,
/// whether the turn completed, was interrupted, or was cut off by a hard crash;
/// reusing the key for a different prompt is refused.
#[test]
fn continued_turn_is_admitted_once_per_key_across_daemon_restart() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "idem");
    let mut client = one.client();
    run_unfenced(&mut client);

    std::fs::write(one.bin.join("release"), b"").expect("release");
    let session_id = launch(&mut client, "turn 1", &one.work);
    wait_for_status(&mut client, session_id, SessionStatus::Completed);
    assert_eq!(provider_calls(&one.bin), 1);

    // 1. Keyed continue -> Completed -> daemon restart -> replay acknowledged once.
    let p1 = json!({
        "session_id": session_id,
        "query": "prompt for k-done",
        "idempotency_key": "k-done",
    });
    client
        .call("ContinueSession", p1.clone())
        .expect("continue k-done");
    wait_for("turn 2 done", || {
        (provider_calls(&one.bin) == 2
            && session(&mut client, session_id).status == SessionStatus::Completed)
            .then_some(())
    });
    let inv1: String = rusqlite::Connection::open(one.home.join("seed.db"))
        .unwrap()
        .query_row(
            "SELECT model_invocation_id FROM sessions WHERE id=?1",
            [session_id.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    drop(client);
    assert!(one.stop().success());

    one.spawn();
    let mut client = one.client();
    let r1 = client
        .call("ContinueSession", p1)
        .expect_err("replayed k-done after restart returns turn_attempt_uncertain");
    let d1 = r1.data.expect("data");
    assert_eq!(d1["code"], "turn_attempt_uncertain");
    assert_eq!(d1["invocation_id"], inv1);
    assert_eq!(d1["replayed"], true);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(provider_calls(&one.bin), 2, "k-done must not run twice");

    // Reusing k-done with a DIFFERENT query after restart is refused.
    let conflict = client
        .call(
            "ContinueSession",
            json!({
                "session_id": session_id,
                "query": "DIFFERENT PROMPT",
                "idempotency_key": "k-done",
            }),
        )
        .expect_err("reused key with different prompt refused");
    assert_eq!(
        conflict.data.expect("data")["code"],
        "continue_idempotency_key_conflict"
    );

    // 2. Keyed continue -> Interrupted -> daemon restart -> STILL admitted once
    //    (even though Model Control marks interrupted invocations failed/cancelled).
    std::fs::remove_file(one.bin.join("release")).expect("re-arm hold");
    let p2 = json!({
        "session_id": session_id,
        "query": "FAKE_CLAUDE_HOLD k-interrupted",
        "idempotency_key": "k-interrupted",
    });
    client
        .call("ContinueSession", p2.clone())
        .expect("continue k-interrupted");
    wait_for("turn 3 running", || {
        (provider_calls(&one.bin) == 3
            && session(&mut client, session_id).status == SessionStatus::Running)
            .then_some(())
    });
    client
        .call(
            "InterruptSessionNow",
            json!({ "session_id": session_id, "confirmation": "INTERRUPT NOW" }),
        )
        .expect("interrupt turn 3");
    assert_eq!(
        session(&mut client, session_id).status,
        SessionStatus::Interrupted
    );
    let inv2: String = rusqlite::Connection::open(one.home.join("seed.db"))
        .unwrap()
        .query_row(
            "SELECT model_invocation_id FROM sessions WHERE id=?1",
            [session_id.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    drop(client);
    assert!(one.stop().success());

    one.spawn();
    let mut client = one.client();
    let r2 = client
        .call("ContinueSession", p2)
        .expect_err("replayed k-interrupted after restart returns turn_attempt_uncertain");
    let d2 = r2.data.expect("data");
    assert_eq!(d2["code"], "turn_attempt_uncertain");
    assert_eq!(d2["invocation_id"], inv2);
    assert_eq!(d2["replayed"], true);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        provider_calls(&one.bin),
        3,
        "an interrupted keyed continue must not run a second time after restart"
    );

    // 3. Keyed continue -> hard crash (SIGKILL) -> daemon restart -> STILL admitted once.
    let p3 = json!({
        "session_id": session_id,
        "query": "FAKE_CLAUDE_HOLD k-crashed",
        "idempotency_key": "k-crashed",
    });
    client
        .call("ContinueSession", p3.clone())
        .expect("continue k-crashed");
    wait_for("turn 4 running", || {
        (provider_calls(&one.bin) == 4
            && session(&mut client, session_id).status == SessionStatus::Running)
            .then_some(())
    });
    let pid4 = read_file(&one.bin, "pid-4.txt");
    drop(client);
    one.kill_hard();
    std::fs::write(one.bin.join("release"), b"").expect("release stray stand-in from killed seedd");
    wait_for("stray stand-in 4 exited before restart", || {
        (!process_alive(&pid4)).then_some(())
    });

    one.spawn();
    let mut client = one.client();
    assert_eq!(
        session(&mut client, session_id).status,
        SessionStatus::Interrupted
    );
    let inv3: String = rusqlite::Connection::open(one.home.join("seed.db"))
        .unwrap()
        .query_row(
            "SELECT model_invocation_id FROM sessions WHERE id=?1",
            [session_id.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    let r3 = client
        .call("ContinueSession", p3)
        .expect_err("replayed k-crashed after hard crash returns turn_attempt_uncertain");
    let d3 = r3.data.expect("data");
    assert_eq!(d3["code"], "turn_attempt_uncertain");
    assert_eq!(d3["invocation_id"], inv3);
    assert_eq!(d3["replayed"], true);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        provider_calls(&one.bin),
        4,
        "a crashed keyed continue must not run a second time after restart"
    );
    assert!(one.stop().success());
}

/// The controller two tests run inside one `bwrap`: it starts and stops the
/// daemons of `<base>/<name>` as its standard input says.
#[cfg(target_os = "linux")]
fn controller_script(base: &Path, seedd: &Path) -> String {
    format!(
        r#"#!/bin/sh
set -u
# #9732: a test that fails closes this input before it stops its daemons.
running=""
trap 'for pid in $running; do kill -9 "$pid" 2>/dev/null || true; done' EXIT
forget() {{
  kept=""
  for p in $running; do [ "$p" = "$1" ] || kept="$kept $p"; done
  running=$kept
}}
while IFS=' ' read -r cmd name; do
  case "$cmd" in
    start)
      dir="{base}/$name"
      PATH="$dir/bin:/usr/bin:/bin" "{seedd}" --home "$dir/home" >> "$dir/seedd.stderr" 2>&1 &
      running="$running $!"
      echo "$!" > "$dir/daemon.pid"
      echo "STARTED $name $!"
      ;;
    kill9)
      dir="{base}/$name"
      pid=$(cat "$dir/daemon.pid")
      kill -9 "$pid" 2>/dev/null || true
      wait "$pid" 2>/dev/null || true
      forget "$pid"
      echo "KILLED $name $pid"
      ;;
    run_expect_fail)
      dir="{base}/$name"
      PATH="$dir/bin:/usr/bin:/bin" "{seedd}" --home "$dir/home" >> "$dir/seedd.stderr" 2>&1
      echo "EXITED $name $?"
      ;;
    stop)
      dir="{base}/$name"
      pid=$(cat "$dir/daemon.pid")
      kill -TERM "$pid" 2>/dev/null || true
      wait "$pid" 2>/dev/null || true
      forget "$pid"
      echo "STOPPED $name $pid"
      ;;
    quit)
      exit 0
      ;;
  esac
done
"#,
        base = base.display(),
        seedd = seedd.display()
    )
}

#[cfg(target_os = "linux")]
#[test]
fn a_controller_that_loses_its_test_stops_its_daemons_9732() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    for name in ["a", "b"] {
        std::fs::create_dir_all(base.join(name).join("home")).expect("home");
    }
    let ctl_script = base.join("controller.sh");
    let seedd = Path::new(env!("CARGO_BIN_EXE_seedd"));
    std::fs::write(&ctl_script, controller_script(&base, seedd)).expect("controller");
    let mut command = Command::new("/bin/sh");
    command
        .arg(&ctl_script)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null());
    support::isolate::isolate(&mut command, &base, true).expect("isolate");
    let mut host = command.spawn().expect("spawn controller");
    let mut ctl_in = host.stdin.take().expect("stdin");
    for name in ["a", "b"] {
        writeln!(ctl_in, "start {name}").expect("write ctl");
        wait_for("the socket", || {
            std::os::unix::net::UnixStream::connect(base.join(name).join("home/daemon.sock")).ok()
        });
    }
    // What a failed test does: its end of the pipe closes before any `stop`.
    drop(ctl_in);
    host.wait().expect("controller");
    let left: Vec<i32> = ["a", "b"]
        .iter()
        .flat_map(|name| {
            let home = base.join(name).join("home");
            let left = support::left_on_home(&home);
            // What stayed is this test's own daemon.
            for pid in &left {
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(*pid),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
            left
        })
        .collect();
    assert!(left.is_empty(), "daemons outlived the controller: {left:?}");
}

/// #9522 review BLOCKER (`startup_scope_kill_crosses_copied_home`) & W2
/// (`recovery_error_serves_anyway` + `invocation == None`):
/// 1. Daemon C started on a COPY of live Daemon A's home (same invocation UUIDs!)
///    MUST NOT signal Daemon A's live `seed-worker-<inv>-*.scope`, MUST keep
///    Daemon A's turn alive, MUST preserve `s_a` (`Running`) and `inv_a`
///    (naming it in `GetHealthStatus`'s `startup_recovery_preserved_sessions`),
///    and MUST refuse `InterruptSession` with `startup_recovery_preserved`
///    while Daemon A's turn runs.
/// 2. Once Daemon A's turn finishes and its scope clears, `InterruptSession` on
///    Daemon C re-checks and settles `s_a` (`Interrupted`, `daemon_died_turn_cut_off`),
///    allowing `ContinueSession` without restarting Daemon C.
/// 3. A `Running` row with `model_invocation_id = NULL` whose `SEED_SESSION_ID`
///    still runs in a live foreign scope is preserved (never settled blindly).
/// 4. A hard start-up recovery error (failing `operator_messages` reconcile)
///    refuses to bind the socket or serve, exiting non-zero with one clear line.
#[cfg(target_os = "linux")]
#[test]
fn copied_live_home_preserves_foreign_scope_and_uninvoked_and_refuses_hard_recovery_error() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    // Copy seedd out before masking `/srv/rsi-build` (where cargo targets live).
    let seedd_bin = base.join("seedd-bin");
    std::fs::copy(env!("CARGO_BIN_EXE_seedd"), &seedd_bin).expect("copy seedd");
    std::fs::set_permissions(&seedd_bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    support::staged::ready(&seedd_bin);

    let cgroup_view = base.join("cgroup-view");
    let slice_dir = cgroup_view
        .join(rsi_common::identity::SLICE_PARENT)
        .join(rsi_common::identity::SLICE_WORKERS);
    std::fs::create_dir_all(&slice_dir).expect("slice dir");
    let limits = {
        let (high, max) = rsi_common::worker_memory::default_limits_mib();
        rsid_ops::process_scope::WorkerScopeLimits::new(high, max, 0, 20).expect("limits")
    };
    for (file, value) in limits.expected_files() {
        std::fs::write(slice_dir.join(file), format!("{value}\n")).expect("slice limit");
    }
    std::fs::write(
        slice_dir.join("memory.events"),
        "low 0\nhigh 0\nmax 0\noom 0\noom_kill 0\n",
    )
    .expect("memory.events");
    let scope_log = base.join("systemctl.log");

    let systemd_run_stub = base.join("systemd-run.stub");
    let systemctl_stub = base.join("systemctl.stub");
    let systemd_run_body = format!(
        r#"#!/bin/sh
[ "${{1:-}}" != --version ] || {{ echo "systemd 257 (seedd test stub)"; exit 0; }}
unit=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --unit=*) unit="${{1#--unit=}}" ;;
    --) break ;;
  esac
  shift
done
shift
if [ -n "$unit" ]; then
  sdir="{slice}/$unit"
  mkdir -p "$sdir"
  trap '' INT
  "$@" &
  child=$!
  printf '%s\n' "$child" > "$sdir/cgroup.procs"
  wait "$child"
  rc=$?
  rm -rf "$sdir"
  exit "$rc"
fi
exec "$@"
"#,
        slice = slice_dir.display()
    );
    let systemctl_body = format!(
        r#"#!/bin/sh
printf '%s\n' "$*" >> "{log}"
case "$*" in
  *"--user kill"*)
    for arg in "$@"; do unit="$arg"; done
    sdir="{slice}/$unit"
    if [ -d "$sdir" ]; then
      if [ -f "$sdir/cgroup.procs" ]; then
        while read -r p; do
          if [ -n "$p" ]; then
            kill -9 -- -"$p" "$p" 2>/dev/null || kill -9 "$p" 2>/dev/null || true
            i=0
            while kill -0 "$p" 2>/dev/null && [ "$i" -lt 40 ]; do
              sleep 0.05
              i=$((i + 1))
            done
          fi
        done < "$sdir/cgroup.procs"
      fi
      rm -rf "$sdir"
    fi
    ;;
esac
exit 0
"#,
        log = scope_log.display(),
        slice = slice_dir.display()
    );
    std::fs::write(&systemd_run_stub, systemd_run_body).expect("systemd-run stub");
    std::fs::write(&systemctl_stub, systemctl_body).expect("systemctl stub");
    std::fs::set_permissions(&systemd_run_stub, std::fs::Permissions::from_mode(0o755))
        .expect("chmod");
    std::fs::set_permissions(&systemctl_stub, std::fs::Permissions::from_mode(0o755))
        .expect("chmod");
    support::staged::ready(&systemd_run_stub);
    support::staged::ready(&systemctl_stub);

    for name in ["a", "b", "c", "d"] {
        let dir = base.join(name);
        std::fs::create_dir_all(dir.join("work")).expect("work");
        std::fs::create_dir_all(dir.join("bin")).expect("bin");
        let fake = dir.join("bin/claude");
        std::fs::write(&fake, FAKE_CLAUDE).expect("fake claude");
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        support::staged::ready(&fake);
    }

    let cgroup_text = std::fs::read_to_string("/proc/self/cgroup").expect("cgroup");
    let uid = nix::unistd::getuid().as_raw();
    let manager_cgroup =
        rsid_ops::process_scope::user_manager_cgroup_root(&cgroup_text, uid).expect("manager");

    let ctl_script = base.join("controller.sh");
    let ctl_body = controller_script(&base, &seedd_bin);
    std::fs::write(&ctl_script, ctl_body).expect("ctl");

    let mut bwrap = Command::new("/usr/bin/bwrap");
    bwrap
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1")
        .env("HOME", base.join("fake-user-home"));
    std::fs::create_dir_all(base.join("fake-user-home")).expect("fake home");
    for (k, v) in old_harness_env() {
        bwrap.env(k, v);
    }
    bwrap.args(["--unshare-user", "--dev-bind", "/", "/"]);
    if let Some(real_home) = std::env::var_os("HOME").map(PathBuf::from) {
        let old_home = real_home.join([".r", "si"].concat());
        let old_repo = real_home.join(["r", "si"].concat());
        let cargo_dir = real_home.join(".cargo");
        for mask in [
            old_home,
            old_repo,
            cargo_dir,
            PathBuf::from(["/srv/", "rsi-build"].concat()),
        ] {
            if mask.is_dir() {
                bwrap.arg("--tmpfs").arg(&mask);
            }
        }
    }
    bwrap
        .arg("--bind")
        .arg(&cgroup_view)
        .arg(&manager_cgroup)
        .arg("--bind")
        .arg(&systemd_run_stub)
        .arg("/usr/bin/systemd-run")
        .arg("--bind")
        .arg(&systemctl_stub)
        .arg("/usr/bin/systemctl")
        .arg("--")
        .arg("/bin/sh")
        .arg(&ctl_script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());

    let mut host = bwrap.spawn().expect("spawn bwrap");
    let mut ctl_in = host.stdin.take().expect("stdin");
    let mut ctl_out = std::io::BufReader::new(host.stdout.take().expect("stdout"));
    let mut send_ctl = |line: &str| {
        use std::io::BufRead;
        writeln!(ctl_in, "{line}").expect("write ctl");
        ctl_in.flush().expect("flush ctl");
        let mut reply = String::new();
        ctl_out.read_line(&mut reply).expect("read ctl");
        reply
    };

    let a_dir = base.join("a");
    let b_dir = base.join("b");
    let c_dir = base.join("c");
    let d_dir = base.join("d");
    let a_sock = a_dir.join("home/daemon.sock");
    let b_sock = b_dir.join("home/daemon.sock");
    let c_sock = c_dir.join("home/daemon.sock");

    // 1. Start live Daemon A and launch a holding turn (creating real scope + DB rows).
    assert!(send_ctl("start a").starts_with("STARTED a "));
    wait_socket(&a_dir);
    let mut client_a = Client::connect(&a_sock);
    run_unfenced(&mut client_a);
    let sid_a = launch(
        &mut client_a,
        "FAKE_CLAUDE_HOLD live original turn",
        &a_dir.join("work"),
    );
    wait_for("A turn running", || {
        (poll(&mut client_a, sid_a, None).len() >= 3
            && session(&mut client_a, sid_a).status == SessionStatus::Running)
            .then_some(())
    });
    let pid_a = read_file(&a_dir.join("bin"), "pid-1.txt");
    assert!(process_alive(&pid_a));
    let mc_a: ModelControlStatusReport =
        client_a.read("GetModelControlStatus", json!({ "recent_limit": 8 }));
    let inv_a = mc_a.active_invocations[0].record.id;

    // Copy live Daemon A's SQLite database into Daemon C's home (preserving the
    // exact same `sessions` and `model_invocations` UUIDs!).
    std::fs::create_dir_all(c_dir.join("home")).expect("c home");
    for suffix in ["seed.db", "seed.db-wal", "seed.db-shm"] {
        let src = a_dir.join("home").join(suffix);
        if src.exists() {
            std::fs::copy(&src, c_dir.join("home").join(suffix)).expect("copy db file");
        }
    }

    // Start Daemon C on the copied home: MUST NOT kill A's scope, MUST preserve s_a & inv_a!
    assert!(send_ctl("start c").starts_with("STARTED c "));
    wait_socket(&c_dir);
    let mut client_c = Client::connect(&c_sock);

    assert!(
        process_alive(&pid_a),
        "BLOCKER: daemon C on copied home killed live daemon A's provider pid {pid_a}!"
    );
    assert_eq!(
        session(&mut client_a, sid_a).status,
        SessionStatus::Running,
        "daemon A's live turn was disturbed by daemon C on copied home"
    );
    let log = std::fs::read_to_string(&scope_log).unwrap_or_default();
    assert!(
        !log.contains(&format!("seed-worker-{inv_a}-")),
        "BLOCKER: daemon C signalled foreign scope for copied invocation {inv_a}:\n{log}"
    );

    // Daemon C preserved s_a and inv_a and named s_a in GetHealthStatus.
    assert_eq!(
        session(&mut client_c, sid_a).status,
        SessionStatus::Running,
        "copied home must preserve (not settle) foreign-owned running row"
    );
    let mc_c: ModelControlStatusReport =
        client_c.read("GetModelControlStatus", json!({ "recent_limit": 8 }));
    assert!(
        mc_c.active_invocations.iter().any(|i| i.record.id == inv_a),
        "copied home must preserve foreign invocation {inv_a}: {mc_c:?}"
    );
    let health_c = client_c
        .call("GetHealthStatus", Value::Null)
        .expect("health C");
    let preserved_list = health_c["startup_recovery_preserved_sessions"]
        .as_array()
        .expect("startup_recovery_preserved_sessions array");
    assert!(
        preserved_list
            .iter()
            .any(|p| p["session_id"].as_str() == Some(&sid_a.to_string())),
        "GetHealthStatus must name preserved session {sid_a}: {health_c}"
    );

    // InterruptSession on C while A's turn is STILL live must refuse fail-closed
    // (`startup_recovery_preserved`) and NOT touch A!
    let err_while_live = client_c
        .call("InterruptSession", json!({ "session_id": sid_a }))
        .expect_err("InterruptSession on C while A still runs");
    assert_eq!(
        err_while_live.data.expect("data")["code"],
        "startup_recovery_preserved"
    );
    assert!(process_alive(&pid_a));

    // 2. Release Daemon A's turn so A completes cleanly and its scope clears.
    std::fs::write(a_dir.join("bin/release"), b"").expect("release A");
    wait_for_status(&mut client_a, sid_a, SessionStatus::Completed);
    // Remove the stub scope directory left by systemd-run.stub once pid_a exits.
    for entry in std::fs::read_dir(&slice_dir).expect("read slice") {
        let entry = entry.expect("entry");
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(&format!("seed-worker-{inv_a}-"))
        {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }

    // Now W2 on-demand recovery + #9522 review 2 BLOCKER regression test:
    // Start a second live turn `sid_c_live` on Daemon C BEFORE calling
    // InterruptSession on preserved `sid_a`. On-demand recovery MUST settle
    // `sid_a` and close ONLY `inv_a` while leaving Daemon C's own live turn
    // `sid_c_live` (and its provider PID + active invocation) completely alive!
    let sid_c_live = launch(
        &mut client_c,
        "FAKE_CLAUDE_HOLD live turn on C across on-demand recovery",
        &c_dir.join("work"),
    );
    wait_for(
        "Daemon C live turn running before on-demand recovery",
        || {
            (poll(&mut client_c, sid_c_live, None).len() >= 3
                && session(&mut client_c, sid_c_live).status == SessionStatus::Running)
                .then_some(())
        },
    );
    let pid_c_live = read_file(&c_dir.join("bin"), "pid-1.txt");
    assert!(
        process_alive(&pid_c_live),
        "Daemon C live turn provider pid {pid_c_live} must be alive"
    );
    let mc_c_before: ModelControlStatusReport =
        client_c.read("GetModelControlStatus", json!({ "recent_limit": 8 }));
    let inv_c_live = mc_c_before
        .active_invocations
        .iter()
        .find(|i| i.record.owner.session_id == Some(sid_c_live))
        .expect("active inv_c_live")
        .record
        .id;

    // InterruptSession on C (WITHOUT restarting C!) re-checks, settles sid_a,
    // closes ONLY inv_a, and MUST NOT kill `pid_c_live`!
    client_c
        .call("InterruptSession", json!({ "session_id": sid_a }))
        .expect("InterruptSession recovers preserved session once scope cleared");
    let settled_c = session(&mut client_c, sid_a);
    assert_eq!(settled_c.status, SessionStatus::Interrupted);
    assert_eq!(
        settled_c.stop_reason.as_deref(),
        Some("daemon_died_turn_cut_off")
    );
    assert!(
        process_alive(&pid_c_live),
        "BLOCKER: on-demand recovery of {sid_a} killed Daemon C's own live turn provider pid {pid_c_live}!"
    );
    assert_eq!(
        session(&mut client_c, sid_c_live).status,
        SessionStatus::Running,
        "BLOCKER: on-demand recovery disturbed Daemon C's own live turn {sid_c_live}"
    );
    let mc_c_after: ModelControlStatusReport =
        client_c.read("GetModelControlStatus", json!({ "recent_limit": 8 }));
    assert!(
        !mc_c_after
            .active_invocations
            .iter()
            .any(|i| i.record.id == inv_a),
        "inv_a should be closed after on-demand recovery: {mc_c_after:?}"
    );
    assert!(
        mc_c_after
            .active_invocations
            .iter()
            .any(|i| i.record.id == inv_c_live),
        "inv_c_live must stay active across on-demand recovery: {mc_c_after:?}"
    );

    // Release Daemon C's live turn and confirm it completes cleanly, then
    // ContinueSession on recovered `sid_a` also works without restarting C.
    std::fs::write(c_dir.join("bin/release"), b"").expect("release C");
    wait_for_status(&mut client_c, sid_c_live, SessionStatus::Completed);
    for entry in std::fs::read_dir(&slice_dir).expect("read slice") {
        let entry = entry.expect("entry");
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(&format!("seed-worker-{inv_c_live}-"))
        {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
    let mc_c_settled: ModelControlStatusReport =
        client_c.read("GetModelControlStatus", json!({ "recent_limit": 8 }));
    assert!(
        mc_c_settled.active_invocations.is_empty(),
        "{mc_c_settled:?}"
    );
    client_c
        .call(
            "ContinueSession",
            json!({ "session_id": sid_a, "query": "continue after on-demand recovery" }),
        )
        .expect("continue on C after on-demand recovery");
    wait_for_status(&mut client_c, sid_a, SessionStatus::Completed);

    // 3. W2: Starting/Running row with model_invocation_id = NULL is NOT settled
    //    when a live foreign scope carries SEED_SESSION_ID == sid_b.
    assert!(send_ctl("start b").starts_with("STARTED b "));
    wait_socket(&b_dir);
    let mut client_b = Client::connect(&b_sock);
    run_unfenced(&mut client_b);
    let sid_b = launch(
        &mut client_b,
        "FAKE_CLAUDE_HOLD live uninvoked foreign",
        &b_dir.join("work"),
    );
    wait_for("B turn running", || {
        (poll(&mut client_b, sid_b, None).len() >= 3
            && session(&mut client_b, sid_b).status == SessionStatus::Running)
            .then_some(())
    });
    let pid_b = read_file(&b_dir.join("bin"), "pid-1.txt");
    assert!(process_alive(&pid_b));

    drop(client_c);
    assert!(send_ctl("stop c").starts_with("STOPPED c "));
    let b_row_template = session(&mut client_b, sid_b);
    {
        let store =
            rsid_store::store::Store::open(&c_dir.join("home/seed.db")).expect("open C store");
        let mut fake_row = b_row_template.clone();
        fake_row.id = sid_b;
        fake_row.working_dir = c_dir.join("work");
        fake_row.status = SessionStatus::Running;
        store
            .insert_session(&fake_row)
            .expect("insert uninvoked row");
        store
            .update_session_status(sid_b, SessionStatus::Running)
            .expect("mark running");
        assert_eq!(store.session_model_invocation_id(sid_b).unwrap(), None);
    }
    assert!(send_ctl("start c").starts_with("STARTED c "));
    wait_socket(&c_dir);
    let mut client_c = Client::connect(&c_sock);
    assert!(
        process_alive(&pid_b),
        "uninvoked row recovery must not kill foreign daemon B's provider"
    );
    let c_stderr_diag = std::fs::read_to_string(c_dir.join("seedd.stderr")).unwrap_or_default();
    assert_eq!(
        session(&mut client_c, sid_b).status,
        SessionStatus::Running,
        "W2: Running row with model_invocation_id=NULL must be preserved while live foreign scope runs (pid_b={pid_b})\nc_stderr:\n{c_stderr_diag}"
    );

    // 4. W2: Hard start-up recovery error refuses to bind the socket or serve.
    std::fs::create_dir_all(d_dir.join("home")).expect("d home");
    {
        let mut store =
            rsid_store::store::Store::open(&d_dir.join("home/seed.db")).expect("open D store");
        let bad_sid = Uuid::new_v4();
        let mut row = b_row_template;
        row.id = bad_sid;
        row.working_dir = d_dir.join("work");
        row.status = SessionStatus::Completed;
        store.insert_session(&row).expect("insert");
        let _ = store
            .queue_operator_message(bad_sid, "will fail reconcile", "k-bad")
            .expect("queue");
        let _ = store.claim_operator_message(bad_sid).expect("claim");
    }
    {
        let conn = rusqlite::Connection::open(d_dir.join("home/seed.db")).expect("raw open D");
        conn.execute_batch(
            "CREATE TRIGGER test_fail_startup_reconcile BEFORE UPDATE ON operator_messages
             BEGIN SELECT RAISE(ABORT, 'injected_startup_recovery_failure'); END;",
        )
        .expect("create fail trigger");
    }
    let exit_reply = send_ctl("run_expect_fail d");
    assert!(
        !exit_reply.contains("EXITED d 0"),
        "W2: daemon must exit non-zero on hard recovery error: {exit_reply}"
    );
    assert!(
        !d_dir.join("home/daemon.sock").exists(),
        "W2: daemon must not bind socket when start-up recovery fails"
    );
    let d_stderr = std::fs::read_to_string(d_dir.join("seedd.stderr")).unwrap_or_default();
    assert!(
        d_stderr.contains("start-up recovery failed; refusing to serve"),
        "W2: expected clear refusal line on stderr:\n{d_stderr}"
    );

    // Clean up all daemons.
    std::fs::write(b_dir.join("bin/release"), b"").expect("release B");
    drop(client_a);
    drop(client_b);
    drop(client_c);
    assert!(send_ctl("stop a").starts_with("STOPPED a "));
    assert!(send_ctl("stop b").starts_with("STOPPED b "));
    assert!(send_ctl("stop c").starts_with("STOPPED c "));
    let _ = writeln!(ctl_in, "quit");
    let _ = ctl_in.flush();
    drop(ctl_in);
    let _ = host.wait();
}

/// #9522 review W3 (`opmsg_uncertain_wedges_queue`):
/// 1. Pre-spawn spawn refusal (`worker_fs_isolation = enforce`): provider never
///    starts, so the message goes back to `queued` with `hold_reason` (NOT
///    `uncertain`), and delivers automatically on the next attempt once
///    `UpdateDaemonConfig` switches `worker_fs_isolation = off`.
/// 2. Genuine `uncertain` message (post-spawn failure) holds later queued
///    messages until the operator dismisses it via `WithdrawOperatorMessage`,
///    which transitions it to `withdrawn` and immediately delivers the next row.
/// 3. Session with no `claude_session_id` refuses `QueueOperatorMessage` up
///    front, and any pre-existing queued row is retired `undeliverable` once
///    (ending any 2 s claim-and-requeue loop).
#[test]
fn operator_message_pre_spawn_refusal_retries_uncertain_dismiss_unblocks_and_undeliverable_retires()
{
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "opmsg-w3");
    let mut client = one.client();
    run_unfenced(&mut client);
    let db_path = one.home.join("seed.db");

    // 1. Launch clean session (records claude_session_id), then switch fence ON
    //    so spawning a follow-up is refused pre-spawn (`worker_fs_isolation_unsupported`).
    let s1 = launch(&mut client, "initial clean turn", &one.work);
    wait_for_status(&mut client, s1, SessionStatus::Completed);
    assert_eq!(provider_calls(&one.bin), 1);

    client
        .call(
            "UpdateDaemonConfig",
            json!({ "field": "worker_fs_isolation", "value": "enforce" }),
        )
        .expect("re-enable enforce");

    let m1: OperatorMessageView = client.read(
        "QueueOperatorMessage",
        json!({
            "session_id": s1,
            "content": "deferred before spawn then delivered",
            "idempotency_key": "w3-prespawn",
        }),
    );
    // Wait until the dispatcher attempts delivery, hits the pre-spawn refusal,
    // and returns m1 back to `queued` with `hold_reason` (NEVER `uncertain`!).
    wait_for("m1 returned to queued with hold_reason", || {
        let msgs: Vec<OperatorMessageView> =
            client.read("ListOperatorMessages", json!({ "session_id": s1 }));
        msgs.iter()
            .find(|m| m.id == m1.id)
            .filter(|m| m.state == "queued" && m.hold_reason.is_some())
            .cloned()
    });
    assert_eq!(
        provider_calls(&one.bin),
        1,
        "refused spawn must not have run the provider"
    );

    // Operator switches fence off via UpdateDaemonConfig -> m1 is delivered on
    // the very next attempt without restarting seedd!
    run_unfenced(&mut client);
    wait_for("m1 delivered on next attempt", || {
        let msgs: Vec<OperatorMessageView> =
            client.read("ListOperatorMessages", json!({ "session_id": s1 }));
        let delivered = msgs
            .iter()
            .find(|m| m.id == m1.id)
            .is_some_and(|m| m.state == "delivered");
        (delivered && session(&mut client, s1).status == SessionStatus::Completed).then_some(())
    });
    assert_eq!(provider_calls(&one.bin), 2);

    // 2. Genuine post-spawn error (after atomic T commits Starting + effect_possible
    //    and provider spawns, transitioning Starting -> Running fails) -> m2 settles
    //    `uncertain`, holding m3; WithdrawOperatorMessage(m2) dismisses `uncertain` ->
    //    `withdrawn`, unblocking and delivering m3 automatically.
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open db");
        conn.execute_batch(
            "CREATE TRIGGER test_abort_w3_post_spawn BEFORE UPDATE OF status ON sessions
             WHEN NEW.status = 'Running'
             BEGIN SELECT RAISE(ABORT, 'injected_w3_post_spawn_error'); END;",
        )
        .expect("create trigger");
    }
    let m2: OperatorMessageView = client.read(
        "QueueOperatorMessage",
        json!({
            "session_id": s1,
            "content": "will fail post-spawn",
            "idempotency_key": "w3-uncertain",
        }),
    );
    let m3: OperatorMessageView = client.read(
        "QueueOperatorMessage",
        json!({
            "session_id": s1,
            "content": "queued behind uncertain",
            "idempotency_key": "w3-after-uncertain",
        }),
    );
    wait_for("m2 settled uncertain", || {
        let msgs: Vec<OperatorMessageView> =
            client.read("ListOperatorMessages", json!({ "session_id": s1 }));
        msgs.iter()
            .find(|m| m.id == m2.id)
            .is_some_and(|m| m.state == "uncertain")
            .then_some(())
    });
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open db");
        conn.execute_batch("DROP TRIGGER test_abort_w3_post_spawn;")
            .expect("drop trigger");
    }
    std::thread::sleep(Duration::from_millis(300));
    let msgs_before: Vec<OperatorMessageView> =
        client.read("ListOperatorMessages", json!({ "session_id": s1 }));
    assert_eq!(
        msgs_before
            .iter()
            .find(|m| m.id == m3.id)
            .map(|m| m.state.as_str()),
        Some("queued"),
        "m3 must stay queued behind uncertain m2 until operator dismisses m2"
    );

    let dismissed: OperatorMessageView =
        client.read("WithdrawOperatorMessage", json!({ "message_id": m2.id }));
    assert_eq!(dismissed.state, "withdrawn");
    wait_for("m3 unblocked and delivered after dismissing m2", || {
        let msgs: Vec<OperatorMessageView> =
            client.read("ListOperatorMessages", json!({ "session_id": s1 }));
        let delivered = msgs
            .iter()
            .find(|m| m.id == m3.id)
            .is_some_and(|m| m.state == "delivered");
        (delivered && session(&mut client, s1).status == SessionStatus::Completed).then_some(())
    });

    // 3. Session with no `claude_session_id` refuses QueueOperatorMessage up
    //    front, and a pre-existing queued row retires cleanly to `undeliverable`.
    client
        .call(
            "UpdateDaemonConfig",
            json!({ "field": "worker_fs_isolation", "value": "enforce" }),
        )
        .expect("re-enable enforce");
    let _ = client
        .call(
            "LaunchSession",
            launch_params_with_model("will fail pre-spawn", &one.work, "fake-model"),
        )
        .expect_err("launch refused under enforce");
    let sessions: Vec<Session> = client.read("ListSessions", Value::Null);
    let failed_sid = sessions
        .iter()
        .find(|s| s.id != s1)
        .expect("failed session row")
        .id;
    let refused = client
        .call(
            "QueueOperatorMessage",
            json!({
                "session_id": failed_sid,
                "content": "cannot resume",
                "idempotency_key": "w3-refused-direct",
            }),
        )
        .expect_err("QueueOperatorMessage refused on terminal session with no provider session id");
    assert_eq!(
        refused.data.expect("data")["code"],
        "continue_without_provider_session"
    );

    // Insert a pre-existing queued message (as if queued while Starting before
    // failing without init) and confirm the dispatcher retires it `undeliverable`
    // once instead of looping every 2s.
    let pre_id = {
        let mut store = rsid_store::store::Store::open(&db_path).expect("open store");
        store
            .queue_operator_message(failed_sid, "stranded pre-init", "w3-pre-init")
            .expect("queue directly")
            .id
    };
    wait_for("pre-init message retired undeliverable", || {
        let msgs: Vec<OperatorMessageView> =
            client.read("ListOperatorMessages", json!({ "session_id": failed_sid }));
        msgs.iter()
            .find(|m| m.id == pre_id)
            .filter(|m| {
                m.state == "undeliverable"
                    && m.undeliverable_reason.as_deref()
                        == Some("continue_without_provider_session")
            })
            .cloned()
    });
    assert!(one.stop().success());
}

/// Stand-in `claude` for lifecycle tests that run under `worker_fs_isolation = enforce`.
/// Writes nothing into its own `bin` directory (read-only under Landlock); keeps
/// its call counter inside `$TMPDIR` (the sandbox's private `.rsi-tmp`) and
/// reports `FACT`/`PROBE` lines through the conversation stream.
const FENCED_LIFECYCLE_CLAUDE: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
counter_file="${TMPDIR:-/tmp}/.fake-lifecycle-calls"
n=$(($(cat "$counter_file" 2>/dev/null || echo 0) + 1))
echo "$n" > "$counter_file"
native="fake-fenced-1"
prev=""
prompt=""
for arg in "$@"; do
  if [ "$prev" = "--resume" ]; then native="$arg"; fi
  case "$arg" in --resume=*) native="${arg#--resume=}";; esac
  prev="$arg"
  prompt="$arg"
done
case "$prompt" in *FAKE_CLAUDE_TRAP_INT*)
  trap '' INT;;
esac
say() {
  text=$(printf '%s' "$1" | tr '\r\n\t' '   ' | sed 's/\\/\\\\/g; s/"/\\"/g')
  printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"%s"}]}}\n' "$text"
}
printf '{"type":"system","subtype":"init","session_id":"%s","model":"fake-model","claude_code_version":"0.0.0-fake"}\n' "$native"
here="$(pwd)"
say "FACT call=$n"
say "FACT pid=$$"
say "FACT cwd=$here"
say "FACT no_new_privs=$(grep -s NoNewPrivs /proc/self/status | tr -d ' \t')"
if [ -x /usr/bin/sandbox-exec ]; then
  if /usr/bin/sandbox-exec -p '(version 1)(allow default)' /usr/bin/true 2>/dev/null; then say "FACT seatbelt=open"; else say "FACT seatbelt=confined"; fi
fi
if [ -r "$dir/decoy_path" ]; then
  decoy=$(cat "$dir/decoy_path")
  out=$(cat "$decoy" 2>&1 >/dev/null)
  if [ $? -eq 0 ]; then
    say "PROBE read $decoy => OK"
  else
    say "PROBE read $decoy => DENIED $out"
  fi
fi
case "$prompt" in *FAKE_CLAUDE_HOLD*)
  while [ ! -e "$dir/release" ]; do [ -d "$dir" ] || exit 1; sleep 0.05; done;;
esac
say "done (call $n): $prompt"
printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":7,"num_turns":1,"total_cost_usd":0.01,"result":"done","session_id":"%s"}\n' "$native"
"#;

/// #9526 item 3: under `worker_fs_isolation = enforce` (never switched off),
/// the fenced launch, queued operator messages (running + idle), and both
/// interrupts (`InterruptSession` with SIGINT escalation and
/// `InterruptSessionNow`) all run inside the kept fence and sandbox.
#[test]
fn under_enforce_fenced_launch_queued_message_and_interrupt_work() {
    if support::skip_if_already_seatbelt_confined(
        "under_enforce_fenced_launch_queued_message_and_interrupt_work",
    ) {
        return;
    }
    let scratch = disk_scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    // Short, so the macOS canary socket under this home stays under SUN_LEN (hub #9741).
    let mut one = Instance::start(&base, "fenced");
    one.install_provider(FENCED_LIFECYCLE_CLAUDE);
    let checkout = repository(&one.root.join("checkout"));

    // Plant an old-harness decoy outside any sandbox; readable/writable except
    // for the kernel fence.
    let moved = base.join("elsewhere").join("moved");
    std::fs::create_dir_all(&moved).expect("moved old home");
    std::fs::write(moved.join(["rsi", ".db"].concat()), b"decoy").expect("marker");
    let decoy_file = moved.join("vault.txt");
    std::fs::write(&decoy_file, b"decoy").expect("decoy");
    std::fs::write(one.bin.join("decoy_path"), decoy_file.display().to_string())
        .expect("decoy path");

    let mut client = one.client();
    let health = client.call("GetHealthStatus", Value::Null).expect("health");
    assert_eq!(health["worker_fs_isolation"]["mode"], "enforce");

    let assistant_lines = |client: &mut Client, sid: Uuid| -> Vec<String> {
        let events: Vec<ConversationEvent> =
            client.read("GetConversation", json!({ "session_id": sid }));
        events
            .into_iter()
            .filter(|e| e.event_type == EventType::Message && e.role == Some(Role::Assistant))
            .map(|e| e.content)
            .collect()
    };
    let last_fact = |lines: &[String], key: &str| -> Option<String> {
        let prefix = format!("FACT {key}=");
        lines
            .iter()
            .rev()
            .find_map(|l| l.strip_prefix(&prefix))
            .map(str::to_string)
    };
    let fenced_count = |client: &mut Client| -> (u64, u64) {
        let h = client.call("GetHealthStatus", Value::Null).expect("health");
        (
            h["worker_fs_isolation_sessions"]["fenced"]
                .as_u64()
                .expect("fenced"),
            h["worker_fs_isolation_sessions"]["unfenced"]
                .as_u64()
                .expect("unfenced"),
        )
    };

    // 1. Fenced launch in a git repository under `enforce`.
    let sid = launch(&mut client, "FAKE_CLAUDE_HOLD fenced turn 1", &checkout);
    let expected_sandbox = one.home.join("sandboxes").join(sid.to_string());
    let expected_denied_prefix = format!("PROBE read {} => DENIED", decoy_file.display());
    let turn1_lines = wait_for("fenced turn 1 probes emitted", || {
        let lines = assistant_lines(&mut client, sid);
        lines
            .iter()
            .any(|l| l.starts_with(&expected_denied_prefix))
            .then_some(lines)
    });
    assert_eq!(
        last_fact(&turn1_lines, "cwd").as_deref(),
        Some(expected_sandbox.to_string_lossy().as_ref())
    );
    assert_eq!(
        last_fact(&turn1_lines, support::CONFINED_FACT.0).as_deref(),
        Some(support::CONFINED_FACT.1)
    );
    assert!(
        turn1_lines
            .iter()
            .any(|l| l.starts_with(&expected_denied_prefix) && l.contains(support::FENCE_DENIAL)),
        "fence must deny decoy read: {turn1_lines:#?}"
    );
    assert_eq!(fenced_count(&mut client), (1, 0));

    // 2. Queue and edit an operator message while the fenced turn runs; once
    //    turn 1 settles, the message is delivered automatically, ALSO fenced.
    let m1: OperatorMessageView = client.read(
        "QueueOperatorMessage",
        json!({
            "session_id": sid,
            "content": "initial fenced queued",
            "idempotency_key": "fenced-op-1",
        }),
    );
    assert_eq!(m1.state, "queued");
    let m1_edited: OperatorMessageView = client.read(
        "EditOperatorMessage",
        json!({ "message_id": m1.id, "content": "edited fenced follow-up" }),
    );
    assert_eq!(m1_edited.content, "edited fenced follow-up");

    std::fs::write(one.bin.join("release"), b"").expect("release turn 1");
    wait_for("m1 delivered and fenced turn 2 completed", || {
        let msgs: Vec<OperatorMessageView> =
            client.read("ListOperatorMessages", json!({ "session_id": sid }));
        let delivered = msgs
            .iter()
            .find(|m| m.id == m1.id)
            .is_some_and(|m| m.state == "delivered");
        (delivered && session(&mut client, sid).status == SessionStatus::Completed).then_some(())
    });
    let after_t2 = assistant_lines(&mut client, sid);
    assert_eq!(last_fact(&after_t2, "call").as_deref(), Some("2"));
    assert_eq!(
        last_fact(&after_t2, support::CONFINED_FACT.0).as_deref(),
        Some(support::CONFINED_FACT.1)
    );
    assert!(
        after_t2
            .iter()
            .any(|l| l.contains("done (call 2):") && l.contains("edited fenced follow-up")),
        "{after_t2:#?}"
    );
    assert_eq!(fenced_count(&mut client), (0, 0));

    // Idle queued message starts fenced turn 3 immediately.
    let m2: OperatorMessageView = client.read(
        "QueueOperatorMessage",
        json!({
            "session_id": sid,
            "content": "idle fenced follow-up",
            "idempotency_key": "fenced-op-2",
        }),
    );
    wait_for("idle m2 delivered fenced", || {
        let msgs: Vec<OperatorMessageView> =
            client.read("ListOperatorMessages", json!({ "session_id": sid }));
        let delivered = msgs
            .iter()
            .find(|m| m.id == m2.id)
            .is_some_and(|m| m.state == "delivered");
        (delivered && session(&mut client, sid).status == SessionStatus::Completed).then_some(())
    });
    let after_t3 = assistant_lines(&mut client, sid);
    assert_eq!(last_fact(&after_t3, "call").as_deref(), Some("3"));
    assert_eq!(
        last_fact(&after_t3, support::CONFINED_FACT.0).as_deref(),
        Some(support::CONFINED_FACT.1)
    );

    // 3. InterruptSession under `enforce` with trapped SIGINT -> escalates to
    //    SIGKILL, stops provider, preserves queued message, then explicit
    //    ContinueSession resumes fenced and delivers the queued message.
    std::fs::remove_file(one.bin.join("release")).expect("re-arm hold");
    client
        .call(
            "ContinueSession",
            json!({
                "session_id": sid,
                "query": "FAKE_CLAUDE_TRAP_INT FAKE_CLAUDE_HOLD fenced interrupt",
            }),
        )
        .expect("continue fenced turn 4");
    let pid4 = wait_for("fenced turn 4 running with pid", || {
        let lines = assistant_lines(&mut client, sid);
        (last_fact(&lines, "call").as_deref() == Some("4"))
            .then(|| last_fact(&lines, "pid"))
            .flatten()
    });
    assert!(process_alive(&pid4), "fenced provider pid {pid4} alive");
    assert_eq!(fenced_count(&mut client), (1, 0));

    let m3: OperatorMessageView = client.read(
        "QueueOperatorMessage",
        json!({
            "session_id": sid,
            "content": "preserved across fenced interrupt",
            "idempotency_key": "fenced-op-3",
        }),
    );
    let reply = client
        .call(
            "InterruptSession",
            json!({ "session_id": sid, "pause_level": "soft" }),
        )
        .expect("InterruptSession on fenced turn");
    assert_eq!(reply, Value::Null);
    assert!(
        !process_alive(&pid4),
        "fenced provider pid {pid4} stayed alive after InterruptSession"
    );
    let settled = session(&mut client, sid);
    assert_eq!(settled.status, SessionStatus::Interrupted);
    assert_eq!(settled.stop_reason.as_deref(), Some("operator_interrupted"));
    assert_eq!(fenced_count(&mut client), (0, 0));
    std::thread::sleep(Duration::from_millis(300));
    let msgs: Vec<OperatorMessageView> =
        client.read("ListOperatorMessages", json!({ "session_id": sid }));
    assert_eq!(
        msgs.iter()
            .find(|m| m.id == m3.id)
            .map(|m| m.state.as_str()),
        Some("queued"),
        "queued message must stay queued across fenced interrupt"
    );

    std::fs::write(one.bin.join("release"), b"").expect("release");
    client
        .call(
            "ContinueSession",
            json!({ "session_id": sid, "query": "resume after fenced interrupt" }),
        )
        .expect("continue clears pause");
    wait_for("m3 delivered fenced after continue", || {
        let msgs: Vec<OperatorMessageView> =
            client.read("ListOperatorMessages", json!({ "session_id": sid }));
        let delivered = msgs
            .iter()
            .find(|m| m.id == m3.id)
            .is_some_and(|m| m.state == "delivered");
        (delivered && session(&mut client, sid).status == SessionStatus::Completed).then_some(())
    });
    let after_t6 = assistant_lines(&mut client, sid);
    assert_eq!(last_fact(&after_t6, "call").as_deref(), Some("6"));
    assert_eq!(
        last_fact(&after_t6, support::CONFINED_FACT.0).as_deref(),
        Some(support::CONFINED_FACT.1)
    );

    // 4. InterruptSessionNow under `enforce` kills immediately.
    std::fs::remove_file(one.bin.join("release")).expect("re-arm hold");
    client
        .call(
            "ContinueSession",
            json!({
                "session_id": sid,
                "query": "FAKE_CLAUDE_TRAP_INT FAKE_CLAUDE_HOLD fenced interrupt now",
            }),
        )
        .expect("continue fenced turn 7");
    let pid7 = wait_for("fenced turn 7 running with pid", || {
        let lines = assistant_lines(&mut client, sid);
        (last_fact(&lines, "call").as_deref() == Some("7"))
            .then(|| last_fact(&lines, "pid"))
            .flatten()
    });
    assert!(process_alive(&pid7));
    assert_eq!(fenced_count(&mut client), (1, 0));

    let started = Instant::now();
    let now_reply = client
        .call(
            "InterruptSessionNow",
            json!({ "session_id": sid, "confirmation": "INTERRUPT NOW" }),
        )
        .expect("InterruptSessionNow on fenced turn");
    assert_eq!(now_reply, json!({ "cancelled": true }));
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(!process_alive(&pid7));
    let settled = session(&mut client, sid);
    assert_eq!(settled.status, SessionStatus::Interrupted);
    assert_eq!(settled.stop_reason.as_deref(), Some("operator_interrupted"));
    assert_eq!(fenced_count(&mut client), (0, 0));
    assert!(one.stop().success());
}

#[cfg(unix)]
#[test]
fn codex_live_usage_survives_interrupt_and_is_not_double_counted() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = scratch();
    let base = scratch.path().canonicalize().unwrap();
    let mut one = Instance::start(&base, "codex-live-usage");
    let stub = r##"#!/bin/sh
case "${1:-}" in --version) echo 'codex-cli 0.1.0'; exit 0;; --help) exit 0;; esac
cat >/dev/null
dir=$(dirname "$0")
thread=c637e97a-e1da-4004-8e2a-ff4b63abfa40
mkdir -p "$CODEX_HOME/sessions"
printf '{"type":"session_meta","payload":{"id":"%s","cwd":"%s"}}\n' "$thread" "$PWD" > "$CODEX_HOME/sessions/rollout-$thread.jsonl"
echo '{"type":"thread.started","thread_id":"c637e97a-e1da-4004-8e2a-ff4b63abfa40"}'
echo '{"type":"turn.started"}'
if [ ! -f "$dir/no-usage" ]; then
 echo '{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":20,"output_tokens":10},"last_token_usage":{"input_tokens":100,"cached_input_tokens":20,"output_tokens":10,"total_tokens":110}}}}'
 echo '{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":250,"cached_input_tokens":50,"output_tokens":30},"last_token_usage":{"input_tokens":150,"cached_input_tokens":30,"output_tokens":20,"total_tokens":170}}}}'
fi
if [ -f "$dir/hold" ]; then
 touch "$dir/emitted"
 while :; do sleep 1; done
fi
echo '{"type":"item.completed","item":{"type":"agent_message","text":"done"}}'
if [ -f "$dir/no-usage" ]; then echo '{"type":"turn.completed"}'; else echo '{"type":"turn.completed","usage":{"input_tokens":250,"cached_input_tokens":50,"output_tokens":30}}'; fi
"##;
    let codex = one.bin.join("codex");
    std::fs::write(&codex, stub).unwrap();
    std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();
    support::staged::ready(&codex);
    let login = one.user_home.join(".codex");
    std::fs::create_dir_all(&login).unwrap();
    std::fs::write(login.join("auth.json"), "{}").unwrap();
    let mut client = one.client();
    run_unfenced(&mut client);
    let start = |client: &mut Client| -> Uuid {
        let mut params = launch_params_with_model("usage", &one.work, "fake-model");
        params["provider"] = json!(SessionProvider::Codex);
        let result: Value = client.read("LaunchSession", params);
        serde_json::from_value(result["session_id"].clone()).unwrap()
    };
    std::fs::write(one.bin.join("hold"), "").unwrap();
    let interrupted = start(&mut client);
    wait_for("live usage", || {
        (session(&mut client, interrupted).total_output_tokens == Some(30)).then_some(())
    });
    client
        .call(
            "InterruptSession",
            json!({"session_id": interrupted, "pause_level":"soft"}),
        )
        .unwrap();
    let row = session(&mut client, interrupted);
    assert_eq!(row.total_output_tokens, Some(30));
    assert_eq!(row.total_prompt_tokens, Some(250));
    let events = poll(&mut client, interrupted, None);
    assert!(!events.iter().any(|e| {
        e.content
            .contains("unrecognized stream event type \"codex_token_count\"")
    }));
    std::fs::remove_file(one.bin.join("hold")).unwrap();
    let complete = start(&mut client);
    let row = wait_for_status(&mut client, complete, SessionStatus::Completed);
    assert_eq!(row.total_output_tokens, Some(30));
    assert_eq!(row.total_prompt_tokens, Some(250));
    std::fs::write(one.bin.join("no-usage"), "").unwrap();
    let missing = start(&mut client);
    let row = wait_for_status(&mut client, missing, SessionStatus::Completed);
    assert_eq!(row.total_output_tokens, None);
    assert_eq!(row.total_prompt_tokens, None);
    assert!(one.stop().success());
}
