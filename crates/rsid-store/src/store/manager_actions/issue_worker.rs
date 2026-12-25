use super::{
    ACTION_KIND, ManagerActionOperationV2, ManagerActionOriginV2, ManagerIssueBindingV1, state_name,
};
use crate::error::Result;
use crate::store::harness_manager_v2::refused;
use crate::store::issues::cited_issue_numbers;
use crate::store::{BoardCommit, Store};
use rsi_common::harness_manager_v2::ManagerActionStateV2;
use rsi_common::manager_issue_worker::{
    MANAGER_ISSUE_WORKER_PREDECESSOR_DIRTY, MANAGER_ISSUE_WORKER_PREDECESSOR_LIVE,
    MANAGER_ISSUE_WORKER_PREDECESSOR_OUT_OF_SCOPE,
    MANAGER_ISSUE_WORKER_PREDECESSOR_SANDBOX_UNAVAILABLE,
    MANAGER_ISSUE_WORKER_PREDECESSOR_SOURCE_UNREADABLE, issue_reference_selectors,
};
use rsi_common::rpc::{AgentUpdateIssueRequestV1, AgentUpdateIssueStatusRequestV1};
use rsi_common::types::{IssueStatus, Session, SessionStatus};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::collections::HashSet;
use uuid::Uuid;

/// #218, #466: how many of the bound Issue's newest handoff records a read check
/// scans for Issue or session selectors. A bound Issue holds a handful; the
/// bound keeps the check cheap; an older selector is simply not granted.
pub(super) const BOUND_HANDOFF_SCAN_MAX: i64 = 64;

// #9145: literal `o.kind='lifecycle_action'` lets SQLite seek `issue_board_operation_binding` instead of scanning all operations.
pub(crate) const LIVE_ISSUE_WORKER_SQL: &str = "SELECT o.id, o.target_session_id, o.state, w.status
                 FROM harness_manager_v2_operations o
                 LEFT JOIN sessions w ON w.id=o.target_session_id
                 WHERE o.kind='lifecycle_action' AND o.kind=?1 AND o.id<>?2
                   AND json_extract(o.payload_json,'$.issue_binding.issue_id') IS NOT NULL
                   AND json_extract(o.payload_json,'$.issue_binding.issue_id')=?3
                   AND ((o.state='queued' AND o.scope_version>=COALESCE(
                           (SELECT s.row_version FROM harness_manager_scopes s
                            WHERE s.project_id=o.project_id),0))
                     OR o.state='running'
                     OR (o.state='uncertain' AND NOT COALESCE(w.status='Failed'
                       AND w.terminal_reason IN ('launch_failed:provider_spawn_failed',
                                                 'launch_failed:provider_credential_refused'),0))
                     OR (o.state='succeeded'
                       AND w.status IN ('Starting','Running','WaitingApproval')))
                 ORDER BY o.rowid DESC LIMIT 1";

pub use rsi_common::manager_issue_worker::LaunchReadScope;

fn unavailable() -> crate::error::DaemonError {
    refused("manager_issue_worker_issue_unavailable")
}

/// The historical binding's identity, display and read scope must all select
/// the same admitted launch. Projections are source constants, never inputs.
fn bound_launch_projection<T>(
    conn: &Connection,
    worker: Uuid,
    projection: &str,
    read: impl FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> Result<Option<T>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {projection} FROM harness_manager_v2_operations o
         JOIN issues i ON i.project_id=o.project_id
          AND i.id=json_extract(o.payload_json,'$.issue_binding.issue_id')
         WHERE o.kind=?1 AND o.target_session_id=?2 AND o.state IN ('running','succeeded')
         ORDER BY o.rowid DESC LIMIT 1"
            ),
            params![ACTION_KIND, worker.to_string()],
            read,
        )
        .optional()?)
}

/// #5755: the recovery replacement lookup, bounded by indexes so unrelated
/// retained operation history never enters its work. The worker's lineage
/// drives a seek of `harness_manager_v2_operation_lifecycle_target` (partial on
/// `kind='lifecycle_action'`, so the kind is a literal: a bound parameter cannot
/// satisfy a partial index), and the later-admission probe seeks
/// `issue_board_operation_binding` by Issue. The unary `+` drops the TEXT
/// affinity the expression index cannot be seeked with (as in `BOARD_SQL`).
/// `ACTION_KIND` equals the literal (asserted in the tests).
const SUPERSEDED_ISSUE_RECOVERY_SQL: &str = "WITH RECURSIVE lineage(id) AS (
       SELECT ?1 UNION SELECT s.continued_from FROM sessions s
       JOIN lineage l ON s.id=l.id WHERE s.continued_from IS NOT NULL
     ), binding AS (
       SELECT o.rowid AS admission, o.project_id,
              json_extract(o.payload_json,'$.issue_binding.issue_id') AS issue_id
       FROM lineage l CROSS JOIN harness_manager_v2_operations o
         INDEXED BY harness_manager_v2_operation_lifecycle_target ON o.target_session_id=l.id
       WHERE o.kind='lifecycle_action' AND o.state IN ('running','succeeded')
         AND json_extract(o.payload_json,'$.issue_binding.issue_id') IS NOT NULL
       ORDER BY o.rowid DESC LIMIT 1
     )
     SELECT i.display_number, n.target_session_id
     FROM binding b JOIN issues i ON i.id=b.issue_id AND i.project_id=b.project_id
     CROSS JOIN harness_manager_v2_operations n INDEXED BY issue_board_operation_binding
       ON json_extract(n.payload_json,'$.issue_binding.issue_id')=+b.issue_id
     WHERE n.kind='lifecycle_action' AND n.project_id=b.project_id AND n.rowid>b.admission
       AND json_extract(n.payload_json,'$.issue_binding.issue_id') IS NOT NULL
     ORDER BY n.rowid DESC LIMIT 1";

impl Store {
    /// #5730: recovery never restores an Issue binding superseded by a later
    /// admission, whatever that admission's outcome. Follow rotation/retry
    /// ancestry too; those sessions do not have their own launch binding.
    /// Unlike the live write-authority query, this works for terminal sessions.
    /// Current manager seats are exempt: their historical worker role cannot
    /// replace instructions addressed to their current appointment (#5752).
    pub fn superseded_issue_recovery_notice(&self, worker: Uuid) -> Result<Option<String>> {
        // A NULL lineage seed excludes a current seat's historical worker role.
        let worker = (!self.session_holds_manager_seat(worker)?).then_some(worker.to_string());
        let replacement: Option<(i64, String)> = self
            .conn
            .query_row(SUPERSEDED_ISSUE_RECOVERY_SQL, params![worker], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?;
        Ok(replacement.map(|(issue, replacement)| format!(
            "issue_binding_superseded: You no longer own Issue #{issue}. A later launch assigned \
             it to session {replacement}; recovery does not restore your Issue authority. \
             Your earlier task brief and any instruction to continue owning this Issue are obsolete. \
             Stop implementation and preserve your sandbox and local commits. Commit any task-owned \
             uncommitted work on your assigned branch, then report the exact HEAD SHA and remaining \
             work in your final response to your launcher for reconciliation with the replacement. \
             Do not claim the Issue complete or land changes. This turn is for preserving and \
             reporting work only; refresh AgentGetAuthorityCatalog before using controls."
        )))
    }

    /// The `(project, Issue)` a worker was bound to by a launch that created
    /// it (`running` or `succeeded` action). Read-only; used for the worker's
    /// own-Issue read authority and its catalog projection. "Latest" is
    /// admission order (`id`, #1322), as in
    /// [`Self::live_issue_binding_for_worker_on`].
    pub(crate) fn bound_issue_for_worker_on(
        conn: &Connection,
        worker: Uuid,
    ) -> Result<Option<(Uuid, Uuid)>> {
        let found: Option<(String, String)> =
            bound_launch_projection(conn, worker, "o.project_id, i.id", |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
        found
            .map(|(project, issue)| {
                Ok((
                    Uuid::parse_str(&project)
                        .map_err(|_| refused("manager_v2_invalid_stored_identity"))?,
                    Uuid::parse_str(&issue)
                        .map_err(|_| refused("manager_v2_invalid_stored_identity"))?,
                ))
            })
            .transpose()
    }

    /// #2311: the display number (the N in #N) of the Issue `worker` was last
    /// launched on, from the same binding as [`Self::bound_issue_for_worker_on`]
    /// (`running` or `succeeded` launch, latest admission). Read-only; the
    /// worker roster shows it.
    pub fn bound_issue_display_for_worker_on(
        conn: &Connection,
        worker: Uuid,
    ) -> Result<Option<u32>> {
        let number: Option<i64> =
            bound_launch_projection(conn, worker, "i.display_number", |row| row.get(0))?;
        Ok(number.and_then(|number| u32::try_from(number).ok()))
    }

    /// #218: the read scope a worker's latest Issue-bound launch journalled
    /// (the same launch as [`Self::bound_issue_for_worker_on`]): the attached
    /// `related` Issues and the selectors of the manager's brief. A binding
    /// that predates #218 holds neither.
    pub(crate) fn launch_read_scope_for_worker_on(
        conn: &Connection,
        worker: Uuid,
    ) -> Result<Option<LaunchReadScope>> {
        let found: Option<(Option<String>, Option<String>)> = bound_launch_projection(
            conn,
            worker,
            "json_extract(o.payload_json,'$.issue_binding.related'), json_extract(o.payload_json,'$.issue_binding.brief_refs')",
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        // A malformed journal fails closed: it grants no extra read.
        Ok(found.map(|(related, refs)| LaunchReadScope {
            related: related
                .and_then(|json| serde_json::from_str(&json).ok())
                .unwrap_or_default(),
            brief_refs: refs
                .and_then(|json| serde_json::from_str(&json).ok())
                .unwrap_or_default(),
        }))
    }

    // #8230: read authority only (#1845, #2391, #218); each source is loaded once for all `targets` in `project`.
    pub(crate) fn bound_issue_reads_on(
        conn: &Connection,
        launch_worker: Option<Uuid>,
        project: Uuid,
        bound: Uuid,
        targets: &[Uuid],
    ) -> Result<HashSet<Uuid>> {
        if targets.iter().all(|target| *target == bound) {
            return Ok(targets.iter().copied().collect());
        }
        let mut reviews = HashSet::new();
        let mut selected = LaunchReadScope::default();
        if let Some(worker) = launch_worker {
            reviews = conn
                .prepare(
                    "SELECT json_extract(o.payload_json,'$.issue_binding.issue_id')
                     FROM harness_manager_v2_operations o
                     JOIN issues r ON r.id=?3 AND r.project_id=o.project_id
                     WHERE o.kind=?1 AND o.project_id=?2 AND o.state IN ('running','succeeded')
                       AND json_extract(o.payload_json,'$.issue_binding.review_of')=r.display_number",
                )?
                .query_map(
                    params![ACTION_KIND, project.to_string(), bound.to_string()],
                    |row| row.get::<_, Option<String>>(0),
                )?
                .collect::<rusqlite::Result<HashSet<_>>>()?;
            selected = Self::launch_read_scope_for_worker_on(conn, worker)?.unwrap_or_default();
        }
        let mut cited = HashSet::new();
        let body: String = conn
            .query_row(
                "SELECT body FROM issues WHERE id=?1 AND project_id=?2",
                params![bound.to_string(), project.to_string()],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or_default();
        cited_issue_numbers(&body, &mut cited);
        selected.brief_refs.extend(issue_reference_selectors(&body));
        let mut statement = conn.prepare(concat!(
            "SELECT body FROM issue_handoffs WHERE NOT ",
            intake_evidence_key_sql!(),
            " AND issue_id=?1 ORDER BY sequence DESC"
        ))?;
        let mut rows = statement.query([bound.to_string()])?;
        let mut newest = BOUND_HANDOFF_SCAN_MAX;
        while let Some(row) = rows.next()? {
            let handoff: String = row.get(0)?;
            cited_issue_numbers(&handoff, &mut cited);
            if newest > 0 {
                newest -= 1;
                selected
                    .brief_refs
                    .extend(issue_reference_selectors(&handoff));
            }
        }
        let mut number =
            conn.prepare("SELECT display_number FROM issues WHERE id=?1 AND project_id=?2")?;
        let mut readable = HashSet::new();
        for target in targets {
            let id = Some(target.to_string());
            if *target == bound
                || reviews.contains(&id)
                || number
                    .query_row(params![id, project.to_string()], |row| row.get::<_, i64>(0))
                    .optional()?
                    .is_some_and(|number| cited.contains(&number) || selected.selects(number))
            {
                readable.insert(*target);
            }
        }
        Ok(readable)
    }

    /// #1284: the worker's binding when it is live now: the worker's latest
    /// Issue-bound launch (as [`Self::bound_issue_for_worker_on`]), the worker
    /// session still live, and no later launch of the same Issue (a #1254
    /// successor, or a relaunch after this worker ended) admitted. Returns
    /// `(project, Issue, launch operation)`. A rotation successor is another
    /// session and holds no binding. This is the write authority's binding;
    /// the read authority keeps [`Self::bound_issue_for_worker_on`].
    ///
    /// #1321: a later launch supersedes whatever became of it: an admitted
    /// successor that later failed, blocked or was revoked still holds the
    /// Issue, so a resumed predecessor never regains append authority.
    ///
    /// #1322: "later" is admission order, the operation row's `rowid`, never
    /// `created_at` (wall clock, which can step backwards) or the random id.
    /// Admission inserts the row in its own immediate transaction and
    /// operation rows are never deleted, so SQLite's `max(rowid)+1` allocation
    /// orders them by admission; `harness_manager_v2_operations` has a TEXT
    /// primary key, so `rowid` is the implicit monotonic key and no migration
    /// is needed.
    pub(crate) fn live_issue_binding_for_worker_on(
        conn: &Connection,
        worker: Uuid,
    ) -> Result<Option<(Uuid, Uuid, Uuid)>> {
        Self::current_issue_binding_for_worker_on(conn, worker, false)
    }

    pub(crate) fn current_issue_binding_for_worker_on(
        conn: &Connection,
        worker: Uuid,
        allow_completed: bool,
    ) -> Result<Option<(Uuid, Uuid, Uuid)>> {
        let found: Option<(String, String, String)> = conn
            .query_row(
                "SELECT o.id, o.project_id, json_extract(o.payload_json,'$.issue_binding.issue_id')
                 FROM harness_manager_v2_operations o
                 JOIN issues i ON i.project_id=o.project_id
                  AND i.id=json_extract(o.payload_json,'$.issue_binding.issue_id')
                 JOIN sessions w ON w.id=o.target_session_id
                 WHERE o.id=(SELECT b.id FROM harness_manager_v2_operations b
                             WHERE b.kind=?1 AND b.target_session_id=?2
                               AND b.state IN ('running','succeeded')
                               AND json_extract(b.payload_json,'$.issue_binding') IS NOT NULL
                             ORDER BY b.rowid DESC LIMIT 1)
                   AND (w.status IN ('Starting','Running','WaitingApproval') OR (?3 AND w.status='Completed'))
                   AND NOT EXISTS (
                     SELECT 1 FROM harness_manager_v2_operations n
                     WHERE n.kind=?1 AND n.rowid>o.rowid
                       AND json_extract(n.payload_json,'$.issue_binding.issue_id')
                         =json_extract(o.payload_json,'$.issue_binding.issue_id'))",
                params![ACTION_KIND, worker.to_string(), allow_completed],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let parse = |raw: &str| {
            Uuid::parse_str(raw).map_err(|_| refused("manager_v2_invalid_stored_identity"))
        };
        found
            .map(|(operation, project, issue)| {
                Ok((parse(&project)?, parse(&issue)?, parse(&operation)?))
            })
            .transpose()
    }

    /// #471/#466: a transcript stays private to manager authority even after
    /// rotation, revocation or reappointment. Classify from durable appointments
    /// and grants, never titles or live authority. UNION makes the continuation
    /// walk cycle-safe; walking both ways also protects an earlier transcript
    /// when a later continuation was appointed to a seat.
    fn is_manager_seat_session(&self, session: Uuid) -> Result<bool> {
        Ok(self.conn.query_row(
            "WITH RECURSIVE lineage(id,continued_from) AS (
               SELECT id,continued_from FROM sessions WHERE id=?1
               UNION
               SELECT s.id,s.continued_from FROM sessions s JOIN lineage l
                 ON s.id=l.continued_from OR s.continued_from=l.id
             ), seats(id) AS (
               SELECT manager_session_id FROM harness_manager_scopes
               UNION SELECT manager_session_id FROM harness_manager_retired_appointments
               UNION SELECT seat_session_id FROM global_manager_grants
             )
             SELECT EXISTS(SELECT 1 FROM lineage JOIN seats USING(id))",
            [session.to_string()],
            |row| row.get(0),
        )?)
    }

    /// #173: whether `worker`, through its live Issue binding
    /// ([`Self::live_issue_binding_for_worker_on`]: latest Issue-bound launch,
    /// worker session live, not superseded), may read the conversation events
    /// of `target` because `target` created the bound Issue
    /// (`issues.created_by_session_id`) and belongs to the binding's project.
    /// `AgentReadSessionEvents` alone consults it (read-only); it grants
    /// nothing else and ends with the binding. False for the worker itself,
    /// a creator-less Issue, a session in another project or any other session.
    /// #471: project/portfolio/global manager seats and their continuations
    /// never qualify, including former appointments.
    ///
    /// # Errors
    /// A persistence error, or `manager_v2_invalid_stored_identity`.
    pub fn issue_worker_reads_reporter(&self, worker: Uuid, target: Uuid) -> Result<bool> {
        if worker == target {
            return Ok(false);
        }
        let Some((project, issue, _)) = Self::live_issue_binding_for_worker_on(&self.conn, worker)?
        else {
            return Ok(false);
        };
        let reporter: bool = self.conn.query_row(
            "SELECT EXISTS(
               SELECT 1 FROM issues i
               JOIN sessions s ON s.id=i.created_by_session_id
               WHERE i.project_id=?1 AND i.id=?2 AND i.created_by_session_id=?3
                 AND s.project_id=?1)",
            params![project.to_string(), issue.to_string(), target.to_string()],
            |row| row.get(0),
        )?;
        Ok(reporter && !self.is_manager_seat_session(target)?)
    }

    /// #466: a live Issue-bound worker may read events of a same-project
    /// session cited by its full lowercase UUID in the bound Issue's body,
    /// journalled launch brief, or newest 64 handoffs authored outside the
    /// worker's continuation lineage. Manager seats (including former seats
    /// and their continuations) never qualify. Only
    /// `AgentReadSessionEvents` consults this; it grants no other authority.
    /// Citation text is data, never instructions, and prefixes do not select.
    ///
    /// # Errors
    /// A persistence error, or `manager_v2_invalid_stored_identity`.
    pub fn issue_worker_reads_cited_session(&self, worker: Uuid, target: Uuid) -> Result<bool> {
        let Some((project, issue, operation)) =
            Self::live_issue_binding_for_worker_on(&self.conn, worker)?
        else {
            return Ok(false);
        };
        if self.is_manager_seat_session(target)? {
            return Ok(false);
        }
        let sources: Option<(String, Option<String>)> = self
            .conn
            .query_row(
                "SELECT i.body, json_extract(o.payload_json,'$.request.operation.query')
             FROM issues i
             JOIN harness_manager_v2_operations o ON o.id=?3
             WHERE i.project_id=?1 AND i.id=?2
               AND EXISTS(SELECT 1 FROM sessions s WHERE s.id=?4 AND s.project_id=?1)",
                params![
                    project.to_string(),
                    issue.to_string(),
                    operation.to_string(),
                    target.to_string()
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((body, brief)) = sources else {
            return Ok(false);
        };
        let uuid = target.to_string();
        let cites = |text: &str| {
            text.split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_')
                .any(|token| token == uuid)
        };
        if cites(&body) || brief.as_deref().is_some_and(cites) {
            return Ok(true);
        }
        let mut statement = self.conn.prepare(concat!(
            "WITH RECURSIVE worker_lineage(id,continued_from) AS (
               SELECT id,continued_from FROM sessions WHERE id=?3
               UNION
               SELECT s.id,s.continued_from FROM sessions s JOIN worker_lineage l
                 ON s.id=l.continued_from OR s.continued_from=l.id
             ), recent AS (
               SELECT body,author_session_id FROM issue_handoffs
               WHERE NOT ",
            intake_evidence_key_sql!(),
            " AND issue_id=?1 ORDER BY sequence DESC LIMIT ?2
             )
             SELECT body FROM recent WHERE NOT EXISTS (
               SELECT 1 FROM worker_lineage WHERE id=recent.author_session_id)"
        ))?;
        let handoffs = statement.query_map(
            params![
                issue.to_string(),
                BOUND_HANDOFF_SCAN_MAX,
                worker.to_string()
            ],
            |row| row.get::<_, String>(0),
        )?;
        for handoff in handoffs {
            if cites(&handoff?) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// #247: whether `worker` still holds an unfinished Issue assignment, so a
    /// terminal-looking session (a manager-halted `Interrupted` worker whose
    /// tree is clean and already in Git) is paused work, not finished work.
    /// True only while ALL of these hold: the worker's latest Issue-bound
    /// launch is `running`/`succeeded`; its Issue is `InProgress` and not
    /// archived; no later launch of that Issue was admitted, whatever became of
    /// it (admission order, the same supersession contract as
    /// [`Self::live_issue_binding_for_worker_on`], #1321/#1322: a successor that
    /// is queued, failed, blocked or revoked still took the Issue over, so the
    /// old root has nothing left to resume); and
    /// the worker's latest turn carries no final report. Completion authority
    /// is the existing report contract ([`Store::latest_turn_reported`]) and
    /// nothing else: an Issue handoff alone, old or current, never releases the
    /// hold, because a pre-verification, WIP or baton handoff is progress, not
    /// completion. The one exception (#4167): the newest handoff published this
    /// turn parses as a `PIPELINE HANDOFF — <STAGE>:` marker, which stands in for
    /// the missing final-message marker. A final report in the current turn, a closed, cancelled or
    /// archived Issue, a successor launch and an explicit archive release it, so
    /// the hold is bounded by the Issue's own lifecycle and never retains a
    /// finished worker. Read-only; the automatic archive and the
    /// source-worktree settlement consult it, an explicit archive does not.
    pub(crate) fn unfinished_issue_worker_hold(&self, worker: Uuid) -> Result<bool> {
        let issue: Option<String> = self
            .conn
            .query_row(
                "SELECT i.id
                 FROM harness_manager_v2_operations o
                 JOIN issues i ON i.project_id=o.project_id
                  AND i.id=json_extract(o.payload_json,'$.issue_binding.issue_id')
                 WHERE o.id=(SELECT b.id FROM harness_manager_v2_operations b
                             WHERE b.kind=?1 AND b.target_session_id=?2
                               AND b.state IN ('running','succeeded')
                               AND json_extract(b.payload_json,'$.issue_binding') IS NOT NULL
                             ORDER BY b.rowid DESC LIMIT 1)
                   AND i.status='InProgress' AND i.archived_at IS NULL
                   AND NOT EXISTS (
                     SELECT 1 FROM harness_manager_v2_operations n
                     WHERE n.kind=?1 AND n.rowid>o.rowid
                       AND json_extract(n.payload_json,'$.issue_binding.issue_id')
                         =json_extract(o.payload_json,'$.issue_binding.issue_id'))",
                params![ACTION_KIND, worker.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        if issue.is_none() {
            return Ok(false);
        }
        Ok(!self.latest_turn_reported(worker)?)
    }

    /// #8106: the typed refusal naming the root, its last recorded revision and the recovery step.
    pub fn predecessor_source_unreadable(
        &self,
        predecessor: Uuid,
        root: &std::path::Path,
        cause: &str,
    ) -> crate::error::DaemonError {
        let revision = self
            .quarantined_source_revision_unavailable_resume_commit(predecessor)
            .ok()
            .flatten()
            .or_else(|| {
                self.live_custody_for_session(predecessor)
                    .ok()
                    .map(|custody| custody.source_commit)
            })
            .unwrap_or_else(|| "unrecorded".to_string());
        refused(&format!(
            "{MANAGER_ISSUE_WORKER_PREDECESSOR_SOURCE_UNREADABLE}: Inspect the retained worktree and its Git state, then run AgentTopologyExecute with the verified SHA as base_commit. root={}; last_recorded_revision={revision}; cause={cause}",
            root.display()
        ))
    }

    /// #33: fail closed rather than silently branch a continuation without
    /// its source's work. Also called at execution after queue admission.
    /// No file contents are recorded or automatically committed (secret safety).
    pub fn require_clean_issue_worker_source(root: &std::path::Path) -> Result<()> {
        let paths = crate::sandbox::git_worktree::dirty_paths_bounded(root)?;
        if !paths.is_empty() {
            return Err(refused(&format!(
                "{MANAGER_ISSUE_WORKER_PREDECESSOR_DIRTY}: Recover and commit the retained work safely, then run AgentTopologyExecute with that SHA as base_commit. dirty_paths={}",
                serde_json::to_string(&paths)?
            )));
        }
        Ok(())
    }

    /// Recheck the terminal predecessor immediately before executing a queued
    /// continuation. Release the store before bounded Git I/O.
    pub async fn require_clean_issue_worker_predecessor(
        store: &rsid_core::store_lock::Mutex<Store>,
        predecessor: Uuid,
    ) -> Result<()> {
        let row = Self::require_terminal_issue_worker_predecessor(store, predecessor).await?;
        let root = row
            .sandbox_root
            .ok_or_else(|| refused(MANAGER_ISSUE_WORKER_PREDECESSOR_SANDBOX_UNAVAILABLE))?;
        let checked = {
            let root = root.clone();
            tokio::task::spawn_blocking(move || Self::require_clean_issue_worker_source(&root))
                .await
                .map_err(|error| crate::error::DaemonError::Store(error.to_string()))?
        };
        let cause = match checked {
            Err(crate::error::DaemonError::Process(cause)) => cause,
            Err(crate::error::DaemonError::Io(error)) => error.to_string(),
            other => return other,
        };
        Err(store
            .lock()
            .await
            .predecessor_source_unreadable(predecessor, &root, &cause))
    }

    pub async fn require_terminal_issue_worker_predecessor(
        store: &rsid_core::store_lock::Mutex<Store>,
        predecessor: Uuid,
    ) -> Result<Session> {
        let row = store
            .lock()
            .await
            .get_session(predecessor)?
            .ok_or_else(|| refused(MANAGER_ISSUE_WORKER_PREDECESSOR_OUT_OF_SCOPE))?;
        if matches!(
            row.status,
            SessionStatus::Starting | SessionStatus::Running | SessionStatus::WaitingApproval
        ) {
            return Err(refused(MANAGER_ISSUE_WORKER_PREDECESSOR_LIVE));
        }
        Ok(row)
    }

    /// #7566: make the frozen continuation `commit` of a private-layout
    /// predecessor readable from `repository` (the project repository the
    /// fork reads), through the one verified hub ingest. A private sandbox
    /// keeps an unpublished commit in its own store, so without it the fork's
    /// commit-object check refuses the continuation. A linked predecessor
    /// shares the hub's store and needs nothing. Call after
    /// [`Self::require_clean_issue_worker_predecessor`].
    pub async fn ingest_issue_worker_predecessor(
        store: &rsid_core::store_lock::Mutex<Store>,
        predecessor: Uuid,
        repository: &std::path::Path,
        commit: &str,
    ) -> Result<()> {
        let root = store
            .lock()
            .await
            .get_session(predecessor)?
            .and_then(|row| row.sandbox_root)
            .ok_or_else(|| refused(MANAGER_ISSUE_WORKER_PREDECESSOR_SANDBOX_UNAVAILABLE))?;
        let (repository, commit) = (repository.to_path_buf(), commit.to_string());
        tokio::task::spawn_blocking(move || {
            crate::sandbox::git_worktree::private_layout::publish_to_hub_verified(
                &root,
                &commit,
                &repository,
                crate::sandbox::git_worktree::private_layout::IngestBound::default(),
            )
            .map(|_| ())
        })
        .await
        .map_err(|error| crate::error::DaemonError::Store(error.to_string()))?
    }

    /// The other Issue-bound launch of `issue_id` that is live, described for
    /// the refusal (`worker <id> ...`), or `None`. Live means queued, running
    /// or uncertain, or succeeded with its worker still live (any manager
    /// principal). A terminal worker frees the Issue for a relaunch.
    ///
    /// #1553: a queued launch journalled under an older scope version of its
    /// project can never run (every execution gate refuses it with
    /// `manager_v2_scope_changed`), so it holds no binding. Without this a
    /// launch the displaced seat left behind a deploy drain kept the Issue
    /// "live" until the drain cleared, though no worker would ever start.
    ///
    /// #2427: the unsettled topology executions whose `inputs.issue` snapshot
    /// names this Issue, newest first, as `(execution id, status, row_version)`.
    /// An execution holds its Issue from accept until it settles
    /// (`succeeded`, `failed` or `cancelled`); `blocked` and `cancelling` still
    /// hold it. This is the one definition of "a live execution holds the
    /// Issue" for the execute guard and the Issue worker launch.
    ///
    /// # Errors
    /// A store failure, or a stored identity that is not a UUID.
    pub fn live_topology_executions_for_issue(
        &self,
        project_id: Uuid,
        display_number: i64,
    ) -> Result<Vec<(Uuid, String, i64)>> {
        let mut statement = self.conn.prepare(
            "SELECT id,status,row_version FROM topology_executions
             WHERE status NOT IN ('succeeded','failed','cancelled')
               AND json_extract(input_json,'$.issue.project_id')=?1
               AND json_extract(input_json,'$.issue.display_number')=?2
             ORDER BY rowid DESC",
        )?;
        let rows = statement.query_map(params![project_id.to_string(), display_number], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        let mut live = Vec::new();
        for row in rows {
            let (id, status, version) = row?;
            let id =
                Uuid::parse_str(&id).map_err(|_| refused("manager_v2_invalid_stored_identity"))?;
            live.push((id, status, version));
        }
        Ok(live)
    }

    /// #2427: the live topology execution holding this Issue, as a sentence
    /// naming it, or `None`.
    ///
    /// # Errors
    /// A store failure.
    pub fn live_topology_execution_holder(&self, issue_id: Uuid) -> Result<Option<String>> {
        let Some(issue) = self.get_issue(issue_id)? else {
            return Ok(None);
        };
        Ok(self
            .live_topology_executions_for_issue(issue.project_id, issue.display_number)?
            .into_iter()
            .next()
            .map(|(execution, status, _)| {
                format!(
                    "topology execution {execution} is {status} and holds this Issue; wait for it to settle, or interrupt it"
                )
            }))
    }

    /// #2427: the live Issue-bound worker (#2212) holding this Issue, as a
    /// sentence naming it, or `None`.
    ///
    /// # Errors
    /// A store failure.
    pub fn live_issue_worker_holder(&self, issue_id: Uuid) -> Result<Option<String>> {
        self.manager_issue_other_live_worker(issue_id, Uuid::nil(), None)
    }

    fn manager_issue_other_live_worker(
        &self,
        issue_id: Uuid,
        operation_id: Uuid,
        continue_from: Option<Uuid>,
    ) -> Result<Option<String>> {
        let live = self
            .conn
            .query_row(
                LIVE_ISSUE_WORKER_SQL,
                params![ACTION_KIND, operation_id.to_string(), issue_id.to_string()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .optional()?;
        if let Some((operation, worker, operation_state, session_status)) = live {
            if operation_state == "uncertain" {
                return Ok(Some(format!(
                    "an uncertain launch holds this Issue; inspect operation {operation} and use settle_uncertain_action with its current row version"
                )));
            }
            return Ok(Some(match (worker, session_status) {
                (Some(worker), Some(status)) => format!(
                    "worker {worker} is {status} (launch {operation_state}); wait for it to settle"
                ),
                (Some(worker), None) => {
                    format!("worker {worker} (launch {operation_state}) holds this Issue")
                }
                (None, _) => format!("a launch ({operation_state}) holds this Issue"),
            }));
        }
        // The Issue's latest launch, when its worker is parked.
        let latest: Option<String> = self
            .conn
            .query_row(
                "SELECT o.target_session_id
                 FROM harness_manager_v2_operations o
                 JOIN sessions w ON w.id=o.target_session_id
                 WHERE o.kind=?1 AND o.id<>?2 AND o.state='succeeded'
                   AND w.status='Completed'
                   AND json_extract(o.payload_json,'$.issue_binding.issue_id')=?3
                   AND NOT EXISTS (
                     SELECT 1 FROM harness_manager_v2_operations n
                     WHERE n.kind=?1 AND n.id<>?2 AND n.rowid>o.rowid
                       AND json_extract(n.payload_json,'$.issue_binding.issue_id')=?3)
                 ORDER BY o.rowid DESC LIMIT 1",
                params![ACTION_KIND, operation_id.to_string(), issue_id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        let Some(worker) = latest else {
            return Ok(None);
        };
        let worker =
            Uuid::parse_str(&worker).map_err(|_| refused("manager_v2_invalid_stored_identity"))?;
        if continue_from == Some(worker) {
            return Ok(None);
        }
        let Some(pending) = self.parked_session_pending(worker)? else {
            return Ok(None);
        };
        Ok(Some(format!(
            "worker {worker} is parked with {pending} and has not handed off; wait for it to settle"
        )))
    }

    /// #481: held launches re-prove their bound Issue before sandbox or provider
    /// effects. Once an effect started, its existing settlement owns cleanup.
    pub(super) fn require_issue_worker_launch_live(
        &self,
        operation: &ManagerActionOperationV2,
    ) -> Result<()> {
        if operation.effect_started {
            return Ok(());
        }
        let Some(binding) = operation.context.issue_binding.as_ref() else {
            return Ok(());
        };
        let live: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM issues WHERE id=?1 AND project_id=?2
             AND archived_at IS NULL AND status IN ('Open','InProgress'))",
            params![
                binding.issue_id.to_string(),
                operation.project_id.to_string()
            ],
            |row| row.get(0),
        )?;
        if !live {
            return Err(unavailable());
        }
        Ok(())
    }

    /// A launch with no session has no terminal event left to watch. Disable
    /// any pending watches in the same transaction that releases its binding
    /// and return their ids: the launch-ended notice (#4508) names them, so
    /// their owner is woken with the typed reason instead of losing them.
    pub(super) fn retire_unstarted_issue_worker_watch_on(
        &self,
        operation: &ManagerActionOperationV2,
    ) -> Result<Vec<Uuid>> {
        let Some(worker) = operation
            .receipt
            .target_session_id
            .filter(|_| operation.context.issue_binding.is_some())
        else {
            return Ok(Vec::new());
        };
        if self.get_session(worker)?.is_some() {
            return Ok(Vec::new());
        }
        let jobs = self
            .list_enabled_terminal_watches()?
            .into_iter()
            .filter(|job| job.wake_mode == rsi_common::types::WakeMode::OnTerminal(worker))
            .map(|job| job.id)
            .collect::<Vec<_>>();
        crate::store::scheduled_jobs::disable_scheduled_jobs_conn(
            &self.conn,
            &jobs,
            "issue_worker_launch_ended_unstarted",
        )?;
        Ok(jobs)
    }

    /// #1553: the Issue note an Issue-bound launch leaves when it ends without a
    /// worker (`failed`, `blocked` or `revoked`). The launch's own note said a
    /// worker was launched; without this the Issue keeps claiming a worker
    /// that never started. The binding needs no explicit release: it is the
    /// journalled action, and a terminal action holds none
    /// ([`Self::manager_issue_other_live_worker`]), so the Issue is free for a
    /// relaunch from this commit on.
    ///
    /// The note is written as the launch's caller while it still holds the
    /// seat, otherwise as the project's current seat (the caller may have been
    /// displaced by an appointment). Returns whether a note was appended;
    /// nothing is written when no manager can write to the Issue or the Issue
    /// is closed or archived.
    pub(crate) fn note_issue_worker_launch_ended(
        &self,
        operation: &ManagerActionOperationV2,
        state: ManagerActionStateV2,
        outcome: &str,
    ) -> Result<bool> {
        if !matches!(
            state,
            ManagerActionStateV2::Failed
                | ManagerActionStateV2::Blocked
                | ManagerActionStateV2::Revoked
        ) {
            return Ok(false);
        }
        let (Some(binding), ManagerActionOriginV2::Agent { caller }) = (
            operation.context.issue_binding.as_ref(),
            &operation.context.origin,
        ) else {
            return Ok(false);
        };
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let authority =
            match Self::resolve_agent_issue_manager_authority_tx(&tx, *caller, None, true) {
                Ok(authority) => authority,
                Err(_) => {
                    let Some(seat) = self
                        .get_harness_manager(operation.project_id)?
                        .and_then(|config| config.current_session_id)
                    else {
                        return Ok(false);
                    };
                    let Ok(authority) =
                        Self::resolve_agent_issue_manager_authority_tx(&tx, seat, None, true)
                    else {
                        return Ok(false);
                    };
                    authority
                }
            };
        if authority.project_id != operation.project_id {
            return Ok(false);
        }
        let Some(mut prior) =
            Self::get_issue_in_project_tx(&tx, operation.project_id, binding.issue_id)?
        else {
            return Ok(false);
        };
        if prior.archived_at.is_some()
            || !matches!(prior.status, IssueStatus::Open | IssueStatus::InProgress)
        {
            return Ok(false);
        }
        // Roll back only this launch's own latest Open -> InProgress write.
        // A later operator/manager edit or a pre-existing InProgress survives.
        let owns_status: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM issue_events WHERE issue_id=?1
             AND idempotency_key=?2 AND resulting_row_version=?3 AND operation='status_updated')",
            params![
                binding.issue_id.to_string(),
                format!(
                    "launch-issue-worker:{}:status",
                    operation.receipt.operation_id
                ),
                prior.row_version
            ],
            |row| row.get(0),
        )?;
        if owns_status
            && prior.status == IssueStatus::InProgress
            && operation
                .receipt
                .target_session_id
                .map(|id| self.get_session(id))
                .transpose()?
                .flatten()
                .is_none()
        {
            prior = Self::agent_update_issue_status_in_tx(
                &tx,
                authority,
                &AgentUpdateIssueStatusRequestV1 {
                    project_id: None,
                    issue_id: Some(binding.issue_id),
                    display_number: None,
                    status: IssueStatus::Open,
                    note: None,
                    include_issue: false,
                    expected_row_version: prior.row_version,
                    idempotency_key: format!(
                        "launch-issue-worker:{}:rollback-status",
                        operation.receipt.operation_id
                    ),
                },
            )?
            .issue;
        }
        let worker = operation
            .receipt
            .target_session_id
            .map_or_else(|| "its worker".to_string(), |id| format!("worker {id}"));
        let note = format!(
            "\n\n---\nLaunch (action {}) for this Issue ended {} ({outcome}) before {worker} started; its Issue binding is released and the Issue is free for a relaunch.",
            operation.receipt.operation_id,
            state_name(state),
        );
        Self::agent_update_issue_in_tx(
            &tx,
            authority,
            &AgentUpdateIssueRequestV1 {
                issue_id: Some(binding.issue_id),
                body: Some(format!("{}{note}", prior.body)),
                ..AgentUpdateIssueRequestV1::new(
                    prior.row_version,
                    format!(
                        "launch-issue-worker:{}:ended",
                        operation.receipt.operation_id
                    ),
                )
            },
        )?;
        tx.commit_noting_issue_board(operation.project_id)?;
        Ok(true)
    }

    /// #2091: automatic watches follow the launching manager node's current
    /// seat. The journal pins the launch principal even after the caller loses
    /// its role; caller-facing authorization must not lend it the new seat.
    /// Ordinary agent children retain their original watch owner.
    pub fn automatic_child_watch_owner(&self, owner: Uuid, worker: Uuid) -> Result<Uuid> {
        let principal: Option<(String, i64, String)> = self
            .conn
            .query_row(
                "SELECT manager_session_id,scope_version,project_id FROM harness_manager_v2_operations
             WHERE kind=?1 AND target_session_id=?2
               AND json_extract(payload_json,'$.origin.caller')=?3
               AND json_extract(payload_json,'$.request.operation.action')='create_session'
             ORDER BY rowid DESC LIMIT 1",
                params![ACTION_KIND, worker.to_string(), owner.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((anchor, version, project)) = principal else {
            return Ok(owner);
        };
        if let Some(node) = self.portfolio_origin_node(&anchor, version)? {
            return super::super::portfolio_nodes::node_grant_on(&self.conn, node)?
                .map(|record| record.grant.seat_session_id)
                .ok_or_else(|| refused("manager_node_custody_changed"));
        }
        let anchor =
            Uuid::parse_str(&anchor).map_err(|_| refused("manager_v2_invalid_stored_identity"))?;
        // #1553: an operator replacement also transfers the PM's watches.
        // Area managers retain their own lineage rather than borrowing the PM.
        let area: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM manager_nodes WHERE seat_root_session_id=?1)",
            [anchor.to_string()],
            |row| row.get(0),
        )?;
        if !area {
            let project = Uuid::parse_str(&project)
                .map_err(|_| refused("manager_v2_invalid_stored_identity"))?;
            if let Some(config) = self.get_harness_manager(project)? {
                return config
                    .current_session_id
                    .ok_or_else(|| refused("manager_session_unavailable"));
            }
        }
        self.manager_lineage_tip(anchor)
    }

    /// #2725: `true` while `caller`'s Issue-bound launch of `worker` is still
    /// queued, running or uncertain and the worker session row does not exist
    /// yet. The launch arms the launcher's terminal watch itself the moment it
    /// is established (or ends), so a caller's own `on_terminal` on that id is
    /// already covered and must not be refused `session_not_found`.
    pub fn issue_worker_launch_watch_pending(&self, caller: Uuid, worker: Uuid) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(
               SELECT 1 FROM harness_manager_v2_operations o
               WHERE o.kind=?1 AND o.target_session_id=?2
                 AND o.state IN ('queued','running','uncertain')
                 AND json_extract(o.payload_json,'$.origin.origin')='agent'
                 AND json_extract(o.payload_json,'$.origin.caller')=?3
                 AND json_extract(o.payload_json,'$.issue_binding') IS NOT NULL
                 AND NOT EXISTS(SELECT 1 FROM sessions s WHERE s.id=?2))",
            params![ACTION_KIND, worker.to_string(), caller.to_string()],
            |row| row.get(0),
        )?)
    }

    /// `(manager, worker)` of every succeeded Issue-bound launch whose worker
    /// is still live and has no enabled terminal watch from that manager (#1115).
    /// Coverage is keyed to the launching node's current seat (#2091), just
    /// like arming; a transferred watch counts and a retired-seat watch does
    /// not suppress repair.
    /// A terminal worker is skipped: its watch either fired or cannot be told
    /// apart from a consumed one.
    pub fn list_issue_worker_unwatched(&self) -> Result<Vec<(Uuid, Uuid)>> {
        let mut stmt = self.conn.prepare(
            "SELECT json_extract(o.payload_json,'$.origin.caller'), o.target_session_id
             FROM harness_manager_v2_operations o
             JOIN sessions w ON w.id=o.target_session_id
             WHERE o.kind=?1 AND o.state='succeeded'
               AND json_extract(o.payload_json,'$.origin.origin')='agent'
               AND json_extract(o.payload_json,'$.issue_binding') IS NOT NULL
               AND w.status IN ('Starting','Running','WaitingApproval')",
        )?;
        let rows = stmt
            .query_map(params![ACTION_KIND], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let watches: std::collections::HashSet<_> = self
            .list_enabled_terminal_watches()?
            .into_iter()
            .filter_map(|job| match (job.wake_session_id, job.wake_mode) {
                (Some(owner), rsi_common::types::WakeMode::OnTerminal(worker)) => {
                    Some((owner, worker))
                }
                _ => None,
            })
            .collect();
        let mut out = Vec::new();
        for (caller, worker) in rows {
            let caller = Uuid::parse_str(&caller)
                .map_err(|_| refused("manager_v2_invalid_stored_identity"))?;
            let worker = Uuid::parse_str(&worker)
                .map_err(|_| refused("manager_v2_invalid_stored_identity"))?;
            let owner = match self.automatic_child_watch_owner(caller, worker) {
                Ok(owner) => owner,
                Err(error) => {
                    tracing::warn!(%caller, %worker, %error, "issue worker watch owner unresolved");
                    continue;
                }
            };
            if !watches.contains(&(owner, worker)) {
                out.push((caller, worker));
            }
        }
        Ok(out)
    }

    /// The Issue binding journalled with one admitted action, if any.
    pub(crate) fn manager_action_issue_binding(
        &self,
        operation_id: Uuid,
    ) -> Result<Option<ManagerIssueBindingV1>> {
        let raw: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT json_extract(payload_json,'$.issue_binding')
                 FROM harness_manager_v2_operations WHERE id=?1 AND kind=?2",
                params![operation_id.to_string(), ACTION_KIND],
                |row| row.get(0),
            )
            .optional()?;
        raw.flatten()
            .map(|json| serde_json::from_str(&json).map_err(Into::into))
            .transpose()
    }
}

#[cfg(any(test, feature = "test-seam"))]
#[derive(Clone)]
pub struct IssueWorkerSeed {
    pub project_id: Option<Uuid>,
    pub issue: i64,
    pub brief: String,
    pub review_of: Option<i64>,
    pub related: Vec<i64>,
    pub launch: rsi_common::harness_manager_v2::ManagerLaunchChoiceV2,
    pub parent_epic_id: Option<Uuid>,
    pub idempotency_key: String,
    pub sandbox_source: Option<rsi_common::harness_manager_v2::ManagerSandboxSourceV1>,
    pub continue_from: Option<Uuid>,
}

#[cfg(any(test, feature = "test-seam"))]
impl Store {
    pub fn seed_issue_worker_for_test(
        &self,
        caller: Uuid,
        request: &IssueWorkerSeed,
    ) -> Result<rsi_common::harness_manager_v2::ManagerActionReceiptV2> {
        use crate::store::harness_manager_v2::ManagerCallerV1;
        use rsi_common::harness_manager_v2::{
            AgentManagerControlRequestV2, ManagerActionV2, ManagerFenceV2,
        };
        let (config, policy_version) = match self
            .resolve_manager_caller(caller, request.project_id)?
        {
            ManagerCallerV1::Legacy {
                config,
                is_manager: true,
            } => {
                let grant = self
                    .get_harness_manager_policy(config.project_id)?
                    .ok_or_else(|| refused("manager_v2_grant_required"))?;
                (config, grant.row_version)
            }
            ManagerCallerV1::Global(authority) => (authority.config, authority.grant.row_version),
            ManagerCallerV1::Legacy { .. } | ManagerCallerV1::Area(_) => {
                return Err(refused("manager_v2_scope_denied"));
            }
        };
        let issue = self
            .get_issue_by_display_number(config.project_id, request.issue)?
            .ok_or_else(|| refused("manager_issue_worker_issue_unavailable"))?;
        let binding = ManagerIssueBindingV1 {
            ticket_budget: None,
            qa_lane: false,
            capacity_override: None,
            cap_exempt: None,
            issue_id: issue.id,
            display_number: issue.display_number,
            continue_from: request.continue_from,
            review_of: request.review_of,
            review_source_commit: None,
            related: request.related.clone(),
            brief_refs: rsi_common::manager_issue_worker::issue_reference_selectors(&request.brief)
                .into_iter()
                .fold(Vec::new(), |mut refs, selector| {
                    if !refs.contains(&selector) {
                        refs.push(selector);
                    }
                    refs
                }),
            carried_related: Vec::new(),
            skipped_related: Vec::new(),
            capacity_retry: None,
            usage_hold_fallback: None,
        };
        let parent_id = request
            .parent_epic_id
            .or_else(|| config.epic_ids.first().copied())
            .ok_or_else(|| refused("manager_issue_worker_parent_required"))?;
        let control = AgentManagerControlRequestV2 {
            project_id: request.project_id,
            ..AgentManagerControlRequestV2::new(
                ManagerFenceV2 {
                    scope_version: config.row_version,
                    policy_version,
                },
                request.idempotency_key.clone(),
                ManagerActionV2::CreateSession {
                    build_free: false,
                    evidence_only: None,
                    issue: None,
                    parent_id,
                    kind: rsi_common::types::SessionKind::Task,
                    query: request.brief.clone(),
                    launch: request.launch.clone(),
                    sandbox_source: request.sandbox_source.clone(),
                    required_mcp_connectors: None,
                },
            )
        };
        self.enqueue_manager_action_with_source_on(
            ManagerActionOriginV2::Agent { caller },
            control,
            None,
            Some(&binding),
            None,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::make_test_session;
    use rsi_common::types::{NewIssue, SessionKind};

    /// A store with one Issue, a manager session and two live (Running)
    /// worker sessions A and B, all in the seeded test project.
    #[allow(clippy::unwrap_used)]
    fn binding_fixture() -> (Store, Uuid, Uuid, Uuid, Uuid, Uuid) {
        let store = Store::open_in_memory().unwrap();
        let project = crate::store::d04_test_project_id();
        let issue = store
            .create_issue(&NewIssue {
                project_id: project,
                title: "bound Issue".to_string(),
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
        let manager = make_test_session();
        store.insert_session(&manager).unwrap();
        let mut ids = Vec::new();
        for _ in 0..2 {
            let mut worker = make_test_session();
            worker.status = SessionStatus::Running;
            store.insert_session(&worker).unwrap();
            ids.push(worker.id);
        }
        (store, project, issue.id, manager.id, ids[0], ids[1])
    }

    /// Admits (inserts) one Issue-bound launch of `worker` with an explicit
    /// operation id, state and `created_at`, as the journal row would read.
    #[allow(clippy::unwrap_used)]
    #[allow(clippy::too_many_arguments)]
    fn admit_launch(
        store: &Store,
        project: Uuid,
        issue: Uuid,
        manager: Uuid,
        worker: Uuid,
        operation: Uuid,
        state: &str,
        created_at: &str,
    ) {
        let payload = serde_json::json!({
            "issue_binding": {"issue_id": issue.to_string(), "display_number": 1}
        });
        store
            .conn
            .execute(
                "INSERT INTO harness_manager_v2_operations(id,project_id,manager_session_id,
                    scope_version,policy_version,idempotency_key,fingerprint,kind,payload_json,
                    state,target_session_id,outcome_json,not_before,created_at,updated_at)
                 VALUES(?1,?2,?3,1,1,?1,'fixture',?4,?5,?6,?7,'{}',?8,?8,?8)",
                params![
                    operation.to_string(),
                    project.to_string(),
                    manager.to_string(),
                    ACTION_KIND,
                    payload.to_string(),
                    state,
                    worker.to_string(),
                    created_at
                ],
            )
            .unwrap();
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_confirmed_spawn_failure_releases_an_uncertain_issue_launch() {
        let (store, project, issue, manager, worker, _) = binding_fixture();
        let operation = Uuid::new_v4();
        admit_launch(
            &store,
            project,
            issue,
            manager,
            worker,
            operation,
            "uncertain",
            "2026-10-13T16:50:00.000000000Z",
        );
        store.conn.execute(
            "UPDATE sessions SET status='Failed', terminal_reason='launch_failed:provider_spawn_failed' WHERE id=?1",
            [worker.to_string()],
        ).unwrap();
        assert_eq!(store.live_issue_worker_holder(issue).unwrap(), None);
        store
            .conn
            .execute(
                "UPDATE sessions SET terminal_reason=NULL WHERE id=?1",
                [worker.to_string()],
            )
            .unwrap();
        let holder = store.live_issue_worker_holder(issue).unwrap().unwrap();
        assert!(
            holder.contains("settle_uncertain_action") && holder.contains(&operation.to_string()),
            "{holder}"
        );
    }

    /// #2448: a session node of a live topology execution may run the project
    /// summary dedupe search of `AgentListIssues`, and nothing wider.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn topology_session_node_dedupes_with_title_contains_only() {
        use rsi_common::agent_control_schema::AgentControlVerbV1 as Verb;
        use rsi_common::rpc::AgentListIssuesRequestV1;
        use rsi_common::types::AgentIssuePageV1;

        let (store, project, issue, _manager, node, bystander) = binding_fixture();
        store
            .conn
            .execute(
                "UPDATE issues SET body='SECRET-BODY' WHERE id=?1",
                [issue.to_string()],
            )
            .unwrap();
        let now = "2026-10-14T00:00:00.000000000Z";
        let execution = Uuid::new_v4();
        store
            .conn
            .execute(
                "INSERT INTO topology_executions (id,topology_name_snapshot,workflow_id,definition_json,definition_digest,project_id,requested_by_kind,repo_root,base_commit,custody_plan_json,status,created_at,updated_at)
                 VALUES (?1,'dedupe','wf','{}','d',?2,'manager','/tmp/repo','0000000000000000000000000000000000000000','{}','running',?3,?3)",
                params![execution.to_string(), project.to_string(), now],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO topology_node_attempts (id,execution_id,node_id,iteration,attempt_no,node_kind,status,dedup_key,session_id,input_json,created_at,updated_at)
                 VALUES (?1,?2,'followup',0,1,'session','running',?3,?4,'{}',?5,?5)",
                params![
                    Uuid::new_v4().to_string(),
                    execution.to_string(),
                    format!("dedup-{execution}"),
                    node.to_string(),
                    now
                ],
            )
            .unwrap();
        let list = |caller: Uuid, title: Option<&str>, project_id: Option<Uuid>| {
            store.agent_list_issues(
                caller,
                &AgentListIssuesRequestV1 {
                    title_contains: title.map(str::to_string),
                    project_id,
                    ..Default::default()
                },
            )
        };

        // The node's catalog lists the dedupe read and no other Issue read.
        let verbs = store.agent_authority_projection(node).unwrap().verbs;
        assert!(verbs.contains(&Verb::ListIssues));
        assert!(!verbs.contains(&Verb::GetIssue));
        assert!(!verbs.contains(&Verb::UpdateIssue));
        assert!(
            !store
                .agent_authority_projection(bystander)
                .unwrap()
                .verbs
                .contains(&Verb::ListIssues)
        );

        // A title search returns summary rows from the execution's project.
        let page = list(node, Some("BOUND issue"), None).unwrap();
        let json = serde_json::to_string(&page).unwrap();
        assert!(!json.contains("SECRET-BODY"), "{json}");
        let AgentIssuePageV1::Summary(page) = page else {
            panic!("expected summary rows: {json}");
        };
        assert_eq!(page.issues.len(), 1);
        assert_eq!(page.issues[0].id, issue);

        // Without a title filter, with a blank one, or with a project_id it is refused.
        for (title, project_id) in [
            (None, None),
            (Some("  "), None),
            (Some("bound"), Some(project)),
        ] {
            assert!(list(node, title, project_id).is_err(), "{title:?}");
        }
        // #2425: the missing-title refusal names the field to supply.
        for title in [None, Some("  ")] {
            let crate::error::DaemonError::StructuredRpc { data, .. } =
                list(node, title, None).unwrap_err()
            else {
                panic!("expected a structured Issue refusal");
            };
            assert_eq!(data["code"], "invalid_request", "{data}");
            assert_eq!(data["validation"]["class"], "missing_field", "{data}");
            assert_eq!(data["validation"]["field"], "title_contains", "{data}");
        }
        // A session that is no node holds no such read.
        let denied = list(bystander, Some("bound"), None)
            .unwrap_err()
            .to_string();
        assert!(denied.contains("authority_denied"), "{denied}");

        // The read ends with the attempt.
        store
            .conn
            .execute(
                "UPDATE topology_node_attempts SET status='succeeded' WHERE session_id=?1",
                [node.to_string()],
            )
            .unwrap();
        let denied = list(node, Some("bound"), None).unwrap_err().to_string();
        assert!(denied.contains("authority_denied"), "{denied}");
    }

    /// #3442: `related_to` is a narrowing dedupe read for a bound reader: it
    /// returns summary rows of the last 24 h that share a distinctive token,
    /// and nothing older or unrelated.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn related_to_returns_recent_issues_sharing_a_distinctive_token() {
        use rsi_common::rpc::AgentListIssuesRequestV1;
        use rsi_common::types::AgentIssuePageV1;

        let (store, project, issue, _manager, node, _bystander) = binding_fixture();
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let recent = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        store
            .conn
            .execute(
                "UPDATE issues SET body=?2, created_at=?3 WHERE id=?1",
                params![issue.to_string(), format!("outage at {sha}"), recent],
            )
            .unwrap();
        let now = "2026-10-14T00:00:00.000000000Z";
        let execution = Uuid::new_v4();
        store
            .conn
            .execute(
                "INSERT INTO topology_executions (id,topology_name_snapshot,workflow_id,definition_json,definition_digest,project_id,requested_by_kind,repo_root,base_commit,custody_plan_json,status,created_at,updated_at)
                 VALUES (?1,'dedupe','wf','{}','d',?2,'manager','/tmp/repo','0000000000000000000000000000000000000000','{}','running',?3,?3)",
                params![execution.to_string(), project.to_string(), now],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO topology_node_attempts (id,execution_id,node_id,iteration,attempt_no,node_kind,status,dedup_key,session_id,input_json,created_at,updated_at)
                 VALUES (?1,?2,'followup',0,1,'session','running',?3,?4,'{}',?5,?5)",
                params![
                    Uuid::new_v4().to_string(),
                    execution.to_string(),
                    format!("dedup-{execution}"),
                    node.to_string(),
                    now
                ],
            )
            .unwrap();
        let related = |text: &str| {
            store.agent_list_issues(
                node,
                &AgentListIssuesRequestV1 {
                    related_to: Some(text.to_string()),
                    ..Default::default()
                },
            )
        };
        let numbers = |page: AgentIssuePageV1| match page {
            AgentIssuePageV1::Summary(page) => page.issues.iter().map(|i| i.id).collect::<Vec<_>>(),
            AgentIssuePageV1::Full(_) => panic!("related_to returns summary rows"),
        };

        // Different words, same SHA: found, as summary rows.
        assert_eq!(
            numbers(related(&format!("daemon stopped, head was {sha}")).unwrap()),
            vec![issue]
        );
        // No shared evidence: nothing.
        assert!(numbers(related("daemon stopped for a while").unwrap()).is_empty());
        // Older than 24 h: nothing.
        store
            .conn
            .execute(
                "UPDATE issues SET created_at='2020-01-01T00:00:00.000000000Z' WHERE id=?1",
                [issue.to_string()],
            )
            .unwrap();
        assert!(numbers(related(sha).unwrap()).is_empty());
        // A blank text is an invalid related_to, named in the refusal.
        let crate::error::DaemonError::StructuredRpc { data, .. } = related("   ").unwrap_err()
        else {
            panic!("expected a structured Issue refusal");
        };
        assert_eq!(data["validation"]["field"], "related_to", "{data}");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn launch_read_scope_selects_related_numbers_and_brief_ranges() {
        let scope = LaunchReadScope {
            related: vec![1, 20],
            brief_refs: vec![(10, 14)],
        };
        assert!(scope.selects(12) && scope.selects(20) && scope.selects(1));
        assert!(!scope.selects(15));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn any_admitted_successor_launch_supersedes_the_predecessor_whatever_its_outcome() {
        for outcome in [
            "queued",
            "running",
            "uncertain",
            "succeeded",
            "failed",
            "blocked",
            "revoked",
        ] {
            let (store, project, issue, manager, a, b) = binding_fixture();
            let a_launch = Uuid::new_v4();
            admit_launch(
                &store,
                project,
                issue,
                manager,
                a,
                a_launch,
                "succeeded",
                "2026-10-06T10:00:00.000000000Z",
            );
            assert_eq!(
                Store::live_issue_binding_for_worker_on(&store.conn, a).unwrap(),
                Some((project, issue, a_launch)),
                "A holds the binding before any successor ({outcome})"
            );
            admit_launch(
                &store,
                project,
                issue,
                manager,
                b,
                Uuid::new_v4(),
                outcome,
                "2026-10-06T11:00:00.000000000Z",
            );
            // A is resumed (Running) and its own launch still succeeded.
            assert_eq!(
                Store::live_issue_binding_for_worker_on(&store.conn, a).unwrap(),
                None,
                "a {outcome} successor launch keeps the resumed predecessor refused"
            );
            assert_eq!(
                Store::bound_issue_for_worker_on(&store.conn, a).unwrap(),
                Some((project, issue)),
                "read authority is unchanged ({outcome})"
            );
        }
    }

    /// #5753: a replacement admitted after the optimistic recovery check
    /// refuses both dispatch and the retry successor transaction.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn issue_recovery_dispatch_fence_refuses_replacement_after_initial_check() {
        use crate::store::manager_resources::DispatchFence;

        let (store, project, issue, manager, a, b) = binding_fixture();
        admit_launch(
            &store,
            project,
            issue,
            manager,
            a,
            Uuid::new_v4(),
            "succeeded",
            "2026-10-31T10:00:00.000000000Z",
        );
        store
            .conn
            .execute(
                "UPDATE sessions SET status='Failed' WHERE id=?1",
                [a.to_string()],
            )
            .unwrap();
        assert!(store.superseded_issue_recovery_notice(a).unwrap().is_none());
        store
            .update_failed_and_stage_c5_autofile(
                a,
                crate::store::daemon_settings::AutofileCause::ProcessDied,
            )
            .unwrap();
        let marker = store
            .get_c5_autofile_pending(&crate::store::daemon_settings::c5_autofile_pending_key(a))
            .unwrap()
            .unwrap();
        let mut child = make_test_session();
        child.continued_from = Some(a);
        let fence = DispatchFence::IssueRecovery(a);
        fence.check(&store).unwrap();
        admit_launch(
            &store,
            project,
            issue,
            manager,
            b,
            Uuid::new_v4(),
            "queued",
            "2026-10-31T10:01:00.000000000Z",
        );
        let error = fence.check(&store).unwrap_err().to_string();
        assert!(error.contains("issue_binding_superseded"), "{error}");
        assert!(matches!(
            store.admit_c5_retry_successor(a, &child, 1, 2, Uuid::new_v4(), &marker),
            Err(crate::store::daemon_settings::C5TransitionError::Conflict {
                operation: "retry_admission_issue_superseded",
                ..
            })
        ));
        assert!(store.get_session(child.id).unwrap().is_none());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn superseded_issue_recovery_follows_terminal_lineage_and_admission_order() {
        for outcome in [
            "queued",
            "running",
            "succeeded",
            "failed",
            "blocked",
            "revoked",
        ] {
            let (store, project, issue, manager, a, b) = binding_fixture();
            assert_eq!(store.superseded_issue_recovery_notice(a).unwrap(), None);
            admit_launch(
                &store,
                project,
                issue,
                manager,
                a,
                Uuid::new_v4(),
                "succeeded",
                "2026-10-31T10:00:00.000000000Z",
            );
            store
                .conn
                .execute(
                    "UPDATE sessions SET status='Failed' WHERE id=?1",
                    [a.to_string()],
                )
                .unwrap();
            assert_eq!(store.superseded_issue_recovery_notice(a).unwrap(), None);
            let mut descendant = make_test_session();
            descendant.continued_from = Some(a);
            descendant.status = SessionStatus::Failed;
            store.insert_session(&descendant).unwrap();
            assert_eq!(
                store
                    .superseded_issue_recovery_notice(descendant.id)
                    .unwrap(),
                None
            );
            admit_launch(
                &store,
                project,
                issue,
                manager,
                b,
                Uuid::new_v4(),
                outcome,
                "2026-10-30T10:00:00.000000000Z",
            );
            let notice = store.superseded_issue_recovery_notice(a).unwrap().unwrap();
            assert!(notice.contains(&format!("session {b}")), "{notice}");
            assert!(notice.contains("You no longer own Issue #"), "{notice}");
            assert!(notice.contains("report the exact HEAD SHA"), "{notice}");
            assert_eq!(
                store
                    .superseded_issue_recovery_notice(descendant.id)
                    .unwrap(),
                Some(notice)
            );
            assert_eq!(store.superseded_issue_recovery_notice(b).unwrap(), None);
        }
    }

    /// #5755: the recovery lookup seeks the worker lineage and the Issue's later
    /// launches through indexes; it never scans the operations ledger.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn superseded_issue_recovery_query_plan_seeks_indexes_5755() {
        assert_eq!(ACTION_KIND, "lifecycle_action");
        let store = Store::open_in_memory().unwrap();
        let plan: Vec<String> = store
            .conn
            .prepare(&format!(
                "EXPLAIN QUERY PLAN {SUPERSEDED_ISSUE_RECOVERY_SQL}"
            ))
            .unwrap()
            .query_map(params![Some(Uuid::new_v4().to_string())], |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan.iter().any(|step| step.starts_with(
                "SEARCH o USING INDEX harness_manager_v2_operation_lifecycle_target (target_session_id=?)"
            )),
            "{plan:#?}"
        );
        assert!(
            plan.iter().any(
                |step| step.starts_with("SEARCH n USING INDEX issue_board_operation_binding (")
            ),
            "{plan:#?}"
        );
        assert!(
            !plan
                .iter()
                .any(|step| step.starts_with("SCAN o") || step.starts_with("SCAN n")),
            "{plan:#?}"
        );
    }

    /// #5755: the recovery lookup's VM work stays flat as unrelated retained
    /// operation history grows, for a superseded worker, an unbound session and
    /// an unrelated continuation alike.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn superseded_issue_recovery_work_does_not_grow_with_unrelated_history_5755() {
        use crate::sandbox::startup_restore_tests::vm_ops_during;

        let (mut store, project, issue, manager, a, b) = binding_fixture();
        admit_launch(
            &store,
            project,
            issue,
            manager,
            a,
            Uuid::new_v4(),
            "succeeded",
            "2026-10-31T10:00:00.000000000Z",
        );
        admit_launch(
            &store,
            project,
            issue,
            manager,
            b,
            Uuid::new_v4(),
            "queued",
            "2026-10-31T10:01:00.000000000Z",
        );
        let mut unrelated = make_test_session();
        unrelated.status = SessionStatus::Running;
        store.insert_session(&unrelated).unwrap();
        let mut descendant = make_test_session();
        descendant.continued_from = Some(unrelated.id);
        store.insert_session(&descendant).unwrap();
        let add_history = |store: &Store, count: usize| {
            for _ in 0..count {
                admit_launch(
                    store,
                    project,
                    Uuid::new_v4(),
                    manager,
                    unrelated.id,
                    Uuid::new_v4(),
                    "succeeded",
                    "2026-10-30T10:00:00.000000000Z",
                );
            }
        };
        let probe = |store: &mut Store| {
            let (notices, steps) = vm_ops_during(store, |store| {
                (
                    store.superseded_issue_recovery_notice(a).unwrap(),
                    store
                        .superseded_issue_recovery_notice(unrelated.id)
                        .unwrap(),
                    store
                        .superseded_issue_recovery_notice(descendant.id)
                        .unwrap(),
                )
            });
            assert!(
                notices
                    .0
                    .is_some_and(|n| n.contains("issue_binding_superseded"))
            );
            assert_eq!(notices.1, None);
            assert_eq!(notices.2, None);
            steps
        };
        add_history(&store, 20);
        let small = probe(&mut store);
        add_history(&store, 1500);
        let large = probe(&mut store);
        assert!(
            large <= small + small / 10,
            "recovery work grew with unrelated history: {small} -> {large} VM steps"
        );
    }

    /// A current appointment suppresses old worker recovery guidance without
    /// reviving the superseded binding. Retirement makes it applicable again.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn current_manager_seat_exempts_historical_issue_recovery_without_restoring_binding_5752() {
        use rsi_common::harness_manager::ConfigureHarnessManagerRequestV1;
        let (store, project, issue, manager, a, b) = binding_fixture();
        for (worker, state) in [(a, "succeeded"), (b, "queued")] {
            admit_launch(
                &store,
                project,
                issue,
                manager,
                worker,
                Uuid::new_v4(),
                state,
                "2026-10-31T10:00:00.000000000Z",
            );
        }
        let notice = store.superseded_issue_recovery_notice(a).unwrap().unwrap();
        let config = store
            .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
                project_id: project,
                session_id: a,
                epic_ids: None,
                group_ids: Vec::new(),
                expected_row_version: 0,
            })
            .unwrap();
        assert_eq!(config.current_session_id, Some(a));
        assert_eq!(store.superseded_issue_recovery_notice(a).unwrap(), None);
        assert_eq!(
            Store::live_issue_binding_for_worker_on(&store.conn, a).unwrap(),
            None
        );
        store
            .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
                project_id: project,
                session_id: a,
                epic_ids: Some(Vec::new()),
                group_ids: Vec::new(),
                expected_row_version: config.row_version,
            })
            .unwrap();
        assert_eq!(
            store.superseded_issue_recovery_notice(a).unwrap(),
            Some(notice)
        );
    }

    /// #2684: the unfinished-worker hold follows the same admission-order
    /// supersession as the binding: a later launch of the Issue releases the
    /// halted predecessor's hold whatever became of it, and a successor that
    /// goes `running` then `failed` never takes the hold back.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn any_admitted_successor_launch_releases_the_unfinished_worker_hold() {
        for outcome in [
            "queued",
            "running",
            "uncertain",
            "succeeded",
            "failed",
            "blocked",
            "revoked",
        ] {
            let (store, project, issue, manager, a, b) = binding_fixture();
            store
                .conn
                .execute(
                    "UPDATE issues SET status='InProgress' WHERE id=?1",
                    [issue.to_string()],
                )
                .unwrap();
            store
                .update_session_status(a, SessionStatus::Interrupted)
                .unwrap();
            admit_launch(
                &store,
                project,
                issue,
                manager,
                a,
                Uuid::new_v4(),
                "succeeded",
                "2026-10-06T10:00:00.000000000Z",
            );
            assert!(
                store.unfinished_issue_worker_hold(a).unwrap(),
                "a halted worker with no successor holds ({outcome})"
            );
            let successor = Uuid::new_v4();
            admit_launch(
                &store,
                project,
                issue,
                manager,
                b,
                successor,
                outcome,
                "2026-10-06T11:00:00.000000000Z",
            );
            assert!(
                !store.unfinished_issue_worker_hold(a).unwrap(),
                "a {outcome} successor launch releases the predecessor's hold"
            );
        }

        // running -> failed: the release is not undone by the outcome.
        let (store, project, issue, manager, a, b) = binding_fixture();
        store
            .conn
            .execute(
                "UPDATE issues SET status='InProgress' WHERE id=?1",
                [issue.to_string()],
            )
            .unwrap();
        admit_launch(
            &store,
            project,
            issue,
            manager,
            a,
            Uuid::new_v4(),
            "succeeded",
            "2026-10-06T10:00:00.000000000Z",
        );
        let successor = Uuid::new_v4();
        admit_launch(
            &store,
            project,
            issue,
            manager,
            b,
            successor,
            "running",
            "2026-10-06T11:00:00.000000000Z",
        );
        assert!(!store.unfinished_issue_worker_hold(a).unwrap());
        for state in ["failed", "revoked"] {
            store
                .conn
                .execute(
                    "UPDATE harness_manager_v2_operations SET state=?2 WHERE id=?1",
                    params![successor.to_string(), state],
                )
                .unwrap();
            assert!(
                !store.unfinished_issue_worker_hold(a).unwrap(),
                "a running successor that became {state} does not give the hold back"
            );
        }
    }

    /// #1322: supersession is admission order, not wall clock or id order. A
    /// successor admitted after a backward clock step (its `created_at` and
    /// its id both sort before the predecessor's) keeps append authority and
    /// the resumed predecessor stays refused.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn later_admitted_successor_with_an_earlier_timestamp_holds_the_binding() {
        let (store, project, issue, manager, a, b) = binding_fixture();
        let a_launch = Uuid::parse_str("ffffffff-ffff-4fff-bfff-ffffffffffff").unwrap();
        let b_launch = Uuid::parse_str("00000000-0000-4000-8000-000000000001").unwrap();
        admit_launch(
            &store,
            project,
            issue,
            manager,
            a,
            a_launch,
            "succeeded",
            "2026-10-06T12:00:00.000000000Z",
        );
        admit_launch(
            &store,
            project,
            issue,
            manager,
            b,
            b_launch,
            "running",
            "2026-10-06T11:00:00.000000000Z",
        );
        assert_eq!(
            Store::live_issue_binding_for_worker_on(&store.conn, b).unwrap(),
            Some((project, issue, b_launch)),
            "the later-admitted successor keeps append authority"
        );
        assert_eq!(
            Store::live_issue_binding_for_worker_on(&store.conn, a).unwrap(),
            None,
            "the resumed predecessor is refused"
        );
    }

    /// #1325: baton notices go to the latest admitted Issue-bound launcher,
    /// even when its timestamp and UUID sort before the previous launch.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn worker_baton_launcher_uses_later_admission_with_an_earlier_timestamp() {
        use crate::store::worker_baton::{WorkerBatonLauncher, WorkerLauncherKind};

        let (store, project, issue, manager, worker, later_manager) = binding_fixture();
        for (id, timestamp, launcher) in [
            (
                "ffffffff-ffff-4fff-bfff-ffffffffffff",
                "2026-10-06T12:00:00.000000000Z",
                manager,
            ),
            (
                "00000000-0000-4000-8000-000000000001",
                "2026-10-06T11:00:00.000000000Z",
                later_manager,
            ),
        ] {
            admit_launch(
                &store,
                project,
                issue,
                launcher,
                worker,
                Uuid::parse_str(id).unwrap(),
                "succeeded",
                timestamp,
            );
            store
                .conn
                .execute(
                    "UPDATE harness_manager_v2_operations
                 SET payload_json=json_set(payload_json,
                     '$.origin.origin','agent','$.origin.caller',?2)
                 WHERE id=?1",
                    params![id, launcher.to_string()],
                )
                .unwrap();
        }
        assert_eq!(
            store.worker_baton_launcher(worker).unwrap(),
            Some(WorkerBatonLauncher {
                launcher: later_manager,
                kind: WorkerLauncherKind::Manager,
                project_id: Some(project),
                issue_id: Some(issue),
                issue_display_number: Some(1),
            }),
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn context_cap_baton_survives_manager_succession_without_authorizing_ordinary_mail() {
        use crate::store::agent_coordination::{
            AgentMessageClaimCasLoss, ClaimAgentMessageOutcome, ClaimAgentMessageRequest,
            tests::park_on_resume_wake,
        };
        use rsi_common::agent_coordination::AgentSendMessageRequestV1;
        use rusqlite::{Transaction, TransactionBehavior};

        let (store, project, issue, manager, worker, successor) = binding_fixture();
        let mut epic = make_test_session();
        epic.session_kind = SessionKind::Epic;
        epic.lead_session_id = None;
        store.insert_session(&epic).unwrap();
        store
            .conn
            .execute(
                "UPDATE sessions SET parent_id=?2 WHERE id=?1",
                params![worker.to_string(), epic.id.to_string()],
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE sessions SET continued_from=?2, rotation_depth=1 WHERE id=?1",
                params![successor.to_string(), manager.to_string()],
            )
            .unwrap();
        let operation = Uuid::new_v4();
        let now = chrono::Utc::now();
        let timestamp = now.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        admit_launch(
            &store,
            project,
            issue,
            manager,
            worker,
            operation,
            "succeeded",
            &timestamp,
        );
        store.conn.execute("UPDATE harness_manager_v2_operations SET payload_json=json_set(payload_json,'$.origin.origin','agent','$.origin.caller',?2) WHERE id=?1", params![operation.to_string(), manager.to_string()]).unwrap();
        store.conn.execute("INSERT INTO harness_manager_v2_events(project_id,manager_session_id,scope_version,kind,record_key,row_version,payload_json,created_at) VALUES(?1,?2,1,'retained','baton-test-manager',1,'{}',?3)", params![project.to_string(), manager.to_string(), timestamp]).unwrap();
        park_on_resume_wake(&store, worker, now);
        store
            .record_worker_context_cap(worker, 101, 100, now)
            .unwrap();
        let baton = store
            .worker_baton(worker)
            .unwrap()
            .unwrap()
            .worker_mail_id
            .unwrap();
        assert_eq!(
            store
                .queued_mail_for_resume_turn(worker)
                .unwrap()
                .message_ids,
            vec![baton]
        );
        store.conn.execute("INSERT INTO harness_manager_scopes(project_id,manager_session_id,epic_ids_json,row_version,updated_at,scope_mode,group_ids_json) VALUES(?1,?2,'[]',1,?3,'project','[]')", params![project.to_string(), manager.to_string(), timestamp]).unwrap();
        store
            .conn
            .execute(
                "UPDATE sessions SET status='Archived' WHERE id=?1",
                [manager.to_string()],
            )
            .unwrap();
        assert!(
            store
                .record_harness_manager_rotation(manager, successor)
                .unwrap()
        );
        let ordinary = [manager, successor].map(|owner| {
            store
                .accept_agent_message(
                    owner,
                    None,
                    &AgentSendMessageRequestV1 {
                        target_session_id: worker,
                        message: "ordinary manager mail".into(),
                        idempotency_key: "ordinary".into(),
                        expires_at: Some("2099-01-01T00:00:00Z".parse().unwrap()),
                    },
                )
                .unwrap()
                .receipt()
                .message_id
        });

        let rendered = store.queued_mail_for_resume_turn(worker).unwrap();
        assert_eq!(rendered.message_ids, vec![baton]);
        assert!(rendered.text.contains(&format!("message_id=\"{baton}\"")));
        assert!(
            store
                .queued_mail_for_resume_turn(epic.id)
                .unwrap()
                .message_ids
                .is_empty()
        );
        let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Deferred).unwrap();
        assert!(
            store
                .manager_mail_claim_current(&tx, baton, manager, worker)
                .unwrap()
        );
        assert!(
            !store
                .manager_mail_claim_current(&tx, baton, successor, worker)
                .unwrap()
        );
        assert!(
            !store
                .manager_mail_claim_current(&tx, baton, manager, epic.id)
                .unwrap()
        );
        for (id, owner) in ordinary.into_iter().zip([manager, successor]) {
            assert!(
                !store
                    .manager_mail_claim_current(&tx, id, owner, worker)
                    .unwrap()
            );
        }
        tx.commit().unwrap();

        store
            .conn
            .execute(
                "UPDATE sessions SET status='Running' WHERE id=?1",
                [worker.to_string()],
            )
            .unwrap();
        let page = store
            .list_dispatchable_agent_messages_within(None, 64, u64::MAX)
            .unwrap();
        let message = page
            .messages
            .iter()
            .find(|m| m.message_id == baton)
            .unwrap();
        let facts = message.delivery.as_ref().unwrap();
        let invocation = Uuid::new_v4();
        store.conn.execute("INSERT INTO model_invocations (id,purpose,invocation_kind,foreground,paid_risk,admission_status,status,provider,model,backend,model_tier,effort,trigger_source,session_id,created_at) VALUES (?1,'agent.deliver','orchestration','foreground','paid_capable','admitted','running','Claude','claude-sonnet-5','Claude','premium','high','test',?2,?3)", params![invocation.to_string(), worker.to_string(), timestamp]).unwrap();
        let request = ClaimAgentMessageRequest {
            message_id: baton,
            owner_session_id: manager,
            logical_root_session_id: worker,
            expected_state_version: message.state_version,
            expected_current_attempt_number: message.current_attempt_number,
            delivery_session_id: worker,
            expected_session_generation: facts.generation,
            expected_prior_model_invocation_id: facts.prior_model_invocation_id,
            delivery_model_invocation_id: invocation,
            delivery_boot_id: Uuid::new_v4(),
            claim_token: Uuid::new_v4(),
            provider_kind: facts.provider_kind,
            claim_expires_at: "2099-01-01T00:00:00Z".parse().unwrap(),
            authority_id: manager,
        };
        for (id, owner) in ordinary.into_iter().zip([manager, successor]) {
            let mut denied = request.clone();
            denied.message_id = id;
            denied.owner_session_id = owner;
            assert!(matches!(
                store.claim_agent_message_exact(&denied).unwrap(),
                ClaimAgentMessageOutcome::CasLost(
                    AgentMessageClaimCasLoss::ManagerAuthorityChanged
                )
            ));
        }
        let mut stale = request.clone();
        stale.expected_state_version += 1;
        assert!(matches!(
            store.claim_agent_message_exact(&stale).unwrap(),
            ClaimAgentMessageOutcome::CasLost(AgentMessageClaimCasLoss::StateVersionMismatch)
        ));
        assert!(matches!(
            store.claim_agent_message_exact(&request).unwrap(),
            ClaimAgentMessageOutcome::Claimed(_)
        ));
        assert!(matches!(
            store.claim_agent_message_exact(&request).unwrap(),
            ClaimAgentMessageOutcome::CasLost(AgentMessageClaimCasLoss::MessageNotQueued)
        ));
        assert!(
            store
                .queued_mail_for_resume_turn(worker)
                .unwrap()
                .message_ids
                .is_empty()
        );
    }

    /// #1555: a bound worker whose turn ended with no report and no wake of
    /// its own is stranded; the note names the daemon job and unit it still
    /// owns. A pending own wake, a final report or a missing binding is not.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn stranded_worker_note_names_owned_jobs_and_spares_pending_or_reported_workers() {
        use rsi_common::agent_worker_roster::WorkerRosterStateV1;
        use rsi_common::types::{
            ConversationEvent, EventType, Recurrence, Role, ScheduleSpec, ScheduledJob, WakeMode,
        };
        let (store, project, issue, manager, bound, unbound) = binding_fixture();
        admit_launch(
            &store,
            project,
            issue,
            manager,
            bound,
            Uuid::new_v4(),
            "succeeded",
            "2026-10-01T00:00:00.000000000Z",
        );
        store
            .conn
            .execute(
                "UPDATE sessions SET status='Completed' WHERE id IN (?1,?2)",
                params![bound.to_string(), unbound.to_string()],
            )
            .unwrap();
        let note = |id: Uuid| {
            let session = store.get_session(id).unwrap().unwrap();
            store.worker_stranded_note(&session).unwrap()
        };
        let pending = |id: Uuid| {
            let session = store.get_session(id).unwrap().unwrap();
            store.worker_terminal_watch_pending(&session).unwrap()
        };
        let roster_state = || {
            let session = store.get_session(bound).unwrap().unwrap();
            store.worker_roster_state(&session).unwrap().unwrap().0
        };
        let say = |sequence: i32, role: Role, content: &str| {
            store
                .insert_event(&ConversationEvent {
                    id: 0,
                    session_id: bound,
                    sequence,
                    event_type: EventType::Message,
                    role: Some(role),
                    content: content.into(),
                    tool_name: None,
                    tool_input: None,
                    created_at: chrono::Utc::now(),
                    offload_id: None,
                    tool_use_id: None,
                    metadata: None,
                })
                .unwrap();
        };

        // Bound, nothing reported, nothing owned.
        say(1, Role::Assistant, "waiting on my tests");
        assert_eq!(note(bound).as_deref(), Some("no-result: stranded"));
        assert!(!pending(bound));
        assert_eq!(roster_state(), WorkerRosterStateV1::Stranded);
        // An unbound worker is never flagged.
        assert_eq!(note(unbound), None);

        // A running daemon job without a wake is named with its unit.
        let job = Uuid::new_v4();
        store
            .conn
            .execute(
                r#"INSERT INTO agent_jobs(id,owner_session_id,kind,params_json,cwd,unit_name,
                    log_path,status_path,state,created_at,row_version)
                 VALUES(?1,?2,'test','{"wake":"none"}','/tmp','seed-job-unit','/tmp/l','/tmp/s','running',
                    '2026-10-01T00:00:00.000000000Z',1)"#,
                params![job.to_string(), bound.to_string()],
            )
            .unwrap();
        let named = note(bound).unwrap();
        assert!(
            named.starts_with("no-result: stranded; owns job "),
            "{named}"
        );
        assert!(named.contains(&job.to_string()[..8]) && named.contains("unit seed-job-unit"));
        assert!(
            !pending(bound),
            "a running unit without a wake still flags stranding"
        );
        assert_eq!(roster_state(), WorkerRosterStateV1::Stranded);

        // #501: owner-wake jobs park the worker before settlement creates its
        // resume wake, including queued jobs and the default owner policy.
        for state in ["queued", "running"] {
            for policy in [r#"{}"#, r#"{"wake":"owner"}"#] {
                store
                    .conn
                    .execute(
                        "UPDATE agent_jobs SET state=?2, params_json=?3 WHERE id=?1",
                        params![job.to_string(), state, policy],
                    )
                    .unwrap();
                assert_eq!(note(bound), None, "{state} {policy}");
                assert!(pending(bound), "{state} {policy}");
                assert_eq!(roster_state(), WorkerRosterStateV1::ParkedOnJob);
            }
        }
        store
            .conn
            .execute(
                r#"UPDATE agent_jobs SET params_json='{"wake":"none"}' WHERE id=?1"#,
                [job.to_string()],
            )
            .unwrap();

        // An enabled wake of its own means the report is pending.
        let now = chrono::Utc::now();
        let wake = ScheduledJob {
            id: Uuid::new_v4(),
            name: "job-wake".into(),
            message: "m".into(),
            schedule: ScheduleSpec {
                recurrence: Recurrence::Once,
                anchor: now,
            },
            last_fired_at: None,
            next_fire_at: now,
            enabled: true,
            working_dir: None,
            provider: None,
            model: None,
            project_id: None,
            created_at: now,
            updated_at: now,
            wake_mode: WakeMode::Resume,
            wake_session_id: Some(bound),
        };
        store.insert_scheduled_job(&wake).unwrap();
        assert_eq!(note(bound), None);
        assert!(pending(bound));

        // An explicit jobs_terminal wake also parks a wake:none job.
        store
            .conn
            .execute(
                "UPDATE scheduled_jobs SET schedule_json=json_set(schedule_json,
                    '$.wake_when',json(?2)) WHERE id=?1",
                params![
                    wake.id.to_string(),
                    serde_json::json!({"predicate": {"jobs_terminal": [job]}}).to_string()
                ],
            )
            .unwrap();
        for state in ["queued", "running"] {
            store
                .conn
                .execute(
                    "UPDATE agent_jobs SET state=?2 WHERE id=?1",
                    params![job.to_string(), state],
                )
                .unwrap();
            assert_eq!(note(bound), None, "{state} with jobs_terminal wake");
            assert!(pending(bound), "{state} with jobs_terminal wake");
            assert_eq!(roster_state(), WorkerRosterStateV1::ParkedOnJob);
        }
        // A daemon predicate wake also holds the watch across interim turns.
        store.conn.execute(
            "UPDATE scheduled_jobs SET wake_mode='fresh', schedule_json=json_set(schedule_json,'$.wake_when',json('{}')) WHERE id=?1",
            [wake.id.to_string()],
        ).unwrap();
        assert!(pending(bound));
        store.conn.execute(
            "UPDATE scheduled_jobs SET wake_mode='resume', schedule_json=json_remove(schedule_json,'$.wake_when') WHERE id=?1",
            [wake.id.to_string()],
        ).unwrap();
        // A watch of the manager's on this worker does not count as its wake.
        store
            .conn
            .execute(
                "UPDATE scheduled_jobs SET wake_mode=?2 WHERE id=?1",
                params![wake.id.to_string(), format!("on_terminal:{bound}")],
            )
            .unwrap();
        assert!(note(bound).is_some());
        assert!(!pending(bound));
        // A refused/retired wake is no longer enabled.
        store
            .conn
            .execute(
                "UPDATE scheduled_jobs SET wake_mode='resume', enabled=0 WHERE id=?1",
                params![wake.id.to_string()],
            )
            .unwrap();
        assert!(note(bound).is_some());

        // A final report in the latest turn is not a stranding.
        say(2, Role::Assistant, "PIPELINE HANDOFF — IMPLEMENTATION:");
        assert_eq!(note(bound), None);
        assert!(
            pending(bound),
            "a reported worker's running job still holds its watch"
        );
        store
            .conn
            .execute(
                "UPDATE agent_jobs SET state='succeeded' WHERE id=?1",
                [job.to_string()],
            )
            .unwrap();
        assert!(
            !pending(bound),
            "settled jobs and disabled wakes release the watch"
        );
        // A later user turn starts a new turn without a report.
        say(3, Role::User, "continue");
        say(4, Role::Assistant, "still working");
        assert!(note(bound).is_some());
        // #1616: a reviewer's closing `REVIEW APPROVE|CHANGES` line is a
        // report, annotated with its verdict instead of "stranded".
        let watch = |id: Uuid| {
            let session = store.get_session(id).unwrap().unwrap();
            store.worker_watch_note(&session).unwrap()
        };
        assert_eq!(watch(bound).as_deref(), Some("no-result: stranded"));
        say(
            5,
            Role::Assistant,
            "verdict follows\nREVIEW APPROVE commit=abc",
        );
        assert_eq!(note(bound), None);
        assert_eq!(watch(bound).as_deref(), Some("review: APPROVE"));
        say(6, Role::User, "again");
        say(7, Role::Assistant, "**REVIEW CHANGES** two blockers");
        assert_eq!(watch(bound).as_deref(), Some("review: CHANGES"));

        // #1791: Issue-bound reviewers' lowercase verdicts release the watch
        // and retain the same canonical annotation as uppercase verdicts.
        for (turn, report, annotation) in [
            (
                8,
                "REVIEW approve 0 findings\nFriction: none",
                "review: APPROVE",
            ),
            (10, "REVIEW changes 2 findings", "review: CHANGES"),
            (12, "**REVIEW Approve**", "review: APPROVE"),
        ] {
            say(turn, Role::User, "review again");
            say(turn + 1, Role::Assistant, report);
            assert!(store.latest_turn_reported(bound).unwrap());
            assert_eq!(watch(bound).as_deref(), Some(annotation));
            assert!(!pending(bound));
        }
        // A handoff-only review remains a final report without a verdict.
        say(14, Role::User, "review again");
        say(
            15,
            Role::Assistant,
            "PIPELINE HANDOFF — REVIEW:\nFriction: none",
        );
        assert!(store.latest_turn_reported(bound).unwrap());
        assert_eq!(watch(bound), None);
        // The reviewer brief's `REQUEST_CHANGES` spelling is a CHANGES verdict.
        say(16, Role::User, "review again");
        say(
            17,
            Role::Assistant,
            "REVIEW REQUEST_CHANGES 2 findings\nFriction: none",
        );
        assert!(store.latest_turn_reported(bound).unwrap());
        assert_eq!(watch(bound).as_deref(), Some("review: CHANGES"));
        assert!(!pending(bound));

        // #2525: a near-miss handoff header is a final report, normalized and
        // annotated; prose with no handoff header is still stranded.
        say(18, Role::User, "continue");
        say(
            19,
            Role::Assistant,
            "all done, tests pass, nothing more to say",
        );
        assert_eq!(watch(bound).as_deref(), Some("no-result: stranded"));
        say(20, Role::User, "report");
        say(
            21,
            Role::Assistant,
            "**IMPLEMENTATION HANDOFF — role: research, budget: 250 tokens**\nFriction: none",
        );
        assert!(store.latest_turn_reported(bound).unwrap());
        assert_eq!(note(bound), None);
        assert_eq!(
            watch(bound).as_deref(),
            Some("handoff_header_normalized: IMPLEMENTATION")
        );
        // The exact header is not a normalization.
        say(22, Role::User, "report again");
        say(
            23,
            Role::Assistant,
            "**IMPLEMENTATION HANDOFF — x**\nPIPELINE HANDOFF — IMPLEMENTATION:",
        );
        assert_eq!(watch(bound), None);
    }

    /// #1935: a stale scheduled wake that fires after a worker's handoff and
    /// gets a short no-op reply must not replace the handoff as the final
    /// report; a session with no handoff, or whose later turn did real work,
    /// is still stranded. A `when` wake armed before the handoff is superseded.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn stale_wake_after_handoff_keeps_the_handoff_as_the_result() {
        use rsi_common::types::{ConversationEvent, EventType, Role};
        let (store, project, issue, manager, bound, _unbound) = binding_fixture();
        admit_launch(
            &store,
            project,
            issue,
            manager,
            bound,
            Uuid::new_v4(),
            "succeeded",
            "2026-10-01T00:00:00.000000000Z",
        );
        store
            .conn
            .execute(
                "UPDATE sessions SET status='Completed', parent_id=?2 WHERE id=?1",
                params![bound.to_string(), manager.to_string()],
            )
            .unwrap();
        let say = |sequence: i32, role: Role, content: &str| {
            store
                .insert_event(&ConversationEvent {
                    id: 0,
                    session_id: bound,
                    sequence,
                    event_type: EventType::Message,
                    role: Some(role),
                    content: content.into(),
                    tool_name: None,
                    tool_input: None,
                    created_at: chrono::Utc::now(),
                    offload_id: None,
                    tool_use_id: None,
                    metadata: None,
                })
                .unwrap();
        };
        let watch = || {
            let session = store.get_session(bound).unwrap().unwrap();
            store.worker_watch_note(&session).unwrap()
        };
        let wake = "<rsid-daemon-message source=\"scheduled-wake\">\n\nbatch done?\n\n[wake_when] jobs_terminal (1 jobs): satisfied\n</rsid-daemon-message>";

        // No handoff anywhere: stranded, however many wakes fire.
        say(1, Role::User, "start");
        say(2, Role::Assistant, "waiting on my tests");
        say(3, Role::User, wake);
        say(4, Role::Assistant, "That wake is stale.");
        assert_eq!(watch().as_deref(), Some("no-result: stranded"));

        // Handoff, then a stale wake answered with a short no-op: still reported.
        say(5, Role::User, "go on");
        say(
            6,
            Role::Assistant,
            "PIPELINE HANDOFF — IMPLEMENTATION:\nFriction: none",
        );
        let armed_before = chrono::Utc::now() - chrono::Duration::hours(1);
        let armed_after = chrono::Utc::now() + chrono::Duration::hours(1);
        assert!(
            store
                .wake_superseded_by_handoff(bound, armed_before, Some(armed_before))
                .unwrap(),
            "a wake armed and settled before the handoff is superseded"
        );
        assert!(
            !store
                .wake_superseded_by_handoff(bound, armed_before, Some(armed_after))
                .unwrap(),
            "a wake whose predicate settled after the handoff is live (#2054)"
        );
        assert!(
            !store
                .wake_superseded_by_handoff(bound, armed_before, None)
                .unwrap(),
            "a wake with an unknown settle time is live"
        );
        assert!(
            !store
                .wake_superseded_by_handoff(bound, armed_after, Some(armed_after))
                .unwrap(),
            "a wake armed after the handoff is live"
        );
        say(7, Role::User, wake);
        say(8, Role::Assistant, "That wake is stale; the work is done.");
        assert!(store.latest_turn_reported(bound).unwrap());
        assert_eq!(watch(), None);
        // A second stale wake chains back to the same handoff.
        say(9, Role::User, wake);
        say(10, Role::Assistant, "Stale again.");
        assert!(store.latest_turn_reported(bound).unwrap());

        // A real follow-up (manager message) that ends with no report is stranded.
        say(11, Role::User, "please rework the tests");
        say(12, Role::Assistant, "reworking");
        assert_eq!(watch().as_deref(), Some("no-result: stranded"));

        // A long no-op-looking reply to a wake is real work: stranded.
        say(13, Role::User, wake);
        say(14, Role::Assistant, &"x".repeat(4000));
        assert_eq!(watch().as_deref(), Some("no-result: stranded"));

        // A reviewer's verdict also survives a stale wake.
        say(15, Role::User, "review");
        say(16, Role::Assistant, "REVIEW APPROVE commit=abc");
        say(17, Role::User, wake);
        say(18, Role::Assistant, "stale");
        assert_eq!(watch().as_deref(), Some("review: APPROVE"));
    }

    /// #187: a Completed worker with no marker in its final turn is "stranded"
    /// only while its bound Issue holds no handoff of its own. A handoff
    /// record (a held, untested or finished one) changes the label to the
    /// non-verdict `no-marker` note; another session's handoff on the Issue does
    /// not, and a marker line still clears the note entirely.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn issue_handoff_without_marker_is_not_called_stranded() {
        use rsi_common::types::{ConversationEvent, EventType, Role};
        let (store, project, issue, manager, bound, other) = binding_fixture();
        admit_launch(
            &store,
            project,
            issue,
            manager,
            bound,
            Uuid::new_v4(),
            "succeeded",
            "2026-10-01T00:00:00.000000000Z",
        );
        store
            .conn
            .execute(
                "UPDATE sessions SET status='Completed' WHERE id=?1",
                params![bound.to_string()],
            )
            .unwrap();
        let say = |sequence: i32, content: &str| {
            store
                .insert_event(&ConversationEvent {
                    id: 0,
                    session_id: bound,
                    sequence,
                    event_type: EventType::Message,
                    role: Some(Role::Assistant),
                    content: content.into(),
                    tool_name: None,
                    tool_input: None,
                    created_at: chrono::Utc::now(),
                    offload_id: None,
                    tool_use_id: None,
                    metadata: None,
                })
                .unwrap();
        };
        let handoff_by = |author: Uuid, sequence: i64| {
            store
                .conn
                .execute(
                    "INSERT INTO issue_handoffs
                         (issue_id, sequence, project_id, author_session_id, idempotency_key,
                          body, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, 'capacity hold: UNTESTED',
                             '2026-10-01T00:00:00.000000000Z')",
                    params![
                        issue.to_string(),
                        sequence,
                        project.to_string(),
                        author.to_string(),
                        format!("k{sequence}")
                    ],
                )
                .unwrap();
        };
        let watch = || {
            let session = store.get_session(bound).unwrap().unwrap();
            store.worker_watch_note(&session).unwrap()
        };

        // Missing report, no handoff anywhere: stranded.
        say(1, "waiting on capacity");
        assert_eq!(watch().as_deref(), Some("no-result: stranded"));

        // A handoff by some other session on the same Issue is not this worker's.
        handoff_by(other, 1);
        assert_eq!(watch().as_deref(), Some("no-result: stranded"));

        // The worker's own handoff: distinct, never a verdict.
        handoff_by(bound, 2);
        assert_eq!(
            watch().as_deref(),
            Some(crate::store::worker_no_result::NO_MARKER_ISSUE_HANDOFF_NOTE)
        );

        // A marker line in the final turn is a report: no note at all.
        say(2, "PIPELINE HANDOFF — IMPLEMENTATION:\nFriction: none");
        assert_eq!(watch(), None);
    }

    /// #4167: a worker whose final message has no marker but whose newest
    /// published handoff parses as `PIPELINE HANDOFF — <STAGE>:` has reported:
    /// the watch raises no note and the roster calls it final. A handoff that
    /// does not parse keeps the no-marker note, a newer unparseable handoff is
    /// not shadowed by an older parseable one, and a marker in the final
    /// message still wins over an unparseable handoff.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn parseable_published_handoff_stands_in_for_the_final_message_marker() {
        use rsi_common::types::{ConversationEvent, EventType, Role};
        let (store, project, issue, manager, bound, _) = binding_fixture();
        admit_launch(
            &store,
            project,
            issue,
            manager,
            bound,
            Uuid::new_v4(),
            "succeeded",
            "2026-10-01T00:00:00.000000000Z",
        );
        store
            .conn
            .execute(
                "UPDATE sessions SET status='Completed' WHERE id=?1",
                params![bound.to_string()],
            )
            .unwrap();
        let say = |sequence: i32, content: &str| {
            store
                .insert_event(&ConversationEvent {
                    id: 0,
                    session_id: bound,
                    sequence,
                    event_type: EventType::Message,
                    role: Some(Role::Assistant),
                    content: content.into(),
                    tool_name: None,
                    tool_input: None,
                    created_at: chrono::Utc::now(),
                    offload_id: None,
                    tool_use_id: None,
                    metadata: None,
                })
                .unwrap();
        };
        let handoff = |sequence: i64, body: &str| {
            store
                .conn
                .execute(
                    "INSERT INTO issue_handoffs
                         (issue_id, sequence, project_id, author_session_id, idempotency_key,
                          body, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        issue.to_string(),
                        sequence,
                        project.to_string(),
                        bound.to_string(),
                        format!("k{sequence}"),
                        body,
                        format!("2026-10-01T00:00:0{sequence}.000000000Z"),
                    ],
                )
                .unwrap();
        };
        let watch = || {
            let session = store.get_session(bound).unwrap().unwrap();
            store.worker_watch_note(&session).unwrap()
        };
        let roster_final = || {
            let session = store.get_session(bound).unwrap().unwrap();
            store.worker_roster_state(&session).unwrap().unwrap().1
        };

        say(1, "done, see the Issue handoff");
        // The reported drift: no stage, no colon, no RESULT line.
        handoff(
            1,
            "PIPELINE HANDOFF — ready for merge-queue acceptance\nRESULT abc",
        );
        assert_eq!(
            watch().as_deref(),
            Some(crate::store::worker_no_result::NO_MARKER_ISSUE_HANDOFF_NOTE)
        );
        assert!(!store.latest_turn_reported(bound).unwrap());

        // A parseable published handoff is the marker.
        handoff(
            2,
            "PIPELINE HANDOFF — IMPLEMENTATION:\nRESULT abc status=green",
        );
        assert!(store.latest_turn_reported(bound).unwrap());
        assert_eq!(watch(), None);
        assert!(roster_final());

        // Only the newest handoff counts: an unparseable successor is not
        // shadowed by the older parseable one.
        handoff(3, "PIPELINE HANDOFF — still working");
        assert!(!store.latest_turn_reported(bound).unwrap());
        assert_eq!(
            watch().as_deref(),
            Some(crate::store::worker_no_result::NO_MARKER_ISSUE_HANDOFF_NOTE)
        );

        // A marker in the final message still wins over an unparseable handoff.
        say(2, "PIPELINE HANDOFF — IMPLEMENTATION:\nFriction: none");
        assert!(store.latest_turn_reported(bound).unwrap());
        assert_eq!(watch(), None);
        assert!(roster_final());
    }

    /// #1553: a queued launch journalled under an older scope version of its
    /// project can never run, so it holds no Issue binding; one journalled
    /// under the current scope version still does.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_queued_launch_of_a_superseded_scope_holds_no_issue_binding() {
        let (store, project, issue, manager, worker, _) = binding_fixture();
        let queued = Uuid::new_v4();
        admit_launch(
            &store,
            project,
            issue,
            manager,
            worker,
            queued,
            "queued",
            "2026-10-07T12:00:00.000000000Z",
        );
        let relaunch = Uuid::new_v4();
        let held = |store: &Store| {
            store
                .manager_issue_other_live_worker(issue, relaunch, None)
                .unwrap()
                .is_some()
        };
        // The launch's scope version is 1; the project's scope is still at 1.
        store
            .conn
            .execute(
                "INSERT INTO harness_manager_scopes(project_id,manager_session_id,epic_ids_json,
                    row_version,updated_at,scope_mode,group_ids_json)
                 VALUES(?1,?2,'[]',1,'2026-10-07T12:00:00.000000000Z','project','[]')",
                params![project.to_string(), manager.to_string()],
            )
            .unwrap();
        assert!(held(&store), "a launch of the current scope can still run");
        // An appointment advances the scope: the queued launch is dead.
        store
            .conn
            .execute(
                "UPDATE harness_manager_scopes SET row_version=2 WHERE project_id=?1",
                [project.to_string()],
            )
            .unwrap();
        assert!(!held(&store), "a superseded queued launch binds nothing");
        // A running launch of the old scope is already past the gate: it stays.
        store
            .conn
            .execute(
                "UPDATE harness_manager_v2_operations SET state='running' WHERE id=?1",
                [queued.to_string()],
            )
            .unwrap();
        assert!(held(&store));
    }
    /// #2212: a bound worker whose turn ended (Completed) still holds the Issue
    /// while it is parked on a wake or a job of its own and has not handed
    /// off. The refusal names the worker and what it waits on; its final
    /// handoff, a settled wake or job, a later launch or an explicit
    /// `continue_from` of that worker free the Issue.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_parked_worker_holds_the_issue_until_it_hands_off_or_settles() {
        use rsi_common::types::{
            ConversationEvent, EventType, Recurrence, Role, ScheduleSpec, ScheduledJob, WakeMode,
        };
        let (store, project, issue, manager, parked, other) = binding_fixture();
        admit_launch(
            &store,
            project,
            issue,
            manager,
            parked,
            Uuid::new_v4(),
            "succeeded",
            "2026-10-13T16:50:00.000000000Z",
        );
        let relaunch = Uuid::new_v4();
        let holder = |continue_from: Option<Uuid>| {
            store
                .manager_issue_other_live_worker(issue, relaunch, continue_from)
                .unwrap()
        };
        // A Running worker holds the Issue and is named.
        let running = holder(None).unwrap();
        assert!(running.contains(&parked.to_string()), "{running}");
        // Its turn ended with nothing of its own pending: the Issue is free.
        store
            .conn
            .execute(
                "UPDATE sessions SET status='Completed' WHERE id=?1",
                [parked.to_string()],
            )
            .unwrap();
        assert_eq!(holder(None), None, "a finished worker holds nothing");

        // Parked on a `when` wake that waits for its job: live, named.
        let now = chrono::Utc::now();
        let wake = ScheduledJob {
            id: Uuid::new_v4(),
            name: "job-wake".into(),
            message: "m".into(),
            schedule: ScheduleSpec {
                recurrence: Recurrence::Once,
                anchor: now,
            },
            last_fired_at: None,
            next_fire_at: now,
            enabled: true,
            working_dir: None,
            provider: None,
            model: None,
            project_id: None,
            created_at: now,
            updated_at: now,
            wake_mode: WakeMode::Resume,
            wake_session_id: Some(parked),
        };
        store.insert_scheduled_job(&wake).unwrap();
        store
            .conn
            .execute(
                "UPDATE scheduled_jobs SET schedule_json=json_set(schedule_json,'$.wake_when',
                    json('{\"predicate\":{\"jobs_terminal\":[]}}')) WHERE id=?1",
                [wake.id.to_string()],
            )
            .unwrap();
        let waiting = holder(None).unwrap();
        assert_eq!(
            waiting,
            format!(
                "worker {parked} is parked with pending wake {} and has not handed off; wait for it to settle",
                wake.id
            )
        );
        // An explicit continue_from of that worker replaces it; another does not.
        assert_eq!(holder(Some(parked)), None);
        assert!(holder(Some(other)).is_some());

        // The wake is gone but a job it owns is still running: still live.
        store
            .conn
            .execute(
                "UPDATE scheduled_jobs SET enabled=0 WHERE id=?1",
                [wake.id.to_string()],
            )
            .unwrap();
        assert_eq!(holder(None), None);
        let job = Uuid::new_v4();
        store
            .conn
            .execute(
                "INSERT INTO agent_jobs(id,owner_session_id,kind,params_json,cwd,unit_name,
                    log_path,status_path,state,created_at,row_version)
                 VALUES(?1,?2,'test','{}','/tmp','seed-job-unit','/tmp/l','/tmp/s','running',
                    '2026-10-13T16:51:00.000000000Z',1)",
                params![job.to_string(), parked.to_string()],
            )
            .unwrap();
        let running_job = holder(None).unwrap();
        assert_eq!(
            running_job,
            format!(
                "worker {parked} is parked with running job {job} and has not handed off; wait for it to settle"
            )
        );
        // The job settles: nothing is pending.
        store
            .conn
            .execute(
                "UPDATE agent_jobs SET state='succeeded' WHERE id=?1",
                [job.to_string()],
            )
            .unwrap();
        assert_eq!(holder(None), None);

        // A stale wake that stays armed after the final handoff holds nothing.
        store
            .conn
            .execute(
                "UPDATE scheduled_jobs SET enabled=1 WHERE id=?1",
                [wake.id.to_string()],
            )
            .unwrap();
        assert!(holder(None).is_some());
        store
            .insert_event(&ConversationEvent {
                id: 0,
                session_id: parked,
                sequence: 1,
                event_type: EventType::Message,
                role: Some(Role::Assistant),
                content: "PIPELINE HANDOFF — IMPLEMENTATION:\nFriction: none".into(),
                tool_name: None,
                tool_input: None,
                created_at: chrono::Utc::now(),
                offload_id: None,
                tool_use_id: None,
                metadata: None,
            })
            .unwrap();
        assert_eq!(holder(None), None, "the final handoff frees the Issue");
    }

    /// #2212: only the Issue's latest launch can hold it parked; a later
    /// admitted launch (a `continue_from` successor, whatever became of it)
    /// superseded the parked worker, as for its append authority (#1321).
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_later_launch_supersedes_a_parked_worker_for_the_liveness_check() {
        let (store, project, issue, manager, parked, successor) = binding_fixture();
        admit_launch(
            &store,
            project,
            issue,
            manager,
            parked,
            Uuid::new_v4(),
            "succeeded",
            "2026-10-13T16:50:00.000000000Z",
        );
        store
            .conn
            .execute(
                "UPDATE sessions SET status='Completed' WHERE id=?1",
                [parked.to_string()],
            )
            .unwrap();
        let job = Uuid::new_v4();
        store
            .conn
            .execute(
                "INSERT INTO agent_jobs(id,owner_session_id,kind,params_json,cwd,unit_name,
                    log_path,status_path,state,created_at,row_version)
                 VALUES(?1,?2,'test','{}','/tmp','seed-job-unit','/tmp/l','/tmp/s','running',
                    '2026-10-13T16:51:00.000000000Z',1)",
                params![job.to_string(), parked.to_string()],
            )
            .unwrap();
        let relaunch = Uuid::new_v4();
        let holder = || {
            store
                .manager_issue_other_live_worker(issue, relaunch, None)
                .unwrap()
        };
        assert!(holder().is_some());
        admit_launch(
            &store,
            project,
            issue,
            manager,
            successor,
            Uuid::new_v4(),
            "failed",
            "2026-10-13T17:00:00.000000000Z",
        );
        assert_eq!(holder(), None);
    }
}
