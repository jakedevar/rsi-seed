//! Disk reserve telemetry (#5645). Fixed slots bound growth without deleting
//! rows; the shared projection derives clock coverage only from observations.

use super::Store;
use crate::error::{DaemonError, Result};
use chrono::{DateTime, Utc};
use rsi_common::agent_jobs::JobHoldV1;
use rsi_common::disk_reserve::{disk_timestamp as timestamp, *};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use uuid::Uuid;

// Internal runtime telemetry uses the existing KV journal, not a configurable
// setting or a schema change. Portable bundles exclude this install-local key.
const CLOCK_KEY: &str = "disk_reserve_clock.v1";

const FILESYSTEM_KEY: &str = "disk_reserve_clock.filesystems.v1";

const OVERFLOW_KEY: &str = "disk_reserve_clock.filesystems.overflow.v1";
const MAX_FILESYSTEMS: usize = 32;

fn filesystem_overflow(conn: &rusqlite::Connection) -> Result<Option<DiskFilesystemOverflowV1>> {
    let json: Option<String> = conn
        .query_row(
            "SELECT value FROM daemon_settings WHERE key=?1",
            [OVERFLOW_KEY],
            |row| row.get(0),
        )
        .optional()?;
    Ok(json.as_deref().map(serde_json::from_str).transpose()?)
}

/// Retirement policy for a full journal: a retired identity (no current path
/// label) goes first, then the least recently sampled, then the lowest id.
/// Its clock is discarded and counted, never handed to the newcomer.
fn evict_one(
    states: &mut Vec<DiskFilesystemStateV1>,
    overflow: &mut DiskFilesystemOverflowV1,
    now: DateTime<Utc>,
) {
    let Some(index) = (0..states.len()).min_by(|&a, &b| {
        let key =
            |s: &DiskFilesystemStateV1| (!s.paths.is_empty(), s.last.clone(), s.filesystem_id);
        key(&states[a]).cmp(&key(&states[b]))
    }) else {
        return;
    };
    let evicted = states.remove(index);
    overflow.evicted_identities = overflow.evicted_identities.saturating_add(1);
    overflow.last_evicted_filesystem_id = Some(evicted.filesystem_id);
    overflow.last_evicted_at = Some(timestamp(now));
}

fn filesystem_states(conn: &rusqlite::Connection) -> Result<Vec<DiskFilesystemStateV1>> {
    let json: Option<String> = conn
        .query_row(
            "SELECT value FROM daemon_settings WHERE key=?1",
            [FILESYSTEM_KEY],
            |row| row.get(0),
        )
        .optional()?;
    let states: Vec<DiskFilesystemStateV1> = serde_json::from_str(json.as_deref().unwrap_or("[]"))?;
    if states.len() > 32
        || states.iter().any(|state| {
            state.paths.len() > 16
                || state.hours.len() > 720
                || state.clock.gaps.len() > DISK_HISTORY_GAPS
        })
    {
        return Err(DaemonError::Store(
            "filesystem telemetry exceeds bounds".into(),
        ));
    }
    Ok(states)
}

fn legacy_hold_at(conn: &rusqlite::Connection) -> Result<Option<String>> {
    Ok(conn.query_row(
        "SELECT json_extract((SELECT value FROM daemon_settings WHERE key=?1),'$.last_disk_held_at')",
        [CLOCK_KEY],
        |row| row.get(0),
    )?)
}

fn filesystem_states_at_hold(
    conn: &rusqlite::Connection,
    held_at: Option<&str>,
) -> Result<Vec<DiskFilesystemStateV1>> {
    let mut states = filesystem_states(conn)?;
    for state in &mut states {
        if state.legacy_hold_at.as_deref() != held_at {
            tracing::warn!(
                filesystem_id = state.filesystem_id,
                "filesystem disk journal missed a legacy hold; coverage unknown"
            );
            state.reset_coverage();
        }
        state.legacy_hold_at = held_at.map(str::to_owned);
    }
    Ok(states)
}

fn filesystem_states_or_reset(
    conn: &rusqlite::Connection,
    held_at: Option<&str>,
) -> Vec<DiskFilesystemStateV1> {
    filesystem_states_at_hold(conn, held_at).unwrap_or_else(|error| {
        tracing::warn!(%error, "filesystem disk journal unavailable; resetting coverage");
        Vec::new()
    })
}

fn record_filesystem_disk_hold(
    conn: &rusqlite::Connection,
    hold: &JobHoldV1,
    now: DateTime<Utc>,
    previous_hold_at: Option<&str>,
) -> Result<()> {
    let mut states = filesystem_states_or_reset(conn, previous_hold_at);
    let held_at = legacy_hold_at(conn)?;
    for state in &mut states {
        state.legacy_hold_at = held_at.clone();
        if hold
            .filesystem_id
            .is_none_or(|id| id == u64::MAX || id == state.filesystem_id)
        {
            state.clock.last_disk_held_at = Some(timestamp(now));
        }
    }
    rsid_store::store::daemon_settings::upsert_daemon_setting_on(
        conn,
        FILESYSTEM_KEY,
        &serde_json::to_string(&states)?,
        &timestamp(now),
    )?;
    Ok(())
}

#[rsid_store_ext::store_ext(DiskReserveStore)]
impl Store {
    /// Failed probes and long gaps break coverage. A short restart bridges
    /// healthy samples on both sides, with the entire interval disclosed.
    pub fn record_disk_reserve_sample(
        &self,
        now: DateTime<Utc>,
        free_bytes: Option<u64>,
        restarted: bool,
        quarantine: Option<(u64, bool)>,
    ) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let checkpoint: String = tx.query_row(
            "SELECT json_object('last',last_sample_at,'since',coverage_since,'free',last_free_bytes,
                'clock',json((SELECT value FROM daemon_settings WHERE key=?1)))
             FROM disk_reserve_state WHERE id=1", [CLOCK_KEY], |row| row.get(0),
        )?;
        let sample = DiskReserveSampleV1::from_checkpoint(&checkpoint, now, free_bytes, restarted)
            .map_err(DaemonError::Store)?;
        let at = timestamp(now);
        if let Some(free) = free_bytes {
            tx.execute(
                "INSERT INTO disk_reserve_hours(slot,hour_start,first_sample_at,last_sample_at,
                    minimum_free_bytes,sample_count,coverage_gap) VALUES(?1,?2,?3,?3,?4,1,?5)
                 ON CONFLICT(slot) DO UPDATE SET
                    first_sample_at=CASE WHEN hour_start=excluded.hour_start THEN first_sample_at ELSE excluded.first_sample_at END,
                    minimum_free_bytes=CASE WHEN hour_start=excluded.hour_start THEN MIN(minimum_free_bytes,excluded.minimum_free_bytes) ELSE excluded.minimum_free_bytes END,
                    sample_count=CASE WHEN hour_start=excluded.hour_start THEN sample_count+1 ELSE 1 END,
                    coverage_gap=CASE WHEN hour_start=excluded.hour_start THEN MAX(coverage_gap,excluded.coverage_gap) ELSE excluded.coverage_gap END,
                    hour_start=excluded.hour_start,last_sample_at=excluded.last_sample_at",
                params![sample.hour_slot,sample.hour_start,at,free,sample.coverage_gap],
            )?;
        }
        tx.execute(
            "UPDATE disk_reserve_state SET
                (last_sample_at,last_free_bytes)=(COALESCE(?1,last_sample_at),COALESCE(?2,last_free_bytes)),
                coverage_since=CASE WHEN ?2 IS NULL THEN NULL WHEN ?3 THEN ?1 ELSE coverage_since END,
                last_dip_at=CASE WHEN ?2<?7 THEN ?1 ELSE last_dip_at END,
                (quarantine_bytes,quarantine_complete,quarantine_sampled_at)=
                    (COALESCE(?4,quarantine_bytes),COALESCE(?5,quarantine_complete),COALESCE(?6,quarantine_sampled_at))
             WHERE id=1",
            params![free_bytes.map(|_|at.as_str()),free_bytes,sample.reset_coverage,
                quarantine.map(|(bytes,_)|bytes),quarantine.map(|(_,complete)|complete),
                quarantine.map(|_|at.as_str()),DISK_RESERVE_BYTES],
        )?;
        rsid_store::store::daemon_settings::upsert_daemon_setting_on(
            &tx,
            CLOCK_KEY,
            &sample.clock_json,
            &at,
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Retain even short holds; repeated observations update a job's one slot.
    pub fn record_disk_held_job(
        &self,
        job_id: Uuid,
        owner: Uuid,
        hold: &JobHoldV1,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.record_disk_held_job_for_placement(
            job_id,
            owner,
            hold,
            now,
            rsid_core::build_volume::root().is_some(),
        )
    }

    fn record_disk_held_job_for_placement(
        &self,
        job_id: Uuid,
        owner: Uuid,
        hold: &JobHoldV1,
        now: DateTime<Utc>,
        configured: bool,
    ) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let previous_hold_at = if configured {
            legacy_hold_at(&tx)?
        } else {
            None
        };
        // Preserve the newest hold before its ring slot can be overwritten.
        let clock: String = tx.query_row(
            "SELECT json_set(COALESCE((SELECT value FROM daemon_settings WHERE key=?1),
                 json_object('last_sample_at',last_sample_at,'last_disk_held_at',NULL,'gaps',json('[]'))),
                 '$.last_disk_held_at',MAX(?2,COALESCE((SELECT MAX(last_held_at) FROM disk_reserve_job_holds),?2),
                     COALESCE((SELECT json_extract(value,'$.last_disk_held_at') FROM daemon_settings WHERE key=?1),?2)))
             FROM disk_reserve_state WHERE id=1", params![CLOCK_KEY,timestamp(now)], |row| row.get(0),
        )?;
        rsid_store::store::daemon_settings::upsert_daemon_setting_on(
            &tx,
            CLOCK_KEY,
            &clock,
            &timestamp(now),
        )?;
        let existing: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM disk_reserve_job_holds WHERE job_id=?1)",
            [job_id.to_string()],
            |row| row.get(0),
        )?;
        tx.execute(
            "INSERT INTO disk_reserve_job_holds(slot,job_id,owner_session_id,first_held_at,last_held_at,hold_json)
             VALUES(COALESCE((SELECT slot FROM disk_reserve_job_holds WHERE job_id=?1),
                 (SELECT next_hold_slot FROM disk_reserve_state WHERE id=1)),?1,?2,?3,?3,?4)
             ON CONFLICT(slot) DO UPDATE SET
             first_held_at=CASE WHEN job_id=excluded.job_id THEN first_held_at ELSE excluded.first_held_at END,
             job_id=excluded.job_id,owner_session_id=excluded.owner_session_id,
             last_held_at=excluded.last_held_at,hold_json=excluded.hold_json",
            params![job_id.to_string(),owner.to_string(),timestamp(now),bounded_disk_hold_json(hold)?],
        )?;
        tx.execute("UPDATE disk_reserve_state SET next_hold_slot=(next_hold_slot+1)%1024 WHERE id=1 AND NOT ?1",[existing])?;
        // A failed journal update leaves its legacy cursor behind, so readers
        // and the next sample invalidate coverage without losing this hold.
        if configured {
            if let Err(error) =
                record_filesystem_disk_hold(&tx, hold, now, previous_hold_at.as_deref())
            {
                tracing::warn!(%error, "could not persist filesystem disk hold; legacy hold retained");
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Bounded install-local telemetry in the existing journal. Evicting an
    /// identity discards its clock; it can never inherit another mount's clock.
    pub fn record_filesystem_disk_sample(
        &self,
        filesystem_id: u64,
        path: &str,
        now: DateTime<Utc>,
        free: Option<u64>,
        restarted: bool,
    ) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let held_at = legacy_hold_at(&tx)?;
        let mut states = filesystem_states_or_reset(&tx, held_at.as_deref());
        let path = path.to_owned();
        for state in &mut states {
            if state.filesystem_id != filesystem_id && state.paths.contains(&path) {
                state.paths.retain(|label| label != &path);
                state.since = None;
            }
        }
        if !states
            .iter()
            .any(|state| state.filesystem_id == filesystem_id)
        {
            if states.len() >= MAX_FILESYSTEMS {
                let mut overflow = filesystem_overflow(&tx).ok().flatten().unwrap_or_default();
                evict_one(&mut states, &mut overflow, now);
                rsid_store::store::daemon_settings::upsert_daemon_setting_on(
                    &tx,
                    OVERFLOW_KEY,
                    &serde_json::to_string(&overflow)?,
                    &timestamp(now),
                )?;
            }
            states.push(DiskFilesystemStateV1 {
                filesystem_id,
                legacy_hold_at: held_at,
                ..Default::default()
            });
        }
        let state = states
            .iter_mut()
            .find(|state| state.filesystem_id == filesystem_id)
            .unwrap();
        state
            .record_sample(path, now, free, restarted)
            .map_err(DaemonError::Store)?;
        rsid_store::store::daemon_settings::upsert_daemon_setting_on(
            &tx,
            FILESYSTEM_KEY,
            &serde_json::to_string(&states)?,
            &timestamp(now),
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn record_filesystem_disk_failure(&self, path: &str) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let mut states = filesystem_states_or_reset(&tx, legacy_hold_at(&tx)?.as_deref());
        // An unlabelled path may sit on any identity that overflowed its labels.
        let labelled = states
            .iter()
            .any(|state| state.paths.iter().any(|label| label == path));
        for state in &mut states {
            if state.paths.iter().any(|label| label == path)
                || (!labelled && state.paths_overflowed)
            {
                state.reset_coverage();
            }
        }
        rsid_store::store::daemon_settings::upsert_daemon_setting_on(
            &tx,
            FILESYSTEM_KEY,
            &serde_json::to_string(&states)?,
            &timestamp(Utc::now()),
        )?;
        tx.commit()?;
        Ok(())
    }

    fn filesystem_disk_histories(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Vec<DiskFilesystemHistoryV1>> {
        filesystem_states_at_hold(&self.conn, legacy_hold_at(&self.conn)?.as_deref())?.into_iter().map(|mut state| {
            let held: Option<String> = self.conn.query_row(
                "SELECT json_object('job_id',job_id,'owner_session_id',owner_session_id,'first_held_at',first_held_at,
                'last_held_at',last_held_at,'hold',json(hold_json)) FROM disk_reserve_job_holds
                WHERE json_extract(hold_json,'$.filesystem_id')=?1 ORDER BY last_held_at DESC LIMIT 1",
                [state.filesystem_id], |row| row.get(0)).optional()?;
            if let Some(held) = held {
                state.held = Some(serde_json::from_str(&held)?);
                state.clock.last_disk_held_at = state.clock.last_disk_held_at.into_iter()
                    .chain(state.held.as_ref().map(|held| held.last_held_at.clone())).max();
            }
            let mut history = DiskReserveHistoryV1::from_observations(&serde_json::to_string(&state)?,now).map_err(DaemonError::Store)?;
            history.filesystem = format!("fs {} ({})", state.filesystem_id, state.paths.join(", "));
            Ok(DiskFilesystemHistoryV1 { filesystem_id: state.filesystem_id, paths: state.paths.clone(), paths_overflowed: state.paths_overflowed, history: Box::new(history) })
        }).collect()
    }

    pub fn disk_reserve_history(&self, now: DateTime<Utc>) -> Result<DiskReserveHistoryV1> {
        self.disk_reserve_history_for_placement(now, rsid_core::build_volume::root().is_some())
    }

    fn disk_reserve_history_for_placement(
        &self,
        now: DateTime<Utc>,
        configured: bool,
    ) -> Result<DiskReserveHistoryV1> {
        let oldest = disk_hour_start(now) - chrono::Duration::hours(DISK_HISTORY_HOURS - 1);
        let observation: String = self.conn.query_row(
            "SELECT json_object('last',last_sample_at,'since',coverage_since,'dip',last_dip_at,
                'free',last_free_bytes,'quarantine',quarantine_bytes,'complete',quarantine_complete,
                'quarantine_at',quarantine_sampled_at,
                'clock',json((SELECT value FROM daemon_settings WHERE key='disk_reserve_clock.v1')),
                'hours',json((
                    SELECT json_group_array(json(hour_json)) FROM (
                        SELECT json_object('hour_start',hour_start,'first_sample_at',first_sample_at,
                            'last_sample_at',last_sample_at,'minimum_free_bytes',minimum_free_bytes,
                            'sample_count',sample_count,'coverage_gap',json(CASE WHEN coverage_gap THEN 'true' ELSE 'false' END)) AS hour_json
                        FROM disk_reserve_hours WHERE hour_start>=?1 AND hour_start<=?2 ORDER BY hour_start LIMIT 720
                    ))),'held',json((SELECT json_object('job_id',job_id,'owner_session_id',owner_session_id,
                        'first_held_at',first_held_at,'last_held_at',last_held_at,'hold',json(hold_json))
                        FROM disk_reserve_job_holds ORDER BY last_held_at DESC,job_id DESC LIMIT 1)))
             FROM disk_reserve_state WHERE id=1",
            params![timestamp(oldest),timestamp(now)],|row| row.get(0),
        )?;
        let mut history = DiskReserveHistoryV1::from_observations(&observation, now)
            .map_err(DaemonError::Store)?;
        if configured {
            history.filesystems = self.filesystem_disk_histories(now).unwrap_or_else(|error| {
                tracing::warn!(%error, "filesystem disk history unavailable; coverage unknown");
                Vec::new()
            });
            history.filesystem_overflow = filesystem_overflow(&self.conn).unwrap_or_else(|error| {
                tracing::warn!(%error, "filesystem journal overflow evidence unreadable");
                None
            });
        }
        Ok(history)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    #[test]
    fn configured_journal_failures_preserve_legacy_holds_and_reset_filesystem_coverage() {
        let oversized = serde_json::to_string(
            &(0..33)
                .map(|filesystem_id| DiskFilesystemStateV1 {
                    filesystem_id,
                    ..Default::default()
                })
                .collect::<Vec<_>>(),
        )
        .unwrap();
        // A BLOB exercises SQLite's row decoding failure, before JSON parsing.
        for damaged in [
            rusqlite::types::Value::Text("not json".into()),
            rusqlite::types::Value::Text(oversized),
            rusqlite::types::Value::Blob(vec![0xff]),
        ] {
            let store = Store::open_in_memory().unwrap();
            let at = start();
            store
                .record_disk_reserve_sample(at, Some(200 << 30), false, None)
                .unwrap();
            store
                .record_filesystem_disk_sample(2, "/build", at, Some(200 << 30), false)
                .unwrap();
            store
                .conn
                .execute(
                    "UPDATE daemon_settings SET value=?1 WHERE key=?2",
                    params![damaged, FILESYSTEM_KEY],
                )
                .unwrap();
            assert!(filesystem_states(&store.conn).is_err());
            // Even before a writer can repair the journal, the legacy reader works.
            let before = store.disk_reserve_history_for_placement(at, true).unwrap();
            assert_eq!(before.hourly_minima[0].minimum_free_bytes, 200 << 30);
            assert_eq!(before.filesystems, vec![]); // no proven filesystem coverage
            let mut held = hold();
            held.filesystem_id = Some(2);
            let job = Uuid::new_v4();
            let held_at = at + Duration::seconds(15);
            store
                .record_disk_held_job_for_placement(job, Uuid::new_v4(), &held, held_at, true)
                .unwrap();
            let after = store
                .disk_reserve_history_for_placement(held_at, true)
                .unwrap();
            assert_eq!(after.last_disk_held_job.unwrap().job_id, job);
            assert_eq!(after.last_disk_held_at, Some(timestamp(held_at)));
            assert_eq!(after.observed_reserve_days, Some(0.0));
            assert_eq!(after.filesystems, vec![]);
            assert!(filesystem_states(&store.conn).unwrap().is_empty());
            // Fresh evidence starts a new clock, never bridges the damaged journal.
            let later = held_at + Duration::seconds(15);
            store
                .record_filesystem_disk_sample(2, "/build", later, Some(200 << 30), false)
                .unwrap();
            let recovered = store
                .disk_reserve_history_for_placement(later, true)
                .unwrap();
            assert_eq!(recovered.last_disk_held_at, Some(timestamp(held_at)));
            assert_eq!(
                recovered.filesystems[0].history.observed_reserve_days,
                Some(0.0)
            );
            assert_eq!(
                recovered.filesystems[0].history.continuous_coverage_since,
                Some(timestamp(later))
            );
        }
    }

    #[test]
    fn failed_journal_write_retains_legacy_hold_and_invalidates_stale_coverage() {
        let store = Store::open_in_memory().unwrap();
        let at = start();
        store
            .record_disk_reserve_sample(at, Some(200 << 30), false, None)
            .unwrap();
        store
            .record_filesystem_disk_sample(2, "/build", at, Some(200 << 30), false)
            .unwrap();
        store.conn.execute_batch("CREATE TRIGGER fail_filesystem_journal BEFORE INSERT ON daemon_settings
            WHEN NEW.key='disk_reserve_clock.filesystems.v1' BEGIN SELECT RAISE(ABORT,'journal unavailable'); END;").unwrap();
        let job = Uuid::new_v4();
        let held_at = at + Duration::seconds(15);
        store
            .record_disk_held_job_for_placement(job, Uuid::new_v4(), &hold(), held_at, true)
            .unwrap();
        let history = store
            .disk_reserve_history_for_placement(held_at, true)
            .unwrap();
        assert_eq!(history.last_disk_held_job.unwrap().job_id, job);
        assert_eq!(history.last_disk_held_at, Some(timestamp(held_at)));
        assert_eq!(history.filesystems[0].history.observed_reserve_days, None);
        assert!(!history.filesystems[0].history.seven_day_reserve_met);
        store
            .conn
            .execute_batch("DROP TRIGGER fail_filesystem_journal")
            .unwrap();
        let later = held_at + Duration::seconds(15);
        store
            .record_filesystem_disk_sample(2, "/build", later, Some(200 << 30), false)
            .unwrap();
        let recovered = store
            .disk_reserve_history_for_placement(later, true)
            .unwrap();
        assert_eq!(
            recovered.filesystems[0].history.observed_reserve_days,
            Some(0.0)
        );
        assert_eq!(
            recovered.filesystems[0].history.continuous_coverage_since,
            Some(timestamp(later))
        );
    }

    #[test]
    fn unset_volume_keeps_legacy_hold_filtering_and_ignores_filesystem_journal() {
        assert_eq!(rsid_core::build_volume::root(), None);
        let store = Store::open_in_memory().unwrap();
        let at = start();
        store
            .record_disk_reserve_sample(at, Some(90 << 30), false, None)
            .unwrap();
        // Default telemetry must not depend on a new or stale per-device journal.
        store
            .set_daemon_setting(FILESYSTEM_KEY, "unreadable configured telemetry")
            .unwrap();
        for (seconds, filesystem_id) in [(1, None), (2, Some(2)), (3, Some(u64::MAX))] {
            let job = Uuid::new_v4();
            let mut held = hold();
            held.filesystem_id = filesystem_id;
            let now = at + Duration::seconds(seconds);
            store
                .record_disk_held_job(job, Uuid::new_v4(), &held, now)
                .unwrap();
            let history = store.disk_reserve_history(now).unwrap();
            assert_eq!(history.last_disk_held_job.unwrap().job_id, job);
            assert_eq!(history.last_disk_held_at, Some(timestamp(now)));
            assert_eq!(history.hourly_minima[0].minimum_free_bytes, 90 << 30);
            assert_eq!(history.filesystems, vec![]);
            assert_eq!(history.filesystem, "");
        }
    }

    #[test]
    fn journal_volume_history_survives_overflow_without_forking_the_root_clock() {
        let store = Store::open_in_memory().unwrap();
        let at = start();
        store
            .record_disk_reserve_sample(at, Some(200 << 30), false, None)
            .unwrap();
        store
            .record_filesystem_disk_sample(1, "/", at, Some(200 << 30), false)
            .unwrap();
        store
            .record_filesystem_disk_sample(2, "/build", at, Some(200 << 30), false)
            .unwrap();
        let before = store.disk_reserve_history_for_placement(at, true).unwrap();
        let mut held = hold();
        held.filesystem_id = Some(2);
        store
            .record_disk_held_job_for_placement(
                Uuid::new_v4(),
                Uuid::new_v4(),
                &held,
                at + Duration::seconds(1),
                true,
            )
            .unwrap();
        let after = store
            .disk_reserve_history_for_placement(at + Duration::seconds(1), true)
            .unwrap();
        assert_eq!(after.observed_reserve_days, before.observed_reserve_days);
        assert_eq!(
            after.last_disk_held_at,
            Some(timestamp(at + Duration::seconds(1)))
        );
        assert_eq!(
            after
                .filesystems
                .iter()
                .find(|fs| fs.filesystem_id == 2)
                .unwrap()
                .history
                .last_disk_held_at,
            Some(timestamp(at + Duration::seconds(1)))
        );
        for id in 3..40 {
            store
                .record_filesystem_disk_sample(
                    id,
                    &format!("/volume-{id}"),
                    at + Duration::seconds(id as i64),
                    Some(200 << 30),
                    false,
                )
                .unwrap();
        }
        let history = store
            .disk_reserve_history_for_placement(at + Duration::seconds(40), true)
            .unwrap();
        assert_eq!(history.filesystems.len(), 32);
        assert_eq!(history.hourly_minima, before.hourly_minima);
        store
            .record_filesystem_disk_sample(
                100,
                "/new",
                at + Duration::seconds(40),
                Some(200 << 30),
                false,
            )
            .unwrap();
        let history = store
            .disk_reserve_history_for_placement(at + Duration::seconds(40), true)
            .unwrap();
        let new = history
            .filesystems
            .iter()
            .find(|fs| fs.filesystem_id == 100)
            .unwrap();
        assert_eq!(new.history.observed_reserve_days, Some(0.0));
    }

    fn sample_fs(store: &Store, id: u64, path: &str, at: DateTime<Utc>) {
        store
            .record_filesystem_disk_sample(id, path, at, Some(200 << 30), false)
            .unwrap();
    }

    #[test]
    fn identity_saturation_discloses_each_eviction_and_never_inherits_a_clock() {
        let store = Store::open_in_memory().unwrap();
        let at = start();
        for id in 1..=32u64 {
            sample_fs(
                &store,
                id,
                &format!("/v{id}"),
                at + Duration::seconds(id as i64),
            );
        }
        let now = at + Duration::seconds(100);
        let full = store.disk_reserve_history_for_placement(now, true).unwrap();
        assert_eq!(full.filesystems.len(), 32);
        assert_eq!(full.filesystem_overflow, None);
        // The 33rd device evicts the least recently sampled identity (id 1)
        // and starts its own clock instead of failing to record.
        sample_fs(&store, 33, "/v33", now);
        let history = store.disk_reserve_history_for_placement(now, true).unwrap();
        assert_eq!(history.filesystems.len(), 32);
        assert!(history.filesystems.iter().all(|fs| fs.filesystem_id != 1));
        let new = history
            .filesystems
            .iter()
            .find(|fs| fs.filesystem_id == 33)
            .unwrap();
        assert_eq!(new.history.observed_reserve_days, Some(0.0));
        assert_eq!(new.history.continuous_coverage_since, Some(timestamp(now)));
        let overflow = history.filesystem_overflow.clone().unwrap();
        assert_eq!(overflow.evicted_identities, 1);
        assert_eq!(overflow.last_evicted_filesystem_id, Some(1));
        assert_eq!(overflow.last_evicted_at, Some(timestamp(now)));
        assert!(
            history
                .operator_summary()
                .contains("fs journal evicted 1 device(s)")
        );
        // A retired identity (its path moved to a replacement) is evicted
        // before any identity that still owns a path label.
        let later = now + Duration::seconds(1);
        sample_fs(&store, 34, "/v10", later);
        let history = store
            .disk_reserve_history_for_placement(later, true)
            .unwrap();
        assert_eq!(history.filesystems.len(), 32);
        assert!(history.filesystems.iter().all(|fs| fs.filesystem_id != 10));
        assert!(history.filesystems.iter().any(|fs| fs.filesystem_id == 2));
        let overflow = history.filesystem_overflow.unwrap();
        assert_eq!(overflow.evicted_identities, 2);
        assert_eq!(overflow.last_evicted_filesystem_id, Some(10));
        // An evicted device that returns gets a fresh clock, not its old one.
        let back = later + Duration::seconds(1);
        sample_fs(&store, 1, "/v1", back);
        let history = store
            .disk_reserve_history_for_placement(back, true)
            .unwrap();
        assert_eq!(history.filesystems.len(), 32);
        let returned = history
            .filesystems
            .iter()
            .find(|fs| fs.filesystem_id == 1)
            .unwrap();
        assert_eq!(
            returned.history.continuous_coverage_since,
            Some(timestamp(back))
        );
        assert_eq!(filesystem_states(&store.conn).unwrap().len(), 32);
    }

    #[test]
    fn saturated_labels_preserve_persisted_coverage_and_recover_after_probe_failure() {
        let dir = rsid_store::test_support::disk_backed_tempdir("disk-reserve-labels");
        let path = dir.path().join("history.db");
        let at = start();
        let store = Store::open(&path).unwrap();
        for minute in 0..=60 {
            sample_fs(
                &store,
                7,
                &format!("/job-targets/{}", minute % 16),
                at + Duration::minutes(minute),
            );
        }
        let before = store
            .disk_reserve_history_for_placement(at + Duration::hours(1), true)
            .unwrap();
        let retained_hour = before.filesystems[0].history.hourly_minima[0].clone();
        assert_eq!(
            before.filesystems[0].history.continuous_coverage_since,
            Some(timestamp(at))
        );
        drop(store);

        // Reopen the existing v1 journal as an upgrade would. Every new job
        // target exceeds the label cap, but still samples the same device.
        let store = Store::open(&path).unwrap();
        for n in 1..=3 {
            let now = at + Duration::hours(1) + Duration::seconds(15 * n);
            sample_fs(&store, 7, &format!("/job-targets/new-{n}"), now);
            let history = store.disk_reserve_history_for_placement(now, true).unwrap();
            let fs = &history.filesystems[0];
            assert_eq!(fs.paths.len(), 16);
            assert!(fs.paths_overflowed);
            assert_eq!(fs.history.continuous_coverage_since, Some(timestamp(at)));
            assert_eq!(fs.history.last_sample_at, Some(timestamp(now)));
            assert_eq!(fs.history.hourly_minima[0], retained_hour);
            assert_eq!(
                fs.history.observed_reserve_days,
                Some((3600 + 15 * n) as f64 / 86400.0)
            );
        }
        drop(store);

        // The overflow marker and original coverage also survive another open.
        let store = Store::open(&path).unwrap();
        let now = at + Duration::hours(1) + Duration::seconds(60);
        let history = store.disk_reserve_history_for_placement(now, true).unwrap();
        assert!(history.filesystems[0].paths_overflowed);
        assert_eq!(
            history.filesystems[0].history.continuous_coverage_since,
            Some(timestamp(at))
        );
        // A real failure on an unlabelled target still breaks coverage; a
        // successful unlabelled sample must then be able to start it again.
        store
            .record_filesystem_disk_failure("/job-targets/new-3")
            .unwrap();
        let history = store.disk_reserve_history_for_placement(now, true).unwrap();
        assert_eq!(
            history.filesystems[0].history.continuous_coverage_since,
            None
        );
        sample_fs(&store, 7, "/job-targets/recovered", now);
        let history = store.disk_reserve_history_for_placement(now, true).unwrap();
        assert_eq!(
            history.filesystems[0].history.continuous_coverage_since,
            Some(timestamp(now))
        );
        assert_eq!(
            history.filesystems[0].history.observed_reserve_days,
            Some(0.0)
        );
        assert_eq!(
            history.filesystems[0].history.hourly_minima[0],
            retained_hour
        );
    }

    #[test]
    fn label_overflow_is_disclosed_and_invalidated_by_an_unlabelled_failure() {
        let store = Store::open_in_memory().unwrap();
        let at = start();
        sample_fs(&store, 9, "/other", at);
        for n in 0..17 {
            sample_fs(&store, 7, &format!("/p{n}"), at + Duration::seconds(n));
        }
        let now = at + Duration::seconds(20);
        sample_fs(&store, 7, "/p0", now);
        let history = store.disk_reserve_history_for_placement(now, true).unwrap();
        let fs = history
            .filesystems
            .iter()
            .find(|fs| fs.filesystem_id == 7)
            .unwrap();
        assert_eq!(fs.paths.len(), 16);
        assert!(!fs.paths.contains(&"/p16".to_owned()));
        assert!(fs.paths_overflowed);
        assert!(fs.history.observed_reserve_days.is_some());
        assert!(history.operator_summary().contains("unlabelled paths"));
        let other = history
            .filesystems
            .iter()
            .find(|fs| fs.filesystem_id == 9)
            .unwrap();
        assert!(!other.paths_overflowed);
        // The overflowed path has no label, yet its probe failure must still
        // break coverage of the identity that could not label it.
        store.record_filesystem_disk_failure("/p16").unwrap();
        let history = store.disk_reserve_history_for_placement(now, true).unwrap();
        for fs in &history.filesystems {
            assert_eq!(
                fs.history.observed_reserve_days.is_none(),
                fs.filesystem_id == 7,
                "fs {}",
                fs.filesystem_id
            );
        }
        // A failure on a labelled path stays scoped to its own identity.
        sample_fs(&store, 7, "/p0", now + Duration::seconds(1));
        store.record_filesystem_disk_failure("/other").unwrap();
        let history = store
            .disk_reserve_history_for_placement(now + Duration::seconds(1), true)
            .unwrap();
        assert!(
            history
                .filesystems
                .iter()
                .find(|fs| fs.filesystem_id == 7)
                .unwrap()
                .history
                .observed_reserve_days
                .is_some()
        );
        assert!(
            history
                .filesystems
                .iter()
                .find(|fs| fs.filesystem_id == 9)
                .unwrap()
                .history
                .observed_reserve_days
                .is_none()
        );
    }

    #[test]
    fn per_filesystem_hour_ring_stays_within_720_rows() {
        let store = Store::open_in_memory().unwrap();
        let at = start();
        let mut last = at;
        for hour in 0..DISK_HISTORY_HOURS + 80 {
            last = at + Duration::hours(hour);
            sample_fs(&store, 5, "/build", last);
        }
        assert_eq!(filesystem_states(&store.conn).unwrap()[0].hours.len(), 720);
        let history = store
            .disk_reserve_history_for_placement(last, true)
            .unwrap();
        assert_eq!(history.filesystems[0].history.hourly_minima.len(), 720);
    }

    fn start() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-10-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn hold() -> JobHoldV1 {
        JobHoldV1 {
            filesystem_id: None,
            reason: rsi_common::agent_jobs::JOB_HELD_FOR_DISK_FLOOR.into(),
            free_bytes: 99 << 30,
            floor_bytes: 100 << 30,
            reclaimable_candidates: 0,
            projected_free_bytes: 90 << 30,
            requested_growth_bytes: 9 << 30,
            reserved_bytes: 0,
            reservation_count: 0,
            reservations: vec![],
            reclaim: None,
            owner_target_bytes: None,
        }
    }

    #[test]
    fn filesystem_clocks_keep_independent_minima_holds_and_coverage() {
        let store = Store::open_in_memory().unwrap();
        let at = start();
        store
            .record_disk_reserve_sample(at, Some(200 << 30), true, None)
            .unwrap();
        store
            .record_filesystem_disk_sample(1, "/", at, Some(200 << 30), true)
            .unwrap();
        store
            .record_filesystem_disk_sample(2, "/build/target", at, Some(90 << 30), true)
            .unwrap();
        let mut held = hold();
        held.filesystem_id = Some(2);
        let job = Uuid::new_v4();
        store
            .record_disk_held_job_for_placement(job, Uuid::new_v4(), &held, at, true)
            .unwrap();
        let later = at + Duration::seconds(15);
        store
            .record_filesystem_disk_sample(1, "/data", later, Some(190 << 30), false)
            .unwrap();
        store
            .record_filesystem_disk_sample(2, "/build/target", later, Some(120 << 30), false)
            .unwrap();
        let histories = store
            .disk_reserve_history_for_placement(later, true)
            .unwrap()
            .filesystems;
        assert_eq!(histories.len(), 2);
        assert_eq!(histories[0].paths, ["/", "/data"]);
        assert_eq!(
            histories[0].history.hourly_minima[0].minimum_free_bytes,
            190 << 30
        );
        assert_eq!(
            histories[1].history.hourly_minima[0].minimum_free_bytes,
            90 << 30
        );
        assert_eq!(
            histories[1]
                .history
                .last_disk_held_job
                .as_ref()
                .unwrap()
                .job_id,
            job
        );
        assert_eq!(histories[1].history.last_dip_at, Some(timestamp(at)));
        assert_eq!(
            histories[0].history.observed_reserve_days,
            Some(15.0 / 86400.0)
        );
        store
            .record_filesystem_disk_failure("/build/target")
            .unwrap();
        let histories = store
            .disk_reserve_history_for_placement(later, true)
            .unwrap()
            .filesystems;
        assert_eq!(histories[1].history.observed_reserve_days, None);
        assert_eq!(
            histories[0].history.observed_reserve_days,
            Some(15.0 / 86400.0)
        );
        store
            .record_filesystem_disk_sample(2, "/build/target", later, Some(120 << 30), false)
            .unwrap();
        assert_eq!(
            store
                .disk_reserve_history_for_placement(later, true)
                .unwrap()
                .filesystems[1]
                .history
                .observed_reserve_days,
            Some(0.0)
        );
        // A replacement device at the same path starts its own clock.
        store
            .record_filesystem_disk_sample(3, "/build/target", later, Some(200 << 30), false)
            .unwrap();
        let retired = &store
            .disk_reserve_history_for_placement(later, true)
            .unwrap()
            .filesystems[1];
        assert!(retired.paths.is_empty());
        assert_eq!(retired.history.observed_reserve_days, None);
        assert_eq!(
            store
                .disk_reserve_history_for_placement(later, true)
                .unwrap()
                .filesystems[2]
                .history
                .observed_reserve_days,
            Some(0.0)
        );
    }

    #[test]
    fn hourly_minimum_keeps_a_dip_after_recovery_and_reports_the_shortfall() {
        let store = Store::open_in_memory().unwrap();
        let at = start();
        store
            .record_disk_reserve_sample(at, Some(110 << 30), true, Some((123, true)))
            .unwrap();
        store
            .record_disk_reserve_sample(at + Duration::seconds(15), Some(99 << 30), false, None)
            .unwrap();
        let low = store
            .disk_reserve_history(at + Duration::seconds(15))
            .unwrap();
        assert_eq!(low.current_shortfall_bytes, Some(1 << 30));
        assert_eq!(low.days_since_last_dip, Some(0.0));
        store
            .record_disk_reserve_sample(at + Duration::seconds(30), Some(100 << 30), false, None)
            .unwrap();
        let history = store
            .disk_reserve_history(at + Duration::seconds(30))
            .unwrap();
        assert_eq!(history.hourly_minima.len(), 1);
        assert_eq!(history.hourly_minima[0].minimum_free_bytes, 99 << 30);
        assert_eq!(history.hourly_minima[0].sample_count, 3);
        assert_eq!(
            history.last_dip_at,
            Some(timestamp(at + Duration::seconds(15)))
        );
        assert_eq!(history.current_shortfall_bytes, Some(0));
        assert_eq!(history.settlement_quarantine_bytes, Some(123));
        assert!(history.settlement_quarantine_complete);
    }

    #[test]
    fn missing_stale_failed_and_restarted_sampling_never_claims_zero_dips() {
        let store = Store::open_in_memory().unwrap();
        let at = start();
        assert_eq!(
            store
                .disk_reserve_history(at)
                .unwrap()
                .observed_reserve_days,
            None
        );
        store
            .record_disk_reserve_sample(at, Some(99 << 30), true, None)
            .unwrap();
        store
            .record_disk_reserve_sample(at + Duration::seconds(15), Some(110 << 30), false, None)
            .unwrap();
        let stale = store
            .disk_reserve_history(at + Duration::seconds(76))
            .unwrap();
        assert_eq!(stale.days_since_last_dip, None);
        assert_eq!(stale.observed_reserve_days, None);
        assert_eq!(stale.current_shortfall_bytes, None);
        assert!(!stale.seven_day_reserve_met);
        // No samples for a day: no interpolation and no credit across the gap.
        let later = at + Duration::days(1);
        store
            .record_disk_reserve_sample(later, Some(110 << 30), false, None)
            .unwrap();
        let gap = store.disk_reserve_history(later).unwrap();
        assert_eq!(gap.days_since_last_dip, None);
        assert_eq!(gap.observed_reserve_days, Some(0.0));
        assert_eq!(gap.hourly_minima.len(), 2);
        assert!(gap.hourly_minima[1].coverage_gap);
        store
            .record_disk_reserve_sample(later + Duration::seconds(15), None, false, None)
            .unwrap();
        assert_eq!(
            store
                .disk_reserve_history(later + Duration::seconds(15))
                .unwrap()
                .observed_reserve_days,
            None
        );
        store
            .record_disk_reserve_sample(later + Duration::seconds(30), Some(110 << 30), false, None)
            .unwrap();
        store
            .record_disk_reserve_sample(later + Duration::seconds(45), Some(110 << 30), true, None)
            .unwrap();
        assert_eq!(
            store
                .disk_reserve_history(later + Duration::seconds(45))
                .unwrap()
                .continuous_coverage_since,
            Some(timestamp(later + Duration::seconds(30)))
        );
    }

    #[test]
    fn short_restarts_disclose_gaps_across_reopen_and_holds_reset_reserve_time() {
        let dir = rsid_store::test_support::disk_backed_tempdir("disk-reserve-restart");
        let path = dir.path().join("history.db");
        let at = start();
        let store = Store::open(&path).unwrap();
        store
            .record_disk_reserve_sample(at, Some(110 << 30), true, None)
            .unwrap();
        store
            .record_disk_reserve_sample(at + Duration::seconds(15), Some(110 << 30), false, None)
            .unwrap();
        let restarted_at = timestamp(at + Duration::seconds(30));
        let racing = store
            .disk_reserve_history(at + Duration::seconds(30))
            .unwrap()
            .with_daemon_start(&restarted_at);
        assert_eq!(racing.observed_reserve_days, None);
        store
            .record_disk_reserve_sample(at + Duration::seconds(45), Some(110 << 30), true, None)
            .unwrap();
        drop(store);
        let store = Store::open(&path).unwrap();
        let history = store
            .disk_reserve_history(at + Duration::seconds(45))
            .unwrap()
            .with_daemon_start(&restarted_at);
        assert_eq!(history.continuous_coverage_since, Some(timestamp(at)));
        assert_eq!(history.observed_reserve_days, Some(15.0 / 86400.0));
        assert_eq!(history.bridged_gap_count, 1);
        assert_eq!(history.bridged_unobserved_seconds, 30.0);
        assert_eq!(history.unobserved_seconds, 30.0);
        assert_eq!(
            history.sample_gaps,
            vec![DiskReserveGapV1 {
                from: timestamp(at + Duration::seconds(15)),
                to: timestamp(at + Duration::seconds(45)),
                bridged: true,
            }]
        );
        store
            .record_disk_held_job(
                Uuid::new_v4(),
                Uuid::new_v4(),
                &hold(),
                at + Duration::seconds(46),
            )
            .unwrap();
        let held = store
            .disk_reserve_history(at + Duration::seconds(46))
            .unwrap();
        assert_eq!(held.observed_reserve_days, Some(0.0));
        assert_eq!(
            held.last_disk_held_at,
            Some(timestamp(at + Duration::seconds(46)))
        );
        store
            .record_disk_reserve_sample(at + Duration::seconds(60), Some(110 << 30), false, None)
            .unwrap();
        let recovered = store
            .disk_reserve_history(at + Duration::seconds(60))
            .unwrap();
        assert_eq!(recovered.observed_reserve_days, Some(14.0 / 86400.0));
        assert_eq!(recovered.bridged_gap_count, 0);
        assert_eq!(recovered.unobserved_seconds, 30.0);
    }

    #[test]
    fn restart_bound_and_sampled_dips_fail_closed() {
        for (delay, before, after, bridged) in [
            (Duration::seconds(60), 110, 110, true),
            (
                Duration::seconds(60) + Duration::nanoseconds(1),
                110,
                110,
                false,
            ),
            (Duration::hours(1), 110, 110, false),
            (Duration::seconds(30), 99, 110, false),
            (Duration::seconds(30), 110, 99, false),
        ] {
            let store = Store::open_in_memory().unwrap();
            let at = start();
            store
                .record_disk_reserve_sample(at, Some(before << 30), true, None)
                .unwrap();
            store
                .record_disk_reserve_sample(at + delay, Some(after << 30), true, None)
                .unwrap();
            let history = store.disk_reserve_history(at + delay).unwrap();
            assert_eq!(history.sample_gaps[0].bridged, bridged);
            assert_eq!(
                history.continuous_coverage_since,
                Some(timestamp(if bridged { at } else { at + delay }))
            );
            assert_eq!(history.observed_reserve_days, Some(0.0));
            let stale = store
                .disk_reserve_history(at + delay + Duration::seconds(61))
                .unwrap()
                .with_daemon_start(&timestamp(at + delay + Duration::seconds(61)));
            assert_eq!(stale.observed_reserve_days, None);
            assert!(!stale.seven_day_reserve_met);
        }
    }

    #[test]
    fn overflowing_gap_evidence_restarts_coverage_before_overwriting() {
        let store = Store::open_in_memory().unwrap();
        let at = start();
        store
            .record_disk_reserve_sample(at, Some(110 << 30), true, None)
            .unwrap();
        let mut clock: DiskReserveClockV1 =
            serde_json::from_str(&store.get_daemon_setting(CLOCK_KEY).unwrap().unwrap()).unwrap();
        clock.gaps = vec![
            DiskReserveGapV1 {
                from: timestamp(at),
                to: timestamp(at),
                bridged: true,
            };
            DISK_HISTORY_GAPS
        ];
        store
            .set_daemon_setting(CLOCK_KEY, &serde_json::to_string(&clock).unwrap())
            .unwrap();
        store
            .record_disk_reserve_sample(at + Duration::seconds(30), Some(110 << 30), true, None)
            .unwrap();
        let history = store
            .disk_reserve_history(at + Duration::seconds(30))
            .unwrap();
        assert_eq!(history.sample_gaps.len(), DISK_HISTORY_GAPS);
        assert!(!history.sample_gaps.last().unwrap().bridged);
        assert_eq!(
            history.continuous_coverage_since,
            Some(timestamp(at + Duration::seconds(30)))
        );
        assert_eq!(history.observed_reserve_days, Some(0.0));
    }

    #[test]
    fn expiring_a_bridged_gap_of_the_running_interval_restarts_coverage() {
        // (coverage starts before the gap, so its expiry must restart coverage)
        for (coverage_before_gap, restarts) in [(true, true), (false, false)] {
            let store = Store::open_in_memory().unwrap();
            let at = start();
            store
                .record_disk_reserve_sample(at, Some(110 << 30), true, None)
                .unwrap();
            let gap = DiskReserveGapV1 {
                from: timestamp(at + Duration::seconds(10)),
                to: timestamp(at + Duration::seconds(40)),
                bridged: true,
            };
            let now = at + Duration::days(DISK_HISTORY_HOURS / 24 + 1);
            let last = timestamp(now - Duration::seconds(15));
            let since = if coverage_before_gap {
                timestamp(at)
            } else {
                timestamp(at + Duration::seconds(50))
            };
            let clock = DiskReserveClockV1 {
                last_sample_at: Some(last.clone()),
                last_disk_held_at: None,
                gaps: vec![gap],
            };
            store
                .set_daemon_setting(CLOCK_KEY, &serde_json::to_string(&clock).unwrap())
                .unwrap();
            store
                .conn
                .execute(
                    "UPDATE disk_reserve_state SET last_sample_at=?1,coverage_since=?2 WHERE id=1",
                    params![last, since],
                )
                .unwrap();
            store
                .record_disk_reserve_sample(now, Some(110 << 30), false, None)
                .unwrap();
            let history = store.disk_reserve_history(now).unwrap();
            assert!(history.sample_gaps.is_empty());
            if restarts {
                assert_eq!(history.continuous_coverage_since, Some(timestamp(now)));
                assert_eq!(history.observed_reserve_days, Some(0.0));
            } else {
                assert_eq!(history.continuous_coverage_since, Some(since));
            }
        }
    }

    #[test]
    fn seven_days_requires_continuous_samples_and_a_new_dip_resets_the_clock() {
        let store = Store::open_in_memory().unwrap();
        let at = start();
        // 15 seconds remains the production cadence; the allowed 60-second gap
        // keeps this deterministic clock simulation small.
        for minute in 0..=7 * 24 * 60 + 7 {
            store
                .record_disk_reserve_sample(
                    at + Duration::minutes(minute),
                    Some(100 << 30),
                    minute % (24 * 60) == 0,
                    None,
                )
                .unwrap();
            if minute == 7 * 24 * 60 {
                let history = store
                    .disk_reserve_history(at + Duration::minutes(minute))
                    .unwrap();
                assert!(!history.seven_day_reserve_met);
                assert_eq!(history.bridged_gap_count, 7);
                assert_eq!(history.bridged_unobserved_seconds, 420.0);
            }
        }
        let week = at + Duration::days(7) + Duration::minutes(7);
        let green = store.disk_reserve_history(week).unwrap();
        assert!(green.seven_day_reserve_met);
        assert_eq!(green.observed_reserve_days, Some(7.0));
        assert_eq!(green.days_since_last_dip, None, "no dip has been observed");
        store
            .record_disk_reserve_sample(week + Duration::seconds(15), Some(99 << 30), false, None)
            .unwrap();
        let dip = store
            .disk_reserve_history(week + Duration::seconds(15))
            .unwrap();
        assert!(!dip.seven_day_reserve_met);
        assert_eq!(dip.days_since_last_dip, Some(0.0));
    }

    #[test]
    fn telemetry_is_bounded_and_reopening_keeps_the_latest_dip_and_held_job() {
        let dir = rsid_store::test_support::disk_backed_tempdir("disk-reserve-history");
        let path = dir.path().join("history.db");
        let store = Store::open(&path).unwrap();
        let at = start();
        store
            .record_disk_reserve_sample(at, Some(99 << 30), true, None)
            .unwrap();
        for hour in 1..=DISK_HISTORY_HOURS {
            store
                .record_disk_reserve_sample(
                    at + Duration::hours(hour),
                    Some(110 << 30),
                    false,
                    None,
                )
                .unwrap();
        }
        let owner = Uuid::new_v4();
        let job = Uuid::from_u128(DISK_HISTORY_JOBS as u128 + 1);
        // A burst of older holds can overwrite the newest hold's ring slot;
        // its time remains in the independent durable checkpoint.
        store
            .record_disk_held_job(Uuid::new_v4(), owner, &hold(), at + Duration::seconds(3000))
            .unwrap();
        for number in 1..=DISK_HISTORY_JOBS + 1 {
            store
                .record_disk_held_job(
                    Uuid::from_u128(number as u128),
                    owner,
                    &hold(),
                    at + Duration::seconds(number),
                )
                .unwrap();
        }
        let count: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM disk_reserve_job_holds", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, DISK_HISTORY_JOBS);
        let hour_count: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM disk_reserve_hours", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(hour_count, DISK_HISTORY_HOURS);
        // An update keeps the first observation and the full physical/projection numbers.
        store
            .record_disk_held_job(job, owner, &hold(), at + Duration::seconds(2000))
            .unwrap();
        drop(store);
        let reopened = Store::open(&path).unwrap();
        let history = reopened
            .disk_reserve_history(at + Duration::hours(DISK_HISTORY_HOURS))
            .unwrap();
        assert_eq!(history.hourly_minima.len(), DISK_HISTORY_HOURS as usize);
        assert_eq!(history.last_dip_at, Some(timestamp(at)));
        assert_eq!(
            history.last_disk_held_at,
            Some(timestamp(at + Duration::seconds(3000)))
        );
        assert_eq!(
            history.days_since_last_dip, None,
            "the intervening samples had gaps"
        );
        let last = history.last_disk_held_job.unwrap();
        assert_eq!(last.job_id, job);
        assert_eq!(
            last.first_held_at,
            timestamp(at + Duration::seconds(DISK_HISTORY_JOBS + 1))
        );
        assert_eq!(last.last_held_at, timestamp(at + Duration::seconds(2000)));
        assert_eq!(last.hold, hold());
    }
}
