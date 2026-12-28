// #9664: Integration tests for #9536 S4a — Confined Seed bounded jobs runner,
// #9664: `AgentSubmitJob` / `AgentGetJob` / `AgentListJobs` / `AgentCancelJob`, and
// #9664: `AgentScheduleWake` `mode: "when"` (`when.jobs_terminal`) in `seedd`.
// #9664: Covers I1 28-verb / 26-catalog / 24-MCP / `seed-rpc --seed` parity + #9645 stale
// #9664: pre-S4a sibling probes + 40-table baseline preservation + non-echoing unknown-field
// #9664: and flag-smuggling refusals; I2/I3 R2 `seed_controls` zero-probing isolation,
// #9664: transactional `is_invocation_active` recheck under held SQLite lock, raw-digest
// #9664: idempotent replay vs `job_key_conflict`, `<= 8` active cap, and exhaustive bearer
// #9664: redaction across SQLite and log files; I4 Landlock `enforce` confinement denying
// #9664: `<SEED_HOME>/seed.db`, `<SEED_HOME>/daemon.operator-key`, and `<SEED_HOME>/daemon.sock`,
// #9664: `-pgid` process-group cancellation & wall-timeout, `256 KiB` log cap, `wake: "on_finish"`
// #9664: + `when.jobs_terminal` idle & mid-turn S6c wakes + timeout expiry, `AgentArchiveChild`
// #9664: Gate 5 & `on_terminal` hold on running child jobs, restart `running -> lost`, and
// #9664: `probation_gate` scratch settlement with `source_db_untouched == true`.

#[path = "../src/build_output.rs"]
mod build_output;
#[path = "../src/daemon_git.rs"]
#[allow(dead_code, unused_imports)]
mod daemon_git;
mod support;

// #9664: Shared sibling-binary freshness probe fixing Kaizen #9645 stale target-pool binaries.
#[path = "support/sibling_bins.rs"]
mod sibling_bins;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use rsi_common::seed_verbs::{
    AGENT_JOB_INVALID_REQUEST, AGENT_VERB_NOT_IN_SEED, AGENT_WAKE_INVALID_REQUEST,
    SEED_JOB_LOG_MAX_BYTES, SEED_JOB_MAX_ACTIVE_PER_SESSION, SEED_VERBS, SeedVerbKind, by_method,
    catalog_verbs, mcp_tools, seed_authority_catalog_response,
};
use serde_json::{Value, json};
use uuid::Uuid;

#[cfg(target_os = "linux")]
use std::io::{BufRead, BufReader, ErrorKind, Write};
#[cfg(target_os = "linux")]
use std::os::unix::net::UnixStream;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use chrono::{SecondsFormat, Utc};
#[cfg(target_os = "linux")]
use nix::errno::Errno;
#[cfg(target_os = "linux")]
use nix::sys::signal::kill;
#[cfg(target_os = "linux")]
use nix::unistd::Pid;
#[cfg(target_os = "linux")]
use rsi_common::daemon_message::daemon_message_source;
#[cfg(target_os = "linux")]
use rsi_common::rpc::{INVALID_PARAMS, RpcError, RpcRequest, RpcResponse};
#[cfg(target_os = "linux")]
use rsi_common::seed_verbs::{
    AGENT_JOB_LIMIT_EXCEEDED, JOB_ALREADY_TERMINAL, JOB_KEY_CONFLICT, JOB_NOT_FOUND,
    SEED_SESSION_NOT_FOUND,
};
#[cfg(target_os = "linux")]
use rsi_common::session_token_redaction::SESSION_TOKEN_MARKER;
#[cfg(target_os = "linux")]
use rsi_common::types::{ConversationEvent, Session, SessionStatus};
#[cfg(target_os = "linux")]
use rsid_store::store::Store;
#[cfg(target_os = "linux")]
use rsid_store::store::seed_probation::capture_source_db_fingerprint;
#[cfg(target_os = "linux")]
use rusqlite::{Connection, OptionalExtension, params};
#[cfg(target_os = "linux")]
use support::{Instance, disk_scratch, isolate, repository, run_until_exit, seedd_command, text};

// #9664: Stand-in Claude provider for unfenced multi-worker S4a tests supporting held turns,
// #9664: silent EOF revocation (`drop-<sid>-<turn>`), and per-turn prompt/token/invocation capture.
#[cfg(target_os = "linux")]
const S4A_PROVIDER: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
sid="${SEED_SESSION_ID:-unknown}"
inv="${SEED_MODEL_INVOCATION_ID:-unknown}"
n=$(($(cat "$dir/count-$sid" 2>/dev/null || echo 0) + 1))
echo "$n" > "$dir/count-$sid"
printf '%s' "${SEED_SESSION_TOKEN:-}" > "$dir/token-$sid-$n.txt"
printf '%s' "$inv" > "$dir/inv-$sid-$n.txt"
native="seed-s4a-native-$sid"
prev=""
prompt=""
for arg in "$@"; do
  if [ "$prev" = "--resume" ]; then native="$arg"; fi
  case "$arg" in --resume=*) native="${arg#--resume=}";; esac
  prev="$arg"
  prompt="$arg"
done
printf '%s' "$prompt" > "$dir/prompt-$sid-$n.txt"
printf '{"type":"system","subtype":"init","session_id":"%s","model":"fake-model","claude_code_version":"0.0.0-s4a"}\n' "$native"
printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"s4a-turn-%s-ready"}]}}\n' "$n"
printf 'ready\n' > "$dir/ready-$sid-$n.txt"
while [ ! -e "$dir/release-$sid-$n" ] && [ ! -e "$dir/drop-$sid-$n" ] && [ ! -e "$dir/release-all" ]; do [ -d "$dir" ] || exit 1; sleep 0.02; done
if [ -e "$dir/drop-$sid-$n" ]; then
  printf 'exited\n' > "$dir/exited-$sid-$n.txt"
  exit 0
fi
printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":5,"num_turns":1,"total_cost_usd":0.001,"result":"done-turn-%s","session_id":"%s"}\n' "$n" "$native"
printf 'exited\n' > "$dir/exited-$sid-$n.txt"
"#;

// #9664: Landlock-fenced stand-in Claude provider writing all receipts inside writable `$PWD`
// #9664: (the allocated sandbox) instead of RO `instance.bin`.
#[cfg(target_os = "linux")]
const S4A_FENCED_PROVIDER: &str = r#"#!/bin/sh
sid="${SEED_SESSION_ID:-unknown}"
inv="${SEED_MODEL_INVOCATION_ID:-unknown}"
printf '%s' "${SEED_SESSION_TOKEN:-}" > "$PWD/.s4a-token.txt"
printf '%s' "$inv" > "$PWD/.s4a-inv.txt"
printf '%s' "$CARGO_TARGET_DIR" > "$PWD/.shell-target"
printf 'shell' > "$CARGO_TARGET_DIR/shell-output"
if [ "$CARGO_TARGET_DIR" != "$PWD/target" ]; then
  if (printf bad > "$CARGO_TARGET_DIR/../leak") || cat "$CARGO_TARGET_DIR/../repo-guard-cache/other"; then exit 1; fi
fi
probe="$(dirname "$0")/s4a-bashrc-probe"
if [ -x "$probe" ]; then
  S4A_BASHRC_ENVIRON="/proc/$$/environ" "$probe" --exact --nocapture an_enforced_session_shell_and_job_say_nothing_about_the_unreadable_bashrc > "$PWD/.s4a-shell-bash" 2>&1
fi
native="seed-s4a-fenced-$sid"
printf '{"type":"system","subtype":"init","session_id":"%s","model":"fake-model","claude_code_version":"0.0.0-s4a"}\n' "$native"
printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"s4a-fenced-ready"}]}}\n'
printf 'ready\n' > "$PWD/.s4a-ready"
while [ ! -e "$PWD/.s4a-release" ]; do [ -d "$PWD" ] || exit 1; sleep 0.02; done
printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":5,"num_turns":1,"total_cost_usd":0.001,"result":"fenced-done","session_id":"%s"}\n' "$native"
"#;

// #9664: Stand-in `cargo` executable keyed cleanly by `-p <package>` for deterministic S4a tests
// #9664: (fast pass, exit 7, held jobs, SIGTERM-ignoring grandchild sleeper, 340 KiB log burst,
// #9664: bearer echo, and Landlock `enforce` probe). Uses pure POSIX shell (zero Python).
#[cfg(target_os = "linux")]
const S4A_CARGO: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
pkg=""
prev=""
for arg in "$@"; do
  if [ "$prev" = "-p" ]; then pkg="$arg"; fi
  prev="$arg"
done
case "$pkg" in
  ok_fast)
    printf 'cargo-ok-fast args=%s\n' "$*"
    exit 0
    ;;
  fail_7)
    printf 'cargo-fail-7 stderr\n' >&2
    exit 7
    ;;
  hold_*)
    tag="${pkg#hold_}"
    printf '%s\n' "$$" > "$PWD/.job-started-$tag"
    printf 'holding-job-%s\n' "$tag"
    while [ ! -e "$dir/release-job-$tag" ] && [ ! -e "$dir/release-all-jobs" ]; do [ -d "$dir" ] || exit 1; sleep 0.02; done
    printf 'released-job-%s\n' "$tag"
    exit 0
    ;;
  grandchild_*)
    tag="${pkg#grandchild_}"
    (trap '' TERM; exec sleep 60) &
    gpid=$!
    printf '%s\n' "$gpid" > "$PWD/.grandchild-pid-$tag"
    printf '%s\n' "$$" > "$PWD/.cargo-pid-$tag"
    printf 'grandchild-started-%s pid=%s gpid=%s\n' "$tag" "$$" "$gpid"
    while true; do [ -d "$dir" ] || exit 1; sleep 1; done
    ;;
  biglog)
    chunk="0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
    line="${chunk}${chunk}${chunk}${chunk}${chunk}${chunk}${chunk}${chunk}"
    i=0
    while [ "$i" -lt 700 ]; do
      printf 'biglog-line-%04d %s\n' "$i" "$line"
      i=$((i + 1))
    done
    exit 0
    ;;
  leak_bearer)
    tok="$(cat "$dir/planted-bearer.txt")"
    printf 'stdout-plain=%s\n' "$tok"
    printf 'stdout-embed=aaaaaaaaaaaaaaaaaaaa%sbbbbbbbbbbbbbbbb\n' "$tok"
    printf 'stderr-plain=%s\n' "$tok" >&2
    exit 0
    ;;
  split_bearer)
    tok="$(cat "$dir/planted-bearer.txt")"
    half1="$(printf '%s' "$tok" | cut -c1-32)"
    half2="$(printf '%s' "$tok" | cut -c33-64)"
    printf 'split-a=%s' "$half1"
    sleep 0.15
    printf '%s\n' "$half2"
    pad="zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"
    big="${pad}${pad}${pad}${pad}${pad}${pad}${pad}${pad}"
    printf 'split-b=%s%s' "$big" "$half1"
    sleep 0.15
    printf '%s-end\n' "$half2"
    exit 0
    ;;
  cross_stream_bearer)
    tok="$(cat "$dir/planted-bearer.txt")"
    half1="$(printf '%s' "$tok" | cut -c1-32)"
    half2="$(printf '%s' "$tok" | cut -c33-64)"
    printf 'xstream=%s' "$half1"
    sleep 0.15
    printf '%s-done\n' "$half2" >&2
    exit 0
    ;;
  plant_symlink)
    sdir="$(cat "$dir/sentinel-dir.txt")"
    sfile="$(cat "$dir/sentinel-file.txt")"
    ln -s "$sdir" "$TMPDIR/escape-dir"
    ln -s "$sfile" "$TMPDIR/escape-file"
    mkdir -p "$TMPDIR/nested" "$TMPDIR/ro-sub"
    ln -s "$sdir" "$TMPDIR/nested/deep-escape"
    printf 'temp-data\n' > "$TMPDIR/ro-sub/data.txt"
    chmod 0500 "$TMPDIR/ro-sub"
    printf 'planted-symlinks-ok\n'
    exit 0
    ;;
  crash_short)
    printf '%s\n' "$$" > "$PWD/.job-started-crash"
    sleep 2
    exit 0
    ;;
  bashrc_probe)
    S4A_BASHRC_ENVIRON="/proc/$$/environ" "$dir/s4a-bashrc-probe" --exact --nocapture an_enforced_session_shell_and_job_say_nothing_about_the_unreadable_bashrc > "$PWD/.s4a-job-bash" 2>&1
    exit 0
    ;;
  fence_probe)
    if [ -f "$CARGO_TARGET_DIR/shell-output" ]; then
      if (printf bad > "$CARGO_TARGET_DIR/../leak") || cat "$CARGO_TARGET_DIR/../repo-guard-cache/other"; then exit 1; fi
    fi
    receipt="$CARGO_TARGET_DIR/fence-receipt.txt"
    : > "$receipt"
    for var in SEED_SESSION_TOKEN SEED_HOME SEED_DAEMON_SOCKET_PATH SEED_SOCKET RSI_SESSION_TOKEN RSI_HOME; do
      eval "val=\${$var:-}"
      if [ -z "$val" ]; then
        printf 'ENV_ABSENT_%s=ok\n' "$var" >> "$receipt"
      else
        printf 'ENV_LEAKED_%s=%s\n' "$var" "$val" >> "$receipt"
      fi
    done
    printf 'HOME=%s\n' "${HOME:-}" >> "$receipt"
    printf 'TMPDIR=%s\n' "${TMPDIR:-}" >> "$receipt"
    printf 'CARGO_TARGET_DIR=%s\n' "${CARGO_TARGET_DIR:-}" >> "$receipt"
    if printf 'ok\n' > "$TMPDIR/probe.txt" && printf 'ok\n' > "$HOME/probe.txt" && printf 'ok\n' > "$CARGO_TARGET_DIR/probe.txt"; then
      printf 'SCRATCH_WRITE=ok\n' >> "$receipt"
    else
      printf 'SCRATCH_WRITE=fail\n' >> "$receipt"
    fi
    seed_home="$(cat "$dir/probe-seed-home.txt")"
    probe_out="$(S4A_FENCE_PROBE_HOME="$seed_home" "$dir/s4a-sock-probe" --exact --test-threads=1 --nocapture s4a_i4_landlock_enforce_confinement_denies_seed_home_and_daemon_sock 2>&1 || true)"
    case "$probe_out" in
      *DB_EACCES*) printf 'SEED_DB_DENIED=ok\n' >> "$receipt" ;;
      *) printf 'SEED_DB_DENIED=fail(%s)\n' "$probe_out" >> "$receipt" ;;
    esac
    case "$probe_out" in
      *KEY_EACCES*) printf 'OP_KEY_DENIED=ok\n' >> "$receipt" ;;
      *) printf 'OP_KEY_DENIED=fail(%s)\n' "$probe_out" >> "$receipt" ;;
    esac
    case "$probe_out" in
      *SOCK_EACCES*) printf 'SOCK_DENIED=ok\n' >> "$receipt" ;;
      *) printf 'SOCK_DENIED=fail(%s)\n' "$probe_out" >> "$receipt" ;;
    esac
    cat "$receipt"
    exit 0
    ;;
  *)
    printf 'cargo-default args=%s\n' "$*"
    exit 0
    ;;
esac
"#;

#[cfg(target_os = "linux")]
struct LiveWorker {
    session_id: Uuid,
    turn: usize,
    token: String,
    cgroup: String,
}

#[cfg(target_os = "linux")]
fn with_peer_cgroup(root: &Path, name: &str) -> (Instance, PathBuf) {
    let dir = root.join(name);
    fs::create_dir_all(&dir).expect("create instance dir");
    let view = dir.join("peer-cgroup");
    fs::write(&view, "0::/\n").expect("write initial unrestricted peer-cgroup");
    let instance = Instance::start(root, name);
    (instance, view)
}

#[cfg(target_os = "linux")]
fn set_peer_cgroup(view: &Path, cgroup: &str) {
    fs::write(view, cgroup).expect("update peer-cgroup");
}

#[cfg(target_os = "linux")]
fn install_fake_cargo(instance: &Instance) {
    let cargo_path = instance.bin.join("cargo");
    fs::write(&cargo_path, S4A_CARGO).expect("write stand-in cargo");
    fs::set_permissions(&cargo_path, fs::Permissions::from_mode(0o755)).expect("chmod cargo");
    support::staged::ready(&cargo_path);
}

#[cfg(target_os = "linux")]
fn write_master_login(instance: &Instance) {
    let master = instance.user_home.join(".claude");
    fs::create_dir_all(&master).expect("create master claude dir");
    fs::write(master.join("settings.json"), "{}").expect("write settings");
    let login = json!({
        "claudeAiOauth": {
            "accessToken": "decoy-access",
            "refreshToken": "decoy-refresh",
            "expiresAt": Utc::now().timestamp_millis() + 86_400_000,
            "scopes": ["user:inference"],
            "subscriptionType": "max"
        }
    });
    fs::write(master.join(".credentials.json"), login.to_string()).expect("write credentials");
}

#[cfg(target_os = "linux")]
fn refusal_code(err: &RpcError) -> Option<&str> {
    err.data
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
}

#[cfg(target_os = "linux")]
fn wait_for<T>(label: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(value) = f() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {label}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[cfg(target_os = "linux")]
fn run_unfenced(instance: &Instance, view: &Path) {
    set_peer_cgroup(view, "0::/\n");
    instance
        .client()
        .call(
            "UpdateDaemonConfig",
            json!({ "field": "worker_fs_isolation", "value": "off" }),
        )
        .expect("worker_fs_isolation off");
}

#[cfg(target_os = "linux")]
fn wait_for_status(instance: &Instance, view: &Path, session_id: Uuid, want: SessionStatus) {
    wait_for(&format!("status {want:?} for {session_id}"), || {
        set_peer_cgroup(view, "0::/\n");
        let session: Session = instance
            .client()
            .read("GetSession", json!({ "session_id": session_id }));
        (session.status == want).then_some(())
    });
}

#[cfg(target_os = "linux")]
fn minted_worker_unit_from_stderr(instance: &Instance, invocation_id: Uuid) -> String {
    let prefix = format!(
        "{}{invocation_id}-",
        rsi_common::identity::WORKER_UNIT_PREFIX
    );
    wait_for(&format!("minted worker_unit for {invocation_id}"), || {
        let stderr = instance.stderr();
        stderr.lines().find_map(|line| {
            let start = line.find(&prefix)?;
            let rest = &line[start..];
            let end = rest.find(".scope")? + ".scope".len();
            Some(rest[..end].to_string())
        })
    })
}

#[cfg(target_os = "linux")]
fn exchange_with_token(
    socket: &Path,
    method: &str,
    params: Value,
    session_token: Option<&str>,
) -> RpcResponse {
    let mut stream = UnixStream::connect(socket).expect("connect seedd");
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .expect("read timeout");
    let request = RpcRequest {
        jsonrpc: "2.0".into(),
        id: Some(json!(1)),
        method: method.into(),
        params,
        session_token: session_token.map(|t| t.to_string().into()),
        operator_key: None,
    };
    let line = serde_json::to_string(&request).expect("serialize request");
    writeln!(stream, "{line}").expect("write request");
    stream.flush().expect("flush request");
    let mut reply = String::new();
    BufReader::new(stream)
        .read_line(&mut reply)
        .expect("read response");
    serde_json::from_str(reply.trim()).expect("parse RpcResponse")
}

#[cfg(target_os = "linux")]
fn call_as_worker(
    instance: &Instance,
    view: &Path,
    worker: &LiveWorker,
    method: &str,
    params: Value,
) -> RpcResponse {
    set_peer_cgroup(view, &worker.cgroup);
    exchange_with_token(&instance.socket, method, params, Some(&worker.token))
}

#[cfg(target_os = "linux")]
fn wait_for_worker_turn(instance: &Instance, session_id: Uuid, turn: usize) -> LiveWorker {
    let ready_path = instance.bin.join(format!("ready-{session_id}-{turn}.txt"));
    wait_for(&format!("ready {session_id} turn {turn}"), || {
        ready_path.is_file().then_some(())
    });
    let token = fs::read_to_string(instance.bin.join(format!("token-{session_id}-{turn}.txt")))
        .expect("read token");
    assert_eq!(token.len(), 64, "minted token must be 64 lowercase hex");
    let inv: Uuid = fs::read_to_string(instance.bin.join(format!("inv-{session_id}-{turn}.txt")))
        .expect("read inv")
        .trim()
        .parse()
        .expect("parse inv uuid");
    let unit = minted_worker_unit_from_stderr(instance, inv);
    let cgroup = format!("0::/{}/{}\n", rsi_common::identity::SLICE_WORKERS, unit);
    LiveWorker {
        session_id,
        turn,
        token,
        cgroup,
    }
}

#[cfg(target_os = "linux")]
fn release_worker(instance: &Instance, view: &Path, worker: &LiveWorker) {
    fs::write(
        instance
            .bin
            .join(format!("release-{}-{}", worker.session_id, worker.turn)),
        "go\n",
    )
    .expect("release worker");
    wait_for_status(instance, view, worker.session_id, SessionStatus::Completed);
}

#[cfg(target_os = "linux")]
fn launch_root_worker(
    instance: &Instance,
    view: &Path,
    working_dir: &Path,
    query: &str,
) -> LiveWorker {
    set_peer_cgroup(view, "0::/\n");
    let launched = instance
        .client()
        .call(
            "LaunchSession",
            json!({
                "query": query,
                "working_dir": working_dir.to_string_lossy(),
                "tags": ["s4a"],
            }),
        )
        .expect("LaunchSession");
    let sid: Uuid = launched["session_id"]
        .as_str()
        .expect("session_id")
        .parse()
        .expect("uuid");
    wait_for_worker_turn(instance, sid, 1)
}

#[cfg(target_os = "linux")]
fn spawn_child_via_agent(
    instance: &Instance,
    view: &Path,
    parent: &LiveWorker,
    query: &str,
    key: &str,
) -> Uuid {
    let resp = call_as_worker(
        instance,
        view,
        parent,
        "AgentSpawnChild",
        json!({ "query": query, "idempotency_key": key }),
    )
    .result
    .expect("AgentSpawnChild");
    resp["session_id"]
        .as_str()
        .expect("child session_id")
        .parse()
        .expect("child uuid")
}

#[cfg(target_os = "linux")]
fn wait_for_job_terminal(
    instance: &Instance,
    view: &Path,
    worker: &LiveWorker,
    job_id: &str,
) -> Value {
    wait_for(&format!("job {job_id} terminal"), || {
        let res = call_as_worker(
            instance,
            view,
            worker,
            "AgentGetJob",
            json!({ "job_id": job_id, "log_tail_bytes": 16_384 }),
        )
        .result
        .expect("AgentGetJob");
        matches!(res["state"].as_str(), Some("succeeded" | "failed" | "lost")).then_some(res)
    })
}

#[cfg(target_os = "linux")]
fn main_table_exists(db_path: &Path, table: &str) -> bool {
    let conn = Connection::open(db_path).expect("open seed.db");
    conn.query_row(
        "SELECT 1 FROM main.sqlite_master WHERE type = 'table' AND name = ?1",
        params![table],
        |row| row.get::<_, i64>(0),
    )
    .optional()
    .expect("query sqlite_master")
    .is_some()
}

#[cfg(target_os = "linux")]
fn store_lock_is_contended_as_worker(instance: &Instance, worker: &LiveWorker) -> bool {
    let Ok(mut stream) = UnixStream::connect(&instance.socket) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(150)));
    let mut req = RpcRequest::new("AgentGetAuthorityCatalog", json!({}));
    req.session_token = Some(worker.token.as_str().into());
    if writeln!(stream, "{}", serde_json::to_string(&req).unwrap()).is_err()
        || stream.flush().is_err()
    {
        return false;
    }
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => true,
        _ => false,
    }
}

#[cfg(target_os = "linux")]
fn token_is_revoked_in_registry(instance: &Instance, worker: &LiveWorker) -> bool {
    let Ok(mut stream) = UnixStream::connect(&instance.socket) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(150)));
    let mut req = RpcRequest::new("AgentGetAuthorityCatalog", json!({}));
    req.session_token = Some(worker.token.as_str().into());
    if writeln!(stream, "{}", serde_json::to_string(&req).unwrap()).is_err()
        || stream.flush().is_err()
    {
        return false;
    }
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(n) if n > 0 => serde_json::from_str::<RpcResponse>(line.trim())
            .ok()
            .and_then(|resp| resp.error)
            .is_some_and(|err| refusal_code(&err) == Some("agent_verb_unknown_session_token")),
        _ => false,
    }
}

#[cfg(target_os = "linux")]
fn pid_is_dead(pid: i32) -> bool {
    matches!(kill(Pid::from_raw(pid), None), Err(Errno::ESRCH))
}

// #9664: I1 — Verify 28-verb / 26-catalog / 24-MCP parity, non-Seed verb exclusion, non-echoing
// #9664: unknown-field & flag-smuggling refusals, `when.jobs_terminal` bounds, and #9645 stale
// #9664: pre-S4a sibling binary probes (runs on all OSes).
#[test]
fn seed_s4a_parity_non_echoing_validation_and_9645_sibling_probes() {
    assert_eq!(SEED_VERBS.len(), 28);
    assert_eq!(catalog_verbs().count(), 26);
    assert_eq!(mcp_tools().count(), 24);
    assert_eq!(SEED_JOB_MAX_ACTIVE_PER_SESSION, 8);
    assert_eq!(SEED_JOB_LOG_MAX_BYTES, 262_144);

    let expected_tools: Vec<&str> = mcp_tools().filter_map(|v| v.tool_name).collect();
    assert_eq!(
        expected_tools,
        vec![
            "rsi_control_authority_catalog",
            "rsi_control_get_issue",
            "rsi_control_list_issues",
            "rsi_control_create_issue",
            "rsi_control_update_issue",
            "rsi_control_update_issue_status",
            "rsi_control_get_status",
            "rsi_control_read_session_events",
            "rsi_control_spawn_child",
            "rsi_control_continue_child",
            "rsi_control_halt",
            "rsi_control_set_issue_dependency",
            "rsi_control_list_issue_events",
            "rsi_control_archive_issue",
            "rsi_control_restore_issue",
            "rsi_control_send_message",
            "rsi_control_archive_child",
            "rsi_control_schedule_wake",
            "rsi_control_list_wakes",
            "rsi_control_cancel_wake",
            "rsi_control_submit_job",
            "rsi_control_get_job",
            "rsi_control_list_jobs",
            "rsi_control_cancel_job",
        ]
    );
    for (method, tool) in [
        ("AgentSubmitJob", "rsi_control_submit_job"),
        ("AgentGetJob", "rsi_control_get_job"),
        ("AgentListJobs", "rsi_control_list_jobs"),
        ("AgentCancelJob", "rsi_control_cancel_job"),
    ] {
        let entry = SEED_VERBS
            .iter()
            .find(|v| v.method == method)
            .expect("S4a job verb present in SEED_VERBS");
        assert_eq!(entry.kind, SeedVerbKind::AgentControl);
        assert_eq!(entry.tool_name, Some(tool));
    }

    // #9664: Authority catalog exposes 26 verbs and keeps manager/landing verbs outside SEED_VERBS.
    let sid = Uuid::new_v4();
    let catalog = seed_authority_catalog_response(sid, &json!({})).expect("catalog response");
    assert_eq!(catalog["controls"].as_array().unwrap().len(), 26);
    for verb in [
        "AgentSubmitJob",
        "AgentGetJob",
        "AgentListJobs",
        "AgentCancelJob",
    ] {
        let entry = seed_authority_catalog_response(sid, &json!({ "verb": verb }))
            .expect("catalog lookup for S4a job verb");
        assert_eq!(entry["control"]["method"], verb);
    }
    for excluded in [
        "AgentPublishSource",
        "AgentEnqueueLandingSource",
        "AgentEnqueueLanding",
        "AgentListDeployments",
    ] {
        let err = seed_authority_catalog_response(sid, &json!({ "verb": excluded }))
            .expect_err("non-Seed verb must stay excluded");
        assert_eq!(err.0, AGENT_VERB_NOT_IN_SEED);
    }

    // #9664: Non-echoing unknown-key, non-object, `--features`, and leading-`-` flag-smuggling checks.
    let sentinel = "secret_unknown_bearer_probe_9664";
    for (method, bad_params) in [
        ("AgentSubmitJob", json!(["build", "k1"])),
        (
            "AgentGetJob",
            json!(["12345678-1234-4123-8123-123456789abc"]),
        ),
        ("AgentListJobs", json!(["01234567"])),
        (
            "AgentCancelJob",
            json!(["12345678-1234-4123-8123-123456789abc"]),
        ),
        (
            "AgentSubmitJob",
            json!({"kind": "build", "idempotency_key": "k1", sentinel: "leak"}),
        ),
        (
            "AgentSubmitJob",
            json!({"kind": "build", "idempotency_key": "k1", "params": { sentinel: "leak" }}),
        ),
        (
            "AgentSubmitJob",
            json!({"kind": "build", "idempotency_key": "k1", "params": { "features": ["x"] }}),
        ),
        (
            "AgentSubmitJob",
            json!({"kind": "test", "idempotency_key": "k1", "params": { "features": ["x"] }}),
        ),
        (
            "AgentSubmitJob",
            json!({"kind": "landing", "idempotency_key": "k1"}),
        ),
        (
            "AgentSubmitJob",
            json!({"kind": "cloud_gate", "idempotency_key": "k1"}),
        ),
        (
            "AgentSubmitJob",
            json!({"kind": "build", "idempotency_key": "k1", "params": { "package": "-p" }}),
        ),
        (
            "AgentSubmitJob",
            json!({"kind": "build", "idempotency_key": "k1", "params": { "bins": ["--manifest-path"] }}),
        ),
        (
            "AgentSubmitJob",
            json!({"kind": "test", "idempotency_key": "k1", "params": { "filters": ["--nocapture"] }}),
        ),
        (
            "AgentSubmitJob",
            json!({"kind": "test", "idempotency_key": "k1", "params": { "filters": ["-foo"] }}),
        ),
        (
            "AgentSubmitJob",
            json!({"kind": "test", "idempotency_key": "k1", "params": { "test_threads": 0 }}),
        ),
        (
            "AgentSubmitJob",
            json!({"kind": "test", "idempotency_key": "k1", "params": { "test_threads": 65 }}),
        ),
        (
            "AgentSubmitJob",
            json!({"kind": "build", "idempotency_key": "k1", "timeout_seconds": 0}),
        ),
        (
            "AgentSubmitJob",
            json!({"kind": "build", "idempotency_key": "k1", "timeout_seconds": 1_801}),
        ),
        (
            "AgentGetJob",
            json!({"job_id": "12345678-1234-4123-8123-123456789abc", sentinel: true}),
        ),
        ("AgentListJobs", json!({ sentinel: true })),
        (
            "AgentCancelJob",
            json!({"job_id": "12345678-1234-4123-8123-123456789abc", sentinel: true}),
        ),
    ] {
        let err = by_method(method)
            .expect("S4a job verb present")
            .validate_params(&bad_params)
            .expect_err("must reject invalid job payload");
        assert_eq!(err.0, AGENT_JOB_INVALID_REQUEST, "{method} {bad_params}");
        assert!(
            !err.1.contains(sentinel) && !err.1.contains("features"),
            "diagnostic for {method} must never echo unknown key: {}",
            err.1
        );
    }

    // #9664: `AgentScheduleWake` `mode: "when"` bounds & non-echoing `when.*` unknown-key checks.
    let valid_u = Uuid::new_v4().to_string();
    let too_many: Vec<String> = (0..17).map(|_| Uuid::new_v4().to_string()).collect();
    for bad_wake in [
        json!({"mode": "when", "when": {"jobs_terminal": []}, "message": "empty"}),
        json!({"mode": "when", "when": {"jobs_terminal": too_many}, "message": "too many"}),
        json!({"mode": "when", "when": {"jobs_terminal": [Uuid::nil().to_string()]}, "message": "nil"}),
        json!({"mode": "when", "when": {"jobs_terminal": [valid_u.to_uppercase()]}, "message": "upper"}),
        json!({"mode": "when", "when": {"jobs_terminal": [valid_u, valid_u]}, "message": "dup"}),
        json!({"mode": "when", "when": {"jobs_terminal": [valid_u], sentinel: true}, "message": "unk"}),
        json!({"mode": "when", "when": {"jobs_terminal": [valid_u]}, "in_seconds": 10, "message": "mix"}),
        json!({"mode": "when", "when": {"jobs_terminal": [valid_u]}, "timeout_seconds": 0, "message": "t0"}),
        json!({"mode": "when", "when": {"jobs_terminal": [valid_u]}, "timeout_seconds": 86_401, "message": "tbig"}),
        json!({"mode": "resume", "in_seconds": 10, "when": {"jobs_terminal": [valid_u]}, "message": "wrong mode"}),
    ] {
        let err = by_method("AgentScheduleWake")
            .unwrap()
            .validate_params(&bad_wake)
            .expect_err("must reject invalid when payload");
        assert_eq!(err.0, AGENT_WAKE_INVALID_REQUEST, "{bad_wake}");
        assert!(
            !err.1.contains(sentinel),
            "when diagnostic must never echo unknown key: {}",
            err.1
        );
    }

    // #9664: Kaizen #9645 — prove stale pre-S4a 24-verb / 20-tool sibling binaries classify `Stale`.
    let tmp = tempfile::tempdir().expect("tempdir for s4a probe test");
    let pre_s4a_tools: Vec<Value> = expected_tools[..20]
        .iter()
        .map(|name| json!({ "name": name }))
        .collect();
    let stale_mcp = tmp.path().join("pre-s4a-seed-agent-mcp");
    fs::write(
        &stale_mcp,
        format!(
            "#!/bin/sh\nprintf '%s\\n' '{}'\n",
            json!({ "jsonrpc": "2.0", "id": 1, "result": { "tools": pre_s4a_tools } })
        ),
    )
    .expect("write stale mcp");
    fs::set_permissions(&stale_mcp, fs::Permissions::from_mode(0o755)).expect("chmod stale mcp");
    assert!(matches!(
        sibling_bins::probe_sibling_mcp(&stale_mcp, &expected_tools),
        sibling_bins::SiblingMcpProbe::Stale { reason, .. } if reason.contains("20") && reason.contains("24")
    ));

    let pre_s4a_methods = SEED_VERBS
        .iter()
        .filter(|v| {
            v.kind != SeedVerbKind::Hook
                && !matches!(
                    v.method,
                    "AgentSubmitJob" | "AgentGetJob" | "AgentListJobs" | "AgentCancelJob"
                )
        })
        .map(|v| v.method)
        .collect::<Vec<_>>()
        .join("\\n");
    let stale_rpc = tmp.path().join("pre-s4a-seed-rpc");
    fs::write(
        &stale_rpc,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"--seed\" ] && [ \"$2\" = \"agent\" ]; then printf '{pre_s4a_methods}\\n'; exit 0; fi\nexit 1\n"
        ),
    )
    .expect("write stale rpc");
    fs::set_permissions(&stale_rpc, fs::Permissions::from_mode(0o755)).expect("chmod stale rpc");
    assert!(matches!(
        sibling_bins::probe_sibling_rpc(&stale_rpc, SEED_VERBS),
        sibling_bins::SiblingRpcProbe::Stale { reason, .. } if reason.contains("AgentSubmitJob")
    ));

    // #9664: Verify fresh sibling `seed-agent-mcp` and `seed-rpc` binaries when built.
    let seedd_bin = Path::new(env!("CARGO_BIN_EXE_seedd"));
    let mcp_bin = sibling_bins::sibling_bin_path(seedd_bin, "seed-agent-mcp");
    match sibling_bins::probe_sibling_mcp(&mcp_bin, &expected_tools) {
        sibling_bins::SiblingMcpProbe::Fresh(_) => {}
        other if sibling_bins::require_sibling_bins() => {
            panic!("SEED_REQUIRE_SIBLING_BINS=1 requires fresh seed-agent-mcp: {other:?}");
        }
        sibling_bins::SiblingMcpProbe::Missing(_) | sibling_bins::SiblingMcpProbe::Stale { .. } => {
        }
    }
    let rpc_bin = sibling_bins::sibling_bin_path(seedd_bin, "seed-rpc");
    match sibling_bins::probe_sibling_rpc(&rpc_bin, SEED_VERBS) {
        sibling_bins::SiblingRpcProbe::Fresh(path) => {
            for verb in [
                "AgentSubmitJob",
                "AgentGetJob",
                "AgentListJobs",
                "AgentCancelJob",
            ] {
                let out = Command::new(&path)
                    .args(["--seed", verb, "--schema"])
                    .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1")
                    .output()
                    .expect("run seed-rpc --seed <job> --schema");
                assert!(
                    out.status.success(),
                    "seed-rpc --seed {verb} --schema failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                let schema: Value =
                    serde_json::from_slice(&out.stdout).expect("parse job schema JSON");
                assert_eq!(schema["method"], verb);
            }
        }
        other if sibling_bins::require_sibling_bins() => {
            panic!("SEED_REQUIRE_SIBLING_BINS=1 requires fresh seed-rpc: {other:?}");
        }
        sibling_bins::SiblingRpcProbe::Missing(_) | sibling_bins::SiblingRpcProbe::Stale { .. } => {
        }
    }
}

// #9664: I2 + I3 — 40-table baseline preservation before first job, R2 `seed_controls`
// #9664: zero-probing isolation, exact idempotent replay vs `job_key_conflict`, `<= 8` active
// #9664: cap, exhaustive live-bearer SQLite + log redaction, and transactional
// #9664: `is_invocation_active` recheck under held SQLite lock for Submit & Cancel.
#[cfg(target_os = "linux")]
#[test]
fn s4a_i2_i3_r2_isolation_lazy_ddl_idempotency_caps_redaction_and_tx_revocation() {
    let root = disk_scratch();
    let repo = repository(&root.path().join("repo-s4a-i2-i3"));
    let (mut instance, view) = with_peer_cgroup(root.path(), "daemon-s4a-i2-i3");
    instance.install_provider(S4A_PROVIDER);
    install_fake_cargo(&instance);
    run_unfenced(&instance, &view);

    let db_path = instance.home.join(rsi_common::identity::DB_FILENAME);
    let parent = launch_root_worker(&instance, &view, &repo, "parent root");
    let foreign = launch_root_worker(&instance, &view, &repo, "foreign root");
    let child_a_id = spawn_child_via_agent(&instance, &view, &parent, "child a", "sp-a");
    let child_a = wait_for_worker_turn(&instance, child_a_id, 1);
    let child_b_id = spawn_child_via_agent(&instance, &view, &parent, "child b", "sp-b");
    let child_b = wait_for_worker_turn(&instance, child_b_id, 1);

    // #9664: 40-table baseline preservation — `main.agent_jobs` absent before first admitted job.
    assert!(
        !main_table_exists(&db_path, "agent_jobs"),
        "fresh seed.db must not create main.agent_jobs at boot"
    );
    let empty_list = call_as_worker(&instance, &view, &parent, "AgentListJobs", json!({}))
        .result
        .expect("empty AgentListJobs before table creation");
    assert_eq!(empty_list["jobs"], json!([]));
    assert_eq!(empty_list["session_id"], json!(parent.session_id));

    let missing_id = Uuid::new_v4();
    let get_before = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentGetJob",
        json!({ "job_id": missing_id }),
    )
    .error
    .expect("AgentGetJob before table creation");
    assert_eq!(refusal_code(&get_before), Some(JOB_NOT_FOUND));

    let bad_source = call_as_worker(
        &instance,
        &view,
        &child_a,
        "AgentSubmitJob",
        json!({
            "kind": "build",
            "idempotency_key": "bad-src",
            "source_session_id": parent.session_id,
        }),
    )
    .error
    .expect("child cannot submit with parent source_session_id");
    assert_eq!(bad_source.code, INVALID_PARAMS);
    assert_eq!(refusal_code(&bad_source), Some(SEED_SESSION_NOT_FOUND));

    let bad_when = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentScheduleWake",
        json!({
            "mode": "when",
            "when": { "jobs_terminal": [missing_id] },
            "message": "missing job",
        }),
    )
    .error
    .expect("when.jobs_terminal referencing missing job must refuse");
    assert_eq!(refusal_code(&bad_when), Some(JOB_NOT_FOUND));

    assert!(
        !main_table_exists(&db_path, "agent_jobs"),
        "reads and refused writes must never create main.agent_jobs"
    );

    // #9664: Exhaustive live-bearer redaction across SQLite columns and `<SEED_HOME>/jobs/<id>.log`.
    fs::write(instance.bin.join("planted-bearer.txt"), &parent.token).expect("plant bearer");
    let bearer_key = format!("k-bearer-{}-end", parent.token);
    let bearer_name = format!("job-{}-label", parent.token);
    let bearer_job = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentSubmitJob",
        json!({
            "kind": "build",
            "idempotency_key": bearer_key,
            "name": bearer_name,
            "wake": "none",
            "params": { "command": "check", "package": "leak_bearer" },
        }),
    )
    .result
    .expect("admitted bearer-bearing job");
    assert_eq!(bearer_job["deduplicated"], json!(false));
    let bearer_job_id = bearer_job["id"].as_str().expect("job id").to_string();
    assert!(
        main_table_exists(&db_path, "agent_jobs"),
        "first admitted AgentSubmitJob lazily creates main.agent_jobs"
    );

    let bearer_settled = wait_for_job_terminal(&instance, &view, &parent, &bearer_job_id);
    assert_eq!(bearer_settled["state"], json!("succeeded"));
    assert_eq!(bearer_settled["exit_code"], json!(0));
    let wire_json = serde_json::to_string(&bearer_settled).unwrap();
    assert!(
        !wire_json.contains(&parent.token),
        "AgentGetJob must never leak live bearer: {wire_json}"
    );
    assert!(
        wire_json.contains(SESSION_TOKEN_MARKER),
        "AgentGetJob must redact live bearer to [REDACTED]: {wire_json}"
    );

    // #9664: Verify raw SQLite tables and raw log file on disk contain zero plaintext bearer.
    let log_disk = fs::read_to_string(
        instance
            .home
            .join("jobs")
            .join(format!("{bearer_job_id}.log")),
    )
    .expect("read job log from disk");
    assert!(
        !log_disk.contains(&parent.token),
        "log on disk leaked bearer"
    );
    assert!(
        log_disk.contains(&format!("stdout-plain={SESSION_TOKEN_MARKER}"))
            && log_disk.contains(&format!(
                "stdout-embed=aaaaaaaaaaaaaaaaaaaa{SESSION_TOKEN_MARKER}bbbbbbbbbbbbbbbb"
            ))
            && log_disk.contains(&format!("stderr-plain={SESSION_TOKEN_MARKER}")),
        "log on disk missing expected redacted lines: {log_disk}"
    );
    {
        let conn = Connection::open(&db_path).expect("open seed.db");
        for (sql, label) in [
            (
                "SELECT COUNT(*) FROM main.agent_jobs WHERE name LIKE ?1 OR params_json LIKE ?1 OR idempotency_key LIKE ?1 OR COALESCE(result_json,'') LIKE ?1",
                "main.agent_jobs",
            ),
            (
                "SELECT COUNT(*) FROM main.daemon_settings WHERE key LIKE ?1 OR value LIKE ?1",
                "main.daemon_settings",
            ),
        ] {
            let pattern = format!("%{}%", parent.token);
            let hits: i64 = conn
                .query_row(sql, params![pattern], |row| row.get(0))
                .expect("query raw sqlite redaction");
            assert_eq!(hits, 0, "{label} leaked plaintext bearer");
        }
    }

    // #9664: Exact idempotent replay returns `deduplicated: true` even after job settled,
    // #9664: while mismatched parameters with same `idempotency_key` return `job_key_conflict`.
    let replay = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentSubmitJob",
        json!({
            "kind": "build",
            "idempotency_key": bearer_key,
            "name": bearer_name,
            "wake": "none",
            "params": { "command": "check", "package": "leak_bearer" },
        }),
    )
    .result
    .expect("exact idempotent replay");
    assert_eq!(replay["id"], json!(bearer_job_id));
    assert_eq!(replay["deduplicated"], json!(true));

    let conflict = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentSubmitJob",
        json!({
            "kind": "build",
            "idempotency_key": bearer_key,
            "name": "different-name",
            "wake": "none",
            "params": { "command": "check", "package": "leak_bearer" },
        }),
    )
    .error
    .expect("different params with same idempotency_key must conflict");
    assert_eq!(refusal_code(&conflict), Some(JOB_KEY_CONFLICT));

    // #9664: Blocker 3 — Streaming bearer-token redaction across separate write + sleep flushes
    // #9664: (both short split and >512-byte no-newline split across the 256-byte rolling window).
    let split_sub = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentSubmitJob",
        json!({
            "kind": "build",
            "idempotency_key": "split-bearer-1",
            "wake": "none",
            "params": { "command": "check", "package": "split_bearer" },
        }),
    )
    .result
    .expect("submit split_bearer job");
    let split_job_id = split_sub["id"].as_str().unwrap().to_string();
    let split_settled = wait_for_job_terminal(&instance, &view, &parent, &split_job_id);
    assert_eq!(split_settled["state"], json!("succeeded"));
    let split_log_disk = fs::read_to_string(
        instance
            .home
            .join("jobs")
            .join(format!("{split_job_id}.log")),
    )
    .expect("read split_bearer log from disk");
    assert!(
        !split_log_disk.contains(&parent.token),
        "split-chunk log on disk leaked raw live bearer: {split_log_disk}"
    );
    assert!(
        split_log_disk.contains(&format!("split-a={SESSION_TOKEN_MARKER}"))
            && split_log_disk.contains(&format!("{SESSION_TOKEN_MARKER}-end")),
        "split-chunk log on disk missing expected [REDACTED] markers: {split_log_disk}"
    );
    let split_wire = serde_json::to_string(&split_settled).unwrap();
    assert!(!split_wire.contains(&parent.token));
    assert!(split_wire.contains(SESSION_TOKEN_MARKER));

    // #9664: Round-3 — Cross-stream bearer redaction: first 32 hex chars on stdout, second 32
    // #9664: hex chars on stderr, proving unified `RedactingCappedLogWriter` redacts the seam!
    let xstream_sub = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentSubmitJob",
        json!({
            "kind": "build",
            "idempotency_key": "cross-stream-bearer-1",
            "wake": "none",
            "params": { "command": "check", "package": "cross_stream_bearer" },
        }),
    )
    .result
    .expect("submit cross_stream_bearer job");
    let xstream_job_id = xstream_sub["id"].as_str().unwrap().to_string();
    let xstream_settled = wait_for_job_terminal(&instance, &view, &parent, &xstream_job_id);
    assert_eq!(xstream_settled["state"], json!("succeeded"));
    let xstream_log_disk = fs::read_to_string(
        instance
            .home
            .join("jobs")
            .join(format!("{xstream_job_id}.log")),
    )
    .expect("read cross_stream_bearer log from disk");
    assert!(
        !xstream_log_disk.contains(&parent.token),
        "cross-stream log on disk leaked raw live bearer: {xstream_log_disk}"
    );
    assert!(
        xstream_log_disk.contains(&format!("xstream={SESSION_TOKEN_MARKER}-done")),
        "cross-stream log on disk missing expected [REDACTED] marker: {xstream_log_disk}"
    );
    let xstream_wire = serde_json::to_string(&xstream_settled).unwrap();
    assert!(!xstream_wire.contains(&parent.token));
    assert!(xstream_wire.contains(&format!("xstream={SESSION_TOKEN_MARKER}-done")));

    // #9664: Blocker 2 — Descriptor-relative scratch cleanup unlinks planted symlinks inside
    // #9664: `$TMPDIR` (plus `0500` nested subdirs) while leaving outside targets 100% intact.
    let sentinel_dir = root.path().join("outside-sentinel-dir");
    fs::create_dir_all(&sentinel_dir).expect("create outside sentinel dir");
    let sentinel_nested = sentinel_dir.join("precious.txt");
    fs::write(&sentinel_nested, "DO_NOT_DELETE_DIR").expect("write sentinel nested file");
    let sentinel_file = root.path().join("outside-sentinel-file.txt");
    fs::write(&sentinel_file, "DO_NOT_DELETE_FILE").expect("write sentinel file");
    fs::write(
        instance.bin.join("sentinel-dir.txt"),
        sentinel_dir.to_string_lossy().as_bytes(),
    )
    .expect("write sentinel dir path");
    fs::write(
        instance.bin.join("sentinel-file.txt"),
        sentinel_file.to_string_lossy().as_bytes(),
    )
    .expect("write sentinel file path");
    let sym_sub = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentSubmitJob",
        json!({
            "kind": "build",
            "idempotency_key": "plant-symlink-1",
            "wake": "none",
            "params": { "command": "check", "package": "plant_symlink" },
        }),
    )
    .result
    .expect("submit plant_symlink job");
    let sym_job_id = sym_sub["id"].as_str().unwrap().to_string();
    let sym_cwd = PathBuf::from(sym_sub["cwd"].as_str().unwrap());
    let sym_settled = wait_for_job_terminal(&instance, &view, &parent, &sym_job_id);
    assert_eq!(sym_settled["state"], json!("succeeded"));
    assert!(
        !sym_cwd
            .join(".rsi-tmp")
            .join("seed-jobs")
            .join(format!("tmp-{sym_job_id}"))
            .exists(),
        "tmp-<job_id> must be removed cleanly after settle"
    );
    assert_eq!(
        fs::read_to_string(&sentinel_nested).expect("outside sentinel nested file intact"),
        "DO_NOT_DELETE_DIR"
    );
    assert_eq!(
        fs::read_to_string(&sentinel_file).expect("outside sentinel file intact"),
        "DO_NOT_DELETE_FILE"
    );

    // #9664: R2 zero-probing isolation across parent, child_a, child_b, and foreign.
    let child_a_job = call_as_worker(
        &instance,
        &view,
        &child_a,
        "AgentSubmitJob",
        json!({
            "kind": "build",
            "idempotency_key": "ca-hold-1",
            "wake": "none",
            "params": { "command": "check", "package": "hold_ca" },
        }),
    )
    .result
    .expect("child_a submits held job");
    let child_a_job_id = child_a_job["id"].as_str().unwrap().to_string();

    let foreign_job = call_as_worker(
        &instance,
        &view,
        &foreign,
        "AgentSubmitJob",
        json!({
            "kind": "build",
            "idempotency_key": "fg-fast-1",
            "wake": "none",
            "params": { "command": "check", "package": "ok_fast" },
        }),
    )
    .result
    .expect("foreign submits fast job");
    let foreign_job_id = foreign_job["id"].as_str().unwrap().to_string();
    let _ = wait_for_job_terminal(&instance, &view, &foreign, &foreign_job_id);

    // #9664: Parent can read and list child_a's job AND submit targeting `source_session_id: child_a`.
    let p_get_ca = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentGetJob",
        json!({ "job_id": child_a_job_id }),
    )
    .result
    .expect("parent reads child_a job");
    assert_eq!(p_get_ca["owner_session_id"], json!(child_a.session_id));
    let p_list_ca = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentListJobs",
        json!({ "session_id": child_a.session_id }),
    )
    .result
    .expect("parent lists child_a jobs");
    assert_eq!(p_list_ca["jobs"].as_array().unwrap().len(), 1);

    // #9664: Child cannot read/cancel parent's terminal job, sibling's job, or foreign terminal job
    // #9664: — ALL return uniform `job_not_found` (never leaking `job_already_terminal`!).
    for (caller, target_job, label) in [
        (
            &child_a,
            bearer_job_id.as_str(),
            "child_a -> parent terminal",
        ),
        (
            &child_b,
            child_a_job_id.as_str(),
            "child_b -> sibling running",
        ),
        (
            &parent,
            foreign_job_id.as_str(),
            "parent -> foreign terminal",
        ),
    ] {
        let g_err = call_as_worker(
            &instance,
            &view,
            caller,
            "AgentGetJob",
            json!({ "job_id": target_job }),
        )
        .error
        .unwrap_or_else(|| panic!("AgentGetJob must refuse {label}"));
        assert_eq!(refusal_code(&g_err), Some(JOB_NOT_FOUND), "{label}");

        let c_err = call_as_worker(
            &instance,
            &view,
            caller,
            "AgentCancelJob",
            json!({ "job_id": target_job }),
        )
        .error
        .unwrap_or_else(|| panic!("AgentCancelJob must refuse {label}"));
        assert_eq!(refusal_code(&c_err), Some(JOB_NOT_FOUND), "{label}");
    }
    let child_list_parent = call_as_worker(
        &instance,
        &view,
        &child_a,
        "AgentListJobs",
        json!({ "session_id": parent.session_id }),
    )
    .error
    .expect("child cannot list parent jobs");
    assert_eq!(
        refusal_code(&child_list_parent),
        Some(SEED_SESSION_NOT_FOUND)
    );

    // #9664: `<= 8` active cap per caller (`agent_job_limit_exceeded`), while exact replay passes.
    let mut cap_job_ids = Vec::new();
    for i in 0..SEED_JOB_MAX_ACTIVE_PER_SESSION {
        let sub = call_as_worker(
            &instance,
            &view,
            &parent,
            "AgentSubmitJob",
            json!({
                "kind": "build",
                "idempotency_key": format!("cap-key-{i}"),
                "wake": "none",
                "params": { "command": "check", "package": format!("hold_cap_{i}") },
            }),
        )
        .result
        .unwrap_or_else(|| panic!("cap job {i} should be admitted"));
        cap_job_ids.push(sub["id"].as_str().unwrap().to_string());
    }
    let ninth_err = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentSubmitJob",
        json!({
            "kind": "build",
            "idempotency_key": "cap-key-overflow",
            "wake": "none",
            "params": { "command": "check", "package": "hold_overflow" },
        }),
    )
    .error
    .expect("9th running job must hit per-session cap");
    assert_eq!(refusal_code(&ninth_err), Some(AGENT_JOB_LIMIT_EXCEEDED));

    let cap_replay = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentSubmitJob",
        json!({
            "kind": "build",
            "idempotency_key": "cap-key-0",
            "wake": "none",
            "params": { "command": "check", "package": "hold_cap_0" },
        }),
    )
    .result
    .expect("exact replay at cap must still return deduplicated: true");
    assert_eq!(cap_replay["id"], json!(cap_job_ids[0]));
    assert_eq!(cap_replay["deduplicated"], json!(true));

    // #9664: Release all held parent cap jobs so semaphore slots free cleanly.
    for i in 0..SEED_JOB_MAX_ACTIVE_PER_SESSION {
        fs::write(instance.bin.join(format!("release-job-cap_{i}")), "go\n").unwrap();
    }
    for jid in &cap_job_ids {
        let done = wait_for_job_terminal(&instance, &view, &parent, jid);
        assert_eq!(done["state"], json!("succeeded"));
    }

    // #9664: I3 transactional `is_invocation_active` recheck under held SQLite write lock for
    // #9664: BOTH `AgentSubmitJob` (child_b) and `AgentCancelJob` (child_a).
    {
        let locker = Connection::open(&db_path).expect("open locker conn");
        locker
            .execute_batch("BEGIN IMMEDIATE;")
            .expect("hold BEGIN IMMEDIATE lock");

        set_peer_cgroup(&view, &child_b.cgroup);
        let sock_submit = instance.socket.clone();
        let tok_submit = child_b.token.clone();
        let submit_thread = std::thread::spawn(move || {
            exchange_with_token(
                &sock_submit,
                "AgentSubmitJob",
                json!({
                    "kind": "build",
                    "idempotency_key": "revoked-submit-1",
                    "wake": "none",
                    "params": { "command": "check", "package": "ok_fast" },
                }),
                Some(&tok_submit),
            )
        });
        wait_for("AgentSubmitJob parked on SQLite write lock", || {
            store_lock_is_contended_as_worker(&instance, &child_b).then_some(())
        });

        // #9664: Drop `child_b`'s turn while `AgentSubmitJob` is parked on the SQLite write lock.
        fs::write(
            instance
                .bin
                .join(format!("drop-{}-{}", child_b.session_id, child_b.turn)),
            "drop\n",
        )
        .expect("drop child_b turn");
        wait_for("child_b token revoked in registry", || {
            token_is_revoked_in_registry(&instance, &child_b).then_some(())
        });
        locker.execute_batch("COMMIT;").expect("release write lock");

        let resp = submit_thread.join().expect("join submit thread");
        let err = resp
            .error
            .expect("revoked AgentSubmitJob must fail inside tx");
        assert_eq!(refusal_code(&err), Some("agent_session_not_live"));
        let cb_list = call_as_worker(
            &instance,
            &view,
            &parent,
            "AgentListJobs",
            json!({ "session_id": child_b.session_id }),
        )
        .result
        .expect("list child_b jobs");
        assert_eq!(cb_list["jobs"], json!([]));
    }

    {
        let locker = Connection::open(&db_path).expect("open locker conn 2");
        locker
            .execute_batch("BEGIN IMMEDIATE;")
            .expect("hold BEGIN IMMEDIATE lock for cancel");

        set_peer_cgroup(&view, &child_a.cgroup);
        let sock_cancel = instance.socket.clone();
        let tok_cancel = child_a.token.clone();
        let target_cancel_id = child_a_job_id.clone();
        let cancel_thread = std::thread::spawn(move || {
            exchange_with_token(
                &sock_cancel,
                "AgentCancelJob",
                json!({ "job_id": target_cancel_id }),
                Some(&tok_cancel),
            )
        });
        wait_for("AgentCancelJob parked on SQLite write lock", || {
            store_lock_is_contended_as_worker(&instance, &child_a).then_some(())
        });

        fs::write(
            instance
                .bin
                .join(format!("drop-{}-{}", child_a.session_id, child_a.turn)),
            "drop\n",
        )
        .expect("drop child_a turn");
        wait_for("child_a token revoked in registry", || {
            token_is_revoked_in_registry(&instance, &child_a).then_some(())
        });
        locker.execute_batch("COMMIT;").expect("release write lock");

        let resp = cancel_thread.join().expect("join cancel thread");
        let err = resp
            .error
            .expect("revoked AgentCancelJob must fail inside tx");
        assert_eq!(refusal_code(&err), Some("agent_session_not_live"));

        // #9664: Verify `child_a_job_id` remained `running` and was NOT cancelled!
        let still_running = call_as_worker(
            &instance,
            &view,
            &parent,
            "AgentGetJob",
            json!({ "job_id": child_a_job_id }),
        )
        .result
        .expect("parent checks child_a job");
        assert_eq!(still_running["state"], json!("running"));

        // #9664: Parent cleanly cancels child_a's held job.
        let p_cancel = call_as_worker(
            &instance,
            &view,
            &parent,
            "AgentCancelJob",
            json!({ "job_id": child_a_job_id }),
        )
        .result
        .expect("parent cancels child_a job");
        assert_eq!(p_cancel["state"], json!("failed"));
        assert_eq!(p_cancel["cancelled"], json!(true));
    }

    release_worker(&instance, &view, &parent);
    release_worker(&instance, &view, &foreign);
    assert!(instance.stop().success());
}

// #9664: I4 — Real Landlock `worker_fs_isolation = enforce` proof (ABI >= 3): stand-in `cargo`
// #9664: spawned by `AgentSubmitJob` verifies `SEED_*`/`RSI_*` env vars are absent, writes
// #9664: succeed under `<sandbox_root>/.rsi-tmp/seed-jobs/`, kernel Landlock denies opening
// #9664: `<SEED_HOME>/seed.db`, `<SEED_HOME>/daemon.operator-key`, and connecting to
// #9664: `<SEED_HOME>/daemon.sock`, and per-job scratch dirs (`tmp-<id>`, `home-<id>`) are cleaned.
#[cfg(target_os = "linux")]
#[test]
fn s4a_i4_landlock_enforce_confinement_denies_seed_home_and_daemon_sock() {
    // #9664: Re-entry mode when `S4A_CARGO` runs `s4a-sock-probe` inside the Landlock fence.
    // #9664: Verifies exact kernel `EACCES` (`PermissionDenied`) on `seed.db`, `daemon.operator-key`,
    // #9664: and `UnixStream::connect(daemon.sock)` directly from inside the confined process.
    if let Ok(seed_home_str) = std::env::var("S4A_FENCE_PROBE_HOME") {
        let seed_home = Path::new(&seed_home_str);
        match fs::File::open(seed_home.join("seed.db")) {
            Err(err) if err.kind() == ErrorKind::PermissionDenied => println!("DB_EACCES"),
            other => eprintln!("DB_UNEXPECTED:{other:?}"),
        }
        assert_eq!(
            fs::File::open(seed_home.join("daemon.harness-keys"))
                .unwrap_err()
                .kind(),
            ErrorKind::PermissionDenied
        );
        match fs::File::open(seed_home.join("daemon.operator-key")) {
            Err(err) if err.kind() == ErrorKind::PermissionDenied => println!("KEY_EACCES"),
            other => eprintln!("KEY_UNEXPECTED:{other:?}"),
        }
        match UnixStream::connect(seed_home.join("daemon.sock")) {
            Err(err) if err.kind() == ErrorKind::PermissionDenied => println!("SOCK_EACCES"),
            other => eprintln!("SOCK_UNEXPECTED:{other:?}"),
        }
        return;
    }
    check_build_output(false);
}

#[cfg(target_os = "linux")]
#[test]
fn external_build_output_is_private_and_disposable() {
    check_build_output(true);
}

#[cfg(target_os = "linux")]
fn fenced_worker(instance: &Instance, view: &Path, repo: &Path) -> (LiveWorker, PathBuf) {
    set_peer_cgroup(view, "0::/\n");
    let launched = instance
        .client()
        .call(
            "LaunchSession",
            json!({
                "query": "s4a fenced root",
                "working_dir": repo.to_string_lossy(),
                "tags": ["s4a-fence"],
            }),
        )
        .expect("fenced LaunchSession");
    let sid: Uuid = launched["session_id"]
        .as_str()
        .expect("session_id")
        .parse()
        .expect("uuid");
    let sandbox_root: PathBuf = wait_for("allocated sandbox_root", || {
        set_peer_cgroup(view, "0::/\n");
        let s: Session = instance
            .client()
            .read("GetSession", json!({ "session_id": sid }));
        s.sandbox_root
    });
    wait_for("fenced provider ready", || {
        sandbox_root.join(".s4a-ready").is_file().then_some(())
    });
    let token = fs::read_to_string(sandbox_root.join(".s4a-token.txt")).expect("read token");
    let inv: Uuid = fs::read_to_string(sandbox_root.join(".s4a-inv.txt"))
        .expect("read inv")
        .trim()
        .parse()
        .expect("parse inv");
    let unit = minted_worker_unit_from_stderr(instance, inv);
    let worker = LiveWorker {
        session_id: sid,
        turn: 1,
        token,
        cgroup: format!("0::/{}/{}\n", rsi_common::identity::SLICE_WORKERS, unit),
    };

    (worker, sandbox_root)
}

#[cfg(target_os = "linux")]
#[test]
fn enforced_tmp_is_shared_with_jobs_and_hidden_from_peers_and_the_host() {
    if rsi_worker_fence::landlock::kernel_abi().unwrap_or(0) < 9 {
        return;
    }
    let root = disk_scratch();
    let repo = repository(&root.path().join("repo"));
    let (mut instance, view) = with_peer_cgroup(root.path(), "tmp");
    write_master_login(&instance);
    let planted = tempfile::NamedTempFile::new_in("/tmp").unwrap();
    let name = format!("seed-{}", Uuid::new_v4());
    let host = Path::new("/tmp").join(&name);
    let script = format!(
        r#"#!/bin/sh
if [ ! -e '{}' ] && [ ! -e '{1}' ]; then
  (set -C; printf '%s' "$SEED_SESSION_ID" > '{1}') && touch .tmp-ok
fi
{2}"#,
        planted.path().display(),
        host.display(),
        S4A_FENCED_PROVIDER
    );
    instance.install_provider(&script);
    let cargo = instance.bin.join("cargo");
    fs::write(
        &cargo,
        format!("#!/bin/sh\ncat '{}' > .job-read\n", host.display()),
    )
    .unwrap();
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();
    support::staged::ready(&cargo);
    let (worker, sandbox) = fenced_worker(&instance, &view, &repo);
    set_peer_cgroup(&view, "0::/\n");
    let events: Vec<ConversationEvent> = instance
        .client()
        .read("GetConversation", json!({"session_id":worker.session_id}));
    if !Command::new("unshare")
        .args(["--user", "--map-current-user", "--mount", "true"])
        .status()
        .unwrap()
        .success()
    {
        assert!(
            events
                .iter()
                .any(|e| e.content.contains("private /tmp") && e.content.contains("namespace"))
        );
        assert!(!sandbox.join(".tmp-ok").exists());
    } else {
        assert!(sandbox.join(".tmp-ok").exists(), "{events:?}");
        let id = worker.session_id.to_string();
        assert_eq!(
            fs::read_to_string(sandbox.join(".rsi-tmp/tmp").join(&name)).unwrap(),
            id
        );
        assert!(!host.exists());
        let submitted = submit_check(&instance, &view, &worker).result.unwrap();
        let job =
            wait_for_job_terminal(&instance, &view, &worker, submitted["id"].as_str().unwrap());
        assert_eq!(job["state"], "succeeded", "{job}");
        assert_eq!(fs::read_to_string(sandbox.join(".job-read")).unwrap(), id);
        let (peer, other) = fenced_worker(&instance, &view, &repo);
        assert!(other.join(".tmp-ok").exists());
        assert_eq!(
            fs::read_to_string(other.join(".rsi-tmp/tmp").join(name)).unwrap(),
            peer.session_id.to_string()
        );
        assert!(!host.exists());
        fs::write(other.join(".s4a-release"), "go").unwrap();
        wait_for_status(&instance, &view, peer.session_id, SessionStatus::Completed);
    }
    fs::write(sandbox.join(".s4a-release"), "go").unwrap();
    wait_for_status(
        &instance,
        &view,
        worker.session_id,
        SessionStatus::Completed,
    );
    assert!(instance.stop().success());
}

#[cfg(target_os = "linux")]
fn check_build_output(external: bool) {
    // #9664: Advisory 2 — Gate Landlock `enforce` proof on ABI >= 9 (matching `fence_floor`).
    if rsi_worker_fence::landlock::kernel_abi().unwrap_or(0) < 9 {
        return;
    }

    let root = disk_scratch();
    let repo = repository(&root.path().join("repo-s4a-fence"));
    let (mut instance, view) = with_peer_cgroup(root.path(), "daemon-s4a-fence");
    let volume = root.path().join("builds");
    if external {
        fs::create_dir_all(volume.join("repo-guard-cache")).unwrap();
        fs::write(volume.join("repo-guard-cache/other"), "private").unwrap();
        let protected = instance.home.join("queue");
        fs::create_dir_all(&protected).unwrap();
        assert!(
            instance
                .client()
                .call(
                    "UpdateDaemonConfig",
                    json!({"field":"build_volume_dir","value":protected})
                )
                .is_err()
        );
        instance
            .client()
            .call(
                "UpdateDaemonConfig",
                json!({"field":"build_volume_dir","value":volume}),
            )
            .unwrap();
        assert!(instance.stop().success());
        instance.spawn();
    }
    write_master_login(&instance);
    instance.install_provider(S4A_FENCED_PROVIDER);
    install_fake_cargo(&instance);

    // #9664: Precondition — prove all three protected `<SEED_HOME>` targets exist on disk.
    assert!(instance.home.join("seed.db").is_file());
    assert!(instance.home.join("daemon.operator-key").is_file());
    instance
        .client()
        .call(
            "SetHarnessKey",
            json!({"route":"openrouter","key":"made-up-job-9680"}),
        )
        .unwrap();
    assert!(instance.home.join("daemon.harness-keys").is_file());
    assert!(instance.home.join("daemon.sock").exists());

    // #9664: Stage a copy of this test binary beside stand-in `cargo` in `instance.bin` so
    // #9664: Landlock grants RO+exec on it for in-fence `UnixStream::connect` testing.
    let probe_dst = instance.bin.join("s4a-sock-probe");
    fs::copy(std::env::current_exe().expect("current_exe"), &probe_dst)
        .expect("copy sock probe bin");
    fs::set_permissions(&probe_dst, fs::Permissions::from_mode(0o755)).expect("chmod sock probe");
    support::staged::ready(&probe_dst);
    fs::write(
        instance.bin.join("probe-seed-home.txt"),
        instance.home.to_string_lossy().as_bytes(),
    )
    .expect("write probe seed home");

    set_peer_cgroup(&view, "0::/\n");
    let health: Value = instance.client().read("GetHealthStatus", Value::Null);
    assert_eq!(health["worker_fs_isolation"]["mode"], "enforce");

    let (worker, sandbox_root) = fenced_worker(&instance, &view, &repo);
    let sid = worker.session_id;
    let shell_target = if external {
        volume.join(sid.to_string())
    } else {
        sandbox_root.join("target")
    };
    assert_eq!(
        fs::read_to_string(sandbox_root.join(".shell-target")).unwrap(),
        shell_target.to_str().unwrap()
    );
    assert!(shell_target.join("shell-output").is_file());
    if external {
        let set_floor = |floor: u64| {
            set_peer_cgroup(&view, "0::/\n");
            instance
                .client()
                .call(
                    "UpdateDaemonConfig",
                    json!({"field":"build_min_free_gib","value":floor}),
                )
                .unwrap();
        };
        set_floor(u64::from(u32::MAX));
        let launch = instance
            .client()
            .call(
                "LaunchSession",
                json!({"query":"low","working_dir":repo,"tags":["s4a-fence"]}),
            )
            .unwrap_err();
        let job = call_as_worker(
            &instance,
            &view,
            &worker,
            "AgentSubmitJob",
            json!({
                "kind":"build","idempotency_key":"fence-probe-1","wake":"none",
                "params":{"command":"check","package":"fence_probe"}
            }),
        )
        .error
        .unwrap();
        for err in [launch, job] {
            for needle in [
                volume.to_str().unwrap(),
                "GiB free",
                "build_min_free_gib",
                &u64::from(u32::MAX).to_string(),
            ] {
                assert!(err.message.contains(needle), "{err:?}");
            }
        }
        assert_eq!(fs::read_dir(&volume).unwrap().count(), 2);
        assert_eq!(
            fs::read_dir(sandbox_root.parent().unwrap())
                .unwrap()
                .filter(|e| e.as_ref().unwrap().path().is_dir())
                .count(),
            1
        );
        assert!(!instance.home.join("jobs").exists());
        assert!(!shell_target.join("fence-receipt.txt").exists());
        set_floor(0);
    }

    let submitted = call_as_worker(
        &instance,
        &view,
        &worker,
        "AgentSubmitJob",
        json!({
            "kind": "build",
            "idempotency_key": "fence-probe-1",
            "wake": "none",
            "params": { "command": "check", "package": "fence_probe" },
        }),
    )
    .result
    .expect("fenced AgentSubmitJob");
    let job_id = submitted["id"].as_str().expect("job id").to_string();
    let settled = wait_for_job_terminal(&instance, &view, &worker, &job_id);
    assert_eq!(
        settled["state"],
        json!("succeeded"),
        "fenced job failed: {settled}"
    );
    let expected_prefix = sandbox_root.join(".rsi-tmp/seed-jobs");
    let job_target = if external {
        shell_target.clone()
    } else {
        expected_prefix.join("target")
    };
    let receipt =
        fs::read_to_string(job_target.join("fence-receipt.txt")).expect("read fence receipt");
    for needle in [
        "ENV_ABSENT_SEED_SESSION_TOKEN=ok",
        "ENV_ABSENT_SEED_HOME=ok",
        "ENV_ABSENT_SEED_DAEMON_SOCKET_PATH=ok",
        "ENV_ABSENT_SEED_SOCKET=ok",
        "ENV_ABSENT_RSI_SESSION_TOKEN=ok",
        "ENV_ABSENT_RSI_HOME=ok",
        "SCRATCH_WRITE=ok",
        "SEED_DB_DENIED=ok",
        "OP_KEY_DENIED=ok",
        "SOCK_DENIED=ok",
    ] {
        assert!(
            receipt.contains(needle),
            "Landlock enforce confinement missing `{needle}`:\n{receipt}"
        );
    }
    assert!(
        receipt.contains(&format!(
            "HOME={}",
            expected_prefix.join(format!("home-{job_id}")).display()
        )) && receipt.contains(&format!(
            "TMPDIR={}",
            expected_prefix.join(format!("tmp-{job_id}")).display()
        )) && receipt.contains(&format!("CARGO_TARGET_DIR={}", job_target.display())),
        "unexpected job environment:\n{receipt}"
    );

    // #9664: Verify per-job `tmp-<job_id>` and `home-<job_id>` scratch dirs were removed on settle.
    assert!(!expected_prefix.join(format!("tmp-{job_id}")).exists());
    assert!(!expected_prefix.join(format!("home-{job_id}")).exists());

    fs::write(sandbox_root.join(".s4a-release"), "go\n").expect("release fenced worker");
    wait_for_status(&instance, &view, sid, SessionStatus::Completed);
    if external {
        assert!(!sandbox_root.join("target").exists());
        assert!(!expected_prefix.join("target").exists());
        assert!(!volume.join("leak").exists());
        rsi_common::identity::remove_dir_all_owned(&shell_target).unwrap();
        assert!(sandbox_root.join(".shell-target").is_file());
    }
    assert!(instance.stop().success());
}

/// Start `bash -c` with a socket as standard input and the environment in
/// `environ`, the one the daemon gave a stand-in (its own shell changes
/// `SHLVL` for its children), in the daemon's `HOME`, and print what bash
/// wrote to standard error.
#[cfg(target_os = "linux")]
fn bash_on_a_socket(environ: &Path) {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let vars = fs::read(environ).expect("the stand-in's environment");
    let home = std::env::current_exe().expect("current_exe");
    let home = fs::read_to_string(home.with_file_name("bashrc-home.txt")).expect("home");
    assert_eq!(
        fs::read(Path::new(&home).join(".bashrc"))
            .unwrap_err()
            .kind(),
        ErrorKind::PermissionDenied
    );
    let (stdin, _peer) = UnixStream::pair().expect("socket pair");
    let output = Command::new("bash")
        .args(["-c", ":"])
        .env_clear()
        .envs(vars.split(|byte| *byte == 0).filter_map(|var| {
            let split = var.iter().position(|byte| *byte == b'=')?;
            Some((
                OsStr::from_bytes(&var[..split]),
                OsStr::from_bytes(&var[split + 1..]),
            ))
        }))
        .env("HOME", home)
        .stdin(std::os::fd::OwnedFd::from(stdin))
        .output()
        .expect("run bash");
    println!(
        "BASH_OK={} STDERR=[{}]",
        output.status.success(),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Under `enforce`, neither a session's shell nor its job says anything about
/// the user's `.bashrc`, which the fence keeps unreadable.
#[cfg(target_os = "linux")]
#[test]
fn an_enforced_session_shell_and_job_say_nothing_about_the_unreadable_bashrc() {
    // Re-entry: the stand-ins run this test binary inside the fence.
    if let Some(environ) = std::env::var_os("S4A_BASHRC_ENVIRON") {
        bash_on_a_socket(Path::new(&environ));
        return;
    }
    if rsi_worker_fence::landlock::kernel_abi().unwrap_or(0) < 9 {
        return;
    }

    let root = disk_scratch();
    let repo = repository(&root.path().join("repo-s4a-bashrc"));
    let (mut instance, view) = with_peer_cgroup(root.path(), "daemon-s4a-bashrc");
    write_master_login(&instance);
    fs::write(instance.user_home.join(".bashrc"), "# the user's profile\n").expect("bashrc");
    instance.install_provider(S4A_FENCED_PROVIDER);
    install_fake_cargo(&instance);
    let probe = instance.bin.join("s4a-bashrc-probe");
    fs::copy(std::env::current_exe().expect("current_exe"), &probe).expect("copy probe");
    fs::set_permissions(&probe, fs::Permissions::from_mode(0o755)).expect("chmod probe");
    support::staged::ready(&probe);
    fs::write(
        instance.bin.join("bashrc-home.txt"),
        instance.user_home.to_string_lossy().as_bytes(),
    )
    .expect("write probe home");

    let launched = instance
        .client()
        .call(
            "LaunchSession",
            json!({
                "query": "s4a bashrc",
                "working_dir": repo.to_string_lossy(),
                "tags": ["s4a-bashrc"],
            }),
        )
        .expect("fenced LaunchSession");
    let sid: Uuid = launched["session_id"]
        .as_str()
        .expect("session_id")
        .parse()
        .expect("uuid");
    let sandbox_root: PathBuf = wait_for("allocated sandbox_root", || {
        set_peer_cgroup(&view, "0::/\n");
        let session: Session = instance
            .client()
            .read("GetSession", json!({ "session_id": sid }));
        session.sandbox_root
    });
    wait_for("fenced provider ready", || {
        sandbox_root.join(".s4a-ready").is_file().then_some(())
    });
    let quiet = "BASH_OK=true STDERR=[]";
    let shell = fs::read_to_string(sandbox_root.join(".s4a-shell-bash")).expect("shell receipt");
    assert!(shell.contains(quiet), "the session's shell: {shell}");

    let token = fs::read_to_string(sandbox_root.join(".s4a-token.txt")).expect("read token");
    let inv: Uuid = fs::read_to_string(sandbox_root.join(".s4a-inv.txt"))
        .expect("read inv")
        .trim()
        .parse()
        .expect("parse inv");
    let unit = minted_worker_unit_from_stderr(&instance, inv);
    let worker = LiveWorker {
        session_id: sid,
        turn: 1,
        token,
        cgroup: format!("0::/{}/{}\n", rsi_common::identity::SLICE_WORKERS, unit),
    };
    let submitted = call_as_worker(
        &instance,
        &view,
        &worker,
        "AgentSubmitJob",
        json!({
            "kind": "build",
            "idempotency_key": "bashrc-probe-1",
            "wake": "none",
            "params": { "command": "check", "package": "bashrc_probe" },
        }),
    )
    .result
    .expect("fenced AgentSubmitJob");
    let job_id = submitted["id"].as_str().expect("job id").to_string();
    let settled = wait_for_job_terminal(&instance, &view, &worker, &job_id);
    assert_eq!(settled["state"], json!("succeeded"), "{settled}");
    let job = fs::read_to_string(sandbox_root.join(".s4a-job-bash")).expect("job receipt");
    assert!(job.contains(quiet), "the job: {job}");

    fs::write(sandbox_root.join(".s4a-release"), "go\n").expect("release fenced worker");
    wait_for_status(&instance, &view, sid, SessionStatus::Completed);
    assert!(instance.stop().success());
}

// #9664: I4 — Process-group cancellation (including SIGTERM-ignoring grandchild), wall-timeout,
// #9664: 256 KiB log cap, `wake: "on_finish"`, `when.jobs_terminal` idle + mid-turn S6c + timeout
// #9664: expiry, `AgentArchiveChild` Gate 5 & `on_terminal` hold on running child jobs, crash
// #9664: restart `running -> lost`, and `probation_gate` scratch settlement.
#[cfg(target_os = "linux")]
#[test]
fn s4a_i4_pgid_cancel_timeout_log_cap_wakes_archive_gate_restart_and_probation() {
    let root = disk_scratch();
    let repo = repository(&root.path().join("repo-s4a-i4"));
    let (mut instance, view) = with_peer_cgroup(root.path(), "daemon-s4a-i4");
    instance.install_provider(S4A_PROVIDER);
    install_fake_cargo(&instance);
    run_unfenced(&instance, &view);

    let db_path = instance.home.join(rsi_common::identity::DB_FILENAME);
    let parent = launch_root_worker(&instance, &view, &repo, "parent i4");

    // #9664: 1. Process-group cancellation kills BOTH stand-in `cargo` and SIGTERM-ignoring grandchild.
    let cancel_sub = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentSubmitJob",
        json!({
            "kind": "build",
            "idempotency_key": "cancel-pgid-1",
            "wake": "on_finish",
            "params": { "command": "check", "package": "grandchild_cancel" },
        }),
    )
    .result
    .expect("submit grandchild_cancel job");
    let cancel_job_id = cancel_sub["id"].as_str().unwrap().to_string();
    let cancel_wake_id = cancel_sub["wake_job_id"].as_str().unwrap().to_string();
    let cancel_cwd = PathBuf::from(cancel_sub["cwd"].as_str().expect("cancel job cwd"));
    let gpid_path = cancel_cwd.join(".grandchild-pid-cancel");
    let cpid_path = cancel_cwd.join(".cargo-pid-cancel");
    wait_for("grandchild_cancel pids written", || {
        (gpid_path.is_file() && cpid_path.is_file()).then_some(())
    });
    let gpid: i32 = fs::read_to_string(&gpid_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let cpid: i32 = fs::read_to_string(&cpid_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    let cancelled = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentCancelJob",
        json!({ "job_id": cancel_job_id }),
    )
    .result
    .expect("AgentCancelJob");
    assert_eq!(cancelled["state"], json!("failed"));
    assert_eq!(cancelled["cancelled"], json!(true));
    assert_eq!(cancelled["result"]["cancelled"], json!(true));
    wait_for("cargo and grandchild dead after -pgid kill", || {
        (pid_is_dead(cpid) && pid_is_dead(gpid)).then_some(())
    });
    {
        let conn = Connection::open(&db_path).expect("open seed.db");
        let (enabled, disabled_reason): (i64, Option<String>) = conn
            .query_row(
                "SELECT enabled, disabled_reason FROM main.scheduled_jobs WHERE id = ?1",
                params![cancel_wake_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("query cancelled internal wake");
        assert_eq!(enabled, 0);
        assert_eq!(disabled_reason.as_deref(), Some("job_cancelled"));
    }
    let cancel_again = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentCancelJob",
        json!({ "job_id": cancel_job_id }),
    )
    .error
    .expect("cancelling terminal job must return job_already_terminal");
    assert_eq!(refusal_code(&cancel_again), Some(JOB_ALREADY_TERMINAL));

    // #9664: 2. Wall-timeout enforcement (`timeout_seconds: 1`) kills `-pgid` and marks `timed_out: true`.
    let to_sub = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentSubmitJob",
        json!({
            "kind": "build",
            "idempotency_key": "wall-timeout-1",
            "wake": "none",
            "timeout_seconds": 1,
            "params": { "command": "check", "package": "grandchild_to" },
        }),
    )
    .result
    .expect("submit wall timeout job");
    let to_job_id = to_sub["id"].as_str().unwrap().to_string();
    let to_cwd = PathBuf::from(to_sub["cwd"].as_str().expect("timeout job cwd"));
    let to_gpid_path = to_cwd.join(".grandchild-pid-to");
    wait_for("grandchild_to started", || {
        to_gpid_path.is_file().then_some(())
    });
    let to_gpid: i32 = fs::read_to_string(&to_gpid_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let to_settled = wait_for_job_terminal(&instance, &view, &parent, &to_job_id);
    assert_eq!(to_settled["state"], json!("failed"));
    assert_eq!(to_settled["result"]["timed_out"], json!(true));
    assert_eq!(to_settled["result"]["timeout_seconds"], json!(1));
    wait_for("timeout grandchild dead", || {
        pid_is_dead(to_gpid).then_some(())
    });

    // #9664: 3. 256 KiB log cap on disk and bounded `log_tail_bytes` via `AgentGetJob`.
    let big_sub = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentSubmitJob",
        json!({
            "kind": "build",
            "idempotency_key": "biglog-1",
            "wake": "none",
            "params": { "command": "check", "package": "biglog" },
        }),
    )
    .result
    .expect("submit biglog job");
    let big_job_id = big_sub["id"].as_str().unwrap().to_string();
    let big_settled = wait_for_job_terminal(&instance, &view, &parent, &big_job_id);
    assert_eq!(big_settled["state"], json!("succeeded"));
    let big_meta = fs::metadata(instance.home.join("jobs").join(format!("{big_job_id}.log")))
        .expect("biglog metadata");
    assert!(
        big_meta.len() <= SEED_JOB_LOG_MAX_BYTES as u64,
        "log file exceeded 256 KiB cap: {}",
        big_meta.len()
    );
    let big_tail = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentGetJob",
        json!({ "job_id": big_job_id, "log_tail_bytes": 4_096 }),
    )
    .result
    .expect("get biglog tail");
    assert_eq!(big_tail["log_truncated"], json!(true));
    let tail_str = big_tail["log_tail"].as_str().unwrap();
    assert!(tail_str.len() <= 4_096);
    assert!(tail_str.contains("[seed-job-log truncated at 256 KiB]"));

    // #9664: 4. Mid-turn S6c boundary delivery for `AgentScheduleWake` `mode: "when"`.
    let j_mid = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentSubmitJob",
        json!({
            "kind": "build",
            "idempotency_key": "midturn-j1",
            "wake": "none",
            "params": { "command": "check", "package": "ok_fast" },
        }),
    )
    .result
    .expect("submit midturn job");
    let j_mid_id = j_mid["id"].as_str().unwrap().to_string();
    let _ = wait_for_job_terminal(&instance, &view, &parent, &j_mid_id);

    let mid_wake = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentScheduleWake",
        json!({
            "mode": "when",
            "when": { "jobs_terminal": [j_mid_id] },
            "name": "midturn-batch",
            "message": "batch-midturn-done",
        }),
    )
    .result
    .expect("schedule midturn when wake");
    assert_eq!(mid_wake["mode"], json!("when"));

    // #9664: Claim and confirm the mid-turn `scheduled-wake` mail while `parent` stays live.
    let claimed = wait_for("mid-turn when wake claimable via ClaimBoundaryMail", || {
        let res = call_as_worker(&instance, &view, &parent, "ClaimBoundaryMail", json!({}))
            .result
            .expect("ClaimBoundaryMail");
        let msgs = res["messages"].as_array().unwrap();
        (!msgs.is_empty()).then_some(res)
    });
    let msg = &claimed["messages"][0];
    let msg_id = msg["message_id"].as_str().unwrap().to_string();
    let msg_content = msg["text"].as_str().unwrap();
    assert_eq!(daemon_message_source(msg_content), Some("scheduled-wake"));
    assert!(
        msg_content.contains("batch-midturn-done") && msg_content.contains(&j_mid_id),
        "unexpected midturn when wake content: {msg_content}"
    );
    let confirmed = call_as_worker(
        &instance,
        &view,
        &parent,
        "ConfirmBoundaryMail",
        json!({ "message_ids": [msg_id] }),
    )
    .result
    .expect("ConfirmBoundaryMail");
    assert_eq!(confirmed["confirmed_ids"], json!([msg_id]));

    // #9664: 5. `AgentArchiveChild` Safety Gate 5 & `on_terminal` hold while child owns running job.
    let child_id = spawn_child_via_agent(&instance, &view, &parent, "child gate5", "sp-g5");
    let child = wait_for_worker_turn(&instance, child_id, 1);
    let child_job = call_as_worker(
        &instance,
        &view,
        &child,
        "AgentSubmitJob",
        json!({
            "kind": "build",
            "idempotency_key": "child-gate5-job",
            "wake": "none",
            "params": { "command": "check", "package": "hold_gate5" },
        }),
    )
    .result
    .expect("child submits held job");
    let child_job_id = child_job["id"].as_str().unwrap().to_string();
    release_worker(&instance, &view, &child);

    // #9664: `AgentArchiveChild` MUST refuse with `child_not_settled` while child job is running.
    let arch_err = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentArchiveChild",
        json!({ "session_id": child_id, "idempotency_key": "arch-g5-1" }),
    )
    .error
    .expect("AgentArchiveChild must refuse while child owns running job");
    assert_eq!(refusal_code(&arch_err), Some("child_not_settled"));

    // #9664: `on_terminal` child watch stays held while child job is running, then fires once settled.
    let _watch = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentScheduleWake",
        json!({
            "mode": "on_terminal",
            "watch_session_id": child_id,
            "name": "watch-gate5",
            "message": "child-truly-settled",
        }),
    )
    .result
    .expect("schedule on_terminal watch");
    std::thread::sleep(Duration::from_millis(250));
    let still_empty = call_as_worker(&instance, &view, &parent, "ClaimBoundaryMail", json!({}))
        .result
        .expect("ClaimBoundaryMail while child job still running");
    assert_eq!(
        still_empty["messages"],
        json!([]),
        "on_terminal must hold while child job is still running"
    );

    fs::write(instance.bin.join("release-job-gate5"), "go\n").unwrap();
    let child_done = wait_for_job_terminal(&instance, &view, &parent, &child_job_id);
    assert_eq!(child_done["state"], json!("succeeded"));

    let watch_mail = wait_for("on_terminal fires after child job settles", || {
        let res = call_as_worker(&instance, &view, &parent, "ClaimBoundaryMail", json!({}))
            .result
            .expect("ClaimBoundaryMail");
        let msgs = res["messages"].as_array().unwrap();
        (!msgs.is_empty()).then_some(res)
    });
    let w_id = watch_mail["messages"][0]["message_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        watch_mail["messages"][0]["text"]
            .as_str()
            .unwrap()
            .contains("child-truly-settled")
    );
    let _ = call_as_worker(
        &instance,
        &view,
        &parent,
        "ConfirmBoundaryMail",
        json!({ "message_ids": [w_id] }),
    )
    .result
    .expect("confirm watch mail");

    let arch_ok = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentArchiveChild",
        json!({ "session_id": child_id, "idempotency_key": "arch-g5-2" }),
    )
    .result
    .expect("AgentArchiveChild succeeds after child job finishes");
    assert_eq!(arch_ok["status"], json!("Archived"));

    // #9664: 5b. Blocker 4 — Child with `wake: "on_finish"` job holds BOTH parent `on_terminal`
    // #9664: AND `AgentArchiveChild` Safety Gate 5 not only while the job is `running`, but ALSO
    // #9664: across `background-process-<job_id>` firing until the child's continuation turn completes!
    let child_of_id = spawn_child_via_agent(&instance, &view, &parent, "child onfin", "sp-onfin");
    let child_of_t1 = wait_for_worker_turn(&instance, child_of_id, 1);
    let child_of_job = call_as_worker(
        &instance,
        &view,
        &child_of_t1,
        "AgentSubmitJob",
        json!({
            "kind": "build",
            "idempotency_key": "child-onfin-job-1",
            "wake": "on_finish",
            "params": { "command": "check", "package": "hold_onfin_child" },
        }),
    )
    .result
    .expect("child submits wake: on_finish job");
    let child_of_job_id = child_of_job["id"].as_str().unwrap().to_string();
    // #9664: `background-process-*` remains hidden from `AgentListWakes` while armed.
    let child_wakes_hidden =
        call_as_worker(&instance, &view, &child_of_t1, "AgentListWakes", json!({}))
            .result
            .expect("child AgentListWakes");
    assert_eq!(child_wakes_hidden["wakes"], json!([]));
    release_worker(&instance, &view, &child_of_t1);

    let _watch_onfin = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentScheduleWake",
        json!({
            "mode": "on_terminal",
            "watch_session_id": child_of_id,
            "name": "watch-onfin-child",
            "message": "child-onfin-truly-settled",
        }),
    )
    .result
    .expect("schedule on_terminal watch on child with on_finish job");

    // #9664: Release the child's job -> job settles, `background-process-<job_id>` wakes `child_of`
    // #9664: for Turn 2; BOTH `on_terminal` AND `AgentArchiveChild` must stay held during Turn 2!
    fs::write(instance.bin.join("release-job-onfin_child"), "go\n").unwrap();
    let _child_of_done = wait_for_job_terminal(&instance, &view, &parent, &child_of_job_id);
    let child_of_t2 = wait_for_worker_turn(&instance, child_of_id, 2);

    let arch_during_t2 = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentArchiveChild",
        json!({ "session_id": child_of_id, "idempotency_key": "arch-onfin-1" }),
    )
    .error
    .expect("AgentArchiveChild must refuse while child on_finish continuation turn 2 runs");
    assert_eq!(refusal_code(&arch_during_t2), Some("child_not_settled"));
    let watch_held_during_t2 =
        call_as_worker(&instance, &view, &parent, "ClaimBoundaryMail", json!({}))
            .result
            .expect("ClaimBoundaryMail during child turn 2");
    assert_eq!(
        watch_held_during_t2["messages"],
        json!([]),
        "parent on_terminal must stay held until child on_finish continuation turn 2 completes"
    );

    // #9664: Finish child Turn 2 -> now `on_terminal` fires and `AgentArchiveChild` succeeds!
    release_worker(&instance, &view, &child_of_t2);
    let watch_onfin_mail = wait_for("on_terminal fires after child on_finish turn 2", || {
        let res = call_as_worker(&instance, &view, &parent, "ClaimBoundaryMail", json!({}))
            .result
            .expect("ClaimBoundaryMail");
        let msgs = res["messages"].as_array().unwrap();
        (!msgs.is_empty()).then_some(res)
    });
    let w_onfin_id = watch_onfin_mail["messages"][0]["message_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        watch_onfin_mail["messages"][0]["text"]
            .as_str()
            .unwrap()
            .contains("child-onfin-truly-settled")
    );
    let _ = call_as_worker(
        &instance,
        &view,
        &parent,
        "ConfirmBoundaryMail",
        json!({ "message_ids": [w_onfin_id] }),
    )
    .result
    .expect("confirm on_finish child watch mail");
    let arch_onfin_ok = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentArchiveChild",
        json!({ "session_id": child_of_id, "idempotency_key": "arch-onfin-2" }),
    )
    .result
    .expect("AgentArchiveChild succeeds after child on_finish turn 2 completes");
    assert_eq!(arch_onfin_ok["status"], json!("Archived"));

    // #9664: Also verify directly (race-free) that an enabled `background-process-*` `when` wake
    // #9664: row alone — when `child_win` owns ZERO running jobs and ZERO queued mail — blocks
    // #9664: BOTH `AgentArchiveChild` Gate 5 (`child_has_active_wake`) AND parent `on_terminal`.
    let child_win_id = spawn_child_via_agent(&instance, &view, &parent, "child win", "sp-win");
    let child_win = wait_for_worker_turn(&instance, child_win_id, 1);
    release_worker(&instance, &view, &child_win);
    let win_wake_id = Uuid::new_v4();
    let win_hold_job = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentSubmitJob",
        json!({
            "kind": "build",
            "idempotency_key": "parent-win-hold-1",
            "wake": "none",
            "params": { "command": "check", "package": "hold_win" },
        }),
    )
    .result
    .expect("parent submits held job for deterministic wake-window check");
    let win_job_id = win_hold_job["id"].as_str().unwrap().to_string();
    {
        let conn = Connection::open(&db_path).expect("open seed.db for gate5 window check");
        let now_str = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        let sched = json!({
            "recurrence": "Once",
            "anchor": now_str,
            "run_count": 0,
            "seed_when": {
                "jobs_terminal": [win_job_id],
                "has_timeout": false,
                "internal_job_wake": true,
                "timeout_seconds": null,
            }
        });
        conn.execute(
            "INSERT INTO main.scheduled_jobs \
             (id, name, message, schedule_json, next_fire_at, enabled, created_at, updated_at, wake_mode, wake_session_id, protected, run_count) \
             VALUES (?1, ?2, 'pending on_finish', ?3, ?4, 1, ?4, ?4, 'when', ?5, 0, 0)",
            params![
                win_wake_id.to_string(),
                format!("background-process-{win_job_id}"),
                sched.to_string(),
                now_str,
                child_win_id.to_string(),
            ],
        )
        .expect("insert enabled background-process wake row");
    }
    let arch_win_err = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentArchiveChild",
        json!({ "session_id": child_win_id, "idempotency_key": "arch-win-1" }),
    )
    .error
    .expect("AgentArchiveChild must refuse while enabled background-process-* wake is pending");
    assert_eq!(refusal_code(&arch_win_err), Some("child_has_active_wake"));
    // #9664: Disable synthetic pending wake, cancel parent's held job, and archive `child_win`.
    {
        let conn = Connection::open(&db_path).expect("open seed.db to clear synthetic wake");
        conn.execute(
            "UPDATE main.scheduled_jobs SET enabled = 0, disabled_reason = 'test_cleanup' WHERE id = ?1",
            params![win_wake_id.to_string()],
        )
        .expect("disable synthetic wake");
    }
    let _ = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentCancelJob",
        json!({ "job_id": win_job_id }),
    )
    .result
    .expect("cancel parent held job");
    let _ = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentArchiveChild",
        json!({ "session_id": child_win_id, "idempotency_key": "arch-win-2" }),
    )
    .result
    .expect("archive child_win after clearing pending wake");

    // #9664: 6. Idle continuation via `wake: "on_finish"`.
    let on_fin_sub = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentSubmitJob",
        json!({
            "kind": "build",
            "idempotency_key": "on-finish-1",
            "name": "on-fin-job",
            "wake": "on_finish",
            "params": { "command": "check", "package": "hold_onfin" },
        }),
    )
    .result
    .expect("submit on_finish job");
    let on_fin_id = on_fin_sub["id"].as_str().unwrap().to_string();
    release_worker(&instance, &view, &parent);
    fs::write(instance.bin.join("release-job-onfin"), "go\n").unwrap();

    let parent_t2 = wait_for_worker_turn(&instance, parent.session_id, 2);
    let prompt_t2 = fs::read_to_string(
        instance
            .bin
            .join(format!("prompt-{}-2.txt", parent.session_id)),
    )
    .expect("read turn 2 prompt");
    assert_eq!(daemon_message_source(&prompt_t2), Some("scheduled-wake"));
    assert!(
        prompt_t2.contains(&on_fin_id) && prompt_t2.contains("released-job-onfin"),
        "on_finish wake prompt missing job summary/log excerpt: {prompt_t2}"
    );
    set_peer_cgroup(&view, "0::/\n");
    let conv_t2: Vec<ConversationEvent> = instance.client().read(
        "GetConversation",
        json!({ "session_id": parent.session_id }),
    );
    assert!(
        conv_t2.iter().any(|e| {
            e.content.contains(&on_fin_id)
                && e.metadata
                    .as_deref()
                    .and_then(|m| m.get("delivery"))
                    .and_then(Value::as_str)
                    == Some("scheduled_wake")
        }),
        "on_finish idle continuation must carry delivery=scheduled_wake"
    );

    // #9664: 7. Explicit batch `when.jobs_terminal: [j1, j2]` idle continuation (waits for BOTH!).
    let b1 = call_as_worker(
        &instance,
        &view,
        &parent_t2,
        "AgentSubmitJob",
        json!({
            "kind": "build",
            "idempotency_key": "batch-1",
            "wake": "none",
            "params": { "command": "check", "package": "hold_b1" },
        }),
    )
    .result
    .expect("submit batch job 1");
    let b1_id = b1["id"].as_str().unwrap().to_string();
    let b2 = call_as_worker(
        &instance,
        &view,
        &parent_t2,
        "AgentSubmitJob",
        json!({
            "kind": "build",
            "idempotency_key": "batch-2",
            "wake": "none",
            "params": { "command": "check", "package": "hold_b2" },
        }),
    )
    .result
    .expect("submit batch job 2");
    let b2_id = b2["id"].as_str().unwrap().to_string();
    let _batch_wake = call_as_worker(
        &instance,
        &view,
        &parent_t2,
        "AgentScheduleWake",
        json!({
            "mode": "when",
            "when": { "jobs_terminal": [b1_id, b2_id] },
            "name": "batch-idle",
            "message": "both-batch-jobs-finished",
        }),
    )
    .result
    .expect("schedule batch when wake");
    release_worker(&instance, &view, &parent_t2);

    // #9664: Finishing only `b1` must NOT wake `parent` yet.
    fs::write(instance.bin.join("release-job-b1"), "go\n").unwrap();
    std::thread::sleep(Duration::from_millis(350));
    assert!(
        !instance
            .bin
            .join(format!("ready-{}-3.txt", parent.session_id))
            .is_file(),
        "batch when wake fired prematurely while b2 was still running"
    );

    // #9664: Finishing `b2` wakes `parent` turn 3 with BOTH job summaries and `timed_out=false`.
    fs::write(instance.bin.join("release-job-b2"), "go\n").unwrap();
    let parent_t3 = wait_for_worker_turn(&instance, parent.session_id, 3);
    let prompt_t3 = fs::read_to_string(
        instance
            .bin
            .join(format!("prompt-{}-3.txt", parent.session_id)),
    )
    .expect("read turn 3 prompt");
    assert!(
        prompt_t3.contains("both-batch-jobs-finished")
            && prompt_t3.contains("timed_out=false")
            && prompt_t3.contains(&b1_id)
            && prompt_t3.contains(&b2_id),
        "batch idle wake prompt missing expected summaries: {prompt_t3}"
    );

    // #9664: 8. `when.jobs_terminal` with `timeout_seconds: 1` fires `timed_out=true` while job runs.
    let slow_j = call_as_worker(
        &instance,
        &view,
        &parent_t3,
        "AgentSubmitJob",
        json!({
            "kind": "build",
            "idempotency_key": "when-timeout-j1",
            "wake": "none",
            "params": { "command": "check", "package": "hold_slowto" },
        }),
    )
    .result
    .expect("submit slow job for when timeout");
    let slow_j_id = slow_j["id"].as_str().unwrap().to_string();
    let _to_wake = call_as_worker(
        &instance,
        &view,
        &parent_t3,
        "AgentScheduleWake",
        json!({
            "mode": "when",
            "when": { "jobs_terminal": [slow_j_id] },
            "timeout_seconds": 1,
            "name": "when-to-test",
            "message": "batch-timed-out-msg",
        }),
    )
    .result
    .expect("schedule when timeout wake");
    release_worker(&instance, &view, &parent_t3);

    let parent_t4 = wait_for_worker_turn(&instance, parent.session_id, 4);
    let prompt_t4 = fs::read_to_string(
        instance
            .bin
            .join(format!("prompt-{}-4.txt", parent.session_id)),
    )
    .expect("read turn 4 prompt");
    assert!(
        prompt_t4.contains("batch-timed-out-msg")
            && prompt_t4.contains("timed_out=true")
            && prompt_t4.contains(&slow_j_id),
        "when timeout wake prompt missing timed_out=true: {prompt_t4}"
    );

    // #9664: 9a. Advisory 2 — Clean daemon shutdown (`instance.stop()`) tears down `-pgid` via
    // #9664: `SeedJobs::stop_all` (killing a SIGTERM-ignoring grandchild with ZERO manual release!)
    // #9664: and settles the running job to `lost` (`daemon_shutdown`).
    let _ = call_as_worker(
        &instance,
        &view,
        &parent_t4,
        "AgentCancelJob",
        json!({ "job_id": slow_j_id }),
    )
    .result
    .expect("cancel slow_j before clean shutdown pgid test");

    let stop_sub = call_as_worker(
        &instance,
        &view,
        &parent_t4,
        "AgentSubmitJob",
        json!({
            "kind": "build",
            "idempotency_key": "shutdown-pgid-1",
            "wake": "none",
            "params": { "command": "check", "package": "grandchild_shutdown" },
        }),
    )
    .result
    .expect("submit grandchild_shutdown job");
    let stop_job_id = stop_sub["id"].as_str().unwrap().to_string();
    let stop_cwd = PathBuf::from(stop_sub["cwd"].as_str().expect("shutdown job cwd"));
    let stop_gpid_path = stop_cwd.join(".grandchild-pid-shutdown");
    let stop_cpid_path = stop_cwd.join(".cargo-pid-shutdown");
    wait_for("grandchild_shutdown pids written", || {
        (stop_gpid_path.is_file() && stop_cpid_path.is_file()).then_some(())
    });
    let stop_gpid: i32 = fs::read_to_string(&stop_gpid_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let stop_cpid: i32 = fs::read_to_string(&stop_cpid_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    release_worker(&instance, &view, &parent_t4);
    assert!(instance.stop().success());
    wait_for(
        "clean shutdown -pgid kills cargo and SIGTERM-ignoring grandchild",
        || (pid_is_dead(stop_cpid) && pid_is_dead(stop_gpid)).then_some(()),
    );
    {
        let conn = Connection::open(&db_path).expect("open seed.db after clean stop");
        let (state, result_json, finished_at): (String, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT state, result_json, finished_at FROM main.agent_jobs WHERE id = ?1",
                params![stop_job_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("query stop_job after clean stop");
        assert_eq!(state, "lost");
        assert!(
            result_json
                .as_deref()
                .is_some_and(|r| r.contains("daemon_shutdown")),
            "expected daemon_shutdown result_json, got: {result_json:?}"
        );
        assert!(finished_at.is_some());
    }

    // #9664: 9b. Daemon crash/restart (`kill_hard` + `spawn`) settles leftover `running` jobs to
    // #9664: `lost` (`daemon_restart`) without requiring any manual job release.
    instance.spawn();
    run_unfenced(&instance, &view);
    set_peer_cgroup(&view, "0::/\n");
    instance
        .client()
        .call(
            "ContinueSession",
            json!({ "session_id": parent.session_id, "query": "crash recovery turn" }),
        )
        .expect("ContinueSession for crash recovery");
    let parent_t5 = wait_for_worker_turn(&instance, parent.session_id, 5);
    let crash_sub = call_as_worker(
        &instance,
        &view,
        &parent_t5,
        "AgentSubmitJob",
        json!({
            "kind": "build",
            "idempotency_key": "crash-short-1",
            "wake": "none",
            "params": { "command": "check", "package": "crash_short" },
        }),
    )
    .result
    .expect("submit crash_short job");
    let crash_job_id = crash_sub["id"].as_str().unwrap().to_string();
    let crash_cwd = PathBuf::from(crash_sub["cwd"].as_str().expect("crash job cwd"));
    wait_for("crash_short started", || {
        crash_cwd.join(".job-started-crash").is_file().then_some(())
    });
    instance.kill_hard();
    // #9664: Release the detached stand-in Claude provider turn 5 so it exits cleanly;
    // #9664: `crash_short` itself exits automatically without any manual release file.
    fs::write(
        instance
            .bin
            .join(format!("release-{}-5", parent.session_id)),
        "go\n",
    )
    .unwrap();
    instance.spawn();
    {
        let conn = Connection::open(&db_path).expect("open seed.db after crash restart");
        let (state, result_json, finished_at): (String, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT state, result_json, finished_at FROM main.agent_jobs WHERE id = ?1",
                params![crash_job_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("query crash_job after crash restart");
        assert_eq!(state, "lost");
        assert!(
            result_json
                .as_deref()
                .is_some_and(|r| r.contains("daemon_restart")),
            "expected daemon_restart result_json, got: {result_json:?}"
        );
        assert!(finished_at.is_some());
    }
    assert!(instance.stop().success());

    // #9664: 10. `seedd --probation-gate` settles copied `running` jobs to `lost` on scratch DB
    // #9664: while leaving live `seed.db` 100% byte-for-byte untouched (`source_db_untouched == true`).
    let prob_job_id = Uuid::new_v4();
    {
        let store = Store::open_seed(&db_path).expect("open_seed to insert probation running job");
        let now_str = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        store
            .conn
            .execute(
                "INSERT INTO main.agent_jobs \
                 (id, owner_session_id, project_id, kind, name, params_json, cwd, unit_name, \
                  log_path, status_path, state, idempotency_key, created_at, row_version) \
                 VALUES (?1, ?2, NULL, 'build', 'prob-live', '{}', ?3, ?4, ?5, ?6, 'running', 'prob-k1', ?7, 1)",
                params![
                    prob_job_id.to_string(),
                    parent.session_id.to_string(),
                    repo.to_string_lossy().as_ref(),
                    format!("seed-job-{prob_job_id}"),
                    instance.home.join("jobs").join(format!("{prob_job_id}.log")).to_string_lossy().as_ref(),
                    instance.home.join("jobs").join(format!("{prob_job_id}.status")).to_string_lossy().as_ref(),
                    now_str,
                ],
            )
            .expect("insert synthetic running job for probation gate");
    }
    let fp_before = capture_source_db_fingerprint(&db_path).expect("fp before probation");
    let bytes_before = fs::read(&db_path).expect("bytes before probation");

    let candidate = root.path().join("candidate-seedd-s4a");
    fs::copy(env!("CARGO_BIN_EXE_seedd"), &candidate).expect("copy seedd candidate");
    fs::set_permissions(&candidate, fs::Permissions::from_mode(0o755)).expect("chmod candidate");

    let iso_root = root.path().join("iso-probation-s4a");
    fs::create_dir_all(&iso_root).expect("create iso root");
    let mut cmd = seedd_command("/usr/bin:/bin");
    cmd.arg("--probation-gate")
        .arg("--candidate")
        .arg(&candidate)
        .arg("--home")
        .arg(&instance.home);
    let _isolated = isolate::isolate_with(&mut cmd, &iso_root, true, None).expect("isolate");
    let output = run_until_exit(&mut cmd, Duration::from_secs(90)).expect("probation gate finish");
    assert!(
        output.status.success(),
        "probation-gate must pass with running agent_jobs row:\nstdout:\n{}\nstderr:\n{}",
        text(&output.stdout),
        text(&output.stderr)
    );
    let receipt: Value = serde_json::from_str(&text(&output.stdout)).expect("parse receipt");
    assert_eq!(receipt["passed"], json!(true));
    assert_eq!(receipt["source_db_untouched"], json!(true));
    assert_eq!(
        capture_source_db_fingerprint(&db_path).expect("fp after probation"),
        fp_before,
        "live seed.db fingerprint changed during probation gate"
    );
    assert_eq!(
        fs::read(&db_path).expect("bytes after probation"),
        bytes_before,
        "live seed.db bytes changed during probation gate"
    );
}

// #9680: a key is stored only when nothing unfenced that this daemon started can still run.
#[cfg(target_os = "linux")]
fn set_harness_key(instance: &Instance, view: &Path) -> Result<(), RpcError> {
    set_peer_cgroup(view, "0::/\n");
    instance
        .client()
        .call(
            "SetHarnessKey",
            json!({ "route": "openrouter", "key": "made-up-unfenced-9680" }),
        )
        .map(|_| ())
}

#[cfg(target_os = "linux")]
fn enforce(instance: &Instance, view: &Path) {
    set_peer_cgroup(view, "0::/\n");
    instance
        .client()
        .call(
            "UpdateDaemonConfig",
            json!({ "field": "worker_fs_isolation", "value": "enforce" }),
        )
        .expect("worker_fs_isolation enforce");
}

#[cfg(target_os = "linux")]
fn assert_key_refused_naming(instance: &Instance, view: &Path, running: &str) {
    let error = set_harness_key(instance, view).expect_err("unfenced work is running");
    assert_eq!(refusal_code(&error), Some("harness_fence_required"));
    assert!(
        error.message.contains(running),
        "{running}: {}",
        error.message
    );
    assert!(!instance.home.join("daemon.harness-keys").exists());
}

#[cfg(target_os = "linux")]
fn submit_held_job(
    instance: &Instance,
    view: &Path,
    worker: &LiveWorker,
    tag: &str,
) -> (String, i32) {
    let submitted = call_as_worker(
        instance,
        view,
        worker,
        "AgentSubmitJob",
        json!({
            "kind": "build",
            "idempotency_key": format!("held-{tag}"),
            "params": { "command": "check", "package": format!("hold_{tag}") },
        }),
    )
    .result
    .expect("submit held job");
    let id = submitted["id"].as_str().unwrap().to_string();
    let started =
        PathBuf::from(submitted["cwd"].as_str().unwrap()).join(format!(".job-started-{tag}"));
    let pid = wait_for("the held job", || {
        fs::read_to_string(&started).ok()?.trim().parse().ok()
    });
    (id, pid)
}

#[cfg(target_os = "linux")]
#[test]
fn an_unfenced_job_still_running_refuses_a_harness_key_9680() {
    let root = disk_scratch();
    let repo = repository(&root.path().join("repo-9680-job"));
    let (instance, view) = with_peer_cgroup(root.path(), "daemon-9680-job");
    instance.install_provider(S4A_PROVIDER);
    install_fake_cargo(&instance);
    run_unfenced(&instance, &view);
    let worker = launch_root_worker(&instance, &view, &repo, "parent 9680");
    let (job, pid) = submit_held_job(&instance, &view, &worker, "open");
    // The turn ends; its job runs on, unfenced.
    release_worker(&instance, &view, &worker);
    enforce(&instance, &view);
    assert_key_refused_naming(&instance, &view, &format!("job {job}"));
    fs::write(instance.bin.join("release-job-open"), "go\n").unwrap();
    wait_for("the job's process", || pid_is_dead(pid).then_some(()));
    wait_for("the key to be accepted", || {
        set_harness_key(&instance, &view).ok()
    });
}

#[cfg(target_os = "linux")]
#[test]
fn a_process_an_unfenced_provider_leaves_behind_is_named_9680() {
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;
    let root = disk_scratch();
    let repo = repository(&root.path().join("repo-9680-left"));
    let (instance, view) = with_peer_cgroup(root.path(), "daemon-9680-left");
    // The provider leaves a process in a session of its own behind.
    let left = instance.bin.join("left-pid");
    instance.install_provider(&format!(
        "#!/bin/sh\nif [ ! -e '{left}' ]; then setsid /bin/sleep 60 </dev/null >/dev/null 2>&1 & printf '%s' \"$!\" > '{left}'; fi\n{}",
        S4A_PROVIDER.strip_prefix("#!/bin/sh\n").expect("shell stand-in"),
        left = left.display(),
    ));
    run_unfenced(&instance, &view);
    let worker = launch_root_worker(&instance, &view, &repo, "parent 9680 left");
    fs::write(
        instance
            .bin
            .join(format!("release-{}-{}", worker.session_id, worker.turn)),
        "go\n",
    )
    .unwrap();
    // The provider exits. The daemon keeps its turn open for what it left.
    let exited = instance
        .bin
        .join(format!("exited-{}-{}.txt", worker.session_id, worker.turn));
    wait_for("the provider to exit", || exited.is_file().then_some(()));
    let pid: i32 = fs::read_to_string(&left).unwrap().parse().unwrap();
    enforce(&instance, &view);
    assert_key_refused_naming(&instance, &view, &format!("session {}", worker.session_id));
    kill(Pid::from_raw(pid), Signal::SIGKILL).unwrap();
    // A test job's daemon may not signal inside its unit, so the operator's
    // interrupt is what finishes the turn's cleanup.
    wait_for("the key to be accepted", || {
        let _ = instance.client().call(
            "InterruptSession",
            json!({ "session_id": worker.session_id }),
        );
        set_harness_key(&instance, &view).ok()
    });
}

#[cfg(target_os = "linux")]
#[test]
fn an_unfenced_job_that_outlives_its_daemon_refuses_a_key_9680() {
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;
    let root = disk_scratch();
    let repo = repository(&root.path().join("repo-9680-survivor"));
    let (mut instance, view) = with_peer_cgroup(root.path(), "daemon-9680-survivor");
    instance.install_provider(S4A_PROVIDER);
    install_fake_cargo(&instance);
    run_unfenced(&instance, &view);
    let worker = launch_root_worker(&instance, &view, &repo, "parent 9680 survivor");
    let (job, pid) = submit_held_job(&instance, &view, &worker, "survivor");
    release_worker(&instance, &view, &worker);
    enforce(&instance, &view);
    kill(Pid::from_raw(instance.pid() as i32), Signal::SIGKILL).unwrap();
    assert!(!instance.stop().success());
    instance.spawn();
    assert!(!pid_is_dead(pid), "the job died with its daemon");
    set_peer_cgroup(&view, "0::/\n");
    let error = set_harness_key(&instance, &view).expect_err("the survivor is running");
    assert!(
        error.message.contains(&format!("job {job}")),
        "{}",
        error.message
    );
    fs::write(instance.bin.join("release-job-survivor"), "go\n").unwrap();
    wait_for("the survivor to end", || pid_is_dead(pid).then_some(()));
    wait_for("the key to be accepted", || {
        set_harness_key(&instance, &view).ok()
    });
}

#[test]
fn build_settings_retain_the_reason_for_a_refused_launch() {
    let store = rsid_store::store::Store::open_seed_in_memory().unwrap();
    let base = Path::new(env!("CARGO_TARGET_TMPDIR"));
    for (field, raw, reason) in [
        ("build_volume_dir", "relative", "absolute"),
        ("build_min_free_gib", "{bad", "JSON"),
        ("build_min_free_gib", "false", "unsigned integer"),
        (
            "build_min_free_gib",
            "18446744073709551615",
            "expected integer",
        ),
    ] {
        store.set_daemon_setting(field, raw).unwrap();
        let runtime =
            rsid_store::config::RuntimeConfig::from_config(&rsid_store::config::Config::default());
        rsid_store::store::daemon_settings::apply_persisted_runtime_config(&store, &runtime)
            .unwrap();
        let message = build_output::BuildDirectory::load(&store, &runtime, base)
            .err()
            .unwrap();
        for detail in [field, raw, reason, "restart seedd"] {
            assert!(message.contains(detail), "{message}");
        }
        store
            .set_daemon_setting(field, if field == "build_volume_dir" { "" } else { "0" })
            .unwrap();
        assert!(
            build_output::BuildDirectory::load(&store, &runtime, base)
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn build_capacity_names_the_path_and_uses_gib() {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let error = build_output::check_space(path, u64::from(u32::MAX))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(&format!("build_capacity: {} has ", path.display()))
            && error.contains(&format!(
                "GiB free, below build_min_free_gib={} GiB",
                u32::MAX
            )),
        "{error}"
    );
}

#[test]
fn build_volume_rejects_protected_locations() {
    let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = root.path().canonicalize().unwrap();
    let mut anchors =
        rsi_common::worker_fs_isolation::HostAnchors::for_this_host(root.join("sandboxes"))
            .unwrap();
    anchors.data_dir = root.join("seed");
    anchors.home = root.join("home");
    let xdg_config = root.join("custom/config");
    let store = rsid_store::store::Store::open_seed_in_memory().unwrap();
    let projects = root.join("projects");
    // A registration still counts even when the checkout is absent.
    let project = store
        .ensure_home_project(&projects.join("checkout"))
        .unwrap();
    let repo = root.join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir(repo.join("builds")).unwrap();
    let refused = |path: &Path, reason: &str| {
        let error = build_output::check_location(
            path,
            &anchors,
            Some(&xdg_config),
            std::slice::from_ref(&project),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains(reason),
            "{}: {error}",
            path.display()
        );
    };
    for protected in [
        anchors.data_dir.clone(),
        anchors.home.join(".config"),
        xdg_config.clone(),
        anchors.home.join(".local"),
    ] {
        refused(protected.parent().unwrap(), "overlaps");
        refused(&protected, "overlaps");
        refused(&protected.join("builds"), "overlaps");
    }
    refused(&repo, "Git");
    refused(&repo.join("builds"), "Git");
    refused(&projects, "registered project");
    refused(Path::new("/usr/local/x"), "system");
    refused(Path::new("/opt/x"), "system");
}

#[test]
fn external_build_output_allocator_is_scoped_to_the_session() {
    use rsid_core::build_volume::allocate_worker;
    let root = support::disk_scratch();
    let root_path = root.path().canonicalize().unwrap();
    let base = root_path.join("sandboxes");
    let volume = root_path.join("builds");
    fs::create_dir(&volume).unwrap();
    let id = Uuid::new_v4().to_string();
    let sandbox = base.join(&id);
    fs::create_dir_all(&sandbox).unwrap();
    assert_eq!(allocate_worker(&sandbox).unwrap(), sandbox.join("target"));
    let runtime =
        rsid_store::config::RuntimeConfig::from_config(&rsid_store::config::Config::default());
    runtime
        .update_field("worker_fs_isolation", &json!("enforce"))
        .unwrap();
    let store = rsid_store::store::Store::open_seed_in_memory().unwrap();
    let check = |path: &Path| build_output::BuildDirectory::check(path, &base, &[]);
    assert!(check(&base).is_err());
    assert!(check(Path::new(rsi_common::identity::old_harness::BUILD_VOLUME)).is_err());
    runtime
        .update_field("build_min_free_gib", &json!(u32::MAX))
        .unwrap();
    assert!(
        build_output::admit(&base, &runtime)
            .unwrap_err()
            .to_string()
            .contains(base.to_str().unwrap())
    );
    fs::set_permissions(&volume, fs::Permissions::from_mode(0o2700)).unwrap();
    store
        .set_daemon_setting("build_volume_dir", volume.to_str().unwrap())
        .unwrap();
    build_output::BuildDirectory::install(&store, &runtime, &base).unwrap();
    let error = build_output::admit(&base, &runtime)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(volume.to_str().unwrap())
            && error.contains("build_min_free_gib")
            && error.contains("GiB free"),
        "{error}"
    );
    assert!(!volume.join(&id).exists());
    runtime
        .update_field("build_min_free_gib", &json!(0))
        .unwrap();
    build_output::admit(&base, &runtime).unwrap();
    let target = allocate_worker(&sandbox).unwrap();
    assert_eq!(target, volume.join(&id));
    fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(allocate_worker(&sandbox).unwrap(), target);
    assert_eq!(
        target.metadata().unwrap().permissions().mode() & 0o7777,
        0o700
    );
    assert_eq!(
        build_output::job_directory(id.parse().unwrap(), false)
            .unwrap()
            .unwrap(),
        target
    );
    assert!(target.is_dir());
    assert!(allocate_worker(&base.join("not-a-session")).is_err());
    fs::remove_dir(&target).unwrap();
    assert_eq!(allocate_worker(&sandbox).unwrap(), target);
    let peer = allocate_worker(&base.join(Uuid::new_v4().to_string())).unwrap();
    #[cfg(target_os = "linux")]
    if rsi_worker_fence::landlock::kernel_abi().unwrap_or(0) >= 9 {
        use rsi_common::worker_fs_isolation::{HostAnchors, SessionFsPolicy};
        use rsi_worker_fence::{host, landlock::LandlockFence};
        let facts = host::SandboxFsFacts {
            working_dir: sandbox.clone(),
            cargo_target_dir: Some(target.clone()),
            ..Default::default()
        };
        let inputs = host::launch_inputs(&host::HostFsFacts::default(), &facts, &|_| None, &[]);
        let anchors = HostAnchors::for_this_host(base.clone()).unwrap();
        let policy =
            SessionFsPolicy::for_session_build(&inputs, &anchors, Some(&volume), Some(&target));
        assert!(policy.required_refusal().is_none(), "{:?}", policy.refused);
        fs::write(peer.join("data"), "private").unwrap();
        LandlockFence::from_policy(&policy)
            .unwrap()
            .run_confined(|| {
                fs::write(target.join("output"), "cache").unwrap();
                fs::write(sandbox.join("edit"), "source").unwrap();
                assert_eq!(
                    fs::read(peer.join("data")).unwrap_err().kind(),
                    ErrorKind::PermissionDenied
                );
                assert_eq!(
                    fs::write(volume.join("outside"), "").unwrap_err().kind(),
                    ErrorKind::PermissionDenied
                );
            })
            .unwrap();
        fs::remove_file(target.join("output")).unwrap();
        assert!(sandbox.join("edit").is_file());
    }
    fs::remove_dir(&target).unwrap();
    std::os::unix::fs::symlink(&peer, &target).unwrap();
    assert!(allocate_worker(&sandbox).is_err());
    runtime
        .update_field("worker_fs_isolation", &json!("off"))
        .unwrap();
    assert!(build_output::admit(&base, &runtime).is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn the_s4a_stand_ins_end_with_their_directory_9732() {
    let hold = support::assert_hold_ends_with_its_directory;
    hold("claude", S4A_PROVIDER, &["hold"], &[]);
    hold("claude", S4A_FENCED_PROVIDER, &["hold"], &[]);
    hold("cargo", S4A_CARGO, &["test", "-p", "hold_x"], &[]);
    hold("cargo", S4A_CARGO, &["test", "-p", "grandchild_x"], &[]);
}

#[cfg(target_os = "linux")]
fn pinned_repository(dir: &Path, pin: impl FnOnce(&Path)) -> PathBuf {
    let repo = repository(dir);
    pin(&repo);
    support::git(&repo, &["add", "-A"]);
    support::git(&repo, &["commit", "-q", "--allow-empty", "-m", "pin"]);
    repo
}

/// A daemon whose stand-in provider keeps the PATH each session started with.
#[cfg(target_os = "linux")]
fn pin_daemon(root: &Path, name: &str) -> (Instance, PathBuf) {
    let (instance, view) = with_peer_cgroup(root, name);
    instance.install_provider(&format!(
        "#!/bin/sh\nprintf '%s' \"$PATH\" > \"$(dirname \"$0\")/path-$SEED_SESSION_ID\"\n{}",
        S4A_PROVIDER.strip_prefix("#!/bin/sh\n").expect("a script"),
    ));
    install_fake_cargo(&instance);
    run_unfenced(&instance, &view);
    (instance, view)
}

#[cfg(target_os = "linux")]
fn submit_check(instance: &Instance, view: &Path, worker: &LiveWorker) -> RpcResponse {
    call_as_worker(
        instance,
        view,
        worker,
        "AgentSubmitJob",
        json!({
            "kind": "build",
            "idempotency_key": "pinned-check",
            "wake": "none",
            "params": { "command": "check", "package": "ok_fast" },
        }),
    )
}

#[cfg(target_os = "linux")]
fn session_path(instance: &Instance, worker: &LiveWorker) -> String {
    fs::read_to_string(instance.bin.join(format!("path-{}", worker.session_id))).expect("PATH")
}

#[cfg(target_os = "linux")]
#[test]
fn a_job_and_a_session_use_the_installed_toolchain_the_checkout_pins() {
    let root = disk_scratch();
    let (instance, view) = pin_daemon(root.path(), "daemon-pin-met");
    let bin = instance.user_home.join(format!(
        ".rustup/toolchains/made-up-2026-01-02-{}-unknown-linux-gnu/bin",
        std::env::consts::ARCH
    ));
    fs::create_dir_all(&bin).unwrap();
    for program in ["cargo", "rustc"] {
        let path = bin.join(program);
        let script =
            format!("#!/bin/sh\nprintf 'made-up-{program} %s PATH=%s\\n' \"$0\" \"$PATH\"\n");
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        support::staged::ready(&path);
    }
    let repo = pinned_repository(&root.path().join("repo-pin-met"), |repo| {
        let pin = "[toolchain]\nchannel = \"made-up-2026-01-02\"\n";
        fs::write(repo.join("rust-toolchain.toml"), pin).unwrap();
    });
    let worker = launch_root_worker(&instance, &view, &repo, "pinned");
    let first = format!("{}:", bin.display());
    assert!(session_path(&instance, &worker).starts_with(&first));
    let submitted = submit_check(&instance, &view, &worker)
        .result
        .expect("submit");
    let job = submitted["id"].as_str().expect("job id");
    let settled = wait_for_job_terminal(&instance, &view, &worker, job);
    assert_eq!(settled["state"], json!("succeeded"), "{settled}");
    let started = format!("made-up-cargo {} PATH={first}", bin.join("cargo").display());
    assert!(settled.to_string().contains(&started), "{settled}");
    release_worker(&instance, &view, &worker);
}

#[cfg(target_os = "linux")]
#[test]
fn a_pin_that_cannot_be_met_ends_the_job_and_is_only_said_at_a_session_start() {
    let root = disk_scratch();
    let (instance, view) = pin_daemon(root.path(), "daemon-pin-unmet");
    let plain = format!("{}:/usr/bin:/bin", instance.bin.display());
    type Plant = fn(&Path);
    let cases: [(&str, Plant, &str, &str); 3] = [
        (
            "absent",
            |repo| fs::write(repo.join("rust-toolchain"), "made-up-2026-01-02\n").unwrap(),
            "`made-up-2026-01-02`",
            "not installed",
        ),
        (
            "path",
            |repo| {
                let pin = "[toolchain]\npath = \"/opt/made\\nup\"\n";
                fs::write(repo.join("rust-toolchain.toml"), pin).unwrap();
            },
            "`/opt/made\\nup`",
            "path",
        ),
        (
            "link",
            |repo| std::os::unix::fs::symlink("README.md", repo.join("rust-toolchain")).unwrap(),
            "`rust-toolchain`",
            "symlink",
        ),
    ];
    for (name, plant, pin, reason) in cases {
        let repo = pinned_repository(&root.path().join(format!("repo-pin-{name}")), plant);
        let worker = launch_root_worker(&instance, &view, &repo, name);
        assert_eq!(session_path(&instance, &worker), plain, "{name}");
        let refused = submit_check(&instance, &view, &worker).error.expect(name);
        assert_eq!(refusal_code(&refused), Some("toolchain_mismatch"), "{name}");
        for part in [pin, reason] {
            assert!(
                refused.message.contains(part),
                "{name}: {}",
                refused.message
            );
        }
        assert_eq!(refused.message.lines().count(), 1, "{name}");
        set_peer_cgroup(&view, "0::/\n");
        let said: Vec<ConversationEvent> = instance.client().read(
            "GetConversation",
            json!({ "session_id": worker.session_id }),
        );
        assert!(
            said.iter().any(|event| event.content.contains(pin)),
            "{name}"
        );
        release_worker(&instance, &view, &worker);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn without_a_pin_a_job_and_a_session_keep_the_daemons_path() {
    let root = disk_scratch();
    let (instance, view) = pin_daemon(root.path(), "daemon-no-pin");
    let repo = repository(&root.path().join("repo-no-pin"));
    let worker = launch_root_worker(&instance, &view, &repo, "no pin");
    let plain = format!("{}:/usr/bin:/bin", instance.bin.display());
    assert_eq!(session_path(&instance, &worker), plain);
    let submitted = submit_check(&instance, &view, &worker)
        .result
        .expect("submit");
    let job = submitted["id"].as_str().expect("job id");
    let settled = wait_for_job_terminal(&instance, &view, &worker, job);
    assert!(
        settled
            .to_string()
            .contains("cargo-ok-fast args=check -p ok_fast"),
        "{settled}"
    );
    release_worker(&instance, &view, &worker);
}
