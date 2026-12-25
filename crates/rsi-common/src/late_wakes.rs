//! #1215 (hub #6475, split from #1173): wakes that fire late.
//!
//! A host idle sleep delayed hourly resume wakes by 30 minutes to two hours.
//! The scheduler compares each owner-timed wake's stored `next_fire_at` with the
//! moment it picks the wake up; a wake more than the operator threshold late is
//! recorded with both times in a bounded in-memory log that `GetDaemonInfo`
//! reads (`hub.late_wakes`). This module is the portable, pure half: the
//! lateness decision and the wire types. The log is `rsid_core::late_wakes`.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Default of the operator setting `late_wake_threshold_mins`.
pub const LATE_WAKE_THRESHOLD_MINS_DEFAULT: u32 = 10;
/// Upper bound of `late_wake_threshold_mins` (one day).
pub const LATE_WAKE_THRESHOLD_MINS_MAX: u32 = 1440;
/// Late wakes the in-memory log keeps (the newest win).
pub const LATE_WAKE_LOG_CAPACITY: usize = 32;

/// How many whole seconds `fired` is past `scheduled`, when that is MORE than
/// `threshold_mins` minutes. `threshold_mins == 0` turns recording off; a wake
/// at or under the threshold, on time or early is `None`.
#[must_use]
pub fn late_wake_secs(
    scheduled: DateTime<Utc>,
    fired: DateTime<Utc>,
    threshold_mins: u32,
) -> Option<i64> {
    if threshold_mins == 0 {
        return None;
    }
    let late = (fired - scheduled).num_seconds();
    (late > i64::from(threshold_mins) * 60).then_some(late)
}

/// One late-fired wake: both times and the lateness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LateWakeV1 {
    /// The scheduled job (wake) id.
    pub job_id: String,
    pub name: String,
    /// The session the wake resumes, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_session_id: Option<String>,
    /// The time the owner set (`next_fire_at`), RFC3339 with nanoseconds.
    pub scheduled_at: String,
    /// When the scheduler picked it up, RFC3339 with nanoseconds.
    pub fired_at: String,
    pub late_secs: i64,
}

/// The live state on `GetDaemonInfo` (absent from older daemons). Resets when
/// the daemon restarts: the log is in memory by design (no migration).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LateWakesV1 {
    /// The operator setting `late_wake_threshold_mins` (0 = recording off).
    pub threshold_mins: u32,
    /// Late wakes recorded since the daemon started (may exceed `recent`).
    pub total: u64,
    /// The newest [`LATE_WAKE_LOG_CAPACITY`] records, newest first.
    pub recent: Vec<LateWakeV1>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp(1_800_000_000 + secs, 0).expect("timestamp")
    }

    #[test]
    fn lateness_decision_table() {
        // (name, scheduled, fired, threshold_mins, expected)
        let table: &[(&str, i64, i64, u32, Option<i64>)] = &[
            ("on time", 0, 0, 10, None),
            ("early", 0, -30, 10, None),
            ("a tick late", 0, 5, 10, None),
            ("exactly at the threshold", 0, 600, 10, None),
            ("one second over", 0, 601, 10, Some(601)),
            ("an hour late", 0, 3600, 10, Some(3600)),
            ("off records nothing", 0, 7200, 0, None),
            ("one minute threshold", 0, 61, 1, Some(61)),
            (
                "max threshold not reached",
                0,
                86_400,
                LATE_WAKE_THRESHOLD_MINS_MAX,
                None,
            ),
            (
                "max threshold passed",
                0,
                86_401,
                LATE_WAKE_THRESHOLD_MINS_MAX,
                Some(86_401),
            ),
        ];
        for (name, scheduled, fired, threshold, expected) in table {
            assert_eq!(
                late_wake_secs(at(*scheduled), at(*fired), *threshold),
                *expected,
                "{name}"
            );
        }
    }

    #[test]
    fn sub_second_lateness_truncates_to_whole_seconds() {
        let scheduled = at(0);
        let fired = scheduled + chrono::Duration::milliseconds(600_999);
        // 600.999 s truncates to 600 s: not over a 10 minute threshold.
        assert_eq!(late_wake_secs(scheduled, fired, 10), None);
    }
}
