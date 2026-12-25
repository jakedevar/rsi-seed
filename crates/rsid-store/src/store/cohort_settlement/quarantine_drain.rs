//! Store reads and audited reopens for the periodic quarantine drain (#4438).
//!
//! The drain reuses the completion-retry ledger and its v172/v173 triggers:
//! every reopen appends one immutable `source_worktree_settlement_completion_retries`
//! row naming the superseded fence, and the item then runs the ordinary
//! settlement saga with all of its fences. Nothing here touches the filesystem.
//! A fence is due only once it is older than the caller's backoff cutoff, so a
//! root that keeps failing its proof adds at most one retry row per backoff.
use super::*;

// Byte-exact copies of the released fences (`completion_retry::RETRY_FENCE_SQL`,
// `untouched_intent::RETAINED_INTENT_FENCE_SQL`) as literals, so every SQL sink
// below stays statically resolvable; a test compares them with the originals.
macro_rules! retry_fence {
    () => {
        "i.phase='recovery_required' AND (
 (i.refusal_code='recovery_proof_failed' AND
  i.after_observation='quarantined worktree failed its removal-authority proof' AND
  (i.before_observation IS NOT NULL OR EXISTS (SELECT 1 FROM source_worktree_settlement_reproof_runs a WHERE a.run_id=i.run_id)))
 OR (i.before_observation IS NOT NULL AND i.refusal_code IN ('ref_delete_failed','worktree_residue'))
 OR (i.refusal_code='recovery_proof_failed' AND
     i.after_observation='settlement attempt failed: sandbox_custody:root_busy'))"
    };
}
macro_rules! retained_intent_fence {
    () => {
        "i.phase='recovery_required'
 AND i.refusal_code='recovery_proof_failed' AND i.before_observation IS NULL
 AND i.reserved_effects=0 AND i.active_effects=0
 AND i.after_observation='retained intent followed an earlier terminal stop and cannot prove no prior effect'"
    };
}
/// The first-proof fence a run has not yet spent its one v171 reproof on.
macro_rules! first_proof_fence {
    () => {
        "i.phase='recovery_required' AND i.refusal_code='recovery_proof_failed'
  AND i.before_observation IS NULL
  AND i.after_observation='quarantined worktree failed its removal-authority proof'
  AND NOT EXISTS (SELECT 1 FROM source_worktree_settlement_reproof_runs a WHERE a.run_id=i.run_id)"
    };
}

const LIST_DUE_RUNS_SQL: &str = concat!(
    "SELECT DISTINCT i.run_id FROM source_worktree_settlement_items i
 WHERE i.run_id>?1 AND i.updated_at<=?2 AND ((",
    retry_fence!(),
    ") OR (",
    retained_intent_fence!(),
    ") OR (",
    first_proof_fence!(),
    ")) ORDER BY i.run_id LIMIT ?3"
);

const REOPEN_COMPLETION_DUE_SQL: &str = concat!(
    "INSERT INTO source_worktree_settlement_completion_retries
 (run_id,session_id,fenced_at,reopened_at,refusal_code,observation)
 SELECT run_id,session_id,updated_at,?2,refusal_code,after_observation
 FROM source_worktree_settlement_items i WHERE run_id=?1 AND updated_at<=?3 AND (",
    retry_fence!(),
    ") ORDER BY sequence LIMIT 256"
);

const REOPEN_QUARANTINED_INTENT_SQL: &str = concat!(
    "INSERT INTO source_worktree_settlement_completion_retries
 (run_id,session_id,fenced_at,reopened_at,refusal_code,observation)
 SELECT run_id,session_id,updated_at,?3,refusal_code,after_observation
 FROM source_worktree_settlement_items i WHERE run_id=?1 AND session_id=?2
 AND (?4 IS NULL OR i.updated_at<=?4) AND (",
    retained_intent_fence!(),
    ")"
);

// The retained intents of one run a drain pass may reopen (#4481): the same
// fence and the same cutoff as the reopen above.
const LIST_DUE_INTENTS_SQL: &str = concat!(
    "SELECT i.session_id FROM source_worktree_settlement_items i
 WHERE i.run_id=?1 AND i.updated_at<=?2 AND (",
    retained_intent_fence!(),
    ") ORDER BY i.sequence"
);

fn cutoff_text(fenced_before: chrono::DateTime<Utc>) -> String {
    fenced_before.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

impl Store {
    /// Runs after `after_run_id` (exclusive, ascending) holding at least one
    /// drain-revivable fence last written at or before `fenced_before`. The
    /// caller wraps its cursor to `None` when this returns fewer than `limit`.
    pub fn list_source_worktree_quarantine_drain_run_ids(
        &self,
        after_run_id: Option<Uuid>,
        fenced_before: chrono::DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<Uuid>> {
        let mut statement = self.conn.prepare(LIST_DUE_RUNS_SQL)?;
        let rows = statement.query_map(
            params![
                after_run_id.map(|id| id.to_string()).unwrap_or_default(),
                cutoff_text(fenced_before),
                limit.min(SOURCE_WORKTREE_SETTLEMENT_MAX_ROOTS) as i64
            ],
            |row| row.get::<_, String>(0),
        )?;
        rows.map(|row| {
            let value = row?;
            Uuid::parse_str(&value).map_err(|error| {
                DaemonError::Store(format!("drain run id {value:?} is not a UUID: {error}"))
            })
        })
        .collect()
    }

    /// The periodic form of [`Store::reopen_source_worktree_completion_fences`]:
    /// reopen only fences last written at or before `fenced_before`.
    pub fn reopen_source_worktree_completion_fences_due(
        &mut self,
        run_id: Uuid,
        fenced_before: chrono::DateTime<Utc>,
    ) -> Result<bool> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            REOPEN_COMPLETION_DUE_SQL,
            params![run_id.to_string(), timestamp(), cutoff_text(fenced_before)],
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Reopen one retained-intent fence whose root the caller found already
    /// moved into its exact quarantine (original path absent). Unlike
    /// [`Store::reopen_source_worktree_untouched_intent_fence`] this does not
    /// claim the item is untouched: the reopened intent runs the full
    /// quarantine-removal proof (moved-worktree identity, clean state including
    /// ignored files, unchanged ref and HEAD, ancestry, tree inventory and a
    /// fresh holder proof) before any effect, and fails closed otherwise.
    ///
    /// `fenced_before` is the drain's backoff cutoff (#4481), checked in the
    /// same statement, so a fence younger than its own backoff stays exactly as
    /// it was. Startup passes `None`: each restart retries once at once.
    pub fn reopen_source_worktree_quarantined_intent_fence(
        &mut self,
        run_id: Uuid,
        session_id: Uuid,
        fenced_before: Option<chrono::DateTime<Utc>>,
    ) -> Result<bool> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            REOPEN_QUARANTINED_INTENT_SQL,
            params![
                run_id.to_string(),
                session_id.to_string(),
                timestamp(),
                fenced_before.map(cutoff_text)
            ],
        )?;
        tx.commit()?;
        Ok(changed == 1)
    }

    /// The retained intents of `run_id` whose fence was last written at or
    /// before `fenced_before`: the only retained items a drain pass resumes.
    pub fn list_source_worktree_quarantine_drain_due_intents(
        &self,
        run_id: Uuid,
        fenced_before: chrono::DateTime<Utc>,
    ) -> Result<Vec<Uuid>> {
        let mut statement = self.conn.prepare(LIST_DUE_INTENTS_SQL)?;
        let rows = statement.query_map(
            params![run_id.to_string(), cutoff_text(fenced_before)],
            |row| row.get::<_, String>(0),
        )?;
        rows.map(|row| {
            let value = row?;
            Uuid::parse_str(&value).map_err(|error| {
                DaemonError::Store(format!("drain session id {value:?} is not a UUID: {error}"))
            })
        })
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn drain_sql_repeats_the_released_fences_verbatim_4438() {
        assert_eq!(retry_fence!(), completion_retry::RETRY_FENCE_SQL);
        assert_eq!(
            retained_intent_fence!(),
            untouched_intent::RETAINED_INTENT_FENCE_SQL
        );
        // The first-proof arm is the v171 reproof candidate predicate of
        // `list_nonterminal_source_worktree_settlement_run_ids`.
        assert!(LIST_DUE_RUNS_SQL.contains(
            "i.after_observation='quarantined worktree failed its removal-authority proof'\n  AND NOT EXISTS"
        ));
    }
}
