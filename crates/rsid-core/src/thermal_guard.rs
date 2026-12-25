//! Operator setting `job_thermal_ceiling_c` (#2524): a host whose CPU
//! temperature is at or above the ceiling starts no new cargo build or test
//! job.
//!
//! The build slice bounds how many cores a job may take, but a laptop that is
//! already hot (Tctl 92-93 C under a satellite `scoped_test`) must not be given
//! more heat. A job admitted while the host is at or above the ceiling is held
//! (`held_for_thermal`, no unit, no timeout clock) and starts once the host
//! has cooled. Linux reads the `hwmon` CPU sensors (`k10temp` Tctl/Tdie,
//! `coretemp` package and cores, `zenpower`, `x86_pkg_temp`); every other
//! platform, and a Linux host with no readable CPU sensor, reports
//! [`Reading::Unsupported`] and holds nothing. The store mirrors the live
//! setting here so the job launcher reads it without the runtime config.

use chrono::{DateTime, SecondsFormat, Utc};
use rsi_common::agent_daemon_info::ThermalStatusV1;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Default ceiling in degrees Celsius.
pub const JOB_THERMAL_CEILING_C_DEFAULT: u32 = 85;
/// Smallest accepted non-zero value (below it an idle laptop would hold).
pub const JOB_THERMAL_CEILING_C_MIN: u32 = 60;
/// Largest accepted value (silicon throttles itself at about 100 C).
pub const JOB_THERMAL_CEILING_C_MAX: u32 = 110;

static CEILING_C: AtomicU32 = AtomicU32::new(JOB_THERMAL_CEILING_C_DEFAULT);

/// The live ceiling in degrees Celsius; 0 means no thermal hold.
#[must_use]
pub fn current_ceiling_c() -> u32 {
    CEILING_C.load(Ordering::Relaxed)
}

/// Publish the operator's value (the store calls this on every accepted write).
pub fn set_ceiling_c(celsius: u32) {
    CEILING_C.store(celsius, Ordering::Relaxed);
}

/// Whether `celsius` is an accepted setting: 0 (off) or inside the hard range.
#[must_use]
pub const fn is_valid_ceiling_c(celsius: u64) -> bool {
    celsius == 0
        || (celsius >= JOB_THERMAL_CEILING_C_MIN as u64
            && celsius <= JOB_THERMAL_CEILING_C_MAX as u64)
}

/// One CPU temperature sample.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Reading {
    /// The hottest CPU sensor, in degrees Celsius.
    Celsius(f64),
    /// No readable CPU sensor on this platform or host.
    Unsupported,
}

/// Why a job start is held: the host is at or above its ceiling.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThermalHold {
    pub temperature_c: f64,
    pub ceiling_c: u32,
}

/// `Some` when `reading` is at or above `ceiling_c` (0 = off, never holds).
#[must_use]
pub fn hold_for(reading: Reading, ceiling_c: u32) -> Option<ThermalHold> {
    match reading {
        Reading::Celsius(temperature_c)
            if ceiling_c > 0 && temperature_c >= f64::from(ceiling_c) =>
        {
            Some(ThermalHold {
                temperature_c,
                ceiling_c,
            })
        }
        _ => None,
    }
}

/// Where Linux publishes hardware monitors.
pub const HWMON_ROOT: &str = "/sys/class/hwmon";

/// Chip names (`hwmon*/name`) that report the CPU package or die temperature.
const CPU_CHIPS: &[&str] = &[
    "k10temp",
    "coretemp",
    "zenpower",
    "x86_pkg_temp",
    "cpu_thermal",
];

#[derive(Debug, Clone, PartialEq)]
pub struct SensorReading {
    pub temperature_c: f64,
    pub sensor: String,
}

#[must_use]
pub fn read_hwmon_sensor(root: &Path) -> Option<SensorReading> {
    let Ok(chips) = std::fs::read_dir(root) else {
        return None;
    };
    let mut hottest: Option<SensorReading> = None;
    for chip in chips.flatten() {
        let dir = chip.path();
        let chip_name = std::fs::read_to_string(dir.join("name")).unwrap_or_default();
        let chip_name = chip_name.trim();
        if !CPU_CHIPS.contains(&chip_name) {
            continue;
        }
        let Ok(files) = std::fs::read_dir(&dir) else {
            continue;
        };
        for file in files.flatten() {
            let file_name = file.file_name();
            let file_name = file_name.to_string_lossy();
            let Some(prefix) = file_name
                .strip_suffix("_input")
                .filter(|prefix| prefix.starts_with("temp"))
            else {
                continue;
            };
            let Some(milli) = std::fs::read_to_string(file.path())
                .ok()
                .and_then(|text| text.trim().parse::<i64>().ok())
            else {
                continue;
            };
            let celsius = milli as f64 / 1000.0;
            if celsius > 0.0
                && hottest
                    .as_ref()
                    .is_none_or(|best| celsius > best.temperature_c)
            {
                let label = std::fs::read_to_string(dir.join(format!("{prefix}_label")))
                    .ok()
                    .map(|text| text.trim().to_owned())
                    .filter(|text| !text.is_empty());
                let sensor = match label {
                    Some(label) => format!("{chip_name}/{label}"),
                    None => format!("{chip_name}/{prefix}"),
                };
                hottest = Some(SensorReading {
                    temperature_c: celsius,
                    sensor,
                });
            }
        }
    }
    hottest
}

#[must_use]
pub fn read_hwmon(root: &Path) -> Reading {
    read_hwmon_sensor(root).map_or(Reading::Unsupported, |sample| {
        Reading::Celsius(sample.temperature_c)
    })
}

#[must_use]
pub fn current_sensor_reading() -> Option<SensorReading> {
    #[cfg(feature = "test-seam")]
    {
        None
    }
    #[cfg(not(feature = "test-seam"))]
    {
        #[cfg(target_os = "linux")]
        {
            read_hwmon_sensor(Path::new(HWMON_ROOT))
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }
}

#[must_use]
pub fn current_reading() -> Reading {
    current_sensor_reading().map_or(Reading::Unsupported, |sample| {
        Reading::Celsius(sample.temperature_c)
    })
}

/// #1282: degrees below the ceiling the host must stay before a hold may release.
pub const COOLDOWN_MARGIN_C: u32 = 5;
/// #1282: how long the host must stay below `ceiling - COOLDOWN_MARGIN_C`.
pub const COOLDOWN_WINDOW: Duration = Duration::from_secs(180);
/// #1282: a longer gap between samples restarts the window, since the host may have heated unobserved.
pub const COOLDOWN_MAX_SAMPLE_GAP: Duration = Duration::from_secs(300);

/// #1282: engages at the ceiling and releases only after a sustained cool-down, not a momentary dip.
#[derive(Debug, Default)]
pub struct CoolDown {
    held: bool,
    cool_since: Option<Instant>,
    cool_since_at: Option<DateTime<Utc>>,
    last_sample: Option<Instant>,
    last_sample_at: Option<DateTime<Utc>>,
    temperature_sampled_at: Option<DateTime<Utc>>,
    last_temperature_c: Option<f64>,
    last_sensor: Option<String>,
}

impl CoolDown {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            held: false,
            cool_since: None,
            cool_since_at: None,
            last_sample: None,
            last_sample_at: None,
            temperature_sampled_at: None,
            last_temperature_c: None,
            last_sensor: None,
        }
    }

    pub fn observe(
        &mut self,
        reading: Reading,
        ceiling_c: u32,
        now: Instant,
    ) -> Option<ThermalHold> {
        self.observe_reading(reading, None, ceiling_c, now, Utc::now())
    }

    pub fn observe_sample(
        &mut self,
        sample: Option<SensorReading>,
        ceiling_c: u32,
        now: Instant,
        wall_now: DateTime<Utc>,
    ) -> Option<ThermalHold> {
        let (reading, sensor) = match sample {
            Some(sample) => (Reading::Celsius(sample.temperature_c), Some(sample.sensor)),
            None => (Reading::Unsupported, None),
        };
        self.observe_reading(reading, sensor, ceiling_c, now, wall_now)
    }

    fn observe_reading(
        &mut self,
        reading: Reading,
        sensor: Option<String>,
        ceiling_c: u32,
        now: Instant,
        wall_now: DateTime<Utc>,
    ) -> Option<ThermalHold> {
        let last_sample = self.last_sample.replace(now);
        match reading {
            Reading::Celsius(temperature_c) => {
                self.last_sample_at = Some(wall_now);
                self.temperature_sampled_at = Some(wall_now);
                self.last_temperature_c = Some(temperature_c);
                self.last_sensor = sensor;
            }
            Reading::Unsupported => {
                // #9363: a failed read advances only the attempt time; the last good Celsius sample keeps its own time.
                if ceiling_c > 0 {
                    self.last_sample_at = Some(wall_now);
                }
            }
        }
        let (Reading::Celsius(temperature_c), true) = (reading, ceiling_c > 0) else {
            self.held = false;
            self.cool_since = None;
            self.cool_since_at = None;
            self.last_sample = None;
            return None;
        };
        if let Some(hold) = hold_for(reading, ceiling_c) {
            self.held = true;
            self.cool_since = None;
            self.cool_since_at = None;
            return Some(hold);
        }
        if !self.held {
            return None;
        }
        let hold = ThermalHold {
            temperature_c,
            ceiling_c,
        };
        let release_below = f64::from(ceiling_c.saturating_sub(COOLDOWN_MARGIN_C));
        if temperature_c >= release_below {
            self.cool_since = None;
            self.cool_since_at = None;
            return Some(hold);
        }
        let gapped = last_sample
            .is_some_and(|last| now.saturating_duration_since(last) > COOLDOWN_MAX_SAMPLE_GAP);
        let since = match self.cool_since {
            Some(since) if !gapped => since,
            _ => {
                self.cool_since_at = Some(wall_now);
                now
            }
        };
        self.cool_since = Some(since);
        if now.saturating_duration_since(since) < COOLDOWN_WINDOW {
            return Some(hold);
        }
        self.held = false;
        self.cool_since = None;
        self.cool_since_at = None;
        None
    }

    #[must_use]
    pub fn snapshot(&self, ceiling_c: u32) -> ThermalStatusV1 {
        let holding = self.held && ceiling_c > 0;
        ThermalStatusV1 {
            temperature_c: self.last_temperature_c,
            sensor: self.last_sensor.clone(),
            ceiling_c,
            release_line_c: (ceiling_c > 0).then(|| ceiling_c.saturating_sub(COOLDOWN_MARGIN_C)),
            holding,
            cooling_since: holding
                .then_some(self.cool_since_at)
                .flatten()
                .map(|at| at.to_rfc3339_opts(SecondsFormat::Nanos, true)),
            cooldown_window_secs: COOLDOWN_WINDOW.as_secs(),
            last_sample_at: self
                .last_sample_at
                .map(|at| at.to_rfc3339_opts(SecondsFormat::Nanos, true)),
            temperature_sampled_at: self
                .temperature_sampled_at
                .map(|at| at.to_rfc3339_opts(SecondsFormat::Nanos, true)),
        }
    }
}

static COOLDOWN: Mutex<CoolDown> = Mutex::new(CoolDown::new());

/// #1282: the hold in force now, released only after a sustained cool-down.
#[must_use]
pub fn hold_now() -> Option<ThermalHold> {
    let ceiling = current_ceiling_c();
    let sample = if ceiling == 0 {
        None
    } else {
        current_sensor_reading()
    };
    COOLDOWN
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .observe_sample(sample, ceiling, Instant::now(), Utc::now())
}

#[must_use]
pub fn status() -> ThermalStatusV1 {
    let ceiling = current_ceiling_c();
    let mut snapshot = COOLDOWN
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .snapshot(ceiling);
    if (ceiling == 0
        || snapshot.temperature_c.is_none()
        || snapshot.temperature_sampled_at != snapshot.last_sample_at)
        && let Some(sample) = current_sensor_reading()
    {
        // #9363: a live read the cooldown never observed stamps only the temperature time.
        snapshot.temperature_c = Some(sample.temperature_c);
        snapshot.sensor = Some(sample.sensor);
        snapshot.temperature_sampled_at =
            Some(Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true));
    }
    snapshot
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chip(root: &Path, dir: &str, name: &str, sensors: &[(&str, &str)]) {
        let chip = root.join(dir);
        std::fs::create_dir_all(&chip).unwrap();
        std::fs::write(chip.join("name"), format!("{name}\n")).unwrap();
        for (file, value) in sensors {
            std::fs::write(chip.join(file), format!("{value}\n")).unwrap();
        }
    }

    #[test]
    fn the_hottest_cpu_sensor_is_read_and_other_chips_are_ignored() {
        let root = tempfile::tempdir().unwrap();
        chip(
            root.path(),
            "hwmon2",
            "k10temp",
            &[("temp1_input", "92750"), ("temp3_input", "71000")],
        );
        chip(root.path(), "hwmon0", "nvme", &[("temp1_input", "99000")]);
        chip(
            root.path(),
            "hwmon1",
            "acpitz",
            &[("temp1_input", "120000")],
        );
        assert_eq!(read_hwmon(root.path()), Reading::Celsius(92.75));
    }

    #[test]
    fn a_host_without_a_cpu_sensor_is_unsupported_not_cold() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(read_hwmon(root.path()), Reading::Unsupported);
        chip(root.path(), "hwmon0", "nvme", &[("temp1_input", "50000")]);
        chip(root.path(), "hwmon1", "coretemp", &[("temp1_input", "0")]);
        assert_eq!(read_hwmon(root.path()), Reading::Unsupported);
        assert_eq!(
            read_hwmon(&root.path().join("missing")),
            Reading::Unsupported
        );
    }

    #[test]
    fn at_or_above_the_ceiling_holds_and_below_or_off_does_not() {
        assert!(hold_for(Reading::Celsius(85.0), 85).is_some());
        assert!(hold_for(Reading::Celsius(92.5), 85).is_some());
        assert!(hold_for(Reading::Celsius(84.9), 85).is_none());
        assert!(hold_for(Reading::Celsius(99.0), 0).is_none());
        assert!(hold_for(Reading::Unsupported, 85).is_none());
        assert_eq!(JOB_THERMAL_CEILING_C_DEFAULT, 85);
    }

    #[test]
    fn zero_is_off_and_the_range_is_checked() {
        assert!(is_valid_ceiling_c(0));
        assert!(is_valid_ceiling_c(60));
        assert!(is_valid_ceiling_c(110));
        assert!(!is_valid_ceiling_c(59));
        assert!(!is_valid_ceiling_c(111));
    }

    fn at(base: Instant, secs: u64) -> Instant {
        base + Duration::from_secs(secs)
    }

    #[test]
    fn a_momentary_dip_does_not_release_the_hold() {
        let base = Instant::now();
        let mut gate = CoolDown::new();
        assert!(
            gate.observe(Reading::Celsius(90.0), 85, at(base, 0))
                .is_some()
        );
        assert!(
            gate.observe(Reading::Celsius(70.0), 85, at(base, 10))
                .is_some()
        );
        assert!(
            gate.observe(Reading::Celsius(84.0), 85, at(base, 20))
                .is_some()
        );
        assert!(
            gate.observe(Reading::Celsius(70.0), 85, at(base, 30))
                .is_some()
        );
        assert!(
            gate.observe(Reading::Celsius(70.0), 85, at(base, 30 + 179))
                .is_some()
        );
        assert!(
            gate.observe(Reading::Celsius(70.0), 85, at(base, 30 + 180))
                .is_none()
        );
    }

    #[test]
    fn staying_inside_the_hysteresis_margin_keeps_the_hold() {
        let base = Instant::now();
        let mut gate = CoolDown::new();
        assert!(
            gate.observe(Reading::Celsius(86.0), 85, at(base, 0))
                .is_some()
        );
        for step in 1..=10 {
            let held = gate.observe(Reading::Celsius(80.0), 85, at(base, step * 60));
            assert!(held.is_some(), "80 C is not below 85 - 5 at step {step}");
        }
        assert!(
            gate.observe(Reading::Celsius(79.9), 85, at(base, 660))
                .is_some()
        );
        assert!(
            gate.observe(Reading::Celsius(79.9), 85, at(base, 840))
                .is_none()
        );
    }

    #[test]
    fn a_hot_sample_restarts_the_cool_down_window() {
        let base = Instant::now();
        let mut gate = CoolDown::new();
        assert!(
            gate.observe(Reading::Celsius(90.0), 85, at(base, 0))
                .is_some()
        );
        assert!(
            gate.observe(Reading::Celsius(60.0), 85, at(base, 100))
                .is_some()
        );
        assert!(
            gate.observe(Reading::Celsius(85.0), 85, at(base, 200))
                .is_some()
        );
        assert!(
            gate.observe(Reading::Celsius(60.0), 85, at(base, 210))
                .is_some()
        );
        assert!(
            gate.observe(Reading::Celsius(60.0), 85, at(base, 389))
                .is_some()
        );
        assert!(
            gate.observe(Reading::Celsius(60.0), 85, at(base, 390))
                .is_none()
        );
    }

    #[test]
    fn an_unobserved_gap_restarts_the_window_and_a_cold_host_never_holds() {
        let base = Instant::now();
        let mut gate = CoolDown::new();
        assert!(
            gate.observe(Reading::Celsius(60.0), 85, at(base, 0))
                .is_none()
        );
        assert!(
            gate.observe(Reading::Celsius(90.0), 85, at(base, 5))
                .is_some()
        );
        assert!(
            gate.observe(Reading::Celsius(60.0), 85, at(base, 10))
                .is_some()
        );
        let later = 10 + COOLDOWN_MAX_SAMPLE_GAP.as_secs() + 1;
        assert!(
            gate.observe(Reading::Celsius(60.0), 85, at(base, later))
                .is_some()
        );
        assert!(
            gate.observe(Reading::Celsius(60.0), 85, at(base, later + 180))
                .is_none()
        );
    }

    #[test]
    fn out_of_order_samples_do_not_release_the_hold() {
        let base = Instant::now();
        let mut gate = CoolDown::new();
        assert!(
            gate.observe(Reading::Celsius(90.0), 85, at(base, 0))
                .is_some()
        );
        assert!(
            gate.observe(Reading::Celsius(60.0), 85, at(base, 30))
                .is_some()
        );
        assert!(
            gate.observe(Reading::Celsius(60.0), 85, at(base, 20))
                .is_some()
        );
        assert!(
            gate.observe(Reading::Celsius(60.0), 85, at(base, 210))
                .is_none()
        );
    }

    #[test]
    fn no_reading_or_no_ceiling_clears_the_hold() {
        let base = Instant::now();
        let mut gate = CoolDown::new();
        assert!(
            gate.observe(Reading::Celsius(95.0), 85, at(base, 0))
                .is_some()
        );
        assert!(
            gate.observe(Reading::Unsupported, 85, at(base, 1))
                .is_none()
        );
        assert!(
            gate.observe(Reading::Celsius(70.0), 85, at(base, 2))
                .is_none()
        );
        assert!(
            gate.observe(Reading::Celsius(95.0), 85, at(base, 3))
                .is_some()
        );
        assert!(
            gate.observe(Reading::Celsius(95.0), 0, at(base, 4))
                .is_none()
        );
        assert!(
            gate.observe(Reading::Celsius(70.0), 85, at(base, 5))
                .is_none()
        );
    }

    #[test]
    fn read_hwmon_sensor_names_the_hottest_sensor_label_or_temp_stem_9354() {
        let root = tempfile::tempdir().unwrap();
        chip(
            root.path(),
            "hwmon2",
            "k10temp",
            &[
                ("temp1_input", "65800"),
                ("temp1_label", "Tctl"),
                ("temp3_input", "81250"),
                ("temp3_label", "Tccd1"),
                ("temp4_input", "43000"),
                ("temp4_label", "Tccd2"),
            ],
        );
        chip(root.path(), "hwmon0", "nvme", &[("temp1_input", "99000")]);
        assert_eq!(
            read_hwmon_sensor(root.path()),
            Some(SensorReading {
                temperature_c: 81.25,
                sensor: "k10temp/Tccd1".to_string(),
            })
        );

        let unlabeled = tempfile::tempdir().unwrap();
        chip(
            unlabeled.path(),
            "hwmon1",
            "coretemp",
            &[("temp2_input", "88000")],
        );
        assert_eq!(
            read_hwmon_sensor(unlabeled.path()),
            Some(SensorReading {
                temperature_c: 88.0,
                sensor: "coretemp/temp2".to_string(),
            })
        );
    }

    #[test]
    fn cooldown_snapshot_reports_sensor_release_line_cooling_since_and_sample_time_9354() {
        let base = Instant::now();
        let wall_base = DateTime::<Utc>::from_timestamp(1_800_000_000, 0).unwrap();
        let wall = |secs: i64| wall_base + chrono::Duration::seconds(secs);
        let rfc = |secs: i64| wall(secs).to_rfc3339_opts(SecondsFormat::Nanos, true);
        let sample = |temp: f64, sensor: &str| {
            Some(SensorReading {
                temperature_c: temp,
                sensor: sensor.to_string(),
            })
        };

        let mut gate = CoolDown::new();
        let initial = gate.snapshot(85);
        assert_eq!(initial.temperature_c, None);
        assert_eq!(initial.sensor, None);
        assert_eq!(initial.ceiling_c, 85);
        assert_eq!(initial.release_line_c, Some(80));
        assert!(!initial.holding);
        assert_eq!(initial.cooling_since, None);
        assert_eq!(initial.cooldown_window_secs, 180);
        assert_eq!(initial.last_sample_at, None);

        assert!(
            gate.observe_sample(sample(75.0, "k10temp/Tctl"), 85, at(base, 0), wall(0))
                .is_none()
        );
        let warm = gate.snapshot(85);
        assert_eq!(warm.temperature_c, Some(75.0));
        assert_eq!(warm.sensor.as_deref(), Some("k10temp/Tctl"));
        assert!(!warm.holding);
        assert_eq!(warm.cooling_since, None);
        assert_eq!(warm.last_sample_at.as_deref(), Some(rfc(0).as_str()));

        assert!(
            gate.observe_sample(sample(86.0, "k10temp/Tccd1"), 85, at(base, 30), wall(30))
                .is_some()
        );
        let hot = gate.snapshot(85);
        assert_eq!(hot.temperature_c, Some(86.0));
        assert_eq!(hot.sensor.as_deref(), Some("k10temp/Tccd1"));
        assert!(hot.holding);
        assert_eq!(hot.cooling_since, None);
        assert_eq!(hot.last_sample_at.as_deref(), Some(rfc(30).as_str()));

        assert!(
            gate.observe_sample(sample(80.0, "k10temp/Tccd1"), 85, at(base, 60), wall(60))
                .is_some()
        );
        assert_eq!(gate.snapshot(85).cooling_since, None);

        assert!(
            gate.observe_sample(sample(73.5, "k10temp/Tccd1"), 85, at(base, 90), wall(90))
                .is_some()
        );
        let cooling = gate.snapshot(85);
        assert!(cooling.holding);
        assert_eq!(cooling.cooling_since.as_deref(), Some(rfc(90).as_str()));
        assert_eq!(cooling.last_sample_at.as_deref(), Some(rfc(90).as_str()));

        assert!(
            gate.observe_sample(sample(65.8, "k10temp/Tctl"), 85, at(base, 150), wall(150))
                .is_some()
        );
        let still_cooling = gate.snapshot(85);
        assert!(still_cooling.holding);
        assert_eq!(still_cooling.temperature_c, Some(65.8));
        assert_eq!(still_cooling.sensor.as_deref(), Some("k10temp/Tctl"));
        assert_eq!(
            still_cooling.cooling_since.as_deref(),
            Some(rfc(90).as_str())
        );
        assert_eq!(
            still_cooling.last_sample_at.as_deref(),
            Some(rfc(150).as_str())
        );

        assert!(
            gate.observe_sample(sample(80.5, "k10temp/Tccd1"), 85, at(base, 180), wall(180))
                .is_some()
        );
        assert_eq!(gate.snapshot(85).cooling_since, None);

        assert!(
            gate.observe_sample(sample(70.0, "k10temp/Tctl"), 85, at(base, 210), wall(210))
                .is_some()
        );
        assert_eq!(
            gate.snapshot(85).cooling_since.as_deref(),
            Some(rfc(210).as_str())
        );
        assert!(
            gate.observe_sample(sample(70.0, "k10temp/Tctl"), 85, at(base, 389), wall(389))
                .is_some()
        );
        assert!(gate.snapshot(85).holding);
        assert!(
            gate.observe_sample(sample(70.0, "k10temp/Tctl"), 85, at(base, 390), wall(390))
                .is_none()
        );
        let released = gate.snapshot(85);
        assert!(!released.holding);
        assert_eq!(released.cooling_since, None);
        assert_eq!(released.last_sample_at.as_deref(), Some(rfc(390).as_str()));

        let disabled = gate.snapshot(0);
        assert_eq!(disabled.ceiling_c, 0);
        assert_eq!(disabled.release_line_c, None);
        assert!(!disabled.holding);
        assert_eq!(disabled.cooling_since, None);
    }

    #[test]
    fn an_unsupported_read_advances_only_the_attempt_time_not_the_temperature_time_9363() {
        let base = Instant::now();
        let wall_base = DateTime::<Utc>::from_timestamp(1_800_000_000, 0).unwrap();
        let wall = |secs: i64| wall_base + chrono::Duration::seconds(secs);
        let rfc = |secs: i64| wall(secs).to_rfc3339_opts(SecondsFormat::Nanos, true);

        let mut gate = CoolDown::new();
        assert_eq!(gate.snapshot(85).temperature_sampled_at, None);

        let sample = Some(SensorReading {
            temperature_c: 72.0,
            sensor: "k10temp/Tctl".to_string(),
        });
        assert!(
            gate.observe_sample(sample, 85, at(base, 0), wall(0))
                .is_none()
        );
        let measured = gate.snapshot(85);
        assert_eq!(measured.last_sample_at.as_deref(), Some(rfc(0).as_str()));
        assert_eq!(
            measured.temperature_sampled_at.as_deref(),
            Some(rfc(0).as_str())
        );

        assert!(
            gate.observe_sample(None, 85, at(base, 30), wall(30))
                .is_none()
        );
        let failed = gate.snapshot(85);
        assert_eq!(failed.last_sample_at.as_deref(), Some(rfc(30).as_str()));
        assert_eq!(failed.temperature_c, Some(72.0));
        assert_eq!(failed.sensor.as_deref(), Some("k10temp/Tctl"));
        assert_eq!(
            failed.temperature_sampled_at.as_deref(),
            Some(rfc(0).as_str())
        );

        let sample = Some(SensorReading {
            temperature_c: 74.0,
            sensor: "k10temp/Tctl".to_string(),
        });
        assert!(
            gate.observe_sample(sample, 85, at(base, 60), wall(60))
                .is_none()
        );
        let recovered = gate.snapshot(85);
        assert_eq!(recovered.temperature_c, Some(74.0));
        assert_eq!(
            recovered.temperature_sampled_at.as_deref(),
            Some(rfc(60).as_str())
        );
        assert_eq!(
            recovered.last_sample_at.as_deref(),
            recovered.temperature_sampled_at.as_deref()
        );
    }
}
