//! Hub #6143: a resumed Harness reviewer's continuation root may be rebound
//! while it is the reviewer's live turn, not only while it is `running`.
//!
//! A Harness-engine reviewer resumed by `resume_lead` or the restart journal
//! gets a new `session.continue.resume` root that settles `completed` after its
//! first model request; later requests are `session.harness.turn` children of
//! that root while `sessions.model_invocation_id` stays on it. The review
//! assignment rebind (`refresh_manager_review_assignment`) and the forward
//! trigger both demanded the new root be `running`, so a reconcile pass that
//! landed after the root settled could never rebind and failed the review
//! `manager_review_unproven_continuation`.
//!
//! The successor trigger below is the exact predecessor text with ONE clause
//! widened: the new root is `running`, or `completed` with an admitted
//! `session.harness.turn` child in the same session. Every origin proof (the
//! restart journal witness, the `resume_lead` operation witness), custody join,
//! parentage, the no-receipt guard and the settled-predecessor guard are
//! byte-identical. A failed root with an in-turn retry is NOT admitted here.
//!
//! This module names no schema version: the migration file owns the number and
//! `Store::open_schema` owns the dispatch, so the lander can renumber both.

use super::released_sha256::Sha256;
use crate::error::{DaemonError, Result};
use rusqlite::{Connection, params};

// RSI-RELEASED-MIGRATION-BEGIN: review-forward-widened-catalog
pub(crate) const REVIEW_FORWARD_WIDENED_SQL: &str = "CREATE TRIGGER manager_review_assignments_v121_forward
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
                      AND (new_invocation.status='running'
                           OR (new_invocation.status='completed'
                               AND EXISTS(SELECT 1 FROM model_invocations turn
                                 WHERE turn.parent_invocation_id=new_invocation.id
                                   AND turn.session_id=new_invocation.session_id
                                   AND turn.purpose='session.harness.turn'
                                   AND turn.admission_status='admitted')))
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

/// Pinned fingerprint of the retained 18 V121 objects with the widened
/// forward trigger.
const WIDENED_REVIEW_CATALOG_FINGERPRINT: &str =
    "sha256:5dccdc9a28e81bee81d97a458d453eeb224c6194af4100e65d9325f6c3c926c0";
// RSI-RELEASED-MIGRATION-END: review-forward-widened-catalog

// RSI-RELEASED-MIGRATION-BEGIN: review-forward-widened-migration
/// Replace only the forward trigger, after authenticating the exact
/// predecessor catalog. Replay-safe over a rewound `user_version`: a catalog
/// that already is the exact widened one is left as it is. The caller owns the
/// transaction and the version bump.
pub(crate) fn apply_forward_widening(tx: &Connection) -> Result<()> {
    if validate_widened_catalog(tx).is_ok() {
        return Ok(());
    }
    super::restart_intents::validate_v134_catalog(tx)?;
    let live: String = tx.query_row(
        "SELECT sql FROM sqlite_master WHERE type='trigger' AND name='manager_review_assignments_v121_forward'",
        [],
        |row| row.get(0),
    )?;
    if live != super::restart_intents::review_forward_predecessor_sql() {
        return Err(DaemonError::Store(
            "review forward trigger is not the exact predecessor".into(),
        ));
    }
    tx.execute_batch("DROP TRIGGER manager_review_assignments_v121_forward")?;
    tx.execute_batch(REVIEW_FORWARD_WIDENED_SQL)?;
    Ok(())
}
// RSI-RELEASED-MIGRATION-END: review-forward-widened-migration

// RSI-RELEASED-MIGRATION-BEGIN: review-forward-widened-validator
/// Authenticate the restart journal catalog and the 18 retained V121 objects
/// with the widened forward trigger.
pub(crate) fn validate_widened_catalog(conn: &Connection) -> Result<()> {
    for (kind, name, expected) in super::restart_intents::CATALOG {
        let actual: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type=?1 AND name=?2",
                params![kind, name],
                |r| r.get(0),
            )
            .map_err(|_| DaemonError::Store(format!("review catalog missing {name}")))?;
        if actual != expected {
            return Err(DaemonError::Store(format!("review catalog changed {name}")));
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
            .map_err(|_| DaemonError::Store(format!("review catalog missing {name}")))?;
        if name == "manager_review_assignments_v121_forward" && sql != REVIEW_FORWARD_WIDENED_SQL {
            return Err(DaemonError::Store("review forward trigger changed".into()));
        }
        hash.update(kind.as_bytes());
        hash.update([0]);
        hash.update(name.as_bytes());
        hash.update([0]);
        hash.update(sql.as_bytes());
        hash.update([0xff]);
    }
    let actual = format!("sha256:{:x}", hash.finalize());
    if actual != WIDENED_REVIEW_CATALOG_FINGERPRINT {
        return Err(DaemonError::Store(format!(
            "review catalog fingerprint mismatch: {actual}"
        )));
    }
    Ok(())
}
// RSI-RELEASED-MIGRATION-END: review-forward-widened-validator

#[cfg(test)]
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
mod tests {
    use super::super::tests::{REVIEW_WIDENING_VERSION, rewind_post_v121_tail_to};
    use super::super::{
        LATEST_SCHEMA_VERSION, Store, assert_catalog_preserved_across_replay, catalog_sql_by_name,
    };
    use super::*;
    use std::collections::BTreeSet;

    const FORWARD: &str = "manager_review_assignments_v121_forward";

    fn swap_forward_trigger(conn: &Connection, sql: &str) {
        conn.execute_batch(&format!("DROP TRIGGER {FORWARD}; {sql};"))
            .unwrap();
    }

    fn forward_sql(conn: &Connection) -> String {
        conn.query_row(
            "SELECT sql FROM sqlite_master WHERE type='trigger' AND name=?1",
            [FORWARD],
            |row| row.get(0),
        )
        .unwrap()
    }

    /// The validator authenticates the head catalog and refuses a forward
    /// trigger that is the predecessor text or differs by a single byte.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn widened_catalog_authenticates_head_and_rejects_a_tampered_trigger() {
        let store = Store::open_in_memory().unwrap();
        swap_forward_trigger(&store.conn, REVIEW_FORWARD_WIDENED_SQL);
        validate_widened_catalog(&store.conn).unwrap();
        assert_eq!(forward_sql(&store.conn), REVIEW_FORWARD_WIDENED_SQL);

        swap_forward_trigger(
            &store.conn,
            super::super::restart_intents::review_forward_predecessor_sql(),
        );
        let refused = validate_widened_catalog(&store.conn).unwrap_err();
        assert!(refused.to_string().contains("forward trigger changed"));

        swap_forward_trigger(&store.conn, REVIEW_FORWARD_WIDENED_SQL);
        validate_widened_catalog(&store.conn).unwrap();
        let tampered = REVIEW_FORWARD_WIDENED_SQL.replace("AND NOT EXISTS", "AND NOT  EXISTS");
        assert_ne!(tampered, REVIEW_FORWARD_WIDENED_SQL);
        swap_forward_trigger(&store.conn, &tampered);
        assert!(
            validate_widened_catalog(&store.conn)
                .unwrap_err()
                .to_string()
                .contains("forward trigger changed")
        );
    }

    /// The widening only applies over the exact predecessor catalog.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn widening_refuses_a_catalog_that_is_not_the_exact_predecessor() {
        let store = Store::open_in_memory().unwrap();
        // A catalog that is neither the exact predecessor nor the widened one.
        swap_forward_trigger(
            &store.conn,
            &REVIEW_FORWARD_WIDENED_SQL.replace("AND NOT EXISTS", "AND NOT  EXISTS"),
        );
        assert!(apply_forward_widening(&store.conn).is_err());
        assert!(forward_sql(&store.conn).contains("AND NOT  EXISTS"));
    }

    /// Replaying the widening over a rewound `user_version` that still holds the
    /// widened catalog changes nothing (the other migrations replay the same way).
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn replay_over_a_rewound_user_version_keeps_the_widened_trigger() {
        let store = Store::open_in_memory().unwrap();
        swap_forward_trigger(&store.conn, REVIEW_FORWARD_WIDENED_SQL);
        let before = catalog_sql_by_name(&store.conn);
        apply_forward_widening(&store.conn).unwrap();
        assert_eq!(catalog_sql_by_name(&store.conn), before);
        validate_widened_catalog(&store.conn).unwrap();
    }

    fn catalog_changes(reference: &Connection, replayed: &Connection) -> BTreeSet<String> {
        let rows = |conn| {
            catalog_sql_by_name(conn)
                .into_iter()
                .collect::<BTreeSet<_>>()
        };
        rows(reference)
            .symmetric_difference(&rows(replayed))
            .map(|(name, _)| name.clone())
            .collect()
    }

    fn apply_additive_fixture(conn: &Connection) {
        let version: i32 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, LATEST_SCHEMA_VERSION);
        conn.execute_batch(
            "CREATE TABLE replay_notes (note TEXT UNIQUE);
             CREATE INDEX replay_notes_length ON replay_notes(length(note));
             CREATE TRIGGER replay_notes_no_delete BEFORE DELETE ON replay_notes
             BEGIN SELECT RAISE(ABORT, 'retain note'); END;",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", version + 1)
            .unwrap();
    }

    /// Rewind restores the exact predecessor trigger; reopening replays the
    /// widening, changing that one catalog object and nothing else.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn replay_from_the_predecessor_changes_only_the_forward_trigger() {
        let directory = tempfile::tempdir().unwrap();
        let reference_path = directory.path().join("reference.sqlite");
        let store = Store::open_test_fixture(&reference_path).unwrap();
        rewind_post_v121_tail_to(&store.conn, REVIEW_WIDENING_VERSION - 1);
        super::super::restart_intents::validate_v134_catalog(&store.conn)
            .expect("the rewind restores the exact predecessor catalog");
        assert_eq!(
            forward_sql(&store.conn),
            super::super::restart_intents::review_forward_predecessor_sql()
        );
        let before = catalog_sql_by_name(&store.conn);
        let path = directory.path().join("widening.sqlite");
        store
            .conn
            .execute("VACUUM INTO ?1", [path.to_str().unwrap()])
            .unwrap();
        // #8541: Replaying later migrations on the trigger-only reference supplies their expected catalog.
        swap_forward_trigger(&store.conn, REVIEW_FORWARD_WIDENED_SQL);
        store
            .conn
            .pragma_update(None, "user_version", REVIEW_WIDENING_VERSION)
            .unwrap();
        drop(store);

        let reference = Store::open(&reference_path).unwrap();
        let store = Store::open(&path).unwrap();
        let version: i32 = store
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, LATEST_SCHEMA_VERSION);
        super::super::manager_review_turn_purposes::validate_local_turn_catalog(&store.conn)
            .unwrap();
        assert_catalog_preserved_across_replay(&before, &store.conn, REVIEW_WIDENING_VERSION - 1);
        let after = catalog_sql_by_name(&store.conn);
        assert_eq!(
            catalog_changes(&reference.conn, &store.conn),
            BTreeSet::new()
        );

        // A second open replays nothing.
        drop(store);
        let reopened = Store::open(&path).unwrap();
        assert_eq!(catalog_sql_by_name(&reopened.conn), after);

        apply_additive_fixture(&reference.conn);
        apply_additive_fixture(&reopened.conn);
        assert_eq!(
            catalog_changes(&reference.conn, &reopened.conn),
            BTreeSet::new()
        );
        reopened
            .conn
            .execute_batch("ALTER TABLE projects ADD COLUMN unexpected INTEGER")
            .unwrap();
        assert_eq!(
            catalog_changes(&reference.conn, &reopened.conn),
            BTreeSet::from(["projects".to_owned()])
        );
    }
}
