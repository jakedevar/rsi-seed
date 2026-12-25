use chrono::{DateTime, Utc};
use rsi_common::types::ScheduledJob;

use crate::Store;
use crate::error::Result;
use crate::queue_outcome_bundle::due_wake_siblings;

// #8743: only queued agent reports to the same recipient; rulings, escalations, down-mail and daemon notices keep their own turn.
const REPORT_SIBLINGS_SQL: &str = "SELECT j.id,
        CASE WHEN json_extract(j.schedule_json,'$.busy_target_hold.epoch')=j.updated_at
             THEN json_extract(j.schedule_json,'$.busy_target_hold.first_due_at') END
 FROM scheduled_jobs lead
 JOIN manager_tier_messages led ON led.id=lead.id
 JOIN scheduled_jobs j ON j.wake_session_id=lead.wake_session_id AND j.id<>lead.id
 JOIN manager_tier_messages m ON m.id=j.id
 WHERE lead.id=?1 AND lead.wake_mode='resume'
   AND led.kind='report' AND led.direction='up' AND led.source_session_id IS NOT NULL
   AND led.state='queued'
   AND j.enabled=1 AND j.last_fired_at IS NULL AND j.wake_mode='resume'
   AND m.kind='report' AND m.direction='up' AND m.source_session_id IS NOT NULL
   AND m.state='queued' AND m.target_ref=led.target_ref
   AND json_valid(j.schedule_json)
   AND NOT EXISTS (SELECT 1 FROM json_each(j.schedule_json) k WHERE k.key NOT IN
       ('recurrence','anchor','busy_target_hold','delivery_claim','self_wake_input_seen',
        'self_wake_transfer','transferred_from','transferred_at'))
 ORDER BY j.created_at, j.id";

#[rsid_store_ext::store_ext(ReportWakeBundleStore)]
impl Store {
    // #8743: reports that piled up behind one recipient ride the same turn; a refused delivery leaves every row as it was.
    pub fn report_wake_siblings(
        &self,
        lead: &ScheduledJob,
        now: DateTime<Utc>,
        busy_slot: DateTime<Utc>,
    ) -> Result<Vec<ScheduledJob>> {
        due_wake_siblings(self, REPORT_SIBLINGS_SQL, lead, now, busy_slot)
    }
}

#[cfg(test)]
#[path = "report_wake_bundle_tests.rs"]
mod tests;
