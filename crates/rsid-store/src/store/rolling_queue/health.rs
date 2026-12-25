//! #2743: whether `rolling` is known good, read for a project: its open `qa`
//! Issues (a full-library QA red, a red a gate saw on the base, incomplete QA
//! coverage) and the newest full-library-green SHA with its age.
//!
//! `AgentManagerOverview`, a successor's launch prompt and the
//! `AgentRequestDeploy` receipt all read this one snapshot, so a red `rolling`
//! reaches the seat by every path it chooses work or a deploy SHA on.

use super::*;
use rsi_common::rolling_queue::{
    ROLLING_HEALTH_MAX_QA_ISSUES, RollingHealthV1, RollingQaIssueV1, RollingQaRetirementV1,
};

const OPEN_QA_ISSUES_WHERE: &str = "project_id = ?1 \
     AND status IN ('Open', 'InProgress') \
     AND archived_at IS NULL \
     AND EXISTS(SELECT 1 FROM json_each(labels) label WHERE label.value = 'qa')";

/// The project's newest passing full-library QA receipt. #6522: the per-minute
/// `health_anomaly` QA-lag read runs it under the Store lock; a project with no
/// passing receipt walked every queue event, so it walks the migration's
/// `rolling_queue_events_qa_passed` partial index (whose `passed` term repeats
/// this query's), seeking each entry by id (`bounded_qa::health_pass_plan_tests`).
pub(super) const QA_GREEN_FOR_PROJECT_SQL: &str = "SELECT json_extract(e.detail_json, '$.sha'), e.at, \
                        json_extract(e.detail_json, '$.job_id'), \
                        COALESCE(json_extract(e.detail_json, '$.published_through'), q.finished_at, ''), \
                        q.sequence \
                 FROM rolling_queue_events e \
                 JOIN rolling_queue_entries q ON q.id = e.entry_id \
                 WHERE e.kind = 'bounded_qa_finished' \
                   AND json_extract(e.detail_json, '$.passed') = 1 \
                   AND q.project_id = ?1 \
                 ORDER BY e.id DESC LIMIT 1024";

// #9139: one passing receipt as (sha, passed at, job id, publication stamp of the newest entry it covers, that entry's sequence as the tie-break).
pub(super) type GreenRow = (Option<String>, String, Option<String>, String, i64);

pub(super) fn green_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<GreenRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
    ))
}

// #9139: rows arrive newest receipt first; the latest publication stamp wins (the store has no git, a run covers the entries published before its snapshot, and the enqueue sequence is not publication order), a tie goes to the newer receipt, and the pick keeps its own passed_at and job_id.
pub(super) fn most_advanced_green(rows: Vec<GreenRow>) -> Option<RollingQaGreenV1> {
    let mut best: Option<GreenRow> = None;
    for row in rows {
        if row.0.is_none() {
            continue;
        }
        if best
            .as_ref()
            .is_none_or(|current| (&row.3, row.4) > (&current.3, current.4))
        {
            best = Some(row);
        }
    }
    best.and_then(|(sha, passed_at, job, _, _)| {
        Some(RollingQaGreenV1 {
            sha: sha?,
            passed_at,
            job_id: job.and_then(|job| Uuid::parse_str(&job).ok()),
        })
    })
}

/// #6726: `rolling_qa_passed_on_sha`; the passing-receipt terms repeat [`QA_GREEN_FOR_PROJECT_SQL`], plus #6736 per-SHA passes.
const QA_ON_SHA: &str = "SELECT EXISTS(SELECT 1 FROM rolling_queue_events e JOIN rolling_queue_entries q ON q.id = e.entry_id WHERE e.kind IN ('bounded_qa_finished','qa_sha_passed') AND json_extract(e.detail_json, '$.passed') = 1 AND json_extract(e.detail_json, '$.sha') = ?2 AND q.project_id = ?1)";

/// #6993/#7002: the project's `bounded_qa_retired` receipts written at or after
/// `?2` (an RFC3339 UTC nanosecond stamp, so string order is time order): the
/// newest receipt and, in the same pass, how many there are. `CROSS JOIN`
/// keeps the project's entries the outer loop (SQLite never reorders it), each
/// seeking `rolling_queue_events_by_entry`; the window count is evaluated
/// before `LIMIT`, so one read replaces a count query and a newest query.
pub(super) const QA_RETIRED_SQL: &str = "SELECT e.entry_id, \
        json_extract(e.detail_json, '$.reason'), \
        json_extract(e.detail_json, '$.evidence.source_commit'), \
        json_extract(e.detail_json, '$.evidence.landed_sha'), \
        json_extract(e.detail_json, '$.evidence.rolling_sha'), e.at, \
        count(*) OVER () \
     FROM rolling_queue_entries q \
     CROSS JOIN rolling_queue_events e \
     WHERE q.project_id = ?1 AND e.entry_id = q.id AND e.kind = 'bounded_qa_retired' \
       AND e.at >= ?2 \
     ORDER BY e.id DESC LIMIT 1";

/// #7002: how long a retirement stays in the rolling health. A retirement
/// leaves nothing to act on, so it is shown for a week and then ages out.
const QA_RETIREMENT_HEALTH_WINDOW_DAYS: i64 = 7;

/// Hub #6970: `rolling_qa_passed_shas`; the passing-receipt terms repeat [`QA_ON_SHA`], newest first.
const QA_PASSED_SHAS: &str = "SELECT json_extract(e.detail_json, '$.sha') FROM rolling_queue_events e JOIN rolling_queue_entries q ON q.id = e.entry_id WHERE e.kind IN ('bounded_qa_finished','qa_sha_passed') AND json_extract(e.detail_json, '$.passed') = 1 AND json_extract(e.detail_json, '$.sha') IS NOT NULL AND q.project_id = ?1 GROUP BY json_extract(e.detail_json, '$.sha') ORDER BY max(e.id) DESC LIMIT ?2";

impl Store {
    /// The project's open, non-archived `qa` Issues, most urgent first
    /// (priority number, then oldest), capped at `limit`, with the total.
    ///
    /// # Errors
    /// A persistence error.
    pub fn open_qa_issues(
        &self,
        project: Uuid,
        limit: usize,
    ) -> Result<(Vec<RollingQaIssueV1>, u32)> {
        let total: i64 = self.conn.query_row(
            &format!("SELECT count(*) FROM issues WHERE {OPEN_QA_ISSUES_WHERE}"),
            [project.to_string()],
            |row| row.get(0),
        )?;
        let mut statement = self.conn.prepare(&format!(
            "SELECT display_number, title, status, priority, created_at FROM issues \
             WHERE {OPEN_QA_ISSUES_WHERE} \
             ORDER BY COALESCE(priority, 99), display_number LIMIT ?2"
        ))?;
        let issues = statement
            .query_map(
                params![
                    project.to_string(),
                    i64::try_from(limit).unwrap_or(i64::MAX)
                ],
                |row| {
                    Ok(RollingQaIssueV1 {
                        number: row.get(0)?,
                        title: row.get(1)?,
                        status: row.get(2)?,
                        priority: row.get(3)?,
                        created_at: row.get(4)?,
                    })
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok((issues, u32::try_from(total).unwrap_or(u32::MAX)))
    }

    /// #9019: project health and queue readers share the newest passing receipt.
    ///
    /// # Errors
    /// A persistence error.
    pub fn rolling_qa_green_for_project(&self, project: Uuid) -> Result<Option<RollingQaGreenV1>> {
        let mut statement = self.conn.prepare(QA_GREEN_FOR_PROJECT_SQL)?;
        let rows = statement
            .query_map([project.to_string()], green_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(most_advanced_green(rows))
    }

    /// #6726: whether a full-library QA run passed on exactly `sha` among the
    /// project's queue entries. An ancestor or descendant of a green SHA never
    /// matches: the receipt's `sha` is compared byte for byte.
    ///
    /// # Errors
    /// A persistence error.
    pub fn rolling_qa_passed_on_sha(&self, project: Uuid, sha: &str) -> Result<bool> {
        let args = params![project.to_string(), sha];
        Ok(self.conn.query_row(QA_ON_SHA, args, |r| r.get(0))?)
    }

    /// # Errors
    /// A persistence error.
    pub fn promote_main_qa_green(&self, project: Uuid, sha: &str) -> Result<Option<String>> {
        Ok((!self.rolling_qa_passed_on_sha(project, sha)?).then(|| {
            format!(
                "{}: no full-library QA receipt passed on {sha} in project {project}",
                rsi_common::agent_promote_main::PROMOTE_NOT_QA_GREEN
            )
        }))
    }

    /// Hub #6970: the newest distinct SHAs a full-library QA run passed on in
    /// the project (at most `limit`), for the deploy gate's tree-identity cover.
    ///
    /// # Errors
    /// A persistence error.
    pub fn rolling_qa_passed_shas(&self, project: Uuid, limit: usize) -> Result<Vec<String>> {
        let mut statement = self.conn.prepare(QA_PASSED_SHAS)?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let shas = statement
            .query_map(params![project.to_string(), limit], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(shas)
    }

    /// The project's rolling health at `now`.
    ///
    /// # Errors
    /// A persistence error.
    pub fn rolling_health_for_project(
        &self,
        project: Uuid,
        now: DateTime<Utc>,
    ) -> Result<RollingHealthV1> {
        let qa_green = self.rolling_qa_green_for_project(project)?;
        let qa_green_age_secs = qa_green.as_ref().and_then(|green| {
            DateTime::parse_from_rfc3339(&green.passed_at)
                .ok()
                .map(|at| (now - at.with_timezone(&Utc)).num_seconds().max(0))
        });
        let (open_qa_issues, open_qa_issues_total) =
            self.open_qa_issues(project, ROLLING_HEALTH_MAX_QA_ISSUES)?;
        // Read the latest placement, including a satellite placement (which
        // clears an earlier hub reason). The durable receipt needs no migration.
        let qa_hub_fallback_reason = self
            .conn
            .query_row(
                "SELECT CASE WHEN json_extract(e.detail_json, '$.ran_on') = 'hub' \
                    THEN json_extract(e.detail_json, '$.reason') END \
             FROM rolling_queue_events e \
             JOIN rolling_queue_entries q ON q.id = e.entry_id \
             WHERE e.kind = 'bounded_qa_requested' AND q.project_id = ?1 \
             ORDER BY e.id DESC LIMIT 1",
                [project.to_string()],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        let cloud_qa_lane_suspended = match self.cloud_qa_lane_state(now)?.suspension() {
            Some(suspension)
                if self.agent_job_project(suspension.last_job_id)? == Some(project) =>
            {
                Some(suspension.clone())
            }
            _ => None,
        };
        let (qa_retired_total, qa_latest_retirement) = self.bounded_qa_retirements(project, now)?;
        Ok(RollingHealthV1 {
            qa_hub_fallback_reason,
            cloud_qa_lane_suspended,
            qa_green,
            qa_green_age_secs,
            open_qa_issues,
            open_qa_issues_total,
            qa_retired_total,
            qa_latest_retirement,
            shadow_lane: self.rolling_queue_shadow_coverage(project, now)?,
        })
    }

    /// #6993/#7002: how many of the project's bounded-QA obligations were
    /// retired (`bounded_qa_retired`) within the last
    /// `QA_RETIREMENT_HEALTH_WINDOW_DAYS` days of `now`, and the newest. An
    /// older retirement leaves nothing to act on and is no longer shown. One
    /// read: the project's entries are the outer loop, each seeking the
    /// `(entry_id, kind, id)` index, so it never walks the events of other
    /// kinds.
    ///
    /// # Errors
    /// A persistence error.
    pub fn bounded_qa_retirements(
        &self,
        project: Uuid,
        now: DateTime<Utc>,
    ) -> Result<(u32, Option<RollingQaRetirementV1>)> {
        let since = (now - chrono::Duration::days(QA_RETIREMENT_HEALTH_WINDOW_DAYS))
            .to_rfc3339_opts(SecondsFormat::Nanos, true);
        let found = self
            .conn
            .query_row(QA_RETIRED_SQL, params![project.to_string(), since], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, i64>(6)?,
                ))
            })
            .optional()?;
        let Some((entry, reason, source, landed, rolling, at, total)) = found else {
            return Ok((0, None));
        };
        let newest = Uuid::parse_str(&entry)
            .ok()
            .map(|entry_id| RollingQaRetirementV1 {
                entry_id,
                reason: reason.unwrap_or_else(|| "unknown".into()),
                source_commit: source,
                landed_sha: landed,
                rolling_sha: rolling,
                retired_at: at,
            });
        Ok((u32::try_from(total).unwrap_or(u32::MAX), newest))
    }
}

#[cfg(test)]
mod tests {
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    use super::*;
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    use rsi_common::types::{NewIssue, Project};

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    fn project(store: &Store) -> Uuid {
        let id = Uuid::new_v4();
        let now = Utc::now();
        store
            .insert_project(&Project {
                id,
                name: format!("health-fixture-{id}"),
                path: None,
                description: None,
                color: Project::DEFAULT_COLOR.into(),
                context_files: None,
                created_at: now,
                updated_at: now,
            })
            .unwrap();
        id
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    fn issue(
        store: &Store,
        project: Uuid,
        title: &str,
        labels: &[&str],
        priority: u8,
    ) -> rsi_common::types::Issue {
        store
            .create_issue(&NewIssue {
                project_id: project,
                title: title.into(),
                body: String::new(),
                priority: Some(priority),
                labels: labels.iter().map(|label| (*label).to_string()).collect(),
                created_by_session_id: None,
                assignee: None,
                idea_id: None,
                source_event_id: None,
                source_finding_ref: None,
            })
            .unwrap()
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn open_qa_issues_lists_only_this_projects_open_qa_issues_most_urgent_first() {
        let store = Store::open_in_memory().unwrap();
        let project = project(&store);
        let other = self::project(&store);
        let low = issue(&store, project, "qa low", &["qa", "bug"], 3).display_number;
        let urgent = issue(&store, project, "qa urgent", &["qa"], 1);
        issue(&store, project, "not qa", &["bug"], 1);
        issue(&store, other, "other project qa", &["qa"], 1);

        let (issues, total) = store.open_qa_issues(project, 8).unwrap();
        assert_eq!(total, 2);
        assert_eq!(
            issues.iter().map(|i| i.number).collect::<Vec<_>>(),
            vec![urgent.display_number, low]
        );
        let (capped, total) = store.open_qa_issues(project, 1).unwrap();
        assert_eq!((capped.len(), total), (1, 2), "the cap keeps the total");

        store
            .update_issue_status(urgent.id, rsi_common::types::IssueStatus::Closed)
            .unwrap();
        let (issues, total) = store.open_qa_issues(project, 8).unwrap();
        assert_eq!(
            (issues.len(), total),
            (1, 1),
            "a closed qa Issue is not open"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    fn qa_receipt(store: &Store, project: Uuid, batch: Uuid, sha: &str, passed: bool, at: &str) {
        let entry = Uuid::new_v4();
        store
            .conn
            .execute(
                "INSERT INTO rolling_queue_entries(id,project_id,repo_path,source_commit,source_session_id,binding,hot_files_json,test_filters_json,state,idempotency_key,enqueued_at,finished_at,row_version)
                 VALUES (?1,?2,'/tmp/repo',?3,?4,'unbound','[]','[]','published',?5,'2026-01-01T00:00:00.000000000Z','2026-01-01T00:00:00.000000000Z',1)",
                params![
                    entry.to_string(),
                    project.to_string(),
                    sha,
                    Uuid::new_v4().to_string(),
                    format!("key-{entry}")
                ],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO rolling_queue_events(batch_id,kind,entry_id,detail_json,at) \
                 VALUES (?1,'bounded_qa_finished',?2,?3,?4)",
                params![
                    batch.to_string(),
                    entry.to_string(),
                    serde_json::json!({"passed": passed, "sha": sha}).to_string(),
                    at
                ],
            )
            .unwrap();
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    fn qa_batch(store: &Store, project: Uuid) -> Uuid {
        let batch = Uuid::new_v4();
        store
            .conn
            .execute(
                "INSERT INTO rolling_queue_batches(id,project_id,state,member_ids_json,member_count,created_at,row_version) \
                 VALUES (?1,?2,'published','[]',1,'2026-01-01T00:00:00.000000000Z',1)",
                params![batch.to_string(), project.to_string()],
            )
            .unwrap();
        batch
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn promote_main_needs_a_pass_on_exactly_the_sha_and_a_repeat_pass_restarts_no_clock() {
        use rsi_common::agent_promote_main::PROMOTE_NOT_QA_GREEN;
        let store = Store::open_in_memory().unwrap();
        let project = project(&store);
        let batch = qa_batch(&store, project);
        let green = "a".repeat(40);
        let neighbour = "b".repeat(40);
        let red = "c".repeat(40);
        qa_receipt(
            &store,
            project,
            batch,
            &green,
            true,
            "2026-01-02T00:00:00.000000000Z",
        );
        qa_receipt(
            &store,
            project,
            batch,
            &green,
            true,
            "2026-01-09T00:00:00.000000000Z",
        );
        qa_receipt(
            &store,
            project,
            batch,
            &red,
            false,
            "2026-01-09T00:00:00.000000000Z",
        );
        assert_eq!(store.promote_main_qa_green(project, &green).unwrap(), None);
        for sha in [&neighbour, &red] {
            let refused = store.promote_main_qa_green(project, sha).unwrap().unwrap();
            assert!(refused.starts_with(PROMOTE_NOT_QA_GREEN), "{refused}");
        }
        let elsewhere = self::project(&store);
        let foreign = store
            .promote_main_qa_green(elsewhere, &green)
            .unwrap()
            .unwrap();
        assert!(foreign.starts_with(PROMOTE_NOT_QA_GREEN), "{foreign}");
    }
}
