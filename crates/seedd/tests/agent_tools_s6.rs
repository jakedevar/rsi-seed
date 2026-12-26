// #9646: Integration tests for #9536 S6/S4c — Seed agent child lifecycle controls
// #9646: `AgentSpawnChild`, `AgentContinueChild`, and `AgentHalt` under R2 `seed_controls`,
// #9646: root-only spawn, atomic <=8 direct-child cap, `+issue` Reach (no laundering),
// #9646: pre-persistence exhaustive bearer redaction, race-free `OperatorPause` preservation,
// #9646: wake withdrawal (`disabled_by_halt`), self-halt non-deadlock, and 11-tool MCP parity.

// #9646: Gate `support` and Linux-only helpers/imports so Darwin `check --workspace --all-targets`
// #9646: emits zero unused warnings (mirroring `agent_tools_s1/s2/s3.rs`).
#[cfg(target_os = "linux")]
mod support;

// #9649: Shared sibling-binary probe fixing Kaizen #9645 stale target-pool MCP binaries.
#[path = "support/sibling_bins.rs"]
mod sibling_bins;

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use rsi_common::seed_verbs::{SEED_VERBS, mcp_tools};

#[cfg(target_os = "linux")]
use std::fs;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::sync::{Arc, Barrier};
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use chrono::{SecondsFormat, Utc};
#[cfg(target_os = "linux")]
use rsi_common::issue_workspace::{CreateIssueV2RequestV1, OperatorIssueMutationResultV1};
#[cfg(target_os = "linux")]
use rsi_common::rpc::{INVALID_PARAMS, INVALID_REQUEST, RpcError, RpcRequest, RpcResponse};
#[cfg(target_os = "linux")]
use rsi_common::seed_verbs::{
    AGENT_CONTINUE_INVALID_REQUEST, AGENT_CONTINUE_SELF_FORBIDDEN, AGENT_HALT_INVALID_REQUEST,
    AGENT_HALT_TARGET_REQUIRED, AGENT_SPAWN_CHILD_LIMIT_EXCEEDED, AGENT_SPAWN_IDEMPOTENCY_CONFLICT,
    AGENT_SPAWN_INVALID_REQUEST, AGENT_SPAWN_NON_LEAF_KIND, AGENT_SPAWN_NOT_ROOT,
    SEED_SESSION_NOT_FOUND,
};
#[cfg(target_os = "linux")]
use rsi_common::types::{ConversationEvent, Issue, Project, Session, SessionKind, SessionStatus};
#[cfg(target_os = "linux")]
use rsid_store::store::Store;
#[cfg(target_os = "linux")]
use rsid_store::store::manager_actions::OperatorPause;
#[cfg(target_os = "linux")]
use rusqlite::params;
#[cfg(target_os = "linux")]
use serde::Serialize;
#[cfg(target_os = "linux")]
use serde_json::{Value, json};
#[cfg(target_os = "linux")]
use support::{Instance, disk_scratch, repository};
#[cfg(target_os = "linux")]
use uuid::Uuid;

// #9646: Stand-in Claude provider supporting holding turns by session_id, `--resume`,
// #9646: `ASK_QUESTION` (`WaitingApproval`), and `TRAP_INT_DELAY` (proving non-deadlocking self-halt).
#[cfg(target_os = "linux")]
const LIFECYCLE_PROVIDER: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
sid="${SEED_SESSION_ID:-unknown}"
inv="${SEED_MODEL_INVOCATION_ID:-unknown}"
n=$(($(cat "$dir/count-$sid" 2>/dev/null || echo 0) + 1))
echo "$n" > "$dir/count-$sid"
printf '%s' "${SEED_SESSION_TOKEN:-}" > "$dir/token-$sid-$n.txt"
printf '%s' "$inv" > "$dir/inv-$sid-$n.txt"
pwd > "$dir/pwd-$sid-$n.txt"
native="seed-s6-native-$sid"
prev=""
prompt=""
for arg in "$@"; do
  if [ "$prev" = "--resume" ]; then native="$arg"; fi
  case "$arg" in --resume=*) native="${arg#--resume=}";; esac
  prev="$arg"
  prompt="$arg"
done
printf '%s' "$prompt" > "$dir/prompt-$sid-$n.txt"
case "$prompt" in *SILENT_FAIL*)
  exit 1;;
esac
case "$prompt" in *TRAP_INT_DELAY*)
  trap "printf '%s' sigint > \"$dir/sigint-$sid-$n.txt\"; sleep 1.4; exit 0" INT;;
esac
printf '{"type":"system","subtype":"init","session_id":"%s","model":"fake-model","claude_code_version":"0.0.0-s6"}\n' "$native"
case "$prompt" in *ASK_QUESTION*)
  printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_s6_q_%s","name":"AskUserQuestion","input":{"questions":[{"question":"Proceed with change?","header":"Confirm","options":[{"label":"Yes","description":"Continue"},{"label":"No","description":"Stop"}],"multiSelect":false}]}}]}}\n' "$n"
  printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":5,"num_turns":1,"total_cost_usd":0.001,"result":"waiting","session_id":"%s"}\n' "$native"
  exit 0;;
esac
printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"s6-turn-%s-ready"}]}}\n' "$n"
printf 'ready\n' > "$dir/ready-$sid-$n.txt"
case "$prompt" in *AUTO_FINISH*)
  ;;
*)
  while [ ! -e "$dir/release-$sid-$n" ] && [ ! -e "$dir/release-all" ]; do sleep 0.05; done;;
esac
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
fn to_params<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("serialize params")
}

#[cfg(target_os = "linux")]
fn exchange_with_token(
    socket: &Path,
    method: &str,
    params: Value,
    session_token: Option<&str>,
) -> RpcResponse {
    let mut stream = std::os::unix::net::UnixStream::connect(socket).expect("connect seedd");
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
fn register_project(instance: &Instance, view: &Path, name: &str, path: &Path) -> Uuid {
    set_peer_cgroup(view, "0::/\n");
    let value = instance
        .client()
        .call(
            "CreateProject",
            json!({ "name": name, "path": path.to_string_lossy() }),
        )
        .expect("CreateProject");
    value["id"]
        .as_str()
        .expect("project id")
        .parse()
        .expect("project uuid")
}

#[cfg(target_os = "linux")]
fn create_operator_issue(instance: &Instance, view: &Path, project_id: Uuid, title: &str) -> Issue {
    set_peer_cgroup(view, "0::/\n");
    let res: OperatorIssueMutationResultV1 = instance.client().read(
        "CreateIssueV2",
        to_params(&CreateIssueV2RequestV1 {
            project_id,
            title: title.to_string(),
            body: format!("Body for {title}"),
            priority: Some(2),
            labels: vec!["s6".to_string()],
            assignee: None,
            idempotency_key: format!("op-create-{}", Uuid::new_v4()),
        }),
    );
    res.issue
}

#[cfg(target_os = "linux")]
fn launch_root_worker(
    instance: &Instance,
    view: &Path,
    working_dir: &Path,
    project_id: Option<Uuid>,
    issue_display_number: Option<i64>,
    query: &str,
) -> LiveWorker {
    set_peer_cgroup(view, "0::/\n");
    let mut params = json!({
        "query": query,
        "working_dir": working_dir.to_string_lossy(),
        "tags": ["s6"],
    });
    if let Some(pid) = project_id {
        params["project_id"] = json!(pid);
    }
    if let Some(num) = issue_display_number {
        params["issue"] = json!(num);
    }
    let launched = instance
        .client()
        .call("LaunchSession", params)
        .expect("LaunchSession");
    let sid: Uuid = launched["session_id"]
        .as_str()
        .expect("session_id")
        .parse()
        .expect("uuid");
    wait_for_worker_turn(instance, sid, 1)
}

// #9664: Verify `seed-agent-mcp --seed` advertises all 24 MCP tools matching 28-verb `SEED_VERBS`
// #9661: and locally refuses container kinds, dropped fields, and targetless `AgentHalt`
// #9661: (skipping stale recycled target-pool binaries cleanly unless `SEED_REQUIRE_SIBLING_BINS=1`).
#[test]
fn seed_agent_mcp_advertises_all_eleven_s6_tools_and_validates_narrowed_schemas() {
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

    let Some(mcp_bin) = sibling_bins::resolve_sibling_mcp_for_test(
        Path::new(env!("CARGO_BIN_EXE_seedd")),
        &expected,
    ) else {
        return;
    };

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
    let mut exchange = |req: serde_json::Value| -> serde_json::Value {
        writeln!(stdin, "{req}").expect("write mcp req");
        stdin.flush().expect("flush");
        let mut line = String::new();
        stdout.read_line(&mut line).expect("read mcp reply");
        serde_json::from_str(line.trim()).expect("parse reply")
    };

    let list = exchange(serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}));
    let listed: Vec<&str> = list["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|t| t["name"].as_str().expect("tool name"))
        .collect();
    assert_eq!(listed, expected);

    // #9646: Dropped fields, container kinds, and missing halt target are rejected locally by MCP.
    for (id, name, arguments, want_code) in [
        (
            2,
            "rsi_control_spawn_child",
            serde_json::json!({"query": "x", "idempotency_key": "k1", "kind": "Group"}),
            Some("agent_spawn_non_leaf_kind"),
        ),
        (
            3,
            "rsi_control_spawn_child",
            serde_json::json!({"query": "x", "idempotency_key": "k1", "kind": "Epic"}),
            Some("agent_spawn_non_leaf_kind"),
        ),
        (
            4,
            "rsi_control_spawn_child",
            serde_json::json!({"query": "x", "idempotency_key": "k1", "working_dir": "/tmp"}),
            Some("agent_spawn_invalid_request"),
        ),
        (
            5,
            "rsi_control_spawn_child",
            serde_json::json!({"query": "x", "idempotency_key": "k1", "parent_id": "12345678-1234-4123-8123-123456789abc"}),
            Some("agent_spawn_invalid_request"),
        ),
        (
            6,
            "rsi_control_continue_child",
            serde_json::json!({"session_id": "12345678", "query": "next", "idempotency_key": "k1"}),
            Some("agent_continue_invalid_request"),
        ),
        (
            7,
            "rsi_control_continue_child",
            serde_json::json!({"target_session_id": "12345678", "query": "next"}),
            Some("agent_continue_invalid_request"),
        ),
        (
            8,
            "rsi_control_halt",
            serde_json::json!({}),
            Some("agent_halt_target_required"),
        ),
        (
            9,
            "rsi_control_halt",
            serde_json::json!({"session_id": "--------"}),
            Some("agent_halt_invalid_request"),
        ),
        (
            10,
            "rsi_control_spawn_child",
            serde_json::json!(["q", "k"]),
            Some("agent_spawn_invalid_request"),
        ),
        (
            11,
            "rsi_control_continue_child",
            serde_json::json!(["01234567", "next"]),
            Some("agent_continue_invalid_request"),
        ),
        (
            12,
            "rsi_control_halt",
            serde_json::json!([null, true]),
            Some("agent_halt_invalid_request"),
        ),
    ] {
        let refused = exchange(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        }));
        assert_eq!(refused["result"]["isError"], true, "{name}: {refused}");
        let body: serde_json::Value = serde_json::from_str(
            refused["result"]["content"][0]["text"]
                .as_str()
                .expect("tool error text"),
        )
        .expect("parse tool error json");
        if let Some(code) = want_code {
            assert_eq!(body["detail"]["code"], code, "{name}: {body}");
        }
    }

    drop(stdin);
    assert!(child.wait().expect("wait").success());
}

// #9646: Test root `AgentSpawnChild` sandbox allocation, `parent_id` & token wiring,
// #9646: `AgentGetStatus.children`, idempotency replay & conflict, pre-persistence bearer
// #9646: redaction, non-root & non-leaf kind refusal, and `+issue` Reach (zero laundering).
#[cfg(target_os = "linux")]
#[test]
fn spawn_child_enforces_root_only_leaf_kinds_idempotency_redaction_and_issue_reach() {
    let root = disk_scratch();
    let repo_a = repository(&root.path().join("repo-a"));
    let repo_b = repository(&root.path().join("repo-b"));
    let (mut instance, view) = with_peer_cgroup(root.path(), "daemon-spawn");
    instance.install_provider(LIFECYCLE_PROVIDER);
    run_unfenced(&instance, &view);

    let proj_a = register_project(&instance, &view, "alpha", &repo_a);
    let proj_b = register_project(&instance, &view, "beta", &repo_b);
    let issue_bound = create_operator_issue(&instance, &view, proj_a, "Root bound issue");
    let issue_unreached =
        create_operator_issue(&instance, &view, proj_a, "Foreign unreached issue");
    let issue_other_proj = create_operator_issue(&instance, &view, proj_b, "Other project issue");
    let issue_archived = create_operator_issue(&instance, &view, proj_a, "Archived issue");
    // #9646: Archive `issue_archived` directly in `seed.db` to verify uniform `issue_not_found`.
    {
        let store = Store::open_seed(&instance.home.join("seed.db")).expect("open seed.db");
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        store
            .conn
            .execute(
                "UPDATE issues SET archived_at = ?1 WHERE id = ?2",
                params![now, issue_archived.id.to_string()],
            )
            .expect("archive issue");
    }

    let parent = launch_root_worker(
        &instance,
        &view,
        &repo_a,
        Some(proj_a),
        Some(issue_bound.display_number),
        "root worker",
    );

    // #9646: Container kinds `Group` and `Epic` are refused with `agent_spawn_non_leaf_kind`.
    for container in ["Group", "Epic"] {
        let resp = call_as_worker(
            &instance,
            &view,
            &parent,
            "AgentSpawnChild",
            json!({
                "query": "should fail",
                "idempotency_key": format!("container-{container}"),
                "kind": container,
            }),
        );
        let err = resp.error.expect("container kind must fail");
        assert_eq!(err.code, INVALID_PARAMS);
        assert_eq!(refusal_code(&err), Some(AGENT_SPAWN_NON_LEAF_KIND));
    }

    // #9646: `+issue` on unreached, other-project, archived, or nonexistent Issues all return
    // #9646: the EXACT SAME uniform `issue_not_found` refusal (zero `Reach` laundering).
    let mut baseline_refusal: Option<(i32, String, Option<Value>)> = None;
    for (idx, issue_val) in [
        json!(issue_unreached.id),
        json!(issue_unreached.display_number),
        json!(issue_other_proj.id),
        json!(issue_archived.id),
        json!(999_999),
    ]
    .into_iter()
    .enumerate()
    {
        let resp = call_as_worker(
            &instance,
            &view,
            &parent,
            "AgentSpawnChild",
            json!({
                "query": "attempt reach launder",
                "idempotency_key": format!("unreached-{idx}"),
                "issue": issue_val,
            }),
        );
        let err = resp.error.expect("unreached issue must fail");
        assert_eq!(err.code, INVALID_PARAMS);
        assert_eq!(refusal_code(&err), Some("issue_not_found"));
        let tuple = (err.code, err.message.clone(), err.data.clone());
        match &baseline_refusal {
            None => baseline_refusal = Some(tuple),
            Some(expected) => assert_eq!(
                &tuple, expected,
                "unreached/foreign/archived/missing issue refusals must be byte-identical"
            ),
        }
    }

    // #9646: Root spawns a leaf `Task` child bound to reached `issue_bound`, passing root's
    // #9646: live 64-hex bearer inside `query` and `idempotency_key` to prove pre-persistence redaction.
    let spawn_params = json!({
        "query": format!("child work with secret bearer {} inside prompt", parent.token),
        "idempotency_key": format!("spawn-k1-{}", parent.token),
        "kind": "Task",
        "issue": issue_bound.display_number,
    });
    let spawned = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentSpawnChild",
        spawn_params.clone(),
    );
    let result = spawned.result.expect("AgentSpawnChild must succeed");
    assert_eq!(result["deduplicated"], false);
    let child_id: Uuid = result["session_id"]
        .as_str()
        .expect("child session_id")
        .parse()
        .expect("child uuid");
    assert_ne!(child_id, parent.session_id);

    let child = wait_for_worker_turn(&instance, child_id, 1);
    assert_ne!(child.token, parent.token);
    assert_ne!(child.cgroup, parent.cgroup);

    // #9646: Verify child has its own git worktree sandbox, parent_id == Some(root), kind == Task.
    set_peer_cgroup(&view, "0::/\n");
    let child_row: Session = instance
        .client()
        .read("GetSession", json!({ "session_id": child_id }));
    assert_eq!(child_row.parent_id, Some(parent.session_id));
    assert_eq!(child_row.session_kind, SessionKind::Task);
    assert_eq!(child_row.project_id, Some(proj_a));
    assert!(
        child_row.sandbox_root.is_some(),
        "spawned child in git repo must get its own sandbox"
    );
    let child_pwd = fs::read_to_string(instance.bin.join(format!("pwd-{child_id}-1.txt")))
        .expect("read child pwd");
    assert_ne!(
        PathBuf::from(child_pwd.trim()),
        repo_a,
        "child provider must run in its own sandbox worktree, not repo_a"
    );

    // #9646: Verify pre-persistence exhaustive redaction in `seed.db` and provider prompt.
    let child_prompt = fs::read_to_string(instance.bin.join(format!("prompt-{child_id}-1.txt")))
        .expect("read child prompt");
    assert!(child_prompt.contains("[REDACTED]"), "{child_prompt}");
    assert!(!child_prompt.contains(&parent.token), "{child_prompt}");
    assert!(
        child_row.query.contains("[REDACTED]"),
        "{}",
        child_row.query
    );
    assert!(
        !child_row.query.contains(&parent.token),
        "{}",
        child_row.query
    );
    {
        let store = Store::open_seed(&instance.home.join("seed.db")).expect("open seed.db");
        let leaked_settings: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM daemon_settings WHERE key LIKE ?1 OR value LIKE ?1",
                params![format!("%{}%", parent.token)],
                |row| row.get(0),
            )
            .expect("query daemon_settings");
        assert_eq!(
            leaked_settings, 0,
            "live bearer leaked into daemon_settings"
        );
    }

    // #9646: `AgentGetStatus` on root shows child in `children`; on child shows `bound_issue_id`.
    let root_status = call_as_worker(&instance, &view, &parent, "AgentGetStatus", json!({}))
        .result
        .expect("root AgentGetStatus");
    let child_ids: Vec<&str> = root_status["children"]
        .as_array()
        .expect("children array")
        .iter()
        .map(|c| c["id"].as_str().expect("child id"))
        .collect();
    assert!(
        child_ids.contains(&child_id.to_string().as_str()),
        "root children missing spawned child: {root_status}"
    );
    let child_status = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentGetStatus",
        json!({ "session_id": child_id }),
    )
    .result
    .expect("child AgentGetStatus");
    assert_eq!(
        child_status["bound_issue_id"].as_str(),
        Some(issue_bound.id.to_string().as_str())
    );

    // #9646: Child reaches its bound Issue (`Bound(child, issue)`).
    let child_issue_read = call_as_worker(
        &instance,
        &view,
        &child,
        "AgentGetIssue",
        json!({ "id": issue_bound.id }),
    )
    .result
    .expect("child must reach bound issue");
    assert_eq!(child_issue_read["id"], issue_bound.id.to_string());

    // #9646: Exact idempotent replay returns same child with `deduplicated: true`.
    let replay = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentSpawnChild",
        spawn_params.clone(),
    )
    .result
    .expect("idempotent replay must succeed");
    assert_eq!(replay["session_id"], child_id.to_string());
    assert_eq!(replay["deduplicated"], true);

    // #9646: Reusing the same `idempotency_key` with different parameters fails closed.
    let conflict = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentSpawnChild",
        json!({
            "query": "different prompt",
            "idempotency_key": format!("spawn-k1-{}", parent.token),
            "kind": "Task",
            "issue": issue_bound.display_number,
        }),
    )
    .error
    .expect("idempotency conflict must fail");
    assert_eq!(conflict.code, INVALID_PARAMS);
    assert_eq!(
        refusal_code(&conflict),
        Some(AGENT_SPAWN_IDEMPOTENCY_CONFLICT)
    );

    // #9646: Non-root child calling `AgentSpawnChild` is refused with `agent_spawn_not_root`.
    let non_root = call_as_worker(
        &instance,
        &view,
        &child,
        "AgentSpawnChild",
        json!({
            "query": "grandchild forbidden",
            "idempotency_key": "grandchild-1",
        }),
    )
    .error
    .expect("non-root spawn must fail");
    assert_eq!(non_root.code, INVALID_PARAMS);
    assert_eq!(refusal_code(&non_root), Some(AGENT_SPAWN_NOT_ROOT));

    // #9646: Child creates an Issue, proving root reaches child-created Issue and can bind it to child #2.
    let created_by_child = call_as_worker(
        &instance,
        &view,
        &child,
        "AgentCreateIssue",
        json!({
            "title": "Child created follow-up",
            "idempotency_key": "child-issue-1",
        }),
    )
    .result
    .expect("child AgentCreateIssue");
    let created_issue_id: Uuid = created_by_child["issue"]["id"]
        .as_str()
        .expect("issue id")
        .parse()
        .expect("issue uuid");
    let child2_resp = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentSpawnChild",
        json!({
            "query": "AUTO_FINISH work on child-created issue",
            "idempotency_key": "spawn-k2",
            "kind": "Research",
            "issue": created_issue_id,
        }),
    )
    .result
    .expect("root should bind child-created reached issue");
    let child2_id: Uuid = child2_resp["session_id"]
        .as_str()
        .expect("child2 id")
        .parse()
        .expect("uuid");
    wait_for_status(&instance, &view, child2_id, SessionStatus::Completed);

    release_worker(&instance, &view, &child);
    release_worker(&instance, &view, &parent);
    assert!(instance.stop().success());
}

// #9646: Verify atomic <=8 direct-child cap including a concurrent spawn burst across
// #9646: `Sandboxes::allocate` at the cap boundary (6 existing + 5 concurrent => 2 ok, 3 refused).
#[cfg(target_os = "linux")]
#[test]
fn spawn_child_enforces_atomic_eight_child_cap_under_concurrent_burst() {
    let root = disk_scratch();
    let repo = repository(&root.path().join("repo-cap"));
    let (mut instance, view) = with_peer_cgroup(root.path(), "daemon-cap");
    instance.install_provider(LIFECYCLE_PROVIDER);
    run_unfenced(&instance, &view);

    let proj = register_project(&instance, &view, "cap-proj", &repo);
    let parent = launch_root_worker(&instance, &view, &repo, Some(proj), None, "cap root");

    // #9646: Spawn 6 children first (leaving 2 remaining slots out of 8).
    let mut spawned_ids = Vec::new();
    for i in 1..=6 {
        let resp = call_as_worker(
            &instance,
            &view,
            &parent,
            "AgentSpawnChild",
            json!({
                "query": format!("AUTO_FINISH child {i}"),
                "idempotency_key": format!("cap-seq-{i}"),
            }),
        );
        let res = resp
            .result
            .unwrap_or_else(|| panic!("seq spawn {i} failed: {:?}", resp.error));
        assert_eq!(res["deduplicated"], false);
        let cid: Uuid = res["session_id"].as_str().unwrap().parse().unwrap();
        spawned_ids.push(cid);
    }

    // #9646: Fire 5 concurrent `AgentSpawnChild` calls at the cap boundary (6 existing, limit 8).
    set_peer_cgroup(&view, &parent.cgroup);
    let barrier = Arc::new(Barrier::new(5));
    let mut handles = Vec::new();
    for i in 1..=5 {
        let socket = instance.socket.clone();
        let token = parent.token.clone();
        let b = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            b.wait();
            exchange_with_token(
                &socket,
                "AgentSpawnChild",
                json!({
                    "query": format!("AUTO_FINISH burst child {i}"),
                    "idempotency_key": format!("cap-burst-{i}"),
                }),
                Some(&token),
            )
        }));
    }

    let mut burst_ok = Vec::new();
    let mut burst_limit_err = 0_usize;
    for handle in handles {
        let resp = handle.join().expect("burst thread join");
        if let Some(res) = resp.result {
            assert_eq!(res["deduplicated"], false);
            let cid: Uuid = res["session_id"].as_str().unwrap().parse().unwrap();
            burst_ok.push(cid);
        } else {
            let err = resp.error.expect("error present");
            assert_eq!(err.code, INVALID_PARAMS);
            assert_eq!(
                refusal_code(&err),
                Some(AGENT_SPAWN_CHILD_LIMIT_EXCEEDED),
                "unexpected burst error: {}",
                err.message
            );
            burst_limit_err += 1;
        }
    }
    assert_eq!(
        burst_ok.len(),
        2,
        "exactly 2 concurrent spawns must fill slots 7 and 8"
    );
    assert_eq!(
        burst_limit_err, 3,
        "exactly 3 concurrent spawns must be refused with agent_spawn_child_limit_exceeded"
    );
    spawned_ids.extend(burst_ok);
    assert_eq!(spawned_ids.len(), 8);

    // #9646: Verify SQLite has strictly 8 direct children (never >8).
    {
        let store = Store::open_seed(&instance.home.join("seed.db")).expect("open seed.db");
        let count: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sessions \
                 WHERE parent_id = ?1 AND lower(status) NOT IN ('deleted', 'archived', 'rotated')",
                params![parent.session_id.to_string()],
                |row| row.get(0),
            )
            .expect("count direct children");
        assert_eq!(
            count, 8,
            "concurrent burst must never exceed 8 direct children"
        );
    }

    // #9646: Exact replay of an existing key STILL succeeds at 8 children (`deduplicated: true`).
    let replay = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentSpawnChild",
        json!({
            "query": "AUTO_FINISH child 1",
            "idempotency_key": "cap-seq-1",
        }),
    )
    .result
    .expect("exact replay must succeed at cap");
    assert_eq!(replay["session_id"], spawned_ids[0].to_string());
    assert_eq!(replay["deduplicated"], true);

    // #9646: A 9th fresh key is refused with `agent_spawn_child_limit_exceeded`.
    let ninth = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentSpawnChild",
        json!({
            "query": "AUTO_FINISH ninth",
            "idempotency_key": "cap-ninth",
        }),
    )
    .error
    .expect("9th spawn must fail");
    assert_eq!(ninth.code, INVALID_PARAMS);
    assert_eq!(refusal_code(&ninth), Some(AGENT_SPAWN_CHILD_LIMIT_EXCEEDED));

    for cid in spawned_ids {
        wait_for_status(&instance, &view, cid, SessionStatus::Completed);
    }
    release_worker(&instance, &view, &parent);
    assert!(instance.stop().success());
}

// #9646: Verify `AgentContinueChild` turns, replacement token minting, bearer redaction,
// #9646: self/running/cohort refusals, AND race-free `OperatorPause` preservation (Hard & Soft).
#[cfg(target_os = "linux")]
#[test]
fn continue_child_mints_replacement_token_and_preserves_operator_pause() {
    let root = disk_scratch();
    let repo = repository(&root.path().join("repo-cont"));
    let (mut instance, view) = with_peer_cgroup(root.path(), "daemon-cont");
    instance.install_provider(LIFECYCLE_PROVIDER);
    run_unfenced(&instance, &view);

    let proj = register_project(&instance, &view, "cont-proj", &repo);
    let parent = launch_root_worker(&instance, &view, &repo, Some(proj), None, "parent root");
    let foreign = launch_root_worker(&instance, &view, &repo, Some(proj), None, "foreign root");

    let c1_id: Uuid = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentSpawnChild",
        json!({ "query": "child one turn 1", "idempotency_key": "cont-c1" }),
    )
    .result
    .expect("spawn c1")["session_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let c1_t1 = wait_for_worker_turn(&instance, c1_id, 1);

    let c2_id: Uuid = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentSpawnChild",
        json!({ "query": "child two turn 1", "idempotency_key": "cont-c2" }),
    )
    .result
    .expect("spawn c2")["session_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let _c2_t1 = wait_for_worker_turn(&instance, c2_id, 1);

    // #9646: Continuing self is refused `agent_continue_self_forbidden` (both full UUID and prefix).
    for self_ref in [
        parent.session_id.to_string(),
        parent.session_id.simple().to_string()[..12].to_string(),
    ] {
        let err = call_as_worker(
            &instance,
            &view,
            &parent,
            "AgentContinueChild",
            json!({ "session_id": self_ref, "query": "self continue" }),
        )
        .error
        .expect("self continue must fail");
        assert_eq!(err.code, INVALID_PARAMS);
        assert_eq!(refusal_code(&err), Some(AGENT_CONTINUE_SELF_FORBIDDEN));
    }

    // #9646: Continuing a running child is refused `session_turn_active`.
    let active_err = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentContinueChild",
        json!({ "session_id": c1_id, "query": "too early" }),
    )
    .error
    .expect("running child continue must fail");
    assert_eq!(active_err.code, INVALID_PARAMS);
    assert_eq!(refusal_code(&active_err), Some("session_turn_active"));

    // #9646: Child attempting to continue parent, sibling, or foreign root gets uniform `session_not_found`.
    for target in [parent.session_id, c2_id, foreign.session_id, Uuid::new_v4()] {
        let err = call_as_worker(
            &instance,
            &view,
            &c1_t1,
            "AgentContinueChild",
            json!({ "session_id": target, "query": "forbidden" }),
        )
        .error
        .expect("uncontrolled continue must fail");
        assert_eq!(err.code, INVALID_PARAMS);
        assert_eq!(refusal_code(&err), Some(SEED_SESSION_NOT_FOUND));
    }

    // #9646: Settle c1 turn 1, then root continues c1 by >=8-hex prefix with a bearer in query.
    release_worker(&instance, &view, &c1_t1);
    let c1_prefix = &c1_id.simple().to_string()[..12];
    let cont_res = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentContinueChild",
        json!({
            "session_id": c1_prefix,
            "query": format!("follow-up turn 2 bearing {} token", parent.token),
        }),
    )
    .result
    .expect("AgentContinueChild must succeed");
    assert_eq!(cont_res["session_id"], c1_id.to_string());
    assert!(cont_res["invocation_id"].as_str().is_some());

    let c1_t2 = wait_for_worker_turn(&instance, c1_id, 2);
    assert_ne!(c1_t2.token, c1_t1.token, "turn 2 must mint a fresh token");

    // #9646: Old turn-1 token is dead; new turn-2 token works.
    let stale_err = call_as_worker(&instance, &view, &c1_t1, "AgentGetStatus", json!({}))
        .error
        .expect("old token must be dead");
    assert_eq!(stale_err.code, INVALID_REQUEST);
    let live_ok = call_as_worker(&instance, &view, &c1_t2, "AgentGetStatus", json!({}));
    assert!(live_ok.result.is_some(), "new turn-2 token must work");

    release_worker(&instance, &view, &c1_t2);

    // #9646: Verify follow-up prompt was redacted before persistence into `conversation_events`.
    set_peer_cgroup(&view, "0::/\n");
    let events: Vec<ConversationEvent> = instance
        .client()
        .read("GetConversation", json!({ "session_id": c1_id }));
    let user_turn2 = events
        .iter()
        .find(|e| e.content.contains("follow-up turn 2"))
        .expect("turn 2 user event");
    assert!(
        user_turn2.content.contains("[REDACTED]"),
        "{}",
        user_turn2.content
    );
    assert!(
        !user_turn2.content.contains(&parent.token),
        "{}",
        user_turn2.content
    );

    // #9646: Operator pauses `c2` via `InterruptSession` (Hard pause) -> `AgentContinueChild`
    // #9646: MUST refuse `operator_paused` and leave `OperatorPause::Hard` intact in `seed.db`!
    set_peer_cgroup(&view, "0::/\n");
    instance
        .client()
        .call(
            "InterruptSession",
            json!({ "session_id": c2_id, "pause_level": "hard" }),
        )
        .expect("operator InterruptSession hard");
    wait_for_status(&instance, &view, c2_id, SessionStatus::Interrupted);

    let paused_err = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentContinueChild",
        json!({ "session_id": c2_id, "query": "must not bypass operator pause" }),
    )
    .error
    .expect("operator-paused child must reject AgentContinueChild");
    assert_eq!(paused_err.code, INVALID_PARAMS);
    assert_eq!(refusal_code(&paused_err), Some("operator_paused"));

    {
        let store = Store::open_seed(&instance.home.join("seed.db")).expect("open seed.db");
        assert_eq!(
            store.get_operator_pause(c2_id).expect("get_operator_pause"),
            OperatorPause::Hard,
            "AgentContinueChild must never clear OperatorPause::Hard"
        );
        // #9646: Also verify Soft pause is refused and preserved intact.
        store
            .set_operator_pause(c2_id, OperatorPause::Soft)
            .expect("set soft pause");
    }
    let soft_err = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentContinueChild",
        json!({ "session_id": c2_id, "query": "must not bypass soft pause" }),
    )
    .error
    .expect("soft-paused child must reject AgentContinueChild");
    assert_eq!(soft_err.code, INVALID_PARAMS);
    assert_eq!(refusal_code(&soft_err), Some("operator_paused"));
    {
        let store = Store::open_seed(&instance.home.join("seed.db")).expect("open seed.db");
        assert_eq!(
            store.get_operator_pause(c2_id).expect("get_operator_pause"),
            OperatorPause::Soft,
            "AgentContinueChild must never clear OperatorPause::Soft"
        );
    }

    release_worker(&instance, &view, &foreign);
    release_worker(&instance, &view, &parent);
    assert!(instance.stop().success());
}

// #9646: Verify `AgentHalt`: child halt revokes token before SIGINT, disables armed unprotected
// #9646: `scheduled_jobs` (`resume`, `when`, `on_terminal`) with `disabled_by_halt`, preserves
// #9646: `OperatorPause == None` so parent can later `AgentContinueChild`, preserves pre-existing
// #9646: `OperatorPause` on `WaitingApproval`, handles `self_halt: true` without 15s deadlock,
// #9646: and enforces target/contradictory/cohort refusals.
#[cfg(target_os = "linux")]
#[test]
fn halt_enforces_token_revocation_wake_withdrawal_operator_pause_and_non_deadlock_self_halt() {
    let root = disk_scratch();
    let repo = repository(&root.path().join("repo-halt"));
    let (mut instance, view) = with_peer_cgroup(root.path(), "daemon-halt");
    instance.install_provider(LIFECYCLE_PROVIDER);
    run_unfenced(&instance, &view);

    let proj = register_project(&instance, &view, "halt-proj", &repo);
    let parent = launch_root_worker(&instance, &view, &repo, Some(proj), None, "halt root");
    let foreign = launch_root_worker(&instance, &view, &repo, Some(proj), None, "foreign root");

    // #9646: First verify `AgentHalt` works cleanly on a fresh `seed.db` (where `scheduled_jobs`
    // #9646: is still only a TEMP VIEW, not a real table).
    let fresh_child_id: Uuid = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentSpawnChild",
        json!({ "query": "fresh db halt target", "idempotency_key": "halt-fresh" }),
    )
    .result
    .expect("spawn fresh child")["session_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let fresh_child = wait_for_worker_turn(&instance, fresh_child_id, 1);
    let fresh_halt = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentHalt",
        json!({ "session_id": fresh_child_id }),
    )
    .result
    .expect("AgentHalt on fresh seed.db must succeed");
    assert_eq!(fresh_halt["halted"], true);
    assert_eq!(fresh_halt["session_id"], fresh_child_id.to_string());
    wait_for_status(&instance, &view, fresh_child_id, SessionStatus::Interrupted);
    let dead_fresh = call_as_worker(&instance, &view, &fresh_child, "AgentGetStatus", json!({}))
        .error
        .expect("halted child token must be dead");
    assert_eq!(dead_fresh.code, INVALID_REQUEST);

    // #9646: Create a real `main.scheduled_jobs` table in `seed.db` matching the wake schema
    // #9646: (`protected`, `disabled_reason`, `wake_mode`, `wake_session_id`, `schedule_json`)
    // #9646: to prove `AgentHalt` disables armed unprotected `resume`/`when`/`on_terminal` wakes
    // #9646: with `disabled_by_halt` while leaving protected and other-session wakes untouched.
    let c_run_id: Uuid = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentSpawnChild",
        json!({ "query": "running halt target", "idempotency_key": "halt-run" }),
    )
    .result
    .expect("spawn c_run")["session_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let c_run = wait_for_worker_turn(&instance, c_run_id, 1);

    let wake_resume = Uuid::new_v4();
    let wake_when = Uuid::new_v4();
    let wake_on_terminal = Uuid::new_v4();
    let wake_protected = Uuid::new_v4();
    let wake_parent = Uuid::new_v4();
    let wake_idle_later = Uuid::new_v4();
    {
        let store = Store::open_seed(&instance.home.join("seed.db")).expect("open seed.db");
        store
            .conn
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS main.scheduled_jobs (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    message TEXT NOT NULL,
                    schedule_json TEXT NOT NULL,
                    last_fired_at TEXT,
                    next_fire_at TEXT NOT NULL,
                    enabled INTEGER NOT NULL DEFAULT 1,
                    protected INTEGER NOT NULL DEFAULT 0,
                    disabled_reason TEXT,
                    wake_mode TEXT,
                    wake_session_id TEXT,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );",
            )
            .expect("create scheduled_jobs table");
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        // #9661: Arm fixture wakes in the future (and watch live `parent.session_id`) so the
        // #9661: S4b wakes runner keeps them armed until `AgentHalt` explicitly withdraws them.
        let future =
            (Utc::now() + chrono::Duration::hours(1)).to_rfc3339_opts(SecondsFormat::Nanos, true);
        for (id, name, mode, owner, protected) in [
            (wake_resume, "w-resume", "resume", c_run_id, 0_i64),
            (wake_when, "w-when", "when", c_run_id, 0_i64),
            (
                wake_on_terminal,
                "w-term",
                &format!("on_terminal:{}", parent.session_id),
                c_run_id,
                0_i64,
            ),
            (wake_protected, "w-prot", "resume", c_run_id, 1_i64),
            (wake_parent, "w-parent", "resume", parent.session_id, 0_i64),
            (wake_idle_later, "w-idle", "resume", fresh_child_id, 0_i64),
        ] {
            store
                .conn
                .execute(
                    "INSERT INTO main.scheduled_jobs \
                     (id, name, message, schedule_json, next_fire_at, enabled, protected, wake_mode, wake_session_id, created_at, updated_at) \
                     VALUES (?1, ?2, 'wake', '{}', ?3, 1, ?4, ?5, ?6, ?7, ?7)",
                    params![
                        id.to_string(),
                        name,
                        &future,
                        protected,
                        mode,
                        owner.to_string(),
                        &now,
                    ],
                )
                .expect("insert scheduled_job");
        }
    }

    // #9646: Missing target without `self_halt: true` -> `agent_halt_target_required`.
    for bad in [json!({}), json!({ "self_halt": false })] {
        let err = call_as_worker(&instance, &view, &parent, "AgentHalt", bad)
            .error
            .expect("missing halt target must fail");
        assert_eq!(err.code, INVALID_PARAMS);
        assert_eq!(refusal_code(&err), Some(AGENT_HALT_TARGET_REQUIRED));
    }

    // #9646: Contradictory `self_halt` / `session_id` combinations -> `agent_halt_invalid_request`.
    for bad in [
        json!({ "session_id": c_run_id, "self_halt": true }),
        json!({ "session_id": parent.session_id, "self_halt": false }),
    ] {
        let err = call_as_worker(&instance, &view, &parent, "AgentHalt", bad)
            .error
            .expect("contradictory halt flags must fail");
        assert_eq!(err.code, INVALID_PARAMS);
        assert_eq!(refusal_code(&err), Some(AGENT_HALT_INVALID_REQUEST));
    }

    // #9646: Uncontrolled target (parent, sibling, foreign, nonexistent) -> uniform `session_not_found`.
    for target in [
        parent.session_id,
        fresh_child_id,
        foreign.session_id,
        Uuid::new_v4(),
    ] {
        let err = call_as_worker(
            &instance,
            &view,
            &c_run,
            "AgentHalt",
            json!({ "session_id": target }),
        )
        .error
        .expect("uncontrolled halt must fail");
        assert_eq!(err.code, INVALID_PARAMS);
        assert_eq!(refusal_code(&err), Some(SEED_SESSION_NOT_FOUND));
    }

    // #9646: Root halts running `c_run` via >=8-hex prefix.
    let c_run_prefix = &c_run_id.simple().to_string()[..12];
    let halted = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentHalt",
        json!({ "session_id": c_run_prefix }),
    )
    .result
    .expect("root AgentHalt on running child must succeed");
    assert_eq!(halted["halted"], true);
    assert_eq!(halted["session_id"], c_run_id.to_string());

    // #9646: Child token is immediately dead, status is Interrupted, OperatorPause == None.
    let c_run_dead = call_as_worker(&instance, &view, &c_run, "AgentGetStatus", json!({}))
        .error
        .expect("halted child token must be revoked");
    assert_eq!(c_run_dead.code, INVALID_REQUEST);
    wait_for_status(&instance, &view, c_run_id, SessionStatus::Interrupted);
    {
        let store = Store::open_seed(&instance.home.join("seed.db")).expect("open seed.db");
        assert_eq!(
            store.get_operator_pause(c_run_id).expect("pause"),
            OperatorPause::None,
            "AgentHalt must never set OperatorPause"
        );
        for wake_id in [wake_resume, wake_when, wake_on_terminal] {
            let (enabled, reason): (i64, Option<String>) = store
                .conn
                .query_row(
                    "SELECT enabled, disabled_reason FROM main.scheduled_jobs WHERE id = ?1",
                    params![wake_id.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .expect("query disabled wake");
            assert_eq!(enabled, 0, "wake {wake_id} must be disabled");
            assert_eq!(reason.as_deref(), Some("disabled_by_halt"));
        }
        for kept_id in [wake_protected, wake_parent] {
            let enabled: i64 = store
                .conn
                .query_row(
                    "SELECT enabled FROM main.scheduled_jobs WHERE id = ?1",
                    params![kept_id.to_string()],
                    |row| row.get(0),
                )
                .expect("query kept wake");
            assert_eq!(
                enabled, 1,
                "protected/other wake {kept_id} must stay enabled"
            );
        }
    }

    // #9646: Because `AgentHalt` left `OperatorPause == None`, root CAN continue `c_run`!
    let resumed = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentContinueChild",
        json!({ "session_id": c_run_id, "query": "AUTO_FINISH resume after agent halt" }),
    )
    .result
    .expect("parent must be able to AgentContinueChild an agent-halted child");
    assert_eq!(resumed["session_id"], c_run_id.to_string());
    wait_for_status(&instance, &view, c_run_id, SessionStatus::Completed);

    // #9646: Halting an already-idle child STILL withdraws its armed unprotected wakes.
    let idle_halt = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentHalt",
        json!({ "session_id": fresh_child_id }),
    )
    .error
    .expect("idle child halt returns session_not_running");
    assert_eq!(idle_halt.code, INVALID_PARAMS);
    assert_eq!(refusal_code(&idle_halt), Some("session_not_running"));
    {
        let store = Store::open_seed(&instance.home.join("seed.db")).expect("open seed.db");
        let (enabled, reason): (i64, Option<String>) = store
            .conn
            .query_row(
                "SELECT enabled, disabled_reason FROM main.scheduled_jobs WHERE id = ?1",
                params![wake_idle_later.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("query idle child wake");
        assert_eq!(enabled, 0, "idle halt must still withdraw armed wakes");
        assert_eq!(reason.as_deref(), Some("disabled_by_halt"));
    }

    // #9646: `WaitingApproval` child halt preserves any pre-existing `OperatorPause`!
    let c_wait_id: Uuid = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentSpawnChild",
        json!({ "query": "ASK_QUESTION waiting child", "idempotency_key": "halt-wait" }),
    )
    .result
    .expect("spawn waiting child")["session_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    wait_for_status(&instance, &view, c_wait_id, SessionStatus::WaitingApproval);
    {
        let store = Store::open_seed(&instance.home.join("seed.db")).expect("open seed.db");
        store
            .set_operator_pause(c_wait_id, OperatorPause::Soft)
            .expect("set soft pause on waiting child");
    }
    let wait_halt = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentHalt",
        json!({ "session_id": c_wait_id }),
    )
    .result
    .expect("AgentHalt on WaitingApproval child must succeed");
    assert_eq!(wait_halt["halted"], true);
    assert_eq!(wait_halt["session_id"], c_wait_id.to_string());
    wait_for_status(&instance, &view, c_wait_id, SessionStatus::Interrupted);
    {
        let store = Store::open_seed(&instance.home.join("seed.db")).expect("open seed.db");
        assert_eq!(
            store.get_operator_pause(c_wait_id).expect("pause"),
            OperatorPause::Soft,
            "WaitingApproval AgentHalt must preserve pre-existing OperatorPause::Soft"
        );
    }
    let wait_cont_err = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentContinueChild",
        json!({ "session_id": c_wait_id, "query": "should stay paused" }),
    )
    .error
    .expect("preserved Soft pause must still block AgentContinueChild");
    assert_eq!(refusal_code(&wait_cont_err), Some("operator_paused"));

    // #9646: Self-halt (`self_halt: true`) on a provider trapping SIGINT for 1.4s returns
    // #9646: IMMEDIATELY without awaiting `slot.settled` (no deadlock!), immediately revokes
    // #9646: caller's token, and settles cleanly to `Interrupted` with `OperatorPause == None`.
    let c_self_id: Uuid = call_as_worker(
        &instance,
        &view,
        &parent,
        "AgentSpawnChild",
        json!({ "query": "TRAP_INT_DELAY self halt child", "idempotency_key": "halt-self" }),
    )
    .result
    .expect("spawn self-halt child")["session_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let c_self = wait_for_worker_turn(&instance, c_self_id, 1);

    let started = Instant::now();
    let self_halt_res = call_as_worker(
        &instance,
        &view,
        &c_self,
        "AgentHalt",
        json!({ "self_halt": true }),
    )
    .result
    .expect("self_halt: true must succeed immediately");
    let elapsed = started.elapsed();
    assert_eq!(self_halt_res["halted"], true);
    assert_eq!(self_halt_res["session_id"], c_self_id.to_string());
    assert!(
        elapsed < Duration::from_secs(1),
        "self-halt must return immediately without waiting for 1.4s SIGINT trap or 15s cap (took {elapsed:?})"
    );

    // #9646: Caller's token is IMMEDIATELY revoked before provider finishes exiting!
    let immediate_revoked = call_as_worker(&instance, &view, &c_self, "AgentGetStatus", json!({}))
        .error
        .expect("self-halted token must be revoked immediately");
    assert_eq!(immediate_revoked.code, INVALID_REQUEST);
    assert_eq!(
        refusal_code(&immediate_revoked),
        Some("agent_verb_unknown_session_token")
    );

    wait_for_status(&instance, &view, c_self_id, SessionStatus::Interrupted);
    {
        let store = Store::open_seed(&instance.home.join("seed.db")).expect("open seed.db");
        assert_eq!(
            store.get_operator_pause(c_self_id).expect("pause"),
            OperatorPause::None,
            "self-halt must leave OperatorPause == None"
        );
    }

    release_worker(&instance, &view, &foreign);
    release_worker(&instance, &view, &parent);
    assert!(instance.stop().success());
}

// #9646: Round-2 regressions covering:
// #9646: (1) JSON array params rejected on `AgentSpawnChild`, `AgentContinueChild`, `AgentHalt`;
// #9646: (2) `UpdateSessionProject` moving a child or root out of a project denies `+issue` Reach
// #9646:     (`issue_not_found`, zero stale-provenance laundering) and updates child `project_id`;
// #9646: (3) `WaitingApproval` child with `manager_operator_pause:<sid> = "answer_hold"` halted via
// #9646:     `AgentHalt` preserves `"answer_hold"` byte-for-byte and atomically withdraws wakes;
// #9646: (4) `AgentSpawnChild` replay carrying a retired turn-1 bearer still returns `deduplicated: true`
// #9646:     on root's continued turn 2 while `sessions.query` holds `[REDACTED]`;
// #9646: (5) unstarted pre-provider failed child rows (`Failed` + NULL `claude_session_id` + 0 events)
// #9646:     do not consume the 8-child cap.
#[cfg(target_os = "linux")]
#[test]
fn round2_regressions_project_move_answer_hold_retired_bearer_arrays_and_pre_provider_failures() {
    let root = disk_scratch();
    let repo_a = repository(&root.path().join("repo-r2-a"));
    let repo_b = repository(&root.path().join("repo-r2-b"));
    let (mut instance, view) = with_peer_cgroup(root.path(), "daemon-r2");
    instance.install_provider(LIFECYCLE_PROVIDER);
    run_unfenced(&instance, &view);

    let proj_a = register_project(&instance, &view, "r2-alpha", &repo_a);
    let proj_b = register_project(&instance, &view, "r2-beta", &repo_b);
    let proj_c: Project = {
        set_peer_cgroup(&view, "0::/\n");
        instance
            .client()
            .read("CreateProject", json!({ "name": "r2-gamma", "path": null }))
    };
    let proj_c = proj_c.id;
    let issue_a = create_operator_issue(&instance, &view, proj_a, "R2 project A issue");

    let parent_t1 = launch_root_worker(
        &instance,
        &view,
        &repo_a,
        Some(proj_a),
        Some(issue_a.display_number),
        "r2 root turn 1",
    );

    // #9646: (1) JSON array params are rejected on all 3 S6/S4c RPC handlers.
    for (method, arr, want_code) in [
        (
            "AgentSpawnChild",
            json!(["q", "k"]),
            AGENT_SPAWN_INVALID_REQUEST,
        ),
        (
            "AgentContinueChild",
            json!(["01234567", "next"]),
            AGENT_CONTINUE_INVALID_REQUEST,
        ),
        ("AgentHalt", json!([null, true]), AGENT_HALT_INVALID_REQUEST),
    ] {
        let err = call_as_worker(&instance, &view, &parent_t1, method, arr)
            .error
            .unwrap_or_else(|| panic!("{method} must reject JSON array params"));
        assert_eq!(err.code, INVALID_PARAMS);
        assert_eq!(
            refusal_code(&err),
            Some(want_code),
            "{method}: {}",
            err.message
        );
    }

    // #9646: (2a) Child creates `issue_child` in `proj_a`; moving child to `proj_b` via
    // #9646: `UpdateSessionProject` revokes parent's Reach so `AgentSpawnChild +issue` fails
    // #9646: with uniform `issue_not_found` (zero laundering via stale `launch_project_id`).
    let child_id: Uuid = call_as_worker(
        &instance,
        &view,
        &parent_t1,
        "AgentSpawnChild",
        json!({
            "query": "r2 child creator",
            "idempotency_key": "r2-child-creator",
        }),
    )
    .result
    .expect("spawn r2 child")["session_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let child = wait_for_worker_turn(&instance, child_id, 1);

    let child_issue_res = call_as_worker(
        &instance,
        &view,
        &child,
        "AgentCreateIssue",
        json!({
            "title": "Child owned issue in proj_a",
            "idempotency_key": "r2-child-issue-1",
        }),
    )
    .result
    .expect("child creates issue in proj_a");
    let child_issue_id: Uuid = child_issue_res["issue"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // #9646: Before move, parent reaches `child_issue_id`.
    let reached_before = call_as_worker(
        &instance,
        &view,
        &parent_t1,
        "AgentGetIssue",
        json!({ "id": child_issue_id }),
    );
    assert!(
        reached_before.result.is_some(),
        "parent reaches child issue before move"
    );

    // #9646: Move child to `proj_b` via operator `UpdateSessionProject`.
    set_peer_cgroup(&view, "0::/\n");
    instance
        .client()
        .call(
            "UpdateSessionProject",
            json!({ "session_id": child_id, "project_id": proj_b }),
        )
        .expect("UpdateSessionProject child -> proj_b");

    // #9646: After moving child out of `proj_a`, parent CANNOT bind `child_issue_id` on spawn.
    let moved_err = call_as_worker(
        &instance,
        &view,
        &parent_t1,
        "AgentSpawnChild",
        json!({
            "query": "should not launder reach",
            "idempotency_key": "r2-launder-1",
            "issue": child_issue_id,
        }),
    )
    .error
    .expect("moved child issue must not be bindable");
    assert_eq!(moved_err.code, INVALID_PARAMS);
    assert_eq!(refusal_code(&moved_err), Some("issue_not_found"));

    // #9646: (2b) Moving a root out of `proj_a` into `proj_b` denies binding `issue_a` AND
    // #9646: causes newly spawned children to inherit current `sessions.project_id` (`proj_b`).
    let moved_root = launch_root_worker(
        &instance,
        &view,
        &repo_a,
        Some(proj_a),
        Some(issue_a.display_number),
        "r2 root to move",
    );
    set_peer_cgroup(&view, "0::/\n");
    instance
        .client()
        .call(
            "UpdateSessionProject",
            json!({ "session_id": moved_root.session_id, "project_id": proj_b }),
        )
        .expect("UpdateSessionProject root -> proj_b");
    let root_moved_issue_err = call_as_worker(
        &instance,
        &view,
        &moved_root,
        "AgentSpawnChild",
        json!({
            "query": "cannot bind old project issue",
            "idempotency_key": "r2-root-move-issue",
            "issue": issue_a.id,
        }),
    )
    .error
    .expect("moved root must not bind old project issue");
    assert_eq!(root_moved_issue_err.code, INVALID_PARAMS);
    assert_eq!(refusal_code(&root_moved_issue_err), Some("issue_not_found"));

    // #9646: Moving `moved_root` (launched in `repo_a`) to `proj_b` (`repo_b`) must also refuse
    // #9646: spawn without `+issue` via `project_repository_mismatch` (never spawning into stale
    // #9646: `proj_a` or silently jumping repositories) AND leave no durable spawn receipt.
    let repo_mismatch_err = call_as_worker(
        &instance,
        &view,
        &moved_root,
        "AgentSpawnChild",
        json!({
            "query": "AUTO_FINISH moved root child",
            "idempotency_key": "r2-root-move-child",
        }),
    )
    .error
    .expect("cross-repo moved root spawn must fail with project_repository_mismatch");
    assert_eq!(repo_mismatch_err.code, INVALID_PARAMS);
    assert_eq!(
        refusal_code(&repo_mismatch_err),
        Some("project_repository_mismatch")
    );

    // #9646: Move `moved_root` to pathless `proj_c`: binding `issue_a` still fails with
    // #9646: `issue_not_found`, while retrying key `r2-root-move-child` now succeeds (proving
    // #9646: pre-provider failure persisted no receipt) and inherits `proj_c` (not stale `proj_a`).
    set_peer_cgroup(&view, "0::/\n");
    instance
        .client()
        .call(
            "UpdateSessionProject",
            json!({ "session_id": moved_root.session_id, "project_id": proj_c }),
        )
        .expect("UpdateSessionProject root -> proj_c");
    let root_proj_c_issue_err = call_as_worker(
        &instance,
        &view,
        &moved_root,
        "AgentSpawnChild",
        json!({
            "query": "still cannot bind proj_a issue",
            "idempotency_key": "r2-root-move-issue-c",
            "issue": issue_a.id,
        }),
    )
    .error
    .expect("moved root in proj_c must not bind proj_a issue");
    assert_eq!(root_proj_c_issue_err.code, INVALID_PARAMS);
    assert_eq!(
        refusal_code(&root_proj_c_issue_err),
        Some("issue_not_found")
    );

    let moved_child_res = call_as_worker(
        &instance,
        &view,
        &moved_root,
        "AgentSpawnChild",
        json!({
            "query": "AUTO_FINISH moved root child",
            "idempotency_key": "r2-root-move-child",
        }),
    )
    .result
    .expect("moved root can spawn in pathless proj_c after pre-provider refusal");
    assert_eq!(moved_child_res["deduplicated"], false);
    let moved_child_id: Uuid = moved_child_res["session_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    wait_for_status(&instance, &view, moved_child_id, SessionStatus::Completed);
    set_peer_cgroup(&view, "0::/\n");
    let moved_child_row: Session = instance
        .client()
        .read("GetSession", json!({ "session_id": moved_child_id }));
    assert_eq!(
        moved_child_row.project_id,
        Some(proj_c),
        "child of moved root must inherit current sessions.project_id (proj_c), not stale launch_project_id"
    );

    // #9646: (3) `WaitingApproval` child with `manager_operator_pause:<sid> = "answer_hold"`
    // #9646: halted via `AgentHalt` preserves `"answer_hold"` byte-for-byte and withdraws wakes.
    let c_wait_id: Uuid = call_as_worker(
        &instance,
        &view,
        &parent_t1,
        "AgentSpawnChild",
        json!({
            "query": "ASK_QUESTION r2 answer_hold child",
            "idempotency_key": "r2-wait-answer-hold",
        }),
    )
    .result
    .expect("spawn waiting child")["session_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    wait_for_status(&instance, &view, c_wait_id, SessionStatus::WaitingApproval);
    let wake_id = Uuid::new_v4();
    {
        let store = Store::open_seed(&instance.home.join("seed.db")).expect("open seed.db");
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        store
            .conn
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS main.scheduled_jobs (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    message TEXT NOT NULL,
                    schedule_json TEXT NOT NULL,
                    last_fired_at TEXT,
                    next_fire_at TEXT NOT NULL,
                    enabled INTEGER NOT NULL DEFAULT 1,
                    protected INTEGER NOT NULL DEFAULT 0,
                    disabled_reason TEXT,
                    wake_mode TEXT,
                    wake_session_id TEXT,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );",
            )
            .expect("create scheduled_jobs table");
        store
            .conn
            .execute(
                "INSERT INTO main.scheduled_jobs \
                 (id, name, message, schedule_json, next_fire_at, enabled, protected, wake_mode, wake_session_id, created_at, updated_at) \
                 VALUES (?1, 'w-wait', 'wake', '{}', ?2, 1, 0, 'when', ?3, ?2, ?2)",
                params![wake_id.to_string(), &now, c_wait_id.to_string()],
            )
            .expect("insert waiting child wake");
        store
            .conn
            .execute(
                "INSERT INTO daemon_settings (key, value, updated_at) VALUES (?1, 'answer_hold', ?2) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                params![format!("manager_operator_pause:{c_wait_id}"), &now],
            )
            .expect("set answer_hold");
    }
    let wait_halt = call_as_worker(
        &instance,
        &view,
        &parent_t1,
        "AgentHalt",
        json!({ "session_id": c_wait_id }),
    )
    .result
    .expect("AgentHalt on answer_hold WaitingApproval child must succeed");
    assert_eq!(wait_halt["halted"], true);
    assert_eq!(wait_halt["session_id"], c_wait_id.to_string());
    wait_for_status(&instance, &view, c_wait_id, SessionStatus::Interrupted);
    {
        let store = Store::open_seed(&instance.home.join("seed.db")).expect("open seed.db");
        let raw_pause: Option<String> = store
            .conn
            .query_row(
                "SELECT value FROM daemon_settings WHERE key = ?1",
                params![format!("manager_operator_pause:{c_wait_id}")],
                |row| row.get(0),
            )
            .ok();
        assert_eq!(
            raw_pause.as_deref(),
            Some("answer_hold"),
            "AgentHalt must preserve manager_operator_pause = 'answer_hold' byte-for-byte"
        );
        let (enabled, reason): (i64, Option<String>) = store
            .conn
            .query_row(
                "SELECT enabled, disabled_reason FROM main.scheduled_jobs WHERE id = ?1",
                params![wake_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("query waiting child wake");
        assert_eq!(enabled, 0);
        assert_eq!(reason.as_deref(), Some("disabled_by_halt"));
    }
    let cont_answer_hold = call_as_worker(
        &instance,
        &view,
        &parent_t1,
        "AgentContinueChild",
        json!({ "session_id": c_wait_id, "query": "blocked by answer_hold" }),
    )
    .error
    .expect("answer_hold must still block AgentContinueChild");
    assert_eq!(refusal_code(&cont_answer_hold), Some("operator_paused"));

    // #9646: (4) Bearer-lifetime-invariant SHA-256 idempotency replay across turn boundary:
    // #9646: spawn on turn 1 with live bearer T1 in query + idempotency_key, settle turn 1
    // #9646: (retiring T1), continue root to turn 2, and replay the exact same payload!
    let bearer_payload = json!({
        "query": format!("AUTO_FINISH retired-bearer-replay {}", parent_t1.token),
        "idempotency_key": format!("r2-retired-key-{}", parent_t1.token),
    });
    let bearer_spawn = call_as_worker(
        &instance,
        &view,
        &parent_t1,
        "AgentSpawnChild",
        bearer_payload.clone(),
    )
    .result
    .expect("turn 1 spawn with live bearer succeeds");
    assert_eq!(bearer_spawn["deduplicated"], false);
    let bearer_child_id: Uuid = bearer_spawn["session_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    wait_for_status(&instance, &view, bearer_child_id, SessionStatus::Completed);
    set_peer_cgroup(&view, "0::/\n");
    let bearer_child_row: Session = instance
        .client()
        .read("GetSession", json!({ "session_id": bearer_child_id }));
    assert!(
        bearer_child_row.query.contains("[REDACTED]")
            && !bearer_child_row.query.contains(&parent_t1.token),
        "persisted child query must redact live bearer: {}",
        bearer_child_row.query
    );

    // #9646: Settle root turn 1 (revoking & untracking `parent_t1.token`) and continue to turn 2.
    release_worker(&instance, &view, &parent_t1);
    set_peer_cgroup(&view, "0::/\n");
    instance
        .client()
        .call(
            "ContinueSession",
            json!({
                "session_id": parent_t1.session_id,
                "query": "r2 root turn 2",
            }),
        )
        .expect("ContinueSession root to turn 2");
    let parent_t2 = wait_for_worker_turn(&instance, parent_t1.session_id, 2);
    assert_ne!(parent_t2.token, parent_t1.token);

    // #9646: Replay exact turn-1 payload carrying now-retired `parent_t1.token` -> `deduplicated: true`!
    let retired_replay = call_as_worker(
        &instance,
        &view,
        &parent_t2,
        "AgentSpawnChild",
        bearer_payload,
    )
    .result
    .expect("replay with retired turn-1 bearer must still deduplicate");
    assert_eq!(retired_replay["session_id"], bearer_child_id.to_string());
    assert_eq!(retired_replay["deduplicated"], true);

    // #9646: (5) Unstarted pre-provider failed rows (`Failed` + NULL `claude_session_id` + 0 events)
    // #9646: do not consume `moved_root`'s 8-child budget (1 real child + 8 unstarted failed rows ->
    // #9646: spawning another child still succeeds!).
    {
        let store = Store::open_seed(&instance.home.join("seed.db")).expect("open seed.db");
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        for i in 0..8 {
            let fake_failed_id = Uuid::new_v4();
            store
                .conn
                .execute(
                    "INSERT INTO sessions \
                     (id, status, session_kind, provider, query, working_dir, project_id, parent_id, created_at, updated_at) \
                     VALUES (?1, 'Failed', 'Standard', 'Claude', ?2, ?3, ?4, ?5, ?6, ?6)",
                    params![
                        fake_failed_id.to_string(),
                        format!("unstarted pre-provider fail {i}"),
                        repo_a.to_string_lossy().as_ref(),
                        proj_c.to_string(),
                        moved_root.session_id.to_string(),
                        &now,
                    ],
                )
                .expect("insert unstarted failed child row");
        }
    }
    let after_failed_spawn = call_as_worker(
        &instance,
        &view,
        &moved_root,
        "AgentSpawnChild",
        json!({
            "query": "AUTO_FINISH succeeds despite 8 unstarted pre-provider failed rows",
            "idempotency_key": "r2-after-pre-provider-fails",
        }),
    )
    .result
    .expect("unstarted pre-provider failed rows must not exhaust the 8-child cap");
    let after_failed_id: Uuid = after_failed_spawn["session_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    wait_for_status(&instance, &view, after_failed_id, SessionStatus::Completed);

    // #9646: (6) Started child providers that exit silently (`exit 1` with zero stdout/events
    // #9646: and `claude_session_id IS NULL`) STILL count toward the 8-child cap (via
    // #9646: `seed_child_provider_started:` / `turn_metrics`), while unstarted pre-provider
    // #9646: failures do NOT; and two-state `"pending"` receipts reconcile cleanly.
    let cap_root = launch_root_worker(
        &instance,
        &view,
        &repo_a,
        Some(proj_a),
        Some(issue_a.display_number),
        "r3 silent-exit cap root",
    );
    {
        let store = Store::open_seed(&instance.home.join("seed.db")).expect("open seed.db");
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        for i in 0..8 {
            let fake_failed_id = Uuid::new_v4();
            store
                .conn
                .execute(
                    "INSERT INTO sessions \
                     (id, status, session_kind, provider, query, working_dir, project_id, parent_id, created_at, updated_at) \
                     VALUES (?1, 'Failed', 'Standard', 'Claude', ?2, ?3, ?4, ?5, ?6, ?6)",
                    params![
                        fake_failed_id.to_string(),
                        format!("r3 unstarted pre-provider fail {i}"),
                        repo_a.to_string_lossy().as_ref(),
                        proj_a.to_string(),
                        cap_root.session_id.to_string(),
                        &now,
                    ],
                )
                .expect("insert unstarted failed child row under cap_root");
        }
    }
    let mut silent_ids = Vec::new();
    for i in 1..=8 {
        let resp = call_as_worker(
            &instance,
            &view,
            &cap_root,
            "AgentSpawnChild",
            json!({
                "query": format!("SILENT_FAIL child {i}"),
                "idempotency_key": format!("r3-silent-{i}"),
            }),
        )
        .result
        .unwrap_or_else(|| panic!("silent-exit child {i} must spawn despite 8 unstarted fails"));
        assert_eq!(resp["deduplicated"], false);
        let cid: Uuid = resp["session_id"].as_str().unwrap().parse().unwrap();
        wait_for_status(&instance, &view, cid, SessionStatus::Failed);
        silent_ids.push(cid);
    }
    // #9646: Confirm silent-exit children have NULL `claude_session_id`, 0 events, and started marker.
    {
        let store = Store::open_seed(&instance.home.join("seed.db")).expect("open seed.db");
        for cid in &silent_ids {
            let (claude_sid, ev_count, started_val): (Option<String>, i64, Option<String>) = store
                .conn
                .query_row(
                    "SELECT s.claude_session_id, \
                            (SELECT COUNT(*) FROM conversation_events ce WHERE ce.session_id = s.id), \
                            (SELECT value FROM daemon_settings ds WHERE ds.key = 'seed_child_provider_started:' || s.id) \
                     FROM sessions s WHERE s.id = ?1",
                    params![cid.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .expect("inspect silent child");
            assert!(
                claude_sid.is_none(),
                "silent-exit child has no native session id"
            );
            assert_eq!(ev_count, 0, "silent-exit child emitted zero events");
            assert_eq!(
                started_val.as_deref(),
                Some("1"),
                "started marker must be persisted on provider establishment"
            );
        }
    }
    // #9646: A 9th spawn on `cap_root` MUST be refused because the 8 silent-exit children started.
    let ninth_silent_err = call_as_worker(
        &instance,
        &view,
        &cap_root,
        "AgentSpawnChild",
        json!({
            "query": "AUTO_FINISH ninth after 8 silent exits",
            "idempotency_key": "r3-silent-9",
        }),
    )
    .error
    .expect("8 silent-exit started children must exhaust the 8-child cap");
    assert_eq!(ninth_silent_err.code, INVALID_PARAMS);
    assert_eq!(
        refusal_code(&ninth_silent_err),
        Some(AGENT_SPAWN_CHILD_LIMIT_EXCEEDED)
    );

    // #9646: (7a) `"state": "pending"` reconciliation for an established (started, silent-exit)
    // #9646: child replays `deduplicated: true` with the original child_session_id even at cap 8.
    {
        let store = Store::open_seed(&instance.home.join("seed.db")).expect("open seed.db");
        let prefix = format!("seed_agent_spawn:{}:%", cap_root.session_id);
        let mut stmt = store
            .conn
            .prepare("SELECT key, value FROM daemon_settings WHERE key LIKE ?1")
            .expect("prepare cap_root receipts");
        let rows: Vec<(String, String)> = stmt
            .query_map(params![prefix], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query cap_root receipts")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("collect cap_root receipts");
        let (target_key, target_val) = rows
            .into_iter()
            .find(|(_, v)| v.contains(&silent_ids[0].to_string()))
            .expect("receipt for silent_ids[0]");
        let mut parsed: Value = serde_json::from_str(&target_val).expect("parse receipt");
        assert_eq!(parsed["state"], "started");
        parsed["state"] = json!("pending");
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        store
            .conn
            .execute(
                "UPDATE daemon_settings SET value = ?1, updated_at = ?2 WHERE key = ?3",
                params![parsed.to_string(), &now, &target_key],
            )
            .expect("downgrade established receipt to pending");
    }
    let pending_started_replay = call_as_worker(
        &instance,
        &view,
        &cap_root,
        "AgentSpawnChild",
        json!({
            "query": "SILENT_FAIL child 1",
            "idempotency_key": "r3-silent-1",
        }),
    )
    .result
    .expect("pending receipt for started child must reconcile as deduplicated replay");
    assert_eq!(
        pending_started_replay["session_id"],
        silent_ids[0].to_string()
    );
    assert_eq!(pending_started_replay["deduplicated"], true);

    // #9646: (7b) `"state": "pending"` reconciliation for an unstarted failed child row allows
    // #9646: a fresh retry (`deduplicated: false`) and promotes the replacement to `"started"`.
    let probe_payload = json!({
        "query": "AUTO_FINISH pending stale retry probe",
        "idempotency_key": "r3-stale-pending-probe",
    });
    let probe_first = call_as_worker(
        &instance,
        &view,
        &parent_t2,
        "AgentSpawnChild",
        probe_payload.clone(),
    )
    .result
    .expect("initial probe spawn");
    let probe_first_id: Uuid = probe_first["session_id"].as_str().unwrap().parse().unwrap();
    wait_for_status(&instance, &view, probe_first_id, SessionStatus::Completed);
    let unstarted_crash_id = Uuid::new_v4();
    let probe_receipt_key: String = {
        let store = Store::open_seed(&instance.home.join("seed.db")).expect("open seed.db");
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        store
            .conn
            .execute(
                "INSERT INTO sessions \
                 (id, status, session_kind, provider, query, working_dir, project_id, parent_id, created_at, updated_at) \
                 VALUES (?1, 'Failed', 'Standard', 'Claude', 'crashed before spawn', ?2, ?3, ?4, ?5, ?5)",
                params![
                    unstarted_crash_id.to_string(),
                    repo_a.to_string_lossy().as_ref(),
                    proj_a.to_string(),
                    parent_t2.session_id.to_string(),
                    &now,
                ],
            )
            .expect("insert unstarted crash child row");
        let prefix = format!("seed_agent_spawn:{}:%", parent_t2.session_id);
        let mut stmt = store
            .conn
            .prepare("SELECT key, value FROM daemon_settings WHERE key LIKE ?1")
            .expect("prepare parent_t2 receipts");
        let rows: Vec<(String, String)> = stmt
            .query_map(params![prefix], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query parent_t2 receipts")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("collect parent_t2 receipts");
        let (k, v) = rows
            .into_iter()
            .find(|(_, v)| v.contains(&probe_first_id.to_string()))
            .expect("probe receipt");
        let mut parsed: Value = serde_json::from_str(&v).expect("parse probe receipt");
        parsed["state"] = json!("pending");
        parsed["child_session_id"] = json!(unstarted_crash_id);
        store
            .conn
            .execute(
                "UPDATE daemon_settings SET value = ?1, updated_at = ?2 WHERE key = ?3",
                params![parsed.to_string(), &now, &k],
            )
            .expect("point pending receipt at unstarted crash child");
        k
    };
    let fresh_retry = call_as_worker(
        &instance,
        &view,
        &parent_t2,
        "AgentSpawnChild",
        probe_payload.clone(),
    )
    .result
    .expect("pending receipt pointing to unstarted failure must allow fresh spawn");
    assert_eq!(fresh_retry["deduplicated"], false);
    let fresh_retry_id: Uuid = fresh_retry["session_id"].as_str().unwrap().parse().unwrap();
    assert_ne!(fresh_retry_id, unstarted_crash_id);
    assert_ne!(fresh_retry_id, probe_first_id);
    wait_for_status(&instance, &view, fresh_retry_id, SessionStatus::Completed);
    {
        let store = Store::open_seed(&instance.home.join("seed.db")).expect("open seed.db");
        let updated_raw: String = store
            .conn
            .query_row(
                "SELECT value FROM daemon_settings WHERE key = ?1",
                params![&probe_receipt_key],
                |row| row.get(0),
            )
            .expect("read promoted receipt");
        let updated: Value = serde_json::from_str(&updated_raw).expect("parse promoted receipt");
        assert_eq!(updated["state"], "started");
        assert_eq!(updated["child_session_id"], fresh_retry_id.to_string());
    }
    let replay_after_fresh = call_as_worker(
        &instance,
        &view,
        &parent_t2,
        "AgentSpawnChild",
        probe_payload,
    )
    .result
    .expect("subsequent replay after fresh retry must deduplicate");
    assert_eq!(replay_after_fresh["session_id"], fresh_retry_id.to_string());
    assert_eq!(replay_after_fresh["deduplicated"], true);

    release_worker(&instance, &view, &cap_root);
    release_worker(&instance, &view, &child);
    release_worker(&instance, &view, &moved_root);
    release_worker(&instance, &view, &parent_t2);
    assert!(instance.stop().success());
}
