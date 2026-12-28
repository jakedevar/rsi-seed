//! #9707: Operator-only project goal tree RPC handlers:
//! `GoalTreeGet`, `GoalTreeRun`, `GoalTreeAnswer`, `GoalTreeRender`, `GoalTreeLinkIssue`.
//!
//! Stores per-project check results, operator answers, and regression events
//! atomically under `<SEED_HOME>/goal-trees/<project_id>.json` (mode `0600`,
//! zero SQLite schema migration). Every method is strictly operator-only
//! (`Access::Operator`).

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;

use chrono::Utc;
use rsi_common::goal_tree::{
    ERR_GOAL_TREE_INVALID, ERR_GOAL_TREE_ISSUE_NOT_FOUND, ERR_GOAL_TREE_LEAF_NOT_FOUND,
    ERR_GOAL_TREE_QUESTION_NOT_FOUND, GoalCheck, GoalNode, GoalStatus, GoalTreeAnswerParams,
    GoalTreeAnswerResult, GoalTreeEvent, GoalTreeLinkIssueParams, GoalTreeLinkIssueResult,
    GoalTreeProjectParams, GoalTreeRenderResult, GoalTreeRunResult, GoalTreeSnapshot,
    GoalTreeStoredState, HumanCheckAnswer, LinkedIssueSummary, POLICY, StoredLeafState,
    StoredRunMeta, derive_leaf_checks, derive_snapshot, goal_leaf_label, issue_goal_leaf,
};
use rsi_common::goal_tree_html::render_goal_tree_html;
use rsi_common::issue_workspace::{IssueContentPatchV2, NullablePatchV1, UpdateIssueRequestV1};
use rsi_common::rpc::{INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND, RpcRequest};
use rsi_common::types::Project;
use rsid_core::error::{DaemonError, Result};
use rsid_store::bus::DaemonEvent;

use rusqlite::params;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::authority::Access;
use crate::daemon::Daemon;
mod jobs;

/// All operator-only goal tree RPCs routed via `server::respond`.
pub const METHODS: &[&str] = &[
    "GoalTreeGet",
    "GoalTreeRun",
    "GoalTreeAnswer",
    "GoalTreeRender",
    "GoalTreeLinkIssue",
];

fn refusal(code: &'static str, detail: impl Into<String>) -> DaemonError {
    let detail = detail.into();
    DaemonError::StructuredRpc {
        rpc_code: INVALID_PARAMS,
        message: format!("{code}: {detail}"),
        data: json!({ "code": code, "detail": detail }),
    }
}

fn invalid_tree_refusal(problems: Vec<String>) -> DaemonError {
    let detail = problems.join("; ");
    DaemonError::StructuredRpc {
        rpc_code: INVALID_PARAMS,
        message: format!("{ERR_GOAL_TREE_INVALID}: {detail}"),
        data: json!({
            "code": ERR_GOAL_TREE_INVALID,
            "detail": detail,
            "problems": problems,
        }),
    }
}

fn decode_params<T: DeserializeOwned>(value: &Value) -> Result<T> {
    if !value.is_object() {
        return Err(DaemonError::InvalidParam(
            "expected a parameter object".into(),
        ));
    }
    serde_json::from_value(value.clone())
        .map_err(|err| DaemonError::InvalidParam(format!("Invalid params: {err}")))
}

fn project_lock(daemon: &Daemon, project_id: Uuid) -> Arc<tokio::sync::Mutex<()>> {
    let mut map = daemon
        .goal_tree_locks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(existing) = map.get(&project_id).and_then(std::sync::Weak::upgrade) {
        return existing;
    }
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    map.insert(project_id, Arc::downgrade(&lock));
    map.retain(|_, weak| weak.strong_count() > 0);
    lock
}

fn state_dir(daemon: &Daemon) -> PathBuf {
    daemon.home.join(&POLICY.state_dir)
}

fn state_path(daemon: &Daemon, project_id: Uuid) -> PathBuf {
    state_dir(daemon).join(format!("{project_id}.json"))
}

fn load_stored_state(daemon: &Daemon, project_id: Uuid) -> Result<GoalTreeStoredState> {
    let path = state_path(daemon, project_id);
    match fs::read_to_string(&path) {
        Ok(raw) => {
            let state: GoalTreeStoredState = serde_json::from_str(&raw).map_err(|err| {
                DaemonError::Store(format!(
                    "corrupt goal tree state at {}: {err}",
                    path.display()
                ))
            })?;
            if state.project_id != project_id
                || state.version != rsi_common::goal_tree::GOAL_TREE_VERSION
            {
                return Err(DaemonError::Store(
                    "wrong goal state project or version".into(),
                ));
            }
            Ok(state)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            Ok(GoalTreeStoredState::empty(project_id))
        }
        Err(err) => Err(DaemonError::Store(format!(
            "cannot read goal tree state at {}: {err}",
            path.display()
        ))),
    }
}

fn save_stored_state(daemon: &Daemon, state: &GoalTreeStoredState) -> Result<()> {
    let dir = state_dir(daemon);
    fs::create_dir_all(&dir)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    let payload = serde_json::to_vec_pretty(state)?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".goal-tree-")
        .tempfile_in(&dir)?;
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    tmp.write_all(&payload)?;
    tmp.as_file().sync_all()?;
    tmp.persist(state_path(daemon, state.project_id))
        .map_err(|err| DaemonError::Store(format!("persist goal tree state: {}", err.error)))?;
    Ok(())
}

async fn resolve_project(daemon: &Daemon, project_id: Uuid) -> Result<(Project, PathBuf)> {
    let project = daemon
        .read(move |store| store.get_project(project_id))
        .await?
        .ok_or_else(|| DaemonError::InvalidParam(format!("project not found: {project_id}")))?;
    let Some(path) = project.path.clone() else {
        return Err(DaemonError::InvalidParam(format!(
            "project {} has no repository path",
            project.name
        )));
    };
    let canon = fs::canonicalize(&path).map_err(|err| {
        DaemonError::InvalidParam(format!(
            "project repository {} is unreadable: {err}",
            path.display()
        ))
    })?;
    Ok((project, canon))
}

async fn load_project_issues(daemon: &Daemon, project_id: Uuid) -> Result<Vec<LinkedIssueSummary>> {
    daemon
        .read(move |store| {
            let mut stmt = store.conn.prepare(
                "SELECT id, display_number, title, status, labels \
                 FROM issues \
                 WHERE project_id = ?1 AND archived_at IS NULL \
                 ORDER BY display_number ASC",
            )?;
            let mut rows = stmt.query(params![project_id.to_string()])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                let id_raw: String = row.get(0)?;
                let Ok(id) = Uuid::parse_str(&id_raw) else {
                    continue;
                };
                let display_number_i64: i64 = row.get(1)?;
                let Ok(display_number) = u64::try_from(display_number_i64) else {
                    continue;
                };
                let title: String = row.get(2)?;
                let status: String = row.get(3)?;
                let labels_raw: String = row.get(4)?;
                let labels: Vec<String> = serde_json::from_str(&labels_raw)?;
                let goal_leaf = issue_goal_leaf(&labels).map(str::to_string);
                out.push(LinkedIssueSummary {
                    id,
                    display_number,
                    title,
                    status,
                    goal_leaf,
                    labels,
                });
            }
            Ok(out)
        })
        .await
}

fn publish_regression_events(daemon: &Daemon, events: &[GoalTreeEvent]) {
    for ev in events {
        daemon.bus.publish(DaemonEvent::GoalTreeLeafRegressed {
            event_id: ev.id,
            project_id: ev.project_id,
            leaf_id: ev.leaf_id.clone(),
            leaf_intent: ev.leaf_intent.clone(),
            previous_commit: ev.previous_commit.clone(),
            commit: ev.commit.clone(),
            failed_checks: ev.failed_checks.clone(),
            issue: ev.issue,
            occurred_at: ev.occurred_at,
        });
    }
}

async fn build_snapshot(daemon: &Daemon, project_id: Uuid) -> Result<GoalTreeSnapshot> {
    let (project, project_dir) = resolve_project(daemon, project_id).await?;
    let (commit, tree) = jobs::read_tree(daemon, &project_dir).await?;
    let stored = load_stored_state(daemon, project_id)?;
    let issues = load_project_issues(daemon, project_id).await?;
    Ok(derive_snapshot(
        project_id,
        project.name,
        tree,
        &stored,
        commit,
        &issues,
    ))
}

async fn handle_get(daemon: &Daemon, params: GoalTreeProjectParams) -> Result<Value> {
    let snapshot = build_snapshot(daemon, params.project_id).await?;
    Ok(serde_json::to_value(snapshot)?)
}

async fn handle_render(daemon: &Daemon, params: GoalTreeProjectParams) -> Result<Value> {
    let snapshot = build_snapshot(daemon, params.project_id).await?;
    let html = render_goal_tree_html(&snapshot);
    Ok(serde_json::to_value(GoalTreeRenderResult {
        html,
        snapshot,
    })?)
}

fn regression(
    project_id: Uuid,
    leaf: &GoalNode,
    entry: &StoredLeafState,
    old: String,
    commit: &str,
    failed_checks: Vec<String>,
) -> GoalTreeEvent {
    GoalTreeEvent {
        id: Uuid::new_v4(),
        kind: "leaf_regressed".into(),
        project_id,
        leaf_id: leaf.id.clone(),
        leaf_intent: leaf.intent.clone(),
        previous_status: derive_leaf_checks(leaf, Some(entry), &old).0,
        new_status: GoalStatus::Failing,
        previous_commit: Some(old),
        commit: commit.into(),
        failed_checks,
        issue: leaf.issue,
        occurred_at: Utc::now(),
    }
}

async fn handle_run(daemon: &Arc<Daemon>, params: GoalTreeProjectParams) -> Result<Value> {
    let lock = project_lock(daemon, params.project_id);
    let _guard = lock.lock().await;

    let (project, project_dir) = resolve_project(daemon, params.project_id).await?;
    let (commit, tree) = jobs::read_tree(daemon, &project_dir).await?;
    let mut stored = load_stored_state(daemon, params.project_id)?;

    let run_id = Uuid::new_v4();
    let started_at = Utc::now();
    let mut regressed = Vec::new();

    let mut source = None;
    for leaf in tree.leaves() {
        let entry = stored.leaves.entry(leaf.id.clone()).or_default();
        let mut results = Vec::new();
        let mut failed = Vec::new();
        let mut previous = None;
        for check in &leaf.checks {
            if let GoalCheck::Machine(machine) = check {
                let _permit = daemon.jobs.goal_permit(&daemon.shutdown).await?;
                if source.is_none() {
                    source = Some(jobs::snapshot(daemon, &project_dir, &commit, &tree).await?);
                }
                let root = source.as_ref().expect("snapshot prepared");
                let result = jobs::run(daemon, root.path(), &commit, machine).await?;
                if !result.passed
                    && let Some(old) = entry.machine_checks.get(&machine.name)
                    && old.passed
                {
                    previous = Some(old.commit.clone());
                    failed.push(machine.name.clone());
                }
                results.push(result);
            }
        }
        if let Some(old) = previous {
            regressed.push(regression(
                params.project_id,
                leaf,
                entry,
                old,
                &commit,
                failed,
            ));
        }
        entry.machine_checks = results.into_iter().map(|r| (r.name.clone(), r)).collect();
    }
    if jobs::head(daemon, &project_dir).await? != commit {
        return Err(DaemonError::InvalidParam(
            "project HEAD changed during goal run, run again".into(),
        ));
    }
    for ev in &regressed {
        stored.push_event(ev.clone());
    }
    let finished_at = Utc::now();
    stored.last_run = Some(StoredRunMeta {
        run_id,
        commit: commit.clone(),
        started_at,
        finished_at,
    });
    save_stored_state(daemon, &stored)?;
    publish_regression_events(daemon, &regressed);

    let issues = load_project_issues(daemon, params.project_id).await?;
    let snapshot = derive_snapshot(
        params.project_id,
        project.name,
        tree,
        &stored,
        commit.clone(),
        &issues,
    );
    Ok(serde_json::to_value(GoalTreeRunResult {
        run_id,
        commit,
        started_at,
        finished_at,
        regressed,
        snapshot,
    })?)
}

async fn handle_answer(daemon: &Daemon, params: GoalTreeAnswerParams) -> Result<Value> {
    if params.answer.trim().is_empty() {
        return Err(DaemonError::InvalidParam(
            "operator answer must not be blank".into(),
        ));
    }
    if params.answer.len() > POLICY.answer_bytes {
        return Err(DaemonError::InvalidParam(format!(
            "operator answer exceeds maximum length of {} bytes",
            POLICY.answer_bytes
        )));
    }

    let lock = project_lock(daemon, params.project_id);
    let _guard = lock.lock().await;

    let (project, project_dir) = resolve_project(daemon, params.project_id).await?;
    if !jobs::object_id(&params.commit) {
        return Err(DaemonError::InvalidParam(
            "expected the full displayed commit ID".into(),
        ));
    }
    let commit = jobs::head(daemon, &project_dir).await?;
    if commit != params.commit {
        return Err(DaemonError::InvalidParam(format!(
            "answer is for {}, project HEAD is {commit}. Review the new commit before answering",
            params.commit
        )));
    }
    let tree = jobs::read_tree_at(daemon, &project_dir, &commit).await?;
    let Some(leaf) = tree.find_leaf(&params.leaf_id) else {
        return Err(refusal(
            ERR_GOAL_TREE_LEAF_NOT_FOUND,
            format!(
                "`{}` is not a leaf in `{}`",
                params.leaf_id, POLICY.tree_path
            ),
        ));
    };

    let human_questions: Vec<&str> = leaf
        .checks
        .iter()
        .filter_map(|c| match c {
            GoalCheck::Human(h) => Some(h.question.as_str()),
            GoalCheck::Machine(_) => None,
        })
        .collect();
    if human_questions.is_empty() {
        return Err(refusal(
            ERR_GOAL_TREE_QUESTION_NOT_FOUND,
            format!("leaf `{}` has no human question check", leaf.id),
        ));
    }
    let matched_question = match &params.question {
        Some(wanted) => human_questions
            .iter()
            .copied()
            .find(|q| *q == wanted.as_str())
            .ok_or_else(|| {
                refusal(
                    ERR_GOAL_TREE_QUESTION_NOT_FOUND,
                    format!("leaf `{}` has no question matching `{wanted}`", leaf.id),
                )
            })?,
        None if human_questions.len() == 1 => human_questions[0],
        None => {
            return Err(refusal(
                ERR_GOAL_TREE_QUESTION_NOT_FOUND,
                format!(
                    "leaf `{}` has {} human questions; specify `question`",
                    leaf.id,
                    human_questions.len()
                ),
            ));
        }
    };

    let mut stored = load_stored_state(daemon, params.project_id)?;

    let recorded = HumanCheckAnswer {
        question: matched_question.to_string(),
        approved: params.approved,
        answer: params.answer,
        answered_at: Utc::now(),
        commit: commit.clone(),
    };

    let entry = stored.leaves.entry(leaf.id.clone()).or_default();
    let mut regressed = Vec::new();
    if !recorded.approved
        && let Some(old) = entry
            .human_answers
            .iter()
            .rev()
            .find(|a| a.question == matched_question)
        && old.approved
    {
        regressed.push(regression(
            params.project_id,
            leaf,
            entry,
            old.commit.clone(),
            &commit,
            vec![matched_question.to_string()],
        ));
    }
    entry.human_answers.push(recorded.clone());
    for ev in &regressed {
        stored.push_event(ev.clone());
    }

    save_stored_state(daemon, &stored)?;
    publish_regression_events(daemon, &regressed);

    let issues = load_project_issues(daemon, params.project_id).await?;
    let snapshot = derive_snapshot(
        params.project_id,
        project.name,
        tree,
        &stored,
        commit,
        &issues,
    );
    Ok(serde_json::to_value(GoalTreeAnswerResult {
        leaf_id: params.leaf_id,
        answer: recorded,
        regressed,
        snapshot,
    })?)
}

async fn handle_link_issue(daemon: &Daemon, params: GoalTreeLinkIssueParams) -> Result<Value> {
    if params.display_number == 0 {
        return Err(DaemonError::InvalidParam(
            "display_number must be at least 1".into(),
        ));
    }
    let (_, project_dir) = resolve_project(daemon, params.project_id).await?;
    let (_, tree) = jobs::read_tree(daemon, &project_dir).await?;
    let Some(leaf) = tree.find_leaf(&params.leaf_id) else {
        return Err(refusal(
            ERR_GOAL_TREE_LEAF_NOT_FOUND,
            format!(
                "`{}` is not a leaf in `{}`",
                params.leaf_id, POLICY.tree_path
            ),
        ));
    };

    let label = goal_leaf_label(&leaf.id);
    let project_id = params.project_id;
    let display_number = i64::try_from(params.display_number)
        .map_err(|_| DaemonError::InvalidParam("display_number out of range".into()))?;
    let label_for_write = label.clone();
    let leaf_id = leaf.id.clone();
    let updated = daemon
        .write(move |store| {
            let mut issue = store
                .get_issue_by_display_number(project_id, display_number)?
                .filter(|issue| issue.archived_at.is_none())
                .ok_or_else(|| {
                    refusal(
                        ERR_GOAL_TREE_ISSUE_NOT_FOUND,
                        format!("Issue #{display_number} not found in project {project_id}"),
                    )
                })?;
            if !issue.labels.contains(&label_for_write) {
                issue.labels.push(label_for_write);
                issue = store
                    .update_issue_workspace(&UpdateIssueRequestV1 {
                        project_id,
                        issue_id: issue.id,
                        expected_row_version: issue.row_version,
                        idempotency_key: format!("goal-leaf-link-{}", Uuid::new_v4()),
                        patch: IssueContentPatchV2 {
                            title: None,
                            body: None,
                            labels: Some(issue.labels),
                            priority: NullablePatchV1::Unchanged,
                            assignee: NullablePatchV1::Unchanged,
                        },
                    })?
                    .issue;
            }
            Ok(LinkedIssueSummary {
                id: issue.id,
                display_number: params.display_number,
                title: issue.title,
                status: format!("{:?}", issue.status),
                goal_leaf: Some(leaf_id),
                labels: issue.labels,
            })
        })
        .await?;

    Ok(serde_json::to_value(GoalTreeLinkIssueResult {
        leaf_id: params.leaf_id,
        label,
        issue: updated,
    })?)
}

/// Dispatch one operator-only goal tree RPC.
pub async fn handle(daemon: &Arc<Daemon>, request: &RpcRequest, access: Access) -> Result<Value> {
    if access != Access::Operator {
        return Err(DaemonError::StructuredRpc {
            rpc_code: INVALID_REQUEST,
            message: "operator_key_required: goal tree methods require operator authority".into(),
            data: json!({ "code": "operator_key_required" }),
        });
    }
    match request.method.as_str() {
        "GoalTreeGet" => handle_get(daemon, decode_params(&request.params)?).await,
        "GoalTreeRun" => handle_run(daemon, decode_params(&request.params)?).await,
        "GoalTreeAnswer" => handle_answer(daemon, decode_params(&request.params)?).await,
        "GoalTreeRender" => handle_render(daemon, decode_params(&request.params)?).await,
        "GoalTreeLinkIssue" => handle_link_issue(daemon, decode_params(&request.params)?).await,
        _ => Err(DaemonError::StructuredRpc {
            rpc_code: METHOD_NOT_FOUND,
            message: format!("Method not found: {}", request.method),
            data: Value::Null,
        }),
    }
}
