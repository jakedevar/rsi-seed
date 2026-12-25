//! #1238 (hub #5907): stream groups. An Issue worker launched for an Issue whose
//! labels name a known stream of work (kanban, harness, desktop, tui, ...) is
//! filed under a `session_groups` row of that stream's name, so the session list
//! can show streams instead of one pile under a single Epic.
//!
//! Display only: a group carries no authority, scope or lead. No schema change:
//! the table, `sessions.group_id` and their accessors are V21 (`labels.rs`).
//! Design: `thoughts/shared/research/2026-11-10-1238-stream-groups-design.md`.

use super::Store;
use crate::error::Result;
use rusqlite::params;
use uuid::Uuid;

/// One named stream and the group color it is shown with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamGroup {
    pub name: &'static str,
    pub color: &'static str,
}

/// Stream table: the first row with a matching Issue label wins, so a topical
/// label beats the cross-cutting `kaizen`. Labels compare case-insensitively.
const STREAMS: &[(StreamGroup, &[&str])] = &[
    (
        StreamGroup {
            name: "kanban",
            color: "#89b4fa",
        },
        &["kanban"],
    ),
    (
        StreamGroup {
            name: "harness",
            color: "#cba6f7",
        },
        &["harness"],
    ),
    (
        StreamGroup {
            name: "desktop",
            color: "#94e2d5",
        },
        &["desktop"],
    ),
    (
        StreamGroup {
            name: "tui",
            color: "#f9e2af",
        },
        &["tui"],
    ),
    (
        StreamGroup {
            name: "gate & queue",
            color: "#fab387",
        },
        &["gate", "queue", "lander", "landing", "merge-queue"],
    ),
    (
        StreamGroup {
            name: "disk",
            color: "#74c7ec",
        },
        &["disk"],
    ),
    (
        StreamGroup {
            name: "codegraph",
            color: "#a6e3a1",
        },
        &["codegraph"],
    ),
    (
        StreamGroup {
            name: "deploy",
            color: "#f38ba8",
        },
        &["deploy"],
    ),
    (
        StreamGroup {
            name: "kaizen",
            color: "#eba0ac",
        },
        &["kaizen"],
    ),
];

/// The stream an Issue with these labels belongs to; `None` is the fallback
/// (no group, the launch behaves as before).
#[must_use]
pub fn stream_for_issue_labels<S: AsRef<str>>(labels: &[S]) -> Option<StreamGroup> {
    STREAMS
        .iter()
        .find(|(_, names)| {
            labels
                .iter()
                .any(|label| names.iter().any(|n| label.as_ref().eq_ignore_ascii_case(n)))
        })
        .map(|(stream, _)| *stream)
}

#[rsid_store_ext::store_ext(StreamGroupStore)]
impl Store {
    /// The `session_groups` row for `stream` in `project_id`, created when it
    /// does not exist. Idempotent: the lookup and the insert run in one
    /// transaction, and a repeat (or a manually created group of the same name)
    /// resolves to the oldest row.
    ///
    /// # Errors
    /// Database failure.
    pub fn find_or_create_stream_group(
        &self,
        project_id: Uuid,
        stream: StreamGroup,
    ) -> Result<Uuid> {
        let tx = self.conn.unchecked_transaction()?;
        let existing: Option<String> = tx
            .query_row(
                "SELECT id FROM session_groups WHERE project_id = ?1 AND name = ?2
                 ORDER BY created_at ASC, id ASC LIMIT 1",
                params![project_id.to_string(), stream.name],
                |row| row.get(0),
            )
            .map(Some)
            .or_else(|error| match error {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(other),
            })?;
        if let Some(id) = existing.as_deref().and_then(|id| Uuid::parse_str(id).ok()) {
            return Ok(id);
        }
        let id = Uuid::new_v4();
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        tx.execute(
            "INSERT INTO session_groups (id, name, description, project_id, color, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
            params![
                id.to_string(),
                stream.name,
                "stream of work (derived from Issue labels at launch)",
                project_id.to_string(),
                stream.color,
                now,
            ],
        )?;
        tx.commit()?;
        Ok(id)
    }

    /// The group an Issue worker bound to `issue_id` is filed under: the stream
    /// named by the Issue's labels, found or created. `Ok(None)` when the Issue
    /// is missing, belongs to another project or maps to no stream (fallback:
    /// no group).
    ///
    /// # Errors
    /// Database failure; the launch caller treats it as no group.
    pub fn issue_worker_stream_group(
        &self,
        project_id: Uuid,
        issue_id: Uuid,
    ) -> Result<Option<Uuid>> {
        let Some(issue) = self.get_issue(issue_id)? else {
            return Ok(None);
        };
        if issue.project_id != project_id {
            return Ok(None);
        }
        match stream_for_issue_labels(&issue.labels) {
            Some(stream) => self
                .find_or_create_stream_group(project_id, stream)
                .map(Some),
            None => Ok(None),
        }
    }
}

#[cfg(test)]
#[path = "stream_groups_tests.rs"]
mod tests;
