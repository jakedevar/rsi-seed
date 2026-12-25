//! #5430 K1 (#5432): the Issue board read and MoveIssue writer.
//!
//! The board is derived, never hand-maintained: one joined query classifies
//! every board-visible Issue of a project from its status, its open blockers,
//! its latest Issue-bound worker (`harness_manager_v2_operations` binding), the
//! live topology execution naming it (#7211),
//! that worker's newest job and the newest live merge-queue entry, then pages
//! each column with a window function. The read is one statement per page,
//! never one per card, and returns at most `limit + 1` rows per column.
//! Its work grows with the visible board (open Issues plus those closed in
//! the Done window), never with retained history (#5459): each visible Issue
//! costs a few indexed lookups (its newest launch through
//! `issue_board_operation_binding`, its newest job, its blockers), and Closed
//! Issues come from `issue_board_closed_window`.
//! A move (planned by `rsi_common::issue_workspace::plan_issue_board_move`)
//! writes the Issue row (CAS on `row_version`), at most one
//! `issue_board_positions` row and one `issue_events` row.

use super::Store;
use crate::error::{DaemonError, Result, issue_workspace_error};
use chrono::Utc;
use rsi_common::issue_workspace::{
    GetIssueBoardRequestV1, ISSUE_BOARD_DEFAULT_DONE_WINDOW_HOURS, IssueBoardCardV1,
    IssueBoardFiltersV1, IssueBoardMoveRefusalCodeV1, IssueBoardMoveRefusalV1, IssueBoardV1,
    MoveIssueRequestV1, MoveIssueResultV1, plan_issue_board_move,
};
use rsi_common::issue_workspace::{
    IssueWorkspaceErrorCodeV1, OperatorIssueMutationResultV1, operator_issue_mutation_event_id,
};
use rsi_common::types::{
    IssueActorKindV1, IssueContentPatchV1, IssueEventOperationV1, IssueSemanticOperationV1,
    IssueSemanticRequestV1, IssueStatus,
};
use rsid_store::bus::BoardCommit;
use rsid_store::store::{canonical_timestamp, issue_query_number, issue_write_before_commit};
use rusqlite::{Transaction, TransactionBehavior, params};
use uuid::Uuid;

/// The board statement. `?1` project, `?2` Done cutoff (canonical RFC3339),
/// `?3` one column or NULL, `?4`/`?5` the keyset cursor (rank, display number)
/// or NULL, `?6` rows per column (page limit + 1), `?7`..`?9` restrict to
/// these Issue ids (a move's card and neighbours) or NULL for the whole board,
/// `?10` restricts to the Issues live-linked to this initiative or one of its
/// sub-initiatives (#5437; NULL for every Issue). The filter is part of the
/// visible set, so a filtered board does fewer lookups, and its column totals
/// and keyset pages count only the filtered cards. `?11` (#7206; NULL for the
/// ordinary board) narrows the visible set to InProgress Issues last updated
/// before that instant and drops the Done window, so the stalled-Issue health
/// condition reuses this classification instead of restating it.
///
/// Columns, first match wins: Closed -> done; a live queue entry (queued,
/// admitted, gating) naming the Issue or sourced from its worker or from a
/// node session of its live execution -> landing; the worker's (or a node
/// session's) newest job a queued or running scoped_test -> verifying; the
/// worker session live, a live topology execution naming the Issue or a
/// satellite hold -> in_progress; open blockers -> blocked; else the
/// operator stage (default: P1/P2 ready, otherwise backlog).
///
/// #7211: most work runs as topology executions (`issue-pipeline*`) whose node
/// sessions are not Issue-bound launches, so `live_exec` reads the project's
/// `accepted`/`running` executions once (the partial live index, bounded by
/// live executions, never history) and the newest per `input_json` Issue
/// number joins each card; its node attempts (at most 64 per execution) give
/// the node session set. A satellite hold is the assignee convention
/// `satellite:<label> ...` (trimmed, case-insensitive; see `auto_dispatch`). The
/// card's `source` names the execution or the satellite. The default rank
/// `m<priority or 5><display number, 10 digits>i` matches
/// `rsi_common::issue_workspace::default_issue_board_rank`.
///
/// The worker is the target of the Issue's newest launch (by rowid) when that
/// launch is running or succeeded. `INDEXED BY` pins both history-bounding
/// indexes. The unary `+` on `i.id` drops its TEXT affinity: without it SQLite
/// can only scan the affinity-less expression index, not seek it. The tests
/// assert the seek (query plan) and flat VM work as launch history grows.
const BOARD_SQL: &str = "WITH RECURSIVE subtree(id, n) AS (
    SELECT ?10, 1 WHERE ?10 IS NOT NULL
    UNION ALL SELECT c.id, subtree.n+1 FROM subtree JOIN initiatives c ON c.parent_id=subtree.id
     WHERE subtree.n<64
), visible AS (
    SELECT * FROM issues i
     WHERE i.project_id=?1 AND i.status IN ('Open','InProgress') AND i.archived_at IS NULL
       AND (?11 IS NULL OR (i.status='InProgress' AND i.updated_at<?11))
       AND (?10 IS NULL OR EXISTS (SELECT 1 FROM initiative_issues l WHERE l.issue_id=i.id
            AND l.unlinked_at IS NULL AND l.initiative_id IN (SELECT id FROM subtree)))
    UNION ALL SELECT * FROM issues i INDEXED BY issue_board_closed_window
     WHERE i.project_id=?1 AND i.status='Closed' AND i.archived_at IS NULL AND i.closed_at>=?2
       AND ?11 IS NULL
       AND (?10 IS NULL OR EXISTS (SELECT 1 FROM initiative_issues l WHERE l.issue_id=i.id
            AND l.unlinked_at IS NULL AND l.initiative_id IN (SELECT id FROM subtree)))
), live_exec AS (
    SELECT x.id AS exec_id,
           json_extract(x.input_json,'$.issue.display_number') AS issue_number,
           ROW_NUMBER() OVER (PARTITION BY json_extract(x.input_json,'$.issue.display_number')
                              ORDER BY x.created_at DESC, x.rowid DESC) AS recency
      FROM topology_executions x INDEXED BY idx_topology_executions_active
     WHERE x.status IN ('accepted','running','cancelling') AND x.status<>'cancelling'
       AND x.project_id=?1
       AND json_type(x.input_json,'$.issue.display_number')='integer'
       AND json_extract(x.input_json,'$.issue.project_id')=x.project_id
), cards AS (
    SELECT i.project_id, i.id AS issue_id, i.display_number, i.title, i.status, i.priority, i.labels,
           i.row_version, i.updated_at, i.closed_at,
           COALESCE(p.rank, printf('m%d%010di', COALESCE(i.priority,5), i.display_number)) AS rank,
           p.rank IS NOT NULL AS rank_explicit,
           COALESCE(p.stage, CASE WHEN i.priority IN (1,2) THEN 'ready' ELSE 'backlog' END) AS stage,
           p.stage IS NOT NULL AS stage_explicit,
           (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b
             WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id
               AND b.project_id=d.project_id AND b.status IN ('Open','InProgress')) AS open_blockers,
           w.id AS worker_id, w.provider AS worker_provider, w.model AS worker_model,
           w.status AS worker_status, j.id AS job_id, j.kind AS job_kind, j.state AS job_state,
           COALESCE(json_type(j.params_json,'$.scoped_test')='object',0) AS job_scoped,
           q.id AS queue_id, q.state AS queue_state, q.sequence AS queue_sequence,
           lp.exec_id AS pipeline_id,
           (SELECT na.node_id FROM topology_node_attempts na
             WHERE na.execution_id=lp.exec_id
               AND na.status IN ('reserved','launching','running','waiting')
             ORDER BY na.rowid DESC LIMIT 1) AS pipeline_node,
           EXISTS (SELECT 1 FROM topology_node_attempts na
                    JOIN agent_jobs pj ON pj.sequence=(SELECT a.sequence FROM agent_jobs a
                         WHERE a.owner_session_id=na.session_id ORDER BY a.sequence DESC LIMIT 1)
                   WHERE na.execution_id=lp.exec_id AND na.session_id IS NOT NULL
                     AND pj.state IN ('queued','running')
                     AND COALESCE(json_type(pj.params_json,'$.scoped_test')='object',0)) AS pipeline_verifying,
           CASE WHEN lower(trim(i.assignee)) LIKE 'satellite:%'
                THEN substr(trim(substr(trim(i.assignee),11)), 1,
                            instr(trim(substr(trim(i.assignee),11))||' ',' ')-1) END AS satellite_label
      FROM visible i
      LEFT JOIN live_exec lp ON lp.recency=1 AND lp.issue_number=i.display_number
      LEFT JOIN issue_board_positions p ON p.issue_id=i.id
      LEFT JOIN harness_manager_v2_operations bd ON bd.rowid=(SELECT o.rowid
            FROM harness_manager_v2_operations o INDEXED BY issue_board_operation_binding
            WHERE o.kind='lifecycle_action' AND o.project_id=i.project_id
              AND json_extract(o.payload_json,'$.issue_binding.issue_id')=+i.id
            ORDER BY o.rowid DESC LIMIT 1) AND bd.state IN ('running','succeeded')
      LEFT JOIN sessions w ON w.id=bd.target_session_id
      LEFT JOIN agent_jobs j ON j.sequence=(SELECT a.sequence FROM agent_jobs a
            WHERE a.owner_session_id=w.id ORDER BY a.sequence DESC LIMIT 1)
      LEFT JOIN rolling_queue_entries q ON q.sequence=(SELECT e.sequence FROM rolling_queue_entries e
            WHERE e.state IN ('queued','admitted','gating')
              AND ((e.project_id=i.project_id AND e.issue=i.display_number)
                   OR (w.id IS NOT NULL AND e.source_session_id=w.id)
                   OR (lp.exec_id IS NOT NULL AND EXISTS (SELECT 1 FROM topology_node_attempts na
                        WHERE na.execution_id=lp.exec_id AND na.session_id=e.source_session_id)))
            ORDER BY e.sequence DESC LIMIT 1)
     WHERE (?7 IS NULL OR i.id IN (?7, ?8, ?9))
       AND (json_array_length(?12)=0 OR i.status IN (SELECT value FROM json_each(?12)))
       AND (json_array_length(?13)=0 OR i.priority IN (SELECT value FROM json_each(?13)))
       AND (json_array_length(?14)=0 OR EXISTS (SELECT 1 FROM json_each(i.labels) l WHERE l.value IN (SELECT value FROM json_each(?14))))
       AND (?15 IS NULL OR (?16 IS NOT NULL AND i.display_number=?16) OR (?17=0 AND (i.title LIKE ?15 OR i.body LIKE ?15 OR EXISTS (SELECT 1 FROM json_each(i.labels) l WHERE l.value LIKE ?15))))
), counted AS (
    SELECT k.*, COUNT(*) OVER (PARTITION BY k.board_column) AS column_total
      FROM (SELECT c.*, CASE WHEN c.status='Closed' THEN 'done'
                 WHEN c.queue_id IS NOT NULL THEN 'landing'
                 WHEN (c.job_scoped AND c.job_state IN ('queued','running'))
                      OR c.pipeline_verifying THEN 'verifying'
                 WHEN c.worker_status IN ('Starting','Running','WaitingApproval')
                      OR c.pipeline_id IS NOT NULL OR c.satellite_label IS NOT NULL THEN 'in_progress'
                 WHEN c.open_blockers>0 THEN 'blocked' ELSE c.stage END AS board_column
              FROM cards c) k
     WHERE ?3 IS NULL OR k.board_column=?3
), paged AS (
    SELECT n.*, ROW_NUMBER() OVER (PARTITION BY n.board_column
                                   ORDER BY n.rank, n.display_number) AS position
      FROM counted n
     WHERE ?4 IS NULL OR n.rank>?4 OR (n.rank=?4 AND n.display_number>?5)
)
SELECT json_object(
         'project_id', project_id, 'issue_id', issue_id, 'display_number', display_number, 'title', title,
         'status', status, 'priority', priority, 'labels', json(labels),
         'row_version', row_version, 'column', board_column, 'rank', rank,
         'rank_explicit', json(iif(rank_explicit,'true','false')), 'stage', stage,
         'stage_explicit', json(iif(stage_explicit,'true','false')),
         'open_blockers', open_blockers, 'updated_at', updated_at, 'closed_at', closed_at,
         'worker', CASE WHEN worker_id IS NOT NULL THEN json_object('session_id', worker_id,
             'provider', worker_provider, 'model', worker_model, 'status', worker_status) END,
         'job', CASE WHEN job_id IS NOT NULL THEN json_object('job_id', job_id, 'kind', job_kind,
             'state', job_state, 'scoped_test', json(iif(job_scoped,'true','false'))) END,
         'queue', CASE WHEN queue_id IS NOT NULL THEN json_object('entry_id', queue_id,
             'state', queue_state, 'sequence', queue_sequence) END,
         'source', CASE WHEN status='Closed' THEN NULL
             WHEN pipeline_id IS NOT NULL THEN json_object('kind', 'pipeline',
                 'label', 'pipeline '||substr(pipeline_id,1,8)||COALESCE(' · '||pipeline_node,''),
                 'execution_id', pipeline_id, 'node', pipeline_node)
             WHEN satellite_label IS NOT NULL THEN json_object('kind', 'satellite',
                 'label', trim('satellite '||satellite_label), 'satellite', satellite_label) END),
       column_total
  FROM paged
 WHERE position<=?6
 ORDER BY board_column, position";

const UPSERT_POSITION_SQL: &str =
    "INSERT INTO issue_board_positions(issue_id, project_id, rank, stage, updated_at)
     VALUES (?1, ?2, ?3, ?4, ?5)
     ON CONFLICT(issue_id) DO UPDATE SET
       rank=COALESCE(excluded.rank, issue_board_positions.rank),
       stage=COALESCE(excluded.stage, issue_board_positions.stage),
       updated_at=excluded.updated_at";

/// Most stalled InProgress cards one board column of
/// [`Store::stalled_in_progress_issues`] reads.
const STALLED_ISSUE_SCAN_LIMIT: u32 = 200;

const MOVE_ACTOR_LABEL: &str = "seed-rpc:MoveIssue";

/// The typed refusal envelope of a MoveIssue (`issue_board_move_refused`).
fn move_refused(refusal: IssueBoardMoveRefusalV1) -> DaemonError {
    DaemonError::StructuredRpc {
        rpc_code: -32602,
        message: "issue_board_move_refused".to_string(),
        data: serde_json::to_value(refusal).unwrap_or(serde_json::Value::Null),
    }
}

fn workspace_error(code: IssueWorkspaceErrorCodeV1, issue_id: Uuid) -> DaemonError {
    issue_workspace_error(code, Some(issue_id), None, None)
}

#[rsid_store_ext::store_ext(IssueBoardStore)]
impl Store {
    /// Classified cards with their column totals, in board order. `only`
    /// narrows the read to a move's card and neighbours.
    fn board_cards(
        conn: &rusqlite::Connection,
        project_id: Uuid,
        done_window_hours: u32,
        page: (Option<&str>, Option<(&str, i64)>, u32),
        only: [Option<Uuid>; 3],
        initiative: Option<Uuid>,
        stalled_before: Option<chrono::DateTime<Utc>>,
        filters: Option<&IssueBoardFiltersV1>,
    ) -> Result<Vec<(IssueBoardCardV1, u64)>> {
        let cutoff = Utc::now() - chrono::Duration::hours(i64::from(done_window_hours));
        let (column, after, per_column) = page;
        let [first, second, third] = only.map(|id| id.map(|id| id.to_string()));
        let filters = filters.cloned().unwrap_or_default();
        let statuses = serde_json::to_string(&filters.statuses)?;
        let priorities = serde_json::to_string(&filters.priorities)?;
        let labels = serde_json::to_string(&filters.labels_any)?;
        let query = filters.query.as_deref();
        let (number, exact) = issue_query_number(query);
        let pattern = query.map(|q| format!("%{q}%"));
        let mut statement = conn.prepare(BOARD_SQL)?;
        let rows = statement.query_map(
            params![
                project_id.to_string(),
                canonical_timestamp(cutoff),
                column,
                after.map(|cursor| cursor.0),
                after.map(|cursor| cursor.1),
                i64::from(per_column),
                first,
                second,
                third,
                initiative.map(|id| id.to_string()),
                stalled_before.map(canonical_timestamp),
                statuses,
                priorities,
                labels,
                pattern,
                number,
                exact,
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )?;
        rows.map(|row| {
            let (card, total) = row?;
            let card = serde_json::from_str(&card)
                .map_err(|error| DaemonError::Store(format!("Issue board card: {error}")))?;
            Ok((card, u64::try_from(total).unwrap_or_default()))
        })
        .collect()
    }

    /// A bounded page of the project's board: each column (or the requested
    /// one) with at most `limit` cards in rank order, its total and a keyset
    /// cursor when more cards follow. One statement, whatever the page holds.
    pub fn get_issue_board(&self, request: &GetIssueBoardRequestV1) -> Result<IssueBoardV1> {
        Self::get_issue_board_on(&self.conn, request)
    }

    pub fn get_issue_board_on(
        conn: &rusqlite::Connection,
        request: &GetIssueBoardRequestV1,
    ) -> Result<IssueBoardV1> {
        request.validate().map_err(|_| {
            issue_workspace_error(IssueWorkspaceErrorCodeV1::InvalidRequest, None, None, None)
        })?;
        let now = Utc::now();
        let cards = Self::board_cards(
            conn,
            request.project_id,
            request.effective_done_window_hours(),
            (
                request.column.map(|column| column.as_str()),
                request.cursor(),
                request.effective_limit() + 1,
            ),
            [None; 3],
            request.initiative_id,
            None,
            request.filters.as_ref(),
        )?;
        Ok(IssueBoardV1::from_cards(request, now, cards))
    }

    /// #7206: the InProgress Issues of `project_id` last updated before
    /// `stalled_before` whose board classification shows no live work: no live
    /// Issue-bound worker, topology execution, queue entry, scoped_test job or
    /// satellite hold, so the card sits in Backlog, Ready or Blocked. Oldest
    /// update first, at most [`STALLED_ISSUE_SCAN_LIMIT`] per board column.
    pub fn stalled_in_progress_issues(
        &self,
        project_id: Uuid,
        stalled_before: chrono::DateTime<Utc>,
    ) -> Result<Vec<IssueBoardCardV1>> {
        let cards = Self::board_cards(
            &self.conn,
            project_id,
            1,
            (None, None, STALLED_ISSUE_SCAN_LIMIT + 1),
            [None; 3],
            None,
            Some(stalled_before),
            None,
        )?;
        let mut stalled: Vec<IssueBoardCardV1> = cards
            .into_iter()
            .map(|(card, _)| card)
            .filter(|card| {
                card.status == IssueStatus::InProgress && !card.column.is_live_pipeline()
            })
            .collect();
        stalled.sort_by_key(|card| (card.updated_at, card.display_number));
        Ok(stalled)
    }

    /// Move a card: reorder it within its column, stage it Backlog/Ready, or
    /// close or cancel it. A move that contradicts live state is refused with
    /// `issue_board_move_refused` naming the reason. CAS on `row_version`; the
    /// move is one `content_updated` (rank/stage) or `status_updated` Issue
    /// event carrying `request.board_move`, and replays by idempotency key.
    pub fn move_issue_on_board(&self, request: &MoveIssueRequestV1) -> Result<MoveIssueResultV1> {
        request.validate().map_err(|_| {
            workspace_error(IssueWorkspaceErrorCodeV1::InvalidRequest, request.issue_id)
        })?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        if let Some(replay) = Self::board_move_replay_tx(&tx, request)? {
            issue_write_before_commit()?;
            tx.commit()?;
            return Ok(replay);
        }
        let prior = Self::get_issue_in_project_tx(&tx, request.project_id, request.issue_id)?
            .ok_or_else(|| {
                workspace_error(
                    IssueWorkspaceErrorCodeV1::NotFoundInProject,
                    request.issue_id,
                )
            })?;
        if prior.row_version != request.expected_row_version {
            return Err(issue_workspace_error(
                IssueWorkspaceErrorCodeV1::StaleVersion,
                Some(request.issue_id),
                Some(request.expected_row_version),
                Some(prior.row_version),
            ));
        }
        if prior.archived_at.is_some() {
            let code = IssueBoardMoveRefusalCodeV1::IssueArchived;
            let refusal =
                IssueBoardMoveRefusalV1::new(code, request, None, "the Issue is archived");
            return Err(move_refused(refusal));
        }
        let only = request.board_issue_ids();
        let window = ISSUE_BOARD_DEFAULT_DONE_WINDOW_HOURS;
        let cards: Vec<IssueBoardCardV1> = Self::board_cards(
            &tx,
            request.project_id,
            window,
            (None, None, 3),
            only,
            None,
            None,
            None,
        )?
        .into_iter()
        .map(|(card, _)| card)
        .collect();
        let plan = plan_issue_board_move(request, &cards).map_err(move_refused)?;
        let now = Utc::now();
        let mut next = prior.clone();
        next.updated_at = now;
        next.row_version += 1;
        let (issue_id, expected_row_version) = (prior.id, prior.row_version);
        let (operation, semantic) = match plan.status {
            Some(status) => {
                next.status = status;
                next.closed_at = prior.closed_at.or(Some(now));
                let note = None;
                let semantic = IssueSemanticOperationV1::StatusUpdated {
                    issue_id,
                    expected_row_version,
                    status,
                    note,
                };
                (IssueEventOperationV1::StatusUpdated, semantic)
            }
            None => {
                let patch = IssueContentPatchV1::default();
                let semantic = IssueSemanticOperationV1::ContentUpdated {
                    issue_id,
                    expected_row_version,
                    patch,
                };
                (IssueEventOperationV1::ContentUpdated, semantic)
            }
        };
        let mutation = Self::operator_issue_projection_cas_tx(
            &tx,
            &prior,
            &next,
            operation,
            IssueSemanticRequestV1::with_board_move(semantic, plan.semantic.clone()),
            &request.idempotency_key,
            MOVE_ACTOR_LABEL,
        )?;
        if plan.rank.is_some() || plan.stage.is_some() {
            tx.execute(
                UPSERT_POSITION_SQL,
                params![
                    prior.id.to_string(),
                    prior.project_id.to_string(),
                    plan.rank.as_deref(),
                    plan.stage.map(|stage| stage.as_str()),
                    canonical_timestamp(now),
                ],
            )?;
        }
        issue_write_before_commit()?;
        tx.commit_noting_issue_board(prior.project_id)?;
        Ok(MoveIssueResultV1::recorded(mutation, plan.semantic))
    }

    /// The stored move under this idempotency key: the same request replays
    /// its receipt; a different one under the key is `idempotency_conflict`.
    fn board_move_replay_tx(
        tx: &Transaction<'_>,
        request: &MoveIssueRequestV1,
    ) -> Result<Option<MoveIssueResultV1>> {
        let event_id = operator_issue_mutation_event_id(request.issue_id, &request.idempotency_key);
        let Some(event) = Self::event_by_id_tx(tx, event_id)? else {
            return Ok(None);
        };
        let board = event.request.board_move.clone().filter(|stored| {
            event.project_id == request.project_id
                && event.expected_row_version == request.expected_row_version
                && event.actor_kind == IssueActorKindV1::Operator
                && (stored.to, stored.after_issue_id, stored.before_issue_id)
                    == (request.to, request.after_issue_id, request.before_issue_id)
        });
        let Some(board) = board else {
            let code = IssueWorkspaceErrorCodeV1::IdempotencyConflict;
            return Err(workspace_error(code, request.issue_id));
        };
        let issue = event.issue.clone();
        let mutation = OperatorIssueMutationResultV1 {
            issue,
            event,
            deduplicated: true,
        };
        Ok(Some(MoveIssueResultV1::recorded(mutation, board)))
    }
}

#[cfg(test)]
#[path = "issue_board_tests.rs"]
mod tests;
