//! #9574 (Part 6 + Astra 6.3). Enforce-socket regressions for atomic continue
//! attempt transaction `T`, `F8`/`B1` durable & cached replay uncertainty,
//! both crash edges around `T`, Astra 6.3 pause-clear crash regression,
//! `continue_idempotency_key_conflict` / `continue_key_corrupt` /
//! `continue_duplicate` refusals, and lightweight `reserve_resume` parity.
#![cfg(target_os = "linux")]

mod support;

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nix::libc;
use rsi_common::model_control::ModelInvocationStatus;
use rsi_common::types::{EventType, Role, SessionStatus};
use rsid_store::store::{
    Store,
    manager_actions::OperatorPause,
    turns::{SessionResumeSummary, continue_setting_key},
};
use rsid_store_dag::prelude::MetricsStore;
use serde_json::{Value, json};
use support::{Instance, disk_scratch, repository};
use uuid::Uuid;

const PROVIDER: &str = r#"#!/bin/sh
for arg in "$@"; do prompt="$arg"; done
echo "$$" >> .starts
echo '{"type":"system","subtype":"init","session_id":"native-p6","claude_code_version":"0.0.0-fake"}'
printf '{"type":"assistant","message":{"id":"msg-%s","role":"assistant","content":[{"type":"text","text":"ok"}],"usage":{"input_tokens":10,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":5}}}\n' "$$"
case "$prompt" in
  HOLD*) exec sleep 60 ;;
esac
echo '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"ok","session_id":"native-p6","usage":{"input_tokens":10,"output_tokens":5}}'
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
    one.install_provider(PROVIDER);
    repository(&one.work);
    write_master_login(&one);
    let health: Value = one.client().read("GetHealthStatus", Value::Null);
    assert_eq!(health["worker_fs_isolation"]["mode"], "enforce");
    one
}

fn sandbox(one: &Instance, id: Uuid) -> PathBuf {
    one.home.join("sandboxes").join(id.to_string())
}

fn slice_dir(one: &Instance) -> PathBuf {
    one.root
        .join("cgroup-view")
        .join(rsi_common::identity::SLICE_PARENT)
        .join(rsi_common::identity::SLICE_WORKERS)
}

fn starts(one: &Instance, id: Uuid) -> Vec<u32> {
    fs::read_to_string(sandbox(one, id).join(".starts"))
        .map(|s| s.lines().filter_map(|l| l.trim().parse().ok()).collect())
        .unwrap_or_default()
}

fn wait(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(15);
    while Instant::now() < end {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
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

fn assert_ok_null(r: &Value) {
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(r.get("result"), Some(&Value::Null), "{r}");
}

fn launch(one: &Instance, query: &str) -> Uuid {
    let r = reply(send(
        one,
        "LaunchSession",
        json!({
            "query": query,
            "working_dir": one.work,
            "provider": "Claude",
            "model": "claude-opus-4-6",
            "effort": "max",
            "tags": ["part6"],
        }),
    ));
    assert!(r.get("error").is_none(), "{r}");
    serde_json::from_value(r["result"]["session_id"].clone()).unwrap()
}

fn settled(store: &Store, id: Uuid, want: SessionStatus) {
    wait(&format!("status {want:?}"), || {
        store.get_session(id).unwrap().map(|s| s.status) == Some(want)
    });
}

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

fn wait_lease_broken(file: &File) {
    wait("kernel lease break", || {
        // SAFETY: valid open fd; F_GETLEASE takes no argument.
        unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLEASE) == libc::F_RDLCK }
    });
}

fn preserved_entries(one: &Instance) -> Vec<Value> {
    let h: Value = one.client().read("GetHealthStatus", Value::Null);
    h["startup_recovery_preserved_sessions"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

#[test]
fn b1_cache_hit_in_flight_refusal_and_restart_durable_replay_under_enforce() {
    let scratch = disk_scratch();
    let mut one = instance(scratch.path(), "b1-replay");
    let store = Store::open(&one.home.join("seed.db")).unwrap();

    let id = launch(&one, "turn-1");
    settled(&store, id, SessionStatus::Completed);
    assert_eq!(starts(&one, id).len(), 1);

    // 1. In-flight BEFORE T commits MUST NOT acknowledge a duplicate caller.
    let open_gate = lease(&one.work.join(".git/config"));
    let p_inflight = json!({
        "session_id": id,
        "query": "turn-2",
        "idempotency_key": "k-b1",
    });
    let first = send(&one, "ContinueSession", p_inflight.clone());
    wait_lease_broken(&open_gate);

    let competing = reply(send(&one, "ContinueSession", p_inflight.clone()));
    assert_eq!(
        competing["error"]["data"]["code"], "session_turn_active",
        "in-flight pre-T continue must not acknowledge: {competing}"
    );
    assert_eq!(
        store.check_durable_continue_key(id, "k-b1", "any").unwrap(),
        None
    );

    // Release gate: first attempt commits T, attaches, and returns null.
    drop(open_gate);
    let first_reply = reply(first);
    assert_ok_null(&first_reply);
    settled(&store, id, SessionStatus::Completed);
    assert_eq!(starts(&one, id).len(), 2);
    let orig_inv = store.session_model_invocation_id(id).unwrap().unwrap();

    // 2. Cache hit replay returns turn_attempt_uncertain { invocation_id, replayed: true }.
    let cache_replay = reply(send(&one, "ContinueSession", p_inflight.clone()));
    assert_eq!(
        cache_replay["error"]["data"]["code"], "turn_attempt_uncertain",
        "{cache_replay}"
    );
    assert_eq!(
        cache_replay["error"]["data"]["invocation_id"],
        json!(orig_inv)
    );
    assert_eq!(cache_replay["error"]["data"]["replayed"], true);
    assert_eq!(starts(&one, id).len(), 2);

    // Changed prompt under same key refuses continue_idempotency_key_conflict.
    let conflict = reply(send(
        &one,
        "ContinueSession",
        json!({"session_id": id, "query": "different prompt", "idempotency_key": "k-b1"}),
    ));
    assert_eq!(
        conflict["error"]["data"]["code"], "continue_idempotency_key_conflict",
        "{conflict}"
    );

    // 3. Key check precedes status even while another turn is Running.
    let hold = reply(send(
        &one,
        "ContinueSession",
        json!({"session_id": id, "query": "HOLD turn-3", "idempotency_key": "k-hold"}),
    ));
    assert_ok_null(&hold);
    // #9591: wait for turn 3's stand-in shell to record `.starts` before
    // `one.stop()` kills it; faster `Store::open_seed` writes otherwise let
    // shutdown signal `bwrap` before the shell reaches line 3.
    wait("turn-3 running", || {
        store.get_session(id).unwrap().map(|s| s.status) == Some(SessionStatus::Running)
            && starts(&one, id).len() == 3
    });
    let live_replay = reply(send(&one, "ContinueSession", p_inflight.clone()));
    assert_eq!(
        live_replay["error"]["data"]["code"], "turn_attempt_uncertain",
        "{live_replay}"
    );
    assert_eq!(
        live_replay["error"]["data"]["invocation_id"],
        json!(orig_inv)
    );
    assert_eq!(live_replay["error"]["data"]["replayed"], true);

    // Stop cleanly and restart: durable Accepted replay still returns orig_inv with replayed=true.
    assert!(one.stop().success());
    one.spawn();
    let restart_replay = reply(send(&one, "ContinueSession", p_inflight));
    assert_eq!(
        restart_replay["error"]["data"]["code"], "turn_attempt_uncertain",
        "{restart_replay}"
    );
    assert_eq!(
        restart_replay["error"]["data"]["invocation_id"],
        json!(orig_inv)
    );
    assert_eq!(restart_replay["error"]["data"]["replayed"], true);
    assert_eq!(starts(&one, id).len(), 3);

    let restart_conflict = reply(send(
        &one,
        "ContinueSession",
        json!({"session_id": id, "query": "changed after restart", "idempotency_key": "k-b1"}),
    ));
    assert_eq!(
        restart_conflict["error"]["data"]["code"], "continue_idempotency_key_conflict",
        "{restart_conflict}"
    );
    assert!(one.stop().success());
}

#[test]
fn crash_edges_around_t_rollback_vs_post_t_prespawn_failure_and_crash_under_enforce() {
    let scratch = disk_scratch();
    let mut one = instance(scratch.path(), "crash-edges");
    let store = Store::open(&one.home.join("seed.db")).unwrap();

    let id = launch(&one, "turn-1");
    settled(&store, id, SessionStatus::Completed);
    let prior_inv = store.session_model_invocation_id(id).unwrap().unwrap();
    let prior_events = store.load_events(id).unwrap().len();
    store.set_operator_pause(id, OperatorPause::Hard).unwrap();
    assert_eq!(starts(&one, id).len(), 1);

    // --- Edge (a): T rolls back cleanly; prior terminal row, pause, and key stay untouched ---
    store
        .conn
        .execute_batch(
            "CREATE TRIGGER abort_t BEFORE INSERT ON conversation_events
             BEGIN SELECT RAISE(ABORT, 't_rollback_injected'); END;",
        )
        .unwrap();
    let edge_a = json!({"session_id": id, "query": "retryable", "idempotency_key": "k-edge-a"});
    let r_a = reply(send(&one, "ContinueSession", edge_a.clone()));
    assert!(
        r_a["error"]["message"]
            .as_str()
            .unwrap()
            .contains("t_rollback_injected"),
        "{r_a}"
    );
    assert_ne!(r_a["error"]["data"]["code"], "turn_attempt_uncertain");
    assert_eq!(
        store.get_session(id).unwrap().unwrap().status,
        SessionStatus::Completed
    );
    assert_eq!(
        store.session_model_invocation_id(id).unwrap(),
        Some(prior_inv)
    );
    assert_eq!(store.get_operator_pause(id).unwrap(), OperatorPause::Hard);
    assert_eq!(store.load_events(id).unwrap().len(), prior_events);
    assert_eq!(starts(&one, id).len(), 1);

    // Drop trigger: retrying the exact same key succeeds and clears pause.
    store.conn.execute_batch("DROP TRIGGER abort_t;").unwrap();
    let r_a2 = reply(send(&one, "ContinueSession", edge_a));
    assert_ok_null(&r_a2);
    settled(&store, id, SessionStatus::Completed);
    assert_eq!(store.get_operator_pause(id).unwrap(), OperatorPause::None);
    assert_eq!(starts(&one, id).len(), 2);

    // --- Edge (b1): T commits, then pre-spawn failure settles cut-off (never restores) ---
    fs::write(
        one.user_home.join(".claude/.credentials.json"),
        "{corrupt-login",
    )
    .unwrap();
    let edge_b1 = json!({"session_id": id, "query": "post-t-fail", "idempotency_key": "k-b1"});
    let r_b1 = reply(send(&one, "ContinueSession", edge_b1.clone()));
    assert_eq!(
        r_b1["error"]["data"]["code"], "turn_attempt_uncertain",
        "{r_b1}"
    );
    assert_eq!(r_b1["error"]["data"]["replayed"], false, "{r_b1}");
    let inv_b1: Uuid =
        serde_json::from_value(r_b1["error"]["data"]["invocation_id"].clone()).unwrap();
    let row_b1 = store.get_session(id).unwrap().unwrap();
    assert_eq!(row_b1.status, SessionStatus::Interrupted);
    assert!(
        row_b1
            .stop_reason
            .as_deref()
            .is_some_and(|s| s.starts_with("turn_cut_off:")),
        "{row_b1:?}"
    );
    assert_eq!(store.session_model_invocation_id(id).unwrap(), Some(inv_b1));
    let rec_b1 = store.load_model_invocation_record(inv_b1).unwrap().unwrap();
    assert_eq!(rec_b1.status, ModelInvocationStatus::Failed);
    assert_eq!(
        rec_b1.error_class.as_deref(),
        Some("provider_effect_uncertain")
    );
    assert_eq!(
        starts(&one, id).len(),
        2,
        "adapter failed before provider spawn"
    );

    // Restore valid login: replay in-memory and after restart both report inv_b1 + replayed=true.
    write_master_login(&one);
    let rep_b1_mem = reply(send(&one, "ContinueSession", edge_b1.clone()));
    assert_eq!(
        rep_b1_mem["error"]["data"]["code"],
        "turn_attempt_uncertain"
    );
    assert_eq!(rep_b1_mem["error"]["data"]["invocation_id"], json!(inv_b1));
    assert_eq!(rep_b1_mem["error"]["data"]["replayed"], true);

    assert!(one.stop().success());
    one.spawn();
    let rep_b1_disk = reply(send(&one, "ContinueSession", edge_b1));
    assert_eq!(
        rep_b1_disk["error"]["data"]["code"],
        "turn_attempt_uncertain"
    );
    assert_eq!(rep_b1_disk["error"]["data"]["invocation_id"], json!(inv_b1));
    assert_eq!(rep_b1_disk["error"]["data"]["replayed"], true);
    assert_eq!(starts(&one, id).len(), 2);

    // --- Edge (b2): T < SIGKILL < spawn reconciles cleanly at boot and replays uncertain ---
    let seed_gate = lease(&one.user_home.join(".claude/settings.json"));
    let edge_b2 = json!({"session_id": id, "query": "t-then-sigkill", "idempotency_key": "k-b2"});
    let _inflight = send(&one, "ContinueSession", edge_b2.clone());
    wait_lease_broken(&seed_gate);
    one.kill_hard();
    drop(seed_gate);

    // Directly inspect DB after hard crash between T and spawn.
    let crashed = store.get_session(id).unwrap().unwrap();
    assert_eq!(crashed.status, SessionStatus::Starting);
    let inv_b2 = store.session_model_invocation_id(id).unwrap().unwrap();
    assert_ne!(inv_b2, inv_b1);
    assert_eq!(starts(&one, id).len(), 2);

    // Boot reconciles Starting -> Interrupted (daemon_died_turn_cut_off) and closes inv_b2.
    one.spawn();
    let recovered = store.get_session(id).unwrap().unwrap();
    assert_eq!(recovered.status, SessionStatus::Interrupted);
    assert_eq!(
        recovered.stop_reason.as_deref(),
        Some("daemon_died_turn_cut_off")
    );
    assert_eq!(
        store
            .load_model_invocation_record(inv_b2)
            .unwrap()
            .unwrap()
            .status,
        ModelInvocationStatus::Failed
    );
    let rep_b2 = reply(send(&one, "ContinueSession", edge_b2));
    assert_eq!(
        rep_b2["error"]["data"]["code"], "turn_attempt_uncertain",
        "{rep_b2}"
    );
    assert_eq!(rep_b2["error"]["data"]["invocation_id"], json!(inv_b2));
    assert_eq!(rep_b2["error"]["data"]["replayed"], true);
    assert_eq!(starts(&one, id).len(), 2);
    assert!(one.stop().success());
}

#[test]
fn astra_6_3_pause_clear_crash_regression_blocks_older_queued_mail_under_enforce() {
    let scratch = disk_scratch();
    let mut one = instance(scratch.path(), "astra-6-3");
    let store = Store::open(&one.home.join("seed.db")).unwrap();

    // Launch a held turn, queue older mail while live, then InterruptSessionNow -> paused + queued mail.
    let id = launch(&one, "HOLD initial");
    wait("initial running", || {
        store.get_session(id).unwrap().map(|s| s.status) == Some(SessionStatus::Running)
    });
    let q = reply(send(
        &one,
        "QueueOperatorMessage",
        json!({"session_id": id, "content": "older queued mail", "idempotency_key": "q-older"}),
    ));
    assert_eq!(q["result"]["state"], "queued", "{q}");
    let stop = reply(send(
        &one,
        "InterruptSessionNow",
        json!({"session_id": id, "confirmation": "INTERRUPT NOW"}),
    ));
    assert_eq!(stop["result"], json!({"cancelled": true}), "{stop}");
    assert_eq!(store.get_operator_pause(id).unwrap(), OperatorPause::Hard);
    assert_eq!(starts(&one, id).len(), 1);

    // 1. Pre-T rollback MUST keep OperatorPause::Hard so older queued mail stays queued.
    store
        .conn
        .execute_batch(
            "CREATE TRIGGER abort_t_mail BEFORE INSERT ON conversation_events
             BEGIN SELECT RAISE(ABORT, 'pre_t_abort'); END;",
        )
        .unwrap();
    let pre_err = reply(send(
        &one,
        "ContinueSession",
        json!({"session_id": id, "query": "rolled-back", "idempotency_key": "k-pre-mail"}),
    ));
    assert!(
        pre_err["error"]["message"]
            .as_str()
            .unwrap()
            .contains("pre_t_abort")
    );
    assert_eq!(store.get_operator_pause(id).unwrap(), OperatorPause::Hard);
    store
        .conn
        .execute_batch("DROP TRIGGER abort_t_mail;")
        .unwrap();
    std::thread::sleep(Duration::from_millis(350));
    assert_eq!(store.list_operator_messages(id).unwrap()[0].state, "queued");
    assert_eq!(starts(&one, id).len(), 1);

    // 2. T commits (clearing pause + setting Starting with i), then crash before provider spawn
    //    with a stuck scope keeping the session Starting / preserved across boot -> older queued
    //    mail MUST NOT silently overtake the uncertain continuation while Starting / unsettled.
    let seed_gate = lease(&one.user_home.join(".claude/settings.json"));
    let explicit =
        json!({"session_id": id, "query": "explicit-continue", "idempotency_key": "k-astra"});
    let _inflight = send(&one, "ContinueSession", explicit.clone());
    wait_lease_broken(&seed_gate);

    let bogus_scope = slice_dir(&one).join("seed-worker-astra-bogus.scope");
    fs::create_dir_all(&bogus_scope).unwrap();
    fs::write(bogus_scope.join("cgroup.procs"), [0xff, 0xfe]).unwrap();
    one.kill_hard();
    drop(seed_gate);

    let crashed = store.get_session(id).unwrap().unwrap();
    assert_eq!(crashed.status, SessionStatus::Starting);
    assert_eq!(store.get_operator_pause(id).unwrap(), OperatorPause::None);
    let inv_a = store.session_model_invocation_id(id).unwrap().unwrap();
    assert_eq!(store.list_operator_messages(id).unwrap()[0].state, "queued");
    assert_eq!(starts(&one, id).len(), 1);

    one.spawn();
    assert!(
        preserved_entries(&one)
            .iter()
            .any(|e| e["session_id"] == json!(id) && e["invocation_id"] == json!(inv_a)),
        "expected Starting session preserved across boot"
    );
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        store.get_session(id).unwrap().unwrap().status,
        SessionStatus::Starting
    );
    assert_eq!(
        store.list_operator_messages(id).unwrap()[0].state,
        "queued",
        "older queued mail must not overtake uncertain Starting continuation"
    );
    assert_eq!(starts(&one, id).len(), 1);

    // Replay of k-astra while preserved still returns turn_attempt_uncertain (key before status).
    let rep = reply(send(&one, "ContinueSession", explicit));
    assert_eq!(
        rep["error"]["data"]["code"], "turn_attempt_uncertain",
        "{rep}"
    );
    assert_eq!(rep["error"]["data"]["invocation_id"], json!(inv_a));
    assert_eq!(rep["error"]["data"]["replayed"], true);

    // Clearing the bogus scope and recovering via InterruptSessionNow settles Interrupted + Hard pause.
    fs::remove_dir_all(&bogus_scope).unwrap();
    let rec = reply(send(
        &one,
        "InterruptSessionNow",
        json!({"session_id": id, "confirmation": "INTERRUPT NOW"}),
    ));
    assert_eq!(rec["result"], json!({"cancelled": true}), "{rec}");
    assert!(preserved_entries(&one).is_empty());
    assert_eq!(
        store.get_session(id).unwrap().unwrap().status,
        SessionStatus::Interrupted
    );
    assert_eq!(store.get_operator_pause(id).unwrap(), OperatorPause::Hard);
    assert_eq!(store.list_operator_messages(id).unwrap()[0].state, "queued");
    assert_eq!(starts(&one, id).len(), 1);
    assert!(one.stop().success());
}

#[test]
fn corrupt_key_duplicate_without_accepted_and_lightweight_resume_parity_under_enforce() {
    let scratch = disk_scratch();
    let mut one = instance(scratch.path(), "corrupt-dup-summary");
    let store = Store::open(&one.home.join("seed.db")).unwrap();

    let id = launch(&one, "turn-1");
    settled(&store, id, SessionStatus::Completed);
    let r2 = reply(send(
        &one,
        "ContinueSession",
        json!({"session_id": id, "query": "turn-2", "idempotency_key": "k-dup"}),
    ));
    assert_ok_null(&r2);
    settled(&store, id, SessionStatus::Completed);
    assert_eq!(starts(&one, id).len(), 2);

    // 1. Corrupt durable continue keys refuse fail-closed with continue_key_corrupt.
    store
        .set_daemon_setting(&continue_setting_key(id, "k-bad-json"), "{not-json")
        .unwrap();
    store
        .set_daemon_setting(
            &continue_setting_key(id, "k-bad-uuid"),
            r#"{"state":"accepted","fingerprint":"x","invocation_id":"not-a-uuid"}"#,
        )
        .unwrap();
    for bad in ["k-bad-json", "k-bad-uuid"] {
        let err = reply(send(
            &one,
            "ContinueSession",
            json!({"session_id": id, "query": "anything", "idempotency_key": bad}),
        ));
        assert_eq!(
            err["error"]["data"]["code"], "continue_key_corrupt",
            "expected continue_key_corrupt for {bad}: {err}"
        );
    }
    assert_eq!(starts(&one, id).len(), 2);

    // 2. AdmissionDecision::Duplicate without matching Accepted refuses continue_duplicate
    //    (never fabricates Accepted or returns null).
    store
        .conn
        .execute(
            "DELETE FROM daemon_settings WHERE key = ?1",
            [continue_setting_key(id, "k-dup")],
        )
        .unwrap();
    assert!(one.stop().success());
    one.spawn();
    let dup = reply(send(
        &one,
        "ContinueSession",
        json!({"session_id": id, "query": "turn-2", "idempotency_key": "k-dup"}),
    ));
    assert_eq!(
        dup["error"]["data"]["code"], "continue_duplicate",
        "Duplicate without Accepted must refuse continue_duplicate: {dup}"
    );
    assert_eq!(
        store
            .get_daemon_setting(&continue_setting_key(id, "k-dup"))
            .unwrap(),
        None,
        "continue_duplicate must never fabricate Accepted"
    );
    assert_eq!(starts(&one, id).len(), 2);

    // 3. Lightweight reserve_resume summary matches full load_events + load_turn_metrics parity
    //    and preserves monotonic event sequences and turn numbers on turn 3.
    let events_before = store.load_events(id).unwrap();
    let metrics_before = store.load_turn_metrics(id).unwrap();
    let summary = store.session_resume_summary(id).unwrap();
    assert_eq!(
        summary,
        SessionResumeSummary(
            events_before.last().map_or(0, |e| e.sequence) + 1,
            events_before
                .iter()
                .any(|e| matches!(e.event_type, EventType::Message | EventType::ToolUse)),
            metrics_before
                .iter()
                .map(|m| m.turn_number)
                .max()
                .unwrap_or(0),
        )
    );
    assert!(summary.1);
    assert!(summary.2 >= 2);

    let r3 = reply(send(
        &one,
        "ContinueSession",
        json!({"session_id": id, "query": "turn-3", "idempotency_key": "k-t3"}),
    ));
    assert_ok_null(&r3);
    settled(&store, id, SessionStatus::Completed);
    assert_eq!(starts(&one, id).len(), 3);

    let events_after = store.load_events(id).unwrap();
    let seqs: Vec<i32> = events_after.iter().map(|e| e.sequence).collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");
    assert!(
        events_after.iter().any(|e| e.sequence == summary.0
            && e.role == Some(Role::User)
            && e.content == "turn-3")
    );
    let metrics_after = store.load_turn_metrics(id).unwrap();
    assert!(
        metrics_after
            .iter()
            .map(|m| m.turn_number)
            .max()
            .unwrap_or(0)
            > summary.2
    );
    assert!(one.stop().success());
}
