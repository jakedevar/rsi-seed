use super::Store;
use crate::error::{DaemonError, Result};
use rusqlite::{Transaction, TransactionBehavior};

// RSI-RELEASED-MIGRATION-BEGIN: v130-agent-child-relaunch-intents
pub(super) fn apply_v130_migration(store: &Store) -> Result<()> {
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
    let version: i32 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version != 129 {
        return Err(DaemonError::Store(format!(
            "V130 requires exact V129 source, found V{version}"
        )));
    }
    tx.execute_batch(
        "CREATE TABLE agent_child_relaunch_intents (
            request_id TEXT PRIMARY KEY CHECK(rsi_uuid_is_canonical(request_id)),
            key_digest TEXT NOT NULL UNIQUE CHECK(rsi_sha256_digest_is_canonical(key_digest)),
            request_fingerprint TEXT NOT NULL CHECK(rsi_sha256_digest_is_canonical(request_fingerprint)),
            caller_session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE RESTRICT CHECK(rsi_uuid_is_canonical(caller_session_id)),
            target_session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE RESTRICT CHECK(rsi_uuid_is_canonical(target_session_id)),
            tip_session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE RESTRICT CHECK(rsi_uuid_is_canonical(tip_session_id)),
            observed_event_sequence INTEGER NOT NULL CHECK(observed_event_sequence>=0),
            observed_custody_generation INTEGER CHECK(observed_custody_generation IS NULL OR observed_custody_generation>0),
            dedup_key TEXT NOT NULL UNIQUE CHECK(dedup_key='agent.child_relaunch.v1:'||request_id),
            state TEXT NOT NULL CHECK(state IN ('intent','launched','abandoned')),
            invocation_id TEXT REFERENCES model_invocations(id) ON DELETE RESTRICT CHECK(invocation_id IS NULL OR rsi_uuid_is_canonical(invocation_id)),
            receipt_json TEXT CHECK(receipt_json IS NULL OR (json_valid(receipt_json) AND length(receipt_json)<=4096)),
            abandon_reason TEXT CHECK(abandon_reason IS NULL OR abandon_reason IN ('no_launch_evidence','admission_refused','spawn_failed','task_unresolved')),
            created_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(created_at)),
            settled_at TEXT CHECK(settled_at IS NULL OR rsi_rfc3339_nanos_is_canonical(settled_at)),
            CHECK((state='intent' AND receipt_json IS NULL AND settled_at IS NULL AND abandon_reason IS NULL)
               OR (state='launched' AND invocation_id IS NOT NULL AND receipt_json IS NOT NULL AND settled_at IS NOT NULL AND abandon_reason IS NULL)
               OR (state='abandoned' AND abandon_reason IS NOT NULL AND receipt_json IS NOT NULL AND settled_at IS NOT NULL))
        );
        CREATE UNIQUE INDEX agent_child_relaunch_intents_one_open_per_tip
            ON agent_child_relaunch_intents(tip_session_id) WHERE state='intent';
        CREATE TRIGGER agent_child_relaunch_intents_no_delete
        BEFORE DELETE ON agent_child_relaunch_intents BEGIN
            SELECT RAISE(ABORT,'agent_child_relaunch_intents_append_only');
        END;
        CREATE TRIGGER agent_child_relaunch_intents_forward
        BEFORE UPDATE ON agent_child_relaunch_intents
        WHEN OLD.state!='intent'
          OR NEW.request_id!=OLD.request_id OR NEW.key_digest!=OLD.key_digest
          OR NEW.request_fingerprint!=OLD.request_fingerprint
          OR NEW.caller_session_id!=OLD.caller_session_id
          OR NEW.target_session_id!=OLD.target_session_id
          OR NEW.tip_session_id!=OLD.tip_session_id
          OR NEW.observed_event_sequence!=OLD.observed_event_sequence
          OR NEW.observed_custody_generation IS NOT OLD.observed_custody_generation
          OR NEW.dedup_key!=OLD.dedup_key OR NEW.created_at!=OLD.created_at
          OR (OLD.invocation_id IS NOT NULL AND NEW.invocation_id IS NOT OLD.invocation_id)
          OR NOT (
              (NEW.state='intent' AND OLD.invocation_id IS NULL AND NEW.invocation_id IS NOT NULL
               AND NEW.receipt_json IS OLD.receipt_json AND NEW.settled_at IS OLD.settled_at
               AND NEW.abandon_reason IS OLD.abandon_reason)
              OR NEW.state IN ('launched','abandoned'))
        BEGIN SELECT RAISE(ABORT,'agent_child_relaunch_intents_append_only'); END;
        PRAGMA user_version = 130;",
    )?;
    tx.commit()?;
    Ok(())
}
// RSI-RELEASED-MIGRATION-END: v130-agent-child-relaunch-intents

#[cfg(test)]
pub(crate) const V130_CATALOG_OBJECTS: [(&str, &str); 4] = [
    ("table", "agent_child_relaunch_intents"),
    ("index", "agent_child_relaunch_intents_one_open_per_tip"),
    ("trigger", "agent_child_relaunch_intents_no_delete"),
    ("trigger", "agent_child_relaunch_intents_forward"),
];

#[cfg(test)]
#[allow(clippy::expect_used)]
pub(crate) fn rewind_v130_fixture_to_v129(connection: &rusqlite::Connection) {
    let tx = Transaction::new_unchecked(connection, TransactionBehavior::Immediate)
        .expect("begin V130 child relaunch rewind");
    let version: i32 = tx
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("read version before V130 child relaunch rewind");
    assert_eq!(version, 130, "V130 child relaunch rewind requires V130");
    tx.execute_batch(
        "DROP TRIGGER agent_child_relaunch_intents_forward;
         DROP TRIGGER agent_child_relaunch_intents_no_delete;
         DROP INDEX agent_child_relaunch_intents_one_open_per_tip;
         DROP TABLE agent_child_relaunch_intents;
         PRAGMA user_version=129;",
    )
    .expect("remove exact V130 child relaunch catalog");
    tx.commit().expect("commit V130 child relaunch rewind");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn v130_replay_reinstalls_the_child_relaunch_journal() {
        let store = Store::open_test_schema_at(std::path::Path::new(":memory:"), 129).unwrap();
        apply_v130_migration(&store).unwrap();
        assert_eq!(store.schema_user_version().unwrap(), 130);
        for (kind, name) in V130_CATALOG_OBJECTS {
            let exists: i64 = store
                .conn
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type=?1 AND name=?2",
                    (kind, name),
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(exists, 1, "{kind} {name}");
        }
    }
}
