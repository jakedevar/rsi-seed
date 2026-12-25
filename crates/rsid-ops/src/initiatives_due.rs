//! #5437 (#5431 I3): which manager-owned initiatives owe a health update.
//!
//! One bounded read for the `initiative_update_due` health condition
//! (`rsid-jobs` `health_anomaly`): the same rule as `InitiativeSummary::
//! update_overdue` in [`crate::initiatives`] (an initiative that expects updates
//! is overdue past its newest update, else its creation, plus its cadence), but
//! without the rollup, because the wake evaluator runs it every minute. The page
//! of candidates is an index seek on the project, filtered to the project
//! manager's own Planned or Active initiatives, and each gets one seek for its
//! newest update.

use crate::error::{DaemonError, Result};
use crate::store::Store;
use chrono::{DateTime, Duration, Utc};
use rsi_common::initiatives::INITIATIVE_LIST_LIMIT;
use rusqlite::params;
use uuid::Uuid;

/// Manager-owned initiatives that expect updates, oldest first (the list page).
const CANDIDATES: &str = "SELECT id,title,update_cadence_days,created_at \
    FROM initiatives INDEXED BY idx_initiatives_project_created \
    WHERE project_id=?1 AND owner='project_manager' AND status IN ('Planned','Active') \
    ORDER BY created_at,id LIMIT ?2";
/// The newest update of one initiative: its time and health.
const NEWEST: &str = "SELECT created_at,health \
    FROM initiative_updates INDEXED BY idx_initiative_updates_latest \
    WHERE initiative_id=?1 ORDER BY created_at DESC,id DESC LIMIT 1";

/// One initiative whose health update is overdue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverdueInitiative {
    pub id: Uuid,
    pub title: String,
    pub due_at: DateTime<Utc>,
    pub last_update_at: Option<DateTime<Utc>>,
    /// The newest update's health (`on_track`, `at_risk` or `off_track`).
    pub health: Option<String>,
}

fn corrupt(what: &str) -> DaemonError {
    DaemonError::Store(format!("initiative store holds an invalid {what}"))
}

fn time(text: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text)
        .map(|at| at.with_timezone(&Utc))
        .map_err(|_| corrupt("timestamp"))
}

/// The project manager's initiatives of `project` whose update is overdue at
/// `now`, the longest overdue first.
///
/// # Errors
/// Persistence errors.
pub fn overdue_manager_updates(
    store: &Store,
    project: Uuid,
    now: DateTime<Utc>,
) -> Result<Vec<OverdueInitiative>> {
    let conn = &store.conn;
    let limit = i64::try_from(INITIATIVE_LIST_LIMIT).unwrap_or(i64::MAX);
    let candidates = conn
        .prepare_cached(CANDIDATES)?
        .query_map(params![project.to_string(), limit], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut overdue = Vec::new();
    for (id, title, cadence_days, created_at) in candidates {
        let newest: Option<(String, String)> = conn
            .prepare_cached(NEWEST)?
            .query_row([&id], |row| Ok((row.get(0)?, row.get(1)?)))
            .map(Some)
            .or_else(|error| match error {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(other),
            })?;
        let (last_update_at, health) = match newest {
            Some((at, health)) => (Some(time(&at)?), Some(health)),
            None => (None, None),
        };
        let due_at =
            last_update_at.map_or_else(|| time(&created_at), Ok)? + Duration::days(cadence_days);
        if now > due_at {
            overdue.push(OverdueInitiative {
                id: Uuid::parse_str(&id).map_err(|_| corrupt("id"))?,
                title,
                due_at,
                last_update_at,
                health,
            });
        }
    }
    overdue.sort_by_key(|initiative| (initiative.due_at, initiative.id));
    Ok(overdue)
}

#[cfg(test)]
#[path = "initiatives_due_tests.rs"]
mod tests;
