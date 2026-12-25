// #7712: the cloud QA lane breaker. The lane state is derived from the settled QA sweeps alone, so it needs no table and survives restarts.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::agent_jobs::{
    AgentJobV1, JOB_CANCELLED, JOB_HOST_RESTARTED, JOB_INTERRUPTED_BY_DEPLOY, JobParams, JobState,
    SweepLane, SweepVerdict,
};

pub const SPOT_PRICE_ABOVE_CAP: &str = "spot_price_above_cap";
pub const CLOUD_APPLY_FAILED: &str = "cloud_apply_failed";
pub const SWEEP_VERDICT_MISSING: &str = "sweep_verdict_missing";
pub const JOB_LOST: &str = "job_lost";

pub const REASON_SPOT_PRICE_ABOVE_CAP: &str = SPOT_PRICE_ABOVE_CAP;
pub const REASON_REPEATED_FAILURE: &str = "repeated_failure";
pub const REASON_NO_VERDICT: &str = "no_verdict";

pub const REPEATED_FAILURE_LIMIT: usize = 6;
pub const PROBE_INTERVAL_HOURS: i64 = 24;
pub const HISTORY_LIMIT: usize = 256;

pub const NO_VERDICT_HOURS_KEY: &str = "cloud_qa_no_verdict_hours";
pub const NO_VERDICT_HOURS_DEFAULT: u32 = 24;
pub const NO_VERDICT_HOURS_MIN: u32 = 6;
pub const NO_VERDICT_HOURS_MAX: u32 = 168;

#[must_use]
pub const fn is_valid_no_verdict_hours(hours: u64) -> bool {
    hours == 0 || (hours >= NO_VERDICT_HOURS_MIN as u64 && hours <= NO_VERDICT_HOURS_MAX as u64)
}

const STOPPED_AFTER_START: &[&str] =
    &[JOB_CANCELLED, JOB_INTERRUPTED_BY_DEPLOY, JOB_HOST_RESTARTED];

const NOT_A_LANE_FAILURE: &[&str] = &[
    JOB_CANCELLED,
    JOB_INTERRUPTED_BY_DEPLOY,
    JOB_HOST_RESTARTED,
    "cloud_gate_busy",
    "sweep_sha_not_rolling_tip",
    "sweep_sha_not_on_rolling",
    "sweep_sha_too_far_behind",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudQaLaneSuspensionV1 {
    pub reason: String,
    pub failure: String,
    pub failures: u32,
    pub first_failure_at: String,
    pub last_job_id: Uuid,
    pub last_attempt_at: String,
    #[serde(default)]
    pub last_verdict_at: Option<String>,
    pub next_probe_at: String,
    pub probe_due: bool,
}

impl CloudQaLaneSuspensionV1 {
    #[must_use]
    pub fn summary(&self) -> String {
        format!(
            "{} (failure {} x{} since {}; last job {} at {}; last verdict {}; {})",
            self.reason,
            self.failure,
            self.failures,
            self.first_failure_at,
            self.last_job_id,
            self.last_attempt_at,
            self.last_verdict_at.as_deref().unwrap_or("none in history"),
            if self.probe_due {
                "daily probe due now".to_owned()
            } else {
                format!("next probe {}", self.next_probe_at)
            },
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloudQaLaneState {
    Armed,
    Suspended(CloudQaLaneSuspensionV1),
}

impl CloudQaLaneState {
    #[must_use]
    pub fn suspension(&self) -> Option<&CloudQaLaneSuspensionV1> {
        match self {
            Self::Armed => None,
            Self::Suspended(suspension) => Some(suspension),
        }
    }

    #[must_use]
    pub fn admits_a_start(&self) -> bool {
        self.suspension()
            .is_none_or(|suspension| suspension.probe_due)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    Verdict,
    Failure(String),
    NotALaneFailure,
    StartedThenStopped,
}

fn settled_at(job: &AgentJobV1) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(job.finished_at.as_deref().unwrap_or(&job.created_at))
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

fn qa_outcome(job: &AgentJobV1) -> Option<Outcome> {
    let JobParams::CloudSweep(params) = &job.params else {
        return None;
    };
    if params.lane != SweepLane::Qa
        || !matches!(
            job.state,
            JobState::Succeeded | JobState::Failed | JobState::Lost
        )
    {
        return None;
    }
    let result = job.result.as_ref();
    let verdict = result
        .and_then(|result| result.sweep.as_ref())
        .filter(|sweep| sweep.sha == params.sha)
        .map(|sweep| sweep.verdict);
    if matches!(verdict, Some(SweepVerdict::Green | SweepVerdict::Red)) {
        return Some(Outcome::Verdict);
    }
    let refusal = result.and_then(|result| result.refusal.as_deref());
    if let Some(code) = refusal
        && NOT_A_LANE_FAILURE.contains(&code)
    {
        let stopped_after_start = STOPPED_AFTER_START.contains(&code) && job.started_at.is_some();
        return Some(if stopped_after_start {
            Outcome::StartedThenStopped
        } else {
            Outcome::NotALaneFailure
        });
    }
    let code = refusal.unwrap_or(if job.state == JobState::Lost {
        JOB_LOST
    } else {
        SWEEP_VERDICT_MISSING
    });
    Some(Outcome::Failure(code.to_owned()))
}

#[must_use]
pub fn lane_state(
    jobs: &[AgentJobV1],
    no_verdict_hours: u32,
    now: DateTime<Utc>,
) -> CloudQaLaneState {
    let mut attempts: Vec<(DateTime<Utc>, Uuid, Outcome)> = jobs
        .iter()
        .filter_map(|job| Some((settled_at(job)?, job.id, qa_outcome(job)?)))
        .collect();
    attempts.sort_by(|a, b| b.0.cmp(&a.0));
    let last_verdict_at = attempts
        .iter()
        .find(|(_, _, outcome)| *outcome == Outcome::Verdict)
        .map(|(at, _, _)| *at);
    let failures: Vec<(DateTime<Utc>, Uuid, &str)> = attempts
        .iter()
        .take_while(|(_, _, outcome)| *outcome != Outcome::Verdict)
        .filter_map(|(at, id, outcome)| match outcome {
            Outcome::Failure(code) => Some((*at, *id, code.as_str())),
            _ => None,
        })
        .collect();
    let (Some(&(newest_at, newest_job, failure)), Some(&(oldest_at, _, _))) =
        (failures.first(), failures.last())
    else {
        return CloudQaLaneState::Armed;
    };
    let repeated = failures.len() >= REPEATED_FAILURE_LIMIT
        && failures[..REPEATED_FAILURE_LIMIT]
            .iter()
            .all(|(_, _, code)| *code == failure);
    let reason = if failure == SPOT_PRICE_ABOVE_CAP {
        REASON_SPOT_PRICE_ABOVE_CAP
    } else if repeated {
        REASON_REPEATED_FAILURE
    } else if no_verdict_hours > 0
        && now - oldest_at >= Duration::hours(i64::from(no_verdict_hours))
    {
        REASON_NO_VERDICT
    } else {
        return CloudQaLaneState::Armed;
    };
    let newest_probe_at = attempts
        .iter()
        .take_while(|(_, _, outcome)| *outcome != Outcome::Verdict)
        .filter(|(_, _, outcome)| *outcome == Outcome::StartedThenStopped)
        .map(|(at, _, _)| *at)
        .fold(newest_at, DateTime::max);
    let next_probe_at = newest_probe_at + Duration::hours(PROBE_INTERVAL_HOURS);
    let stamp = |at: DateTime<Utc>| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    CloudQaLaneState::Suspended(CloudQaLaneSuspensionV1 {
        reason: reason.to_owned(),
        failure: failure.to_owned(),
        failures: u32::try_from(failures.len()).unwrap_or(u32::MAX),
        first_failure_at: stamp(oldest_at),
        last_job_id: newest_job,
        last_attempt_at: stamp(newest_at),
        last_verdict_at: last_verdict_at.map(stamp),
        next_probe_at: stamp(next_probe_at),
        probe_due: now >= next_probe_at,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::agent_jobs::{
        AgentJobResultV1, CloudSweepJobParams, CloudSweepResultV1, JobKind, JobWake,
    };

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn t0() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-11-24T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn sweep(
        at: DateTime<Utc>,
        lane: SweepLane,
        refusal: Option<&str>,
        verdict: SweepVerdict,
    ) -> AgentJobV1 {
        let stamp = at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        AgentJobV1 {
            id: Uuid::new_v4(),
            kind: JobKind::CloudSweep,
            name: None,
            state: if verdict == SweepVerdict::Green {
                JobState::Succeeded
            } else {
                JobState::Failed
            },
            owner_session_id: Uuid::new_v4(),
            unit_name: "seed-job-x".into(),
            cwd: "/repo".into(),
            log_path: "/jobs/x.log".into(),
            params: JobParams::CloudSweep(CloudSweepJobParams {
                sha: SHA.into(),
                lane,
                base: None,
                caps: None,
                tool: None,
            }),
            exit_code: Some(1),
            result: Some(AgentJobResultV1 {
                refusal: refusal.map(str::to_owned),
                sweep: Some(CloudSweepResultV1 {
                    verdict,
                    sha: SHA.into(),
                    results_dir: "/results".into(),
                    new_failures: Vec::new(),
                    known_failures: Vec::new(),
                    failing_tests_omitted: 0,
                    build: None,
                    scoped: None,
                }),
                ..AgentJobResultV1::default()
            }),
            created_at: stamp.clone(),
            started_at: Some(stamp.clone()),
            finished_at: Some(stamp),
            held: None,
            hold: None,
            wake: JobWake::None,
        }
    }

    fn failed(at: DateTime<Utc>, code: &str) -> AgentJobV1 {
        sweep(at, SweepLane::Qa, Some(code), SweepVerdict::Incomplete)
    }

    fn green(at: DateTime<Utc>) -> AgentJobV1 {
        sweep(at, SweepLane::Qa, None, SweepVerdict::Green)
    }

    fn hours(n: i64) -> Duration {
        Duration::hours(n)
    }

    #[test]
    fn a_spot_price_refusal_suspends_on_its_first_failure_and_a_daily_probe_rearms_the_lane() {
        let spot = failed(t0(), SPOT_PRICE_ABOVE_CAP);
        let history = vec![green(t0() - hours(5)), spot.clone()];
        let state = lane_state(&history, 24, t0() + hours(1));
        let suspension = state.suspension().unwrap();
        assert_eq!(suspension.reason, REASON_SPOT_PRICE_ABOVE_CAP);
        assert_eq!(suspension.failure, SPOT_PRICE_ABOVE_CAP);
        assert_eq!(suspension.failures, 1);
        assert_eq!(suspension.last_job_id, spot.id);
        assert_eq!(suspension.next_probe_at, "2026-11-25T00:00:00Z");
        assert!(!state.admits_a_start());

        let due = lane_state(&history, 24, t0() + hours(24));
        assert!(due.suspension().unwrap().probe_due);
        assert!(due.admits_a_start());

        let mut failed_probe = history.clone();
        failed_probe.push(failed(t0() + hours(24), SPOT_PRICE_ABOVE_CAP));
        let again = lane_state(&failed_probe, 24, t0() + hours(25));
        assert_eq!(again.suspension().unwrap().failures, 2);
        assert!(!again.admits_a_start());

        let mut passed_probe = history;
        passed_probe.push(sweep(
            t0() + hours(24),
            SweepLane::Qa,
            None,
            SweepVerdict::Red,
        ));
        assert_eq!(
            lane_state(&passed_probe, 24, t0() + hours(25)),
            CloudQaLaneState::Armed
        );
    }

    #[test]
    fn a_probe_that_started_and_was_stopped_counts_against_the_day_but_a_pre_start_refusal_does_not()
     {
        let spot = failed(t0(), SPOT_PRICE_ABOVE_CAP);
        for code in [JOB_CANCELLED, JOB_INTERRUPTED_BY_DEPLOY, JOB_HOST_RESTARTED] {
            let history = vec![spot.clone(), failed(t0() + hours(24), code)];
            let state = lane_state(&history, 24, t0() + hours(25));
            let suspension = state.suspension().unwrap();
            assert!(!suspension.probe_due, "{code}");
            assert!(!state.admits_a_start(), "{code}");
            assert_eq!(suspension.next_probe_at, "2026-11-26T00:00:00Z", "{code}");
            assert_eq!(suspension.last_job_id, spot.id, "{code}");
            assert!(lane_state(&history, 24, t0() + hours(48)).admits_a_start());
        }
        let mut never_started = failed(t0() + hours(24), JOB_CANCELLED);
        never_started.started_at = None;
        let state = lane_state(&[spot.clone(), never_started], 24, t0() + hours(25));
        assert!(state.admits_a_start());
        let gate_busy = failed(t0() + hours(24), "cloud_gate_busy");
        let state = lane_state(&[spot, gate_busy], 24, t0() + hours(25));
        assert!(state.admits_a_start());
    }

    #[test]
    fn six_identical_typed_failures_in_a_row_suspend_and_five_or_a_mixed_run_do_not() {
        let run = |codes: &[&str]| -> Vec<AgentJobV1> {
            codes
                .iter()
                .enumerate()
                .map(|(n, code)| failed(t0() + Duration::minutes(i64::try_from(n).unwrap()), code))
                .collect()
        };
        let now = t0() + hours(1);
        let five = run(&[CLOUD_APPLY_FAILED; 5]);
        assert_eq!(lane_state(&five, 24, now), CloudQaLaneState::Armed);
        let six = run(&[CLOUD_APPLY_FAILED; 6]);
        let suspension = lane_state(&six, 24, now).suspension().cloned().unwrap();
        assert_eq!(suspension.reason, REASON_REPEATED_FAILURE);
        assert_eq!(suspension.failure, CLOUD_APPLY_FAILED);
        let mixed = run(&[
            CLOUD_APPLY_FAILED,
            CLOUD_APPLY_FAILED,
            "spot_interrupted",
            CLOUD_APPLY_FAILED,
            CLOUD_APPLY_FAILED,
            CLOUD_APPLY_FAILED,
        ]);
        assert_eq!(lane_state(&mixed, 24, now), CloudQaLaneState::Armed);
        let mut interrupted = run(&[CLOUD_APPLY_FAILED; 6]);
        interrupted.push(failed(t0() + hours(1), JOB_CANCELLED));
        assert_eq!(
            lane_state(&interrupted, 24, now)
                .suspension()
                .unwrap()
                .reason,
            REASON_REPEATED_FAILURE
        );
    }

    #[test]
    fn failures_without_a_verdict_for_the_operator_window_suspend_and_zero_turns_that_rule_off() {
        let history = vec![
            green(t0() - hours(48)),
            failed(t0(), SWEEP_VERDICT_MISSING),
            failed(t0() + hours(10), "spot_interrupted"),
        ];
        assert_eq!(
            lane_state(&history, 24, t0() + hours(23)),
            CloudQaLaneState::Armed
        );
        let suspension = lane_state(&history, 24, t0() + hours(24))
            .suspension()
            .cloned()
            .unwrap();
        assert_eq!(suspension.reason, REASON_NO_VERDICT);
        assert_eq!(suspension.failure, "spot_interrupted");
        assert_eq!(suspension.failures, 2);
        assert_eq!(
            suspension.last_verdict_at.as_deref(),
            Some("2026-11-22T00:00:00Z")
        );
        assert_eq!(
            lane_state(&history, 0, t0() + hours(100)),
            CloudQaLaneState::Armed
        );
    }

    #[test]
    fn only_settled_qa_lane_sweeps_count() {
        let mut build = sweep(
            t0(),
            SweepLane::Build,
            Some(SPOT_PRICE_ABOVE_CAP),
            SweepVerdict::Incomplete,
        );
        build.params = JobParams::CloudSweep(CloudSweepJobParams {
            sha: SHA.into(),
            lane: SweepLane::Build,
            base: None,
            caps: None,
            tool: None,
        });
        let mut running = failed(t0(), SPOT_PRICE_ABOVE_CAP);
        running.state = JobState::Running;
        assert_eq!(
            lane_state(&[build, running], 24, t0() + hours(1)),
            CloudQaLaneState::Armed
        );
        let mut lost = failed(t0(), SPOT_PRICE_ABOVE_CAP);
        lost.state = JobState::Lost;
        lost.result = None;
        let state = lane_state(&[lost], 1, t0() + hours(30));
        assert_eq!(state.suspension().unwrap().failure, JOB_LOST);
    }

    #[test]
    fn the_window_setting_range_is_zero_or_six_to_a_week() {
        assert!(is_valid_no_verdict_hours(0));
        assert!(is_valid_no_verdict_hours(6));
        assert!(is_valid_no_verdict_hours(24));
        assert!(is_valid_no_verdict_hours(168));
        assert!(!is_valid_no_verdict_hours(5));
        assert!(!is_valid_no_verdict_hours(169));
    }
}
