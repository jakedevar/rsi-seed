use super::Store;
use crate::error::Result;
use chrono::{SecondsFormat, Utc};
use rsi_common::types::ScheduledJob;
use rsid_core::automatic_watch::automatic_watch_on;
use rsid_store::store::scheduled_jobs::insert_scheduled_job_conn;
use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use uuid::Uuid;

const IDENTITY_REPAIR_KEY: &str = "automatic_watch_identity_repair_8808";

// #8808: rows armed before the marker existed carry identity only in their name.
const REPAIR_NAMED_CHILD_WATCHES: &str =
    "UPDATE scheduled_jobs SET schedule_json=json_set(schedule_json,'$.auto_child_watch',1)
      WHERE wake_mode LIKE 'on_terminal:%' AND name LIKE 'agent-child-%'
        AND json_valid(schedule_json)
        AND NOT EXISTS (SELECT 1 FROM harness_manager_watches WHERE job_id=scheduled_jobs.id)";

// #8808: a re-arm may already have renamed a launched child's or Issue worker's watch.
const REPAIR_RENAMED_CHILD_WATCHES: &str =
    "UPDATE scheduled_jobs SET schedule_json=json_set(schedule_json,'$.auto_child_watch',1)
      WHERE enabled=1 AND wake_mode LIKE 'on_terminal:%'
        AND name NOT LIKE 'agent-child-%' AND name NOT LIKE 'agent-message-%'
        AND json_valid(schedule_json)
        AND NOT EXISTS (SELECT 1 FROM harness_manager_watches WHERE job_id=scheduled_jobs.id)
        AND (EXISTS (SELECT 1 FROM agent_spawn_requests AS request
                      WHERE request.owner_session_id=scheduled_jobs.wake_session_id
                        AND scheduled_jobs.wake_mode='on_terminal:' || request.child_session_id
                        AND request.state='launched')
             OR EXISTS (SELECT 1 FROM harness_manager_v2_operations AS launch
                         WHERE launch.kind='lifecycle_action' AND launch.state='succeeded'
                           AND scheduled_jobs.wake_mode='on_terminal:' || launch.target_session_id
                           AND json_extract(launch.payload_json,'$.origin.origin')='agent'
                           AND json_extract(launch.payload_json,'$.origin.caller')
                               =scheduled_jobs.wake_session_id
                           AND json_extract(launch.payload_json,'$.issue_binding') IS NOT NULL))";

// #8808: a renamed mail watch is proven by its arming stamp or by the claim that armed it.
const REPAIR_MAIL_WATCHES: &str =
    "UPDATE scheduled_jobs SET schedule_json=json_set(schedule_json,'$.auto_mail_watch',1)
      WHERE wake_mode LIKE 'on_terminal:%' AND name NOT LIKE 'agent-child-%'
        AND CASE WHEN json_valid(schedule_json)
                 THEN json_extract(schedule_json,'$.auto_child_watch') IS NOT 1 END
        AND NOT EXISTS (SELECT 1 FROM harness_manager_watches WHERE job_id=scheduled_jobs.id)
        AND (name LIKE 'agent-message-%'
             OR (enabled=1 AND (
                  CASE WHEN json_valid(schedule_json)
                       THEN json_extract(schedule_json,'$.mail_armed_at') END IS NOT NULL
                  OR EXISTS (SELECT 1 FROM agent_message_delivery_attempts AS attempt
                               JOIN agent_messages AS message ON message.id=attempt.message_id
                              WHERE message.owner_session_id=scheduled_jobs.wake_session_id
                                AND scheduled_jobs.wake_mode=
                                    'on_terminal:' || attempt.delivery_session_id
                                AND julianday(attempt.claimed_at)
                                    >=julianday(scheduled_jobs.created_at)))))";

fn mark_child_watch_on(conn: &Connection, job_id: Uuid) -> Result<()> {
    conn.execute(
        "UPDATE scheduled_jobs SET schedule_json=json_set(schedule_json,'$.auto_child_watch',1)
          WHERE id=?1 AND json_valid(schedule_json)",
        [job_id.to_string()],
    )?;
    Ok(())
}

#[rsid_store_ext::store_ext(WatchIdentityStore)]
impl Store {
    // #8808: an automatic arm that deduplicates onto a manual watch claims it.
    pub fn claim_automatic_child_watch(&self, job_id: Uuid) -> Result<()> {
        mark_child_watch_on(&self.conn, job_id)
    }

    pub fn insert_automatic_child_watch(&self, job: &ScheduledJob) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        insert_scheduled_job_conn(&tx, job)?;
        mark_child_watch_on(&tx, job.id)?;
        tx.commit()?;
        Ok(())
    }

    // #8808: one-shot at startup; `None` once it has already run. Rows are only marked.
    pub fn repair_automatic_watch_identity(&self) -> Result<Option<(usize, usize)>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        if self.get_daemon_setting(IDENTITY_REPAIR_KEY)?.is_some() {
            return Ok(None);
        }
        let child = tx.execute(REPAIR_NAMED_CHILD_WATCHES, [])?
            + tx.execute(REPAIR_RENAMED_CHILD_WATCHES, [])?;
        let mail = tx.execute(REPAIR_MAIL_WATCHES, [])?;
        let at = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        self.set_daemon_setting(IDENTITY_REPAIR_KEY, &at)?;
        tx.commit()?;
        Ok(Some((child, mail)))
    }

    // #1567, #8808: a re-arm onto a watch keeps the row; an automatic watch keeps its name.
    pub fn retarget_watch_replacing_name(
        &self,
        owner: Uuid,
        existing: Uuid,
        name: &str,
        message: &str,
        reset_epoch: bool,
    ) -> Result<Vec<Uuid>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let current: String = tx.query_row(
            "SELECT name FROM scheduled_jobs WHERE id = ?1 AND enabled = 1 AND wake_session_id = ?2 AND NOT EXISTS (SELECT 1 FROM harness_manager_watches WHERE job_id = ?1)",
            params![existing.to_string(), owner.to_string()],
            |row| row.get(0),
        )?;
        let kept = automatic_watch_on(&tx, existing)?.any();
        let replaced = if kept {
            Vec::new()
        } else {
            self.disable_wakes_replaced_by_name(&tx, owner, name, existing)?
        };
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        tx.execute(
            "UPDATE scheduled_jobs SET name = ?2, message = ?3, updated_at = ?4,
               last_fired_at = CASE WHEN ?6 THEN NULL ELSE last_fired_at END,
               next_fire_at = CASE WHEN ?6 THEN ?4 ELSE next_fire_at END
             WHERE id = ?1 AND enabled = 1 AND wake_session_id = ?5",
            params![
                existing.to_string(),
                if kept { current.as_str() } else { name },
                message,
                now,
                owner.to_string(),
                reset_epoch
            ],
        )?;
        tx.commit()?;
        Ok(replaced)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsid_store::store_support::schedule_wake_job::{
        ScheduleWakeRequest, build_agent_scheduled_job,
    };

    fn watch(owner: Uuid) -> ScheduledJob {
        build_agent_scheduled_job(ScheduleWakeRequest {
            message: "watch".into(),
            in_seconds: None,
            at: None,
            name: Some("repair-worker".into()),
            every_seconds: None,
            mode: Some("on_terminal".into()),
            working_dir: std::path::PathBuf::from("/tmp"),
            provider: None,
            model: None,
            project_id: None,
            origin_session_id: Some(owner),
            watch_session_id: Some(Uuid::new_v4()),
        })
        .expect("watch")
    }

    #[test]
    fn an_automatic_watch_keeps_its_name_through_a_retarget_8808() {
        let store = Store::open_in_memory().expect("store");
        let owner = Uuid::new_v4();
        let job = watch(owner);
        store.insert_automatic_child_watch(&job).expect("insert");

        store
            .retarget_watch_replacing_name(owner, job.id, "renamed", "new text", false)
            .expect("retarget");

        let kept = store
            .get_scheduled_job(&job.id)
            .expect("read")
            .expect("row");
        assert_eq!(
            (kept.name.as_str(), kept.message.as_str()),
            ("repair-worker", "new text")
        );
        assert!(store.automatic_watch(job.id).expect("identity").child);
    }

    #[test]
    fn a_claimed_watch_is_marked_and_the_name_repair_runs_once_8808() {
        let store = Store::open_in_memory().expect("store");
        let owner = Uuid::new_v4();
        let manual = watch(owner);
        let mut legacy = watch(owner);
        legacy.name = format!("agent-child-{}", Uuid::new_v4());
        store.insert_scheduled_job(&manual).expect("manual");
        store.insert_scheduled_job(&legacy).expect("legacy");

        store.claim_automatic_child_watch(manual.id).expect("claim");
        let first = store.repair_automatic_watch_identity().expect("repair");

        assert_eq!(first, Some((1, 0)));
        assert!(store.automatic_watch(manual.id).expect("identity").child);
        assert!(store.automatic_watch(legacy.id).expect("identity").child);
        assert_eq!(
            store.repair_automatic_watch_identity().expect("again"),
            None
        );
    }
}
