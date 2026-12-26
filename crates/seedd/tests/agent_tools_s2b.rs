// #9649: Integration tests for #9536 S2b — Seed agent Issue dependencies, audit events,
// #9649: and archive/restore (`AgentSetIssueDependency`, `AgentListIssueEvents`,
// #9649: `AgentArchiveIssue`, `AgentRestoreIssue`) under `Reach` / `CreatorReach`, plus
// #9649: permanent Kaizen #9645 stale sibling binary probe verification.

// #9649: Gate `support` and Linux-only helpers/imports so Darwin `check --workspace --all-targets`
// #9649: emits zero unused warnings (mirroring `agent_tools_s1/s2/s3/s6.rs`).
#[cfg(target_os = "linux")]
mod support;

// #9649: Shared sibling-binary freshness probe fixing Kaizen #9645.
#[path = "support/sibling_bins.rs"]
mod sibling_bins;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rsi_common::seed_verbs::{AGENT_ISSUE_INVALID_REQUEST, SEED_VERBS, SeedVerbKind, mcp_tools};
use serde_json::{Value, json};

#[cfg(target_os = "linux")]
use std::os::unix::net::UnixStream;
#[cfg(target_os = "linux")]
use std::path::PathBuf;

#[cfg(target_os = "linux")]
use chrono::{SecondsFormat, Utc};
#[cfg(target_os = "linux")]
use rsi_common::issue_workspace::{
    ArchiveIssueRequestV1, CreateIssueV2RequestV1, IssueBoardMoveTargetV1, IssueContentPatchV2,
    MoveIssueRequestV1, MoveIssueResultV1, OperatorIssueMutationResultV1, UpdateIssueRequestV1,
    UpdateIssueStatusV2RequestV1,
};
#[cfg(target_os = "linux")]
use rsi_common::rpc::{BusEvent, INVALID_PARAMS, RpcError, RpcRequest, RpcResponse};
#[cfg(target_os = "linux")]
use rsi_common::seed_verbs::{
    ISSUE_ALREADY_ARCHIVED, ISSUE_ARCHIVE_REQUIRES_CREATOR, ISSUE_DEPENDENCY_CYCLE,
    ISSUE_DEPENDENCY_SELF, ISSUE_NOT_ARCHIVED, ISSUE_NOT_TERMINAL, ISSUE_RESTORE_REQUIRES_CREATOR,
};
#[cfg(target_os = "linux")]
use rsi_common::types::{
    AgentGetIssueResultV1, Issue, IssueEventOperationV1, IssueEventV1, IssueStatus, Session,
    SessionProvider, SessionStatus,
};
#[cfg(target_os = "linux")]
use rsid_store::store::Store;
#[cfg(target_os = "linux")]
use rusqlite::params;
#[cfg(target_os = "linux")]
use serde::Serialize;
#[cfg(target_os = "linux")]
use support::{Client, Instance, disk_scratch, repository};
#[cfg(target_os = "linux")]
use uuid::Uuid;

// #9649: Stand-in Claude provider tracking per-session turn tokens and supporting `--resume`.
#[cfg(target_os = "linux")]
const S2B_PROVIDER: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
sid="${SEED_SESSION_ID:-unknown}"
inv="${SEED_MODEL_INVOCATION_ID:-unknown}"
n=$(($(cat "$dir/count-$sid" 2>/dev/null || echo 0) + 1))
echo "$n" > "$dir/count-$sid"
printf '%s' "${SEED_SESSION_TOKEN:-}" > "$dir/token-$sid-$n.txt"
printf '%s' "$inv" > "$dir/inv-$sid-$n.txt"
native="seed-s2b-native-$sid"
prev=""
for arg in "$@"; do
  if [ "$prev" = "--resume" ]; then native="$arg"; fi
  case "$arg" in --resume=*) native="${arg#--resume=}";; esac
  prev="$arg"
done
printf '{"type":"system","subtype":"init","session_id":"%s","model":"fake-model","claude_code_version":"0.0.0-s2b"}\n' "$native"
printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"s2b-turn-%s-ready"}]}}\n' "$n"
printf 'ready\n' > "$dir/ready-$sid-$n.txt"
while [ ! -e "$dir/release-$sid-$n" ] && [ ! -e "$dir/drop-$sid-$n" ] && [ ! -e "$dir/release-all" ]; do sleep 0.05; done
if [ -e "$dir/drop-$sid-$n" ]; then
  printf 'exited\n' > "$dir/exited-$sid-$n.txt"
  exit 0
fi
printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":5,"num_turns":1,"total_cost_usd":0.001,"result":"done-turn-%s","session_id":"%s"}\n' "$n" "$native"
printf 'exited\n' > "$dir/exited-$sid-$n.txt"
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
    wait_for(&format!("status {want:?}"), || {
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
fn to_params<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("serialize params")
}

#[cfg(target_os = "linux")]
fn seed_project(instance: &Instance, name: &str, path: &Path) -> Uuid {
    let db = instance.home.join(rsi_common::identity::DB_FILENAME);
    let store = Store::open_seed(&db).expect("open seed.db");
    let id = Uuid::new_v4();
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
    let path_str = path.to_string_lossy().into_owned();
    store
        .conn
        .execute(
            "INSERT INTO projects (id, name, path, description, color, context_files, created_at, updated_at) \
             VALUES (?1, ?2, ?3, NULL, '#89b4fa', '[]', ?4, ?4)",
            params![id.to_string(), name, path_str, now],
        )
        .expect("insert project");
    id
}

#[cfg(target_os = "linux")]
fn create_operator_issue(
    instance: &Instance,
    view: &Path,
    project_id: Uuid,
    title: &str,
    body: &str,
    key: &str,
) -> Issue {
    set_peer_cgroup(view, "0::/\n");
    let res: OperatorIssueMutationResultV1 = instance.client().read(
        "CreateIssueV2",
        to_params(&CreateIssueV2RequestV1 {
            project_id,
            title: title.to_string(),
            body: body.to_string(),
            priority: Some(2),
            labels: vec!["s2b".to_string()],
            assignee: None,
            idempotency_key: key.to_string(),
        }),
    );
    res.issue
}

#[cfg(target_os = "linux")]
fn wait_for_worker_turn(
    instance: &Instance,
    view: &Path,
    session_id: Uuid,
    turn: usize,
) -> LiveWorker {
    wait_for(&format!("ready-{session_id}-{turn}"), || {
        instance
            .bin
            .join(format!("ready-{session_id}-{turn}.txt"))
            .is_file()
            .then_some(())
    });
    let token = fs::read_to_string(instance.bin.join(format!("token-{session_id}-{turn}.txt")))
        .expect("read worker token");
    assert_eq!(token.len(), 64);
    let inv: Uuid = fs::read_to_string(instance.bin.join(format!("inv-{session_id}-{turn}.txt")))
        .expect("read invocation id")
        .trim()
        .parse()
        .expect("parse invocation uuid");
    let unit = minted_worker_unit_from_stderr(instance, inv);
    let cgroup = format!("0::/{}/{}\n", rsi_common::identity::SLICE_WORKERS, unit);
    wait_for_status(instance, view, session_id, SessionStatus::Running);
    LiveWorker {
        session_id,
        turn,
        token,
        cgroup,
    }
}

#[cfg(target_os = "linux")]
fn launch_live_worker(
    instance: &Instance,
    view: &Path,
    project_id: Uuid,
    working_dir: &Path,
    issue: Option<Value>,
) -> LiveWorker {
    set_peer_cgroup(view, "0::/\n");
    let mut payload = json!({
        "query": "s2b worker turn 1",
        "working_dir": working_dir,
        "project_id": project_id,
        "provider": SessionProvider::Claude,
        "model": "fake-model",
        "tags": ["s2b"],
    });
    if let Some(issue_ref) = issue {
        payload["issue"] = issue_ref;
    }
    let result = instance
        .client()
        .call("LaunchSession", payload)
        .expect("LaunchSession succeeds");
    let session_id =
        Uuid::parse_str(result["session_id"].as_str().expect("session_id")).expect("uuid");
    wait_for_worker_turn(instance, view, session_id, 1)
}

#[cfg(target_os = "linux")]
fn release_worker(instance: &Instance, view: &Path, worker: &LiveWorker) {
    fs::write(
        instance
            .bin
            .join(format!("release-{}-{}", worker.session_id, worker.turn)),
        "go",
    )
    .expect("release worker");
    wait_for_status(instance, view, worker.session_id, SessionStatus::Completed);
}

#[cfg(target_os = "linux")]
fn continue_worker_turn(instance: &Instance, view: &Path, prev: &LiveWorker) -> LiveWorker {
    set_peer_cgroup(view, "0::/\n");
    instance
        .client()
        .call(
            "ContinueSession",
            json!({
                "session_id": prev.session_id,
                "query": format!("s2b worker turn {}", prev.turn + 1),
            }),
        )
        .expect("ContinueSession succeeds");
    wait_for_worker_turn(instance, view, prev.session_id, prev.turn + 1)
}

#[cfg(target_os = "linux")]
fn agent_call(
    instance: &Instance,
    view: &Path,
    worker: &LiveWorker,
    method: &str,
    params: Value,
) -> RpcResponse {
    set_peer_cgroup(view, &worker.cgroup);
    let mut client = Client::keyless(&instance.socket);
    let mut req = RpcRequest::new(method, params);
    req.session_token = Some(worker.token.as_str().into());
    client.exchange(&req)
}

#[cfg(target_os = "linux")]
fn subscribe_board_events(instance: &Instance, view: &Path) -> BufReader<UnixStream> {
    set_peer_cgroup(view, "0::/\n");
    let mut stream = UnixStream::connect(&instance.socket).expect("connect subscribe stream");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set subscribe timeout");
    let req = instance.operator_request(
        "Subscribe",
        json!({ "event_types": ["issue_board_changed"] }),
    );
    writeln!(stream, "{}", serde_json::to_string(&req).unwrap()).expect("write Subscribe");
    stream.flush().expect("flush Subscribe");
    let mut reader = BufReader::new(stream);
    let mut ack = String::new();
    reader.read_line(&mut ack).expect("read Subscribe ack");
    let resp: RpcResponse = serde_json::from_str(ack.trim()).expect("parse Subscribe ack");
    assert_eq!(resp.result, Some(json!({"ok": true})), "{ack}");
    reader
}

#[cfg(target_os = "linux")]
fn wait_for_issue_board_changed(reader: &mut BufReader<UnixStream>, project_id: Uuid) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let mut line = String::new();
        reader.read_line(&mut line).expect("read bus line");
        let board_event: BusEvent = serde_json::from_str(line.trim()).expect("decode BusEvent");
        if board_event.event_type == "issue_board_changed"
            && board_event.data["project_id"] == json!(project_id)
        {
            return;
        }
    }
    panic!("timed out waiting for issue_board_changed({project_id})");
}

// #9664: Verify 28-verb / 24-tool `SEED_VERBS` parity, local MCP & CLI validation across
// #9664: all S2b verbs, and Kaizen #9645 stale/missing sibling binary detection.
#[test]
fn seed_agent_mcp_and_rpc_s2b_parity_and_9645_stale_sibling_probe() {
    assert_eq!(SEED_VERBS.len(), 28);
    let expected: Vec<&str> = mcp_tools().filter_map(|v| v.tool_name).collect();
    assert_eq!(
        expected,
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

    // #9649: Directly prove Kaizen #9645 probe classifies stale recycled target-pool binaries
    // #9649: and missing binaries cleanly instead of producing false failures.
    let tmp = tempfile::tempdir().expect("tempdir for #9645 probe test");
    let missing_mcp = tmp.path().join("missing-mcp");
    assert_eq!(
        sibling_bins::probe_sibling_mcp(&missing_mcp, &expected),
        sibling_bins::SiblingMcpProbe::Missing(missing_mcp.clone())
    );
    let stale_mcp = tmp.path().join("stale-seed-agent-mcp");
    fs::write(
        &stale_mcp,
        "#!/bin/sh\nread _line\nprintf '%s\\n' '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"tools\":[{\"name\":\"rsi_control_authority_catalog\"}]}}'\n",
    )
    .expect("write fake stale mcp");
    fs::set_permissions(&stale_mcp, fs::Permissions::from_mode(0o755)).expect("chmod stale mcp");
    assert!(matches!(
        sibling_bins::probe_sibling_mcp(&stale_mcp, &expected),
        sibling_bins::SiblingMcpProbe::Stale { .. }
    ));

    let missing_rpc = tmp.path().join("missing-rpc");
    assert_eq!(
        sibling_bins::probe_sibling_rpc(&missing_rpc, SEED_VERBS),
        sibling_bins::SiblingRpcProbe::Missing(missing_rpc.clone())
    );
    let stale_rpc = tmp.path().join("stale-seed-rpc");
    fs::write(
        &stale_rpc,
        "#!/bin/sh\nif [ \"$1\" = \"--seed\" ] && [ \"$2\" = \"agent\" ]; then\n  printf 'AgentGetAuthorityCatalog\\n'\n  exit 0\nfi\nexit 1\n",
    )
    .expect("write fake stale rpc");
    fs::set_permissions(&stale_rpc, fs::Permissions::from_mode(0o755)).expect("chmod stale rpc");
    assert!(matches!(
        sibling_bins::probe_sibling_rpc(&stale_rpc, SEED_VERBS),
        sibling_bins::SiblingRpcProbe::Stale { .. }
    ));

    // #9649: Verify bounded subprocess timeout kills hung sibling MCP/RPC binaries cleanly (Advisory 6).
    let hung_script = tmp.path().join("hung-sibling-bin");
    fs::write(&hung_script, "#!/bin/sh\nexec sleep 30\n").expect("write hung script");
    fs::set_permissions(&hung_script, fs::Permissions::from_mode(0o755))
        .expect("chmod hung script");
    let hung_start = Instant::now();
    assert!(matches!(
        sibling_bins::probe_sibling_mcp_with_timeout(
            &hung_script,
            &expected,
            Duration::from_millis(250),
        ),
        sibling_bins::SiblingMcpProbe::Stale { reason, .. } if reason.contains("timed out")
    ));
    assert!(matches!(
        sibling_bins::probe_sibling_rpc_with_timeout(
            &hung_script,
            SEED_VERBS,
            Duration::from_millis(250),
        ),
        sibling_bins::SiblingRpcProbe::Stale { reason, .. } if reason.contains("timed out")
    ));
    assert!(
        hung_start.elapsed() < Duration::from_secs(5),
        "bounded timeout probes took {:?} (expected < 5s)",
        hung_start.elapsed()
    );

    // #9649: Verify Round-2 behavioral probe classifies a stale Round-1-style MCP binary
    // #9649: (advertises all 15 tools but accepts `action: {"add": null}` and tries socket) as Stale.
    let all_tools_json = Value::Array(
        expected
            .iter()
            .map(|name| json!({ "name": name }))
            .collect(),
    );
    let r1_list_reply = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": { "tools": all_tools_json },
    });
    let r1_socket_err_reply = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "result": {
            "isError": true,
            "content": [{"type": "text", "text": "{\"error\":\"transport\",\"detail\":\"No such file or directory\"}"}],
        }
    });
    let r1_stale_mcp = tmp.path().join("r1-stale-seed-agent-mcp");
    fs::write(
        &r1_stale_mcp,
        format!(
            "#!/bin/sh\nread _l1\nprintf '%s\\n' '{}'\nread _l2\nprintf '%s\\n' '{}'\n",
            r1_list_reply, r1_socket_err_reply
        ),
    )
    .expect("write fake r1 stale mcp");
    fs::set_permissions(&r1_stale_mcp, fs::Permissions::from_mode(0o755))
        .expect("chmod r1 stale mcp");
    assert!(matches!(
        sibling_bins::probe_sibling_mcp(&r1_stale_mcp, &expected),
        sibling_bins::SiblingMcpProbe::Stale { reason, .. } if reason.contains("behavioral probe")
    ));

    // #9649: Verify Round-2 behavioral probe classifies a stale Round-1-style RPC binary
    // #9655: (lists all catalog verbs & serves newest `--schema` but accepts `{"add": null}`) as Stale.
    let all_methods = SEED_VERBS
        .iter()
        .filter(|v| v.kind != SeedVerbKind::Hook)
        .map(|v| v.method)
        .collect::<Vec<_>>()
        .join("\\n");
    let newest_verb = SEED_VERBS
        .iter()
        .rev()
        .find(|v| v.kind == SeedVerbKind::AgentControl)
        .expect("SEED_VERBS has AgentControl");
    let newest_schema_file = tmp.path().join("newest-schema.json");
    fs::write(&newest_schema_file, newest_verb.envelope_json()).expect("write newest schema");
    let r1_stale_rpc = tmp.path().join("r1-stale-seed-rpc");
    fs::write(
        &r1_stale_rpc,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"--seed\" ] && [ \"$2\" = \"agent\" ]; then\n  printf '{all_methods}\\n'\n  exit 0\nfi\nif [ \"$1\" = \"--seed\" ] && [ \"$3\" = \"--schema\" ]; then\n  cat '{}'\n  exit 0\nfi\necho 'error: socket connect failed' >&2\nexit 2\n",
            newest_schema_file.display()
        ),
    )
    .expect("write fake r1 stale rpc");
    fs::set_permissions(&r1_stale_rpc, fs::Permissions::from_mode(0o755))
        .expect("chmod r1 stale rpc");
    assert!(matches!(
        sibling_bins::probe_sibling_rpc(&r1_stale_rpc, SEED_VERBS),
        sibling_bins::SiblingRpcProbe::Stale { reason, .. } if reason.contains("behavioral probe")
    ));

    // #9649: Verify bounded pipe-reader collection (Advisory 1): a child that exits 0 while
    // #9649: leaving an orphaned grandchild holding stdout open must still time out promptly.
    let orphan_pipe_script = tmp.path().join("orphan-pipe-sibling-bin");
    fs::write(&orphan_pipe_script, "#!/bin/sh\n(sleep 5) &\nexit 0\n")
        .expect("write orphan pipe script");
    fs::set_permissions(&orphan_pipe_script, fs::Permissions::from_mode(0o755))
        .expect("chmod orphan pipe script");
    let orphan_start = Instant::now();
    assert!(matches!(
        sibling_bins::probe_sibling_mcp_with_timeout(
            &orphan_pipe_script,
            &expected,
            Duration::from_millis(150),
        ),
        sibling_bins::SiblingMcpProbe::Stale { reason, .. } if reason.contains("timed out")
    ));
    assert!(matches!(
        sibling_bins::probe_sibling_rpc_with_timeout(
            &orphan_pipe_script,
            SEED_VERBS,
            Duration::from_millis(150),
        ),
        sibling_bins::SiblingRpcProbe::Stale { reason, .. } if reason.contains("timed out")
    ));
    assert!(
        orphan_start.elapsed() < Duration::from_secs(3),
        "orphan pipe probes took {:?} (expected < 3s)",
        orphan_start.elapsed()
    );

    let seedd_bin = Path::new(env!("CARGO_BIN_EXE_seedd"));

    // #9649: When fresh sibling `seed-agent-mcp` is built, verify 15-tool `tools/list` and local
    // #9649: rejection of dropped `project_id` and non-object JSON arrays on all 4 S2b tools.
    if let Some(mcp_bin) = sibling_bins::resolve_sibling_mcp_for_test(seedd_bin, &expected) {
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
            writeln!(stdin, "{req}").expect("write mcp req");
            stdin.flush().expect("flush");
            let mut line = String::new();
            stdout.read_line(&mut line).expect("read mcp reply");
            serde_json::from_str(line.trim()).expect("parse reply")
        };

        let list = exchange(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}));
        let listed: Vec<&str> = list["result"]["tools"]
            .as_array()
            .expect("tools array")
            .iter()
            .map(|t| t["name"].as_str().expect("tool name"))
            .collect();
        assert_eq!(listed, expected);

        for (id, name, arguments) in [
            (
                2,
                "rsi_control_set_issue_dependency",
                json!({"display_number": 2, "blocked_by_display_number": 1, "action": "add", "idempotency_key": "k", "project_id": "12345678-1234-4123-8123-123456789abc"}),
            ),
            (
                3,
                "rsi_control_set_issue_dependency",
                json!([null, 2, null, 1, "add", "k"]),
            ),
            // #9649: Reject serde enum object form `{"add": null}` / `{"remove": null}` (Advisory 5).
            (
                30,
                "rsi_control_set_issue_dependency",
                json!({"display_number": 2, "blocked_by_display_number": 1, "action": {"add": null}, "idempotency_key": "k"}),
            ),
            (
                31,
                "rsi_control_set_issue_dependency",
                json!({"display_number": 2, "blocked_by_display_number": 1, "action": {"remove": null}, "idempotency_key": "k"}),
            ),
            (
                4,
                "rsi_control_list_issue_events",
                json!({"display_number": 1, "project_id": "12345678-1234-4123-8123-123456789abc"}),
            ),
            (5, "rsi_control_list_issue_events", json!([null, 1, 0, 64])),
            (
                6,
                "rsi_control_archive_issue",
                json!({"display_number": 1, "expected_row_version": 2, "idempotency_key": "k", "project_id": "12345678-1234-4123-8123-123456789abc"}),
            ),
            (7, "rsi_control_archive_issue", json!([null, 1, 2, "k"])),
            (
                8,
                "rsi_control_restore_issue",
                json!({"display_number": 1, "expected_row_version": 3, "idempotency_key": "k", "project_id": "12345678-1234-4123-8123-123456789abc"}),
            ),
            (9, "rsi_control_restore_issue", json!([null, 1, 3, "k"])),
        ] {
            let refused = exchange(json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": name, "arguments": arguments }
            }));
            assert_eq!(refused["result"]["isError"], true, "{name}: {refused}");
            let body: Value = serde_json::from_str(
                refused["result"]["content"][0]["text"]
                    .as_str()
                    .expect("tool error text"),
            )
            .expect("parse tool error");
            assert_eq!(
                body["detail"]["code"], AGENT_ISSUE_INVALID_REQUEST,
                "{name}: {body}"
            );
        }

        drop(stdin);
        assert!(child.wait().expect("wait mcp").success());
    }

    // #9649: When fresh sibling `seed-rpc` is built, verify `--seed <verb> --schema` and
    // #9649: `--validate` across all 4 new S2b verbs.
    if let Some(rpc_bin) = sibling_bins::resolve_sibling_rpc_for_test(seedd_bin, SEED_VERBS) {
        for (method, bad_json) in [
            ("AgentSetIssueDependency", r#"[null,2,null,1,"add","k1"]"#),
            (
                "AgentSetIssueDependency",
                r#"{"display_number":2,"blocked_by_display_number":1,"action":{"add":null},"idempotency_key":"k1"}"#,
            ),
            ("AgentListIssueEvents", r#"[null,1,0,64]"#),
            ("AgentArchiveIssue", r#"[null,1,2,"k1"]"#),
            ("AgentRestoreIssue", r#"[null,1,3,"k1"]"#),
        ] {
            let out = Command::new(&rpc_bin)
                .args(["--seed", method, "--params", bad_json, "--validate"])
                .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1")
                .output()
                .expect("run seed-rpc --validate");
            assert_eq!(out.status.code(), Some(1), "{method} bad array must fail");
            let body: Value = serde_json::from_slice(&out.stdout).expect("parse validate error");
            assert_eq!(body["error"]["reason"], AGENT_ISSUE_INVALID_REQUEST);
        }
        // #9649: Verify Advisory 2 fixed invalid-`action` diagnostic does not echo caller text.
        let bad_action_out = Command::new(&rpc_bin)
            .args([
                "--seed",
                "AgentSetIssueDependency",
                "--params",
                r#"{"display_number":2,"blocked_by_display_number":1,"action":"caller-secret-sentinel","idempotency_key":"k1"}"#,
                "--validate",
            ])
            .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1")
            .output()
            .expect("run seed-rpc bad action validate");
        assert_eq!(bad_action_out.status.code(), Some(1));
        let bad_action_body: Value =
            serde_json::from_slice(&bad_action_out.stdout).expect("parse bad action error");
        assert_eq!(
            bad_action_body["error"]["reason"],
            AGENT_ISSUE_INVALID_REQUEST
        );
        let bad_action_msg = bad_action_body["error"]["message"]
            .as_str()
            .expect("bad action message");
        assert_eq!(bad_action_msg, "action must be \"add\" or \"remove\"");
        assert!(!bad_action_msg.contains("caller-secret-sentinel"));
    }
}

// #9649: Test `AgentSetIssueDependency` Reach isolation on both endpoints (zero existence probing
// #9649: BEFORE self-dep and cycle checks), DAG cycle & self-dep refusal, idempotent no-op,
// #9649: remove edge, `IssueBoardChanged`, and raw-SHA-256 replay across retired bearers.
#[cfg(target_os = "linux")]
#[test]
fn set_issue_dependency_enforces_reach_zero_probing_cycles_and_retired_bearer_replay() {
    let root = disk_scratch();
    let repo_a = repository(&root.path().join("repo-a"));
    let repo_b = repository(&root.path().join("repo-b"));
    let (mut instance, view) = with_peer_cgroup(root.path(), "daemon-s2b-deps");
    instance.install_provider(S2B_PROVIDER);
    run_unfenced(&instance, &view);

    let proj_a = seed_project(&instance, "alpha", &repo_a);
    let proj_b = seed_project(&instance, "beta", &repo_b);
    let issue_bound = create_operator_issue(&instance, &view, proj_a, "Bound", "b", "op-bound");
    let issue_unreached =
        create_operator_issue(&instance, &view, proj_a, "Unreached", "u", "op-unreached");
    let issue_other_proj =
        create_operator_issue(&instance, &view, proj_b, "Foreign", "f", "op-foreign");
    let issue_archived_raw =
        create_operator_issue(&instance, &view, proj_a, "Archived", "a", "op-archived");
    set_peer_cgroup(&view, "0::/\n");
    let closed: OperatorIssueMutationResultV1 = instance.client().read(
        "UpdateIssueStatusV2",
        to_params(&UpdateIssueStatusV2RequestV1 {
            project_id: proj_a,
            issue_id: issue_archived_raw.id,
            status: IssueStatus::Closed,
            expected_row_version: 1,
            idempotency_key: "op-close-arch".to_string(),
        }),
    );
    let _: OperatorIssueMutationResultV1 = instance.client().read(
        "ArchiveIssue",
        to_params(&ArchiveIssueRequestV1 {
            project_id: proj_a,
            issue_id: closed.issue.id,
            expected_row_version: closed.issue.row_version,
            idempotency_key: "op-archive-arch".to_string(),
        }),
    );

    let worker = launch_live_worker(
        &instance,
        &view,
        proj_a,
        &repo_a,
        Some(json!(issue_bound.display_number)),
    );

    let create_own = |title: &str, key: &str| -> Issue {
        let res = agent_call(
            &instance,
            &view,
            &worker,
            "AgentCreateIssue",
            json!({"title": title, "idempotency_key": key}),
        )
        .result
        .expect("AgentCreateIssue");
        serde_json::from_value(res["issue"].clone()).expect("decode created issue")
    };
    let issue_1 = create_own("Task 1", "c1");
    let issue_2 = create_own("Task 2", "c2");
    let issue_3 = create_own("Task 3", "c3");

    // #9649: Non-object JSON arrays, dropped `project_id`, and serde object `action` are refused at schema boundary.
    for bad in [
        json!([
            null,
            issue_2.display_number,
            null,
            issue_1.display_number,
            "add",
            "k"
        ]),
        json!({
            "display_number": issue_2.display_number,
            "blocked_by_display_number": issue_1.display_number,
            "action": {"add": null},
            "idempotency_key": "k",
        }),
        json!({
            "display_number": issue_2.display_number,
            "blocked_by_display_number": issue_1.display_number,
            "action": {"remove": null},
            "idempotency_key": "k",
        }),
        json!({
            "display_number": issue_2.display_number,
            "blocked_by_display_number": issue_1.display_number,
            "action": "add",
            "idempotency_key": "k",
            "project_id": proj_a,
        }),
    ] {
        let err = agent_call(&instance, &view, &worker, "AgentSetIssueDependency", bad)
            .error
            .expect("invalid params refused");
        assert_eq!(err.code, INVALID_PARAMS);
        assert_eq!(refusal_code(&err), Some(AGENT_ISSUE_INVALID_REQUEST));
    }

    // #9649: Zero existence probing: any missing, archived, foreign, or unreached endpoint
    // #9649: (even in self-dependency form!) MUST return uniform `issue_not_found`.
    for (label, params) in [
        (
            "unreached blocker",
            json!({"display_number": issue_1.display_number, "blocked_by_display_number": issue_unreached.display_number, "action": "add", "idempotency_key": "probe-1"}),
        ),
        (
            "unreached blocked",
            json!({"display_number": issue_unreached.display_number, "blocked_by_display_number": issue_1.display_number, "action": "add", "idempotency_key": "probe-2"}),
        ),
        (
            "unreached self-dep",
            json!({"display_number": issue_unreached.display_number, "blocked_by_display_number": issue_unreached.display_number, "action": "add", "idempotency_key": "probe-3"}),
        ),
        (
            "archived self-dep",
            json!({"issue_id": issue_archived_raw.id, "blocked_by_issue_id": issue_archived_raw.id, "action": "add", "idempotency_key": "probe-4"}),
        ),
        (
            "foreign project self-dep",
            json!({"issue_id": issue_other_proj.id, "blocked_by_issue_id": issue_other_proj.id, "action": "add", "idempotency_key": "probe-5"}),
        ),
        (
            "missing self-dep",
            json!({"display_number": 999999, "blocked_by_display_number": 999999, "action": "add", "idempotency_key": "probe-6"}),
        ),
        (
            "archived blocker",
            json!({"display_number": issue_1.display_number, "blocked_by_display_number": issue_archived_raw.display_number, "action": "add", "idempotency_key": "probe-7"}),
        ),
        (
            "foreign blocker",
            json!({"display_number": issue_1.display_number, "blocked_by_issue_id": issue_other_proj.id, "action": "add", "idempotency_key": "probe-8"}),
        ),
    ] {
        let err = agent_call(&instance, &view, &worker, "AgentSetIssueDependency", params)
            .error
            .unwrap_or_else(|| panic!("{label} must fail"));
        assert_eq!(err.code, INVALID_PARAMS, "{label}");
        assert_eq!(refusal_code(&err), Some("issue_not_found"), "{label}");
    }

    // #9649: Reached self-dependency returns structured `issue_dependency_self`.
    let self_err = agent_call(
        &instance,
        &view,
        &worker,
        "AgentSetIssueDependency",
        json!({
            "display_number": issue_1.display_number,
            "blocked_by_issue_id": issue_1.id,
            "action": "add",
            "idempotency_key": "self-1",
        }),
    )
    .error
    .expect("self dep refused");
    assert_eq!(refusal_code(&self_err), Some(ISSUE_DEPENDENCY_SELF));

    // #9649: Subscribe to board events, then add `issue_2` blocked by `issue_1` with a key
    // #9649: carrying the live turn-1 bearer (proving raw-SHA-256 zero-plaintext storage).
    let mut sub = subscribe_board_events(&instance, &view);
    let bearer_dep_key = format!("dep-key-{}", worker.token);
    let add_2_1 = agent_call(
        &instance,
        &view,
        &worker,
        "AgentSetIssueDependency",
        json!({
            "display_number": issue_2.display_number,
            "blocked_by_display_number": issue_1.display_number,
            "action": "add",
            "idempotency_key": bearer_dep_key,
        }),
    )
    .result
    .expect("add 2->1");
    assert_eq!(add_2_1["issue_id"], issue_2.id.to_string());
    assert_eq!(add_2_1["display_number"], issue_2.display_number);
    assert_eq!(add_2_1["blocked_by_issue_id"], issue_1.id.to_string());
    assert_eq!(add_2_1["blocked_by_display_number"], issue_1.display_number);
    assert_eq!(add_2_1["action"], "add");
    assert_eq!(add_2_1["changed"], true);
    assert_eq!(add_2_1["deduplicated"], false);
    assert_eq!(add_2_1["row_version"], 2);
    assert!(add_2_1["event_id"].is_string());
    wait_for_issue_board_changed(&mut sub, proj_a);

    // #9649: Verify zero bearer plaintext in `daemon_settings` or `issue_events`.
    {
        let db = instance.home.join(rsi_common::identity::DB_FILENAME);
        let store = Store::open_seed(&db).expect("open seed.db");
        let ds_leaks: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM daemon_settings WHERE instr(key, ?1) > 0 OR instr(value, ?1) > 0",
                params![&worker.token],
                |row| row.get(0),
            )
            .expect("check daemon_settings leaks");
        assert_eq!(
            ds_leaks, 0,
            "daemon_settings must store zero bearer plaintext"
        );
        let ev_leaks: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM issue_events WHERE instr(COALESCE(idempotency_key, ''), ?1) > 0",
                params![&worker.token],
                |row| row.get(0),
            )
            .expect("check issue_events leaks");
        assert_eq!(ev_leaks, 0, "issue_events must store zero bearer plaintext");
    }

    // #9649: Verify `AgentGetIssue` reflects the new blocked_by / blocks relationship.
    let got_2: AgentGetIssueResultV1 = serde_json::from_value(
        agent_call(
            &instance,
            &view,
            &worker,
            "AgentGetIssue",
            json!({"display_number": issue_2.display_number}),
        )
        .result
        .expect("AgentGetIssue 2"),
    )
    .expect("decode get 2");
    assert_eq!(got_2.blocked_by.len(), 1);
    assert_eq!(got_2.blocked_by[0].id, issue_1.id);

    // #9649: Add `issue_3` blocked by `issue_2`, then verify direct (1->2) and transitive (1->3) cycles refuse.
    let add_3_2 = agent_call(
        &instance,
        &view,
        &worker,
        "AgentSetIssueDependency",
        json!({
            "issue_id": issue_3.id,
            "blocked_by_issue_id": issue_2.id,
            "action": "add",
            "idempotency_key": "dep-3-2",
        }),
    )
    .result
    .expect("add 3->2");
    assert_eq!(add_3_2["changed"], true);

    for (label, blocked_num, blocker_num, key) in [
        (
            "direct cycle 1->2",
            issue_1.display_number,
            issue_2.display_number,
            "cyc-1",
        ),
        (
            "transitive cycle 1->3",
            issue_1.display_number,
            issue_3.display_number,
            "cyc-2",
        ),
    ] {
        let err = agent_call(
            &instance,
            &view,
            &worker,
            "AgentSetIssueDependency",
            json!({
                "display_number": blocked_num,
                "blocked_by_display_number": blocker_num,
                "action": "add",
                "idempotency_key": key,
            }),
        )
        .error
        .unwrap_or_else(|| panic!("{label} must fail"));
        assert_eq!(refusal_code(&err), Some(ISSUE_DEPENDENCY_CYCLE), "{label}");
    }

    // #9649: Re-adding existing edge with a new key is an idempotent no-op (`changed: false`).
    let noop_add = agent_call(
        &instance,
        &view,
        &worker,
        "AgentSetIssueDependency",
        json!({
            "display_number": issue_2.display_number,
            "blocked_by_display_number": issue_1.display_number,
            "action": "add",
            "idempotency_key": "dep-noop-add",
        }),
    )
    .result
    .expect("noop add");
    assert_eq!(noop_add["changed"], false);
    assert_eq!(noop_add["deduplicated"], false);
    assert_eq!(noop_add["row_version"], 2);
    assert!(noop_add.get("event_id").is_none());

    // #9649: Conflict check when reusing a prior key with a different action.
    let conflict = agent_call(
        &instance,
        &view,
        &worker,
        "AgentSetIssueDependency",
        json!({
            "display_number": issue_2.display_number,
            "blocked_by_display_number": issue_1.display_number,
            "action": "remove",
            "idempotency_key": bearer_dep_key,
        }),
    )
    .error
    .expect("idempotency conflict");
    assert_eq!(refusal_code(&conflict), Some("idempotency_conflict"));

    // #9649: Remove edge 2->1 (`changed: true`, bumps row_version 2->3), then repeat remove (`changed: false`).
    let rem_2_1 = agent_call(
        &instance,
        &view,
        &worker,
        "AgentSetIssueDependency",
        json!({
            "display_number": issue_2.display_number,
            "blocked_by_display_number": issue_1.display_number,
            "action": "remove",
            "idempotency_key": "dep-rem-2-1",
        }),
    )
    .result
    .expect("remove 2->1");
    assert_eq!(rem_2_1["changed"], true);
    assert_eq!(rem_2_1["deduplicated"], false);
    assert_eq!(rem_2_1["row_version"], 3);
    assert!(rem_2_1["event_id"].is_string());

    let rem_noop = agent_call(
        &instance,
        &view,
        &worker,
        "AgentSetIssueDependency",
        json!({
            "display_number": issue_2.display_number,
            "blocked_by_display_number": issue_1.display_number,
            "action": "remove",
            "idempotency_key": "dep-rem-noop",
        }),
    )
    .result
    .expect("noop remove");
    assert_eq!(rem_noop["changed"], false);
    assert_eq!(rem_noop["row_version"], 3);

    // #9649: Retire turn-1 bearer and verify exact replay of `bearer_dep_key` on turn 2 succeeds!
    release_worker(&instance, &view, &worker);
    let worker_t2 = continue_worker_turn(&instance, &view, &worker);
    assert_ne!(worker_t2.token, worker.token);
    let replay_t2 = agent_call(
        &instance,
        &view,
        &worker_t2,
        "AgentSetIssueDependency",
        json!({
            "display_number": issue_2.display_number,
            "blocked_by_display_number": issue_1.display_number,
            "action": "add",
            "idempotency_key": bearer_dep_key,
        }),
    )
    .result
    .expect("retired-bearer dep replay on turn 2");
    assert_eq!(replay_t2["deduplicated"], true);
    assert_eq!(replay_t2["changed"], true);
    assert_eq!(replay_t2["row_version"], 2);
    assert_eq!(replay_t2["event_id"], add_2_1["event_id"]);

    release_worker(&instance, &view, &worker_t2);
    assert!(instance.stop().success());
}

// #9649: Test `AgentListIssueEvents` authority (unarchived `Reach` + archived `CreatorReach`),
// #9649: omission of unreached-peer dependency events before `limit` pagination, and whole-JSON
// #9649: exhaustive live-bearer redaction across >80-char hex runs.
#[cfg(target_os = "linux")]
#[test]
fn list_issue_events_enforces_reach_peer_scrubbing_pagination_and_whole_json_redaction() {
    let root = disk_scratch();
    let repo_a = repository(&root.path().join("repo-a"));
    let (mut instance, view) = with_peer_cgroup(root.path(), "daemon-s2b-events");
    instance.install_provider(S2B_PROVIDER);
    run_unfenced(&instance, &view);

    let proj_a = seed_project(&instance, "alpha", &repo_a);
    let issue_unreached =
        create_operator_issue(&instance, &view, proj_a, "Foreign issue", "secret", "op-u");

    let parent = launch_live_worker(&instance, &view, proj_a, &repo_a, None);

    // #9649: Parent creates `issue_target` (will bind to child) and `issue_parent_secret` (unreached by child).
    let issue_target: Issue = serde_json::from_value(
        agent_call(
            &instance,
            &view,
            &parent,
            "AgentCreateIssue",
            json!({"title": "Shared target", "idempotency_key": "p-target"}),
        )
        .result
        .expect("create target")["issue"]
            .clone(),
    )
    .expect("decode target");
    let issue_parent_secret: Issue = serde_json::from_value(
        agent_call(
            &instance,
            &view,
            &parent,
            "AgentCreateIssue",
            json!({"title": "Parent secret blocker", "idempotency_key": "p-secret"}),
        )
        .result
        .expect("create secret")["issue"]
            .clone(),
    )
    .expect("decode secret");

    // #9649: Spawn real child session bound to `issue_target` via `AgentSpawnChild`.
    let spawned = agent_call(
        &instance,
        &view,
        &parent,
        "AgentSpawnChild",
        json!({
            "query": "s2b child worker",
            "idempotency_key": "spawn-child-1",
            "issue": issue_target.display_number,
        }),
    )
    .result
    .expect("AgentSpawnChild");
    let child_sid: Uuid = spawned["session_id"]
        .as_str()
        .expect("child session_id")
        .parse()
        .expect("child uuid");
    let child = wait_for_worker_turn(&instance, &view, child_sid, 1);

    // #9649: Child creates `issue_child_peer` (reached by BOTH child and parent).
    let issue_child_peer: Issue = serde_json::from_value(
        agent_call(
            &instance,
            &view,
            &child,
            "AgentCreateIssue",
            json!({"title": "Child peer", "idempotency_key": "c-peer"}),
        )
        .result
        .expect("create child peer")["issue"]
            .clone(),
    )
    .expect("decode child peer");

    // #9649: Parent adds dep seq 2 (`issue_target` -> `issue_parent_secret`, UNREACHED by child)
    // #9649: and dep seq 3 (`issue_target` -> `issue_child_peer`, REACHED by child).
    let dep_secret = agent_call(
        &instance,
        &view,
        &parent,
        "AgentSetIssueDependency",
        json!({
            "display_number": issue_target.display_number,
            "blocked_by_display_number": issue_parent_secret.display_number,
            "action": "add",
            "idempotency_key": "p-dep-secret",
        }),
    )
    .result
    .expect("parent add secret dep");
    assert_eq!(dep_secret["row_version"], 2);

    let dep_peer = agent_call(
        &instance,
        &view,
        &parent,
        "AgentSetIssueDependency",
        json!({
            "display_number": issue_target.display_number,
            "blocked_by_display_number": issue_child_peer.display_number,
            "action": "add",
            "idempotency_key": "p-dep-peer",
        }),
    )
    .result
    .expect("parent add child peer dep");
    assert_eq!(dep_peer["row_version"], 3);

    // #9649: Operator writes child's live bearer embedded inside a >80-char hex run into
    // #9649: `issue_target` (seq 4) to verify exhaustive whole-JSON bearer redaction on reads.
    let bearer_embedded = format!("00000000000000000000{}ffffffffffffffff", child.token);
    set_peer_cgroup(&view, "0::/\n");
    let op_upd: OperatorIssueMutationResultV1 = instance.client().read(
        "UpdateIssue",
        to_params(&UpdateIssueRequestV1 {
            project_id: proj_a,
            issue_id: issue_target.id,
            expected_row_version: 3,
            idempotency_key: "op-bearer-update".to_string(),
            patch: IssueContentPatchV2 {
                title: Some(format!("Shared target {bearer_embedded}")),
                body: Some(format!("Details {bearer_embedded}")),
                ..IssueContentPatchV2::default()
            },
        }),
    );
    assert_eq!(op_upd.issue.row_version, 4);

    // #9649: Child cannot read events on unreached operator Issue or parent's secret Issue.
    for target in [
        issue_unreached.display_number,
        issue_parent_secret.display_number,
    ] {
        let err = agent_call(
            &instance,
            &view,
            &child,
            "AgentListIssueEvents",
            json!({"display_number": target}),
        )
        .error
        .expect("unreached event read must fail");
        assert_eq!(refusal_code(&err), Some("issue_not_found"));
    }

    // #9649: Child reads `issue_target`: seq 2 (unreached peer) MUST be omitted, seq 3 MUST appear,
    // #9649: and child's live bearer MUST be redacted exhaustively across the entire JSON response.
    let child_events = agent_call(
        &instance,
        &view,
        &child,
        "AgentListIssueEvents",
        json!({"issue_id": issue_target.id}),
    )
    .result
    .expect("child list events");
    let child_json_str = serde_json::to_string(&child_events).expect("serialize child events");
    assert!(
        !child_json_str.contains(&issue_parent_secret.id.to_string()),
        "unreached peer UUID leaked in child events: {child_json_str}"
    );
    assert!(
        !child_json_str.contains(&child.token),
        "live child bearer leaked in child events: {child_json_str}"
    );
    assert!(
        child_json_str.contains("[REDACTED]"),
        "expected exhaustive redaction marker: {child_json_str}"
    );
    let decoded_child: Vec<IssueEventV1> =
        serde_json::from_value(child_events["events"].clone()).expect("decode child events");
    let child_seqs: Vec<i64> = decoded_child.iter().map(|e| e.sequence).collect();
    assert_eq!(child_seqs, vec![1, 3, 4]);
    assert_eq!(child_events["has_more"], false);
    assert!(child_events["next_after_sequence"].is_null());

    // #9649: Verify `limit: 1` pagination skips omitted seq 2 cleanly with accurate `has_more`.
    let p1 = agent_call(
        &instance,
        &view,
        &child,
        "AgentListIssueEvents",
        json!({"display_number": issue_target.display_number, "after_sequence": 0, "limit": 1}),
    )
    .result
    .expect("page 1");
    assert_eq!(p1["events"].as_array().unwrap().len(), 1);
    assert_eq!(p1["events"][0]["sequence"], 1);
    assert_eq!(p1["has_more"], true);
    assert_eq!(p1["next_after_sequence"], 1);

    let p2 = agent_call(
        &instance,
        &view,
        &child,
        "AgentListIssueEvents",
        json!({"display_number": issue_target.display_number, "after_sequence": 1, "limit": 1}),
    )
    .result
    .expect("page 2");
    assert_eq!(p2["events"].as_array().unwrap().len(), 1);
    assert_eq!(p2["events"][0]["sequence"], 3);
    assert_eq!(p2["has_more"], true);
    assert_eq!(p2["next_after_sequence"], 3);

    let p3 = agent_call(
        &instance,
        &view,
        &child,
        "AgentListIssueEvents",
        json!({"display_number": issue_target.display_number, "after_sequence": 3, "limit": 1}),
    )
    .result
    .expect("page 3");
    assert_eq!(p3["events"].as_array().unwrap().len(), 1);
    assert_eq!(p3["events"][0]["sequence"], 4);
    assert_eq!(p3["has_more"], false);
    assert!(p3["next_after_sequence"].is_null());

    // #9649: Parent reaches BOTH peers and sees all 4 events `[1, 2, 3, 4]` with bearer redacted.
    let parent_events = agent_call(
        &instance,
        &view,
        &parent,
        "AgentListIssueEvents",
        json!({"display_number": issue_target.display_number}),
    )
    .result
    .expect("parent list events");
    let parent_json_str = serde_json::to_string(&parent_events).expect("serialize parent events");
    assert!(!parent_json_str.contains(&child.token));
    let decoded_parent: Vec<IssueEventV1> =
        serde_json::from_value(parent_events["events"].clone()).expect("decode parent events");
    let parent_seqs: Vec<i64> = decoded_parent.iter().map(|e| e.sequence).collect();
    assert_eq!(parent_seqs, vec![1, 2, 3, 4]);

    // #9649: Archived audit read rule: creator (and parent controlling creator) CAN read events
    // #9649: on an archived Issue, while bound-only child gets uniform `issue_not_found`.
    agent_call(
        &instance,
        &view,
        &child,
        "AgentUpdateIssueStatus",
        json!({"display_number": issue_child_peer.display_number, "status": "Closed", "expected_row_version": 1, "idempotency_key": "c-close"}),
    )
    .result
    .expect("child close peer");
    agent_call(
        &instance,
        &view,
        &child,
        "AgentArchiveIssue",
        json!({"display_number": issue_child_peer.display_number, "expected_row_version": 2, "idempotency_key": "c-arch"}),
    )
    .result
    .expect("child archive peer");

    let child_arch_events = agent_call(
        &instance,
        &view,
        &child,
        "AgentListIssueEvents",
        json!({"display_number": issue_child_peer.display_number}),
    )
    .result
    .expect("creator reads archived events");
    let child_arch_ops: Vec<IssueEventOperationV1> =
        serde_json::from_value::<Vec<IssueEventV1>>(child_arch_events["events"].clone())
            .expect("decode archived events")
            .into_iter()
            .map(|e| e.operation)
            .collect();
    assert_eq!(
        child_arch_ops,
        vec![
            IssueEventOperationV1::Created,
            IssueEventOperationV1::StatusUpdated,
            IssueEventOperationV1::Archived,
        ]
    );
    let parent_arch_events = agent_call(
        &instance,
        &view,
        &parent,
        "AgentListIssueEvents",
        json!({"display_number": issue_child_peer.display_number}),
    )
    .result
    .expect("parent reads child's archived events");
    assert_eq!(parent_arch_events["events"].as_array().unwrap().len(), 3);

    // #9649: Parent closes & archives `issue_target` (bound-only for child); child now gets `issue_not_found`.
    agent_call(
        &instance,
        &view,
        &parent,
        "AgentUpdateIssueStatus",
        json!({"display_number": issue_target.display_number, "status": "Closed", "expected_row_version": 4, "idempotency_key": "p-close-target"}),
    )
    .result
    .expect("parent close target");
    agent_call(
        &instance,
        &view,
        &parent,
        "AgentArchiveIssue",
        json!({"display_number": issue_target.display_number, "expected_row_version": 5, "idempotency_key": "p-arch-target"}),
    )
    .result
    .expect("parent archive target");

    let bound_archived_err = agent_call(
        &instance,
        &view,
        &child,
        "AgentListIssueEvents",
        json!({"display_number": issue_target.display_number}),
    )
    .error
    .expect("child cannot read archived bound-only Issue events");
    assert_eq!(refusal_code(&bound_archived_err), Some("issue_not_found"));

    let parent_target_events = agent_call(
        &instance,
        &view,
        &parent,
        "AgentListIssueEvents",
        json!({"display_number": issue_target.display_number}),
    )
    .result
    .expect("parent reads own archived target events");
    assert_eq!(parent_target_events["events"].as_array().unwrap().len(), 6);

    release_worker(&instance, &view, &child);
    release_worker(&instance, &view, &parent);
    assert!(instance.stop().success());
}

// #9649: Test `AgentArchiveIssue` and `AgentRestoreIssue` CreatorReach vs bound-only vs unreached
// #9649: isolation, terminal-only gating, CAS, pre-archive/CAS replay across retired bearers,
// #9649: whole-JSON bearer redaction, `IssueBoardChanged`, and archive -> restore -> re-read round-trip.
#[cfg(target_os = "linux")]
#[test]
fn archive_and_restore_enforce_creator_reach_terminal_cas_retired_bearer_replay_and_roundtrip() {
    let root = disk_scratch();
    let repo_a = repository(&root.path().join("repo-a"));
    let repo_b = repository(&root.path().join("repo-b"));
    let (mut instance, view) = with_peer_cgroup(root.path(), "daemon-s2b-archive");
    instance.install_provider(S2B_PROVIDER);
    run_unfenced(&instance, &view);

    let proj_a = seed_project(&instance, "alpha", &repo_a);
    let proj_b = seed_project(&instance, "beta", &repo_b);

    let op_bound = create_operator_issue(&instance, &view, proj_a, "Op bound", "b", "op-b");
    let op_unreached = create_operator_issue(&instance, &view, proj_a, "Op unreached", "u", "op-u");
    let op_arch_unreached =
        create_operator_issue(&instance, &view, proj_a, "Op arch unreached", "a", "op-au");
    let op_foreign = create_operator_issue(&instance, &view, proj_b, "Op foreign", "f", "op-f");

    // #9649: Close `op_bound`, `op_unreached`, and close+archive `op_arch_unreached` as operator.
    set_peer_cgroup(&view, "0::/\n");
    for (id, key) in [
        (op_bound.id, "op-cl-b"),
        (op_unreached.id, "op-cl-u"),
        (op_arch_unreached.id, "op-cl-au"),
    ] {
        let _: OperatorIssueMutationResultV1 = instance.client().read(
            "UpdateIssueStatusV2",
            to_params(&UpdateIssueStatusV2RequestV1 {
                project_id: proj_a,
                issue_id: id,
                status: IssueStatus::Closed,
                expected_row_version: 1,
                idempotency_key: key.to_string(),
            }),
        );
    }
    let _: OperatorIssueMutationResultV1 = instance.client().read(
        "ArchiveIssue",
        to_params(&ArchiveIssueRequestV1 {
            project_id: proj_a,
            issue_id: op_arch_unreached.id,
            expected_row_version: 2,
            idempotency_key: "op-ar-au".to_string(),
        }),
    );

    let worker = launch_live_worker(
        &instance,
        &view,
        proj_a,
        &repo_a,
        Some(json!(op_bound.display_number)),
    );

    // #9649: Unreached active, unreached archived, foreign-project, and missing Issues ALL return
    // #9649: uniform `issue_not_found` for both `AgentArchiveIssue` and `AgentRestoreIssue`.
    for verb in ["AgentArchiveIssue", "AgentRestoreIssue"] {
        for (label, selector) in [
            (
                "unreached active",
                json!({"display_number": op_unreached.display_number, "expected_row_version": 2, "idempotency_key": "p1"}),
            ),
            (
                "unreached archived",
                json!({"display_number": op_arch_unreached.display_number, "expected_row_version": 3, "idempotency_key": "p2"}),
            ),
            (
                "foreign project",
                json!({"issue_id": op_foreign.id, "expected_row_version": 1, "idempotency_key": "p3"}),
            ),
            (
                "missing",
                json!({"display_number": 999999, "expected_row_version": 1, "idempotency_key": "p4"}),
            ),
        ] {
            let err = agent_call(&instance, &view, &worker, verb, selector)
                .error
                .unwrap_or_else(|| panic!("{verb} {label} must fail"));
            assert_eq!(
                refusal_code(&err),
                Some("issue_not_found"),
                "{verb} {label}"
            );
        }
    }

    // #9649: Unarchived bound-only Issue returns explicit creator-required refusal on BOTH
    // #9649: archive & restore; once archived, bound non-creator receives uniform `issue_not_found`
    // #9649: on BOTH archive & restore so archived Issue existence never leaks (Blocker 1).
    let arch_bound_err = agent_call(
        &instance,
        &view,
        &worker,
        "AgentArchiveIssue",
        json!({"display_number": op_bound.display_number, "expected_row_version": 2, "idempotency_key": "ab-1"}),
    )
    .error
    .expect("unarchived bound archive refused");
    assert_eq!(
        refusal_code(&arch_bound_err),
        Some(ISSUE_ARCHIVE_REQUIRES_CREATOR)
    );
    let rest_unarch_bound_err = agent_call(
        &instance,
        &view,
        &worker,
        "AgentRestoreIssue",
        json!({"display_number": op_bound.display_number, "expected_row_version": 2, "idempotency_key": "rb-unarch-1"}),
    )
    .error
    .expect("unarchived bound restore refused");
    assert_eq!(
        refusal_code(&rest_unarch_bound_err),
        Some(ISSUE_RESTORE_REQUIRES_CREATOR)
    );

    set_peer_cgroup(&view, "0::/\n");
    let _: OperatorIssueMutationResultV1 = instance.client().read(
        "ArchiveIssue",
        to_params(&ArchiveIssueRequestV1 {
            project_id: proj_a,
            issue_id: op_bound.id,
            expected_row_version: 2,
            idempotency_key: "op-ar-b".to_string(),
        }),
    );
    for (verb, key) in [
        ("AgentArchiveIssue", "ab-archived-1"),
        ("AgentRestoreIssue", "rb-archived-1"),
    ] {
        let archived_bound_err = agent_call(
            &instance,
            &view,
            &worker,
            verb,
            json!({"display_number": op_bound.display_number, "expected_row_version": 3, "idempotency_key": key}),
        )
        .error
        .unwrap_or_else(|| panic!("archived bound {verb} must fail"));
        assert_eq!(
            refusal_code(&archived_bound_err),
            Some("issue_not_found"),
            "archived bound non-creator {verb} must return uniform issue_not_found"
        );
    }

    // #9649: Create own Issue: enforce terminal-only archive & archived-only restore & CAS.
    let own: Issue = serde_json::from_value(
        agent_call(
            &instance,
            &view,
            &worker,
            "AgentCreateIssue",
            json!({"title": "Own lifecycle issue", "idempotency_key": "own-c1"}),
        )
        .result
        .expect("create own")["issue"]
            .clone(),
    )
    .expect("decode own");

    let not_term_open = agent_call(
        &instance,
        &view,
        &worker,
        "AgentArchiveIssue",
        json!({"display_number": own.display_number, "expected_row_version": 1, "idempotency_key": "nt-1"}),
    )
    .error
    .expect("open archive refused");
    assert_eq!(refusal_code(&not_term_open), Some(ISSUE_NOT_TERMINAL));

    let not_arch_err = agent_call(
        &instance,
        &view,
        &worker,
        "AgentRestoreIssue",
        json!({"display_number": own.display_number, "expected_row_version": 1, "idempotency_key": "na-1"}),
    )
    .error
    .expect("unarchived restore refused");
    assert_eq!(refusal_code(&not_arch_err), Some(ISSUE_NOT_ARCHIVED));

    agent_call(
        &instance,
        &view,
        &worker,
        "AgentUpdateIssueStatus",
        json!({"display_number": own.display_number, "status": "InProgress", "expected_row_version": 1, "idempotency_key": "own-ip"}),
    )
    .result
    .expect("in progress");
    let not_term_ip = agent_call(
        &instance,
        &view,
        &worker,
        "AgentArchiveIssue",
        json!({"display_number": own.display_number, "expected_row_version": 2, "idempotency_key": "nt-2"}),
    )
    .error
    .expect("in-progress archive refused");
    assert_eq!(refusal_code(&not_term_ip), Some(ISSUE_NOT_TERMINAL));

    // #9649: Operator writes live bearer into active `own.body` (row_version 2 -> 3) BEFORE closing
    // #9649: to verify whole-JSON bearer redaction on archive response & zero plaintext in `daemon_settings`.
    set_peer_cgroup(&view, "0::/\n");
    let _: OperatorIssueMutationResultV1 = instance.client().read(
        "UpdateIssue",
        to_params(&UpdateIssueRequestV1 {
            project_id: proj_a,
            issue_id: own.id,
            expected_row_version: 2,
            idempotency_key: "op-inject-bearer".to_string(),
            patch: IssueContentPatchV2 {
                body: Some(format!("bearer-in-body:{}", worker.token)),
                ..IssueContentPatchV2::default()
            },
        }),
    );

    agent_call(
        &instance,
        &view,
        &worker,
        "AgentUpdateIssueStatus",
        json!({"display_number": own.display_number, "status": "Closed", "expected_row_version": 3, "idempotency_key": "own-cl"}),
    )
    .result
    .expect("closed");

    let stale_arch = agent_call(
        &instance,
        &view,
        &worker,
        "AgentArchiveIssue",
        json!({"display_number": own.display_number, "expected_row_version": 3, "idempotency_key": "stale-1"}),
    )
    .error
    .expect("stale archive CAS");
    assert_eq!(refusal_code(&stale_arch), Some("stale_row_version"));

    let mut sub = subscribe_board_events(&instance, &view);
    let arch_key_with_bearer = format!("archive-key-{}", worker.token);
    let archived = agent_call(
        &instance,
        &view,
        &worker,
        "AgentArchiveIssue",
        json!({"display_number": own.display_number, "expected_row_version": 4, "idempotency_key": arch_key_with_bearer}),
    )
    .result
    .expect("archive own");
    assert_eq!(archived["deduplicated"], false);
    assert_eq!(archived["row_version"], 5);
    assert!(archived["archived_at"].is_string());
    let arch_json = serde_json::to_string(&archived).expect("serialize archive result");
    assert!(!arch_json.contains(&worker.token));
    assert!(arch_json.contains("[REDACTED]"));
    wait_for_issue_board_changed(&mut sub, proj_a);

    // #9649: Verify zero live turn-1 bearer plaintext in `daemon_settings` OR any session-authored
    // #9649: `issue_events` row (`request_json`, `result_json`, or `idempotency_key`) across
    // #9649: `set_issue_dependency`, `update_issue_status`, `archive_issue`, and `restore_issue` (Blocker 3).
    let live_bearer_issue: Issue = serde_json::from_value(
        agent_call(
            &instance,
            &view,
            &worker,
            "AgentCreateIssue",
            json!({"title": "Live bearer event audit target", "idempotency_key": "lb-c1"}),
        )
        .result
        .expect("create live_bearer_issue")["issue"]
            .clone(),
    )
    .expect("decode live_bearer_issue");
    let live_bearer_blocker: Issue = serde_json::from_value(
        agent_call(
            &instance,
            &view,
            &worker,
            "AgentCreateIssue",
            json!({"title": "Live bearer dep blocker", "idempotency_key": "lb-c2"}),
        )
        .result
        .expect("create live_bearer_blocker")["issue"]
            .clone(),
    )
    .expect("decode live_bearer_blocker");
    set_peer_cgroup(&view, "0::/\n");
    let _: OperatorIssueMutationResultV1 = instance.client().read(
        "UpdateIssue",
        to_params(&UpdateIssueRequestV1 {
            project_id: proj_a,
            issue_id: live_bearer_issue.id,
            expected_row_version: 1,
            idempotency_key: "op-inject-lb".to_string(),
            patch: IssueContentPatchV2 {
                body: Some(format!(
                    "00000000000000000000{}ffffffffffffffff",
                    worker.token
                )),
                ..IssueContentPatchV2::default()
            },
        }),
    );
    // #9649: Run dep add (2->3), close (3->4), archive (4->5), and restore (5->6) while `worker.token` is LIVE.
    agent_call(
        &instance,
        &view,
        &worker,
        "AgentSetIssueDependency",
        json!({
            "display_number": live_bearer_issue.display_number,
            "blocked_by_display_number": live_bearer_blocker.display_number,
            "action": "add",
            "idempotency_key": format!("lb-dep-{}", worker.token),
        }),
    )
    .result
    .expect("live bearer set_issue_dependency");
    agent_call(
        &instance,
        &view,
        &worker,
        "AgentUpdateIssueStatus",
        json!({
            "display_number": live_bearer_issue.display_number,
            "status": "Closed",
            "expected_row_version": 3,
            "idempotency_key": "lb-close",
        }),
    )
    .result
    .expect("live bearer close");
    agent_call(
        &instance,
        &view,
        &worker,
        "AgentArchiveIssue",
        json!({
            "display_number": live_bearer_issue.display_number,
            "expected_row_version": 4,
            "idempotency_key": format!("lb-arch-{}", worker.token),
        }),
    )
    .result
    .expect("live bearer archive");
    agent_call(
        &instance,
        &view,
        &worker,
        "AgentRestoreIssue",
        json!({
            "display_number": live_bearer_issue.display_number,
            "expected_row_version": 5,
            "idempotency_key": format!("lb-rest-{}", worker.token),
        }),
    )
    .result
    .expect("live bearer restore");

    // #9649: Verify `AgentGetIssue` and `AgentListIssues` after `AgentRestoreIssue` return
    // #9649: `[REDACTED]` and zero live bearer plaintext.
    let get_restored = agent_call(
        &instance,
        &view,
        &worker,
        "AgentGetIssue",
        json!({"display_number": live_bearer_issue.display_number}),
    )
    .result
    .expect("AgentGetIssue after restore");
    let get_restored_json = serde_json::to_string(&get_restored).expect("serialize get_restored");
    assert!(
        !get_restored_json.contains(&worker.token),
        "AgentGetIssue leaked live turn-1 bearer: {get_restored_json}"
    );
    assert!(
        get_restored_json.contains("[REDACTED]"),
        "AgentGetIssue missing [REDACTED] marker: {get_restored_json}"
    );

    let list_restored = agent_call(
        &instance,
        &view,
        &worker,
        "AgentListIssues",
        json!({"title_contains": "Live bearer event audit target"}),
    )
    .result
    .expect("AgentListIssues after restore");
    let list_restored_json =
        serde_json::to_string(&list_restored).expect("serialize list_restored");
    assert!(
        !list_restored_json.contains(&worker.token),
        "AgentListIssues leaked live turn-1 bearer: {list_restored_json}"
    );
    assert!(
        list_restored_json.contains("[REDACTED]"),
        "AgentListIssues missing [REDACTED] marker: {list_restored_json}"
    );

    // #9649: Verify ZERO live turn-1 bearer plaintext across ALL SQLite rows in `issues`,
    // #9649: `issue_handoffs`, `issue_events` (both operator AND session!), and `daemon_settings`.
    {
        let db = instance.home.join(rsi_common::identity::DB_FILENAME);
        let store = Store::open_seed(&db).expect("open seed.db");
        let issues_leaks: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM issues \
                 WHERE instr(title, ?1) > 0 \
                    OR instr(body, ?1) > 0 \
                    OR instr(labels, ?1) > 0 \
                    OR instr(COALESCE(assignee, ''), ?1) > 0",
                params![&worker.token],
                |row| row.get(0),
            )
            .expect("check issues table leaks");
        assert_eq!(issues_leaks, 0, "issues table leaked live turn-1 bearer");
        let handoff_leaks: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM issue_handoffs WHERE instr(body, ?1) > 0",
                params![&worker.token],
                |row| row.get(0),
            )
            .expect("check issue_handoffs table leaks");
        assert_eq!(
            handoff_leaks, 0,
            "issue_handoffs table leaked live turn-1 bearer"
        );
        let ds_leaks: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM daemon_settings WHERE instr(key, ?1) > 0 OR instr(value, ?1) > 0",
                params![&worker.token],
                |row| row.get(0),
            )
            .expect("check daemon_settings turn-1");
        assert_eq!(ds_leaks, 0, "daemon_settings leaked live turn-1 bearer");
        let ev_leaks: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM issue_events \
                 WHERE instr(request_json, ?1) > 0 \
                    OR instr(result_json, ?1) > 0 \
                    OR instr(COALESCE(idempotency_key, ''), ?1) > 0",
                params![&worker.token],
                |row| row.get(0),
            )
            .expect("check all issue_events raw JSON leaks");
        assert_eq!(
            ev_leaks, 0,
            "issue_events (operator or session) leaked live turn-1 bearer into request_json/result_json/idempotency_key"
        );
    }

    // #9649: Defense-in-depth read-side redaction test: directly seed a live bearer into SQLite
    // #9649: `issues` and `issue_handoffs` and prove `AgentGetIssue` + `AgentListIssues` redact
    // #9649: exhaustively AND `title_contains`/`labels` filters cannot oracle-probe live bearers.
    {
        let direct_issue: Issue = serde_json::from_value(
            agent_call(
                &instance,
                &view,
                &worker,
                "AgentCreateIssue",
                json!({"title": "Direct SQLite bearer probe", "idempotency_key": "direct-db-c1"}),
            )
            .result
            .expect("create direct_issue")["issue"]
                .clone(),
        )
        .expect("decode direct_issue");
        let embedded = format!("00000000000000000000{}ffffffffffffffff", worker.token);
        let db = instance.home.join(rsi_common::identity::DB_FILENAME);
        {
            let store = Store::open_seed(&db).expect("open seed.db for direct injection");
            let labels_json =
                serde_json::to_string(&vec![format!("lbl-{embedded}")]).expect("serialize labels");
            store
                .conn
                .execute(
                    "UPDATE issues SET title = ?1, body = ?2, labels = ?3 WHERE id = ?4",
                    params![
                        format!("Direct title {embedded}"),
                        format!("Direct body {embedded}"),
                        labels_json,
                        direct_issue.id.to_string(),
                    ],
                )
                .expect("inject live bearer directly into issues row");
            store
                .conn
                .execute(
                    "INSERT INTO issue_handoffs \
                     (issue_id, sequence, project_id, author_session_id, idempotency_key, body, created_at) \
                     VALUES (?1, 1, ?2, ?3, 'direct-h1', ?4, ?5)",
                    params![
                        direct_issue.id.to_string(),
                        proj_a.to_string(),
                        worker.session_id.to_string(),
                        format!("Handoff secret {embedded}"),
                        Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
                    ],
                )
                .expect("inject live bearer directly into issue_handoffs row");
        }
        let get_direct = agent_call(
            &instance,
            &view,
            &worker,
            "AgentGetIssue",
            json!({"display_number": direct_issue.display_number}),
        )
        .result
        .expect("AgentGetIssue on direct-injected row");
        let get_direct_json = serde_json::to_string(&get_direct).expect("serialize get_direct");
        assert!(
            !get_direct_json.contains(&worker.token),
            "AgentGetIssue leaked SQLite-seeded live bearer: {get_direct_json}"
        );
        assert!(
            get_direct["title"]
                .as_str()
                .unwrap_or("")
                .contains("[REDACTED]"),
            "AgentGetIssue flattened title missing [REDACTED]: {get_direct_json}"
        );
        assert!(
            get_direct["body"]
                .as_str()
                .unwrap_or("")
                .contains("[REDACTED]"),
            "AgentGetIssue flattened body missing [REDACTED]: {get_direct_json}"
        );
        assert!(
            get_direct["handoffs"][0]["body"]
                .as_str()
                .unwrap_or("")
                .contains("[REDACTED]"),
            "AgentGetIssue handoff body missing [REDACTED]: {get_direct_json}"
        );

        let oracle_title = agent_call(
            &instance,
            &view,
            &worker,
            "AgentListIssues",
            json!({"title_contains": &worker.token[..16]}),
        )
        .result
        .expect("AgentListIssues title oracle check");
        assert_eq!(
            oracle_title["issues"].as_array().unwrap().len(),
            0,
            "AgentListIssues title_contains must not match live bearer plaintext"
        );
        let list_direct = agent_call(
            &instance,
            &view,
            &worker,
            "AgentListIssues",
            json!({"title_contains": "Direct title"}),
        )
        .result
        .expect("AgentListIssues direct redacted");
        let list_direct_json = serde_json::to_string(&list_direct).expect("serialize list_direct");
        assert_eq!(list_direct["issues"].as_array().unwrap().len(), 1);
        assert!(
            !list_direct_json.contains(&worker.token),
            "AgentListIssues leaked SQLite-seeded live bearer: {list_direct_json}"
        );
        assert!(list_direct_json.contains("[REDACTED]"));
        // #9649: Clean up direct SQLite `issues` row (`issue_handoffs` is append-only).
        {
            let store = Store::open_seed(&db).expect("open seed.db for cleanup");
            store
                .conn
                .execute(
                    "UPDATE issues SET title = 'Direct cleaned', body = 'cleaned', labels = '[]' WHERE id = ?1",
                    params![direct_issue.id.to_string()],
                )
                .expect("clean direct issues row");
        }
    }

    // #9649: Archived Issue disappears from unarchived `AgentGetIssue` / `AgentListIssues`.
    let get_arch_err = agent_call(
        &instance,
        &view,
        &worker,
        "AgentGetIssue",
        json!({"display_number": own.display_number}),
    )
    .error
    .expect("archived issue hidden from AgentGetIssue");
    assert_eq!(refusal_code(&get_arch_err), Some("issue_not_found"));

    // #9649: Same-turn exact replay succeeds (`deduplicated: true`) BEFORE archived_at / CAS.
    let arch_replay_t1 = agent_call(
        &instance,
        &view,
        &worker,
        "AgentArchiveIssue",
        json!({"issue_id": own.id, "expected_row_version": 4, "idempotency_key": arch_key_with_bearer}),
    )
    .result
    .expect("same-turn archive replay");
    assert_eq!(arch_replay_t1["deduplicated"], true);
    assert_eq!(arch_replay_t1["row_version"], 5);

    // #9649: Mismatched digest with same key -> `idempotency_conflict`; fresh key -> `issue_already_archived`.
    let arch_conflict = agent_call(
        &instance,
        &view,
        &worker,
        "AgentArchiveIssue",
        json!({"display_number": own.display_number, "expected_row_version": 5, "idempotency_key": arch_key_with_bearer}),
    )
    .error
    .expect("archive conflict");
    assert_eq!(refusal_code(&arch_conflict), Some("idempotency_conflict"));

    let already_arch = agent_call(
        &instance,
        &view,
        &worker,
        "AgentArchiveIssue",
        json!({"display_number": own.display_number, "expected_row_version": 5, "idempotency_key": "arch-fresh-key"}),
    )
    .error
    .expect("already archived");
    assert_eq!(refusal_code(&already_arch), Some(ISSUE_ALREADY_ARCHIVED));

    // #9649: Retire turn-1 bearer and verify turn-2 replay of `arch_key_with_bearer` succeeds!
    release_worker(&instance, &view, &worker);
    let worker_t2 = continue_worker_turn(&instance, &view, &worker);
    assert_ne!(worker_t2.token, worker.token);
    let arch_replay_t2 = agent_call(
        &instance,
        &view,
        &worker_t2,
        "AgentArchiveIssue",
        json!({"display_number": own.display_number, "expected_row_version": 4, "idempotency_key": arch_key_with_bearer}),
    )
    .result
    .expect("retired-bearer archive replay on turn 2");
    assert_eq!(arch_replay_t2["deduplicated"], true);
    assert_eq!(arch_replay_t2["row_version"], 5);

    // #9649: Stale CAS on restore -> `stale_row_version`, then valid restore -> round-trip re-read!
    let stale_rest = agent_call(
        &instance,
        &view,
        &worker_t2,
        "AgentRestoreIssue",
        json!({"display_number": own.display_number, "expected_row_version": 4, "idempotency_key": "stale-r1"}),
    )
    .error
    .expect("stale restore CAS");
    assert_eq!(refusal_code(&stale_rest), Some("stale_row_version"));

    let rest_key_with_bearer = format!("restore-key-{}", worker_t2.token);
    let restored = agent_call(
        &instance,
        &view,
        &worker_t2,
        "AgentRestoreIssue",
        json!({"display_number": own.display_number, "expected_row_version": 5, "idempotency_key": rest_key_with_bearer}),
    )
    .result
    .expect("restore own");
    assert_eq!(restored["deduplicated"], false);
    assert_eq!(restored["row_version"], 6);
    assert!(restored["archived_at"].is_null());
    wait_for_issue_board_changed(&mut sub, proj_a);

    // #9649: Exact restore replay returns `deduplicated: true` even after `archived_at` is NULL.
    let rest_replay = agent_call(
        &instance,
        &view,
        &worker_t2,
        "AgentRestoreIssue",
        json!({"issue_id": own.id, "expected_row_version": 5, "idempotency_key": rest_key_with_bearer}),
    )
    .result
    .expect("restore replay");
    assert_eq!(rest_replay["deduplicated"], true);
    assert_eq!(rest_replay["row_version"], 6);

    // #9649: Fresh restore key on already-restored Issue -> `issue_not_archived`.
    let rest_again = agent_call(
        &instance,
        &view,
        &worker_t2,
        "AgentRestoreIssue",
        json!({"display_number": own.display_number, "expected_row_version": 6, "idempotency_key": "rest-fresh"}),
    )
    .error
    .expect("not archived");
    assert_eq!(refusal_code(&rest_again), Some(ISSUE_NOT_ARCHIVED));

    // #9649: Re-read restored Issue via `AgentGetIssue` and inspect full audit history via `AgentListIssueEvents`.
    let reread: AgentGetIssueResultV1 = serde_json::from_value(
        agent_call(
            &instance,
            &view,
            &worker_t2,
            "AgentGetIssue",
            json!({"display_number": own.display_number}),
        )
        .result
        .expect("re-read restored issue"),
    )
    .expect("decode reread");
    assert_eq!(reread.issue.row_version, 6);
    assert!(reread.issue.archived_at.is_none());

    let evs = agent_call(
        &instance,
        &view,
        &worker_t2,
        "AgentListIssueEvents",
        json!({"display_number": own.display_number}),
    )
    .result
    .expect("list full events");
    let ops: Vec<IssueEventOperationV1> =
        serde_json::from_value::<Vec<IssueEventV1>>(evs["events"].clone())
            .expect("decode full events")
            .into_iter()
            .map(|e| e.operation)
            .collect();
    assert_eq!(
        ops,
        vec![
            IssueEventOperationV1::Created,
            IssueEventOperationV1::StatusUpdated,
            IssueEventOperationV1::ContentUpdated,
            IssueEventOperationV1::StatusUpdated,
            IssueEventOperationV1::Archived,
            IssueEventOperationV1::Restored,
        ]
    );

    // #9649: Verify Cancelled terminal status can also be archived cleanly.
    let cancelled: Issue = serde_json::from_value(
        agent_call(
            &instance,
            &view,
            &worker_t2,
            "AgentCreateIssue",
            json!({"title": "Cancelled issue", "idempotency_key": "can-c1"}),
        )
        .result
        .expect("create cancelled")["issue"]
            .clone(),
    )
    .expect("decode cancelled");
    agent_call(
        &instance,
        &view,
        &worker_t2,
        "AgentUpdateIssueStatus",
        json!({"display_number": cancelled.display_number, "status": "Cancelled", "expected_row_version": 1, "idempotency_key": "can-st"}),
    )
    .result
    .expect("cancel issue");
    let arch_cancelled = agent_call(
        &instance,
        &view,
        &worker_t2,
        "AgentArchiveIssue",
        json!({"display_number": cancelled.display_number, "expected_row_version": 2, "idempotency_key": "can-arch"}),
    )
    .result
    .expect("archive cancelled");
    assert!(arch_cancelled["archived_at"].is_string());

    // #9649: Verify zero live turn-2 bearer plaintext stored in `daemon_settings` or `issue_events.idempotency_key`,
    // #9649: and zero turn-1 bearer plaintext in any `daemon_settings.key` or `issue_events.idempotency_key`.
    {
        let db = instance.home.join(rsi_common::identity::DB_FILENAME);
        let store = Store::open_seed(&db).expect("open seed.db");
        let ds_t2_leaks: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM daemon_settings WHERE instr(key, ?1) > 0 OR instr(value, ?1) > 0",
                params![&worker_t2.token],
                |row| row.get(0),
            )
            .expect("check daemon_settings turn-2");
        assert_eq!(ds_t2_leaks, 0, "daemon_settings leaked live turn-2 bearer");
        for tok in [&worker.token, &worker_t2.token] {
            let key_leaks: i64 = store
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM daemon_settings WHERE instr(key, ?1) > 0",
                    params![tok],
                    |row| row.get(0),
                )
                .expect("check daemon_settings keys");
            assert_eq!(
                key_leaks, 0,
                "daemon_settings.key leaked raw idempotency bearer"
            );
            let ev_leaks: i64 = store
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM issue_events WHERE instr(COALESCE(idempotency_key, ''), ?1) > 0",
                    params![tok],
                    |row| row.get(0),
                )
                .expect("check issue_events idempotency_key");
            assert_eq!(ev_leaks, 0, "issue_events.idempotency_key leaked bearer");
        }
    }

    release_worker(&instance, &view, &worker_t2);
    assert!(instance.stop().success());
}

// #9649: Regression test for Blocker 2 — `AgentListIssueEvents` must omit `MoveIssue`
// #9649: (`request.board_move`) events whose `after_issue_id` or `before_issue_id` names
// #9649: an unreached neighbor Issue BEFORE `limit` / `has_more` / `next_after_sequence`,
// #9649: while keeping `MoveIssue` events whose neighbor IS reached by the caller.
#[cfg(target_os = "linux")]
#[test]
fn list_issue_events_omits_board_moved_events_referencing_unreached_neighbors() {
    let root = disk_scratch();
    let repo_a = repository(&root.path().join("repo-a"));
    let (mut instance, view) = with_peer_cgroup(root.path(), "daemon-s2b-board-move");
    instance.install_provider(S2B_PROVIDER);
    run_unfenced(&instance, &view);

    let proj_a = seed_project(&instance, "alpha", &repo_a);
    let unreached_a =
        create_operator_issue(&instance, &view, proj_a, "Unreached top", "ua", "op-ua");
    let unreached_b =
        create_operator_issue(&instance, &view, proj_a, "Unreached bottom", "ub", "op-ub");

    // #9649: Launch unbound worker and create two `priority: 2` Ready cards (`own_neighbor`,
    // #9649: `own_target`) matching operator-created `unreached_a`/`unreached_b` (also `priority: 2`,
    // #9649: Ready column) so operator `MoveIssue` within Ready succeeds against all 4 cards.
    let worker = launch_live_worker(&instance, &view, proj_a, &repo_a, None);
    let own_neighbor: Issue = serde_json::from_value(
        agent_call(
            &instance,
            &view,
            &worker,
            "AgentCreateIssue",
            json!({"title": "Worker reached neighbor", "priority": 2, "idempotency_key": "wn-1"}),
        )
        .result
        .expect("create own_neighbor")["issue"]
            .clone(),
    )
    .expect("decode own_neighbor");
    let own_target: Issue = serde_json::from_value(
        agent_call(
            &instance,
            &view,
            &worker,
            "AgentCreateIssue",
            json!({"title": "Worker card", "priority": 2, "idempotency_key": "wt-1"}),
        )
        .result
        .expect("create own_target")["issue"]
            .clone(),
    )
    .expect("decode own_target");

    // #9649: Seq 2 — operator moves `own_target` after `unreached_a` (must be hidden from worker).
    set_peer_cgroup(&view, "0::/\n");
    let m1: MoveIssueResultV1 = instance.client().read(
        "MoveIssue",
        to_params(&MoveIssueRequestV1 {
            project_id: proj_a,
            issue_id: own_target.id,
            expected_row_version: 1,
            idempotency_key: "move-unreached-after".to_string(),
            to: IssueBoardMoveTargetV1::Ready,
            after_issue_id: Some(unreached_a.id),
            before_issue_id: None,
        }),
    );
    assert_eq!(m1.mutation.issue.row_version, 2);

    // #9649: Seq 3 — visible worker title update.
    agent_call(
        &instance,
        &view,
        &worker,
        "AgentUpdateIssue",
        json!({
            "display_number": own_target.display_number,
            "expected_row_version": 2,
            "idempotency_key": "upd-visible-3",
            "title": "Worker card updated",
        }),
    )
    .result
    .expect("visible update seq 3");

    // #9649: Seq 4 — operator moves `own_target` before `unreached_b` (must be hidden from worker).
    set_peer_cgroup(&view, "0::/\n");
    let m2: MoveIssueResultV1 = instance.client().read(
        "MoveIssue",
        to_params(&MoveIssueRequestV1 {
            project_id: proj_a,
            issue_id: own_target.id,
            expected_row_version: 3,
            idempotency_key: "move-unreached-before".to_string(),
            to: IssueBoardMoveTargetV1::Ready,
            after_issue_id: None,
            before_issue_id: Some(unreached_b.id),
        }),
    );
    assert_eq!(m2.mutation.issue.row_version, 4);

    // #9649: Seq 5 — operator moves `own_target` after `own_neighbor` (REACHED -> visible!).
    set_peer_cgroup(&view, "0::/\n");
    let m3: MoveIssueResultV1 = instance.client().read(
        "MoveIssue",
        to_params(&MoveIssueRequestV1 {
            project_id: proj_a,
            issue_id: own_target.id,
            expected_row_version: 4,
            idempotency_key: "move-reached-after".to_string(),
            to: IssueBoardMoveTargetV1::Ready,
            after_issue_id: Some(own_neighbor.id),
            before_issue_id: None,
        }),
    );
    assert_eq!(m3.mutation.issue.row_version, 5);

    // #9649: Seq 6 — trailing hidden `MoveIssue` referencing `unreached_a` (must not cause phantom has_more).
    set_peer_cgroup(&view, "0::/\n");
    let m4: MoveIssueResultV1 = instance.client().read(
        "MoveIssue",
        to_params(&MoveIssueRequestV1 {
            project_id: proj_a,
            issue_id: own_target.id,
            expected_row_version: 5,
            idempotency_key: "move-unreached-trailing".to_string(),
            to: IssueBoardMoveTargetV1::Ready,
            after_issue_id: Some(unreached_a.id),
            before_issue_id: None,
        }),
    );
    assert_eq!(m4.mutation.issue.row_version, 6);

    // #9649: Full read returns strictly `[1, 3, 5]` and leaks ZERO unreached neighbor UUIDs.
    let all = agent_call(
        &instance,
        &view,
        &worker,
        "AgentListIssueEvents",
        json!({"display_number": own_target.display_number}),
    )
    .result
    .expect("list board move events");
    let raw_json = serde_json::to_string(&all).expect("serialize events");
    assert!(
        !raw_json.contains(&unreached_a.id.to_string()),
        "unreached after_issue_id leaked: {raw_json}"
    );
    assert!(
        !raw_json.contains(&unreached_b.id.to_string()),
        "unreached before_issue_id leaked: {raw_json}"
    );
    let seqs: Vec<i64> = serde_json::from_value::<Vec<IssueEventV1>>(all["events"].clone())
        .expect("decode events")
        .into_iter()
        .map(|e| e.sequence)
        .collect();
    assert_eq!(seqs, vec![1, 3, 5]);
    assert_eq!(all["has_more"], false);
    assert!(all["next_after_sequence"].is_null());

    // #9649: Verify `limit: 1` pagination skips hidden seqs 2, 4, and trailing 6 accurately.
    let p1 = agent_call(
        &instance,
        &view,
        &worker,
        "AgentListIssueEvents",
        json!({"display_number": own_target.display_number, "after_sequence": 0, "limit": 1}),
    )
    .result
    .expect("p1");
    assert_eq!(p1["events"][0]["sequence"], 1);
    assert_eq!(p1["has_more"], true);
    assert_eq!(p1["next_after_sequence"], 1);

    let p2 = agent_call(
        &instance,
        &view,
        &worker,
        "AgentListIssueEvents",
        json!({"display_number": own_target.display_number, "after_sequence": 1, "limit": 1}),
    )
    .result
    .expect("p2");
    assert_eq!(p2["events"][0]["sequence"], 3);
    assert_eq!(p2["has_more"], true);
    assert_eq!(p2["next_after_sequence"], 3);

    let p3 = agent_call(
        &instance,
        &view,
        &worker,
        "AgentListIssueEvents",
        json!({"display_number": own_target.display_number, "after_sequence": 3, "limit": 1}),
    )
    .result
    .expect("p3");
    assert_eq!(p3["events"][0]["sequence"], 5);
    assert_eq!(p3["has_more"], false);
    assert!(p3["next_after_sequence"].is_null());

    release_worker(&instance, &view, &worker);
    assert!(instance.stop().success());
}

// #9649: Probe whether `daemon.store` is currently held by a parked write handler WITHOUT
// #9649: mutating the peer cgroup view: while `worker.token` is live, `authority::admit` calls
// #9649: `daemon.read(...)` after `TokenRegistry::lookup`, so a short read timeout hits
// #9649: `WouldBlock`/`TimedOut` iff the parked write holds `daemon.store`.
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
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            true
        }
        _ => false,
    }
}

// #9649: Probe `authority::admit`'s lock-free `TokenRegistry::lookup` check with a short timeout
// #9649: (without mutating the peer cgroup view, which is already set to `worker.cgroup`); returns
// #9649: `true` the instant `worker.token` is revoked in `daemon.tokens` (no store lock).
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

// #9649: Regression test for Blocker 4 — hold SQLite's write lock while queuing in-flight
// #9649: `AgentSetIssueDependency` and `AgentArchiveIssue`, revoke the caller's token BEFORE
// #9649: releasing the lock, and assert `-32602` `agent_verb_unknown_session_token` with ZERO DB mutation.
#[cfg(target_os = "linux")]
#[test]
fn write_tx_boundary_rechecks_revoked_token_under_store_lock_with_zero_mutation() {
    let root = disk_scratch();
    let repo_a = repository(&root.path().join("repo-a"));
    let (mut instance, view) = with_peer_cgroup(root.path(), "daemon-s2b-tx-revoke");
    instance.install_provider(S2B_PROVIDER);
    run_unfenced(&instance, &view);

    let proj_a = seed_project(&instance, "alpha", &repo_a);
    let db_path = instance.home.join(rsi_common::identity::DB_FILENAME);

    // #9649: Case 1 — `AgentSetIssueDependency` admitted before revocation, parked on `BEGIN IMMEDIATE`.
    let worker_dep = launch_live_worker(&instance, &view, proj_a, &repo_a, None);
    let issue_1: Issue = serde_json::from_value(
        agent_call(
            &instance,
            &view,
            &worker_dep,
            "AgentCreateIssue",
            json!({"title": "Dep blocker", "idempotency_key": "txr-c1"}),
        )
        .result
        .expect("create issue_1")["issue"]
            .clone(),
    )
    .expect("decode issue_1");
    let issue_2: Issue = serde_json::from_value(
        agent_call(
            &instance,
            &view,
            &worker_dep,
            "AgentCreateIssue",
            json!({"title": "Dep blocked", "idempotency_key": "txr-c2"}),
        )
        .result
        .expect("create issue_2")["issue"]
            .clone(),
    )
    .expect("decode issue_2");

    {
        let locker = rusqlite::Connection::open(&db_path).expect("open external SQLite locker");
        locker
            .execute_batch("BEGIN IMMEDIATE;")
            .expect("acquire external SQLite write lock");

        set_peer_cgroup(&view, &worker_dep.cgroup);
        let socket_path = instance.socket.clone();
        let dep_token = worker_dep.token.clone();
        let blocked_num = issue_2.display_number;
        let blocker_num = issue_1.display_number;
        let handle = std::thread::spawn(move || {
            let mut client = Client::keyless(&socket_path);
            let mut req = RpcRequest::new(
                "AgentSetIssueDependency",
                json!({
                    "display_number": blocked_num,
                    "blocked_by_display_number": blocker_num,
                    "action": "add",
                    "idempotency_key": "txr-dep-1",
                }),
            );
            req.session_token = Some(dep_token.as_str().into());
            client.exchange(&req)
        });

        // #9649: Confirm `AgentSetIssueDependency` passed `authority::admit` and now holds
        // #9649: `daemon.store` parked inside SQLite `BEGIN IMMEDIATE` (without mutating `view`).
        wait_for("dep write parked on store lock", || {
            store_lock_is_contended_as_worker(&instance, &worker_dep).then_some(())
        });

        // #9649: Trigger silent EOF on stand-in provider (`drop-*`) so `launch.rs` exits the
        // #9649: stream loop without persisting a `result` event and calls `token_guard.revoke()`
        // #9649: immediately BEFORE touching `daemon.store`.
        fs::write(
            instance.bin.join(format!(
                "drop-{}-{}",
                worker_dep.session_id, worker_dep.turn
            )),
            "go",
        )
        .expect("drop worker_dep");
        wait_for("worker_dep provider exited", || {
            instance
                .bin
                .join(format!(
                    "exited-{}-{}.txt",
                    worker_dep.session_id, worker_dep.turn
                ))
                .is_file()
                .then_some(())
        });
        wait_for("worker_dep token revoked in registry", || {
            token_is_revoked_in_registry(&instance, &worker_dep).then_some(())
        });

        // #9649: Release SQLite write lock so the parked `BEGIN IMMEDIATE` runs our boundary check.
        locker
            .execute_batch("ROLLBACK;")
            .expect("release SQLite lock");
        let resp = handle.join().expect("join dep thread");
        let err = resp
            .error
            .expect("revoked dep write must fail at IMMEDIATE tx boundary");
        assert_eq!(
            err.code, INVALID_PARAMS,
            "refusal must originate from IMMEDIATE tx boundary (-32602), got: {err:?}"
        );
        assert_eq!(
            refusal_code(&err),
            Some("agent_verb_unknown_session_token"),
            "{err:?}"
        );
    }

    wait_for("worker_dep left Running", || {
        set_peer_cgroup(&view, "0::/\n");
        let session: Session = instance
            .client()
            .read("GetSession", json!({ "session_id": worker_dep.session_id }));
        (!matches!(
            session.status,
            SessionStatus::Starting | SessionStatus::Running
        ))
        .then_some(())
    });
    {
        let store = Store::open_seed(&db_path).expect("open seed.db");
        let dep_count: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM issue_deps WHERE issue_id = ?1 AND depends_on_id = ?2",
                params![issue_2.id.to_string(), issue_1.id.to_string()],
                |row| row.get(0),
            )
            .expect("count issue_deps");
        assert_eq!(
            dep_count, 0,
            "revoked dep write must leave zero issue_deps rows"
        );
        let rv: i64 = store
            .conn
            .query_row(
                "SELECT row_version FROM issues WHERE id = ?1",
                params![issue_2.id.to_string()],
                |row| row.get(0),
            )
            .expect("read issue_2 row_version");
        assert_eq!(rv, 1, "revoked dep write must not bump row_version");
        let receipt_count: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM daemon_settings WHERE key LIKE ?1",
                params![format!(
                    "seed_agent_issue_op:{}:dep:%",
                    worker_dep.session_id
                )],
                |row| row.get(0),
            )
            .expect("count dep receipts");
        assert_eq!(
            receipt_count, 0,
            "revoked dep write must write zero receipts"
        );
    }

    // #9649: Case 2 — `AgentArchiveIssue` admitted before revocation, parked on `BEGIN IMMEDIATE`.
    let worker_arch = launch_live_worker(&instance, &view, proj_a, &repo_a, None);
    let arch_target: Issue = serde_json::from_value(
        agent_call(
            &instance,
            &view,
            &worker_arch,
            "AgentCreateIssue",
            json!({"title": "Archive race target", "idempotency_key": "txr-ac1"}),
        )
        .result
        .expect("create arch_target")["issue"]
            .clone(),
    )
    .expect("decode arch_target");
    agent_call(
        &instance,
        &view,
        &worker_arch,
        "AgentUpdateIssueStatus",
        json!({
            "display_number": arch_target.display_number,
            "status": "Closed",
            "expected_row_version": 1,
            "idempotency_key": "txr-aclose",
        }),
    )
    .result
    .expect("close arch_target");

    {
        let locker = rusqlite::Connection::open(&db_path).expect("open external SQLite locker");
        locker
            .execute_batch("BEGIN IMMEDIATE;")
            .expect("acquire external SQLite write lock");

        set_peer_cgroup(&view, &worker_arch.cgroup);
        let socket_path = instance.socket.clone();
        let arch_token = worker_arch.token.clone();
        let target_num = arch_target.display_number;
        let handle = std::thread::spawn(move || {
            let mut client = Client::keyless(&socket_path);
            let mut req = RpcRequest::new(
                "AgentArchiveIssue",
                json!({
                    "display_number": target_num,
                    "expected_row_version": 2,
                    "idempotency_key": "txr-arch-1",
                }),
            );
            req.session_token = Some(arch_token.as_str().into());
            client.exchange(&req)
        });

        wait_for("archive write parked on store lock", || {
            store_lock_is_contended_as_worker(&instance, &worker_arch).then_some(())
        });

        fs::write(
            instance.bin.join(format!(
                "drop-{}-{}",
                worker_arch.session_id, worker_arch.turn
            )),
            "go",
        )
        .expect("drop worker_arch");
        wait_for("worker_arch provider exited", || {
            instance
                .bin
                .join(format!(
                    "exited-{}-{}.txt",
                    worker_arch.session_id, worker_arch.turn
                ))
                .is_file()
                .then_some(())
        });
        wait_for("worker_arch token revoked in registry", || {
            token_is_revoked_in_registry(&instance, &worker_arch).then_some(())
        });

        locker
            .execute_batch("ROLLBACK;")
            .expect("release SQLite lock");
        let resp = handle.join().expect("join archive thread");
        let err = resp
            .error
            .expect("revoked archive write must fail at IMMEDIATE tx boundary");
        assert_eq!(
            err.code, INVALID_PARAMS,
            "refusal must originate from IMMEDIATE tx boundary (-32602), got: {err:?}"
        );
        assert_eq!(
            refusal_code(&err),
            Some("agent_verb_unknown_session_token"),
            "{err:?}"
        );
    }

    wait_for("worker_arch left Running", || {
        set_peer_cgroup(&view, "0::/\n");
        let session: Session = instance.client().read(
            "GetSession",
            json!({ "session_id": worker_arch.session_id }),
        );
        (!matches!(
            session.status,
            SessionStatus::Starting | SessionStatus::Running
        ))
        .then_some(())
    });
    {
        let store = Store::open_seed(&db_path).expect("open seed.db");
        let (rv, archived_at): (i64, Option<String>) = store
            .conn
            .query_row(
                "SELECT row_version, archived_at FROM issues WHERE id = ?1",
                params![arch_target.id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("read arch_target state");
        assert_eq!(rv, 2, "revoked archive write must not bump row_version");
        assert!(
            archived_at.is_none(),
            "revoked archive write must leave archived_at NULL"
        );
        let arch_events: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM issue_events WHERE issue_id = ?1 AND operation = 'archived'",
                params![arch_target.id.to_string()],
                |row| row.get(0),
            )
            .expect("count archived events");
        assert_eq!(
            arch_events, 0,
            "revoked archive write must record zero archived events"
        );
        let receipt_count: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM daemon_settings WHERE key LIKE ?1",
                params![format!(
                    "seed_agent_issue_op:{}:archive:%",
                    worker_arch.session_id
                )],
                |row| row.get(0),
            )
            .expect("count archive receipts");
        assert_eq!(
            receipt_count, 0,
            "revoked archive write must write zero receipts"
        );
    }

    assert!(instance.stop().success());
}
