//! Bounded observations for the Option A seven-day disk-reserve clock (#5645).

use chrono::Timelike;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const DISK_RESERVE_BYTES: u64 = 100 * 1_073_741_824;
pub const DISK_HISTORY_HOURS: i64 = 24 * 30;
pub const DISK_HISTORY_JOBS: i64 = 1024;
/// A 15-second sampler tolerates a sub-minute deploy, never a longer outage.
pub const DISK_SAMPLE_MAX_GAP_SECONDS: i64 = 60;
pub const DISK_HISTORY_GAPS: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskReserveGapV1 {
    pub from: String,
    pub to: String,
    pub bridged: bool,
}

/// Internal telemetry checkpoint, persisted atomically with the sample/hold.
/// This is runtime state, not an operator setting. Missing means legacy data.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiskReserveClockV1 {
    pub last_sample_at: Option<String>,
    pub last_disk_held_at: Option<String>,
    pub gaps: Vec<DiskReserveGapV1>,
}

#[derive(Deserialize)]
struct DiskSampleCheckpoint {
    last: Option<String>,
    since: Option<String>,
    free: Option<u64>,
    clock: Option<DiskReserveClockV1>,
}

pub struct DiskReserveSampleV1 {
    pub hour_slot: i64,
    pub hour_start: String,
    pub reset_coverage: bool,
    pub coverage_gap: bool,
    pub clock_json: String,
}

impl DiskReserveSampleV1 {
    /// Prepare an atomic sample update without depending on its storage engine.
    pub fn from_checkpoint(
        checkpoint: &str,
        now: chrono::DateTime<chrono::Utc>,
        free: Option<u64>,
        restarted: bool,
    ) -> Result<Self, String> {
        let DiskSampleCheckpoint {
            last,
            since,
            free: previous_free,
            clock,
        } = serde_json::from_str(checkpoint).map_err(|error| error.to_string())?;
        let checkpoint_matches = clock
            .as_ref()
            .is_none_or(|clock| clock.last_sample_at == last);
        let mut clock = clock.unwrap_or_default();
        let mut reset =
            disk_sample_gap(last.as_deref(), since.is_some(), now)? || !checkpoint_matches;
        let coverage_gap = restarted || reset;
        let at = disk_timestamp(now);
        let oldest = disk_timestamp(now - chrono::Duration::hours(DISK_HISTORY_HOURS));
        // A bridged gap inside the running coverage interval is a deduction
        // that expiry would silently credit back; restart coverage instead.
        // Compared as canonical timestamps, like the retention cut below.
        reset |= since.as_deref().is_some_and(|since| {
            clock
                .gaps
                .iter()
                .any(|gap| gap.bridged && gap.to < oldest && gap.to.as_str() > since)
        });
        clock.gaps.retain(|gap| gap.to >= oldest);
        if let Some(free) = free {
            reset |= free < DISK_RESERVE_BYTES
                || (restarted && previous_free.is_none_or(|bytes| bytes < DISK_RESERVE_BYTES));
            if let Some(last) = last.filter(|_| coverage_gap) {
                if clock.gaps.len() >= DISK_HISTORY_GAPS {
                    // Losing audit evidence cannot leave a seven-day claim intact.
                    reset = true;
                    clock.gaps.remove(0);
                }
                clock.gaps.push(DiskReserveGapV1 {
                    from: last,
                    to: at.clone(),
                    bridged: !reset,
                });
            }
            clock.last_sample_at = Some(at);
        }
        Ok(Self {
            hour_slot: now
                .timestamp()
                .div_euclid(3600)
                .rem_euclid(DISK_HISTORY_HOURS),
            hour_start: disk_timestamp(disk_hour_start(now)),
            reset_coverage: reset,
            coverage_gap,
            clock_json: serde_json::to_string(&clock).map_err(|error| error.to_string())?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskHourV1 {
    pub hour_start: String,
    pub first_sample_at: String,
    pub last_sample_at: String,
    pub minimum_free_bytes: u64,
    pub sample_count: u64,
    pub coverage_gap: bool,
}

/// Install-local filesystem journal state, projected beside the legacy series.
#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct DiskFilesystemStateV1 {
    pub filesystem_id: u64,
    pub paths: Vec<String>,
    pub last: Option<String>,
    pub since: Option<String>,
    pub dip: Option<String>,
    pub free: Option<u64>,
    pub hours: Vec<DiskHourV1>,
    pub clock: DiskReserveClockV1,
    pub held: Option<DiskHeldJobV1>,
    pub quarantine: Option<u64>,
    pub complete: u8,
    pub quarantine_at: Option<String>,
    // A missed journal update cannot inherit coverage across a legacy hold.
    pub legacy_hold_at: Option<String>,
    /// A path past the label cap was sampled here but could not be labelled,
    /// so a later failure on it cannot be matched by name and must invalidate
    /// this identity's coverage conservatively. Cleared only by retirement.
    pub paths_overflowed: bool,
}

/// Fixed-size evidence that the 32-identity journal evicted a device. An
/// evicted identity's clock is discarded, never inherited by its replacement.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiskFilesystemOverflowV1 {
    pub evicted_identities: u64,
    pub last_evicted_filesystem_id: Option<u64>,
    pub last_evicted_at: Option<String>,
}

impl DiskFilesystemStateV1 {
    pub fn reset_coverage(&mut self) {
        self.since = None;
        self.free = None;
    }

    pub fn record_sample(
        &mut self,
        path: String,
        now: chrono::DateTime<chrono::Utc>,
        free: Option<u64>,
        restarted: bool,
    ) -> Result<(), String> {
        // Labels are bounded display metadata; the caller already identified
        // this filesystem, so even unlabelled samples must update its clock.
        // Keep the overflow marker so unmatched probe failures break coverage.
        if path.len() > 1024 || (!self.paths.contains(&path) && self.paths.len() >= 16) {
            self.paths_overflowed = true;
        } else if !self.paths.contains(&path) {
            self.paths.push(path);
        }
        let sample = DiskReserveSampleV1::from_checkpoint(
            &serde_json::to_string(self).map_err(|error| error.to_string())?,
            now,
            free,
            restarted,
        )?;
        let at = disk_timestamp(now);
        if let Some(bytes) = free {
            let hour = DiskHourV1 {
                hour_start: sample.hour_start.clone(),
                first_sample_at: at.clone(),
                last_sample_at: at.clone(),
                minimum_free_bytes: bytes,
                sample_count: 1,
                coverage_gap: sample.coverage_gap,
            };
            if let Some(old) = self
                .hours
                .iter_mut()
                .find(|old| old.hour_start == hour.hour_start)
            {
                old.last_sample_at = at.clone();
                old.minimum_free_bytes = old.minimum_free_bytes.min(bytes);
                old.sample_count = old.sample_count.saturating_add(1);
                old.coverage_gap |= hour.coverage_gap;
            } else {
                self.hours.push(hour);
            }
            self.hours.retain(|hour| {
                hour.hour_start
                    >= disk_timestamp(
                        disk_hour_start(now) - chrono::Duration::hours(DISK_HISTORY_HOURS - 1),
                    )
            });
            if self.hours.len() > 720 {
                self.hours.remove(0);
            }
            self.last = Some(at.clone());
            if sample.reset_coverage {
                self.since = Some(at.clone());
            }
            if bytes < DISK_RESERVE_BYTES {
                self.dip = Some(at);
            }
        } else {
            self.since = None;
        }
        self.free = free;
        self.clock = serde_json::from_str(&sample.clock_json).map_err(|error| error.to_string())?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskHeldJobV1 {
    pub job_id: Uuid,
    pub owner_session_id: Uuid,
    pub first_held_at: String,
    pub last_held_at: String,
    pub hold: crate::agent_jobs::JobHoldV1,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiskReserveHistoryV1 {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub filesystem: String,
    /// Independent clocks. Capacity on different filesystems is never summed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filesystems: Vec<DiskFilesystemHistoryV1>,
    /// Present once the bounded journal has evicted a device; absent means none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filesystem_overflow: Option<DiskFilesystemOverflowV1>,
    pub reserve_bytes: u64,
    pub sample_max_gap_seconds: i64,
    pub last_sample_at: Option<String>,
    pub continuous_coverage_since: Option<String>,
    pub last_dip_at: Option<String>,
    /// Unknown if no dip was sampled or coverage since that dip is incomplete.
    pub days_since_last_dip: Option<f64>,
    /// Time above reserve since the latest dip, hold or coverage break, minus
    /// bridged intervals. Unknown when sampling is stale; never credits now-last.
    pub observed_reserve_days: Option<f64>,
    #[serde(default)]
    pub bridged_gap_count: u64,
    /// Unobserved seconds deducted from the current reserve interval.
    #[serde(default)]
    pub bridged_unobserved_seconds: f64,
    /// Total duration of all retained gaps, including breaks in coverage.
    #[serde(default)]
    pub unobserved_seconds: f64,
    /// Recent restart/coverage gaps, oldest first (30 days, at most 1024).
    /// Filling the ring, or aging out a bridged gap of the running coverage
    /// interval, restarts coverage before any evidence is dropped.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sample_gaps: Vec<DiskReserveGapV1>,
    #[serde(default)]
    pub last_disk_held_at: Option<String>,
    pub seven_day_reserve_met: bool,
    /// Present physical shortage only; reservations do not imply capacity loss.
    pub current_shortfall_bytes: Option<u64>,
    /// File allocation in settlement quarantine, never credited as reclaimable.
    pub settlement_quarantine_bytes: Option<u64>,
    pub settlement_quarantine_complete: bool,
    pub settlement_quarantine_sampled_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_disk_held_job: Option<DiskHeldJobV1>,
    /// Oldest first, at most 30 days; sampling gaps are never filled in.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hourly_minima: Vec<DiskHourV1>,
    pub retained_job_limit: i64,
    /// Rows `sample_gaps` held before a bounded read dropped some (#6625);
    /// absent on the full journal projection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_gap_count: Option<u64>,
    /// Rows `hourly_minima` held before a bounded read dropped some (#6625).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hourly_minima_count: Option<u64>,
    /// A bounded read cut history rows to fit its byte bound (#6625).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub history_truncated: bool,
}

pub fn root_filesystem() -> String {
    // The legacy series is min(data, sandbox), not a measurement of root.
    String::new()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiskFilesystemHistoryV1 {
    pub filesystem_id: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    /// Some sampled path could not be labelled (16-label cap): coverage is
    /// invalidated by any unmatched probe failure.
    #[serde(default)]
    pub paths_overflowed: bool,
    pub history: Box<DiskReserveHistoryV1>,
}

impl DiskReserveHistoryV1 {
    /// A read racing startup must wait for this daemon's first sample. Once
    /// sampled, the persisted clock may legitimately predate the daemon.
    #[must_use]
    pub fn with_daemon_start(mut self, started_at: &str) -> Self {
        for filesystem in &mut self.filesystems {
            filesystem.history =
                Box::new((*filesystem.history).clone().with_daemon_start(started_at));
        }
        if self
            .last_sample_at
            .as_deref()
            .is_none_or(|last| last < started_at)
        {
            self.continuous_coverage_since = None;
            self.days_since_last_dip = None;
            self.observed_reserve_days = None;
            self.seven_day_reserve_met = false;
            self.current_shortfall_bytes = None;
        }
        self
    }

    #[must_use]
    pub fn into_summary(mut self) -> Self {
        self.cut_newest(0);
        self.filesystem.clear();
        self.last_disk_held_job = None;
        for filesystem in &mut self.filesystems {
            filesystem.paths.clear();
            filesystem.history = Box::new(filesystem.history.clone().into_summary());
        }
        self
    }

    /// Opt-in history (#6625): keep only the newest `hours` hours of
    /// `hourly_minima` and `sample_gaps` at every level, then drop the oldest
    /// rows of every list until the serialized history fits `max_bytes`.
    /// Cut rows are counted, never silent: `*_count` keep the journal size and
    /// `history_truncated` marks a byte cut.
    #[must_use]
    pub fn into_bounded_history(
        mut self,
        now: chrono::DateTime<chrono::Utc>,
        hours: i64,
        max_bytes: usize,
    ) -> Self {
        let hours = hours.clamp(0, DISK_HISTORY_HOURS);
        let oldest = disk_timestamp(now - chrono::Duration::hours(hours));
        self.cut_before(&oldest);
        let mut keep = usize::try_from(DISK_HISTORY_GAPS).unwrap_or(1024);
        while serde_json::to_vec(&self).map_or(0, |bytes| bytes.len()) > max_bytes {
            if keep == 0 {
                // No rows left; the fixed remainder is itself bounded.
                break;
            }
            keep = keep * 3 / 4;
            self.cut_newest(keep);
            self.mark_truncated();
        }
        self
    }

    fn count_rows(&mut self) {
        let gaps = self.sample_gaps.len() as u64;
        let hours = self.hourly_minima.len() as u64;
        self.sample_gap_count.get_or_insert(gaps);
        self.hourly_minima_count.get_or_insert(hours);
    }

    /// Keep at most the newest `keep` rows of each list, at every level.
    fn cut_newest(&mut self, keep: usize) {
        self.count_rows();
        let drop = self.sample_gaps.len().saturating_sub(keep);
        self.sample_gaps.drain(..drop);
        let drop = self.hourly_minima.len().saturating_sub(keep);
        self.hourly_minima.drain(..drop);
        for filesystem in &mut self.filesystems {
            filesystem.history.cut_newest(keep);
        }
    }

    fn cut_before(&mut self, oldest: &str) {
        self.count_rows();
        self.sample_gaps.retain(|gap| gap.to.as_str() >= oldest);
        self.hourly_minima
            .retain(|hour| hour.hour_start.as_str() >= oldest);
        for filesystem in &mut self.filesystems {
            filesystem.history.cut_before(oldest);
        }
    }

    fn mark_truncated(&mut self) {
        self.history_truncated = true;
        for filesystem in &mut self.filesystems {
            filesystem.history.mark_truncated();
        }
    }

    /// Compact readout for the existing operator storage-status row.
    pub fn operator_summary(&self) -> String {
        let dip = self.days_since_last_dip.map_or_else(
            || "days since dip: unknown".to_owned(),
            |days| format!("days since dip: {days:.2}"),
        );
        let coverage = self.observed_reserve_days.map_or_else(
            || "reserve coverage: unknown".to_owned(),
            |days| format!("reserve observed: {days:.2}/7 days"),
        );
        let job = self.last_disk_held_job.as_ref().map_or_else(
            || "last disk-held job: unknown".to_owned(),
            |job| format!("last disk-held job: {} at {}", job.job_id, job.last_held_at),
        );
        let shortage = self.current_shortfall_bytes.map_or_else(
            || "shortfall: unknown".to_owned(),
            |bytes| format!("shortfall: {bytes} B"),
        );
        let volumes = self
            .filesystems
            .iter()
            .map(|fs| {
                format!(
                    " · fs {} ({}{}): {}",
                    fs.filesystem_id,
                    fs.paths.join(", "),
                    if fs.paths_overflowed {
                        "; unlabelled paths"
                    } else {
                        ""
                    },
                    fs.history
                        .operator_summary()
                        .trim_start_matches("100 GiB reserve · ")
                )
            })
            .collect::<String>();
        let overflow = self
            .filesystem_overflow
            .as_ref()
            .map_or_else(String::new, |o| {
                format!(" · fs journal evicted {} device(s)", o.evicted_identities)
            });
        format!(
            "100 GiB reserve · {dip} · {coverage} · bridged gaps: {} ({:.3} s deducted) · retained gaps: {} · unobserved: {:.3} s · last disk hold: {} · {job} · {shortage}{volumes}{overflow}",
            self.bridged_gap_count,
            self.bridged_unobserved_seconds,
            self.sample_gap_count
                .unwrap_or(self.sample_gaps.len() as u64),
            self.unobserved_seconds,
            self.last_disk_held_at.as_deref().unwrap_or("unknown")
        )
    }
}

/// Canonical timestamp shared by persistence and clock projections.
pub fn disk_timestamp(now: chrono::DateTime<chrono::Utc>) -> String {
    now.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

pub fn disk_hour_start(now: chrono::DateTime<chrono::Utc>) -> chrono::DateTime<chrono::Utc> {
    now - chrono::Duration::minutes(i64::from(now.minute()))
        - chrono::Duration::seconds(i64::from(now.second()))
        - chrono::Duration::nanoseconds(i64::from(now.nanosecond()))
}

fn parse(raw: &str) -> Result<chrono::DateTime<chrono::Utc>, String> {
    chrono::DateTime::parse_from_rfc3339(raw)
        .map(|at| at.with_timezone(&chrono::Utc))
        .map_err(|error| format!("invalid disk telemetry timestamp: {error}"))
}

pub fn disk_sample_gap(
    last: Option<&str>,
    since_present: bool,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<bool, String> {
    Ok(!since_present
        || last.map(parse).transpose()?.is_none_or(|last| {
            now < last || now - last > chrono::Duration::seconds(DISK_SAMPLE_MAX_GAP_SECONDS)
        }))
}

/// Bound each snapshot's payload as well as the number of retained rows.
pub fn bounded_disk_hold_json(
    hold: &crate::agent_jobs::JobHoldV1,
) -> Result<String, serde_json::Error> {
    let mut hold = hold.clone();
    hold.reason = crate::agent_jobs::JOB_HELD_FOR_DISK_FLOOR.into();
    hold.reservations
        .truncate(crate::agent_jobs::JOB_HOLD_RESERVATION_MAX);
    for reservation in &mut hold.reservations {
        reservation.label = reservation
            .label
            .as_ref()
            .map(|label| label.chars().take(256).collect());
    }
    serde_json::to_string(&hold)
}

#[derive(Deserialize)]
struct DiskReserveObservation {
    last: Option<String>,
    since: Option<String>,
    dip: Option<String>,
    free: Option<u64>,
    quarantine: Option<u64>,
    complete: u8,
    quarantine_at: Option<String>,
    hours: Vec<DiskHourV1>,
    held: Option<DiskHeldJobV1>,
    #[serde(default)]
    clock: Option<DiskReserveClockV1>,
}

impl DiskReserveHistoryV1 {
    /// Decode bounded storage observations and project their coverage at read time.
    pub fn from_observations(
        state: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Self, String> {
        let DiskReserveObservation {
            last,
            since,
            dip,
            free,
            quarantine,
            complete,
            quarantine_at,
            hours: hourly_minima,
            held: last_disk_held_job,
            clock,
        } = serde_json::from_str(state).map_err(|error| error.to_string())?;
        let complete = complete != 0;
        let last_time = last.as_deref().map(parse).transpose()?;
        let since_time = since.as_deref().map(parse).transpose()?;
        let dip_time = dip.as_deref().map(parse).transpose()?;
        let checkpoint_matches = clock
            .as_ref()
            .is_none_or(|clock| clock.last_sample_at == last);
        let clock = clock.unwrap_or_default();
        let last_disk_held_at = clock
            .last_disk_held_at
            .into_iter()
            .chain(
                last_disk_held_job
                    .as_ref()
                    .map(|job| job.last_held_at.clone()),
            )
            .max();
        let held_time = last_disk_held_at.as_deref().map(parse).transpose()?;
        let fresh = checkpoint_matches
            && last_time.is_some_and(|at| {
                now >= at && now - at <= chrono::Duration::seconds(DISK_SAMPLE_MAX_GAP_SECONDS)
            });
        // Only credit observed time, never the interval after the latest sample.
        let continuous = fresh.then_some(since_time).flatten();
        let days_since_last_dip = continuous
            .zip(dip_time)
            .filter(|(since, dip)| dip >= since)
            .zip(last_time)
            .filter(|((_, dip), last)| dip <= last)
            .map(|((_, dip), last)| (last - dip).num_seconds() as f64 / 86400.0);
        let reserve_start = continuous.map(|since| {
            dip_time
                .into_iter()
                .chain(held_time)
                .fold(since, |start, at| start.max(at))
        });
        let mut bridged_gap_count = 0;
        let mut bridged_unobserved_seconds = 0.0;
        let mut unobserved_seconds = 0.0;
        for gap in &clock.gaps {
            let from = parse(&gap.from)?;
            let to = parse(&gap.to)?;
            let seconds = (to - from).num_nanoseconds().unwrap_or(i64::MAX).max(0) as f64 / 1e9;
            unobserved_seconds += seconds;
            if let Some(start) = reserve_start.filter(|start| {
                gap.bridged && to > *start && last_time.is_some_and(|last| to <= last)
            }) {
                bridged_gap_count += 1;
                bridged_unobserved_seconds += (to - from.max(start))
                    .num_nanoseconds()
                    .unwrap_or(i64::MAX)
                    .max(0) as f64
                    / 1e9;
            }
        }
        let observed_reserve_days = reserve_start.zip(last_time).map(|(start, last)| {
            if free.is_some_and(|bytes| bytes < DISK_RESERVE_BYTES) {
                0.0
            } else {
                ((last - start).num_nanoseconds().unwrap_or(i64::MAX).max(0) as f64 / 1e9
                    - bridged_unobserved_seconds)
                    .max(0.0)
                    / 86400.0
            }
        });

        Ok(DiskReserveHistoryV1 {
            filesystem: root_filesystem(),
            filesystems: vec![],
            filesystem_overflow: None,
            reserve_bytes: DISK_RESERVE_BYTES,
            sample_max_gap_seconds: DISK_SAMPLE_MAX_GAP_SECONDS,
            last_sample_at: last,
            continuous_coverage_since: since,
            last_dip_at: dip,
            days_since_last_dip,
            seven_day_reserve_met: observed_reserve_days.is_some_and(|days| days >= 7.0),
            observed_reserve_days,
            bridged_gap_count,
            bridged_unobserved_seconds,
            unobserved_seconds,
            sample_gaps: clock.gaps,
            last_disk_held_at,
            current_shortfall_bytes: continuous
                .and(free)
                .map(|free| DISK_RESERVE_BYTES.saturating_sub(free)),
            settlement_quarantine_bytes: quarantine,
            settlement_quarantine_complete: complete,
            settlement_quarantine_sampled_at: quarantine_at,
            last_disk_held_job,
            hourly_minima,
            retained_job_limit: DISK_HISTORY_JOBS,
            sample_gap_count: None,
            hourly_minima_count: None,
            history_truncated: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operator_readout_names_unknown_coverage_and_the_latest_held_job() {
        let mut history = DiskReserveHistoryV1 {
            filesystem: root_filesystem(),
            filesystems: vec![],
            filesystem_overflow: None,
            reserve_bytes: DISK_RESERVE_BYTES,
            sample_max_gap_seconds: DISK_SAMPLE_MAX_GAP_SECONDS,
            last_sample_at: None,
            continuous_coverage_since: None,
            last_dip_at: None,
            days_since_last_dip: None,
            observed_reserve_days: None,
            bridged_gap_count: 0,
            bridged_unobserved_seconds: 0.0,
            unobserved_seconds: 0.0,
            sample_gaps: vec![],
            last_disk_held_at: None,
            seven_day_reserve_met: false,
            current_shortfall_bytes: None,
            settlement_quarantine_bytes: None,
            settlement_quarantine_complete: false,
            settlement_quarantine_sampled_at: None,
            last_disk_held_job: None,
            hourly_minima: vec![],
            retained_job_limit: DISK_HISTORY_JOBS,
            sample_gap_count: None,
            hourly_minima_count: None,
            history_truncated: false,
        };
        let unknown = history.operator_summary();
        assert!(unknown.contains("days since dip: unknown"));
        assert!(unknown.contains("reserve coverage: unknown"));
        assert!(unknown.contains("last disk-held job: unknown"));
        history.days_since_last_dip = Some(2.5);
        history.observed_reserve_days = Some(2.5);
        history.current_shortfall_bytes = Some(0);
        let known = history.operator_summary();
        assert!(known.contains("days since dip: 2.50"));
        assert!(known.contains("reserve observed: 2.50/7 days"));
        assert!(known.contains("shortfall: 0 B"));
        history.continuous_coverage_since = Some("2026-10-01T00:00:00.000000000Z".into());
        history.seven_day_reserve_met = true;
        let restarted = history.with_daemon_start("2026-10-01T00:00:01.000000000Z");
        assert_eq!(restarted.observed_reserve_days, None);
        assert_eq!(restarted.days_since_last_dip, None);
        assert!(!restarted.seven_day_reserve_met);
    }

    /// A journal with `hours` hourly rows and `gaps` gaps per series, ending now.
    fn journal(now: chrono::DateTime<chrono::Utc>, hours: i64, gaps: i64) -> DiskReserveHistoryV1 {
        let series = |filesystem_id: u64| {
            let hourly = (0..hours).rev().map(|ago| {
                let start = disk_timestamp(disk_hour_start(now) - chrono::Duration::hours(ago));
                DiskHourV1 {
                    first_sample_at: start.clone(),
                    last_sample_at: start.clone(),
                    hour_start: start,
                    minimum_free_bytes: 150 << 30,
                    sample_count: 240,
                    coverage_gap: false,
                }
            });
            let gaps = (0..gaps).rev().map(|ago| DiskReserveGapV1 {
                from: disk_timestamp(now - chrono::Duration::minutes(ago * 10 + 2)),
                to: disk_timestamp(now - chrono::Duration::minutes(ago * 10)),
                bridged: true,
            });
            DiskReserveHistoryV1 {
                filesystem: filesystem_id.to_string(),
                filesystems: vec![],
                filesystem_overflow: None,
                reserve_bytes: DISK_RESERVE_BYTES,
                sample_max_gap_seconds: DISK_SAMPLE_MAX_GAP_SECONDS,
                last_sample_at: Some(disk_timestamp(now)),
                continuous_coverage_since: Some(disk_timestamp(now - chrono::Duration::days(8))),
                last_dip_at: None,
                days_since_last_dip: Some(8.0),
                observed_reserve_days: Some(8.0),
                bridged_gap_count: 3,
                bridged_unobserved_seconds: 6.0,
                unobserved_seconds: 6.0,
                sample_gaps: gaps.collect(),
                last_disk_held_at: None,
                seven_day_reserve_met: true,
                current_shortfall_bytes: Some(0),
                settlement_quarantine_bytes: None,
                settlement_quarantine_complete: true,
                settlement_quarantine_sampled_at: None,
                last_disk_held_job: None,
                hourly_minima: hourly.collect(),
                retained_job_limit: DISK_HISTORY_JOBS,
                sample_gap_count: None,
                hourly_minima_count: None,
                history_truncated: false,
            }
        };
        let mut top = series(0);
        top.filesystems = (1..=3)
            .map(|id| DiskFilesystemHistoryV1 {
                filesystem_id: id,
                paths: vec![format!("/mnt/volume-{id}")],
                paths_overflowed: false,
                history: Box::new(series(id)),
            })
            .collect();
        top
    }

    #[test]
    fn default_read_is_a_bounded_summary_with_thirty_days_of_samples() {
        let now = chrono::Utc::now();
        let full = journal(now, DISK_HISTORY_HOURS, 1024);
        let full_len = serde_json::to_vec(&full).unwrap().len();
        assert!(full_len > 200_000, "fixture is large: {full_len}");

        let summary = full.into_summary();
        let len = serde_json::to_vec(&summary).unwrap().len();
        assert!(len < 32 * 1024, "summary is {len} bytes");
        assert!(summary.hourly_minima.is_empty() && summary.sample_gaps.is_empty());
        assert_eq!(summary.hourly_minima_count, Some(720));
        assert_eq!(summary.sample_gap_count, Some(1024));
        assert!(summary.seven_day_reserve_met);
        assert_eq!(summary.days_since_last_dip, Some(8.0));
        assert_eq!(summary.filesystems.len(), 3);
        for filesystem in &summary.filesystems {
            assert!(filesystem.paths.is_empty());
            assert!(filesystem.history.hourly_minima.is_empty());
            assert!(filesystem.history.seven_day_reserve_met);
            assert_eq!(filesystem.history.hourly_minima_count, Some(720));
        }
        assert!(summary.operator_summary().contains("retained gaps: 1024"));
    }

    #[test]
    fn history_opt_in_is_windowed_and_hard_bounded() {
        let now = chrono::Utc::now();
        let day = journal(now, DISK_HISTORY_HOURS, 1024).into_bounded_history(now, 24, 96 * 1024);
        assert!(day.hourly_minima.len() <= 25 && !day.hourly_minima.is_empty());
        assert_eq!(day.hourly_minima_count, Some(720));
        assert!(!day.history_truncated);
        assert!(serde_json::to_vec(&day).unwrap().len() <= 96 * 1024);

        let all = journal(now, DISK_HISTORY_HOURS, 1024).into_bounded_history(
            now,
            DISK_HISTORY_HOURS,
            96 * 1024,
        );
        assert!(serde_json::to_vec(&all).unwrap().len() <= 96 * 1024);
        assert!(all.history_truncated);
        assert!(!all.hourly_minima.is_empty(), "newest rows survive the cut");
        let newest = all.hourly_minima.last().unwrap();
        assert_eq!(newest.hour_start, disk_timestamp(disk_hour_start(now)));
    }
}
