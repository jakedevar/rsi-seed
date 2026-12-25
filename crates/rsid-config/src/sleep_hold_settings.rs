//! The live operator settings of the host-sleep work: the two behind the macOS
//! sleep assertion (#1173) and the late-wake threshold (#1215). Defaults,
//! validation and JSON output, held below `rsid-store` so the store's
//! `RuntimeConfig` only embeds the struct.

use rsi_common::late_wakes::{LATE_WAKE_THRESHOLD_MINS_DEFAULT, LATE_WAKE_THRESHOLD_MINS_MAX};
use rsi_common::sleep_hold::{
    SLEEP_HOLD_WAKE_HORIZON_SECS_DEFAULT, SLEEP_HOLD_WAKE_HORIZON_SECS_MAX,
};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// Persisted setting names, in `PERSISTED_RUNTIME_CONFIG_FIELDS` order.
pub const SLEEP_HOLD_FIELDS: [&str; 3] = [
    "sleep_hold_enabled",
    "sleep_hold_wake_horizon_secs",
    "late_wake_threshold_mins",
];

#[derive(Debug)]
pub struct SleepHoldSettings {
    /// Hold one `PreventUserIdleSystemSleep` assertion while work is pending
    /// (default on; a no-op off macOS). Live: sampled every tick.
    pub enabled: AtomicBool,
    /// An enabled wake due within this many seconds keeps the host awake
    /// (0..=86400, default 3600; 0 counts only overdue wakes). Live.
    pub wake_horizon_secs: AtomicU32,
    pub late_wake_threshold_mins: AtomicU32,
}

impl Default for SleepHoldSettings {
    fn default() -> Self {
        Self {
            enabled: AtomicBool::new(true),
            wake_horizon_secs: AtomicU32::new(SLEEP_HOLD_WAKE_HORIZON_SECS_DEFAULT),
            late_wake_threshold_mins: AtomicU32::new(LATE_WAKE_THRESHOLD_MINS_DEFAULT),
        }
    }
}

impl SleepHoldSettings {
    /// Apply `value` to `field`; `None` when the field is not a sleep-hold one.
    pub fn stage_field(
        &self,
        field: &str,
        value: &serde_json::Value,
    ) -> Option<Result<bool, String>> {
        Some(match field {
            "sleep_hold_enabled" => value
                .as_bool()
                .ok_or_else(|| "expected bool".to_string())
                .map(|on| {
                    self.enabled.store(on, Ordering::Relaxed);
                    true
                }),
            "sleep_hold_wake_horizon_secs" => {
                let max = u64::from(SLEEP_HOLD_WAKE_HORIZON_SECS_MAX);
                match value.as_u64() {
                    None => Err("expected unsigned integer".to_string()),
                    Some(v) if v > max => Err(format!("expected integer in 0..={max}")),
                    Some(v) => u32::try_from(v)
                        .map_err(|_| "expected value within u32 range".to_string())
                        .map(|secs| {
                            self.wake_horizon_secs.store(secs, Ordering::Relaxed);
                            true
                        }),
                }
            }
            "late_wake_threshold_mins" => {
                let max = u64::from(LATE_WAKE_THRESHOLD_MINS_MAX);
                match value.as_u64() {
                    None => Err("expected unsigned integer".to_string()),
                    Some(v) if v > max => Err(format!("expected integer in 0..={max}")),
                    Some(v) => u32::try_from(v)
                        .map_err(|_| "expected value within u32 range".to_string())
                        .map(|mins| {
                            self.late_wake_threshold_mins.store(mins, Ordering::Relaxed);
                            true
                        }),
                }
            }
            _ => return None,
        })
    }

    /// Add both settings to the `to_json` map.
    pub fn insert_json(&self, map: &mut serde_json::Map<String, serde_json::Value>) {
        map.insert(
            SLEEP_HOLD_FIELDS[0].into(),
            self.enabled.load(Ordering::Relaxed).into(),
        );
        map.insert(
            SLEEP_HOLD_FIELDS[1].into(),
            self.wake_horizon_secs.load(Ordering::Relaxed).into(),
        );
        map.insert(
            SLEEP_HOLD_FIELDS[2].into(),
            self.late_wake_threshold_mins.load(Ordering::Relaxed).into(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_are_on_with_the_default_horizon() {
        let settings = SleepHoldSettings::default();
        assert!(settings.enabled.load(Ordering::Relaxed));
        assert_eq!(
            settings.wake_horizon_secs.load(Ordering::Relaxed),
            SLEEP_HOLD_WAKE_HORIZON_SECS_DEFAULT
        );
    }

    #[test]
    fn update_field_applies_valid_values_and_rejects_bad_ones() {
        let settings = SleepHoldSettings::default();
        assert_eq!(
            settings.stage_field("sleep_hold_enabled", &json!(false)),
            Some(Ok(true))
        );
        assert!(!settings.enabled.load(Ordering::Relaxed));
        assert!(matches!(
            settings.stage_field("sleep_hold_enabled", &json!("yes")),
            Some(Err(_))
        ));
        assert_eq!(
            settings.stage_field("sleep_hold_wake_horizon_secs", &json!(120)),
            Some(Ok(true))
        );
        assert_eq!(settings.wake_horizon_secs.load(Ordering::Relaxed), 120);
        let too_big = u64::from(SLEEP_HOLD_WAKE_HORIZON_SECS_MAX) + 1;
        assert!(matches!(
            settings.stage_field("sleep_hold_wake_horizon_secs", &json!(too_big)),
            Some(Err(_))
        ));
        assert!(matches!(
            settings.stage_field("sleep_hold_wake_horizon_secs", &json!(-1)),
            Some(Err(_))
        ));
        assert_eq!(settings.wake_horizon_secs.load(Ordering::Relaxed), 120);
        assert!(settings.stage_field("unrelated", &json!(1)).is_none());
    }

    #[test]
    fn insert_json_reports_both_fields_under_their_persisted_names() {
        let settings = SleepHoldSettings::default();
        settings.enabled.store(false, Ordering::Relaxed);
        settings.wake_horizon_secs.store(90, Ordering::Relaxed);
        let mut map = serde_json::Map::new();
        settings.insert_json(&mut map);
        assert_eq!(map.get("sleep_hold_enabled"), Some(&json!(false)));
        assert_eq!(map.get("sleep_hold_wake_horizon_secs"), Some(&json!(90)));
    }

    #[test]
    fn late_wake_threshold_stages_validates_and_reports_on_its_receiver_only_1528() {
        let settings = SleepHoldSettings::default();
        let reported = |settings: &SleepHoldSettings| {
            let mut map = serde_json::Map::new();
            settings.insert_json(&mut map);
            map.get("late_wake_threshold_mins").cloned()
        };
        assert_eq!(
            reported(&settings),
            Some(json!(LATE_WAKE_THRESHOLD_MINS_DEFAULT))
        );
        for good in [0, 1, 45, LATE_WAKE_THRESHOLD_MINS_MAX] {
            assert_eq!(
                settings.stage_field("late_wake_threshold_mins", &json!(good)),
                Some(Ok(true))
            );
            assert_eq!(reported(&settings), Some(json!(good)));
        }
        for bad in [
            json!(LATE_WAKE_THRESHOLD_MINS_MAX + 1),
            json!(-1),
            json!(2.5),
            json!("10"),
            json!(true),
        ] {
            assert!(
                matches!(
                    settings.stage_field("late_wake_threshold_mins", &bad),
                    Some(Err(_))
                ),
                "{bad}"
            );
        }
        assert_eq!(
            reported(&settings),
            Some(json!(LATE_WAKE_THRESHOLD_MINS_MAX))
        );
    }
}
