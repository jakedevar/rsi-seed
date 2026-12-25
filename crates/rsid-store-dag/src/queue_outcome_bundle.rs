use chrono::{DateTime, Utc};
use rsi_common::types::ScheduledJob;
use rusqlite::params;
use uuid::Uuid;

use crate::Store;
use crate::error::{DaemonError, Result};

// #7783: any other schedule key is a hold or retry state that keeps its own turn.
const BUNDLE_SIBLINGS_SQL: &str = "SELECT j.id,
        CASE WHEN json_extract(j.schedule_json,'$.busy_target_hold.epoch')=j.updated_at
             THEN json_extract(j.schedule_json,'$.busy_target_hold.first_due_at') END
 FROM scheduled_jobs lead
 JOIN rolling_queue_entries led ON led.wake_job_id=lead.id
 JOIN scheduled_jobs j ON j.wake_session_id=lead.wake_session_id AND j.id<>lead.id
 JOIN rolling_queue_entries e ON e.wake_job_id=j.id AND e.project_id IS led.project_id
 WHERE lead.id=?1 AND lead.wake_mode='resume'
   AND j.enabled=1 AND j.last_fired_at IS NULL AND j.wake_mode='resume'
   AND json_valid(j.schedule_json)
   AND NOT EXISTS (SELECT 1 FROM json_each(j.schedule_json) k WHERE k.key NOT IN
       ('recurrence','anchor','busy_target_hold','delivery_claim','self_wake_input_seen',
        'self_wake_transfer','transferred_from','transferred_at'))
 ORDER BY j.created_at, j.id";

// #8743: the one read-only sibling scan both bundles share, so a refused or lost delivery leaves every row as it was.
pub(crate) fn due_wake_siblings(
    store: &Store,
    sql: &str,
    lead: &ScheduledJob,
    now: DateTime<Utc>,
    busy_slot: DateTime<Utc>,
) -> Result<Vec<ScheduledJob>> {
    let Some(target) = lead.wake_session_id else {
        return Ok(Vec::new());
    };
    let candidates = store
        .conn
        .prepare_cached(sql)?
        .query_map(params![lead.id.to_string()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut siblings = Vec::new();
    for (id, busy_first_due) in candidates {
        let id = Uuid::parse_str(&id).map_err(|error| DaemonError::Store(error.to_string()))?;
        let Some(job) = store.get_scheduled_job(&id)? else {
            continue;
        };
        // #7783: a busy-target hold is the one deferral the delivery itself ends.
        let due = match busy_first_due {
            Some(first) => {
                DateTime::parse_from_rfc3339(&first).is_ok_and(|first| first == job.schedule.anchor)
                    && job.next_fire_at <= busy_slot
            }
            None => job.next_fire_at == job.schedule.anchor && job.next_fire_at <= now,
        };
        if due
            && store.check_scheduled_wake_owner(target, &[id]).is_ok()
            && matches!(
                store.capture_scheduled_continuation_fence(target, &[id]),
                Ok(Some(_))
            )
        {
            siblings.push(job);
        }
    }
    Ok(siblings)
}

#[rsid_store_ext::store_ext(QueueOutcomeBundleStore)]
impl Store {
    // #7783: a read only, so a refused or lost delivery leaves every row as it was.
    pub fn queue_outcome_wake_siblings(
        &self,
        lead: &ScheduledJob,
        now: DateTime<Utc>,
        busy_slot: DateTime<Utc>,
    ) -> Result<Vec<ScheduledJob>> {
        due_wake_siblings(self, BUNDLE_SIBLINGS_SQL, lead, now, busy_slot)
    }

    // #7783/#8743: a row cancelled or moved mid-delivery must not settle the other rows' refusal.
    #[must_use]
    pub fn queue_outcome_wake_withdrawn(&self, target: Uuid, id: Uuid) -> bool {
        self.check_scheduled_wake_owner(target, &[id]).is_err()
            || !matches!(
                self.get_scheduled_job(&id),
                Ok(Some(job)) if job.wake_session_id == Some(target)
            )
    }
}

#[cfg(test)]
mod tests {
    use super::QueueOutcomeBundleStore;
    use crate::Store;
    use chrono::{DateTime, TimeZone, Utc};
    use rsi_common::rolling_queue::{
        RollingQueueBinding, RollingQueueEntryState, RollingQueueOutcome,
    };
    use rsi_common::types::{ScheduledJob, SessionStatus};
    use rsid_store::store::rolling_queue::NewQueueEntry;
    use uuid::Uuid;

    fn at(second: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, second).unwrap()
    }

    fn seated() -> (Store, Uuid) {
        let store = Store::open_in_memory().expect("store");
        let mut seat = rsid_store::test_support::make_test_session();
        seat.id = Uuid::new_v4();
        seat.status = SessionStatus::Running;
        store.insert_session(&seat).unwrap();
        (store, seat.id)
    }

    fn outcome_wake(store: &Store, seat: Uuid, project: Uuid, second: u32) -> ScheduledJob {
        let commit = format!("{second:040x}");
        let (entry, _) = store
            .enqueue_rolling_queue_source_for(
                &NewQueueEntry {
                    project_id: Some(project),
                    repo_path: "/tmp/repo".into(),
                    source_commit: commit.clone(),
                    source_session_id: seat,
                    owner_epic_id: Some(Uuid::new_v4()),
                    binding: RollingQueueBinding::Unbound,
                    work_key: None,
                    migration_version: None,
                    hot_files: Vec::new(),
                    test_filters: vec!["rsid=rolling_queue".into()],
                    fixes_tests: Vec::new(),
                    idempotency_key: commit,
                },
                Some(seat),
                at(second),
            )
            .expect("enqueue");
        store
            .claim_rolling_queue_batch(at(second), 1)
            .expect("claim")
            .expect("claimable");
        let wake = store
            .settle_rolling_queue_entry(
                entry.id,
                RollingQueueEntryState::Published,
                &RollingQueueOutcome::default(),
                at(second),
            )
            .expect("settle")
            .expect("an owner wake");
        store.get_scheduled_job(&wake).unwrap().expect("wake row")
    }

    fn sibling_ids(store: &Store, lead: &ScheduledJob, busy_slot: DateTime<Utc>) -> Vec<Uuid> {
        store
            .queue_outcome_wake_siblings(lead, at(10), busy_slot)
            .expect("siblings")
            .into_iter()
            .map(|job| job.id)
            .collect()
    }

    #[test]
    fn only_due_or_busy_held_wakes_of_the_same_project_are_siblings_7783() {
        let (store, seat) = seated();
        let project = Uuid::new_v4();
        let lead = outcome_wake(&store, seat, project, 1);
        let plain = outcome_wake(&store, seat, project, 2);
        outcome_wake(&store, seat, Uuid::new_v4(), 3);
        let deferred = outcome_wake(&store, seat, project, 4);
        store.defer_wake_when(deferred.id, at(30)).unwrap();
        let busy = outcome_wake(&store, seat, project, 5);
        store.start_busy_wake_hold(&busy, at(5)).unwrap();
        store.defer_wake_when(busy.id, at(35)).unwrap();

        assert_eq!(sibling_ids(&store, &lead, at(40)), vec![plain.id, busy.id]);
        assert_eq!(sibling_ids(&store, &lead, at(30)), vec![plain.id]);
    }

    #[test]
    fn a_disabled_wake_is_withdrawn_and_no_longer_a_sibling_7783() {
        let (store, seat) = seated();
        let project = Uuid::new_v4();
        let lead = outcome_wake(&store, seat, project, 1);
        let gone = outcome_wake(&store, seat, project, 2);
        assert!(!store.queue_outcome_wake_withdrawn(seat, gone.id));

        store
            .update_scheduled_job_fired(&gone.id, &at(6), Some(&gone.next_fire_at), false)
            .unwrap();

        assert!(store.queue_outcome_wake_withdrawn(seat, gone.id));
        assert!(sibling_ids(&store, &lead, at(40)).is_empty());
    }
}
