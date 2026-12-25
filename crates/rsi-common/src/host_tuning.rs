//! Host-local, operator-owned resource preferences and bounded saved presets (#3532).
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const STORAGE_KEY: &str = "host_tuning.v1";
pub const GENERATED_STORAGE_KEY: &str = "host_tuning.generated.v1";
/// Numeric resource settings only. Validation still goes through RuntimeConfig.
pub const RESOURCE_KEYS: &[(&str, &str)] = &[
    ("worker_cpu_quota_percent", "next_launch"),
    ("hub_build_cpu_percent", "live"),
    ("host_load_admission_threshold", "live"),
    ("governor_build_slots", "live"),
    ("governor_check_slots", "live"),
    ("governor_lander_slots", "live"),
    ("governor_min_avail_mem_gb", "live"),
    ("governor_min_free_disk_gb", "live"),
    ("agent_build_jobs", "next_launch"),
    ("agent_build_slots", "next_launch"),
    ("agent_build_sccache_cache_gib", "live"),
    ("sandbox_min_free_gib", "live"),
    ("disk_pressure_min_free_gb", "live"),
    ("target_pool_keep", "live"),
    ("sandbox_build_cache_reclaim_ttl_secs", "live"),
];

pub type Values = BTreeMap<String, u64>;
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case", deny_unknown_fields)]
pub enum HostProfile {
    #[default]
    Unconfigured,
    Shared {
        reserve_percent: u8,
    },
    Dedicated,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bounds {
    pub min: u64,
    pub max: u64,
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuningConfiguration {
    pub profile: HostProfile,
    /// Every preset value requires an explicit operator bound for that key.
    pub bounds: BTreeMap<String, Bounds>,
    pub presets: BTreeMap<String, Values>,
    /// Guidance only; this never widens a manager's session-creation grant.
    pub live_session_cap_guidance: Option<u32>,
}
/// Format: preset name to the values the guided tune saved there.
pub type GeneratedPresets = BTreeMap<String, Values>;
// #3532: a separate row, because the previous build refuses unknown fields in `host_tuning.v1`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GeneratedRecord {
    pub revision: u64,
    pub presets: GeneratedPresets,
}
impl GeneratedRecord {
    // #3532: a build that does not keep this record advances the revision and so voids it.
    pub fn at(self, revision: u64) -> GeneratedPresets {
        if self.revision == revision {
            self.presets
        } else {
            GeneratedPresets::new()
        }
    }
}
impl TuningConfiguration {
    pub fn validate_values(&self, values: &Values) -> Result<(), String> {
        if values.is_empty() {
            return Err("a preset must contain at least one resource setting".into());
        }
        for (key, value) in values {
            if !RESOURCE_KEYS.iter().any(|(allowed, _)| allowed == key) {
                return Err(format!("{key}: unsupported resource setting"));
            }
            let bound = self
                .bounds
                .get(key)
                .ok_or_else(|| format!("{key}: operator bounds required"))?;
            if bound.min > bound.max || !(bound.min..=bound.max).contains(value) {
                return Err(format!(
                    "{key}: outside operator bounds {}..{}",
                    bound.min, bound.max
                ));
            }
        }
        Ok(())
    }
    pub fn outside_limits(&self, values: &Values) -> Vec<String> {
        values
            .iter()
            .filter(|(key, value)| {
                !self
                    .bounds
                    .get(*key)
                    .is_some_and(|bound| (bound.min..=bound.max).contains(*value))
            })
            .map(|(key, value)| format!("{key}={value}"))
            .collect()
    }
    pub fn validate(&self) -> Result<(), String> {
        if matches!(self.profile, HostProfile::Shared { reserve_percent } if reserve_percent > 100)
        {
            return Err("reserve_percent must be 0..100".into());
        }
        if self.presets.len() > 32 || self.bounds.len() > RESOURCE_KEYS.len() {
            return Err("at most 32 presets and only supported resource bounds".into());
        }
        for (key, bound) in &self.bounds {
            if !RESOURCE_KEYS.iter().any(|(allowed, _)| allowed == key) || bound.min > bound.max {
                return Err(format!("{key}: invalid resource bounds"));
            }
        }
        for (name, values) in &self.presets {
            if name.is_empty()
                || name.len() > 64
                || !name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_/ .".contains(c))
            {
                return Err("preset name must be 1..64 plain characters".into());
            }
            self.validate_values(values)?;
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigureHostTuning {
    pub expected_revision: u64,
    pub configuration: TuningConfiguration,
    /// Format: preset names saved exactly as a tune plan wrote them.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub tuned: BTreeSet<String>,
    /// Format: preset names the operator set by hand to the values already saved.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub hand_saved: BTreeSet<String>,
}
impl ConfigureHostTuning {
    pub fn generated_after(&self, before: &GeneratedPresets) -> GeneratedPresets {
        self.configuration
            .presets
            .iter()
            .filter(|(name, values)| {
                !self.hand_saved.contains(*name)
                    && (self.tuned.contains(*name) || before.get(*name) == Some(*values))
            })
            .map(|(name, values)| (name.clone(), values.clone()))
            .collect()
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum SwitchHostPreset {
    Apply {
        name: String,
    },
    Undo {},
    Plan {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<HostProfile>,
    },
    Tune {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<HostProfile>,
    },
}
impl SwitchHostPreset {
    pub fn validate(&self) -> Result<(), &'static str> {
        let invalid = match self {
            Self::Apply { name } => name.is_empty() || name.len() > 64,
            Self::Plan {
                profile: Some(HostProfile::Shared { reserve_percent }),
            }
            | Self::Tune {
                profile: Some(HostProfile::Shared { reserve_percent }),
            } => *reserve_percent > 100,
            Self::Plan { .. } | Self::Tune { .. } | Self::Undo {} => false,
        };
        if invalid {
            return Err("host_tuning_invalid_request");
        }
        Ok(())
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostPresetPeer {
    pub peer_id: uuid::Uuid,
    pub request_key: String,
}
#[derive(Debug, Clone)]
pub struct SwitchHostPresetRequest {
    pub switch: SwitchHostPreset,
    pub peer: Option<HostPresetPeer>,
}
impl SwitchHostPresetRequest {
    pub fn validate(&self) -> Result<(), &'static str> {
        self.switch.validate()?;
        match &self.peer {
            Some(peer)
                if peer.peer_id.is_nil()
                    || !crate::satellite_host_tuning::request_key_valid(&peer.request_key)
                    || crate::satellite_host_tuning::SatelliteHostTuningActionV1::from_switch(
                        &self.switch,
                    )
                    .is_none() =>
            {
                Err("host_tuning_invalid_request")
            }
            _ => Ok(()),
        }
    }
}
impl<'de> Deserialize<'de> for SwitchHostPresetRequest {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let mut value = serde_json::Value::deserialize(deserializer)?;
        let object = value
            .as_object_mut()
            .ok_or_else(|| D::Error::custom("expected an object"))?;
        let peer_id = object.remove("peer_id");
        let request_key = object.remove("request_key");
        let peer = match (peer_id, request_key) {
            (None, None) => None,
            (Some(peer_id), Some(request_key)) => Some(
                HostPresetPeer::deserialize(serde_json::json!({
                    "peer_id": peer_id, "request_key": request_key
                }))
                .map_err(D::Error::custom)?,
            ),
            _ => return Err(D::Error::custom("peer_id and request_key go together")),
        };
        let switch = SwitchHostPreset::deserialize(value).map_err(D::Error::custom)?;
        Ok(Self { switch, peer })
    }
}
impl Serialize for SwitchHostPresetRequest {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::Error;
        let mut value = serde_json::to_value(&self.switch).map_err(S::Error::custom)?;
        if let (Some(peer), Some(object)) = (&self.peer, value.as_object_mut()) {
            object.insert("peer_id".into(), serde_json::json!(peer.peer_id));
            object.insert("request_key".into(), serde_json::json!(peer.request_key));
        }
        value.serialize(serializer)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UndoRecord {
    pub values: Values,
    pub previous_active: Option<String>,
    pub target: String,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TuningState {
    pub revision: u64,
    pub configuration: TuningConfiguration,
    pub active: Option<String>,
    pub undo: Option<UndoRecord>,
    /// Set before applying; retained across a failure/crash so undo remains possible.
    pub pending: bool,
}
impl TuningState {
    pub fn undo_blocked(&self) -> Option<String> {
        let blocked = self
            .configuration
            .outside_limits(&self.undo.as_ref()?.values);
        (!blocked.is_empty()).then(|| {
            format!(
                "Undo cannot restore any of the last switch until your saved limits include {}.",
                blocked.join(", ")
            )
        })
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Reading<T> {
    Known { value: T },
    Unknown { reason: String },
    Unsupported,
}
impl<T> Reading<T> {
    pub fn from_option(value: Option<T>, reason: &str) -> Self {
        value.map_or_else(
            || Self::Unknown {
                reason: reason.into(),
            },
            |value| Self::Known { value },
        )
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResourceProbe {
    pub effective_cpus: Reading<f64>,
    pub cgroup_cpu_quota: Reading<f64>,
    pub cgroup: Reading<String>,
    pub total_ram_bytes: Reading<u64>,
    pub available_ram_bytes: Reading<u64>,
    pub data_dir_free_bytes: Reading<u64>,
    pub sandbox_base_free_bytes: Reading<u64>,
    pub load_average: Reading<[f64; 3]>,
    pub cpu_temperature_c: Reading<f64>,
    #[serde(default = "accelerators_unreported")]
    pub accelerators: Reading<Vec<Accelerator>>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Accelerator {
    pub name: String,
    pub memory_total_bytes: Reading<u64>,
    pub memory_free_bytes: Reading<u64>,
}
fn accelerators_unreported() -> Reading<Vec<Accelerator>> {
    Reading::Unknown {
        reason: "this build reports no accelerators".into(),
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TuningView {
    pub state: TuningState,
    pub probe: ResourceProbe,
    pub actual: Values,
    pub apply_classes: BTreeMap<String, String>,
    pub notes: Vec<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwitchReceipt {
    pub changed: bool,
    pub complete: bool,
    pub error: Option<String>,
    /// Includes side-effect reports (e.g. systemd unavailable); never claims enforcement from saved values.
    pub settings_result: Option<serde_json::Value>,
    pub view: TuningView,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_peer_switch_names_a_peer_and_key_and_never_values_8621() {
        let peer = "7f0c2c8e-6f7d-4a43-9c55-3a3a39c1c001";
        let local: SwitchHostPresetRequest =
            serde_json::from_value(serde_json::json!({"action":"apply","name":"night"})).unwrap();
        assert_eq!(local.peer, None);
        local.validate().unwrap();
        let remote: SwitchHostPresetRequest = serde_json::from_value(
            serde_json::json!({"action":"undo","peer_id":peer,"request_key":"undo-1"}),
        )
        .unwrap();
        remote.validate().unwrap();
        assert_eq!(remote.peer.as_ref().unwrap().request_key, "undo-1");
        assert_eq!(
            serde_json::to_value(&remote).unwrap(),
            serde_json::json!({"action":"undo","peer_id":peer,"request_key":"undo-1"})
        );
        for refused in [
            serde_json::json!({"action":"undo","peer_id":peer}),
            serde_json::json!({"action":"undo","request_key":"k"}),
            serde_json::json!({"action":"apply","name":"n","peer_id":peer,"request_key":"k","values":{}}),
        ] {
            assert!(serde_json::from_value::<SwitchHostPresetRequest>(refused).is_err());
        }
        let previewed: SwitchHostPresetRequest = serde_json::from_value(serde_json::json!({
            "action":"plan","profile":{"role":"dedicated"},"peer_id":peer,"request_key":"p"
        }))
        .unwrap();
        assert_eq!(previewed.validate(), Err("host_tuning_invalid_request"));
        let unkeyed: SwitchHostPresetRequest = serde_json::from_value(
            serde_json::json!({"action":"undo","peer_id":peer,"request_key":"a b"}),
        )
        .unwrap();
        assert_eq!(unkeyed.validate(), Err("host_tuning_invalid_request"));
    }
    #[test]
    fn tune_takes_only_a_use_preference_and_stays_on_this_host_8614() {
        let tune: SwitchHostPresetRequest =
            serde_json::from_value(serde_json::json!({"action":"tune"})).unwrap();
        tune.validate().unwrap();
        for raw in ["values", "configuration", "name", "bounds"] {
            let mut value = serde_json::json!({"action":"tune"});
            value[raw] = serde_json::json!({});
            assert!(serde_json::from_value::<SwitchHostPreset>(value).is_err());
        }
        for refused in [
            serde_json::json!({"action":"tune","profile":{"role":"shared","reserve_percent":101}}),
            serde_json::json!({
                "action":"tune","peer_id":"7f0c2c8e-6f7d-4a43-9c55-3a3a39c1c001","request_key":"t"
            }),
        ] {
            let request: SwitchHostPresetRequest = serde_json::from_value(refused).unwrap();
            assert_eq!(request.validate(), Err("host_tuning_invalid_request"));
        }
    }
    #[test]
    fn switch_shape_and_resource_bounds_exclude_raw_mutations() {
        for value in [
            serde_json::json!({"action":"apply","name":"day","values":{}}),
            serde_json::json!({"action":"apply"}),
            serde_json::json!({"action":"undo","name":"day"}),
            serde_json::json!({"action":"undo","configuration":{}}),
            serde_json::json!({"action":"plan","values":{}}),
            serde_json::json!({"action":"plan","configuration":{}}),
        ] {
            assert!(serde_json::from_value::<SwitchHostPreset>(value).is_err());
        }
        assert!(
            serde_json::from_value::<SwitchHostPreset>(serde_json::json!({"action":"undo"}))
                .is_ok()
        );
        let record = GeneratedRecord {
            revision: 4,
            presets: [("day".into(), Values::new())].into(),
        };
        assert_eq!(record.clone().at(4), record.presets);
        assert_eq!(record.at(5), GeneratedPresets::new());
        let mut configuration = TuningConfiguration::default();
        configuration
            .bounds
            .insert("hub_build_cpu_percent".into(), Bounds { min: 10, max: 80 });
        let valid = [("hub_build_cpu_percent".into(), 75)].into();
        configuration.validate_values(&valid).unwrap();
        assert!(
            configuration
                .validate_values(&[("hub_build_cpu_percent".into(), 90)].into())
                .is_err()
        );
        assert!(
            configuration
                .validate_values(&[("worker_cpu_quota_percent".into(), 100)].into())
                .is_err()
        );
        configuration
            .bounds
            .insert("credentials".into(), Bounds { min: 0, max: 100 });
        assert!(configuration.validate().is_err());
    }
}
