use super::Store;
use crate::error::{DaemonError, Result};
use chrono::{SecondsFormat, Utc};
use rsid_store::store::{
    daemon_settings::upsert_daemon_setting_on,
    sandbox_custody::TerminalCustodyReclaimCandidate,
    target_reclaim_sweep::{validate_limit, with_sweep_busy_timeout},
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::path::Path;
use uuid::Uuid;

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TerminalReclaimSweepKey {
    pub updated_at: String,
    pub session_id: Uuid,
}

impl From<&TerminalCustodyReclaimCandidate> for TerminalReclaimSweepKey {
    fn from(candidate: &TerminalCustodyReclaimCandidate) -> Self {
        Self {
            updated_at: candidate.updated_at.clone(),
            session_id: candidate.session_id,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalReclaimSweepEvidence {
    pub cycle_before: u64,
    pub cycle_after: u64,
    pub cursor_before: Option<TerminalReclaimSweepKey>,
    pub cursor_after: Option<TerminalReclaimSweepKey>,
    pub upper_bound: Option<TerminalReclaimSweepKey>,
    pub page_key_digest: String,
    pub inspected_terminal_rows: u32,
    pub custody_lookups: u32,
    pub reserved: bool,
    pub wrapped: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalReclaimSweepPage {
    pub candidates: Vec<TerminalCustodyReclaimCandidate>,
    /// Rows the page inspected but withheld because a live consumer (an
    /// enabled wake, a restart intent, a manager seat, a running job) still
    /// needs the owner's `target/` (#1564). They spent page budget like any
    /// other row, so the report names them instead of dropping them silently.
    pub fenced: Vec<TerminalFencedCandidate>,
    /// Rows whose `target/` is already gone, passed over without spending page
    /// budget (#1607). Zero unless the page was selected with
    /// `skip_absent_targets`; counted as `TargetAbsent` in the report.
    pub absent_skipped: u32,
    pub has_more: bool,
    pub evidence: TerminalReclaimSweepEvidence,
}

/// A candidate withheld by [`TerminalReclaimSweepPage::fenced`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalFencedCandidate {
    pub candidate: TerminalCustodyReclaimCandidate,
    pub consumer: &'static str,
}

#[derive(Clone, Debug, Default)]
struct SweepState {
    cycle: u64,
    after: Option<TerminalReclaimSweepKey>,
    upper: Option<TerminalReclaimSweepKey>,
}

/// A maintenance lane's private walk; restarting the daemon restarts this
/// cursor, without consuming any position in the durable ordinary sweep.
#[derive(Default)]
pub struct TerminalReclaimSweepCursor(SweepState);

// One internal runtime record, independent of the fair walk. Reserving recent
// keys advances it even when the filesystem later refuses them (TargetAbsent,
// for example). A new fair cycle retries the newest rows, including rebuilt
// targets; no per-custody history or unbounded refusal set is needed.
const RECENT_SWEEP_STATE_KEY: &str = "target_reclaim_recent_cursor";

#[derive(serde::Serialize, serde::Deserialize)]
struct RecentSweepState {
    cycle: u64,
    after: TerminalReclaimSweepKey,
    /// The newest eligible terminal row the descent had seen when it last
    /// started from the top. A row newer than this finished after the descent
    /// began and sits above `after`, so the descent restarts from the top
    /// instead of leaving it unseen until the next fair cycle.
    #[serde(default)]
    head: Option<TerminalReclaimSweepKey>,
}

/// SQL ordering of sweep keys: `updated_at` text, then the lowercase id.
fn sweep_key_newer(candidate: &TerminalReclaimSweepKey, than: &TerminalReclaimSweepKey) -> bool {
    (
        candidate.updated_at.as_str(),
        candidate.session_id.to_string(),
    ) > (than.updated_at.as_str(), than.session_id.to_string())
}

#[rsid_store_ext::store_ext(TerminalReclaimPageStore)]
impl Store {
    /// Advance a private present-target walk for the finished-worker lane.
    /// Selection retains the usual custody/consumer fences but writes neither
    /// the singleton sweep nor its recent-lane state (#4091).
    pub fn finished_worker_reclaim_page(
        &self,
        limit: u32,
        cursor: &mut TerminalReclaimSweepCursor,
    ) -> Result<TerminalReclaimSweepPage> {
        validate_limit(limit)?;
        let selected = with_sweep_busy_timeout(&self.conn, || {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
            let selected = select_page(&tx, self, &cursor.0, limit, true, false, true)?;
            tx.commit()?;
            Ok(selected)
        })?;
        cursor.0 = SweepState {
            cycle: selected.persisted_cycle,
            after: selected.persisted_after,
            upper: selected.persisted_upper,
        };
        Ok(selected.page)
    }

    /// Atomically reserves one bounded page before any filesystem effect.
    /// Every inspected terminal key consumes its finite-sweep position even if
    /// custody filtering omits it. A crash can lose only this bounded raw page
    /// until the next cycle.
    pub fn reserve_terminal_reclaim_page(&self, limit: u32) -> Result<TerminalReclaimSweepPage> {
        self.reserve_terminal_reclaim_page_with(limit, false)
    }

    /// Like [`Self::reserve_terminal_reclaim_page`]. With `recent_first` (a
    /// pressure pass), the newest terminal rows with unreclaimed custody are
    /// placed ahead of the walk's candidates, including rows inside the
    /// frozen cycle window. The walk cursor, cycle and upper bound are
    /// unaffected. Reserved recent keys yield their pressure slots until the
    /// next fair cycle, regardless of reclaim outcome. Live consumers are
    /// excluded from both lanes.
    pub fn reserve_terminal_reclaim_page_with(
        &self,
        limit: u32,
        recent_first: bool,
    ) -> Result<TerminalReclaimSweepPage> {
        self.reserve_terminal_reclaim_page_filtered(limit, recent_first, false)
    }

    /// Like [`Self::reserve_terminal_reclaim_page_with`]. With
    /// `skip_absent_targets` (a pressure pass, #1607) a row whose
    /// `<sandbox_root>/target` no longer exists is walked past without spending
    /// any of the `limit` budget: a finished sandbox whose target was already
    /// reclaimed has nothing to free, and ~1,500 of them ahead of the real
    /// targets used every pass's budget. Present targets keep their order
    /// (newest first in the recent lane, then the fair walk). Absent rows still
    /// advance both cursors and are counted in `absent_skipped`.
    pub fn reserve_terminal_reclaim_page_filtered(
        &self,
        limit: u32,
        recent_first: bool,
        skip_absent_targets: bool,
    ) -> Result<TerminalReclaimSweepPage> {
        validate_limit(limit)?;
        with_sweep_busy_timeout(&self.conn, || {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            let state = load_state(&tx)?;
            let selected = select_page(
                &tx,
                self,
                &state,
                limit,
                true,
                recent_first,
                skip_absent_targets,
            )?;
            persist_selection(&tx, &selected)?;
            tx.commit()?;
            Ok(selected.page)
        })
    }

    /// Computes the exact next page under one read transaction and performs no
    /// cursor write. Repeated previews therefore return identical evidence
    /// until terminal source rows or durable sweep state change.
    pub fn preview_terminal_reclaim_page(&self, limit: u32) -> Result<TerminalReclaimSweepPage> {
        self.preview_terminal_reclaim_page_with(limit, false)
    }

    pub fn preview_terminal_reclaim_page_with(
        &self,
        limit: u32,
        recent_first: bool,
    ) -> Result<TerminalReclaimSweepPage> {
        self.preview_terminal_reclaim_page_filtered(limit, recent_first, false)
    }

    pub fn preview_terminal_reclaim_page_filtered(
        &self,
        limit: u32,
        recent_first: bool,
        skip_absent_targets: bool,
    ) -> Result<TerminalReclaimSweepPage> {
        validate_limit(limit)?;
        with_sweep_busy_timeout(&self.conn, || {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
            let state = load_state(&tx)?;
            let page = select_page(
                &tx,
                self,
                &state,
                limit,
                false,
                recent_first,
                skip_absent_targets,
            )?
            .page;
            tx.commit()?;
            Ok(page)
        })
    }
}

fn load_state(connection: &Connection) -> Result<SweepState> {
    connection
        .query_row(
            "SELECT cycle,after_updated_at,after_session_id,upper_updated_at,upper_session_id
             FROM sandbox_reclaim_sweeps WHERE sweep_id=1 AND schema_version=1",
            [],
            |row| {
                let cycle = row.get::<_, i64>(0)?;
                let after = parse_key(row.get(1)?, row.get(2)?, 1)?;
                let upper = parse_key(row.get(3)?, row.get(4)?, 3)?;
                Ok((cycle, after, upper))
            },
        )
        .optional()?
        .ok_or_else(|| DaemonError::Store("V119 target reclaim sweep row is missing".into()))
        .and_then(|(cycle, after, upper)| {
            let cycle = u64::try_from(cycle)
                .map_err(|_| DaemonError::Store("V119 target reclaim cycle is negative".into()))?;
            Ok(SweepState {
                cycle,
                after,
                upper,
            })
        })
}

fn parse_key(
    updated_at: Option<String>,
    session_id: Option<String>,
    column: usize,
) -> rusqlite::Result<Option<TerminalReclaimSweepKey>> {
    match (updated_at, session_id) {
        (None, None) => Ok(None),
        (Some(updated_at), Some(session_id)) => Ok(Some(TerminalReclaimSweepKey {
            updated_at,
            session_id: Uuid::parse_str(&session_id).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    column,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?,
        })),
        _ => Err(rusqlite::Error::InvalidQuery),
    }
}

struct SelectedPage {
    page: TerminalReclaimSweepPage,
    persisted_cycle: u64,
    persisted_after: Option<TerminalReclaimSweepKey>,
    persisted_upper: Option<TerminalReclaimSweepKey>,
    recent_state: Option<RecentSweepState>,
}

fn select_page(
    connection: &Connection,
    store: &Store,
    state: &SweepState,
    limit: u32,
    reserved: bool,
    recent_first: bool,
    skip_absent: bool,
) -> Result<SelectedPage> {
    let (cycle_after, upper) = match &state.upper {
        Some(upper) => (state.cycle, Some(upper.clone())),
        None => (
            state
                .cycle
                .checked_add(1)
                .ok_or_else(|| DaemonError::Store("target reclaim cycle overflow".into()))?,
            select_upper_bound(connection)?,
        ),
    };

    // Pressure pass: the newest terminal rows that still own an unreclaimed
    // live custody go ahead of the fair walk, wherever the walk cursor is.
    // They spend part of the page budget, so a pass never inspects more than
    // `limit` rows, and they never move the fair cursor, cycle or upper bound.
    // Their own durable descending cursor prevents refused keys from spending
    // the same slots on every pass. It resets with the next fair cycle.
    let mut absent_sessions = std::collections::HashSet::new();
    // Rows the scans walked past for a live consumer (#3364): reported, but
    // they spent none of the candidate budget.
    let mut fenced_keys: Vec<TerminalReclaimSweepKey> = Vec::new();
    let mut recent_head = None;
    let (recent_keys, recent_last, recent_scanned) = if recent_first {
        let recent_state = store
            .get_daemon_setting(RECENT_SWEEP_STATE_KEY)?
            .map(|raw| serde_json::from_str::<RecentSweepState>(&raw))
            .transpose()
            .map_err(|error| DaemonError::Store(error.to_string()))?
            .filter(|recent| recent.cycle == cycle_after);
        // A worker that finished after the descent passed its position is
        // newer than every key the cursor will ever reach. Restart from the
        // top when the newest eligible row is newer than the recorded head, so
        // pressure reclaim sees a fresh finisher on its next pass (#1737).
        let newest_sql = if skip_absent {
            SELECT_RECENT_PRESENT_KEYS_SQL
        } else {
            SELECT_RECENT_TERMINAL_KEYS_SQL
        };
        let newest = select_recent_keys_with(connection, newest_sql, None, 1)?
            .into_iter()
            .next();
        let arrivals = match (&newest, recent_state.as_ref().and_then(|r| r.head.as_ref())) {
            (Some(newest), Some(head)) => sweep_key_newer(newest, head),
            (Some(_), None) => true,
            (None, _) => false,
        };
        recent_head = newest;
        let after = recent_state
            .as_ref()
            .filter(|_| !arrivals)
            .map(|recent| &recent.after);
        let want = (limit / 2).min(RECENT_FIRST_LIMIT);
        if skip_absent {
            let scan = select_recent_present_keys(connection, Some(store), after, want)?;
            absent_sessions.extend(scan.absent.iter().copied());
            fenced_keys.extend(scan.fenced);
            (scan.accepted, scan.last_scanned, scan.scanned)
        } else {
            let keys = select_recent_terminal_keys(connection, after, want)?;
            let last = keys.last().cloned();
            let scanned = keys.len() as u32;
            (keys, last, scanned)
        }
    } else {
        (Vec::new(), None, 0)
    };
    let walk_limit = limit - recent_keys.len() as u32;
    let (terminal_keys, walk_last, walk_scanned) = match &upper {
        Some(upper) if skip_absent => {
            let scan = select_present_terminal_keys(
                connection,
                Some(store),
                state.after.as_ref(),
                upper,
                walk_limit,
            )?;
            absent_sessions.extend(scan.absent.iter().copied());
            fenced_keys.extend(scan.fenced);
            (scan.accepted, scan.last_scanned, scan.scanned)
        }
        // Rows with no live verified custody can never become candidates, so
        // they must not spend the page budget: a long run of them (old sessions
        // whose custody was tombstoned) would otherwise leave every pass with
        // zero candidates while the cursor crawls `limit` rows at a time
        // (#1933). Rows that do have custody keep their budget, including
        // those whose target is absent.
        Some(upper) => {
            let scan = select_custody_terminal_keys(
                connection,
                Some(store),
                state.after.as_ref(),
                upper,
                walk_limit,
            )?;
            fenced_keys.extend(scan.fenced);
            (scan.accepted, scan.last_scanned, scan.scanned)
        }
        None => (Vec::new(), None, 0),
    };
    let mut seen = std::collections::HashSet::new();
    let selected = recent_keys
        .iter()
        .chain(terminal_keys.iter())
        .chain(fenced_keys.iter())
        .filter(|key| seen.insert(key.session_id))
        .map(|key| select_candidate_for_key(connection, key))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .map(|mut candidate| {
            candidate.final_handoff = store.latest_turn_pipeline_handoff(candidate.session_id)?;
            candidate.finished_worker = store
                .finished_worker_target_reclaimable(candidate.custody_id, candidate.generation)?;
            Ok(candidate)
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .map(|candidate| {
            // Use the same store snapshot and consumer fence as preparation.
            // Every raw key still consumes its fair-walk position, so a wake
            // or detached job cannot stall the cursor. Preparation checks
            // again if a consumer arrives after this page was reserved.
            store
                .target_reclaim_live_consumer(candidate.custody_id, candidate.generation)
                .map(|consumer| (candidate, consumer))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut candidates = Vec::with_capacity(selected.len());
    let mut fenced = Vec::new();
    for (candidate, consumer) in selected {
        match consumer {
            None => candidates.push(candidate),
            Some(consumer) => fenced.push(TerminalFencedCandidate {
                candidate,
                consumer,
            }),
        }
    }
    let has_more = walk_last
        .as_ref()
        .is_some_and(|last| key_less(last, upper.as_ref().unwrap()));
    let cursor_after = walk_last.clone().or_else(|| state.after.clone());
    let completing_active_cycle = state.upper.is_some() && walk_scanned == 0;
    let persisted_after = if completing_active_cycle {
        None
    } else {
        cursor_after.clone()
    };
    let persisted_upper = if completing_active_cycle {
        None
    } else {
        upper.clone()
    };
    let wrapped = completing_active_cycle || (state.upper.is_none() && upper.is_none());

    Ok(SelectedPage {
        page: TerminalReclaimSweepPage {
            evidence: TerminalReclaimSweepEvidence {
                cycle_before: state.cycle,
                cycle_after: if reserved { cycle_after } else { state.cycle },
                cursor_before: state.after.clone(),
                cursor_after: if reserved {
                    persisted_after.clone()
                } else {
                    state.after.clone()
                },
                upper_bound: upper,
                page_key_digest: page_key_digest(
                    &terminal_keys
                        .iter()
                        .chain(recent_keys.iter())
                        .chain(fenced_keys.iter())
                        .cloned()
                        .collect::<Vec<_>>(),
                ),
                inspected_terminal_rows: walk_scanned + recent_scanned,
                custody_lookups: walk_scanned + recent_scanned,
                reserved,
                wrapped: reserved && wrapped,
            },
            candidates,
            fenced,
            absent_skipped: absent_sessions.len() as u32,
            has_more,
        },
        persisted_cycle: cycle_after,
        persisted_after,
        persisted_upper,
        recent_state: recent_last.map(|after| RecentSweepState {
            cycle: cycle_after,
            after,
            head: recent_head,
        }),
    })
}

const SELECT_UPPER_BOUND_SQL: &str = "SELECT updated_at,id FROM sessions
     WHERE status IN ('Completed','Failed','Interrupted','Archived','Deleted')
     ORDER BY updated_at DESC,id DESC LIMIT 1";

fn select_upper_bound(connection: &Connection) -> Result<Option<TerminalReclaimSweepKey>> {
    connection
        .query_row(SELECT_UPPER_BOUND_SQL, [], |row| {
            parse_key(Some(row.get(0)?), Some(row.get(1)?), 1).map(Option::unwrap)
        })
        .optional()
        .map_err(Into::into)
}

// #7861: CROSS JOIN drives from live custody roots, so work scales with sandboxes, not history.
const SELECT_TERMINAL_KEYS_FROM_START_SQL: &str = "SELECT s.updated_at,s.id
     FROM sandbox_custody_roots r CROSS JOIN sessions s
     WHERE r.state='live'
       AND s.id=r.owner_session_id AND s.sandbox_custody_id=r.custody_id
       AND s.status IN ('Completed','Failed','Interrupted','Archived','Deleted')
       AND (s.updated_at,s.id)<=(?1,?2)
     ORDER BY s.updated_at ASC,s.id ASC LIMIT ?3";

const SELECT_TERMINAL_KEYS_AFTER_SQL: &str = "SELECT s.updated_at,s.id
     FROM sandbox_custody_roots r CROSS JOIN sessions s
     WHERE r.state='live'
       AND s.id=r.owner_session_id AND s.sandbox_custody_id=r.custody_id
       AND s.status IN ('Completed','Failed','Interrupted','Archived','Deleted')
       AND (s.updated_at,s.id)>(?1,?2)
       AND (s.updated_at,s.id)<=(?3,?4)
     ORDER BY s.updated_at ASC,s.id ASC LIMIT ?5";

fn select_live_custody_terminal_keys(
    connection: &Connection,
    after: Option<&TerminalReclaimSweepKey>,
    upper: &TerminalReclaimSweepKey,
    limit: u32,
) -> Result<Vec<TerminalReclaimSweepKey>> {
    let map = |row: &rusqlite::Row<'_>| {
        parse_key(Some(row.get(0)?), Some(row.get(1)?), 1).map(Option::unwrap)
    };
    let mut statement;
    let rows = match after {
        Some(after) => {
            statement = connection.prepare(SELECT_TERMINAL_KEYS_AFTER_SQL)?;
            statement.query_map(
                params![
                    after.updated_at,
                    after.session_id.to_string(),
                    upper.updated_at,
                    upper.session_id.to_string(),
                    i64::from(limit)
                ],
                map,
            )?
        }
        None => {
            statement = connection.prepare(SELECT_TERMINAL_KEYS_FROM_START_SQL)?;
            statement.query_map(
                params![
                    upper.updated_at,
                    upper.session_id.to_string(),
                    i64::from(limit)
                ],
                map,
            )?
        }
    };
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

/// Newest-first rows a pressure pass examines ahead of the fair walk.
const RECENT_FIRST_LIMIT: u32 = 256;

/// Terminal sessions whose live, verified custody has no recorded target
/// reclaim yet, newest first. A finished worker's `target/` is the capacity
/// that matters under pressure, and the walk (oldest first) reaches it last.
/// Recorded reclaims drop out through the events table. The descending cursor
/// rotates past reserved rows without events, too; the fair walk still visits
/// them and the next cycle retries them in the recent lane.
const SELECT_RECENT_TERMINAL_KEYS_SQL: &str =
    "SELECT s.updated_at,s.id,r.sandbox_root FROM sessions s
     JOIN sandbox_custody_roots r
       ON r.owner_session_id=s.id AND s.sandbox_custody_id=r.custody_id
     WHERE s.status IN ('Completed','Failed','Interrupted','Archived','Deleted')
       AND r.state='live' AND r.validation_state='verified'
       AND r.validated_generation=r.generation
       AND r.reserved_effects=0 AND r.active_effects=0
       AND NOT EXISTS(SELECT 1 FROM sandbox_target_reclaim_intent_events e
                      WHERE e.custody_id=r.custody_id AND e.generation=r.generation)
       AND (?2 IS NULL OR (s.updated_at,s.id)<(?2,?3))
     ORDER BY s.updated_at DESC,s.id DESC LIMIT ?1";

/// The pressure pass's recent lane (#2682). Unlike
/// [`SELECT_RECENT_TERMINAL_KEYS_SQL`] it keeps rows that already have a recorded
/// reclaim: a worker that was reclaimed, resumed in the same custody generation
/// and rebuilt `target/` (one reclaim event per old directory inode; the intent
/// identity includes the inode, so a regrown directory is reclaimable again)
/// would otherwise never be seen again by this lane, and the oldest-first walk
/// reached it a whole cycle later. The caller filters by the target being on
/// disk, so a reclaimed row whose `target/` is gone costs one stat, not a slot.
const SELECT_RECENT_PRESENT_KEYS_SQL: &str =
    "SELECT s.updated_at,s.id,r.sandbox_root FROM sessions s
     JOIN sandbox_custody_roots r
       ON r.owner_session_id=s.id AND s.sandbox_custody_id=r.custody_id
     WHERE s.status IN ('Completed','Failed','Interrupted','Archived','Deleted')
       AND r.state='live' AND r.validation_state='verified'
       AND r.validated_generation=r.generation
       AND r.reserved_effects=0 AND r.active_effects=0
       AND (?2 IS NULL OR (s.updated_at,s.id)<(?2,?3))
     ORDER BY s.updated_at DESC,s.id DESC LIMIT ?1";

fn select_recent_terminal_keys(
    connection: &Connection,
    after: Option<&TerminalReclaimSweepKey>,
    limit: u32,
) -> Result<Vec<TerminalReclaimSweepKey>> {
    select_recent_keys_with(connection, SELECT_RECENT_TERMINAL_KEYS_SQL, after, limit)
}

fn select_recent_keys_with(
    connection: &Connection,
    sql: &'static str,
    after: Option<&TerminalReclaimSweepKey>,
    limit: u32,
) -> Result<Vec<TerminalReclaimSweepKey>> {
    connection
        .prepare(sql)?
        .query_map(
            params![
                i64::from(limit),
                after.map(|key| key.updated_at.as_str()),
                after.map(|key| key.session_id.to_string()),
            ],
            |row| parse_key(Some(row.get(0)?), Some(row.get(1)?), 1).map(Option::unwrap),
        )?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

/// Rows examined per statement and per lane while skipping absent targets.
const ABSENT_SCAN_CHUNK: u32 = 256;
const ABSENT_SCAN_CAP: u32 = 4096;

struct PresentScan {
    accepted: Vec<TerminalReclaimSweepKey>,
    /// The last row examined, accepted or not: the cursor moves past it.
    last_scanned: Option<TerminalReclaimSweepKey>,
    scanned: u32,
    /// Sessions whose target was absent; a row both lanes see counts once.
    absent: Vec<Uuid>,
    /// Rows with a live consumer fence (#3364). They were walked past, so the
    /// cursor moves beyond them, but they spent none of the page's candidate
    /// budget: a pass under pressure reaches the reclaimable rows behind a
    /// run of fenced ones. They are still reported, never dropped.
    fenced: Vec<TerminalReclaimSweepKey>,
}

/// Most fenced rows one lane walks past in a page. The scan stops there, so
/// the report stays bounded and a fence-heavy store cannot make one page
/// unbounded work.
const FENCED_SCAN_CAP: usize = 128;

/// Whether `key`'s custody row is held by a live consumer right now.
fn key_is_fenced(
    connection: &Connection,
    fence: Option<&Store>,
    key: &TerminalReclaimSweepKey,
) -> Result<bool> {
    let Some(store) = fence else {
        return Ok(false);
    };
    let Some(candidate) = select_candidate_for_key(connection, key)? else {
        return Ok(false);
    };
    Ok(store
        .target_reclaim_live_consumer(candidate.custody_id, candidate.generation)?
        .is_some())
}

/// `<sandbox_root>/target` for the live custody row owned by `key`'s session;
/// `None` when the row has no such custody (it was never a candidate).
fn sandbox_root_of(connection: &Connection, key: &TerminalReclaimSweepKey) -> Option<String> {
    connection
        .query_row(
            "SELECT r.sandbox_root FROM sessions s
             JOIN sandbox_custody_roots r
               ON r.owner_session_id=s.id AND s.sandbox_custody_id=r.custody_id
             WHERE s.id=?1 AND s.updated_at=?2 AND r.state='live'",
            params![key.session_id.to_string(), key.updated_at],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten()
}

fn target_present(sandbox_root: &str) -> bool {
    let root = Path::new(sandbox_root);
    std::fs::symlink_metadata(root.join("target")).is_ok()
        || rsid_core::build_volume::worker_target_has_output(root)
}

/// Oldest-first walk keys, skipping rows whose target is gone, until `want`
/// present rows were found or [`ABSENT_SCAN_CAP`] rows were examined.
fn select_present_terminal_keys(
    connection: &Connection,
    fence: Option<&Store>,
    after: Option<&TerminalReclaimSweepKey>,
    upper: &TerminalReclaimSweepKey,
    want: u32,
) -> Result<PresentScan> {
    let mut scan = PresentScan {
        accepted: Vec::new(),
        last_scanned: None,
        scanned: 0,
        absent: Vec::new(),
        fenced: Vec::new(),
    };
    let mut cursor = after.cloned();
    'chunks: while scan.scanned < ABSENT_SCAN_CAP && (scan.accepted.len() as u32) < want {
        let chunk = select_live_custody_terminal_keys(
            connection,
            cursor.as_ref(),
            upper,
            ABSENT_SCAN_CHUNK,
        )?;
        if chunk.is_empty() {
            scan.last_scanned = Some(upper.clone());
            break;
        }
        for key in chunk {
            scan.scanned += 1;
            scan.last_scanned = Some(key.clone());
            cursor = Some(key.clone());
            match sandbox_root_of(connection, &key) {
                Some(root) if target_present(&root) => {
                    if key_is_fenced(connection, fence, &key)? {
                        scan.fenced.push(key);
                    } else {
                        scan.accepted.push(key);
                    }
                }
                Some(_) => scan.absent.push(key.session_id),
                None => {}
            }
            if scan.accepted.len() as u32 >= want || scan.fenced.len() >= FENCED_SCAN_CAP {
                break 'chunks;
            }
        }
    }
    Ok(scan)
}

/// Oldest-first walk keys that own a candidate custody row, until `want`
/// were found or [`ABSENT_SCAN_CAP`] rows were examined. Rows without one are
/// walked past for free; the cursor moves past every row examined.
fn select_custody_terminal_keys(
    connection: &Connection,
    fence: Option<&Store>,
    after: Option<&TerminalReclaimSweepKey>,
    upper: &TerminalReclaimSweepKey,
    want: u32,
) -> Result<PresentScan> {
    let mut scan = PresentScan {
        accepted: Vec::new(),
        last_scanned: None,
        scanned: 0,
        absent: Vec::new(),
        fenced: Vec::new(),
    };
    let mut cursor = after.cloned();
    'chunks: while scan.scanned < ABSENT_SCAN_CAP && (scan.accepted.len() as u32) < want {
        let chunk = select_live_custody_terminal_keys(
            connection,
            cursor.as_ref(),
            upper,
            ABSENT_SCAN_CHUNK,
        )?;
        if chunk.is_empty() {
            scan.last_scanned = Some(upper.clone());
            break;
        }
        for key in chunk {
            scan.scanned += 1;
            scan.last_scanned = Some(key.clone());
            cursor = Some(key.clone());
            if select_candidate_for_key(connection, &key)?.is_some() {
                if key_is_fenced(connection, fence, &key)? {
                    scan.fenced.push(key);
                } else {
                    scan.accepted.push(key);
                }
            }
            if scan.accepted.len() as u32 >= want || scan.fenced.len() >= FENCED_SCAN_CAP {
                break 'chunks;
            }
        }
    }
    Ok(scan)
}

/// Newest-first recent lane, skipping rows whose target is gone.
fn select_recent_present_keys(
    connection: &Connection,
    fence: Option<&Store>,
    after: Option<&TerminalReclaimSweepKey>,
    want: u32,
) -> Result<PresentScan> {
    let mut scan = PresentScan {
        accepted: Vec::new(),
        last_scanned: None,
        scanned: 0,
        absent: Vec::new(),
        fenced: Vec::new(),
    };
    let mut cursor = after.cloned();
    'chunks: while scan.scanned < ABSENT_SCAN_CAP && (scan.accepted.len() as u32) < want {
        let chunk = connection
            .prepare(SELECT_RECENT_PRESENT_KEYS_SQL)?
            .query_map(
                params![
                    i64::from(ABSENT_SCAN_CHUNK),
                    cursor.as_ref().map(|key| key.updated_at.as_str()),
                    cursor.as_ref().map(|key| key.session_id.to_string()),
                ],
                |row| {
                    let key =
                        parse_key(Some(row.get(0)?), Some(row.get(1)?), 1).map(Option::unwrap)?;
                    Ok((key, row.get::<_, String>(2)?))
                },
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if chunk.is_empty() {
            break;
        }
        for (key, root) in chunk {
            scan.scanned += 1;
            scan.last_scanned = Some(key.clone());
            cursor = Some(key.clone());
            if !target_present(&root) {
                scan.absent.push(key.session_id);
            } else if key_is_fenced(connection, fence, &key)? {
                scan.fenced.push(key);
            } else {
                scan.accepted.push(key);
            }
            if scan.accepted.len() as u32 >= want || scan.fenced.len() >= FENCED_SCAN_CAP {
                break 'chunks;
            }
        }
    }
    Ok(scan)
}

const SELECT_CANDIDATE_FOR_KEY_SQL: &str = "SELECT r.custody_id,r.generation,s.id,s.updated_at,
        COALESCE((SELECT q.state='published' FROM rolling_queue_entries q
                  WHERE q.source_session_id=s.id
                  ORDER BY q.sequence DESC LIMIT 1),0)
     FROM sessions s
     JOIN sandbox_custody_roots r
       ON r.owner_session_id=s.id AND s.sandbox_custody_id=r.custody_id
     WHERE s.id=?1 AND s.updated_at=?2
       AND r.state='live' AND r.validation_state='verified'
       AND r.validated_generation=r.generation
       AND r.reserved_effects=0 AND r.active_effects=0";

fn select_candidate_for_key(
    connection: &Connection,
    key: &TerminalReclaimSweepKey,
) -> Result<Option<TerminalCustodyReclaimCandidate>> {
    connection
        .query_row(
            SELECT_CANDIDATE_FOR_KEY_SQL,
            params![key.session_id.to_string(), key.updated_at],
            |row| {
                let custody_id = row.get::<_, String>(0)?;
                let session_id = row.get::<_, String>(2)?;
                Ok(TerminalCustodyReclaimCandidate {
                    custody_id: Uuid::parse_str(&custody_id).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })?,
                    generation: u64::try_from(row.get::<_, i64>(1)?).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            1,
                            rusqlite::types::Type::Integer,
                            Box::new(error),
                        )
                    })?,
                    session_id: Uuid::parse_str(&session_id).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            2,
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })?,
                    updated_at: row.get(3)?,
                    rolling_queue_settled: row.get(4)?,
                    final_handoff: false,
                    finished_worker: false,
                })
            },
        )
        .optional()
        .map_err(Into::into)
}

fn key_less(left: &TerminalReclaimSweepKey, right: &TerminalReclaimSweepKey) -> bool {
    (left.updated_at.as_str(), left.session_id) < (right.updated_at.as_str(), right.session_id)
}

fn persist_selection(tx: &Transaction<'_>, selected: &SelectedPage) -> Result<()> {
    let changed = tx.execute(
        "UPDATE sandbox_reclaim_sweeps
         SET cycle=?1,after_updated_at=?2,after_session_id=?3,
             upper_updated_at=?4,upper_session_id=?5,
             updated_at=CASE WHEN updated_at>?6 THEN updated_at ELSE ?6 END
         WHERE sweep_id=1 AND schema_version=1",
        params![
            i64::try_from(selected.persisted_cycle)
                .map_err(|_| DaemonError::Store("target reclaim cycle exceeds SQLite".into()))?,
            selected
                .persisted_after
                .as_ref()
                .map(|key| key.updated_at.as_str()),
            selected
                .persisted_after
                .as_ref()
                .map(|key| key.session_id.to_string()),
            selected
                .persisted_upper
                .as_ref()
                .map(|key| key.updated_at.as_str()),
            selected
                .persisted_upper
                .as_ref()
                .map(|key| key.session_id.to_string()),
            Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
        ],
    )?;
    if changed != 1 {
        return Err(DaemonError::Store(
            "V119 target reclaim sweep reservation lost singleton row".into(),
        ));
    }
    if let Some(recent) = &selected.recent_state {
        let value =
            serde_json::to_string(recent).map_err(|error| DaemonError::Store(error.to_string()))?;
        upsert_daemon_setting_on(
            tx,
            RECENT_SWEEP_STATE_KEY,
            &value,
            &Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
        )?;
    }
    Ok(())
}

fn page_key_digest(keys: &[TerminalReclaimSweepKey]) -> String {
    let mut digest = Sha256::new();
    digest.update(b"rsi.target-reclaim-page.v1\0");
    for key in keys {
        for value in [key.updated_at.as_bytes(), key.session_id.as_bytes()] {
            digest.update((value.len() as u64).to_be_bytes());
            digest.update(value);
        }
    }
    format!("sha256:{}", hex::encode(digest.finalize()))
}

#[cfg(test)]
mod tests;
