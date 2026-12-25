//! `AgentQueryFailureSignatures` (#1016): the open Issues of one project that
//! carry known-failure signature blocks. Read-only, no migration.

use super::Store;
use crate::error::{DaemonError, Result};
use rsi_common::agent_failure_signatures::{
    FAILURE_SIGNATURE_BODY_MARKER, FIXED_SIGNATURE_WINDOW_DAYS, FixedSignatureSource,
    SignatureIssueSource, is_fix_sha,
};
use uuid::Uuid;

fn source_of(id: &str, number: i64, status: String, body: String) -> Result<SignatureIssueSource> {
    Ok(SignatureIssueSource {
        issue_id: Uuid::parse_str(id)
            .map_err(|error| DaemonError::Store(format!("invalid Issue id: {error}")))?,
        display_number: u64::try_from(number)
            .map_err(|_| DaemonError::Store("negative Issue display number".into()))?,
        status,
        body,
    })
}

#[rsid_store_ext::store_ext(FailureSignatureStore)]
impl Store {
    /// Open, non-archived Issues of `project_id` whose body carries the
    /// signature fence marker, in display-number order. Closed, cancelled and
    /// archived Issues are never returned, so their records expire live.
    ///
    /// # Errors
    /// A persistence error, or a malformed Issue row.
    pub fn open_failure_signature_issues(
        &self,
        project_id: Uuid,
    ) -> Result<Vec<SignatureIssueSource>> {
        let mut statement = self.conn.prepare(
            "SELECT id, display_number, status, body FROM issues
             WHERE project_id = ?1
               AND status IN ('Open', 'InProgress')
               AND archived_at IS NULL
               AND instr(body, ?2) > 0
             ORDER BY display_number ASC, id ASC",
        )?;
        let rows = statement
            .query_map(
                rusqlite::params![project_id.to_string(), FAILURE_SIGNATURE_BODY_MARKER],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(id, number, status, body)| source_of(&id, number, status, body))
            .collect()
    }

    /// #8191: a landing-closed Issue inside the window, with its fix commit.
    ///
    /// # Errors
    /// A persistence error, or a malformed Issue row.
    pub fn recently_fixed_failure_signature_issues(
        &self,
        project_id: Uuid,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<FixedSignatureSource>> {
        let cutoff = (now - chrono::Duration::days(FIXED_SIGNATURE_WINDOW_DAYS))
            .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        let mut statement = self.conn.prepare(
            "SELECT i.id, i.display_number, i.status, i.body,
                    (SELECT json_extract(e.request_json,'$.note') FROM issue_events e
                      WHERE e.project_id=i.project_id AND e.issue_id=i.id
                        AND e.operation='status_updated'
                      ORDER BY e.sequence DESC LIMIT 1)
             FROM issues i
             WHERE i.project_id = ?1 AND i.status = 'Closed' AND i.archived_at IS NULL
               AND i.closed_at >= ?3 AND instr(i.body, ?2) > 0
             ORDER BY i.display_number ASC, i.id ASC",
        )?;
        let rows = statement
            .query_map(
                rusqlite::params![
                    project_id.to_string(),
                    FAILURE_SIGNATURE_BODY_MARKER,
                    cutoff
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut fixed = Vec::new();
        for (id, number, status, body, note) in rows {
            if let Some(fix_sha) = note.map(|n| n.trim().to_owned()).filter(|n| is_fix_sha(n)) {
                let source = source_of(&id, number, status, body)?;
                fixed.push(FixedSignatureSource { source, fix_sha });
            }
        }
        Ok(fixed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::failure_signature::{FENCE_INFO, digest};
    use rsi_common::types::{IssueStatus, IssueUpdate, NewIssue, Project};

    fn project(store: &Store) -> Uuid {
        let id = Uuid::new_v4();
        let now = chrono::Utc::now();
        store
            .insert_project(&Project {
                id,
                name: "fixed-signatures".into(),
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

    fn issue_with_signature(store: &Store, project_id: Uuid) -> rsi_common::types::Issue {
        let created = store
            .create_issue(&NewIssue {
                project_id,
                title: "qa red".into(),
                body: String::new(),
                priority: None,
                labels: Vec::new(),
                created_by_session_id: None,
                assignee: None,
                idea_id: None,
                source_event_id: None,
                source_finding_ref: None,
            })
            .unwrap();
        let record = serde_json::json!({
            "test_id": "a::b",
            "matcher": {"digest": digest("boom")},
            "issue": created.display_number,
            "class": "regression",
        });
        store
            .update_issue(
                created.id,
                &IssueUpdate {
                    body: Some(format!("```{FENCE_INFO}\n{record}\n```\n")),
                    ..Default::default()
                },
            )
            .unwrap()
    }

    #[test]
    fn a_closed_issue_without_a_fix_commit_note_is_not_offered_as_fixed_8191() {
        let store = Store::open_in_memory().unwrap();
        let project_id = project(&store);
        let issue = issue_with_signature(&store, project_id);
        let now = chrono::Utc::now();
        assert_eq!(
            store
                .open_failure_signature_issues(project_id)
                .unwrap()
                .len(),
            1
        );
        assert!(
            store
                .recently_fixed_failure_signature_issues(project_id, now)
                .unwrap()
                .is_empty()
        );
        store
            .update_issue_status(issue.id, IssueStatus::Closed)
            .unwrap();
        assert!(
            store
                .open_failure_signature_issues(project_id)
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .recently_fixed_failure_signature_issues(project_id, now)
                .unwrap()
                .is_empty()
        );
    }
}
