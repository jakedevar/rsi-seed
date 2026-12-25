use super::Store;
use crate::error::Result;
use rusqlite::params;
use uuid::Uuid;

impl Store {
    /// #247: why an AUTOMATIC archive or sandbox reclaim must leave a terminal
    /// but resumable session alone: the operator paused it, or it is a worker
    /// bound to an Issue that is still `InProgress` with no final handoff (a
    /// manager halt for higher-priority work looks exactly like a finished
    /// Interrupted session once its tree is clean and in Git). The retention
    /// pass and the source-worktree settlement share this one predicate; an
    /// explicit archive does not consult it, and a finished worker, a closed or
    /// relaunched Issue and an archived session release it, so nothing is
    /// retained indefinitely.
    pub fn automatic_reclaim_resume_hold(&self, session_id: Uuid) -> Result<Option<&'static str>> {
        // #3908: a completed provider turn does not retire an Epic lead. It
        // may be waiting for manager mail without a scheduled wake. Keep the
        // checkout until the lead is explicitly replaced, unassigned or archived.
        let live_lead: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions epic JOIN sessions lead
               ON lead.id=epic.lead_session_id
             WHERE lead.id=?1 AND epic.session_kind='Epic'
               AND epic.status NOT IN ('Archived','Deleted')
               AND lead.status NOT IN ('Archived','Deleted'))",
            [session_id.to_string()],
            |row| row.get(0),
        )?;
        if live_lead {
            return Ok(Some("live_epic_lead"));
        }
        if self.manager_action_operator_paused(session_id)? {
            return Ok(Some("operator_paused"));
        }
        if let Some(pause) = self.automatic_reclaim_pause_hold(session_id)? {
            return Ok(Some(pause));
        }
        if self.unfinished_issue_worker_hold(session_id)? {
            return Ok(Some("unfinished_issue_worker"));
        }
        Ok(None)
    }

    /// The manager-side pauses that cover a session without any per-worker
    /// operator marker: the project policy's `paused` / `paused_epic_ids`
    /// (while the grant is not revoked) and the Epic's lead pause. A paused
    /// Epic's workers are resumable work, so neither the logical archive nor
    /// the source-worktree settlement may reclaim them (#2683). Read-only; it
    /// is part of [`Self::automatic_reclaim_resume_hold`], so the settlement
    /// audit and its pre-effect fence see a pause that arrives after intent.
    pub fn automatic_reclaim_pause_hold(&self, session_id: Uuid) -> Result<Option<&'static str>> {
        let Some(project) = self.get_session(session_id)?.and_then(|s| s.project_id) else {
            return Ok(None);
        };
        let epic = self.manager_action_session_epic(session_id)?;
        if let Some(policy) = self.get_harness_manager_policy(project)?
            && !policy.revoked
            && (policy.policy.paused
                || epic.is_some_and(|id| policy.policy.paused_epic_ids.contains(&id)))
        {
            return Ok(Some("manager_policy_paused"));
        }
        if let (Some(config), Some(epic)) = (self.get_harness_manager(project)?, epic)
            && self.manager_v2_action_pause(&config, epic)?.1
        {
            return Ok(Some("lead_paused"));
        }
        Ok(None)
    }

    /// A digest of the effective retention window, session row stamps, wake /
    /// review / Issue / pause facts, the latest eligible Issue binding and its
    /// Issue state, and descendant identities/statuses for containers. A terminal
    /// session gets a new event only by resuming, which moves its row.
    /// Elapsed time and external git state are not fingerprinted; the capped
    /// hold backoff still re-evaluates them, and a skip never archives anything.
    pub fn retention_input_fingerprint(&self, id: Uuid, window_hours: i64) -> Result<String> {
        let sid = id.to_string();
        let (fingerprint, kind) = self.conn.query_row(
            "SELECT ?4||'|'||COALESCE(s.status,'')||'|'||COALESCE(s.updated_at,'')||'|'
               ||COALESCE(s.pinned_at,'')||'|'||COALESCE(s.pending_archive,'')||'|'
               ||COALESCE(s.sandbox_root,'')||'|'||COALESCE(s.sandbox_cleanup_state,'')||'|'
               ||COALESCE(s.parent_id,'')||'|'||COALESCE(s.lead_session_id,'')||'|'
               ||(s.pending_question_json IS NOT NULL)||'|'
               ||(SELECT COUNT(*)||':'||COALESCE(MAX(updated_at),'') FROM scheduled_jobs
                   WHERE wake_session_id=?1 OR wake_mode=?2)||'|'
               ||(SELECT COUNT(*)||':'||COALESCE(MAX(updated_at),'')
                   FROM manager_review_assignments
                   WHERE author_session_id=?1 OR reviewer_session_id=?1)||'|'
               ||(SELECT COUNT(*) FROM issues WHERE created_by_session_id=?1)||'|'
               ||COALESCE((SELECT json_array(i.id,i.status,i.archived_at,i.updated_at,
                     (SELECT MAX(n.rowid) FROM harness_manager_v2_operations n
                      WHERE n.kind='lifecycle_action'
                        AND json_extract(n.payload_json,'$.issue_binding.issue_id')=i.id))
                   FROM harness_manager_v2_operations o
                   JOIN issues i ON i.project_id=o.project_id
                    AND i.id=json_extract(o.payload_json,'$.issue_binding.issue_id')
                   WHERE o.id=(SELECT b.id FROM harness_manager_v2_operations b
                     WHERE b.kind='lifecycle_action' AND b.target_session_id=?1
                       AND b.state IN ('running','succeeded')
                       AND json_extract(b.payload_json,'$.issue_binding') IS NOT NULL
                     ORDER BY b.rowid DESC LIMIT 1)), '')||'|'
               ||(SELECT COUNT(*)||':'||COALESCE(MAX(updated_at),'')
                   FROM harness_manager_v2_operations WHERE target_session_id=?1)||'|'
               ||COALESCE((SELECT value FROM daemon_settings WHERE key=?3),'')||'|'
               ||COALESCE((SELECT row_version||':'||updated_at
                   FROM harness_manager_v2_policies WHERE project_id=s.project_id),'')
               ,s.session_kind
             FROM sessions s WHERE s.id=?1",
            params![
                sid,
                format!("on_terminal:{sid}"),
                format!("manager_operator_pause:{sid}"),
                window_hours
            ],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )?;
        let kind = serde_json::from_value(serde_json::Value::String(kind))?;
        let mut digest = blake3::Hasher::new();
        digest.update(fingerprint.as_bytes());
        if !rsi_common::is_leaf_kind(kind) {
            // Use the gate's bounded traversal, including its cycle/size checks.
            // Sorting makes the digest independent of traversal order.
            let mut descendants = self.manager_action_descendant_ids(id)?;
            descendants.sort_unstable();
            let mut status = self
                .conn
                .prepare("SELECT status FROM sessions WHERE id=?1")?;
            for child in descendants.into_iter().filter(|child| *child != id) {
                let state: String = status.query_row([child.to_string()], |row| row.get(0))?;
                digest.update(child.as_bytes());
                digest.update(state.as_bytes());
                digest.update(&[0]);
            }
        }
        Ok(digest.finalize().to_hex().to_string())
    }
}

#[cfg(all(
    test,
    any(not(feature = "test-shard-mode"), feature = "test-shard-store-01")
))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::test_support::make_test_session;
    use chrono::Utc;
    use rsi_common::types::{Project, SessionStatus};

    fn completed_session() -> (Store, Uuid) {
        let store = Store::open_in_memory().unwrap();
        let project = Project {
            id: Uuid::new_v4(),
            name: "automatic reclaim".into(),
            path: None,
            description: None,
            color: Project::DEFAULT_COLOR.into(),
            context_files: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        store.insert_project(&project).unwrap();
        let mut session = make_test_session();
        session.project_id = Some(project.id);
        session.status = SessionStatus::Completed;
        store.insert_session(&session).unwrap();
        (store, session.id)
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn a_plain_completed_session_has_no_reclaim_hold_and_an_operator_pause_holds_it() {
        let (store, id) = completed_session();
        assert_eq!(store.automatic_reclaim_resume_hold(id).unwrap(), None);
        assert_eq!(store.automatic_reclaim_pause_hold(id).unwrap(), None);
        store.record_manager_operator_pause(id, true).unwrap();
        assert_eq!(
            store.automatic_reclaim_resume_hold(id).unwrap(),
            Some("operator_paused")
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn the_retention_fingerprint_is_stable_until_the_session_row_changes() {
        let (store, id) = completed_session();
        let before = store.retention_input_fingerprint(id, 24).unwrap();
        assert_eq!(before, store.retention_input_fingerprint(id, 24).unwrap());
        store.toggle_session_pin(id).unwrap();
        assert_ne!(before, store.retention_input_fingerprint(id, 24).unwrap());
    }
}
