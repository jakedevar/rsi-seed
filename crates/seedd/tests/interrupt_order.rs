//! #9563. Exercise published slots, slow gate owners and recovery over
//! separate operator sockets. No in-process daemon or provider test hooks.
#![cfg(target_os = "linux")]

mod support;

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nix::libc;
use rsi_common::model_control::ModelInvocationStatus;
use rsi_common::types::SessionStatus;
use rsid_store::store::{Store, manager_actions::OperatorPause};
use serde_json::{Value, json};
use support::{Instance, disk_scratch, repository};
use uuid::Uuid;

const PROVIDER: &str = r#"#!/bin/sh
for arg in "$@"; do prompt="$arg"; done
echo "$$" >> .starts
echo '{"type":"system","subtype":"init","session_id":"native-test","claude_code_version":"0.0.0-fake"}'
echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"reply"}]}}'
case "$prompt" in
  HOLD*) exec sleep 60 ;;
  FINISH*) while [ ! -f .finish ]; do [ -d "$PWD" ] || exit 1; sleep 0.05; done ;;
  BLOCK*) : > BLOCKER ;;
esac
echo '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"reply","session_id":"native-test"}'
"#;

fn instance(base: &Path) -> Instance {
    let one = Instance::start(base, "interrupt");
    one.install_provider(&PROVIDER.replace("BLOCKER", &obstruction()));
    repository(&one.work);
    let master = one.user_home.join(".claude");
    fs::create_dir_all(&master).unwrap();
    fs::write(master.join("settings.json"), "{}").unwrap();
    let login = json!({"claudeAiOauth":{
        "accessToken":"decoy-access", "refreshToken":"decoy-refresh",
        "expiresAt":chrono::Utc::now().timestamp_millis() + 86_400_000,
        "scopes":["user:inference"], "subscriptionType":"max"
    }});
    fs::write(master.join(".credentials.json"), login.to_string()).unwrap();
    let health: Value = one.client().read("GetHealthStatus", Value::Null);
    assert_eq!(health["worker_fs_isolation"]["mode"], "enforce");
    one
}

fn obstruction() -> String {
    ["rsi", ".db"].concat()
}

fn sandbox(one: &Instance, id: Uuid) -> PathBuf {
    one.home.join("sandboxes").join(id.to_string())
}

fn starts(one: &Instance, id: Uuid) -> Vec<u32> {
    fs::read_to_string(sandbox(one, id).join(".starts"))
        .unwrap()
        .lines()
        .map(|pid| pid.parse().unwrap())
        .collect()
}

fn alive(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
        !matches!(
            s.rsplit_once(')').unwrap().1.trim_start().as_bytes()[0],
            b'Z' | b'X'
        )
    })
}

fn wait(what: &str, mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn send(one: &Instance, method: &str, params: Value) -> UnixStream {
    let mut stream = UnixStream::connect(&one.socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(21)))
        .unwrap();
    let request = one.operator_request(method, params);
    writeln!(stream, "{}", serde_json::to_string(&request).unwrap()).unwrap();
    stream
}

fn reply(stream: UnixStream) -> Value {
    let mut buf = String::new();
    BufReader::new(stream).read_line(&mut buf).unwrap();
    serde_json::from_str(&buf).unwrap()
}

fn pending(stream: &UnixStream, ms: i32) {
    let mut p = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: p points to one initialized entry for this open socket.
    assert_eq!(unsafe { libc::poll(&mut p, 1, ms) }, 0, "premature reply");
}

fn start(one: &Instance, query: &str) -> UnixStream {
    send(
        one,
        "LaunchSession",
        json!({
            "query":query,"working_dir":one.work,"provider":"Claude","model":"fake-model","tags":["seed-test"]
        }),
    )
}

fn launched(stream: UnixStream) -> Uuid {
    let r = reply(stream);
    assert!(r.get("error").is_none(), "{r}");
    serde_json::from_value(r["result"]["session_id"].clone()).unwrap()
}

fn running(one: &Instance, store: &Store, query: &str) -> Uuid {
    let id = launched(start(one, query));
    wait("native session", || {
        let row = store.get_session(id).unwrap().unwrap();
        row.status == SessionStatus::Running && row.claude_session_id.is_some()
    });
    id
}

fn settled(store: &Store, id: Uuid, status: SessionStatus) {
    wait("terminal row and closed invocation", || {
        let invocation = store.session_model_invocation_id(id).unwrap().unwrap();
        let record = store
            .load_model_invocation_record(invocation)
            .unwrap()
            .unwrap();
        store.get_session(id).unwrap().unwrap().status == status
            && matches!(
                record.status,
                ModelInvocationStatus::Completed
                    | ModelInvocationStatus::Failed
                    | ModelInvocationStatus::Cancelled
            )
    });
}

fn now(one: &Instance, id: Uuid) -> UnixStream {
    send(
        one,
        "InterruptSessionNow",
        json!({"session_id":id,"confirmation":"INTERRUPT NOW"}),
    )
}

fn queue(one: &Instance, id: Uuid) -> UnixStream {
    send(
        one,
        "QueueOperatorMessage",
        json!({"session_id":id,"content":"mail","idempotency_key":"mail"}),
    )
}

fn gate_free(one: &Instance) {
    one.client()
        .call(
            "UpdateDaemonConfig",
            json!({"field":"worker_fs_isolation","value":"enforce"}),
        )
        .unwrap();
}

// Like start_order.rs, hold the next read in the kernel and observe the
// lease break. Git opens config outside G. Provider setup opens settings in G.
fn lease(path: &Path) -> File {
    let f = File::options().write(true).open(path).unwrap();
    let fd = f.as_raw_fd();
    // SAFETY: fd remains open, and both fcntl operations take integers.
    unsafe {
        assert_eq!(libc::fcntl(fd, libc::F_SETLEASE, libc::F_WRLCK), 0);
        assert_eq!(libc::fcntl(fd, libc::F_SETOWN, 0), 0);
    }
    f
}

fn reader(f: &File) {
    wait("lease break", || {
        // SAFETY: the lease's descriptor is open.
        unsafe { libc::fcntl(f.as_raw_fd(), libc::F_GETLEASE) == libc::F_RDLCK }
    });
}

fn hold_spawn(one: &Instance, query: &str) -> (File, UnixStream) {
    let gate = lease(&one.user_home.join(".claude/settings.json"));
    let launch = start(one, query);
    reader(&gate);
    (gate, launch)
}

fn unconfirmed(r: &Value, id: Uuid, invocation: Uuid) {
    assert!(r.get("result").is_none(), "{r}");
    let data = &r["error"]["data"];
    assert_eq!(data["code"], "provider_stop_unconfirmed", "{r}");
    assert_eq!(data["pause_recorded"], true);
    assert_eq!(
        data["targets"],
        json!([{"session_id":id,"invocation_id":invocation,
        "state":"unknown","reason":data["detail"]}])
    );
}

#[test]
fn interrupt_during_dispatch() {
    for mail in [false, true] {
        let scratch = disk_scratch();
        let one = instance(scratch.path());
        let store = Store::open(&one.home.join("seed.db")).unwrap();
        let id = launched(start(&one, "prior"));
        settled(&store, id, SessionStatus::Completed);
        let first = store.session_model_invocation_id(id).unwrap();
        let open = lease(&one.work.join(".git/config"));
        let resume = (!mail).then(|| {
            send(
                &one,
                "ContinueSession",
                json!({"session_id":id,"query":"resume"}),
            )
        });
        if !mail {
            reader(&open);
        }
        assert_eq!(reply(queue(&one, id))["result"]["state"], "queued");
        reader(&open);
        let stop = now(&one, id);
        wait("durable pause during open", || {
            store.get_operator_pause(id).unwrap() == OperatorPause::Hard
        });
        pending(&stop, 0);
        gate_free(&one);
        drop(open);
        if let Some(attempt) = resume {
            assert_eq!(
                reply(attempt)["error"]["data"]["code"],
                "model_invocation_cancelled"
            );
        }
        assert_eq!(reply(stop)["result"], json!({"cancelled":true}));
        let rows = store.list_operator_messages(id).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].state, "queued");
        assert_eq!(store.session_model_invocation_id(id).unwrap(), first);
        assert_eq!(store.get_operator_pause(id).unwrap(), OperatorPause::Hard);
        assert_eq!(starts(&one, id).len(), 1);
    }
}

#[test]
fn pause_lost() {
    let scratch = disk_scratch();
    let one = instance(scratch.path());
    let store = Store::open(&one.home.join("seed.db")).unwrap();
    let id = running(&one, &store, "HOLD");
    let pid = starts(&one, id)[0];
    assert_eq!(reply(queue(&one, id))["result"]["state"], "queued");
    store.conn.execute_batch("CREATE TRIGGER reject_pause BEFORE INSERT ON daemon_settings
        WHEN NEW.key LIKE 'manager_operator_pause:%' BEGIN SELECT RAISE(ABORT,'pause denied'); END;").unwrap();
    let error = reply(now(&one, id));
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("pause denied"),
        "{error}"
    );
    assert_eq!(store.get_operator_pause(id).unwrap(), OperatorPause::None);
    assert!(alive(pid));
    // After the 2 s cap the same failed transaction must leave the turn
    // running and report the missing pause in the timeout payload.
    let (gate, launch) = hold_spawn(&one, "other session");
    let failed = reply(now(&one, id));
    assert!(failed.get("result").is_none(), "{failed}");
    let data = &failed["error"]["data"];
    assert_eq!(data["code"], "interrupt_gate_timeout", "{failed}");
    assert_eq!(data["pause_recorded"], false);
    assert!(
        data["detail"]
            .as_str()
            .unwrap()
            .contains("pause was not recorded")
    );
    assert_eq!(store.get_operator_pause(id).unwrap(), OperatorPause::None);
    assert!(alive(pid));
    drop(gate);
    launched(launch);
    store
        .conn
        .execute_batch("DROP TRIGGER reject_pause")
        .unwrap();
    assert_eq!(reply(now(&one, id))["result"], json!({"cancelled":true}));
    assert!(!alive(pid));
    settled(&store, id, SessionStatus::Interrupted);
    assert_eq!(store.get_operator_pause(id).unwrap(), OperatorPause::Hard);
    assert_eq!(store.list_operator_messages(id).unwrap()[0].state, "queued");
    assert_eq!(starts(&one, id).len(), 1);
}

#[test]
fn g_wait_timeout_unrecorded() {
    let scratch = disk_scratch();
    let one = instance(scratch.path());
    let store = Store::open(&one.home.join("seed.db")).unwrap();
    let idle = launched(start(&one, "idle"));
    settled(&store, idle, SessionStatus::Completed);
    let (gate, launch) = hold_spawn(&one, "HOLD");
    let id = store
        .load_sessions()
        .unwrap()
        .into_iter()
        .find(|row| row.id != idle)
        .unwrap()
        .id;
    assert!(!sandbox(&one, id).join(".starts").exists());
    let start = Instant::now();
    let preparing = send(&one, "InterruptSession", json!({"session_id":id}));
    let inactive = now(&one, idle);
    for (stream, target, code) in [
        (preparing, id, "interrupt_gate_timeout"),
        (inactive, idle, "session_not_running"),
    ] {
        let r = reply(stream);
        assert!(
            (1.8..5.0).contains(&start.elapsed().as_secs_f64()),
            "{r} {:?}",
            start.elapsed()
        );
        assert!(r.get("result").is_none(), "{r}");
        let data = &r["error"]["data"];
        assert_eq!(data["code"], code, "{r}");
        assert_eq!(data["pause_recorded"], false);
        assert!(
            data["detail"]
                .as_str()
                .unwrap()
                .contains("pause was not recorded")
        );
        assert_eq!(
            store.get_operator_pause(target).unwrap(),
            OperatorPause::None
        );
    }
    // A timed-out acquisition must not fire later when the gate opens.
    drop(gate);
    assert_eq!(launched(launch), id);
    gate_free(&one);
    wait("uncancelled start", || {
        store
            .get_session(id)
            .unwrap()
            .unwrap()
            .claude_session_id
            .is_some()
    });
    assert!(alive(starts(&one, id)[0]));
    assert_eq!(store.get_operator_pause(id).unwrap(), OperatorPause::None);
    assert_eq!(reply(now(&one, id))["result"], json!({"cancelled":true}));
}

#[test]
fn fu5_attached_live_turn_fallback() {
    let scratch = disk_scratch();
    let one = instance(scratch.path());
    let store = Store::open(&one.home.join("seed.db")).unwrap();
    let id = running(&one, &store, "HOLD");
    let pid = starts(&one, id)[0];
    let invocation = store.session_model_invocation_id(id).unwrap().unwrap();
    let (gate, launch) = hold_spawn(&one, "other session");
    let start = Instant::now();
    let stop = now(&one, id);
    let queued = queue(&one, id);
    wait("FU5 durable pause while another session holds G", || {
        store.get_operator_pause(id).unwrap() == OperatorPause::Hard
    });
    assert!((1.8..5.0).contains(&start.elapsed().as_secs_f64()));
    wait("external stand-in gone while G remains held", || {
        !alive(pid)
    });
    pending(&stop, 0);
    // Queue is still subject to the 8 s handler deadline. Neither the 15 s
    // stop nor the stalled launch is, and the queue write must not run late.
    assert_eq!(
        reply(queued)["error"]["data"]["code"],
        rsi_common::rpc::STORE_BUSY
    );
    let r = reply(stop);
    assert!(
        (14.5..18.0).contains(&start.elapsed().as_secs_f64()),
        "{r} {:?}",
        start.elapsed()
    );
    unconfirmed(&r, id, invocation);
    assert_eq!(
        store
            .load_model_invocation_record(invocation)
            .unwrap()
            .unwrap()
            .status,
        ModelInvocationStatus::Running
    );
    drop(gate);
    launched(launch);
    settled(&store, id, SessionStatus::Interrupted);
    assert!(store.list_operator_messages(id).unwrap().is_empty());
    assert_eq!(store.get_operator_pause(id).unwrap(), OperatorPause::Hard);
}

#[test]
fn final_commit_resamples_after_natural_exit() {
    let scratch = disk_scratch();
    let one = instance(scratch.path());
    let store = Store::open(&one.home.join("seed.db")).unwrap();
    let id = running(&one, &store, "FINISH");
    let dir = sandbox(&one, id);
    let marker = dir.join(".rsi-tmp/claude-config/.rsi-login-seeded");
    assert!(marker.is_file());
    let (gate, launch) = hold_spawn(&one, "other session");
    fs::write(dir.join(".finish"), "").unwrap();
    // Login removal is after a successful exit, before the final gate.
    wait("monitor reached cleanup", || !marker.try_exists().unwrap());
    assert!(!alive(starts(&one, id)[0]));
    let stop = send(
        &one,
        "InterruptSession",
        json!({"session_id":id,"pause_level":"soft"}),
    );
    wait("late pause", || {
        store.get_operator_pause(id).unwrap() == OperatorPause::Soft
    });
    pending(&stop, 0);
    drop(gate);
    let r = reply(stop);
    assert_eq!(r.get("result"), Some(&Value::Null), "{r}");
    launched(launch);
    settled(&store, id, SessionStatus::Interrupted);
    assert_eq!(
        store
            .get_session(id)
            .unwrap()
            .unwrap()
            .stop_reason
            .as_deref(),
        Some("operator_interrupted")
    );
}

#[test]
fn release_without_ledger_clearance_is_unconfirmed() {
    let scratch = disk_scratch();
    let one = instance(scratch.path());
    let store = Store::open(&one.home.join("seed.db")).unwrap();
    let id = running(&one, &store, "HOLD");
    let invocation = store.session_model_invocation_id(id).unwrap().unwrap();
    store
        .conn
        .execute_batch(
            "CREATE TRIGGER keep_active BEFORE UPDATE OF status ON model_invocations
        BEGIN SELECT RAISE(IGNORE); END;",
        )
        .unwrap();
    unconfirmed(&reply(now(&one, id)), id, invocation);
    assert!(!alive(starts(&one, id)[0]));
    assert_eq!(
        store
            .load_model_invocation_record(invocation)
            .unwrap()
            .unwrap()
            .status,
        ModelInvocationStatus::Running
    );
    store
        .conn
        .execute_batch("DROP TRIGGER keep_active")
        .unwrap();
}

fn open_writer(fifo: &Path) -> File {
    let mut writer = None;
    wait("scope reader", || {
        writer = File::options()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(fifo)
            .ok();
        writer.is_some()
    });
    writer.unwrap()
}

#[test]
fn f2_fu6_recovery_order() {
    let scratch = disk_scratch();
    let mut one = instance(scratch.path());
    let id = launched(start(&one, "BLOCK"));
    let preserved = |one: &Instance| {
        let health: Value = one.client().read("GetHealthStatus", Value::Null);
        health["startup_recovery_preserved_sessions"][0]["session_id"] == json!(id)
    };
    wait("preservation after blocked cleanup", || preserved(&one));
    assert!(one.stop().success());
    one.spawn();
    assert!(preserved(&one));
    fs::remove_file(sandbox(&one, id).join(obstruction())).unwrap();
    let store = Store::open(&one.home.join("seed.db")).unwrap();
    let invocation = store.session_model_invocation_id(id).unwrap().unwrap();
    let scope = one
        .root
        .join("cgroup-view")
        .join(rsi_common::identity::SLICE_PARENT)
        .join(rsi_common::identity::SLICE_WORKERS)
        .join("seed-worker-barrier.scope");
    fs::create_dir(&scope).unwrap();
    let fifo = scope.join("cgroup.procs");
    nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();

    // Pause is already visible on entry to the scope check, even when it
    // fails. A concurrent control takes G but cannot take this reservation.
    let first = send(
        &one,
        "InterruptSession",
        json!({"session_id":id,"pause_level":"soft"}),
    );
    let mut writer = open_writer(&fifo);
    assert_eq!(store.get_operator_pause(id).unwrap(), OperatorPause::Soft);
    gate_free(&one);
    assert_eq!(
        reply(now(&one, id))["error"]["data"]["code"],
        "session_turn_active"
    );
    writeln!(writer, "malformed").unwrap();
    drop(writer);
    let failed = reply(first);
    assert_eq!(
        failed["error"]["data"]["code"],
        "startup_recovery_preserved"
    );
    assert_eq!(failed["error"]["data"]["pause_recorded"], true);
    assert_eq!(store.get_operator_pause(id).unwrap(), OperatorPause::Soft);

    // Spend part of the 2 s budget before reservation, and hold G again
    // during the final write. Across both waits only one allowance applies.
    let (before, a) = hold_spawn(&one, "before reserve");
    let began = Instant::now();
    let second = now(&one, id);
    pending(&second, 850);
    assert_eq!(store.get_operator_pause(id).unwrap(), OperatorPause::Soft);
    drop(before);
    launched(a);
    let writer = open_writer(&fifo);
    assert_eq!(store.get_operator_pause(id).unwrap(), OperatorPause::Hard);
    let (after, b) = hold_spawn(&one, "before settlement");
    fs::remove_file(&fifo).unwrap();
    fs::remove_dir(&scope).unwrap();
    let final_wait = Instant::now();
    drop(writer);
    let result = reply(second);
    unconfirmed(&result, id, invocation);
    assert!(began.elapsed() >= Duration::from_millis(1850));
    assert!(
        final_wait.elapsed() < Duration::from_millis(1850),
        "second budget reset: {:?}",
        final_wait.elapsed()
    );
    assert_eq!(
        store.get_session(id).unwrap().unwrap().status,
        SessionStatus::Running
    );
    drop(after);
    launched(b);
    assert!(preserved(&one));
    assert_eq!(reply(now(&one, id))["result"], json!({"cancelled":true}));
    settled(&store, id, SessionStatus::Interrupted);
    assert!(!preserved(&one));
    assert_eq!(starts(&one, id).len(), 1);
}
