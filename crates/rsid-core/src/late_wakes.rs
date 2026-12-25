//! #1215: the bounded in-memory log of late-fired wakes and the live threshold.
//!
//! The scheduler calls [`record_if_late`] for each owner-timed wake it picks up;
//! `GetDaemonInfo` reads [`snapshot`]. The decision is the pure
//! `rsi_common::late_wakes::late_wake_secs`. The threshold is the operator
//! setting `late_wake_threshold_mins`, mirrored here by `set_threshold_mins` so
//! the scheduler (which holds no `RuntimeConfig`) reads it live. Nothing is
//! persisted: the log resets when the daemon restarts.

use chrono::{DateTime, SecondsFormat, Utc};
use rsi_common::late_wakes::{
    LATE_WAKE_LOG_CAPACITY, LATE_WAKE_THRESHOLD_MINS_DEFAULT, LateWakeV1, LateWakesV1,
    late_wake_secs,
};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, PoisonError};

static THRESHOLD_MINS: AtomicU32 = AtomicU32::new(LATE_WAKE_THRESHOLD_MINS_DEFAULT);
static LOG: Mutex<LateWakeLog> = Mutex::new(LateWakeLog::new());

/// Newest-last ring of the late wakes plus the all-time count.
#[derive(Debug)]
pub struct LateWakeLog {
    entries: VecDeque<LateWakeV1>,
    total: u64,
}

impl LateWakeLog {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: VecDeque::new(),
            total: 0,
        }
    }

    /// Keep the newest [`LATE_WAKE_LOG_CAPACITY`] records.
    pub fn push(&mut self, record: LateWakeV1) {
        if self.entries.len() >= LATE_WAKE_LOG_CAPACITY {
            self.entries.pop_front();
        }
        self.entries.push_back(record);
        self.total = self.total.saturating_add(1);
    }

    #[must_use]
    pub fn view(&self, threshold_mins: u32) -> LateWakesV1 {
        LateWakesV1 {
            threshold_mins,
            total: self.total,
            recent: self.entries.iter().rev().cloned().collect(),
        }
    }
}

impl Default for LateWakeLog {
    fn default() -> Self {
        Self::new()
    }
}

/// The live `late_wake_threshold_mins` (0 = recording off).
#[must_use]
pub fn threshold_mins() -> u32 {
    THRESHOLD_MINS.load(Ordering::Relaxed)
}

/// Mirror the operator setting (called when it is applied or restored).
pub fn set_threshold_mins(mins: u32) {
    THRESHOLD_MINS.store(mins, Ordering::Relaxed);
}

/// The record for a wake picked up at `fired` that was due at `scheduled`, when
/// it is more than `threshold_mins` late.
#[must_use]
pub fn late_record(
    job_id: &str,
    name: &str,
    wake_session_id: Option<&str>,
    scheduled: DateTime<Utc>,
    fired: DateTime<Utc>,
    threshold_mins: u32,
) -> Option<LateWakeV1> {
    late_wake_secs(scheduled, fired, threshold_mins).map(|late_secs| LateWakeV1 {
        job_id: job_id.to_owned(),
        name: name.to_owned(),
        wake_session_id: wake_session_id.map(str::to_owned),
        scheduled_at: scheduled.to_rfc3339_opts(SecondsFormat::Nanos, true),
        fired_at: fired.to_rfc3339_opts(SecondsFormat::Nanos, true),
        late_secs,
    })
}

/// Record the wake when it is late under the live threshold; true when it was.
pub fn record_if_late(
    job_id: &str,
    name: &str,
    wake_session_id: Option<&str>,
    scheduled: DateTime<Utc>,
    fired: DateTime<Utc>,
) -> bool {
    let Some(record) = late_record(
        job_id,
        name,
        wake_session_id,
        scheduled,
        fired,
        threshold_mins(),
    ) else {
        return false;
    };
    tracing::warn!(
        job_id,
        name,
        scheduled_at = %record.scheduled_at,
        fired_at = %record.fired_at,
        late_secs = record.late_secs,
        "wake fired late"
    );
    LOG.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(record);
    true
}

/// The `GetDaemonInfo` view under the live threshold.
#[must_use]
pub fn snapshot() -> LateWakesV1 {
    LOG.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .view(threshold_mins())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp(1_800_000_000 + secs, 0).expect("timestamp")
    }

    #[test]
    fn late_record_carries_both_times_and_the_lateness() {
        let record = late_record("j1", "hourly", Some("s1"), at(0), at(3600), 10).expect("late");
        assert_eq!(record.job_id, "j1");
        assert_eq!(record.wake_session_id.as_deref(), Some("s1"));
        assert_eq!(record.late_secs, 3600);
        assert_eq!(record.scheduled_at, "2027-01-15T08:00:00.000000000Z");
        assert_eq!(record.fired_at, "2027-01-15T09:00:00.000000000Z");
        assert!(late_record("j1", "hourly", None, at(0), at(600), 10).is_none());
        assert!(late_record("j1", "hourly", None, at(0), at(3600), 0).is_none());
    }

    #[test]
    fn log_keeps_the_newest_and_counts_all() {
        let mut log = LateWakeLog::new();
        let extra = 5usize;
        for i in 0..(LATE_WAKE_LOG_CAPACITY + extra) {
            let scheduled = at(0);
            let fired = at(3600 + i64::try_from(i).unwrap());
            log.push(late_record(&format!("j{i}"), "w", None, scheduled, fired, 10).unwrap());
        }
        let view = log.view(10);
        assert_eq!(view.threshold_mins, 10);
        assert_eq!(view.total, (LATE_WAKE_LOG_CAPACITY + extra) as u64);
        assert_eq!(view.recent.len(), LATE_WAKE_LOG_CAPACITY);
        assert_eq!(
            view.recent[0].job_id,
            format!("j{}", LATE_WAKE_LOG_CAPACITY + extra - 1)
        );
        assert_eq!(view.recent.last().unwrap().job_id, format!("j{extra}"));
    }

    /// The only test that touches the process-wide threshold and log.
    #[test]
    fn global_threshold_gates_recording_and_snapshot_reports_it() {
        set_threshold_mins(10);
        assert!(!record_if_late("g1", "early", None, at(0), at(300)));
        assert!(record_if_late("g2", "late", None, at(0), at(900)));
        set_threshold_mins(0);
        assert!(!record_if_late("g3", "off", None, at(0), at(9000)));
        let view = snapshot();
        assert_eq!(view.threshold_mins, 0);
        assert!(view.recent.iter().any(|r| r.job_id == "g2"));
        assert!(
            !view
                .recent
                .iter()
                .any(|r| r.job_id == "g1" || r.job_id == "g3")
        );
        set_threshold_mins(LATE_WAKE_THRESHOLD_MINS_DEFAULT);
    }
}
