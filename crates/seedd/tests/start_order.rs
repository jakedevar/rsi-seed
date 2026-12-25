//! #9561. Drive only the production socket, with isolated homes and an
//! enforced stand-in that records each external start in its own sandbox.
#![cfg(target_os = "linux")]

mod support;

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nix::libc;
use rsi_common::model_control::{ModelControlMode, ModelControlStatusReport};
use rsi_common::types::{Session, SessionStatus};
use rsid_store::store::{Store, manager_actions::OperatorPause};
use serde_json::{Value, json};
use support::{Client, Instance, disk_scratch, repository};
use uuid::Uuid;

const STAND_IN: &str = r#"#!/bin/sh
flag=omitted
for arg in "$@"; do
  case "$arg" in --model|--model=*) flag="$arg";; esac
done
printf '%s\n' "$flag" >> .starts
echo '{"type":"system","subtype":"init","session_id":"native-test","claude_code_version":"0.0.0-fake"}'
echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"reply"}]}}'
case "$arg" in *HOLD*) exec sleep 30;; esac
echo '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"reply","session_id":"native-test"}'
"#;

fn instance(base: &Path) -> Instance {
    let one = Instance::start(base, "order");
    one.install_provider(STAND_IN);
    repository(&one.work);
    let health: Value = one.client().read("GetHealthStatus", Value::Null);
    assert_eq!(health["worker_fs_isolation"]["mode"], "enforce");
    one
}

fn launch_params(one: &Instance, query: &str, model: &str) -> Value {
    json!({"query":query,"working_dir":one.work,"provider":"Claude","model":model,"tags":["seed-test"]})
}

fn launch(one: &Instance, query: &str, model: &str) -> Uuid {
    let reply: Value = one
        .client()
        .read("LaunchSession", launch_params(one, query, model));
    serde_json::from_value(reply["session_id"].clone()).unwrap()
}

fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_status(client: &mut Client, id: Uuid, status: SessionStatus) {
    wait_for(&format!("{id} {status:?}"), || {
        let row: Session = client.read("GetSession", json!({"session_id":id}));
        if row.status != status {
            return false;
        }
        if status == SessionStatus::Running {
            return row.claude_session_id.is_some();
        }
        // A terminal row can be read before the monitor closes admission.
        let ledger: ModelControlStatusReport = client.read("GetModelControlStatus", json!({}));
        !ledger
            .active_invocations
            .iter()
            .any(|v| v.record.owner.session_id == Some(id))
    });
}

fn receipts(one: &Instance, id: Uuid) -> PathBuf {
    one.home
        .join("sandboxes")
        .join(id.to_string())
        .join(".starts")
}

fn count(one: &Instance, id: Uuid) -> usize {
    fs::read_to_string(receipts(one, id))
        .unwrap()
        .lines()
        .count()
}

fn assert_idle(client: &mut Client, id: Uuid) {
    let err = client
        .call("InterruptSession", json!({"session_id":id}))
        .unwrap_err();
    assert_eq!(
        err.data.unwrap()["code"],
        "session_not_running",
        "{}",
        err.message
    );
}

fn send(one: &Instance, method: &str, params: Value) -> UnixStream {
    let mut stream = UnixStream::connect(&one.socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    writeln!(
        stream,
        "{}",
        serde_json::to_string(&one.operator_request(method, params)).unwrap()
    )
    .unwrap();
    stream
}

fn reply(stream: UnixStream) -> Value {
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

// As in fence::hold_after_seeding, the reader stays in the kernel until
// the test drops the lease. No daemon test hook or guessed allocation time.
fn hold_read(path: &Path) -> File {
    let file = File::options().write(true).open(path).unwrap();
    let fd = file.as_raw_fd();
    // SAFETY: fd is open and both operations take integer arguments.
    unsafe {
        assert_eq!(libc::fcntl(fd, libc::F_SETLEASE, libc::F_WRLCK), 0);
        assert_eq!(libc::fcntl(fd, libc::F_SETOWN, 0), 0);
    }
    file
}

fn wait_for_reader(file: &File) {
    wait_for("lease break", || {
        // SAFETY: file remains open and F_GETLEASE takes no argument.
        unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLEASE) == libc::F_RDLCK }
    });
}

#[test]
fn whitespace_model_is_absent_from_fresh_and_resumed_argv_and_admissions() {
    let scratch = disk_scratch();
    let one = instance(scratch.path());
    let mut client = one.client();
    let id = launch(&one, "first", "  \t ");
    wait_status(&mut client, id, SessionStatus::Completed);
    let store = Store::open(&one.home.join("seed.db")).unwrap();
    assert_eq!(store.get_session(id).unwrap().unwrap().model, None);
    // A legacy row may still contain the pre-normalization value.
    store
        .conn
        .execute(
            "UPDATE sessions SET model='   ' WHERE id=?1",
            [id.to_string()],
        )
        .unwrap();
    client
        .call("ContinueSession", json!({"session_id":id,"query":"resume"}))
        .unwrap();
    wait_status(&mut client, id, SessionStatus::Completed);
    assert_eq!(
        fs::read_to_string(receipts(&one, id)).unwrap(),
        "omitted\nomitted\n"
    );
    assert_eq!(store.get_session(id).unwrap().unwrap().model, None);
    let status: ModelControlStatusReport = client.read("GetModelControlStatus", json!({}));
    assert_eq!(status.recent_invocations.len(), 2);
    assert!(
        status
            .recent_invocations
            .iter()
            .all(|v| v.record.model.is_none())
    );
}

// m1777. StopAll's RPC is a later step. Change the durable mode directly
// in this isolated store while Git is stopped inside allocation.
#[test]
fn false_live_reservation_fresh_slot_precedes_row_and_stop_all_refuses_spawn() {
    let scratch = disk_scratch();
    let one = instance(scratch.path());
    let store = Store::open(&one.home.join("seed.db")).unwrap();
    let mut client = one.client();
    let lease = hold_read(&one.work.join(".git/config"));
    let launch = send(
        &one,
        "LaunchSession",
        launch_params(&one, "never", "fake-model"),
    );
    wait_for_reader(&lease);
    let status: ModelControlStatusReport = client.read("GetModelControlStatus", json!({}));
    assert_eq!(status.active_invocations.len(), 1);
    let active = &status.active_invocations[0].record;
    let id = active.owner.session_id.unwrap();
    assert!(store.get_session(id).unwrap().is_none());
    // Both need G. A competing resume sees a reserved slot even before
    // insertion, and changing isolation can finish during allocation.
    let err = client
        .call(
            "ContinueSession",
            json!({"session_id":id,"query":"competing"}),
        )
        .unwrap_err();
    assert_eq!(err.data.unwrap()["code"], "session_turn_active");
    client
        .call(
            "UpdateDaemonConfig",
            json!({"field":"worker_fs_isolation","value":"enforce"}),
        )
        .unwrap();
    store
        .set_model_control_mode(ModelControlMode::StopAll)
        .unwrap();
    drop(lease);

    let result = reply(launch);
    assert!(
        result["error"]["message"]
            .as_str()
            .unwrap()
            .contains("stop_all"),
        "{result}"
    );
    assert_eq!(
        store.get_session(id).unwrap().unwrap().status,
        SessionStatus::Failed
    );
    assert_eq!(
        store.session_model_invocation_id(id).unwrap(),
        Some(active.id)
    );
    assert!(!receipts(&one, id).exists());
    let status: ModelControlStatusReport = client.read("GetModelControlStatus", json!({}));
    assert!(status.active_invocations.is_empty());
    assert_idle(&mut client, id);
}

#[test]
fn stale_snapshot_and_interrupt_of_refused_continue() {
    let scratch = disk_scratch();
    let one = instance(scratch.path());
    let mut client = one.client();
    let id = launch(&one, "prior", "fake-model");
    wait_status(&mut client, id, SessionStatus::Completed);
    let store = Store::open(&one.home.join("seed.db")).unwrap();
    let prior = store.session_model_invocation_id(id).unwrap();
    store.set_operator_pause(id, OperatorPause::Hard).unwrap();

    // Hold a different launch in synchronous provider setup, inside G.
    let master = one.user_home.join(".claude");
    fs::create_dir_all(&master).unwrap();
    let settings = master.join("settings.json");
    fs::write(&settings, "{}").unwrap();
    let lease = hold_read(&settings);
    let other = send(
        &one,
        "LaunchSession",
        launch_params(&one, "other", "fake-model"),
    );
    wait_for_reader(&lease);
    let attempt = send(
        &one,
        "ContinueSession",
        json!({"session_id":id,"query":"do not send"}),
    );
    let mut poll = libc::pollfd {
        fd: attempt.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: poll points to one initialized entry for the open socket.
    assert_eq!(unsafe { libc::poll(&mut poll, 1, 200) }, 0);
    assert_eq!(store.get_operator_pause(id).unwrap(), OperatorPause::Hard);
    assert_idle(&mut client, id);
    // Simulate a competing edit after request arrival, before validation.
    store
        .update_session_status(id, SessionStatus::WaitingApproval)
        .unwrap();
    drop(lease);
    let other = reply(other);
    assert!(other["result"]["session_id"].is_string(), "{other}");
    let refused = reply(attempt);
    assert_eq!(
        refused["error"]["data"]["code"], "session_turn_active",
        "{refused}"
    );
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("WaitingApproval")
    );
    assert_eq!(
        store.get_session(id).unwrap().unwrap().status,
        SessionStatus::WaitingApproval
    );
    assert_eq!(store.get_operator_pause(id).unwrap(), OperatorPause::Hard);
    assert_eq!(store.session_model_invocation_id(id).unwrap(), prior);
    assert_eq!(count(&one, id), 1);
    // Part 13: InterruptSession clears a parked WaitingApproval wait; once
    // settled to Interrupted, a subsequent interrupt sees an idle session.
    client
        .call("InterruptSession", json!({"session_id":id}))
        .unwrap();
    assert_eq!(
        store.get_session(id).unwrap().unwrap().status,
        SessionStatus::Interrupted
    );
    assert_idle(&mut client, id);
    client
        .call(
            "ContinueSession",
            json!({"session_id":id,"query":"explicit"}),
        )
        .unwrap();
    wait_status(&mut client, id, SessionStatus::Completed);
    assert_eq!(store.get_operator_pause(id).unwrap(), OperatorPause::None);
    assert_ne!(store.session_model_invocation_id(id).unwrap(), prior);
    assert_eq!(count(&one, id), 2);
}

fn enqueue(client: &mut Client, id: Uuid, text: &str) -> Value {
    client.read(
        "QueueOperatorMessage",
        json!({"session_id":id,"content":text,"idempotency_key":text}),
    )
}

fn messages(client: &mut Client, id: Uuid) -> Vec<Value> {
    client.read("ListOperatorMessages", json!({"session_id":id}))
}

// q1519. A pause wins between the advisory dispatcher read and reservation.
// Replaying the original request must not lift it. A new idle send may.
#[test]
fn interrupt_pause_overwritten_claim_rechecks_pause_and_only_new_idle_send_resets_it() {
    let scratch = disk_scratch();
    let one = instance(scratch.path());
    let mut client = one.client();
    let id = launch(&one, "prior", "fake-model");
    wait_status(&mut client, id, SessionStatus::Completed);
    let store = Store::open(&one.home.join("seed.db")).unwrap();
    store
        .conn
        .execute_batch(
            "CREATE TRIGGER pause_on_claim AFTER UPDATE OF state ON operator_messages
         WHEN NEW.state='dispatching' BEGIN
           INSERT OR REPLACE INTO daemon_settings(key,value,updated_at)
           VALUES('manager_operator_pause:' || NEW.session_id, 'hard', NEW.updated_at);
         END;",
        )
        .unwrap();
    let first = enqueue(&mut client, id, "first mail");
    wait_for("claimed message deferred behind pause", || {
        store.get_operator_pause(id).unwrap() == OperatorPause::Hard
            && messages(&mut client, id)[0]["state"] == "queued"
    });
    store
        .conn
        .execute_batch("DROP TRIGGER pause_on_claim")
        .unwrap();
    assert_idle(&mut client, id);
    let replay = enqueue(&mut client, id, "first mail");
    assert_eq!(first["id"], replay["id"]);
    assert_eq!(store.get_operator_pause(id).unwrap(), OperatorPause::Hard);
    assert_eq!(count(&one, id), 1);
    enqueue(&mut client, id, "new mail");
    assert_eq!(store.get_operator_pause(id).unwrap(), OperatorPause::None);
    wait_for("two delivered messages", || {
        let rows = messages(&mut client, id);
        rows.len() == 2 && rows.iter().all(|row| row["state"] == "delivered")
    });
    wait_status(&mut client, id, SessionStatus::Completed);
    assert_eq!(count(&one, id), 3);
}

#[test]
fn interrupt_pause_overwritten_live_enqueue_stays_held_until_explicit_continue() {
    let scratch = disk_scratch();
    let one = instance(scratch.path());
    let mut client = one.client();
    let id = launch(&one, "HOLD", "fake-model");
    wait_status(&mut client, id, SessionStatus::Running);
    let store = Store::open(&one.home.join("seed.db")).unwrap();
    // The live enqueue arrives after durable pause, before cancellation.
    store.set_operator_pause(id, OperatorPause::Hard).unwrap();
    enqueue(&mut client, id, "live mail");
    assert_eq!(store.get_operator_pause(id).unwrap(), OperatorPause::Hard);
    client
        .call(
            "InterruptSessionNow",
            json!({"session_id":id,"confirmation":"INTERRUPT NOW"}),
        )
        .unwrap();
    wait_status(&mut client, id, SessionStatus::Interrupted);
    assert_eq!(messages(&mut client, id)[0]["state"], "queued");
    assert_eq!(count(&one, id), 1);
    client
        .call(
            "ContinueSession",
            json!({"session_id":id,"query":"explicit"}),
        )
        .unwrap();
    assert_eq!(store.get_operator_pause(id).unwrap(), OperatorPause::None);
    wait_for("live mail delivered", || {
        messages(&mut client, id)[0]["state"] == "delivered"
    });
    wait_status(&mut client, id, SessionStatus::Completed);
    assert_eq!(count(&one, id), 3);
}

#[test]
fn continued_open_holds_the_slot_but_allows_policy_changes_before_admission() {
    let scratch = disk_scratch();
    let one = instance(scratch.path());
    let mut client = one.client();
    let id = launch(&one, "first", "fake-model");
    wait_status(&mut client, id, SessionStatus::Completed);
    // The existing sandbox's open rechecks the origin before custody.
    let lease = hold_read(&one.work.join(".git/config"));
    let params = json!({"session_id":id,"query":"resume"});
    let attempt = send(&one, "ContinueSession", params.clone());
    wait_for_reader(&lease);
    let status: ModelControlStatusReport = client.read("GetModelControlStatus", json!({}));
    assert!(status.active_invocations.is_empty());
    let err = client.call("ContinueSession", params).unwrap_err();
    assert_eq!(err.data.unwrap()["code"], "session_turn_active");
    // Include isolation so the update itself must take G.
    client
        .call(
            "UpdateDaemonConfig",
            json!({"updates":[
                {"field":"worker_fs_isolation","value":"enforce"},
                {"field":"launch_model_allowlist","value":["claude-sonnet-5"]}
            ]}),
        )
        .unwrap();
    drop(lease);
    let result = reply(attempt);
    let denied = rsi_common::launch_allowlist::launch_model_refusal(
        &["claude-sonnet-5".to_owned()],
        Some("fake-model"),
    );
    assert!(
        result["error"]["message"]
            .as_str()
            .unwrap()
            .contains(&denied),
        "{result}"
    );
    assert_idle(&mut client, id);
    let status: ModelControlStatusReport = client.read("GetModelControlStatus", json!({}));
    assert!(status.active_invocations.is_empty());
    assert_eq!(status.recent_invocations.len(), 2);
    assert_eq!(count(&one, id), 1);
}

#[test]
fn resume_and_mail_refuse_a_changed_admission_before_the_adapter() {
    let scratch = disk_scratch();
    let one = instance(scratch.path());
    let mut client = one.client();
    let id = launch(&one, "first", "fake-model");
    wait_status(&mut client, id, SessionStatus::Completed);
    let store = Store::open(&one.home.join("seed.db")).unwrap();
    let prior = store.session_model_invocation_id(id).unwrap();
    // The ledger row remains admitted and running for this session. Its
    // tuple alone disagrees with the one about to be passed to the CLI.
    store
        .conn
        .execute_batch(
            "CREATE TRIGGER change_choice AFTER INSERT ON model_invocations
         WHEN NEW.purpose='session.continue.resume' BEGIN
           UPDATE model_invocations SET model='changed' WHERE id=NEW.id;
         END;",
        )
        .unwrap();
    let refusal = client
        .call(
            "ContinueSession",
            json!({"session_id":id,"query":"explicit"}),
        )
        .unwrap_err();
    assert_eq!(
        refusal.data.unwrap()["code"],
        "model_invocation_not_runnable"
    );
    assert_idle(&mut client, id);
    enqueue(&mut client, id, "mail");
    wait_for("requeue before any provider effect", || {
        let rows = messages(&mut client, id);
        rows[0]["state"] == "queued" && rows[0]["hold_reason"] == "model_invocation_not_runnable"
    });
    wait_for("failed admission closed", || {
        let status: ModelControlStatusReport = client.read("GetModelControlStatus", json!({}));
        status.active_invocations.is_empty()
    });
    assert_eq!(store.session_model_invocation_id(id).unwrap(), prior);
    assert_eq!(count(&one, id), 1);
}

#[test]
fn allocation_refusal_without_a_row_releases_the_slot_and_permit() {
    let scratch = disk_scratch();
    let one = instance(scratch.path());
    let mut client = one.client();
    let mut params = launch_params(&one, "requires git", "fake-model");
    params["sandbox"] = json!({});
    let plain = one.root.join("plain");
    fs::create_dir(&plain).unwrap();
    params["working_dir"] = json!(plain);
    let err = client.call("LaunchSession", params).unwrap_err();
    assert_eq!(err.data.unwrap()["code"], "launch_option_not_supported");
    let status: ModelControlStatusReport = client.read("GetModelControlStatus", json!({}));
    assert!(status.active_invocations.is_empty());
    let id = status.recent_invocations[0]
        .record
        .owner
        .session_id
        .unwrap();
    let rows: Vec<Session> = client.read("ListSessions", json!({}));
    assert!(rows.is_empty());
    let err = client
        .call(
            "ContinueSession",
            json!({"session_id":id,"query":"probe slot"}),
        )
        .unwrap_err();
    assert!(err.message.contains(&id.to_string()), "{}", err.message);
    assert!(
        err.data.is_none(),
        "a leaked slot would refuse session_turn_active"
    );
}
