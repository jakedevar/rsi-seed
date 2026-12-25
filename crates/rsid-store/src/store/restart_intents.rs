//! Exact, daemon-owned continuation of turns interrupted by a graceful restart.

use super::Store;
use super::released_sha256::Sha256;
use crate::error::{DaemonError, Result};
use chrono::{SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use uuid::Uuid;

// RSI-RELEASED-MIGRATION-BEGIN: v134-restart-intent-catalog
const TABLE_SQL: &str = "CREATE TABLE daemon_restart_intents (
    id TEXT PRIMARY KEY CHECK(rsi_uuid_is_canonical(id)),
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE RESTRICT,
    invocation_id TEXT NOT NULL REFERENCES model_invocations(id) ON DELETE RESTRICT,
    custody_id TEXT REFERENCES sandbox_custody_roots(custody_id) ON DELETE RESTRICT,
    custody_generation INTEGER CHECK(custody_generation IS NULL OR custody_generation>0),
    boot_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(boot_id)),
    claim_boot_id TEXT CHECK(claim_boot_id IS NULL OR rsi_uuid_is_canonical(claim_boot_id)),
    continuation_invocation_id TEXT UNIQUE REFERENCES model_invocations(id) ON DELETE RESTRICT,
    state TEXT NOT NULL CHECK(state IN ('pending','claimed','delivered','failed')),
    outcome TEXT CHECK(outcome IS NULL OR outcome IN ('shutdown_cancelled','restart_reconciled_interrupted','not_needed','review_owned','pending_archive','pending_question','operator_paused','custody_changed','newer_turn','competing_owner','not_resumable','dispatch_failed','dispatch_unknown')),
    created_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(created_at)),
    updated_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(updated_at)),
    claimed_at TEXT CHECK(claimed_at IS NULL OR rsi_rfc3339_nanos_is_canonical(claimed_at)),
    delivered_at TEXT CHECK(delivered_at IS NULL OR rsi_rfc3339_nanos_is_canonical(delivered_at)),
    UNIQUE(session_id,invocation_id),
    CHECK((custody_id IS NULL)=(custody_generation IS NULL)),
    CHECK(state!='delivered' OR continuation_invocation_id IS NOT NULL)
)";
const PENDING_INDEX_SQL: &str = "CREATE INDEX daemon_restart_intents_pending ON daemon_restart_intents(state,id) WHERE state IN ('pending','claimed')";
const SESSION_INDEX_SQL: &str = "CREATE INDEX daemon_restart_intents_session ON daemon_restart_intents(session_id,state,invocation_id)";
const ACTIVE_INDEX_SQL: &str = "CREATE UNIQUE INDEX daemon_restart_intents_one_owner ON daemon_restart_intents(session_id) WHERE state IN ('pending','claimed')";
const REVIEW_FORWARD_SQL: &str = "CREATE TRIGGER manager_review_assignments_v121_forward
        BEFORE UPDATE ON manager_review_assignments
        WHEN NEW.row_version!=OLD.row_version+1 OR NEW.updated_at=OLD.updated_at
          OR NOT ((OLD.state='reserved' AND NEW.state IN ('allocating','superseded','cancelled','failed'))
              OR (OLD.state='allocating' AND NEW.state IN ('active','superseded','cancelled','failed'))
              OR (OLD.state='active' AND NEW.state IN ('submitted','superseded','cancelled','failed'))
              OR (OLD.state IN ('submitted','cancelled','failed') AND NEW.state='superseded')
              OR (OLD.state='active' AND NEW.state='active'
                  AND NEW.reviewer_session_id IS OLD.reviewer_session_id
                  AND NEW.reviewer_custody_id IS OLD.reviewer_custody_id
                  AND NEW.reviewer_custody_generation IS OLD.reviewer_custody_generation
                  AND NEW.action_operation_id IS OLD.action_operation_id
                  AND NEW.failure_code IS OLD.failure_code
                  AND NEW.terminal_at IS OLD.terminal_at
                  AND NEW.superseded_by_assignment_id IS OLD.superseded_by_assignment_id
                  AND NEW.reviewer_invocation_id!=OLD.reviewer_invocation_id
                  AND NOT EXISTS(SELECT 1 FROM manager_review_receipts receipt WHERE receipt.assignment_id=OLD.assignment_id)
                  AND EXISTS(SELECT 1 FROM model_invocations old_invocation
                    WHERE old_invocation.id=OLD.reviewer_invocation_id
                      AND old_invocation.session_id=OLD.reviewer_session_id
                      AND old_invocation.status NOT IN ('running','cancellation_requested'))
                  AND EXISTS(SELECT 1 FROM model_invocations new_invocation
                    JOIN sessions reviewer ON reviewer.id=NEW.reviewer_session_id
                    JOIN sandbox_custody_roots custody ON custody.custody_id=NEW.reviewer_custody_id
                    WHERE new_invocation.id=NEW.reviewer_invocation_id
                      AND new_invocation.session_id=NEW.reviewer_session_id
                      AND new_invocation.parent_invocation_id=OLD.reviewer_invocation_id
                      AND new_invocation.admission_status='admitted'
                      AND new_invocation.status='running'
                      AND new_invocation.purpose='session.continue.resume'
                      AND reviewer.model_invocation_id=NEW.reviewer_invocation_id
                      AND reviewer.sandbox_custody_id=NEW.reviewer_custody_id
                      AND custody.owner_session_id=reviewer.id
                      AND custody.generation=NEW.reviewer_custody_generation
                      AND custody.state='live' AND custody.validation_state='verified'
                      AND custody.validated_generation=custody.generation
                      AND ((new_invocation.trigger_source='daemon_restart'
                            AND EXISTS(SELECT 1 FROM daemon_restart_intents intent
                              WHERE intent.session_id=reviewer.id
                                AND intent.invocation_id=OLD.reviewer_invocation_id
                                AND intent.continuation_invocation_id=new_invocation.id
                                AND intent.state='delivered'
                                AND intent.outcome IN ('shutdown_cancelled','restart_reconciled_interrupted')
                                AND new_invocation.dedup_key='daemon.restart:'||intent.id))
                        OR (new_invocation.trigger_source='continue_session'
                            AND EXISTS(SELECT 1 FROM harness_manager_v2_operations operation
                              WHERE operation.id=substr(new_invocation.dedup_key,16)
                                AND new_invocation.dedup_key='manager.action:'||operation.id
                                AND operation.target_session_id=reviewer.id
                                AND operation.project_id=OLD.project_id
                                AND operation.kind='lifecycle_action'
                                AND json_extract(operation.payload_json,'$.request.operation.action')='resume_lead'
                                AND operation.state IN ('running','succeeded')))))))
        BEGIN SELECT RAISE(ABORT,'manager review assignment transition is not forward'); END";

// Pinned successor for the retained 18 V121 objects and the forward trigger.
const V134_REVIEW_CATALOG_FINGERPRINT: &str =
    "sha256:5963b307e653eb241e87a6cb411f4d4e08f2ef43f50995662d1600e3d5a86948";

pub(crate) const CATALOG: [(&str, &str, &str); 4] = [
    ("table", "daemon_restart_intents", TABLE_SQL),
    ("index", "daemon_restart_intents_pending", PENDING_INDEX_SQL),
    ("index", "daemon_restart_intents_session", SESSION_INDEX_SQL),
    (
        "index",
        "daemon_restart_intents_one_owner",
        ACTIVE_INDEX_SQL,
    ),
];
// RSI-RELEASED-MIGRATION-END: v134-restart-intent-catalog

// RSI-RELEASED-MIGRATION-BEGIN: v134-restart-intent-migration
pub(crate) fn apply_v134_migration(store: &Store) -> Result<()> {
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
    let version: i32 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version != 133 {
        return Err(DaemonError::Store(format!(
            "V134 requires V133, found V{version}"
        )));
    }
    super::manager_review_v121::validate_v121_catalog(&tx)?;
    super::topology_v129::validate_v129_catalog(&tx)?;
    super::topology_agent_audit::validate_v133_catalog(&tx)?;
    for (_, _, sql) in CATALOG {
        tx.execute_batch(sql)?;
    }
    // The V121 migration and its released pin stay immutable. Replace only
    // its forward trigger after verifying the exact V121 predecessor.
    tx.execute_batch("DROP TRIGGER manager_review_assignments_v121_forward")?;
    tx.execute_batch(REVIEW_FORWARD_SQL)?;
    tx.execute_batch("PRAGMA user_version = 134")?;
    validate_v134_catalog(&tx)?;
    tx.commit()?;
    Ok(())
}
// RSI-RELEASED-MIGRATION-END: v134-restart-intent-migration

// RSI-RELEASED-MIGRATION-BEGIN: v134-restart-intent-validator
pub(crate) fn validate_v134_catalog(conn: &Connection) -> Result<()> {
    for (kind, name, expected) in CATALOG {
        let actual: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type=?1 AND name=?2",
                params![kind, name],
                |r| r.get(0),
            )
            .map_err(|_| DaemonError::Store(format!("V134 catalog missing {name}")))?;
        if actual != expected {
            return Err(DaemonError::Store(format!("V134 catalog changed {name}")));
        }
    }
    let mut hash = Sha256::new();
    for (kind, name) in super::manager_review_v121::V121_CATALOG_OBJECTS {
        let sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type=?1 AND name=?2",
                params![kind, name],
                |r| r.get(0),
            )
            .map_err(|_| DaemonError::Store(format!("V134 review catalog missing {name}")))?;
        if name == "manager_review_assignments_v121_forward" && sql != REVIEW_FORWARD_SQL {
            return Err(DaemonError::Store(
                "V134 review forward trigger changed".into(),
            ));
        }
        hash.update(kind.as_bytes());
        hash.update([0]);
        hash.update(name.as_bytes());
        hash.update([0]);
        hash.update(sql.as_bytes());
        hash.update([0xff]);
    }
    let actual = format!("sha256:{:x}", hash.finalize());
    if actual != V134_REVIEW_CATALOG_FINGERPRINT {
        return Err(DaemonError::Store(format!(
            "V134 review catalog fingerprint mismatch: {actual}"
        )));
    }
    Ok(())
}
// RSI-RELEASED-MIGRATION-END: v134-restart-intent-validator

/// The exact V134 forward trigger text: the only text the widening migration
/// replaces, and the one fixtures restore when they rewind it.
pub(crate) fn review_forward_predecessor_sql() -> &'static str {
    REVIEW_FORWARD_SQL
}

/// Test fixtures that rewind V133 must first remove the V134 successor
/// catalog and restore the exact released V121 trigger text.
#[cfg(test)]
pub(crate) fn rewind_v134_fixture_to_v133(conn: &Connection) {
    conn.execute_batch(
        "DROP TRIGGER manager_review_assignments_v121_forward;
         DROP TABLE daemon_restart_intents;
         CREATE TRIGGER manager_review_assignments_v121_forward
        BEFORE UPDATE ON manager_review_assignments
        WHEN NEW.row_version!=OLD.row_version+1 OR NEW.updated_at=OLD.updated_at
          OR NOT ((OLD.state='reserved' AND NEW.state IN ('allocating','superseded','cancelled','failed'))
              OR (OLD.state='allocating' AND NEW.state IN ('active','superseded','cancelled','failed'))
              OR (OLD.state='active' AND NEW.state IN ('submitted','superseded','cancelled','failed'))
              OR (OLD.state IN ('submitted','cancelled','failed') AND NEW.state='superseded'))
        BEGIN SELECT RAISE(ABORT,'manager review assignment transition is not forward'); END;
         PRAGMA user_version=133;",
    )
    .expect("rewind V134 catalog");
    super::manager_review_v121::validate_v121_catalog(conn).expect("exact V121 trigger restored");
}

#[derive(Debug, Clone)]
pub struct RestartIntent {
    pub id: Uuid,
    pub session_id: Uuid,
    pub invocation_id: Uuid,
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true)
}

impl Store {
    /// Called immediately before signaling one still-live turn. The SQL
    /// predicate makes a turn that finished during the drain ineligible.
    pub fn record_restart_intent(&self, session_id: Uuid, boot_id: Uuid) -> Result<bool> {
        self.record_restart_intent_inner(session_id, boot_id, None)
    }

    // #9046/#9153: a live multi-call turn outlives its first model call; its process handle proves which invocation owns the turn.
    pub fn record_multicall_restart_intent(
        &self,
        session_id: Uuid,
        boot_id: Uuid,
        launch_invocation_id: Uuid,
    ) -> Result<bool> {
        self.record_restart_intent_inner(session_id, boot_id, Some(launch_invocation_id))
    }

    fn record_restart_intent_inner(
        &self,
        session_id: Uuid,
        boot_id: Uuid,
        harness_invocation_id: Option<Uuid>,
    ) -> Result<bool> {
        let id = Uuid::new_v4();
        let at = now();
        let session_id = session_id.to_string();
        let boot_id = boot_id.to_string();
        let harness_invocation_id = harness_invocation_id.map(|id| id.to_string());
        let tx = if self.conn.is_autocommit() {
            Some(Transaction::new_unchecked(
                &self.conn,
                TransactionBehavior::Immediate,
            )?)
        } else {
            None
        };
        // #9237: a prior pending/claimed intent for an older invocation must not block journaling the current turn.
        self.conn.execute(
            "UPDATE daemon_restart_intents
             SET state='failed',outcome='newer_turn',updated_at=?1
             WHERE session_id=?2 AND state IN ('pending','claimed')
               AND EXISTS(
                 SELECT 1 FROM sessions s JOIN model_invocations m ON m.id=s.model_invocation_id
                 WHERE s.id=?2 AND m.id!=daemon_restart_intents.invocation_id
                   AND (s.status IN ('Starting','Running')
                     OR (s.status='WaitingApproval' AND s.pending_question_json IS NULL))
                   AND m.session_id=s.id AND m.admission_status='admitted'
                   AND ((?3 IS NULL AND m.status IN ('running','cancellation_requested'))
                     OR (?3=m.id AND m.status IN ('running','cancellation_requested','completed','failed','cancelled')))
                   AND NOT EXISTS(
                     SELECT 1 FROM daemon_restart_intents existing
                     WHERE existing.session_id=?2 AND existing.invocation_id=m.id
                   )
               )",
            params![at, session_id, harness_invocation_id],
        )?;
        let inserted = self.conn.execute(
            "INSERT OR IGNORE INTO daemon_restart_intents
             (id,session_id,invocation_id,custody_id,custody_generation,boot_id,state,created_at,updated_at)
             SELECT ?1,s.id,m.id,p.custody_id,p.custody_generation,?2,'pending',?3,?3
             FROM sessions s JOIN model_invocations m ON m.id=s.model_invocation_id
             LEFT JOIN session_execution_projections p ON p.session_id=s.id
             WHERE s.id=?4 AND (s.status IN ('Starting','Running')
               OR (s.status='WaitingApproval' AND s.pending_question_json IS NULL))
               AND m.session_id=s.id AND m.admission_status='admitted'
               AND ((?5 IS NULL AND m.status IN ('running','cancellation_requested'))
                 OR (?5=m.id AND m.status IN ('running','cancellation_requested','completed','failed','cancelled')))",
            params![id.to_string(), boot_id, at, session_id, harness_invocation_id],
        )?;
        if inserted == 1 {
            if let Some(tx) = tx {
                tx.commit()?;
            }
            return Ok(true);
        }
        let existing: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM daemon_restart_intents i JOIN sessions s ON s.id=i.session_id
             WHERE i.session_id=?1 AND i.invocation_id=s.model_invocation_id
               AND i.boot_id=?2 AND i.state='pending' AND (?3 IS NULL OR i.invocation_id=?3))",
            params![session_id, boot_id, harness_invocation_id],
            |r| r.get(0),
        )?;
        if let Some(tx) = tx {
            tx.commit()?;
        }
        Ok(existing)
    }

    /// Journal every turn a daemon left running when it exited without its
    /// graceful shutdown (a watchdog restart, #4716), so this boot interrupts
    /// and resumes it exactly like a turn a deploy restart signalled, instead
    /// of failing it `process-died`. Each candidate goes through
    /// [`Self::record_restart_intent`], so the predicate is the deploy's: a
    /// live Session whose admitted invocation is still running and has no
    /// question pending. `adopted` are the sessions this boot re-adopts as
    /// detached turns; they keep their live provider and need no resume.
    /// Returns the sessions journaled, in id order.
    pub fn record_restart_intents_for_unclean_exit(
        &self,
        boot_id: Uuid,
        adopted: &std::collections::HashSet<Uuid>,
    ) -> Result<Vec<Uuid>> {
        let mut stmt = self.conn.prepare(
            "SELECT s.id FROM sessions s JOIN model_invocations m ON m.id=s.model_invocation_id
             WHERE (s.status IN ('Starting','Running')
               OR (s.status='WaitingApproval' AND s.pending_question_json IS NULL))
               AND m.session_id=s.id AND m.admission_status='admitted'
               AND m.status IN ('running','cancellation_requested')
             ORDER BY s.id",
        )?;
        let live: Vec<String> = stmt
            .query_map([], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        drop(stmt);
        let mut journaled = Vec::new();
        for raw in live {
            let session = Uuid::parse_str(&raw).map_err(|e| DaemonError::Store(e.to_string()))?;
            if !adopted.contains(&session) && self.record_restart_intent(session, boot_id)? {
                journaled.push(session);
            }
        }
        Ok(journaled)
    }

    pub fn mark_restart_interrupt_sent(&self, session_id: Uuid, boot_id: Uuid) -> Result<()> {
        self.conn.execute(
            "UPDATE daemon_restart_intents SET outcome='shutdown_cancelled',updated_at=?3
             WHERE session_id=?1 AND boot_id=?2 AND state='pending'",
            params![session_id.to_string(), boot_id.to_string(), now()],
        )?;
        Ok(())
    }

    /// Before generic invocation reconciliation, mark only the exact
    /// gracefully interrupted invocation as Interrupted. The existing model
    /// reconciler then records `restart_reconciled_interrupted`.
    pub fn prepare_restart_intents_for_restore(&self) -> Result<usize> {
        let mut after = String::new();
        let mut count = 0;
        loop {
            let mut stmt = self.conn.prepare(
                "SELECT id,session_id,invocation_id FROM daemon_restart_intents
                 WHERE state IN ('pending','claimed') AND id>?1 ORDER BY id LIMIT 128",
            )?;
            let page: Vec<(String, String, String)> = stmt
                .query_map([&after], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<std::result::Result<_, _>>()?;
            drop(stmt);
            if page.is_empty() {
                break;
            }
            for (id, session, invocation) in &page {
                let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
                let at = now();
                // #9046: an acknowledged interrupt identifies the cut turn even when its first call already settled.
                let changed = tx.execute(
                    "UPDATE sessions SET status='Interrupted',
                     stop_reason=COALESCE(NULLIF(TRIM(stop_reason),''),'interrupted:daemon_restart'),
                     updated_at=?1
                     WHERE id=?2 AND model_invocation_id=?3
                       AND (status IN ('Starting','Running') OR (status='WaitingApproval' AND pending_question_json IS NULL))
                       AND EXISTS(SELECT 1 FROM model_invocations WHERE id=?3 AND session_id=?2
                         AND admission_status='admitted' AND (status IN ('running','cancellation_requested')
                           OR (status IN ('completed','failed','cancelled') AND EXISTS(
                             SELECT 1 FROM daemon_restart_intents WHERE id=?4
                               AND continuation_invocation_id IS NULL AND outcome='shutdown_cancelled'))))",
                    params![at, session, invocation, id],
                )?;
                if changed == 1 {
                    count += 1;
                }
                let finished: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sessions s JOIN model_invocations m ON m.id=?2
                     WHERE s.id=?1 AND s.model_invocation_id=?2
                       AND s.status IN ('Completed','Archived') AND m.status NOT IN ('running','cancellation_requested'))",
                    params![session, invocation], |r| r.get(0),
                )?;
                if finished {
                    tx.execute("UPDATE daemon_restart_intents SET state='failed',outcome='not_needed',updated_at=?2 WHERE id=?1 AND state IN ('pending','claimed')", params![id, at])?;
                } else if changed == 1 {
                    tx.execute("UPDATE daemon_restart_intents SET outcome='restart_reconciled_interrupted',updated_at=?2 WHERE id=?1", params![id, at])?;
                } else {
                    // #9153: the same two admission states, so a settled turn in a questionless wait is no longer left pending.
                    tx.execute(
                        "UPDATE daemon_restart_intents SET state='failed',outcome='dispatch_unknown',updated_at=?2
                         WHERE id=?1 AND state IN ('pending','claimed')
                           AND EXISTS(SELECT 1 FROM sessions s JOIN model_invocations m ON m.id=?3
                             WHERE s.id=?4 AND s.model_invocation_id=?3
                               AND (s.status IN ('Starting','Running')
                                 OR (s.status='WaitingApproval' AND s.pending_question_json IS NULL))
                               AND m.status NOT IN ('running','cancellation_requested'))",
                        params![id, at, invocation, session],
                    )?;
                }
                tx.commit()?;
            }
            if let Some(last) = page.last() {
                after.clone_from(&last.0);
            }
        }
        Ok(count)
    }

    pub(crate) fn restart_intent_owns_session(&self, session: Uuid) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM daemon_restart_intents i JOIN sessions s ON s.id=i.session_id
             WHERE i.session_id=?1 AND i.invocation_id=s.model_invocation_id
               AND i.state IN ('pending','claimed','delivered'))",
            [session.to_string()], |r| r.get(0),
        )?)
    }

    /// The journal will continue this interrupted turn, so a terminal watch on
    /// it stays armed (hub #2987). Narrower than [`Self::restart_intent_owns_session`]:
    /// a `pending` intent whose claim a hold refused (`operator_paused`,
    /// `pending_question`, `custody_changed`, `competing_owner`) keeps its state
    /// but nothing resumes the session until the hold lifts, so the watch must
    /// report why the turn stopped (#1504). The progress outcomes
    /// `shutdown_cancelled` and `restart_reconciled_interrupted` are not holds.
    /// A claim clears no outcome, so a `claimed` intent continues whatever a
    /// previous attempt left behind.
    pub(crate) fn restart_intent_will_continue_session(&self, session: Uuid) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM daemon_restart_intents i JOIN sessions s ON s.id=i.session_id
             WHERE i.session_id=?1 AND i.invocation_id=s.model_invocation_id
               AND (i.state IN ('claimed','delivered') OR (i.state='pending' AND s.pending_question_json IS NULL
                 AND NOT EXISTS(SELECT 1 FROM daemon_settings d WHERE d.key='manager_operator_pause:'||s.id AND d.value<>'false')
                 AND COALESCE(i.outcome,'') NOT IN
                 ('pending_question','operator_paused','custody_changed','competing_owner'))))",
            [session.to_string()], |r| r.get(0),
        )?)
    }

    pub fn restart_owned_session_ids(&self) -> Result<std::collections::HashSet<Uuid>> {
        let mut stmt = self.conn.prepare(
            "SELECT i.session_id FROM daemon_restart_intents i JOIN sessions s ON s.id=i.session_id
             WHERE i.invocation_id=s.model_invocation_id AND i.state IN ('pending','claimed','delivered')",
        )?;
        stmt.query_map([], |r| r.get::<_, String>(0))?
            .map(|id| Uuid::parse_str(&id?).map_err(|e| DaemonError::Store(e.to_string())))
            .collect()
    }

    pub fn next_restart_intent(&self, after: Option<Uuid>) -> Result<Option<RestartIntent>> {
        let row: Option<(String,String,String)> = self.conn.query_row(
            "SELECT i.id,i.session_id,i.invocation_id FROM daemon_restart_intents i
             WHERE i.state IN ('pending','claimed') AND i.id>?1
               AND NOT EXISTS(SELECT 1 FROM manager_review_assignments a
                 WHERE a.reviewer_session_id=i.session_id AND a.reviewer_invocation_id=i.invocation_id
                   AND a.state IN ('reserved','allocating','active'))
             ORDER BY i.id LIMIT 1",
            [after.map(|id| id.to_string()).unwrap_or_default()],
            |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
        ).optional()?;
        row.map(|(id, session_id, invocation_id)| {
            Ok(RestartIntent {
                id: Uuid::parse_str(&id).map_err(|e| DaemonError::Store(e.to_string()))?,
                session_id: Uuid::parse_str(&session_id)
                    .map_err(|e| DaemonError::Store(e.to_string()))?,
                invocation_id: Uuid::parse_str(&invocation_id)
                    .map_err(|e| DaemonError::Store(e.to_string()))?,
            })
        })
        .transpose()
    }

    /// The review recovery pass claims its own journal rows before the
    /// ordinary restart pass. The assignment remains bound to the old
    /// invocation until the admitted continuation is proven and rebound.
    pub fn next_review_restart_intent(&self, after: Option<Uuid>) -> Result<Option<RestartIntent>> {
        let row: Option<(String, String, String)> = self
            .conn
            .query_row(
                "SELECT i.id,i.session_id,i.invocation_id FROM daemon_restart_intents i
                 JOIN manager_review_assignments a
                   ON a.reviewer_session_id=i.session_id
                  AND a.reviewer_invocation_id=i.invocation_id AND a.state='active'
                 WHERE i.state IN ('pending','claimed') AND i.id>?1
                 ORDER BY i.id LIMIT 1",
                [after.map(|id| id.to_string()).unwrap_or_default()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        row.map(|(id, session_id, invocation_id)| {
            Ok(RestartIntent {
                id: Uuid::parse_str(&id).map_err(|e| DaemonError::Store(e.to_string()))?,
                session_id: Uuid::parse_str(&session_id)
                    .map_err(|e| DaemonError::Store(e.to_string()))?,
                invocation_id: Uuid::parse_str(&invocation_id)
                    .map_err(|e| DaemonError::Store(e.to_string()))?,
            })
        })
        .transpose()
    }

    pub fn claim_restart_intent(&self, intent: &RestartIntent, boot_id: Uuid) -> Result<bool> {
        self.claim_restart_intent_with_review(intent, boot_id, false)
    }

    pub fn restart_claim_failure_to_report(&self, intent_id: Uuid) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT outcome FROM daemon_restart_intents WHERE id=?1
             AND outcome IN ('dispatch_unknown','custody_changed')",
                [intent_id.to_string()],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn claim_review_restart_intent(
        &self,
        intent: &RestartIntent,
        boot_id: Uuid,
    ) -> Result<bool> {
        self.claim_restart_intent_with_review(intent, boot_id, true)
    }

    fn claim_restart_intent_with_review(
        &self,
        intent: &RestartIntent,
        boot_id: Uuid,
        review_owned: bool,
    ) -> Result<bool> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let at = now();
        let refusal = claim_refusal(&tx, intent, review_owned, false)?;
        if matches!(refusal, Some(ClaimRefusal::Halted)) {
            record_restart_refusal_with_stop(
                &tx,
                intent.id,
                "halted",
                Some(crate::terminal_cause::InterruptSource::ManagerHalt.cause()),
            )?;
            tx.execute(
                "UPDATE daemon_restart_intents SET state='failed',outcome='not_resumable',updated_at=?2
                 WHERE id=?1 AND state IN ('pending','claimed')",
                params![intent.id.to_string(), at],
            )?;
            tx.commit()?;
            return Ok(false);
        }
        if let Some(ClaimRefusal::Reason(reason)) = refusal {
            // Refusals must be visible even when the intent stays pending
            // (operator pause, question or changed custody). Never annotate a
            // newer turn, and emit once per changed outcome across boots.
            record_restart_refusal(&tx, intent.id, &reason)?;
            let state = if reason == "review_owned"
                || reason == "pending_archive"
                || reason == "newer_turn"
                || reason == "dispatch_unknown"
            {
                "failed"
            } else {
                "pending"
            };
            tx.execute(
                "UPDATE daemon_restart_intents SET state=?2,outcome=CASE WHEN ?3 IN ('operator_paused','pending_question') AND outcome IN ('shutdown_cancelled','restart_reconciled_interrupted') THEN outcome ELSE ?3 END,updated_at=?4 WHERE id=?1",
                params![intent.id.to_string(), state, reason, at],
            )?;
            tx.commit()?;
            return Ok(false);
        }
        let changed = tx.execute(
            "UPDATE daemon_restart_intents SET state='claimed',claim_boot_id=?2,claimed_at=?3,updated_at=?3
             WHERE id=?1 AND state IN ('pending','claimed') AND continuation_invocation_id IS NULL",
            params![intent.id.to_string(),boot_id.to_string(),at],
        )?;
        tx.commit()?;
        Ok(changed == 1)
    }

    pub fn bind_restart_continuation(
        &self,
        intent_id: Uuid,
        invocation_id: Uuid,
        boot_id: Uuid,
    ) -> Result<()> {
        let at = now();
        let changed = self.conn.execute(
            "UPDATE daemon_restart_intents SET state='delivered',continuation_invocation_id=?2,delivered_at=?4,updated_at=?4
             WHERE id=?1 AND state='claimed' AND claim_boot_id=?3 AND continuation_invocation_id IS NULL
               AND EXISTS(SELECT 1 FROM model_invocations m WHERE m.id=?2 AND m.session_id=daemon_restart_intents.session_id
                 AND m.parent_invocation_id=daemon_restart_intents.invocation_id AND m.admission_status='admitted'
                 AND m.dedup_key='daemon.restart:'||daemon_restart_intents.id)",
            params![intent_id.to_string(),invocation_id.to_string(),boot_id.to_string(),at],
        )?;
        if changed != 1 {
            return Err(DaemonError::Store(
                "restart continuation ownership changed".into(),
            ));
        }
        Ok(())
    }

    /// #7804: a claimed intent the operator pause refused before admission returns to `pending`, as a paused claim leaves it.
    pub fn hold_claimed_restart_intent_for_operator_pause(&self, intent_id: Uuid) -> Result<bool> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        record_restart_refusal(&tx, intent_id, "operator_paused")?;
        let changed = tx.execute(
            "UPDATE daemon_restart_intents SET state='pending',outcome=CASE WHEN outcome IN ('shutdown_cancelled','restart_reconciled_interrupted') THEN outcome ELSE 'operator_paused' END,updated_at=?2
             WHERE id=?1 AND state='claimed' AND continuation_invocation_id IS NULL",
            params![intent_id.to_string(), now()],
        )?;
        tx.commit()?;
        Ok(changed == 1)
    }

    // #9205: a retry of a claimed intent re-runs the claim's own predicate; the caller holds the session's spawn guard.
    pub fn reprove_claimed_restart_intent(
        &self,
        intent_id: Uuid,
        live_turn: bool,
    ) -> Result<RestartReproof> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let row: Option<(String, String)> = tx
            .query_row(
                "SELECT session_id,invocation_id FROM daemon_restart_intents
                 WHERE id=?1 AND state='claimed' AND continuation_invocation_id IS NULL",
                [intent_id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((session_id, invocation_id)) = row else {
            return Ok(RestartReproof::NotClaimed);
        };
        let intent = RestartIntent {
            id: intent_id,
            session_id: Uuid::parse_str(&session_id)
                .map_err(|e| DaemonError::Store(e.to_string()))?,
            invocation_id: Uuid::parse_str(&invocation_id)
                .map_err(|e| DaemonError::Store(e.to_string()))?,
        };
        let review_owned: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM manager_review_assignments a
               WHERE a.reviewer_session_id=?1 AND a.reviewer_invocation_id=?2 AND a.state='active')",
            params![session_id, invocation_id],
            |r| r.get(0),
        )?;
        let refusal = match claim_refusal(&tx, &intent, review_owned, true)? {
            Some(ClaimRefusal::Halted) => Some(ClaimRefusal::Halted),
            _ if live_turn => Some(ClaimRefusal::Reason("newer_turn".into())),
            other => other,
        };
        let Some(refusal) = refusal else {
            return Ok(RestartReproof::Proceed);
        };
        // #7804: the continue path's own pause check holds a paused claim and records why.
        if matches!(&refusal, ClaimRefusal::Reason(reason) if reason == "operator_paused") {
            return Ok(RestartReproof::Proceed);
        }
        let (state, outcome) = match refusal {
            ClaimRefusal::Halted => ("failed", "not_resumable".to_owned()),
            ClaimRefusal::Reason(reason) => (
                match reason.as_str() {
                    "pending_question" | "custody_changed" => "pending",
                    _ => "failed",
                },
                reason,
            ),
        };
        tx.execute(
            "UPDATE daemon_restart_intents SET state=?2,outcome=CASE WHEN ?3='pending_question' AND outcome IN ('shutdown_cancelled','restart_reconciled_interrupted') THEN outcome ELSE ?3 END,updated_at=?4
             WHERE id=?1 AND state='claimed' AND continuation_invocation_id IS NULL",
            params![intent_id.to_string(), state, outcome, now()],
        )?;
        tx.commit()?;
        Ok(RestartReproof::Retired(outcome))
    }

    // #9207: the seat is still the one this intent interrupted.
    pub fn restart_intent_seat_still_interrupted(&self, intent_id: Uuid) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM daemon_restart_intents i JOIN sessions s ON s.id=i.session_id
               WHERE i.id=?1 AND s.status='Interrupted' AND s.model_invocation_id IS i.invocation_id)",
            [intent_id.to_string()],
            |r| r.get(0),
        )?)
    }

    pub fn fail_restart_intent(&self, intent_id: Uuid, outcome: &str) -> Result<()> {
        if !matches!(outcome, "not_resumable" | "dispatch_failed") {
            return Err(DaemonError::Store("invalid restart intent outcome".into()));
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        record_restart_refusal(&tx, intent_id, outcome)?;
        tx.execute("UPDATE daemon_restart_intents SET state='failed',outcome=?2,updated_at=?3 WHERE id=?1 AND state IN ('claimed','delivered')", params![intent_id.to_string(),outcome,now()])?;
        tx.commit()?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestartReproof {
    Proceed,
    Retired(String),
    NotClaimed,
}

enum ClaimRefusal {
    Halted,
    Reason(String),
}

fn claim_refusal(
    conn: &Connection,
    intent: &RestartIntent,
    review_owned: bool,
    retry: bool,
) -> Result<Option<ClaimRefusal>> {
    let reason: Option<String> = conn.query_row(
        "SELECT CASE
           WHEN s.model_invocation_id IS NOT i.invocation_id THEN 'newer_turn'
           WHEN i.continuation_invocation_id IS NOT NULL THEN 'dispatch_unknown'
           WHEN s.pending_archive=1 THEN 'pending_archive'
           WHEN s.pending_question_json IS NOT NULL THEN 'pending_question'
           WHEN EXISTS(SELECT 1 FROM daemon_settings WHERE key='manager_operator_pause:'||s.id AND value<>'false') THEN 'operator_paused'
           WHEN ?4=1 AND NOT EXISTS(SELECT 1 FROM manager_review_assignments a
             WHERE a.reviewer_session_id=s.id AND a.reviewer_invocation_id=i.invocation_id
               AND a.state='active') THEN 'review_owned'
           WHEN ?4=0 AND EXISTS(SELECT 1 FROM manager_review_assignments a
             WHERE a.reviewer_session_id=s.id AND a.reviewer_invocation_id=i.invocation_id)
             THEN 'review_owned'
           WHEN ?5=0 AND (s.status!='Interrupted' OR (COALESCE(m.error_class,'')!='restart_reconciled_interrupted' AND COALESCE(i.outcome,'') NOT IN ('shutdown_cancelled','restart_reconciled_interrupted'))) THEN 'competing_owner'
           WHEN p.execution_state='ordinary_unsandboxed' AND p.freshness='verified' AND i.custody_id IS NULL THEN NULL
           WHEN p.execution_state='live_sandboxed' AND p.freshness='verified'
             AND p.custody_id=i.custody_id AND p.custody_generation=i.custody_generation
             AND r.state='live' AND r.validation_state='verified' AND r.owner_session_id=s.id
             AND r.generation=i.custody_generation THEN NULL
           ELSE 'custody_changed' END
         FROM daemon_restart_intents i JOIN sessions s ON s.id=i.session_id
         JOIN model_invocations m ON m.id=i.invocation_id
         LEFT JOIN session_execution_projections p ON p.session_id=s.id
         LEFT JOIN sandbox_custody_roots r ON r.custody_id=p.custody_id
         WHERE i.id=?1 AND i.session_id=?2 AND i.invocation_id=?3 AND i.state IN ('pending','claimed')",
        params![intent.id.to_string(),intent.session_id.to_string(),intent.invocation_id.to_string(),review_owned,retry],
        |r| r.get(0),
    ).optional()?.flatten();
    // #4768: an accepted AgentHalt commits its durable marker before the
    // interrupt reaches the provider. A restart in that window journals the
    // halted turn like any other; never continue it. A newer turn is not
    // this halt's business (its own claim fails `newer_turn`).
    if reason.as_deref() != Some("newer_turn")
        && halt_fences_invocation(conn, intent.session_id, intent.invocation_id)?
    {
        return Ok(Some(ClaimRefusal::Halted));
    }
    Ok(reason.map(ClaimRefusal::Reason))
}

/// The journal and the owner-visible terminal reason commit together. Retain
/// Interrupted for explicit holds; the ordinary terminal watch can report why
/// this turn did not resume. No prompt or error prose enters telemetry.
fn record_restart_refusal(conn: &Connection, intent: Uuid, reason: &str) -> Result<()> {
    record_restart_refusal_with_stop(conn, intent, reason, None)
}

/// #4768: an accepted external `AgentHalt` applies to this exact invocation.
/// The halt's durable marker (`session_halt_requested:<session>`, the time
/// [`Store::record_session_halt`] committed it) is at or after the invocation
/// was created, so the halt targeted this turn. A turn created after the
/// halt (a deliberate explicit continuation) is not fenced by it: the marker
/// is history, not a permanent pause. A marker or timestamp that cannot be
/// read fences the turn (fail closed: resuming a halted turn runs work the
/// manager stopped).
fn halt_fences_invocation(conn: &Connection, session: Uuid, invocation: Uuid) -> Result<bool> {
    let row: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT d.value,m.created_at FROM daemon_settings d
             LEFT JOIN model_invocations m ON m.id=?2 AND m.session_id=?1
             WHERE d.key='session_halt_requested:'||?1",
            params![session.to_string(), invocation.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((halted_at, created_at)) = row else {
        return Ok(false);
    };
    let parse = |value: &str| {
        chrono::DateTime::parse_from_rfc3339(value)
            .ok()
            .map(|at| at.with_timezone(&Utc))
    };
    Ok(
        match (parse(&halted_at), created_at.as_deref().and_then(parse)) {
            (Some(halted_at), Some(created_at)) => halted_at >= created_at,
            _ => true,
        },
    )
}

impl Store {
    /// #4768: see [`halt_fences_invocation`]. Startup adoption of a detached
    /// turn uses this to deliver the halt the previous daemon accepted.
    pub fn halt_fences_invocation(&self, session: Uuid, invocation: Uuid) -> Result<bool> {
        halt_fences_invocation(&self.conn, session, invocation)
    }
}

/// [`record_restart_refusal`] with the session's stop reason given
/// explicitly: a refused halted turn ends with the halt's own cause, the same
/// one the interrupt would have recorded had it settled before the restart.
fn record_restart_refusal_with_stop(
    conn: &Connection,
    intent: Uuid,
    reason: &str,
    stop_reason: Option<&str>,
) -> Result<()> {
    let session: Option<String> = conn
        .query_row(
            "SELECT session_id FROM daemon_restart_intents WHERE id=?1
           AND state IN ('pending','claimed','delivered') AND outcome IS NOT ?2
           AND NOT (outcome IN ('shutdown_cancelled','restart_reconciled_interrupted')
             AND EXISTS(SELECT 1 FROM friction_events f
               WHERE f.session_id=daemon_restart_intents.session_id
                 AND f.signature='terminal:daemon_restart_resume:'||?2
                 AND f.evidence_ref='restart_intent:'||daemon_restart_intents.id))",
            params![intent.to_string(), reason],
            |r| r.get(0),
        )
        .optional()?;
    let Some(session) = session else {
        return Ok(());
    };
    conn.execute(
        "UPDATE sessions SET stop_reason=?2,updated_at=?3 WHERE id=?1 AND status='Interrupted'
           AND EXISTS(SELECT 1 FROM daemon_restart_intents i WHERE i.id=?4
             AND (i.invocation_id=sessions.model_invocation_id
               OR i.continuation_invocation_id=sessions.model_invocation_id))",
        params![
            session,
            stop_reason
                .map(str::to_owned)
                .unwrap_or_else(|| format!("daemon_restart_resume:{reason}")),
            now(),
            intent.to_string()
        ],
    )?;
    let session = Uuid::parse_str(&session).map_err(|e| DaemonError::Store(e.to_string()))?;
    super::friction::record_friction_in(
        conn,
        &rsi_common::friction::NewFrictionEventV1::new(
            rsi_common::friction::FrictionKind::Terminal,
            &["daemon_restart_resume", reason],
        )
        .session(Some(session))
        .evidence("restart_intent", intent),
        Utc::now(),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::types::SessionStatus;

    fn session_with_invocation(store: &Store) -> (Uuid, Uuid) {
        let at = now();
        let mut session = crate::store::tests::make_test_session();
        session.id = Uuid::new_v4();
        session.project_id = None;
        session.status = SessionStatus::Running;
        store.insert_session(&session).expect("session");
        let invocation = Uuid::new_v4();
        store
            .conn
            .execute(
                "INSERT INTO model_invocations
             (id,purpose,invocation_kind,foreground,paid_risk,admission_status,status,
              trigger_source,session_id,created_at)
             VALUES(?1,'session.launch','session','foreground','paid','admitted','running',
                    'launch_session',?2,?3)",
                params![invocation.to_string(), session.id.to_string(), at],
            )
            .expect("invocation");
        store
            .set_session_model_invocation(session.id, Some(invocation))
            .expect("bind invocation");
        store
            .conn
            .execute(
                "INSERT INTO session_execution_projections
             (session_id,schema_version,projection_version,execution_state,freshness,
              canonical_repo_dir,effective_cwd,validated_at,updated_at)
             VALUES(?1,1,1,'ordinary_unsandboxed','verified',?2,?2,?3,?3)
             ON CONFLICT(session_id) DO UPDATE SET execution_state='ordinary_unsandboxed',
               freshness='verified',effective_cwd=excluded.effective_cwd,
               validated_at=excluded.validated_at,updated_at=excluded.updated_at",
                params![
                    session.id.to_string(),
                    session.working_dir.to_str().expect("UTF-8 fixture path"),
                    at
                ],
            )
            .expect("ordinary custody projection");
        (session.id, invocation)
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn v134_reopens_with_successor_review_catalog() {
        let directory = tempfile::tempdir().expect("database directory");
        let path = directory.path().join("restart.sqlite");
        let store = Store::open(&path).expect("migrate to current head");
        let version: i32 = store
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, super::super::LATEST_SCHEMA_VERSION);
        super::super::tests::rewind_post_v121_tail_to(&store.conn, 134);
        validate_v134_catalog(&store.conn).expect("authenticate V134 predecessor catalog");
        drop(store);
        let reopened = Store::open(&path).expect("reopen pinned successor catalog");
        super::super::manager_review_turn_purposes::validate_local_turn_catalog(&reopened.conn)
            .expect("authenticate the Local-widened review catalog at head");
    }

    /// #4716: after a watchdog restart every turn still running is journaled
    /// with the deploy's predicate, once; a turn this boot adopts as detached,
    /// one waiting on a question and one whose invocation finished are left to
    /// their own paths.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn an_unclean_exit_journals_each_running_turn_once_and_no_other() {
        let directory = tempfile::tempdir().expect("database directory");
        let store =
            Store::open_test_fixture(&directory.path().join("restart.sqlite")).expect("store");
        let (running, _) = session_with_invocation(&store);
        let (adopted, _) = session_with_invocation(&store);
        let (questioned, _) = session_with_invocation(&store);
        store
            .conn
            .execute(
                "UPDATE sessions SET status='WaitingApproval',pending_question_json='{}' WHERE id=?1",
                [questioned.to_string()],
            )
            .expect("a pending question");
        let (_finished, finished_invocation) = session_with_invocation(&store);
        store
            .conn
            .execute(
                "UPDATE model_invocations SET status='completed' WHERE id=?1",
                [finished_invocation.to_string()],
            )
            .expect("a finished invocation");
        let boot = Uuid::new_v4();
        let adopted_turns = std::collections::HashSet::from([adopted]);

        let journaled = store
            .record_restart_intents_for_unclean_exit(boot, &adopted_turns)
            .expect("journal");
        assert_eq!(journaled, vec![running]);
        assert!(store.restart_intent_will_continue_session(running).unwrap());
        store
            .record_restart_intents_for_unclean_exit(boot, &adopted_turns)
            .expect("journal again");
        let intents: Vec<(String, i64)> = store
            .conn
            .prepare("SELECT session_id,COUNT(*) FROM daemon_restart_intents GROUP BY session_id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(intents, vec![(running.to_string(), 1)]);
    }

    /// Journal, prepare and claim one session's turn the way a restart does.
    fn journal_prepare_and_claim(store: &Store, session: Uuid) -> (bool, String, Option<String>) {
        let boot = Uuid::new_v4();
        assert!(store.record_restart_intent(session, boot).unwrap());
        store.prepare_restart_intents_for_restore().unwrap();
        let intent = store.next_restart_intent(None).unwrap().expect("journaled");
        let claimed = store.claim_restart_intent(&intent, Uuid::new_v4()).unwrap();
        store
            .conn
            .query_row(
                "SELECT state,outcome FROM daemon_restart_intents WHERE id=?1",
                [intent.id.to_string()],
                |r| Ok((claimed, r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    }

    /// #4768: AgentHalt commits its durable marker before the interrupt
    /// reaches the provider. A restart in that window journals the still
    /// running turn; the claim must honour the halt: no continuation, and the
    /// session ends with the halt's own cause.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn an_acknowledged_halt_before_the_restart_fences_its_turn_4768() {
        let directory = tempfile::tempdir().expect("database directory");
        let store =
            Store::open_test_fixture(&directory.path().join("restart.sqlite")).expect("store");
        let (halted, _) = session_with_invocation(&store);
        store.record_session_halt(halted).expect("AgentHalt");

        let (claimed, state, outcome) = journal_prepare_and_claim(&store, halted);
        assert!(!claimed, "a halted turn is never continued");
        assert_eq!(
            (state.as_str(), outcome.as_deref()),
            ("failed", Some("not_resumable"))
        );
        let session = store.get_session(halted).unwrap().unwrap();
        assert_eq!(session.status, SessionStatus::Interrupted);
        assert_eq!(
            session.stop_reason.as_deref(),
            Some("interrupted:manager_halt")
        );
        assert!(
            store.restart_owned_session_ids().unwrap().is_empty(),
            "the failed intent releases the session for a later restart's journal"
        );
    }

    /// #4768: the halt marker is history, not a permanent pause. A turn the
    /// manager deliberately continued after the halt is resumed by a restart.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_turn_continued_after_an_old_halt_is_still_resumed_4768() {
        let directory = tempfile::tempdir().expect("database directory");
        let store =
            Store::open_test_fixture(&directory.path().join("restart.sqlite")).expect("store");
        let (session, halted_turn) = session_with_invocation(&store);
        store.record_session_halt(session).expect("AgentHalt");
        let halted_at: String = store
            .get_daemon_setting(&format!("session_halt_requested:{session}"))
            .unwrap()
            .expect("halt marker");
        store
            .conn
            .execute(
                "UPDATE model_invocations SET status='completed' WHERE id=?1",
                [halted_turn.to_string()],
            )
            .unwrap();
        // The explicit continuation: a new admitted turn, created after the halt.
        let continuation = Uuid::new_v4();
        let later = (chrono::DateTime::parse_from_rfc3339(&halted_at).unwrap()
            + chrono::Duration::seconds(1))
        .with_timezone(&Utc)
        .to_rfc3339_opts(SecondsFormat::Nanos, true);
        store
            .conn
            .execute(
                "INSERT INTO model_invocations
             (id,purpose,invocation_kind,foreground,paid_risk,admission_status,status,
              trigger_source,session_id,created_at)
             VALUES(?1,'session.continue.resume','session','foreground','paid','admitted','running',
                    'continue_session',?2,?3)",
                params![continuation.to_string(), session.to_string(), later],
            )
            .unwrap();
        store
            .set_session_model_invocation(session, Some(continuation))
            .unwrap();
        assert!(!store.halt_fences_invocation(session, continuation).unwrap());
        assert!(store.halt_fences_invocation(session, halted_turn).unwrap());

        let (claimed, state, _) = journal_prepare_and_claim(&store, session);
        assert!(claimed, "the deliberate continuation resumes");
        assert_eq!(state, "claimed");
    }

    /// #4769: the recovery obligation commits with the evidence, before the
    /// sidecar is unlinked, and survives a boot that fails before restore.
    /// The next restore consumes it once: the turn is journaled exactly once
    /// however many boots retry, and the obligation is gone afterwards.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn watchdog_recovery_survives_a_boot_that_fails_before_restore_4769() {
        use crate::store_support::restart_record::{
            RestartRecord, import_pending_restart_records, pending_restart_record_paths,
            sidecar_path, write_restart_record,
        };
        let directory = tempfile::tempdir().expect("data directory");
        let path = directory.path().join("seed.db");
        let store = Store::open_test_fixture(&path).expect("store");
        let (running, _) = session_with_invocation(&store);
        let record = RestartRecord {
            version: 1,
            id: Uuid::new_v4(),
            observed_at: Utc::now(),
            last_healthy_at: Utc::now() - chrono::Duration::seconds(30),
            failed_probes: vec!["store_probe_timeout".into()],
        };
        write_restart_record(&sidecar_path(directory.path(), record.id), &record).unwrap();
        drop(store);

        // Boot B imports the evidence (the sidecar is unlinked) and dies
        // before its restore journals anything.
        let boot_b = Store::open_test_fixture(&path).expect("boot B");
        import_pending_restart_records(directory.path(), |record| {
            boot_b
                .import_watchdog_restart_record(record)
                .map(drop)
                .map_err(std::io::Error::other)
        })
        .expect("import");
        assert!(
            pending_restart_record_paths(directory.path())
                .unwrap()
                .is_empty()
        );
        drop(boot_b);

        // Boot C finds no sidecar but still owes the recovery.
        let boot_c = Store::open_test_fixture(&path).expect("boot C");
        assert!(boot_c.watchdog_recovery_pending().unwrap());
        let adopted = std::collections::HashSet::new();
        let journaled = boot_c
            .consume_watchdog_recovery_at_restore(Uuid::new_v4(), &adopted)
            .unwrap();
        assert_eq!(journaled, Some(vec![running]));
        assert!(!boot_c.watchdog_recovery_pending().unwrap());
        assert_eq!(
            boot_c
                .consume_watchdog_recovery_at_restore(Uuid::new_v4(), &adopted)
                .unwrap(),
            None,
            "a consumed obligation journals nothing on the next boot"
        );
        let intents: i64 = boot_c
            .conn
            .query_row(
                "SELECT COUNT(*) FROM daemon_restart_intents WHERE session_id=?1",
                [running.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(intents, 1);
    }

    /// #4769: a partial import (the second sidecar fails) still leaves the
    /// obligation the first committed; the failed sidecar stays on disk.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_partial_watchdog_import_keeps_the_recovery_obligation_4769() {
        use crate::store_support::restart_record::{
            RestartRecord, import_pending_restart_records, pending_restart_record_paths,
            sidecar_path, write_restart_record,
        };
        let directory = tempfile::tempdir().expect("data directory");
        let store = Store::open_test_fixture(&directory.path().join("seed.db")).expect("store");
        let mut ids = [Uuid::new_v4(), Uuid::new_v4()];
        ids.sort();
        for id in ids {
            let record = RestartRecord {
                version: 1,
                id,
                observed_at: Utc::now(),
                last_healthy_at: Utc::now() - chrono::Duration::seconds(30),
                failed_probes: vec!["rpc_timeout".into()],
            };
            write_restart_record(&sidecar_path(directory.path(), id), &record).unwrap();
        }
        let mut calls = 0;
        let imported = import_pending_restart_records(directory.path(), |record| {
            calls += 1;
            if calls == 2 {
                return Err(std::io::Error::other("injected import failure"));
            }
            store
                .import_watchdog_restart_record(record)
                .map(drop)
                .map_err(std::io::Error::other)
        });
        assert!(imported.is_err());
        assert!(store.watchdog_recovery_pending().unwrap());
        assert_eq!(
            pending_restart_record_paths(directory.path()).unwrap(),
            vec![sidecar_path(directory.path(), ids[1])]
        );
    }

    /// #4769: evidence binds to the incarnation it stopped. A sidecar observed
    /// before the last incarnation restored (an earlier boot failed to import
    /// it) is kept as history but sets no obligation, so it cannot turn a
    /// later, unrelated crash into a watchdog resume.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn stale_watchdog_evidence_does_not_classify_a_later_exit_4769() {
        use crate::store_support::restart_record::RestartRecord;
        let directory = tempfile::tempdir().expect("data directory");
        let store = Store::open_test_fixture(&directory.path().join("seed.db")).expect("store");
        let record = |observed_at| RestartRecord {
            version: 1,
            id: Uuid::new_v4(),
            observed_at,
            last_healthy_at: observed_at - chrono::Duration::seconds(30),
            failed_probes: vec!["scheduler_tick_stale".into()],
        };
        let before_restore = record(Utc::now() - chrono::Duration::hours(1));
        // The incarnation that restored now, then crashed without a watchdog trip.
        assert_eq!(
            store
                .consume_watchdog_recovery_at_restore(
                    Uuid::new_v4(),
                    &std::collections::HashSet::new()
                )
                .unwrap(),
            None
        );
        assert!(
            !store
                .import_watchdog_restart_record(&before_restore)
                .unwrap()
        );
        assert!(!store.watchdog_recovery_pending().unwrap());
        assert_eq!(
            store.latest_daemon_restart_record().unwrap().map(|r| r.id),
            Some(before_restore.id),
            "stale evidence is still kept as history"
        );
        // Evidence the restored incarnation itself wrote applies.
        let after_restore = record(Utc::now() + chrono::Duration::seconds(1));
        assert!(
            store
                .import_watchdog_restart_record(&after_restore)
                .unwrap()
        );
        assert!(store.watchdog_recovery_pending().unwrap());
    }

    /// A watchdog sidecar in `dir` whose evidence import is made to fail
    /// (#4884): a temporary trigger refuses the insert of evidence under its
    /// ID, so `import_watchdog_restart_record` fails before it commits.
    /// (Evidence already committed under the ID would decide it instead,
    /// #903: such a failed import yields `applies == false`, intended per
    /// #5032 and asserted by the divergent-rewrite test in
    /// `daemon_restart_persistence.rs`.)
    fn sidecar_whose_evidence_insert_fails(
        store: &Store,
        dir: &std::path::Path,
        id: Uuid,
        observed_at: chrono::DateTime<Utc>,
    ) -> std::path::PathBuf {
        use crate::store_support::restart_record::{
            RestartRecord, sidecar_path, write_restart_record,
        };
        let record = RestartRecord {
            version: 1,
            id,
            observed_at,
            last_healthy_at: observed_at - chrono::Duration::seconds(30),
            failed_probes: vec!["store_probe_timeout".into()],
        };
        store
            .conn
            .execute_batch(&format!(
                "CREATE TEMP TRIGGER refuse_watchdog_evidence_{}
                 BEFORE INSERT ON main.daemon_restart_records
                 WHEN NEW.id = '{id}'
                 BEGIN SELECT RAISE(ABORT, 'injected evidence failure'); END",
                id.simple()
            ))
            .unwrap();
        let path = sidecar_path(dir, id);
        write_restart_record(&path, &record).unwrap();
        assert!(store.import_watchdog_restart_record(&record).is_err());
        path
    }

    /// #4884: an earlier sidecar whose import fails must not keep the current
    /// incarnation's sidecar from being imported. Before the fix the import
    /// stopped at the first error, restore advanced the incarnation marker
    /// with no obligation, and the current sidecar then read as stale.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn an_earlier_failed_sidecar_does_not_hide_the_current_watchdog_obligation_4884() {
        use crate::store_support::restart_record::{
            RestartRecord, pending_restart_record_paths, sidecar_path, write_restart_record,
        };
        let directory = tempfile::tempdir().expect("data directory");
        let store = Store::open_test_fixture(&directory.path().join("seed.db")).expect("store");
        let (running, _) = session_with_invocation(&store);
        // The stopped incarnation restored now; an older boot left a sidecar
        // that keeps failing to import, and the current trip left its own.
        store
            .consume_watchdog_recovery_at_restore(Uuid::new_v4(), &std::collections::HashSet::new())
            .unwrap();
        let mut ids = [Uuid::new_v4(), Uuid::new_v4()];
        ids.sort();
        let [older_id, current_id] = ids;
        let before_restore = Utc::now() - chrono::Duration::hours(1); // test-host-dependencies: allow restore stamps the live clock; a stale trip must precede it
        let older =
            sidecar_whose_evidence_insert_fails(&store, directory.path(), older_id, before_restore); // test-host-dependencies: allow the stale trip time above precedes the live restore stamp
        let current = RestartRecord {
            version: 1,
            id: current_id,
            observed_at: Utc::now() + chrono::Duration::seconds(1),
            last_healthy_at: Utc::now() - chrono::Duration::seconds(30),
            failed_probes: vec!["rpc_timeout".into()],
        };
        write_restart_record(&sidecar_path(directory.path(), current_id), &current).unwrap();

        let outcome = store.import_watchdog_restart_sidecars(directory.path());
        assert_eq!(outcome.imported, vec![current.clone()]);
        assert_eq!(outcome.applicable, vec![current_id]);
        assert_eq!(outcome.retained.len(), 1);
        assert_eq!(outcome.retained[0].id, older_id);
        assert!(!outcome.retained[0].applies, "the older sidecar is stale");
        assert!(store.watchdog_recovery_pending().unwrap());
        assert_eq!(
            pending_restart_record_paths(directory.path()).unwrap(),
            vec![older.clone()],
            "only the failing sidecar stays on disk"
        );

        let journaled = store
            .consume_watchdog_recovery_at_restore(Uuid::new_v4(), &std::collections::HashSet::new())
            .unwrap();
        assert_eq!(journaled, Some(vec![running]));
        // The retry after restore keeps the failing sidecar as stale history.
        let retry = store.import_watchdog_restart_sidecars(directory.path());
        assert!(retry.applicable.is_empty());
        assert!(!store.watchdog_recovery_pending().unwrap());
        assert!(older.exists());
    }

    /// #4884: when the current sidecar's own evidence cannot be committed, its
    /// recovery decision is still committed and the sidecar retained, so
    /// restore journals the cut turn once. The retry after restore treats the
    /// retained sidecar as history and journals nothing a second time.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_current_sidecar_whose_import_fails_keeps_its_recovery_obligation_4884() {
        let directory = tempfile::tempdir().expect("data directory");
        let store = Store::open_test_fixture(&directory.path().join("seed.db")).expect("store");
        let (running, _) = session_with_invocation(&store);
        store
            .consume_watchdog_recovery_at_restore(Uuid::new_v4(), &std::collections::HashSet::new())
            .unwrap();
        // The trip is observed after the stopped incarnation restored and
        // before the next one restores, as in production.
        let id = Uuid::new_v4();
        let path = sidecar_whose_evidence_insert_fails(&store, directory.path(), id, Utc::now());

        let outcome = store.import_watchdog_restart_sidecars(directory.path());
        assert!(outcome.imported.is_empty());
        assert_eq!(outcome.applicable, vec![id]);
        assert_eq!(outcome.retained.len(), 1);
        assert!(outcome.retained[0].applies);
        assert!(
            outcome.retained[0]
                .import_error
                .contains("injected evidence failure"),
            "{}",
            outcome.retained[0].import_error
        );
        assert!(path.exists(), "the sidecar is kept until it imports");
        assert!(store.watchdog_recovery_pending().unwrap());

        let adopted = std::collections::HashSet::new();
        assert_eq!(
            store
                .consume_watchdog_recovery_at_restore(Uuid::new_v4(), &adopted)
                .unwrap(),
            Some(vec![running])
        );
        let retry = store.import_watchdog_restart_sidecars(directory.path());
        assert_eq!(retry.retained.len(), 1);
        assert!(!retry.retained[0].applies);
        assert!(!store.watchdog_recovery_pending().unwrap());
        assert_eq!(
            store
                .consume_watchdog_recovery_at_restore(Uuid::new_v4(), &adopted)
                .unwrap(),
            None,
            "the turn is journaled once"
        );
        let intents: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM daemon_restart_intents WHERE session_id=?1",
                [running.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(intents, 1);
    }

    /// The test trigger that makes committing the watchdog recovery
    /// obligation fail (#4884, #5035).
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    fn refuse_watchdog_obligation(store: &Store) {
        use crate::daemon_restart_persistence::WATCHDOG_RECOVERY_PENDING_KEY;
        store
            .conn
            .execute_batch(&format!(
                "CREATE TEMP TRIGGER refuse_watchdog_obligation_4884
                 BEFORE INSERT ON main.daemon_settings
                 WHEN NEW.key = '{WATCHDOG_RECOVERY_PENDING_KEY}'
                 BEGIN SELECT RAISE(ABORT, 'injected obligation failure'); END"
            ))
            .unwrap();
    }

    /// #4884 / #5035: when neither the evidence nor the recovery decision can
    /// be committed, the import still returns (no sidecar problem stops
    /// startup): it reports the sidecar as `unrecorded` with the typed
    /// `watchdog_recovery_unrecorded` text and as degraded, and the sidecar
    /// stays on disk. Restore, told so, journals the stopped daemon's turn
    /// instead of leaving it to crash recovery, and advances the incarnation
    /// marker only with that journal, so the retry reads the sidecar as
    /// history and resumes nothing twice.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn an_unrecordable_watchdog_decision_is_reported_and_restore_still_journals_the_turn_5035() {
        use crate::daemon_restart_persistence::WATCHDOG_RECOVERY_UNRECORDED;
        let directory = tempfile::tempdir().expect("data directory");
        let store = Store::open_test_fixture(&directory.path().join("seed.db")).expect("store");
        let (running, _) = session_with_invocation(&store);
        let path = sidecar_whose_evidence_insert_fails(
            &store,
            directory.path(),
            Uuid::new_v4(),
            Utc::now(),
        );
        refuse_watchdog_obligation(&store);

        let outcome = store.import_watchdog_restart_sidecars(directory.path());
        let unrecorded = outcome.unrecorded.as_ref().expect("the undecided sidecar");
        assert_eq!(unrecorded.sidecars, vec![path.clone()]);
        assert!(unrecorded.detail.contains("injected obligation failure"));
        assert!(
            unrecorded
                .to_string()
                .starts_with(&format!("{WATCHDOG_RECOVERY_UNRECORDED}:"))
        );
        let degraded = outcome.degraded_detail().expect("a degraded start");
        assert!(degraded.contains(&path.display().to_string()), "{degraded}");
        assert!(path.exists());
        assert!(!store.watchdog_recovery_pending().unwrap());

        let adopted = std::collections::HashSet::new();
        assert_eq!(
            store
                .consume_watchdog_recovery_at_restore_with(Uuid::new_v4(), &adopted, true)
                .unwrap(),
            Some(vec![running]),
            "restore journals the turn from memory"
        );

        // Once the Store accepts the decision again, the next start keeps the
        // sidecar's decision as history: the forced restore covered it.
        store
            .conn
            .execute_batch("DROP TRIGGER temp.refuse_watchdog_obligation_4884")
            .unwrap();
        let outcome = store.import_watchdog_restart_sidecars(directory.path());
        assert!(outcome.unrecorded.is_none());
        assert_eq!(outcome.retained.len(), 1);
        assert!(!outcome.retained[0].applies);
        assert!(!store.watchdog_recovery_pending().unwrap());
        assert_eq!(
            store
                .consume_watchdog_recovery_at_restore(Uuid::new_v4(), &adopted)
                .unwrap(),
            None
        );
    }

    /// #5035: a data directory that cannot be listed may hide the stopped
    /// daemon's sidecar. The import returns (it never stops startup), reports
    /// the listing error as degraded and keeps a recovery decision, so restore
    /// resumes the turn instead of failing it. When the decision cannot be
    /// committed either, it is reported `unrecorded` for restore to force.
    /// A missing directory holds no sidecar and is not degraded.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn an_unlistable_sidecar_directory_keeps_the_watchdog_resume_5035() {
        let directory = tempfile::tempdir().expect("data directory");
        let store = Store::open_test_fixture(&directory.path().join("seed.db")).expect("store");
        let (running, _) = session_with_invocation(&store);
        let adopted = std::collections::HashSet::new();
        store
            .consume_watchdog_recovery_at_restore(Uuid::new_v4(), &adopted)
            .unwrap();
        // Listing a regular file fails (not a directory) for any user.
        let unlistable = directory.path().join("data-dir-is-a-file");
        std::fs::write(&unlistable, b"").unwrap();

        let missing = store.import_watchdog_restart_sidecars(&directory.path().join("missing"));
        assert!(missing.degraded_detail().is_none(), "{missing:?}");
        assert!(!store.watchdog_recovery_pending().unwrap());

        let outcome = store.import_watchdog_restart_sidecars(&unlistable);
        let error = outcome.listing_error.as_deref().expect("listing error");
        assert!(error.contains("cannot list"), "{error}");
        assert!(outcome.unrecorded.is_none());
        let degraded = outcome.degraded_detail().expect("a degraded start");
        assert!(
            degraded.contains(&unlistable.display().to_string()),
            "{degraded}"
        );
        assert!(store.watchdog_recovery_pending().unwrap());
        assert_eq!(
            store
                .consume_watchdog_recovery_at_restore(Uuid::new_v4(), &adopted)
                .unwrap(),
            Some(vec![running])
        );

        refuse_watchdog_obligation(&store);
        let outcome = store.import_watchdog_restart_sidecars(&unlistable);
        let unrecorded = outcome.unrecorded.as_ref().expect("undecided directory");
        assert_eq!(unrecorded.sidecars, vec![unlistable.clone()]);
        assert!(unrecorded.detail.contains("injected obligation failure"));
        assert!(!store.watchdog_recovery_pending().unwrap());
    }

    /// #5032: unknown-time evidence is decided once, across store reopens,
    /// retries before restore, unrelated later crashes and sidecar repair.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn retained_unknown_time_sidecar_does_not_recover_later_crashes_5032() {
        use crate::store_support::restart_record::{
            RestartRecord, sidecar_path, write_restart_record,
        };
        let adopted = std::collections::HashSet::new();
        // A directory at a valid sidecar path is portably unreadable as a
        // record, including when tests run as root (unlike chmod fixtures).
        for unreadable in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let db = directory.path().join("seed.db");
            let store = Store::open_test_fixture(&db).unwrap();
            let (first, _) = session_with_invocation(&store);
            let id = if unreadable {
                Uuid::nil()
            } else {
                Uuid::new_v4()
            };
            let path = sidecar_path(directory.path(), id);
            if unreadable {
                std::fs::create_dir(&path).unwrap();
                std::fs::write(path.join("evidence"), b"retained").unwrap();
            } else {
                std::fs::write(&path, b"corrupt evidence").unwrap();
            }
            assert_eq!(
                store
                    .import_watchdog_restart_sidecars(directory.path())
                    .applicable,
                vec![id]
            );
            drop(store); // A boot can stop after import but before restore.
            let store = Store::open_test_fixture(&db).unwrap();
            let retry = store.import_watchdog_restart_sidecars(directory.path());
            assert_eq!(retry.retained.len(), 1);
            assert!(store.watchdog_recovery_pending().unwrap());
            assert_eq!(
                store
                    .consume_watchdog_recovery_at_restore(Uuid::new_v4(), &adopted)
                    .unwrap(),
                Some(vec![first])
            );
            let (later, _) = session_with_invocation(&store);
            drop(store); // This incarnation crashes without a watchdog trip.
            let store = Store::open_test_fixture(&db).unwrap();
            let retry = store.import_watchdog_restart_sidecars(directory.path());
            assert_eq!(retry.retained.len(), 1);
            assert!(!retry.retained[0].applies);
            assert!(
                retry
                    .degraded_detail()
                    .unwrap()
                    .contains(&path.display().to_string())
            );
            assert!(!store.watchdog_recovery_pending().unwrap());
            assert_eq!(
                store
                    .consume_watchdog_recovery_at_restore(Uuid::new_v4(), &adopted)
                    .unwrap(),
                None
            );
            assert!(!store.restart_intent_owns_session(later).unwrap());
            let evidence = if unreadable {
                path.join("evidence")
            } else {
                path.clone()
            };
            assert_eq!(
                std::fs::read(evidence).unwrap(),
                if unreadable {
                    b"retained".as_slice()
                } else {
                    b"corrupt evidence".as_slice()
                }
            );
            // Repair is still imported as evidence, even if its decoded time
            // would classify it as a new trip without the durable ID fence.
            if unreadable {
                std::fs::remove_file(path.join("evidence")).unwrap();
                std::fs::remove_dir(&path).unwrap();
            } else {
                std::fs::remove_file(&path).unwrap();
            }
            let now = Utc::now() + chrono::Duration::seconds(1);
            let mut record = RestartRecord {
                version: 1,
                id,
                observed_at: now,
                last_healthy_at: now,
                failed_probes: vec!["rpc_timeout".into()],
            };
            write_restart_record(&path, &record).unwrap();
            let repaired = store.import_watchdog_restart_sidecars(directory.path());
            assert_eq!(repaired.imported, vec![record.clone()]);
            assert_eq!(repaired.history_only, vec![id]);
            assert!(!store.watchdog_recovery_pending().unwrap());
            // An actual new watchdog trip still recovers this incarnation.
            record.id = Uuid::new_v4();
            write_restart_record(&sidecar_path(directory.path(), record.id), &record).unwrap();
            assert_eq!(
                store
                    .import_watchdog_restart_sidecars(directory.path())
                    .applicable,
                vec![record.id]
            );
            assert!(
                store
                    .consume_watchdog_recovery_at_restore(Uuid::new_v4(), &adopted)
                    .unwrap()
                    .unwrap()
                    .contains(&later)
            );
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn failed_sidecar_decision_does_not_fence_out_its_retry_5032() {
        use crate::store_support::restart_record::sidecar_path;
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open_test_fixture(&directory.path().join("seed.db")).unwrap();
        let (running, _) = session_with_invocation(&store);
        let id = Uuid::new_v4();
        let path = sidecar_path(directory.path(), id);
        std::fs::write(&path, b"corrupt evidence").unwrap();
        refuse_watchdog_obligation(&store);
        assert!(
            store
                .import_watchdog_restart_sidecars(directory.path())
                .unrecorded
                .is_some()
        );
        store
            .conn
            .execute_batch("DROP TRIGGER temp.refuse_watchdog_obligation_4884")
            .unwrap();
        assert_eq!(
            store
                .import_watchdog_restart_sidecars(directory.path())
                .applicable,
            vec![id]
        );
        assert_eq!(
            store
                .consume_watchdog_recovery_at_restore(
                    Uuid::new_v4(),
                    &std::collections::HashSet::new()
                )
                .unwrap(),
            Some(vec![running])
        );
        assert_eq!(std::fs::read(path).unwrap(), b"corrupt evidence");
    }

    /// #5093: a validly named sidecar whose content is corrupt (unparseable
    /// JSON), invalid (a parsed record the validation refuses) or over the
    /// 64 KiB sidecar cap is watchdog evidence with an unknown time, never a
    /// file to skip. Even after the stopped incarnation restored, each keeps a
    /// recovery decision, is reported retained (a degraded start naming its
    /// path) and stays on disk, and restore resumes the stopped daemon's turn
    /// instead of failing it as crashed.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_corrupt_or_oversize_sidecar_keeps_the_watchdog_resume_5093() {
        use crate::store_support::restart_record::{RestartRecord, sidecar_path};
        let adopted = std::collections::HashSet::new();
        let now = Utc::now();
        let invalid_record = |id: Uuid| RestartRecord {
            version: 2,
            id,
            observed_at: now,
            last_healthy_at: now,
            failed_probes: vec!["rpc_timeout".into()],
        };
        let cases: [(&str, fn(Uuid, &RestartRecord) -> Vec<u8>); 3] = [
            ("corrupt", |_, _| b"{\"version\":1,".to_vec()),
            ("invalid", |_, record| serde_json::to_vec(record).unwrap()),
            ("oversize", |_, _| vec![b' '; 64 * 1024 + 1]),
        ];
        for (case, contents) in cases {
            let directory = tempfile::tempdir().expect("data directory");
            let store = Store::open_test_fixture(&directory.path().join("seed.db")).expect("store");
            let (running, _) = session_with_invocation(&store);
            store
                .consume_watchdog_recovery_at_restore(Uuid::new_v4(), &adopted)
                .unwrap();
            let id = Uuid::new_v4();
            let path = sidecar_path(directory.path(), id);
            std::fs::write(&path, contents(id, &invalid_record(id))).unwrap();

            let outcome = store.import_watchdog_restart_sidecars(directory.path());
            assert!(outcome.imported.is_empty(), "{case}: {outcome:?}");
            assert!(outcome.unrecorded.is_none(), "{case}: {outcome:?}");
            assert_eq!(outcome.retained.len(), 1, "{case}: {outcome:?}");
            assert_eq!(outcome.retained[0].path, path, "{case}");
            assert_eq!(outcome.retained[0].id, id, "{case}");
            assert!(
                outcome.retained[0].applies,
                "{case}: an unknown evidence time keeps the decision"
            );
            assert_eq!(outcome.applicable, vec![id], "{case}");
            let degraded = outcome.degraded_detail().expect("a degraded start");
            assert!(
                degraded.contains(&path.display().to_string()),
                "{case}: {degraded}"
            );
            assert!(path.exists(), "{case}: the sidecar stays on disk");
            assert!(store.watchdog_recovery_pending().unwrap(), "{case}");
            assert_eq!(
                store
                    .consume_watchdog_recovery_at_restore(Uuid::new_v4(), &adopted)
                    .unwrap(),
                Some(vec![running]),
                "{case}: restore resumes the turn"
            );
            assert!(path.exists(), "{case}: still retained after restore");
        }
    }

    /// Hub #2987 / #1504: a terminal watch stays armed only for an intent the
    /// journal will continue; a hold-refused intent (`pending` with a hold outcome)
    /// still owns the turn but nothing resumes it until the hold lifts.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_hold_refused_intent_does_not_keep_the_terminal_watch_armed() {
        let directory = tempfile::tempdir().expect("database directory");
        let store =
            Store::open_test_fixture(&directory.path().join("restart.sqlite")).expect("store");
        let (session, _) = session_with_invocation(&store);
        assert!(!store.restart_intent_will_continue_session(session).unwrap());
        assert!(
            store
                .record_restart_intent(session, Uuid::new_v4())
                .expect("record")
        );
        let set = |state: &str, outcome: Option<&str>| {
            store
                .conn
                .execute(
                    "UPDATE daemon_restart_intents SET state=?2,outcome=?3,
                     continuation_invocation_id=CASE WHEN ?2='delivered' THEN invocation_id END
                     WHERE session_id=?1",
                    params![session.to_string(), state, outcome],
                )
                .expect("set intent");
        };
        for (state, outcome, owns, continues) in [
            ("pending", None, true, true),
            ("pending", Some("shutdown_cancelled"), true, true),
            (
                "pending",
                Some("restart_reconciled_interrupted"),
                true,
                true,
            ),
            ("pending", Some("operator_paused"), true, false),
            ("pending", Some("pending_question"), true, false),
            ("claimed", Some("operator_paused"), true, true),
            ("delivered", None, true, true),
            ("failed", Some("not_resumable"), false, false),
        ] {
            set(state, outcome);
            assert_eq!(
                store.restart_intent_owns_session(session).unwrap(),
                owns,
                "owns {state} {outcome:?}"
            );
            assert_eq!(
                store.restart_intent_will_continue_session(session).unwrap(),
                continues,
                "continues {state} {outcome:?}"
            );
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_settled_first_call_needs_the_exact_harness_turn_and_restart_acknowledgment() {
        let directory = tempfile::tempdir().expect("database directory");
        let store = Store::open_test_fixture(&directory.path().join("restart.sqlite")).unwrap();
        let boot = Uuid::new_v4();
        let next_boot = Uuid::new_v4();
        for acknowledged in [false, true] {
            let (session, invocation) = session_with_invocation(&store);
            store
                .conn
                .execute(
                    "UPDATE model_invocations SET status='completed',completed_at=?2 WHERE id=?1",
                    params![invocation.to_string(), now()],
                )
                .unwrap();
            assert!(!store.record_restart_intent(session, boot).unwrap());
            assert!(
                !store
                    .record_multicall_restart_intent(session, boot, Uuid::new_v4())
                    .unwrap()
            );
            assert!(
                store
                    .record_multicall_restart_intent(session, boot, invocation)
                    .unwrap()
            );
            if acknowledged {
                store.mark_restart_interrupt_sent(session, boot).unwrap();
                assert_eq!(store.prepare_restart_intents_for_restore().unwrap(), 1);
                let intent = store.next_restart_intent(None).unwrap().unwrap();
                assert_eq!(intent.invocation_id, invocation);
                assert!(store.claim_restart_intent(&intent, next_boot).unwrap());
                assert_eq!(
                    store.get_session(session).unwrap().unwrap().status,
                    SessionStatus::Interrupted
                );
                let status: String = store
                    .conn
                    .query_row(
                        "SELECT status FROM model_invocations WHERE id=?1",
                        [invocation.to_string()],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(status, "completed");
            } else {
                assert_eq!(store.prepare_restart_intents_for_restore().unwrap(), 0);
                assert_eq!(
                    store.get_session(session).unwrap().unwrap().status,
                    SessionStatus::Running
                );
                let outcome: String = store
                    .conn
                    .query_row(
                        "SELECT outcome FROM daemon_restart_intents WHERE session_id=?1",
                        [session.to_string()],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(outcome, "dispatch_unknown");
            }
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn held_completed_restart_can_be_claimed_after_question_clears_9228() {
        let store = Store::open_in_memory().unwrap();
        let (session, invocation) = session_with_invocation(&store);
        let boot = Uuid::new_v4();
        store
            .conn
            .execute(
                "UPDATE model_invocations SET status='completed',completed_at=?2 WHERE id=?1",
                params![invocation.to_string(), now()],
            )
            .unwrap();
        assert!(
            store
                .record_multicall_restart_intent(session, boot, invocation)
                .unwrap()
        );
        store.mark_restart_interrupt_sent(session, boot).unwrap();
        store.prepare_restart_intents_for_restore().unwrap();
        let intent = store.next_restart_intent(None).unwrap().unwrap();
        store
            .conn
            .execute(
                "UPDATE sessions SET pending_question_json='{}' WHERE id=?1",
                [session.to_string()],
            )
            .unwrap();
        assert!(!store.claim_restart_intent(&intent, Uuid::new_v4()).unwrap());
        store
            .conn
            .execute(
                "UPDATE sessions SET pending_question_json=NULL WHERE id=?1",
                [session.to_string()],
            )
            .unwrap();
        assert!(store.claim_restart_intent(&intent, Uuid::new_v4()).unwrap());
        assert!(
            store
                .hold_claimed_restart_intent_for_operator_pause(intent.id)
                .unwrap()
        );
        assert!(store.claim_restart_intent(&intent, Uuid::new_v4()).unwrap());
    }

    /// #9153: a settled turn in a questionless wait must not stay pending at restore.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_settled_turn_in_a_questionless_wait_does_not_stay_pending_9153() {
        let directory = tempfile::tempdir().expect("database directory");
        let store = Store::open_test_fixture(&directory.path().join("restart.sqlite")).unwrap();
        let boot = Uuid::new_v4();
        let (session, invocation) = session_with_invocation(&store);
        store
            .conn
            .execute(
                "UPDATE sessions SET status='WaitingApproval',pending_question_json=NULL WHERE id=?1",
                [session.to_string()],
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE model_invocations SET status='completed',completed_at=?2 WHERE id=?1",
                params![invocation.to_string(), now()],
            )
            .unwrap();
        assert!(
            store
                .record_multicall_restart_intent(session, boot, invocation)
                .unwrap()
        );
        assert_eq!(store.prepare_restart_intents_for_restore().unwrap(), 0);
        let row: (String, Option<String>) = store
            .conn
            .query_row(
                "SELECT state,outcome FROM daemon_restart_intents WHERE session_id=?1",
                [session.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            row,
            ("failed".to_string(), Some("dispatch_unknown".to_string()))
        );
        assert!(
            store.restart_owned_session_ids().unwrap().is_empty(),
            "the settled intent releases the session for crash reconciliation"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn exact_restart_owner_excludes_finished_and_crash_only_turns() {
        let directory = tempfile::tempdir().expect("database directory");
        let store =
            Store::open_test_fixture(&directory.path().join("restart.sqlite")).expect("store");
        let boot = Uuid::new_v4();
        let next_boot = Uuid::new_v4();
        let (session, invocation) = session_with_invocation(&store);
        assert!(store.record_restart_intent(session, boot).expect("record"));
        assert!(
            store
                .record_restart_intent(session, boot)
                .expect("idempotent record")
        );
        store
            .mark_restart_interrupt_sent(session, boot)
            .expect("interrupted");
        assert_eq!(
            store
                .prepare_restart_intents_for_restore()
                .expect("prepare"),
            1
        );
        let interrupted = store.get_session(session).unwrap().unwrap();
        assert_eq!(interrupted.status, SessionStatus::Interrupted);
        assert_eq!(
            interrupted.stop_reason.as_deref(),
            Some("interrupted:daemon_restart"),
            "#588: the restart reconciliation records why the turn was interrupted"
        );
        store.conn.execute(
            "UPDATE model_invocations SET status='failed',error_class='restart_reconciled_interrupted' WHERE id=?1",
            [invocation.to_string()],
        ).expect("reconcile exact invocation");
        let intent = store.next_restart_intent(None).unwrap().expect("intent");
        assert_eq!(
            (intent.session_id, intent.invocation_id),
            (session, invocation)
        );
        assert!(
            store
                .claim_restart_intent(&intent, next_boot)
                .expect("claim")
        );
        let continuation = Uuid::new_v4();
        store
            .conn
            .execute(
                "INSERT INTO model_invocations
             (id,purpose,invocation_kind,foreground,paid_risk,admission_status,status,
              trigger_source,session_id,parent_invocation_id,dedup_key,created_at)
             VALUES(?1,'session.continue.resume','session','foreground','paid','admitted','running',
                    'daemon_restart',?2,?3,?4,?5)",
                params![
                    continuation.to_string(),
                    session.to_string(),
                    invocation.to_string(),
                    format!("daemon.restart:{}", intent.id),
                    now()
                ],
            )
            .expect("continuation admission");
        store
            .bind_restart_continuation(intent.id, continuation, next_boot)
            .expect("bind exact continuation");
        assert!(store.next_restart_intent(None).unwrap().is_none());
        assert!(
            !store
                .claim_restart_intent(&intent, Uuid::new_v4())
                .expect("no duplicate")
        );

        let (finished, finished_invocation) = session_with_invocation(&store);
        store
            .record_restart_intent(finished, boot)
            .expect("finished intent");
        store
            .conn
            .execute(
                "UPDATE sessions SET status='Completed' WHERE id=?1",
                [finished.to_string()],
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE model_invocations SET status='completed' WHERE id=?1",
                [finished_invocation.to_string()],
            )
            .unwrap();
        assert_eq!(store.prepare_restart_intents_for_restore().unwrap(), 0);
        let outcome: String = store
            .conn
            .query_row(
                "SELECT outcome FROM daemon_restart_intents WHERE session_id=?1",
                [finished.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(outcome, "not_needed");

        let (crash_only, _) = session_with_invocation(&store);
        assert_eq!(store.prepare_restart_intents_for_restore().unwrap(), 0);
        assert_eq!(
            store.get_session(crash_only).unwrap().unwrap().status,
            SessionStatus::Running
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn journaling_a_newer_invocation_retires_a_mismatched_owner_atomically_9237() {
        for claim_first in [false, true] {
            let directory = tempfile::tempdir().expect("database directory");
            let store =
                Store::open_test_fixture(&directory.path().join("restart.sqlite")).expect("store");
            let boot_1 = Uuid::new_v4();
            let boot_2 = Uuid::new_v4();
            let (session, inv_a) = session_with_invocation(&store);
            assert!(store.record_restart_intent(session, boot_1).unwrap());
            store.prepare_restart_intents_for_restore().unwrap();
            let intent_a = store.next_restart_intent(None).unwrap().expect("intent A");
            if claim_first {
                assert!(store.claim_restart_intent(&intent_a, boot_1).unwrap());
            }
            let expected_old_state = if claim_first { "claimed" } else { "pending" };

            assert!(!store.record_restart_intent(session, boot_2).unwrap());
            let old_state: String = store
                .conn
                .query_row(
                    "SELECT state FROM daemon_restart_intents WHERE id=?1",
                    [intent_a.id.to_string()],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(old_state, expected_old_state);

            let inv_settled = Uuid::new_v4();
            store
                .conn
                .execute(
                    "INSERT INTO model_invocations
                     (id,purpose,invocation_kind,foreground,paid_risk,admission_status,status,
                      trigger_source,session_id,created_at)
                     VALUES(?1,'session.continue.resume','session','foreground','paid','admitted',
                            'completed','continue_session',?2,?3)",
                    params![inv_settled.to_string(), session.to_string(), now()],
                )
                .unwrap();
            store
                .set_session_model_invocation(session, Some(inv_settled))
                .unwrap();
            store
                .conn
                .execute(
                    "UPDATE sessions SET status='Completed' WHERE id=?1",
                    [session.to_string()],
                )
                .unwrap();
            assert!(!store.record_restart_intent(session, boot_2).unwrap());
            let old_state: String = store
                .conn
                .query_row(
                    "SELECT state FROM daemon_restart_intents WHERE id=?1",
                    [intent_a.id.to_string()],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(old_state, expected_old_state);

            let inv_b = Uuid::new_v4();
            store
                .conn
                .execute(
                    "INSERT INTO model_invocations
                     (id,purpose,invocation_kind,foreground,paid_risk,admission_status,status,
                      trigger_source,session_id,created_at)
                     VALUES(?1,'session.continue.resume','session','foreground','paid','admitted',
                            'running','continue_session',?2,?3)",
                    params![inv_b.to_string(), session.to_string(), now()],
                )
                .unwrap();
            store
                .set_session_model_invocation(session, Some(inv_b))
                .unwrap();
            store
                .conn
                .execute(
                    "UPDATE sessions SET status='Running' WHERE id=?1",
                    [session.to_string()],
                )
                .unwrap();

            if claim_first {
                let journaled = store
                    .consume_watchdog_recovery_at_restore_with(
                        boot_2,
                        &std::collections::HashSet::new(),
                        true,
                    )
                    .unwrap();
                assert_eq!(journaled, Some(vec![session]));
                assert!(store.record_restart_intent(session, boot_2).unwrap());
            } else {
                assert!(store.record_restart_intent(session, boot_2).unwrap());
                assert!(store.record_restart_intent(session, boot_2).unwrap());
            }

            let row_a: (String, Option<String>) = store
                .conn
                .query_row(
                    "SELECT state,outcome FROM daemon_restart_intents
                     WHERE session_id=?1 AND invocation_id=?2",
                    params![session.to_string(), inv_a.to_string()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(
                row_a,
                ("failed".to_string(), Some("newer_turn".to_string()))
            );

            let row_b: (String, Option<String>) = store
                .conn
                .query_row(
                    "SELECT state,outcome FROM daemon_restart_intents
                     WHERE session_id=?1 AND invocation_id=?2",
                    params![session.to_string(), inv_b.to_string()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(row_b, ("pending".to_string(), None));
            assert!(
                store
                    .restart_owned_session_ids()
                    .unwrap()
                    .contains(&session)
            );
        }
    }
}
