//! Daemon error disposition (#3427). No cleanup or hard deletion is performed.
use super::stranded_issue_worker::StrandedIssueNotice;
use super::{Store, manager_actions::RecoveryOwnerMode};
use crate::error::Result;
use chrono::{DateTime, Utc};
use rsi_common::types::{
    ConversationEvent, EventType, Recurrence, ScheduleSpec, ScheduledJob, SessionStatus, WakeMode,
};
use rsid_config::store_support::error_disposition::recovery_job_id;
pub use rsid_config::store_support::error_disposition::{
    Disposition, ErrorFacts, PAGE_SIZE, STALE_ERROR_AGE_DAYS, TRANSIENT_PROVIDER_TERMINAL_REASONS,
    WorkEvidence, error_disposition_archived_key,
};
use rusqlite::{OptionalExtension, params};
use serde_json::json;
use uuid::Uuid;

pub(crate) fn clear_error_disposition_archived_on(
    conn: &rusqlite::Connection,
    id: Uuid,
) -> rusqlite::Result<()> {
    let key = error_disposition_archived_key(id);
    conn.execute("DELETE FROM daemon_settings WHERE key=?1", [key])?;
    Ok(())
}

impl Store {
    fn recovery_scope_hold(&self, worker: Uuid) -> Result<Option<&'static str>> {
        let Some((project, id)) = Self::bound_issue_for_worker_on(&self.conn, worker)? else {
            return Ok(None);
        };
        let Some(issue) = self.get_issue(id)? else {
            return Ok(Some("dispatch_scope_unreadable"));
        };
        Ok(super::dispatch_scope::DispatchPolicy::load(self, project).refusal(&issue))
    }

    fn seat_displaced_on(&self, id: Uuid) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM daemon_settings WHERE key IN (?2,?3))
               AND NOT EXISTS(SELECT 1 FROM harness_manager_scopes WHERE manager_session_id=?1)",
            params![
                id.to_string(),
                super::harness_manager::appointment_displaced_key(id),
                format!("manager_seat_displaced:{id}"),
            ],
            |r| r.get(0),
        )?)
    }

    pub fn check_error_disposition_scope(&self, job: &ScheduledJob) -> Result<()> {
        if let Some(worker) = job.wake_session_id
            && job.id == recovery_job_id(worker, job.created_at)
        {
            if let Some(reason) = self.recovery_scope_hold(worker)? {
                return Err(crate::error::DaemonError::PolicyDenied(reason.into()));
            }
            if self.seat_displaced_on(worker)? {
                return Err(crate::error::DaemonError::PolicyDenied(
                    "manager_seat_displaced".into(),
                ));
            }
        }
        Ok(())
    }

    /// Keyset pagination: held rows cannot starve older projects indefinitely.
    pub fn error_disposition_page(
        &self,
        after: Option<Uuid>,
        before: DateTime<Utc>,
    ) -> Result<Vec<Uuid>> {
        let mut stmt = self.conn.prepare(
            "SELECT s.id FROM sessions s LEFT JOIN model_invocations m ON m.id=s.model_invocation_id
             WHERE s.status IN ('Failed','Interrupted') AND s.id>?1
             AND julianday(COALESCE(m.completed_at,s.updated_at))<=julianday(?2) ORDER BY s.id LIMIT ?3",
        )?;
        let ids = stmt.query_map(
            params![
                after.map(|id| id.to_string()).unwrap_or_default(),
                before.to_rfc3339(),
                PAGE_SIZE as i64
            ],
            |r| r.get::<_, String>(0),
        )?;
        ids.map(|id| {
            Uuid::parse_str(&id?).map_err(|e| crate::error::DaemonError::Store(e.to_string()))
        })
        .collect()
    }

    pub fn error_disposition_facts(
        &self,
        id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<Option<ErrorFacts>> {
        let Some(session) = self.get_session(id)? else {
            return Ok(None);
        };
        if !matches!(
            session.status,
            SessionStatus::Failed | SessionStatus::Interrupted
        ) || !rsi_common::is_leaf_kind(session.session_kind)
        {
            return Ok(None);
        }
        let turns = (self.count_assistant_messages(id)?.max(0) as u32)
            .max(session.turn_count.unwrap_or(0))
            .max(session.num_turns.unwrap_or(0));
        let superseded: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE continued_from=?1)",
            [id.to_string()],
            |r| r.get(0),
        )?;
        let lead: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE lead_session_id=?1)",
            [id.to_string()],
            |r| r.get(0),
        )?;
        let protected = lead || self.error_disposition_manager_seat(id)?;
        let seat_displaced = self.seat_displaced_on(id)?;
        let owned: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM scheduled_jobs WHERE enabled=1
               AND wake_mode IN ('resume','when') AND wake_session_id=?1)
             OR EXISTS(SELECT 1 FROM agent_jobs WHERE owner_session_id=?1 AND state IN ('queued','running'))
             OR EXISTS(SELECT 1 FROM manager_review_assignments WHERE (reviewer_session_id=?1 OR author_session_id=?1)
               AND state IN ('reserved','allocating','active'))
             OR EXISTS(SELECT 1 FROM topology_node_attempts a JOIN topology_executions e ON e.id=a.execution_id
               WHERE a.session_id=?1 AND e.status IN ('accepted','running','cancelling')
               AND a.status IN ('reserved','launching','running','waiting'))",
            [id.to_string()], |r| r.get(0))?;
        let heal = self.transient_heal_state(super::transient_heal::transient_heal_job_id(id))?;
        let heal_exhausted = heal
            .as_ref()
            .is_some_and(|h| h.exhausted || h.window_expired(now));
        let heal_owned = heal
            .as_ref()
            .is_some_and(|h| !h.exhausted && !h.window_expired(now));
        let policy_paused = session
            .project_id
            .map(|project| self.get_harness_manager_policy(project))
            .transpose()?
            .flatten()
            .is_some_and(|grant| grant.policy.paused);
        let held = policy_paused
            || session.is_eval
            || owned
            || heal_owned
            || self.restart_intent_owns_session(id)?
            || session.retry_attempt.unwrap_or(0) < session.max_retries.unwrap_or(0)
            || self
                .recovery_owner_gate(id, RecoveryOwnerMode::AgentArchive)
                .is_err();
        let settled: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM harness_manager_v2_operations o
               WHERE o.project_id=(SELECT project_id FROM sessions WHERE id=?1) AND o.target_session_id=?1
               AND EXISTS(SELECT 1 FROM issues i WHERE i.id=json_extract(o.payload_json,'$.issue_binding.issue_id')
                 AND i.project_id=o.project_id AND i.status IN ('Closed','Cancelled')))
             OR EXISTS(SELECT 1 FROM topology_node_attempts a JOIN topology_executions e ON e.id=a.execution_id
               WHERE a.session_id=?1 AND e.status IN ('succeeded','failed','cancelled','blocked'))",
            [id.to_string()], |r| r.get(0))?;
        let node_attempt_settled: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM topology_node_attempts a
               WHERE a.session_id=?1 AND a.status IN ('succeeded','failed','cancelled','interrupted','blocked'))",
            [id.to_string()],
            |r| r.get(0),
        )?;
        let base = self.conn.query_row(
            "SELECT c.source_commit FROM sessions s JOIN sandbox_custody_roots c ON c.custody_id=s.sandbox_custody_id WHERE s.id=?1",
            [id.to_string()], |r| r.get::<_, String>(0)).optional()?;
        let attempts: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM daemon_settings WHERE key=?1",
                [format!("error_disposition_attempts:{id}")],
                |r| r.get(0),
            )
            .optional()?;
        let attempts: Vec<DateTime<Utc>> = attempts
            .map(|v| serde_json::from_str(&v))
            .transpose()?
            .unwrap_or_default();
        let attempts = attempts
            .into_iter()
            .filter(|at| *at > now - chrono::Duration::hours(24))
            .collect();
        let transient = (session.status == SessionStatus::Failed
            || session.terminal_reason.as_deref() == Some("error_during_execution"))
            && self.transient_failure_verdict(&session)?.is_transient();
        let notified: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM daemon_settings WHERE key=?1)",
            [format!("error_disposition_notice:{id}")],
            |r| r.get(0),
        )?;
        let terminal_at: Option<String> = self.conn.query_row(
            "SELECT m.completed_at FROM sessions s LEFT JOIN model_invocations m ON m.id=s.model_invocation_id WHERE s.id=?1",
            [id.to_string()], |r| r.get(0))?;
        let terminal_at = terminal_at
            .and_then(|t| DateTime::parse_from_rfc3339(&t).ok())
            .map(|t| t.with_timezone(&Utc))
            .unwrap_or(session.updated_at);
        Ok(Some(ErrorFacts {
            session,
            turns,
            terminal_at,
            superseded,
            protected,
            seat_displaced,
            held,
            settled,
            node_attempt_settled,
            transient,
            heal_exhausted,
            notified,
            base,
            attempts,
        }))
    }

    /// The snapshot and all ownership gates are checked again under the same
    /// transaction as the diagnosis and status/wake write. The caller holds the
    /// per-session spawn guard and has already preserved Git evidence.
    pub fn apply_error_disposition(
        &self,
        snapshot: &ErrorFacts,
        work: &WorkEvidence,
        stranded: &super::stranded_issue_worker::StrandedRequest<'_>,
        budget: u32,
        grace_minutes: u32,
        draining: bool,
        now: DateTime<Utc>,
    ) -> Result<Disposition> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let Some(facts) = self.error_disposition_facts(snapshot.session.id, now)? else {
            return Ok(Disposition::Hold);
        };
        if facts.terminal_at > now - chrono::Duration::minutes(i64::from(grace_minutes)) {
            return Ok(Disposition::Hold);
        }
        if facts.session.updated_at != snapshot.session.updated_at
            || facts.session.sandbox_root != snapshot.session.sandbox_root
            || facts.session.sandbox_branch != snapshot.session.sandbox_branch
        {
            return Ok(Disposition::Hold);
        }
        let rule = facts.classify(work, budget, now);
        if matches!(rule, Disposition::Archive | Disposition::Superseded)
            && work.commits
            && !work.landed
            && work.preserved_ref.is_none()
        {
            return Ok(Disposition::Hold);
        }

        if rule == Disposition::Hold || (draining && rule == Disposition::Resume) {
            return Ok(Disposition::Hold);
        }
        let s = &facts.session;
        if rule == Disposition::Resume
            && let Some(reason) = self.recovery_scope_hold(s.id)?
        {
            tracing::debug!(worker = %s.id, reason, "Issue worker recovery held by dispatch scope");
            return Ok(Disposition::Hold);
        }
        let key = format!("error_disposition_notice:{}", s.id);
        let notifies = matches!(rule, Disposition::Notice | Disposition::CreditExhausted);
        if notifies
            && self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM daemon_settings WHERE key=?1)",
                [&key],
                |r| r.get::<_, bool>(0),
            )?
        {
            return Ok(Disposition::Hold);
        }
        let mut diagnosis = json!({"session_id":s.id, "project":s.project_id, "provider":s.provider,
            "model":s.model, "status":s.status, "stop_reason":s.stop_reason,
            "terminal_reason":s.terminal_reason, "turns":facts.turns,
            "age_seconds":(now-facts.terminal_at).num_seconds(), "rule":format!("{rule:?}"),
            "preserved_ref":work.preserved_ref});
        if rule == Disposition::CreditExhausted {
            let route = s.model.as_deref().unwrap_or("unknown");
            diagnosis["credit_exhausted"] = json!({
                "provider": s.provider,
                "route": route,
                "key_class": facts.credit_exhausted_key_class(),
                "retryable": false,
                "suggestion": format!(
                    "Do not retry on {route}: the {:?} API key is out of credit and only the operator can fund it. Relaunch on another allowed route: a Claude Code or Codex seat, or OpenRouter within the directives.",
                    s.provider
                ),
            });
        }
        if notifies {
            // Return no change if there is no manager route, so a later appointment
            // can receive this notice. Never manufacture an operator to-do.
            if !self.record_error_disposition_notice(s, &diagnosis, now)? {
                return Ok(Disposition::Hold);
            }
            self.set_daemon_setting(&key, "true")?;
        }
        // #6973: archiving an Issue-bound worker that failed transiently must
        // not leave its Issue worker-less and unannounced. With no seat to
        // tell, hold the archive (like a Notice) so a later pass retries.
        if rule == Disposition::Archive {
            match self.record_stranded_issue_worker_notice(&facts, work, stranded, now)? {
                StrandedIssueNotice::NoRoute => return Ok(Disposition::Hold),
                StrandedIssueNotice::Recorded => {
                    diagnosis["stranded_issue_notice"] = json!(true);
                }
                StrandedIssueNotice::NotStranded => {}
            }
        }
        if rule == Disposition::Resume {
            let mut attempts = facts.attempts;
            attempts.push(now);
            let key = format!("error_disposition_attempts:{}", s.id);
            self.set_daemon_setting(&key, &serde_json::to_string(&attempts)?)?;
            let at = now + chrono::Duration::seconds(30 * (1_i64 << (attempts.len().min(8) - 1)));
            let job = ScheduledJob {
                id: recovery_job_id(s.id, now),
                name: format!("Error disposition {}", s.id),
                message:
                    "The daemon is resuming your interrupted work. Continue from your saved state."
                        .into(),
                schedule: ScheduleSpec {
                    recurrence: Recurrence::Once,
                    anchor: at,
                },
                last_fired_at: None,
                next_fire_at: at,
                enabled: true,
                working_dir: None,
                provider: None,
                model: None,
                project_id: s.project_id,
                created_at: now,
                updated_at: now,
                wake_mode: WakeMode::Resume,
                wake_session_id: Some(s.id),
            };
            super::scheduled_jobs::insert_scheduled_job_conn(&tx, &job)?;
        }
        // System events and friction commit with the transition, so retries never
        // lose a diagnosis or increment a burst twice.
        let max_seq = self.conversation_max_sequence(s.id)?;
        let sequence = i32::try_from(max_seq.saturating_add(1)).map_err(|_| {
            crate::error::DaemonError::Store("error disposition event sequence overflow".into())
        })?;
        let event = ConversationEvent {
            id: 0,
            session_id: s.id,
            sequence,
            event_type: EventType::System,
            role: None,
            content: format!("Error disposition: {rule:?}"),
            created_at: now,
            offload_id: None,
            tool_name: None,
            tool_input: None,
            tool_use_id: None,
            metadata: Some(Box::new(json!({"error_disposition": diagnosis}))),
        };
        Self::insert_event_in_transaction(&tx, &event, None)?;
        let normalize = |v: &str| -> String {
            let mut code = String::from("v_");
            code.extend(
                v.chars()
                    .take(32)
                    .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }),
            );
            code
        };
        let provider = normalize(&format!("{:?}", s.provider));
        let model = normalize(s.model.as_deref().unwrap_or("unknown"));
        let cause = normalize(s.stop_reason.as_deref().unwrap_or("unknown"));
        let friction = rsi_common::friction::NewFrictionEventV1::new(
            rsi_common::friction::FrictionKind::Terminal,
            &["error_disposition", &provider, &model, &cause],
        )
        .session(Some(s.id));
        super::friction::record_friction_in(&self.conn, &friction, now)?;
        match rule {
            Disposition::Delete => {
                self.soft_delete_session(s.id)?;
                tx.execute(
                    "DELETE FROM daemon_settings WHERE key=?1",
                    [super::daemon_settings::c5_autofile_pending_key(s.id)],
                )?;
            }
            Disposition::Archive | Disposition::Superseded => {
                self.update_session_status(s.id, SessionStatus::Archived)?;
                tx.execute(
                    "DELETE FROM daemon_settings WHERE key=?1",
                    [super::daemon_settings::c5_autofile_pending_key(s.id)],
                )?;
                Self::cancel_queued_recovery_for_archive_on(&tx, s.id)?;
                if rule == Disposition::Archive {
                    // #8763: record exact automatic archive provenance so a racing continuation can distinguish it from a human archive.
                    let updated_at: String = tx.query_row(
                        "SELECT updated_at FROM sessions WHERE id=?1",
                        [s.id.to_string()],
                        |r| r.get(0),
                    )?;
                    let v = json!({"prior_cursor_sequence": max_seq.max(0), "event_sequence": i64::from(sequence), "prior_status": s.status, "archived_updated_at": updated_at});
                    self.set_daemon_setting(&error_disposition_archived_key(s.id), &v.to_string())?;
                }
            }
            _ => {}
        }
        tx.commit()?;
        Ok(rule)
    }

    pub fn error_disposition_archive_restorable_for_cursor(
        &self,
        tip: Uuid,
        expected_seq: i64,
    ) -> Result<Option<SessionStatus>> {
        let key = error_disposition_archived_key(tip);
        let prior: Option<String> = self
            .conn
            .query_row(
                // #9251: a Failed cleanup leaves the on-disk state unknown, so it is not auto-restored.
                "SELECT json_extract(d.value,'$.prior_status') FROM sessions s JOIN daemon_settings d ON d.key=?2
                 WHERE s.id=?1 AND s.status='Archived' AND COALESCE(s.sandbox_cleanup_state,'') NOT IN ('Purged','Failed')
                   AND json_valid(d.value) AND s.updated_at=json_extract(d.value,'$.archived_updated_at')
                   AND json_extract(d.value,'$.event_sequence') BETWEEN json_extract(d.value,'$.prior_cursor_sequence') AND json_extract(d.value,'$.prior_cursor_sequence')+1
                   AND ?3 IN (json_extract(d.value,'$.prior_cursor_sequence'),json_extract(d.value,'$.event_sequence'))
                   AND (SELECT MAX(sequence) FROM conversation_events WHERE session_id=?1)=json_extract(d.value,'$.event_sequence')
                   AND EXISTS(SELECT 1 FROM conversation_events WHERE session_id=?1 AND sequence=json_extract(d.value,'$.event_sequence')
                     AND event_type='System' AND json_valid(metadata) AND json_extract(metadata,'$.error_disposition.rule')='Archive')",
                params![tip.to_string(), key, expected_seq],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let prior = match prior.as_deref() {
            Some("Failed") => SessionStatus::Failed,
            Some("Interrupted") => SessionStatus::Interrupted,
            _ => return Ok(None),
        };
        let blocked = super::sessions::verify_session_rotation_restore_gate_on(&self.conn, tip)
            .is_err()
            || super::sessions::historical_session_restore_blocked_on(&self.conn, tip)?;
        Ok((!blocked).then_some(prior))
    }
}

#[cfg(all(
    test,
    any(not(feature = "test-shard-mode"), feature = "test-shard-store-04")
))]
#[path = "error_disposition_tests.rs"]
mod tests;
