use crate::host_tuning::{
    Bounds, GeneratedPresets, HostProfile, RESOURCE_KEYS, Reading, ResourceProbe, SwitchReceipt,
    TuningConfiguration, TuningState, Values,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const DAY_PRESET: &str = "day/shared";
pub const NIGHT_PRESET: &str = "night/all-out";
pub const DEDICATED_PRESET: &str = "dedicated";

const GIB: u64 = 1_073_741_824;
const MAX_PLANNED_RESERVE: u8 = 90;
const CPU_BUDGET: &str = "hub_build_cpu_percent";
const MEMORY_FLOOR: &str = "governor_min_avail_mem_gb";
const SYSTEM_AND_ONE_BUILD_GIB: u64 = 12;
const DISK_FLOORS: [&str; 3] = [
    "governor_min_free_disk_gb",
    "sandbox_min_free_gib",
    "disk_pressure_min_free_gb",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TuneOption {
    pub answer: String,
    pub profile: HostProfile,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TuneQuestion {
    pub question: String,
    pub options: Vec<TuneOption>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TuneSetting {
    pub key: String,
    pub current: Option<u64>,
    pub value: u64,
    pub reason: String,
    pub applies: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunePreset {
    pub name: String,
    pub settings: Vec<TuneSetting>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TunePlan {
    pub revision: u64,
    pub profile: HostProfile,
    pub question: Option<TuneQuestion>,
    /// Format: the first preset is the one to apply now.
    pub presets: Vec<TunePreset>,
    pub configuration: TuningConfiguration,
    /// Format: planned preset names a save passes back as `tuned`.
    pub tuned: BTreeSet<String>,
    pub needs_save: bool,
    pub left_unchanged: BTreeMap<String, String>,
    pub warnings: Vec<String>,
    pub planning_cpus: Reading<f64>,
    pub planning_memory_bytes: Reading<u64>,
    /// Format: which memory limit the plan was sized against, in plain words.
    pub memory_scope: String,
    pub probe: ResourceProbe,
    pub actual: Values,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TuneOutcome {
    pub plan: TunePlan,
    /// Format: `null` when the plan only asks its question and nothing was saved or applied.
    pub receipt: Option<SwitchReceipt>,
}

pub struct PlanEvidence {
    pub probe: ResourceProbe,
    /// Format: CPUs RSI could use before its own CPU budget is subtracted.
    pub planning_cpus: Reading<f64>,
    /// Format: CPUs that `hub_build_cpu_percent` is a percent of.
    pub host_cpus: u64,
    pub planning_memory_bytes: Reading<u64>,
    pub memory_scope: String,
    /// Format: why no CPU cap can be enforced here; `None` when it can.
    pub cpu_cap_gap: Option<String>,
    pub actual: Values,
    pub generated: GeneratedPresets,
}

fn known<T: Copy>(reading: &Reading<T>) -> Option<T> {
    match reading {
        Reading::Known { value } => Some(*value),
        Reading::Unknown { .. } | Reading::Unsupported => None,
    }
}

fn question() -> TuneQuestion {
    let option = |answer: &str, profile| TuneOption {
        answer: answer.into(),
        profile,
    };
    TuneQuestion {
        question: "Do you also use this computer yourself while RSI works?".into(),
        options: vec![
            option("No, it is only for RSI", HostProfile::Dedicated),
            option(
                "Yes, for light things such as video or a small game",
                HostProfile::Shared {
                    reserve_percent: 15,
                },
            ),
            option(
                "Yes, for heavy work",
                HostProfile::Shared {
                    reserve_percent: 40,
                },
            ),
        ],
    }
}

struct Host {
    cpu_capacity: Option<f64>,
    host_cpus: u64,
    ram_gib: Option<u64>,
    memory_floor_limit_gib: Option<u64>,
    disk_free_gib: Option<u64>,
    cpu_cap_gap: Option<String>,
}

#[derive(Default)]
struct Derived {
    values: Vec<(&'static str, u64, String)>,
    skipped: BTreeMap<String, String>,
    warnings: Vec<String>,
}

impl Derived {
    fn set(&mut self, key: &'static str, value: u64, reason: impl Into<String>) {
        self.values.push((key, value, reason.into()));
    }
    fn skip(&mut self, keys: &[&str], why: &str) {
        for key in keys {
            self.skipped.insert((*key).into(), why.into());
        }
    }
}

fn highest_workable_floor(bytes: u64) -> u64 {
    let ram_gib = bytes.div_ceil(GIB);
    (ram_gib / 2)
        .min(ram_gib.saturating_sub(SYSTEM_AND_ONE_BUILD_GIB))
        .max((ram_gib / 4).clamp(1, 4))
        // #3532: rounding up must not demand memory a tiny host does not have.
        .min(bytes / (2 * GIB))
}

fn share(total: u64, reserve: u64) -> u64 {
    total.saturating_sub(total.saturating_mul(reserve) / 100)
}

fn derive(host: &Host, reserve: u8) -> Derived {
    let reserve = u64::from(reserve.min(MAX_PLANNED_RESERVE));
    let cpus = host.cpu_capacity.map(|capacity| {
        let total = (capacity.floor() as u64).max(1);
        (total.saturating_mul(100 - reserve) / 100).max(1)
    });
    let mut out = Derived::default();

    let capped = ["hub_build_cpu_percent", "worker_cpu_quota_percent"];
    match (&host.cpu_cap_gap, host.cpu_capacity, cpus) {
        (Some(gap), ..) => out.skip(&capped, gap),
        (None, Some(capacity), Some(cpus)) => {
            let percent = if reserve == 0 {
                100
            } else {
                (capacity * (100 - reserve) as f64 / host.host_cpus.max(1) as f64).floor() as u64
            };
            out.set(CPU_BUDGET, percent, "");
            out.set(
                "worker_cpu_quota_percent",
                (cpus / 2).clamp(1, 8) * 100,
                "one worker cannot take the whole computer",
            );
        }
        (None, ..) => out.skip(&capped, "CPU count unknown"),
    }

    match cpus {
        Some(cpus) => out.set(
            "host_load_admission_threshold",
            (cpus.saturating_mul(5) / 4).max(4),
            format!("new agents wait when the computer is busier than {cpus} CPUs can serve"),
        ),
        None => out.skip(&["host_load_admission_threshold"], "CPU count unknown"),
    }

    match (cpus, host.ram_gib) {
        (Some(cpus), Some(ram)) => {
            let ram = share(ram, reserve);
            let compilers = cpus.min(ram / 2).clamp(1, 64);
            let builds = (cpus / 4).min(ram / 8).clamp(1, 16);
            out.set(
                "agent_build_slots",
                compilers,
                "total compiler processes that fit the CPUs and memory",
            );
            out.set(
                "agent_build_jobs",
                (compilers / 2).clamp(1, 8),
                "one agent cannot use every compiler slot",
            );
            out.set(
                "governor_build_slots",
                builds,
                "builds at once, about 4 CPUs and 8 GiB each",
            );
            out.set(
                "governor_check_slots",
                (builds / 2).max(1),
                "quick checks at once, half of the build slots",
            );
            out.set(
                "governor_lander_slots",
                (builds / 2).max(1),
                "landing tests at once, half of the build slots",
            );
        }
        (cpus, _) => out.skip(
            &[
                "agent_build_slots",
                "agent_build_jobs",
                "governor_build_slots",
                "governor_check_slots",
                "governor_lander_slots",
            ],
            if cpus.is_none() {
                "CPU count unknown"
            } else {
                "memory size unknown"
            },
        ),
    }

    match host.ram_gib.zip(host.memory_floor_limit_gib) {
        Some((ram, most)) => {
            let wanted = (ram / 4).clamp(1, 8) + ram.saturating_mul(reserve) / 100;
            let reason = if most == 0 {
                "too little memory to hold any back without stopping every build"
            } else {
                if wanted > most {
                    out.warnings.push(format!(
                        "Only {most} GiB of memory can be held back here without stopping builds; the rest of your share relies on fewer builds."
                    ));
                }
                "builds wait rather than make the computer swap"
            };
            out.set(MEMORY_FLOOR, wanted.min(most), reason);
        }
        None => out.skip(&[MEMORY_FLOOR], "memory size unknown"),
    }

    let retention = [
        "agent_build_sccache_cache_gib",
        "target_pool_keep",
        "sandbox_build_cache_reclaim_ttl_secs",
    ];
    match host.disk_free_gib {
        Some(free) => {
            let (cache, pools, ttl, room) = match free {
                0..100 => (5, 1, 60 * 60, "little"),
                100..400 => (10, 2, 6 * 60 * 60, "moderate"),
                _ => (30, 3, 24 * 60 * 60, "plenty of"),
            };
            let reason = format!("{room} free disk space");
            for (key, value) in retention.into_iter().zip([cache, pools, ttl]) {
                out.set(key, value, reason.clone());
            }
        }
        None => out.skip(&retention, "free disk space unknown"),
    }
    out.skip(&DISK_FLOORS, "safety limit that tuning never changes");
    out
}

fn writable_name(
    configuration: &TuningConfiguration,
    generated: &GeneratedPresets,
    base: &str,
    values: &Values,
) -> Result<String, String> {
    std::iter::once(base.to_string())
        .chain(std::iter::once(format!("{base} tuned")))
        .chain((2..32).map(|n| format!("{base} tuned {n}")))
        .find(|name| {
            configuration
                .presets
                .get(name)
                .is_none_or(|saved| saved == values || generated.get(name) == Some(saved))
        })
        .ok_or_else(|| format!("{base}: every tuned preset name holds values of your own"))
}

fn warn_once(warnings: &mut Vec<String>, warning: String) {
    if !warnings.contains(&warning) {
        warnings.push(warning);
    }
}

/// # Errors
/// Returns a message when the saved document plus the generated presets is not a valid configuration.
pub fn plan(
    state: &TuningState,
    requested: Option<HostProfile>,
    evidence: PlanEvidence,
    range: impl Fn(&str) -> Option<(u64, u64)>,
) -> Result<TunePlan, String> {
    let profile = requested
        .filter(|profile| *profile != HostProfile::Unconfigured)
        .unwrap_or_else(|| state.configuration.profile.clone());
    let mut plan = TunePlan {
        revision: state.revision,
        profile: profile.clone(),
        question: None,
        presets: Vec::new(),
        configuration: state.configuration.clone(),
        tuned: BTreeSet::new(),
        needs_save: false,
        left_unchanged: BTreeMap::new(),
        warnings: Vec::new(),
        planning_cpus: evidence.planning_cpus,
        planning_memory_bytes: evidence.planning_memory_bytes,
        memory_scope: evidence.memory_scope,
        probe: evidence.probe,
        actual: evidence.actual,
    };
    let targets: Vec<(&str, u8)> = match profile {
        HostProfile::Unconfigured => {
            plan.question = Some(question());
            return Ok(plan);
        }
        HostProfile::Dedicated => vec![(DEDICATED_PRESET, 0)],
        HostProfile::Shared { reserve_percent } => {
            if reserve_percent > MAX_PLANNED_RESERVE {
                plan.warnings.push(format!(
                    "Values are planned for at most {MAX_PLANNED_RESERVE}% kept free, so RSI can still work."
                ));
            }
            vec![(DAY_PRESET, reserve_percent), (NIGHT_PRESET, 0)]
        }
    };
    let host = Host {
        cpu_capacity: known(&plan.planning_cpus),
        host_cpus: evidence.host_cpus,
        ram_gib: known(&plan.planning_memory_bytes).map(|bytes| bytes.div_ceil(GIB)),
        memory_floor_limit_gib: known(&plan.planning_memory_bytes).map(highest_workable_floor),
        disk_free_gib: known(&plan.probe.sandbox_base_free_bytes).map(|bytes| bytes / GIB),
        cpu_cap_gap: evidence.cpu_cap_gap,
    };
    if host.cpu_cap_gap.is_some() && matches!(profile, HostProfile::Shared { .. }) {
        plan.warnings.push(
            "No CPU cap can be enforced here; your share is kept free only by running fewer builds."
                .into(),
        );
    }

    let mut not_undoable = BTreeSet::new();
    for (base, reserve) in &targets {
        let reserve = (*reserve).min(MAX_PLANNED_RESERVE);
        let derived = derive(&host, reserve);
        plan.left_unchanged = derived.skipped;
        for warning in derived.warnings {
            warn_once(&mut plan.warnings, warning);
        }
        let mut settings = Vec::new();
        for (key, wanted, mut reason) in derived.values {
            let (low, high) = range(key).ok_or_else(|| format!("{key}: no supported range"))?;
            let mut value = wanted.clamp(low, high);
            let bound = plan
                .configuration
                .bounds
                .entry(key.into())
                .or_insert(Bounds {
                    min: low,
                    max: high,
                });
            if key == MEMORY_FLOOR
                && let Some(most) = host.memory_floor_limit_gib
                && bound.min > most
            {
                let why = format!(
                    "your saved limit {}..{} would keep every build waiting here; at most {most} GiB works",
                    bound.min, bound.max
                );
                warn_once(&mut plan.warnings, format!("{key} is not tuned: {why}."));
                plan.left_unchanged.insert(key.into(), why);
                continue;
            }
            let limited = value.clamp(bound.min, bound.max);
            let held = (limited != value)
                .then(|| format!("held by your saved limit {}..{}", bound.min, bound.max));
            value = limited;
            if key == CPU_BUDGET
                && let Some(capacity) = host.cpu_capacity
            {
                let cap = (host.host_cpus.saturating_mul(value) as f64 / 100.0)
                    .max(1.0)
                    .min(capacity);
                reason = format!(
                    "{value}% of {} host CPUs: RSI can use at most {cap:.1} of the {capacity:.1} CPUs open to it",
                    host.host_cpus
                );
                if let Some(held) = held {
                    reason = format!("{reason}; {held}");
                }
                let free = capacity - cap;
                if free + 0.05 < capacity * f64::from(reserve) / 100.0 {
                    warn_once(
                        &mut plan.warnings,
                        format!(
                            "Only {free:.1} of {capacity:.1} CPUs stay free, less than your {reserve}% share."
                        ),
                    );
                }
            } else if let Some(held) = held {
                reason = held;
            }
            settings.push(TuneSetting {
                key: key.into(),
                current: plan.actual.get(key).copied(),
                value,
                reason,
                applies: RESOURCE_KEYS
                    .iter()
                    .find(|(known, _)| *known == key)
                    .map_or("unknown", |(_, class)| *class)
                    .into(),
            });
        }
        if settings.is_empty() {
            return Err("nothing could be measured on this computer; no preset planned".into());
        }
        let values: Values = settings
            .iter()
            .map(|setting| (setting.key.clone(), setting.value))
            .collect();
        let prior: Values = settings
            .iter()
            .filter_map(|setting| Some((setting.key.clone(), setting.current?)))
            .collect();
        not_undoable.extend(plan.configuration.outside_limits(&prior));
        let name = writable_name(&plan.configuration, &evidence.generated, base, &values)?;
        if name != *base {
            plan.warnings.push(format!(
                "Your preset {base} is kept as it is; the tuned values go to {name}."
            ));
        }
        let rewritten = plan.configuration.presets.get(&name) != Some(&values);
        if rewritten || evidence.generated.get(&name) == Some(&values) {
            plan.tuned.insert(name.clone());
        }
        if rewritten {
            if plan.configuration.presets.contains_key(&name) {
                plan.warnings.push(format!(
                    "{name} came from an earlier tune and gets new values."
                ));
            }
            plan.configuration.presets.insert(name.clone(), values);
        }
        plan.presets.push(TunePreset { name, settings });
    }

    if let (Some(first), Some(available)) =
        (plan.presets.first(), known(&plan.probe.available_ram_bytes))
        && let Some(floor) = first.settings.iter().find(|s| s.key == MEMORY_FLOOR)
        && floor.value > available / GIB
    {
        let warning = format!(
            "Only {:.1} GiB of memory is available now, below the {} GiB floor in {}: builds wait until memory frees.",
            available as f64 / GIB as f64,
            floor.value,
            first.name
        );
        plan.warnings.push(warning);
    }
    if !not_undoable.is_empty() {
        let blocked: Vec<_> = not_undoable.into_iter().collect();
        plan.warnings.insert(
            0,
            format!(
                "Undo could not restore any of this switch: your saved limits exclude the current {}.",
                blocked.join(", ")
            ),
        );
    }

    if plan.configuration.live_session_cap_guidance.is_none()
        && let (Some(capacity), Some(ram), Some((_, reserve))) =
            (host.cpu_capacity, host.ram_gib, targets.first())
    {
        let cpus = (capacity.floor() as u64).max(1);
        let reserve = u64::from((*reserve).min(MAX_PLANNED_RESERVE));
        let sessions = share(cpus, reserve).min(share(ram, reserve) / 4);
        plan.configuration.live_session_cap_guidance = u32::try_from(sessions.clamp(1, 64)).ok();
    }
    plan.configuration.profile = profile;
    plan.configuration.validate()?;
    plan.needs_save = plan.configuration != state.configuration;
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_tuning::ConfigureHostTuning;

    fn range(key: &str) -> Option<(u64, u64)> {
        Some(match key {
            "worker_cpu_quota_percent" => (0, 102_400),
            "hub_build_cpu_percent" => (10, 100),
            "governor_build_slots" | "governor_check_slots" | "governor_lander_slots" => (1, 16),
            "agent_build_jobs" => (1, 32),
            "agent_build_slots" => (1, 64),
            "target_pool_keep" => (1, 8),
            _ => (0, 2_592_000),
        })
    }

    fn evidence(cpus: u64, ram_gib: u64, disk_gib: u64) -> PlanEvidence {
        let known = |value| Reading::Known { value };
        PlanEvidence {
            probe: ResourceProbe {
                effective_cpus: Reading::Known { value: cpus as f64 },
                cgroup_cpu_quota: Reading::Unsupported,
                cgroup: Reading::Unsupported,
                total_ram_bytes: known(ram_gib * GIB),
                available_ram_bytes: Reading::Unsupported,
                data_dir_free_bytes: known(disk_gib * GIB),
                sandbox_base_free_bytes: known(disk_gib * GIB),
                load_average: Reading::Unsupported,
                cpu_temperature_c: Reading::Unsupported,
                accelerators: Reading::Unsupported,
            },
            planning_cpus: Reading::Known { value: cpus as f64 },
            host_cpus: cpus,
            planning_memory_bytes: known(ram_gib * GIB),
            memory_scope: "all host RAM".into(),
            cpu_cap_gap: None,
            actual: [("host_load_admission_threshold".into(), 40)].into(),
            generated: GeneratedPresets::new(),
        }
    }

    #[derive(Default)]
    struct Saved {
        state: TuningState,
        generated: GeneratedPresets,
    }

    impl Saved {
        fn save(&mut self, configuration: TuningConfiguration, tuned: BTreeSet<String>) {
            let request = ConfigureHostTuning {
                expected_revision: self.state.revision,
                configuration,
                tuned,
                hand_saved: BTreeSet::new(),
            };
            self.generated = request.generated_after(&self.generated);
            self.state.configuration = request.configuration;
        }
        fn tune(&self, mut evidence: PlanEvidence) -> TunePlan {
            evidence.generated = self.generated.clone();
            dedicated(&self.state, evidence)
        }
        fn edit(&mut self, name: &str, key: &str, value: u64) {
            let mut configuration = self.state.configuration.clone();
            configuration
                .presets
                .get_mut(name)
                .unwrap()
                .insert(key.into(), value);
            self.save(configuration, BTreeSet::new());
        }
    }

    fn values(plan: &TunePlan, name: &str) -> Values {
        plan.configuration.presets[name].clone()
    }

    #[test]
    fn unanswered_preference_asks_one_question_and_plans_nothing() {
        let plan = plan(&TuningState::default(), None, evidence(32, 64, 900), range).unwrap();
        let question = plan.question.unwrap();
        assert_eq!(question.options.len(), 3);
        assert_eq!(question.options[0].profile, HostProfile::Dedicated);
        assert_eq!(plan.presets, Vec::new());
        assert_eq!(plan.configuration, TuningConfiguration::default());
        assert_eq!(plan.needs_save, false);
    }

    #[test]
    fn shared_host_gets_a_day_preset_with_reserve_and_a_night_preset_without() {
        let shared = HostProfile::Shared {
            reserve_percent: 15,
        };
        let plan = plan(
            &TuningState::default(),
            Some(shared.clone()),
            evidence(32, 64, 900),
            range,
        )
        .unwrap();
        let day = values(&plan, DAY_PRESET);
        let night = values(&plan, NIGHT_PRESET);
        assert_eq!(plan.presets[0].name, DAY_PRESET);
        assert_eq!(day["hub_build_cpu_percent"], 85);
        assert_eq!(night["hub_build_cpu_percent"], 100);
        assert_eq!(day["agent_build_slots"], 27);
        assert_eq!(night["agent_build_slots"], 32);
        assert_eq!(day["governor_build_slots"], 6);
        assert_eq!(night["governor_build_slots"], 8);
        assert_eq!(day["governor_min_avail_mem_gb"], 17);
        assert_eq!(night["governor_min_avail_mem_gb"], 8);
        assert_eq!(
            day.keys().collect::<Vec<_>>(),
            night.keys().collect::<Vec<_>>()
        );
        assert_eq!(plan.configuration.profile, shared);
        plan.configuration.validate().unwrap();
    }

    #[test]
    fn small_and_large_dedicated_hosts_stay_within_their_resources() {
        let small = plan(
            &TuningState::default(),
            Some(HostProfile::Dedicated),
            evidence(2, 4, 40),
            range,
        )
        .unwrap();
        let low = values(&small, DEDICATED_PRESET);
        assert_eq!(low["agent_build_slots"], 2);
        assert_eq!(low["agent_build_jobs"], 1);
        assert_eq!(low["governor_build_slots"], 1);
        assert_eq!(low["governor_min_avail_mem_gb"], 1);
        assert_eq!(low["target_pool_keep"], 1);
        assert_eq!(low["agent_build_sccache_cache_gib"], 5);

        let large = plan(
            &TuningState::default(),
            Some(HostProfile::Dedicated),
            evidence(64, 256, 2000),
            range,
        )
        .unwrap();
        let high = values(&large, DEDICATED_PRESET);
        assert_eq!(high["agent_build_slots"], 64);
        assert_eq!(high["governor_build_slots"], 16);
        assert_eq!(high["worker_cpu_quota_percent"], 800);
        assert_eq!(high["target_pool_keep"], 3);
        assert_eq!(large.configuration.live_session_cap_guidance, Some(64));
    }

    #[test]
    fn little_memory_limits_builds_on_a_many_core_host() {
        let plan = plan(
            &TuningState::default(),
            Some(HostProfile::Dedicated),
            evidence(32, 16, 900),
            range,
        )
        .unwrap();
        let values = values(&plan, DEDICATED_PRESET);
        assert_eq!(values["governor_build_slots"], 2);
        assert_eq!(values["agent_build_slots"], 8);
    }

    #[test]
    fn missing_probes_and_missing_quota_support_leave_settings_alone_with_a_reason() {
        let mut gaps = evidence(8, 16, 900);
        gaps.probe.total_ram_bytes = Reading::Unsupported;
        gaps.planning_memory_bytes = Reading::Unsupported;
        gaps.probe.sandbox_base_free_bytes = Reading::Unknown {
            reason: "disk free unavailable".into(),
        };
        gaps.cpu_cap_gap = Some("CPU caps need Linux with systemd".into());
        let plan = plan(
            &TuningState::default(),
            Some(HostProfile::Shared {
                reserve_percent: 15,
            }),
            gaps,
            range,
        )
        .unwrap();
        assert_eq!(
            values(&plan, DAY_PRESET),
            Values::from([("host_load_admission_threshold".into(), 7)])
        );
        assert_eq!(
            plan.left_unchanged["hub_build_cpu_percent"],
            "CPU caps need Linux with systemd"
        );
        assert_eq!(
            plan.left_unchanged["governor_build_slots"],
            "memory size unknown"
        );
        assert_eq!(
            plan.left_unchanged["target_pool_keep"],
            "free disk space unknown"
        );
        assert!(plan.warnings[0].contains("No CPU cap"));
    }

    #[test]
    fn saved_limits_bind_and_a_rerun_with_the_same_evidence_changes_nothing() {
        let mut state = TuningState::default();
        state.configuration.profile = HostProfile::Dedicated;
        state.configuration.bounds.insert(
            "host_load_admission_threshold".into(),
            Bounds { min: 10, max: 20 },
        );
        state.configuration.live_session_cap_guidance = Some(3);
        let first = plan(&state, None, evidence(32, 64, 900), range).unwrap();
        assert_eq!(
            values(&first, DEDICATED_PRESET)["host_load_admission_threshold"],
            20
        );
        let held = first.presets[0]
            .settings
            .iter()
            .find(|setting| setting.key == "host_load_admission_threshold")
            .unwrap();
        assert_eq!(held.reason, "held by your saved limit 10..20");
        assert!(first.warnings[0].contains("host_load_admission_threshold=40"));
        assert_eq!(first.configuration.live_session_cap_guidance, Some(3));
        assert!(first.needs_save);
        state.configuration = first.configuration.clone();
        let again = plan(&state, None, evidence(32, 64, 900), range).unwrap();
        assert_eq!(again.configuration, state.configuration);
        assert_eq!(again.needs_save, false);
    }

    fn dedicated(state: &TuningState, evidence: PlanEvidence) -> TunePlan {
        plan(state, Some(HostProfile::Dedicated), evidence, range).unwrap()
    }

    fn shared(state: &TuningState, reserve_percent: u8, evidence: PlanEvidence) -> TunePlan {
        let profile = HostProfile::Shared { reserve_percent };
        plan(state, Some(profile), evidence, range).unwrap()
    }

    #[test]
    fn a_large_reserve_on_a_small_computer_still_leaves_builds_able_to_start() {
        let state = TuningState::default();
        let plan = shared(&state, 90, evidence(12, 16, 900));
        assert_eq!(values(&plan, DAY_PRESET)[MEMORY_FLOOR], 4);
        assert!(plan.warnings.iter().any(|w| w.starts_with("Only 4 GiB")));
        for ram in [4, 8, 16, 24, 32, 64, 256] {
            let plan = shared(&state, 90, evidence(12, ram, 900));
            let floor = values(&plan, DAY_PRESET)[MEMORY_FLOOR];
            assert!(floor <= ram / 2, "{ram} GiB: {floor}");
            assert!(floor <= 4 || floor + SYSTEM_AND_ONE_BUILD_GIB <= ram);
        }
    }

    #[test]
    fn a_saved_limit_that_would_stop_every_build_is_declined_with_the_reason() {
        let mut state = TuningState::default();
        state
            .configuration
            .bounds
            .insert(MEMORY_FLOOR.into(), Bounds { min: 18, max: 18 });
        let plan = dedicated(&state, evidence(12, 16, 900));
        assert_eq!(values(&plan, DEDICATED_PRESET).get(MEMORY_FLOOR), None);
        assert!(plan.left_unchanged[MEMORY_FLOOR].contains("at most 4 GiB works"));
        assert!(plan.warnings.iter().any(|w| w.contains(MEMORY_FLOOR)));
    }

    #[test]
    fn a_container_is_sized_by_its_memory_limit_not_the_computer() {
        let mut constrained = evidence(32, 256, 900);
        constrained.planning_memory_bytes = Reading::Known { value: 8 * GIB };
        constrained.memory_scope = "a cgroup limit of 8.0 GiB".into();
        constrained.probe.available_ram_bytes = Reading::Known { value: GIB };
        let plan = dedicated(&TuningState::default(), constrained);
        let planned = values(&plan, DEDICATED_PRESET);
        assert_eq!(planned["governor_build_slots"], 1);
        assert_eq!(planned["agent_build_slots"], 4);
        assert_eq!(planned[MEMORY_FLOOR], 2);
        assert_eq!(plan.memory_scope, "a cgroup limit of 8.0 GiB");
        assert!(plan.warnings.iter().any(|w| w.contains("available now")));
    }

    #[test]
    fn the_cpu_budget_is_a_share_of_host_threads_that_respects_an_outer_quota() {
        let state = TuningState::default();
        let mut quota = evidence(8, 64, 900);
        quota.host_cpus = 64;
        let plan = shared(&state, 40, quota);
        assert_eq!(values(&plan, DAY_PRESET)[CPU_BUDGET], 10);
        assert_eq!(values(&plan, NIGHT_PRESET)[CPU_BUDGET], 100);
        let budget = plan.presets[0]
            .settings
            .iter()
            .find(|setting| setting.key == CPU_BUDGET)
            .unwrap();
        assert!(budget.reason.contains("at most 6.4 of the 8.0 CPUs"));
        assert!(
            plan.warnings
                .iter()
                .any(|w| w.starts_with("Only 1.6 of 8.0"))
        );

        let mut half = evidence(32, 64, 900);
        half.host_cpus = 64;
        assert_eq!(
            values(&shared(&state, 40, half), DAY_PRESET)[CPU_BUDGET],
            30
        );
    }

    #[test]
    fn tuning_never_rewrites_a_preset_the_operator_saved() {
        let mut state = TuningState::default();
        let own = Values::from([("host_load_admission_threshold".into(), 9)]);
        state.configuration.bounds.insert(
            "host_load_admission_threshold".into(),
            Bounds { min: 0, max: 100 },
        );
        state
            .configuration
            .presets
            .insert(DEDICATED_PRESET.into(), own.clone());
        let tuned = format!("{DEDICATED_PRESET} tuned");
        let first = dedicated(&state, evidence(32, 64, 900));
        assert_eq!(first.presets[0].name, tuned);
        assert_eq!(first.configuration.presets[DEDICATED_PRESET], own);
        assert!(
            first
                .warnings
                .iter()
                .any(|w| w.contains("is kept as it is"))
        );

        let mut saved = Saved {
            state,
            ..Default::default()
        };
        saved.save(first.configuration, first.tuned);
        let smaller_disk = saved.tune(evidence(32, 64, 50));
        assert_eq!(smaller_disk.presets[0].name, tuned);
        assert_eq!(values(&smaller_disk, &tuned)["target_pool_keep"], 1);
        assert_eq!(smaller_disk.configuration.presets.len(), 2);

        saved.edit(&tuned, "host_load_admission_threshold", 11);
        let after_edit = saved.tune(evidence(32, 64, 50));
        assert_eq!(after_edit.presets[0].name, format!("{tuned} 2"));
        assert_eq!(
            after_edit.configuration.presets[&tuned],
            saved.state.configuration.presets[&tuned]
        );
    }

    #[test]
    fn a_value_chosen_by_hand_stays_even_when_it_equals_an_earlier_tune() {
        let mut saved = Saved::default();
        let first = saved.tune(evidence(32, 64, 900));
        assert_eq!(values(&first, DEDICATED_PRESET)["target_pool_keep"], 3);
        saved.save(first.configuration, first.tuned);
        let untouched = saved.tune(evidence(32, 64, 50));
        assert_eq!(values(&untouched, DEDICATED_PRESET)["target_pool_keep"], 1);

        saved.edit(DEDICATED_PRESET, "target_pool_keep", 2);
        saved.edit(DEDICATED_PRESET, "target_pool_keep", 3);
        let later = saved.tune(evidence(32, 64, 50));
        assert_eq!(values(&later, DEDICATED_PRESET)["target_pool_keep"], 3);
        let copy = format!("{DEDICATED_PRESET} tuned");
        assert_eq!(later.presets[0].name, copy);
        assert_eq!(values(&later, &copy)["target_pool_keep"], 1);
    }

    #[test]
    fn a_computer_below_one_gib_gets_no_memory_floor_it_could_never_meet() {
        let tiny = || {
            let mut tiny = evidence(2, 1, 40);
            let measured = Reading::Known { value: 768 << 20 };
            tiny.probe.total_ram_bytes = measured.clone();
            tiny.planning_memory_bytes = measured;
            tiny
        };
        let state = TuningState::default();
        let own = dedicated(&state, tiny());
        assert_eq!(values(&own, DEDICATED_PRESET)[MEMORY_FLOOR], 0);
        let day = shared(&state, 90, tiny());
        assert_eq!(values(&day, DAY_PRESET)[MEMORY_FLOOR], 0);
        assert_eq!(values(&day, NIGHT_PRESET)[MEMORY_FLOOR], 0);

        let mut limited = TuningState::default();
        limited
            .configuration
            .bounds
            .insert(MEMORY_FLOOR.into(), Bounds { min: 1, max: 4 });
        let declined = dedicated(&limited, tiny());
        assert_eq!(values(&declined, DEDICATED_PRESET).get(MEMORY_FLOOR), None);
        assert!(declined.left_unchanged[MEMORY_FLOOR].contains("at most 0 GiB works"));
    }

    #[test]
    fn a_planned_preset_holds_only_the_values_the_plan_shows() {
        let mut state = TuningState::default();
        state.configuration = dedicated(&state, evidence(32, 64, 900)).configuration;
        let mut no_disk = evidence(32, 64, 900);
        no_disk.probe.sandbox_base_free_bytes = Reading::Unsupported;
        let plan = dedicated(&state, no_disk);
        let shown: Values = plan.presets[0]
            .settings
            .iter()
            .map(|setting| (setting.key.clone(), setting.value))
            .collect();
        assert_eq!(values(&plan, &plan.presets[0].name), shown);
        assert_eq!(shown.get("target_pool_keep"), None);
        assert_eq!(
            plan.left_unchanged["target_pool_keep"],
            "free disk space unknown"
        );
    }

    #[test]
    fn every_current_value_that_would_block_undo_is_named_first() {
        let mut state = TuningState::default();
        for key in ["host_load_admission_threshold", "target_pool_keep"] {
            state
                .configuration
                .bounds
                .insert(key.into(), Bounds { min: 1, max: 2 });
        }
        let mut live = evidence(32, 64, 900);
        live.actual.insert("target_pool_keep".into(), 7);
        let plan = shared(&state, 95, live);
        assert_eq!(
            plan.warnings[0],
            "Undo could not restore any of this switch: your saved limits exclude the current host_load_admission_threshold=40, target_pool_keep=7."
        );
    }
}
