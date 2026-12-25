//! #1046: operator-bounded daemon settings the appointed manager may correct.
//!
//! The curated allowlist below names the operational knobs that can stop the
//! whole fleet (sandbox capacity and reclaim pressure). The operator marks a key
//! manager-adjustable by giving it `min`/`max` bounds in the manager policy and
//! grants the separate `DaemonSettings` capability. Spend policy, credentials,
//! appointment and scope are never in this table (AGENTS.md rule 10).

use serde::{Deserialize, Serialize};

/// One curated, manager-adjustable daemon setting and its hard range (the range
/// the daemon itself accepts; operator bounds must sit inside it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdjustableDaemonSetting {
    /// Daemon settings registry key (`UpdateDaemonConfig` field name).
    pub key: &'static str,
    /// Operator-facing label, as in the settings registry.
    pub label: &'static str,
    pub hard_min: u64,
    pub hard_max: u64,
    /// Values strictly between these two are refused although they sit in
    /// the hard range (a field with two units, e.g. #1254's percentage or
    /// tokens worker cap).
    pub excluded_between: Option<(u64, u64)>,
    /// #1977: built-in bounds that apply while the operator has set none for
    /// this key; an explicit operator bound replaces them (and may narrow).
    pub default_bounds: Option<(u64, u64)>,
}

/// The closed allowlist. Order is the TUI row order.
pub const MANAGER_ADJUSTABLE_DAEMON_SETTINGS: &[AdjustableDaemonSetting] = &[
    AdjustableDaemonSetting {
        key: "sandbox_max_source_roots",
        label: "Maximum sandbox roots",
        hard_min: 1,
        hard_max: 65_536,
        excluded_between: None,
        default_bounds: None,
    },
    AdjustableDaemonSetting {
        key: "sandbox_min_free_gib",
        label: "Minimum free space (GiB)",
        hard_min: 0,
        hard_max: 1024,
        excluded_between: None,
        default_bounds: None,
    },
    AdjustableDaemonSetting {
        key: "sandbox_build_cache_reclaim_high_watermark_pct",
        label: "Cache pressure high",
        hard_min: 2,
        hard_max: 99,
        excluded_between: None,
        default_bounds: None,
    },
    AdjustableDaemonSetting {
        key: "sandbox_build_cache_reclaim_low_watermark_pct",
        label: "Cache pressure low",
        hard_min: 1,
        hard_max: 98,
        excluded_between: None,
        default_bounds: None,
    },
    // #1254: `0` off, `1..=100` percent of the context window, or tokens in
    // `32_000..=2_000_000`; the daemon applies it with the same validation.
    AdjustableDaemonSetting {
        key: "worker_context_cap_tokens",
        label: "Worker context cap (0 off, 1-100 = % of window)",
        hard_min: 0,
        hard_max: 2_000_000,
        excluded_between: Some((100, 32_000)),
        default_bounds: None,
    },
    // #1777: deploy restarts per rolling hour; the ceiling is the
    // supervisor's own restart cap.
    AdjustableDaemonSetting {
        key: "deploy_restarts_per_hour",
        label: "Deploy restarts per hour",
        hard_min: 1,
        hard_max: 3,
        excluded_between: None,
        default_bounds: None,
    },
    // #1977: the operator's host-load guard and the merge-queue batch width.
    // Safe built-in bounds apply until the operator narrows them.
    AdjustableDaemonSetting {
        key: "host_load_admission_threshold",
        label: "Host load admission threshold",
        hard_min: 0,
        hard_max: 1024,
        excluded_between: None,
        default_bounds: Some((8, 64)),
    },
    AdjustableDaemonSetting {
        key: "rolling_queue_batch_size",
        label: "Rolling queue batch size",
        hard_min: 1,
        hard_max: 8,
        excluded_between: None,
        default_bounds: Some((1, 8)),
    },
    // #2123: the resource-governor concurrency limits and the full-QA cadence.
    // Managers can lower build/lander concurrency (or raise it back) and space
    // out full QA runs, e.g. to keep the operator's desktop cool; the built-in
    // bounds stop short of the daemon's own ceilings.
    AdjustableDaemonSetting {
        key: "governor_build_slots",
        label: "Build slots",
        hard_min: 1,
        hard_max: 16,
        excluded_between: None,
        default_bounds: Some((1, 4)),
    },
    AdjustableDaemonSetting {
        key: "governor_lander_slots",
        label: "Lander slots",
        hard_min: 1,
        hard_max: 16,
        excluded_between: None,
        default_bounds: Some((1, 5)),
    },
    // #7932: Managers may raise disk floors above the shipped defaults.
    AdjustableDaemonSetting {
        key: "governor_min_free_disk_gb",
        label: "Governor min free disk (GiB)",
        hard_min: 0,
        hard_max: 4096,
        excluded_between: None,
        default_bounds: Some((30, 250)),
    },
    AdjustableDaemonSetting {
        key: "root_min_free_gb",
        label: "Root min free disk (GiB)",
        hard_min: 0,
        hard_max: 4096,
        excluded_between: None,
        default_bounds: Some((80, 200)),
    },
    AdjustableDaemonSetting {
        key: "rolling_queue_full_qa_interval_mins",
        label: "Merge queue full-QA interval (min)",
        hard_min: 0,
        hard_max: 240,
        excluded_between: None,
        default_bounds: Some((30, 240)),
    },
    // hub #3846: the wall-clock budget of one merge-queue lander run. The hard
    // range is the daemon's own (30..=1440); the built-in manager bound sits
    // inside it around the 60-minute default so a manager can give a slow gate
    // room or tighten a stuck one, but cannot park the queue for a day.
    AdjustableDaemonSetting {
        key: "rolling_queue_gate_timeout_mins",
        label: "Merge queue gate timeout (min)",
        hard_min: crate::rolling_queue::ROLLING_QUEUE_MIN_GATE_TIMEOUT_MINS,
        hard_max: crate::rolling_queue::ROLLING_QUEUE_MAX_GATE_TIMEOUT_MINS,
        excluded_between: None,
        default_bounds: Some((45, 180)),
    },
    // #2119: hub build CPU budget (percent of logical CPUs). Lower-only by
    // default: the built-in max is the registry default; an explicit operator
    // bound may widen it.
    AdjustableDaemonSetting {
        key: "hub_build_cpu_percent",
        label: "Hub build CPU budget (%)",
        hard_min: 10,
        hard_max: 100,
        excluded_between: None,
        default_bounds: Some((10, 50)),
    },
    // #4188: the auto-enqueue kill switch (a bool, 0 off / 1 on). Lower-only by
    // default: a manager that finds the automatic landing path unsafe can turn
    // it off at once, but only an explicit operator bound `0-1` lets it turn it
    // back on.
    AdjustableDaemonSetting {
        key: "issue_worker_auto_enqueue_enabled",
        label: "Auto-enqueue Rsi worker results (0 off, 1 on)",
        hard_min: 0,
        hard_max: 1,
        excluded_between: None,
        default_bounds: Some((0, 0)),
    },
    // hub #5454: the shared sccache disk cap (GiB). The hard range is the
    // daemon's own (1..=512); the built-in manager bound lets a manager
    // trim a cache that is eating the hub's disk (down to 10, the registry
    // default) or put it back up to the 50 GiB the hub runs at, but never
    // grow it past that. On save (and at daemon start) the daemon publishes
    // the cap, waits until no cached compile is active, then stops the one
    // shared cache server; the next cached compile starts it with the new
    // size, which trims the cache (#5502, `rsid_leaf::sccache_owner`).
    AdjustableDaemonSetting {
        key: "agent_build_sccache_cache_gib",
        label: "sccache cap (GiB)",
        hard_min: 1,
        hard_max: 512,
        excluded_between: None,
        default_bounds: Some((10, 50)),
    },
    // #1282: the heavy-dispatch opt-out (bool, built-in bound 0-1: a manager sets and clears it).
    AdjustableDaemonSetting {
        key: "heavy_dispatch_off",
        label: "Refuse hub heavy dispatch (0 accept, 1 refuse)",
        hard_min: 0,
        hard_max: 1,
        excluded_between: None,
        default_bounds: Some((0, 1)),
    },
];

impl AdjustableDaemonSetting {
    /// Whether `value` is one the daemon accepts for this key.
    #[must_use]
    pub fn accepts(&self, value: u64) -> bool {
        (self.hard_min..=self.hard_max).contains(&value)
            && self
                .excluded_between
                .is_none_or(|(low, high)| value <= low || value >= high)
    }
}

/// Refusal: the key is not in the curated allowlist.
pub const DAEMON_SETTING_NOT_ALLOWLISTED: &str = "manager_v2_daemon_setting_not_allowlisted";
/// Refusal: the operator has not given the key manager bounds.
pub const DAEMON_SETTING_NOT_ADJUSTABLE: &str = "manager_v2_daemon_setting_not_adjustable";
/// Refusal: the proposed value is outside the operator's bounds.
pub const DAEMON_SETTING_OUT_OF_BOUNDS: &str = "manager_v2_daemon_setting_out_of_bounds";

#[must_use]
pub fn adjustable_daemon_setting(key: &str) -> Option<&'static AdjustableDaemonSetting> {
    MANAGER_ADJUSTABLE_DAEMON_SETTINGS
        .iter()
        .find(|setting| setting.key == key)
}

/// Operator-set bounds for one allowlisted key, stored in the manager policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerDaemonSettingBoundV2 {
    pub key: String,
    pub min: u64,
    pub max: u64,
}

impl ManagerDaemonSettingBoundV2 {
    /// #1997: the explicit "disable" entry for a key that has built-in default
    /// bounds. `0-0` lies outside every such key's hard range, so it cannot be
    /// a real bound; it makes the key not adjustable instead of defaulted.
    #[must_use]
    pub fn disabled(key: &str) -> Self {
        Self {
            key: key.into(),
            min: 0,
            max: 0,
        }
    }

    /// Whether this entry is the explicit "not adjustable" marker.
    #[must_use]
    pub fn is_disabled(&self) -> bool {
        self.min == 0 && self.max == 0
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        let setting = adjustable_daemon_setting(&self.key).ok_or(DAEMON_SETTING_NOT_ALLOWLISTED)?;
        if self.is_disabled() && setting.default_bounds.is_some() && setting.hard_min > 0 {
            return Ok(());
        }
        if self.min > self.max || self.min < setting.hard_min || self.max > setting.hard_max {
            return Err("manager_v2_invalid_daemon_setting_bound");
        }
        Ok(())
    }
}

/// Validate a policy's bound list: allowlisted, in range, no duplicate key.
pub fn validate_daemon_setting_bounds(
    bounds: &[ManagerDaemonSettingBoundV2],
) -> Result<(), &'static str> {
    if bounds.len() > MANAGER_ADJUSTABLE_DAEMON_SETTINGS.len() {
        return Err("manager_v2_invalid_daemon_setting_bound");
    }
    for (i, bound) in bounds.iter().enumerate() {
        bound.validate()?;
        if bounds[..i].iter().any(|old| old.key == bound.key) {
            return Err("manager_v2_invalid_daemon_setting_bound");
        }
    }
    Ok(())
}

/// Check one proposed value against the operator's bounds: the key must be
/// allowlisted, the operator must have bounded it, and the value must sit inside.
pub fn check_daemon_setting_proposal(
    bounds: &[ManagerDaemonSettingBoundV2],
    key: &str,
    value: u64,
) -> Result<(), &'static str> {
    let setting = adjustable_daemon_setting(key).ok_or(DAEMON_SETTING_NOT_ALLOWLISTED)?;
    let (mut min, max) = match bounds.iter().find(|bound| bound.key == key) {
        Some(bound) if bound.is_disabled() => return Err(DAEMON_SETTING_NOT_ADJUSTABLE),
        Some(bound) => (bound.min, bound.max),
        None => setting
            .default_bounds
            .ok_or(DAEMON_SETTING_NOT_ADJUSTABLE)?,
    };
    if matches!(key, "governor_min_free_disk_gb" | "root_min_free_gb")
        && let Some((default_min, _)) = setting.default_bounds
    {
        min = min.max(default_min);
    }
    if value < min || value > max || !setting.accepts(value) {
        return Err(DAEMON_SETTING_OUT_OF_BOUNDS);
    }
    Ok(())
}

pub const DAEMON_SETTING_VALUE_TYPE: &str = "manager_v2_daemon_setting_value_type";
pub const DAEMON_SETTING_ENDPOINT_OPERATOR_ONLY: &str =
    "manager_v2_daemon_setting_endpoint_operator_only";
// #8835: a decision mode needs an endpoint the operator has set.
pub const DAEMON_SETTING_ENDPOINT_UNSET: &str = "manager_v2_daemon_setting_endpoint_unset";
// #8666: a proposed decision model must be one the live launch grant lists.
pub const DAEMON_SETTING_MODEL_NOT_GRANTED: &str = "manager_v2_daemon_setting_model_not_granted";
/// #8639: an engineering switch is daemon-wide, so only a harness (RSI) project manager sets it.
pub const ENGINEERING_SETTING_HARNESS_PROJECT_ONLY: &str =
    "manager_v2_engineering_setting_harness_project_only";
/// #8665: the current value is operator-set, so a manager may not replace it.
pub const DAEMON_SETTING_OPERATOR_OWNED: &str = "manager_v2_daemon_setting_operator_owned";

/// #8831: every refusal code a ProposeDaemonSetting can settle with.
pub const DAEMON_SETTING_REFUSAL_CODES: &[&str] = &[
    DAEMON_SETTING_NOT_ALLOWLISTED,
    DAEMON_SETTING_NOT_ADJUSTABLE,
    DAEMON_SETTING_OUT_OF_BOUNDS,
    DAEMON_SETTING_VALUE_TYPE,
    DAEMON_SETTING_ENDPOINT_OPERATOR_ONLY,
    DAEMON_SETTING_ENDPOINT_UNSET,
    DAEMON_SETTING_MODEL_NOT_GRANTED,
    ENGINEERING_SETTING_HARNESS_PROJECT_ONLY,
    DAEMON_SETTING_OPERATOR_OWNED,
    "manager_v2_daemon_setting_rejected",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineeringValueKind {
    Switch,
    Choice(&'static [&'static str]),
    /// #8639: mode `act` stays operator-only.
    DuplicateDecision,
    /// #8639: the daemon's chain validator runs again at apply.
    ClaudeFallbackModels,
    LifecycleHooks,
    Count {
        min: u64,
        max: u64,
    },
}

/// #8639: the operator keeps a veto: any of these can be changed in the TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineeringSetting {
    pub key: &'static str,
    pub label: &'static str,
    pub kind: EngineeringValueKind,
}

pub const MANAGER_ENGINEERING_SETTINGS: &[EngineeringSetting] = &[
    // #8639: the duplicate decision (#7218) and the decision-step topology (#7220) share this policy.
    EngineeringSetting {
        key: crate::decision::DUPLICATE_ISSUE_FIELD,
        label: "Duplicate-Issue and decision-step model (off or shadow)",
        kind: EngineeringValueKind::DuplicateDecision,
    },
    EngineeringSetting {
        key: "structured_handoff_default",
        label: "Schema-validated handoffs by default",
        kind: EngineeringValueKind::Switch,
    },
    // #8665: setting or leaving `enforce` is operator-only; the executor checks the current mode.
    EngineeringSetting {
        key: crate::worker_fs_isolation::FIELD,
        label: "Worker filesystem fence (off or probe)",
        kind: EngineeringValueKind::Choice(&["off", "probe"]),
    },
    EngineeringSetting {
        key: "claude_fallback_models",
        label: "Claude fallback models",
        kind: EngineeringValueKind::ClaudeFallbackModels,
    },
    EngineeringSetting {
        key: "turn_detach_enabled",
        label: "Detached provider turns",
        kind: EngineeringValueKind::Switch,
    },
    EngineeringSetting {
        key: crate::provider_lifecycle_hooks::SETTING_FIELD,
        label: "Provider lifecycle hooks",
        kind: EngineeringValueKind::LifecycleHooks,
    },
    EngineeringSetting {
        key: "memory_enabled",
        label: "Memory",
        kind: EngineeringValueKind::Switch,
    },
    EngineeringSetting {
        key: "dream_enabled",
        label: "Dream consolidation",
        kind: EngineeringValueKind::Switch,
    },
    // #8660: daemon-wide values that apply to each project; a cap minimum of 1 keeps the cap on.
    EngineeringSetting {
        key: "project_build_heavy_cap",
        label: "Project build-heavy worker cap",
        kind: EngineeringValueKind::Count { min: 1, max: 8 },
    },
    EngineeringSetting {
        key: "project_build_heavy_loaded_cap",
        label: "Project worker cap under load",
        kind: EngineeringValueKind::Count { min: 0, max: 8 },
    },
    EngineeringSetting {
        key: "project_build_heavy_load_threshold",
        label: "Project worker cap load threshold",
        kind: EngineeringValueKind::Count { min: 0, max: 64 },
    },
];

const ENGINEERING_TEXT_MAX: usize = 512;
const CLAUDE_FALLBACK_NAME_MAX: usize = 128;

#[must_use]
pub fn engineering_setting(key: &str) -> Option<&'static EngineeringSetting> {
    MANAGER_ENGINEERING_SETTINGS
        .iter()
        .find(|setting| setting.key == key)
}

pub fn manager_setting_keys() -> impl Iterator<Item = &'static str> {
    MANAGER_ADJUSTABLE_DAEMON_SETTINGS
        .iter()
        .map(|setting| setting.key)
        .chain(
            MANAGER_ENGINEERING_SETTINGS
                .iter()
                .map(|setting| setting.key),
        )
}

#[must_use]
pub fn is_manager_setting_key(key: &str) -> bool {
    adjustable_daemon_setting(key).is_some() || engineering_setting(key).is_some()
}

impl EngineeringSetting {
    pub fn accept(&self, value: &DaemonSettingValueV1) -> Result<serde_json::Value, &'static str> {
        use serde_json::json;
        let text = match value {
            DaemonSettingValueV1::Text(text) => Some(text.trim()),
            DaemonSettingValueV1::Number(_) => None,
        };
        match self.kind {
            EngineeringValueKind::Switch => match (value, text) {
                (DaemonSettingValueV1::Number(0), _) | (_, Some("off" | "false")) => {
                    Ok(json!(false))
                }
                (DaemonSettingValueV1::Number(1), _) | (_, Some("on" | "true")) => Ok(json!(true)),
                _ => Err(DAEMON_SETTING_OUT_OF_BOUNDS),
            },
            EngineeringValueKind::Choice(choices) => {
                let text = text.ok_or(DAEMON_SETTING_VALUE_TYPE)?.to_ascii_lowercase();
                choices
                    .iter()
                    .any(|choice| *choice == text)
                    .then(|| json!(text))
                    .ok_or(DAEMON_SETTING_OUT_OF_BOUNDS)
            }
            EngineeringValueKind::DuplicateDecision => {
                use crate::decision::{DecisionMode, DuplicatePolicy};
                let raw = text.ok_or(DAEMON_SETTING_VALUE_TYPE)?;
                // #8664: the endpoint receives cross-project Issue text, so only the operator names it.
                if DuplicatePolicy::names_endpoint(raw) {
                    return Err(DAEMON_SETTING_ENDPOINT_OPERATOR_ONLY);
                }
                let policy =
                    DuplicatePolicy::parse(raw).map_err(|_| DAEMON_SETTING_OUT_OF_BOUNDS)?;
                if policy.mode == DecisionMode::Act {
                    return Err(DAEMON_SETTING_OUT_OF_BOUNDS);
                }
                Ok(json!(policy.render()))
            }
            EngineeringValueKind::ClaudeFallbackModels => {
                let text = text.ok_or(DAEMON_SETTING_VALUE_TYPE)?;
                let shaped = text.split(',').map(str::trim).all(|name| {
                    name.len() <= CLAUDE_FALLBACK_NAME_MAX
                        && name.chars().all(|c| {
                            c.is_ascii_alphanumeric()
                                || matches!(c, '.' | '_' | ':' | '[' | ']' | '-')
                        })
                });
                shaped
                    .then(|| json!(text))
                    .ok_or(DAEMON_SETTING_OUT_OF_BOUNDS)
            }
            EngineeringValueKind::LifecycleHooks => {
                let text = text.ok_or(DAEMON_SETTING_VALUE_TYPE)?;
                crate::provider_lifecycle_hooks::LifecycleHookSet::parse_value(&json!(text))
                    .map(|set| json!(set.canonical()))
                    .map_err(|_| DAEMON_SETTING_OUT_OF_BOUNDS)
            }
            EngineeringValueKind::Count { min, max } => match value {
                DaemonSettingValueV1::Number(number) => (min..=max)
                    .contains(number)
                    .then(|| json!(number))
                    .ok_or(DAEMON_SETTING_OUT_OF_BOUNDS),
                DaemonSettingValueV1::Text(_) => Err(DAEMON_SETTING_VALUE_TYPE),
            },
        }
    }
}

/// Example: `16` for a numeric key, `"shadow model=x topology=on"` or `1` for an engineering switch
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DaemonSettingValueV1 {
    Number(u64),
    Text(String),
}

impl From<u64> for DaemonSettingValueV1 {
    fn from(value: u64) -> Self {
        Self::Number(value)
    }
}

impl std::fmt::Display for DaemonSettingValueV1 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Number(value) => write!(f, "{value}"),
            Self::Text(text) => f.write_str(text),
        }
    }
}

pub fn check_setting_proposal(
    bounds: &[ManagerDaemonSettingBoundV2],
    key: &str,
    value: &DaemonSettingValueV1,
) -> Result<serde_json::Value, &'static str> {
    if let Some(setting) = engineering_setting(key) {
        return setting.accept(value);
    }
    match value {
        DaemonSettingValueV1::Number(number) => {
            check_daemon_setting_proposal(bounds, key, *number).map(|()| serde_json::json!(number))
        }
        DaemonSettingValueV1::Text(_) => {
            adjustable_daemon_setting(key).ok_or(DAEMON_SETTING_NOT_ALLOWLISTED)?;
            Err(DAEMON_SETTING_VALUE_TYPE)
        }
    }
}

/// Params of the delegated `ProposeDaemonSetting` operator method.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposeDaemonSettingParamsV1 {
    pub key: String,
    pub value: DaemonSettingValueV1,
    /// Why the manager is changing the setting; journaled with the action.
    pub reason: String,
}

impl ProposeDaemonSettingParamsV1 {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.reason.trim().is_empty() || self.reason.len() > 512 || self.reason.contains('\0') {
            return Err("manager_v2_operator_params_invalid");
        }
        // The key is checked against the allowlist and bounds at admission so
        // the caller gets a typed refusal, not a decode error.
        if self.key.is_empty() || self.key.len() > 128 {
            return Err("manager_v2_operator_params_invalid");
        }
        if let DaemonSettingValueV1::Text(text) = &self.value
            && (text.len() > ENGINEERING_TEXT_MAX || text.contains('\0'))
        {
            return Err("manager_v2_operator_params_invalid");
        }
        Ok(())
    }
}

pub const SETTING_PROVENANCE_PREFIX: &str = "setting_provenance:";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingActorV1 {
    Operator,
    Manager,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingProvenanceV1 {
    pub actor: SettingActorV1,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<uuid::Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<uuid::Uuid>,
    /// Format: RFC3339 with nanoseconds
    pub at: String,
}

impl SettingProvenanceV1 {
    fn stamp(
        actor: SettingActorV1,
        session_id: Option<uuid::Uuid>,
        operation_id: Option<uuid::Uuid>,
    ) -> Self {
        let at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        Self {
            actor,
            session_id,
            operation_id,
            at,
        }
    }

    #[must_use]
    pub fn operator() -> Self {
        Self::stamp(SettingActorV1::Operator, None, None)
    }

    #[must_use]
    pub fn manager(session_id: uuid::Uuid, operation_id: uuid::Uuid) -> Self {
        Self::stamp(
            SettingActorV1::Manager,
            Some(session_id),
            Some(operation_id),
        )
    }

    #[must_use]
    pub fn manager_session(session_id: uuid::Uuid) -> Self {
        Self::stamp(SettingActorV1::Manager, Some(session_id), None)
    }

    #[must_use]
    pub fn settings_key(key: &str) -> String {
        format!("{SETTING_PROVENANCE_PREFIX}{key}")
    }

    /// Example: `manager 1a2b3c4d · 2026-12-08 03:41`
    #[must_use]
    pub fn label(&self) -> String {
        let at = self.at.get(..16).unwrap_or(&self.at).replace('T', " ");
        match (self.actor, self.session_id) {
            (SettingActorV1::Manager, Some(id)) => {
                let id = id.to_string();
                format!("manager {} · {at}", &id[..8])
            }
            (SettingActorV1::Manager, None) => format!("manager · {at}"),
            (SettingActorV1::Operator, _) => format!("operator · {at}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bound(key: &str, min: u64, max: u64) -> ManagerDaemonSettingBoundV2 {
        ManagerDaemonSettingBoundV2 {
            key: key.into(),
            min,
            max,
        }
    }

    /// #1997: `0-0` disables a defaulted key; it is invalid for other keys.
    #[test]
    fn disabled_entry_turns_a_defaulted_key_off() {
        let key = "host_load_admission_threshold";
        let off = vec![ManagerDaemonSettingBoundV2::disabled(key)];
        assert!(validate_daemon_setting_bounds(&off).is_ok());
        assert_eq!(
            check_daemon_setting_proposal(&off, key, 16),
            Err(DAEMON_SETTING_NOT_ADJUSTABLE)
        );
        assert!(check_daemon_setting_proposal(&[], key, 16).is_ok());
        assert!(
            validate_daemon_setting_bounds(&[ManagerDaemonSettingBoundV2::disabled(
                "sandbox_max_source_roots"
            )])
            .is_err()
        );
    }

    #[test]
    fn proposal_is_checked_against_allowlist_and_operator_bounds() {
        let bounds = vec![bound("sandbox_max_source_roots", 4096, 32_768)];
        assert!(check_daemon_setting_proposal(&bounds, "sandbox_max_source_roots", 16_384).is_ok());
        assert!(check_daemon_setting_proposal(&bounds, "sandbox_max_source_roots", 4096).is_ok());
        assert!(check_daemon_setting_proposal(&bounds, "sandbox_max_source_roots", 32_768).is_ok());
        for value in [0, 512, 4095, 32_769] {
            assert_eq!(
                check_daemon_setting_proposal(&bounds, "sandbox_max_source_roots", value),
                Err(DAEMON_SETTING_OUT_OF_BOUNDS)
            );
        }
        // In the allowlist but never bounded by the operator: default none.
        assert_eq!(
            check_daemon_setting_proposal(&bounds, "sandbox_min_free_gib", 10),
            Err(DAEMON_SETTING_NOT_ADJUSTABLE)
        );
        // Spend, credentials and any other key are not in the allowlist.
        for key in [
            "max_spend_usd",
            "governor_max_load",
            "anthropic_api_key",
            "",
        ] {
            assert_eq!(
                check_daemon_setting_proposal(&bounds, key, 1),
                Err(DAEMON_SETTING_NOT_ALLOWLISTED)
            );
        }
        assert_eq!(
            check_daemon_setting_proposal(&[], "sandbox_max_source_roots", 16_384),
            Err(DAEMON_SETTING_NOT_ADJUSTABLE)
        );
    }

    /// #3141: the API route settings stay operator-only. The explicit
    /// `api_route.openrouter = codex_cli` opt-in (global and per-model), the
    /// Bedrock route and every fallback key (including the legacy alias) are
    /// outside the manager allowlist, so a `ProposeDaemonSetting` for one is
    /// refused as not allowlisted whatever bounds the operator set.
    #[test]
    fn api_route_settings_are_operator_only() {
        let prefixed: Vec<&str> = MANAGER_ADJUSTABLE_DAEMON_SETTINGS
            .iter()
            .map(|setting| setting.key)
            .filter(|key| key.starts_with("api_route."))
            .collect();
        assert_eq!(prefixed, Vec::<&str>::new());
        let bounds = [
            bound("api_route.openrouter", 0, 1),
            bound("api_route.fallback.openrouter", 0, 1),
        ];
        for key in [
            "api_route.openrouter",
            "api_route.openrouter.qwen/qwen3-coder-next",
            "api_route.bedrock",
            "api_route.bedrock_claude",
            "api_route.bedrock_gpt",
            "api_route.bedrock.us.anthropic.claude-opus-5-5-v1:0",
            "api_route.fallback",
            "api_route.fallback.openrouter",
            "api_route.fallback.bedrock",
        ] {
            assert!(adjustable_daemon_setting(key).is_none(), "{key}");
            assert_eq!(
                check_daemon_setting_proposal(&bounds, key, 1),
                Err(DAEMON_SETTING_NOT_ALLOWLISTED),
                "{key}"
            );
        }
        for entry in bounds {
            assert_eq!(entry.validate(), Err(DAEMON_SETTING_NOT_ALLOWLISTED));
        }
    }

    /// #1254: the worker cap is curated; a proposal inside the operator's
    /// bounds passes only when the daemon accepts it (percent or tokens).
    #[test]
    fn worker_context_cap_is_curated_and_its_unit_gap_is_refused() {
        let setting = adjustable_daemon_setting("worker_context_cap_tokens").expect("curated");
        assert_eq!((setting.hard_min, setting.hard_max), (0, 2_000_000));
        let bounds = vec![bound("worker_context_cap_tokens", 0, 400_000)];
        assert!(validate_daemon_setting_bounds(&bounds).is_ok());
        for value in [0, 1, 60, 100, 32_000, 200_000, 400_000] {
            assert_eq!(
                check_daemon_setting_proposal(&bounds, "worker_context_cap_tokens", value),
                Ok(()),
                "{value}"
            );
        }
        for value in [101, 31_999, 400_001] {
            assert_eq!(
                check_daemon_setting_proposal(&bounds, "worker_context_cap_tokens", value),
                Err(DAEMON_SETTING_OUT_OF_BOUNDS),
                "{value}"
            );
        }
    }

    /// #1977: keys with built-in default bounds are adjustable until the
    /// operator narrows them; an explicit bound replaces the default.
    #[test]
    fn default_bounds_apply_until_the_operator_narrows_them() {
        let k = "host_load_admission_threshold";
        assert!(check_daemon_setting_proposal(&[], k, 24).is_ok());
        for v in [7, 65] {
            assert_eq!(
                check_daemon_setting_proposal(&[], k, v),
                Err(DAEMON_SETTING_OUT_OF_BOUNDS)
            );
        }
        let q = "rolling_queue_batch_size";
        assert!(check_daemon_setting_proposal(&[], q, 8).is_ok());
        assert!(check_daemon_setting_proposal(&[], q, 0).is_err());
        assert!(check_daemon_setting_proposal(&[], q, 9).is_err());
        let narrow = vec![bound(k, 16, 32)];
        assert!(check_daemon_setting_proposal(&narrow, k, 24).is_ok());
        assert!(check_daemon_setting_proposal(&narrow, k, 40).is_err());
    }

    /// #2123: governor slots and the full-QA interval are manager-adjustable
    /// inside built-in bounds; the operator may narrow or replace them.
    #[test]
    fn governor_slots_and_qa_interval_apply_inside_default_bounds() {
        for (key, ok, bad) in [
            ("governor_build_slots", [1, 4], [0, 5]),
            ("hub_build_cpu_percent", [10, 50], [9, 51]),
            ("governor_lander_slots", [1, 5], [0, 6]),
            ("governor_min_free_disk_gb", [30, 250], [29, 251]),
            ("root_min_free_gb", [80, 200], [79, 201]),
            ("rolling_queue_full_qa_interval_mins", [30, 240], [29, 241]),
            ("rolling_queue_gate_timeout_mins", [45, 180], [44, 181]),
            ("agent_build_sccache_cache_gib", [10, 50], [9, 51]),
        ] {
            for v in ok {
                assert_eq!(
                    check_daemon_setting_proposal(&[], key, v),
                    Ok(()),
                    "{key} {v}"
                );
            }
            for v in bad {
                assert_eq!(
                    check_daemon_setting_proposal(&[], key, v),
                    Err(DAEMON_SETTING_OUT_OF_BOUNDS),
                    "{key} {v}"
                );
            }
        }
        let widened = vec![bound("governor_build_slots", 1, 16)];
        assert!(validate_daemon_setting_bounds(&widened).is_ok());
        assert!(check_daemon_setting_proposal(&widened, "governor_build_slots", 12).is_ok());
        assert!(
            validate_daemon_setting_bounds(&[ManagerDaemonSettingBoundV2::disabled(
                "governor_lander_slots"
            )])
            .is_ok()
        );
    }

    #[test]
    fn disk_floor_grants_honor_the_operator_minimum_and_the_shipped_floor() {
        for (key, minimum) in [("governor_min_free_disk_gb", 30), ("root_min_free_gb", 80)] {
            let hub = [bound(key, 100, 150)];
            assert!(validate_daemon_setting_bounds(&hub).is_ok());
            assert_eq!(
                check_daemon_setting_proposal(&hub, key, 30),
                Err(DAEMON_SETTING_OUT_OF_BOUNDS)
            );
            assert_eq!(check_daemon_setting_proposal(&hub, key, 125), Ok(()));
            assert_eq!(
                check_daemon_setting_proposal(&hub, key, 151),
                Err(DAEMON_SETTING_OUT_OF_BOUNDS)
            );
            let legacy = [bound(key, 1, 150)];
            assert_eq!(
                check_daemon_setting_proposal(&legacy, key, minimum - 1),
                Err(DAEMON_SETTING_OUT_OF_BOUNDS)
            );
            assert_eq!(check_daemon_setting_proposal(&legacy, key, minimum), Ok(()));
        }
    }

    /// #4188: the auto-enqueue kill switch is a 0/1 key, lower-only by default
    /// (a manager may turn it off, not on); an operator bound `0-1` allows both
    /// and the `0-0` entry makes it not adjustable.
    #[test]
    fn auto_enqueue_kill_switch_is_lower_only_until_the_operator_widens_it() {
        let key = "issue_worker_auto_enqueue_enabled";
        let setting = adjustable_daemon_setting(key).expect("curated");
        assert_eq!((setting.hard_min, setting.hard_max), (0, 1));
        assert_eq!(check_daemon_setting_proposal(&[], key, 0), Ok(()));
        for value in [1, 2] {
            assert_eq!(
                check_daemon_setting_proposal(&[], key, value),
                Err(DAEMON_SETTING_OUT_OF_BOUNDS)
            );
        }
        let widened = vec![bound(key, 0, 1)];
        assert!(validate_daemon_setting_bounds(&widened).is_ok());
        for value in [0, 1] {
            assert_eq!(check_daemon_setting_proposal(&widened, key, value), Ok(()));
        }
        assert_eq!(
            check_daemon_setting_proposal(&widened, key, 2),
            Err(DAEMON_SETTING_OUT_OF_BOUNDS)
        );
        let off = vec![ManagerDaemonSettingBoundV2::disabled(key)];
        assert!(validate_daemon_setting_bounds(&off).is_ok());
        assert_eq!(
            check_daemon_setting_proposal(&off, key, 0),
            Err(DAEMON_SETTING_NOT_ADJUSTABLE)
        );
    }

    /// #1282: a manager sets and clears the heavy-dispatch opt-out inside the built-in 0-1 bound.
    #[test]
    fn heavy_dispatch_off_is_settable_and_clearable_by_default() {
        let key = "heavy_dispatch_off";
        let setting = adjustable_daemon_setting(key).expect("curated");
        assert_eq!((setting.hard_min, setting.hard_max), (0, 1));
        for value in [0, 1] {
            assert_eq!(check_daemon_setting_proposal(&[], key, value), Ok(()));
        }
        assert_eq!(
            check_daemon_setting_proposal(&[], key, 2),
            Err(DAEMON_SETTING_OUT_OF_BOUNDS)
        );
    }

    #[test]
    fn operator_bounds_validate_inside_the_hard_range() {
        assert!(validate_daemon_setting_bounds(&[]).is_ok());
        assert!(
            validate_daemon_setting_bounds(&[bound("sandbox_max_source_roots", 1, 65_536)]).is_ok()
        );
        for bad in [
            bound("sandbox_max_source_roots", 0, 10),
            bound("sandbox_max_source_roots", 10, 65_537),
            bound("sandbox_max_source_roots", 20, 10),
            bound("max_spend_usd", 1, 2),
        ] {
            assert!(validate_daemon_setting_bounds(&[bad]).is_err());
        }
        let dup = bound("sandbox_min_free_gib", 1, 2);
        assert!(validate_daemon_setting_bounds(&[dup.clone(), dup]).is_err());
    }

    #[test]
    fn proposal_params_need_a_reason_and_an_allowlisted_key() {
        let params = |key: &str, reason: &str| ProposeDaemonSettingParamsV1 {
            key: key.into(),
            value: DaemonSettingValueV1::Number(1),
            reason: reason.into(),
        };
        assert!(
            params("sandbox_min_free_gib", "disk recovered")
                .validate()
                .is_ok()
        );
        assert!(params("sandbox_min_free_gib", "  ").validate().is_err());
        assert!(params("", "raise").validate().is_err());
    }

    fn text(value: &str) -> DaemonSettingValueV1 {
        DaemonSettingValueV1::Text(value.into())
    }

    #[test]
    fn engineering_switches_are_manager_owned_without_operator_bounds_8639() {
        for key in [
            "decision_duplicate_issue",
            "structured_handoff_default",
            "worker_fs_isolation",
            "claude_fallback_models",
            "turn_detach_enabled",
            "provider_lifecycle_hooks",
            "memory_enabled",
            "dream_enabled",
        ] {
            assert!(engineering_setting(key).is_some(), "{key}");
            assert!(is_manager_setting_key(key), "{key}");
            assert!(manager_setting_keys().any(|listed| listed == key), "{key}");
        }
        assert_eq!(
            check_setting_proposal(&[], "structured_handoff_default", &text("on")),
            Ok(serde_json::json!(true))
        );
        assert_eq!(
            check_setting_proposal(&[], "dream_enabled", &DaemonSettingValueV1::Number(0)),
            Ok(serde_json::json!(false))
        );
        assert_eq!(
            check_setting_proposal(&[], "worker_fs_isolation", &text("Probe")),
            Ok(serde_json::json!("probe"))
        );
        assert_eq!(
            check_setting_proposal(
                &[],
                "decision_duplicate_issue",
                &text("shadow model=openai/gpt-oss-120b topology=on")
            ),
            Ok(serde_json::json!(
                "shadow model=openai/gpt-oss-120b topology=on"
            ))
        );
        assert_eq!(
            check_setting_proposal(&[], "claude_fallback_models", &text("claude-sonnet-5")),
            Ok(serde_json::json!("claude-sonnet-5"))
        );
        assert_eq!(
            check_setting_proposal(
                &[],
                "provider_lifecycle_hooks",
                &text("PreCompact,StopFailure")
            ),
            Ok(serde_json::json!("StopFailure,PreCompact"))
        );
    }

    #[test]
    fn build_heavy_caps_are_manager_owned_inside_their_own_bounds_8660() {
        for (key, ok, bad) in [
            ("project_build_heavy_cap", [1, 8], [0, 9]),
            ("project_build_heavy_loaded_cap", [0, 8], [9, 64]),
            ("project_build_heavy_load_threshold", [0, 64], [65, 1024]),
        ] {
            assert!(manager_setting_keys().any(|listed| listed == key), "{key}");
            for value in ok {
                assert_eq!(
                    check_setting_proposal(&[], key, &DaemonSettingValueV1::Number(value)),
                    Ok(serde_json::json!(value)),
                    "{key} {value}"
                );
            }
            for value in bad {
                assert_eq!(
                    check_setting_proposal(&[], key, &DaemonSettingValueV1::Number(value)),
                    Err(DAEMON_SETTING_OUT_OF_BOUNDS),
                    "{key} {value}"
                );
            }
            assert_eq!(
                check_setting_proposal(&[], key, &text("4")),
                Err(DAEMON_SETTING_VALUE_TYPE),
                "{key}"
            );
        }
    }

    #[test]
    fn duplicate_decision_endpoint_stays_operator_only_8664() {
        let key = "decision_duplicate_issue";
        for endpoint in [
            "http://127.0.0.1:9999/x",
            "https://openrouter.ai/api/alpha/decisions",
            "https://example.com/decisions",
            "http://127.0.0.1:8080/d?q=1",
        ] {
            let value = text(&format!("shadow model=x/y endpoint={endpoint}"));
            assert_eq!(
                check_setting_proposal(&[], key, &value),
                Err(DAEMON_SETTING_ENDPOINT_OPERATOR_ONLY),
                "{endpoint}"
            );
        }
        assert_eq!(
            check_setting_proposal(&[], key, &text("shadow model=x/y")),
            Ok(serde_json::json!("shadow model=x/y"))
        );
    }

    #[test]
    fn engineering_switches_refuse_values_outside_their_bounds_8639() {
        for (key, value) in [
            ("structured_handoff_default", text("maybe")),
            ("memory_enabled", DaemonSettingValueV1::Number(2)),
            ("worker_fs_isolation", text("enforce")),
            ("decision_duplicate_issue", text("act model=x/y act=0.9")),
            ("decision_duplicate_issue", text("shadow")),
            ("claude_fallback_models", text("claude sonnet")),
            ("provider_lifecycle_hooks", text("post_everything")),
        ] {
            assert_eq!(
                check_setting_proposal(&[], key, &value),
                Err(DAEMON_SETTING_OUT_OF_BOUNDS),
                "{key} {value}"
            );
        }
        assert_eq!(
            check_setting_proposal(&[], "worker_fs_isolation", &DaemonSettingValueV1::Number(1)),
            Err(DAEMON_SETTING_VALUE_TYPE)
        );
        assert_eq!(
            check_setting_proposal(&[], "governor_build_slots", &text("2")),
            Err(DAEMON_SETTING_VALUE_TYPE)
        );
        assert_eq!(
            check_setting_proposal(&[], "anthropic_api_key", &text("x")),
            Err(DAEMON_SETTING_NOT_ALLOWLISTED)
        );
        assert_eq!(
            check_setting_proposal(
                &[],
                "governor_build_slots",
                &DaemonSettingValueV1::Number(2)
            ),
            Ok(serde_json::json!(2))
        );
    }

    #[test]
    fn proposal_value_decodes_a_number_or_text_8639() {
        let numeric: ProposeDaemonSettingParamsV1 = serde_json::from_value(serde_json::json!({
            "key": "governor_build_slots", "value": 2, "reason": "cool the hub"
        }))
        .unwrap();
        assert_eq!(numeric.value, DaemonSettingValueV1::Number(2));
        let textual: ProposeDaemonSettingParamsV1 = serde_json::from_value(serde_json::json!({
            "key": "worker_fs_isolation", "value": "probe", "reason": "fence canary"
        }))
        .unwrap();
        assert_eq!(textual.value, text("probe"));
        let long = ProposeDaemonSettingParamsV1 {
            key: "claude_fallback_models".into(),
            value: text(&"a".repeat(513)),
            reason: "r".into(),
        };
        assert!(long.validate().is_err());
    }

    #[test]
    fn provenance_label_names_the_deciding_manager_8639() {
        let id = uuid::Uuid::parse_str("1a2b3c4d-0000-4000-8000-000000000000").unwrap();
        let manager = SettingProvenanceV1 {
            actor: SettingActorV1::Manager,
            session_id: Some(id),
            operation_id: None,
            at: "2026-12-08T03:41:31.026848171Z".into(),
        };
        assert_eq!(manager.label(), "manager 1a2b3c4d · 2026-12-08 03:41");
        let operator = SettingProvenanceV1 {
            actor: SettingActorV1::Operator,
            session_id: None,
            operation_id: None,
            at: "2026-12-08T03:41:31.026848171Z".into(),
        };
        assert_eq!(operator.label(), "operator · 2026-12-08 03:41");
        assert_eq!(
            SettingProvenanceV1::settings_key("dream_enabled"),
            "setting_provenance:dream_enabled"
        );
    }
}
