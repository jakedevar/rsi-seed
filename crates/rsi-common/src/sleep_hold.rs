//! #1173 (hub #6175): when the daemon must keep its host awake.
//!
//! On macOS host idle sleep delayed hourly resume wakes by 30 minutes to two
//! hours overnight and killed running workers mid-turn. While work is pending
//! the daemon holds ONE `PreventUserIdleSystemSleep` assertion and releases it
//! when none is. This module is the portable, pure half: the decision from the
//! three facts the hub invariant names and the live state the operator reads
//! on `GetDaemonInfo`. The holder itself is `rsid_core::sleep_assertion`; the
//! loop that samples the facts is `rsid::sleep_hold`.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

/// Default of the operator setting `sleep_hold_wake_horizon_secs`: an enabled
/// wake due within this many seconds keeps the host awake.
pub const SLEEP_HOLD_WAKE_HORIZON_SECS_DEFAULT: u32 = 3600;
/// Upper bound of `sleep_hold_wake_horizon_secs` (one day).
pub const SLEEP_HOLD_WAKE_HORIZON_SECS_MAX: u32 = 86_400;

/// What the daemon observed in one sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SleepHoldInputs {
    /// Sessions in a running (or starting) status.
    pub running_sessions: u32,
    /// Daemon jobs in the `running` state.
    pub running_jobs: u32,
    /// Earliest `next_fire_at` among enabled wakes; `None` when none is armed.
    pub next_wake_at: Option<DateTime<Utc>>,
}

impl SleepHoldInputs {
    /// Build the facts from the store's raw rows: the two counts and every
    /// enabled wake's `next_fire_at` text. The earliest parseable time wins; a
    /// corrupt row is skipped so it cannot drop the hold of the others (#1217).
    pub fn from_rows(
        sessions: i64,
        jobs: i64,
        wake_times: impl IntoIterator<Item = String>,
    ) -> Self {
        Self {
            running_sessions: u32::try_from(sessions).unwrap_or(u32::MAX),
            running_jobs: u32::try_from(jobs).unwrap_or(u32::MAX),
            next_wake_at: wake_times
                .into_iter()
                .filter_map(|text| DateTime::parse_from_rfc3339(&text).ok())
                .map(|at| at.with_timezone(&Utc))
                .min(),
        }
    }
}

/// Why the host is held awake, most specific cause first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SleepHoldReason {
    RunningSession,
    RunningJob,
    WakeDue,
}

impl SleepHoldReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RunningSession => "running_session",
            Self::RunningJob => "running_job",
            Self::WakeDue => "wake_due",
        }
    }
}

/// Hold the assertion (with the reason) or release it.
///
/// Holds while the setting is on and any session runs, any job runs, or an
/// enabled wake is due at or before `now + horizon_secs` (an overdue wake is
/// due). Off, or nothing pending, releases.
#[must_use]
pub fn decide_sleep_hold(
    enabled: bool,
    inputs: &SleepHoldInputs,
    now: DateTime<Utc>,
    horizon_secs: u32,
) -> Option<SleepHoldReason> {
    if !enabled {
        return None;
    }
    if inputs.running_sessions > 0 {
        return Some(SleepHoldReason::RunningSession);
    }
    if inputs.running_jobs > 0 {
        return Some(SleepHoldReason::RunningJob);
    }
    let horizon = Duration::seconds(i64::from(horizon_secs));
    match inputs.next_wake_at {
        Some(at) if at <= now + horizon => Some(SleepHoldReason::WakeDue),
        _ => None,
    }
}

/// The live state on `GetDaemonInfo` (absent from older daemons).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SleepHoldV1 {
    /// Whether this build can hold a sleep assertion (macOS only).
    pub supported: bool,
    /// The operator setting `sleep_hold_enabled`.
    pub enabled: bool,
    /// Whether the assertion is held now.
    pub held: bool,
    /// Why it is held (`running_session`, `running_job`, `wake_due`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// When the current hold began, RFC3339 with nanoseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_since: Option<String>,
    /// The OS refused the assertion; logged once, work is never blocked.
    #[serde(default)]
    pub assertion_failed: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp(1_800_000_000 + secs, 0).expect("timestamp")
    }

    fn inputs(sessions: u32, jobs: u32, wake: Option<i64>) -> SleepHoldInputs {
        SleepHoldInputs {
            running_sessions: sessions,
            running_jobs: jobs,
            next_wake_at: wake.map(at),
        }
    }

    #[test]
    fn decision_table() {
        use SleepHoldReason::{RunningJob, RunningSession, WakeDue};
        let now = at(0);
        let table: &[(&str, bool, SleepHoldInputs, u32, Option<SleepHoldReason>)] = &[
            ("idle", true, inputs(0, 0, None), 3600, None),
            (
                "session",
                true,
                inputs(1, 0, None),
                3600,
                Some(RunningSession),
            ),
            ("job", true, inputs(0, 2, None), 3600, Some(RunningJob)),
            (
                "session wins",
                true,
                inputs(3, 3, Some(10)),
                3600,
                Some(RunningSession),
            ),
            (
                "wake inside horizon",
                true,
                inputs(0, 0, Some(1800)),
                3600,
                Some(WakeDue),
            ),
            (
                "wake at horizon edge",
                true,
                inputs(0, 0, Some(3600)),
                3600,
                Some(WakeDue),
            ),
            (
                "wake past horizon",
                true,
                inputs(0, 0, Some(3601)),
                3600,
                None,
            ),
            (
                "overdue wake",
                true,
                inputs(0, 0, Some(-5400)),
                3600,
                Some(WakeDue),
            ),
            (
                "zero horizon, future wake",
                true,
                inputs(0, 0, Some(1)),
                0,
                None,
            ),
            (
                "zero horizon, due now",
                true,
                inputs(0, 0, Some(0)),
                0,
                Some(WakeDue),
            ),
            (
                "wider horizon reaches wake",
                true,
                inputs(0, 0, Some(7200)),
                14_400,
                Some(WakeDue),
            ),
            (
                "disabled with session",
                false,
                inputs(1, 1, Some(0)),
                3600,
                None,
            ),
        ];
        for (name, enabled, facts, horizon, want) in table {
            assert_eq!(
                decide_sleep_hold(*enabled, facts, now, *horizon),
                *want,
                "{name}"
            );
        }
    }

    #[test]
    fn live_state_round_trips_and_omits_empty_fields() {
        let state = SleepHoldV1 {
            supported: true,
            enabled: true,
            held: false,
            reason: None,
            held_since: None,
            assertion_failed: false,
        };
        let json = serde_json::to_value(&state).unwrap();
        assert!(json.get("reason").is_none());
        assert_eq!(serde_json::from_value::<SleepHoldV1>(json).unwrap(), state);
    }
}
