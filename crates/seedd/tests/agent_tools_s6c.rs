// #9655: Integration tests for #9536 S6c — Mid-turn tool-boundary mail delivery
// #9655: (`ClaimBoundaryMail` & `ConfirmBoundaryMail`) in `seedd`.
// #9655: Covers 21-verb / 17-MCP-tool parity + hook-only catalog exclusion + #9645 stale pre-S6c
// #9655: `seed-rpc` probe, real `seed-rpc --seed boundary-mail-hook` mid-turn delivery for both
// #9655: operator mail and `AgentSendMessage` child mail, monotonic `conversation_events`
// #9655: sequences during live streaming, immediate `uncertain` settlement on socket write failure,
// #9655: unconfirmed turn-end `uncertain` settlement, pause/`WaitingApproval` holds, foreign and
// #9655: revoked token refusals, and exhaustive live-bearer redaction.

mod support;

// #9655: Shared sibling-binary freshness probe fixing Kaizen #9645 stale target-pool binaries.
#[path = "support/sibling_bins.rs"]
mod sibling_bins;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

use rsi_common::seed_verbs::{
    AUTHORITY_CATALOG_UNKNOWN_VERB, BOUNDARY_MAIL_INVALID_REQUEST, SEED_VERBS, SeedVerbKind,
    catalog_verbs, mcp_tools, seed_authority_catalog_response,
};
use serde_json::{Value, json};
use uuid::Uuid;

#[cfg(target_os = "linux")]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(target_os = "linux")]
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use rsi_common::rpc::{
    INTERNAL_ERROR, INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND, RpcError, RpcRequest,
    RpcResponse, STORE_BUSY,
};
#[cfg(target_os = "linux")]
use rsi_common::session_token_redaction::SESSION_TOKEN_MARKER;
#[cfg(target_os = "linux")]
use rsi_common::types::{ConversationEvent, EventType, Role, Session, SessionStatus};
#[cfg(target_os = "linux")]
use rsid_store::store::Store;
#[cfg(target_os = "linux")]
use rusqlite::params;
#[cfg(target_os = "linux")]
use support::{Instance, disk_scratch, repository};

// #9655: Stand-in Claude provider supporting holding turns by `(session_id, turn)`,
// #9655: on-demand mid-turn live streaming events via `emit-<sid>-<turn>-<n>` trigger files
// #9655: (to prove sequence monotonicity across interleaved `ConfirmBoundaryMail` writes),
// #9655: and `HOLD_ASK_QUESTION` (raises `AskUserQuestion` mid-turn while remaining `Running`).
#[cfg(target_os = "linux")]
const S6C_PROVIDER: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
sid="${SEED_SESSION_ID:-unknown}"
inv="${SEED_MODEL_INVOCATION_ID:-unknown}"
n=$(($(cat "$dir/count-$sid" 2>/dev/null || echo 0) + 1))
echo "$n" > "$dir/count-$sid"
printf '%s' "${SEED_SESSION_TOKEN:-}" > "$dir/token-$sid-$n.txt"
printf '%s' "$inv" > "$dir/inv-$sid-$n.txt"
native="seed-s6c-native-$sid"
prev=""
prompt=""
for arg in "$@"; do
  if [ "$prev" = "--resume" ]; then native="$arg"; fi
  case "$arg" in --resume=*) native="${arg#--resume=}";; esac
  prev="$arg"
  prompt="$arg"
done
printf '{"type":"system","subtype":"init","session_id":"%s","model":"fake-model","claude_code_version":"0.0.0-s6c"}\n' "$native"
case "$prompt" in *HOLD_ASK_QUESTION*)
  printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_s6c_q_%s","name":"AskUserQuestion","input":{"questions":[{"question":"Approve S6c action?","header":"Confirm","options":[{"label":"Yes","description":"Proceed"},{"label":"No","description":"Stop"}],"multiSelect":false}]}}]}}\n' "$n"
  printf 'ready\n' > "$dir/ready-$sid-$n.txt"
  while [ ! -e "$dir/release-$sid-$n" ] && [ ! -e "$dir/release-all" ]; do [ -d "$dir" ] || exit 1; sleep 0.05; done
  printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":5,"num_turns":1,"total_cost_usd":0.001,"result":"waiting","session_id":"%s"}\n' "$native"
  exit 0;;
esac
printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"s6c-turn-%s-ready"}]}}\n' "$n"
printf 'ready\n' > "$dir/ready-$sid-$n.txt"
emitted=0
asked=0
while [ ! -e "$dir/release-$sid-$n" ] && [ ! -e "$dir/release-all" ]; do
  [ -d "$dir" ] || exit 1
  next=$((emitted + 1))
  if [ -e "$dir/emit-$sid-$n-$next" ]; then
    emitted=$next
    printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"s6c-stream-event-%s"}]}}\n' "$emitted"
    printf 'done\n' > "$dir/emitted-$sid-$n-$emitted.txt"
  fi
  if [ -e "$dir/ask-$sid-$n" ] && [ "$asked" -eq 0 ]; then
    asked=1
    printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_s6c_mid_q_%s","name":"AskUserQuestion","input":{"questions":[{"question":"Mid-turn S6c approval gate?","header":"Confirm","options":[{"label":"Yes","description":"Proceed"},{"label":"No","description":"Stop"}],"multiSelect":false}]}}]}}\n' "$n"
    printf 'asked\n' > "$dir/asked-$sid-$n.txt"
  fi
  sleep 0.02
done
printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":5,"num_turns":1,"total_cost_usd":0.001,"result":"done-turn-%s","session_id":"%s"}\n' "$n" "$native"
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
fn emit_live_stream_event(instance: &Instance, view: &Path, worker: &LiveWorker, idx: usize) {
    let marker = format!("s6c-stream-event-{idx}");
    fs::write(
        instance
            .bin
            .join(format!("emit-{}-{}-{idx}", worker.session_id, worker.turn)),
        "go\n",
    )
    .expect("trigger live stream event");
    wait_for(&format!("persisted {marker}"), || {
        set_peer_cgroup(view, "0::/\n");
        let events: Vec<ConversationEvent> = instance.client().read(
            "GetConversation",
            json!({ "session_id": worker.session_id }),
        );
        events
            .iter()
            .any(|e| e.content.contains(&marker))
            .then_some(())
    });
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
                "tags": ["s6c"],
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
fn list_op_messages(instance: &Instance, view: &Path, session_id: Uuid) -> Vec<Value> {
    set_peer_cgroup(view, "0::/\n");
    instance
        .client()
        .call("ListOperatorMessages", json!({ "session_id": session_id }))
        .expect("ListOperatorMessages")
        .as_array()
        .expect("operator messages array")
        .clone()
}

#[cfg(target_os = "linux")]
fn run_real_boundary_mail_hook(
    rpc_bin: &Path,
    instance: &Instance,
    view: &Path,
    worker: &LiveWorker,
) -> String {
    // #9655: `isolate.rs` binds `peer-cgroup` only over `/proc/<test_pid>/cgroup`, so a child
    // #9655: subprocess inherits the host build-job cgroup (`PeerScope::Job`). Forward raw
    // #9655: JSON-RPC frames verbatim through a local test-process socket bridge so `seed-rpc`
    // #9655: runs as a real subprocess while `seedd` observes the exact worker cgroup fixture.
    set_peer_cgroup(view, &worker.cgroup);
    let bridge_sock = instance
        .home
        .join(format!("hook-bridge-{}.sock", Uuid::new_v4()));
    let listener = UnixListener::bind(&bridge_sock).expect("bind hook bridge socket");
    listener
        .set_nonblocking(true)
        .expect("set hook bridge nonblocking");
    let done = Arc::new(AtomicBool::new(false));
    let bridge_done = Arc::clone(&done);
    let daemon_socket = instance.socket.clone();
    let bridge = std::thread::spawn(move || {
        let mut methods = Vec::new();
        while !bridge_done.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut client, _)) => {
                    client
                        .set_nonblocking(false)
                        .expect("blocking hook bridge client");
                    let mut req_line = String::new();
                    let read = BufReader::new(&client)
                        .read_line(&mut req_line)
                        .expect("read hook bridge request");
                    if read == 0 {
                        continue;
                    }
                    if let Ok(req_val) = serde_json::from_str::<Value>(req_line.trim())
                        && let Some(method) = req_val.get("method").and_then(Value::as_str)
                    {
                        methods.push(method.to_string());
                    }
                    let mut upstream =
                        UnixStream::connect(&daemon_socket).expect("connect seedd from bridge");
                    upstream
                        .set_read_timeout(Some(Duration::from_secs(10)))
                        .expect("bridge read timeout");
                    upstream
                        .write_all(req_line.as_bytes())
                        .expect("forward hook request to seedd");
                    upstream.flush().expect("flush hook request to seedd");
                    let mut resp_line = String::new();
                    BufReader::new(&upstream)
                        .read_line(&mut resp_line)
                        .expect("read seedd response in bridge");
                    client
                        .write_all(resp_line.as_bytes())
                        .expect("forward seedd response to hook");
                    client.flush().expect("flush seedd response to hook");
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(err) => panic!("hook bridge accept failed: {err}"),
            }
        }
        methods
    });

    let mut child = Command::new(rpc_bin)
        .args(["--seed", "boundary-mail-hook", "--mail-only"])
        .env("HOME", &instance.user_home)
        .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1")
        .env(rsi_common::identity::ENV_HOME, &instance.home)
        .env(rsi_common::identity::ENV_DAEMON_SOCKET_PATH, &bridge_sock)
        .env(rsi_common::identity::ENV_SESSION_TOKEN, &worker.token)
        .env(
            rsi_common::identity::ENV_SESSION_ID,
            worker.session_id.to_string(),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn seed-rpc --seed boundary-mail-hook");
    {
        let mut stdin = child.stdin.take().expect("hook stdin");
        writeln!(
            stdin,
            "{}",
            json!({
                "hook_event_name": "PostToolUse",
                "tool_name": "Bash",
                "session_id": format!("seed-s6c-native-{}", worker.session_id),
                "transcript_path": "/tmp/seed-s6c-transcript.jsonl",
            })
        )
        .expect("write hook stdin");
    }
    let output = child.wait_with_output().expect("wait hook");
    done.store(true, Ordering::Release);
    let methods = bridge.join().expect("join hook bridge thread");
    let _ = fs::remove_file(&bridge_sock);
    assert_eq!(
        output.status.code(),
        Some(0),
        "boundary-mail-hook must always exit 0; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        methods,
        vec![
            "ClaimBoundaryMail".to_string(),
            "ConfirmBoundaryMail".to_string()
        ],
        "real boundary-mail-hook must invoke ClaimBoundaryMail then ConfirmBoundaryMail; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("utf8 hook stdout")
}

// #9664: Verify 28-verb / 24-MCP-tool / 26-catalog-verb parity, strict hook-only exclusion from
// #9664: `AgentGetAuthorityCatalog` and `seed-agent-mcp --seed`, and #9645 stale pre-S6c `seed-rpc`
// #9655: detection (runs on all OSes).
#[test]
fn seed_verbs_s6c_hook_only_parity_and_9645_stale_pre_s6c_probe() {
    assert_eq!(SEED_VERBS.len(), 28);
    let catalog: Vec<&str> = catalog_verbs().map(|v| v.method).collect();
    assert_eq!(catalog.len(), 26);
    assert!(!catalog.contains(&"ClaimBoundaryMail"));
    assert!(!catalog.contains(&"ConfirmBoundaryMail"));

    let expected_mcp: Vec<&str> = mcp_tools().filter_map(|v| v.tool_name).collect();
    assert_eq!(expected_mcp.len(), 24);
    assert!(!expected_mcp.contains(&"ClaimBoundaryMail"));
    assert!(!expected_mcp.contains(&"ConfirmBoundaryMail"));

    let sid = Uuid::new_v4();
    let summary = seed_authority_catalog_response(sid, &json!({})).expect("summary");
    assert_eq!(summary["controls"].as_array().unwrap().len(), 26);
    for hook in ["ClaimBoundaryMail", "ConfirmBoundaryMail"] {
        assert_eq!(
            seed_authority_catalog_response(sid, &json!({"verb": hook}))
                .unwrap_err()
                .0,
            AUTHORITY_CATALOG_UNKNOWN_VERB,
            "{hook} must be excluded from AgentGetAuthorityCatalog"
        );
    }

    // #9655: Prove #9645 `sibling_bins::probe_sibling_rpc` rejects pre-S6c `seed-rpc` binaries.
    let tmp = tempfile::tempdir().expect("tempdir for s6c probe test");
    let catalog_methods = catalog.join("\\n");
    let newest_verb = SEED_VERBS
        .iter()
        .rev()
        .find(|v| v.kind == SeedVerbKind::AgentControl)
        .expect("AgentControl verb");
    let newest_schema = tmp.path().join("newest.json");
    fs::write(&newest_schema, newest_verb.envelope_json()).expect("write newest schema");
    let send_verb = SEED_VERBS
        .iter()
        .find(|v| v.method == "AgentSendMessage")
        .expect("AgentSendMessage");
    let send_schema = tmp.path().join("send.json");
    fs::write(&send_schema, send_verb.envelope_json()).expect("write send schema");

    // #9655: Case 1 — fake `seed-rpc` that leaks `ClaimBoundaryMail` into `--seed agent`.
    let leaking_rpc = tmp.path().join("leaking-hook-rpc");
    fs::write(
        &leaking_rpc,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"--seed\" ] && [ \"$2\" = \"agent\" ]; then\n  printf '{catalog_methods}\\nClaimBoundaryMail\\n'\n  exit 0\nfi\nexit 1\n"
        ),
    )
    .expect("write leaking rpc");
    fs::set_permissions(&leaking_rpc, fs::Permissions::from_mode(0o755)).expect("chmod");
    assert!(matches!(
        sibling_bins::probe_sibling_rpc(&leaking_rpc, SEED_VERBS),
        sibling_bins::SiblingRpcProbe::Stale { reason, .. } if reason.contains("omit hook-only")
    ));

    // #9655: Case 2 — pre-S6c 19-verb `seed-rpc` that passes S2b/S6b probes but lacks S6c hook schemas.
    let pre_s6c_rpc = tmp.path().join("pre-s6c-rpc");
    fs::write(
        &pre_s6c_rpc,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"--seed\" ] && [ \"$2\" = \"agent\" ]; then printf '{catalog_methods}\\n'; exit 0; fi\n\
             if [ \"$1\" = \"--seed\" ] && [ \"$2\" = \"AgentCancelJob\" ] && [ \"$3\" = \"--schema\" ]; then cat '{}'; exit 0; fi\n\
             if [ \"$1\" = \"--seed\" ] && [ \"$2\" = \"AgentSendMessage\" ] && [ \"$3\" = \"--schema\" ]; then cat '{}'; exit 0; fi\n\
             if [ \"$4\" = \"AgentSetIssueDependency\" ]; then printf '{{\"error\":{{\"code\":\"invalid_input\",\"reason\":\"agent_issue_invalid_request\"}}}}\\n'; exit 1; fi\n\
             if [ \"$4\" = \"AgentSendMessage\" ]; then printf '{{\"error\":{{\"code\":\"invalid_input\",\"reason\":\"agent_send_invalid_request\",\"message\":\"invalid\"}}}}\\n'; exit 1; fi\n\
             if [ \"$4\" = \"AgentArchiveChild\" ]; then printf '{{\"error\":{{\"code\":\"invalid_input\",\"reason\":\"agent_archive_invalid_request\",\"message\":\"invalid\"}}}}\\n'; exit 1; fi\n\
             exit 1\n",
            newest_schema.display(),
            send_schema.display()
        ),
    )
    .expect("write pre-s6c rpc");
    fs::set_permissions(&pre_s6c_rpc, fs::Permissions::from_mode(0o755)).expect("chmod");
    assert!(matches!(
        sibling_bins::probe_sibling_rpc(&pre_s6c_rpc, SEED_VERBS),
        sibling_bins::SiblingRpcProbe::Stale { reason, .. } if reason.contains("ClaimBoundaryMail --schema")
    ));

    // #9655: Case 3 — fake 21-verb `seed-rpc` that passes hook schemas/validation but fails `--seed boundary-mail-hook`.
    let claim_schema = tmp.path().join("claim.json");
    let confirm_schema = tmp.path().join("confirm.json");
    fs::write(
        &claim_schema,
        SEED_VERBS
            .iter()
            .find(|v| v.method == "ClaimBoundaryMail")
            .unwrap()
            .envelope_json(),
    )
    .expect("write claim schema");
    fs::write(
        &confirm_schema,
        SEED_VERBS
            .iter()
            .find(|v| v.method == "ConfirmBoundaryMail")
            .unwrap()
            .envelope_json(),
    )
    .expect("write confirm schema");
    let no_hook_rpc = tmp.path().join("no-seed-hook-rpc");
    fs::write(
        &no_hook_rpc,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"--seed\" ] && [ \"$2\" = \"agent\" ]; then printf '{catalog_methods}\\n'; exit 0; fi\n\
             if [ \"$1\" = \"--seed\" ] && [ \"$2\" = \"AgentCancelJob\" ] && [ \"$3\" = \"--schema\" ]; then cat '{}'; exit 0; fi\n\
             if [ \"$1\" = \"--seed\" ] && [ \"$2\" = \"AgentSendMessage\" ] && [ \"$3\" = \"--schema\" ]; then cat '{}'; exit 0; fi\n\
             if [ \"$1\" = \"--seed\" ] && [ \"$2\" = \"ClaimBoundaryMail\" ] && [ \"$3\" = \"--schema\" ]; then cat '{}'; exit 0; fi\n\
             if [ \"$1\" = \"--seed\" ] && [ \"$2\" = \"ConfirmBoundaryMail\" ] && [ \"$3\" = \"--schema\" ]; then cat '{}'; exit 0; fi\n\
             if [ \"$4\" = \"AgentSetIssueDependency\" ]; then printf '{{\"error\":{{\"code\":\"invalid_input\",\"reason\":\"agent_issue_invalid_request\"}}}}\\n'; exit 1; fi\n\
             if [ \"$4\" = \"AgentSendMessage\" ]; then printf '{{\"error\":{{\"code\":\"invalid_input\",\"reason\":\"agent_send_invalid_request\",\"message\":\"invalid\"}}}}\\n'; exit 1; fi\n\
             if [ \"$4\" = \"AgentArchiveChild\" ]; then printf '{{\"error\":{{\"code\":\"invalid_input\",\"reason\":\"agent_archive_invalid_request\",\"message\":\"invalid\"}}}}\\n'; exit 1; fi\n\
             if [ \"$4\" = \"ClaimBoundaryMail\" ] || [ \"$4\" = \"ConfirmBoundaryMail\" ]; then printf '{{\"error\":{{\"code\":\"invalid_input\",\"reason\":\"boundary_mail_invalid_request\",\"message\":\"invalid\"}}}}\\n'; exit 1; fi\n\
             exit 1\n",
            newest_schema.display(),
            send_schema.display(),
            claim_schema.display(),
            confirm_schema.display()
        ),
    )
    .expect("write no-hook rpc");
    fs::set_permissions(&no_hook_rpc, fs::Permissions::from_mode(0o755)).expect("chmod");
    assert!(matches!(
        sibling_bins::probe_sibling_rpc(&no_hook_rpc, SEED_VERBS),
        sibling_bins::SiblingRpcProbe::Stale { reason, .. } if reason.contains("--seed boundary-mail-hook")
    ));

    let seedd_bin = Path::new(env!("CARGO_BIN_EXE_seedd"));
    if let Some(mcp_bin) = sibling_bins::resolve_sibling_mcp_for_test(seedd_bin, &expected_mcp) {
        let mut child = Command::new(&mcp_bin)
            .arg("--seed")
            .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn seed-agent-mcp --seed");
        let mut stdin = child.stdin.take().expect("stdin");
        let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));
        let mut exchange = |req: Value| -> Value {
            writeln!(stdin, "{req}").expect("write mcp");
            stdin.flush().expect("flush mcp");
            let mut line = String::new();
            stdout.read_line(&mut line).expect("read mcp");
            serde_json::from_str(line.trim()).expect("parse mcp")
        };
        let list = exchange(json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}));
        let listed: Vec<&str> = list["result"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .map(|t| t["name"].as_str().expect("name"))
            .collect();
        assert_eq!(listed, expected_mcp);
        for (id, hook) in [(2, "ClaimBoundaryMail"), (3, "ConfirmBoundaryMail")] {
            let refused = exchange(json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": hook, "arguments": {} }
            }));
            assert_eq!(refused["result"]["isError"], true, "{hook}");
        }
        drop(stdin);
        assert!(child.wait().expect("wait mcp").success());
    }

    if let Some(rpc_bin) = sibling_bins::resolve_sibling_rpc_for_test(seedd_bin, SEED_VERBS) {
        let out = Command::new(&rpc_bin)
            .args([
                "--seed",
                "ConfirmBoundaryMail",
                "--params",
                r#"{"message_ids":[],"sentinel_secret_9655":true}"#,
                "--validate",
            ])
            .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1")
            .output()
            .expect("run seed-rpc validate");
        assert_eq!(out.status.code(), Some(1));
        let text = String::from_utf8(out.stdout).expect("utf8");
        assert!(!text.contains("sentinel_secret_9655"), "{text}");
        let parsed: Value = serde_json::from_str(&text).expect("json");
        assert_eq!(parsed["error"]["reason"], BOUNDARY_MAIL_INVALID_REQUEST);
    }
}

// #9655: End-to-end live-turn mid-turn delivery using real `seed-rpc --seed boundary-mail-hook`
// #9655: subprocesses for both operator `QueueOperatorMessage` mail and `AgentSendMessage` child
// #9655: mail, proving non-operator attribution (`sender_role: "agent"`, `queued_relay: true`,
// #9655: `sender_session_id`), deduplicated confirmation, and strictly monotonic `sequence`
// #9655: numbers across interleaved live streaming provider events.
#[cfg(target_os = "linux")]
#[test]
fn end_to_end_boundary_mail_hook_delivers_operator_and_agent_mail_mid_turn_with_monotonic_sequences()
 {
    let seedd_bin = Path::new(env!("CARGO_BIN_EXE_seedd"));
    let rpc_bin = sibling_bins::resolve_sibling_rpc_for_test(seedd_bin, SEED_VERBS);

    let root = disk_scratch();
    let repo = repository(&root.path().join("repo"));
    let (mut instance, view) = with_peer_cgroup(root.path(), "daemon");
    instance.install_provider(S6C_PROVIDER);
    run_unfenced(&instance, &view);

    let parent = launch_root_worker(&instance, &view, &repo, "parent root turn");

    // #9655: Queue two operator messages while `parent` is `Running`.
    set_peer_cgroup(&view, "0::/\n");
    let op1 = instance
        .client()
        .call(
            "QueueOperatorMessage",
            json!({
                "session_id": parent.session_id,
                "content": "Operator mid-turn instruction #1",
                "idempotency_key": "s6c-op-1",
            }),
        )
        .expect("QueueOperatorMessage op1");
    let op1_id: Uuid = op1["id"].as_str().unwrap().parse().unwrap();

    // #9655: Deliver `op1` mid-turn via the real `seed-rpc --seed boundary-mail-hook` binary when available.
    if let Some(ref rpc_bin) = rpc_bin {
        let hook_stdout = run_real_boundary_mail_hook(rpc_bin, &instance, &view, &parent);
        let parsed: Value = serde_json::from_str(hook_stdout.trim()).expect("hook output json");
        assert_eq!(parsed["hookSpecificOutput"]["hookEventName"], "PostToolUse");
        let ctx = parsed["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .expect("additionalContext");
        assert!(
            ctx.contains("[message from operator, delivered at a tool boundary]"),
            "{ctx}"
        );
        assert!(ctx.contains("Operator mid-turn instruction #1"), "{ctx}");
    } else {
        let claim = call_as_worker(&instance, &view, &parent, "ClaimBoundaryMail", Value::Null)
            .result
            .expect("ClaimBoundaryMail op1");
        assert_eq!(claim["messages"][0]["message_id"], op1_id.to_string());
        assert_eq!(claim["messages"][0]["sender_role"], "operator");
        assert_eq!(claim["messages"][0]["queued_relay"], false);
        assert!(claim["messages"][0].get("sender_session_id").is_none());
        let confirm = call_as_worker(
            &instance,
            &view,
            &parent,
            "ConfirmBoundaryMail",
            json!({ "message_ids": [op1_id] }),
        )
        .result
        .expect("ConfirmBoundaryMail op1");
        assert_eq!(confirm["confirmed"], 1);
    }

    // #9655: Confirm `op1` is already `delivered` while `parent` is STILL `Running`.
    let msgs = list_op_messages(&instance, &view, parent.session_id);
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0]["id"], op1_id.to_string());
    assert_eq!(msgs[0]["state"], "delivered");
    assert!(msgs[0]["delivered_at"].is_string());

    // #9655: Interleave a live streaming provider event right after mid-turn delivery.
    emit_live_stream_event(&instance, &view, &parent, 1);

    // #9655: Queue a second operator message in the SAME running turn and deliver it mid-turn too.
    set_peer_cgroup(&view, "0::/\n");
    let op2 = instance
        .client()
        .call(
            "QueueOperatorMessage",
            json!({
                "session_id": parent.session_id,
                "content": "Operator mid-turn instruction #2",
                "idempotency_key": "s6c-op-2",
            }),
        )
        .expect("QueueOperatorMessage op2");
    let op2_id: Uuid = op2["id"].as_str().unwrap().parse().unwrap();

    let claim2 = call_as_worker(&instance, &view, &parent, "ClaimBoundaryMail", json!({}))
        .result
        .expect("ClaimBoundaryMail op2");
    assert_eq!(claim2["messages"].as_array().unwrap().len(), 1);
    assert_eq!(claim2["messages"][0]["message_id"], op2_id.to_string());
    assert_eq!(claim2["messages"][0]["sender_role"], "operator");
    assert_eq!(claim2["messages"][0]["queued_relay"], false);
    assert!(claim2["messages"][0].get("sender_session_id").is_none());
    let confirm2 = call_as_worker(
        &instance,
        &view,
        &parent,
        "ConfirmBoundaryMail",
        json!({ "message_ids": [op2_id] }),
    )
    .result
    .expect("ConfirmBoundaryMail op2");
    assert_eq!(confirm2["confirmed"], 1);

    // #9655: Interleave a second live streaming provider event after `op2`.
    emit_live_stream_event(&instance, &view, &parent, 2);

    // #9655: Spawn a leaf child from `parent` and send TWO `AgentSendMessage` rows while child runs.
    let child_id: Uuid = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentSpawnChild",
        json!({ "query": "child worker turn", "idempotency_key": "s6c-spawn-child" }),
    )
    .result
    .expect("AgentSpawnChild")["session_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let child = wait_for_worker_turn(&instance, child_id, 1);

    let send1 = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentSendMessage",
        json!({
            "session_id": child.session_id,
            "message": "Parent agent mail #1",
            "idempotency_key": "s6c-agent-1",
        }),
    )
    .result
    .expect("AgentSendMessage 1");
    let agent1_id: Uuid = send1["message_id"].as_str().unwrap().parse().unwrap();

    let send2 = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentSendMessage",
        json!({
            "session_id": child.session_id,
            "message": "Parent agent mail #2",
            "idempotency_key": "s6c-agent-2",
        }),
    )
    .result
    .expect("AgentSendMessage 2");
    let agent2_id: Uuid = send2["message_id"].as_str().unwrap().parse().unwrap();

    // #9655: Direct claim on `child` verifies exact non-operator attribution on `AgentSendMessage` rows.
    let agent_claim1 = call_as_worker(&instance, &view, &child, "ClaimBoundaryMail", Value::Null)
        .result
        .expect("ClaimBoundaryMail agent1");
    assert_eq!(agent_claim1["messages"].as_array().unwrap().len(), 1);
    let m1 = &agent_claim1["messages"][0];
    assert_eq!(m1["message_id"], agent1_id.to_string());
    assert_eq!(m1["sender_role"], "agent");
    assert_eq!(m1["sender_session_id"], parent.session_id.to_string());
    assert_eq!(m1["queued_relay"], true);
    let m1_text = m1["text"].as_str().unwrap();
    assert!(m1_text.contains("source=\"agent-message\""), "{m1_text}");
    assert!(m1_text.contains("Parent agent mail #1"), "{m1_text}");

    // #9655: Before confirmation, `agent1_id` is in `effect_possible` and blocks claiming `agent2_id`.
    let child_msgs_pre = list_op_messages(&instance, &view, child.session_id);
    assert_eq!(
        child_msgs_pre
            .iter()
            .find(|m| m["id"] == agent1_id.to_string())
            .unwrap()["state"],
        "effect_possible"
    );
    let blocked_claim = call_as_worker(&instance, &view, &child, "ClaimBoundaryMail", Value::Null)
        .result
        .expect("blocked ClaimBoundaryMail");
    assert_eq!(blocked_claim["messages"], json!([]));

    // #9655: Confirm `agent1_id` with duplicate + unknown foreign ID (deduplicated & foreign ignored).
    let random_id = Uuid::new_v4();
    let agent_confirm1 = call_as_worker(
        &instance,
        &view,
        &child,
        "ConfirmBoundaryMail",
        json!({ "message_ids": [agent1_id, agent1_id, random_id] }),
    )
    .result
    .expect("ConfirmBoundaryMail agent1");
    assert_eq!(agent_confirm1["confirmed"], 1);
    assert_eq!(agent_confirm1["confirmed_ids"], json!([agent1_id]));
    assert_eq!(agent_confirm1["ignored_ids"], json!([random_id]));

    // #9655: Interleave a live streaming event on `child`, then deliver `agent2_id` via real hook binary.
    emit_live_stream_event(&instance, &view, &child, 1);

    if let Some(ref rpc_bin) = rpc_bin {
        let hook_stdout = run_real_boundary_mail_hook(rpc_bin, &instance, &view, &child);
        let parsed: Value = serde_json::from_str(hook_stdout.trim()).expect("child hook json");
        let ctx = parsed["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .expect("additionalContext");
        assert!(
            ctx.contains("[message from agent, delivered at a tool boundary]"),
            "agent mail must never render as operator: {ctx}"
        );
        assert!(
            !ctx.contains("[message from operator, delivered at a tool boundary]"),
            "{ctx}"
        );
        assert!(ctx.contains("Parent agent mail #2"), "{ctx}");
    } else {
        let agent_claim2 =
            call_as_worker(&instance, &view, &child, "ClaimBoundaryMail", Value::Null)
                .result
                .expect("ClaimBoundaryMail agent2");
        assert_eq!(
            agent_claim2["messages"][0]["message_id"],
            agent2_id.to_string()
        );
        assert_eq!(agent_claim2["messages"][0]["sender_role"], "agent");
        assert_eq!(agent_claim2["messages"][0]["queued_relay"], true);
        let c2 = call_as_worker(
            &instance,
            &view,
            &child,
            "ConfirmBoundaryMail",
            json!({ "message_ids": [agent2_id] }),
        )
        .result
        .expect("ConfirmBoundaryMail agent2");
        assert_eq!(c2["confirmed"], 1);
    }

    // #9655: Also verify `<rsid-daemon-message source="agent-message" from="<uuid>">` extracts
    // #9655: `sender_session_id` and renders `sender_role: "agent"`, `queued_relay: true`.
    let from_sender = Uuid::new_v4();
    let from_msg_id = Uuid::new_v4();
    {
        let db_path = instance.home.join(rsi_common::identity::DB_FILENAME);
        let store = Store::open_seed(&db_path).expect("open_seed");
        let now = rsid_store::store::canonical_timestamp(chrono::Utc::now());
        let env_content = format!(
            "<rsid-daemon-message source=\"agent-message\" from=\"{from_sender}\">\nEnvelope from-attr mail\n</rsid-daemon-message>"
        );
        store
            .conn
            .execute(
                "INSERT INTO operator_messages \
                 (id, session_id, idempotency_key, content, original_content, state, created_at, updated_at, original_session_id) \
                 VALUES (?1, ?2, 's6c-from-attr-1', ?3, ?3, 'queued', ?4, ?4, ?2)",
                params![
                    from_msg_id.to_string(),
                    child.session_id.to_string(),
                    &env_content,
                    &now,
                ],
            )
            .expect("insert from-attr agent mail");
    }
    let from_claim = call_as_worker(&instance, &view, &child, "ClaimBoundaryMail", Value::Null)
        .result
        .expect("ClaimBoundaryMail from-attr");
    assert_eq!(
        from_claim["messages"][0]["message_id"],
        from_msg_id.to_string()
    );
    assert_eq!(from_claim["messages"][0]["sender_role"], "agent");
    assert_eq!(
        from_claim["messages"][0]["sender_session_id"],
        from_sender.to_string()
    );
    assert_eq!(from_claim["messages"][0]["queued_relay"], true);
    let from_confirm = call_as_worker(
        &instance,
        &view,
        &child,
        "ConfirmBoundaryMail",
        json!({ "message_ids": [from_msg_id] }),
    )
    .result
    .expect("ConfirmBoundaryMail from-attr");
    assert_eq!(from_confirm["confirmed"], 1);

    emit_live_stream_event(&instance, &view, &child, 2);

    release_worker(&instance, &view, &child);
    release_worker(&instance, &view, &parent);

    // #9655: Verify strictly monotonic sequences and tool_boundary metadata on both sessions.
    set_peer_cgroup(&view, "0::/\n");
    let parent_events: Vec<ConversationEvent> = instance.client().read(
        "GetConversation",
        json!({ "session_id": parent.session_id }),
    );
    let parent_seqs: Vec<i32> = parent_events.iter().map(|e| e.sequence).collect();
    assert!(
        parent_seqs.windows(2).all(|w| w[0] < w[1]),
        "parent sequences must be strictly monotonic: {parent_seqs:?}"
    );
    let parent_boundary: Vec<&ConversationEvent> = parent_events
        .iter()
        .filter(|e| {
            e.metadata
                .as_deref()
                .and_then(|m| m.get("delivery"))
                .and_then(Value::as_str)
                == Some("tool_boundary")
        })
        .collect();
    assert_eq!(parent_boundary.len(), 2, "{parent_events:?}");
    for (ev, expected_id) in parent_boundary.iter().zip([op1_id, op2_id]) {
        assert_eq!(ev.event_type, EventType::Message);
        assert_eq!(ev.role, Some(Role::User));
        assert!(
            ev.is_operator_message(),
            "operator boundary mail must satisfy is_operator_message: {ev:?}"
        );
        assert!(
            !ev.is_daemon_notice(),
            "operator boundary mail must not be daemon notice: {ev:?}"
        );
        let meta = ev.metadata.as_deref().unwrap();
        assert_eq!(meta["source"], rsi_common::types::OPERATOR_EVENT_SOURCE);
        assert_eq!(meta["operator_message_id"], expected_id.to_string());
        assert_eq!(meta["delivery"], "tool_boundary");
    }
    // #9655: Verify the two boundary deliveries interleaved strictly around live stream event #1.
    let stream1_seq = parent_events
        .iter()
        .find(|e| e.content.contains("s6c-stream-event-1"))
        .unwrap()
        .sequence;
    let stream2_seq = parent_events
        .iter()
        .find(|e| e.content.contains("s6c-stream-event-2"))
        .unwrap()
        .sequence;
    assert!(parent_boundary[0].sequence < stream1_seq);
    assert!(stream1_seq < parent_boundary[1].sequence);
    assert!(parent_boundary[1].sequence < stream2_seq);

    let child_events: Vec<ConversationEvent> = instance
        .client()
        .read("GetConversation", json!({ "session_id": child.session_id }));
    let child_seqs: Vec<i32> = child_events.iter().map(|e| e.sequence).collect();
    assert!(
        child_seqs.windows(2).all(|w| w[0] < w[1]),
        "child sequences must be strictly monotonic: {child_seqs:?}"
    );
    let child_boundary: Vec<&ConversationEvent> = child_events
        .iter()
        .filter(|e| {
            e.metadata
                .as_deref()
                .and_then(|m| m.get("delivery"))
                .and_then(Value::as_str)
                == Some("tool_boundary")
        })
        .collect();
    assert_eq!(child_boundary.len(), 3, "{child_events:?}");
    let expected_child_mail = [
        (agent1_id, parent.session_id),
        (agent2_id, parent.session_id),
        (from_msg_id, from_sender),
    ];
    for (ev, (expected_msg_id, expected_sender)) in child_boundary.iter().zip(expected_child_mail) {
        // #9655: Persisted `AgentSendMessage` boundary events MUST preserve `is_daemon_notice()`
        // #9655: without any `[message from an unknown sender]` prefix so TUI never renders them as "You".
        assert!(
            ev.is_daemon_notice(),
            "AgentSendMessage boundary mail must satisfy is_daemon_notice(): {ev:?}"
        );
        assert!(
            !ev.is_operator_message(),
            "AgentSendMessage boundary mail must never be operator: {ev:?}"
        );
        assert!(
            !ev.content.contains("[message from an unknown sender]"),
            "intact agent-message envelope must not get unknown-sender prefix: {}",
            ev.content
        );
        let meta = ev.metadata.as_deref().unwrap();
        assert_eq!(
            meta["source"],
            rsi_common::daemon_message::AGENT_MESSAGE_SOURCE
        );
        assert_eq!(meta["operator_message_id"], expected_msg_id.to_string());
        assert_eq!(meta["sender_session_id"], expected_sender.to_string());
        assert_eq!(meta["delivery"], "tool_boundary");
    }

    assert!(instance.stop().success());
}

// #9655: Prove (a) an unconfirmed `ClaimBoundaryMail` settles to `uncertain` at turn settlement
// #9655: (never falsely `delivered` and never silently re-sent), and (b) a socket write/flush
// #9655: failure on `ClaimBoundaryMail` in `server.rs` immediately settles the claimed message
// #9655: to `uncertain` while the turn is still `Running`.
#[cfg(target_os = "linux")]
#[test]
fn unconfirmed_claim_and_broken_socket_write_settle_to_uncertain_never_delivered() {
    let root = disk_scratch();
    let repo = repository(&root.path().join("repo"));
    let (mut instance, view) = with_peer_cgroup(root.path(), "daemon");
    instance.install_provider(S6C_PROVIDER);
    run_unfenced(&instance, &view);

    // #9655: Part A — claimed without `ConfirmBoundaryMail` -> `uncertain` at turn end.
    let w1 = launch_root_worker(&instance, &view, &repo, "unconfirmed worker");
    set_peer_cgroup(&view, "0::/\n");
    let m1_id: Uuid = instance
        .client()
        .call(
            "QueueOperatorMessage",
            json!({
                "session_id": w1.session_id,
                "content": "Will remain unconfirmed",
                "idempotency_key": "s6c-unconf-1",
            }),
        )
        .expect("queue m1")["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let m2_id: Uuid = instance
        .client()
        .call(
            "QueueOperatorMessage",
            json!({
                "session_id": w1.session_id,
                "content": "Queued behind unconfirmed",
                "idempotency_key": "s6c-unconf-2",
            }),
        )
        .expect("queue m2")["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let claimed = call_as_worker(&instance, &view, &w1, "ClaimBoundaryMail", Value::Null)
        .result
        .expect("ClaimBoundaryMail m1");
    assert_eq!(claimed["messages"][0]["message_id"], m1_id.to_string());

    // #9655: Second claim while `m1` is unconfirmed returns empty without touching `m2`.
    let second = call_as_worker(&instance, &view, &w1, "ClaimBoundaryMail", Value::Null)
        .result
        .expect("second ClaimBoundaryMail");
    assert_eq!(second["messages"], json!([]));

    // #9655: End turn WITHOUT calling `ConfirmBoundaryMail` -> `m1` settles `uncertain`.
    release_worker(&instance, &view, &w1);
    let w1_msgs = list_op_messages(&instance, &view, w1.session_id);
    assert_eq!(
        w1_msgs
            .iter()
            .find(|m| m["id"] == m1_id.to_string())
            .unwrap()["state"],
        "uncertain"
    );
    assert_eq!(
        w1_msgs
            .iter()
            .find(|m| m["id"] == m2_id.to_string())
            .unwrap()["state"],
        "queued"
    );
    set_peer_cgroup(&view, "0::/\n");
    let w1_events: Vec<ConversationEvent> = instance
        .client()
        .read("GetConversation", json!({ "session_id": w1.session_id }));
    assert!(
        w1_events
            .iter()
            .all(|e| !e.content.contains("Will remain unconfirmed")),
        "unconfirmed boundary mail must never write a delivered transcript event"
    );

    // #9655: Part B — socket write failure on `ClaimBoundaryMail` immediately settles `uncertain`
    // #9655: mid-turn while the session is still `Running`.
    let w2 = launch_root_worker(&instance, &view, &repo, "broken-pipe worker");
    set_peer_cgroup(&view, "0::/\n");
    let drop_msg_id: Uuid = instance
        .client()
        .call(
            "QueueOperatorMessage",
            json!({
                "session_id": w2.session_id,
                "content": "Broken pipe boundary mail",
                "idempotency_key": "s6c-drop-1",
            }),
        )
        .expect("queue drop_msg")["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // #9655: Hold a SQLite IMMEDIATE write lock briefly from an external connection so `seedd`
    // #9655: reads our `ClaimBoundaryMail` request and waits on SQLite while we close the peer
    // #9655: socket; once released, `claim_boundary_mail` succeeds and `server.rs` hits EPIPE on write!
    let db_path = instance.home.join(rsi_common::identity::DB_FILENAME);
    let lock_store = Store::open_seed(&db_path).expect("open_seed for write lock");
    lock_store
        .conn
        .execute_batch("BEGIN IMMEDIATE;")
        .expect("acquire sqlite IMMEDIATE write lock");

    set_peer_cgroup(&view, &w2.cgroup);
    {
        let mut stream = UnixStream::connect(&instance.socket).expect("connect for broken pipe");
        let req = RpcRequest {
            jsonrpc: "2.0".into(),
            id: Some(json!(99)),
            method: "ClaimBoundaryMail".into(),
            params: Value::Null,
            session_token: Some(w2.token.as_str().into()),
            operator_key: None,
        };
        writeln!(stream, "{}", serde_json::to_string(&req).unwrap()).expect("write claim");
        stream.flush().expect("flush claim");
        // #9655: Give `seedd` a moment to read the frame and enter `claim_boundary_mail` before closing.
        std::thread::sleep(Duration::from_millis(150));
    }
    // #9655: Peer socket is now closed; release SQLite write lock so claim finishes and socket write fails.
    lock_store
        .conn
        .execute_batch("ROLLBACK;")
        .expect("release sqlite write lock");
    drop(lock_store);

    // #9655: While `w2` is STILL `Running`, `drop_msg_id` must settle to `uncertain` immediately!
    wait_for(
        "broken-pipe ClaimBoundaryMail settles uncertain mid-turn",
        || {
            let msgs = list_op_messages(&instance, &view, w2.session_id);
            let state = msgs
                .iter()
                .find(|m| m["id"] == drop_msg_id.to_string())?
                .get("state")?
                .as_str()?;
            (state == "uncertain").then_some(())
        },
    );

    // #9655: Verify `w2` is indeed still `Running` when `drop_msg_id` settled `uncertain`.
    set_peer_cgroup(&view, "0::/\n");
    let w2_session: Session = instance
        .client()
        .read("GetSession", json!({ "session_id": w2.session_id }));
    assert_eq!(w2_session.status, SessionStatus::Running);
    let w2_events: Vec<ConversationEvent> = instance
        .client()
        .read("GetConversation", json!({ "session_id": w2.session_id }));
    assert!(
        w2_events
            .iter()
            .all(|e| !e.content.contains("Broken pipe boundary mail")),
        "broken-pipe claim must never write a delivered transcript event"
    );

    release_worker(&instance, &view, &w2);

    // #9655: Part C — SQLite delivery error keeps the claim tracked in `BoundaryMailState`
    // #9655: (commit-before-remove) so turn-end settlement still marks it `uncertain` instead
    // #9655: of stranding `effect_possible` forever.
    let w3 = launch_root_worker(&instance, &view, &repo, "failed-delivery-retain worker");
    set_peer_cgroup(&view, "0::/\n");
    let fail_msg_id: Uuid = instance
        .client()
        .call(
            "QueueOperatorMessage",
            json!({
                "session_id": w3.session_id,
                "content": "INJECT_DELIVERY_FAIL commit-before-remove body",
                "idempotency_key": "s6c-fail-retain-1",
            }),
        )
        .expect("queue fail_msg")["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let claimed_fail = call_as_worker(&instance, &view, &w3, "ClaimBoundaryMail", Value::Null)
        .result
        .expect("ClaimBoundaryMail fail_msg");
    assert_eq!(
        claimed_fail["messages"][0]["message_id"],
        fail_msg_id.to_string()
    );

    {
        let store = Store::open_seed(&db_path).expect("open_seed for fault trigger");
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER s6c_fail_delivery \
                 BEFORE INSERT ON conversation_events \
                 WHEN NEW.content LIKE '%INJECT_DELIVERY_FAIL%' \
                 BEGIN \
                   SELECT RAISE(ABORT, 's6c_injected_delivery_failure'); \
                 END;",
            )
            .expect("create fault trigger");
    }

    let confirm_err = call_as_worker(
        &instance,
        &view,
        &w3,
        "ConfirmBoundaryMail",
        json!({ "message_ids": [fail_msg_id] }),
    )
    .error
    .expect("injected SQLite failure must propagate as RPC error");
    assert_eq!(confirm_err.code, INTERNAL_ERROR);
    assert_eq!(
        list_op_messages(&instance, &view, w3.session_id)[0]["state"],
        "effect_possible",
        "failed delivery tx must roll back cleanly"
    );

    {
        let store = Store::open_seed(&db_path).expect("open_seed to drop fault trigger");
        store
            .conn
            .execute_batch("DROP TRIGGER s6c_fail_delivery;")
            .expect("drop fault trigger");
    }

    // #9655: End `w3` without retrying `ConfirmBoundaryMail`: because `BoundaryMailState` did
    // #9655: not remove `fail_msg_id` on failed delivery, turn-end settlement marks it `uncertain`.
    release_worker(&instance, &view, &w3);
    assert_eq!(
        list_op_messages(&instance, &view, w3.session_id)[0]["state"],
        "uncertain",
        "retained claim must settle uncertain at turn end rather than stranding effect_possible"
    );
    set_peer_cgroup(&view, "0::/\n");
    let w3_events: Vec<ConversationEvent> = instance
        .client()
        .read("GetConversation", json!({ "session_id": w3.session_id }));
    assert!(
        w3_events
            .iter()
            .all(|e| !e.content.contains("INJECT_DELIVERY_FAIL")),
        "failed delivery must never persist a transcript event"
    );

    // #9655: Part D — `READ_DEADLINE` timeout while `claim_boundary_mail` waits on SQLite
    // #9655: triggers `ClaimReplyGuard` abandonment so the claim NEVER strands `effect_possible`.
    let w4 = launch_root_worker(&instance, &view, &repo, "timeout-abandon worker");
    set_peer_cgroup(&view, "0::/\n");
    let timeout_msg_id: Uuid = instance
        .client()
        .call(
            "QueueOperatorMessage",
            json!({
                "session_id": w4.session_id,
                "content": "Timeout abandon boundary mail",
                "idempotency_key": "s6c-timeout-1",
            }),
        )
        .expect("queue timeout_msg")["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let timeout_lock = Store::open_seed(&db_path).expect("open_seed for timeout lock");
    timeout_lock
        .conn
        .execute_batch("BEGIN IMMEDIATE;")
        .expect("acquire sqlite IMMEDIATE lock for READ_DEADLINE test");
    let timed_out_err = call_as_worker(&instance, &view, &w4, "ClaimBoundaryMail", Value::Null)
        .error
        .expect("ClaimBoundaryMail must hit READ_DEADLINE STORE_BUSY");
    assert_eq!(refusal_code(&timed_out_err), Some(STORE_BUSY));
    // #9655: Release lock right after `READ_DEADLINE` (well inside SQLite's 10s busy_timeout)
    // #9655: so the blocking claim task wakes, observes `handoff.abandoned == true`, and rolls back.
    timeout_lock
        .conn
        .execute_batch("ROLLBACK;")
        .expect("release sqlite lock");
    drop(timeout_lock);

    // #9655: Verify `timeout_msg_id` is NOT stranded `effect_possible` and can now be claimed & confirmed.
    let retry_claim = call_as_worker(&instance, &view, &w4, "ClaimBoundaryMail", Value::Null)
        .result
        .expect("post-timeout ClaimBoundaryMail");
    assert_eq!(
        retry_claim["messages"][0]["message_id"],
        timeout_msg_id.to_string()
    );
    let retry_confirm = call_as_worker(
        &instance,
        &view,
        &w4,
        "ConfirmBoundaryMail",
        json!({ "message_ids": [timeout_msg_id] }),
    )
    .result
    .expect("post-timeout ConfirmBoundaryMail");
    assert_eq!(retry_confirm["confirmed"], 1);
    release_worker(&instance, &view, &w4);

    assert!(instance.stop().success());
}

// #9655: Prove paused turns (`OperatorPause != None`) and turns with a pending question
// #9655: (`pending_question_json IS NOT NULL` / `WaitingApproval`) return `{"messages": []}`
// #9655: cleanly without claiming queued mail.
#[cfg(target_os = "linux")]
#[test]
fn pause_and_pending_question_hold_boundary_mail_without_claiming() {
    let root = disk_scratch();
    let repo = repository(&root.path().join("repo"));
    let (mut instance, view) = with_peer_cgroup(root.path(), "daemon");
    instance.install_provider(S6C_PROVIDER);
    run_unfenced(&instance, &view);

    // #9655: Part A — active `OperatorPause` holds boundary mail without claiming.
    let w_pause = launch_root_worker(&instance, &view, &repo, "pause hold worker");
    set_peer_cgroup(&view, "0::/\n");
    let m_pause_id: Uuid = instance
        .client()
        .call(
            "QueueOperatorMessage",
            json!({
                "session_id": w_pause.session_id,
                "content": "Wait until unpaused",
                "idempotency_key": "s6c-pause-1",
            }),
        )
        .expect("queue m_pause")["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let db_path = instance.home.join(rsi_common::identity::DB_FILENAME);
    let pause_key = format!("manager_operator_pause:{}", w_pause.session_id);
    {
        let store = Store::open_seed(&db_path).expect("open_seed");
        let now = rsid_store::store::canonical_timestamp(chrono::Utc::now());
        store
            .conn
            .execute(
                "INSERT INTO daemon_settings (key, value, updated_at) VALUES (?1, 'soft', ?2) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                params![&pause_key, &now],
            )
            .expect("set soft pause");
    }

    let held = call_as_worker(&instance, &view, &w_pause, "ClaimBoundaryMail", Value::Null)
        .result
        .expect("paused ClaimBoundaryMail");
    assert_eq!(held["messages"], json!([]));
    assert_eq!(
        list_op_messages(&instance, &view, w_pause.session_id)[0]["state"],
        "queued"
    );

    // #9655: Lift the pause and verify `ClaimBoundaryMail` now claims and confirms cleanly.
    {
        let store = Store::open_seed(&db_path).expect("open_seed");
        store
            .conn
            .execute(
                "DELETE FROM daemon_settings WHERE key = ?1",
                params![&pause_key],
            )
            .expect("clear pause");
    }
    let resumed_claim =
        call_as_worker(&instance, &view, &w_pause, "ClaimBoundaryMail", Value::Null)
            .result
            .expect("unpaused ClaimBoundaryMail");
    assert_eq!(
        resumed_claim["messages"][0]["message_id"],
        m_pause_id.to_string()
    );
    let confirmed = call_as_worker(
        &instance,
        &view,
        &w_pause,
        "ConfirmBoundaryMail",
        json!({ "message_ids": [m_pause_id] }),
    )
    .result
    .expect("confirm unpaused");
    assert_eq!(confirmed["confirmed"], 1);
    release_worker(&instance, &view, &w_pause);

    // #9655: Part B — `pending_question_json IS NOT NULL` mid-turn (and settled `WaitingApproval`)
    // #9655: holds boundary mail cleanly without claiming. `GetSession` masks `pending_question`
    // #9655: while `Running`, so poll `sessions.pending_question_json` directly in SQLite.
    let w_q = launch_root_worker(&instance, &view, &repo, "HOLD_ASK_QUESTION");
    wait_for("pending_question_json published mid-turn in SQLite", || {
        let store = Store::open_seed(&db_path).ok()?;
        let row: (String, Option<String>) = store
            .conn
            .query_row(
                "SELECT status, pending_question_json FROM sessions WHERE id = ?1",
                params![w_q.session_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .ok()?;
        (row.0 == "Running" && row.1.is_some()).then_some(())
    });
    set_peer_cgroup(&view, "0::/\n");
    let _m_q = instance
        .client()
        .call(
            "QueueOperatorMessage",
            json!({
                "session_id": w_q.session_id,
                "content": "Must wait while question pending",
                "idempotency_key": "s6c-q-1",
            }),
        )
        .expect("queue m_q");

    let held_q = call_as_worker(&instance, &view, &w_q, "ClaimBoundaryMail", Value::Null)
        .result
        .expect("pending-question ClaimBoundaryMail");
    assert_eq!(held_q["messages"], json!([]));
    assert_eq!(
        list_op_messages(&instance, &view, w_q.session_id)[0]["state"],
        "queued"
    );

    // #9655: Release `w_q` so it settles into `WaitingApproval`; token is revoked and mail stays queued.
    fs::write(
        instance
            .bin
            .join(format!("release-{}-{}", w_q.session_id, w_q.turn)),
        "go\n",
    )
    .expect("release w_q");
    wait_for_status(
        &instance,
        &view,
        w_q.session_id,
        SessionStatus::WaitingApproval,
    );
    assert_eq!(
        list_op_messages(&instance, &view, w_q.session_id)[0]["state"],
        "queued"
    );
    let post_wait_err = call_as_worker(&instance, &view, &w_q, "ClaimBoundaryMail", Value::Null)
        .error
        .expect("revoked token refused after WaitingApproval");
    assert_eq!(post_wait_err.code, INVALID_REQUEST);
    assert_eq!(
        refusal_code(&post_wait_err),
        Some("agent_verb_unknown_session_token")
    );

    assert!(instance.stop().success());
}

// #9655: Prove R2 self-only authority, cross-session confirm isolation, scope-mismatch /
// #9655: unrestricted / operator / revoked-token refusals, bearer redaction on outbound
// #9655: `BoundaryMail.text` and error surfaces, and strict hook-only catalog exclusion on live `seedd`.
#[cfg(target_os = "linux")]
#[test]
fn authority_isolation_redaction_and_param_refusals() {
    let root = disk_scratch();
    let repo = repository(&root.path().join("repo"));
    let (mut instance, view) = with_peer_cgroup(root.path(), "daemon");
    instance.install_provider(S6C_PROVIDER);
    run_unfenced(&instance, &view);

    let w_a = launch_root_worker(&instance, &view, &repo, "worker A");
    let w_b = launch_root_worker(&instance, &view, &repo, "worker B");

    // #9655: Queue an operator message on `w_a` containing `w_b`'s live 64-hex bearer token.
    set_peer_cgroup(&view, "0::/\n");
    let m_a_id: Uuid = instance
        .client()
        .call(
            "QueueOperatorMessage",
            json!({
                "session_id": w_a.session_id,
                "content": format!("Check secret token {}", w_b.token),
                "idempotency_key": "s6c-redact-a",
            }),
        )
        .expect("queue m_a")["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // #9655: Operator callers cannot invoke hook-only boundary mail verbs (`METHOD_NOT_FOUND`).
    for hook in ["ClaimBoundaryMail", "ConfirmBoundaryMail"] {
        set_peer_cgroup(&view, "0::/\n");
        let err = instance
            .client()
            .call(hook, json!({}))
            .expect_err("operator cannot call hook verb");
        assert_eq!(err.code, METHOD_NOT_FOUND, "{hook}");
    }

    // #9655: Tokened call from unrestricted peer or mismatched worker unit is refused.
    set_peer_cgroup(&view, "0::/\n");
    let unr = exchange_with_token(
        &instance.socket,
        "ClaimBoundaryMail",
        Value::Null,
        Some(&w_a.token),
    )
    .error
    .expect("unrestricted tokened ClaimBoundaryMail refused");
    assert_eq!(refusal_code(&unr), Some("tokened_unrestricted_refused"));

    set_peer_cgroup(&view, &w_b.cgroup);
    let mismatch = exchange_with_token(
        &instance.socket,
        "ClaimBoundaryMail",
        Value::Null,
        Some(&w_a.token),
    )
    .error
    .expect("scope mismatch ClaimBoundaryMail refused");
    assert_eq!(
        refusal_code(&mismatch),
        Some("session_token_scope_mismatch")
    );

    // #9655: `w_a` claims `m_a` — verify outbound `BoundaryMail.text` exhaustively redacts `w_b.token`.
    let claimed_a = call_as_worker(&instance, &view, &w_a, "ClaimBoundaryMail", Value::Null)
        .result
        .expect("w_a ClaimBoundaryMail");
    let text = claimed_a["messages"][0]["text"].as_str().unwrap();
    assert!(text.contains("[REDACTED]"), "{text}");
    assert!(!text.contains(&w_b.token), "live bearer leaked: {text}");

    // #9655: `w_b` cannot confirm `w_a`'s claimed `m_a_id` (ignored cleanly, stays `effect_possible`).
    let cross_confirm = call_as_worker(
        &instance,
        &view,
        &w_b,
        "ConfirmBoundaryMail",
        json!({ "message_ids": [m_a_id] }),
    )
    .result
    .expect("cross-session ConfirmBoundaryMail");
    assert_eq!(cross_confirm["confirmed"], 0);
    assert_eq!(cross_confirm["ignored_ids"], json!([m_a_id]));
    assert_eq!(
        list_op_messages(&instance, &view, w_a.session_id)[0]["state"],
        "effect_possible"
    );

    // #9655: Strict param validation refuses unknown fields, arrays, >16 IDs, and NUL bytes
    // #9655: WITHOUT echoing any live bearer token in error messages or data.
    let over_16: Vec<Uuid> = (0..17).map(|_| Uuid::new_v4()).collect();
    for (method, bad_params) in [
        ("ClaimBoundaryMail", json!({ "session_id": w_b.session_id })),
        ("ClaimBoundaryMail", json!({ w_b.token.clone(): true })),
        ("ClaimBoundaryMail", json!([1])),
        ("ConfirmBoundaryMail", json!([m_a_id])),
        ("ConfirmBoundaryMail", json!({ "message_ids": over_16 })),
        (
            "ConfirmBoundaryMail",
            json!({ "message_ids": [], "provider_session_id": format!("{}\0x", w_b.token) }),
        ),
        (
            "ConfirmBoundaryMail",
            json!({ "message_ids": [], w_b.token.clone(): true }),
        ),
    ] {
        let err = call_as_worker(&instance, &view, &w_a, method, bad_params)
            .error
            .unwrap_or_else(|| panic!("{method} bad params must be refused"));
        assert_eq!(err.code, INVALID_PARAMS, "{method}: {}", err.message);
        assert_eq!(refusal_code(&err), Some(BOUNDARY_MAIL_INVALID_REQUEST));
        let err_json = serde_json::to_string(&err).unwrap();
        assert!(
            !err_json.contains(&w_b.token),
            "error surface must never leak bearer: {err_json}"
        );
    }

    // #9655: Live `AgentGetAuthorityCatalog` excludes both hook verbs from summary and verb lookup.
    let catalog = call_as_worker(
        &instance,
        &view,
        &w_a,
        "AgentGetAuthorityCatalog",
        json!({}),
    )
    .result
    .expect("AgentGetAuthorityCatalog");
    let listed: Vec<&str> = catalog["controls"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["method"].as_str().unwrap())
        .collect();
    assert_eq!(listed.len(), 26);
    assert!(!listed.contains(&"ClaimBoundaryMail"));
    assert!(!listed.contains(&"ConfirmBoundaryMail"));
    for hook in ["ClaimBoundaryMail", "ConfirmBoundaryMail"] {
        let err = call_as_worker(
            &instance,
            &view,
            &w_a,
            "AgentGetAuthorityCatalog",
            json!({ "verb": hook }),
        )
        .error
        .expect("hook verb hidden in catalog lookup");
        assert_eq!(refusal_code(&err), Some(AUTHORITY_CATALOG_UNKNOWN_VERB));
    }

    // #9655: Confirm `m_a_id` as `w_a`, release both workers, then verify revoked token refusal.
    let ok_confirm = call_as_worker(
        &instance,
        &view,
        &w_a,
        "ConfirmBoundaryMail",
        json!({ "message_ids": [m_a_id] }),
    )
    .result
    .expect("w_a confirm m_a");
    assert_eq!(ok_confirm["confirmed"], 1);

    release_worker(&instance, &view, &w_a);
    release_worker(&instance, &view, &w_b);

    for (method, params) in [
        ("ClaimBoundaryMail", Value::Null),
        ("ConfirmBoundaryMail", json!({ "message_ids": [] })),
    ] {
        let err = call_as_worker(&instance, &view, &w_a, method, params)
            .error
            .expect("revoked token refused");
        assert_eq!(err.code, INVALID_REQUEST);
        assert_eq!(refusal_code(&err), Some("agent_verb_unknown_session_token"));
    }

    assert!(instance.stop().success());
}

// #9655: Prove `ConfirmBoundaryMail` and its `IMMEDIATE` SQLite delivery transaction re-verify
// #9655: live invocation, `OperatorPause::None`, and `pending_question_json IS NULL`:
// #9655: (a) setting `OperatorPause` after claim and before confirm refuses delivery, transitions
// #9655: the claimed row to `uncertain`, writes zero `conversation_events` row, and never touches
// #9655: a foreign session's claimed row; and
// #9655: (b) publishing `AskUserQuestion` (`pending_question_json`) after claim and before confirm
// #9655: refuses delivery, transitions the claimed row to `uncertain`, inserts zero `Role::User`
// #9655: transcript row, and preserves `SessionStatus::WaitingApproval` cleanly at turn settlement.
#[cfg(target_os = "linux")]
#[test]
fn confirm_boundary_mail_rechecks_pause_and_pending_question_without_suppressing_waiting_approval()
{
    let root = disk_scratch();
    let repo = repository(&root.path().join("repo"));
    let (mut instance, view) = with_peer_cgroup(root.path(), "daemon");
    instance.install_provider(S6C_PROVIDER);
    run_unfenced(&instance, &view);
    let db_path = instance.home.join(rsi_common::identity::DB_FILENAME);

    // #9655: Part A — `OperatorPause` set AFTER claim and BEFORE confirm.
    let w_pause = launch_root_worker(&instance, &view, &repo, "confirm pause recheck");
    let w_other = launch_root_worker(&instance, &view, &repo, "foreign session isolation");
    set_peer_cgroup(&view, "0::/\n");
    let pause_msg_id: Uuid = instance
        .client()
        .call(
            "QueueOperatorMessage",
            json!({
                "session_id": w_pause.session_id,
                "content": "Claimed before operator pause",
                "idempotency_key": "s6c-confirm-pause-1",
            }),
        )
        .expect("queue pause_msg")["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let other_msg_id: Uuid = instance
        .client()
        .call(
            "QueueOperatorMessage",
            json!({
                "session_id": w_other.session_id,
                "content": "Foreign claimed message",
                "idempotency_key": "s6c-confirm-other-1",
            }),
        )
        .expect("queue other_msg")["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let claim_pause = call_as_worker(&instance, &view, &w_pause, "ClaimBoundaryMail", Value::Null)
        .result
        .expect("ClaimBoundaryMail w_pause");
    assert_eq!(
        claim_pause["messages"][0]["message_id"],
        pause_msg_id.to_string()
    );
    let claim_other = call_as_worker(&instance, &view, &w_other, "ClaimBoundaryMail", Value::Null)
        .result
        .expect("ClaimBoundaryMail w_other");
    assert_eq!(
        claim_other["messages"][0]["message_id"],
        other_msg_id.to_string()
    );

    // #9655: Set soft `OperatorPause` on `w_pause` AFTER claim and BEFORE confirm.
    let pause_key = format!("manager_operator_pause:{}", w_pause.session_id);
    {
        let store = Store::open_seed(&db_path).expect("open_seed for pause");
        let now = rsid_store::store::canonical_timestamp(chrono::Utc::now());
        store
            .conn
            .execute(
                "INSERT INTO daemon_settings (key, value, updated_at) VALUES (?1, 'soft', ?2) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                params![&pause_key, &now],
            )
            .expect("set soft pause");
    }

    let paused_confirm = call_as_worker(
        &instance,
        &view,
        &w_pause,
        "ConfirmBoundaryMail",
        json!({ "message_ids": [pause_msg_id, other_msg_id] }),
    )
    .result
    .expect("ConfirmBoundaryMail while paused");
    assert_eq!(paused_confirm["confirmed"], 0);
    assert_eq!(paused_confirm["confirmed_ids"], json!([]));
    assert_eq!(
        paused_confirm["ignored_ids"],
        json!([pause_msg_id, other_msg_id])
    );

    // #9655: `pause_msg_id` settled `uncertain` with zero transcript event; foreign `other_msg_id` untouched.
    assert_eq!(
        list_op_messages(&instance, &view, w_pause.session_id)[0]["state"],
        "uncertain"
    );
    assert_eq!(
        list_op_messages(&instance, &view, w_other.session_id)[0]["state"],
        "effect_possible",
        "paused confirm on w_pause must never touch foreign session's claimed row"
    );
    set_peer_cgroup(&view, "0::/\n");
    let pause_events: Vec<ConversationEvent> = instance.client().read(
        "GetConversation",
        json!({ "session_id": w_pause.session_id }),
    );
    assert!(
        pause_events
            .iter()
            .all(|e| !e.content.contains("Claimed before operator pause")),
        "paused ConfirmBoundaryMail must never write a conversation_events row"
    );

    // #9655: `w_other` can still confirm its own message cleanly.
    let other_confirm = call_as_worker(
        &instance,
        &view,
        &w_other,
        "ConfirmBoundaryMail",
        json!({ "message_ids": [other_msg_id] }),
    )
    .result
    .expect("w_other confirm");
    assert_eq!(other_confirm["confirmed"], 1);
    release_worker(&instance, &view, &w_other);
    release_worker(&instance, &view, &w_pause);

    // #9655: Part B — `AskUserQuestion` publishes `pending_question_json` AFTER claim and BEFORE confirm.
    let w_q = launch_root_worker(&instance, &view, &repo, "confirm pending question recheck");
    set_peer_cgroup(&view, "0::/\n");
    let q_msg_id: Uuid = instance
        .client()
        .call(
            "QueueOperatorMessage",
            json!({
                "session_id": w_q.session_id,
                "content": "Claimed before AskUserQuestion published",
                "idempotency_key": "s6c-confirm-question-1",
            }),
        )
        .expect("queue q_msg")["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let claim_q = call_as_worker(&instance, &view, &w_q, "ClaimBoundaryMail", Value::Null)
        .result
        .expect("ClaimBoundaryMail before question");
    assert_eq!(claim_q["messages"][0]["message_id"], q_msg_id.to_string());

    // #9655: Now emit `AskUserQuestion` mid-turn and wait for `pending_question_json` in SQLite.
    fs::write(
        instance
            .bin
            .join(format!("ask-{}-{}", w_q.session_id, w_q.turn)),
        "go\n",
    )
    .expect("trigger mid-turn AskUserQuestion");
    wait_for("mid-turn pending_question_json published in SQLite", || {
        let store = Store::open_seed(&db_path).ok()?;
        let row: (String, Option<String>) = store
            .conn
            .query_row(
                "SELECT status, pending_question_json FROM sessions WHERE id = ?1",
                params![w_q.session_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .ok()?;
        (row.0 == "Running" && row.1.is_some()).then_some(())
    });

    // #9655: Attempt `ConfirmBoundaryMail` while `pending_question_json IS NOT NULL`.
    let q_confirm = call_as_worker(
        &instance,
        &view,
        &w_q,
        "ConfirmBoundaryMail",
        json!({ "message_ids": [q_msg_id] }),
    )
    .result
    .expect("ConfirmBoundaryMail while question pending");
    assert_eq!(q_confirm["confirmed"], 0);
    assert_eq!(q_confirm["confirmed_ids"], json!([]));
    assert_eq!(q_confirm["ignored_ids"], json!([q_msg_id]));
    assert_eq!(
        list_op_messages(&instance, &view, w_q.session_id)[0]["state"],
        "uncertain"
    );

    // #9655: Release `w_q`: `WaitingApproval` MUST be preserved (no late `Role::User` event invalidated it!).
    fs::write(
        instance
            .bin
            .join(format!("release-{}-{}", w_q.session_id, w_q.turn)),
        "go\n",
    )
    .expect("release w_q");
    wait_for_status(
        &instance,
        &view,
        w_q.session_id,
        SessionStatus::WaitingApproval,
    );
    set_peer_cgroup(&view, "0::/\n");
    let settled_q: Session = instance
        .client()
        .read("GetSession", json!({ "session_id": w_q.session_id }));
    assert_eq!(settled_q.status, SessionStatus::WaitingApproval);
    assert!(
        settled_q.pending_question.is_some(),
        "pending_question must remain intact and answerable"
    );
    let q_events: Vec<ConversationEvent> = instance
        .client()
        .read("GetConversation", json!({ "session_id": w_q.session_id }));
    assert!(
        q_events.iter().all(|e| !e
            .content
            .contains("Claimed before AskUserQuestion published")),
        "ConfirmBoundaryMail during pending question must not insert any Role::User event"
    );

    assert!(instance.stop().success());
}

// #9655: Prove persisted boundary mail (`conversation_events` AND `operator_messages`) runs
// #9655: `redact_session_tokens_exhaustive`, catching a live 64-hex session bearer embedded
// #9655: inside a 96-character lowercase hex run (> 80-char bounded scan limit in `events.rs`).
#[cfg(target_os = "linux")]
#[test]
fn persisted_boundary_mail_exhaustively_redacts_bearers_inside_long_hex_runs() {
    let root = disk_scratch();
    let repo = repository(&root.path().join("repo"));
    let (mut instance, view) = with_peer_cgroup(root.path(), "daemon");
    instance.install_provider(S6C_PROVIDER);
    run_unfenced(&instance, &view);

    let w_a = launch_root_worker(&instance, &view, &repo, "long hex redaction receiver");
    let w_b = launch_root_worker(&instance, &view, &repo, "long hex bearer holder");

    // #9655: 16 + 64 + 16 = 96 lowercase hex chars (strictly > 80-char bounded scan window).
    let long_hex_payload = format!("diag aaaaaaaaaaaaaaaa{}bbbbbbbbbbbbbbbb tail", w_b.token);
    set_peer_cgroup(&view, "0::/\n");
    let msg_id: Uuid = instance
        .client()
        .call(
            "QueueOperatorMessage",
            json!({
                "session_id": w_a.session_id,
                "content": long_hex_payload,
                "idempotency_key": "s6c-long-hex-redact-1",
            }),
        )
        .expect("QueueOperatorMessage long hex")["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let claimed = call_as_worker(&instance, &view, &w_a, "ClaimBoundaryMail", Value::Null)
        .result
        .expect("ClaimBoundaryMail long hex");
    let wire_text = claimed["messages"][0]["text"].as_str().unwrap();
    assert!(wire_text.contains(SESSION_TOKEN_MARKER), "{wire_text}");
    assert!(
        !wire_text.contains(&w_b.token),
        "wire BoundaryMail.text leaked bearer inside 96-char hex run: {wire_text}"
    );

    let confirmed = call_as_worker(
        &instance,
        &view,
        &w_a,
        "ConfirmBoundaryMail",
        json!({ "message_ids": [msg_id] }),
    )
    .result
    .expect("ConfirmBoundaryMail long hex");
    assert_eq!(confirmed["confirmed"], 1);

    release_worker(&instance, &view, &w_a);
    release_worker(&instance, &view, &w_b);

    // #9655: Inspect `seed.db` directly: BOTH `conversation_events` AND `operator_messages`
    // #9655: must carry `SESSION_TOKEN_MARKER` (`[REDACTED]`) and ZERO raw 64-hex bearer.
    let db_path = instance.home.join(rsi_common::identity::DB_FILENAME);
    let store = Store::open_seed(&db_path).expect("open_seed for persistence audit");
    let (ev_content, ev_metadata): (String, Option<String>) = store
        .conn
        .query_row(
            "SELECT content, metadata FROM conversation_events \
             WHERE session_id = ?1 AND metadata LIKE '%\"delivery\":\"tool_boundary\"%'",
            params![w_a.session_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("persisted tool_boundary conversation_event");
    assert!(
        ev_content.contains(SESSION_TOKEN_MARKER),
        "persisted conversation_events.content must contain redaction marker: {ev_content}"
    );
    assert!(
        !ev_content.contains(&w_b.token),
        "persisted conversation_events.content leaked bearer inside 96-char hex run: {ev_content}"
    );
    if let Some(meta) = ev_metadata {
        assert!(
            !meta.contains(&w_b.token),
            "persisted conversation_events.metadata leaked bearer: {meta}"
        );
    }

    let (op_content, op_original): (String, String) = store
        .conn
        .query_row(
            "SELECT content, original_content FROM operator_messages WHERE id = ?1",
            params![msg_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("persisted operator_messages row");
    assert!(op_content.contains(SESSION_TOKEN_MARKER), "{op_content}");
    assert!(!op_content.contains(&w_b.token), "{op_content}");
    assert!(op_original.contains(SESSION_TOKEN_MARKER), "{op_original}");
    assert!(!op_original.contains(&w_b.token), "{op_original}");

    assert!(instance.stop().success());
}

// #9655: Prove two-phase `WritingReply` -> `Confirmable` claim ownership: while `server.rs`
// #9655: is blocked flushing a `ClaimBoundaryMail` reply to the peer Unix socket, a concurrent
// #9655: same-invocation `ConfirmBoundaryMail` guessing/knowing `message_id` MUST NOT mark it
// #9655: `delivered` (`confirmed: 0`, stays `effect_possible`), and dropping the stalled socket
// #9655: immediately settles the unflushed claim to `uncertain` while the turn is still `Running`.
#[cfg(target_os = "linux")]
#[test]
fn writing_reply_claim_cannot_be_confirmed_before_flush_and_failed_flush_settles_uncertain() {
    let root = disk_scratch();
    let repo = repository(&root.path().join("repo"));
    let (mut instance, view) = with_peer_cgroup(root.path(), "daemon");
    instance.install_provider(S6C_PROVIDER);
    run_unfenced(&instance, &view);

    let w = launch_root_worker(&instance, &view, &repo, "writing-reply ownership worker");

    // #9655: Measure exact kernel AF_UNIX stream buffer capacity using the same `(json, "\n")`
    // #9655: two-write pattern `server.rs` uses, leaving ~24 KiB free (< 60 KiB claim reply).
    let sample_filler = call_as_worker(&instance, &view, &w, "AgentGetAuthorityCatalog", json!({}));
    let sample_bytes = serde_json::to_vec(&sample_filler).expect("serialize filler sample");
    let (mut probe_tx, _probe_rx) = UnixStream::pair().expect("probe unix stream pair");
    probe_tx
        .set_nonblocking(true)
        .expect("set probe nonblocking");
    let mut max_fillers = 0_usize;
    loop {
        match probe_tx.write(&sample_bytes) {
            Ok(n) if n == sample_bytes.len() => {
                if probe_tx.write(b"\n").is_ok_and(|k| k == 1) {
                    max_fillers += 1;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    let reserve_fillers = (24_000 / sample_bytes.len().max(1)).max(1);
    let filler_count = max_fillers.saturating_sub(reserve_fillers);
    assert!(
        filler_count > 0 && reserve_fillers * sample_bytes.len() < 55_000,
        "unexpected socket buffer probe: max_fillers={max_fillers}, sample_len={}",
        sample_bytes.len()
    );

    // #9655: Queue a 60 KiB operator message so its `ClaimBoundaryMail` reply overflows the
    // #9655: remaining ~24 KiB socket buffer and blocks inside `server.rs`'s `writer.write_all`.
    let big_body = format!("S6C_WRITING_REPLY_MARKER {}", "X".repeat(60_000));
    set_peer_cgroup(&view, "0::/\n");
    let big_msg_id: Uuid = instance
        .client()
        .call(
            "QueueOperatorMessage",
            json!({
                "session_id": w.session_id,
                "content": big_body,
                "idempotency_key": "s6c-writing-reply-1",
            }),
        )
        .expect("queue big_msg")["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    set_peer_cgroup(&view, &w.cgroup);
    let mut stalled_stream = UnixStream::connect(&instance.socket).expect("connect stalled stream");
    for idx in 0..filler_count {
        let filler_req = RpcRequest {
            jsonrpc: "2.0".into(),
            id: Some(json!(idx + 1)),
            method: "AgentGetAuthorityCatalog".into(),
            params: json!({}),
            session_token: Some(w.token.as_str().into()),
            operator_key: None,
        };
        writeln!(
            stalled_stream,
            "{}",
            serde_json::to_string(&filler_req).unwrap()
        )
        .expect("write filler request");
    }
    let claim_req = RpcRequest {
        jsonrpc: "2.0".into(),
        id: Some(json!(9999)),
        method: "ClaimBoundaryMail".into(),
        params: Value::Null,
        session_token: Some(w.token.as_str().into()),
        operator_key: None,
    };
    writeln!(
        stalled_stream,
        "{}",
        serde_json::to_string(&claim_req).unwrap()
    )
    .expect("write stalled ClaimBoundaryMail");
    stalled_stream.flush().expect("flush pipelined requests");

    // #9655: Wait until `claim_boundary_mail` commits `effect_possible` and enters `WritingReply`
    // #9655: while `server.rs` stays blocked in `writer.write_all` before `mark_flushed()`.
    wait_for(
        "big_msg_id committed effect_possible in WritingReply",
        || {
            let msgs = list_op_messages(&instance, &view, w.session_id);
            let state = msgs
                .iter()
                .find(|m| m["id"] == big_msg_id.to_string())?
                .get("state")?
                .as_str()?;
            (state == "effect_possible").then_some(())
        },
    );

    // #9655: Concurrent same-invocation `ConfirmBoundaryMail` while `big_msg_id` is still in
    // #9655: `WritingReply` MUST refuse/skip it without marking `delivered` or writing events.
    for _ in 0..2 {
        let raced_confirm = call_as_worker(
            &instance,
            &view,
            &w,
            "ConfirmBoundaryMail",
            json!({ "message_ids": [big_msg_id] }),
        )
        .result
        .expect("raced ConfirmBoundaryMail during WritingReply");
        assert_eq!(raced_confirm["confirmed"], 0);
        assert_eq!(raced_confirm["confirmed_ids"], json!([]));
        assert_eq!(raced_confirm["ignored_ids"], json!([big_msg_id]));
    }
    assert_eq!(
        list_op_messages(&instance, &view, w.session_id)[0]["state"],
        "effect_possible",
        "WritingReply entry must remain effect_possible and never become delivered"
    );

    // #9655: Close the stalled socket without draining -> blocked `writer.write_all` fails ->
    // #9655: `ClaimReplyGuard::abort_and_settle` immediately settles `big_msg_id` to `uncertain`.
    drop(stalled_stream);
    wait_for("failed reply flush settles big_msg_id to uncertain", || {
        let msgs = list_op_messages(&instance, &view, w.session_id);
        let state = msgs
            .iter()
            .find(|m| m["id"] == big_msg_id.to_string())?
            .get("state")?
            .as_str()?;
        (state == "uncertain").then_some(())
    });

    set_peer_cgroup(&view, "0::/\n");
    let w_session: Session = instance
        .client()
        .read("GetSession", json!({ "session_id": w.session_id }));
    assert_eq!(w_session.status, SessionStatus::Running);
    let w_events: Vec<ConversationEvent> = instance
        .client()
        .read("GetConversation", json!({ "session_id": w.session_id }));
    assert!(
        w_events
            .iter()
            .all(|e| !e.content.contains("S6C_WRITING_REPLY_MARKER")),
        "unflushed WritingReply claim must never write a delivered transcript event"
    );

    release_worker(&instance, &view, &w);
    assert!(instance.stop().success());
}

// #9655: Prove fault-injected turn-end SQLite settlement failure moves the unsettled message ID
// #9655: into `daemon.deferred_uncertain_mail`, survives `TurnSlot` release, and recovers the
// #9655: row to `uncertain` via BOTH `dispatch_operator_messages_once` AND `claim_boundary_mail`
// #9655: without restarting `seedd`.
#[cfg(target_os = "linux")]
#[test]
fn deferred_uncertain_mail_survives_turn_slot_release_and_recovers_without_restart() {
    let root = disk_scratch();
    let repo = repository(&root.path().join("repo"));
    let (mut instance, view) = with_peer_cgroup(root.path(), "daemon");
    instance.install_provider(S6C_PROVIDER);
    run_unfenced(&instance, &view);
    let db_path = instance.home.join(rsi_common::identity::DB_FILENAME);

    // #9655: Part A — recovery via `dispatch_operator_messages_once` after `TurnSlot` release.
    let w1 = launch_root_worker(&instance, &view, &repo, "deferred uncertain dispatcher");
    set_peer_cgroup(&view, "0::/\n");
    let m1_id: Uuid = instance
        .client()
        .call(
            "QueueOperatorMessage",
            json!({
                "session_id": w1.session_id,
                "content": "Deferred uncertain recovery via dispatcher",
                "idempotency_key": "s6c-defer-1",
            }),
        )
        .expect("queue m1")["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let c1 = call_as_worker(&instance, &view, &w1, "ClaimBoundaryMail", Value::Null)
        .result
        .expect("ClaimBoundaryMail m1");
    assert_eq!(c1["messages"][0]["message_id"], m1_id.to_string());

    {
        let store = Store::open_seed(&db_path).expect("open_seed for defer trigger 1");
        store
            .conn
            .execute_batch(&format!(
                "CREATE TRIGGER s6c_block_uncertain_1 \
                 BEFORE UPDATE ON operator_messages \
                 WHEN NEW.id = '{m1_id}' AND NEW.state = 'uncertain' \
                 BEGIN \
                   SELECT RAISE(ABORT, 's6c_injected_turn_end_uncertain_failure'); \
                 END;"
            ))
            .expect("create uncertain fault trigger 1");
    }

    // #9655: Release `w1` without confirming: turn settles `Completed` & releases `TurnSlot`,
    // #9655: while `m1_id` is deferred onto `daemon.deferred_uncertain_mail`.
    release_worker(&instance, &view, &w1);
    assert_eq!(
        list_op_messages(&instance, &view, w1.session_id)[0]["state"],
        "effect_possible",
        "m1_id must remain effect_possible while SQLite fault trigger blocks uncertain update"
    );

    // #9655: Clear fault trigger WITHOUT restarting `seedd`; dispatcher recovers `m1_id` to `uncertain`.
    {
        let store = Store::open_seed(&db_path).expect("open_seed to drop defer trigger 1");
        store
            .conn
            .execute_batch("DROP TRIGGER s6c_block_uncertain_1;")
            .expect("drop uncertain fault trigger 1");
    }
    wait_for(
        "deferred_uncertain_mail recovers m1_id via dispatcher without daemon restart",
        || {
            let msgs = list_op_messages(&instance, &view, w1.session_id);
            let state = msgs
                .iter()
                .find(|m| m["id"] == m1_id.to_string())?
                .get("state")?
                .as_str()?;
            (state == "uncertain").then_some(())
        },
    );

    // #9655: Part B — recovery triggered proactively on the next `claim_boundary_mail` pass.
    let w2 = launch_root_worker(&instance, &view, &repo, "deferred uncertain claim trigger");
    let w3 = launch_root_worker(&instance, &view, &repo, "active claimer draining deferred");
    set_peer_cgroup(&view, "0::/\n");
    let m2_id: Uuid = instance
        .client()
        .call(
            "QueueOperatorMessage",
            json!({
                "session_id": w2.session_id,
                "content": "Deferred uncertain recovery via claim",
                "idempotency_key": "s6c-defer-2",
            }),
        )
        .expect("queue m2")["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let c2 = call_as_worker(&instance, &view, &w2, "ClaimBoundaryMail", Value::Null)
        .result
        .expect("ClaimBoundaryMail m2");
    assert_eq!(c2["messages"][0]["message_id"], m2_id.to_string());

    {
        let store = Store::open_seed(&db_path).expect("open_seed for defer trigger 2");
        store
            .conn
            .execute_batch(&format!(
                "CREATE TRIGGER s6c_block_uncertain_2 \
                 BEFORE UPDATE ON operator_messages \
                 WHEN NEW.id = '{m2_id}' AND NEW.state = 'uncertain' \
                 BEGIN \
                   SELECT RAISE(ABORT, 's6c_injected_turn_end_uncertain_failure_2'); \
                 END;"
            ))
            .expect("create uncertain fault trigger 2");
    }

    release_worker(&instance, &view, &w2);
    assert_eq!(
        list_op_messages(&instance, &view, w2.session_id)[0]["state"],
        "effect_possible"
    );

    {
        let store = Store::open_seed(&db_path).expect("open_seed to drop defer trigger 2");
        store
            .conn
            .execute_batch("DROP TRIGGER s6c_block_uncertain_2;")
            .expect("drop uncertain fault trigger 2");
    }

    // #9655: Calling `ClaimBoundaryMail` on `w3` drains `deferred_uncertain_mail` immediately.
    let w3_claim = call_as_worker(&instance, &view, &w3, "ClaimBoundaryMail", Value::Null)
        .result
        .expect("w3 ClaimBoundaryMail drains deferred_uncertain_mail");
    assert_eq!(w3_claim["messages"], json!([]));
    assert_eq!(
        list_op_messages(&instance, &view, w2.session_id)[0]["state"],
        "uncertain",
        "claim_boundary_mail must drain deferred_uncertain_mail immediately"
    );

    release_worker(&instance, &view, &w3);
    assert!(instance.stop().success());
}

// #9655: Prove `QueueOperatorMessage` exact-retry idempotency survives exhaustive live-bearer
// #9655: redaction at ingress, mid-turn `ClaimBoundaryMail` / `ConfirmBoundaryMail`, AND post-turn
// #9655: token revocation—while mutated content (including a different live bearer that redacts to
// #9655: the same `[REDACTED]` string!) fails closed with `operator_message_idempotency_conflict`,
// #9655: and zero plaintext bearer persists in `operator_messages`, `conversation_events`, or
// #9655: `daemon_settings`.
#[cfg(target_os = "linux")]
#[test]
fn queue_operator_message_exact_retry_idempotency_across_redaction_and_token_revocation() {
    let root = disk_scratch();
    let repo = repository(&root.path().join("repo"));
    let (mut instance, view) = with_peer_cgroup(root.path(), "daemon");
    instance.install_provider(S6C_PROVIDER);
    run_unfenced(&instance, &view);

    let w_recv = launch_root_worker(&instance, &view, &repo, "idem redaction receiver");
    let w_holder = launch_root_worker(&instance, &view, &repo, "idem redaction bearer holder");
    let db_path = instance.home.join(rsi_common::identity::DB_FILENAME);

    let payload_holder = format!(
        "retry aaaaaaaaaaaaaaaa{}bbbbbbbbbbbbbbbb end",
        w_holder.token
    );
    let payload_different_bearer =
        format!("retry aaaaaaaaaaaaaaaa{}bbbbbbbbbbbbbbbb end", w_recv.token);

    // #9655: 1. Ingress redacts live bearer inside 96-char hex run before writing `operator_messages`.
    set_peer_cgroup(&view, "0::/\n");
    let first = instance
        .client()
        .call(
            "QueueOperatorMessage",
            json!({
                "session_id": w_recv.session_id,
                "content": payload_holder,
                "idempotency_key": "s6c-idem-live-1",
            }),
        )
        .expect("first QueueOperatorMessage");
    let msg_id: Uuid = first["id"].as_str().unwrap().parse().unwrap();
    assert!(
        first["content"]
            .as_str()
            .unwrap()
            .contains(SESSION_TOKEN_MARKER)
    );
    assert!(!first["content"].as_str().unwrap().contains(&w_holder.token));

    {
        let store = Store::open_seed(&db_path).expect("open_seed ingress audit");
        let (c, orig): (String, String) = store
            .conn
            .query_row(
                "SELECT content, original_content FROM operator_messages WHERE id = ?1",
                params![msg_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("operator_messages row");
        assert!(c.contains(SESSION_TOKEN_MARKER) && !c.contains(&w_holder.token));
        assert!(orig.contains(SESSION_TOKEN_MARKER) && !orig.contains(&w_holder.token));
    }

    // #9655: 2. Exact retry while bearer is still live deduplicates cleanly.
    let retry_pre_claim = instance
        .client()
        .call(
            "QueueOperatorMessage",
            json!({
                "session_id": w_recv.session_id,
                "content": payload_holder,
                "idempotency_key": "s6c-idem-live-1",
            }),
        )
        .expect("exact retry pre-claim");
    assert_eq!(retry_pre_claim["id"], msg_id.to_string());

    // #9655: 3. Different live bearer (same redacted text!) and different plain text BOTH
    // #9655: fail closed with exact `operator_message_idempotency_conflict`.
    for mutated in [
        &payload_different_bearer,
        &"completely different body".to_string(),
    ] {
        let err = instance
            .client()
            .call(
                "QueueOperatorMessage",
                json!({
                    "session_id": w_recv.session_id,
                    "content": mutated,
                    "idempotency_key": "s6c-idem-live-1",
                }),
            )
            .expect_err("mutated content under same key must conflict");
        assert_eq!(err.code, INVALID_PARAMS);
        assert_eq!(
            refusal_code(&err),
            Some("operator_message_idempotency_conflict")
        );
    }

    // #9655: 4. Claim and confirm mid-turn, then verify exact retry AFTER claim/confirm.
    let claimed = call_as_worker(&instance, &view, &w_recv, "ClaimBoundaryMail", Value::Null)
        .result
        .expect("ClaimBoundaryMail");
    assert_eq!(claimed["messages"][0]["message_id"], msg_id.to_string());
    let confirmed = call_as_worker(
        &instance,
        &view,
        &w_recv,
        "ConfirmBoundaryMail",
        json!({ "message_ids": [msg_id] }),
    )
    .result
    .expect("ConfirmBoundaryMail");
    assert_eq!(confirmed["confirmed"], 1);

    set_peer_cgroup(&view, "0::/\n");
    let retry_post_confirm = instance
        .client()
        .call(
            "QueueOperatorMessage",
            json!({
                "session_id": w_recv.session_id,
                "content": payload_holder,
                "idempotency_key": "s6c-idem-live-1",
            }),
        )
        .expect("exact retry post-confirm");
    assert_eq!(retry_post_confirm["id"], msg_id.to_string());
    assert_eq!(retry_post_confirm["state"], "delivered");

    // #9655: 5. Revoke `w_holder.token` (turn ends); exact retry AFTER revocation STILL succeeds!
    release_worker(&instance, &view, &w_holder);
    set_peer_cgroup(&view, "0::/\n");
    let retry_post_revoke = instance
        .client()
        .call(
            "QueueOperatorMessage",
            json!({
                "session_id": w_recv.session_id,
                "content": payload_holder,
                "idempotency_key": "s6c-idem-live-1",
            }),
        )
        .expect("exact retry post-revocation must deduplicate via stored raw digest");
    assert_eq!(retry_post_revoke["id"], msg_id.to_string());
    assert_eq!(retry_post_revoke["state"], "delivered");

    let conflict_post_revoke = instance
        .client()
        .call(
            "QueueOperatorMessage",
            json!({
                "session_id": w_recv.session_id,
                "content": "mutated after revocation",
                "idempotency_key": "s6c-idem-live-1",
            }),
        )
        .expect_err("changed content post-revocation must still conflict");
    assert_eq!(
        refusal_code(&conflict_post_revoke),
        Some("operator_message_idempotency_conflict")
    );

    // #9655: 6. `EditOperatorMessage` exhaustively redacts live bearers without breaking original retry.
    let m2 = instance
        .client()
        .call(
            "QueueOperatorMessage",
            json!({
                "session_id": w_recv.session_id,
                "content": "original editable content",
                "idempotency_key": "s6c-idem-edit-1",
            }),
        )
        .expect("queue m2");
    let m2_id: Uuid = m2["id"].as_str().unwrap().parse().unwrap();
    let edited = instance
        .client()
        .call(
            "EditOperatorMessage",
            json!({
                "message_id": m2_id,
                "content": format!("edited cccccccccccccccc{}dddddddddddddddd", w_recv.token),
            }),
        )
        .expect("EditOperatorMessage");
    assert!(
        edited["content"]
            .as_str()
            .unwrap()
            .contains(SESSION_TOKEN_MARKER)
    );
    assert!(!edited["content"].as_str().unwrap().contains(&w_recv.token));
    let retry_m2 = instance
        .client()
        .call(
            "QueueOperatorMessage",
            json!({
                "session_id": w_recv.session_id,
                "content": "original editable content",
                "idempotency_key": "s6c-idem-edit-1",
            }),
        )
        .expect("retry after edit must still match original digest");
    assert_eq!(retry_m2["id"], m2_id.to_string());

    // #9655: 7. Verify zero plaintext bearer exists anywhere in `operator_messages`,
    // #9655: `conversation_events`, or `daemon_settings`.
    release_worker(&instance, &view, &w_recv);
    {
        let store = Store::open_seed(&db_path).expect("open_seed final redaction audit");
        for token in [&w_holder.token, &w_recv.token] {
            let pattern = format!("%{token}%");
            let op_leaks: i64 = store
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM operator_messages WHERE content LIKE ?1 OR original_content LIKE ?1",
                    params![&pattern],
                    |row| row.get(0),
                )
                .expect("count operator_messages leaks");
            let ev_leaks: i64 = store
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM conversation_events WHERE content LIKE ?1 OR COALESCE(metadata, '') LIKE ?1",
                    params![&pattern],
                    |row| row.get(0),
                )
                .expect("count conversation_events leaks");
            let setting_leaks: i64 = store
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM daemon_settings WHERE key LIKE ?1 OR value LIKE ?1",
                    params![&pattern],
                    |row| row.get(0),
                )
                .expect("count daemon_settings leaks");
            assert_eq!(op_leaks, 0, "operator_messages leaked live bearer");
            assert_eq!(ev_leaks, 0, "conversation_events leaked live bearer");
            assert_eq!(setting_leaks, 0, "daemon_settings leaked live bearer");
        }
    }

    assert!(instance.stop().success());
}

#[cfg(target_os = "linux")]
#[test]
fn the_s6c_stand_in_ends_with_its_directory_9732() {
    let hold = support::assert_hold_ends_with_its_directory;
    hold("claude", S6C_PROVIDER, &["hold"], &[]);
    hold("claude", S6C_PROVIDER, &["HOLD_ASK_QUESTION"], &[]);
}
