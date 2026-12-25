//! #9289: the hub #6143 forward trigger proved a `completed` rebind root with an admitted `session.harness.turn` child only, so a resumed Local reviewer's turn never rebound; this module is that trigger with the Local turn purpose admitted too.
//!
//! #9289: the migration file owns the schema number and `Store::open_schema` owns the dispatch, so this module names none.

use super::released_sha256::Sha256;
use crate::error::{DaemonError, Result};
use rusqlite::{Connection, params};

// RSI-RELEASED-MIGRATION-BEGIN: v234-local-turn-forward-catalog
const FORWARD_TRIGGER: &str = "manager_review_assignments_v121_forward";

pub(crate) const LOCAL_TURN_FORWARD_SQL: &str = "CREATE TRIGGER manager_review_assignments_v121_forward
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
                                   AND turn.purpose IN ('session.harness.turn','session.openai_compatible.turn')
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

/// #9289: the hub #6143 pin of the retained V121 objects, matched by re-hashing the live catalog with the predecessor trigger text swapped back in, which proves the trigger is the only difference from that released catalog.
const PREDECESSOR_CATALOG_FINGERPRINT: &str =
    "sha256:5dccdc9a28e81bee81d97a458d453eeb224c6194af4100e65d9325f6c3c926c0";
// RSI-RELEASED-MIGRATION-END: v234-local-turn-forward-catalog

// RSI-RELEASED-MIGRATION-BEGIN: v234-local-turn-forward-migration
/// #9289: replace only the forward trigger after authenticating the exact predecessor catalog; replay over a rewound `user_version` that already holds the widened text changes nothing, and the caller owns the transaction and the version bump.
pub(crate) fn apply_local_widening(tx: &Connection) -> Result<()> {
    if validate_local_turn_catalog(tx).is_ok() {
        return Ok(());
    }
    super::manager_review_continuation::validate_widened_catalog(tx)?;
    let live: String = tx.query_row(
        "SELECT sql FROM sqlite_master WHERE type='trigger' AND name=?1",
        [FORWARD_TRIGGER],
        |row| row.get(0),
    )?;
    if live != super::manager_review_continuation::REVIEW_FORWARD_WIDENED_SQL {
        return Err(DaemonError::Store(
            "review forward trigger is not the exact V206 widening".into(),
        ));
    }
    tx.execute_batch(&format!("DROP TRIGGER {FORWARD_TRIGGER}"))?;
    tx.execute_batch(LOCAL_TURN_FORWARD_SQL)?;
    Ok(())
}
// RSI-RELEASED-MIGRATION-END: v234-local-turn-forward-migration

// RSI-RELEASED-MIGRATION-BEGIN: v234-local-turn-forward-validator
/// #9289: authenticate the restart journal catalog and the retained V121 objects with the Local-widened forward trigger.
pub(crate) fn validate_local_turn_catalog(conn: &Connection) -> Result<()> {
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
        let sql = if name == FORWARD_TRIGGER {
            if sql != LOCAL_TURN_FORWARD_SQL {
                return Err(DaemonError::Store("review forward trigger changed".into()));
            }
            super::manager_review_continuation::REVIEW_FORWARD_WIDENED_SQL
        } else {
            sql.as_str()
        };
        hash.update(kind.as_bytes());
        hash.update([0]);
        hash.update(name.as_bytes());
        hash.update([0]);
        hash.update(sql.as_bytes());
        hash.update([0xff]);
    }
    let actual = format!("sha256:{:x}", hash.finalize());
    if actual != PREDECESSOR_CATALOG_FINGERPRINT {
        return Err(DaemonError::Store(format!(
            "review catalog fingerprint mismatch: {actual}"
        )));
    }
    Ok(())
}
// RSI-RELEASED-MIGRATION-END: v234-local-turn-forward-validator

#[cfg(test)]
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
mod tests {
    use super::super::tests::REVIEW_WIDENING_VERSION;
    use super::super::tests::{LOCAL_TURN_WIDENING_VERSION, rewind_post_v121_tail_to};
    use super::super::{Store, assert_catalog_preserved_across_replay, catalog_sql_by_name};
    use super::*;

    const FORWARD: &str = "manager_review_assignments_v121_forward";

    fn forward_sql(conn: &Connection) -> String {
        conn.query_row(
            "SELECT sql FROM sqlite_master WHERE type='trigger' AND name=?1",
            [FORWARD],
            |row| row.get(0),
        )
        .unwrap()
    }

    /// #9289: the validator authenticates the head catalog and refuses a predecessor or single-byte-tampered forward trigger.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn local_turn_catalog_authenticates_head_and_rejects_a_tampered_trigger() {
        let store = Store::open_in_memory().unwrap();
        validate_local_turn_catalog(&store.conn).unwrap();
        assert_eq!(forward_sql(&store.conn), LOCAL_TURN_FORWARD_SQL);

        store
            .conn
            .execute_batch(&format!(
                "DROP TRIGGER {FORWARD}; {};",
                super::super::manager_review_continuation::REVIEW_FORWARD_WIDENED_SQL
            ))
            .unwrap();
        let refused = validate_local_turn_catalog(&store.conn).unwrap_err();
        assert!(refused.to_string().contains("forward trigger changed"));

        store
            .conn
            .execute_batch(&format!(
                "DROP TRIGGER {FORWARD}; {LOCAL_TURN_FORWARD_SQL};"
            ))
            .unwrap();
        validate_local_turn_catalog(&store.conn).unwrap();
        let tampered = LOCAL_TURN_FORWARD_SQL.replace("AND NOT EXISTS", "AND NOT  EXISTS");
        assert_ne!(tampered, LOCAL_TURN_FORWARD_SQL);
        store
            .conn
            .execute_batch(&format!("DROP TRIGGER {FORWARD}; {tampered};"))
            .unwrap();
        assert!(
            validate_local_turn_catalog(&store.conn)
                .unwrap_err()
                .to_string()
                .contains("forward trigger changed")
        );
    }

    /// #9289: the widening only applies over the exact predecessor catalog.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn local_widening_refuses_a_catalog_that_is_not_the_exact_predecessor() {
        let store = Store::open_in_memory().unwrap();
        store
            .conn
            .execute_batch(&format!(
                "DROP TRIGGER {FORWARD}; {};",
                LOCAL_TURN_FORWARD_SQL.replace("AND NOT EXISTS", "AND NOT  EXISTS")
            ))
            .unwrap();
        assert!(apply_local_widening(&store.conn).is_err());
        assert!(forward_sql(&store.conn).contains("AND NOT  EXISTS"));
    }

    /// #9289: replaying the widening over a rewound `user_version` that still holds the Local-widened catalog changes nothing.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn replay_over_a_rewound_user_version_keeps_the_local_turn_trigger() {
        let store = Store::open_in_memory().unwrap();
        let before = catalog_sql_by_name(&store.conn);
        apply_local_widening(&store.conn).unwrap();
        assert_eq!(catalog_sql_by_name(&store.conn), before);
        validate_local_turn_catalog(&store.conn).unwrap();
    }

    /// #9289: a bare `user_version` rewind below the V206 widening over a head database that still holds the Local-widened trigger is refused on reopen and changes nothing, because V206 admits only its exact predecessor catalog and neither the V206 nor the V234 text is that.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn bare_version_rewind_below_the_review_widening_is_refused_9289() {
        let store = Store::open_in_memory().unwrap();
        let before = catalog_sql_by_name(&store.conn);
        store
            .conn
            .pragma_update(None, "user_version", REVIEW_WIDENING_VERSION - 1)
            .unwrap();
        let refused = store
            .init_schema()
            .expect_err("a bare version rewind leaves no catalog V206 authenticates");
        assert!(
            refused
                .to_string()
                .contains("review forward trigger changed"),
            "{refused}"
        );
        assert_eq!(catalog_sql_by_name(&store.conn), before);
        let live: i32 = store
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(live, REVIEW_WIDENING_VERSION - 1);
        validate_local_turn_catalog(&store.conn)
            .expect("the refused replay left the head catalog intact");
    }

    /// #9289: rewind restores the predecessor trigger, and reopening replays the widening over that one catalog object and nothing else.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn replay_from_the_predecessor_changes_only_the_forward_trigger() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("store.sqlite");
        let store = Store::open_test_fixture(&path).unwrap();
        rewind_post_v121_tail_to(&store.conn, LOCAL_TURN_WIDENING_VERSION - 1);
        super::super::manager_review_continuation::validate_widened_catalog(&store.conn)
            .expect("the rewind restores the exact V206 predecessor catalog");
        assert_eq!(
            forward_sql(&store.conn),
            super::super::manager_review_continuation::REVIEW_FORWARD_WIDENED_SQL
        );
        let before = catalog_sql_by_name(&store.conn);
        drop(store);

        let replayed = Store::open(&path).unwrap();
        validate_local_turn_catalog(&replayed.conn).unwrap();
        assert_eq!(forward_sql(&replayed.conn), LOCAL_TURN_FORWARD_SQL);
        assert_catalog_preserved_across_replay(
            &before,
            &replayed.conn,
            LOCAL_TURN_WIDENING_VERSION - 1,
        );
    }
}
