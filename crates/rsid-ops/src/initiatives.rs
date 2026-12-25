//! #5435 (#5431 I1): initiatives over Issues. The store reads and writes of
//! the initiative tables (`initiatives`, `initiative_issues`, `initiative_updates`)
//! and the one handler behind the operator RPCs and the three agent verbs.
//! rsid only dispatches here (it sits at its crate-size ceiling).
//!
//! - Nesting: a same-project parent, at most [`INITIATIVE_MAX_DEPTH`] levels;
//!   a re-parent under the initiative itself or a descendant is refused
//!   [`INITIATIVE_PARENT_CYCLE`]. Both are checked in the writing transaction.
//! - One live initiative per Issue; a move or clear stamps `unlinked_at` on the
//!   live link and keeps it as history.
//! - Health is the newest update's; an initiative that owes updates (Planned,
//!   Active) is overdue past (newest update, else creation) + cadence.
//! - Reads select first, then enrich (#5466): a list seeks its page of at most
//!   [`INITIATIVE_LIST_LIMIT`] initiatives by creation; each selected
//!   initiative gets its level (ancestor walk), its newest update (one index
//!   seek) and a rollup over itself and its descendants: linked unarchived
//!   Issues by status and the published merge-queue entries naming them (Issue
//!   numbers are global; one index seek per Issue). A rollup walks at most
//!   [`INITIATIVE_ROLLUP_INITIATIVES_LIMIT`] initiatives and
//!   [`INITIATIVE_ROLLUP_LINKS_LIMIT`] live links and says `truncated` past
//!   them, so no read grows with unrelated landings or older updates.
//! - A create replay compares the stored creation fingerprint (#5467).
//! - Agent authority is the guarded Issue authority of the project
//!   (`Store::agent_initiative_project`), resolved before any read or write.
//!
//! Decisions: `thoughts/shared/plans/2026-10-29-initiatives-i1-data-model.md`.

use crate::error::{DaemonError, Result};
use crate::store::Store;
use chrono::{DateTime, Duration, NaiveDate, SecondsFormat, Utc};
use rsi_common::initiatives::{
    AgentCreateInitiativeRequestV1, AgentCreateInitiativeResultV1, AgentListInitiativesRequestV1,
    AgentListInitiativesResultV1, CreateInitiativeParams, CreateInitiativeResult,
    GetInitiativeParams, INITIATIVE_DEFAULT_CADENCE_DAYS, INITIATIVE_DEPTH_EXCEEDED,
    INITIATIVE_IDEMPOTENCY_CONFLICT, INITIATIVE_INVALID_REQUEST, INITIATIVE_ISSUE_NOT_FOUND,
    INITIATIVE_ISSUES_LIMIT, INITIATIVE_LIST_LIMIT, INITIATIVE_MAX_DEPTH, INITIATIVE_NOT_FOUND,
    INITIATIVE_PARENT_CYCLE, INITIATIVE_RECENT_LANDING_DAYS, INITIATIVE_ROLLUP_INITIATIVES_LIMIT,
    INITIATIVE_ROLLUP_LINKS_LIMIT, INITIATIVE_STALE_VERSION, INITIATIVE_UPDATES_DEFAULT,
    Initiative, InitiativeAuthor, InitiativeDetail, InitiativeHealth, InitiativeIssueRef,
    InitiativeOwner, InitiativeProvenanceV1, InitiativeRollup, InitiativeStatus, InitiativeSummary,
    InitiativeUpdate, LinkInitiativeIssueParams, LinkInitiativeIssueResult, ListInitiativesParams,
    ListInitiativesResult, PostInitiativeUpdateParams, PostInitiativeUpdateResult,
    UpdateInitiativeParams, decode,
};
use rsi_common::rpc::RpcRequest;
use rsi_common::types::IssueStatus;
use rusqlite::{OptionalExtension, Row, Transaction, TransactionBehavior, params};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use uuid::Uuid;

/// The operator-only RPC methods (default-denied to tokened callers).
pub const OPERATOR_METHODS: &[&str] = &[
    "CreateInitiative",
    "UpdateInitiative",
    "GetInitiative",
    "ListInitiatives",
    "LinkInitiativeIssue",
    "PostInitiativeUpdate",
];

#[must_use]
pub fn is_operator_method(method: &str) -> bool {
    OPERATOR_METHODS.contains(&method)
}

/// The agent verbs (catalogued in `rsi_common::agent_control_schema`).
pub const AGENT_METHODS: &[&str] = &[
    "AgentCreateInitiative",
    "AgentListInitiatives",
    "AgentPostInitiativeUpdate",
    "AgentLinkInitiativeIssue",
];

/// Every method [`handle`] serves; rsid routes them with one guard arm.
#[must_use]
pub fn is_method(method: &str) -> bool {
    AGENT_METHODS.contains(&method) || is_operator_method(method)
}

const SELECT_ONE: &str = "SELECT id,project_id,parent_id,title,strategy,owner,target_date,status,\
    update_cadence_days,row_version,created_at,updated_at FROM initiatives WHERE id=?1";
const SELECT_BY_KEY: &str = "SELECT id,creation_fingerprint FROM initiatives \
    WHERE project_id=?1 AND idempotency_key=?2";
/// The initiative and its ancestors, nearest first (bounded against corrupt rows).
const ANCESTORS: &str = "WITH RECURSIVE up(id,parent_id,n) AS (
        SELECT id,parent_id,1 FROM initiatives WHERE id=?1
        UNION ALL SELECT i.id,i.parent_id,up.n+1 FROM up CROSS JOIN initiatives i ON i.id=up.parent_id
        WHERE up.n<64)
    SELECT id FROM up ORDER BY n";
/// Levels in the subtree rooted at ?1, itself included.
const HEIGHT: &str = "WITH RECURSIVE down(id,n) AS (
        SELECT ?1,1
        UNION ALL SELECT i.id,down.n+1 FROM initiatives i JOIN down ON i.parent_id=down.id
        WHERE down.n<64)
    SELECT MAX(n) FROM down";
// The bounded reads (#5466) name their index with INDEXED BY, so a plan that
// would scan a table fails to prepare instead of silently growing with history;
// CROSS JOIN fixes the loop order (the selected rows drive every seek).
/// The page of a list, oldest first.
const PAGE: &str = "SELECT id,project_id,parent_id,title,strategy,owner,target_date,status,\
    update_cadence_days,row_version,created_at,updated_at \
    FROM initiatives INDEXED BY idx_initiatives_project_created \
    WHERE project_id=?1 ORDER BY created_at,id LIMIT ?2";
/// The newest update of one initiative.
const LATEST_UPDATE: &str = "SELECT health,created_at \
    FROM initiative_updates INDEXED BY idx_initiative_updates_latest \
    WHERE initiative_id=?1 ORDER BY created_at DESC,id DESC LIMIT 1";
/// The rollup of initiative ?1 over itself and its descendants. The walk takes
/// at most ?2 initiatives and ?3 live links (one more of each detects the cut);
/// each linked Issue's landings are a seek on its published entries. Nothing
/// reads history outside the selected subtree and its Issues.
const ROLLUP: &str = "WITH RECURSIVE
    walk(id,n) AS (
        SELECT ?1,0
        UNION ALL SELECT i.id,walk.n+1
        FROM walk CROSS JOIN initiatives i INDEXED BY idx_initiatives_parent
            ON i.parent_id=walk.id
        WHERE walk.n<8
        LIMIT ?2+1),
    tree AS (SELECT id FROM walk LIMIT ?2),
    linked AS (
        SELECT l.issue_id
        FROM tree CROSS JOIN initiative_issues l INDEXED BY idx_initiative_issues_initiative
            ON l.initiative_id=tree.id AND l.unlinked_at IS NULL
        LIMIT ?3+1),
    counted AS (SELECT issue_id FROM linked LIMIT ?3),
    member AS (
        SELECT i.status AS status,
            (SELECT COUNT(*) FROM rolling_queue_entries r INDEXED BY idx_rolling_queue_published_issue
             WHERE r.project_id=i.project_id AND r.issue=i.display_number AND r.state='published') AS landings,
            (SELECT MAX(r.finished_at) FROM rolling_queue_entries r INDEXED BY idx_rolling_queue_published_issue
             WHERE r.project_id=i.project_id AND r.issue=i.display_number AND r.state='published') AS last_landed,
            (SELECT COUNT(*) FROM rolling_queue_entries r INDEXED BY idx_rolling_queue_published_issue
             WHERE r.project_id=i.project_id AND r.issue=i.display_number AND r.state='published'
                AND r.finished_at>=?4) AS recent
        FROM counted CROSS JOIN issues i ON i.id=counted.issue_id AND i.archived_at IS NULL)
    SELECT (SELECT COUNT(*) FROM walk)>?2 OR (SELECT COUNT(*) FROM linked)>?3,
        COUNT(*),COALESCE(SUM(status='Open'),0),COALESCE(SUM(status='InProgress'),0),
        COALESCE(SUM(status='Closed'),0),COALESCE(SUM(status='Cancelled'),0),
        COALESCE(SUM(landings),0),MAX(last_landed),COALESCE(SUM(recent),0)
    FROM member";
/// Direct children of ?1, oldest first.
const CHILDREN: &str = "SELECT id FROM initiatives INDEXED BY idx_initiatives_parent \
    WHERE parent_id=?1 ORDER BY created_at,id LIMIT 500";
/// The live links of ?1 to unarchived Issues, in link order.
const DIRECT_ISSUES: &str = "SELECT i.display_number,i.title,i.status,l.linked_at \
    FROM initiative_issues l INDEXED BY idx_initiative_issues_initiative \
    CROSS JOIN issues i ON i.id=l.issue_id AND i.archived_at IS NULL \
    WHERE l.initiative_id=?1 AND l.unlinked_at IS NULL ORDER BY l.linked_at,l.id LIMIT ?2";
const UPDATES_NEWEST: &str = "SELECT id,initiative_id,health,body,author_kind,author_session_id,\
    created_at FROM initiative_updates INDEXED BY idx_initiative_updates_latest \
    WHERE initiative_id=?1 ORDER BY created_at DESC,id DESC LIMIT ?2";
const UPDATE_BY_KEY: &str = "SELECT id,initiative_id,health,body,author_kind,author_session_id,\
    created_at FROM initiative_updates WHERE initiative_id=?1 AND idempotency_key=?2";

fn refuse(code: &str) -> DaemonError {
    DaemonError::InvalidParam(code.into())
}

fn now_text(now: DateTime<Utc>) -> String {
    now.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn corrupt(what: &str) -> DaemonError {
    DaemonError::Store(format!("initiative store holds an invalid {what}"))
}

fn uuid(text: &str) -> Result<Uuid> {
    Uuid::parse_str(text).map_err(|_| corrupt("id"))
}

fn time(text: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text)
        .map(|at| at.with_timezone(&Utc))
        .map_err(|_| corrupt("timestamp"))
}

/// Initiative columns as stored, decoded by [`RawInitiative::decode`].
struct RawInitiative {
    id: String,
    project_id: String,
    parent_id: Option<String>,
    title: String,
    strategy: String,
    owner: String,
    target_date: Option<String>,
    status: String,
    update_cadence_days: i64,
    row_version: i64,
    created_at: String,
    updated_at: String,
}

impl RawInitiative {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            project_id: row.get(1)?,
            parent_id: row.get(2)?,
            title: row.get(3)?,
            strategy: row.get(4)?,
            owner: row.get(5)?,
            target_date: row.get(6)?,
            status: row.get(7)?,
            update_cadence_days: row.get(8)?,
            row_version: row.get(9)?,
            created_at: row.get(10)?,
            updated_at: row.get(11)?,
        })
    }

    fn decode(self) -> Result<Initiative> {
        Ok(Initiative {
            id: uuid(&self.id)?,
            project_id: uuid(&self.project_id)?,
            parent_id: self.parent_id.as_deref().map(uuid).transpose()?,
            title: self.title,
            strategy: self.strategy,
            owner: InitiativeOwner::parse(&self.owner).ok_or_else(|| corrupt("owner"))?,
            target_date: self
                .target_date
                .as_deref()
                .map(|date| NaiveDate::parse_from_str(date, "%Y-%m-%d"))
                .transpose()
                .map_err(|_| corrupt("target date"))?,
            status: InitiativeStatus::parse(&self.status).ok_or_else(|| corrupt("status"))?,
            update_cadence_days: u32::try_from(self.update_cadence_days)
                .map_err(|_| corrupt("cadence"))?,
            row_version: self.row_version,
            created_at: time(&self.created_at)?,
            updated_at: time(&self.updated_at)?,
        })
    }
}

fn load(conn: &rusqlite::Connection, id: Uuid) -> Result<Option<Initiative>> {
    conn.query_row(SELECT_ONE, [id.to_string()], RawInitiative::read)
        .optional()?
        .map(RawInitiative::decode)
        .transpose()
}

fn load_in(conn: &rusqlite::Connection, id: Uuid, project: Uuid) -> Result<Initiative> {
    load(conn, id)?
        .filter(|initiative| initiative.project_id == project)
        .ok_or_else(|| refuse(INITIATIVE_NOT_FOUND))
}

fn ancestors(conn: &rusqlite::Connection, id: Uuid) -> Result<Vec<Uuid>> {
    let mut statement = conn.prepare_cached(ANCESTORS)?;
    let ids = statement
        .query_map([id.to_string()], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ids.iter().map(|id| uuid(id)).collect()
}

fn height(conn: &rusqlite::Connection, id: Uuid) -> Result<u32> {
    let levels: i64 = conn.query_row(HEIGHT, [id.to_string()], |row| row.get(0))?;
    u32::try_from(levels).map_err(|_| corrupt("tree"))
}

/// Refuse placing a subtree of `subtree_height` levels under `parent`.
fn check_depth(conn: &rusqlite::Connection, parent: Uuid, subtree_height: u32) -> Result<()> {
    let parent_level = u32::try_from(ancestors(conn, parent)?.len()).unwrap_or(u32::MAX);
    if parent_level.saturating_add(subtree_height) > INITIATIVE_MAX_DEPTH {
        return Err(refuse(INITIATIVE_DEPTH_EXCEEDED));
    }
    Ok(())
}

fn immediate(store: &Store) -> Result<Transaction<'_>> {
    Ok(Transaction::new_unchecked(
        &store.conn,
        TransactionBehavior::Immediate,
    )?)
}

/// The immutable fingerprint of a create request (#5467): a SHA-256 over every
/// creation field, length-prefixed, with the effective defaults applied, so an
/// omitted field and its explicit default are the same request. A replay
/// compares it, never the initiative's current (mutable) fields.
fn creation_fingerprint(params: &CreateInitiativeParams) -> String {
    let project = params.project_id.to_string();
    let parent = params
        .parent_id
        .map(|parent| parent.to_string())
        .unwrap_or_default();
    let target = params
        .target_date
        .map(|date| date.to_string())
        .unwrap_or_default();
    let cadence = params
        .update_cadence_days
        .unwrap_or(INITIATIVE_DEFAULT_CADENCE_DAYS)
        .to_string();
    let mut hasher = Sha256::new();
    for field in [
        "initiative-create-v1",
        &project,
        &parent,
        &params.title,
        &params.strategy,
        params.owner.as_str(),
        &target,
        params.status.as_str(),
        &cadence,
    ] {
        hasher.update(u64::try_from(field.len()).unwrap_or(u64::MAX).to_be_bytes());
        hasher.update(field.as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// `CreateInitiative`.
///
/// # Errors
/// [`INITIATIVE_INVALID_REQUEST`] (also for an unknown project),
/// [`INITIATIVE_NOT_FOUND`] for a parent outside the project,
/// [`INITIATIVE_DEPTH_EXCEEDED`], [`INITIATIVE_IDEMPOTENCY_CONFLICT`].
pub fn create(store: &Store, params: &CreateInitiativeParams) -> Result<CreateInitiativeResult> {
    create_as(store, params, None)
}

fn create_as(
    store: &Store,
    params: &CreateInitiativeParams,
    actor: Option<Uuid>,
) -> Result<CreateInitiativeResult> {
    params.validate().map_err(refuse)?;
    let tx = immediate(store)?;
    let project = params.project_id.to_string();
    let fingerprint = creation_fingerprint(params);
    let replay: Option<(String, String)> = tx
        .query_row(
            SELECT_BY_KEY,
            params![project, params.idempotency_key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((existing, stored)) = replay {
        if stored != fingerprint {
            return Err(refuse(INITIATIVE_IDEMPOTENCY_CONFLICT));
        }
        return Ok(CreateInitiativeResult {
            initiative: load(&tx, uuid(&existing)?)?.ok_or_else(|| corrupt("replay"))?,
            deduplicated: true,
        });
    }
    let known: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM projects WHERE id=?1)",
        [&project],
        |row| row.get(0),
    )?;
    if !known {
        return Err(refuse(INITIATIVE_INVALID_REQUEST));
    }
    if let Some(parent) = params.parent_id {
        load_in(&tx, parent, params.project_id)?;
        check_depth(&tx, parent, 1)?;
    }
    let id = Uuid::new_v4();
    let now = now_text(Utc::now());
    tx.execute(
        "INSERT INTO initiatives(id,project_id,parent_id,title,strategy,owner,target_date,status,
            update_cadence_days,idempotency_key,creation_fingerprint,row_version,created_at,updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?12,1,?11,?11)",
        params![
            id.to_string(),
            project,
            params.parent_id.map(|parent| parent.to_string()),
            params.title,
            params.strategy,
            params.owner.as_str(),
            params.target_date.map(|date| date.to_string()),
            params.status.as_str(),
            params
                .update_cadence_days
                .unwrap_or(INITIATIVE_DEFAULT_CADENCE_DAYS),
            params.idempotency_key,
            now,
            fingerprint,
        ],
    )?;
    if let Some(session_id) = actor {
        let provenance = InitiativeProvenanceV1 {
            session_id,
            at: now.clone(),
        };
        store.record_initiative_provenance(id, &provenance)?;
    }
    let initiative = load(&tx, id)?.ok_or_else(|| corrupt("insert"))?;
    tx.commit()?;
    Ok(CreateInitiativeResult {
        initiative,
        deduplicated: false,
    })
}

/// `UpdateInitiative`: CAS on `expected_row_version`.
///
/// # Errors
/// [`INITIATIVE_NOT_FOUND`], [`INITIATIVE_STALE_VERSION`],
/// [`INITIATIVE_PARENT_CYCLE`], [`INITIATIVE_DEPTH_EXCEEDED`].
pub fn update(store: &Store, params: &UpdateInitiativeParams) -> Result<Initiative> {
    params.validate().map_err(refuse)?;
    let tx = immediate(store)?;
    let mut next = load(&tx, params.initiative_id)?.ok_or_else(|| refuse(INITIATIVE_NOT_FOUND))?;
    if next.row_version != params.expected_row_version {
        return Err(refuse(INITIATIVE_STALE_VERSION));
    }
    if let Some(parent) = params.parent_id
        && next.parent_id != Some(parent)
    {
        load_in(&tx, parent, next.project_id)?;
        if ancestors(&tx, parent)?.contains(&next.id) {
            return Err(refuse(INITIATIVE_PARENT_CYCLE));
        }
        check_depth(&tx, parent, height(&tx, next.id)?)?;
        next.parent_id = Some(parent);
    }
    if params.clear_parent {
        next.parent_id = None;
    }
    if params.clear_target_date {
        next.target_date = None;
    }
    next.title = params.title.clone().unwrap_or(next.title);
    next.strategy = params.strategy.clone().unwrap_or(next.strategy);
    next.owner = params.owner.unwrap_or(next.owner);
    next.target_date = params.target_date.or(next.target_date);
    next.status = params.status.unwrap_or(next.status);
    next.update_cadence_days = params
        .update_cadence_days
        .unwrap_or(next.update_cadence_days);
    let changed = tx.execute(
        "UPDATE initiatives SET parent_id=?3,title=?4,strategy=?5,owner=?6,target_date=?7,
            status=?8,update_cadence_days=?9,row_version=row_version+1,updated_at=?10
         WHERE id=?1 AND row_version=?2",
        params![
            next.id.to_string(),
            params.expected_row_version,
            next.parent_id.map(|parent| parent.to_string()),
            next.title,
            next.strategy,
            next.owner.as_str(),
            next.target_date.map(|date| date.to_string()),
            next.status.as_str(),
            next.update_cadence_days,
            now_text(Utc::now()),
        ],
    )?;
    if changed != 1 {
        return Err(refuse(INITIATIVE_STALE_VERSION));
    }
    let initiative = load(&tx, next.id)?.ok_or_else(|| corrupt("update"))?;
    tx.commit()?;
    Ok(initiative)
}

fn count(row: &Row<'_>, index: usize) -> rusqlite::Result<u32> {
    Ok(u32::try_from(row.get::<_, i64>(index)?).unwrap_or(u32::MAX))
}

fn sql_limit(limit: usize) -> i64 {
    i64::try_from(limit).unwrap_or(i64::MAX)
}

/// The bounded rollup of `id` over itself and its descendants ([`ROLLUP`]);
/// `landings_recent` counts the landings of the
/// [`INITIATIVE_RECENT_LANDING_DAYS`] days before `now` (#5436).
fn rollup(conn: &rusqlite::Connection, id: &str, now: DateTime<Utc>) -> Result<InitiativeRollup> {
    let since = now_text(now - Duration::days(INITIATIVE_RECENT_LANDING_DAYS));
    let (mut rollup, last_landed) = conn.prepare_cached(ROLLUP)?.query_row(
        params![
            id,
            sql_limit(INITIATIVE_ROLLUP_INITIATIVES_LIMIT),
            sql_limit(INITIATIVE_ROLLUP_LINKS_LIMIT),
            since
        ],
        |row| {
            Ok((
                InitiativeRollup {
                    truncated: row.get(0)?,
                    issues_total: count(row, 1)?,
                    issues_open: count(row, 2)?,
                    issues_in_progress: count(row, 3)?,
                    issues_closed: count(row, 4)?,
                    issues_cancelled: count(row, 5)?,
                    landings: count(row, 6)?,
                    landings_recent: count(row, 8)?,
                    last_landed_at: None,
                },
                row.get::<_, Option<String>>(7)?,
            ))
        },
    )?;
    rollup.last_landed_at = last_landed.as_deref().map(time).transpose()?;
    Ok(rollup)
}

/// The summary of one selected initiative: its level (an ancestor walk of at
/// most [`INITIATIVE_MAX_DEPTH`] rows), its newest update (one index seek) and
/// its bounded rollup. Work depends on the initiative and its subtree only.
fn summary(
    conn: &rusqlite::Connection,
    initiative: Initiative,
    now: DateTime<Utc>,
) -> Result<InitiativeSummary> {
    let id = initiative.id.to_string();
    let depth =
        u32::try_from(ancestors(conn, initiative.id)?.len()).map_err(|_| corrupt("tree"))?;
    let latest: Option<(String, String)> = conn
        .prepare_cached(LATEST_UPDATE)?
        .query_row([&id], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    let (health, last_update_at) = match latest {
        Some((health, at)) => (
            Some(InitiativeHealth::parse(&health).ok_or_else(|| corrupt("health"))?),
            Some(time(&at)?),
        ),
        None => (None, None),
    };
    let rollup = rollup(conn, &id, now)?;
    let due = last_update_at.unwrap_or(initiative.created_at)
        + Duration::days(i64::from(initiative.update_cadence_days));
    let owes = initiative.status.expects_updates();
    Ok(InitiativeSummary {
        depth,
        health,
        last_update_at,
        update_due_at: owes.then_some(due),
        update_overdue: owes && now > due,
        rollup,
        initiative,
    })
}

/// `ListInitiatives`: the oldest [`INITIATIVE_LIST_LIMIT`] initiatives of the
/// project. The page is selected first (an index seek); only its rows are
/// enriched, so the work is bounded by the page and its subtrees (#5466).
///
/// # Errors
/// Persistence errors.
pub fn list(store: &Store, project: Uuid, now: DateTime<Utc>) -> Result<ListInitiativesResult> {
    let conn = &store.conn;
    let mut page = conn
        .prepare_cached(PAGE)?
        .query_map(
            params![project.to_string(), sql_limit(INITIATIVE_LIST_LIMIT + 1)],
            RawInitiative::read,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let truncated = page.len() > INITIATIVE_LIST_LIMIT;
    page.truncate(INITIATIVE_LIST_LIMIT);
    let initiatives = page
        .into_iter()
        .map(|raw| summary(conn, raw.decode()?, now))
        .collect::<Result<Vec<_>>>()?;
    Ok(ListInitiativesResult {
        initiatives,
        truncated,
    })
}

fn read_update(row: &Row<'_>) -> rusqlite::Result<[Option<String>; 7]> {
    Ok([
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
    ])
}

fn decode_update(raw: [Option<String>; 7]) -> Result<InitiativeUpdate> {
    let [id, initiative, health, body, kind, session, created] = raw;
    let text = |value: Option<String>| value.ok_or_else(|| corrupt("update"));
    let author = match (kind.as_deref(), session) {
        (Some("operator"), None) => InitiativeAuthor::Operator,
        (Some("session"), Some(session)) => InitiativeAuthor::Session {
            session_id: uuid(&session)?,
        },
        _ => return Err(corrupt("update author")),
    };
    Ok(InitiativeUpdate {
        id: uuid(&text(id)?)?,
        initiative_id: uuid(&text(initiative)?)?,
        health: InitiativeHealth::parse(&text(health)?).ok_or_else(|| corrupt("health"))?,
        body: text(body)?,
        author,
        created_at: time(&text(created)?)?,
    })
}

/// `GetInitiative`: the summary, children, direct Issues and newest updates.
///
/// # Errors
/// [`INITIATIVE_NOT_FOUND`].
pub fn get(
    store: &Store,
    params: &GetInitiativeParams,
    now: DateTime<Utc>,
) -> Result<InitiativeDetail> {
    params.validate().map_err(refuse)?;
    let conn = &store.conn;
    let initiative =
        load(conn, params.initiative_id)?.ok_or_else(|| refuse(INITIATIVE_NOT_FOUND))?;
    let id = initiative.id.to_string();
    let summary = summary(conn, initiative, now)?;
    let mut children = conn.prepare_cached(CHILDREN)?;
    let children = children
        .query_map([&id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .iter()
        .map(|child| uuid(child))
        .collect::<Result<Vec<_>>>()?;
    let mut issues = conn.prepare_cached(DIRECT_ISSUES)?;
    let mut issues = issues
        .query_map(
            params![
                id,
                i64::try_from(INITIATIVE_ISSUES_LIMIT + 1).unwrap_or(i64::MAX)
            ],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .map(|(number, title, status, linked)| {
            Ok(InitiativeIssueRef {
                display_number: u32::try_from(number).map_err(|_| corrupt("Issue number"))?,
                title,
                status: IssueStatus::parse(&status).map_err(|_| corrupt("Issue status"))?,
                linked_at: time(&linked)?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let issues_truncated = issues.len() > INITIATIVE_ISSUES_LIMIT;
    issues.truncate(INITIATIVE_ISSUES_LIMIT);
    let limit = params.updates_limit.unwrap_or(INITIATIVE_UPDATES_DEFAULT);
    let mut updates = conn.prepare(UPDATES_NEWEST)?;
    let updates = updates
        .query_map(params![id, limit], read_update)?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .map(decode_update)
        .collect::<Result<Vec<_>>>()?;
    Ok(InitiativeDetail {
        summary,
        children,
        issues,
        issues_truncated,
        updates,
    })
}

/// The project of Issue `#display_number`.
fn issue_project(conn: &rusqlite::Connection, display_number: u32) -> Result<(Uuid, Uuid)> {
    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT id,project_id FROM issues WHERE display_number=?1",
            [display_number],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let (issue, project) = row.ok_or_else(|| refuse(INITIATIVE_ISSUE_NOT_FOUND))?;
    Ok((uuid(&issue)?, uuid(&project)?))
}

/// `LinkInitiativeIssue`: place Issue `#display_number` under the initiative
/// (moving it from any other) or clear its initiative. `actor` is the session
/// recorded on the link rows (`None`: the operator).
///
/// # Errors
/// [`INITIATIVE_ISSUE_NOT_FOUND`], [`INITIATIVE_NOT_FOUND`] (also for an
/// initiative of another project).
pub fn link(
    store: &Store,
    params: &LinkInitiativeIssueParams,
    actor: Option<Uuid>,
) -> Result<LinkInitiativeIssueResult> {
    params.validate().map_err(refuse)?;
    let tx = immediate(store)?;
    let (issue, project) = issue_project(&tx, params.display_number)?;
    if let Some(initiative) = params.initiative_id {
        load_in(&tx, initiative, project)?;
    }
    let live: Option<(String, String)> = tx
        .query_row(
            "SELECT id,initiative_id FROM initiative_issues WHERE issue_id=?1 AND unlinked_at IS NULL",
            [issue.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let previous = live
        .as_ref()
        .map(|(_, initiative)| uuid(initiative))
        .transpose()?;
    let result = LinkInitiativeIssueResult {
        display_number: params.display_number,
        initiative_id: params.initiative_id,
        previous_initiative_id: previous,
        changed: previous != params.initiative_id,
    };
    if !result.changed {
        return Ok(result);
    }
    let now = now_text(Utc::now());
    let actor = actor.map(|session| session.to_string());
    if let Some((link, _)) = live {
        tx.execute(
            "UPDATE initiative_issues SET unlinked_at=?2,unlinked_by_session_id=?3 WHERE id=?1",
            params![link, now, actor],
        )?;
    }
    if let Some(initiative) = params.initiative_id {
        tx.execute(
            "INSERT INTO initiative_issues(id,project_id,initiative_id,issue_id,linked_by_session_id,linked_at)
             VALUES (?1,?2,?3,?4,?5,?6)",
            params![
                Uuid::new_v4().to_string(),
                project.to_string(),
                initiative.to_string(),
                issue.to_string(),
                actor,
                now
            ],
        )?;
    }
    tx.commit()?;
    Ok(result)
}

/// `PostInitiativeUpdate`: append one dated health update.
///
/// # Errors
/// [`INITIATIVE_NOT_FOUND`], [`INITIATIVE_IDEMPOTENCY_CONFLICT`].
pub fn post_update(
    store: &Store,
    params: &PostInitiativeUpdateParams,
    author: InitiativeAuthor,
) -> Result<PostInitiativeUpdateResult> {
    params.validate().map_err(refuse)?;
    let tx = immediate(store)?;
    let initiative =
        load(&tx, params.initiative_id)?.ok_or_else(|| refuse(INITIATIVE_NOT_FOUND))?;
    let id = initiative.id.to_string();
    if let Some(raw) = tx
        .query_row(
            UPDATE_BY_KEY,
            params![id, params.idempotency_key],
            read_update,
        )
        .optional()?
    {
        let existing = decode_update(raw)?;
        if existing.health != params.health
            || existing.body != params.body
            || existing.author != author
        {
            return Err(refuse(INITIATIVE_IDEMPOTENCY_CONFLICT));
        }
        return Ok(PostInitiativeUpdateResult {
            update: existing,
            deduplicated: true,
        });
    }
    let update_id = Uuid::new_v4().to_string();
    let (kind, session) = match author {
        InitiativeAuthor::Operator => ("operator", None),
        InitiativeAuthor::Session { session_id } => ("session", Some(session_id.to_string())),
    };
    tx.execute(
        "INSERT INTO initiative_updates(id,project_id,initiative_id,health,body,author_kind,
            author_session_id,idempotency_key,created_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![
            update_id,
            initiative.project_id.to_string(),
            id,
            params.health.as_str(),
            params.body,
            kind,
            session,
            params.idempotency_key,
            now_text(Utc::now()),
        ],
    )?;
    let raw = tx.query_row(
        "SELECT id,initiative_id,health,body,author_kind,author_session_id,created_at
         FROM initiative_updates WHERE id=?1",
        [&update_id],
        read_update,
    )?;
    tx.commit()?;
    Ok(PostInitiativeUpdateResult {
        update: decode_update(raw)?,
        deduplicated: false,
    })
}

/// `AgentListInitiatives` for `caller`.
///
/// # Errors
/// The Issue authority refusals, [`INITIATIVE_NOT_FOUND`].
pub fn agent_list(
    store: &Store,
    caller: Uuid,
    request: &AgentListInitiativesRequestV1,
    now: DateTime<Utc>,
) -> Result<AgentListInitiativesResultV1> {
    request.validate().map_err(refuse)?;
    let project = store.agent_initiative_project(caller, request.project_id, false)?;
    let Some(initiative) = request.initiative_id else {
        let list = list(store, project, now)?;
        return Ok(AgentListInitiativesResultV1 {
            initiatives: list.initiatives,
            truncated: list.truncated,
            detail: None,
        });
    };
    load_in(&store.conn, initiative, project)?;
    let detail = get(
        store,
        &GetInitiativeParams {
            initiative_id: initiative,
            updates_limit: request.updates_limit,
        },
        now,
    )?;
    Ok(AgentListInitiativesResultV1 {
        detail: Some(detail),
        ..AgentListInitiativesResultV1::default()
    })
}

/// `AgentPostInitiativeUpdate` for `caller`, authorized in the initiative's project.
///
/// # Errors
/// [`INITIATIVE_NOT_FOUND`], the Issue authority refusals, then [`post_update`]'s.
pub fn agent_post_update(
    store: &Store,
    caller: Uuid,
    params: &PostInitiativeUpdateParams,
) -> Result<PostInitiativeUpdateResult> {
    params.validate().map_err(refuse)?;
    let initiative =
        load(&store.conn, params.initiative_id)?.ok_or_else(|| refuse(INITIATIVE_NOT_FOUND))?;
    store.agent_initiative_project(caller, Some(initiative.project_id), true)?;
    post_update(
        store,
        params,
        InitiativeAuthor::Session { session_id: caller },
    )
}

/// `AgentLinkInitiativeIssue` for `caller`, authorized in the Issue's project.
///
/// # Errors
/// [`INITIATIVE_ISSUE_NOT_FOUND`], the Issue authority refusals, then [`link`]'s.
pub fn agent_link(
    store: &Store,
    caller: Uuid,
    params: &LinkInitiativeIssueParams,
) -> Result<LinkInitiativeIssueResult> {
    params.validate().map_err(refuse)?;
    let (_, project) = issue_project(&store.conn, params.display_number)?;
    store.agent_initiative_project(caller, Some(project), true)?;
    link(store, params, Some(caller))
}

fn creator(store: &Store, initiative: Uuid) -> Result<Option<Uuid>> {
    Ok(store
        .initiative_provenance(initiative)?
        .map(|provenance| provenance.session_id))
}

fn agent_create(
    store: &Store,
    caller: Uuid,
    request: &AgentCreateInitiativeRequestV1,
) -> Result<AgentCreateInitiativeResultV1> {
    request.validate().map_err(refuse)?;
    let project = store.agent_initiative_creator_project(caller, request.project_id)?;
    let created = create_as(store, &request.clone().into_params(project), Some(caller))?;
    let created_by_session_id = creator(store, created.initiative.id)?;
    Ok(AgentCreateInitiativeResultV1 {
        initiative: created.initiative,
        deduplicated: created.deduplicated,
        created_by_session_id,
    })
}

fn checked<T: serde::de::DeserializeOwned>(value: &Value) -> Result<T> {
    decode(value).map_err(refuse)
}

/// The one entry rsid dispatches, with the token-resolved caller (or its
/// resolution error): an `Agent*` verb for a token `caller`, or an
/// operator method for an unattributed call. Anything else is refused.
///
/// # Errors
/// `initiative_method_not_permitted`, or the refusals of each operation.
pub async fn handle(
    store: &Arc<rsid_core::store_lock::Mutex<Store>>,
    caller: Result<Option<Uuid>>,
    request: &RpcRequest,
) -> Result<Value> {
    let caller = caller?;
    let store = store.lock().await;
    let params = &request.params;
    let now = Utc::now();
    let value = match (request.method.as_str(), caller) {
        ("AgentCreateInitiative", Some(caller)) => {
            serde_json::to_value(agent_create(&store, caller, &checked(params)?)?)
        }
        ("AgentListInitiatives", Some(caller)) => {
            serde_json::to_value(agent_list(&store, caller, &checked(params)?, now)?)
        }
        ("AgentPostInitiativeUpdate", Some(caller)) => {
            serde_json::to_value(agent_post_update(&store, caller, &checked(params)?)?)
        }
        ("AgentLinkInitiativeIssue", Some(caller)) => {
            serde_json::to_value(agent_link(&store, caller, &checked(params)?)?)
        }
        ("CreateInitiative", None) => serde_json::to_value(create(&store, &checked(params)?)?),
        ("UpdateInitiative", None) => serde_json::to_value(update(&store, &checked(params)?)?),
        ("GetInitiative", None) => serde_json::to_value(get(&store, &checked(params)?, now)?),
        ("ListInitiatives", None) => {
            let params: ListInitiativesParams = checked(params)?;
            serde_json::to_value(list(&store, params.project_id, now)?)
        }
        ("LinkInitiativeIssue", None) => {
            serde_json::to_value(link(&store, &checked(params)?, None)?)
        }
        ("PostInitiativeUpdate", None) => serde_json::to_value(post_update(
            &store,
            &checked(params)?,
            InitiativeAuthor::Operator,
        )?),
        _ => {
            return Err(DaemonError::PolicyDenied(
                "initiative_method_not_permitted".into(),
            ));
        }
    };
    Ok(value?)
}

#[cfg(test)]
#[path = "initiatives_tests.rs"]
mod tests;
