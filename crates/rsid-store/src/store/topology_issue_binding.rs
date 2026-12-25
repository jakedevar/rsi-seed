//! #6093: the Issue a topology session node works on.
//!
//! An `issue-pipeline` style execution names its Issue in `inputs.issue`:
//! at accept the daemon replaces the requested number with a snapshot
//! resolved in the execution's own project (`resolve_issue_input` in
//! `rsid-topology`), the same record its `close_issue` land trusts. A session
//! node of that execution is bound to that Issue while its attempt is live
//! (reserved, launching, running or waiting) and the execution is accepted,
//! running or blocked. The attempt stays live while the node's session is
//! `Completed` and parked on its own scoped_test or wake, so the binding
//! survives that resume; it ends when the attempt or the execution settles,
//! after which the node's result reaches its manager through the execution
//! outcome.
//!
//! #9016: the node can read same-project citations but can publish handoffs only on the input Issue.

use crate::error::Result;
use crate::store::Store;
use rusqlite::{Connection, OptionalExtension};
use uuid::Uuid;

impl Store {
    /// `(project, Issue)` of the live topology attempt `session` is a session
    /// node of, when its execution carries a daemon-resolved `inputs.issue`
    /// snapshot in the execution's project. Read from rows each time; `None`
    /// for any other session, a settled attempt or execution, or an execution
    /// without an Issue input.
    pub(crate) fn live_topology_issue_binding_on(
        conn: &Connection,
        session: Uuid,
    ) -> Result<Option<(Uuid, Uuid)>> {
        let found: Option<(String, String)> = conn
            .query_row(
                "SELECT e.project_id, i.id
                 FROM topology_node_attempts a
                 JOIN topology_executions e ON e.id=a.execution_id
                 JOIN issues i ON i.project_id=e.project_id
                  AND i.display_number=json_extract(e.input_json,'$.issue.display_number')
                 WHERE a.session_id=?1 AND a.node_kind IN ('session','review')
                   AND a.status IN ('reserved','launching','running','waiting')
                   AND e.status IN ('accepted','running','blocked')
                   AND e.input_json IS NOT NULL
                   AND json_type(e.input_json,'$.issue.display_number')='integer'
                   AND json_extract(e.input_json,'$.issue.project_id')=e.project_id
                 ORDER BY a.rowid DESC LIMIT 1",
                [session.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        Ok(found.and_then(|(project, issue)| {
            Some((
                Uuid::parse_str(&project).ok()?,
                Uuid::parse_str(&issue).ok()?,
            ))
        }))
    }
}

#[cfg(test)]
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[path = "topology_issue_binding_tests.rs"]
mod tests;
