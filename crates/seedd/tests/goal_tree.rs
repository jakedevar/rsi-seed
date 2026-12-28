//! #9707: End-to-end `seedd` integration checks for the Seed goal tree,
//! one per numbered acceptance statement (1..=7), using a small made-up
//! project ("Lantern") with three leaves: one passing (`L1.1`), one failing
//! (`L1.2`), and one a question to the user (`L2.1`).

mod support;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use rsi_common::issue_workspace::{
    CreateIssueV2RequestV1, GetIssueInProjectRequestV1, IssueWorkspacePageV1,
    IssueWorkspaceReadinessFilterV1, IssueWorkspaceRowV1, IssueWorkspaceSortV1,
    ListIssuesPageRequestV1, OperatorIssueMutationResultV1, PageDirectionV1,
};
use rsi_common::rpc::{
    BusEvent, INVALID_PARAMS, INVALID_REQUEST, RpcError, RpcRequest, RpcResponse,
};
use rsi_common::types::{IssueArchiveFilterV1, Project};
use serde_json::{Value, json};
use support::{Client, Instance, disk_scratch, git, repository};
use uuid::Uuid;

#[cfg(target_os = "linux")]
use rsi_common::types::{SessionProvider, SessionStatus};
#[cfg(target_os = "linux")]
use rsid_leaf::rpc_peer_scope::REASON_WORKER_SCOPE_DENIED;

#[cfg(target_os = "linux")]
const AGENT_TOKEN_STUB: &str = r#"#!/bin/sh
set -eu
dir="$(dirname "$0")"
n=$(($(cat "$dir/calls" 2>/dev/null || echo 0) + 1))
echo "$n" > "$dir/calls"
printf '%s' "${SEED_SESSION_TOKEN:-}" > "$dir/token-$n.txt"
printf '%s' "${SEED_MODEL_INVOCATION_ID:-}" > "$dir/inv-$n.txt"
native="seed-gt-native-$n"
printf '{"type":"system","subtype":"init","session_id":"%s","model":"fake-model","claude_code_version":"0.0.0-gt"}\n' "$native"
printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"holding"}]}}\n'
printf 'ready\n' > "$dir/ready-$n.txt"
while [ ! -e "$dir/release-$n" ]; do sleep 0.05; done
printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":5,"num_turns":1,"total_cost_usd":0.001,"result":"done","session_id":"%s"}\n' "$native"
"#;

fn refusal_code(err: &RpcError) -> Option<&str> {
    err.data
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
}

fn write_executable(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create script parent");
    }
    fs::write(path, body).expect("write script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod +x script");
}

fn write_tree(repo: &Path, tree: &Value) {
    let dir = repo.join(".seed");
    fs::create_dir_all(&dir).expect("create .seed dir");
    fs::write(
        dir.join("goal-tree.json"),
        serde_json::to_string_pretty(tree).expect("serialize goal tree"),
    )
    .expect("write goal-tree.json");
}

fn commit_all(repo: &Path, msg: &str) -> String {
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", msg]);
    git(repo, &["rev-parse", "HEAD"])
}

fn lantern_tree(project_name: &str, l1_2_issue: Option<u64>) -> Value {
    let mut l1_2 = json!({
        "id": "L1.2",
        "intent": "Edge case passes",
        "holds": "The edge-case check exits zero.",
        "depends": ["D1"],
        "checks": [
            {
                "kind": "machine",
                "name": "edge_case_passes",
                "asserts": "checks/fail.sh exits 0.",
                "run": {
                    "kind": "command",
                    "program": "checks/fail.sh"
                }
            }
        ]
    });
    if let Some(num) = l1_2_issue {
        l1_2["issue"] = json!(num);
    }

    json!({
        "version": 1,
        "project": project_name,
        "stage": "active",
        "as_of": "2026-12-27",
        "record": "Lantern milestone 1",
        "say": "Tap a row to see what must stay true and how it is checked.",
        "questions": [
            {
                "id": "Q1",
                "decisions": ["D2"],
                "text": "Should the greeting include the user's name?",
                "default": "Use a plain greeting."
            }
        ],
        "goal": {
            "id": "G0",
            "intent": format!("Ship {project_name}"),
            "holds": "All automated checks pass and the operator approves the greeting.",
            "children": [
                {
                    "id": "G1",
                    "intent": "Automated behavior",
                    "holds": "Machine checks stay green.",
                    "children": [
                        {
                            "id": "L1.1",
                            "intent": "Core logic passes",
                            "holds": "The core check exits zero.",
                            "depends": ["D1"],
                            "checks": [
                                {
                                    "kind": "machine",
                                    "name": "core_logic_passes",
                                    "asserts": "checks/pass.sh exits 0.",
                                    "run": {
                                        "kind": "command",
                                        "program": "checks/pass.sh"
                                    }
                                }
                            ]
                        },
                        l1_2
                    ]
                },
                {
                    "id": "G2",
                    "intent": "User sign-off",
                    "holds": "The user confirms the greeting.",
                    "children": [
                        {
                            "id": "L2.1",
                            "intent": "Greeting reads clearly",
                            "holds": "The operator approves the greeting text.",
                            "depends": ["D2"],
                            "checks": [
                                {
                                    "kind": "human",
                                    "question": "Does the greeting read clearly?"
                                }
                            ]
                        }
                    ]
                }
            ]
        },
        "decisions": [
            {
                "id": "D1",
                "question": "How are automated checks invoked?",
                "implied_by": ["Every leaf carries a check Seed can run."],
                "needs": [
                    {
                        "what": "Check scripts in the project repository",
                        "source": "checks/",
                        "access": "public"
                    }
                ],
                "status": "confirmed",
                "guess": "Executable repo-local scripts under checks/.",
                "changes": ["L1.1", "L1.2"]
            },
            {
                "id": "D2",
                "question": "Does the greeting feel clear?",
                "implied_by": ["Only the user can judge whether the wording reads clearly."],
                "needs": [
                    {
                        "what": "Operator review of the greeting",
                        "source": "you",
                        "access": "yours"
                    }
                ],
                "status": "guess",
                "guess": "Keep it short and plain.",
                "otherwise": "Rewrite in the user's preferred phrasing.",
                "looked_up": "Drafted for first review.",
                "sources": ["S1"],
                "changes": ["L2.1"]
            }
        ],
        "sources": [
            {
                "id": "S1",
                "title": "Lantern notes",
                "url": "",
                "read": "2026-12-27"
            }
        ]
    })
}

fn make_lantern_repo(dir: &Path, project_name: &str, l1_2_issue: Option<u64>) -> (PathBuf, String) {
    let repo = repository(dir);
    write_executable(
        &repo.join("checks/pass.sh"),
        "#!/bin/sh\necho \"pass ok\"\nexit 0\n",
    );
    write_executable(
        &repo.join("checks/fail.sh"),
        "#!/bin/sh\necho \"fail boom\" >&2\nexit 1\n",
    );
    write_tree(&repo, &lantern_tree(project_name, l1_2_issue));
    let commit = commit_all(&repo, "add goal tree and checks");
    (repo, commit)
}

fn register_project(client: &mut Client, test_name: &str, name: &str, repo: &Path) -> Option<Uuid> {
    let project: Project =
        client.create_project_or_skip(test_name, json!({ "name": name, "path": repo }))?;
    Some(project.id)
}

fn subscribe(instance: &Instance, params: Value) -> BufReader<UnixStream> {
    let mut stream = UnixStream::connect(&instance.socket).expect("connect subscribe socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .expect("set subscribe timeout");
    let request = instance.operator_request("Subscribe", params);
    writeln!(
        stream,
        "{}",
        serde_json::to_string(&request).expect("serialize Subscribe")
    )
    .expect("write Subscribe");
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read Subscribe ack");
    let ack: RpcResponse = serde_json::from_str(&line).expect("parse Subscribe ack");
    assert_eq!(ack.id, request.id);
    assert_eq!(ack.result, Some(json!({ "ok": true })), "{line}");
    reader
}

fn next_event(reader: &mut BufReader<UnixStream>) -> BusEvent {
    let mut line = String::new();
    assert_ne!(
        reader.read_line(&mut line).expect("read BusEvent in time"),
        0,
        "unexpected EOF on subscribe stream"
    );
    serde_json::from_str(&line).expect("parse BusEvent")
}

fn extract_script_block<'a>(html: &'a str, open_tag: &str) -> &'a str {
    let start = html
        .find(open_tag)
        .unwrap_or_else(|| panic!("missing {open_tag} in rendered HTML"))
        + open_tag.len();
    let rest = &html[start..];
    let end = rest
        .find("</script>")
        .unwrap_or_else(|| panic!("unterminated {open_tag} in rendered HTML"));
    &rest[..end]
}

#[cfg(target_os = "linux")]
fn with_peer_cgroup(root: &Path, name: &str) -> (Instance, PathBuf) {
    let dir = root.join(name);
    fs::create_dir_all(&dir).expect("create instance dir");
    let view = dir.join("peer-cgroup");
    fs::write(&view, "0::/\n").expect("write initial peer-cgroup");
    let instance = Instance::start(root, name);
    (instance, view)
}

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
fn exchange_with_token(
    socket: &Path,
    method: &str,
    params: Value,
    token: Option<&str>,
) -> RpcResponse {
    let mut client = Client::keyless(socket);
    let mut req = RpcRequest::new(method, params);
    req.session_token = token.map(Into::into);
    client.exchange(&req)
}

/// Statement 1: A project's goal tree is a typed file in that project's own
/// repository; Seed reads it and carries nothing specific to any project.
#[test]
fn s1_reads_typed_goal_tree_file_from_project_repository() {
    let tmp = disk_scratch();
    let base = tmp.path().canonicalize().expect("canonical scratch");
    let mut instance = Instance::start(&base, "s1");
    let mut client = instance.client();

    let (repo_a, commit_a) = make_lantern_repo(&instance.work.join("lantern"), "Lantern", None);
    let Some(proj_a) = register_project(
        &mut client,
        "s1_reads_typed_goal_tree_file_from_project_repository",
        "Lantern",
        &repo_a,
    ) else {
        return;
    };

    let (repo_b, commit_b) = make_lantern_repo(&instance.work.join("compass"), "Compass", None);
    let proj_b: Project = client.read(
        "CreateProject",
        json!({ "name": "Compass", "path": repo_b }),
    );

    let snap_a = client
        .call("GoalTreeGet", json!({ "project_id": proj_a }))
        .expect("GoalTreeGet for Lantern");
    assert_eq!(snap_a["project_id"], json!(proj_a));
    assert_eq!(snap_a["tree_path"], ".seed/goal-tree.json");
    assert_eq!(snap_a["commit"], commit_a);
    assert_eq!(snap_a["tree"]["version"], 1);
    assert_eq!(snap_a["tree"]["project"], "Lantern");
    assert_eq!(snap_a["tree"]["goal"]["id"], "G0");
    assert_eq!(snap_a["tree"]["goal"]["intent"], "Ship Lantern");
    assert!(!snap_a["tree"]["goal"]["holds"].as_str().unwrap().is_empty());
    assert_eq!(snap_a["tree"]["decisions"].as_array().unwrap().len(), 2);
    assert_eq!(snap_a["tree"]["decisions"][0]["id"], "D1");
    assert_eq!(snap_a["tree"]["decisions"][0]["status"], "confirmed");
    assert_eq!(snap_a["tree"]["decisions"][1]["id"], "D2");
    assert_eq!(snap_a["tree"]["decisions"][1]["status"], "guess");
    assert_eq!(snap_a["tally"]["total"], 3);
    assert!(snap_a["nodes"].get("L1.1").is_some());
    assert!(snap_a["nodes"].get("L1.2").is_some());
    assert!(snap_a["nodes"].get("L2.1").is_some());

    let snap_b = client
        .call("GoalTreeGet", json!({ "project_id": proj_b.id }))
        .expect("GoalTreeGet for Compass");
    assert_eq!(snap_b["commit"], commit_b);
    assert_eq!(snap_b["tree"]["project"], "Compass");
    assert_eq!(snap_b["tree"]["goal"]["intent"], "Ship Compass");

    assert!(instance.stop().success());
}

/// Statement 2: A leaf's machine check names something Seed can run in the
/// project as a bounded job. One command runs every leaf's check at the
/// project's current commit and records, per leaf, pass or fail, when, and at
/// which commit.
#[test]
fn s2_one_command_runs_every_leaf_machine_check_as_bounded_job_and_records_results() {
    let tmp = disk_scratch();
    let base = tmp.path().canonicalize().expect("canonical scratch");
    let mut instance = Instance::start(&base, "s2");
    let mut client = instance.client();

    let (repo, commit1) = make_lantern_repo(&instance.work.join("lantern"), "Lantern", None);
    let Some(project_id) = register_project(
        &mut client,
        "s2_one_command_runs_every_leaf_machine_check_as_bounded_job_and_records_results",
        "Lantern",
        &repo,
    ) else {
        return;
    };

    let run = client
        .call("GoalTreeRun", json!({ "project_id": project_id }))
        .expect("GoalTreeRun");
    assert_eq!(run["commit"], commit1);
    assert!(Uuid::parse_str(run["run_id"].as_str().expect("run_id")).is_ok());
    DateTime::parse_from_rfc3339(run["started_at"].as_str().expect("started_at"))
        .expect("valid started_at");
    DateTime::parse_from_rfc3339(run["finished_at"].as_str().expect("finished_at"))
        .expect("valid finished_at");

    let snap = &run["snapshot"];
    let l1_1 = &snap["nodes"]["L1.1"];
    assert_eq!(l1_1["status"], "passing");
    assert_eq!(l1_1["checks"][0]["result"]["passed"], true);
    assert_eq!(l1_1["checks"][0]["result"]["timed_out"], false);
    assert_eq!(l1_1["checks"][0]["result"]["exit_code"], 0);
    assert_eq!(l1_1["checks"][0]["result"]["commit"], commit1);
    let ran_at_1 = l1_1["checks"][0]["result"]["ran_at"]
        .as_str()
        .expect("L1.1 ran_at");
    DateTime::parse_from_rfc3339(ran_at_1).expect("valid L1.1 ran_at");

    let l1_2 = &snap["nodes"]["L1.2"];
    assert_eq!(l1_2["status"], "failing");
    assert_eq!(l1_2["checks"][0]["result"]["passed"], false);
    assert_eq!(l1_2["checks"][0]["result"]["timed_out"], false);
    assert_eq!(l1_2["checks"][0]["result"]["exit_code"], 1);
    assert_eq!(l1_2["checks"][0]["result"]["commit"], commit1);
    let ran_at_2 = l1_2["checks"][0]["result"]["ran_at"]
        .as_str()
        .expect("L1.2 ran_at");
    DateTime::parse_from_rfc3339(ran_at_2).expect("valid L1.2 ran_at");

    let l2_1 = &snap["nodes"]["L2.1"];
    assert_eq!(l2_1["status"], "waiting");

    // Recorded results persist across daemon restart.
    assert!(instance.stop().success());
    instance.spawn();
    let mut client = instance.client();
    let persisted = client
        .call("GoalTreeGet", json!({ "project_id": project_id }))
        .expect("GoalTreeGet after restart");
    assert_eq!(persisted["nodes"]["L1.1"]["status"], "passing");
    assert_eq!(
        persisted["nodes"]["L1.1"]["checks"][0]["result"]["commit"],
        commit1
    );
    assert_eq!(
        persisted["nodes"]["L1.1"]["checks"][0]["result"]["ran_at"],
        ran_at_1
    );
    assert_eq!(persisted["nodes"]["L1.2"]["status"], "failing");
    assert_eq!(
        persisted["nodes"]["L1.2"]["checks"][0]["result"]["exit_code"],
        1
    );

    // Bounded execution: a check that exceeds timeout_seconds is killed and recorded as timed_out.
    write_executable(
        &repo.join("checks/fail.sh"),
        "#!/bin/sh\nsleep 20\nexit 0\n",
    );
    let mut tree = lantern_tree("Lantern", None);
    tree["goal"]["children"][0]["children"][1]["checks"][0]["timeout_seconds"] = json!(1);
    write_tree(&repo, &tree);
    let commit2 = commit_all(&repo, "slow check for timeout bound");

    let started = Instant::now();
    let bounded = client
        .call("GoalTreeRun", json!({ "project_id": project_id }))
        .expect("GoalTreeRun bounded timeout");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "bounded check must be killed promptly, took {:?}",
        started.elapsed()
    );
    assert_eq!(bounded["commit"], commit2);
    let timed = &bounded["snapshot"]["nodes"]["L1.2"]["checks"][0]["result"];
    assert_eq!(timed["passed"], false);
    assert_eq!(timed["timed_out"], true);
    assert_eq!(timed["commit"], commit2);

    assert!(instance.stop().success());
}

// A check can signal readiness only through its private scratch directory.
// A unique marker lets the test release just that check.
fn hold_check(repo: &Path, script: &str) -> String {
    let marker = Uuid::new_v4().to_string();
    write_executable(
        &repo.join("checks").join(script),
        &format!(
            "#!/bin/sh\nset -eu\ncd \"$TMPDIR\"\ntouch {marker}\nwhile test -e {marker}; do sleep 0.05; done\n"
        ),
    );
    marker
}

fn ready(marker: &str) -> PathBuf {
    wait_for("check to start", || {
        fs::read_dir(&rsi_common::goal_tree::POLICY.scratch_parent)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().as_encoded_bytes().starts_with(b"seed-goal-"))
            .map(|e| e.path().join(marker))
            .find(|path| path.is_file())
    })
}

fn start_run(instance: &Instance, id: Uuid) -> BufReader<UnixStream> {
    let mut stream = UnixStream::connect(&instance.socket).unwrap();
    let request = instance.operator_request("GoalTreeRun", json!({"project_id":id}));
    writeln!(stream, "{}", serde_json::to_string(&request).unwrap()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    BufReader::new(stream)
}

fn run_reply(mut stream: BufReader<UnixStream>) -> RpcResponse {
    let mut line = String::new();
    stream.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

#[test]
fn queued_project_gets_a_slot_between_checks() {
    let tmp = disk_scratch();
    let mut instance = Instance::start(&tmp.path().canonicalize().unwrap(), "slots");
    let mut client = instance.client();
    let mut runs = Vec::new();
    for name in ["One", "Two"] {
        let (repo, _) = make_lantern_repo(&instance.work.join(name), name, None);
        let first = hold_check(&repo, "pass.sh");
        let second = hold_check(&repo, "fail.sh");
        commit_all(&repo, "pause both checks");
        let Some(id) = register_project(&mut client, "slots", name, &repo) else {
            return;
        };
        let run = start_run(&instance, id);
        runs.push((run, ready(&first), second));
    }
    let (repo, _) = make_lantern_repo(&instance.work.join("Three"), "Three", None);
    let id = register_project(&mut client, "slots", "Three", &repo).unwrap();
    let mut third = start_run(&instance, id);
    // Both slots are occupied. Give the third request time to queue.
    third
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let err = third.fill_buf().unwrap_err();
    assert!(matches!(
        err.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    ));
    third
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    fs::remove_file(&runs[0].1).unwrap();
    // The third project's first check must run before One starts its second.
    let second = ready(&runs[0].2);
    fs::remove_file(second).unwrap();
    fs::remove_file(&runs[1].1).unwrap();
    fs::remove_file(ready(&runs[1].2)).unwrap();
    let third = run_reply(third).result.unwrap();
    let one = run_reply(runs.remove(0).0).result.unwrap();
    assert!(run_reply(runs.remove(0).0).error.is_none());
    let started = |run: &Value, leaf: &str| {
        DateTime::parse_from_rfc3339(
            run["snapshot"]["nodes"][leaf]["checks"][0]["result"]["ran_at"]
                .as_str()
                .unwrap(),
        )
        .unwrap()
    };
    assert!(
        started(&third, "L1.1") < started(&one, "L1.2"),
        "one run monopolized the slot"
    );
    assert!(instance.stop().success());
}

fn interrupted_run(stop: bool) {
    let tmp = disk_scratch();
    let mut instance = Instance::start(&tmp.path().canonicalize().unwrap(), "interrupted");
    let (repo, _) = make_lantern_repo(&instance.work, "Lantern", None);
    let second = hold_check(&repo, "fail.sh");
    commit_all(&repo, "hold second check after first passes");
    let Some(id) = register_project(&mut instance.client(), "interrupted", "Lantern", &repo) else {
        return;
    };
    let run = start_run(&instance, id);
    let marker = ready(&second);
    if stop {
        assert!(instance.stop().success());
        instance.spawn();
    } else {
        fs::write(repo.join("greeting"), "Changed").unwrap();
        commit_all(&repo, "move HEAD while checking");
        fs::remove_file(marker).unwrap();
        let err = run_reply(run)
            .error
            .expect("moved HEAD must refuse the run");
        assert!(err.message.contains("HEAD changed"), "{err:?}");
    }
    let snap = instance
        .client()
        .call("GoalTreeGet", json!({"project_id":id}))
        .unwrap();
    assert!(snap["last_run"].is_null());
    for leaf in ["L1.1", "L1.2"] {
        let check = &snap["nodes"][leaf]["checks"][0];
        assert!(
            check["result"].is_null(),
            "partial result for {leaf}: {check}"
        );
        assert_eq!(check["status"], "not_run");
    }
    assert!(instance.stop().success());
}

#[test]
fn moving_head_during_run_discards_even_completed_checks() {
    interrupted_run(false);
}

#[test]
fn stopping_daemon_during_run_discards_even_completed_checks() {
    interrupted_run(true);
}

/// Statement 3: Done is derived, never typed in; a leaf is done when its checks
/// pass at the current commit; a goal is done when its leaves are; a check that
/// passed and now fails makes the leaf not done again and emits an event.
#[test]
fn s3_done_is_derived_never_typed_in_and_regression_emits_event() {
    let tmp = disk_scratch();
    let base = tmp.path().canonicalize().expect("canonical scratch");
    let mut instance = Instance::start(&base, "s3");
    let mut client = instance.client();

    let (repo, _) = make_lantern_repo(&instance.work.join("lantern"), "Lantern", None);
    let Some(project_id) = register_project(
        &mut client,
        "s3_done_is_derived_never_typed_in_and_regression_emits_event",
        "Lantern",
        &repo,
    ) else {
        return;
    };

    // Typing `done` into the goal tree file MUST be refused by name with the node label.
    let mut typed_done = lantern_tree("Lantern", None);
    typed_done["goal"]["children"][0]["children"][0]["done"] = json!(true);
    write_tree(&repo, &typed_done);
    commit_all(&repo, "invalid typed_done");
    let err = client
        .call("GoalTreeGet", json!({ "project_id": project_id }))
        .expect_err("typed-in done must be refused");
    assert_eq!(err.code, INVALID_PARAMS);
    assert_eq!(refusal_code(&err), Some("goal_tree_invalid"));
    assert!(
        err.message.contains("L1.1"),
        "refusal should name L1.1: {}",
        err.message
    );

    // Restore valid tree and verify derived states before running.
    write_tree(&repo, &lantern_tree("Lantern", None));
    let commit1 = commit_all(&repo, "restore valid tree");
    let before = client
        .call("GoalTreeGet", json!({ "project_id": project_id }))
        .expect("GoalTreeGet before run");
    assert_eq!(before["commit"], commit1);
    assert_eq!(before["nodes"]["L1.1"]["status"], "not_run");
    assert_eq!(before["nodes"]["L1.1"]["done"], false);
    assert_eq!(before["nodes"]["L1.2"]["status"], "not_run");
    assert_eq!(before["nodes"]["L1.2"]["done"], false);
    assert_eq!(before["nodes"]["L2.1"]["status"], "waiting");
    assert_eq!(before["nodes"]["L2.1"]["done"], false);
    assert_eq!(before["nodes"]["G1"]["done"], false);
    assert_eq!(before["nodes"]["G0"]["done"], false);

    // Run at C1: L1.1 passes, L1.2 fails, L2.1 waits -> G1 and G0 are failing (not done).
    let run1 = client
        .call("GoalTreeRun", json!({ "project_id": project_id }))
        .expect("GoalTreeRun at C1");
    assert_eq!(run1["snapshot"]["nodes"]["L1.1"]["done"], true);
    assert_eq!(run1["snapshot"]["nodes"]["L1.2"]["done"], false);
    assert_eq!(run1["snapshot"]["nodes"]["G1"]["status"], "failing");
    assert_eq!(run1["snapshot"]["nodes"]["G1"]["done"], false);
    assert_eq!(run1["snapshot"]["nodes"]["G0"]["status"], "failing");
    assert_eq!(run1["snapshot"]["nodes"]["G0"]["done"], false);
    assert!(run1["regressed"].as_array().unwrap().is_empty());

    // Fix L1.2 and advance commit to C2: before running, C1 results do NOT count as done for C2.
    write_executable(
        &repo.join("checks/fail.sh"),
        "#!/bin/sh\necho \"fixed ok\"\nexit 0\n",
    );
    let commit2 = commit_all(&repo, "fix edge case check");
    let stale = client
        .call("GoalTreeGet", json!({ "project_id": project_id }))
        .expect("GoalTreeGet at C2 before run");
    assert_eq!(stale["commit"], commit2);
    assert_eq!(stale["nodes"]["L1.1"]["status"], "not_run");
    assert_eq!(stale["nodes"]["L1.1"]["done"], false);
    assert_eq!(stale["nodes"]["L1.1"]["checks"][0]["stale"], true);
    assert_eq!(stale["nodes"]["G1"]["done"], false);

    // Run at C2: G1 is now done, G0 is waiting on L2.1.
    let run2 = client
        .call("GoalTreeRun", json!({ "project_id": project_id }))
        .expect("GoalTreeRun at C2");
    assert_eq!(run2["snapshot"]["nodes"]["L1.1"]["done"], true);
    assert_eq!(run2["snapshot"]["nodes"]["L1.2"]["done"], true);
    assert_eq!(run2["snapshot"]["nodes"]["G1"]["status"], "passing");
    assert_eq!(run2["snapshot"]["nodes"]["G1"]["done"], true);
    assert_eq!(run2["snapshot"]["nodes"]["G0"]["status"], "waiting");
    assert_eq!(run2["snapshot"]["nodes"]["G0"]["done"], false);

    // Settle L2.1 -> G0 becomes passing (done).
    let settled = client
        .call(
            "GoalTreeAnswer",
            json!({
                "project_id": project_id,
                "leaf_id": "L2.1",
                "commit": commit2,
                "answer": "Looks clear."
            }),
        )
        .expect("GoalTreeAnswer L2.1");
    assert_eq!(settled["snapshot"]["nodes"]["L2.1"]["done"], true);
    assert_eq!(settled["snapshot"]["nodes"]["G2"]["done"], true);
    assert_eq!(settled["snapshot"]["nodes"]["G0"]["status"], "passing");
    assert_eq!(settled["snapshot"]["nodes"]["G0"]["done"], true);

    // Break L1.1 in commit C3 and watch live Subscribe for regression event.
    write_executable(
        &repo.join("checks/pass.sh"),
        "#!/bin/sh\necho \"regressed\" >&2\nexit 2\n",
    );
    let commit3 = commit_all(&repo, "regress core check");
    let mut events = subscribe(
        &instance,
        json!({ "event_types": ["goal_tree_leaf_regressed"] }),
    );

    let run3 = client
        .call("GoalTreeRun", json!({ "project_id": project_id }))
        .expect("GoalTreeRun at C3");
    assert_eq!(run3["snapshot"]["nodes"]["L1.1"]["status"], "failing");
    assert_eq!(run3["snapshot"]["nodes"]["L1.1"]["done"], false);
    assert_eq!(run3["snapshot"]["nodes"]["G1"]["status"], "failing");
    assert_eq!(run3["snapshot"]["nodes"]["G1"]["done"], false);
    assert_eq!(run3["snapshot"]["nodes"]["G0"]["status"], "failing");
    assert_eq!(run3["snapshot"]["nodes"]["G0"]["done"], false);

    // Regression is returned in GoalTreeRun, persisted in GoalTreeGet events, AND pushed on Subscribe.
    let regressed = run3["regressed"].as_array().expect("regressed array");
    assert_eq!(regressed.len(), 1);
    assert_eq!(regressed[0]["kind"], "leaf_regressed");
    assert_eq!(regressed[0]["leaf_id"], "L1.1");
    assert_eq!(regressed[0]["previous_status"], "passing");
    assert_eq!(regressed[0]["new_status"], "failing");
    assert_eq!(regressed[0]["previous_commit"], commit2);
    assert_eq!(regressed[0]["commit"], commit3);

    let bus_event = next_event(&mut events);
    assert_eq!(bus_event.event_type, "goal_tree_leaf_regressed");
    assert_eq!(bus_event.data["project_id"], json!(project_id));
    assert_eq!(bus_event.data["leaf_id"], "L1.1");
    assert_eq!(bus_event.data["previous_commit"], commit2);
    assert_eq!(bus_event.data["commit"], commit3);

    let after = client
        .call("GoalTreeGet", json!({ "project_id": project_id }))
        .expect("GoalTreeGet durable events");
    let stored_events = after["events"].as_array().expect("events array");
    assert!(
        stored_events.iter().any(|e| e["kind"] == "leaf_regressed"
            && e["leaf_id"] == "L1.1"
            && e["commit"] == commit3),
        "expected durable regression event in GoalTreeGet: {stored_events:?}"
    );

    assert!(instance.stop().success());
}

#[test]
fn answer_must_name_the_commit_the_operator_saw() {
    let tmp = disk_scratch();
    let mut instance = Instance::start(&tmp.path().canonicalize().unwrap(), "seen");
    let mut client = instance.client();
    let (repo, seen) = make_lantern_repo(&instance.work, "Lantern", None);
    let Some(id) = register_project(&mut client, "seen", "Lantern", &repo) else {
        return;
    };
    fs::write(repo.join("greeting"), "Changed").unwrap();
    let now = commit_all(&repo, "change the greeting");
    let mut params = json!({"project_id":id, "leaf_id":"L2.1", "answer":"Yes", "commit":seen});
    let err = client.call("GoalTreeAnswer", params.clone()).unwrap_err();
    assert!(
        err.message.contains(&seen) && err.message.contains(&now),
        "{err:?}"
    );
    params.as_object_mut().unwrap().remove("commit");
    assert!(client.call("GoalTreeAnswer", params).is_err());
    let snap = client
        .call("GoalTreeGet", json!({"project_id":id}))
        .unwrap();
    assert_eq!(snap["nodes"]["L2.1"]["status"], "waiting");
    assert!(instance.stop().success());
}

#[test]
fn newer_answers_keep_the_operators_words_and_time() {
    let tmp = disk_scratch();
    let mut instance = Instance::start(&tmp.path().canonicalize().unwrap(), "history");
    let mut client = instance.client();
    let (repo, first) = make_lantern_repo(&instance.work, "Lantern", None);
    let Some(id) = register_project(&mut client, "history", "Lantern", &repo) else {
        return;
    };
    let mut history = Vec::new();
    for (words, approved) in [("Good", true), ("Too short", false), ("Much better", true)] {
        if history.len() == 2 {
            fs::write(repo.join("greeting"), "Hello there").unwrap();
            commit_all(&repo, "revise greeting");
        }
        let response = client
            .call(
                "GoalTreeAnswer",
                json!({
                    "project_id":id, "leaf_id":"L2.1", "answer":words, "approved":approved,
                    "commit":git(&repo, &["rev-parse","HEAD"])
                }),
            )
            .unwrap();
        let check = &response["snapshot"]["nodes"]["L2.1"]["checks"][0];
        assert_eq!(check["answer"]["answer"], words);
        assert_eq!(check["done"], approved);
        history.push(response["answer"].clone());
    }
    assert_eq!(history[0]["commit"], first);
    assert_ne!(history[2]["commit"], first);
    assert!(instance.stop().success());
    let path = instance.home.join("goal-trees").join(format!("{id}.json"));
    let state: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(state["leaves"]["L2.1"]["human_answers"], json!(history));
}

/// Statement 4: A leaf whose check is a question to the user is settled only by
/// the operator's answer, through an operator-only call, and the answer is
/// recorded with his words and the time.
#[test]
fn s4_question_leaf_is_settled_only_by_operator_call_recording_words_and_time() {
    let tmp = disk_scratch();
    let base = tmp.path().canonicalize().expect("canonical scratch");

    #[cfg(target_os = "linux")]
    let (mut instance, view) = with_peer_cgroup(&base, "s4");
    #[cfg(not(target_os = "linux"))]
    let mut instance = Instance::start(&base, "s4");

    let mut client = instance.client();
    let (repo, commit) = make_lantern_repo(&instance.work.join("lantern"), "Lantern", None);
    let Some(project_id) = register_project(
        &mut client,
        "s4_question_leaf_is_settled_only_by_operator_call_recording_words_and_time",
        "Lantern",
        &repo,
    ) else {
        return;
    };

    let initial = client
        .call("GoalTreeGet", json!({ "project_id": project_id }))
        .expect("initial GoalTreeGet");
    assert_eq!(initial["nodes"]["L2.1"]["status"], "waiting");
    assert_eq!(initial["nodes"]["L2.1"]["done"], false);

    let answer_params = json!({
        "project_id": project_id,
        "commit":commit, "leaf_id": "L2.1",
        "answer": "Attempted unauthorized settlement"
    });

    // 1. Keyless call refused.
    let mut keyless = Client::keyless(&instance.socket);
    let err = keyless
        .call("GoalTreeAnswer", answer_params.clone())
        .expect_err("keyless GoalTreeAnswer must be refused");
    assert_eq!(err.code, INVALID_REQUEST);
    assert_eq!(refusal_code(&err), Some("operator_key_required"));

    for method in [
        "GoalTreeGet",
        "GoalTreeRender",
        "GoalTreeRun",
        "GoalTreeLinkIssue",
    ] {
        let err = keyless
            .call(method, json!({"project_id":project_id}))
            .unwrap_err();
        assert_eq!(
            refusal_code(&err),
            Some("operator_key_required"),
            "{method}"
        );
    }

    // 2. Invalid operator key refused.
    let mut bad_key = RpcRequest::new("GoalTreeAnswer", answer_params.clone());
    bad_key.operator_key = Some("00".repeat(32).into());
    let bad_resp = keyless.exchange(&bad_key);
    let bad_err = bad_resp.error.expect("invalid operator key must fail");
    assert_eq!(bad_err.code, INVALID_REQUEST);
    assert_eq!(refusal_code(&bad_err), Some("operator_key_invalid"));

    // 3. Tokened unrestricted call refused.
    let mut tokened = RpcRequest::new("GoalTreeAnswer", answer_params.clone());
    tokened.session_token = Some("worker-session-token".into());
    let tok_err = keyless
        .exchange(&tokened)
        .error
        .expect("tokened unrestricted GoalTreeAnswer must fail");
    assert_eq!(tok_err.code, INVALID_REQUEST);
    assert_eq!(refusal_code(&tok_err), Some("tokened_unrestricted_refused"));

    // 4. On Linux, worker-scoped operator key AND a live agent session with a real minted
    //    session token in its exact worker cgroup MUST both be refused.
    #[cfg(target_os = "linux")]
    {
        fs::write(&view, "0::/seed-workers.slice/worker.scope\n").expect("worker cgroup");
        // Open a fresh connection so `accept()` observes the worker peer cgroup.
        let mut worker_conn = Client::keyless(&instance.socket);
        let op_from_worker = worker_conn
            .exchange(&instance.operator_request("GoalTreeAnswer", answer_params.clone()));
        let w_err = op_from_worker
            .error
            .expect("operator key from worker cgroup must fail");
        assert_eq!(w_err.code, INVALID_REQUEST);
        assert_eq!(refusal_code(&w_err), Some("operator_key_from_agent_scope"));

        // Launch a real live agent session and prove its live token cannot call GoalTreeAnswer.
        fs::write(&view, "0::/\n").expect("unrestricted cgroup");
        instance.install_provider(AGENT_TOKEN_STUB);
        client
            .call(
                "UpdateDaemonConfig",
                json!({ "field": "worker_fs_isolation", "value": "off" }),
            )
            .expect("worker_fs_isolation off for live token capture");
        let launched = client
            .call(
                "LaunchSession",
                json!({
                    "query": "hold live agent",
                    "working_dir": instance.work,
                    "provider": SessionProvider::Claude,
                    "model": "fake-model",
                    "tags": ["s4"]
                }),
            )
            .expect("LaunchSession");
        let session_id = Uuid::parse_str(launched["session_id"].as_str().unwrap()).unwrap();
        wait_for("provider ready", || {
            instance.bin.join("ready-1.txt").exists().then_some(())
        });
        let live_token = fs::read_to_string(instance.bin.join("token-1.txt")).expect("live token");
        let inv_raw = fs::read_to_string(instance.bin.join("inv-1.txt")).expect("live inv");
        let inv_id = Uuid::parse_str(inv_raw.trim()).expect("inv uuid");
        let unit_prefix = format!("{}{inv_id}-", rsi_common::identity::WORKER_UNIT_PREFIX);
        let worker_unit = wait_for("minted worker unit", || {
            instance.stderr().lines().find_map(|line| {
                let start = line.find(&unit_prefix)?;
                let rest = &line[start..];
                let end = rest.find(".scope")? + ".scope".len();
                Some(rest[..end].to_string())
            })
        });

        fs::write(&view, format!("0::/seed-workers.slice/{worker_unit}\n"))
            .expect("exact worker unit cgroup");
        // Confirm the agent token really IS live and admitted.
        let catalog = exchange_with_token(
            &instance.socket,
            "AgentGetAuthorityCatalog",
            json!({}),
            Some(&live_token),
        );
        assert!(
            catalog.result.is_some(),
            "expected live agent token to be admitted: {:?}",
            catalog.error
        );

        // Now try GoalTreeAnswer with that live admitted agent token: MUST be refused.
        let agent_answer = exchange_with_token(
            &instance.socket,
            "GoalTreeAnswer",
            answer_params.clone(),
            Some(&live_token),
        );
        let agent_err = agent_answer
            .error
            .expect("live agent must be refused GoalTreeAnswer");
        assert_eq!(refusal_code(&agent_err), Some(REASON_WORKER_SCOPE_DENIED));

        // Release the held turn and restore unrestricted peer cgroup.
        fs::write(instance.bin.join("release-1"), "go").expect("release provider");
        fs::write(&view, "0::/\n").expect("restore unrestricted cgroup");
        wait_for("agent session finished", || {
            let mut c = instance.client();
            let s: rsi_common::types::Session =
                c.read("GetSession", json!({ "session_id": session_id }));
            (s.status == SessionStatus::Completed).then_some(())
        });
    }

    // L2.1 MUST still be waiting after every unauthorized attempt.
    let still_waiting = client
        .call("GoalTreeGet", json!({ "project_id": project_id }))
        .expect("GoalTreeGet after unauthorized attempts");
    assert_eq!(still_waiting["nodes"]["L2.1"]["status"], "waiting");
    assert_eq!(still_waiting["nodes"]["L2.1"]["done"], false);

    // Blank answer and answering a machine-only leaf are refused.
    let blank_err = client
        .call(
            "GoalTreeAnswer",
            json!({ "project_id": project_id, "commit":commit, "leaf_id": "L2.1", "answer": "   " }),
        )
        .expect_err("blank answer must be refused");
    assert_eq!(blank_err.code, INVALID_PARAMS);

    let wrong_leaf_err = client
        .call(
            "GoalTreeAnswer",
            json!({ "project_id": project_id, "commit":commit, "leaf_id": "L1.1", "answer": "Looks good" }),
        )
        .expect_err("machine-only leaf cannot be answered as human question");
    assert_eq!(
        refusal_code(&wrong_leaf_err),
        Some("goal_tree_question_not_found")
    );

    // Operator call settles L2.1 and records his exact words and timestamp.
    let before_ts = Utc::now();
    let operator_words = "Yes, the greeting is short, plain, and clear.";
    let answered = client
        .call(
            "GoalTreeAnswer",
            json!({
                "project_id": project_id,
                "commit":commit, "leaf_id": "L2.1",
                "answer": operator_words
            }),
        )
        .expect("operator GoalTreeAnswer");
    let after_ts = Utc::now();

    assert_eq!(answered["leaf_id"], "L2.1");
    assert_eq!(answered["answer"]["answer"], operator_words);
    assert_eq!(answered["answer"]["approved"], true);
    let answered_at = DateTime::parse_from_rfc3339(
        answered["answer"]["answered_at"]
            .as_str()
            .expect("answered_at"),
    )
    .expect("valid RFC3339 answered_at")
    .with_timezone(&Utc);
    assert!(answered_at >= before_ts - Duration::from_secs(2));
    assert!(answered_at <= after_ts + Duration::from_secs(2));
    assert_eq!(answered["snapshot"]["nodes"]["L2.1"]["status"], "passing");
    assert_eq!(answered["snapshot"]["nodes"]["L2.1"]["done"], true);

    // Persists across daemon restart.
    assert!(instance.stop().success());
    instance.spawn();
    let mut client = instance.client();
    let reloaded = client
        .call("GoalTreeGet", json!({ "project_id": project_id }))
        .expect("GoalTreeGet after restart");
    assert_eq!(reloaded["nodes"]["L2.1"]["status"], "passing");
    assert_eq!(
        reloaded["nodes"]["L2.1"]["checks"][0]["answer"]["answer"],
        operator_words
    );
    assert_eq!(
        reloaded["nodes"]["L2.1"]["checks"][0]["answer"]["answered_at"],
        answered["answer"]["answered_at"]
    );

    assert!(instance.stop().success());
}

/// Statement 5: Seed produces one self-contained page from the tree and latest
/// results showing each node as passing, failing, not run or waiting for him,
/// with the same zoom and labels as the existing page; opens from a file and
/// works on an iPad.
#[test]
fn s5_produces_self_contained_offline_ipad_page_with_statuses_zoom_and_labels() {
    let tmp = disk_scratch();
    let base = tmp.path().canonicalize().expect("canonical scratch");
    let mut instance = Instance::start(&base, "s5");
    let mut client = instance.client();

    let (repo, commit) = make_lantern_repo(&instance.work.join("lantern"), "Lantern", None);
    let Some(project_id) = register_project(
        &mut client,
        "s5_produces_self_contained_offline_ipad_page_with_statuses_zoom_and_labels",
        "Lantern",
        &repo,
    ) else {
        return;
    };

    // Before running checks: machine leaves show `not_run`, question leaf shows `waiting`.
    let pre_render = client
        .call("GoalTreeRender", json!({ "project_id": project_id }))
        .expect("GoalTreeRender pre-run");
    let pre_html = pre_render["html"].as_str().expect("pre_html");
    let pre_data: Value = serde_json::from_str(extract_script_block(
        pre_html,
        r#"<script type="application/json" id="tree-data">"#,
    ))
    .expect("parse pre-run tree-data JSON");
    assert_eq!(pre_data["nodes"]["L1.1"]["status"], "not_run");
    assert_eq!(pre_data["nodes"]["L1.2"]["status"], "not_run");
    assert_eq!(pre_data["nodes"]["L2.1"]["status"], "waiting");

    // Run checks: L1.1 passing, L1.2 failing, L2.1 waiting.
    client
        .call("GoalTreeRun", json!({ "project_id": project_id }))
        .expect("GoalTreeRun");
    let rendered = client
        .call("GoalTreeRender", json!({ "project_id": project_id }))
        .expect("GoalTreeRender post-run");
    let html = rendered["html"].as_str().expect("html");

    // Write to a standalone file and inspect all self-contained / offline / iPad / zoom invariants.
    let out_file = base.join("lantern-goal-tree.html");
    fs::write(&out_file, html).expect("write standalone HTML file");
    let saved = fs::read_to_string(&out_file).expect("read standalone HTML file");

    assert!(saved.starts_with("<!doctype html>"));
    assert!(
        saved.contains(r#"<meta name="viewport" content="width=device-width,initial-scale=1">"#)
    );
    assert!(saved.contains("min-height:44px"));
    assert!(saved.contains(r#"<script id="tree-lib">"#));
    assert!(saved.contains("Zoom in on "));
    assert!(saved.contains("crumbs"));
    assert!(saved.contains("waiting for you"));
    assert!(saved.contains("not run"));
    assert!(saved.contains("passing"));
    assert!(saved.contains("failing"));

    // Self-contained: no external scripts, stylesheets, or network calls.
    assert!(!saved.contains("<script src="));
    assert!(!saved.contains("<link rel=\"stylesheet\""));
    assert!(!saved.contains("fetch("));
    assert!(!saved.contains("XMLHttpRequest"));

    let embedded: Value = serde_json::from_str(extract_script_block(
        &saved,
        r#"<script type="application/json" id="tree-data">"#,
    ))
    .expect("parse post-run tree-data JSON");
    assert_eq!(embedded["tree"]["project"], "Lantern");
    assert_eq!(embedded["nodes"]["G0"]["status"], "failing");
    assert_eq!(embedded["nodes"]["G1"]["status"], "failing");
    assert_eq!(embedded["nodes"]["G2"]["status"], "waiting");
    assert_eq!(embedded["nodes"]["L1.1"]["status"], "passing");
    assert_eq!(embedded["nodes"]["L1.2"]["status"], "failing");
    assert_eq!(embedded["nodes"]["L2.1"]["status"], "waiting");

    // XSS / script-breakout safety: a `</script>` sequence in an operator answer must not break `#tree-data`.
    let hostile = "Looks fine </script><img src=x onerror=alert(1)>";
    client
        .call(
            "GoalTreeAnswer",
            json!({
                "project_id": project_id,
                "commit":commit, "leaf_id": "L2.1",
                "answer": hostile
            }),
        )
        .expect("GoalTreeAnswer with hostile angle brackets");
    let xss_render = client
        .call("GoalTreeRender", json!({ "project_id": project_id }))
        .expect("GoalTreeRender with escaped answer");
    let xss_html = xss_render["html"].as_str().expect("xss_html");
    let xss_data: Value = serde_json::from_str(extract_script_block(
        xss_html,
        r#"<script type="application/json" id="tree-data">"#,
    ))
    .expect("parse escaped tree-data JSON");
    assert_eq!(
        xss_data["nodes"]["L2.1"]["checks"][0]["answer"]["answer"],
        hostile
    );

    assert!(instance.stop().success());
}

/// Statement 6: A tree that is not well formed (a leaf with no check, a
/// decision that lists no data, duplicate labels, unknown decision refs, unsafe
/// check command) is refused by name, with the node's label.
#[test]
fn s6_malformed_tree_is_refused_by_name_with_node_label() {
    let tmp = disk_scratch();
    let base = tmp.path().canonicalize().expect("canonical scratch");
    let mut instance = Instance::start(&base, "s6");
    let mut client = instance.client();

    let (repo, _commit) = make_lantern_repo(&instance.work.join("lantern"), "Lantern", None);
    let Some(project_id) = register_project(
        &mut client,
        "s6_malformed_tree_is_refused_by_name_with_node_label",
        "Lantern",
        &repo,
    ) else {
        return;
    };

    // Case 1: Leaf `L1.1` with no checks.
    let mut no_checks = lantern_tree("Lantern", None);
    no_checks["goal"]["children"][0]["children"][0]["checks"] = json!([]);
    write_tree(&repo, &no_checks);
    commit_all(&repo, "invalid no_checks");
    let err = client
        .call("GoalTreeGet", json!({ "project_id": project_id }))
        .expect_err("leaf with no check must be refused");
    assert_eq!(err.code, INVALID_PARAMS);
    assert_eq!(refusal_code(&err), Some("goal_tree_invalid"));
    assert!(
        err.message.contains("L1.1"),
        "expected L1.1 in refusal: {}",
        err.message
    );

    // Case 2: Decision `D2` listing no data (`needs: []`).
    let mut no_needs = lantern_tree("Lantern", None);
    no_needs["decisions"][1]["needs"] = json!([]);
    write_tree(&repo, &no_needs);
    commit_all(&repo, "invalid no_needs");
    let err = client
        .call("GoalTreeRun", json!({ "project_id": project_id }))
        .expect_err("decision with no data needs must be refused");
    assert_eq!(err.code, INVALID_PARAMS);
    assert_eq!(refusal_code(&err), Some("goal_tree_invalid"));
    assert!(
        err.message.contains("D2"),
        "expected D2 in refusal: {}",
        err.message
    );

    // Case 3: Duplicate node label `L1.1`.
    let mut dup_label = lantern_tree("Lantern", None);
    dup_label["goal"]["children"][0]["children"][1]["id"] = json!("L1.1");
    write_tree(&repo, &dup_label);
    commit_all(&repo, "invalid dup_label");
    let err = client
        .call("GoalTreeGet", json!({ "project_id": project_id }))
        .expect_err("duplicate node label must be refused");
    assert_eq!(refusal_code(&err), Some("goal_tree_invalid"));
    assert!(
        err.message.contains("L1.1"),
        "expected L1.1 in duplicate refusal: {}",
        err.message
    );

    // Case 4: Machine check on `L1.2` with path traversal in program.
    let mut bad_prog = lantern_tree("Lantern", None);
    bad_prog["goal"]["children"][0]["children"][1]["checks"][0]["run"]["program"] =
        json!("../escape.sh");
    write_tree(&repo, &bad_prog);
    commit_all(&repo, "invalid bad_prog");
    let err = client
        .call("GoalTreeGet", json!({ "project_id": project_id }))
        .expect_err("path-traversing check program must be refused");
    assert_eq!(refusal_code(&err), Some("goal_tree_invalid"));
    assert!(
        err.message.contains("L1.2"),
        "expected L1.2 in bad program refusal: {}",
        err.message
    );

    // Case 5: Leaf `L2.1` depends on unlisted decision `D99`.
    let mut bad_dep = lantern_tree("Lantern", None);
    bad_dep["goal"]["children"][1]["children"][0]["depends"] = json!(["D99"]);
    write_tree(&repo, &bad_dep);
    commit_all(&repo, "invalid bad_dep");
    let err = client
        .call("GoalTreeGet", json!({ "project_id": project_id }))
        .expect_err("unknown decision dependency must be refused");
    assert_eq!(refusal_code(&err), Some("goal_tree_invalid"));
    assert!(
        err.message.contains("L2.1") && err.message.contains("D99"),
        "expected L2.1 and D99 in refusal: {}",
        err.message
    );

    assert!(instance.stop().success());
}

/// Statement 7: A leaf can carry the number of the Issue that works on it, and
/// an Issue the label of its leaf, so that later work can be started from a
/// failing leaf.
#[test]
fn s7_leaf_carries_issue_number_and_issue_carries_leaf_label() {
    let tmp = disk_scratch();
    let base = tmp.path().canonicalize().expect("canonical scratch");
    let mut instance = Instance::start(&base, "s7");
    let mut client = instance.client();

    let (repo, _commit) = make_lantern_repo(&instance.work.join("lantern"), "Lantern", None);
    let Some(project_id) = register_project(
        &mut client,
        "s7_leaf_carries_issue_number_and_issue_carries_leaf_label",
        "Lantern",
        &repo,
    ) else {
        return;
    };

    // Create an Issue in the project to work on the failing leaf `L1.2`.
    let created: OperatorIssueMutationResultV1 = client.read(
        "CreateIssueV2",
        serde_json::to_value(CreateIssueV2RequestV1 {
            project_id,
            title: "Fix L1.2 edge case check".into(),
            body: "Work on failing leaf L1.2.".into(),
            priority: Some(2),
            labels: Vec::new(),
            assignee: None,
            idempotency_key: "s7-create-l1-2".into(),
        })
        .unwrap(),
    );
    let issue_num = created.issue.display_number as u64;

    // Nonexistent leaf or non-leaf goal cannot be linked.
    let bad_leaf = client
        .call(
            "GoalTreeLinkIssue",
            json!({ "project_id": project_id, "leaf_id": "G1", "display_number": issue_num }),
        )
        .expect_err("non-leaf goal cannot be linked as leaf");
    assert_eq!(refusal_code(&bad_leaf), Some("goal_tree_leaf_not_found"));

    // Attach the leaf label `goal-leaf:L1.2` to Issue `#issue_num`.
    let linked = client
        .call(
            "GoalTreeLinkIssue",
            json!({
                "project_id": project_id,
                "leaf_id": "L1.2",
                "display_number": issue_num
            }),
        )
        .expect("GoalTreeLinkIssue");
    assert_eq!(linked["leaf_id"], "L1.2");
    assert_eq!(linked["label"], "goal-leaf:L1.2");
    assert_eq!(linked["issue"]["display_number"], issue_num);
    assert_eq!(linked["issue"]["goal_leaf"], "L1.2");

    // Issue carries the leaf's label in the store and is queryable by it.
    let fetched: IssueWorkspaceRowV1 = client.read(
        "GetIssueInProject",
        serde_json::to_value(GetIssueInProjectRequestV1 {
            project_id,
            issue_id: created.issue.id,
        })
        .unwrap(),
    );
    assert!(
        fetched.issue.labels.iter().any(|l| l == "goal-leaf:L1.2"),
        "expected goal-leaf:L1.2 in issue labels: {:?}",
        fetched.issue.labels
    );

    let page: IssueWorkspacePageV1 = client.read(
        "ListIssuesPage",
        serde_json::to_value(ListIssuesPageRequestV1 {
            project_id,
            statuses: Vec::new(),
            priorities: Vec::new(),
            readiness: IssueWorkspaceReadinessFilterV1::Any,
            assignee: None,
            unassigned: false,
            labels_all: vec!["goal-leaf:L1.2".into()],
            labels_any: Vec::new(),
            provenance: Vec::new(),
            query: None,
            archive: IssueArchiveFilterV1::Active,
            sort: IssueWorkspaceSortV1::DisplayNumberAsc,
            direction: PageDirectionV1::Forward,
            cursor: None,
            limit: 64,
            initiative_id: None,
        })
        .unwrap(),
    );
    assert_eq!(page.rows.len(), 1);
    assert_eq!(
        page.rows[0].issue.display_number,
        created.issue.display_number
    );

    client
        .call(
            "GoalTreeLinkIssue",
            json!({
                "project_id":project_id, "leaf_id":"L1.1", "display_number":issue_num
            }),
        )
        .unwrap();
    let links = client
        .call("GoalTreeGet", json!({"project_id":project_id}))
        .unwrap();
    for id in ["L1.1", "L1.2"] {
        assert_eq!(
            links["nodes"][id]["linked_issues"][0]["display_number"],
            issue_num
        );
    }

    // Update `.seed/goal-tree.json` so leaf `L1.2` carries `"issue": issue_num`.
    write_tree(&repo, &lantern_tree("Lantern", Some(issue_num)));
    commit_all(&repo, "link L1.2 to issue");

    let snap = client
        .call("GoalTreeGet", json!({ "project_id": project_id }))
        .expect("GoalTreeGet with linked issue");
    assert_eq!(snap["nodes"]["L1.2"]["issue"], issue_num);
    let linked_issues = snap["nodes"]["L1.2"]["linked_issues"]
        .as_array()
        .expect("linked_issues array");
    assert_eq!(linked_issues.len(), 1);
    assert_eq!(linked_issues[0]["display_number"], issue_num);
    assert_eq!(linked_issues[0]["goal_leaf"], "L1.2");

    // Rendered HTML also carries the Issue link for L1.2.
    let rendered = client
        .call("GoalTreeRender", json!({ "project_id": project_id }))
        .expect("GoalTreeRender with linked issue");
    let html = rendered["html"].as_str().expect("html");
    let embedded: Value = serde_json::from_str(extract_script_block(
        html,
        r#"<script type="application/json" id="tree-data">"#,
    ))
    .expect("parse embedded tree-data");
    assert_eq!(embedded["nodes"]["L1.2"]["issue"], issue_num);

    // Invalid issue number (0) or issue on a non-leaf goal is refused with the node's label.
    let mut zero_issue = lantern_tree("Lantern", Some(0));
    write_tree(&repo, &zero_issue);
    commit_all(&repo, "invalid zero_issue");
    let err = client
        .call("GoalTreeGet", json!({ "project_id": project_id }))
        .expect_err("issue: 0 must be refused");
    assert_eq!(refusal_code(&err), Some("goal_tree_invalid"));
    assert!(err.message.contains("L1.2"), "{}", err.message);

    zero_issue = lantern_tree("Lantern", Some(issue_num));
    zero_issue["goal"]["children"][0]["issue"] = json!(issue_num);
    write_tree(&repo, &zero_issue);
    commit_all(&repo, "invalid zero_issue");
    let err = client
        .call("GoalTreeGet", json!({ "project_id": project_id }))
        .expect_err("issue on non-leaf goal G1 must be refused");
    assert_eq!(refusal_code(&err), Some("goal_tree_invalid"));
    assert!(err.message.contains("G1"), "{}", err.message);

    assert!(instance.stop().success());
}

#[test]
fn reads_are_side_effect_free_and_runs_use_only_the_committed_tree_and_files() {
    let tmp = disk_scratch();
    let mut instance = Instance::start(&tmp.path().canonicalize().unwrap(), "source");
    let mut client = instance.client();
    let (repo, head) = make_lantern_repo(&instance.work, "Lantern", None);
    let Some(id) = register_project(&mut client, "committed_source", "Lantern", &repo) else {
        return;
    };
    let params = json!({"project_id":id});
    write_tree(&repo, &lantern_tree("Dirty", None));
    write_executable(&repo.join("checks/fail.sh"), "#!/bin/sh\nexit 0\n");
    let before = client.call("GoalTreeGet", params.clone()).unwrap();
    let rendered = client.call("GoalTreeRender", params.clone()).unwrap();
    assert_eq!(rendered["snapshot"], before);
    assert!(!instance.home.join("goal-trees").exists());
    assert_eq!(before["tree"]["project"], "Lantern");
    let run = client.call("GoalTreeRun", params).unwrap();
    assert_eq!(run["commit"], head);
    assert_eq!(run["snapshot"]["nodes"]["L1.2"]["status"], "failing");
    assert!(instance.stop().success());
}

#[test]
fn goal_jobs_are_refused_when_worker_isolation_is_off() {
    let tmp = disk_scratch();
    let mut instance = Instance::start(&tmp.path().canonicalize().unwrap(), "off");
    let mut client = instance.client();
    let (repo, _) = make_lantern_repo(&instance.work, "Lantern", None);
    let Some(id) = register_project(&mut client, "off", "Lantern", &repo) else {
        return;
    };
    client
        .call(
            "UpdateDaemonConfig",
            json!({"field":"worker_fs_isolation","value":"off"}),
        )
        .unwrap();
    let err = client
        .call("GoalTreeRun", json!({"project_id":id}))
        .err()
        .expect("a project check must never launch without enforcement");
    assert!(err.message.contains("enforce"), "{err:?}");
    assert!(!instance.home.join("goal-trees").exists());
    assert!(instance.stop().success());
}

#[test]
fn goal_jobs_cannot_modify_the_checkout_or_each_others_inputs() {
    let tmp = disk_scratch();
    let mut instance = Instance::start(&tmp.path().canonicalize().unwrap(), "readonly");
    let mut client = instance.client();
    let (repo, _) = make_lantern_repo(&instance.work, "Lantern", None);
    write_executable(
        &repo.join("checks/pass.sh"),
        "#!/bin/sh\nif echo changed >checks/fail.sh; then exit 1; fi\necho scratch >\"$TMPDIR/output\"\n",
    );
    commit_all(&repo, "check read-only input");
    let Some(id) = register_project(&mut client, "readonly", "Lantern", &repo) else {
        return;
    };
    let run = client
        .call("GoalTreeRun", json!({"project_id":id}))
        .unwrap();
    let check = &run["snapshot"]["nodes"]["L1.1"]["checks"][0]["result"];
    assert_eq!(check["passed"], true, "{check}");
    assert_eq!(
        run["snapshot"]["nodes"]["L1.2"]["checks"][0]["result"]["exit_code"],
        1
    );
    assert!(git(&repo, &["status", "--porcelain"]).is_empty());
    assert!(instance.stop().success());
}

#[test]
fn a_check_regression_is_visible_even_while_another_check_waits() {
    let tmp = disk_scratch();
    let mut instance = Instance::start(&tmp.path().canonicalize().unwrap(), "mixed");
    let mut client = instance.client();
    let (repo, _) = make_lantern_repo(&instance.work, "Lantern", None);
    let mut tree = lantern_tree("Lantern", None);
    tree["goal"]["children"][0]["children"][0]["checks"]
        .as_array_mut()
        .unwrap()
        .push(json!({"kind":"human","question":"Ready?"}));
    write_tree(&repo, &tree);
    commit_all(&repo, "require sign-off too");
    let Some(id) = register_project(&mut client, "mixed", "Lantern", &repo) else {
        return;
    };
    let params = json!({"project_id":id});
    let first = client.call("GoalTreeRun", params.clone()).unwrap();
    assert_eq!(first["snapshot"]["nodes"]["L1.1"]["status"], "waiting");
    write_executable(&repo.join("checks/pass.sh"), "#!/bin/sh\nexit 1\n");
    commit_all(&repo, "break the previously passing machine check");
    let next = client.call("GoalTreeRun", params.clone()).unwrap();
    assert_eq!(
        next["regressed"][0]["failed_checks"],
        json!(["core_logic_passes"])
    );
    assert_eq!(next["regressed"][0]["previous_status"], "waiting");
    assert_eq!(
        client.call("GoalTreeRun", params).unwrap()["regressed"],
        json!([])
    );
    assert!(instance.stop().success());
}

#[test]
fn a_symlink_is_not_a_committed_check_executable() {
    let tmp = disk_scratch();
    let mut instance = Instance::start(&tmp.path().canonicalize().unwrap(), "symlink");
    let mut client = instance.client();
    let (repo, _) = make_lantern_repo(&instance.work, "Lantern", None);
    fs::remove_file(repo.join("checks/fail.sh")).unwrap();
    std::os::unix::fs::symlink("pass.sh", repo.join("checks/fail.sh")).unwrap();
    commit_all(&repo, "link instead of executable");
    let Some(id) = register_project(&mut client, "symlink", "Lantern", &repo) else {
        return;
    };
    let err = client
        .call("GoalTreeRun", json!({"project_id":id}))
        .err()
        .expect("a symlink must not be launched");
    assert!(err.message.contains("L1.2"), "{err:?}");
    assert!(instance.stop().success());
}
