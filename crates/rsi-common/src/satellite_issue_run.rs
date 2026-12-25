// #8608: the closed start/observe/cancel wire for hub Issue work placed on a paired satellite.

use crate::satellite::{SATELLITE_WIRE_VERSION_V1, SatelliteUuidV1};
use crate::satellite_receiver_worker::{
    RECEIVER_RETURN_MAX_BYTES, SatelliteReceiverReturnV1, SatelliteReceiverSnapshotV1,
};
use serde::{Deserialize, Serialize};

pub const REQUEST_HUB_ISSUE_RUN_METHOD: &str = "RequestHubIssueRun";
pub const SATELLITE_ISSUE_RUN_VERSION: u16 = 1;
pub const SATELLITE_ISSUE_RUN_MAX_REQUEST_BYTES: usize = 512 * 1024;
pub const SATELLITE_ISSUE_RUN_MAX_CODE_BYTES: usize = 64;

pub const SATELLITE_ISSUE_RUN_INVALID: &str = "satellite_issue_run_invalid";
pub const SATELLITE_ISSUE_RUN_UNSUPPORTED: &str = "satellite_issue_run_unsupported";
pub const SATELLITE_ISSUE_RUN_PEER_CHANGED: &str = "satellite_issue_run_peer_changed";
pub const SATELLITE_ISSUE_RUN_HUB_NOT_ALLOWED: &str = "satellite_issue_run_hub_not_allowed";
pub const SATELLITE_ISSUE_RUN_NOT_FOUND: &str = "satellite_issue_run_not_found";
pub const SATELLITE_ISSUE_RUN_UNREACHABLE: &str = "satellite_issue_run_unreachable";
pub const SATELLITE_ISSUE_RUN_HELD: &str = "satellite_issue_run_held";
pub const SATELLITE_ISSUE_RUN_REFUSED: &str = "satellite_issue_run_refused";
pub const SATELLITE_ISSUE_RUN_CALLER_UNBOUND: &str = "satellite_issue_run_caller_unbound";
pub const SATELLITE_RECEIVER_MODEL_UNAVAILABLE: &str = "satellite_receiver_model_unavailable";

pub const SATELLITE_RECEIVER_REFUSAL_CODES: &[&str] = &[
    "satellite_receiver_snapshot_invalid",
    "satellite_receiver_fingerprint_conflict",
    "satellite_receiver_starter_not_granted",
    "satellite_receiver_launch_not_granted",
    "satellite_receiver_project_unavailable",
    "satellite_receiver_project_remapped",
    "satellite_receiver_concurrency_full",
    "satellite_receiver_budget_spent",
    SATELLITE_RECEIVER_MODEL_UNAVAILABLE,
    "satellite_receiver_auto_dispatch_off",
    "satellite_project_not_granted",
    "satellite_project_hub_not_allowed",
    "satellite_project_grant_disabled",
    "satellite_project_grant_expired",
    "satellite_project_grant_empty",
    "satellite_project_no_appointed_seat",
];

const ISSUE_RUN_NO_EFFECT: &[&str] = &[
    SATELLITE_ISSUE_RUN_INVALID,
    SATELLITE_ISSUE_RUN_CALLER_UNBOUND,
    SATELLITE_ISSUE_RUN_PEER_CHANGED,
    SATELLITE_ISSUE_RUN_HUB_NOT_ALLOWED,
    SATELLITE_ISSUE_RUN_NOT_FOUND,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SatelliteIssueRunErrorV1 {
    NoEffect(&'static str),
    Uncertain(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SatelliteIssueRunRefusalV1 {
    pub issue_run_refusal: String,
    pub no_effect: bool,
}

impl SatelliteIssueRunErrorV1 {
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::NoEffect(code) | Self::Uncertain(code) => code,
        }
    }

    #[must_use]
    pub fn refusal_data(self) -> serde_json::Value {
        serde_json::json!({
            "issue_run_refusal": self.code(),
            "no_effect": matches!(self, Self::NoEffect(_)),
        })
    }

    #[must_use]
    pub fn from_rpc_error(error: &crate::rpc::RpcError) -> Self {
        let refusal = error
            .data
            .clone()
            .and_then(|data| serde_json::from_value::<SatelliteIssueRunRefusalV1>(data).ok());
        let Some(refusal) = refusal else {
            return Self::Uncertain(SATELLITE_ISSUE_RUN_REFUSED);
        };
        let code = refusal.issue_run_refusal.as_str();
        if !refusal.no_effect {
            return if code == SATELLITE_ISSUE_RUN_HELD {
                Self::Uncertain(SATELLITE_ISSUE_RUN_HELD)
            } else {
                Self::Uncertain(SATELLITE_ISSUE_RUN_REFUSED)
            };
        }
        ISSUE_RUN_NO_EFFECT
            .iter()
            .chain(SATELLITE_RECEIVER_REFUSAL_CODES)
            .find(|known| code == **known)
            .map_or(Self::Uncertain(SATELLITE_ISSUE_RUN_REFUSED), |known| {
                Self::NoEffect(known)
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SatelliteIssueRunOpV1 {
    Start,
    Observe,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SatelliteIssueRunRequestV1 {
    pub wire_version: u16,
    pub hub_installation_id: SatelliteUuidV1,
    pub satellite_installation_id: SatelliteUuidV1,
    pub satellite_incarnation_id: SatelliteUuidV1,
    pub attempt_id: SatelliteUuidV1,
    pub op: SatelliteIssueRunOpV1,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<SatelliteReceiverSnapshotV1>,
}

impl SatelliteIssueRunRequestV1 {
    /// # Errors
    /// [`SATELLITE_ISSUE_RUN_INVALID`] for a nil id, a start without its matching snapshot or another op with one.
    pub fn validate(&self) -> Result<(), &'static str> {
        let ids = [
            self.hub_installation_id,
            self.satellite_installation_id,
            self.satellite_incarnation_id,
            self.attempt_id,
        ];
        let snapshot_matches = match (self.op, &self.snapshot) {
            (SatelliteIssueRunOpV1::Start, Some(snapshot)) => {
                snapshot.hub_installation_id == self.hub_installation_id
                    && snapshot.attempt_id == self.attempt_id
                    && snapshot.validate().is_ok()
            }
            (SatelliteIssueRunOpV1::Observe | SatelliteIssueRunOpV1::Cancel, None) => true,
            _ => false,
        };
        if self.wire_version == SATELLITE_WIRE_VERSION_V1
            && ids.iter().all(|id| !id.0.is_nil())
            && snapshot_matches
        {
            Ok(())
        } else {
            Err(SATELLITE_ISSUE_RUN_INVALID)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SatelliteIssueRunStateV1 {
    Pending,
    Running,
    Settled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SatelliteIssueRunOutcomeV1 {
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SatelliteIssueRunReceiptV1 {
    pub wire_version: u16,
    pub satellite_installation_id: SatelliteUuidV1,
    pub satellite_incarnation_id: SatelliteUuidV1,
    pub hub_installation_id: SatelliteUuidV1,
    pub attempt_id: SatelliteUuidV1,
    pub state: SatelliteIssueRunStateV1,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<SatelliteIssueRunOutcomeV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_return: Option<SatelliteReceiverReturnV1>,
}

fn code_token(code: &str) -> bool {
    (1..=SATELLITE_ISSUE_RUN_MAX_CODE_BYTES).contains(&code.len())
        && code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
}

fn full_sha(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl SatelliteIssueRunReceiptV1 {
    /// # Errors
    /// [`SATELLITE_ISSUE_RUN_PEER_CHANGED`] when it names another peer or incarnation, else [`SATELLITE_ISSUE_RUN_INVALID`].
    pub fn validate(&self, request: &SatelliteIssueRunRequestV1) -> Result<(), &'static str> {
        if self.satellite_installation_id != request.satellite_installation_id
            || self.satellite_incarnation_id != request.satellite_incarnation_id
        {
            return Err(SATELLITE_ISSUE_RUN_PEER_CHANGED);
        }
        let settled = self.state == SatelliteIssueRunStateV1::Settled;
        let failed = self.outcome == Some(SatelliteIssueRunOutcomeV1::Failed);
        let return_valid = self.worker_return.as_ref().is_none_or(|value| {
            value.handoff.len() <= RECEIVER_RETURN_MAX_BYTES
                && value.published_head.as_deref().is_none_or(full_sha)
        });
        let valid = self.wire_version == SATELLITE_WIRE_VERSION_V1
            && self.hub_installation_id == request.hub_installation_id
            && self.attempt_id == request.attempt_id
            && settled == self.outcome.is_some()
            && self
                .failure_code
                .as_deref()
                .is_none_or(|code| failed && code_token(code))
            && (settled || self.worker_return.is_none())
            && return_valid;
        if valid {
            Ok(())
        } else {
            Err(SATELLITE_ISSUE_RUN_INVALID)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::satellite_project_grant::SatelliteGrantStarterV1;
    use uuid::Uuid;

    fn id() -> SatelliteUuidV1 {
        SatelliteUuidV1(Uuid::new_v4())
    }

    fn request(op: SatelliteIssueRunOpV1) -> SatelliteIssueRunRequestV1 {
        let (hub, attempt) = (id(), id());
        SatelliteIssueRunRequestV1 {
            wire_version: SATELLITE_WIRE_VERSION_V1,
            hub_installation_id: hub,
            satellite_installation_id: id(),
            satellite_incarnation_id: id(),
            attempt_id: attempt,
            op,
            snapshot: (op == SatelliteIssueRunOpV1::Start).then(|| SatelliteReceiverSnapshotV1 {
                hub_installation_id: hub,
                attempt_id: attempt,
                hub_project_id: id(),
                hub_issue_number: 8608,
                title: "peer method".into(),
                body: String::new(),
                handoffs: Vec::new(),
                starter: SatelliteGrantStarterV1::IssuePipeline,
                launch: None,
            }),
        }
    }

    fn receipt(request: &SatelliteIssueRunRequestV1) -> SatelliteIssueRunReceiptV1 {
        SatelliteIssueRunReceiptV1 {
            wire_version: SATELLITE_WIRE_VERSION_V1,
            satellite_installation_id: request.satellite_installation_id,
            satellite_incarnation_id: request.satellite_incarnation_id,
            hub_installation_id: request.hub_installation_id,
            attempt_id: request.attempt_id,
            state: SatelliteIssueRunStateV1::Running,
            outcome: None,
            failure_code: None,
            worker_return: None,
        }
    }

    #[test]
    fn the_wire_is_closed_a_start_carries_its_own_snapshot_and_no_other_op_does_8608() {
        for op in [
            SatelliteIssueRunOpV1::Start,
            SatelliteIssueRunOpV1::Observe,
            SatelliteIssueRunOpV1::Cancel,
        ] {
            assert_eq!(request(op).validate(), Ok(()));
        }
        let mut observe = request(SatelliteIssueRunOpV1::Observe);
        observe.snapshot = request(SatelliteIssueRunOpV1::Start).snapshot;
        assert_eq!(observe.validate(), Err(SATELLITE_ISSUE_RUN_INVALID));
        let mut start = request(SatelliteIssueRunOpV1::Start);
        start.snapshot.as_mut().unwrap().attempt_id = id();
        assert_eq!(start.validate(), Err(SATELLITE_ISSUE_RUN_INVALID));
        let mut start = request(SatelliteIssueRunOpV1::Start);
        start.satellite_incarnation_id = SatelliteUuidV1(Uuid::nil());
        assert_eq!(start.validate(), Err(SATELLITE_ISSUE_RUN_INVALID));
        let mut value = serde_json::to_value(request(SatelliteIssueRunOpV1::Cancel)).unwrap();
        value["op"] = "restart".into();
        assert!(serde_json::from_value::<SatelliteIssueRunRequestV1>(value).is_err());
        let mut value = serde_json::to_value(request(SatelliteIssueRunOpV1::Cancel)).unwrap();
        value["force"] = true.into();
        assert!(serde_json::from_value::<SatelliteIssueRunRequestV1>(value).is_err());
    }

    #[test]
    fn a_receipt_from_another_peer_or_incarnation_is_a_peer_change_8608() {
        let request = request(SatelliteIssueRunOpV1::Observe);
        assert_eq!(receipt(&request).validate(&request), Ok(()));
        let mut moved = receipt(&request);
        moved.satellite_incarnation_id = id();
        assert_eq!(
            moved.validate(&request),
            Err(SATELLITE_ISSUE_RUN_PEER_CHANGED)
        );
        let mut moved = receipt(&request);
        moved.satellite_installation_id = id();
        assert_eq!(
            moved.validate(&request),
            Err(SATELLITE_ISSUE_RUN_PEER_CHANGED)
        );
        let mut unsettled = receipt(&request);
        unsettled.outcome = Some(SatelliteIssueRunOutcomeV1::Succeeded);
        assert_eq!(
            unsettled.validate(&request),
            Err(SATELLITE_ISSUE_RUN_INVALID)
        );
        let mut settled = receipt(&request);
        settled.state = SatelliteIssueRunStateV1::Settled;
        settled.outcome = Some(SatelliteIssueRunOutcomeV1::Failed);
        settled.failure_code = Some("satellite_receiver_concurrency_full".into());
        assert_eq!(settled.validate(&request), Ok(()));
        settled.failure_code = Some("Raw satellite text".into());
        assert_eq!(settled.validate(&request), Err(SATELLITE_ISSUE_RUN_INVALID));
    }

    fn rpc_error(message: &str, data: Option<serde_json::Value>) -> crate::rpc::RpcError {
        crate::rpc::RpcError {
            code: crate::rpc::INVALID_PARAMS,
            message: message.into(),
            data,
        }
    }

    #[test]
    fn only_an_explicit_structured_pre_effect_refusal_proves_no_effect_8608() {
        for code in ISSUE_RUN_NO_EFFECT
            .iter()
            .chain(SATELLITE_RECEIVER_REFUSAL_CODES)
        {
            let refusal = SatelliteIssueRunErrorV1::NoEffect(code);
            assert_eq!(
                SatelliteIssueRunErrorV1::from_rpc_error(&rpc_error(
                    "anything",
                    Some(refusal.refusal_data())
                )),
                refusal
            );
        }
        let held = SatelliteIssueRunErrorV1::Uncertain(SATELLITE_ISSUE_RUN_HELD);
        assert_eq!(
            SatelliteIssueRunErrorV1::from_rpc_error(&rpc_error(
                "Policy denied: satellite_issue_run_held",
                Some(held.refusal_data())
            )),
            held
        );
        let uncertain = SatelliteIssueRunErrorV1::Uncertain(SATELLITE_ISSUE_RUN_REFUSED);
        for code in [
            SATELLITE_ISSUE_RUN_NOT_FOUND,
            "satellite_receiver_fingerprint_conflict",
        ] {
            assert_eq!(
                SatelliteIssueRunErrorV1::from_rpc_error(&rpc_error(
                    &format!("Policy denied: {code}"),
                    None
                )),
                uncertain,
                "a code in the message alone proves nothing"
            );
            assert_eq!(
                SatelliteIssueRunErrorV1::from_rpc_error(&rpc_error(
                    code,
                    Some(serde_json::json!({"issue_run_refusal": code, "no_effect": false}))
                )),
                uncertain,
                "a listed code the receiver did not mark pre-effect is uncertain"
            );
        }
        for data in [
            None,
            Some(serde_json::json!({"code": SATELLITE_ISSUE_RUN_NOT_FOUND})),
            Some(serde_json::json!({
                "issue_run_refusal": "satellite_receiver_launch_crashed", "no_effect": true
            })),
            Some(serde_json::json!({
                "issue_run_refusal": SATELLITE_ISSUE_RUN_NOT_FOUND, "no_effect": true, "x": 1
            })),
        ] {
            assert_eq!(
                SatelliteIssueRunErrorV1::from_rpc_error(&rpc_error(
                    "Store error: satellite_issue_run_not_found",
                    data.clone()
                )),
                uncertain,
                "{data:?}"
            );
        }
    }
}
