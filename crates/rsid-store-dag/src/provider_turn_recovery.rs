//! Atomic transfer of ended failed adoptions into ordinary restart recovery.
//! The caller supplies observed custody; this store domain never launches a provider.

use super::Store;
use crate::error::{DaemonError, Result};
use chrono::{SecondsFormat, Utc};
use rsi_common::types::ConversationEvent;
use rsid_store::store::provider_turn_custody::{ProviderTurnCustody, spool_cleanup_lock};
use rusqlite::{Transaction, TransactionBehavior, params};
use uuid::Uuid;

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true)
}

#[rsid_store_ext::store_ext(ProviderTurnRecoveryStore)]
impl Store {
    /// A failed decoder restore is retried only while its provider may live.
    /// On a later boot, hold the free shim lock through the custody CAS and
    /// restart journal commit. Keep the spool as evidence of the failed replay.
    pub fn transfer_ended_failed_adoption_to_restart(
        &self,
        row: &ProviderTurnCustody,
        current_boot_id: Uuid,
    ) -> Result<bool> {
        if row.boot_id == current_boot_id || current_boot_id.is_nil() {
            return Ok(false);
        }
        let eligible: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1 AND model_invocation_id=?2
             AND stop_reason='detached_turn:adoption_restore_failed'
             AND (status IN ('Starting','Running') OR (status='WaitingApproval' AND pending_question_json IS NULL)))",
            params![row.session_id.to_string(), row.invocation_id.to_string()], |r| r.get(0),
        )?;
        if !eligible || !row.spool_dir.join("exit.json").is_file() {
            return Ok(false);
        }
        let Some(_lock) = spool_cleanup_lock(&row.spool_dir)? else {
            return Ok(false);
        };
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE provider_turn_custody SET state='abandoned',updated_at=?4
             WHERE invocation_id=?1 AND session_id=?2 AND boot_id=?3 AND state IN ('live','adopted')
               AND EXISTS(SELECT 1 FROM sessions WHERE id=?2 AND model_invocation_id=?1
                 AND stop_reason='detached_turn:adoption_restore_failed'
                 AND (status IN ('Starting','Running') OR (status='WaitingApproval' AND pending_question_json IS NULL)))",
            params![row.invocation_id.to_string(), row.session_id.to_string(), row.boot_id.to_string(), now()],
        )?;
        if changed != 1 {
            return Ok(false);
        }
        // These helpers use this connection, so all writes join this transaction.
        if !self.record_restart_intent(row.session_id, current_boot_id)? {
            return Err(DaemonError::Store(
                "failed adoption restart transfer lost its invocation".into(),
            ));
        }
        self.retain_failed_adoption_evidence(row.invocation_id)?;
        let event = ConversationEvent {
            id: 0,
            session_id: row.session_id,
            sequence: i32::try_from(self.conversation_max_sequence(row.session_id)? + 1)
                .map_err(|e| DaemonError::Store(e.to_string()))?,
            event_type: rsi_common::types::EventType::System,
            role: None,
            content: "Detached turn ended but its decoder could not be restored; transferred to restart recovery. Turn spool retained for inspection.".into(),
            tool_name: None,
            tool_input: None,
            tool_use_id: None,
            offload_id: None,
            created_at: Utc::now(),
            metadata: Some(Box::new(serde_json::json!({
                "outcome": "detached_turn_adoption_restart_transferred",
                "model_invocation_id": row.invocation_id,
                "spool_dir": row.spool_dir,
                "evidence_retained": true,
            }))),
        };
        Self::insert_event_in_transaction(&tx, &event, None)?;
        tx.execute(
            "UPDATE sessions SET stop_reason=NULL,updated_at=?3 WHERE id=?1 AND model_invocation_id=?2
             AND stop_reason='detached_turn:adoption_restore_failed'",
            params![row.session_id.to_string(), row.invocation_id.to_string(), now()],
        )?;
        tx.commit()?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests;
