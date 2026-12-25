use crate::error::Result;
use crate::store::Store;
use chrono::{DateTime, Duration, NaiveTime, SecondsFormat, Utc};
use rsi_common::global_manager::{GlobalIssueCountsV1, ReviewCountsV1};
use rusqlite::params;
use uuid::Uuid;

const ISSUE_COUNTS_SQL: &str = "SELECT
    COALESCE(SUM(status='Open' AND NOT (labelled_review AND NOT operator_request)),0),
    COALESCE(SUM(status='InProgress' AND NOT (labelled_review AND NOT operator_request)),0),
    COALESCE(SUM(status='Open' AND operator_request),0),
    COALESCE(SUM(labelled_review AND NOT operator_request),0)
  FROM (SELECT status,
      EXISTS(SELECT 1 FROM json_each(issues.labels) WHERE json_each.value='operator-request') AS operator_request,
      EXISTS(SELECT 1 FROM json_each(issues.labels) WHERE json_each.value='review') AS labelled_review
    FROM issues WHERE project_id=?1 AND archived_at IS NULL AND status IN ('Open','InProgress'))";

const REVIEWS_IN_FLIGHT_SQL: &str = "SELECT count(*) FROM manager_review_assignments
    WHERE state IN ('reserved','allocating','active') AND project_id=?1";

const REVIEW_VERDICTS_SQL: &str = "SELECT
    COALESCE(SUM(verdict='accepted' AND NOT blocking),0),
    COALESCE(SUM(verdict='changes_requested' OR (verdict='accepted' AND blocking)),0)
  FROM (SELECT r.verdict AS verdict,
      EXISTS(SELECT 1 FROM manager_review_findings f
             WHERE f.receipt_id=r.receipt_id AND f.blocking=1) AS blocking
    FROM manager_review_assignments a
    CROSS JOIN manager_review_receipts r ON r.assignment_id=a.assignment_id
    WHERE a.state IN ('submitted','superseded') AND a.created_at>=?2 AND a.project_id=?1
      AND r.created_at>=?3 AND r.created_at<?4)";

// #8349: a review is answered within hours, so a week of lead bounds the assignment index range.
const REVIEW_LEAD_DAYS: i64 = 7;

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

impl Store {
    pub fn project_issue_and_review_counts(
        &self,
        project_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<(GlobalIssueCountsV1, ReviewCountsV1)> {
        let key = project_id.to_string();
        let (issues, open_review_issues) =
            self.conn.query_row(ISSUE_COUNTS_SQL, [&key], |row| {
                Ok((
                    GlobalIssueCountsV1 {
                        open: row.get(0)?,
                        in_progress: row.get(1)?,
                        open_operator_requests: row.get(2)?,
                    },
                    row.get(3)?,
                ))
            })?;
        let reviews = ReviewCountsV1 {
            open_review_issues,
            ..self.project_assignment_review_counts(project_id, now)?
        };
        Ok((issues, reviews))
    }

    // #8349: reads no Issue, so a caller with a capped Issue read keeps its bound.
    pub fn project_assignment_review_counts(
        &self,
        project_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<ReviewCountsV1> {
        let in_flight =
            self.conn
                .query_row(REVIEWS_IN_FLIGHT_SQL, [project_id.to_string()], |row| {
                    row.get(0)
                })?;
        let today = now.date_naive().and_time(NaiveTime::MIN).and_utc();
        let (accepted_today, changes_requested_today) =
            self.project_review_verdicts(project_id, today, today + Duration::days(1))?;
        Ok(ReviewCountsV1 {
            in_flight,
            accepted_today,
            changes_requested_today,
            open_review_issues: 0,
        })
    }

    // #8349: receipts in `[from, to)` of assignments created at most REVIEW_LEAD_DAYS before `from`.
    pub fn project_review_verdicts(
        &self,
        project_id: Uuid,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<(i64, i64)> {
        Ok(self.conn.query_row(
            REVIEW_VERDICTS_SQL,
            params![
                project_id.to_string(),
                stamp(from - Duration::days(REVIEW_LEAD_DAYS)),
                stamp(from),
                stamp(to)
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?)
    }
}

#[cfg(test)]
#[path = "project_issue_counts_tests.rs"]
mod tests;
