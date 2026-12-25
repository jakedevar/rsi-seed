//! #4224: one kaizen Issue per project when the rsid* family grows by more than
//! the crate-size guard's limit inside its window. Same dedupe path as the
//! codegraph health Issue (#2246): the id is a deterministic UUIDv5 of the
//! project, so a replay or a second sweep never files twice, and a closed
//! Issue is the operator's answer and is left alone.

use super::Store;
use crate::error::Result;
use rsi_common::types::NewIssue;
use rsid_store::store::{IssueWriteActor, issue_write_before_commit};
use rusqlite::{Transaction, TransactionBehavior};
use uuid::Uuid;

/// The fixed title the Issue is deduped on.
pub const CRATE_SIZE_GROWTH_TITLE: &str =
    "kaizen: rsid* family code grew by over 10k lines in 7 days";
pub const CRATE_SIZE_GROWTH_LABELS: [&str; 2] = ["kaizen", "crate-size"];

#[must_use]
pub fn crate_size_growth_issue_id(project_id: Uuid) -> Uuid {
    Uuid::new_v5(&project_id, b"crate-size-growth-issue")
}

#[rsid_store_ext::store_ext(CrateSizeGrowthStore)]
impl Store {
    /// File the project's growth Issue unless it already exists (open or
    /// closed). Returns the display number and whether this call created it.
    ///
    /// # Errors
    /// The project does not exist, or a persistence error.
    pub fn file_crate_size_growth_issue(
        &self,
        project_id: Uuid,
        body: &str,
    ) -> Result<(i64, bool)> {
        let issue_id = crate_size_growth_issue_id(project_id);
        if let Some(existing) = self.get_issue(issue_id)? {
            return Ok((existing.display_number, false));
        }
        let new = NewIssue {
            project_id,
            title: CRATE_SIZE_GROWTH_TITLE.to_string(),
            body: body.to_string(),
            priority: None,
            labels: CRATE_SIZE_GROWTH_LABELS
                .iter()
                .map(ToString::to_string)
                .collect(),
            created_by_session_id: None,
            assignee: None,
            idea_id: None,
            source_event_id: None,
            source_finding_ref: None,
        };
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let created = Self::idempotent_issue_in_tx(
            &tx,
            issue_id,
            &new,
            IssueWriteActor::System {
                label: "rsi:crate-size-growth".to_string(),
            },
        )?;
        issue_write_before_commit()?;
        tx.commit()?;
        Ok((created.issue.display_number, true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use rsi_common::types::Project;

    #[test]
    fn growth_issue_is_filed_once_per_project_4224() {
        let store = Store::open_in_memory().unwrap();
        let now = Utc::now();
        let project = Project {
            id: Uuid::new_v4(),
            name: format!("crate-size-{}", Uuid::new_v4()),
            path: None,
            description: None,
            color: Project::DEFAULT_COLOR.to_string(),
            context_files: None,
            created_at: now,
            updated_at: now,
        };
        store.insert_project(&project).unwrap();
        let (number, created) = store
            .file_crate_size_growth_issue(project.id, "first")
            .unwrap();
        assert!(created);
        let (again, created) = store
            .file_crate_size_growth_issue(project.id, "second")
            .unwrap();
        assert!(!created);
        assert_eq!(again, number);
        let issue = store
            .get_issue(crate_size_growth_issue_id(project.id))
            .unwrap()
            .unwrap();
        assert_eq!(issue.title, CRATE_SIZE_GROWTH_TITLE);
        assert!(issue.labels.contains(&"kaizen".to_string()));
        assert_eq!(issue.body, "first");
    }
}
