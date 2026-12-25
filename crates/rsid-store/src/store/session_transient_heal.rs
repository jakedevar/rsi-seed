//! Failed-transition hook for the transient-failure heal (Issue #1015).
//!
//! The finalizer calls [`heal_failed_session`] once a session has settled
//! `Failed`. Classification, eligibility, scheduling and the manager notice
//! live in `store::transient_heal`; this module owns the child-path bus event.

use std::sync::Arc;

use chrono::Utc;
use uuid::Uuid;

use crate::bus::{DaemonEvent, EventBus};
use crate::store::Store;
use crate::store::transient_heal::{HealSchedule, TransientHealOutcome};

/// Best effort: a heal failure never affects the finalizer.
pub async fn heal_failed_session(
    store: &Arc<rsid_core::store_lock::Mutex<Store>>,
    event_bus: &Arc<EventBus>,
    session_id: Uuid,
) {
    let (outcome, rearmed) = {
        let store = store.lock().await;
        let now = Utc::now();
        (
            store.schedule_transient_heal(session_id, now),
            store.rearm_wakes_refused_by_usage_limit(session_id, now),
        )
    };
    publish_heal_outcome(event_bus, session_id, outcome);
    // #6860: the wakes a usage-limit refusal consumed fire again at the reset.
    match rearmed {
        Ok(ids) if !ids.is_empty() => tracing::info!(
            %session_id,
            jobs = ?ids,
            "wakes refused by the provider usage limit re-armed for the reset"
        ),
        Ok(_) => {}
        Err(error) => tracing::warn!(%session_id, %error, "usage-limit wake re-arm failed"),
    }
}

pub fn publish_heal_outcome(
    event_bus: &Arc<EventBus>,
    session_id: Uuid,
    outcome: crate::error::Result<TransientHealOutcome>,
) {
    match outcome {
        Ok(
            TransientHealOutcome::Scheduled(schedule) | TransientHealOutcome::Exhausted(schedule),
        ) => {
            tracing::info!(
                %session_id,
                attempt = schedule.attempt,
                reason = %schedule.reason,
                exhausted = schedule.not_before.is_none(),
                "transient failure heal recorded"
            );
            publish_child_heal_event(event_bus, &schedule);
        }
        Ok(
            TransientHealOutcome::NotTransient(_)
            | TransientHealOutcome::Ineligible(_)
            | TransientHealOutcome::Deferred(_),
        ) => {}
        Err(error) => {
            tracing::warn!(%session_id, %error, "transient failure heal scheduling failed");
        }
    }
}

/// The child path: a lead covered by a manager already has a durable inbox
/// notice, so only the remaining sessions get the bus event.
fn publish_child_heal_event(event_bus: &Arc<EventBus>, schedule: &HealSchedule) {
    if schedule.manager_notified {
        return;
    }
    event_bus.publish(DaemonEvent::SessionHealScheduled {
        session_id: schedule.session_id,
        owner_session_id: schedule.owner_session_id,
        attempt: schedule.attempt,
        max_attempts: schedule.max_attempts,
        not_before: schedule
            .not_before
            .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)),
        reason: schedule.reason.clone(),
    });
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    /// #6860: the Failed-transition hook re-arms the wake a usage-limit refusal
    /// consumed (it fires again at the reset) and schedules no transient heal:
    /// the provider hold, not a heal, owns the next attempt.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[tokio::test]
    async fn the_failed_hook_rearms_the_wake_a_usage_limit_refusal_consumed() {
        use super::*;
        use rsi_common::types::{
            ConversationEvent, EventType, Recurrence, Role, ScheduleSpec, ScheduledJob,
            SessionStatus, WakeMode,
        };
        let store = Store::open_in_memory().unwrap();
        // The hook reads the live clock: the wake is delivered, the turn refused,
        // then the hook runs, in that order on the same clock.
        let delivered = Utc::now();
        let refused_at = Utc::now();
        let mut session = crate::test_support::make_test_session();
        session.id = Uuid::new_v4();
        session.status = SessionStatus::Failed;
        session.stop_reason =
            Some(crate::store_support::provider_defaults::PROVIDER_USAGE_LIMIT_STOP_REASON.into());
        store.insert_session(&session).unwrap();
        store
            .insert_event(&ConversationEvent {
                id: 0,
                session_id: session.id,
                sequence: 1,
                event_type: EventType::Message,
                role: Some(Role::Assistant),
                content: "You've hit your weekly limit \u{b7} resets Nov 16, 5am".into(),
                tool_name: None,
                tool_input: None,
                created_at: refused_at,
                offload_id: None,
                tool_use_id: None,
                metadata: None,
            })
            .unwrap();
        let wake = ScheduledJob {
            id: Uuid::new_v4(),
            name: "wake-when".into(),
            message: "jobs_terminal".into(),
            schedule: ScheduleSpec {
                recurrence: Recurrence::Once,
                anchor: delivered,
            },
            last_fired_at: Some(delivered),
            next_fire_at: delivered,
            enabled: false,
            working_dir: None,
            provider: None,
            model: None,
            project_id: None,
            created_at: delivered,
            updated_at: delivered,
            wake_mode: WakeMode::Resume,
            wake_session_id: Some(session.id),
        };
        store.insert_scheduled_job(&wake).unwrap();
        let store = Arc::new(rsid_core::store_lock::Mutex::new(store));
        let bus = Arc::new(EventBus::new(8));

        heal_failed_session(&store, &bus, session.id).await;

        let store = store.lock().await;
        let row = store.get_scheduled_job(&wake.id).unwrap().unwrap();
        assert!(row.enabled, "the consumed wake is re-armed, not retired");
        assert!(row.next_fire_at > refused_at, "it fires after the hold");
        let jobs = store.list_scheduled_jobs().unwrap();
        assert_eq!(
            jobs.iter()
                .filter(|job| job.wake_session_id == Some(session.id))
                .map(|job| job.id)
                .collect::<Vec<_>>(),
            vec![wake.id],
            "no transient heal is scheduled for a usage-limit refusal"
        );
    }
}
