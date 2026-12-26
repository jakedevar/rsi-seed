// #9639: Integration tests for #9536 S2 — Seed agent Issue binding (`LaunchSession +issue`),
// #9639: `daemon_settings` bindings, `Reach` / `CreatorReach` authority, bearer redaction,
// #9639: durable idempotency, `BoardCommit`, `Agent{GetIssue,ListIssues,CreateIssue,UpdateIssue,UpdateIssueStatus}`,
// #9639: and `seed-agent-mcp --seed` 6-tool catalog parity.

// #9639: Gate `support` under `target_os = "linux"` so Darwin builds emit zero unused warnings.
#[cfg(target_os = "linux")]
mod support;

// #9649: Shared sibling-binary probe fixing Kaizen #9645 stale target-pool MCP binaries.
#[path = "support/sibling_bins.rs"]
mod sibling_bins;

use std::path::Path;
use std::process::{Command, Stdio};

use rsi_common::seed_verbs::{SEED_VERBS, mcp_tools};

#[cfg(target_os = "linux")]
use std::fs;
#[cfg(target_os = "linux")]
use std::io::{BufRead, BufReader, Write};
#[cfg(target_os = "linux")]
use std::os::unix::net::UnixStream;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use chrono::{SecondsFormat, Utc};
#[cfg(target_os = "linux")]
use rsi_common::issue_workspace::{
    ArchiveIssueRequestV1, CreateIssueV2RequestV1, GetIssueInProjectRequestV1,
    IssueDependencyMutationRequestV1, ListIssueEventsV2RequestV1, ListIssueHandoffsRequestV1,
    ListIssueHandoffsResultV1, OperatorIssueMutationResultV1, UpdateIssueStatusV2RequestV1,
};
#[cfg(target_os = "linux")]
use rsi_common::rpc::{
    BusEvent, INTERNAL_ERROR, INVALID_PARAMS, RpcError, RpcRequest, RpcResponse,
};
#[cfg(target_os = "linux")]
use rsi_common::types::{
    AgentGetIssueResultV1, Issue, IssueEventPageV1, IssueStatus, Session, SessionProvider,
    SessionStatus,
};
#[cfg(target_os = "linux")]
use rsid_store::store::Store;
#[cfg(target_os = "linux")]
use rusqlite::params;
#[cfg(target_os = "linux")]
use serde::Serialize;
#[cfg(target_os = "linux")]
use serde_json::{Value, json};
#[cfg(target_os = "linux")]
use support::{Client, Instance, disk_scratch, repository};
#[cfg(target_os = "linux")]
use uuid::Uuid;

// #9639: Stand-in provider that holds a turn open and records its minted token & invocation ID.
#[cfg(target_os = "linux")]
const HOLD_PROVIDER: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
n=$(($(cat "$dir/calls" 2>/dev/null || echo 0) + 1))
echo "$n" > "$dir/calls"
printf '%s' "${SEED_SESSION_TOKEN:-}" > "$dir/token-$n.txt"
printf '%s' "${SEED_MODEL_INVOCATION_ID:-}" > "$dir/inv-$n.txt"
printf '%s' "${SEED_SESSION_ID:-}" > "$dir/sid-$n.txt"
printf '{"type":"system","subtype":"init","session_id":"seed-s2-native-%s","model":"fake-model","claude_code_version":"0.0.0-s2"}\n' "$n"
printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"s2-ready-%s"}]}}\n' "$n"
printf 'ready\n' > "$dir/ready-$n.txt"
while [ ! -e "$dir/release-$n" ]; do sleep 0.05; done
printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":5,"num_turns":1,"total_cost_usd":0.001,"result":"done","session_id":"seed-s2-native-%s"}\n' "$n"
"#;

#[cfg(target_os = "linux")]
struct LiveWorker {
    call_num: usize,
    session_id: Uuid,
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
fn seed_project(instance: &Instance, name: &str, path: Option<&Path>) -> Uuid {
    let db = instance.home.join(rsi_common::identity::DB_FILENAME);
    let store = Store::open_seed(&db).expect("open seed.db");
    let id = Uuid::new_v4();
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
    let path_str = path.map(|p| p.to_string_lossy().into_owned());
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
    labels: &[&str],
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
            labels: labels.iter().map(|s| (*s).to_string()).collect(),
            assignee: None,
            idempotency_key: key.to_string(),
        }),
    );
    res.issue
}

#[cfg(target_os = "linux")]
fn launch_live_worker(
    instance: &Instance,
    view: &Path,
    call_num: usize,
    project_id: Option<Uuid>,
    working_dir: &Path,
    issue: Option<Value>,
) -> LiveWorker {
    set_peer_cgroup(view, "0::/\n");
    let mut payload = json!({
        "query": format!("s2 worker {call_num}"),
        "working_dir": working_dir,
        "provider": SessionProvider::Claude,
        "model": "fake-model",
        "tags": ["s2"],
    });
    if let Some(pid) = project_id {
        payload["project_id"] = json!(pid);
    }
    if let Some(issue_ref) = issue {
        payload["issue"] = issue_ref;
    }
    let result = instance
        .client()
        .call("LaunchSession", payload)
        .expect("LaunchSession succeeds");
    let session_id =
        Uuid::parse_str(result["session_id"].as_str().expect("session_id")).expect("uuid");
    wait_for(&format!("ready-{call_num}"), || {
        instance
            .bin
            .join(format!("ready-{call_num}.txt"))
            .is_file()
            .then_some(())
    });
    let token =
        fs::read_to_string(instance.bin.join(format!("token-{call_num}.txt"))).expect("token");
    assert_eq!(token.len(), 64);
    let inv: Uuid = fs::read_to_string(instance.bin.join(format!("inv-{call_num}.txt")))
        .expect("inv")
        .trim()
        .parse()
        .expect("inv uuid");
    let unit = minted_worker_unit_from_stderr(instance, inv);
    let cgroup = format!("0::/{}/{}\n", rsi_common::identity::SLICE_WORKERS, unit);
    wait_for_status(instance, view, session_id, SessionStatus::Running);
    LiveWorker {
        call_num,
        session_id,
        token,
        cgroup,
    }
}

#[cfg(target_os = "linux")]
fn release_worker(instance: &Instance, view: &Path, worker: &LiveWorker) {
    fs::write(
        instance.bin.join(format!("release-{}", worker.call_num)),
        "go",
    )
    .expect("release worker");
    wait_for_status(instance, view, worker.session_id, SessionStatus::Completed);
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
fn subscribe_board(instance: &Instance, view: &Path) -> BufReader<UnixStream> {
    set_peer_cgroup(view, "0::/\n");
    let mut stream = UnixStream::connect(&instance.socket).expect("connect subscribe");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set read timeout");
    let request = instance.operator_request(
        "Subscribe",
        json!({ "event_types": ["issue_board_changed"] }),
    );
    writeln!(stream, "{}", serde_json::to_string(&request).unwrap()).expect("write subscribe");
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read subscribe ack");
    let ack: RpcResponse = serde_json::from_str(&line).expect("parse subscribe ack");
    assert_eq!(ack.result, Some(json!({"ok": true})), "{line}");
    reader
}

// #9639: Verify `LaunchSession +issue` (by display_number and by UUID, including multiple sessions
// #9639: bound to one Issue) and refusals (`launch_issue_requires_project`, `issue_not_found`).
#[cfg(target_os = "linux")]
#[test]
fn launch_session_issue_binding_and_refusals() {
    let tmp = disk_scratch();
    let (mut instance, view) = with_peer_cgroup(tmp.path(), "launch_bind");
    instance.install_provider(HOLD_PROVIDER);
    run_unfenced(&instance, &view);

    let proj_a_dir = repository(&instance.work.join("proj-a"));
    let proj_b_dir = repository(&instance.work.join("proj-b"));
    let unbound_dir = instance.work.join("no-project");
    fs::create_dir_all(&unbound_dir).expect("no-project");

    let proj_a = seed_project(&instance, "proj-a", Some(&proj_a_dir));
    let proj_b = seed_project(&instance, "proj-b", Some(&proj_b_dir));

    let issue_a = create_operator_issue(
        &instance,
        &view,
        proj_a,
        "Bindable task A",
        "Initial body A",
        &["s2"],
        "op-create-a",
    );
    let archived_a = create_operator_issue(
        &instance,
        &view,
        proj_a,
        "Archived task",
        "Will archive",
        &[],
        "op-create-arch",
    );
    let issue_b = create_operator_issue(
        &instance,
        &view,
        proj_b,
        "Other project task",
        "Body B",
        &[],
        "op-create-b",
    );

    // #9639: Close then archive `archived_a` via operator RPC.
    set_peer_cgroup(&view, "0::/\n");
    instance
        .client()
        .call(
            "UpdateIssueStatusV2",
            to_params(&UpdateIssueStatusV2RequestV1 {
                project_id: proj_a,
                issue_id: archived_a.id,
                expected_row_version: archived_a.row_version,
                idempotency_key: "op-close-arch".to_string(),
                status: IssueStatus::Closed,
            }),
        )
        .expect("UpdateIssueStatusV2");
    instance
        .client()
        .call(
            "ArchiveIssue",
            to_params(&ArchiveIssueRequestV1 {
                project_id: proj_a,
                issue_id: archived_a.id,
                expected_row_version: archived_a.row_version + 1,
                idempotency_key: "op-archive-a".to_string(),
            }),
        )
        .expect("ArchiveIssue");

    // #9639: Refusal 1 — `issue` without resolved `project_id` -> `launch_issue_requires_project`.
    let no_proj_err = instance
        .client()
        .call(
            "LaunchSession",
            json!({
                "query": "missing project",
                "working_dir": unbound_dir,
                "provider": SessionProvider::Claude,
                "model": "fake-model",
                "tags": ["s2"],
                "issue": issue_a.display_number,
            }),
        )
        .expect_err("issue without project must fail");
    assert_eq!(no_proj_err.code, INVALID_PARAMS);
    assert_eq!(
        refusal_code(&no_proj_err),
        Some("launch_issue_requires_project")
    );

    // #9639: Refusal 2 — missing, archived, or foreign-project Issue -> `issue_not_found`.
    for bad_ref in [
        json!(999_999),
        json!(Uuid::new_v4()),
        json!(archived_a.id),
        json!(archived_a.display_number),
        json!(issue_b.id),
        json!(issue_b.display_number),
    ] {
        let err = instance
            .client()
            .call(
                "LaunchSession",
                json!({
                    "query": "bad issue ref",
                    "working_dir": proj_a_dir,
                    "project_id": proj_a,
                    "provider": SessionProvider::Claude,
                    "model": "fake-model",
                    "tags": ["s2"],
                    "issue": bad_ref,
                }),
            )
            .expect_err("invalid/archived/foreign issue must fail");
        assert_eq!(err.code, INVALID_PARAMS, "{bad_ref}");
        assert_eq!(refusal_code(&err), Some("issue_not_found"), "{bad_ref}");
    }

    // #9639: Bind session 1 by `display_number` and session 2 by `Uuid` to the SAME Issue
    // #9639: (proving `daemon_settings` supports multiple sessions bound to one Issue).
    let w1 = launch_live_worker(
        &instance,
        &view,
        1,
        Some(proj_a),
        &proj_a_dir,
        Some(json!(issue_a.display_number)),
    );
    let w2 = launch_live_worker(
        &instance,
        &view,
        2,
        Some(proj_a),
        &proj_a_dir,
        Some(json!(issue_a.id)),
    );

    set_peer_cgroup(&view, "0::/\n");
    let s1: Session = instance
        .client()
        .read("GetSession", json!({ "session_id": w1.session_id }));
    let s2: Session = instance
        .client()
        .read("GetSession", json!({ "session_id": w2.session_id }));
    let expected_ident = format!("#{}", issue_a.display_number);
    assert_eq!(
        s1.issue_identifier.as_deref(),
        Some(expected_ident.as_str())
    );
    assert_eq!(
        s2.issue_identifier.as_deref(),
        Some(expected_ident.as_str())
    );

    let db = instance.home.join(rsi_common::identity::DB_FILENAME);
    let store = Store::open_seed(&db).expect("open seed.db");
    for sid in [w1.session_id, w2.session_id] {
        let bound: String = store
            .conn
            .query_row(
                "SELECT value FROM daemon_settings WHERE key = ?1",
                params![format!("seed_issue_binding:{sid}")],
                |row| row.get(0),
            )
            .expect("binding in daemon_settings");
        assert_eq!(bound, issue_a.id.to_string());
    }
    let schema_version: i32 = store
        .conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("query PRAGMA user_version");
    assert_eq!(
        schema_version,
        rsid_store::store::SEED_SCHEMA_BASELINE_VERSION,
        "seed baseline schema version must stay untouched"
    );
    let has_dispatch_table: i64 = store
        .conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'issue_tracker_dispatches'",
            [],
            |row| row.get(0),
        )
        .expect("query sqlite_master");
    assert_eq!(
        has_dispatch_table, 0,
        "seed baseline schema has no issue_tracker_dispatches table"
    );

    // #9639: Both bound workers can read the same bound Issue.
    for w in [&w1, &w2] {
        let got = agent_call(
            &instance,
            &view,
            w,
            "AgentGetIssue",
            json!({ "id": issue_a.id }),
        )
        .result
        .expect("bound worker reads issue");
        assert_eq!(got["id"], json!(issue_a.id));
        assert_eq!(got["display_number"], json!(issue_a.display_number));
    }

    release_worker(&instance, &view, &w1);
    release_worker(&instance, &view, &w2);

    // #9639: A failed fresh `LaunchSession +issue` (provider spawn failure after provenance write)
    // #9639: cleans up `seed_issue_binding:<session_id>` in `fail_start` leaving zero orphan rows.
    fs::remove_file(instance.bin.join("claude")).expect("remove stand-in claude binary");
    set_peer_cgroup(&view, "0::/\n");
    let spawn_err = instance
        .client()
        .call(
            "LaunchSession",
            json!({
                "query": "spawn failure cleanup check",
                "working_dir": proj_a_dir,
                "project_id": proj_a,
                "provider": SessionProvider::Claude,
                "model": "fake-model",
                "tags": ["s2"],
                "issue": issue_a.id,
            }),
        )
        .expect_err("missing provider binary must fail fresh launch");
    assert_eq!(spawn_err.code, INTERNAL_ERROR);
    let binding_rows: i64 = store
        .conn
        .query_row(
            "SELECT COUNT(*) FROM daemon_settings WHERE key LIKE 'seed_issue_binding:%'",
            [],
            |row| row.get(0),
        )
        .expect("count seed_issue_binding rows");
    assert_eq!(
        binding_rows, 2,
        "failed fresh launch must not leave an orphan seed_issue_binding row"
    );

    assert!(instance.stop().success());
}

// #9639: End-to-end bound worker Issue workflows: Get/List/Update/Create/UpdateStatus,
// #9639: append-only body guard, handoff pagination, CAS, durable idempotency, token redaction,
// #9639: zero `#N` auto-deps, `Reach`-before-`limit`, `CreatorReach` status gate, and `BoardCommit`.
#[cfg(target_os = "linux")]
#[test]
fn bound_worker_reads_updates_creates_redacts_and_transitions_own_issue() {
    let tmp = disk_scratch();
    let (mut instance, view) = with_peer_cgroup(tmp.path(), "worker_ops");
    instance.install_provider(HOLD_PROVIDER);
    run_unfenced(&instance, &view);

    let proj_dir = repository(&instance.work.join("proj"));
    let proj_id = seed_project(&instance, "proj", Some(&proj_dir));

    // #9639: Create 5 unreached operator Issues BEFORE the bound Issue to test Reach-before-limit!
    let mut unreached_ids = Vec::new();
    for i in 1..=5 {
        let u = create_operator_issue(
            &instance,
            &view,
            proj_id,
            &format!("Unreached operator issue {i}"),
            "Private operator body",
            &["s2"],
            &format!("op-unreached-{i}"),
        );
        unreached_ids.push(u.id);
    }

    let bound_issue = create_operator_issue(
        &instance,
        &view,
        proj_id,
        "Bound worker task",
        "Initial specification.",
        &["s2", "alpha"],
        "op-bound",
    );

    // #9639: Add a dependency edge from `bound_issue` to an unreached operator Issue to verify
    // #9639: `AgentGetIssue` filters `blocked_by`/`blocks` strictly to `Reach`.
    set_peer_cgroup(&view, "0::/\n");
    instance
        .client()
        .call(
            "AddIssueDependency",
            to_params(&IssueDependencyMutationRequestV1 {
                project_id: proj_id,
                issue_id: bound_issue.id,
                depends_on_id: unreached_ids[0],
            }),
        )
        .expect("AddIssueDependency");
    let bound_issue: Issue = instance
        .client()
        .read::<rsi_common::issue_workspace::IssueWorkspaceRowV1>(
            "GetIssueInProject",
            to_params(&GetIssueInProjectRequestV1 {
                project_id: proj_id,
                issue_id: bound_issue.id,
            }),
        )
        .issue;

    // #9639: Create 4 more unreached operator Issues AFTER the bound Issue.
    for i in 6..=9 {
        create_operator_issue(
            &instance,
            &view,
            proj_id,
            &format!("Unreached operator issue {i}"),
            "Private operator body",
            &["s2"],
            &format!("op-unreached-{i}"),
        );
    }

    let mut board_sub = subscribe_board(&instance, &view);

    let worker = launch_live_worker(
        &instance,
        &view,
        1,
        Some(proj_id),
        &proj_dir,
        Some(json!(bound_issue.display_number)),
    );

    // #9639: Verify `AgentGetIssue` works with `id`, `issue_id`, and `display_number`, and omits
    // #9639: unreached `blocked_by` Issue so sibling/operator IDs cannot leak.
    for selector in [
        json!({ "id": bound_issue.display_number }),
        json!({ "id": bound_issue.id }),
        json!({ "issue_id": bound_issue.id }),
        json!({ "display_number": bound_issue.display_number }),
    ] {
        let got_val = agent_call(&instance, &view, &worker, "AgentGetIssue", selector.clone())
            .result
            .unwrap_or_else(|| panic!("AgentGetIssue failed for {selector}"));
        let got: AgentGetIssueResultV1 = serde_json::from_value(got_val).expect("decode get issue");
        assert_eq!(got.issue.id, bound_issue.id);
        assert!(
            got.blocked_by.is_empty(),
            "unreached dependency must be filtered out of blocked_by: {:?}",
            got.blocked_by
        );
        assert_eq!(got.handoffs_total, 0);
    }

    // #9639: Disallowed unknown fields rejected via `deny_unknown_fields`.
    for (method, bad_params) in [
        (
            "AgentGetIssue",
            json!({ "id": bound_issue.id, "project_id": proj_id }),
        ),
        (
            "AgentGetIssue",
            json!({ "id": bound_issue.id, "review_assignment_id": Uuid::new_v4() }),
        ),
        ("AgentListIssues", json!({ "project_id": proj_id })),
        ("AgentListIssues", json!({ "archive": "All" })),
        ("AgentListIssues", json!({ "ready": true })),
        (
            "AgentCreateIssue",
            json!({ "title": "x", "idempotency_key": "bad", "assignee": "operator" }),
        ),
        (
            "AgentCreateIssue",
            json!({ "title": "x", "idempotency_key": "bad", "project_id": proj_id }),
        ),
        (
            "AgentUpdateIssue",
            json!({
                "id": bound_issue.id,
                "expected_row_version": bound_issue.row_version,
                "idempotency_key": "bad",
                "body": "Initial specification.\nmore",
                "replace_body": true
            }),
        ),
        (
            "AgentUpdateIssueStatus",
            json!({
                "id": bound_issue.id,
                "status": "Closed",
                "expected_row_version": bound_issue.row_version,
                "idempotency_key": "bad",
                "project_id": proj_id
            }),
        ),
    ] {
        let err = agent_call(&instance, &view, &worker, method, bad_params.clone())
            .error
            .unwrap_or_else(|| panic!("{method} accepted disallowed field: {bad_params}"));
        assert_eq!(
            refusal_code(&err),
            Some("agent_issue_invalid_request"),
            "{method}: {}",
            err.message
        );
    }

    // #9639: `AgentUpdateIssue` refuses `body_would_drop_tail` when existing body prefix is dropped.
    let drop_err = agent_call(
        &instance,
        &view,
        &worker,
        "AgentUpdateIssue",
        json!({
            "id": bound_issue.id,
            "expected_row_version": bound_issue.row_version,
            "idempotency_key": "drop-attempt",
            "body": "Replaced body without prefix",
        }),
    )
    .error
    .expect("body_would_drop_tail must fail");
    assert_eq!(refusal_code(&drop_err), Some("body_would_drop_tail"));

    // #9639: `AgentUpdateIssue` refuses `stale_row_version`.
    let stale_err = agent_call(
        &instance,
        &view,
        &worker,
        "AgentUpdateIssue",
        json!({
            "id": bound_issue.id,
            "expected_row_version": bound_issue.row_version + 5,
            "idempotency_key": "stale-attempt",
            "handoff": "checkpoint",
        }),
    )
    .error
    .expect("stale_row_version must fail");
    assert_eq!(refusal_code(&stale_err), Some("stale_row_version"));

    // #9639: `AgentUpdateIssue` succeeds with body append + handoff + token redaction!
    let update1_params = json!({
        "id": bound_issue.id,
        "expected_row_version": bound_issue.row_version,
        "idempotency_key": "upd-1",
        "body": format!("{}\nAppended body token={}", bound_issue.body, worker.token),
        "handoff": format!("Handoff 1 token={}", worker.token),
        "include_issue": true,
    });
    let upd1 = agent_call(
        &instance,
        &view,
        &worker,
        "AgentUpdateIssue",
        update1_params.clone(),
    )
    .result
    .expect("AgentUpdateIssue body+handoff");
    assert_eq!(upd1["deduplicated"], false);
    assert_eq!(upd1["row_version"], bound_issue.row_version + 1);
    assert_eq!(upd1["handoff_sequence"], 1);
    let updated_body = upd1["issue"]["body"].as_str().expect("issue.body");
    assert!(
        updated_body.contains("Appended body token=[REDACTED]"),
        "{updated_body}"
    );
    assert!(!updated_body.contains(&worker.token));

    // #9639: Exact retry of `upd-1` (with old `expected_row_version`) returns `deduplicated: true`.
    let upd1_replay = agent_call(
        &instance,
        &view,
        &worker,
        "AgentUpdateIssue",
        json!({
            "id": bound_issue.id,
            "expected_row_version": bound_issue.row_version,
            "idempotency_key": "upd-1",
            "body": format!("{}\nAppended body token={}", bound_issue.body, worker.token),
            "handoff": format!("Handoff 1 token={}", worker.token),
            "include_issue": false,
        }),
    )
    .result
    .expect("idempotent replay succeeds");
    assert_eq!(upd1_replay["deduplicated"], true);
    assert_eq!(upd1_replay["row_version"], bound_issue.row_version + 1);
    assert!(upd1_replay.get("issue").is_none());

    // #9639: Different payload under same key returns `idempotency_conflict`.
    let upd1_conflict = agent_call(
        &instance,
        &view,
        &worker,
        "AgentUpdateIssue",
        json!({
            "id": bound_issue.id,
            "expected_row_version": bound_issue.row_version,
            "idempotency_key": "upd-1",
            "handoff": "Different payload under reused key",
        }),
    )
    .error
    .expect("idempotency_conflict must fail");
    assert_eq!(refusal_code(&upd1_conflict), Some("idempotency_conflict"));

    // #9639: Append 3 more handoffs (total 4) and verify `AgentGetIssue` newest-3 + `handoffs_before_sequence`.
    let current_rv = bound_issue.row_version + 1;
    for idx in 2..=4 {
        let r = agent_call(
            &instance,
            &view,
            &worker,
            "AgentUpdateIssue",
            json!({
                "id": bound_issue.id,
                "expected_row_version": current_rv,
                "idempotency_key": format!("handoff-{idx}"),
                "handoff": format!("Handoff #{idx}"),
            }),
        )
        .result
        .expect("handoff-only update");
        assert_eq!(r["handoff_sequence"], idx);
        assert_eq!(r["row_version"], current_rv);
    }
    let page_latest: AgentGetIssueResultV1 = serde_json::from_value(
        agent_call(
            &instance,
            &view,
            &worker,
            "AgentGetIssue",
            json!({ "id": bound_issue.id }),
        )
        .result
        .expect("get latest handoffs"),
    )
    .expect("decode latest");
    assert_eq!(page_latest.handoffs_total, 4);
    let latest_seqs: Vec<i64> = page_latest.handoffs.iter().map(|h| h.sequence).collect();
    assert_eq!(latest_seqs, vec![2, 3, 4]);

    let page_older: AgentGetIssueResultV1 = serde_json::from_value(
        agent_call(
            &instance,
            &view,
            &worker,
            "AgentGetIssue",
            json!({ "id": bound_issue.id, "handoffs_before_sequence": 2 }),
        )
        .result
        .expect("get older handoffs"),
    )
    .expect("decode older");
    assert_eq!(page_older.handoffs_total, 4);
    assert_eq!(page_older.handoffs.len(), 1);
    assert_eq!(page_older.handoffs[0].sequence, 1);
    assert_eq!(page_older.handoffs[0].body, "Handoff 1 token=[REDACTED]");
    assert!(!page_older.handoffs[0].body.contains(&worker.token));

    // #9639: Bound worker is REFUSED `AgentUpdateIssueStatus` on operator-created bound Issue (`issue_status_requires_creator`).
    let status_refused = agent_call(
        &instance,
        &view,
        &worker,
        "AgentUpdateIssueStatus",
        json!({
            "id": bound_issue.id,
            "status": "Closed",
            "expected_row_version": current_rv,
            "idempotency_key": "close-bound-forbidden",
            "note": "trying to close operator issue",
        }),
    )
    .error
    .expect("bound worker must not close operator-created issue");
    assert_eq!(
        refusal_code(&status_refused),
        Some("issue_status_requires_creator")
    );

    // #9639: Worker creates a sub-Issue citing `#1` and `#2` + live token in title & body.
    let create_payload = json!({
        "title": format!("Follow-up subtask token={}", worker.token),
        "body": format!("References #1 and #{} with token={}", bound_issue.display_number, worker.token),
        "priority": 1,
        "labels": ["s2", "subtask"],
        "idempotency_key": "create-sub-1",
    });
    let created = agent_call(
        &instance,
        &view,
        &worker,
        "AgentCreateIssue",
        create_payload.clone(),
    )
    .result
    .expect("AgentCreateIssue succeeds");
    assert_eq!(created["deduplicated"], false);
    let sub_issue: Issue = serde_json::from_value(created["issue"].clone()).expect("decode sub");
    assert_eq!(sub_issue.created_by_session_id, Some(worker.session_id));
    assert_eq!(sub_issue.assignee, None);
    assert_eq!(sub_issue.title, "Follow-up subtask token=[REDACTED]");
    assert!(
        sub_issue.body.contains("token=[REDACTED]") && !sub_issue.body.contains(&worker.token),
        "{}",
        sub_issue.body
    );

    // #9639: Verify `#N` mention in body added ZERO `issue_deps` rows!
    let db = instance.home.join(rsi_common::identity::DB_FILENAME);
    let store = Store::open_seed(&db).expect("open seed.db");
    let sub_dep_count: i64 = store
        .conn
        .query_row(
            "SELECT COUNT(*) FROM issue_deps WHERE issue_id = ?1",
            params![sub_issue.id.to_string()],
            |row| row.get(0),
        )
        .expect("count sub issue_deps");
    assert_eq!(
        sub_dep_count, 0,
        "AgentCreateIssue must never create auto-deps on #N mentions"
    );

    // #9639: Idempotent replay of `AgentCreateIssue` returns `deduplicated: true`; mismatched payload -> `idempotency_conflict`.
    let created_replay = agent_call(
        &instance,
        &view,
        &worker,
        "AgentCreateIssue",
        create_payload,
    )
    .result
    .expect("AgentCreateIssue replay");
    assert_eq!(created_replay["deduplicated"], true);
    assert_eq!(created_replay["issue_id"], json!(sub_issue.id));

    let create_conflict = agent_call(
        &instance,
        &view,
        &worker,
        "AgentCreateIssue",
        json!({
            "title": "Different title under same key",
            "idempotency_key": "create-sub-1",
        }),
    )
    .error
    .expect("create conflict");
    assert_eq!(refusal_code(&create_conflict), Some("idempotency_conflict"));

    // #9639: `AgentListIssues` applies `Reach` BEFORE `limit` & `cursor` despite 9 unreached Issues!
    let page1 = agent_call(
        &instance,
        &view,
        &worker,
        "AgentListIssues",
        json!({ "limit": 1 }),
    )
    .result
    .expect("list page 1");
    let p1_issues: Vec<Issue> = serde_json::from_value(page1["issues"].clone()).expect("p1");
    assert_eq!(p1_issues.len(), 1);
    assert_eq!(p1_issues[0].id, bound_issue.id);
    let cursor1 = page1["next_cursor"]
        .as_str()
        .expect("next_cursor after page 1")
        .to_string();

    let page2 = agent_call(
        &instance,
        &view,
        &worker,
        "AgentListIssues",
        json!({ "limit": 1, "cursor": cursor1 }),
    )
    .result
    .expect("list page 2");
    let p2_issues: Vec<Issue> = serde_json::from_value(page2["issues"].clone()).expect("p2");
    assert_eq!(p2_issues.len(), 1);
    assert_eq!(p2_issues[0].id, sub_issue.id);
    assert!(page2["next_cursor"].is_null());

    // #9639: Filters (`labels`, `title_contains`, `status`) work cleanly on reachable Issues.
    let filtered = agent_call(
        &instance,
        &view,
        &worker,
        "AgentListIssues",
        json!({ "labels": ["s2", "subtask"], "title_contains": "SUBTASK" }),
    )
    .result
    .expect("filtered list");
    let filtered_issues: Vec<Issue> =
        serde_json::from_value(filtered["issues"].clone()).expect("filtered");
    assert_eq!(filtered_issues.len(), 1);
    assert_eq!(filtered_issues[0].id, sub_issue.id);

    // #9639: Exhaustive 64-hex window redaction: a live bearer embedded inside a 120-char
    // #9639: lowercase hex run (`28 'a's + bearer + 28 'b's`) is rejected in `idempotency_key`
    // #9639: and redacted in `body`, `handoff`, and status `note`.
    let hex_prefix = "a".repeat(28);
    let hex_suffix = "b".repeat(28);
    let embedded_bearer = format!("{hex_prefix}{}{hex_suffix}", worker.token);
    assert_eq!(embedded_bearer.len(), 120);
    let expected_embedded_redacted = format!("{hex_prefix}[REDACTED]{hex_suffix}");

    for (method, params) in [
        (
            "AgentCreateIssue",
            json!({
                "title": "embedded key reject",
                "idempotency_key": embedded_bearer,
            }),
        ),
        (
            "AgentUpdateIssue",
            json!({
                "id": sub_issue.id,
                "expected_row_version": sub_issue.row_version,
                "idempotency_key": embedded_bearer,
                "handoff": "ignored",
            }),
        ),
        (
            "AgentUpdateIssueStatus",
            json!({
                "id": sub_issue.id,
                "status": "Closed",
                "expected_row_version": sub_issue.row_version,
                "idempotency_key": embedded_bearer,
            }),
        ),
    ] {
        let key_err = agent_call(&instance, &view, &worker, method, params)
            .error
            .unwrap_or_else(|| panic!("{method} accepted embedded live bearer in idempotency_key"));
        assert_eq!(
            refusal_code(&key_err),
            Some("agent_issue_invalid_request"),
            "{method}: {}",
            key_err.message
        );
    }

    let sub_upd = agent_call(
        &instance,
        &view,
        &worker,
        "AgentUpdateIssue",
        json!({
            "id": sub_issue.id,
            "expected_row_version": sub_issue.row_version,
            "idempotency_key": "sub-upd-embedded",
            "body": format!("{}\nhex={embedded_bearer}", sub_issue.body),
            "handoff": format!("handoff-hex={embedded_bearer}"),
            "include_issue": true,
        }),
    )
    .result
    .expect("sub-issue update with 120-char hex run");
    let sub_rv = sub_issue.row_version + 1;
    assert_eq!(sub_upd["row_version"], sub_rv);
    assert!(
        sub_upd["issue"]["body"]
            .as_str()
            .expect("sub body")
            .ends_with(&format!("\nhex={expected_embedded_redacted}"))
    );
    let sub_after_upd: AgentGetIssueResultV1 = serde_json::from_value(
        agent_call(
            &instance,
            &view,
            &worker,
            "AgentGetIssue",
            json!({ "id": sub_issue.id }),
        )
        .result
        .expect("get sub after embedded update"),
    )
    .expect("decode sub_after_upd");
    assert_eq!(
        sub_after_upd.handoffs[0].body,
        format!("handoff-hex={expected_embedded_redacted}")
    );

    // #9639: Same-status no-op (`Open -> Open`) is refused with `no_semantic_change`.
    let noop_open = agent_call(
        &instance,
        &view,
        &worker,
        "AgentUpdateIssueStatus",
        json!({
            "id": sub_issue.id,
            "status": "Open",
            "expected_row_version": sub_rv,
            "idempotency_key": "noop-open-1",
        }),
    )
    .error
    .expect("Open -> Open must be refused");
    assert_eq!(refusal_code(&noop_open), Some("no_semantic_change"));

    // #9639: Worker closes its own created Issue via `AgentUpdateIssueStatus` with embedded-hex bearer note.
    let status_params = json!({
        "id": sub_issue.id,
        "status": "Closed",
        "expected_row_version": sub_rv,
        "idempotency_key": "close-sub-1",
        "note": format!("Resolved cleanly hex={embedded_bearer}"),
    });
    let closed = agent_call(
        &instance,
        &view,
        &worker,
        "AgentUpdateIssueStatus",
        status_params.clone(),
    )
    .result
    .expect("worker closes own created issue");
    assert_eq!(closed["deduplicated"], false);
    assert_eq!(closed["status"], "Closed");
    assert_eq!(closed["row_version"], sub_rv + 1);
    assert!(closed["closed_at"].is_string());

    // #9639: Status replay returns `deduplicated: true`; conflict returns `idempotency_conflict`.
    let closed_replay = agent_call(
        &instance,
        &view,
        &worker,
        "AgentUpdateIssueStatus",
        status_params,
    )
    .result
    .expect("status replay");
    assert_eq!(closed_replay["deduplicated"], true);
    assert_eq!(closed_replay["row_version"], sub_rv + 1);

    let status_conflict = agent_call(
        &instance,
        &view,
        &worker,
        "AgentUpdateIssueStatus",
        json!({
            "id": sub_issue.id,
            "status": "Cancelled",
            "expected_row_version": sub_rv,
            "idempotency_key": "close-sub-1",
        }),
    )
    .error
    .expect("status conflict");
    assert_eq!(refusal_code(&status_conflict), Some("idempotency_conflict"));

    // #9639: Closed -> Closed refuses `no_semantic_change`; Closed -> Cancelled / InProgress refuses `invalid_status_transition`.
    let noop_closed = agent_call(
        &instance,
        &view,
        &worker,
        "AgentUpdateIssueStatus",
        json!({
            "id": sub_issue.id,
            "status": "Closed",
            "expected_row_version": sub_rv + 1,
            "idempotency_key": "noop-closed-1",
        }),
    )
    .error
    .expect("Closed -> Closed must be refused");
    assert_eq!(refusal_code(&noop_closed), Some("no_semantic_change"));

    for bad_target in ["Cancelled", "InProgress"] {
        let bad_trans = agent_call(
            &instance,
            &view,
            &worker,
            "AgentUpdateIssueStatus",
            json!({
                "id": sub_issue.id,
                "status": bad_target,
                "expected_row_version": sub_rv + 1,
                "idempotency_key": format!("bad-trans-{bad_target}"),
            }),
        )
        .error
        .unwrap_or_else(|| panic!("Closed -> {bad_target} must be refused"));
        assert_eq!(
            refusal_code(&bad_trans),
            Some("invalid_status_transition"),
            "{bad_target}"
        );
    }

    // #9639: Verify redacted `status_note` (including 120-char hex run) is returned on `AgentGetIssue`.
    let sub_got: AgentGetIssueResultV1 = serde_json::from_value(
        agent_call(
            &instance,
            &view,
            &worker,
            "AgentGetIssue",
            json!({ "id": sub_issue.id }),
        )
        .result
        .expect("get closed sub-issue"),
    )
    .expect("decode sub_got");
    assert_eq!(
        sub_got.status_note.as_deref(),
        Some(format!("Resolved cleanly hex={expected_embedded_redacted}").as_str())
    );

    // #9639: Reopening clears `closed_at`.
    let reopened = agent_call(
        &instance,
        &view,
        &worker,
        "AgentUpdateIssueStatus",
        json!({
            "id": sub_issue.id,
            "status": "Open",
            "expected_row_version": sub_rv + 1,
            "idempotency_key": "reopen-sub-1",
            "note": "Reopening for verification",
        }),
    )
    .result
    .expect("reopen own created issue");
    assert_eq!(reopened["status"], "Open");
    assert!(reopened["closed_at"].is_null());

    // #9639: Operator workspace `ListIssueEventsV2` and `ListIssueHandoffs` cleanly decode every
    // #9639: agent-authored row, and `BoardCommit` delivered `issue_board_changed` on `daemon.bus`.
    set_peer_cgroup(&view, "0::/\n");
    let events: IssueEventPageV1 = instance.client().read(
        "ListIssueEventsV2",
        to_params(&ListIssueEventsV2RequestV1 {
            project_id: proj_id,
            issue_id: sub_issue.id,
            after_sequence: None,
            limit: 32,
        }),
    );
    assert_eq!(events.events.len(), 4);
    assert!(
        events
            .events
            .iter()
            .all(|e| e.actor_session_id == Some(worker.session_id))
    );

    let op_handoffs: ListIssueHandoffsResultV1 = instance.client().read(
        "ListIssueHandoffs",
        to_params(&ListIssueHandoffsRequestV1 {
            project_id: proj_id,
            issue_id: bound_issue.id,
            after_sequence: None,
            limit: 32,
        }),
    );
    assert_eq!(op_handoffs.total, 4);
    assert_eq!(op_handoffs.handoffs[0].author_session_id, worker.session_id);

    let mut board_line = String::new();
    assert_ne!(
        board_sub
            .read_line(&mut board_line)
            .expect("read IssueBoardChanged push"),
        0
    );
    let board_event: BusEvent = serde_json::from_str(&board_line).expect("decode BusEvent");
    assert_eq!(board_event.event_type, "issue_board_changed");
    assert_eq!(board_event.data["project_id"], json!(proj_id));

    // #9639: Confirm zero plaintext bearer leaked anywhere in `issues`, `issue_handoffs`,
    // #9639: `issue_events`, or `daemon_settings`.
    for (table, col) in [
        ("issues", "title"),
        ("issues", "body"),
        ("issue_handoffs", "body"),
        ("issue_events", "request_json"),
        ("issue_events", "result_json"),
        ("daemon_settings", "value"),
    ] {
        let leaks: i64 = store
            .conn
            .query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE instr({col}, ?1) > 0"),
                params![&worker.token],
                |row| row.get(0),
            )
            .expect("scan for token leak");
        assert_eq!(leaks, 0, "plaintext token leaked in {table}.{col}");
    }

    release_worker(&instance, &view, &worker);
    assert!(instance.stop().success());
}

// #9639: Isolation (`Unreached = missing`), parent-reaches-child via `seed_controls`,
// #9639: and project-less caller fail-closed behavior.
#[cfg(target_os = "linux")]
#[test]
fn isolation_unreached_equals_missing_and_parent_reaches_child_issues() {
    let tmp = disk_scratch();
    let (mut instance, view) = with_peer_cgroup(tmp.path(), "isolation");
    instance.install_provider(HOLD_PROVIDER);
    run_unfenced(&instance, &view);

    let proj_dir = repository(&instance.work.join("proj"));
    let no_proj_dir = instance.work.join("no-proj");
    fs::create_dir_all(&no_proj_dir).expect("no-proj");
    let proj_id = seed_project(&instance, "proj", Some(&proj_dir));

    let unbound_op = create_operator_issue(
        &instance,
        &view,
        proj_id,
        "Unbound operator issue",
        "Secret",
        &[],
        "op-unbound",
    );
    let parent_issue = create_operator_issue(
        &instance,
        &view,
        proj_id,
        "Parent bound issue",
        "Parent spec",
        &[],
        "op-parent",
    );
    let child_a_issue = create_operator_issue(
        &instance,
        &view,
        proj_id,
        "Child A bound issue",
        "Child A spec",
        &[],
        "op-child-a",
    );
    let child_b_issue = create_operator_issue(
        &instance,
        &view,
        proj_id,
        "Child B bound issue",
        "Child B spec",
        &[],
        "op-child-b",
    );

    let parent = launch_live_worker(
        &instance,
        &view,
        1,
        Some(proj_id),
        &proj_dir,
        Some(json!(parent_issue.id)),
    );
    let child_a = launch_live_worker(
        &instance,
        &view,
        2,
        Some(proj_id),
        &proj_dir,
        Some(json!(child_a_issue.id)),
    );
    let child_b = launch_live_worker(
        &instance,
        &view,
        3,
        Some(proj_id),
        &proj_dir,
        Some(json!(child_b_issue.id)),
    );
    let no_proj = launch_live_worker(&instance, &view, 4, None, &no_proj_dir, None);

    // #9639: Wire `sessions.parent_id` so `parent` controls `child_a` and `child_b` (siblings).
    let db = instance.home.join(rsi_common::identity::DB_FILENAME);
    let store = Store::open_seed(&db).expect("open seed.db");
    for cid in [child_a.session_id, child_b.session_id] {
        store
            .conn
            .execute(
                "UPDATE sessions SET parent_id = ?1 WHERE id = ?2",
                params![parent.session_id.to_string(), cid.to_string()],
            )
            .expect("set parent_id");
    }

    // #9639: `child_a` creates its own sub-Issue.
    let child_created: Issue = serde_json::from_value(
        agent_call(
            &instance,
            &view,
            &child_a,
            "AgentCreateIssue",
            json!({
                "title": "Child A created issue",
                "body": "Owned by child A",
                "idempotency_key": "child-a-create-1",
            }),
        )
        .result
        .expect("child_a creates issue")["issue"]
            .clone(),
    )
    .expect("decode child_created");

    // #9639: `child_a` CANNOT read, update, or transition: unbound op Issue, parent's Issue, or sibling's Issue -> uniform `issue_not_found`.
    for foreign in [&unbound_op, &parent_issue, &child_b_issue] {
        for (method, params) in [
            ("AgentGetIssue", json!({ "id": foreign.id })),
            (
                "AgentUpdateIssue",
                json!({
                    "id": foreign.id,
                    "expected_row_version": foreign.row_version,
                    "idempotency_key": format!("forbid-upd-{}", foreign.display_number),
                    "handoff": "unauthorized",
                }),
            ),
            (
                "AgentUpdateIssueStatus",
                json!({
                    "id": foreign.id,
                    "status": "Closed",
                    "expected_row_version": foreign.row_version,
                    "idempotency_key": format!("forbid-st-{}", foreign.display_number),
                }),
            ),
        ] {
            let err = agent_call(&instance, &view, &child_a, method, params)
                .error
                .unwrap_or_else(|| {
                    panic!(
                        "child_a accessed unreached issue {} via {method}",
                        foreign.id
                    )
                });
            assert_eq!(refusal_code(&err), Some("issue_not_found"), "{method}");
        }
    }

    // #9639: `child_b` (sibling) cannot reach `child_a`'s created Issue either -> `issue_not_found`.
    let sib_err = agent_call(
        &instance,
        &view,
        &child_b,
        "AgentGetIssue",
        json!({ "id": child_created.id }),
    )
    .error
    .expect("sibling cannot read child_a created issue");
    assert_eq!(refusal_code(&sib_err), Some("issue_not_found"));

    // #9639: `parent` reaches its own Issue, `child_a`'s bound Issue, `child_b`'s bound Issue,
    // #9639: AND `child_a`'s created Issue — but NOT `unbound_op`!
    let parent_list = agent_call(&instance, &view, &parent, "AgentListIssues", json!({}))
        .result
        .expect("parent list issues");
    let parent_ids: Vec<Uuid> = serde_json::from_value::<Vec<Issue>>(parent_list["issues"].clone())
        .expect("decode parent list")
        .into_iter()
        .map(|i| i.id)
        .collect();
    assert_eq!(
        parent_ids,
        vec![
            parent_issue.id,
            child_a_issue.id,
            child_b_issue.id,
            child_created.id,
        ]
    );
    assert!(!parent_ids.contains(&unbound_op.id));

    // #9639: `parent` can read & update `child_a`'s bound Issue, cannot close operator-created
    // #9639: `child_a_issue` (`issue_status_requires_creator`), and CAN close `child_a`'s created Issue (`CreatorReach`)!
    let parent_upd_child_bound = agent_call(
        &instance,
        &view,
        &parent,
        "AgentUpdateIssue",
        json!({
            "id": child_a_issue.id,
            "expected_row_version": child_a_issue.row_version,
            "idempotency_key": "parent-upd-child-bound",
            "handoff": "Parent review note",
        }),
    )
    .result
    .expect("parent updates child bound issue");
    assert_eq!(parent_upd_child_bound["handoff_sequence"], 1);

    let parent_close_bound_err = agent_call(
        &instance,
        &view,
        &parent,
        "AgentUpdateIssueStatus",
        json!({
            "id": child_a_issue.id,
            "status": "Closed",
            "expected_row_version": child_a_issue.row_version,
            "idempotency_key": "parent-close-child-bound",
        }),
    )
    .error
    .expect("parent must not close operator-created child bound issue");
    assert_eq!(
        refusal_code(&parent_close_bound_err),
        Some("issue_status_requires_creator")
    );

    let parent_close_child_created = agent_call(
        &instance,
        &view,
        &parent,
        "AgentUpdateIssueStatus",
        json!({
            "id": child_created.id,
            "status": "Closed",
            "expected_row_version": child_created.row_version,
            "idempotency_key": "parent-close-child-created",
            "note": "Closed by parent via CreatorReach",
        }),
    )
    .result
    .expect("parent closes child-created issue via CreatorReach");
    assert_eq!(parent_close_child_created["status"], "Closed");

    // #9639: Project-less caller behavior (`agent_issue_requires_project`, empty list, `issue_not_found`).
    let no_proj_create = agent_call(
        &instance,
        &view,
        &no_proj,
        "AgentCreateIssue",
        json!({ "title": "orphan", "idempotency_key": "np-1" }),
    )
    .error
    .expect("project-less create fails");
    assert_eq!(
        refusal_code(&no_proj_create),
        Some("agent_issue_requires_project")
    );

    let no_proj_list = agent_call(&instance, &view, &no_proj, "AgentListIssues", json!({}))
        .result
        .expect("project-less list returns empty page");
    assert_eq!(no_proj_list, json!({ "issues": [], "next_cursor": null }));

    let no_proj_get = agent_call(
        &instance,
        &view,
        &no_proj,
        "AgentGetIssue",
        json!({ "id": unbound_op.id }),
    )
    .error
    .expect("project-less get fails");
    assert_eq!(refusal_code(&no_proj_get), Some("issue_not_found"));

    release_worker(&instance, &view, &parent);
    release_worker(&instance, &view, &child_a);
    release_worker(&instance, &view, &child_b);
    release_worker(&instance, &view, &no_proj);
    assert!(instance.stop().success());
}

// #9664: Verify `seed-agent-mcp --seed` `tools/list` advertises all 24 MCP tools
// #9664: matching the 28-verb / 24-MCP-tool `SEED_VERBS` catalog (skipping stale recycled
// #9664: target-pool sibling binaries cleanly unless `SEED_REQUIRE_SIBLING_BINS=1`).
#[test]
fn seed_agent_mcp_advertises_all_six_s2_tools() {
    use std::io::{BufRead, BufReader, Write};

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
    writeln!(
        stdin,
        "{}",
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})
    )
    .expect("write tools/list");
    stdin.flush().expect("flush");
    let mut line = String::new();
    stdout.read_line(&mut line).expect("read tools/list reply");
    let reply: serde_json::Value = serde_json::from_str(line.trim()).expect("parse reply");
    let listed: Vec<&str> = reply["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|t| t["name"].as_str().expect("tool name"))
        .collect();
    assert_eq!(listed, expected);
    drop(stdin);
    assert!(child.wait().expect("wait").success());
}
