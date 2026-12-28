//! #9693: Operator-only project goal tree RPC handlers:
//! `GoalTreeGet`, `GoalTreeRun`, `GoalTreeAnswer`, `GoalTreeRender`, `GoalTreeLinkIssue`.
//!
//! Stores per-project check results, operator answers, and regression events
//! atomically under `<SEED_HOME>/goal-trees/<project_id>.json` (mode `0600`,
//! zero SQLite schema migration). Every method is strictly operator-only
//! (`Access::Operator`).

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::Utc;
use rsi_common::goal_tree::{
    ERR_GOAL_TREE_INVALID, ERR_GOAL_TREE_ISSUE_NOT_FOUND, ERR_GOAL_TREE_LEAF_NOT_FOUND,
    ERR_GOAL_TREE_NOT_FOUND, ERR_GOAL_TREE_QUESTION_NOT_FOUND, GOAL_ANSWER_MAX_BYTES,
    GOAL_TREE_MAX_BYTES, GOAL_TREE_REL_PATH, GoalCheck, GoalStatus, GoalTree, GoalTreeAnswerParams,
    GoalTreeAnswerResult, GoalTreeEvent, GoalTreeLinkIssueParams, GoalTreeLinkIssueResult,
    GoalTreeProjectParams, GoalTreeRenderResult, GoalTreeRunResult, GoalTreeSnapshot,
    GoalTreeStoredState, HumanCheckAnswer, LinkedIssueSummary, MachineCheckResult, StoredRunMeta,
    derive_leaf_checks, derive_snapshot, goal_leaf_label, issue_goal_leaf,
    parse_and_validate_goal_tree,
};
use rsi_common::goal_tree_html::render_goal_tree_html;
use rsi_common::issue_workspace::{IssueContentPatchV2, NullablePatchV1, UpdateIssueRequestV1};
use rsi_common::rpc::{INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND, RpcRequest};
use rsi_common::types::Project;
use rsid_core::error::{DaemonError, Result};
use rsid_store::bus::DaemonEvent;
use rsid_store::sandbox::git_worktree;
use rusqlite::{OptionalExtension, params};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::authority::Access;
use crate::daemon::Daemon;
use crate::daemon_git::Domain;

/// All operator-only goal tree RPCs routed via `server::respond`.
pub const METHODS: &[&str] = &[
    "GoalTreeGet",
    "GoalTreeRun",
    "GoalTreeAnswer",
    "GoalTreeRender",
    "GoalTreeLinkIssue",
];

const STATE_DIR_NAME: &str = "goal-trees";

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
    daemon.home.join(STATE_DIR_NAME)
}

fn state_path(daemon: &Daemon, project_id: Uuid) -> PathBuf {
    state_dir(daemon).join(format!("{project_id}.json"))
}

fn load_stored_state(daemon: &Daemon, project_id: Uuid) -> Result<GoalTreeStoredState> {
    let path = state_path(daemon, project_id);
    match fs::read_to_string(&path) {
        Ok(raw) => serde_json::from_str(&raw).map_err(|err| {
            DaemonError::Store(format!(
                "corrupt goal tree state at {}: {err}",
                path.display()
            ))
        }),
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

async fn observe_project_head(project_dir: &Path) -> Result<String> {
    let domain = match crate::daemon_git::require() {
        Ok(()) => Some(Domain::for_repository(project_dir).map_err(|err| {
            DaemonError::Process(format!("cannot confine git read for goal tree: {err}"))
        })?),
        Err(err) if crate::daemon_git::has_repository(project_dir) => {
            return Err(DaemonError::Process(format!(
                "daemon git confinement unavailable for {}: {err}",
                project_dir.display()
            )));
        }
        Err(_) => None,
    };
    let dir = project_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let read_head = || git_worktree::observe_head_bounded(&dir);
        match domain {
            Some(domain) => crate::daemon_git::sync_scope(domain, read_head),
            None => read_head(),
        }
    })
    .await
    .map_err(|err| DaemonError::Process(format!("observe project HEAD task: {err}")))?
}

fn read_project_goal_tree(project_dir: &Path) -> Result<GoalTree> {
    let seed_dir = project_dir.join(".seed");
    match fs::symlink_metadata(&seed_dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(invalid_tree_refusal(vec![
                ".seed directory must not be a symbolic link".into(),
            ]));
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(refusal(
                ERR_GOAL_TREE_NOT_FOUND,
                format!(
                    "{GOAL_TREE_REL_PATH} not found in {}",
                    project_dir.display()
                ),
            ));
        }
        Err(err) => {
            return Err(refusal(
                ERR_GOAL_TREE_INVALID,
                format!("cannot inspect .seed directory: {err}"),
            ));
        }
    }

    let file_path = project_dir.join(GOAL_TREE_REL_PATH);
    let meta = match fs::symlink_metadata(&file_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(refusal(
                ERR_GOAL_TREE_NOT_FOUND,
                format!(
                    "{GOAL_TREE_REL_PATH} not found in {}",
                    project_dir.display()
                ),
            ));
        }
        Err(err) => {
            return Err(refusal(
                ERR_GOAL_TREE_INVALID,
                format!("cannot inspect {GOAL_TREE_REL_PATH}: {err}"),
            ));
        }
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(invalid_tree_refusal(vec![format!(
            "{GOAL_TREE_REL_PATH} must be a regular file inside the project repository"
        )]));
    }
    if meta.len() > GOAL_TREE_MAX_BYTES as u64 {
        return Err(invalid_tree_refusal(vec![format!(
            "{GOAL_TREE_REL_PATH} exceeds maximum size of {GOAL_TREE_MAX_BYTES} bytes"
        )]));
    }
    let canon_proj = fs::canonicalize(project_dir).unwrap_or_else(|_| project_dir.to_path_buf());
    let canon_file = fs::canonicalize(&file_path).map_err(|err| {
        refusal(
            ERR_GOAL_TREE_INVALID,
            format!("cannot resolve {GOAL_TREE_REL_PATH}: {err}"),
        )
    })?;
    if !canon_file.starts_with(&canon_proj) {
        return Err(invalid_tree_refusal(vec![format!(
            "{GOAL_TREE_REL_PATH} escapes the project repository"
        )]));
    }
    let raw = fs::read_to_string(&canon_file).map_err(|err| {
        refusal(
            ERR_GOAL_TREE_INVALID,
            format!("cannot read {GOAL_TREE_REL_PATH}: {err}"),
        )
    })?;
    parse_and_validate_goal_tree(&raw).map_err(|err| invalid_tree_refusal(err.problems))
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
                let labels: Vec<String> = serde_json::from_str(&labels_raw).unwrap_or_default();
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

async fn build_snapshot(
    daemon: &Daemon,
    project_id: Uuid,
) -> Result<(Project, PathBuf, String, GoalTree, GoalTreeStoredState, GoalTreeSnapshot)> {
    let (project, project_dir) = resolve_project(daemon, project_id).await?;
    let tree = read_project_goal_tree(&project_dir)?;
    let commit = observe_project_head(&project_dir).await?;
    let stored = load_stored_state(daemon, project_id)?;
    let issues = load_project_issues(daemon, project_id).await?;
    let snapshot = derive_snapshot(
        project_id,
        project.name.clone(),
        tree.clone(),
        &stored,
        commit.clone(),
        &issues,
    );
    Ok((project, project_dir, commit, tree, stored, snapshot))
}

async fn handle_get(daemon: &Daemon, params: GoalTreeProjectParams) -> Result<Value> {
    let (_, _, _, _, _, snapshot) = build_snapshot(daemon, params.project_id).await?;
    Ok(serde_json::to_value(snapshot)?)
}

async fn handle_render(daemon: &Daemon, params: GoalTreeProjectParams) -> Result<Value> {
    let (_, _, _, _, _, snapshot) = build_snapshot(daemon, params.project_id).await?;
    let html = render_goal_tree_html(&snapshot);
    Ok(serde_json::to_value(GoalTreeRenderResult { html, snapshot })?)
}

async fn handle_run(daemon: &Arc<Daemon>, params: GoalTreeProjectParams) -> Result<Value> {
    let lock = project_lock(daemon, params.project_id);
    let _guard = lock.lock().await;

    let (project, project_dir) = resolve_project(daemon, params.project_id).await?;
    let tree = read_project_goal_tree(&project_dir)?;
    let commit = observe_project_head(&project_dir).await?;
    let mut stored = load_stored_state(daemon, params.project_id)?;

    let run_id = Uuid::new_v4();
    let started_at = Utc::now();
    let mut regressed = Vec::new();

    for leaf in tree.leaves() {
        let (prev_status, prev_commit) = stored
            .leaves
            .get(&leaf.id)
            .map(|l| (l.last_derived_status, l.last_derived_commit.clone()))
            .unwrap_or((None, None));

        let mut leaf_results = Vec::new();
        for check in &leaf.checks {
            if let GoalCheck::Machine(machine) = check {
                let outcome = crate::agent_jobs::run_bounded_goal_check(
                    daemon,
                    &project_dir,
                    &machine.run,
                    machine.effective_timeout_seconds(),
                )
                .await?;
                leaf_results.push(MachineCheckResult {
                    name: machine.name.clone(),
                    passed: outcome.passed,
                    timed_out: outcome.timed_out,
                    exit_code: outcome.exit_code,
                    ran_at: Utc::now(),
                    commit: commit.clone(),
                    duration_ms: outcome.duration_ms,
                    output_tail: outcome.output_tail,
                });
            }
        }

        let entry = stored.leaves.entry(leaf.id.clone()).or_default();
        for res in leaf_results {
            entry.machine_checks.insert(res.name.clone(), res);
        }

        let (new_status, derived_checks) = derive_leaf_checks(leaf, Some(entry), &commit);
        if prev_status == Some(GoalStatus::Passing) && new_status == GoalStatus::Failing {
            let failed_checks: Vec<String> = derived_checks
                .iter()
                .filter_map(|c| match c {
                    rsi_common::goal_tree::DerivedCheckState::Machine {
                        name, status, ..
                    } if *status == GoalStatus::Failing => Some(name.clone()),
                    rsi_common::goal_tree::DerivedCheckState::Human {
                        question, status, ..
                    } if *status == GoalStatus::Failing => Some(question.clone()),
                    _ => None,
                })
                .collect();
            let event = GoalTreeEvent {
                id: Uuid::new_v4(),
                kind: "leaf_regressed".into(),
                project_id: params.project_id,
                leaf_id: leaf.id.clone(),
                leaf_intent: leaf.intent.clone(),
                previous_status: GoalStatus::Passing,
                new_status: GoalStatus::Failing,
                previous_commit: prev_commit,
                commit: commit.clone(),
                failed_checks,
                issue: leaf.issue,
                occurred_at: Utc::now(),
            };
            regressed.push(event);
        }
        entry.last_derived_status = Some(new_status);
        entry.last_derived_commit = Some(commit.clone());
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
    if params.answer.len() > GOAL_ANSWER_MAX_BYTES {
        return Err(DaemonError::InvalidParam(format!(
            "operator answer exceeds maximum length of {GOAL_ANSWER_MAX_BYTES} bytes"
        )));
    }

    let lock = project_lock(daemon, params.project_id);
    let _guard = lock.lock().await;

    let (project, project_dir) = resolve_project(daemon, params.project_id).await?;
    let tree = read_project_goal_tree(&project_dir)?;
    let Some(leaf) = tree.find_leaf(&params.leaf_id) else {
        return Err(refusal(
            ERR_GOAL_TREE_LEAF_NOT_FOUND,
            format!(
                "`{}` is not a leaf in `{GOAL_TREE_REL_PATH}`",
                params.leaf_id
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

    let commit = observe_project_head(&project_dir).await?;
    let mut stored = load_stored_state(daemon, params.project_id)?;

    let (prev_status, prev_commit) = stored
        .leaves
        .get(&leaf.id)
        .map(|l| (l.last_derived_status, l.last_derived_commit.clone()))
        .unwrap_or((None, None));

    let recorded = HumanCheckAnswer {
        question: matched_question.to_string(),
        approved: params.approved,
        answer: params.answer,
        answered_at: Utc::now(),
        commit: Some(commit.clone()),
    };

    let entry = stored.leaves.entry(leaf.id.clone()).or_default();
    entry
        .human_answers
        .insert(matched_question.to_string(), recorded.clone());

    let (new_status, _) = derive_leaf_checks(leaf, Some(entry), &commit);
    let mut regressed = Vec::new();
    if prev_status == Some(GoalStatus::Passing) && new_status == GoalStatus::Failing {
        let ev = GoalTreeEvent {
            id: Uuid::new_v4(),
            kind: "leaf_regressed".into(),
            project_id: params.project_id,
            leaf_id: leaf.id.clone(),
            leaf_intent: leaf.intent.clone(),
            previous_status: GoalStatus::Passing,
            new_status: GoalStatus::Failing,
            previous_commit: prev_commit,
            commit: commit.clone(),
            failed_checks: vec![matched_question.to_string()],
            issue: leaf.issue,
            occurred_at: Utc::now(),
        };
        regressed.push(ev);
    }
    entry.last_derived_status = Some(new_status);
    entry.last_derived_commit = Some(commit.clone());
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
    let tree = read_project_goal_tree(&project_dir)?;
    let Some(leaf) = tree.find_leaf(&params.leaf_id) else {
        return Err(refusal(
            ERR_GOAL_TREE_LEAF_NOT_FOUND,
            format!(
                "`{}` is not a leaf in `{GOAL_TREE_REL_PATH}`",
                params.leaf_id
            ),
        ));
    };

    let label = goal_leaf_label(&leaf.id);
    let project_id = params.project_id;
    let display_number = i64::try_from(params.display_number)
        .map_err(|_| DaemonError::InvalidParam("display_number out of range".into()))?;
    let label_for_write = label.clone();

    let updated = {
        let store = daemon.store.lock().await;
        tokio::task::block_in_place(move || -> Result<LinkedIssueSummary> {
            let result = (|| -> Result<LinkedIssueSummary> {
                let row: Option<(String, String, String, String, i64)> = store
                    .conn
                    .query_row(
                        "SELECT id, title, status, labels, row_version \
                         FROM issues \
                         WHERE project_id = ?1 AND display_number = ?2 AND archived_at IS NULL",
                        params![project_id.to_string(), display_number],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                    )
                    .optional()?;
                let Some((id_raw, title, status, labels_raw, row_version)) = row else {
                    return Err(refusal(
                        ERR_GOAL_TREE_ISSUE_NOT_FOUND,
                        format!("Issue #{display_number} not found in project {project_id}"),
                    ));
                };
                let issue_id = Uuid::parse_str(&id_raw)
                    .map_err(|err| DaemonError::Store(format!("corrupt issue id: {err}")))?;
                let mut labels: Vec<String> = serde_json::from_str(&labels_raw).unwrap_or_default();
                let already_linked = labels.iter().any(|existing| existing == &label_for_write);
                if !already_linked {
                    labels.push(label_for_write.clone());
                    let req = UpdateIssueRequestV1 {
                        project_id,
                        issue_id,
                        expected_row_version: row_version,
                        idempotency_key: format!("goal-leaf-link-{issue_id}-{}", Uuid::new_v4()),
                        patch: IssueContentPatchV2 {
                            title: None,
                            body: None,
                            labels: Some(labels.clone()),
                            priority: NullablePatchV1::Unchanged,
                            assignee: NullablePatchV1::Unchanged,
                        },
                    };
                    let outcome = store.update_issue_workspace(&req)?;
                    let goal_leaf = issue_goal_leaf(&outcome.issue.labels).map(str::to_string);
                    return Ok(LinkedIssueSummary {
                        id: outcome.issue.id,
                        display_number: params.display_number,
                        title: outcome.issue.title,
                        status: format!("{:?}", outcome.issue.status),
                        goal_leaf,
                        labels: outcome.issue.labels,
                    });
                }
                let goal_leaf = issue_goal_leaf(&labels).map(str::to_string);
                Ok(LinkedIssueSummary {
                    id: issue_id,
                    display_number: params.display_number,
                    title,
                    status,
                    goal_leaf,
                    labels,
                })
            })();
            drop(store);
            result
        })?
    };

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
