use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use chrono::{DateTime, Utc};
use rsi_common::statements::{self as model, Phi, QaReceipt, Verdict};
use rsi_common::types::{Issue, IssueStatus, NewIssue};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use uuid::Uuid;

use super::issues::{ISSUE_BODY_CEILING_BYTES, IssueWriteActor, issue_write_before_commit};
use super::{BoardCommit, Store};
use crate::error::Result;

#[derive(Debug, Clone)]
pub struct Board {
    pub tip: String,
    pub phi: Phi,
    pub verdicts: BTreeMap<String, Verdict>,
    pub computed_at: DateTime<Utc>,
    pub fresh: bool,
    pub design: Option<String>,
}

type Boards = Mutex<HashMap<Uuid, Arc<Board>>>;

fn boards() -> &'static Boards {
    static BOARDS: OnceLock<Boards> = OnceLock::new();
    BOARDS.get_or_init(Boards::default)
}

// #9507: the statements program is retired; no release build publishes a board, so every reader of one sees none.
#[cfg(any(test, feature = "test-seam"))]
pub fn publish_board(project: Uuid, board: Board) {
    boards()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(project, Arc::new(board));
}

// #8510: X5, a pass that read no fresh tip leaves the last board for display only.
#[cfg(any(test, feature = "test-seam"))]
pub fn stale_board(project: Uuid) {
    if let Some(board) = boards()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_mut(&project)
    {
        Arc::make_mut(board).fresh = false;
    }
}

#[must_use]
pub fn board(project: Uuid) -> Option<Arc<Board>> {
    boards()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&project)
        .cloned()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opening {
    pub issue: Issue,
    pub opened_at: DateTime<Utc>,
}

const BOUND_STATEMENT_SQL: &str = "SELECT actor_label FROM issue_events \
     WHERE issue_id=?1 AND operation='created' AND actor_kind='system' \
       AND actor_label GLOB 'rsi:statement:*' ORDER BY sequence LIMIT 1";

const OPENED_SQL: &str = "SELECT occurred_at FROM issue_events WHERE issue_id=?1 AND sequence > \
     (SELECT sequence FROM issue_events WHERE issue_id=?1 \
        AND json_extract(result_json,'$.status') IN ('Closed','Cancelled') \
      ORDER BY sequence DESC LIMIT 1) \
     ORDER BY sequence LIMIT 1";

const HEAD_END: &str =
    "<!-- The daemon rewrites everything above this line from the statement file. -->";

const REPORTS_SQL: &str = concat!(
    "SELECT COUNT(*) FROM (SELECT 1 FROM issue_handoffs WHERE issue_id=?1 AND ",
    intake_evidence_key_sql!(),
    " AND idempotency_key NOT GLOB 'kaizen-intake:v1:auto-dispatch:*'",
    " AND idempotency_key NOT GLOB 'kaizen-intake:v1:auto-dispatch-retry:*'",
    " AND idempotency_key NOT GLOB 'kaizen-intake:v1:satellite-outcome:*'",
    " AND idempotency_key NOT GLOB 'kaizen-intake:v1:satellite-placed:*'",
    " AND idempotency_key NOT GLOB 'kaizen-intake:v1:issue-review:*'",
    " GROUP BY CASE ",
    "WHEN idempotency_key GLOB 'kaizen-intake:v1:decision-attach:????????-????-????-????-????????????:[0-9]*' ",
    "THEN substr(idempotency_key,1,length('kaizen-intake:v1:decision-attach:')+36) ",
    "WHEN idempotency_key GLOB 'decision-attach:v1:????????-????-????-????-????????????:[0-9]*' ",
    "THEN substr(idempotency_key,1,length('decision-attach:v1:')+36) ",
    "WHEN idempotency_key GLOB 'kaizen-intake:v1:????????-????-????-????-????????????:[0-9]*' ",
    "THEN substr(idempotency_key,1,length('kaizen-intake:v1:')+36) ",
    "ELSE idempotency_key END ",
    " LIMIT 10000)"
);

const OPEN_BOUND_SQL: &str = "SELECT label FROM (SELECT (SELECT CASE WHEN e.operation='created' \
         AND e.actor_kind='system' THEN e.actor_label END FROM issue_events e \
         WHERE e.issue_id=i.id ORDER BY e.sequence LIMIT 1) AS label, i.id AS id \
       FROM issues i WHERE i.project_id=?1 AND i.status IN ('Open','InProgress')) \
     WHERE label GLOB 'rsi:statement:*' LIMIT 1024";

// #8536: both history reads walk a time range of an index, never every row the queue ever wrote.
const QA_RECEIPTS_SQL: &str = "SELECT e.detail_json, MIN(e.id) AS first \
     FROM rolling_queue_events e INDEXED BY rolling_queue_events_qa_finished_at \
     CROSS JOIN rolling_queue_entries q ON q.id=e.entry_id \
     WHERE e.kind='bounded_qa_finished' AND q.project_id=?1 AND e.at>?3 \
     GROUP BY COALESCE(CASE WHEN json_valid(e.detail_json) \
       THEN json_extract(e.detail_json,'$.job_id') END, e.id) ORDER BY first DESC LIMIT ?2";

// #8536: every row of the window counts; a row cap dropped the older refusals and read the door as quick.
const DOOR_WAITS_SQL: &str = "SELECT state, \
       (julianday(finished_at)-julianday(enqueued_at))*1440.0 \
     FROM rolling_queue_entries INDEXED BY rolling_queue_settled_project_finished \
     WHERE project_id=?1 AND finished_at>?2 AND state IN ('published','refused')";

const GATE_ANSWER_SQL: &str = "WITH RECURSIVE gate_todos(id) AS (
     SELECT id FROM operator_todos WHERE project_id=?1 AND todo_key=?2
     UNION
     SELECT r.todo_id FROM gate_todos g JOIN operator_todo_receipts r
       ON r.principal='operator' AND r.idempotency_key='reopen:' || g.id
   )
   SELECT EXISTS(SELECT 1 FROM gate_todos g JOIN operator_todos t ON t.id=g.id
     WHERE t.status='done' AND t.closed_by NOT LIKE 'session:%'
       AND NOT EXISTS(SELECT 1 FROM operator_todo_receipts r
         WHERE r.principal='operator' AND r.idempotency_key='reopen:' || g.id))";

#[must_use]
pub fn header_check(issue: &Issue) -> Option<&str> {
    let (head, _) = issue.body.split_once(HEAD_END)?;
    head.lines()
        .rev()
        .find_map(|line| line.strip_prefix("Check: "))
}

impl Store {
    pub(crate) fn bound_statement_tx(
        tx: &rusqlite::Connection,
        issue: &Issue,
    ) -> Result<Option<String>> {
        let label: Option<String> = tx
            .query_row(BOUND_STATEMENT_SQL, [issue.id.to_string()], |row| {
                row.get(0)
            })
            .optional()?;
        Ok(label
            .and_then(|label| label.strip_prefix(model::ACTOR_PREFIX).map(str::to_owned))
            .filter(|statement| model::issue_id(issue.project_id, statement) == issue.id))
    }

    /// # Errors
    /// A store failure.
    pub fn bound_statement(&self, issue: &Issue) -> Result<Option<String>> {
        Self::bound_statement_tx(&self.conn, issue)
    }

    /// # Errors
    /// A store failure.
    pub fn statement_issue(&self, project: Uuid, statement: &str) -> Result<Option<Opening>> {
        let Some(issue) =
            self.get_issue_in_project(project, model::issue_id(project, statement))?
        else {
            return Ok(None);
        };
        let opened: Option<String> = self
            .conn
            .query_row(OPENED_SQL, [issue.id.to_string()], |row| row.get(0))
            .optional()?;
        let opened_at = opened
            .and_then(|at| DateTime::parse_from_rfc3339(&at).ok())
            .map_or(issue.created_at, |at| at.with_timezone(&Utc));
        Ok(Some(Opening { issue, opened_at }))
    }

    /// # Errors
    /// A store failure.
    pub fn statement_reports(&self, project: Uuid, statement: &str) -> Result<u64> {
        let count: i64 = self.conn.query_row(
            REPORTS_SQL,
            [model::issue_id(project, statement).to_string()],
            |row| row.get(0),
        )?;
        Ok(u64::try_from(count).unwrap_or(0))
    }

    // #8536: one pass writes in one transaction, so a failed write leaves no Issue half reconciled.
    /// # Errors
    /// A store failure.
    pub fn begin_statement_pass(&self, project: Uuid) -> Result<StatementPass<'_>> {
        Ok(StatementPass {
            tx: Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?,
            project,
        })
    }

    /// # Errors
    /// A store failure.
    pub fn open_bound_statements(&self, project: Uuid) -> Result<Vec<String>> {
        let mut statement = self.conn.prepare(OPEN_BOUND_SQL)?;
        let rows = statement.query_map([project.to_string()], |row| row.get::<_, String>(0))?;
        let mut found = Vec::new();
        for row in rows {
            if let Some(name) = row?.strip_prefix(model::ACTOR_PREFIX) {
                found.push(name.to_owned());
            }
        }
        Ok(found)
    }

    /// # Errors
    /// A store failure.
    pub fn statement_projects(&self) -> Result<Vec<(Uuid, Option<String>)>> {
        let mut statement = self
            .conn
            .prepare("SELECT id, path FROM projects ORDER BY id")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })?;
        let mut projects = Vec::new();
        for row in rows {
            let (id, path) = row?;
            if let Ok(id) = Uuid::parse_str(&id) {
                projects.push((id, path));
            }
        }
        Ok(projects)
    }

    // #8510: R3, the pass runs only where the operator's merge queue lands on this host and no hub sends it work.
    /// # Errors
    /// A store failure.
    pub fn publishes_rolling_here(&self) -> Result<bool> {
        Ok(
            self.get_daemon_setting("rolling_queue_enabled")?.as_deref() == Some("true")
                && self
                    .satellite_inbound_policy()?
                    .allowed_hub_installations
                    .is_empty(),
        )
    }

    /// # Errors
    /// A store failure.
    pub fn door_waits(&self, project: Uuid, since: DateTime<Utc>) -> Result<(Vec<f64>, u64)> {
        let since = since.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        let mut statement = self.conn.prepare(DOOR_WAITS_SQL)?;
        let rows = statement.query_map(params![project.to_string(), since], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<f64>>(1)?))
        })?;
        let (mut waits, mut refused) = (Vec::new(), 0);
        for row in rows {
            match row? {
                (state, Some(minutes)) if state == "published" => waits.push(minutes),
                (state, _) if state == "refused" => refused += 1,
                _ => {}
            }
        }
        waits.sort_by(f64::total_cmp);
        Ok((waits, refused))
    }

    /// # Errors
    /// A store failure.
    pub fn statement_gate_answered(&self, project: Uuid, statement: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            GATE_ANSWER_SQL,
            params![project.to_string(), format!("statement:{statement}")],
            |row| row.get(0),
        )?)
    }

    /// # Errors
    /// A store failure.
    pub fn full_qa_receipts(
        &self,
        project: Uuid,
        newest: u32,
        since: DateTime<Utc>,
    ) -> Result<Vec<QaReceipt>> {
        let mut statement = self.conn.prepare(QA_RECEIPTS_SQL)?;
        let since = since.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        let rows = statement.query_map(params![project.to_string(), newest, since], |row| {
            row.get::<_, Option<String>>(0)
        })?;
        let mut receipts: Vec<QaReceipt> = Vec::new();
        for row in rows {
            let detail: serde_json::Value =
                serde_json::from_str(&row?.unwrap_or_default()).unwrap_or_default();
            let sha = detail["sha"].as_str().unwrap_or("unreadable");
            let reported: Vec<String> = detail["failing_tests"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|name| name.as_str().map(str::to_owned))
                .collect();
            let complete = detail["failing_tests_omitted"].as_u64().unwrap_or(0) == 0
                && detail["failing_tests_total"]
                    .as_u64()
                    .is_none_or(|total| total == reported.len() as u64);
            let finished = detail
                .get("terminal")
                .is_none_or(|terminal| terminal == "finished");
            let receipt = QaReceipt {
                sha: sha.to_owned(),
                passed: detail["passed"].as_bool() == Some(true) && finished && complete,
                failing: rsi_common::rolling_queue::failing_test_paths(&reported)
                    .into_iter()
                    .collect(),
            };
            receipts.push(receipt);
        }
        Ok(receipts)
    }
}

// #8536: the daemon replaces this head instead of appending, so the current check and instructions stay first.
fn headed(head: &str, prior: &str) -> String {
    let mut body = format!("{head}\n\n{HEAD_END}");
    if let Some((_, rest)) = prior.split_once(HEAD_END)
        && body.len() + rest.len() <= ISSUE_BODY_CEILING_BYTES
    {
        body.push_str(rest);
    }
    body
}

pub struct StatementPass<'a> {
    tx: Transaction<'a>,
    project: Uuid,
}

impl StatementPass<'_> {
    /// # Errors
    /// A store failure.
    pub fn open(&self, statement: &str, title: &str, head: &str) -> Result<Issue> {
        let (tx, project) = (&self.tx, self.project);
        let actor = IssueWriteActor::System {
            label: model::actor_label(statement),
        };
        let id = model::issue_id(project, statement);
        Ok(match Store::get_issue_in_project_tx(tx, project, id)? {
            Some(found) if !found.status.is_terminal() => found,
            Some(_) => {
                let open = IssueStatus::Open;
                let reopened = Store::update_issue_status_tx(tx, Some(project), id, open, &actor)?;
                self.refresh(&reopened, statement, head)?
                    .unwrap_or(reopened)
            }
            None => {
                let new = NewIssue {
                    project_id: project,
                    title: title.to_owned(),
                    body: headed(head, ""),
                    priority: None,
                    labels: vec![model::ISSUE_LABEL.to_owned(), "dispatch:auto".to_owned()],
                    created_by_session_id: None,
                    assignee: None,
                    idea_id: None,
                    source_event_id: None,
                    source_finding_ref: None,
                };
                Store::idempotent_issue_in_tx(tx, id, &new, actor)?.issue
            }
        })
    }

    /// # Errors
    /// A store failure.
    pub fn settle(&self, statement: &str, to: IssueStatus, why: &str) -> Result<Option<Issue>> {
        let (tx, project) = (&self.tx, self.project);
        let actor = IssueWriteActor::System {
            label: model::actor_label(statement),
        };
        let id = model::issue_id(project, statement);
        let Some(found) = Store::get_issue_in_project_tx(tx, project, id)? else {
            return Ok(None);
        };
        if found.status == to || found.status.is_terminal() || found.archived_at.is_some() {
            return Ok(None);
        }
        let mut note: String = why.chars().filter(|c| !c.is_control()).collect();
        note.truncate(note.floor_char_boundary(rsi_common::types::ISSUE_STATUS_NOTE_MAX_BYTES_V1));
        let note = (!note.trim().is_empty()).then_some(note);
        Ok(Some(Store::update_issue_status_noted_tx(
            tx,
            Some(project),
            id,
            to,
            &actor,
            note,
        )?))
    }

    /// # Errors
    /// A store failure.
    pub fn refresh(&self, issue: &Issue, statement: &str, head: &str) -> Result<Option<Issue>> {
        let body = headed(head, &issue.body);
        if body == issue.body {
            return Ok(None);
        }
        let label = model::actor_label(statement);
        Store::write_issue_body_as_system_tx(&self.tx, issue, body, &label).map(Some)
    }

    /// # Errors
    /// A store failure.
    pub fn commit(self, wrote: bool) -> Result<()> {
        if wrote {
            issue_write_before_commit()?;
            self.tx.commit_noting_issue_board(self.project)?;
        } else {
            self.tx.commit()?;
        }
        Ok(())
    }
}

const PAGE_ACT_SQL: &str =
    "SELECT display_number, status FROM issues WHERE id=?1 AND project_id=?2";

type Snapshot = (rsi_common::canvas::CanvasItemV1, Vec<u8>);
type Snapshots = Mutex<HashMap<Uuid, Arc<Snapshot>>>;

fn snapshots() -> &'static Snapshots {
    static LISTED: OnceLock<Snapshots> = OnceLock::new();
    LISTED.get_or_init(Snapshots::default)
}

fn render_page(conn: &rusqlite::Connection, project: Uuid) -> Result<Option<Snapshot>> {
    let Some(board) = board(project) else {
        return Ok(None);
    };
    let mut reports = BTreeMap::new();
    let mut acts = BTreeMap::new();
    for statement in board.phi.statements() {
        let issue = model::issue_id(project, &statement.id).to_string();
        let count: i64 = conn.query_row(REPORTS_SQL, [&issue], |row| row.get(0))?;
        reports.insert(statement.id.clone(), u64::try_from(count).unwrap_or(0));
        let act = conn
            .query_row(PAGE_ACT_SQL, params![issue, project.to_string()], |row| {
                Ok(model::Act {
                    number: row.get(0)?,
                    status: row.get(1)?,
                })
            })
            .optional()?;
        if let Some(act) = act {
            acts.insert(statement.id.clone(), act);
        }
    }
    let weights = model::weights(&board.phi, &reports);
    let rows: Vec<model::Row> = board
        .phi
        .statements()
        .iter()
        .filter_map(|statement| {
            Some(model::Row {
                statement: statement.clone(),
                verdict: board.verdicts.get(&statement.id)?.clone(),
                weight: weights.get(&statement.id).copied().unwrap_or(0),
                act: acts.get(&statement.id).cloned(),
            })
        })
        .collect();
    let computed_at = board
        .computed_at
        .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
    Ok(model::page_item(project, &rows, &computed_at))
}

// #8510: R7, the app refuses a payload that differs from the listed entry, so a get answers with what the newest list showed.
/// # Errors
/// A store failure.
fn listed_page(
    conn: &rusqlite::Connection,
    project: Uuid,
) -> Result<Option<rsi_common::canvas::CanvasItemV1>> {
    let rendered = render_page(conn, project)?.map(Arc::new);
    let mut listed = snapshots().lock().unwrap_or_else(PoisonError::into_inner);
    match rendered {
        Some(snapshot) => {
            let item = snapshot.0.clone();
            listed.insert(project, snapshot);
            Ok(Some(item))
        }
        None => {
            listed.remove(&project);
            Ok(None)
        }
    }
}

type Listing = Vec<(i64, rsi_common::canvas::CanvasItemV1)>;

// #8510: S8, the statements page is the first item of a project's first Canvas page.
/// # Errors
/// The failure of `stored`.
pub fn with_listed_page<E>(
    conn: &rusqlite::Connection,
    request: &rsi_common::remote_canvas_v2::ListCanvasRequestV2,
    before: Option<i64>,
    stored: impl FnOnce(&rusqlite::Connection, Uuid, Option<i64>, u8) -> std::result::Result<Listing, E>,
) -> std::result::Result<Listing, E> {
    let mut rows = stored(conn, request.project_id, before, request.limit)?;
    if before.is_none()
        && let Ok(Some(page)) = listed_page(conn, request.project_id)
    {
        rows.truncate(usize::from(request.limit));
        rows.insert(0, (i64::MAX, page));
    }
    Ok(rows)
}

/// # Errors
/// The failure of `stored`, which reads every item but the page.
pub fn detail_or_page<E>(
    conn: &rusqlite::Connection,
    request: &rsi_common::remote_canvas_v2::GetCanvasRequestV2,
    stored: impl FnOnce(&rusqlite::Connection, Uuid, Uuid) -> std::result::Result<Snapshot, E>,
) -> std::result::Result<Snapshot, E> {
    match page_detail(conn, request.project_id, request.item_id) {
        Ok(Some(page)) => Ok(page),
        _ => stored(conn, request.project_id, request.item_id),
    }
}

fn page_detail(conn: &rusqlite::Connection, project: Uuid, item: Uuid) -> Result<Option<Snapshot>> {
    if item != model::page_item_id(project) {
        return Ok(None);
    }
    let listed = snapshots()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&project)
        .cloned();
    match listed {
        Some(snapshot) => Ok(Some((*snapshot).clone())),
        None => render_page(conn, project),
    }
}

#[cfg(test)]
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn board_with(status: model::Status) -> Board {
        let phi = Phi::parse_stream(
            r#"{"id":"a","text":"The parent holds.","check":{"kind":"all"}}
               {"id":"b","parent":"a","text":"The part holds.","check":{"kind":"probe","probe":"door_slow"}}"#,
        )
        .unwrap();
        let verdict = Verdict::new(status, "last 24 h: 3 changes landed");
        Board {
            tip: "1".repeat(40),
            fresh: true,
            design: None,
            verdicts: BTreeMap::from([
                ("a".to_owned(), verdict.clone()),
                ("b".to_owned(), verdict),
            ]),
            phi,
            computed_at: Utc::now(),
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn the_statements_page_is_first_on_the_first_page_only_8510() {
        let store = Store::open_in_memory().unwrap();
        let project = Uuid::new_v4();
        let request = rsi_common::remote_canvas_v2::ListCanvasRequestV2 {
            project_id: project,
            limit: 2,
            cursor: None,
        };
        let published = |sequence: i64| {
            let item = rsi_common::canvas::CanvasItemV1 {
                id: Uuid::new_v4(),
                project_id: project,
                source_session_id: Uuid::new_v4(),
                issue_id: None,
                title: "an agent item".into(),
                kind: rsi_common::canvas::CanvasKindV1::Html,
                version: 1,
                content_type: "text/html".into(),
                byte_length: 1,
                sha256: "0".repeat(64),
                created_at: "2026-01-01T00:00:00.000000000Z".into(),
            };
            (sequence, item)
        };
        let listed = |before: Option<i64>| {
            let fetched = vec![published(9), published(8), published(7)];
            with_listed_page(&store.conn, &request, before, |_, _, _, _| {
                Ok::<_, ()>(fetched)
            })
            .unwrap()
        };
        let sequences = |before: Option<i64>| -> Vec<i64> {
            listed(before)
                .into_iter()
                .map(|(sequence, _)| sequence)
                .collect()
        };
        assert_eq!(
            sequences(None),
            vec![9, 8, 7],
            "no statements, no page item"
        );
        publish_board(project, board_with(model::Status::Unknown));
        assert_eq!(listed(None)[0].1.id, model::page_item_id(project));
        assert_eq!(
            sequences(None),
            vec![i64::MAX, 9, 8],
            "the page leads and the cursor still pages"
        );
        assert_eq!(
            sequences(Some(8)),
            vec![9, 8, 7],
            "an older page is left alone"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn r7_a_get_answers_with_the_page_the_newest_list_showed_8510() {
        let store = Store::open_in_memory().unwrap();
        let project = Uuid::new_v4();
        let page = model::page_item_id(project);
        assert!(listed_page(&store.conn, project).unwrap().is_none());
        assert!(page_detail(&store.conn, project, page).unwrap().is_none());

        publish_board(project, board_with(model::Status::False));
        let listed = listed_page(&store.conn, project).unwrap().unwrap();
        assert_eq!(listed.id, page);
        assert_eq!(listed.kind, rsi_common::canvas::CanvasKindV1::Graph3d);
        assert!(listed.source_session_id.is_nil());
        assert!(
            listed.title.contains("0 true, 2 false, 0 not known"),
            "{}",
            listed.title
        );

        publish_board(project, board_with(model::Status::True));
        let (item, payload) = page_detail(&store.conn, project, page).unwrap().unwrap();
        assert_eq!(
            item, listed,
            "a get after the page changed still answers the listed entry"
        );
        assert_eq!(payload.len(), listed.byte_length as usize);

        let relisted = listed_page(&store.conn, project).unwrap().unwrap();
        assert_eq!(relisted.id, page, "the changed page keeps its one id");
        assert_ne!(relisted.sha256, listed.sha256, "and shows at the next list");
        let (item, _) = page_detail(&store.conn, project, page).unwrap().unwrap();
        assert_eq!(item.sha256, relisted.sha256);
        assert!(
            page_detail(&store.conn, project, Uuid::new_v4())
                .unwrap()
                .is_none()
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn the_page_shows_each_statement_with_its_issue_and_weight_8510() {
        let store = Store::open_in_memory().unwrap();
        let project = Uuid::new_v4();
        let now = Utc::now();
        store
            .insert_project(&rsi_common::types::Project {
                id: project,
                name: "page".into(),
                path: None,
                description: None,
                color: rsi_common::types::Project::DEFAULT_COLOR.into(),
                context_files: None,
                created_at: now,
                updated_at: now,
            })
            .unwrap();
        publish_board(project, board_with(model::Status::False));
        let open = || {
            let pass = store.begin_statement_pass(project).unwrap();
            let issue = pass.open("b", "Statement b", "body").unwrap();
            pass.commit(true).unwrap();
            issue
        };
        let issue = open();
        assert_eq!(store.bound_statement(&issue).unwrap().as_deref(), Some("b"));
        assert_eq!(open().id, issue.id, "one Issue per statement");
        let (_, payload) = render_page(&store.conn, project).unwrap().unwrap();
        let text = String::from_utf8(payload).unwrap();
        assert!(
            text.contains(&format!("#{} Open", issue.display_number)),
            "{text}"
        );
        assert!(text.contains("no Issue yet"), "{text}");
        assert!(text.contains("False today (2)"), "{text}");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn a_reopening_older_than_256_events_still_starts_the_opening_8536() {
        let store = Store::open_in_memory().unwrap();
        let project = Uuid::new_v4();
        let now = Utc::now();
        store
            .insert_project(&rsi_common::types::Project {
                id: project,
                name: "opening".into(),
                path: None,
                description: None,
                color: rsi_common::types::Project::DEFAULT_COLOR.into(),
                context_files: None,
                created_at: now,
                updated_at: now,
            })
            .unwrap();
        let pass = store.begin_statement_pass(project).unwrap();
        pass.open("b", "Statement b", "body").unwrap();
        let closed = pass.settle("b", IssueStatus::Closed, "true").unwrap();
        let closed_at = closed.unwrap().closed_at.unwrap();
        let mut issue = pass.open("b", "Statement b", "body").unwrap();
        for revision in 0..300 {
            let head = format!("revision {revision}");
            issue = pass.refresh(&issue, "b", &head).unwrap().unwrap();
        }
        pass.commit(true).unwrap();
        let opening = store.statement_issue(project, "b").unwrap().unwrap();
        assert!(
            opening.opened_at > closed_at,
            "opened {} after the close {closed_at}",
            opening.opened_at
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn a_refusal_older_than_4096_landings_of_the_same_day_still_counts_8536() {
        let store = Store::open_in_memory().unwrap();
        let project = Uuid::new_v4();
        let now = Utc::now();
        let stamp = |hours: i64| {
            (now - chrono::TimeDelta::hours(hours))
                .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
        };
        let settled = |state: &str, from: u32, to: u32, at: String| {
            store
                .conn
                .execute(
                    "WITH RECURSIVE n(i) AS (SELECT ?5 UNION ALL SELECT i+1 FROM n WHERE i<?6)
                     INSERT INTO rolling_queue_entries(id,project_id,repo_path,source_commit,
                       source_session_id,binding,hot_files_json,test_filters_json,state,
                       idempotency_key,enqueued_at,finished_at,row_version)
                     SELECT printf('00000000-0000-4000-8000-%012x',i),?1,'/repo',printf('%040x',i),
                       ?2,'unbound','[]','[]',?3,printf('k%d',i),?4,?4,1 FROM n",
                    params![
                        project.to_string(),
                        Uuid::new_v4().to_string(),
                        state,
                        at,
                        from,
                        to
                    ],
                )
                .unwrap();
        };
        settled("refused", 1, 1, stamp(2));
        settled("published", 2, 4097, stamp(1));
        let since = now - chrono::TimeDelta::hours(24);
        let (waits, refused) = store.door_waits(project, since).unwrap();
        assert_eq!((waits.len(), refused), (4096, 1));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn the_queue_history_reads_search_an_index_by_time_8536() {
        let store = Store::open_in_memory().unwrap();
        let plan = |sql: &str, values: &[&str]| -> String {
            let explain = format!("EXPLAIN QUERY PLAN {sql}");
            let mut statement = store.conn.prepare(&explain).unwrap();
            let rows = statement
                .query_map(rusqlite::params_from_iter(values), |row| {
                    row.get::<_, String>(3)
                })
                .unwrap();
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .unwrap()
                .join("\n")
        };
        let waits = plan(DOOR_WAITS_SQL, &["project", "since"]);
        assert!(
            waits.contains("rolling_queue_settled_project_finished")
                && waits.contains("finished_at>?"),
            "{waits}"
        );
        let receipts = plan(QA_RECEIPTS_SQL, &["project", "2", "since"]);
        assert!(
            receipts.contains("rolling_queue_events_qa_finished_at (at>?)"),
            "{receipts}"
        );
    }

    fn statement_reporter_fixture() -> (Store, Uuid, Uuid, Issue) {
        let store = Store::open_in_memory().unwrap();
        let project = Uuid::new_v4();
        let now = Utc::now();
        store
            .insert_project(&rsi_common::types::Project {
                id: project,
                name: "reports".into(),
                path: None,
                description: None,
                color: rsi_common::types::Project::DEFAULT_COLOR.into(),
                context_files: None,
                created_at: now,
                updated_at: now,
            })
            .unwrap();
        let mut ids = Vec::new();
        for kind in [
            rsi_common::types::SessionKind::Group,
            rsi_common::types::SessionKind::Epic,
            rsi_common::types::SessionKind::Task,
        ] {
            let id = Uuid::new_v4();
            let mut session =
                crate::test_support::test_session(id, std::path::PathBuf::from("/tmp/statements"));
            session.project_id = Some(project);
            session.session_kind = kind;
            session.parent_id = ids.last().copied();
            store.insert_session(&session).unwrap();
            ids.push(id);
        }
        store.set_lead_session(ids[1], Some(ids[2])).unwrap();
        publish_board(project, board_with(model::Status::False));
        let pass = store.begin_statement_pass(project).unwrap();
        let issue = pass.open("b", "Statement b", "body").unwrap();
        pass.commit(true).unwrap();
        (store, project, ids[2], issue)
    }

    fn attach_report(
        store: &Store,
        project: Uuid,
        caller: Uuid,
        issue_number: i64,
        key: &str,
        body: String,
    ) -> (crate::store::issues::IdempotentIssueCreate, bool) {
        let new = NewIssue {
            project_id: project,
            title: "report about statement b".into(),
            body,
            labels: vec!["bug".into()],
            priority: Some(3),
            created_by_session_id: Some(caller),
            assignee: None,
            idea_id: None,
            source_event_id: None,
            source_finding_ref: None,
        };
        let mut attach = rsi_common::decision::DecisionAttach {
            number: issue_number,
            applied: false,
        };
        let outcome = store
            .create_agent_issue_with_decision(
                caller,
                Uuid::new_v5(&caller, key.as_bytes()),
                &new,
                key,
                false,
                &[],
                &mut attach,
                None,
            )
            .unwrap();
        (outcome, attach.applied)
    }

    fn page_explanation(store: &Store, project: Uuid, id: &str) -> String {
        let (_, payload) = render_page(&store.conn, project).unwrap().unwrap();
        let graph: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        graph["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["id"].as_str() == Some(id))
            .unwrap()["explanation"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn an_attached_report_raises_statement_and_parent_weight_once_8796() {
        let (store, project, caller, issue) = statement_reporter_fixture();
        assert_eq!(store.statement_reports(project, "b").unwrap(), 0);
        assert_eq!(store.statement_reports(project, "a").unwrap(), 0);
        assert!(page_explanation(&store, project, "b").contains("Weight: 0 reports."));
        assert!(page_explanation(&store, project, "a").contains("Weight: 0 reports."));

        let (first, applied) = attach_report(
            &store,
            project,
            caller,
            issue.display_number,
            "report-1",
            "[observed] report about statement b".into(),
        );
        assert!(applied);
        assert_eq!(first.evidence_added_to, Some(issue.display_number));
        assert_eq!(store.statement_reports(project, "b").unwrap(), 1);
        assert_eq!(store.statement_reports(project, "a").unwrap(), 0);
        assert!(page_explanation(&store, project, "b").contains("Weight: 1 reports."));
        assert!(page_explanation(&store, project, "a").contains("Weight: 1 reports."));

        let (replay, _) = attach_report(
            &store,
            project,
            caller,
            issue.display_number,
            "report-1",
            "[observed] report about statement b".into(),
        );
        assert!(replay.deduplicated && replay.create_fields_match);
        assert_eq!(replay.evidence_added_to, Some(issue.display_number));
        assert_eq!(store.statement_reports(project, "b").unwrap(), 1);
        assert!(page_explanation(&store, project, "b").contains("Weight: 1 reports."));
        assert!(page_explanation(&store, project, "a").contains("Weight: 1 reports."));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn a_multipart_report_raises_statement_weight_by_one_8796() {
        let (store, project, caller, issue) = statement_reporter_fixture();
        let (outcome, applied) = attach_report(
            &store,
            project,
            caller,
            issue.display_number,
            "large-report",
            "x".repeat(65_000),
        );
        assert!(applied);
        assert_eq!(outcome.evidence_added_to, Some(issue.display_number));
        let chunks: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM issue_handoffs WHERE issue_id=?1",
                [issue.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            chunks >= 2,
            "expected a chunked report, got {chunks} row(s)"
        );
        assert_eq!(store.statement_reports(project, "b").unwrap(), 1);
        assert!(page_explanation(&store, project, "b").contains("Weight: 1 reports."));
        let (replay, _) = attach_report(
            &store,
            project,
            caller,
            issue.display_number,
            "large-report",
            "x".repeat(65_000),
        );
        assert!(replay.deduplicated && replay.create_fields_match);
        assert_eq!(store.statement_reports(project, "b").unwrap(), 1);
        let (_, applied) = attach_report(
            &store,
            project,
            caller,
            issue.display_number,
            "second-large-report",
            "y".repeat(65_000),
        );
        assert!(applied);
        assert_eq!(store.statement_reports(project, "b").unwrap(), 2);
        assert!(page_explanation(&store, project, "a").contains("Weight: 2 reports."));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn daemon_notes_on_a_statement_issue_never_raise_its_report_count_8796() {
        let (store, project, caller, issue) = statement_reporter_fixture();
        let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        let note_keys = [
            format!(
                "{}{}:capacity",
                rsi_common::types::AUTO_DISPATCH_NOTE_KEY_PREFIX,
                issue.id
            ),
            format!("kaizen-intake:v1:auto-dispatch-retry:{}", Uuid::new_v4()),
            format!("kaizen-intake:v1:satellite-outcome:{}", Uuid::new_v4()),
            format!("kaizen-intake:v1:satellite-placed:{}", Uuid::new_v4()),
            format!("kaizen-intake:v1:issue-review:{}", Uuid::new_v4()),
        ];
        for key in note_keys {
            store
                .conn
                .execute(
                    "INSERT INTO issue_handoffs
                     (issue_id,sequence,project_id,author_session_id,idempotency_key,body,created_at)
                     SELECT ?1,COALESCE(MAX(sequence),0)+1,?2,?3,?4,'daemon note',?5
                     FROM issue_handoffs WHERE issue_id=?1",
                    params![
                        issue.id.to_string(),
                        project.to_string(),
                        Uuid::nil().to_string(),
                        key,
                        &now,
                    ],
                )
                .unwrap();
            assert_eq!(store.statement_reports(project, "b").unwrap(), 0);
        }
        assert!(page_explanation(&store, project, "b").contains("Weight: 0 reports."));

        let (outcome, applied) = attach_report(
            &store,
            project,
            caller,
            issue.display_number,
            "real-report",
            "[observed] real report".into(),
        );
        assert!(applied);
        assert_eq!(outcome.evidence_added_to, Some(issue.display_number));
        assert_eq!(store.statement_reports(project, "b").unwrap(), 1);
        assert!(page_explanation(&store, project, "b").contains("Weight: 1 reports."));
    }
}
