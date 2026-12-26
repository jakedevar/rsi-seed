// #9642: Integration tests for #9536 S3/S5 — Seed agent session status (`AgentGetStatus`)
// #9642: and conversation event reads (`AgentReadSessionEvents`) strictly under R2 `seed_controls`,
// #9642: pre-truncation exhaustive bearer redaction across byte-512 and char-2,000 boundaries,
// #9642: cohort-scoped prefix resolution, uniform `session_not_found` refusal, and 8-tool MCP parity.

// #9642: Gate `support` and Linux-only helpers/imports so Darwin `check --workspace --all-targets`
// #9642: emits zero unused warnings (mirroring `agent_tools_s1.rs` and `agent_tools_s2.rs`).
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
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use chrono::{SecondsFormat, Utc};
#[cfg(target_os = "linux")]
use rsi_common::agent_session_events::{
    AGENT_READ_EVENT_FIELD_MAX_CHARS, AgentReadSessionEventsResultV1,
};
#[cfg(target_os = "linux")]
use rsi_common::agent_status::STATUS_TEXT_BYTES;
#[cfg(target_os = "linux")]
use rsi_common::issue_workspace::{CreateIssueV2RequestV1, OperatorIssueMutationResultV1};
#[cfg(target_os = "linux")]
use rsi_common::rpc::{INVALID_PARAMS, RpcError, RpcRequest, RpcResponse};
#[cfg(target_os = "linux")]
use rsi_common::types::{
    Issue, PendingQuestion, QuestionItem, QuestionOption, Session, SessionProvider, SessionStatus,
};
#[cfg(target_os = "linux")]
use rsid_providers::claude::LaunchConfig;
#[cfg(target_os = "linux")]
use rsid_providers::starting_session::build_starting_session;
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

// #9642: Stand-in provider holding each turn open while recording its minted token and invocation ID.
#[cfg(target_os = "linux")]
const HOLD_PROVIDER: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
n=$(($(cat "$dir/calls" 2>/dev/null || echo 0) + 1))
echo "$n" > "$dir/calls"
printf '%s' "${SEED_SESSION_TOKEN:-}" > "$dir/token-$n.txt"
printf '%s' "${SEED_MODEL_INVOCATION_ID:-}" > "$dir/inv-$n.txt"
printf '%s' "${SEED_SESSION_ID:-}" > "$dir/sid-$n.txt"
printf '{"type":"system","subtype":"init","session_id":"seed-s3-native-%s","model":"fake-model","claude_code_version":"0.0.0-s3"}\n' "$n"
printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"s3-ready-%s"}]}}\n' "$n"
printf 'ready\n' > "$dir/ready-$n.txt"
while [ ! -e "$dir/release-$n" ]; do sleep 0.05; done
printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":5,"num_turns":1,"total_cost_usd":0.001,"result":"done","session_id":"seed-s3-native-%s"}\n' "$n"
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
    key: &str,
) -> Issue {
    set_peer_cgroup(view, "0::/\n");
    let res: OperatorIssueMutationResultV1 = instance.client().read(
        "CreateIssueV2",
        to_params(&CreateIssueV2RequestV1 {
            project_id,
            title: title.to_string(),
            body: "Issue body".to_string(),
            priority: Some(2),
            labels: vec!["s3".to_string()],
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
        "query": format!("s3 worker {call_num}"),
        "working_dir": working_dir,
        "provider": SessionProvider::Claude,
        "model": "fake-model",
        "tags": ["s3"],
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

// #9642: Assert that neither the full 64-hex live bearer nor any 8-hex fragment of it
// #9642: leaked into `serialized` (catches truncation-bisected partial bearer leaks).
#[cfg(target_os = "linux")]
fn assert_no_bearer_fragments(serialized: &str, live_token: &str, label: &str) {
    assert!(
        !serialized.contains(live_token),
        "{label}: full live bearer leaked"
    );
    for chunk_start in (0..live_token.len()).step_by(8) {
        let fragment = &live_token[chunk_start..chunk_start + 8];
        assert!(
            !serialized.contains(fragment),
            "{label}: 8-hex live bearer fragment `{fragment}` leaked in: {serialized}"
        );
    }
}

// #9642: Insert a synthetic session row directly into `seed.db` for controlled/uncontrolled cohort tests.
#[cfg(target_os = "linux")]
fn insert_synthetic_session(
    store: &Store,
    id: Uuid,
    parent_id: Option<Uuid>,
    status: SessionStatus,
    query: &str,
    title: Option<&str>,
    dir: &Path,
    created_offset_secs: i64,
) {
    let mut cfg = LaunchConfig::for_query(query);
    cfg.parent_id = parent_id;
    let mut session = build_starting_session(
        &cfg,
        id,
        SessionProvider::Claude,
        dir,
        None,
        Default::default(),
        None,
        0,
        None,
        None,
        None,
    );
    session.status = status;
    session.title = title.map(ToOwned::to_owned);
    session.model = Some("fake-model".to_string());
    let ts = Utc::now() + chrono::Duration::seconds(created_offset_secs);
    session.created_at = ts;
    session.updated_at = ts;
    store
        .insert_session(&session)
        .expect("insert synthetic session");
}

// #9642: Insert a raw `conversation_events` row bypassing write-time redaction so tests can
// #9642: verify read-time pre-truncation exhaustive bearer redaction straddling char 2,000.
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
fn insert_raw_event(
    store: &Store,
    session_id: Uuid,
    sequence: i32,
    event_type: &str,
    role: Option<&str>,
    content: &str,
    tool_name: Option<&str>,
    tool_input: Option<&str>,
    metadata: Option<&str>,
) {
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
    store
        .conn
        .execute(
            "INSERT INTO conversation_events \
             (session_id, sequence, event_type, role, content, tool_name, tool_input, created_at, tool_use_id, metadata) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, ?9)",
            params![
                session_id.to_string(),
                sequence,
                event_type,
                role,
                content,
                tool_name,
                tool_input,
                now,
                metadata,
            ],
        )
        .expect("insert raw conversation event");
}

// #9642: Test `AgentGetStatus` on self & controlled children: `summary` vs `full`,
// #9642: UTF-8 multi-byte boundary at 512 bytes, `children` ordering & filtering, `bound_issue_id`,
// #9642: unique >=8-hex prefix resolution, and pre-truncation exhaustive bearer redaction straddling byte 512.
#[cfg(target_os = "linux")]
#[test]
fn agent_get_status_self_child_summary_full_utf8_and_pre_clip_redaction() {
    let tmp = disk_scratch();
    let (mut instance, view) = with_peer_cgroup(tmp.path(), "status");
    instance.install_provider(HOLD_PROVIDER);
    run_unfenced(&instance, &view);

    let proj_dir = repository(&instance.work.join("proj"));
    let proj_id = seed_project(&instance, "proj", Some(&proj_dir));
    let bound_issue =
        create_operator_issue(&instance, &view, proj_id, "Bound status issue", "s3-1");

    let parent = launch_live_worker(
        &instance,
        &view,
        1,
        Some(proj_id),
        &proj_dir,
        Some(json!(bound_issue.id)),
    );

    let db = instance.home.join(rsi_common::identity::DB_FILENAME);
    let store = Store::open_seed(&db).expect("open seed.db");

    // #9642: Populate direct children: 2 active (created_at order), 1 archived (excluded from children), 1 deleted (excluded).
    let child_first = Uuid::new_v4();
    let child_second = Uuid::new_v4();
    let child_archived = Uuid::new_v4();
    let child_deleted = Uuid::new_v4();

    // #9642: Embed a 64-hex live bearer straddling byte 512 inside `child_first.query` (inside a
    // #9642: >80-char lowercase hex run!) AND starting at byte 508 in `child_second.query` (where
    // #9642: even `[REDACTED]` straddles byte 512), plus a 4-byte emoji straddling byte 512!
    let bearer_straddle_512 = format!(
        "{}{}{}{}",
        "x".repeat(470),
        "a".repeat(25),
        parent.token,
        "b".repeat(120)
    );
    let expected_redacted_straddle = format!(
        "{}{}[REDACTED]{}",
        "x".repeat(470),
        "a".repeat(25),
        "b".repeat(120)
    );
    assert!(bearer_straddle_512.len() > STATUS_TEXT_BYTES);
    insert_synthetic_session(
        &store,
        child_first,
        Some(parent.session_id),
        SessionStatus::Completed,
        &bearer_straddle_512,
        Some(&format!("Child one token={}", parent.token)),
        &proj_dir,
        10,
    );
    // #9642: Attach a live bearer inside `stop_reason`, `claude_session_id`, `model`,
    // #9642: oversized `tags`, `provider_capabilities`, and `pending_question` on `child_first`
    // #9642: (and inside `parent`'s `claude_session_id`/`model`) to verify whole-JSON exhaustive
    // #9642: redaction in both `summary` and `full` modes.
    let stop_with_bearer = format!("{}{}{}", "e".repeat(495), parent.token, "f".repeat(40));
    let caps_json = serde_json::to_string(&vec![format!("cap-{}", parent.token), "k".repeat(520)])
        .expect("caps json");
    let bearer_claude_sid = format!("csid-{}{}-end", "a".repeat(24), parent.token);
    let bearer_model = format!("model-{}-v1", parent.token);
    store
        .conn
        .execute(
            "UPDATE sessions SET stop_reason = ?1, provider_capabilities = ?2, \
             claude_session_id = ?3, model = ?4 WHERE id = ?5",
            params![
                stop_with_bearer,
                caps_json,
                bearer_claude_sid,
                bearer_model,
                child_first.to_string()
            ],
        )
        .expect("update child_first stop_reason, provider_capabilities, claude_session_id, model");
    store
        .conn
        .execute(
            "UPDATE sessions SET claude_session_id = ?1, model = ?2 WHERE id = ?3",
            params![
                format!("parent-csid-{}", parent.token),
                format!("parent-model-{}", parent.token),
                parent.session_id.to_string()
            ],
        )
        .expect("update parent claude_session_id and model");
    for tag in [format!("tag-{}", parent.token), "t".repeat(520)] {
        store
            .conn
            .execute(
                "INSERT INTO session_tags (session_id, tag) VALUES (?1, ?2)",
                params![child_first.to_string(), tag],
            )
            .expect("insert oversized tag");
    }

    // #9642: `child_second` tests a 4-byte UTF-8 emoji straddling byte 512 in `query` AND an
    // #9642: oversized child `title` (> 512 UTF-8 bytes with emoji + bearer) capped in summary mode.
    let utf8_boundary_query = format!("{}🦀tail-utf8", "u".repeat(511));
    let child_second_long_title = format!("{}🦀{}tail-title", "c".repeat(495), parent.token);
    let child_second_redacted_title = format!("{}🦀[REDACTED]tail-title", "c".repeat(495));
    assert!(child_second_redacted_title.len() > STATUS_TEXT_BYTES);
    insert_synthetic_session(
        &store,
        child_second,
        Some(parent.session_id),
        SessionStatus::Running,
        &utf8_boundary_query,
        Some(&child_second_long_title),
        &proj_dir,
        20,
    );

    // #9642: `child_archived` has `live_token` starting at byte 508 (so `[REDACTED]` itself straddles 512!)
    // #9642: and proves non-deleted Archived descendants remain readable by their parent.
    let bearer_at_508 = format!("{}{}tail", "p".repeat(508), parent.token);
    insert_synthetic_session(
        &store,
        child_archived,
        Some(parent.session_id),
        SessionStatus::Archived,
        &bearer_at_508,
        Some("Archived child"),
        &proj_dir,
        30,
    );
    insert_synthetic_session(
        &store,
        child_deleted,
        Some(parent.session_id),
        SessionStatus::Deleted,
        "deleted child",
        Some("Deleted child"),
        &proj_dir,
        40,
    );
    // #9642: Legacy `'Rotated'` status maps to `SessionStatus::Archived` and must also be
    // #9642: excluded from `AgentGetStatus.children`.
    let child_rotated = Uuid::new_v4();
    insert_synthetic_session(
        &store,
        child_rotated,
        Some(parent.session_id),
        SessionStatus::Completed,
        "rotated child",
        Some("Rotated child"),
        &proj_dir,
        45,
    );
    store
        .conn
        .execute(
            "UPDATE sessions SET status = 'Rotated' WHERE id = ?1",
            params![child_rotated.to_string()],
        )
        .expect("mark child_rotated with legacy Rotated status");

    // #9642: Self status (default omitted `session_id` + default `"summary"`) returns `bound_issue_id`
    // #9642: and direct non-deleted, non-archived `children` ordered `created_at ASC, id ASC` with redacted titles.
    let self_status = agent_call(&instance, &view, &parent, "AgentGetStatus", json!({}))
        .result
        .expect("self AgentGetStatus");
    assert_eq!(self_status["id"], json!(parent.session_id));
    assert_eq!(self_status["bound_issue_id"], json!(bound_issue.id));
    assert_eq!(
        self_status["claude_session_id"],
        json!("parent-csid-[REDACTED]")
    );
    assert_eq!(self_status["model"], json!("parent-model-[REDACTED]"));
    assert_eq!(self_status["truncated_fields"], json!({}));
    assert_eq!(
        self_status["query_bytes"],
        json!(self_status["query"].as_str().unwrap().len())
    );
    let children = self_status["children"].as_array().expect("children array");
    assert_eq!(
        children.len(),
        2,
        "must exclude Archived and Deleted children"
    );
    assert_eq!(children[0]["id"], json!(child_first));
    assert_eq!(children[0]["title"], json!("Child one token=[REDACTED]"));
    assert_eq!(children[0]["status"], json!("Completed"));
    assert_eq!(children[0]["provider"], json!("Claude"));
    assert_eq!(children[0]["model"], json!("model-[REDACTED]-v1"));
    assert!(children[0]["created_at"].is_string());
    assert!(children[0]["updated_at"].is_string());
    assert_eq!(children[1]["id"], json!(child_second));
    let summary_child2_title = children[1]["title"]
        .as_str()
        .expect("child_second summary title");
    assert!(
        summary_child2_title.len() <= STATUS_TEXT_BYTES,
        "summary mode must cap children[*].title at <= 512 UTF-8 bytes: len={}",
        summary_child2_title.len()
    );
    assert!(
        summary_child2_title.contains("[REDACTED]"),
        "child_second summary title must redact before 512-byte cut: {summary_child2_title}"
    );
    assert_no_bearer_fragments(&self_status.to_string(), &parent.token, "self_status");

    // #9642: Full mode on `parent` preserves full redacted `children[*].title` (> 512 bytes)
    // #9642: and redacts `claude_session_id` / `model` on both target and child entries.
    let self_full = agent_call(
        &instance,
        &view,
        &parent,
        "AgentGetStatus",
        json!({ "fields": "full" }),
    )
    .result
    .expect("self full AgentGetStatus");
    assert_no_bearer_fragments(&self_full.to_string(), &parent.token, "self_full");
    assert_eq!(
        self_full["claude_session_id"],
        json!("parent-csid-[REDACTED]")
    );
    assert_eq!(self_full["model"], json!("parent-model-[REDACTED]"));
    assert_eq!(
        self_full["children"][0]["model"],
        json!("model-[REDACTED]-v1")
    );
    assert_eq!(
        self_full["children"][1]["title"],
        json!(child_second_redacted_title)
    );

    // #9642: Parent reads `child_first` via unique >=8-hex uppercase hyphenated prefix in `"summary"` mode.
    let child_first_prefix = child_first.to_string()[..13].to_uppercase();
    let child_summary = agent_call(
        &instance,
        &view,
        &parent,
        "AgentGetStatus",
        json!({ "session_id": child_first_prefix }),
    )
    .result
    .expect("child_first summary status");
    assert_eq!(child_summary["id"], json!(child_first));
    assert_eq!(child_summary["bound_issue_id"], Value::Null);
    assert_eq!(
        child_summary["claude_session_id"],
        json!(format!("csid-{}[REDACTED]-end", "a".repeat(24)))
    );
    assert_eq!(child_summary["model"], json!("model-[REDACTED]-v1"));
    assert_no_bearer_fragments(&child_summary.to_string(), &parent.token, "child_summary");

    let summary_query = child_summary["query"].as_str().expect("summary query");
    assert!(summary_query.len() <= STATUS_TEXT_BYTES);
    assert!(
        summary_query.contains("[REDACTED]"),
        "expected [REDACTED] before 512-byte cut: {summary_query}"
    );
    assert_eq!(
        child_summary["query_bytes"],
        json!(expected_redacted_straddle.len())
    );
    assert_eq!(
        child_summary["truncated_fields"]["query"],
        json!(expected_redacted_straddle.len())
    );
    assert!(
        child_summary["stop_reason"].as_str().unwrap().len() <= STATUS_TEXT_BYTES,
        "stop_reason must be capped at 512 bytes in summary mode"
    );
    assert!(
        child_summary["truncated_fields"]
            .get("stop_reason")
            .is_some()
    );
    assert_eq!(child_summary["tags"], json!([]));
    assert!(child_summary["truncated_fields"].get("tags").is_some());
    assert_eq!(child_summary["provider_capabilities"], json!([]));
    assert!(
        child_summary["truncated_fields"]
            .get("provider_capabilities")
            .is_some()
    );
    // #9642: Summary response remains deserializable as `Session`.
    let decoded_summary: Session =
        serde_json::from_value(child_summary.clone()).expect("summary decodes as Session");
    assert_eq!(decoded_summary.id, child_first);

    // #9642: Parent reads `child_first` in `"full"` mode: full redacted text preserved, `query_bytes` included, `truncated_fields` empty `{}`.
    let child_full = agent_call(
        &instance,
        &view,
        &parent,
        "AgentGetStatus",
        json!({ "session_id": child_first, "fields": "full" }),
    )
    .result
    .expect("child_first full status");
    assert_no_bearer_fragments(&child_full.to_string(), &parent.token, "child_full");
    assert_eq!(
        child_full["claude_session_id"],
        json!(format!("csid-{}[REDACTED]-end", "a".repeat(24)))
    );
    assert_eq!(child_full["model"], json!("model-[REDACTED]-v1"));
    assert_eq!(child_full["query"], json!(expected_redacted_straddle));
    assert_eq!(
        child_full["query_bytes"],
        json!(expected_redacted_straddle.len())
    );
    assert_eq!(child_full["truncated_fields"], json!({}));
    assert!(
        child_full["stop_reason"]
            .as_str()
            .unwrap()
            .contains("[REDACTED]")
    );
    let full_tags = child_full["tags"].as_array().expect("full tags");
    assert!(
        full_tags
            .iter()
            .any(|v| v.as_str() == Some("tag-[REDACTED]"))
    );

    // #9642: Verify 4-byte UTF-8 emoji straddling byte 512 clips cleanly to 511 bytes on a valid char boundary.
    let utf8_summary = agent_call(
        &instance,
        &view,
        &parent,
        "AgentGetStatus",
        json!({ "session_id": child_second }),
    )
    .result
    .expect("child_second utf8 summary");
    let utf8_query = utf8_summary["query"].as_str().expect("utf8 summary query");
    assert_eq!(utf8_query.len(), 511);
    assert_eq!(utf8_query, "u".repeat(511));
    assert_eq!(
        utf8_summary["query_bytes"],
        json!(utf8_boundary_query.len())
    );
    assert_eq!(
        utf8_summary["truncated_fields"]["query"],
        json!(utf8_boundary_query.len())
    );

    // #9642: Verify bearer starting at byte 508 (where `[REDACTED]` itself is clipped at byte 512)
    // #9642: leaks ZERO bearer bytes in summary mode and stays readable on Archived non-deleted child.
    let arch_summary = agent_call(
        &instance,
        &view,
        &parent,
        "AgentGetStatus",
        json!({ "session_id": child_archived }),
    )
    .result
    .expect("archived child readable by parent");
    assert_no_bearer_fragments(&arch_summary.to_string(), &parent.token, "arch_summary");
    let arch_q = arch_summary["query"].as_str().expect("arch query");
    assert_eq!(arch_q, format!("{}[RED", "p".repeat(508)));
    assert_eq!(arch_q.len(), STATUS_TEXT_BYTES);

    // #9642: Verify `pending_question` follows `reading.rs` preservation rules & redacts before oversized summary clearing.
    let pq = PendingQuestion {
        questions: vec![QuestionItem {
            question: format!("Approve {} {}", parent.token, "q".repeat(520)),
            header: format!("Hdr {}", parent.token),
            options: vec![QuestionOption {
                label: "Yes".to_string(),
                description: format!("Desc {}", parent.token),
            }],
            multi_select: false,
        }],
    };
    let pq_json = serde_json::to_string(&pq).expect("serialize pq");
    let pub_id = Uuid::new_v4();
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
    store
        .conn
        .execute(
            "INSERT INTO conversation_events \
             (session_id, sequence, event_type, role, content, tool_name, tool_input, created_at, tool_use_id, metadata) \
             VALUES (?1, 1, 'ToolUse', 'Assistant', '', 'AskUserQuestion', ?2, ?3, 'toolu_s3_pq_1', NULL)",
            params![child_second.to_string(), pq_json, now],
        )
        .expect("insert AskUserQuestion ToolUse event");
    let pq_event_id = store.conn.last_insert_rowid();
    store
        .conn
        .execute(
            "UPDATE sessions SET status = 'WaitingApproval', pending_question_json = ?1 WHERE id = ?2",
            params![pq_json, child_second.to_string()],
        )
        .expect("set waiting approval");
    store
        .conn
        .execute(
            "INSERT INTO pending_question_publications \
             (session_id, publication_id, epoch, state, question_json, conversation_event_id, event_sequence, tool_use_id, model_invocation_id, updated_at) \
             VALUES (?1, ?2, 1, 'published', ?3, ?4, 1, 'toolu_s3_pq_1', NULL, ?5)",
            params![
                child_second.to_string(),
                pub_id.to_string(),
                pq_json,
                pq_event_id,
                now
            ],
        )
        .expect("insert published pending question publication");
    let pq_summary = agent_call(
        &instance,
        &view,
        &parent,
        "AgentGetStatus",
        json!({ "session_id": child_second }),
    )
    .result
    .expect("pq summary");
    assert_eq!(pq_summary["pending_question"], Value::Null);
    assert!(
        pq_summary["truncated_fields"]
            .get("pending_question")
            .is_some()
    );
    assert_eq!(pq_summary["pending_question_publication_id"], json!(pub_id));
    assert_no_bearer_fragments(&pq_summary.to_string(), &parent.token, "pq_summary");

    let pq_full = agent_call(
        &instance,
        &view,
        &parent,
        "AgentGetStatus",
        json!({ "session_id": child_second, "fields": "full" }),
    )
    .result
    .expect("pq full");
    assert_no_bearer_fragments(&pq_full.to_string(), &parent.token, "pq_full");
    let full_q = pq_full["pending_question"]["questions"][0]["question"]
        .as_str()
        .expect("full pending question text");
    assert!(full_q.contains("[REDACTED]"), "{full_q}");

    release_worker(&instance, &view, &parent);
    assert!(instance.stop().success());
}

// #9642: Test `AgentReadSessionEvents`: tail & forward pagination, `event_types` filters (including `[]`),
// #9642: `max_bytes` page budgeting without livelock, 2,000-char clipping, and pre-clip exhaustive
// #9642: bearer redaction when a 64-hex live bearer straddles char 2,000 in `content`, `tool_input`, and `metadata`.
#[cfg(target_os = "linux")]
#[test]
fn agent_read_session_events_paging_filters_max_bytes_and_pre_clip_redaction() {
    let tmp = disk_scratch();
    let (mut instance, view) = with_peer_cgroup(tmp.path(), "events");
    instance.install_provider(HOLD_PROVIDER);
    run_unfenced(&instance, &view);

    let proj_dir = repository(&instance.work.join("proj"));
    let proj_id = seed_project(&instance, "proj", Some(&proj_dir));
    let parent = launch_live_worker(&instance, &view, 1, Some(proj_id), &proj_dir, None);

    let db = instance.home.join(rsi_common::identity::DB_FILENAME);
    let store = Store::open_seed(&db).expect("open seed.db");

    let child = Uuid::new_v4();
    insert_synthetic_session(
        &store,
        child,
        Some(parent.session_id),
        SessionStatus::Completed,
        "child event test",
        Some("Child events"),
        &proj_dir,
        5,
    );

    // #9642: Event 1 — System event.
    insert_raw_event(
        &store,
        child,
        1,
        "System",
        None,
        "init system event",
        None,
        None,
        None,
    );
    // #9642: Event 2 — Message with 64-hex live bearer straddling char 2,000 inside a >80-char hex run!
    let content_straddle_2000 = format!(
        "{}{}{}{}",
        "m".repeat(1960),
        "a".repeat(24),
        parent.token,
        "b".repeat(120)
    );
    insert_raw_event(
        &store,
        child,
        2,
        "Message",
        Some("Assistant"),
        &content_straddle_2000,
        None,
        None,
        None,
    );
    // #9642: Event 3 — ToolUse with live bearer straddling char 2,000 in BOTH `tool_input` AND `metadata`!
    // #9642: (`{"note":"after","pad":"` is 23 chars; 23 + 1940 + 25 = 1988, so raw bearer spans 1988..2052.)
    let input_json = json!({
        "pad": format!("{}{}{}{}", "t".repeat(1940), "c".repeat(25), parent.token, "d".repeat(120)),
        "note": "after"
    })
    .to_string();
    let meta_json = json!({
        "blob": format!("{}{}{}{}", "z".repeat(1950), "e".repeat(25), parent.token, "f".repeat(120)),
        "ok": true
    })
    .to_string();
    insert_raw_event(
        &store,
        child,
        3,
        "ToolUse",
        Some("Assistant"),
        "calling tool",
        Some("Bash"),
        Some(&input_json),
        Some(&meta_json),
    );
    // #9642: Event 4 — ToolResult with 2,005 multi-byte Unicode chars (`é`) testing char-boundary clipping.
    let unicode_content = "é".repeat(2005);
    insert_raw_event(
        &store,
        child,
        4,
        "ToolResult",
        Some("User"),
        &unicode_content,
        None,
        None,
        None,
    );
    // #9642: Event 5 — CompletionGate event.
    insert_raw_event(
        &store,
        child,
        5,
        "CompletionGate",
        None,
        "gate passed",
        None,
        None,
        None,
    );
    // #9642: Event 6 — Final Assistant Message with live bearer starting at char 1,996 (so `[REDACTED]` straddles 2,000)
    // #9642: and another live bearer straddling char 8,000 (`FINAL_MESSAGE_MAX_CHARS`).
    let final_msg_content = format!(
        "{}{}{}mid{}{}",
        "w".repeat(1996),
        parent.token,
        "q".repeat(5980),
        parent.token,
        "r".repeat(200)
    );
    insert_raw_event(
        &store,
        child,
        6,
        "Message",
        Some("Assistant"),
        &final_msg_content,
        None,
        None,
        None,
    );

    // #9642: 1. Tail page (`after_sequence` omitted) with `limit: 2` via >=8-hex prefix.
    let child_prefix = child.to_string()[..8].to_uppercase();
    let tail_val = agent_call(
        &instance,
        &view,
        &parent,
        "AgentReadSessionEvents",
        json!({ "session_id": child_prefix, "limit": 2 }),
    )
    .result
    .expect("tail page");
    assert_no_bearer_fragments(&tail_val.to_string(), &parent.token, "tail_page");
    assert_eq!(tail_val["latest_sequence"], json!(6));
    let tail: AgentReadSessionEventsResultV1 =
        serde_json::from_value(tail_val).expect("decode tail page");
    assert_eq!(tail.session_id, child);
    assert_eq!(
        tail.events.iter().map(|e| e.sequence).collect::<Vec<_>>(),
        vec![5, 6]
    );
    assert!(!tail.has_more);
    assert!(tail.has_earlier);
    assert_eq!(tail.next_after_sequence, Some(6));
    assert!(tail.events[1].truncated);
    assert_eq!(
        tail.events[1].content.chars().count(),
        AGENT_READ_EVENT_FIELD_MAX_CHARS
    );
    assert!(tail.events[1].content.ends_with("[RED"));
    let final_msg = tail.final_message.expect("final_message present");
    assert!(final_msg.truncated);
    // #9642: `final_message.content` is capped at 2,000 Unicode chars after exhaustive bearer redaction.
    assert_eq!(
        final_msg.content.chars().count(),
        AGENT_READ_EVENT_FIELD_MAX_CHARS
    );
    assert!(final_msg.content.ends_with("[RED"));
    assert_no_bearer_fragments(&final_msg.content, &parent.token, "final_message");

    // #9642: 2. Forward page (`after_sequence: 1`, `limit: 3`) covers events 2, 3, 4 with pre-clip redaction!
    let fwd_val = agent_call(
        &instance,
        &view,
        &parent,
        "AgentReadSessionEvents",
        json!({ "session_id": child, "after_sequence": 1, "limit": 3 }),
    )
    .result
    .expect("forward page");
    assert_no_bearer_fragments(&fwd_val.to_string(), &parent.token, "forward_page");
    assert_eq!(fwd_val["latest_sequence"], json!(6));
    let fwd: AgentReadSessionEventsResultV1 =
        serde_json::from_value(fwd_val).expect("decode forward page");
    assert_eq!(
        fwd.events.iter().map(|e| e.sequence).collect::<Vec<_>>(),
        vec![2, 3, 4]
    );
    assert!(fwd.has_more);
    assert!(fwd.has_earlier);
    assert_eq!(fwd.next_after_sequence, Some(4));

    // #9642: Event 2 clipped at 2,000 chars with `[REDACTED]` intact and zero bearer fragments.
    assert!(fwd.events[0].truncated);
    assert_eq!(
        fwd.events[0].content.chars().count(),
        AGENT_READ_EVENT_FIELD_MAX_CHARS
    );
    assert!(fwd.events[0].content.contains("[REDACTED]"));

    // #9642: Event 3 `tool_input` & `metadata` both exhaustively redacted BEFORE 2,000-char clipping.
    assert!(fwd.events[1].truncated);
    let ti_str = fwd.events[1]
        .tool_input
        .as_ref()
        .and_then(Value::as_str)
        .expect("clipped tool_input string");
    assert_eq!(ti_str.chars().count(), AGENT_READ_EVENT_FIELD_MAX_CHARS);
    assert!(ti_str.contains("[REDACTED]"));
    let meta_str = fwd.events[1]
        .metadata
        .as_ref()
        .and_then(Value::as_str)
        .expect("clipped metadata string");
    assert_eq!(meta_str.chars().count(), AGENT_READ_EVENT_FIELD_MAX_CHARS);
    assert!(meta_str.contains("[REDACTED]"));

    // #9642: Event 4 multi-byte UTF-8 clipped to exact 2,000 Unicode chars (4,000 UTF-8 bytes).
    assert!(fwd.events[2].truncated);
    assert_eq!(
        fwd.events[2].content.chars().count(),
        AGENT_READ_EVENT_FIELD_MAX_CHARS
    );
    assert_eq!(
        fwd.events[2].content,
        "é".repeat(AGENT_READ_EVENT_FIELD_MAX_CHARS)
    );

    // #9642: 3. `event_types` filter: non-empty list and explicit empty `[]`.
    let filtered = agent_call(
        &instance,
        &view,
        &parent,
        "AgentReadSessionEvents",
        json!({
            "session_id": child,
            "after_sequence": 0,
            "event_types": ["ToolUse", "CompletionGate"],
        }),
    )
    .result
    .expect("filtered events");
    let filtered_seqs: Vec<i64> = filtered["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["sequence"].as_i64().unwrap())
        .collect();
    assert_eq!(filtered_seqs, vec![3, 5]);
    assert_eq!(filtered["has_more"], false);

    let empty_types = agent_call(
        &instance,
        &view,
        &parent,
        "AgentReadSessionEvents",
        json!({
            "session_id": child,
            "after_sequence": 0,
            "event_types": [],
        }),
    )
    .result
    .expect("empty event_types returns clean empty page");
    assert_eq!(empty_types["events"], json!([]));
    assert_eq!(empty_types["has_more"], false);
    assert_eq!(empty_types["has_earlier"], false);
    assert_eq!(empty_types["next_after_sequence"], Value::Null);
    assert_eq!(empty_types["latest_sequence"], json!(6));

    // #9642: 4. `max_bytes: 1024` budget without livelock on forward AND tail pages!
    // #9642: Events 2, 3, 4 are each > 2,000 bytes serialized; forward pagination must still emit
    // #9642: 1 event per page with `has_more: true` until caught up, never returning 0 events.
    let mut cursor = 1_i32;
    let mut visited = Vec::new();
    for _ in 0..8 {
        let page = agent_call(
            &instance,
            &view,
            &parent,
            "AgentReadSessionEvents",
            json!({
                "session_id": child,
                "after_sequence": cursor,
                "limit": 10,
                "max_bytes": 1024,
            }),
        )
        .result
        .expect("max_bytes forward page");
        assert_no_bearer_fragments(&page.to_string(), &parent.token, "max_bytes_fwd");
        let evs = page["events"].as_array().expect("events");
        assert!(
            !evs.is_empty(),
            "max_bytes must never livelock by returning 0 events when matching events remain"
        );
        for e in evs {
            visited.push(e["sequence"].as_i64().unwrap());
        }
        cursor = page["next_after_sequence"].as_i64().unwrap() as i32;
        if !page["has_more"].as_bool().unwrap() {
            break;
        }
    }
    assert_eq!(visited, vec![2, 3, 4, 5, 6]);

    // #9642: Tail page with `max_bytes: 1024` keeps the newest oversized event (seq 6) cleanly.
    let tail_budget = agent_call(
        &instance,
        &view,
        &parent,
        "AgentReadSessionEvents",
        json!({ "session_id": child, "limit": 10, "max_bytes": 1024 }),
    )
    .result
    .expect("max_bytes tail page");
    assert_eq!(tail_budget["events"].as_array().unwrap().len(), 1);
    assert_eq!(tail_budget["events"][0]["sequence"], json!(6));
    assert_eq!(tail_budget["has_more"], false);
    assert_eq!(tail_budget["has_earlier"], true);
    assert_eq!(tail_budget["truncated"], true);

    // #9642: Also verify caller can read its own events via `AgentReadSessionEvents`.
    let self_events = agent_call(
        &instance,
        &view,
        &parent,
        "AgentReadSessionEvents",
        json!({ "session_id": parent.session_id }),
    )
    .result
    .expect("self read session events");
    assert_eq!(self_events["session_id"], json!(parent.session_id));

    release_worker(&instance, &view, &parent);
    assert!(instance.stop().success());
}

// #9642: Test R2 isolation: uniform `session_not_found` across parent/sibling/foreign/deleted/missing/>8-depth,
// #9642: uncontrolled & deleted prefix collisions NEVER trigger `ambiguous_session_prefix`,
// #9642: controlled prefix collisions DO return `ambiguous_session_prefix`, and dropped/invalid params fail closed.
#[cfg(target_os = "linux")]
#[test]
fn r2_isolation_uniform_session_not_found_prefix_cohort_and_schema_rejections() {
    let tmp = disk_scratch();
    let (mut instance, view) = with_peer_cgroup(tmp.path(), "r2_iso");
    instance.install_provider(HOLD_PROVIDER);
    run_unfenced(&instance, &view);

    let proj_dir = repository(&instance.work.join("proj"));
    let proj_id = seed_project(&instance, "proj", Some(&proj_dir));

    let parent = launch_live_worker(&instance, &view, 1, Some(proj_id), &proj_dir, None);
    let child_a = launch_live_worker(&instance, &view, 2, Some(proj_id), &proj_dir, None);
    let child_b = launch_live_worker(&instance, &view, 3, Some(proj_id), &proj_dir, None);
    let foreign_root = launch_live_worker(&instance, &view, 4, Some(proj_id), &proj_dir, None);

    let db = instance.home.join(rsi_common::identity::DB_FILENAME);
    let store = Store::open_seed(&db).expect("open seed.db");
    for cid in [child_a.session_id, child_b.session_id] {
        store
            .conn
            .execute(
                "UPDATE sessions SET parent_id = ?1 WHERE id = ?2",
                params![parent.session_id.to_string(), cid.to_string()],
            )
            .expect("wire child parent_id");
    }

    // #9642: Create a depth-9 chain under `parent`: depth 8 is controlled, depth 9 fails closed (`session_not_found`).
    let mut chain_prev = parent.session_id;
    let mut depth_8 = Uuid::nil();
    let mut depth_9 = Uuid::nil();
    for depth in 1..=9 {
        let id = Uuid::new_v4();
        insert_synthetic_session(
            &store,
            id,
            Some(chain_prev),
            SessionStatus::Completed,
            &format!("depth {depth}"),
            None,
            &proj_dir,
            depth as i64,
        );
        if depth == 8 {
            depth_8 = id;
        } else if depth == 9 {
            depth_9 = id;
        }
        chain_prev = id;
    }

    // #9642: Deterministic shared-prefix UUIDs (`cafe1234-5678-...`):
    // #9642: 1 active controlled child, 1 active UNCONTROLLED root, 1 DELETED controlled child.
    let controlled_one = Uuid::parse_str("cafe1234-5678-4000-8000-000000000001").unwrap();
    let uncontrolled_collider = Uuid::parse_str("cafe1234-5678-4000-8000-000000000002").unwrap();
    let deleted_controlled = Uuid::parse_str("cafe1234-5678-4000-8000-000000000003").unwrap();
    let controlled_two = Uuid::parse_str("cafe1234-5678-4000-8000-000000000004").unwrap();

    insert_synthetic_session(
        &store,
        controlled_one,
        Some(parent.session_id),
        SessionStatus::Completed,
        "controlled match one",
        Some("Controlled 1"),
        &proj_dir,
        20,
    );
    insert_synthetic_session(
        &store,
        uncontrolled_collider,
        None,
        SessionStatus::Completed,
        "uncontrolled collider",
        Some("Uncontrolled"),
        &proj_dir,
        21,
    );
    insert_synthetic_session(
        &store,
        deleted_controlled,
        Some(parent.session_id),
        SessionStatus::Deleted,
        "deleted controlled",
        Some("Deleted"),
        &proj_dir,
        22,
    );
    insert_raw_event(
        &store,
        controlled_one,
        1,
        "Message",
        Some("Assistant"),
        "controlled_one event",
        None,
        None,
        None,
    );

    // #9642: 1. Uniform `session_not_found` oracle check for `child_a` against parent, sibling,
    // #9642: foreign root, deleted, and nonexistent UUIDs (both full UUID and 8-hex prefix) across both verbs!
    let nonexistent = Uuid::new_v4();
    let expected_err_data = json!({
        "code": "session_not_found",
        "detail": "session not found",
    });
    for forbidden_id in [
        parent.session_id,
        child_b.session_id,
        foreign_root.session_id,
        deleted_controlled,
        nonexistent,
    ] {
        let full_str = forbidden_id.to_string();
        let prefix_str = full_str[..8].to_string();
        for selector in [full_str, prefix_str] {
            for method in ["AgentGetStatus", "AgentReadSessionEvents"] {
                let err = agent_call(
                    &instance,
                    &view,
                    &child_a,
                    method,
                    json!({ "session_id": selector }),
                )
                .error
                .unwrap_or_else(|| panic!("child_a accessed {forbidden_id} via {method}"));
                assert_eq!(err.code, INVALID_PARAMS, "{method} {forbidden_id}");
                assert_eq!(
                    err.message, "session_not_found: session not found",
                    "{method} {forbidden_id}"
                );
                assert_eq!(
                    err.data,
                    Some(expected_err_data.clone()),
                    "{method} {forbidden_id}"
                );
            }
        }
    }

    // #9642: 2. Depth 8 is controlled by `parent`; depth 9 and deleted child return uniform `session_not_found`.
    assert_eq!(
        agent_call(
            &instance,
            &view,
            &parent,
            "AgentGetStatus",
            json!({ "session_id": depth_8 }),
        )
        .result
        .expect("depth 8 controlled")["id"],
        json!(depth_8)
    );
    for forbidden_for_parent in [depth_9, deleted_controlled, uncontrolled_collider] {
        for method in ["AgentGetStatus", "AgentReadSessionEvents"] {
            let err = agent_call(
                &instance,
                &view,
                &parent,
                method,
                json!({ "session_id": forbidden_for_parent }),
            )
            .error
            .unwrap_or_else(|| panic!("parent accessed {forbidden_for_parent} via {method}"));
            assert_eq!(err.code, INVALID_PARAMS);
            assert_eq!(err.data, Some(expected_err_data.clone()));
        }
    }

    // #9642: 3. Uncontrolled & deleted sessions sharing prefix `cafe12345678` MUST NEVER trigger
    // #9642: `ambiguous_session_prefix`: `parent` resolves uniquely to `controlled_one`, while
    // #9642: `foreign_root` gets `session_not_found` (NOT `ambiguous_session_prefix`).
    for prefix in ["cafe1234", "CAFE1234-5678", "cafe12345678"] {
        let st = agent_call(
            &instance,
            &view,
            &parent,
            "AgentGetStatus",
            json!({ "session_id": prefix }),
        )
        .result
        .unwrap_or_else(|| panic!("parent prefix {prefix} must resolve uniquely"));
        assert_eq!(st["id"], json!(controlled_one));

        let ev = agent_call(
            &instance,
            &view,
            &parent,
            "AgentReadSessionEvents",
            json!({ "session_id": prefix }),
        )
        .result
        .unwrap_or_else(|| panic!("parent events prefix {prefix} must resolve uniquely"));
        assert_eq!(ev["session_id"], json!(controlled_one));
        assert_eq!(ev["events"][0]["content"], json!("controlled_one event"));

        let foreign_err = agent_call(
            &instance,
            &view,
            &foreign_root,
            "AgentGetStatus",
            json!({ "session_id": prefix }),
        )
        .error
        .expect("foreign_root must not see uncontrolled prefix");
        assert_eq!(foreign_err.code, INVALID_PARAMS);
        assert_eq!(foreign_err.data, Some(expected_err_data.clone()));
    }

    // #9642: 4. Adding a SECOND active controlled child with prefix `cafe12345678` NOW triggers
    // #9642: `ambiguous_session_prefix`, listing ONLY the 2 controlled non-deleted IDs.
    insert_synthetic_session(
        &store,
        controlled_two,
        Some(parent.session_id),
        SessionStatus::Completed,
        "controlled match two",
        Some("Controlled 2"),
        &proj_dir,
        23,
    );
    for method in ["AgentGetStatus", "AgentReadSessionEvents"] {
        let amb_err = agent_call(
            &instance,
            &view,
            &parent,
            method,
            json!({ "session_id": "cafe12345678" }),
        )
        .error
        .unwrap_or_else(|| panic!("{method} must reject ambiguous controlled prefix"));
        assert_eq!(amb_err.code, INVALID_PARAMS);
        assert_eq!(refusal_code(&amb_err), Some("ambiguous_session_prefix"));
        let candidates = amb_err
            .data
            .as_ref()
            .and_then(|d| d.get("candidates"))
            .and_then(Value::as_array)
            .expect("candidates array");
        assert_eq!(
            candidates,
            &vec![json!(controlled_one), json!(controlled_two)],
            "candidates must contain ONLY controlled non-deleted sessions"
        );
    }

    // #9642: 4b. Malformed foreign uncontrolled row (corrupt non-key columns that make
    // #9642: `Store::get_session` fail) MUST return uniform `session_not_found` (NEVER
    // #9642: `INTERNAL_ERROR`) on both full UUID and >=8-hex prefix across both read verbs,
    // #9642: while controlled reads continue to succeed.
    let corrupt_foreign = Uuid::parse_str("deadbeef-9999-4000-8000-000000000099").unwrap();
    insert_synthetic_session(
        &store,
        corrupt_foreign,
        None,
        SessionStatus::Completed,
        "foreign corrupt row",
        Some("Corrupt foreign"),
        &proj_dir,
        24,
    );
    store
        .conn
        .execute(
            "UPDATE sessions SET created_at = 'not-a-timestamp', workflow_id = 'not-a-uuid', \
             provider_capabilities = 'not-json' WHERE id = ?1",
            params![corrupt_foreign.to_string()],
        )
        .expect("corrupt foreign non-key columns");
    assert!(
        store.get_session(corrupt_foreign).is_err(),
        "fixture must trigger decode error if an uncontrolled row is deserialized"
    );

    // #9642: Also corrupt a deleted controlled child's non-key columns to prove neither target
    // #9642: lookup nor `AgentGetStatus.children` ever deserializes deleted rows.
    let corrupt_deleted_child = Uuid::parse_str("deadbeef-9999-4000-8000-0000000000aa").unwrap();
    insert_synthetic_session(
        &store,
        corrupt_deleted_child,
        Some(parent.session_id),
        SessionStatus::Deleted,
        "deleted corrupt child",
        Some("Corrupt deleted"),
        &proj_dir,
        25,
    );
    store
        .conn
        .execute(
            "UPDATE sessions SET created_at = 'not-a-timestamp', workflow_id = 'not-a-uuid', \
             provider_capabilities = 'not-json' WHERE id = ?1",
            params![corrupt_deleted_child.to_string()],
        )
        .expect("corrupt deleted child non-key columns");

    for corrupt_target in [corrupt_foreign, corrupt_deleted_child] {
        let full_str = corrupt_target.to_string();
        let prefix_str = full_str[..13].to_string();
        for selector in [full_str, prefix_str] {
            for method in ["AgentGetStatus", "AgentReadSessionEvents"] {
                let err = agent_call(
                    &instance,
                    &view,
                    &parent,
                    method,
                    json!({ "session_id": selector }),
                )
                .error
                .unwrap_or_else(|| {
                    panic!(
                        "parent accessed corrupt uncontrolled/deleted {corrupt_target} via {method}"
                    )
                });
                assert_eq!(err.code, INVALID_PARAMS, "{method} {corrupt_target}");
                assert_eq!(
                    err.data,
                    Some(expected_err_data.clone()),
                    "{method} {corrupt_target}: {}",
                    err.message
                );
            }
        }
    }
    // #9642: Controlled reads (`AgentGetStatus` on self + `controlled_one` and `AgentReadSessionEvents`)
    // #9642: still succeed cleanly despite malformed foreign & deleted rows in `sessions`.
    assert_eq!(
        agent_call(&instance, &view, &parent, "AgentGetStatus", json!({}))
            .result
            .expect("parent self status unaffected by corrupt rows")["id"],
        json!(parent.session_id)
    );
    assert_eq!(
        agent_call(
            &instance,
            &view,
            &parent,
            "AgentReadSessionEvents",
            json!({ "session_id": controlled_one }),
        )
        .result
        .expect("controlled event read unaffected by corrupt rows")["session_id"],
        json!(controlled_one)
    );

    // #9642: 4c. Non-canonical stored UUID spelling (uppercase child row sharing the 128-bit UUID
    // #9642: of a canonical lowercase foreign row) MUST NEVER alias into the controlled cohort or
    // #9642: expose the canonical foreign row via full-UUID or prefix reads.
    let aliased_uuid = Uuid::parse_str("feedface-1234-4000-8000-000000000042").unwrap();
    insert_synthetic_session(
        &store,
        aliased_uuid,
        None,
        SessionStatus::Completed,
        "secret canonical foreign row",
        Some("Foreign canonical"),
        &proj_dir,
        26,
    );
    insert_raw_event(
        &store,
        aliased_uuid,
        1,
        "Message",
        Some("Assistant"),
        "secret canonical foreign event",
        None,
        None,
        None,
    );
    let upper_aliased_id = aliased_uuid.to_string().to_uppercase();
    let alias_ts = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
    store
        .conn
        .execute(
            "INSERT INTO sessions (id, provider, query, working_dir, status, created_at, updated_at, parent_id, title, model) \
             VALUES (?1, 'Claude', 'noncanonical uppercase decoy', ?2, 'Completed', ?3, ?3, ?4, 'Uppercase decoy', 'fake-model')",
            params![
                upper_aliased_id,
                proj_dir.to_string_lossy().as_ref(),
                alias_ts,
                parent.session_id.to_string()
            ],
        )
        .expect("insert uppercase noncanonical child row");

    for selector in [
        aliased_uuid.to_string(),
        upper_aliased_id.clone(),
        "feedface1234".to_string(),
        "FEEDFACE-1234".to_string(),
    ] {
        for method in ["AgentGetStatus", "AgentReadSessionEvents"] {
            let err = agent_call(
                &instance,
                &view,
                &parent,
                method,
                json!({ "session_id": selector }),
            )
            .error
            .unwrap_or_else(|| {
                panic!("parent must not alias canonical foreign row via {method} ({selector})")
            });
            assert_eq!(err.code, INVALID_PARAMS, "{method} {selector}");
            assert_eq!(
                err.data,
                Some(expected_err_data.clone()),
                "{method} {selector}: {}",
                err.message
            );
        }
    }
    let parent_self_after_alias =
        agent_call(&instance, &view, &parent, "AgentGetStatus", json!({}))
            .result
            .expect("parent self status succeeds with noncanonical row present");
    let alias_children = parent_self_after_alias["children"]
        .as_array()
        .expect("children array");
    assert!(
        alias_children
            .iter()
            .all(|c| c["id"].as_str() != Some(aliased_uuid.to_string().as_str())),
        "noncanonical uppercase row must not appear in children: {alias_children:?}"
    );

    // #9642: 5. Dropped legacy params (`final_message_full`, `full_fields`), degenerate `"--------"`,
    // #9642: short prefixes, and out-of-range bounds fail closed with structured INVALID_PARAMS.
    for (method, bad_params, expected_code) in [
        (
            "AgentGetStatus",
            json!({ "session_id": "--------" }),
            "agent_status_invalid_request",
        ),
        (
            "AgentGetStatus",
            json!({ "session_id": "1234567" }),
            "agent_status_invalid_request",
        ),
        (
            "AgentGetStatus",
            json!({ "session_id": "1234567-" }),
            "agent_status_invalid_request",
        ),
        (
            "AgentGetStatus",
            json!({ "fields": "compact" }),
            "agent_status_invalid_request",
        ),
        (
            "AgentReadSessionEvents",
            json!({ "session_id": "--------" }),
            "agent_read_events_invalid_request",
        ),
        (
            "AgentReadSessionEvents",
            json!({ "session_id": parent.session_id, "final_message_full": true }),
            "agent_read_events_invalid_request",
        ),
        (
            "AgentReadSessionEvents",
            json!({ "session_id": parent.session_id, "full_fields": true }),
            "agent_read_events_invalid_request",
        ),
        (
            "AgentReadSessionEvents",
            json!({ "session_id": parent.session_id, "after_sequence": -1 }),
            "agent_read_events_invalid_request",
        ),
        (
            "AgentReadSessionEvents",
            json!({ "session_id": parent.session_id, "limit": 0 }),
            "agent_read_events_invalid_request",
        ),
        (
            "AgentReadSessionEvents",
            json!({ "session_id": parent.session_id, "limit": 101 }),
            "agent_read_events_invalid_request",
        ),
        (
            "AgentReadSessionEvents",
            json!({ "session_id": parent.session_id, "max_bytes": 1023 }),
            "agent_read_events_invalid_request",
        ),
        (
            "AgentReadSessionEvents",
            json!({ "session_id": parent.session_id, "max_bytes": 262_145 }),
            "agent_read_events_invalid_request",
        ),
        (
            "AgentReadSessionEvents",
            json!({ "session_id": parent.session_id, "event_types": ["Plan"] }),
            "agent_read_events_invalid_request",
        ),
    ] {
        let err = agent_call(&instance, &view, &parent, method, bad_params.clone())
            .error
            .unwrap_or_else(|| panic!("{method} accepted bad params: {bad_params}"));
        assert_eq!(err.code, INVALID_PARAMS, "{method} {bad_params}");
        assert_eq!(
            refusal_code(&err),
            Some(expected_code),
            "{method} {bad_params}: {}",
            err.message
        );
    }

    // #9642: Confirm baseline schema version stays untouched (`238`).
    let schema_version: i32 = store
        .conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("query PRAGMA user_version");
    assert_eq!(
        schema_version,
        rsid_store::store::SEED_SCHEMA_BASELINE_VERSION
    );

    release_worker(&instance, &view, &parent);
    release_worker(&instance, &view, &child_a);
    release_worker(&instance, &view, &child_b);
    release_worker(&instance, &view, &foreign_root);
    assert!(instance.stop().success());
}

// #9664: Verify `seed-agent-mcp --seed` `tools/list` advertises all 24 MCP tools
// #9664: matching the 28-verb `SEED_VERBS` and locally refuses dropped params and `"--------"`
// #9664: (skipping stale recycled target-pool binaries cleanly unless `SEED_REQUIRE_SIBLING_BINS=1`).
#[test]
fn seed_agent_mcp_advertises_all_eight_s3_tools() {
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

    // #9642: Dropped params and degenerate hyphen-only prefixes are refused locally by MCP validation.
    for (id, name, arguments) in [
        (
            2,
            "rsi_control_get_status",
            serde_json::json!({"session_id": "--------"}),
        ),
        (
            3,
            "rsi_control_read_session_events",
            serde_json::json!({"session_id": "12345678", "final_message_full": true}),
        ),
        (
            4,
            "rsi_control_read_session_events",
            serde_json::json!({"session_id": "12345678", "full_fields": true}),
        ),
    ] {
        let refused = exchange(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments },
        }));
        assert_eq!(refused["result"]["isError"], true, "{name} {arguments}");
    }

    drop(stdin);
    assert!(child.wait().expect("wait").success());
}
