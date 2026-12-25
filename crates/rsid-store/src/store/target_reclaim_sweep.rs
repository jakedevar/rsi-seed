//! Durable finite sweep state for terminal sandbox target reclamation.

use super::Store;
use crate::error::{DaemonError, Result};
use chrono::{SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::time::Duration;
use uuid::Uuid;

/// The manager-notice subject prefix (`sandbox_target_reclaim:<custody>`).
pub(crate) const SANDBOX_TARGET_RECLAIM_SUBJECT_PREFIX: &str = "sandbox_target_reclaim:";
const MAX_PAGE_SIZE: u32 =
    rsi_common::sandbox_storage::SANDBOX_BUILD_CACHE_RECLAIM_MAX_CANDIDATES_MAX;
const SWEEP_BUSY_TIMEOUT: Duration = Duration::from_millis(50);

// RSI-RELEASED-MIGRATION-BEGIN: v119-target-reclaim-sweep-fingerprints
pub(crate) const V118_FULL_CATALOG_FINGERPRINT: &str =
    "sha256:391bd93dad3ced9c8663eedc948c39f9fd01f07a81fd34cbafc7e5cb21040e26";
pub(crate) const V119_FULL_CATALOG_FINGERPRINT: &str =
    "sha256:0682d2612479d70e501a1c500694cb80b7c7add11aa62de7533ee17792809e33";
// RSI-RELEASED-MIGRATION-END: v119-target-reclaim-sweep-fingerprints

// RSI-RELEASED-MIGRATION-BEGIN: v119-target-reclaim-sweep-catalog
pub(crate) const V119_CATALOG_OBJECTS: [(&str, &str); 19] = [
    ("index", "idx_sandbox_custody_roots_reclaim_owner_v119"),
    ("index", "idx_sandbox_custody_roots_repository_state_v119"),
    (
        "index",
        "idx_sandbox_target_reclaim_intent_events_identity_v119",
    ),
    ("index", "idx_sandbox_target_reclaim_intents_state_v119"),
    ("index", "idx_sessions_terminal_reclaim_page_v119"),
    ("table", "sandbox_reclaim_sweeps"),
    ("table", "sandbox_target_reclaim_intent_events"),
    ("table", "sandbox_target_reclaim_intent_sweeps"),
    ("table", "sandbox_target_reclaim_intents"),
    (
        "trigger",
        "sandbox_target_reclaim_intent_events_v119_exact_insert",
    ),
    (
        "trigger",
        "sandbox_target_reclaim_intent_events_v119_no_delete",
    ),
    (
        "trigger",
        "sandbox_target_reclaim_intent_events_v119_no_update",
    ),
    (
        "trigger",
        "sandbox_target_reclaim_intent_sweeps_v119_forward_update",
    ),
    (
        "trigger",
        "sandbox_target_reclaim_intent_sweeps_v119_no_delete",
    ),
    (
        "trigger",
        "sandbox_target_reclaim_intents_v119_forward_update",
    ),
    (
        "trigger",
        "sandbox_target_reclaim_intents_v119_identity_immutable",
    ),
    (
        "trigger",
        "sandbox_target_reclaim_intents_v119_terminal_delete",
    ),
    ("trigger", "sandbox_reclaim_sweeps_v119_forward_update"),
    ("trigger", "sandbox_reclaim_sweeps_v119_no_delete"),
];

pub(crate) fn install_v119_table_and_row(tx: &Transaction<'_>, now: &str) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE sandbox_reclaim_sweeps (
            sweep_id INTEGER PRIMARY KEY NOT NULL CHECK(sweep_id=1),
            schema_version INTEGER NOT NULL CHECK(schema_version=1),
            cycle INTEGER NOT NULL CHECK(cycle>=0),
            after_updated_at TEXT
                CHECK(after_updated_at IS NULL OR rsi_rfc3339_is_valid(after_updated_at)),
            after_session_id TEXT
                CHECK(after_session_id IS NULL OR rsi_uuid_is_canonical(after_session_id)),
            upper_updated_at TEXT
                CHECK(upper_updated_at IS NULL OR rsi_rfc3339_is_valid(upper_updated_at)),
            upper_session_id TEXT
                CHECK(upper_session_id IS NULL OR rsi_uuid_is_canonical(upper_session_id)),
            updated_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(updated_at)),
            CHECK((after_updated_at IS NULL)=(after_session_id IS NULL)),
            CHECK((upper_updated_at IS NULL)=(upper_session_id IS NULL)),
            CHECK(upper_updated_at IS NOT NULL OR after_updated_at IS NULL),
            CHECK(after_updated_at IS NULL OR after_updated_at<upper_updated_at
                OR (after_updated_at=upper_updated_at AND after_session_id<=upper_session_id))
        );
        CREATE TABLE sandbox_target_reclaim_intents (
            schedule_id INTEGER PRIMARY KEY AUTOINCREMENT,
            custody_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(custody_id)),
            generation INTEGER NOT NULL CHECK(generation>0),
            allocation_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(allocation_id)),
            bucket INTEGER NOT NULL CHECK(bucket BETWEEN 0 AND 255),
            slot_name TEXT NOT NULL
                CHECK(slot_name='v3_' || custody_id || '_' || CAST(generation AS TEXT)),
            payload_name TEXT NOT NULL CHECK(payload_name='payload'),
            expected_device INTEGER NOT NULL CHECK(expected_device>=0),
            expected_inode INTEGER NOT NULL CHECK(expected_inode>0),
            state TEXT NOT NULL CHECK(state IN ('Prepared','Staged','Deleting')),
            row_version INTEGER NOT NULL CHECK(row_version>0),
            prepared_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(prepared_at)),
            staged_at TEXT CHECK(staged_at IS NULL OR rsi_rfc3339_nanos_is_canonical(staged_at)),
            deleting_at TEXT
                CHECK(deleting_at IS NULL OR rsi_rfc3339_nanos_is_canonical(deleting_at)),
            updated_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(updated_at)),
            UNIQUE(custody_id,generation),
            UNIQUE(bucket,slot_name),
            FOREIGN KEY(custody_id)
                REFERENCES sandbox_custody_roots(custody_id)
                ON UPDATE RESTRICT ON DELETE RESTRICT DEFERRABLE INITIALLY DEFERRED,
            CHECK((state='Prepared' AND row_version=1 AND staged_at IS NULL AND deleting_at IS NULL)
               OR (state='Staged' AND row_version>=2 AND staged_at IS NOT NULL AND deleting_at IS NULL)
               OR (state='Deleting' AND row_version>=3 AND staged_at IS NOT NULL
                   AND deleting_at IS NOT NULL)),
            CHECK(updated_at>=prepared_at
              AND (staged_at IS NULL OR staged_at>=prepared_at)
              AND (deleting_at IS NULL OR deleting_at>=staged_at))
        );
        CREATE TABLE sandbox_target_reclaim_intent_sweeps (
            sweep_id INTEGER PRIMARY KEY NOT NULL CHECK(sweep_id=1),
            schema_version INTEGER NOT NULL CHECK(schema_version=1),
            cycle INTEGER NOT NULL CHECK(cycle>=0),
            after_schedule_id INTEGER CHECK(after_schedule_id>0),
            upper_schedule_id INTEGER CHECK(upper_schedule_id>0),
            updated_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(updated_at)),
            CHECK(upper_schedule_id IS NOT NULL OR after_schedule_id IS NULL),
            CHECK(after_schedule_id IS NULL OR after_schedule_id<=upper_schedule_id)
        );
        CREATE TABLE sandbox_target_reclaim_intent_events (
            event_id INTEGER PRIMARY KEY AUTOINCREMENT,
            schedule_id INTEGER NOT NULL CHECK(schedule_id>0),
            custody_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(custody_id)),
            generation INTEGER NOT NULL CHECK(generation>0),
            allocation_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(allocation_id)),
            bucket INTEGER NOT NULL CHECK(bucket BETWEEN 0 AND 255),
            slot_name TEXT NOT NULL
                CHECK(slot_name='v3_' || custody_id || '_' || CAST(generation AS TEXT)),
            payload_name TEXT NOT NULL CHECK(payload_name='payload'),
            expected_device INTEGER NOT NULL CHECK(expected_device>=0),
            expected_inode INTEGER NOT NULL CHECK(expected_inode>0),
            terminal_state TEXT NOT NULL CHECK(terminal_state IN ('Completed','Abandoned')),
            reason TEXT NOT NULL CHECK(length(reason) BETWEEN 1 AND 96),
            final_row_version INTEGER NOT NULL CHECK(final_row_version>0),
            recorded_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(recorded_at)),
            UNIQUE(schedule_id),
            UNIQUE(custody_id,generation)
        );",
    )?;
    tx.execute(
        "INSERT INTO sandbox_reclaim_sweeps(
            sweep_id,schema_version,cycle,after_updated_at,after_session_id,
            upper_updated_at,upper_session_id,updated_at)
         VALUES(1,1,0,NULL,NULL,NULL,NULL,?1)",
        [now],
    )?;
    tx.execute(
        "INSERT INTO sandbox_target_reclaim_intent_sweeps(
            sweep_id,schema_version,cycle,after_schedule_id,upper_schedule_id,updated_at)
         VALUES(1,1,0,NULL,NULL,?1)",
        [now],
    )?;
    Ok(())
}

pub(crate) fn install_v119_indexes(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "CREATE INDEX idx_sessions_terminal_reclaim_page_v119
            ON sessions(updated_at,id)
            WHERE status IN ('Completed','Failed','Interrupted','Archived','Deleted');
        CREATE INDEX idx_sandbox_custody_roots_reclaim_owner_v119
            ON sandbox_custody_roots(owner_session_id,generation,custody_id)
            WHERE state='live' AND validation_state='verified'
              AND reserved_effects=0 AND active_effects=0;
        CREATE INDEX idx_sandbox_custody_roots_repository_state_v119
            ON sandbox_custody_roots(repository_identity,state,custody_id,generation);
        CREATE INDEX idx_sandbox_target_reclaim_intents_state_v119
            ON sandbox_target_reclaim_intents(state,schedule_id);
        CREATE INDEX idx_sandbox_target_reclaim_intent_events_identity_v119
            ON sandbox_target_reclaim_intent_events(custody_id,generation,event_id);",
    )?;
    Ok(())
}

pub(crate) fn install_v119_triggers(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "CREATE TRIGGER sandbox_reclaim_sweeps_v119_forward_update
        BEFORE UPDATE ON sandbox_reclaim_sweeps
        WHEN NEW.sweep_id IS NOT OLD.sweep_id
          OR NEW.schema_version IS NOT OLD.schema_version
          OR NEW.cycle<OLD.cycle OR NEW.cycle>OLD.cycle+1
          OR NEW.updated_at<OLD.updated_at
          OR CASE
             WHEN NEW.cycle=OLD.cycle THEN CASE WHEN
                OLD.upper_updated_at IS NOT NULL
                AND (
                    (NEW.upper_updated_at IS OLD.upper_updated_at
                     AND NEW.upper_session_id IS OLD.upper_session_id
                     AND NEW.after_updated_at IS NOT NULL
                     AND (OLD.after_updated_at IS NULL
                          OR NEW.after_updated_at>OLD.after_updated_at
                          OR (NEW.after_updated_at=OLD.after_updated_at
                              AND NEW.after_session_id>OLD.after_session_id)))
                    OR
                    (NEW.upper_updated_at IS NULL AND NEW.upper_session_id IS NULL
                     AND NEW.after_updated_at IS NULL AND NEW.after_session_id IS NULL)
                ) THEN 0 ELSE 1 END
             WHEN NEW.cycle=OLD.cycle+1 THEN CASE WHEN
                OLD.upper_updated_at IS NULL AND OLD.upper_session_id IS NULL
                AND OLD.after_updated_at IS NULL AND OLD.after_session_id IS NULL
                THEN 0 ELSE 1 END
             ELSE 1 END
        BEGIN SELECT RAISE(ABORT,'V119 target reclaim sweep is forward-only'); END;
        CREATE TRIGGER sandbox_reclaim_sweeps_v119_no_delete
        BEFORE DELETE ON sandbox_reclaim_sweeps
        BEGIN SELECT RAISE(ABORT,'V119 target reclaim sweep is retained'); END;

        CREATE TRIGGER sandbox_target_reclaim_intents_v119_identity_immutable
        BEFORE UPDATE ON sandbox_target_reclaim_intents
        WHEN NEW.schedule_id!=OLD.schedule_id
          OR NEW.custody_id!=OLD.custody_id OR NEW.generation!=OLD.generation
          OR NEW.allocation_id!=OLD.allocation_id OR NEW.bucket!=OLD.bucket
          OR NEW.slot_name!=OLD.slot_name OR NEW.payload_name!=OLD.payload_name
          OR NEW.expected_device!=OLD.expected_device OR NEW.expected_inode!=OLD.expected_inode
          OR NEW.prepared_at!=OLD.prepared_at
        BEGIN SELECT RAISE(ABORT,'V119 target reclaim intent identity is immutable'); END;

        CREATE TRIGGER sandbox_target_reclaim_intents_v119_forward_update
        BEFORE UPDATE ON sandbox_target_reclaim_intents
        WHEN NEW.row_version!=OLD.row_version+1 OR NEW.updated_at<OLD.updated_at
          OR NOT ((OLD.state='Prepared' AND NEW.state='Staged'
                   AND OLD.staged_at IS NULL AND NEW.staged_at IS NOT NULL
                   AND NEW.deleting_at IS NULL)
              OR (OLD.state='Staged' AND NEW.state='Deleting'
                   AND NEW.staged_at=OLD.staged_at AND OLD.deleting_at IS NULL
                   AND NEW.deleting_at IS NOT NULL))
        BEGIN SELECT RAISE(ABORT,'V119 target reclaim intent transition is not forward'); END;

        CREATE TRIGGER sandbox_target_reclaim_intents_v119_terminal_delete
        BEFORE DELETE ON sandbox_target_reclaim_intents
        WHEN NOT EXISTS (
            SELECT 1 FROM sandbox_target_reclaim_intent_events e
            WHERE e.schedule_id=OLD.schedule_id
              AND e.custody_id=OLD.custody_id AND e.generation=OLD.generation
              AND e.final_row_version=OLD.row_version
              AND ((OLD.state='Deleting' AND e.terminal_state='Completed')
                   OR (OLD.state='Prepared' AND e.terminal_state='Abandoned'))
        )
        BEGIN SELECT RAISE(ABORT,'V119 target reclaim intent requires terminal evidence'); END;

        CREATE TRIGGER sandbox_target_reclaim_intent_sweeps_v119_forward_update
        BEFORE UPDATE ON sandbox_target_reclaim_intent_sweeps
        WHEN NEW.sweep_id IS NOT OLD.sweep_id
          OR NEW.schema_version IS NOT OLD.schema_version
          OR NEW.cycle<OLD.cycle OR NEW.cycle>OLD.cycle+1
          OR NEW.updated_at<OLD.updated_at
          OR CASE
             WHEN NEW.cycle=OLD.cycle THEN CASE WHEN
                OLD.upper_schedule_id IS NOT NULL
                AND ((NEW.upper_schedule_id=OLD.upper_schedule_id
                      AND NEW.after_schedule_id IS NOT NULL
                      AND (OLD.after_schedule_id IS NULL
                           OR NEW.after_schedule_id>OLD.after_schedule_id))
                     OR (NEW.upper_schedule_id IS NULL
                         AND NEW.after_schedule_id IS NULL))
                THEN 0 ELSE 1 END
             WHEN NEW.cycle=OLD.cycle+1 THEN CASE WHEN
                OLD.upper_schedule_id IS NULL AND OLD.after_schedule_id IS NULL
                THEN 0 ELSE 1 END
             ELSE 1 END
        BEGIN SELECT RAISE(ABORT,'V119 target reclaim intent sweep is forward-only'); END;
        CREATE TRIGGER sandbox_target_reclaim_intent_sweeps_v119_no_delete
        BEFORE DELETE ON sandbox_target_reclaim_intent_sweeps
        BEGIN SELECT RAISE(ABORT,'V119 target reclaim intent sweep is retained'); END;

        CREATE TRIGGER sandbox_target_reclaim_intent_events_v119_exact_insert
        BEFORE INSERT ON sandbox_target_reclaim_intent_events
        WHEN NOT EXISTS (
            SELECT 1 FROM sandbox_target_reclaim_intents i
            WHERE i.schedule_id=NEW.schedule_id AND i.custody_id=NEW.custody_id
              AND i.generation=NEW.generation AND i.allocation_id=NEW.allocation_id
              AND i.bucket=NEW.bucket AND i.slot_name=NEW.slot_name
              AND i.payload_name=NEW.payload_name
              AND i.expected_device=NEW.expected_device
              AND i.expected_inode=NEW.expected_inode
              AND i.row_version=NEW.final_row_version
              AND ((i.state='Deleting' AND NEW.terminal_state='Completed')
                   OR (i.state='Prepared' AND NEW.terminal_state='Abandoned'))
        )
        BEGIN SELECT RAISE(ABORT,'V119 target reclaim terminal evidence identity mismatch'); END;

        CREATE TRIGGER sandbox_target_reclaim_intent_events_v119_no_update
        BEFORE UPDATE ON sandbox_target_reclaim_intent_events
        BEGIN SELECT RAISE(ABORT,'V119 target reclaim terminal evidence is immutable'); END;
        CREATE TRIGGER sandbox_target_reclaim_intent_events_v119_no_delete
        BEFORE DELETE ON sandbox_target_reclaim_intent_events
        BEGIN SELECT RAISE(ABORT,'V119 target reclaim terminal evidence is retained'); END;",
    )?;
    Ok(())
}

pub(crate) fn validate_v119_catalog(connection: &Connection) -> Result<()> {
    for (kind, name) in V119_CATALOG_OBJECTS {
        let count: i64 = connection.query_row(
            "SELECT count(*) FROM sqlite_master WHERE type=?1 AND name=?2 AND sql IS NOT NULL",
            params![kind, name],
            |row| row.get(0),
        )?;
        if count != 1 {
            return Err(DaemonError::Store(format!(
                "V119 target reclaim catalog missing {kind} {name}"
            )));
        }
    }
    let rows: i64 = connection.query_row(
        "SELECT count(*) FROM sandbox_reclaim_sweeps
         WHERE sweep_id=1 AND schema_version=1 AND cycle>=0",
        [],
        |row| row.get(0),
    )?;
    if rows != 1 {
        return Err(DaemonError::Store(format!(
            "V119 target reclaim singleton row mismatch: {rows}"
        )));
    }
    let intent_sweep_rows: i64 = connection.query_row(
        "SELECT count(*) FROM sandbox_target_reclaim_intent_sweeps
         WHERE sweep_id=1 AND schema_version=1 AND cycle>=0",
        [],
        |row| row.get(0),
    )?;
    if intent_sweep_rows != 1 {
        return Err(DaemonError::Store(format!(
            "V119 target reclaim intent singleton row mismatch: {intent_sweep_rows}"
        )));
    }
    Ok(())
}
// RSI-RELEASED-MIGRATION-END: v119-target-reclaim-sweep-catalog

#[cfg(test)]
// RSI-RELEASED-MIGRATION-BEGIN: target-reclaim-identity-events-migration
/// Provisional schema version of the identity-keyed terminal evidence rebuild
/// (#1035). The lander assigns the final number.
pub(crate) const TARGET_RECLAIM_IDENTITY_SCHEMA_VERSION: i32 = 141;

const IDENTITY_EVENTS_TABLE: &str = "sandbox_target_reclaim_intent_events";

/// The events table is rebuilt so that terminal evidence is unique per exact
/// target identity, not per custody generation. A continued and rebuilt target
/// keeps its custody generation but has a new device/inode, and its reclaim
/// must be able to record its own terminal event beside the earlier one.
/// `unique_identity` selects the identity-keyed shape; `false` restores the V119 shape
/// (used by the migration-chain fixtures to rewind).
pub(crate) fn rebuild_events_table_sql(unique_identity: bool) -> String {
    let unique = if unique_identity {
        "UNIQUE(custody_id,generation,expected_device,expected_inode)"
    } else {
        "UNIQUE(custody_id,generation)"
    };
    // The old table is set aside (its triggers and index dropped by name), the
    // final table is created under its final name so the stored catalog text is
    // the canonical statement, and the rows are copied across in event order.
    format!(
        "DROP TRIGGER sandbox_target_reclaim_intent_events_v119_exact_insert;
        DROP TRIGGER sandbox_target_reclaim_intent_events_v119_no_update;
        DROP TRIGGER sandbox_target_reclaim_intent_events_v119_no_delete;
        DROP INDEX idx_sandbox_target_reclaim_intent_events_identity_v119;
        ALTER TABLE {IDENTITY_EVENTS_TABLE} RENAME TO sandbox_target_reclaim_intent_events_old;
        CREATE TABLE sandbox_target_reclaim_intent_events (
            event_id INTEGER PRIMARY KEY AUTOINCREMENT,
            schedule_id INTEGER NOT NULL CHECK(schedule_id>0),
            custody_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(custody_id)),
            generation INTEGER NOT NULL CHECK(generation>0),
            allocation_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(allocation_id)),
            bucket INTEGER NOT NULL CHECK(bucket BETWEEN 0 AND 255),
            slot_name TEXT NOT NULL
                CHECK(slot_name='v3_' || custody_id || '_' || CAST(generation AS TEXT)),
            payload_name TEXT NOT NULL CHECK(payload_name='payload'),
            expected_device INTEGER NOT NULL CHECK(expected_device>=0),
            expected_inode INTEGER NOT NULL CHECK(expected_inode>0),
            terminal_state TEXT NOT NULL CHECK(terminal_state IN ('Completed','Abandoned')),
            reason TEXT NOT NULL CHECK(length(reason) BETWEEN 1 AND 96),
            final_row_version INTEGER NOT NULL CHECK(final_row_version>0),
            recorded_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(recorded_at)),
            UNIQUE(schedule_id),
            {unique}
        );
        INSERT INTO sandbox_target_reclaim_intent_events(
            event_id,schedule_id,custody_id,generation,allocation_id,bucket,slot_name,
            payload_name,expected_device,expected_inode,terminal_state,reason,
            final_row_version,recorded_at)
        SELECT event_id,schedule_id,custody_id,generation,allocation_id,bucket,slot_name,
               payload_name,expected_device,expected_inode,terminal_state,reason,
               final_row_version,recorded_at
        FROM sandbox_target_reclaim_intent_events_old ORDER BY event_id;
        DROP TABLE sandbox_target_reclaim_intent_events_old;
        CREATE INDEX idx_sandbox_target_reclaim_intent_events_identity_v119
            ON sandbox_target_reclaim_intent_events(custody_id,generation,event_id);
        CREATE TRIGGER sandbox_target_reclaim_intent_events_v119_exact_insert
        BEFORE INSERT ON sandbox_target_reclaim_intent_events
        WHEN NOT EXISTS (
            SELECT 1 FROM sandbox_target_reclaim_intents i
            WHERE i.schedule_id=NEW.schedule_id AND i.custody_id=NEW.custody_id
              AND i.generation=NEW.generation AND i.allocation_id=NEW.allocation_id
              AND i.bucket=NEW.bucket AND i.slot_name=NEW.slot_name
              AND i.payload_name=NEW.payload_name
              AND i.expected_device=NEW.expected_device
              AND i.expected_inode=NEW.expected_inode
              AND i.row_version=NEW.final_row_version
              AND ((i.state='Deleting' AND NEW.terminal_state='Completed')
                   OR (i.state='Prepared' AND NEW.terminal_state='Abandoned'))
        )
        BEGIN SELECT RAISE(ABORT,'V119 target reclaim terminal evidence identity mismatch'); END;
        CREATE TRIGGER sandbox_target_reclaim_intent_events_v119_no_update
        BEFORE UPDATE ON sandbox_target_reclaim_intent_events
        BEGIN SELECT RAISE(ABORT,'V119 target reclaim terminal evidence is immutable'); END;
        CREATE TRIGGER sandbox_target_reclaim_intent_events_v119_no_delete
        BEFORE DELETE ON sandbox_target_reclaim_intent_events
        BEGIN SELECT RAISE(ABORT,'V119 target reclaim terminal evidence is retained'); END;"
    )
}

pub(crate) fn apply_identity_events_migration(store: &Store, version: i32) -> Result<()> {
    // The intents table's terminal-delete trigger names the events table, so
    // RENAME must not rewrite or reject trigger references while the table is
    // briefly absent.
    store.conn.execute_batch("PRAGMA legacy_alter_table=ON;")?;
    let outcome = (|| -> Result<()> {
        let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
        let prior: i32 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if prior != version - 1 {
            return Err(DaemonError::Store(format!(
                "target reclaim identity evidence requires V{}, found V{prior}",
                version - 1
            )));
        }
        tx.execute_batch(&rebuild_events_table_sql(true))?;
        tx.pragma_update(None, "user_version", version)?;
        tx.commit()?;
        Ok(())
    })();
    let restored = store.conn.execute_batch("PRAGMA legacy_alter_table=OFF;");
    outcome?;
    restored?;
    Ok(())
}
// RSI-RELEASED-MIGRATION-END: target-reclaim-identity-events-migration

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TargetReclaimSweepV119MigrationFault {
    AfterPreflight,
    AfterTableAndRow,
    AfterIndexes,
    AfterTriggers,
    AfterChecks,
    AfterUserVersion,
    BeforeCommit,
}

#[cfg(test)]
impl TargetReclaimSweepV119MigrationFault {
    const ALL: [Self; 7] = [
        Self::AfterPreflight,
        Self::AfterTableAndRow,
        Self::AfterIndexes,
        Self::AfterTriggers,
        Self::AfterChecks,
        Self::AfterUserVersion,
        Self::BeforeCommit,
    ];
}

#[cfg(any(test, feature = "test-seam"))]
thread_local! {
    static MIGRATION_FAULT: std::cell::Cell<Option<TargetReclaimSweepV119MigrationFault>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn fail_next_v119_migration(fault: TargetReclaimSweepV119MigrationFault) {
    MIGRATION_FAULT.with(|slot| slot.set(Some(fault)));
}

#[cfg(any(test, feature = "test-seam"))]
pub(crate) fn migration_fault(fault: TargetReclaimSweepV119MigrationFault) -> Result<()> {
    let injected = MIGRATION_FAULT.with(|slot| {
        if slot.get() == Some(fault) {
            slot.set(None);
            true
        } else {
            false
        }
    });
    if injected {
        return Err(DaemonError::Store(format!(
            "injected V119 target reclaim migration fault: {fault:?}"
        )));
    }
    Ok(())
}

#[cfg(not(any(test, feature = "test-seam")))]
pub(crate) fn migration_fault(_: TargetReclaimSweepV119MigrationFault) -> Result<()> {
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TargetReclaimIntentState {
    Prepared,
    Staged,
    Deleting,
}

impl TargetReclaimIntentState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Prepared => "Prepared",
            Self::Staged => "Staged",
            Self::Deleting => "Deleting",
        }
    }

    fn parse(value: &str) -> rusqlite::Result<Self> {
        match value {
            "Prepared" => Ok(Self::Prepared),
            "Staged" => Ok(Self::Staged),
            "Deleting" => Ok(Self::Deleting),
            _ => Err(rusqlite::Error::InvalidQuery),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TargetReclaimIntent {
    pub schedule_id: u64,
    pub custody_id: Uuid,
    pub generation: u64,
    pub allocation_id: Uuid,
    pub bucket: u8,
    pub slot_name: String,
    pub expected_device: u64,
    pub expected_inode: u64,
    pub state: TargetReclaimIntentState,
    pub row_version: u64,
    /// When the intent was prepared. The target it names existed before this
    /// instant, so a directory born later is never that target; recovery uses
    /// it to recognise the target after a remount renumbers its device (#6867).
    pub prepared_at: chrono::DateTime<Utc>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TargetReclaimIntentCounts {
    pub prepared: u32,
    pub staged: u32,
    pub deleting: u32,
    pub completed: u32,
    pub abandoned: u32,
}

/// Active intents whose last state change is older than a cutoff (#2731).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TargetReclaimStuckIntents {
    pub prepared: u32,
    pub staged: u32,
    pub deleting: u32,
    /// `updated_at` of the oldest stuck intent (RFC3339, nanoseconds).
    pub oldest_updated_at: Option<String>,
}

impl TargetReclaimStuckIntents {
    pub fn is_empty(&self) -> bool {
        self.prepared == 0 && self.staged == 0 && self.deleting == 0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TargetReclaimIntentTerminalState {
    Completed,
    Abandoned,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TargetReclaimIntentEvent {
    pub schedule_id: u64,
    pub custody_id: Uuid,
    pub generation: u64,
    pub allocation_id: Uuid,
    pub bucket: u8,
    pub slot_name: String,
    pub expected_device: u64,
    pub expected_inode: u64,
    pub terminal_state: TargetReclaimIntentTerminalState,
    /// When the terminal event was durably recorded. A target directory born
    /// after this instant cannot be the target the event settled (#1040).
    pub recorded_at: chrono::DateTime<Utc>,
}

/// Flag bit marking a store device value that carries a target epoch.
const TARGET_EPOCH_FLAG: u64 = 1 << 62;
const TARGET_EPOCH_SHIFT: u32 = 32;
const TARGET_EPOCH_MASK: u64 = (1 << 30) - 1;
/// The largest epoch a store device value can carry.
pub(crate) const TARGET_EPOCH_MAX: u32 = TARGET_EPOCH_MASK as u32;

/// The device value the store keys reclaim evidence by. Epoch 0 is the raw
/// filesystem device. A later target that reuses the device and inode of a
/// reclaimed one (ext4 recycles freed inodes) is keyed under a higher epoch, so
/// its own intent and terminal evidence cannot collide with the earlier
/// target's (#1040). Only devices below 2^32 (every Linux `st_dev`) can carry
/// an epoch; `None` means the epoch is not representable.
pub(crate) fn store_target_device(device: u64, epoch: u32) -> Option<u64> {
    if epoch == 0 {
        return Some(device);
    }
    if device >> TARGET_EPOCH_SHIFT != 0 || u64::from(epoch) > TARGET_EPOCH_MASK {
        return None;
    }
    Some(TARGET_EPOCH_FLAG | (u64::from(epoch) << TARGET_EPOCH_SHIFT) | device)
}

/// Split a store device value into the raw filesystem device and its epoch.
pub fn split_store_target_device(store_device: u64) -> (u64, u32) {
    if store_device & TARGET_EPOCH_FLAG == 0 {
        return (store_device, 0);
    }
    (
        store_device & u64::from(u32::MAX),
        ((store_device >> TARGET_EPOCH_SHIFT) & TARGET_EPOCH_MASK) as u32,
    )
}

/// Whether retained terminal evidence for a (device, inode) belongs to an
/// earlier target than the directory now open at that identity (#1040).
///
/// A recreated `target/` can reuse the reclaimed directory's device and inode
/// but never its birth time. A completed reclaim removed its source, so a target
/// that exists at a completed identity is a new one; without a birth time the
/// answer fails toward reclaiming. Abandoned evidence left its target in place,
/// so it is only superseded by a provably newer directory.
pub(crate) fn terminal_evidence_is_for_earlier_target(
    event: &TargetReclaimIntentEvent,
    birth: Option<chrono::DateTime<Utc>>,
) -> bool {
    match (event.terminal_state, birth) {
        (_, Some(birth)) => birth > event.recorded_at,
        (TargetReclaimIntentTerminalState::Completed, None) => true,
        (TargetReclaimIntentTerminalState::Abandoned, None) => false,
    }
}

/// The next identity epoch to probe. The first jump is derived from the birth
/// time so a rebuilt target lands on a stable, distinct epoch; without one, or
/// on a collision, epochs advance one at a time.
pub(crate) fn next_target_epoch(epoch: u32, birth: Option<chrono::DateTime<Utc>>) -> u32 {
    if epoch > 0 {
        return epoch.saturating_add(1);
    }
    let span = u64::from(TARGET_EPOCH_MAX);
    birth
        .and_then(|birth| birth.timestamp_nanos_opt())
        .map_or(1, |nanos| 1 + (nanos as u64 % span) as u32)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PrepareTargetReclaimIntentResult {
    Active(TargetReclaimIntent),
    Terminal(TargetReclaimIntentEvent),
    SuccessorReservationPending,
}

#[cfg(test)]
impl PrepareTargetReclaimIntentResult {
    fn active(self) -> TargetReclaimIntent {
        match self {
            Self::Active(intent) => intent,
            Self::Terminal(_) | Self::SuccessorReservationPending => {
                panic!("new target reclaim fixture was not prepared")
            }
        }
    }
}

impl TargetReclaimIntentTerminalState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "Completed",
            Self::Abandoned => "Abandoned",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TargetReclaimIntentSweepEvidence {
    pub cycle_before: u64,
    pub cycle_after: u64,
    pub cursor_before: Option<u64>,
    pub cursor_after: Option<u64>,
    pub upper_bound: Option<u64>,
    pub page_key_digest: String,
    pub reserved: bool,
    pub wrapped: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TargetReclaimIntentSweepPage {
    pub intents: Vec<TargetReclaimIntent>,
    pub has_more: bool,
    pub evidence: TargetReclaimIntentSweepEvidence,
}

pub fn target_reclaim_bucket(custody_id: Uuid, generation: u64) -> u8 {
    let mut digest = Sha256::new();
    digest.update(b"rsi.target-reclaim-bucket.v3\0");
    digest.update(custody_id.as_bytes());
    digest.update(generation.to_be_bytes());
    digest.finalize()[0]
}

pub fn target_reclaim_slot_name(custody_id: Uuid, generation: u64) -> String {
    format!("v3_{custody_id}_{generation}")
}

impl Store {
    /// Queue a durable owning-manager notice for a staged cache and record an
    /// incomplete one as friction. `pending` is `None` for a completed removal
    /// and the reason the removal stopped otherwise. A completed removal is
    /// expected reclamation, not friction, and so is a removal that stopped on
    /// a per-pass budget (`resumes_next_pass`): its intent stays durable and
    /// the next pass's intent sweep finishes it (#222; a sweep that never
    /// does is reported as a stuck intent after an hour). No paths or process
    /// command lines enter friction telemetry.
    pub fn record_target_reclaim_notice(
        &self,
        session_id: Uuid,
        custody_id: Uuid,
        generation: u64,
        bytes: u64,
        pending: Option<rsi_common::sandbox_storage::SandboxBuildCacheReclaimSkipReason>,
    ) -> Result<Option<Uuid>> {
        use rsi_common::friction::{FrictionKind, NewFrictionEventV1};
        let session = self.get_session(session_id)?;
        let project = session.and_then(|session| session.project_id);
        let outcome = if pending.is_some() {
            "pending"
        } else {
            "removed"
        };
        if let Some(reason) = pending
            && !reason.resumes_next_pass()
        {
            self.record_friction_event(
                &NewFrictionEventV1::new(
                    FrictionKind::SandboxTargetReclaim,
                    &["pending", reason.as_str()],
                )
                .session(Some(session_id))
                .evidence("custody", custody_id),
            )?;
        }
        let Some(project) = project else {
            return Ok(None);
        };
        let Some(config) = self.get_harness_manager_notice_config(project)? else {
            return Ok(None);
        };
        if config.current_session_id.is_none() || config.is_revoked() {
            return Ok(None);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let version = super::harness_manager_v2::now();
        let subject = format!("{SANDBOX_TARGET_RECLAIM_SUBJECT_PREFIX}{custody_id}");
        let (job_id, _, _) = self.manager_action_watch_identity(&config);
        self.ensure_manager_action_watch(&config, &version)?; // sql-dynamic-ok: watch identity, not SQL
        self.conn.execute(
            "INSERT INTO harness_manager_notices
             (id,job_id,project_id,manager_session_id,scope_version,epic_id,direction,
              source_session_id,recipient_session_id,kind,subject_id,subject_version,
              state_json,recorded_at,queued_at)
             VALUES(?1,?2,?3,?4,?5,NULL,'to_manager',?6,?4,'ledger_change',?7,?8,?9,?8,?8)",
            params![
                Uuid::new_v4().to_string(),
                job_id.to_string(),
                project.to_string(),
                config.manager_session_id.to_string(),
                config.row_version,
                session_id.to_string(),
                subject,
                version,
                serde_json::to_string(&serde_json::json!({
                    "record_kind": "sandbox_target_reclaim", "session_id": session_id,
                    "custody_id": custody_id, "generation": generation,
                    "bytes": bytes, "outcome": outcome,
                    "pending_reason": pending.map(|reason| reason.as_str()),
                }))?
            ],
        )?;
        self.refresh_manager_notice_job(job_id)?;
        tx.commit()?;
        Ok(Some(job_id))
    }

    pub fn target_reclaim_intent(
        &self,
        custody_id: Uuid,
        generation: u64,
    ) -> Result<Option<TargetReclaimIntent>> {
        load_target_reclaim_intent(&self.conn, custody_id, generation)
    }

    #[cfg(test)]
    pub(crate) fn prepared_target_reclaim_owner(
        &self,
        intent: &TargetReclaimIntent,
    ) -> Result<Option<Uuid>> {
        if intent.state != TargetReclaimIntentState::Prepared {
            return Ok(None);
        }
        self.conn
            .query_row(
                "SELECT s.id
                 FROM sandbox_custody_roots r
                 JOIN sessions s ON s.id=r.owner_session_id
                   AND s.sandbox_custody_id=r.custody_id
                 WHERE r.custody_id=?1 AND r.generation=?2 AND r.allocation_id=?3
                   AND r.state='live' AND r.validation_state='verified'
                   AND r.validated_generation=r.generation
                   AND r.reserved_effects=0 AND r.active_effects=0
                   AND s.status IN ('Completed','Failed','Interrupted','Archived','Deleted')
                   AND s.working_dir=r.canonical_repo_dir
                   AND s.sandbox_kind='GitWorktree'
                   AND s.sandbox_root=r.sandbox_root
                   AND s.sandbox_branch=r.sandbox_branch
                   AND s.sandbox_cleanup_state='Live'",
                params![
                    intent.custody_id.to_string(),
                    sqlite_u64(intent.generation, "target reclaim generation")?,
                    intent.allocation_id.to_string(),
                ],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .map(|value| {
                Uuid::parse_str(&value)
                    .map_err(|_| DaemonError::Store("target reclaim owner UUID is invalid".into()))
            })
            .transpose()
    }

    pub fn prepare_target_reclaim_intent(
        &self,
        custody_id: Uuid,
        generation: u64,
        expected_device: u64,
        expected_inode: u64,
    ) -> Result<PrepareTargetReclaimIntentResult> {
        if generation == 0 || expected_inode == 0 {
            return Err(DaemonError::InvalidParam(
                "target reclaim intent identity is invalid".into(),
            ));
        }
        let expected_device = i64::try_from(expected_device)
            .map_err(|_| DaemonError::Store("target reclaim device exceeds SQLite".into()))?;
        let expected_inode = i64::try_from(expected_inode)
            .map_err(|_| DaemonError::Store("target reclaim inode exceeds SQLite".into()))?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        if let Some(event) = load_target_reclaim_intent_event(
            &tx,
            custody_id,
            generation,
            expected_device,
            expected_inode,
        )? {
            tx.commit()?;
            return Ok(PrepareTargetReclaimIntentResult::Terminal(event));
        }
        if self.target_reclaim_has_live_consumer(custody_id, generation)? {
            return Err(DaemonError::Store(
                "target reclaim prepare has a live consumer".into(),
            ));
        }
        let allocation_id = tx
            .query_row(
                "SELECT r.allocation_id
                 FROM sandbox_custody_roots r
                 JOIN sessions s ON s.id=r.owner_session_id
                   AND s.sandbox_custody_id=r.custody_id
                 WHERE r.custody_id=?1 AND r.generation=?2 AND r.state='live'
                   AND r.validation_state='verified'
                   AND r.validated_generation=r.generation
                   AND r.reserved_effects=0 AND r.active_effects=0
                   AND s.status IN ('Completed','Failed','Interrupted','Archived','Deleted')
                   AND s.sandbox_cleanup_state='Live'",
                params![
                    custody_id.to_string(),
                    sqlite_u64(generation, "target reclaim generation")?
                ],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .ok_or_else(|| {
                DaemonError::Store("target reclaim prepare lost custody fence".into())
            })?;
        let allocation_id = Uuid::parse_str(&allocation_id)
            .map_err(|_| DaemonError::Store("target reclaim allocation UUID is invalid".into()))?;
        // A retry or rotation can persist a Starting successor before custody
        // bind. Its reservation wins over a later reclaim gate in this same
        // SQLite writer order, so bind cannot strand an admitted successor.
        let successor_pending: bool = tx.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM sandbox_custody_roots r
                JOIN sessions child ON child.continued_from=r.owner_session_id
                WHERE r.custody_id=?1 AND r.generation=?2
                  AND child.status='Starting' AND child.sandbox_custody_id IS NULL
                  AND child.sandbox_kind='GitWorktree'
                  AND child.sandbox_root=r.sandbox_root
                  AND child.sandbox_branch=r.sandbox_branch
                  AND child.sandbox_cleanup_state='Live'
            )",
            params![
                custody_id.to_string(),
                sqlite_u64(generation, "target reclaim generation")?
            ],
            |row| row.get(0),
        )?;
        if successor_pending {
            tx.commit()?;
            return Ok(PrepareTargetReclaimIntentResult::SuccessorReservationPending);
        }
        let bucket = target_reclaim_bucket(custody_id, generation);
        let slot_name = target_reclaim_slot_name(custody_id, generation);
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        tx.execute(
            "INSERT OR IGNORE INTO sandbox_target_reclaim_intents(
                custody_id,generation,allocation_id,bucket,slot_name,payload_name,
                expected_device,expected_inode,state,row_version,prepared_at,staged_at,
                deleting_at,updated_at)
             VALUES(?1,?2,?3,?4,?5,'payload',?6,?7,'Prepared',1,?8,NULL,NULL,?8)",
            params![
                custody_id.to_string(),
                sqlite_u64(generation, "target reclaim generation")?,
                allocation_id.to_string(),
                i64::from(bucket),
                slot_name,
                expected_device,
                expected_inode,
                now,
            ],
        )?;
        let intent = load_target_reclaim_intent(&tx, custody_id, generation)?
            .ok_or_else(|| DaemonError::Store("target reclaim intent insert was lost".into()))?;
        if intent.allocation_id != allocation_id
            || intent.bucket != bucket
            || intent.slot_name != target_reclaim_slot_name(custody_id, generation)
            || intent.expected_device != expected_device as u64
            || intent.expected_inode != expected_inode as u64
        {
            return Err(DaemonError::Store(
                "target reclaim intent identity conflicts with durable row".into(),
            ));
        }
        tx.commit()?;
        Ok(PrepareTargetReclaimIntentResult::Active(intent))
    }

    pub fn mark_target_reclaim_staged(
        &self,
        intent: &TargetReclaimIntent,
    ) -> Result<TargetReclaimIntent> {
        advance_target_reclaim_intent(
            &self.conn,
            intent,
            TargetReclaimIntentState::Prepared,
            TargetReclaimIntentState::Staged,
        )
    }

    pub fn mark_target_reclaim_deleting(
        &self,
        intent: &TargetReclaimIntent,
    ) -> Result<TargetReclaimIntent> {
        advance_target_reclaim_intent(
            &self.conn,
            intent,
            TargetReclaimIntentState::Staged,
            TargetReclaimIntentState::Deleting,
        )
    }

    pub fn complete_target_reclaim_intent(&self, intent: &TargetReclaimIntent) -> Result<()> {
        settle_target_reclaim_intent(
            &self.conn,
            intent,
            TargetReclaimIntentState::Deleting,
            TargetReclaimIntentTerminalState::Completed,
            "durable_namespace_absent",
        )
    }

    pub fn abandon_target_reclaim_intent(
        &self,
        intent: &TargetReclaimIntent,
        reason: &'static str,
    ) -> Result<()> {
        if reason.is_empty() || reason.len() > 96 || !reason.is_ascii() {
            return Err(DaemonError::InvalidParam(
                "target reclaim abandonment reason is invalid".into(),
            ));
        }
        settle_target_reclaim_intent(
            &self.conn,
            intent,
            TargetReclaimIntentState::Prepared,
            TargetReclaimIntentTerminalState::Abandoned,
            reason,
        )
    }

    pub fn reserve_target_reclaim_intent_page(
        &self,
        limit: u32,
    ) -> Result<TargetReclaimIntentSweepPage> {
        validate_limit(limit)?;
        with_sweep_busy_timeout(&self.conn, || {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            let state = load_intent_sweep_state(&tx)?;
            let selected = select_intent_page(&tx, &state, limit, true)?;
            persist_intent_selection(&tx, &selected)?;
            tx.commit()?;
            Ok(selected.page)
        })
    }

    pub fn preview_target_reclaim_intent_page(
        &self,
        limit: u32,
    ) -> Result<TargetReclaimIntentSweepPage> {
        validate_limit(limit)?;
        with_sweep_busy_timeout(&self.conn, || {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
            let state = load_intent_sweep_state(&tx)?;
            let page = select_intent_page(&tx, &state, limit, false)?.page;
            tx.commit()?;
            Ok(page)
        })
    }

    /// Read a fair page of gates for the prompt recovery loop. Recovery
    /// revalidates each row before touching the filesystem, so this cursor
    /// is deliberately advisory and does not mutate the durable sweep.
    pub fn prepared_target_reclaim_intent_page(
        &self,
        after: u64,
        limit: u32,
    ) -> Result<Vec<TargetReclaimIntent>> {
        validate_limit(limit)?;
        let read = |after: u64| -> Result<Vec<TargetReclaimIntent>> {
            let mut statement = self.conn.prepare(
                "SELECT schedule_id,custody_id,generation,allocation_id,bucket,slot_name,
                        expected_device,expected_inode,state,row_version,prepared_at
                 FROM sandbox_target_reclaim_intents
                 WHERE state='Prepared' AND schedule_id>?1
                 ORDER BY schedule_id ASC LIMIT ?2",
            )?;
            statement
                .query_map(
                    params![
                        sqlite_u64(after, "target reclaim schedule ID")?,
                        i64::from(limit)
                    ],
                    decode_target_reclaim_intent,
                )?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Into::into)
        };
        let page = read(after)?;
        if page.is_empty() && after != 0 {
            read(0)
        } else {
            Ok(page)
        }
    }

    /// Active intents not changed since `cutoff` (an RFC3339-nanosecond time),
    /// per state, with the oldest `updated_at`. The residue the sweep neither
    /// completed nor abandoned (#2731).
    pub fn target_reclaim_intents_stuck_since(
        &self,
        cutoff: &str,
    ) -> Result<TargetReclaimStuckIntents> {
        let count = |row: &rusqlite::Row<'_>, index: usize| -> rusqlite::Result<u32> {
            u32::try_from(row.get::<_, i64>(index)?).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    index,
                    rusqlite::types::Type::Integer,
                    Box::new(error),
                )
            })
        };
        self.conn
            .query_row(
                "SELECT
                    coalesce(sum(state='Prepared'),0),
                    coalesce(sum(state='Staged'),0),
                    coalesce(sum(state='Deleting'),0),
                    min(updated_at)
                 FROM sandbox_target_reclaim_intents WHERE updated_at<?1",
                params![cutoff],
                |row| {
                    Ok(TargetReclaimStuckIntents {
                        prepared: count(row, 0)?,
                        staged: count(row, 1)?,
                        deleting: count(row, 2)?,
                        oldest_updated_at: row.get(3)?,
                    })
                },
            )
            .map_err(Into::into)
    }

    pub fn target_reclaim_intent_counts(&self) -> Result<TargetReclaimIntentCounts> {
        self.conn
            .query_row(
                "SELECT
                    (SELECT count(*) FROM sandbox_target_reclaim_intents WHERE state='Prepared'),
                    (SELECT count(*) FROM sandbox_target_reclaim_intents WHERE state='Staged'),
                    (SELECT count(*) FROM sandbox_target_reclaim_intents WHERE state='Deleting'),
                    (SELECT count(*) FROM sandbox_target_reclaim_intent_events
                     WHERE terminal_state='Completed'),
                    (SELECT count(*) FROM sandbox_target_reclaim_intent_events
                     WHERE terminal_state='Abandoned')",
                [],
                |row| {
                    Ok(TargetReclaimIntentCounts {
                        prepared: u32::try_from(row.get::<_, i64>(0)?).map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                0,
                                rusqlite::types::Type::Integer,
                                Box::new(error),
                            )
                        })?,
                        staged: u32::try_from(row.get::<_, i64>(1)?).map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                1,
                                rusqlite::types::Type::Integer,
                                Box::new(error),
                            )
                        })?,
                        deleting: u32::try_from(row.get::<_, i64>(2)?).map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                2,
                                rusqlite::types::Type::Integer,
                                Box::new(error),
                            )
                        })?,
                        completed: u32::try_from(row.get::<_, i64>(3)?).map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                3,
                                rusqlite::types::Type::Integer,
                                Box::new(error),
                            )
                        })?,
                        abandoned: u32::try_from(row.get::<_, i64>(4)?).map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                4,
                                rusqlite::types::Type::Integer,
                                Box::new(error),
                            )
                        })?,
                    })
                },
            )
            .map_err(Into::into)
    }
}

fn advance_target_reclaim_intent(
    connection: &Connection,
    intent: &TargetReclaimIntent,
    expected: TargetReclaimIntentState,
    next: TargetReclaimIntentState,
) -> Result<TargetReclaimIntent> {
    if intent.state != expected {
        return Err(DaemonError::Store(
            "target reclaim intent has unexpected source state".into(),
        ));
    }
    let tx = Transaction::new_unchecked(connection, TransactionBehavior::Immediate)?;
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
    let transition_column = match next {
        TargetReclaimIntentState::Staged => "staged_at",
        TargetReclaimIntentState::Deleting => "deleting_at",
        TargetReclaimIntentState::Prepared => {
            return Err(DaemonError::Store(
                "target reclaim intent cannot transition backward".into(),
            ));
        }
    };
    let sql = format!(
        "UPDATE sandbox_target_reclaim_intents
         SET state=?4,row_version=row_version+1,
             {transition_column}=CASE WHEN updated_at>?5 THEN updated_at ELSE ?5 END,
             updated_at=CASE WHEN updated_at>?5 THEN updated_at ELSE ?5 END
         WHERE custody_id=?1 AND generation=?2 AND state=?3 AND row_version=?6"
    );
    let changed = tx.execute(
        &sql,
        params![
            intent.custody_id.to_string(),
            sqlite_u64(intent.generation, "target reclaim generation")?,
            expected.as_str(),
            next.as_str(),
            now,
            sqlite_u64(intent.row_version, "target reclaim row version")?,
        ],
    )?;
    if changed != 1 {
        return Err(DaemonError::Store(
            "target reclaim intent transition lost row-version fence".into(),
        ));
    }
    let advanced = load_target_reclaim_intent(&tx, intent.custody_id, intent.generation)?
        .ok_or_else(|| DaemonError::Store("target reclaim intent disappeared".into()))?;
    tx.commit()?;
    Ok(advanced)
}

fn settle_target_reclaim_intent(
    connection: &Connection,
    intent: &TargetReclaimIntent,
    expected: TargetReclaimIntentState,
    terminal: TargetReclaimIntentTerminalState,
    reason: &str,
) -> Result<()> {
    if intent.state != expected {
        return Err(DaemonError::Store(
            "target reclaim settlement has unexpected source state".into(),
        ));
    }
    let tx = Transaction::new_unchecked(connection, TransactionBehavior::Immediate)?;
    let current = load_target_reclaim_intent(&tx, intent.custody_id, intent.generation)?;
    if current.as_ref() != Some(intent) {
        return Err(DaemonError::Store(
            "target reclaim settlement lost row-version fence".into(),
        ));
    }
    tx.execute(
        "INSERT INTO sandbox_target_reclaim_intent_events(
            schedule_id,custody_id,generation,allocation_id,bucket,slot_name,payload_name,
            expected_device,expected_inode,terminal_state,reason,final_row_version,recorded_at)
         VALUES(?1,?2,?3,?4,?5,?6,'payload',?7,?8,?9,?10,?11,?12)",
        params![
            sqlite_u64(intent.schedule_id, "target reclaim schedule ID")?,
            intent.custody_id.to_string(),
            sqlite_u64(intent.generation, "target reclaim generation")?,
            intent.allocation_id.to_string(),
            i64::from(intent.bucket),
            intent.slot_name,
            i64::try_from(intent.expected_device)
                .map_err(|_| DaemonError::Store("target reclaim device exceeds SQLite".into()))?,
            i64::try_from(intent.expected_inode)
                .map_err(|_| DaemonError::Store("target reclaim inode exceeds SQLite".into()))?,
            terminal.as_str(),
            reason,
            sqlite_u64(intent.row_version, "target reclaim row version")?,
            Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
        ],
    )?;
    let changed = tx.execute(
        "DELETE FROM sandbox_target_reclaim_intents
         WHERE schedule_id=?1 AND custody_id=?2 AND generation=?3
           AND state=?4 AND row_version=?5",
        params![
            sqlite_u64(intent.schedule_id, "target reclaim schedule ID")?,
            intent.custody_id.to_string(),
            sqlite_u64(intent.generation, "target reclaim generation")?,
            expected.as_str(),
            sqlite_u64(intent.row_version, "target reclaim row version")?,
        ],
    )?;
    if changed != 1 {
        return Err(DaemonError::Store(
            "target reclaim settlement lost row-version fence".into(),
        ));
    }
    tx.commit()?;
    Ok(())
}

/// Terminal evidence is keyed by the exact target identity. A later target at
/// the same custody generation (continue + rebuild) has a different device or
/// inode and so has no evidence yet: it gets its own intent (#1035).
fn load_target_reclaim_intent_event(
    connection: &Connection,
    custody_id: Uuid,
    generation: u64,
    expected_device: i64,
    expected_inode: i64,
) -> Result<Option<TargetReclaimIntentEvent>> {
    connection
        .query_row(
            "SELECT schedule_id,custody_id,generation,allocation_id,bucket,slot_name,
                    expected_device,expected_inode,terminal_state,recorded_at
             FROM sandbox_target_reclaim_intent_events
             WHERE custody_id=?1 AND generation=?2
               AND expected_device=?3 AND expected_inode=?4",
            params![
                custody_id.to_string(),
                sqlite_u64(generation, "target reclaim generation")?,
                expected_device,
                expected_inode,
            ],
            decode_target_reclaim_intent_event,
        )
        .optional()
        .map_err(Into::into)
}

struct DecodedTargetReclaimIdentity {
    schedule_id: u64,
    custody_id: Uuid,
    generation: u64,
    allocation_id: Uuid,
    bucket: u8,
    slot_name: String,
    expected_device: u64,
    expected_inode: u64,
}

fn decode_target_reclaim_identity(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<DecodedTargetReclaimIdentity> {
    let uuid = |column, value: String| {
        Uuid::parse_str(&value).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                column,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })
    };
    let identity = DecodedTargetReclaimIdentity {
        schedule_id: u64::try_from(row.get::<_, i64>(0)?).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Integer,
                Box::new(error),
            )
        })?,
        custody_id: uuid(1, row.get(1)?)?,
        generation: u64::try_from(row.get::<_, i64>(2)?).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                2,
                rusqlite::types::Type::Integer,
                Box::new(error),
            )
        })?,
        allocation_id: uuid(3, row.get(3)?)?,
        bucket: u8::try_from(row.get::<_, i64>(4)?).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                4,
                rusqlite::types::Type::Integer,
                Box::new(error),
            )
        })?,
        slot_name: row.get(5)?,
        expected_device: u64::try_from(row.get::<_, i64>(6)?).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                6,
                rusqlite::types::Type::Integer,
                Box::new(error),
            )
        })?,
        expected_inode: u64::try_from(row.get::<_, i64>(7)?).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                7,
                rusqlite::types::Type::Integer,
                Box::new(error),
            )
        })?,
    };
    if identity.bucket != target_reclaim_bucket(identity.custody_id, identity.generation)
        || identity.slot_name != target_reclaim_slot_name(identity.custody_id, identity.generation)
    {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(identity)
}

fn decode_target_reclaim_intent_event(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<TargetReclaimIntentEvent> {
    let active = decode_target_reclaim_identity(row)?;
    let terminal_state = match row.get::<_, String>(8)?.as_str() {
        "Completed" => TargetReclaimIntentTerminalState::Completed,
        "Abandoned" => TargetReclaimIntentTerminalState::Abandoned,
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    Ok(TargetReclaimIntentEvent {
        schedule_id: active.schedule_id,
        custody_id: active.custody_id,
        generation: active.generation,
        allocation_id: active.allocation_id,
        bucket: active.bucket,
        slot_name: active.slot_name,
        expected_device: active.expected_device,
        expected_inode: active.expected_inode,
        terminal_state,
        recorded_at: chrono::DateTime::parse_from_rfc3339(&row.get::<_, String>(9)?)
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    9,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?
            .with_timezone(&Utc),
    })
}

fn sqlite_u64(value: u64, label: &str) -> Result<i64> {
    i64::try_from(value).map_err(|_| DaemonError::Store(format!("{label} exceeds SQLite")))
}

fn load_target_reclaim_intent(
    connection: &Connection,
    custody_id: Uuid,
    generation: u64,
) -> Result<Option<TargetReclaimIntent>> {
    connection
        .query_row(
            "SELECT schedule_id,custody_id,generation,allocation_id,bucket,slot_name,
                    expected_device,expected_inode,state,row_version,prepared_at
             FROM sandbox_target_reclaim_intents
             WHERE custody_id=?1 AND generation=?2",
            params![
                custody_id.to_string(),
                sqlite_u64(generation, "target reclaim generation")?
            ],
            decode_target_reclaim_intent,
        )
        .optional()
        .map_err(Into::into)
}

fn decode_target_reclaim_intent(row: &rusqlite::Row<'_>) -> rusqlite::Result<TargetReclaimIntent> {
    let identity = decode_target_reclaim_identity(row)?;
    Ok(TargetReclaimIntent {
        schedule_id: identity.schedule_id,
        custody_id: identity.custody_id,
        generation: identity.generation,
        allocation_id: identity.allocation_id,
        bucket: identity.bucket,
        slot_name: identity.slot_name,
        expected_device: identity.expected_device,
        expected_inode: identity.expected_inode,
        state: TargetReclaimIntentState::parse(&row.get::<_, String>(8)?)?,
        row_version: u64::try_from(row.get::<_, i64>(9)?).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                9,
                rusqlite::types::Type::Integer,
                Box::new(error),
            )
        })?,
        prepared_at: chrono::DateTime::parse_from_rfc3339(&row.get::<_, String>(10)?)
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    10,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?
            .with_timezone(&Utc),
    })
}

#[derive(Clone, Copy, Debug)]
struct IntentSweepState {
    cycle: u64,
    after: Option<u64>,
    upper: Option<u64>,
}

struct SelectedIntentPage {
    page: TargetReclaimIntentSweepPage,
    persisted_cycle: u64,
    persisted_after: Option<u64>,
    persisted_upper: Option<u64>,
}

fn load_intent_sweep_state(connection: &Connection) -> Result<IntentSweepState> {
    connection
        .query_row(
            "SELECT cycle,after_schedule_id,upper_schedule_id
             FROM sandbox_target_reclaim_intent_sweeps
             WHERE sweep_id=1 AND schema_version=1",
            [],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| DaemonError::Store("V119 target reclaim intent sweep row is missing".into()))
        .and_then(|(cycle, after, upper)| {
            Ok(IntentSweepState {
                cycle: u64::try_from(cycle).map_err(|_| {
                    DaemonError::Store("V119 target reclaim intent cycle is negative".into())
                })?,
                after: after
                    .map(u64::try_from)
                    .transpose()
                    .map_err(|_| DaemonError::Store("invalid intent sweep cursor".into()))?,
                upper: upper
                    .map(u64::try_from)
                    .transpose()
                    .map_err(|_| DaemonError::Store("invalid intent sweep upper bound".into()))?,
            })
        })
}

fn select_intent_page(
    connection: &Connection,
    state: &IntentSweepState,
    limit: u32,
    reserved: bool,
) -> Result<SelectedIntentPage> {
    let (cycle_after, upper) = match state.upper {
        Some(upper) => (state.cycle, Some(upper)),
        None => (
            state
                .cycle
                .checked_add(1)
                .ok_or_else(|| DaemonError::Store("target reclaim intent cycle overflow".into()))?,
            connection
                .query_row(
                    "SELECT max(schedule_id) FROM sandbox_target_reclaim_intents",
                    [],
                    |row| row.get::<_, Option<i64>>(0),
                )?
                .map(u64::try_from)
                .transpose()
                .map_err(|_| DaemonError::Store("invalid intent sweep upper bound".into()))?,
        ),
    };
    let intents = match upper {
        Some(upper) => select_intents_between(connection, state.after, upper, limit)?,
        None => Vec::new(),
    };
    let cursor_after = intents
        .last()
        .map(|intent| intent.schedule_id)
        .or(state.after);
    let has_more = match (cursor_after, upper) {
        (Some(after), Some(upper)) => connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sandbox_target_reclaim_intents
                           WHERE schedule_id>?1 AND schedule_id<=?2)",
            params![
                sqlite_u64(after, "target reclaim schedule ID")?,
                sqlite_u64(upper, "target reclaim schedule ID")?
            ],
            |row| row.get::<_, bool>(0),
        )?,
        _ => false,
    };
    let completing_active_cycle = state.upper.is_some() && intents.is_empty();
    let persisted_after = (!completing_active_cycle).then_some(cursor_after).flatten();
    let persisted_upper = (!completing_active_cycle).then_some(upper).flatten();
    let wrapped = completing_active_cycle || (state.upper.is_none() && upper.is_none());
    let digest = intent_page_digest(&intents);

    Ok(SelectedIntentPage {
        page: TargetReclaimIntentSweepPage {
            intents,
            has_more,
            evidence: TargetReclaimIntentSweepEvidence {
                cycle_before: state.cycle,
                cycle_after: if reserved { cycle_after } else { state.cycle },
                cursor_before: state.after,
                cursor_after: if reserved {
                    persisted_after
                } else {
                    state.after
                },
                upper_bound: upper,
                page_key_digest: digest,
                reserved,
                wrapped: reserved && wrapped,
            },
        },
        persisted_cycle: cycle_after,
        persisted_after,
        persisted_upper,
    })
}

fn select_intents_between(
    connection: &Connection,
    after: Option<u64>,
    upper: u64,
    limit: u32,
) -> Result<Vec<TargetReclaimIntent>> {
    let mut statement = connection.prepare(
        "SELECT schedule_id,custody_id,generation,allocation_id,bucket,slot_name,
                expected_device,expected_inode,state,row_version,prepared_at
         FROM sandbox_target_reclaim_intents
         WHERE schedule_id>?1 AND schedule_id<=?2
         ORDER BY schedule_id ASC LIMIT ?3",
    )?;
    statement
        .query_map(
            params![
                sqlite_u64(after.unwrap_or(0), "target reclaim schedule ID")?,
                sqlite_u64(upper, "target reclaim schedule ID")?,
                i64::from(limit),
            ],
            decode_target_reclaim_intent,
        )?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

fn persist_intent_selection(tx: &Transaction<'_>, selected: &SelectedIntentPage) -> Result<()> {
    let changed = tx.execute(
        "UPDATE sandbox_target_reclaim_intent_sweeps
         SET cycle=?1,after_schedule_id=?2,upper_schedule_id=?3,
             updated_at=CASE WHEN updated_at>?4 THEN updated_at ELSE ?4 END
         WHERE sweep_id=1 AND schema_version=1",
        params![
            sqlite_u64(selected.persisted_cycle, "target reclaim intent cycle")?,
            selected
                .persisted_after
                .map(|value| sqlite_u64(value, "target reclaim schedule ID"))
                .transpose()?,
            selected
                .persisted_upper
                .map(|value| sqlite_u64(value, "target reclaim schedule ID"))
                .transpose()?,
            Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
        ],
    )?;
    if changed != 1 {
        return Err(DaemonError::Store(
            "V119 target reclaim intent sweep reservation lost singleton row".into(),
        ));
    }
    Ok(())
}

fn intent_page_digest(intents: &[TargetReclaimIntent]) -> String {
    let mut digest = Sha256::new();
    digest.update(b"rsi.target-reclaim-intent-page.v1\0");
    for intent in intents {
        digest.update(intent.schedule_id.to_be_bytes());
        digest.update(intent.custody_id.as_bytes());
        digest.update(intent.generation.to_be_bytes());
        digest.update(intent.row_version.to_be_bytes());
    }
    format!("sha256:{}", hex::encode(digest.finalize()))
}

pub fn with_sweep_busy_timeout<T>(
    connection: &Connection,
    operation: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let previous_millis =
        connection.query_row("PRAGMA busy_timeout", [], |row| row.get::<_, u64>(0))?;
    connection.busy_timeout(SWEEP_BUSY_TIMEOUT)?;
    let result = operation();
    let restore = connection.busy_timeout(Duration::from_millis(previous_millis));
    match (result, restore) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error.into()),
    }
}

pub fn validate_limit(limit: u32) -> Result<()> {
    if limit == 0 || limit > MAX_PAGE_SIZE {
        return Err(DaemonError::InvalidParam(format!(
            "target reclaim page limit must be within 1..={MAX_PAGE_SIZE}"
        )));
    }
    Ok(())
}

#[cfg(any(test, feature = "test-seam"))]
pub mod test_fixtures;

#[cfg(test)]
mod tests {
    use super::test_fixtures::*;
    use super::*;
    use crate::store::{
        capacity_recovery,
        sandbox_custody::CustodyCause,
        tests::{make_test_session, rewind_store_to_schema_version},
    };
    use rsi_common::types::{
        SandboxCleanupState, SandboxCustodyErrorCodeV1, SandboxCustodyTransitionV1, SandboxKind,
        SessionStatus,
    };
    use std::path::{Path, PathBuf};

    struct FixtureDirectory(PathBuf);

    impl FixtureDirectory {
        fn create(label: &str) -> Self {
            let base = rsi_common::identity::env_var_os("CARGO_TARGET_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("target"));
            let path = base
                .join("rsid-test-fixtures")
                .join(format!("{label}-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&path).expect("create disk-backed V119 fixture");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for FixtureDirectory {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).expect("remove isolated V119 fixture");
        }
    }

    fn fingerprint(connection: &Connection) -> String {
        let tx = connection.unchecked_transaction().unwrap();
        let result = capacity_recovery::v88_full_catalog_fingerprint(&tx).unwrap();
        tx.commit().unwrap();
        result
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn target_epoch_keys_round_trip_and_keep_epoch_zero_raw() {
        assert_eq!(store_target_device(0x1234, 0), Some(0x1234));
        assert_eq!(split_store_target_device(0x1234), (0x1234, 0));
        for epoch in [1, 2, 0xABCDE, TARGET_EPOCH_MAX] {
            let key = store_target_device(0x1234, epoch).unwrap();
            assert_ne!(key, 0x1234);
            assert!(i64::try_from(key).is_ok(), "the key fits SQLite");
            assert_eq!(split_store_target_device(key), (0x1234, epoch));
        }
        // A device that cannot carry an epoch is refused, never aliased.
        assert_eq!(store_target_device(1 << 32, 1), None);
        assert_eq!(store_target_device(0x1234, TARGET_EPOCH_MAX + 1), None);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn terminal_evidence_is_superseded_only_by_a_newer_or_unknown_age_target() {
        let recorded_at = Utc::now();
        let event = |terminal_state| TargetReclaimIntentEvent {
            schedule_id: 1,
            custody_id: Uuid::new_v4(),
            generation: 1,
            allocation_id: Uuid::new_v4(),
            bucket: 0,
            slot_name: String::new(),
            expected_device: 1,
            expected_inode: 1,
            terminal_state,
            recorded_at,
        };
        let completed = event(TargetReclaimIntentTerminalState::Completed);
        let abandoned = event(TargetReclaimIntentTerminalState::Abandoned);
        let later = recorded_at + chrono::Duration::seconds(1);
        let earlier = recorded_at - chrono::Duration::seconds(1);
        // Born after the evidence: a rebuilt target that reused the inode.
        assert!(terminal_evidence_is_for_earlier_target(
            &completed,
            Some(later)
        ));
        assert!(terminal_evidence_is_for_earlier_target(
            &abandoned,
            Some(later)
        ));
        // Born before the evidence: an exact replay of the same target.
        assert!(!terminal_evidence_is_for_earlier_target(
            &completed,
            Some(earlier)
        ));
        assert!(!terminal_evidence_is_for_earlier_target(
            &abandoned,
            Some(earlier)
        ));
        // No birth time: a completed reclaim removed its source, so fail toward
        // reclaiming; abandoned evidence keeps its target and stays refused.
        assert!(terminal_evidence_is_for_earlier_target(&completed, None));
        assert!(!terminal_evidence_is_for_earlier_target(&abandoned, None));
        // Epochs are stable per birth time, distinct from raw, and advance.
        let first = next_target_epoch(0, Some(later));
        assert!((1..=TARGET_EPOCH_MAX).contains(&first));
        assert_eq!(first, next_target_epoch(0, Some(later)));
        assert_eq!(next_target_epoch(0, None), 1);
        assert_eq!(next_target_epoch(first, Some(later)), first + 1);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn prepared_recovery_page_wraps_past_stuck_gate_and_skips_staged_rows() {
        let fixture = FixtureDirectory::create("prepared-recovery-page");
        let mut store = Store::open_in_memory().unwrap();
        let first = seed_intent(&mut store, fixture.path(), 0);
        let staged = seed_intent(&mut store, fixture.path(), 1);
        store.mark_target_reclaim_staged(&staged).unwrap();
        let third = seed_intent(&mut store, fixture.path(), 2);

        let first_page = store.prepared_target_reclaim_intent_page(0, 1).unwrap();
        assert_eq!(first_page, vec![first.clone()]);
        let second_page = store
            .prepared_target_reclaim_intent_page(first.schedule_id, 1)
            .unwrap();
        assert_eq!(second_page, vec![third.clone()]);
        let wrapped = store
            .prepared_target_reclaim_intent_page(third.schedule_id, 1)
            .unwrap();
        assert_eq!(wrapped, vec![first]);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn prepared_reclaim_blocks_effect_and_tombstone_then_staged_allows_effect() {
        let fixture = FixtureDirectory::create("prepared-reclaim-gate");
        let mut store = Store::open_in_memory().unwrap();
        let prepared = seed_intent(&mut store, fixture.path(), 0);
        let boot = Uuid::new_v4();

        let effect = store
            .reserve_effect(prepared.custody_id, prepared.generation, boot)
            .unwrap_err();
        assert!(effect.to_string().contains("reclaim_prepared"));
        let tombstone = store
            .tombstone_custody_root(
                prepared.custody_id,
                prepared.generation,
                CustodyCause::Purge,
            )
            .unwrap_err();
        assert!(tombstone.to_string().contains("reclaim_prepared"));

        let staged = store.mark_target_reclaim_staged(&prepared).unwrap();
        let reservation = store
            .reserve_effect(staged.custody_id, staged.generation, boot)
            .unwrap();
        store.settle_effect(reservation, false).unwrap();
        let deleting = store.mark_target_reclaim_deleting(&staged).unwrap();
        let reservation = store
            .reserve_effect(deleting.custody_id, deleting.generation, boot)
            .unwrap();
        store.settle_effect(reservation, false).unwrap();
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn target_reclaim_retains_an_idle_appointed_manager() {
        let fixture = FixtureDirectory::create("target-manager-seat");
        let mut store = Store::open_in_memory().unwrap();
        let owner = seed_candidate(&mut store, fixture.path(), 0);
        let (config, _) = crate::store::manager_coordinator::tests::fixture(
            &store,
            rsi_common::harness_manager_v2::ManagerPolicyV2::default(),
        );
        // Appoint the terminal custody owner through the real operator path.
        store
            .conn
            .execute(
                "UPDATE sessions SET project_id=?2 WHERE id=?1",
                params![owner.to_string(), config.project_id.to_string()],
            )
            .unwrap();
        store
            .configure_harness_manager(
                &rsi_common::harness_manager::ConfigureHarnessManagerRequestV1 {
                    project_id: config.project_id,
                    session_id: owner,
                    group_ids: vec![],
                    epic_ids: config.selected_epic_ids.clone(),
                    expected_row_version: config.row_version,
                },
            )
            .unwrap();
        assert!(
            store
                .target_reclaim_has_live_consumer(Uuid::from_u128(10_000), 1)
                .unwrap()
        );
        assert!(
            store
                .reclaim_terminal_target_locked(Uuid::from_u128(10_000), 1)
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .prepare_target_reclaim_intent(Uuid::from_u128(10_000), 1, 1, 1)
                .is_err()
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn finished_worker_reclaim_requires_final_report_no_job_and_no_wake_4074() {
        use rsi_common::types::{ConversationEvent, EventType, Role, WakeMode};
        for missing in [
            "none", "handoff", "job", "resume", "when", "deferred", "running",
        ] {
            let fixture = FixtureDirectory::create("finished-worker-4074");
            let mut store = Store::open_in_memory().unwrap();
            let owner = seed_candidate(&mut store, fixture.path(), 0);
            let custody = Uuid::from_u128(10_000);
            if missing != "handoff" {
                store
                    .insert_event(&ConversationEvent {
                        id: 0,
                        session_id: owner,
                        sequence: 1,
                        event_type: EventType::Message,
                        role: Some(Role::Assistant),
                        content: "PIPELINE HANDOFF — IMPLEMENTATION:".into(),
                        tool_name: None,
                        tool_input: None,
                        created_at: Utc::now(),
                        offload_id: None,
                        tool_use_id: None,
                        metadata: None,
                    })
                    .unwrap();
            }
            match missing {
                "job" => {
                    let job = Uuid::new_v4();
                    store.conn.execute(
                        "INSERT INTO agent_jobs(id,owner_session_id,kind,params_json,cwd,unit_name,
                         log_path,status_path,state,created_at,row_version)
                         VALUES(?1,?2,'test','{}','/tmp',?3,'/tmp/l','/tmp/s','queued',
                         '2026-10-01T00:00:00.000000000Z',1)",
                        params![job.to_string(), owner.to_string(), format!("unit-{job}")],
                    ).unwrap();
                }
                "resume" | "when" | "deferred" => {
                    arm_wake_in(
                        &store,
                        owner,
                        WakeMode::Resume,
                        if missing == "deferred" {
                            chrono::Duration::days(5)
                        } else {
                            chrono::Duration::minutes(1)
                        },
                        missing == "when",
                    );
                }
                "running" => {
                    store
                        .conn
                        .execute(
                            "UPDATE sessions SET status='Running' WHERE id=?1",
                            params![owner.to_string()],
                        )
                        .unwrap();
                }
                _ => {}
            }
            assert_eq!(
                store
                    .finished_worker_target_reclaimable(custody, 1)
                    .unwrap(),
                missing == "none",
                "{missing}",
            );
        }
    }

    /// #650 (review of #582): the manager-watch rule only lifts the watch's own
    /// fence. A reported worker whose manager watch is moot still keeps its
    /// target while another enabled wake is armed, and a `continue_from`
    /// successor that is `Starting` and unbound still refuses the prepared
    /// reclaim, so a continued worker never loses a target it is about to reuse.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn moot_manager_watch_does_not_expose_a_continued_or_woken_worker_650() {
        use rsi_common::types::{
            ConversationEvent, EventType, Recurrence, Role, ScheduleSpec, ScheduledJob, WakeMode,
        };
        let fixture = FixtureDirectory::create("target-reclaim-moot-watch-continued");
        let mut store = Store::open_in_memory().unwrap();
        let worker = seed_candidate(&mut store, fixture.path(), 0);
        let manager = seed_candidate(&mut store, fixture.path(), 1);
        store
            .conn
            .execute(
                "UPDATE sessions SET parent_id=?2 WHERE id=?1",
                params![worker.to_string(), manager.to_string()],
            )
            .unwrap();
        let custody = Uuid::from_u128(10_000);
        let now = Utc::now();
        store
            .insert_scheduled_job(&ScheduledJob {
                id: Uuid::new_v4(),
                name: format!("terminal-watch-{manager}"),
                message: "watched session ended".into(),
                schedule: ScheduleSpec {
                    recurrence: Recurrence::Once,
                    anchor: now,
                },
                last_fired_at: None,
                next_fire_at: now,
                enabled: true,
                working_dir: None,
                provider: None,
                model: None,
                project_id: None,
                created_at: now,
                updated_at: now,
                wake_mode: WakeMode::OnTerminal(manager),
                wake_session_id: Some(worker),
            })
            .unwrap();
        store
            .insert_event(&ConversationEvent {
                id: 0,
                session_id: worker,
                sequence: 1,
                event_type: EventType::Message,
                role: Some(Role::Assistant),
                content: "PIPELINE HANDOFF — IMPLEMENTATION:".into(),
                tool_name: None,
                tool_input: None,
                created_at: Utc::now(),
                offload_id: None,
                tool_use_id: None,
                metadata: None,
            })
            .unwrap();
        assert_eq!(
            store.target_reclaim_live_consumer(custody, 1).unwrap(),
            None
        );

        // The worker is continued: its unbound Starting successor blocks the
        // prepared reclaim although the manager watch no longer fences.
        let mut child = make_test_session();
        child.id = Uuid::new_v4();
        child.status = SessionStatus::Starting;
        child.continued_from = Some(worker);
        child.working_dir = fixture.path().join("repository");
        child.sandbox_kind = Some(SandboxKind::GitWorktree);
        child.sandbox_root = Some(fixture.path().join("sandbox-0"));
        child.sandbox_branch = Some("seed/v119-0".into());
        child.sandbox_cleanup_state = Some(SandboxCleanupState::Live);
        store.insert_session(&child).unwrap();
        assert_eq!(
            store
                .prepare_target_reclaim_intent(custody, 1, 1, 1)
                .unwrap(),
            PrepareTargetReclaimIntentResult::SuccessorReservationPending
        );
        assert!(store.target_reclaim_intent(custody, 1).unwrap().is_none());

        // A second enabled wake of the reported worker keeps fencing.
        arm_enabled_resume_wake(&store, worker);
        assert_eq!(
            store.target_reclaim_live_consumer(custody, 1).unwrap(),
            Some("enabled_wake")
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn target_reclaim_records_friction_only_when_removal_is_pending() {
        use rsi_common::sandbox_storage::SandboxBuildCacheReclaimSkipReason as Reason;
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = crate::store::manager_coordinator::tests::fixture(
            &store,
            rsi_common::harness_manager_v2::ManagerPolicyV2::default(),
        );
        let friction = |signature: &str| -> u32 {
            store
                .conn
                .query_row(
                    "SELECT count(*) FROM friction_events WHERE session_id=?1 AND project_id=?2
                     AND signature=?3",
                    params![
                        lead.id.to_string(),
                        config.project_id.to_string(),
                        signature
                    ],
                    |row| row.get(0),
                )
                .unwrap()
        };
        let notice_state = |job: Uuid, custody: Uuid| -> serde_json::Value {
            let state: String = store
                .conn
                .query_row(
                    "SELECT state_json FROM harness_manager_notices
                     WHERE job_id=?1 AND subject_id=?2",
                    params![job.to_string(), format!("sandbox_target_reclaim:{custody}")],
                    |row| row.get(0),
                )
                .unwrap();
            serde_json::from_str(&state).unwrap()
        };
        let all_friction = || -> u32 {
            store
                .conn
                .query_row(
                    "SELECT count(*) FROM friction_events
                     WHERE signature LIKE 'sandbox_target_reclaim:%'",
                    [],
                    |row| row.get(0),
                )
                .unwrap()
        };

        let custody = Uuid::new_v4();
        let job = store
            .record_target_reclaim_notice(lead.id, custody, 3, 4096, None)
            .unwrap()
            .unwrap();
        let state = notice_state(job, custody);
        assert_eq!(state["record_kind"], "sandbox_target_reclaim");
        assert_eq!(state["generation"], 3);
        assert_eq!(state["bytes"], 4096);
        assert_eq!(state["outcome"], "removed");
        assert_eq!(state["pending_reason"], serde_json::Value::Null);
        assert_eq!(all_friction(), 0);
        assert_eq!(store.manager_notice_undelivered_count(job).unwrap(), 1);

        // #222: a removal that stopped on a per-pass budget is resumed by the
        // next pass's intent sweep. The manager still gets the notice, with
        // the reason, but the andon counts nothing.
        let mut queued = 1;
        for reason in [
            Reason::ByteBudget,
            Reason::DurationBudget,
            Reason::FilesystemEntryBudget,
            Reason::RecoveryEntryBudget,
        ] {
            let custody = Uuid::new_v4();
            let job = store
                .record_target_reclaim_notice(lead.id, custody, 4, 0, Some(reason))
                .unwrap()
                .unwrap();
            queued += 1;
            let state = notice_state(job, custody);
            assert_eq!(state["outcome"], "pending");
            assert_eq!(state["pending_reason"], reason.as_str());
            assert_eq!(store.manager_notice_undelivered_count(job).unwrap(), queued);
        }
        assert_eq!(all_friction(), 0);

        // A removal that stopped for a reason a later pass does not clear is
        // friction, and the signature names the reason.
        for (reason, signature) in [
            (
                Reason::StagedDeletionIncomplete,
                "sandbox_target_reclaim:pending:staged_deletion_incomplete",
            ),
            (
                Reason::DepthBudget,
                "sandbox_target_reclaim:pending:depth_budget",
            ),
        ] {
            let pending_job = store
                .record_target_reclaim_notice(lead.id, Uuid::new_v4(), 4, 2048, Some(reason))
                .unwrap()
                .unwrap();
            queued += 1;
            assert_eq!(friction(signature), 1, "{signature}");
            assert_eq!(
                store.manager_notice_undelivered_count(pending_job).unwrap(),
                queued
            );
        }
        assert_eq!(all_friction(), 2);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn routine_notices_do_not_wake_but_ride_the_next_real_wake() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = crate::store::manager_coordinator::tests::fixture(
            &store,
            rsi_common::harness_manager_v2::ManagerPolicyV2::default(),
        );
        // #1675: a routine reclaim notice is queued and readable, but it
        // owes the manager no wake (the transport is quiet: NotReady).
        let job = store
            .record_target_reclaim_notice(lead.id, Uuid::new_v4(), 1, 1024, None)
            .unwrap()
            .unwrap();
        assert_eq!(store.manager_notice_undelivered_count(job).unwrap(), 1);
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 0);
        assert_eq!(store.manager_notice_first_wake_pending(job).unwrap(), None);
        assert_eq!(
            store.manager_watch_delivery_state(job).unwrap(),
            Some(false)
        );

        // A valid JSON object without a recognized routine state is still
        // wake-worthy; SQL NULL must not make it disappear from the watch.
        store
            .conn
            .execute(
                "INSERT INTO harness_manager_notices
                 (id,job_id,project_id,manager_session_id,scope_version,epic_id,direction,
                  source_session_id,recipient_session_id,kind,subject_id,subject_version,
                  state_json,recorded_at,queued_at)
                 VALUES(?1,?2,?3,?4,?5,NULL,'to_manager',NULL,?4,'action_result',
                        'unclassified-action','1','{}',?6,?6)",
                params![
                    Uuid::new_v4().to_string(),
                    job.to_string(),
                    config.project_id.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version,
                    crate::store::harness_manager_v2::now(),
                ],
            )
            .unwrap();
        store.refresh_manager_notice_job(job).unwrap();
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 1);
        assert_eq!(store.manager_watch_delivery_state(job).unwrap(), Some(true));

        // A notice the manager has to act on still wakes exactly once, and
        // the wake names both queued routine and unclassified subjects too.
        store
            .conn
            .execute(
                "INSERT INTO harness_manager_notices
                 (id,job_id,project_id,manager_session_id,scope_version,epic_id,direction,
                  source_session_id,recipient_session_id,kind,subject_id,subject_version,
                  state_json,recorded_at,queued_at)
                 VALUES(?1,?2,?3,?4,?5,NULL,'to_manager',NULL,?4,'ledger_change',
                        'worker_context_cap:test','1','{\"record_kind\":\"worker_context_cap\"}',
                        ?6,?6)",
                params![
                    Uuid::new_v4().to_string(),
                    job.to_string(),
                    config.project_id.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version,
                    crate::store::harness_manager_v2::now(),
                ],
            )
            .unwrap();
        store.refresh_manager_notice_job(job).unwrap();
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 2);
        assert_eq!(
            store.manager_notice_first_wake_pending(job).unwrap(),
            Some(3)
        );
        assert_eq!(store.manager_watch_delivery_state(job).unwrap(), Some(true));
        let (enabled, message): (bool, String) = store
            .conn
            .query_row(
                "SELECT enabled,message FROM scheduled_jobs WHERE id=?1",
                [job.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert!(enabled);
        // #2533: the wake names the notices that justify it; the routine reclaim
        // notice rides along as one count line.
        assert!(message.contains("- 1 routine notices settled"), "{message}");
        assert!(message.contains("unclassified-action"));
        assert!(message.contains("worker_context_cap:test"));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn unbound_starting_successor_prevents_prepared_reclaim() {
        let fixture = FixtureDirectory::create("successor-before-reclaim");
        let mut store = Store::open_in_memory().unwrap();
        let owner = seed_candidate(&mut store, fixture.path(), 0);
        let mut child = make_test_session();
        child.id = Uuid::new_v4();
        child.status = SessionStatus::Starting;
        child.continued_from = Some(owner);
        child.working_dir = fixture.path().join("repository");
        child.sandbox_kind = Some(SandboxKind::GitWorktree);
        child.sandbox_root = Some(fixture.path().join("sandbox-0"));
        child.sandbox_branch = Some("seed/v119-0".into());
        child.sandbox_cleanup_state = Some(SandboxCleanupState::Live);
        store.insert_session(&child).unwrap();

        assert_eq!(
            store
                .prepare_target_reclaim_intent(Uuid::from_u128(10_000), 1, 1, 1)
                .unwrap(),
            PrepareTargetReclaimIntentResult::SuccessorReservationPending
        );
        assert!(
            store
                .target_reclaim_intent(Uuid::from_u128(10_000), 1)
                .unwrap()
                .is_none()
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn prepared_reclaim_refuses_retry_and_rotation_before_successor_insert() {
        use super::super::daemon_settings::{
            AutofileCause, C5TransitionError, c5_autofile_pending_key,
        };

        let fixture = FixtureDirectory::create("prepared-successor-reservations");
        let mut store = Store::open_in_memory().unwrap();
        let owner = seed_candidate(&mut store, fixture.path(), 0);
        store
            .update_failed_and_stage_c5_autofile(owner, AutofileCause::NonZeroExit)
            .unwrap();
        let marker_key = c5_autofile_pending_key(owner);
        let marker = store.get_c5_autofile_pending(&marker_key).unwrap().unwrap();
        let prepared = store
            .prepare_target_reclaim_intent(Uuid::from_u128(10_000), 1, 1, 1)
            .unwrap()
            .active();
        let mut child = make_test_session();
        child.id = Uuid::new_v4();
        child.status = SessionStatus::Starting;
        child.continued_from = Some(owner);
        child.working_dir = fixture.path().join("repository");
        child.sandbox_kind = Some(SandboxKind::GitWorktree);
        child.sandbox_root = Some(fixture.path().join("sandbox-0"));
        child.sandbox_branch = Some("seed/v119-0".into());
        child.sandbox_cleanup_state = Some(SandboxCleanupState::Live);

        let retry = store
            .admit_c5_retry_successor(owner, &child, 0, 2, Uuid::new_v4(), &marker)
            .unwrap_err();
        assert!(
            matches!(retry, C5TransitionError::ReclaimPrepared { session_id } if session_id == owner)
        );
        assert_eq!(
            store.get_session(owner).unwrap().unwrap().status,
            SessionStatus::Failed
        );
        assert!(store.get_session(child.id).unwrap().is_none());
        assert_eq!(
            store.get_c5_autofile_pending(&marker_key).unwrap(),
            Some(marker)
        );

        let rotation = store
            .insert_reserved_rotation_session_with_invocation(
                &child,
                Uuid::new_v4(),
                "test-rotation",
            )
            .unwrap_err();
        assert!(rotation.to_string().contains("reclaim_prepared"));
        assert!(store.get_session(child.id).unwrap().is_none());

        let staged = store.mark_target_reclaim_staged(&prepared).unwrap();
        let tx = rusqlite::Transaction::new_unchecked(
            &store.conn,
            rusqlite::TransactionBehavior::Immediate,
        )
        .unwrap();
        assert!(
            !super::super::sandbox_custody::prepared_reclaim_for_successor_on(
                &tx,
                owner,
                child.sandbox_root.as_ref().unwrap(),
                child.sandbox_branch.as_deref().unwrap(),
            )
            .unwrap()
        );
        drop(tx);
        assert_eq!(staged.state, TargetReclaimIntentState::Staged);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn target_reclaim_intent_scheduler_crosses_two_pages_after_reopen_and_defers_new_tail() {
        let fixture = FixtureDirectory::create("target-reclaim-intent-pages");
        let database = fixture.path().join("intents.db");
        let mut store = Store::open_test_fixture(&database).unwrap();
        let expected = (0..7)
            .map(|ordinal| seed_intent(&mut store, fixture.path(), ordinal).schedule_id)
            .collect::<Vec<_>>();

        let first = store.reserve_target_reclaim_intent_page(2).unwrap();
        assert_eq!(
            first
                .intents
                .iter()
                .map(|intent| intent.schedule_id)
                .collect::<Vec<_>>(),
            expected[..2]
        );
        let frozen_upper = first.evidence.upper_bound;
        drop(store);

        let mut reopened = Store::open(&database).unwrap();
        let inserted_late = seed_intent(&mut reopened, fixture.path(), 8).schedule_id;
        for chunk in expected[2..].chunks(2) {
            let page = reopened.reserve_target_reclaim_intent_page(2).unwrap();
            assert_eq!(page.evidence.upper_bound, frozen_upper);
            assert_eq!(
                page.intents
                    .iter()
                    .map(|intent| intent.schedule_id)
                    .collect::<Vec<_>>(),
                chunk
            );
        }
        let wrap = reopened.reserve_target_reclaim_intent_page(2).unwrap();
        assert!(wrap.intents.is_empty());
        assert!(wrap.evidence.wrapped);
        let next = reopened.reserve_target_reclaim_intent_page(8).unwrap();
        assert!(
            next.intents
                .iter()
                .any(|intent| intent.schedule_id == inserted_late)
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn pending_intent_survives_fail_closed_custody_lifecycle_transition() {
        let fixture = FixtureDirectory::create("target-reclaim-intent-lifecycle");
        let mut store = Store::open_in_memory().unwrap();
        let intent = seed_intent(&mut store, fixture.path(), 0);

        store
            .record_failed_revalidation(
                intent.custody_id,
                intent.generation,
                SandboxCustodyErrorCodeV1::RootIdentityMismatch,
                SandboxCustodyTransitionV1::EffectRevalidation,
            )
            .unwrap();

        assert_eq!(
            store
                .target_reclaim_intent(intent.custody_id, intent.generation)
                .unwrap(),
            Some(intent.clone())
        );
        assert_eq!(store.prepared_target_reclaim_owner(&intent).unwrap(), None);
        let page = store.reserve_target_reclaim_intent_page(1).unwrap();
        assert_eq!(page.intents, vec![intent]);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn target_reclaim_intent_fsm_retains_terminal_evidence_and_cas_fences() {
        let fixture = FixtureDirectory::create("target-reclaim-intent-fsm");
        let mut store = Store::open_in_memory().unwrap();
        let prepared = seed_intent(&mut store, fixture.path(), 0);
        assert!(
            store
                .conn
                .execute(
                    "INSERT INTO sandbox_target_reclaim_intent_events(
                        schedule_id,custody_id,generation,allocation_id,bucket,slot_name,
                        payload_name,expected_device,expected_inode,terminal_state,reason,
                        final_row_version,recorded_at)
                     VALUES(?1,?2,?3,?4,?5,?6,'payload',?7,?8,'Abandoned','forged',?9,?10)",
                    params![
                        prepared.schedule_id as i64,
                        prepared.custody_id.to_string(),
                        prepared.generation as i64,
                        prepared.allocation_id.to_string(),
                        i64::from(prepared.bucket),
                        prepared.slot_name.as_str(),
                        prepared.expected_device as i64,
                        prepared.expected_inode.saturating_add(1) as i64,
                        prepared.row_version as i64,
                        Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
                    ],
                )
                .is_err()
        );
        let stale = prepared.clone();
        let staged = store.mark_target_reclaim_staged(&prepared).unwrap();
        assert!(store.mark_target_reclaim_staged(&stale).is_err());
        let deleting = store.mark_target_reclaim_deleting(&staged).unwrap();
        store.complete_target_reclaim_intent(&deleting).unwrap();
        assert!(
            store
                .target_reclaim_intent(deleting.custody_id, deleting.generation)
                .unwrap()
                .is_none()
        );

        let abandoned = seed_intent(&mut store, fixture.path(), 1);
        let abandoned_identity = abandoned.clone();
        store
            .abandon_target_reclaim_intent(&abandoned, "custody_revalidation_drift")
            .unwrap();
        let revisited = store
            .prepare_target_reclaim_intent(
                abandoned_identity.custody_id,
                abandoned_identity.generation,
                abandoned_identity.expected_device,
                abandoned_identity.expected_inode,
            )
            .unwrap();
        let PrepareTargetReclaimIntentResult::Terminal(event) = revisited else {
            panic!("terminal candidate revisit recreated an active intent");
        };
        assert_eq!(event.schedule_id, abandoned_identity.schedule_id);
        assert_eq!(event.custody_id, abandoned_identity.custody_id);
        assert_eq!(event.generation, abandoned_identity.generation);
        assert_eq!(event.allocation_id, abandoned_identity.allocation_id);
        assert_eq!(event.bucket, abandoned_identity.bucket);
        assert_eq!(event.slot_name, abandoned_identity.slot_name);
        assert_eq!(event.expected_device, abandoned_identity.expected_device);
        assert_eq!(event.expected_inode, abandoned_identity.expected_inode);
        assert_eq!(
            event.terminal_state,
            TargetReclaimIntentTerminalState::Abandoned
        );
        assert!(
            store
                .target_reclaim_intent(abandoned_identity.custody_id, abandoned_identity.generation)
                .unwrap()
                .is_none()
        );
        let counts = store.target_reclaim_intent_counts().unwrap();
        assert_eq!(counts.completed, 1);
        assert_eq!(counts.abandoned, 1);
        assert!(
            store
                .conn
                .execute(
                    "UPDATE sandbox_target_reclaim_intent_events SET reason='changed'",
                    [],
                )
                .is_err()
        );
        assert!(
            store
                .conn
                .execute("DELETE FROM sandbox_target_reclaim_intent_events", [])
                .is_err()
        );
    }

    /// #2731: residual active intents older than a cutoff are counted per
    /// state with the oldest change time; terminal and younger ones are not.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn stuck_intents_are_counted_per_state_past_a_cutoff_2731() {
        let fixture = FixtureDirectory::create("target-reclaim-stuck-intents");
        let mut store = Store::open_in_memory().unwrap();
        let _prepared = seed_intent(&mut store, fixture.path(), 0);
        let to_stage = seed_intent(&mut store, fixture.path(), 1);
        let _staged = store.mark_target_reclaim_staged(&to_stage).unwrap();
        let to_delete = seed_intent(&mut store, fixture.path(), 2);
        let staged = store.mark_target_reclaim_staged(&to_delete).unwrap();
        let _deleting = store.mark_target_reclaim_deleting(&staged).unwrap();
        let finished = seed_intent(&mut store, fixture.path(), 3);
        let staged = store.mark_target_reclaim_staged(&finished).unwrap();
        let deleting = store.mark_target_reclaim_deleting(&staged).unwrap();
        store.complete_target_reclaim_intent(&deleting).unwrap();

        let future =
            (Utc::now() + chrono::Duration::hours(1)).to_rfc3339_opts(SecondsFormat::Nanos, true);
        let stuck = store.target_reclaim_intents_stuck_since(&future).unwrap();
        assert_eq!((stuck.prepared, stuck.staged, stuck.deleting), (1, 1, 1));
        assert!(stuck.oldest_updated_at.is_some());
        assert!(!stuck.is_empty());

        let past =
            (Utc::now() - chrono::Duration::hours(1)).to_rfc3339_opts(SecondsFormat::Nanos, true);
        let none = store.target_reclaim_intents_stuck_since(&past).unwrap();
        assert!(none.is_empty());
        assert_eq!(none.oldest_updated_at, None);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn terminal_evidence_is_keyed_by_exact_target_identity() {
        let fixture = FixtureDirectory::create("target-reclaim-identity-evidence");
        let mut store = Store::open_in_memory().unwrap();
        let first = seed_intent(&mut store, fixture.path(), 0);
        let staged = store.mark_target_reclaim_staged(&first).unwrap();
        let deleting = store.mark_target_reclaim_deleting(&staged).unwrap();
        store.complete_target_reclaim_intent(&deleting).unwrap();

        // An exact replay of the same identity is settled by the retained event.
        let replay = store
            .prepare_target_reclaim_intent(
                first.custody_id,
                first.generation,
                first.expected_device,
                first.expected_inode,
            )
            .unwrap();
        let PrepareTargetReclaimIntentResult::Terminal(event) = replay else {
            panic!("exact replay must be settled by retained terminal evidence");
        };
        assert_eq!(event.expected_inode, first.expected_inode);
        assert_eq!(
            event.terminal_state,
            TargetReclaimIntentTerminalState::Completed
        );

        // A rebuilt target at the same generation has a new inode: it gets its
        // own intent and its own terminal evidence.
        let rebuilt_inode = first.expected_inode + 500;
        let second = store
            .prepare_target_reclaim_intent(
                first.custody_id,
                first.generation,
                first.expected_device,
                rebuilt_inode,
            )
            .unwrap()
            .active();
        assert_eq!(second.expected_inode, rebuilt_inode);
        assert_ne!(second.schedule_id, first.schedule_id);
        let staged = store.mark_target_reclaim_staged(&second).unwrap();
        let deleting = store.mark_target_reclaim_deleting(&staged).unwrap();
        store.complete_target_reclaim_intent(&deleting).unwrap();
        assert_eq!(store.target_reclaim_intent_counts().unwrap().completed, 2);

        for inode in [first.expected_inode, rebuilt_inode] {
            let PrepareTargetReclaimIntentResult::Terminal(event) = store
                .prepare_target_reclaim_intent(
                    first.custody_id,
                    first.generation,
                    first.expected_device,
                    inode,
                )
                .unwrap()
            else {
                panic!("each identity keeps its own terminal evidence");
            };
            assert_eq!(event.expected_inode, inode);
        }
        assert_eq!(store.target_reclaim_intent_counts().unwrap().completed, 2);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn identity_evidence_migration_preserves_events_and_relaxes_uniqueness() {
        let fixture = FixtureDirectory::create("target-reclaim-identity-migration");
        let mut store = Store::open_in_memory().unwrap();
        let first = seed_intent(&mut store, fixture.path(), 0);
        let staged = store.mark_target_reclaim_staged(&first).unwrap();
        let deleting = store.mark_target_reclaim_deleting(&staged).unwrap();
        store.complete_target_reclaim_intent(&deleting).unwrap();

        crate::store::tests::rewind_post_v121_tail_to(
            &store.conn,
            TARGET_RECLAIM_IDENTITY_SCHEMA_VERSION - 1,
        );
        assert_eq!(store.target_reclaim_intent_counts().unwrap().completed, 1);
        apply_identity_events_migration(&store, TARGET_RECLAIM_IDENTITY_SCHEMA_VERSION).unwrap();
        assert_eq!(store.target_reclaim_intent_counts().unwrap().completed, 1);
        let PrepareTargetReclaimIntentResult::Terminal(event) = store
            .prepare_target_reclaim_intent(
                first.custody_id,
                first.generation,
                first.expected_device,
                first.expected_inode,
            )
            .unwrap()
        else {
            panic!("the migrated event still settles its exact identity");
        };
        assert_eq!(event.schedule_id, first.schedule_id);
        let second = store
            .prepare_target_reclaim_intent(
                first.custody_id,
                first.generation,
                first.expected_device,
                first.expected_inode + 1,
            )
            .unwrap()
            .active();
        let staged = store.mark_target_reclaim_staged(&second).unwrap();
        let deleting = store.mark_target_reclaim_deleting(&staged).unwrap();
        store.complete_target_reclaim_intent(&deleting).unwrap();
        assert_eq!(store.target_reclaim_intent_counts().unwrap().completed, 2);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn target_reclaim_sweep_v119_migration_faults_rollback_retry_and_reopen() -> anyhow::Result<()>
    {
        for fault in TargetReclaimSweepV119MigrationFault::ALL {
            let fixture = FixtureDirectory::create("target-reclaim-sweep-migration");
            let database = fixture.path().join("migration.db");
            let store = Store::open_test_fixture(&database).unwrap();
            rewind_store_to_schema_version(&store.conn, 118);
            assert_eq!(fingerprint(&store.conn), V118_FULL_CATALOG_FINGERPRINT);
            let before = fingerprint(&store.conn);
            fail_next_v119_migration(fault);
            let error = store
                .apply_target_reclaim_sweep_v119_migration()
                .expect_err("V119 failpoint must roll back transaction");
            assert!(error.to_string().contains("injected V119"), "{error}");
            assert_eq!(fingerprint(&store.conn), before);
            assert_eq!(
                store
                    .conn
                    .query_row("PRAGMA user_version", [], |row| row.get::<_, i32>(0))
                    .unwrap(),
                118
            );
            store.apply_target_reclaim_sweep_v119_migration().unwrap();
            assert_eq!(fingerprint(&store.conn), V119_FULL_CATALOG_FINGERPRINT);
            drop(store);
            let reopened = Store::open(&database).unwrap();
            assert_eq!(
                reopened
                    .conn
                    .query_row("PRAGMA user_version", [], |row| row.get::<_, i32>(0))?,
                crate::store::LATEST_SCHEMA_VERSION
            );
            validate_v119_catalog(&reopened.conn)?;
            crate::store::source_worktree_v120::health_v175::validate_current_catalog(
                &reopened.conn,
            )?;
            crate::store::manager_review_turn_purposes::validate_local_turn_catalog(
                &reopened.conn,
            )?;
        }
        Ok(())
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn target_reclaim_sweep_catalog_indexes_are_present() {
        let store = Store::open_in_memory().unwrap();
        validate_v119_catalog(&store.conn).unwrap();
    }
}
