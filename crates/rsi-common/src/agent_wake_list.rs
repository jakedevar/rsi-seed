//! `AgentListWakes` result (#2389): the caller's own scheduled wakes with
//! everything a successor seat needs to confirm what carried over (#2021)
//! without reading `scheduled_jobs` by SQL: mode, watched session, the
//! `when` predicate and its deadline, the next fire time, and whether a
//! delivered message (a manager report, notice or ruling) is waiting inside
//! the wake.
//!
//! The owner is the transport-bound caller unless the request names a
//! `session_id` (#2418): then only a live worker the caller's
//! `AgentWorkerRoster` scope covers is read, and any other session is refused
//! with [`LIST_WAKES_TARGET_NOT_AUTHORIZED`].

use crate::wake_predicate::WakePredicate;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Refusal code for a `session_id` outside the caller's live roster scope.
pub const LIST_WAKES_TARGET_NOT_AUTHORIZED: &str = "list_wakes_target_not_authorized";

/// Longest prefix, in characters, of a pending message the listing carries.
/// The whole message is delivered when the wake fires.
pub const WAKE_PENDING_PREVIEW_CHARS: usize = 400;

/// `held_reason` of a wake an operator pause of its owner holds (#6761,
/// #6836): it stays enabled and is delivered once the pause clears.
pub const WAKE_HELD_OPERATOR_PAUSED: &str = "operator_paused";

/// A message delivered into a wake that has not fired yet (for example a
/// manager report queued as a `resume` wake on the receiving seat).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentWakePendingMessageV1 {
    pub message_id: Uuid,
    /// `report`, `escalation`, `ruling` or `message`.
    pub kind: String,
    /// Who sent it, as the routing layer names the source.
    pub from: String,
    /// `queued` (not yet claimed) or `claimed` (taken, delivery unsettled).
    pub state: String,
    /// The first [`WAKE_PENDING_PREVIEW_CHARS`] characters of the delivery.
    pub preview: String,
}

/// One wake owned by the caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentWakeV1 {
    pub job_id: Uuid,
    pub name: String,
    /// `fresh`, `resume`, `on_terminal` or `when`.
    pub mode: String,
    /// The watched session of an `on_terminal` wake.
    pub watch_session_id: Option<Uuid>,
    /// The predicate of a `when` wake.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<WakePredicate>,
    pub next_fire_at: DateTime<Utc>,
    /// Predicate timeout or busy-target recovery deadline, whichever is earlier.
    /// A pending predicate fires with `timed_out: true`; a still-busy target
    /// settles as `wake_recoverable` after its result has a durable owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline: Option<DateTime<Utc>>,
    pub enabled: bool,
    /// Why the wake was disabled, when recorded (for example `disabled_by_halt`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
    pub created_at: DateTime<Utc>,
    /// Daemon-owned (program guard, manager watch, background process): not
    /// cancellable by the owner.
    pub protected: bool,
    /// Why an enabled wake is held rather than fired when due (#6836):
    /// [`WAKE_HELD_OPERATOR_PAUSED`] while an operator pause of its owner
    /// holds it; delivered once the pause clears.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_reason: Option<String>,
    /// Present when a delivered message is waiting in this wake.
    pub pending_message: Option<AgentWakePendingMessageV1>,
    /// Present while the wake is retained after failed delivery attempts
    /// (#6807): its fire started no provider turn (for example
    /// `resume_start_failed`, or a retryable custody or capacity refusal), so
    /// it stays armed and is retried at `next_fire_at` with bounded backoff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_retry: Option<AgentWakeDeliveryRetryV1>,
}

/// The delivery-failure record of a retained wake (#6807): how many fires
/// started no turn, the typed reason of the last one and when the first
/// failed. Cleared when a delivery succeeds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentWakeDeliveryRetryV1 {
    pub attempts: u32,
    /// Typed reason of the last failed attempt (`resume_start_failed`, ...).
    pub last_code: String,
    pub first_failed_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentListWakesResultV1 {
    pub wakes: Vec<AgentWakeV1>,
    pub count: usize,
    pub truncated: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wake(delivery_retry: Option<AgentWakeDeliveryRetryV1>) -> AgentWakeV1 {
        let at = DateTime::parse_from_rfc3339("2026-11-11T13:42:51.689982000Z")
            .unwrap()
            .with_timezone(&Utc);
        AgentWakeV1 {
            job_id: Uuid::nil(),
            name: "job-6f083035".into(),
            mode: "resume".into(),
            watch_session_id: None,
            when: None,
            next_fire_at: at,
            deadline: None,
            enabled: true,
            disabled_reason: None,
            created_at: at,
            protected: false,
            held_reason: None,
            pending_message: None,
            delivery_retry,
        }
    }

    /// #6807: a retained wake carries its delivery failure on the wire; a
    /// wake with none omits the key, and a row from an older daemon decodes.
    #[test]
    fn delivery_retry_round_trips_and_is_optional_6807() {
        let retry = AgentWakeDeliveryRetryV1 {
            attempts: 2,
            last_code: "resume_start_failed".into(),
            first_failed_at: wake(None).created_at,
        };
        let kept = wake(Some(retry.clone()));
        let json = serde_json::to_value(&kept).unwrap();
        assert_eq!(json["delivery_retry"]["attempts"], 2);
        assert_eq!(json["delivery_retry"]["last_code"], "resume_start_failed");
        assert_eq!(serde_json::from_value::<AgentWakeV1>(json).unwrap(), kept);

        let mut plain = serde_json::to_value(wake(None)).unwrap();
        assert!(plain.get("delivery_retry").is_none());
        plain.as_object_mut().unwrap().remove("delivery_retry");
        assert_eq!(
            serde_json::from_value::<AgentWakeV1>(plain)
                .unwrap()
                .delivery_retry,
            None
        );
    }
}
