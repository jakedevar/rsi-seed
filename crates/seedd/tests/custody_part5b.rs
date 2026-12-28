//! #9570 (Part 5b). Enforce-socket custody regressions:
//! - `mixed_scope`: unproven live PID in a worker scope beats owned PIDs (both orderings).
//! - `child_only_exit` + `stop_ack_without_confirmed_exit`: surviving `setsid` descendant
//!   holds finality and live interrupt confirmation until confirmed stopped, or preserves
//!   fail-closed on timeout.
//! - `orphan_failure_skipped`: `reap_capacity_orphans_checked` failure preserves instead
//!   of finalizing unmarked.
//! - `silent_ledger_noop`: SQLite `RAISE(IGNORE)` on `model_invocations` preserves instead
//!   of publishing terminal row status in both `finish_turn` and recovery.
//! - Boot stale-binding preservation + `restore_partial_binding` atomic restore and
//!   non-wedging recovery.
//! - `#9551` `F2b`: `invocation_id = None` preservation closes every running model
//!   invocation for `session_id` without disturbing live sibling turns.
#![cfg(target_os = "linux")]

mod support;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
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
echo '{"type":"system","subtype":"init","session_id":"native-5b","claude_code_version":"0.0.0-fake"}'
case "$prompt" in
  MIXED_HOLD*)
    setsid sleep 60 </dev/null >/dev/null 2>&1 &
    printf '%s\n' "$!" > .owned-pid
    env -i PATH=/usr/bin:/bin setsid sleep 60 </dev/null >/dev/null 2>&1 &
    printf '%s\n' "$!" > .unproven-pid
    ;;
  DESC_HOLD*)
    setsid sleep 60 </dev/null >/dev/null 2>&1 &
    printf '%s\n' "$!" > .desc-pid
    ;;
  BAD_ORPHAN*)
    SEED_SESSION_ID=not-a-uuid setsid sleep 60 </dev/null >/dev/null 2>&1 &
    printf '%s\n' "$!" > .bad-orphan-pid
    ;;
esac
echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"reply"}]}}'
case "$prompt" in
  HOLD*|MIXED_HOLD*|DESC_HOLD*|BAD_ORPHAN*|FINISH*)
    while [ ! -f .finish ]; do [ -d "$PWD" ] || exit 1; sleep 0.05; done ;;
esac
echo '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"reply","session_id":"native-5b"}'
"#;

const SYSTEMCTL_TRACKED: &str = r#"#!/bin/sh
root="__ROOT__"
slice="__SLICE__"
is_kill=0
unit=""
for arg in "$@"; do
  [ "$arg" = "kill" ] && is_kill=1
  unit="$arg"
done
if [ "$is_kill" = "1" ]; then
  printf '%s\n' "$unit" >> "$root/kill-log"
  if [ -f "$root/hold-kill" ]; then
    printf '%s\n' "$unit" > "$root/kill-entered"
    while [ -f "$root/hold-kill" ]; do sleep 0.05; done
  fi
  if [ -f "$root/block-kill" ]; then
    exit 0
  fi
  sdir="$slice/$unit"
  if [ -f "$sdir/cgroup.procs" ]; then
    while read -r pid; do
      [ -n "$pid" ] && kill -KILL "$pid" 2>/dev/null || true
    done < "$sdir/cgroup.procs"
  fi
  rm -rf "$sdir"
fi
exit 0
"#;

struct KillPidsOnDrop(Vec<i32>);

impl KillPidsOnDrop {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn track(&mut self, pid: u32) {
        self.0.push(i32::try_from(pid).expect("pid fits i32"));
    }
}

impl Drop for KillPidsOnDrop {
    fn drop(&mut self) {
        for &pid in &self.0 {
            // SAFETY: pid was spawned inside our own test sandbox.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
    }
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

fn slice_dir(one: &Instance) -> PathBuf {
    one.root
        .join("cgroup-view")
        .join(rsi_common::identity::SLICE_PARENT)
        .join(rsi_common::identity::SLICE_WORKERS)
}

fn install_tracked_systemctl(one: &Instance) {
    let body = SYSTEMCTL_TRACKED
        .replace("__ROOT__", one.root.to_str().unwrap())
        .replace("__SLICE__", slice_dir(one).to_str().unwrap());
    fs::write(one.root.join("systemctl.stub"), body).unwrap();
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

fn read_pid_file(path: &Path) -> u32 {
    wait(&format!("pid file {}", path.display()), || {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .is_some()
    });
    fs::read_to_string(path).unwrap().trim().parse().unwrap()
}

fn alive(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
        !matches!(
            s.rsplit_once(')').unwrap().1.trim_start().as_bytes()[0],
            b'Z' | b'X'
        )
    })
}

fn kill_and_wait_dead(pid: u32) {
    // SAFETY: pid belongs to our test sandbox.
    unsafe {
        libc::kill(i32::try_from(pid).unwrap(), libc::SIGKILL);
    }
    wait(&format!("pid {pid} dead"), || !alive(pid));
}

fn wait(what: &str, mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn send(one: &Instance, method: &str, params: Value) -> UnixStream {
    let mut stream = UnixStream::connect(&one.socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(25)))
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
    // SAFETY: p points to one initialized pollfd for this open socket.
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

fn preserved_entries(one: &Instance) -> Vec<Value> {
    let health: Value = one.client().read("GetHealthStatus", Value::Null);
    health["startup_recovery_preserved_sessions"]
        .as_array()
        .unwrap()
        .clone()
}

fn kill_log(one: &Instance) -> String {
    fs::read_to_string(one.root.join("kill-log")).unwrap_or_default()
}

#[test]
fn mixed_scope_unproven_pid_blocks_kill_and_preserves() {
    let scratch = disk_scratch();
    let one = instance(scratch.path(), "mixed");
    install_tracked_systemctl(&one);
    let store = Store::open(&one.home.join("seed.db")).unwrap();
    let mut cleanup = KillPidsOnDrop::new();

    let id = running(&one, &store, "MIXED_HOLD");
    let inv = store.session_model_invocation_id(id).unwrap().unwrap();
    let dir = sandbox(&one, id);
    let owned_pid = read_pid_file(&dir.join(".owned-pid"));
    let unproven_pid = read_pid_file(&dir.join(".unproven-pid"));
    cleanup.track(owned_pid);
    cleanup.track(unproven_pid);
    assert!(alive(owned_pid) && alive(unproven_pid));

    // Plant owned PID FIRST, unproven PID SECOND (the ordering that fooled
    // `if owned_matches > 0` before Part 5b).
    let unit = format!("seed-worker-{inv}-mixed.scope");
    let scope = slice_dir(&one).join(&unit);
    fs::create_dir_all(&scope).unwrap();
    fs::write(
        scope.join("cgroup.procs"),
        format!("{owned_pid}\n{unproven_pid}\n"),
    )
    .unwrap();

    // Live interrupt must NOT signal the mixed scope and must return unconfirmed.
    let stop1 = reply(now(&one, id));
    assert_eq!(
        stop1["error"]["data"]["code"], "provider_stop_unconfirmed",
        "{stop1}"
    );
    assert_eq!(stop1["error"]["data"]["pause_recorded"], true);
    assert!(
        !kill_log(&one).contains(&unit),
        "mixed scope was signalled!"
    );
    assert!(alive(owned_pid) && alive(unproven_pid));
    assert_eq!(
        store.get_session(id).unwrap().unwrap().status,
        SessionStatus::Running
    );
    assert_eq!(
        store
            .load_model_invocation_record(inv)
            .unwrap()
            .unwrap()
            .status,
        ModelInvocationStatus::Running
    );
    let entries = preserved_entries(&one);
    let entry = entries
        .iter()
        .find(|e| e["session_id"] == json!(id))
        .expect("mixed scope must preserve session");
    assert_eq!(entry["invocation_id"], json!(inv));
    assert!(
        entry["reason"]
            .as_str()
            .unwrap()
            .contains("lacks this home's SEED_PROCESS_OWNERSHIP_NAMESPACE"),
        "{entry}"
    );

    // Reverse ordering (unproven FIRST, owned SECOND) also refuses without signal.
    fs::write(
        scope.join("cgroup.procs"),
        format!("{unproven_pid}\n{owned_pid}\n"),
    )
    .unwrap();
    let stop2 = reply(now(&one, id));
    assert_eq!(
        stop2["error"]["data"]["code"], "startup_recovery_preserved",
        "{stop2}"
    );
    assert!(!kill_log(&one).contains(&unit));
    assert!(alive(owned_pid) && alive(unproven_pid));

    // Once the unproven PID exits, only the owned PID remains: recovery proves
    // ownership, signals the scope, kills owned_pid, and settles cleanly.
    kill_and_wait_dead(unproven_pid);
    fs::write(scope.join("cgroup.procs"), format!("{owned_pid}\n")).unwrap();
    let stop3 = reply(now(&one, id));
    assert_eq!(stop3["result"], json!({"cancelled":true}), "{stop3}");
    assert!(kill_log(&one).contains(&unit));
    wait("owned_pid killed by scope stop", || !alive(owned_pid));
    assert!(preserved_entries(&one).is_empty());
    settled(&store, id, SessionStatus::Interrupted);
}

#[test]
fn child_only_exit_and_stop_ack_require_descendant_clearance() {
    let scratch = disk_scratch();
    let one = instance(scratch.path(), "descendant");
    install_tracked_systemctl(&one);
    let store = Store::open(&one.home.join("seed.db")).unwrap();
    let mut cleanup = KillPidsOnDrop::new();

    // Part A (`child_only_exit`): immediate provider exits naturally while its
    // setsid descendant remains in the worker scope; blocked scope kill causes
    // timeout preservation instead of finalizing Completed.
    fs::write(one.root.join("block-kill"), b"").unwrap();
    let id1 = running(&one, &store, "DESC_HOLD");
    let inv1 = store.session_model_invocation_id(id1).unwrap().unwrap();
    let provider1 = starts(&one, id1)[0];
    let desc1 = read_pid_file(&sandbox(&one, id1).join(".desc-pid"));
    cleanup.track(desc1);
    let unit1 = format!("seed-worker-{inv1}-desc1.scope");
    let scope1 = slice_dir(&one).join(&unit1);
    fs::create_dir_all(&scope1).unwrap();
    fs::write(scope1.join("cgroup.procs"), format!("{desc1}\n")).unwrap();

    fs::write(sandbox(&one, id1).join(".finish"), b"").unwrap();
    wait("immediate provider child exited", || !alive(provider1));
    wait("scope kill attempted for surviving descendant", || {
        kill_log(&one).contains(&unit1)
    });
    assert!(alive(desc1));
    assert_eq!(
        store.get_session(id1).unwrap().unwrap().status,
        SessionStatus::Running
    );
    assert_eq!(
        store
            .load_model_invocation_record(inv1)
            .unwrap()
            .unwrap()
            .status,
        ModelInvocationStatus::Running
    );

    wait("preserved after scope clear timeout", || {
        preserved_entries(&one)
            .iter()
            .any(|e| e["session_id"] == json!(id1))
    });
    assert!(alive(desc1));
    assert_eq!(
        store.get_session(id1).unwrap().unwrap().status,
        SessionStatus::Running
    );
    assert_eq!(
        store
            .load_model_invocation_record(inv1)
            .unwrap()
            .unwrap()
            .status,
        ModelInvocationStatus::Running
    );

    // Unblock scope kill: InterruptSessionNow reaps descendant and settles.
    fs::remove_file(one.root.join("block-kill")).unwrap();
    let rec1 = reply(now(&one, id1));
    assert_eq!(rec1["result"], json!({"cancelled":true}), "{rec1}");
    wait("desc1 killed", || !alive(desc1));
    assert!(preserved_entries(&one).is_empty());
    settled(&store, id1, SessionStatus::Interrupted);

    // Part B (`stop_ack_without_confirmed_exit`): live InterruptSessionNow
    // MUST wait while descendant is still alive after provider child exit,
    // and confirm ONLY once the scope actually clears.
    fs::write(one.root.join("hold-kill"), b"").unwrap();
    let _ = fs::remove_file(one.root.join("kill-entered"));
    let id2 = running(&one, &store, "DESC_HOLD");
    let inv2 = store.session_model_invocation_id(id2).unwrap().unwrap();
    let provider2 = starts(&one, id2)[0];
    let desc2 = read_pid_file(&sandbox(&one, id2).join(".desc-pid"));
    cleanup.track(desc2);
    let unit2 = format!("seed-worker-{inv2}-desc2.scope");
    let scope2 = slice_dir(&one).join(&unit2);
    fs::create_dir_all(&scope2).unwrap();
    fs::write(scope2.join("cgroup.procs"), format!("{desc2}\n")).unwrap();

    let stop2 = now(&one, id2);
    wait("provider2 exited while scope kill holds", || {
        !alive(provider2) && one.root.join("kill-entered").is_file()
    });
    assert!(alive(desc2));
    pending(&stop2, 300);
    assert_eq!(
        store.get_session(id2).unwrap().unwrap().status,
        SessionStatus::Running
    );
    assert_eq!(
        store
            .load_model_invocation_record(inv2)
            .unwrap()
            .unwrap()
            .status,
        ModelInvocationStatus::Running
    );

    fs::remove_file(one.root.join("hold-kill")).unwrap();
    let stop2_reply = reply(stop2);
    assert_eq!(
        stop2_reply["result"],
        json!({"cancelled":true}),
        "{stop2_reply}"
    );
    assert!(!alive(desc2));
    assert!(preserved_entries(&one).is_empty());
    settled(&store, id2, SessionStatus::Interrupted);

    // Part C (`stop_ack_without_confirmed_exit` timeout): when scope kill fails
    // to clear descendant during InterruptSessionNow, reply is unconfirmed.
    fs::write(one.root.join("block-kill"), b"").unwrap();
    let id3 = running(&one, &store, "DESC_HOLD");
    let inv3 = store.session_model_invocation_id(id3).unwrap().unwrap();
    let desc3 = read_pid_file(&sandbox(&one, id3).join(".desc-pid"));
    cleanup.track(desc3);
    let unit3 = format!("seed-worker-{inv3}-desc3.scope");
    let scope3 = slice_dir(&one).join(&unit3);
    fs::create_dir_all(&scope3).unwrap();
    fs::write(scope3.join("cgroup.procs"), format!("{desc3}\n")).unwrap();

    let stop3 = reply(now(&one, id3));
    assert_eq!(
        stop3["error"]["data"]["code"], "provider_stop_unconfirmed",
        "{stop3}"
    );
    assert_eq!(stop3["error"]["data"]["pause_recorded"], true);
    assert_eq!(
        stop3["error"]["data"]["targets"][0]["invocation_id"],
        json!(inv3)
    );
    assert!(alive(desc3));
    assert!(
        preserved_entries(&one)
            .iter()
            .any(|e| e["session_id"] == json!(id3))
    );

    fs::remove_file(one.root.join("block-kill")).unwrap();
    assert_eq!(reply(now(&one, id3))["result"], json!({"cancelled":true}));
    wait("desc3 killed", || !alive(desc3));
    settled(&store, id3, SessionStatus::Interrupted);
}

#[test]
fn orphan_failure_skipped_preserves_instead_of_finalizing() {
    let scratch = disk_scratch();
    let one = instance(scratch.path(), "orphan");
    let store = Store::open(&one.home.join("seed.db")).unwrap();
    let mut cleanup = KillPidsOnDrop::new();

    // Provider spawns a descendant with this daemon's ownership namespace and a
    // malformed SEED_SESSION_ID (no scope entry at all), so scope + slice checks
    // pass and `reap_capacity_orphans_checked` deterministically returns Err.
    let id = running(&one, &store, "BAD_ORPHAN");
    let inv = store.session_model_invocation_id(id).unwrap().unwrap();
    let bad_pid = read_pid_file(&sandbox(&one, id).join(".bad-orphan-pid"));
    cleanup.track(bad_pid);
    assert!(alive(bad_pid));

    fs::write(sandbox(&one, id).join(".finish"), b"").unwrap();
    wait("preserved on checked orphan reap error", || {
        preserved_entries(&one)
            .iter()
            .any(|e| e["session_id"] == json!(id))
    });
    let entries = preserved_entries(&one);
    let entry = entries
        .iter()
        .find(|e| e["session_id"] == json!(id))
        .unwrap();
    assert_eq!(entry["invocation_id"], json!(inv));
    assert!(
        entry["reason"]
            .as_str()
            .unwrap()
            .contains("SEED_SESSION_ID"),
        "{entry}"
    );
    assert_eq!(
        store.get_session(id).unwrap().unwrap().status,
        SessionStatus::Running
    );
    assert_eq!(
        store
            .load_model_invocation_record(inv)
            .unwrap()
            .unwrap()
            .status,
        ModelInvocationStatus::Running
    );

    // While the malformed orphan remains alive, recovery also fails closed.
    let retry_fail = reply(now(&one, id));
    assert!(retry_fail.get("error").is_some(), "{retry_fail}");
    assert_eq!(
        store.get_session(id).unwrap().unwrap().status,
        SessionStatus::Running
    );
    assert!(
        preserved_entries(&one)
            .iter()
            .any(|e| e["session_id"] == json!(id))
    );

    // Removing the malformed orphan lets InterruptSessionNow recover cleanly.
    kill_and_wait_dead(bad_pid);
    let rec = reply(now(&one, id));
    assert_eq!(rec["result"], json!({"cancelled":true}), "{rec}");
    assert!(preserved_entries(&one).is_empty());
    settled(&store, id, SessionStatus::Interrupted);
}

#[test]
fn silent_ledger_noop_preserves_on_turn_exit_and_recovery() {
    let scratch = disk_scratch();
    let one = instance(scratch.path(), "silent-noop");
    let store = Store::open(&one.home.join("seed.db")).unwrap();

    let id = running(&one, &store, "FINISH");
    let inv = store.session_model_invocation_id(id).unwrap().unwrap();
    store
        .conn
        .execute_batch(&format!(
            "CREATE TRIGGER keep_running BEFORE UPDATE OF status ON model_invocations
             WHEN OLD.id = '{inv}' BEGIN SELECT RAISE(IGNORE); END;"
        ))
        .unwrap();

    // Natural exit: complete_model_invocation returns Ok with 0 rows updated;
    // finish_turn MUST verify durable closure and preserve instead of settling Completed.
    fs::write(sandbox(&one, id).join(".finish"), b"").unwrap();
    wait("preserved on silent ledger noop", || {
        preserved_entries(&one)
            .iter()
            .any(|e| e["session_id"] == json!(id))
    });
    assert_eq!(
        store.get_session(id).unwrap().unwrap().status,
        SessionStatus::Running
    );
    assert_eq!(
        store
            .load_model_invocation_record(inv)
            .unwrap()
            .unwrap()
            .status,
        ModelInvocationStatus::Running
    );

    // Recovery while RAISE(IGNORE) is still active MUST also fail before
    // publishing terminal row status or clearing startup_preserved.
    let fail_rec = reply(now(&one, id));
    assert!(fail_rec.get("error").is_some(), "{fail_rec}");
    assert_eq!(
        store.get_session(id).unwrap().unwrap().status,
        SessionStatus::Running
    );
    assert_eq!(
        store
            .load_model_invocation_record(inv)
            .unwrap()
            .unwrap()
            .status,
        ModelInvocationStatus::Running
    );
    assert!(
        preserved_entries(&one)
            .iter()
            .any(|e| e["session_id"] == json!(id))
    );

    // Dropping the trigger lets InterruptSessionNow settle and clear preservation.
    store
        .conn
        .execute_batch("DROP TRIGGER keep_running")
        .unwrap();
    let ok_rec = reply(now(&one, id));
    assert_eq!(ok_rec["result"], json!({"cancelled":true}), "{ok_rec}");
    assert!(preserved_entries(&one).is_empty());
    settled(&store, id, SessionStatus::Interrupted);
}

#[test]
fn boot_stale_binding_blocks_starts_and_restore_partial_binding_recovers() {
    let scratch = disk_scratch();
    let mut one = instance(scratch.path(), "stale-boot");
    let store = Store::open(&one.home.join("seed.db")).unwrap();

    // Part A: Boot stale-binding preservation.
    // Turn 1 finishes Completed (`prior_inv`); turn 2 (`stale_inv`) runs, then
    // daemon dies and row reverts to Completed with stale binding `prior_inv`.
    let id = launched(start(&one, "prior-turn"));
    settled(&store, id, SessionStatus::Completed);
    let prior_inv = store.session_model_invocation_id(id).unwrap().unwrap();

    let cont = reply(send(
        &one,
        "ContinueSession",
        json!({"session_id":id,"query":"HOLD"}),
    ));
    assert!(cont.get("error").is_none(), "{cont}");
    wait("continue running", || {
        store.get_session(id).unwrap().unwrap().status == SessionStatus::Running
            && store.session_model_invocation_id(id).unwrap() != Some(prior_inv)
    });
    let stale_inv = store.session_model_invocation_id(id).unwrap().unwrap();
    let pid2 = *starts(&one, id).last().unwrap();
    one.kill_hard();
    kill_and_wait_dead(pid2);

    // Rewrite session row to Completed + stale prior_inv while stale_inv stays Running.
    store
        .conn
        .execute(
            "UPDATE sessions SET status = 'Completed', model_invocation_id = ?1 WHERE id = ?2",
            rusqlite::params![prior_inv.to_string(), id.to_string()],
        )
        .unwrap();
    let stuck_scope = slice_dir(&one).join(format!("seed-worker-{stale_inv}-stuck.scope"));
    fs::create_dir_all(&stuck_scope).unwrap();
    fs::write(stuck_scope.join("cgroup.procs"), "999999\n").unwrap();

    // Reboot: stale_inv is uncleared -> session `id` MUST be preserved at boot
    // and block starts even though `sessions.status == Completed` and
    // `sessions.model_invocation_id == prior_inv`.
    one.spawn();
    let entries = preserved_entries(&one);
    let entry = entries
        .iter()
        .find(|e| e["session_id"] == json!(id))
        .expect("stale binding with uncleared invocation must preserve session at boot");
    assert_eq!(entry["invocation_id"], json!(stale_inv));
    assert_eq!(
        store
            .load_model_invocation_record(stale_inv)
            .unwrap()
            .unwrap()
            .status,
        ModelInvocationStatus::Running
    );

    let blocked_continue = reply(send(
        &one,
        "ContinueSession",
        json!({"session_id":id,"query":"must-be-blocked"}),
    ));
    assert_eq!(
        blocked_continue["error"]["data"]["code"], "startup_recovery_preserved",
        "{blocked_continue}"
    );
    let starts_before_q = starts(&one, id).len();
    let queued = reply(send(
        &one,
        "QueueOperatorMessage",
        json!({"session_id":id,"content":"queued-while-preserved","idempotency_key":"q-stale"}),
    ));
    assert_eq!(queued["result"]["state"], "queued", "{queued}");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(starts(&one, id).len(), starts_before_q);

    // Clear stuck scope: InterruptSessionNow recovers cleanly without wedging
    // on `sessions.model_invocation_id (prior_inv) != expected (stale_inv)`.
    fs::remove_dir_all(&stuck_scope).unwrap();
    let rec = reply(now(&one, id));
    assert_eq!(rec["result"], json!({"cancelled":true}), "{rec}");
    assert!(preserved_entries(&one).is_empty());
    assert_eq!(
        store.get_session(id).unwrap().unwrap().status,
        SessionStatus::Completed
    );
    assert_eq!(
        store
            .load_model_invocation_record(stale_inv)
            .unwrap()
            .unwrap()
            .status,
        ModelInvocationStatus::Failed
    );
    assert_eq!(store.get_operator_pause(id).unwrap(), OperatorPause::Hard);
    let resumed = reply(send(
        &one,
        "ContinueSession",
        json!({"session_id":id,"query":"after-stale-recovery"}),
    ));
    assert!(resumed.get("error").is_none(), "{resumed}");
    settled(&store, id, SessionStatus::Completed);

    // Part B (`restore_partial_binding`): FailedRow::Restore restores binding +
    // status atomically (rolling back binding on status failure), AND even if a
    // Running preserved row carries a stale prior binding, recovery succeeds.
    let id2 = launched(start(&one, "prior-restore"));
    settled(&store, id2, SessionStatus::Completed);
    let prior2 = store.session_model_invocation_id(id2).unwrap().unwrap();
    store
        .conn
        .execute_batch(&format!(
            "CREATE TRIGGER fail_ev BEFORE UPDATE OF status ON sessions
             WHEN OLD.id = '{id2}' AND NEW.status = 'Running'
             BEGIN SELECT RAISE(ABORT, 'post_spawn_event_abort'); END;
             CREATE TRIGGER fail_restore_status BEFORE UPDATE OF status ON sessions
             WHEN OLD.id = '{id2}' AND NEW.status = 'Interrupted'
             BEGIN SELECT RAISE(ABORT, 'restore_status_denied'); END;"
        ))
        .unwrap();
    let err2 = reply(send(
        &one,
        "ContinueSession",
        json!({"session_id":id2,"query":"triggers-restore"}),
    ));
    assert_eq!(
        err2["error"]["data"]["code"], "turn_attempt_uncertain",
        "{err2}"
    );
    assert_eq!(err2["error"]["data"]["replayed"], false, "{err2}");
    let entry2 = preserved_entries(&one)
        .into_iter()
        .find(|e| e["session_id"] == json!(id2))
        .expect("failed settlement must preserve session");
    let new2: Uuid = serde_json::from_value(entry2["invocation_id"].clone()).unwrap();
    assert_eq!(err2["error"]["data"]["invocation_id"], json!(new2));
    assert_ne!(new2, prior2);
    // Atomic T kept model_invocation_id == new2 and status == Starting (never restored prior2).
    assert_eq!(store.session_model_invocation_id(id2).unwrap(), Some(new2));
    assert_eq!(
        store.get_session(id2).unwrap().unwrap().status,
        SessionStatus::Starting
    );

    // Also prove recovery does not wedge even when a Running preserved row
    // carries a stale mismatched binding (`prior2 != expected new2`).
    store
        .conn
        .execute_batch("DROP TRIGGER fail_ev; DROP TRIGGER fail_restore_status;")
        .unwrap();
    store
        .conn
        .execute(
            "UPDATE sessions SET model_invocation_id = ?1 WHERE id = ?2",
            rusqlite::params![prior2.to_string(), id2.to_string()],
        )
        .unwrap();
    let rec2 = reply(now(&one, id2));
    assert_eq!(rec2["result"], json!({"cancelled":true}), "{rec2}");
    assert!(preserved_entries(&one).is_empty());
    assert_eq!(
        store.get_session(id2).unwrap().unwrap().status,
        SessionStatus::Interrupted
    );
    assert_eq!(
        store
            .load_model_invocation_record(new2)
            .unwrap()
            .unwrap()
            .status,
        ModelInvocationStatus::Failed
    );
    let cont2 = reply(send(
        &one,
        "ContinueSession",
        json!({"session_id":id2,"query":"after-partial-recovery"}),
    ));
    assert!(cont2.get("error").is_none(), "{cont2}");
    settled(&store, id2, SessionStatus::Completed);
}

#[test]
fn f2b_recovery_closes_all_session_invocations_even_when_expected_is_none() {
    let scratch = disk_scratch();
    let mut one = instance(scratch.path(), "f2b");
    let store = Store::open(&one.home.join("seed.db")).unwrap();

    // Create two real invocations belonging to session `id`.
    let id = launched(start(&one, "turn1"));
    settled(&store, id, SessionStatus::Completed);
    let inv1 = store.session_model_invocation_id(id).unwrap().unwrap();
    let cont = reply(send(
        &one,
        "ContinueSession",
        json!({"session_id":id,"query":"HOLD"}),
    ));
    assert!(cont.get("error").is_none(), "{cont}");
    wait("turn2 running", || {
        store.get_session(id).unwrap().unwrap().status == SessionStatus::Running
            && store.session_model_invocation_id(id).unwrap() != Some(inv1)
    });
    let inv2 = store.session_model_invocation_id(id).unwrap().unwrap();
    let pid2 = *starts(&one, id).last().unwrap();
    one.kill_hard();
    kill_and_wait_dead(pid2);

    // Boot with sessions.status = Completed (and leftover sandbox login copy
    // from killed turn2, so `login_may_remain` triggers recovery), no active
    // invocations yet, and a bogus scope so startup preserves `id` with
    // `invocation_id = None` (matching fresh/pre-binding preservation).
    store
        .conn
        .execute(
            "UPDATE sessions SET status = 'Completed', model_invocation_id = ?1 WHERE id = ?2",
            rusqlite::params![inv1.to_string(), id.to_string()],
        )
        .unwrap();
    store
        .conn
        .execute(
            "UPDATE model_invocations SET status = 'failed' WHERE id = ?1",
            [inv2.to_string()],
        )
        .unwrap();
    let bogus = slice_dir(&one).join("seed-worker-f2b-bogus.scope");
    fs::create_dir_all(&bogus).unwrap();
    fs::write(bogus.join("cgroup.procs"), [0xff, 0xfe]).unwrap();

    one.spawn();
    let entry = preserved_entries(&one)
        .into_iter()
        .find(|e| e["session_id"] == json!(id))
        .expect("preserved with invocation_id = None");
    assert!(entry["invocation_id"].is_null(), "{entry}");

    // Re-open BOTH inv1 and inv2 as Running for `id`, remove bogus scope, and
    // start a live sibling session to prove F2b closes ONLY `id`'s invocations.
    store
        .conn
        .execute(
            "UPDATE model_invocations SET status = 'running', completed_at = NULL WHERE id IN (?1, ?2)",
            rusqlite::params![inv1.to_string(), inv2.to_string()],
        )
        .unwrap();
    fs::remove_dir_all(&bogus).unwrap();

    let sib = running(&one, &store, "HOLD");
    let sib_inv = store.session_model_invocation_id(sib).unwrap().unwrap();
    let sib_pid = starts(&one, sib)[0];
    assert!(alive(sib_pid));

    // On-demand recovery with `expected = None` MUST close BOTH inv1 and inv2,
    // keep prior Completed status, clear `startup_preserved`, and leave `sib`
    // + `sib_inv` alive.
    let rec = reply(now(&one, id));
    assert_eq!(rec["result"], json!({"cancelled":true}), "{rec}");
    assert!(preserved_entries(&one).is_empty());
    assert_eq!(
        store.get_session(id).unwrap().unwrap().status,
        SessionStatus::Completed
    );
    for inv in [inv1, inv2] {
        assert_eq!(
            store
                .load_model_invocation_record(inv)
                .unwrap()
                .unwrap()
                .status,
            ModelInvocationStatus::Failed,
            "F2b must close running invocation {inv} even when preserved invocation_id was None"
        );
    }
    assert!(alive(sib_pid));
    assert_eq!(
        store.get_session(sib).unwrap().unwrap().status,
        SessionStatus::Running
    );
    assert_eq!(
        store
            .load_model_invocation_record(sib_inv)
            .unwrap()
            .unwrap()
            .status,
        ModelInvocationStatus::Running
    );

    // Cleanly stop sibling turn.
    assert_eq!(reply(now(&one, sib))["result"], json!({"cancelled":true}));
    settled(&store, sib, SessionStatus::Interrupted);
}

#[test]
fn slice_scan_mixed_session_and_invocation_never_kills_sibling() {
    let scratch = disk_scratch();
    let one = instance(scratch.path(), "slice-mixed");
    install_tracked_systemctl(&one);
    let store = Store::open(&one.home.join("seed.db")).unwrap();
    let mut cleanup = KillPidsOnDrop::new();

    // Start live sibling B and target session A, each spawning a setsid
    // descendant carrying this home's ownership namespace plus its own
    // SEED_SESSION_ID and SEED_MODEL_INVOCATION_ID.
    let sib_b = running(&one, &store, "DESC_HOLD");
    let inv_b = store.session_model_invocation_id(sib_b).unwrap().unwrap();
    let pid_b = starts(&one, sib_b)[0];
    let desc_b = read_pid_file(&sandbox(&one, sib_b).join(".desc-pid"));
    cleanup.track(desc_b);

    let sess_a = running(&one, &store, "DESC_HOLD");
    let inv_a = store.session_model_invocation_id(sess_a).unwrap().unwrap();
    let desc_a = read_pid_file(&sandbox(&one, sess_a).join(".desc-pid"));
    cleanup.track(desc_a);
    assert!(alive(pid_b) && alive(desc_b) && alive(desc_a));

    // Subcase A: B's named scope contains BOTH A-stamped desc_a and B-stamped
    // desc_b (both in this daemon's ownership namespace!). A's live exit runs
    // prove_session_clear_in_slice(A), which MUST fail closed into
    // startup_preserved and send ZERO systemctl kill signals to B's scope.
    let unit_b = format!("seed-worker-{inv_b}-sib.scope");
    let scope_b = slice_dir(&one).join(&unit_b);
    fs::create_dir_all(&scope_b).unwrap();
    fs::write(
        scope_b.join("cgroup.procs"),
        format!("{desc_a}\n{desc_b}\n"),
    )
    .unwrap();

    fs::write(sandbox(&one, sess_a).join(".finish"), b"").unwrap();
    wait("A preserved on mixed sibling scope", || {
        preserved_entries(&one)
            .iter()
            .any(|e| e["session_id"] == json!(sess_a))
    });
    assert!(
        !kill_log(&one).contains(&unit_b),
        "slice scan signalled sibling B's scope on mixed session members!"
    );
    assert!(alive(pid_b) && alive(desc_b) && alive(desc_a));
    assert_eq!(
        store.get_session(sib_b).unwrap().unwrap().status,
        SessionStatus::Running
    );
    assert_eq!(
        store
            .load_model_invocation_record(inv_b)
            .unwrap()
            .unwrap()
            .status,
        ModelInvocationStatus::Running
    );
    assert_eq!(
        store.get_session(sess_a).unwrap().unwrap().status,
        SessionStatus::Running
    );
    assert_eq!(
        store
            .load_model_invocation_record(inv_a)
            .unwrap()
            .unwrap()
            .status,
        ModelInvocationStatus::Running
    );

    // Subcase B: even if only A-stamped desc_a is listed inside B's named
    // scope `seed-worker-<inv_b>-sib.scope`, desc_a's invocation stamp (inv_a)
    // conflicts with the unit name (inv_b), so recovery STILL fails closed
    // without signalling B's unit.
    fs::write(scope_b.join("cgroup.procs"), format!("{desc_a}\n")).unwrap();
    let rec_mismatch = reply(now(&one, sess_a));
    assert_eq!(
        rec_mismatch["error"]["data"]["code"], "startup_recovery_preserved",
        "{rec_mismatch}"
    );
    assert!(
        !kill_log(&one).contains(&unit_b),
        "slice scan signalled sibling B's named scope despite invocation mismatch!"
    );
    assert!(alive(pid_b) && alive(desc_b) && alive(desc_a));

    // Subcase C: once desc_a is gone and B's scope holds only B's process, A
    // recovers cleanly while sending ZERO signals to B's scope.
    fs::write(scope_b.join("cgroup.procs"), format!("{desc_b}\n")).unwrap();
    kill_and_wait_dead(desc_a);
    let rec_ok = reply(now(&one, sess_a));
    assert_eq!(rec_ok["result"], json!({"cancelled":true}), "{rec_ok}");
    assert!(!kill_log(&one).contains(&unit_b));
    assert!(preserved_entries(&one).is_empty());
    settled(&store, sess_a, SessionStatus::Interrupted);
    assert!(alive(pid_b) && alive(desc_b));
    assert_eq!(
        store.get_session(sib_b).unwrap().unwrap().status,
        SessionStatus::Running
    );
    assert_eq!(
        store
            .load_model_invocation_record(inv_b)
            .unwrap()
            .unwrap()
            .status,
        ModelInvocationStatus::Running
    );

    // Cleanly stop sibling B (its own interrupt stops unit_b and kills desc_b).
    assert_eq!(reply(now(&one, sib_b))["result"], json!({"cancelled":true}));
    wait("desc_b killed on B's own interrupt", || !alive(desc_b));
    settled(&store, sib_b, SessionStatus::Interrupted);
}

#[test]
fn stale_binding_pointing_to_sibling_never_signals_sibling_scope() {
    let scratch = disk_scratch();
    let one = instance(scratch.path(), "stale-sib");
    install_tracked_systemctl(&one);
    let store = Store::open(&one.home.join("seed.db")).unwrap();
    let mut cleanup = KillPidsOnDrop::new();

    // Start live sibling session B with its own active worker scope.
    let sib_b = running(&one, &store, "DESC_HOLD");
    let inv_b = store.session_model_invocation_id(sib_b).unwrap().unwrap();
    let pid_b = starts(&one, sib_b)[0];
    let desc_b = read_pid_file(&sandbox(&one, sib_b).join(".desc-pid"));
    cleanup.track(desc_b);
    let unit_b = format!("seed-worker-{inv_b}-live.scope");
    let scope_b = slice_dir(&one).join(&unit_b);
    fs::create_dir_all(&scope_b).unwrap();
    fs::write(scope_b.join("cgroup.procs"), format!("{desc_b}\n")).unwrap();

    // Start session A and force it into startup_preserved as Running with
    // expected = Some(inv_a) via a temporary RAISE(IGNORE) trigger.
    let sess_a = running(&one, &store, "FINISH");
    let inv_a = store.session_model_invocation_id(sess_a).unwrap().unwrap();
    store
        .conn
        .execute_batch(&format!(
            "CREATE TRIGGER hold_a_inv BEFORE UPDATE OF status ON model_invocations
             WHEN OLD.id = '{inv_a}' BEGIN SELECT RAISE(IGNORE); END;"
        ))
        .unwrap();
    fs::write(sandbox(&one, sess_a).join(".finish"), b"").unwrap();
    wait("A preserved with expected = Some(inv_a)", || {
        preserved_entries(&one)
            .iter()
            .any(|e| e["session_id"] == json!(sess_a) && e["invocation_id"] == json!(inv_a))
    });
    store.conn.execute_batch("DROP TRIGGER hold_a_inv").unwrap();

    // Overwrite A's sessions.model_invocation_id with sibling B's live inv_b.
    store
        .conn
        .execute(
            "UPDATE sessions SET model_invocation_id = ?1 WHERE id = ?2",
            rusqlite::params![inv_b.to_string(), sess_a.to_string()],
        )
        .unwrap();

    // Recovering A MUST check ledger ownership, ignore foreign row pointer inv_b,
    // send ZERO signals to B's scope, settle A + close inv_a, and leave B alive.
    let rec = reply(now(&one, sess_a));
    assert_eq!(rec["result"], json!({"cancelled":true}), "{rec}");
    assert!(
        !kill_log(&one).contains(&unit_b),
        "stale binding recovery on A signalled live sibling B's scope!"
    );
    assert!(preserved_entries(&one).is_empty());
    assert_eq!(
        store.get_session(sess_a).unwrap().unwrap().status,
        SessionStatus::Interrupted
    );
    assert_eq!(
        store
            .load_model_invocation_record(inv_a)
            .unwrap()
            .unwrap()
            .status,
        ModelInvocationStatus::Failed
    );
    assert!(alive(pid_b) && alive(desc_b));
    assert_eq!(
        store.get_session(sib_b).unwrap().unwrap().status,
        SessionStatus::Running
    );
    assert_eq!(
        store
            .load_model_invocation_record(inv_b)
            .unwrap()
            .unwrap()
            .status,
        ModelInvocationStatus::Running
    );

    // Cleanly stop sibling B.
    assert_eq!(reply(now(&one, sib_b))["result"], json!({"cancelled":true}));
    wait("desc_b killed on B's own interrupt", || !alive(desc_b));
    settled(&store, sib_b, SessionStatus::Interrupted);
}
