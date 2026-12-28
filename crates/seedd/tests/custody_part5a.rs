//! #9565 (Part 5a). Enforce-socket custody regressions: attach latch and
//! removal of blanket Failed fallback, retained child/slot across kill retries
//! and store errors with bounded interrupt callers, quarantine holding TurnSlot
//! through reap, F6 failed-start cleanup (proven non-start vs possible start),
//! F2a known invocation preservation on read error, and Interrupt::pause reset.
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
use rsi_common::types::SessionStatus;
use rsid_store::store::{Store, manager_actions::OperatorPause};
use serde_json::{Value, json};
use support::{Instance, disk_scratch, repository};
use uuid::Uuid;

const PROVIDER: &str = r#"#!/bin/sh
for arg in "$@"; do prompt="$arg"; done
echo "$$" >> .starts
echo '{"type":"system","subtype":"init","session_id":"native-test","claude_code_version":"0.0.0-fake"}'
case "$prompt" in
  TWO_STAGE*)
    while [ ! -f .step2 ]; do [ -d "$PWD" ] || exit 1; sleep 0.05; done
    echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"stage2"}]}}'
    exec sleep 60 ;;
esac
echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"reply"}]}}'
case "$prompt" in
  HOLD*) exec sleep 60 ;;
  FINISH*) while [ ! -f .finish ]; do [ -d "$PWD" ] || exit 1; sleep 0.05; done ;;
esac
echo '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"reply","session_id":"native-test"}'
"#;

const SYSTEMD_RUN_ESCAPING: &str = r#"#!/bin/sh
[ "${1:-}" != --version ] || { echo "systemd 257 (seedd test stub)"; exit 0; }
root="__ROOT__"
unit=""
while [ "$1" != -- ]; do
  case "$1" in
    --unit=*) unit="${1#--unit=}" ;;
  esac
  shift
done
shift
if [ -f "$root/escape-pgid" ]; then
  mkdir -p "$root/scope-pids"
  printf '%s\n' "$$" >> "$root/scope-pids/$unit"
  printf '%s\n' "$$" > "$root/last-escaped-pid"
  SEED_ESCAPED_READY="$root/escaped-ready" exec /usr/bin/perl -e '
    use POSIX qw(setpgid);
    pipe(my $r1, my $w1) or die $!;
    pipe(my $r2, my $w2) or die $!;
    my $h = fork();
    defined $h or die $!;
    if ($h == 0) {
      close $r1; close $w2;
      setpgid(0, 0) or die $!;
      syswrite($w1, "1");
      my $b; sysread($r2, $b, 1);
      exit 0;
    }
    close $w1; close $r2;
    my $b; sysread($r1, $b, 1);
    setpgid(0, $h) or die $!;
    close $w2;
    waitpid($h, 0);
    open(my $ready, ">", $ENV{SEED_ESCAPED_READY}) or die $!;
    close $ready;
    exec @ARGV or die $!;
  ' -- "$@"
fi
exec "$@"
"#;

const SYSTEMCTL_GATED: &str = r#"#!/bin/sh
root="__ROOT__"
is_kill=0
unit=""
for arg in "$@"; do
  [ "$arg" = "kill" ] && is_kill=1
  unit="$arg"
done
if [ "$is_kill" = "1" ]; then
  printf '%s\n' "$unit" >> "$root/kill-attempts"
  if [ -f "$root/block-kill" ]; then
    exit 0
  fi
  f="$root/scope-pids/$unit"
  if [ -f "$f" ]; then
    while read -r pid; do
      [ -n "$pid" ] && kill -KILL "$pid" 2>/dev/null || true
    done < "$f"
    rm -f "$f"
  fi
fi
exit 0
"#;

struct CleanupEscaped(PathBuf);

impl Drop for CleanupEscaped {
    fn drop(&mut self) {
        let kill_file = |path: &Path| {
            if let Ok(text) = fs::read_to_string(path) {
                for line in text.lines() {
                    if let Ok(pid) = line.trim().parse::<i32>() {
                        // SAFETY: pid was recorded by our own test stub.
                        unsafe {
                            libc::kill(pid, libc::SIGKILL);
                        }
                    }
                }
            }
        };
        kill_file(&self.0.join("last-escaped-pid"));
        if let Ok(entries) = fs::read_dir(self.0.join("scope-pids")) {
            for entry in entries.flatten() {
                kill_file(&entry.path());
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

/// Update the bind-mounted stand-in scripts in place (preserving inodes).
fn install_escaping_stubs(one: &Instance) -> CleanupEscaped {
    let root = one.root.to_str().unwrap();
    fs::write(
        one.root.join("systemd-run.stub"),
        SYSTEMD_RUN_ESCAPING.replace("__ROOT__", root),
    )
    .unwrap();
    fs::write(
        one.root.join("systemctl.stub"),
        SYSTEMCTL_GATED.replace("__ROOT__", root),
    )
    .unwrap();
    CleanupEscaped(one.root.clone())
}

fn sandbox(one: &Instance, id: Uuid) -> PathBuf {
    one.home.join("sandboxes").join(id.to_string())
}

fn login_files(one: &Instance, id: Uuid) -> (PathBuf, PathBuf) {
    let cfg = sandbox(one, id).join(".rsi-tmp/claude-config");
    (cfg.join(".credentials.json"), cfg.join(".rsi-login-seeded"))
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
        // SAFETY: the lease descriptor stays open.
        unsafe { libc::fcntl(f.as_raw_fd(), libc::F_GETLEASE) == libc::F_RDLCK }
    });
}

fn slice_dir(one: &Instance) -> PathBuf {
    one.root
        .join("cgroup-view")
        .join(rsi_common::identity::SLICE_PARENT)
        .join(rsi_common::identity::SLICE_WORKERS)
}

#[test]
fn attach_overwrites_failure_and_preserves_settlement_error() {
    let scratch = disk_scratch();
    let one = instance(scratch.path(), "attach");
    let store = Store::open(&one.home.join("seed.db")).unwrap();

    // Part A: checked accounting failure preserves row (never blanket Failed).
    let id = running(&one, &store, "FINISH");
    let inv = store.session_model_invocation_id(id).unwrap().unwrap();
    let (creds, marker) = login_files(&one, id);
    assert!(creds.is_file() && marker.is_file());

    store
        .conn
        .execute_batch(&format!(
            "CREATE TRIGGER fail_inv_close BEFORE UPDATE OF status ON model_invocations
             WHEN OLD.id = '{inv}' BEGIN SELECT RAISE(ABORT, 'inv_close_failed'); END;"
        ))
        .unwrap();
    fs::write(sandbox(&one, id).join(".finish"), b"").unwrap();

    wait("preserved entry on accounting failure", || {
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
            .contains("inv_close_failed"),
        "{entry}"
    );
    // Row stays Running (no blanket Failed overwrite), invocation stays Running,
    // and sandbox login was already removed before accounting ran.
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
    assert!(!creds.exists() && !marker.exists());

    // Dropping the trigger lets InterruptSessionNow recover the preserved row.
    store
        .conn
        .execute_batch("DROP TRIGGER fail_inv_close")
        .unwrap();
    assert_eq!(reply(now(&one, id))["result"], json!({"cancelled":true}));
    assert!(preserved_entries(&one).is_empty());
    settled(&store, id, SessionStatus::Interrupted);

    // Part B: immediate exit + immediate store_error settle cleanly across the
    // attach latch without clobbering or leaking slots.
    let rapid = launched(start(&one, "fast"));
    settled(&store, rapid, SessionStatus::Completed);

    store
        .conn
        .execute_batch(
            "CREATE TRIGGER fail_events BEFORE INSERT ON conversation_events
             BEGIN SELECT RAISE(ABORT, 'immediate_event_error'); END;",
        )
        .unwrap();
    let broken = launched(start(&one, "fast-fail"));
    settled(&store, broken, SessionStatus::Failed);
    let broken_row = store.get_session(broken).unwrap().unwrap();
    assert!(
        broken_row
            .stop_reason
            .as_deref()
            .is_some_and(|r| r.contains("event_store_failed")),
        "{broken_row:?}"
    );
    let (b_creds, b_marker) = login_files(&one, broken);
    assert!(!b_creds.exists() && !b_marker.exists());
    assert!(preserved_entries(&one).is_empty());
    store
        .conn
        .execute_batch("DROP TRIGGER fail_events")
        .unwrap();
}

#[test]
fn retry_retains_child_handle_and_bounds_caller() {
    let scratch = disk_scratch();
    let one = instance(scratch.path(), "retry");
    let _cleanup = install_escaping_stubs(&one);
    let store = Store::open(&one.home.join("seed.db")).unwrap();

    fs::write(one.root.join("escape-pgid"), b"").unwrap();
    fs::write(one.root.join("block-kill"), b"").unwrap();

    // Part A: InterruptSessionNow stays bounded by INTERRUPT_WAIT_CAP (15s),
    // retains child/slot across timeout, and succeeds on retry once kill works.
    let id = running(&one, &store, "HOLD");
    let pid = starts(&one, id)[0];
    let inv = store.session_model_invocation_id(id).unwrap().unwrap();
    assert!(alive(pid));

    let t0 = Instant::now();
    let stop1 = now(&one, id);
    wait("hard pause recorded", || {
        store.get_operator_pause(id).unwrap() == OperatorPause::Hard
    });
    let compete1 = reply(send(
        &one,
        "ContinueSession",
        json!({"session_id":id,"query":"while-stopping"}),
    ));
    assert_eq!(compete1["error"]["data"]["code"], "session_turn_active");

    let r1 = reply(stop1);
    let elapsed = t0.elapsed().as_secs_f64();
    assert!(
        (14.0..20.5).contains(&elapsed),
        "expected ~15s bounded cap, got {elapsed:.2}s: {r1}"
    );
    assert_eq!(r1["error"]["data"]["code"], "provider_stop_unconfirmed");
    assert_eq!(r1["error"]["data"]["pause_recorded"], true);
    assert_eq!(
        r1["error"]["data"]["targets"][0]["invocation_id"],
        json!(inv)
    );

    // Child, slot, row, and invocation remain held after caller timeout.
    assert!(alive(pid));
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
    let compete2 = reply(send(
        &one,
        "ContinueSession",
        json!({"session_id":id,"query":"after-timeout"}),
    ));
    assert_eq!(compete2["error"]["data"]["code"], "session_turn_active");

    // Unblock scope kill and retry interrupt: retained handle reaps child.
    fs::remove_file(one.root.join("block-kill")).unwrap();
    let t1 = Instant::now();
    let r2 = reply(now(&one, id));
    assert_eq!(r2["result"], json!({"cancelled":true}), "{r2}");
    assert!(
        t1.elapsed() < Duration::from_secs(6),
        "retry took {:?}",
        t1.elapsed()
    );
    assert!(!alive(pid));
    settled(&store, id, SessionStatus::Interrupted);
    let (creds, marker) = login_files(&one, id);
    assert!(!creds.exists() && !marker.exists());
    assert!(preserved_entries(&one).is_empty());

    // Part B: store_error also retains child, guard, and slot until kill succeeds.
    fs::write(one.root.join("block-kill"), b"").unwrap();
    let _ = fs::remove_file(one.root.join("kill-attempts"));
    let id2 = running(&one, &store, "TWO_STAGE");
    let pid2 = starts(&one, id2)[0];
    let inv2 = store.session_model_invocation_id(id2).unwrap().unwrap();
    assert!(alive(pid2));

    store
        .conn
        .execute_batch(
            "CREATE TRIGGER fail_stage2 BEFORE INSERT ON conversation_events
             BEGIN SELECT RAISE(ABORT, 'stage2_store_err'); END;",
        )
        .unwrap();
    fs::write(sandbox(&one, id2).join(".step2"), b"").unwrap();

    wait("store_error kill attempts started", || {
        fs::read_to_string(one.root.join("kill-attempts"))
            .map(|s| s.lines().count() >= 2)
            .unwrap_or(false)
    });
    assert!(alive(pid2));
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
    let compete3 = reply(send(
        &one,
        "ContinueSession",
        json!({"session_id":id2,"query":"while-store-err-retrying"}),
    ));
    assert_eq!(compete3["error"]["data"]["code"], "session_turn_active");

    fs::remove_file(one.root.join("block-kill")).unwrap();
    settled(&store, id2, SessionStatus::Failed);
    assert!(!alive(pid2));
    let inv2_rec = store.load_model_invocation_record(inv2).unwrap().unwrap();
    assert_eq!(inv2_rec.status, ModelInvocationStatus::Failed);
    assert_eq!(inv2_rec.error_class.as_deref(), Some("event_store_failed"));
    let (c2, m2) = login_files(&one, id2);
    assert!(!c2.exists() && !m2.exists());
    assert!(preserved_entries(&one).is_empty());
    store
        .conn
        .execute_batch("DROP TRIGGER fail_stage2")
        .unwrap();
}

#[test]
fn quarantine_retains_slot_until_reaped() {
    let scratch = disk_scratch();
    let one = instance(scratch.path(), "quarantine");
    let _cleanup = install_escaping_stubs(&one);
    let store = Store::open(&one.home.join("seed.db")).unwrap();

    // First turn completes normally.
    let id = launched(start(&one, "prior"));
    settled(&store, id, SessionStatus::Completed);
    let first_inv = store.session_model_invocation_id(id).unwrap().unwrap();
    let (creds, marker) = login_files(&one, id);
    assert!(!creds.exists() && !marker.exists());

    // Arm pgid-escape + blocked kill, and pause inside spawn_provider_process
    // right after launch_dispatch::check + check_runnable pass.
    fs::write(one.root.join("escape-pgid"), b"").unwrap();
    fs::write(one.root.join("block-kill"), b"").unwrap();
    let gate = lease(&one.user_home.join(".claude/settings.json"));
    let cont = send(
        &one,
        "ContinueSession",
        json!({"session_id":id,"query":"HOLD","idempotency_key":"quarantine-key"}),
    );
    reader(&gate);

    // Find the newly admitted resume invocation and temporarily hide its ID so
    // after_spawn's recheck revokes dispatch authority after spawn.
    let revoked_inv: Uuid = store
        .conn
        .query_row(
            "SELECT id FROM model_invocations
             WHERE session_id = ?1 AND status = 'running' AND id != ?2",
            rusqlite::params![id.to_string(), first_inv.to_string()],
            |row| Ok(Uuid::parse_str(&row.get::<_, String>(0)?).unwrap()),
        )
        .unwrap();
    let hidden_inv = Uuid::new_v4();
    store
        .conn
        .execute(
            "UPDATE model_invocations SET id = ?1 WHERE id = ?2",
            rusqlite::params![hidden_inv.to_string(), revoked_inv.to_string()],
        )
        .unwrap();

    // Hold daemon.store.lock() via a concurrent write RPC blocked on our
    // BEGIN IMMEDIATE transaction so after_spawn's recheck waits until the
    // spawned child finishes escaping its process group (zero timing race).
    let _ = fs::remove_file(one.root.join("escaped-ready"));
    let lock_conn = rusqlite::Connection::open(one.home.join("seed.db")).unwrap();
    lock_conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
    let hold_store = send(
        &one,
        "CreateProject",
        json!({"name":"quarantine-barrier","path":null,"description":"","color":null}),
    );
    // Give CreateProject a moment to enter sqlite busy wait under store.lock(),
    // then verify a store reader is blocked behind it before releasing spawn.
    std::thread::sleep(Duration::from_millis(80));
    let probe = send(&one, "ListSessions", Value::Null);
    pending(&probe, 60);

    // Release spawn: provider spawns without touching store.lock(), escapes its
    // pgid, and creates escaped-ready; only then release store.lock() so
    // after_spawn rechecks, sees dispatch_invocation_missing, and quarantines.
    drop(gate);
    wait("child escaped process group", || {
        one.root.join("escaped-ready").is_file()
    });
    lock_conn.execute_batch("ROLLBACK;").unwrap();
    drop(lock_conn);
    assert!(reply(hold_store).get("error").is_none());
    assert!(reply(probe).get("error").is_none());

    let cont_reply = reply(cont);
    assert_eq!(
        cont_reply["error"]["data"]["code"], "turn_attempt_uncertain",
        "{cont_reply}"
    );
    assert_eq!(
        cont_reply["error"]["data"]["invocation_id"],
        json!(revoked_inv),
        "{cont_reply}"
    );
    assert_eq!(
        cont_reply["error"]["data"]["replayed"], false,
        "{cont_reply}"
    );
    assert!(
        cont_reply["error"]["message"]
            .as_str()
            .unwrap()
            .contains("launch_dispatch_authority_revoked_stop_unconfirmed"),
        "{cont_reply}"
    );
    // Restore the invocation ID so post-reap clearance can close it cleanly.
    store
        .conn
        .execute(
            "UPDATE model_invocations SET id = ?1 WHERE id = ?2",
            rusqlite::params![revoked_inv.to_string(), hidden_inv.to_string()],
        )
        .unwrap();

    let escaped_pid: u32 = fs::read_to_string(one.root.join("last-escaped-pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(alive(escaped_pid));
    assert!(creds.is_file() && marker.is_file());

    // While quarantined, TurnSlot MUST stay occupied: ContinueSession is
    // refused and InterruptSessionNow pauses and waits (never false-exits).
    let compete = reply(send(
        &one,
        "ContinueSession",
        json!({"session_id":id,"query":"competing"}),
    ));
    assert_eq!(compete["error"]["data"]["code"], "session_turn_active");

    let stop = now(&one, id);
    wait("pause recorded during quarantine", || {
        store.get_operator_pause(id).unwrap() == OperatorPause::Hard
    });
    pending(&stop, 350);
    assert!(alive(escaped_pid));

    // Unblock kill: quarantine reaper reaps child, hands TurnReservation back
    // to fail_start for F6 clearance, closes invocation, and wakes waiter.
    fs::remove_file(one.root.join("block-kill")).unwrap();
    let stop_reply = reply(stop);
    assert_eq!(
        stop_reply["result"],
        json!({"cancelled":true}),
        "{stop_reply}"
    );
    assert!(!alive(escaped_pid));
    assert!(!creds.exists() && !marker.exists());
    assert!(preserved_entries(&one).is_empty());
    // Post-T cut-off settles Interrupted, revoked invocation closed as uncertain.
    assert_eq!(
        store.get_session(id).unwrap().unwrap().status,
        SessionStatus::Interrupted
    );
    let rev_rec = store
        .load_model_invocation_record(revoked_inv)
        .unwrap()
        .unwrap();
    assert_eq!(rev_rec.status, ModelInvocationStatus::Failed);
    assert_eq!(
        rev_rec.error_class.as_deref(),
        Some("provider_effect_uncertain")
    );
    // Durable continue key stays fenced (replay reports turn_attempt_uncertain with zero 3rd start).
    let before_starts = starts(&one, id).len();
    let dup = reply(send(
        &one,
        "ContinueSession",
        json!({"session_id":id,"query":"HOLD","idempotency_key":"quarantine-key"}),
    ));
    assert_eq!(
        dup["error"]["data"]["code"], "turn_attempt_uncertain",
        "{dup}"
    );
    assert_eq!(
        dup["error"]["data"]["invocation_id"],
        json!(revoked_inv),
        "{dup}"
    );
    assert_eq!(dup["error"]["data"]["replayed"], true, "{dup}");
    assert_eq!(starts(&one, id).len(), before_starts);
}

#[test]
fn f6_failed_start_proven_non_start_vs_possible_start() {
    let scratch = disk_scratch();
    let one = instance(scratch.path(), "f6");
    let store = Store::open(&one.home.join("seed.db")).unwrap();

    let id = launched(start(&one, "prior"));
    settled(&store, id, SessionStatus::Completed);

    // Plant a malformed scope entry in the stub worker slice: any call to
    // clear_start / prove_session_clear_in_slice fails closed on this entry.
    let bogus_scope = slice_dir(&one).join("seed-worker-bogus.scope");
    fs::create_dir_all(&bogus_scope).unwrap();
    fs::write(bogus_scope.join("cgroup.procs"), [0xff, 0xfe]).unwrap();

    // 1. Proven non-start on ContinueSession (cancelled before spawn_checked)
    // skips scope stop and keeps prior Completed status with no preservation.
    let open = lease(&one.work.join(".git/config"));
    let cont = send(
        &one,
        "ContinueSession",
        json!({"session_id":id,"query":"never-spawns","idempotency_key":"nonstart-cont"}),
    );
    reader(&open);
    let stop = now(&one, id);
    wait("pause during open", || {
        store.get_operator_pause(id).unwrap() == OperatorPause::Hard
    });
    drop(open);
    assert_eq!(
        reply(cont)["error"]["data"]["code"],
        "model_invocation_cancelled"
    );
    assert_eq!(reply(stop)["result"], json!({"cancelled":true}));
    assert!(preserved_entries(&one).is_empty());
    assert_eq!(
        store.get_session(id).unwrap().unwrap().status,
        SessionStatus::Completed
    );

    // 2. Proven non-start on fresh LaunchSession (check_runnable refuses before
    // spawn_provider_process) skips scope stop, settles Failed, closes admission.
    store
        .conn
        .execute_batch(
            "CREATE TRIGGER tamper_fresh AFTER INSERT ON model_invocations
             WHEN NEW.purpose = 'session.launch.fresh'
             BEGIN
               UPDATE model_invocations SET model = 'changed' WHERE id = NEW.id;
             END;",
        )
        .unwrap();
    let fresh_err = reply(start(&one, "proven-non-start-fresh"));
    assert_eq!(
        fresh_err["error"]["data"]["code"], "model_invocation_not_runnable",
        "{fresh_err}"
    );
    store
        .conn
        .execute_batch("DROP TRIGGER tamper_fresh")
        .unwrap();
    assert!(preserved_entries(&one).is_empty());
    let fresh_row = store
        .load_sessions()
        .unwrap()
        .into_iter()
        .find(|s| s.id != id)
        .unwrap();
    assert_eq!(fresh_row.status, SessionStatus::Failed);
    let fresh_inv = store
        .session_model_invocation_id(fresh_row.id)
        .unwrap()
        .unwrap();
    let fresh_rec = store
        .load_model_invocation_record(fresh_inv)
        .unwrap()
        .unwrap();
    assert_eq!(fresh_rec.status, ModelInvocationStatus::Failed);
    assert_eq!(
        fresh_rec.error_class.as_deref(),
        Some("provider_unavailable")
    );

    // 3. Possible start on ContinueSession (post_spawn DB abort) MUST run
    // clear_start, hit bogus_scope, preserve known invocation, and keep key fenced.
    // Clear bogus_scope while prior2 settles cleanly (F7 checks slice on live exit).
    fs::remove_dir_all(&bogus_scope).unwrap();
    let id2 = launched(start(&one, "prior2"));
    settled(&store, id2, SessionStatus::Completed);
    fs::create_dir_all(&bogus_scope).unwrap();
    fs::write(bogus_scope.join("cgroup.procs"), [0xff, 0xfe]).unwrap();
    let prior2_inv = store.session_model_invocation_id(id2).unwrap().unwrap();
    store
        .conn
        .execute_batch(
            "CREATE TRIGGER fail_post_spawn BEFORE UPDATE OF status ON sessions
             WHEN NEW.status = 'Running'
             BEGIN SELECT RAISE(ABORT, 'post_spawn_abort'); END;",
        )
        .unwrap();
    let err2 = reply(send(
        &one,
        "ContinueSession",
        json!({"session_id":id2,"query":"possible","idempotency_key":"fenced-key"}),
    ));
    assert_eq!(
        err2["error"]["data"]["code"], "turn_attempt_uncertain",
        "{err2}"
    );
    assert_eq!(err2["error"]["data"]["replayed"], false, "{err2}");
    let entries = preserved_entries(&one);
    let entry = entries
        .iter()
        .find(|e| e["session_id"] == json!(id2))
        .unwrap();
    let preserved_inv: Uuid = serde_json::from_value(entry["invocation_id"].clone()).unwrap();
    assert_eq!(err2["error"]["data"]["invocation_id"], json!(preserved_inv));
    assert_ne!(preserved_inv, prior2_inv);
    assert!(
        entry["reason"]
            .as_str()
            .unwrap()
            .contains("non-utf8 cgroup.procs"),
        "{entry}"
    );
    assert_eq!(
        store
            .load_model_invocation_record(preserved_inv)
            .unwrap()
            .unwrap()
            .status,
        ModelInvocationStatus::Running
    );

    // Remove bogus_scope and trigger: InterruptSessionNow recovers cleanly.
    fs::remove_dir_all(&bogus_scope).unwrap();
    store
        .conn
        .execute_batch("DROP TRIGGER fail_post_spawn")
        .unwrap();
    assert_eq!(reply(now(&one, id2))["result"], json!({"cancelled":true}));
    assert!(preserved_entries(&one).is_empty());
    assert!(matches!(
        store
            .load_model_invocation_record(preserved_inv)
            .unwrap()
            .unwrap()
            .status,
        ModelInvocationStatus::Failed | ModelInvocationStatus::Cancelled
    ));

    // 4. Clean possible-start failure on a queued operator message (post_spawn
    // abort without bogus_scope after atomic T commits Starting + effect_possible)
    // cleans login, closes admission as uncertain, settles Interrupted (never
    // restoring prior Completed after T), and marks the message uncertain.
    let id3 = launched(start(&one, "prior3"));
    settled(&store, id3, SessionStatus::Completed);
    let prior3_inv = store.session_model_invocation_id(id3).unwrap().unwrap();
    let (c3, m3) = login_files(&one, id3);
    store
        .conn
        .execute_batch(
            "CREATE TRIGGER fail_queue_post BEFORE UPDATE OF status ON sessions
             WHEN NEW.status = 'Running'
             BEGIN SELECT RAISE(ABORT, 'queue_post_spawn_abort'); END;",
        )
        .unwrap();
    let q = reply(send(
        &one,
        "QueueOperatorMessage",
        json!({"session_id":id3,"content":"queued-fail","idempotency_key":"q-post"}),
    ));
    assert_eq!(q["result"]["state"], "queued");
    wait("queued post-spawn failure settled", || {
        store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM model_invocations
                 WHERE session_id = ?1 AND purpose = 'session.continue.resume'
                   AND status = 'failed' AND error_class = 'provider_effect_uncertain'",
                [id3.to_string()],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
            == 1
            && store.get_session(id3).unwrap().map(|s| s.status) == Some(SessionStatus::Interrupted)
    });
    store
        .conn
        .execute_batch("DROP TRIGGER fail_queue_post")
        .unwrap();
    assert_eq!(
        store.get_session(id3).unwrap().unwrap().status,
        SessionStatus::Interrupted
    );
    assert_ne!(
        store.session_model_invocation_id(id3).unwrap(),
        Some(prior3_inv)
    );
    assert!(!c3.exists() && !m3.exists());
    assert!(preserved_entries(&one).is_empty());
    let msgs = store.list_operator_messages(id3).unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].state, "uncertain");

    // 5. Clean possible-start failure on fresh LaunchSession (corrupted master
    // login causes seed_for_launch inside spawn_provider_process to fail).
    fs::write(one.user_home.join(".claude/.credentials.json"), "{bad-json").unwrap();
    let missing_err = reply(start(&one, "missing-creds-fresh"));
    assert!(missing_err.get("error").is_some(), "{missing_err}");
    assert!(preserved_entries(&one).is_empty());
    let failed_fresh = store
        .load_sessions()
        .unwrap()
        .into_iter()
        .find(|s| s.id != id && s.id != fresh_row.id && s.id != id2 && s.id != id3)
        .unwrap();
    assert_eq!(failed_fresh.status, SessionStatus::Failed);
    let ff_inv = store
        .session_model_invocation_id(failed_fresh.id)
        .unwrap()
        .unwrap();
    assert_eq!(
        store
            .load_model_invocation_record(ff_inv)
            .unwrap()
            .unwrap()
            .status,
        ModelInvocationStatus::Failed
    );
}

#[test]
fn f2a_preserve_retains_known_invocation_on_store_read_error() {
    let scratch = disk_scratch();
    let one = instance(scratch.path(), "f2a");
    let store = Store::open(&one.home.join("seed.db")).unwrap();

    let id = running(&one, &store, "FINISH");
    let inv = store.session_model_invocation_id(id).unwrap().unwrap();
    let blocker = sandbox(&one, id).join(["rsi", ".db"].concat());
    fs::write(&blocker, b"").unwrap();

    // Corrupt sessions.model_invocation_id so any fallback recovery_invocation
    // lookup would return Err (and previously `.unwrap_or_default()` => None).
    store
        .conn
        .execute(
            "UPDATE sessions SET model_invocation_id = 'corrupt-read-fault' WHERE id = ?1",
            [id.to_string()],
        )
        .unwrap();
    fs::write(sandbox(&one, id).join(".finish"), b"").unwrap();

    wait("preserved with known invocation", || {
        preserved_entries(&one)
            .iter()
            .any(|e| e["session_id"] == json!(id))
    });
    let entries = preserved_entries(&one);
    let entry = entries
        .iter()
        .find(|e| e["session_id"] == json!(id))
        .unwrap();
    assert_eq!(
        entry["invocation_id"],
        json!(inv),
        "F2a: preserve must retain caller's known invocation_id on read fault: {entry}"
    );

    // Restore DB column and remove obstruction: recovery settles cleanly.
    store
        .conn
        .execute(
            "UPDATE sessions SET model_invocation_id = ?1 WHERE id = ?2",
            rusqlite::params![inv.to_string(), id.to_string()],
        )
        .unwrap();
    fs::remove_file(&blocker).unwrap();
    assert_eq!(reply(now(&one, id))["result"], json!({"cancelled":true}));
    assert!(preserved_entries(&one).is_empty());
    settled(&store, id, SessionStatus::Interrupted);
}

#[test]
fn pause_error_resets_recorded_and_reports_false() {
    let scratch = disk_scratch();
    let one = instance(scratch.path(), "pause-err");
    let store = Store::open(&one.home.join("seed.db")).unwrap();

    let id = running(&one, &store, "HOLD");
    let pid = starts(&one, id)[0];
    let inv = store.session_model_invocation_id(id).unwrap().unwrap();

    store
        .conn
        .execute_batch(
            "CREATE TRIGGER deny_pause BEFORE INSERT ON daemon_settings
             WHEN NEW.key LIKE 'manager_operator_pause:%'
             BEGIN SELECT RAISE(ABORT, 'pause_write_denied'); END;",
        )
        .unwrap();

    // Hold G with another session so InterruptSessionNow enters FU5, calls
    // self.pause() (sets recorded=1, hits Err, resets recorded=0), and
    // evaluates self.unconfirmed() AFTER the failed write.
    let gate = lease(&one.user_home.join(".claude/settings.json"));
    let other = start(&one, "other-session");
    reader(&gate);

    let failed = reply(now(&one, id));
    let data = &failed["error"]["data"];
    assert_eq!(data["code"], "interrupt_gate_timeout", "{failed}");
    assert_eq!(data["pause_recorded"], false, "{failed}");
    assert_eq!(data["targets"][0]["invocation_id"], json!(inv));
    assert_eq!(store.get_operator_pause(id).unwrap(), OperatorPause::None);
    assert!(alive(pid));

    drop(gate);
    let other_id = launched(other);
    settled(&store, other_id, SessionStatus::Completed);
    store.conn.execute_batch("DROP TRIGGER deny_pause").unwrap();

    assert_eq!(reply(now(&one, id))["result"], json!({"cancelled":true}));
    assert!(!alive(pid));
    settled(&store, id, SessionStatus::Interrupted);
}
