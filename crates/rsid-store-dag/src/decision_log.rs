use super::Store;
use crate::error::{DaemonError, Result};
use chrono::{SecondsFormat, Utc};
use rsi_common::decision_report::{
    DecisionAnswerWrite, DecisionCandidate, DecisionQuery, DecisionRow, NewDecision,
};
use rusqlite::params;
use uuid::Uuid;

const CANDIDATES_SQL: &str = "SELECT id, display_number, title FROM issues
     WHERE project_id=?1 AND status IN ('Open','InProgress') AND archived_at IS NULL
       AND NOT EXISTS(SELECT 1 FROM json_each(issues.labels)
                      WHERE value IN ('andon','kaizen-overflow'))
     ORDER BY display_number DESC LIMIT 5000";

const ROWS_SQL: &str = "SELECT json_object(
       'project_id', d.project_id,
       'state', json(CASE WHEN ?6 THEN d.state_json END),
       'record', json_object(
         'id', d.id, 'created_at', d.created_at, 'mode', d.mode,
         'holdout', json(CASE WHEN d.holdout THEN 'true' ELSE 'false' END),
         'action', d.action, 'action_issue', i.display_number,
         'model', d.model, 'endpoint', d.endpoint,
         'candidates', json((SELECT json_group_array(json_extract(c.value,'$.number'))
                             FROM json_each(d.state_json,'$.candidates') c)),
         'answer', json(d.answer_json), 'failure', d.failure,
         'outcome', d.outcome, 'outcome_note', d.outcome_note))
     FROM decision_log d LEFT JOIN issues i ON i.id = d.action_issue_id
     WHERE d.kind=?1 AND (?2 IS NULL OR d.created_at >= ?2)
       AND (?3 IS NULL OR d.created_at < ?3)
       AND (NOT ?5 OR d.answer_json IS NOT NULL)
     ORDER BY d.created_at DESC, d.id DESC LIMIT ?4";

const OUTCOMES_SQL: &str = "UPDATE decision_log SET
       outcome = i.status,
       outcome_note = (SELECT json_extract(e.request_json,'$.note') FROM issue_events e
                       WHERE e.project_id = i.project_id AND e.issue_id = i.id
                         AND e.operation = 'status_updated'
                       ORDER BY e.sequence DESC LIMIT 1),
       outcome_at = i.updated_at
     FROM issues i
     WHERE decision_log.kind = ?1 AND decision_log.action = 'filed'
       AND i.id = decision_log.action_issue_id
       AND (decision_log.outcome_at IS NULL OR decision_log.outcome_at <> i.updated_at)";

#[rsid_store_ext::store_ext(DecisionLogStore)]
impl Store {
    /// # Errors
    /// A store read failure.
    pub fn decision_candidates(&self, project_id: Uuid) -> Result<Vec<DecisionCandidate>> {
        let mut statement = self.conn.prepare(CANDIDATES_SQL)?;
        let rows = statement.query_map([project_id.to_string()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        rows.map(|row| {
            let (id, number, title) = row?;
            let id = Uuid::parse_str(&id).map_err(|e| DaemonError::Store(e.to_string()))?;
            Ok(DecisionCandidate { id, number, title })
        })
        .collect()
    }

    // #7218: a replayed idempotency key is not a new decision point.
    /// # Errors
    /// A store read failure.
    pub fn agent_issue_filing_recorded(&self, caller: Uuid, id: Uuid, key: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM issues WHERE id=?1)
                 OR EXISTS(SELECT 1 FROM daemon_settings WHERE key=?2)",
            params![
                id.to_string(),
                format!("agent_issue_dedupe:v1:{caller}:{key}")
            ],
            |row| row.get(0),
        )?)
    }

    // #7218: one row per `(kind, subject_key)`; `None` when the subject already has one.
    /// # Errors
    /// A store write failure.
    pub fn record_decision(&self, new: &NewDecision<'_>) -> Result<Option<Uuid>> {
        let id = Uuid::new_v4();
        let inserted = self.conn.execute(
            "INSERT INTO decision_log
             (id,kind,project_id,subject_key,state_json,state_digest,mode,holdout,action,
              action_issue_id,created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
             ON CONFLICT(kind, subject_key) DO NOTHING",
            params![
                id.to_string(),
                new.kind,
                new.project_id.to_string(),
                new.subject_key,
                new.state.to_json(),
                new.state.digest(),
                new.mode.as_str(),
                new.holdout,
                new.action.as_str(),
                new.action_issue_id.to_string(),
                Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
            ],
        )?;
        Ok((inserted == 1).then_some(id))
    }

    // #7218: the first answer stands.
    /// # Errors
    /// A store write failure.
    pub fn record_decision_answer(&self, id: Uuid, write: &DecisionAnswerWrite<'_>) -> Result<()> {
        let answer = write.answer.ok().map(serde_json::to_string).transpose()?;
        let band = write
            .band
            .map(serde_json::to_value)
            .transpose()?
            .and_then(|value| value.as_str().map(str::to_string));
        self.conn.execute(
            "UPDATE decision_log SET model=?2, endpoint=?3, answer_json=?4, band=?5, failure=?6,
                    latency_ms=?7, input_tokens=?8, cost_usd=?9, answered_at=?10
             WHERE id=?1 AND answered_at IS NULL",
            params![
                id.to_string(),
                write.model,
                write.endpoint,
                answer,
                band,
                write.answer.err(),
                write.latency_ms,
                write.input_tokens,
                write.cost_usd,
                Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
            ],
        )?;
        Ok(())
    }

    // #7218: copies each filed Issue's status and closing note onto its decision rows.
    /// # Errors
    /// A store write failure.
    pub fn refresh_decision_outcomes(&self, kind: &str) -> Result<usize> {
        Ok(self.conn.execute(OUTCOMES_SQL, [kind])?)
    }

    /// # Errors
    /// A store read failure or an unreadable row.
    pub fn decision_rows(&self, query: &DecisionQuery<'_>) -> Result<Vec<DecisionRow>> {
        let instant = |at: chrono::DateTime<Utc>| at.to_rfc3339_opts(SecondsFormat::Nanos, true);
        let mut statement = self.conn.prepare(ROWS_SQL)?;
        let rows = statement.query_map(
            params![
                query.kind,
                query.since.map(instant),
                query.until.map(instant),
                query.limit,
                query.answered_only,
                query.with_state,
            ],
            |row| row.get::<_, String>(0),
        )?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }
}

#[cfg(test)]
#[path = "decision_log_tests.rs"]
mod tests;
