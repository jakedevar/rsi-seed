// #8621: the closed plan/apply/undo wire a hub manager uses to ask a paired satellite to tune itself.

use crate::host_tuning::{SwitchHostPreset, Values};
use crate::host_tuning_plan::TunePlan;
use crate::satellite::{SATELLITE_WIRE_VERSION_V1, SatelliteUuidV1};
use serde::{Deserialize, Serialize};

pub const REQUEST_HUB_HOST_TUNING_METHOD: &str = "RequestHubHostTuning";
pub const SATELLITE_HOST_TUNING_MAX_REQUEST_BYTES: usize = 1_024;
pub const SATELLITE_HOST_TUNING_MAX_KEY_BYTES: usize = 128;
pub const SATELLITE_HOST_TUNING_MAX_ERROR_BYTES: usize = 512;

pub const SATELLITE_HOST_TUNING_INVALID: &str = "satellite_host_tuning_invalid";
pub const SATELLITE_HOST_TUNING_UNSUPPORTED: &str = "satellite_host_tuning_unsupported";
pub const SATELLITE_HOST_TUNING_PEER_NOT_PAIRED: &str = "satellite_host_tuning_peer_not_paired";
pub const SATELLITE_HOST_TUNING_PEER_CHANGED: &str = "satellite_host_tuning_peer_changed";
pub const SATELLITE_HOST_TUNING_HUB_NOT_ALLOWED: &str = "satellite_host_tuning_hub_not_allowed";
pub const SATELLITE_HOST_TUNING_NOT_GRANTED: &str = "satellite_host_tuning_not_granted";
pub const SATELLITE_HOST_TUNING_PRESET_UNKNOWN: &str = "satellite_host_tuning_preset_unknown";
pub const SATELLITE_HOST_TUNING_PENDING: &str = "satellite_host_tuning_pending";
pub const SATELLITE_HOST_TUNING_BOUND: &str = "satellite_host_tuning_bound";
pub const SATELLITE_HOST_TUNING_KEY_CONFLICT: &str = "satellite_host_tuning_key_conflict";
pub const SATELLITE_HOST_TUNING_HELD: &str = "satellite_host_tuning_held";
pub const SATELLITE_HOST_TUNING_UNREACHABLE: &str = "satellite_host_tuning_unreachable";
pub const SATELLITE_HOST_TUNING_REFUSED: &str = "satellite_host_tuning_refused";
pub const SATELLITE_HOST_TUNING_CALLER_UNBOUND: &str = "satellite_host_tuning_caller_unbound";
pub const SATELLITE_HOST_TUNING_KEY_EXPIRED: &str = "satellite_host_tuning_key_expired";
pub const SATELLITE_HOST_TUNING_LEDGER_FULL: &str = "satellite_host_tuning_ledger_full";

pub const GET_SATELLITE_HOST_TUNING_GRANTS_METHOD: &str = "GetSatelliteHostTuningGrants";
pub const PUT_SATELLITE_HOST_TUNING_GRANTS_METHOD: &str = "PutSatelliteHostTuningGrants";
pub const SATELLITE_HOST_TUNING_GRANTS_LOCAL_ONLY: &str =
    "satellite_host_tuning_grants_local_operator_only";

pub const SATELLITE_HOST_TUNING_NO_EFFECT: &[&str] = &[
    SATELLITE_HOST_TUNING_INVALID,
    SATELLITE_HOST_TUNING_UNSUPPORTED,
    SATELLITE_HOST_TUNING_CALLER_UNBOUND,
    SATELLITE_HOST_TUNING_KEY_EXPIRED,
    SATELLITE_HOST_TUNING_LEDGER_FULL,
    SATELLITE_HOST_TUNING_PEER_NOT_PAIRED,
    SATELLITE_HOST_TUNING_PEER_CHANGED,
    SATELLITE_HOST_TUNING_HUB_NOT_ALLOWED,
    SATELLITE_HOST_TUNING_NOT_GRANTED,
    SATELLITE_HOST_TUNING_PRESET_UNKNOWN,
    SATELLITE_HOST_TUNING_PENDING,
    SATELLITE_HOST_TUNING_BOUND,
    SATELLITE_HOST_TUNING_KEY_CONFLICT,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SatelliteHostTuningErrorV1 {
    NoEffect(&'static str),
    Uncertain(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SatelliteHostTuningRefusalV1 {
    pub host_tuning_refusal: String,
    pub no_effect: bool,
}

impl SatelliteHostTuningErrorV1 {
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::NoEffect(code) | Self::Uncertain(code) => code,
        }
    }

    #[must_use]
    pub const fn no_effect(self) -> bool {
        matches!(self, Self::NoEffect(_))
    }

    #[must_use]
    pub fn refusal_data(self) -> serde_json::Value {
        serde_json::json!({
            "host_tuning_refusal": self.code(),
            "no_effect": self.no_effect(),
        })
    }

    #[must_use]
    pub fn from_rpc_error(error: &crate::rpc::RpcError) -> Self {
        if error.code == crate::rpc::METHOD_NOT_FOUND {
            return Self::NoEffect(SATELLITE_HOST_TUNING_UNSUPPORTED);
        }
        let Some(refusal) = error
            .data
            .clone()
            .and_then(|data| serde_json::from_value::<SatelliteHostTuningRefusalV1>(data).ok())
        else {
            return Self::Uncertain(SATELLITE_HOST_TUNING_REFUSED);
        };
        let code = refusal.host_tuning_refusal.as_str();
        if !refusal.no_effect {
            return Self::Uncertain(if code == SATELLITE_HOST_TUNING_HELD {
                SATELLITE_HOST_TUNING_HELD
            } else {
                SATELLITE_HOST_TUNING_REFUSED
            });
        }
        SATELLITE_HOST_TUNING_NO_EFFECT
            .iter()
            .find(|known| code == **known)
            .map_or(Self::Uncertain(SATELLITE_HOST_TUNING_REFUSED), |known| {
                Self::NoEffect(known)
            })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum SatelliteHostTuningActionV1 {
    Plan {},
    Apply { name: String },
    Undo {},
}

impl SatelliteHostTuningActionV1 {
    #[must_use]
    pub fn from_switch(switch: &SwitchHostPreset) -> Option<Self> {
        match switch {
            SwitchHostPreset::Plan { profile: None } => Some(Self::Plan {}),
            SwitchHostPreset::Plan { profile: Some(_) } | SwitchHostPreset::Tune { .. } => None,
            SwitchHostPreset::Apply { name } => Some(Self::Apply { name: name.clone() }),
            SwitchHostPreset::Undo {} => Some(Self::Undo {}),
        }
    }

    #[must_use]
    pub fn to_switch(&self) -> SwitchHostPreset {
        match self {
            Self::Plan {} => SwitchHostPreset::Plan { profile: None },
            Self::Apply { name } => SwitchHostPreset::Apply { name: name.clone() },
            Self::Undo {} => SwitchHostPreset::Undo {},
        }
    }

    #[must_use]
    pub const fn has_effect(&self) -> bool {
        !matches!(self, Self::Plan {})
    }
}

#[must_use]
pub fn request_key_valid(key: &str) -> bool {
    (1..=SATELLITE_HOST_TUNING_MAX_KEY_BYTES).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SatelliteHostTuningRequestV1 {
    pub wire_version: u16,
    pub hub_installation_id: SatelliteUuidV1,
    pub satellite_installation_id: SatelliteUuidV1,
    pub satellite_incarnation_id: SatelliteUuidV1,
    pub request_key: String,
    pub request: SatelliteHostTuningActionV1,
}

impl SatelliteHostTuningRequestV1 {
    /// # Errors
    /// [`SATELLITE_HOST_TUNING_INVALID`] for another wire version, a nil id, a malformed key or preset name.
    pub fn validate(&self) -> Result<(), &'static str> {
        let ids = [
            self.hub_installation_id,
            self.satellite_installation_id,
            self.satellite_incarnation_id,
        ];
        let action_valid = self.request.to_switch().validate().is_ok();
        if self.wire_version == SATELLITE_WIRE_VERSION_V1
            && ids.iter().all(|id| !id.0.is_nil())
            && request_key_valid(&self.request_key)
            && action_valid
        {
            Ok(())
        } else {
            Err(SATELLITE_HOST_TUNING_INVALID)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SatelliteHostTuningSwitchedV1 {
    pub changed: bool,
    pub complete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<String>,
    pub values: Values,
    pub undo_available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SatelliteHostTuningResultV1 {
    Switched(SatelliteHostTuningSwitchedV1),
    Planned { plan: Box<TunePlan> },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SatelliteHostTuningReceiptV1 {
    pub wire_version: u16,
    pub hub_installation_id: SatelliteUuidV1,
    pub satellite_installation_id: SatelliteUuidV1,
    pub satellite_incarnation_id: SatelliteUuidV1,
    pub request_key: String,
    pub replayed: bool,
    pub result: SatelliteHostTuningResultV1,
}

impl SatelliteHostTuningReceiptV1 {
    /// # Errors
    /// [`SATELLITE_HOST_TUNING_PEER_CHANGED`] when it names another peer or incarnation, else [`SATELLITE_HOST_TUNING_INVALID`].
    pub fn validate(&self, request: &SatelliteHostTuningRequestV1) -> Result<(), &'static str> {
        if self.satellite_installation_id != request.satellite_installation_id
            || self.satellite_incarnation_id != request.satellite_incarnation_id
        {
            return Err(SATELLITE_HOST_TUNING_PEER_CHANGED);
        }
        let shape = match (&self.result, &request.request) {
            (SatelliteHostTuningResultV1::Planned { .. }, SatelliteHostTuningActionV1::Plan {}) => {
                !self.replayed
            }
            (SatelliteHostTuningResultV1::Switched(switched), action) => {
                action.has_effect()
                    && switched
                        .error
                        .as_ref()
                        .is_none_or(|error| error.len() <= SATELLITE_HOST_TUNING_MAX_ERROR_BYTES)
            }
            (SatelliteHostTuningResultV1::Planned { .. }, _) => false,
        };
        if self.wire_version == SATELLITE_WIRE_VERSION_V1
            && self.hub_installation_id == request.hub_installation_id
            && self.request_key == request.request_key
            && shape
        {
            Ok(())
        } else {
            Err(SATELLITE_HOST_TUNING_INVALID)
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SatelliteHostTuningGrantsV1 {
    pub hubs: Vec<SatelliteUuidV1>,
}

impl SatelliteHostTuningGrantsV1 {
    /// # Errors
    /// [`SATELLITE_HOST_TUNING_INVALID`] for a nil or repeated hub or a list over the inbound limit.
    pub fn validate(&self) -> Result<(), &'static str> {
        let mut seen = std::collections::HashSet::new();
        if self.hubs.len() <= crate::satellite_dispatch::SATELLITE_INBOUND_MAX_ENTRIES
            && self
                .hubs
                .iter()
                .all(|hub| !hub.0.is_nil() && seen.insert(*hub))
        {
            Ok(())
        } else {
            Err(SATELLITE_HOST_TUNING_INVALID)
        }
    }
}

// #8651: the local operator's own changes, so a save never rewrites a grant another client saved.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SatelliteHostTuningEditV1 {
    #[serde(default)]
    pub grant: Vec<SatelliteUuidV1>,
    #[serde(default)]
    pub revoke: Vec<SatelliteUuidV1>,
}

#[must_use]
pub fn bounded_error(error: &str) -> String {
    let mut end = error.len().min(SATELLITE_HOST_TUNING_MAX_ERROR_BYTES);
    while !error.is_char_boundary(end) {
        end -= 1;
    }
    error[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn id() -> SatelliteUuidV1 {
        SatelliteUuidV1(Uuid::new_v4())
    }

    fn request(action: SatelliteHostTuningActionV1) -> SatelliteHostTuningRequestV1 {
        SatelliteHostTuningRequestV1 {
            wire_version: SATELLITE_WIRE_VERSION_V1,
            hub_installation_id: id(),
            satellite_installation_id: id(),
            satellite_incarnation_id: id(),
            request_key: "tune-1".into(),
            request: action,
        }
    }

    fn switched(request: &SatelliteHostTuningRequestV1) -> SatelliteHostTuningReceiptV1 {
        SatelliteHostTuningReceiptV1 {
            wire_version: SATELLITE_WIRE_VERSION_V1,
            hub_installation_id: request.hub_installation_id,
            satellite_installation_id: request.satellite_installation_id,
            satellite_incarnation_id: request.satellite_incarnation_id,
            request_key: request.request_key.clone(),
            replayed: false,
            result: SatelliteHostTuningResultV1::Switched(SatelliteHostTuningSwitchedV1 {
                changed: true,
                complete: true,
                active: Some("night".into()),
                values: [("governor_build_slots".into(), 2)].into(),
                undo_available: true,
                error: None,
            }),
        }
    }

    #[test]
    fn the_request_is_closed_and_carries_no_setting_values_8621() {
        let apply = request(SatelliteHostTuningActionV1::Apply {
            name: "night".into(),
        });
        apply.validate().unwrap();
        let mut wire = serde_json::to_value(&apply).unwrap();
        assert_eq!(
            wire["request"],
            serde_json::json!({"action":"apply","name":"night"})
        );
        wire["request"]["values"] = serde_json::json!({"governor_build_slots": 64});
        assert!(serde_json::from_value::<SatelliteHostTuningRequestV1>(wire.clone()).is_err());
        wire["request"] = serde_json::json!({"action":"plan","profile":{"role":"dedicated"}});
        assert!(serde_json::from_value::<SatelliteHostTuningRequestV1>(wire).is_err());
        for key in ["", "has space", &"k".repeat(129)] {
            let mut keyed = apply.clone();
            keyed.request_key = key.into();
            assert_eq!(keyed.validate(), Err(SATELLITE_HOST_TUNING_INVALID));
        }
        let mut nil = apply.clone();
        nil.hub_installation_id = SatelliteUuidV1(Uuid::nil());
        assert_eq!(nil.validate(), Err(SATELLITE_HOST_TUNING_INVALID));
        assert_eq!(
            SatelliteHostTuningActionV1::from_switch(&SwitchHostPreset::Plan {
                profile: Some(crate::host_tuning::HostProfile::Dedicated)
            }),
            None
        );
    }

    #[test]
    fn host_tuning_grants_are_closed_unique_and_bounded_8621() {
        let hub = id();
        SatelliteHostTuningGrantsV1 { hubs: vec![hub] }
            .validate()
            .unwrap();
        for hubs in [
            vec![hub, hub],
            vec![SatelliteUuidV1(Uuid::nil())],
            (0..=crate::satellite_dispatch::SATELLITE_INBOUND_MAX_ENTRIES)
                .map(|_| id())
                .collect(),
        ] {
            assert_eq!(
                SatelliteHostTuningGrantsV1 { hubs }.validate(),
                Err(SATELLITE_HOST_TUNING_INVALID)
            );
        }
        assert!(
            serde_json::from_value::<SatelliteHostTuningGrantsV1>(
                serde_json::json!({"hubs": [], "values": {}})
            )
            .is_err()
        );
    }

    #[test]
    fn the_receipt_must_echo_the_peer_key_and_action_8621() {
        let apply = request(SatelliteHostTuningActionV1::Apply {
            name: "night".into(),
        });
        switched(&apply).validate(&apply).unwrap();
        let mut moved = switched(&apply);
        moved.satellite_incarnation_id = id();
        assert_eq!(
            moved.validate(&apply),
            Err(SATELLITE_HOST_TUNING_PEER_CHANGED)
        );
        let mut rekeyed = switched(&apply);
        rekeyed.request_key = "tune-2".into();
        assert_eq!(rekeyed.validate(&apply), Err(SATELLITE_HOST_TUNING_INVALID));
        let plan = request(SatelliteHostTuningActionV1::Plan {});
        let mut answered = switched(&apply);
        answered.hub_installation_id = plan.hub_installation_id;
        answered.satellite_installation_id = plan.satellite_installation_id;
        answered.satellite_incarnation_id = plan.satellite_incarnation_id;
        assert_eq!(answered.validate(&plan), Err(SATELLITE_HOST_TUNING_INVALID));
    }

    #[test]
    fn the_hub_classifies_refusals_from_typed_data_only_8621() {
        let error = |code: i32, data: Option<serde_json::Value>| crate::rpc::RpcError {
            code,
            message: format!("Policy denied: {SATELLITE_HOST_TUNING_PRESET_UNKNOWN}"),
            data,
        };
        for code in SATELLITE_HOST_TUNING_NO_EFFECT {
            let refusal = SatelliteHostTuningErrorV1::NoEffect(code);
            assert_eq!(
                SatelliteHostTuningErrorV1::from_rpc_error(&error(
                    -32602,
                    Some(refusal.refusal_data())
                )),
                refusal
            );
        }
        assert_eq!(
            SatelliteHostTuningErrorV1::from_rpc_error(&error(-32602, None)),
            SatelliteHostTuningErrorV1::Uncertain(SATELLITE_HOST_TUNING_REFUSED)
        );
        assert_eq!(
            SatelliteHostTuningErrorV1::from_rpc_error(&error(
                -32602,
                Some(
                    SatelliteHostTuningErrorV1::Uncertain(SATELLITE_HOST_TUNING_HELD)
                        .refusal_data()
                )
            )),
            SatelliteHostTuningErrorV1::Uncertain(SATELLITE_HOST_TUNING_HELD)
        );
        assert_eq!(
            SatelliteHostTuningErrorV1::from_rpc_error(&error(
                -32602,
                Some(serde_json::json!({"host_tuning_refusal":"made_up","no_effect":true}))
            )),
            SatelliteHostTuningErrorV1::Uncertain(SATELLITE_HOST_TUNING_REFUSED)
        );
        assert_eq!(
            SatelliteHostTuningErrorV1::from_rpc_error(&error(crate::rpc::METHOD_NOT_FOUND, None)),
            SatelliteHostTuningErrorV1::NoEffect(SATELLITE_HOST_TUNING_UNSUPPORTED)
        );
        assert_eq!(bounded_error(&"é".repeat(400)).len(), 512);
    }
}
