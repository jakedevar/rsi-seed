//! Live operator thresholds of the `when.health_anomaly` predicate (#2747):
//! `health_disk_used_pct`, `health_thermal_c`, `health_stuck_minutes` and
//! `health_provider_window_used_pct`. The
//! store mirrors each accepted write here so the scheduler reads them without
//! the runtime config (the same pattern as `thermal_guard`).

use std::sync::atomic::{AtomicU32, Ordering};

use rsi_common::health_anomaly as h;

static DISK_USED_PCT: AtomicU32 = AtomicU32::new(h::HEALTH_DISK_USED_PCT_DEFAULT);
static THERMAL_C: AtomicU32 = AtomicU32::new(h::HEALTH_THERMAL_C_DEFAULT);
static PROVIDER_WINDOW_USED_PCT: AtomicU32 =
    AtomicU32::new(h::HEALTH_PROVIDER_WINDOW_USED_PCT_DEFAULT);
static QA_LAG_HOURS: AtomicU32 = AtomicU32::new(h::HEALTH_QA_LAG_HOURS_DEFAULT);
static STUCK_MINUTES: AtomicU32 = AtomicU32::new(h::HEALTH_STUCK_MINUTES_DEFAULT);
static NO_INCREMENT_HANDOFFS: AtomicU32 = AtomicU32::new(h::HEALTH_NO_INCREMENT_HANDOFFS_DEFAULT);
static NO_INCREMENT_HANDOFF_KB: AtomicU32 =
    AtomicU32::new(h::HEALTH_NO_INCREMENT_HANDOFF_KB_DEFAULT);

/// One read of the live thresholds; 0 means that condition is off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HealthThresholds {
    pub disk_used_pct: u32,
    pub thermal_c: u32,
    pub stuck_minutes: u32,
    pub qa_lag_hours: u32,
    pub provider_window_used_pct: u32,
    pub no_increment_handoffs: u32,
    pub no_increment_handoff_kb: u32,
}

impl Default for HealthThresholds {
    fn default() -> Self {
        Self {
            disk_used_pct: h::HEALTH_DISK_USED_PCT_DEFAULT,
            thermal_c: h::HEALTH_THERMAL_C_DEFAULT,
            stuck_minutes: h::HEALTH_STUCK_MINUTES_DEFAULT,
            qa_lag_hours: h::HEALTH_QA_LAG_HOURS_DEFAULT,
            provider_window_used_pct: h::HEALTH_PROVIDER_WINDOW_USED_PCT_DEFAULT,
            no_increment_handoffs: h::HEALTH_NO_INCREMENT_HANDOFFS_DEFAULT,
            no_increment_handoff_kb: h::HEALTH_NO_INCREMENT_HANDOFF_KB_DEFAULT,
        }
    }
}

/// The live thresholds.
#[must_use]
pub fn current() -> HealthThresholds {
    HealthThresholds {
        disk_used_pct: DISK_USED_PCT.load(Ordering::Relaxed),
        thermal_c: THERMAL_C.load(Ordering::Relaxed),
        stuck_minutes: STUCK_MINUTES.load(Ordering::Relaxed),
        qa_lag_hours: QA_LAG_HOURS.load(Ordering::Relaxed),
        provider_window_used_pct: PROVIDER_WINDOW_USED_PCT.load(Ordering::Relaxed),
        no_increment_handoffs: NO_INCREMENT_HANDOFFS.load(Ordering::Relaxed),
        no_increment_handoff_kb: NO_INCREMENT_HANDOFF_KB.load(Ordering::Relaxed),
    }
}

/// Publish the operator's `health_disk_used_pct`.
pub fn set_disk_used_pct(value: u32) {
    DISK_USED_PCT.store(value, Ordering::Relaxed);
}

/// Publish the operator's `health_thermal_c`.
pub fn set_thermal_c(value: u32) {
    THERMAL_C.store(value, Ordering::Relaxed);
}

/// Publish the operator's `health_stuck_minutes`.
pub fn set_stuck_minutes(value: u32) {
    STUCK_MINUTES.store(value, Ordering::Relaxed);
}

/// Publish the operator's QA lag threshold.
pub fn set_qa_lag_hours(value: u32) {
    QA_LAG_HOURS.store(value, Ordering::Relaxed);
}

/// Publish the operator's minimum plan-window utilization for warnings.
pub fn set_provider_window_used_pct(value: u32) {
    PROVIDER_WINDOW_USED_PCT.store(value, Ordering::Relaxed);
}

pub fn set_no_increment_handoffs(value: u32) {
    NO_INCREMENT_HANDOFFS.store(value, Ordering::Relaxed);
}

pub fn set_no_increment_handoff_kb(value: u32) {
    NO_INCREMENT_HANDOFF_KB.store(value, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_no_increment_limits_default_to_three_handoffs_and_64_kb_and_follow_their_setters_8773() {
        let defaults = HealthThresholds::default();
        assert_eq!(
            (
                defaults.no_increment_handoffs,
                defaults.no_increment_handoff_kb
            ),
            (3, 64)
        );
        let before = current();
        set_no_increment_handoffs(5);
        set_no_increment_handoff_kb(128);
        let live = current();
        set_no_increment_handoffs(before.no_increment_handoffs);
        set_no_increment_handoff_kb(before.no_increment_handoff_kb);
        assert_eq!(
            (live.no_increment_handoffs, live.no_increment_handoff_kb),
            (5, 128)
        );
        assert_eq!(
            HealthThresholds {
                no_increment_handoffs: 5,
                no_increment_handoff_kb: 128,
                ..before
            },
            live
        );
        assert_eq!(current(), before);
    }
}
