// #8643: a chore is a recurring `resume` wake named `chore:<name>`; it is the seat's standing schedule, never a pending continuation.

use crate::bus::BoardCommit;
use crate::error::{DaemonError, Result};
use crate::store::{IssueWriteActor, Store};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rsi_common::types::{NewIssue, Session, SessionStatus};
use rsid_store::store_support::schedule_wake_job::{
    ScheduleWakeRequest, build_agent_scheduled_job,
};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::path::Path;
use uuid::Uuid;

const HOUR_SECS: i64 = 60 * 60;
const DAY_SECS: i64 = 24 * HOUR_SECS;
const WEEK_SECS: i64 = 7 * DAY_SECS;

struct ManagerChore {
    name: &'static str,
    issue_title: &'static str,
    first_fire_secs: i64,
    task: &'static str,
}

const MANAGER_CHORES: [ManagerChore; 3] = [
    ManagerChore {
        name: "chore:weekly-scorecard",
        issue_title: "Standing: weekly scorecard",
        first_fire_secs: HOUR_SECS,
        task: "Read AgentGetScorecard (7-day window). Report it with the three largest changes \
               since the previous handoff on this Issue and the action you take, or none.",
    },
    ManagerChore {
        name: "chore:weekly-dormant-feature-audit",
        issue_title: "Standing: weekly dormant-feature audit",
        first_fire_secs: DAY_SECS,
        task: "Rerun the dormant-feature audit: what is built but off, unused or never run \
               (settings left off, tools and topologies with no recent use). Read the previous \
               handoff on this Issue first and report the diff: newly dormant, switched on since, \
               still dormant. File one Issue per item worth turning on, after searching for it. \
               One short-lived worker may do the reading.",
    },
    ManagerChore {
        name: "chore:weekly-rolling-qa-sweep",
        issue_title: "Standing: weekly rolling QA sweep",
        first_fire_secs: 2 * DAY_SECS,
        task: "If rolling advanced since the sweep recorded in the previous handoff on this \
               Issue, run the rolling-qa-sweep topology (AgentTopologyList, then \
               AgentTopologyExecute under an Epic you manage), wait with a \
               topology_execution_settled wake, and report the outcome, rolling commit and Issues \
               filed. Otherwise report the skip.",
    },
];

impl ManagerChore {
    fn issue_id(&self, project_id: Uuid) -> Uuid {
        Uuid::new_v5(&project_id, self.name.as_bytes())
    }

    fn message(&self, issue_number: i64) -> String {
        format!(
            "[rsid-chore] {title}. {task} Publish the result as a handoff on Issue #{issue_number} \
             (AgentUpdateIssue `handoff`). To stop this chore: AgentCancelWake \
             {{\"name\":\"{name}\"}}.",
            title = self.issue_title,
            task = self.task,
            name = self.name,
        )
    }
}

// #8643: only the RSI project's manager gets the standard chores; a failure defers, never aborts the caller's pass.
pub fn ensure_for_harness_project(store: &Store, harness_root: Option<&Path>) {
    let armed = store.load_projects().and_then(|projects| {
        match crate::harness_project::resolve_harness_project(&projects, harness_root) {
            Some(project) => ensure(store, project, Utc::now()),
            None => Ok(Vec::new()),
        }
    });
    match armed {
        Ok(armed) if !armed.is_empty() => {
            tracing::info!(job_ids = ?armed, "armed weekly manager chores");
        }
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "manager chores deferred"),
    }
}

// #8643: seed each standard chore once and re-arm one the daemon dropped; a cancelled, switched-off or deleted chore stays off.
fn ensure(store: &Store, project_id: Uuid, now: DateTime<Utc>) -> Result<Vec<Uuid>> {
    let Some(seat) = store
        .get_harness_manager_notice_config(project_id)?
        .and_then(|config| config.current_session_id)
    else {
        return Ok(Vec::new());
    };
    let Some(seat) = store.get_session(seat)?.filter(|session| {
        !matches!(
            session.status,
            SessionStatus::Archived | SessionStatus::Deleted
        )
    }) else {
        return Ok(Vec::new());
    };
    let mut armed = Vec::new();
    for chore in &MANAGER_CHORES {
        // #8643: the standing Issue, written with the wake in one transaction, records that this chore was seeded.
        if store.get_issue(chore.issue_id(project_id))?.is_none() {
            armed.push(seed(store, project_id, &seat, chore)?);
        } else if let Some(job) = rearm_dropped(store, project_id, seat.id, chore, now)? {
            armed.push(job);
        }
    }
    Ok(armed)
}

fn seed(store: &Store, project_id: Uuid, seat: &Session, chore: &ManagerChore) -> Result<Uuid> {
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
    let issue = Store::idempotent_issue_in_tx(
        &tx,
        chore.issue_id(project_id),
        &NewIssue {
            project_id,
            title: chore.issue_title.to_string(),
            body: format!(
                "Results of the `{}` manager chore, one handoff per run. {}\n\nHow to add or \
                 stop a chore: docs/agents/manager-wakes.md.",
                chore.name, chore.task
            ),
            priority: None,
            labels: vec!["standing".into(), "dispatch:manual".into()],
            created_by_session_id: None,
            assignee: None,
            idea_id: None,
            source_event_id: None,
            source_finding_ref: None,
        },
        IssueWriteActor::System {
            label: "rsi:manager-chores".to_string(),
        },
    )?
    .issue;
    let job = build_agent_scheduled_job(ScheduleWakeRequest {
        message: chore.message(issue.display_number),
        in_seconds: Some(chore.first_fire_secs),
        at: None,
        name: Some(chore.name.to_string()),
        every_seconds: Some(WEEK_SECS),
        mode: Some("resume".to_string()),
        working_dir: seat.working_dir.clone(),
        provider: Some(seat.provider),
        model: seat.model.clone(),
        project_id: Some(project_id),
        origin_session_id: Some(seat.id),
        watch_session_id: None,
    })
    .map_err(DaemonError::Store)?;
    crate::store::scheduled_jobs::insert_scheduled_job_conn(&tx, &job)?;
    tx.commit_noting_issue_board(project_id)?;
    Ok(job.id)
}

fn rearm_dropped(
    store: &Store,
    project_id: Uuid,
    seat: Uuid,
    chore: &ManagerChore,
    now: DateTime<Utc>,
) -> Result<Option<Uuid>> {
    let newest: Option<(String, bool, Option<String>, Option<String>)> = store
        .conn
        .query_row(
            "SELECT id, enabled, wake_session_id,
                    CASE WHEN json_valid(schedule_json)
                         THEN json_extract(schedule_json,'$.disabled_reason') END
             FROM scheduled_jobs
             WHERE project_id=?1 AND name=?2 AND wake_mode='resume'
             ORDER BY enabled DESC, updated_at DESC, id LIMIT 1",
            params![project_id.to_string(), chore.name],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((id, false, owner, Some(reason))) = newest else {
        return Ok(None);
    };
    let same_seat = owner.as_deref() == Some(seat.to_string().as_str());
    if reason == "cancelled_by_owner"
        || reason.starts_with("replaced_by_name:")
        || (reason == "disabled_by_halt" && same_seat)
    {
        return Ok(None);
    }
    let id = Uuid::parse_str(&id).map_err(|error| DaemonError::Store(error.to_string()))?;
    let next = now + Duration::seconds(chore.first_fire_secs);
    store.conn.execute(
        "UPDATE scheduled_jobs SET enabled=1, wake_session_id=?2, next_fire_at=?3,
             updated_at=?4,
             schedule_json=json_remove(schedule_json,'$.disabled_reason','$.disabled_at',
                 '$.continuation_retry','$.self_wake_input_seen','$.busy_target_hold')
         WHERE id=?1 AND enabled=0",
        params![
            id.to_string(),
            seat.to_string(),
            next.to_rfc3339_opts(SecondsFormat::Nanos, true),
            now.to_rfc3339_opts(SecondsFormat::Nanos, true),
        ],
    )?;
    Ok(Some(id))
}

#[cfg(test)]
#[path = "manager_chores_tests.rs"]
mod tests;
