//! Durable watchdog evidence operations. V128 installs the table before use.

use chrono::{DateTime, SecondsFormat, Utc};
use rsi_common::rpc::DaemonRestartRecordV1;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use uuid::Uuid;

use crate::error::{DaemonError, Result};
use crate::store::Store;
use crate::store_support::restart_record::{RestartRecord, import_restart_records_report};
use std::path::Path;

const COLUMNS: &str = "id, version, observed_at, last_healthy_at, failed_probes_json";
// RSI-RELEASED-MIGRATION-BEGIN: v128-watchdog-restart-catalog
const TABLE_SQL: &str = "CREATE TABLE daemon_restart_records (
            id TEXT PRIMARY KEY,
            version INTEGER NOT NULL CHECK (version = 1),
            observed_at TEXT NOT NULL,
            last_healthy_at TEXT NOT NULL,
            failed_probes_json TEXT NOT NULL CHECK (json_valid(failed_probes_json))
        )";
const LATEST_INDEX_SQL: &str = "CREATE INDEX daemon_restart_records_latest
            ON daemon_restart_records(observed_at DESC, id DESC)";
const NO_UPDATE_SQL: &str = "CREATE TRIGGER daemon_restart_records_no_update
            BEFORE UPDATE ON daemon_restart_records
            BEGIN SELECT RAISE(ABORT, 'watchdog restart evidence is immutable'); END";
const NO_DELETE_SQL: &str = "CREATE TRIGGER daemon_restart_records_no_delete
            BEFORE DELETE ON daemon_restart_records
            BEGIN SELECT RAISE(ABORT, 'watchdog restart evidence is immutable'); END";

pub(crate) const CATALOG_OBJECTS: [(&str, &str, &str); 4] = [
    ("table", "daemon_restart_records", TABLE_SQL),
    ("index", "daemon_restart_records_latest", LATEST_INDEX_SQL),
    ("trigger", "daemon_restart_records_no_update", NO_UPDATE_SQL),
    ("trigger", "daemon_restart_records_no_delete", NO_DELETE_SQL),
];
// RSI-RELEASED-MIGRATION-END: v128-watchdog-restart-catalog

impl Store {
    /// Test seam: commit evidence for a record with no sidecar import.
    ///
    /// The caller may unlink a watchdog sidecar only after this returns.
    /// Sidecar-import fence (#903, #909): the committed evidence row IS this
    /// ID's decision, so persisting evidence under an ID silently fences any
    /// later sidecar import for that ID. The import then sets no recovery
    /// obligation (`applies == false`). Production therefore never calls
    /// this; startup imports through [`Self::import_watchdog_restart_sidecars`]
    /// instead. Only tests and the `test-seam` feature reach it (a
    /// dependency is compiled without `cfg(test)`, so the other crates' tests
    /// need the feature).
    #[cfg(any(test, feature = "test-seam"))]
    pub fn persist_daemon_restart_record(&self, record: &RestartRecord) -> Result<()> {
        insert(&self.conn, record)
    }

    /// Import one watchdog sidecar (#4769): commit its evidence and, when it
    /// was written by the incarnation that just stopped, the boot-level
    /// recovery obligation, in one transaction. The obligation, not the
    /// sidecar, carries the decision to resume the turns that daemon left
    /// running, so the caller may unlink the sidecar once this returns: a
    /// boot that fails before its restore leaves the obligation for the next.
    ///
    /// Evidence applies to the stopped incarnation only when it was observed
    /// after that incarnation restored its sessions
    /// ([`WATCHDOG_INCARNATION_RESTORED_AT_KEY`], written by
    /// [`Self::consume_watchdog_recovery_at_restore`]). An older sidecar that an
    /// earlier boot failed to import is stale: it is kept as history but never
    /// classifies a later, unrelated exit. A previously decided sidecar ID is
    /// history even if its evidence was repaired or its cleanup failed (#5032).
    /// Returns whether this import sets the obligation.
    ///
    /// The committed evidence row is this ID's decision (#903): an import
    /// writes no per-ID decision row, so lifetime trips do not grow
    /// `daemon_settings`.
    pub fn import_watchdog_restart_record(&self, record: &RestartRecord) -> Result<bool> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        // Read before the insert: the insert itself would fence this import.
        let decided = sidecar_decided(&tx, record.id)?;
        insert_checked(&tx, record)?;
        let applies = match restored_at(&tx)? {
            Some(value) => record.observed_at >= parse_time(&value)?,
            // No incarnation has restored since the marker was introduced:
            // the stopped daemon is the only candidate.
            None => true,
        };
        let applies = applies && !decided;
        if applies {
            set_setting(&tx, WATCHDOG_RECOVERY_PENDING_KEY, &record.id.to_string())?;
        }
        tx.commit()?;
        Ok(applies)
    }

    /// Keep the recovery decision of a sidecar whose evidence could not be
    /// committed (#4884). Without this, restore would reconcile the stopped
    /// daemon's turns as crashed and advance the incarnation marker, after
    /// which the retained sidecar reads as stale and the resume is lost for
    /// good. The obligation is set by the same rule as
    /// [`Self::import_watchdog_restart_record`]; when the evidence time is
    /// unknown (the file could not be read, or its content is corrupt,
    /// invalid or oversize, #5093) or the marker is unreadable, it
    /// is set too, since resuming a turn is recoverable and failing it is not.
    /// The sidecar itself stays on disk, so its evidence is retried next boot
    /// as history. A durable per-ID decision prevents an unknown time from
    /// classifying later, unrelated crashes as watchdog restarts (#5032), even
    /// if the sidecar becomes readable later. The decision and obligation
    /// commit atomically. An ID whose evidence is already committed is decided
    /// and writes nothing (#903): an import that fails because its evidence is
    /// already committed therefore yields `applies == false`, by design
    /// (#5032, #909); the divergent-rewrite test in this file asserts it.
    /// Returns whether this call sets the obligation.
    pub fn retain_watchdog_recovery_decision(
        &self,
        id: Uuid,
        observed_at: Option<DateTime<Utc>>,
    ) -> Result<bool> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let applies = match (observed_at, restored_at(&tx)?) {
            (Some(observed_at), Some(value)) => {
                parse_time(&value).map_or(true, |restored| observed_at >= restored)
            }
            _ => true,
        };
        if sidecar_decided(&tx, id)? {
            return Ok(false);
        }
        set_setting(
            &tx,
            &sidecar_decision_key(id),
            if applies { "recovery" } else { "history" },
        )?;
        if applies {
            set_setting(&tx, WATCHDOG_RECOVERY_PENDING_KEY, &id.to_string())?;
        }
        tx.commit()?;
        Ok(applies)
    }

    /// Startup's import of every watchdog sidecar in `data_dir` (#4769,
    /// #4884), called once after the Store opens and before restore. Each
    /// sidecar is tried, so one failure never hides a later (current)
    /// sidecar. A sidecar whose evidence is not committed keeps its recovery
    /// decision through [`Self::retain_watchdog_recovery_decision`] and stays
    /// on disk. A directory that cannot be listed may hide sidecars, so it
    /// keeps a decision with an unknown evidence time too (#5035).
    ///
    /// Never fails (#5035): no sidecar problem may keep rsid from starting.
    /// When even a decision cannot be committed the outcome carries
    /// [`WatchdogSidecarImport::unrecorded`], and the caller hands that to
    /// restore ([`Self::consume_watchdog_recovery_at_restore_with`]), which
    /// then journals the stopped daemon's turns instead of failing them as
    /// crashed.
    pub fn import_watchdog_restart_sidecars(&self, data_dir: &Path) -> WatchdogSidecarImport {
        let mut outcome = WatchdogSidecarImport::default();
        let listed = import_restart_records_report(data_dir, |record| {
            let applies = self
                .import_watchdog_restart_record(record)
                .map_err(std::io::Error::other)?;
            if applies {
                outcome.applicable.push(record.id);
            } else {
                outcome.history_only.push(record.id);
            }
            Ok(())
        });
        let report = match listed {
            Ok(report) => report,
            Err(error) => {
                let detail = format!(
                    "cannot list watchdog restart sidecars in {}: {error}",
                    data_dir.display()
                );
                // The nil restart ID stands for "a sidecar that could not be
                // listed"; the decision's evidence time is unknown.
                // No identified file to fence: a later listing failure could
                // hide a different trip. Do not consume a real nil-ID sidecar's
                // decision here either.
                if let Err(obligation) = set_setting(
                    &self.conn,
                    WATCHDOG_RECOVERY_PENDING_KEY,
                    &Uuid::nil().to_string(),
                ) {
                    outcome.unrecorded = Some(WatchdogRecoveryUnrecorded {
                        sidecars: vec![data_dir.to_path_buf()],
                        detail: format!("{detail}; obligation failed ({obligation})"),
                    });
                }
                outcome.listing_error = Some(detail);
                return outcome;
            }
        };
        outcome.imported = report.imported;
        outcome.cleanup_errors = report
            .cleanup_errors
            .into_iter()
            .map(|(path, error)| (path, error.to_string()))
            .collect();
        let mut unrecorded = Vec::new();
        let mut details = Vec::new();
        for sidecar in report.unimported {
            let observed_at = sidecar.record.as_ref().map(|record| record.observed_at);
            match self.retain_watchdog_recovery_decision(sidecar.id, observed_at) {
                Ok(applies) => {
                    if applies {
                        outcome.applicable.push(sidecar.id);
                    }
                    outcome.retained.push(RetainedWatchdogSidecar {
                        path: sidecar.path,
                        id: sidecar.id,
                        applies,
                        import_error: sidecar.error.to_string(),
                    });
                }
                Err(error) => {
                    details.push(format!(
                        "{}: import failed ({}); obligation failed ({error})",
                        sidecar.path.display(),
                        sidecar.error
                    ));
                    unrecorded.push(sidecar.path);
                }
            }
        }
        if !unrecorded.is_empty() {
            outcome.unrecorded = Some(WatchdogRecoveryUnrecorded {
                sidecars: unrecorded,
                detail: details.join("; "),
            });
        }
        outcome
    }

    /// Whether a boot-level watchdog recovery obligation is still unconsumed.
    pub fn watchdog_recovery_pending(&self) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM daemon_settings WHERE key=?1)",
            [WATCHDOG_RECOVERY_PENDING_KEY],
            |row| row.get(0),
        )?)
    }

    /// The one consumer of the watchdog recovery obligation, called by restore
    /// (#4769). In one transaction: when the obligation is pending, journal
    /// every turn the stopped daemon left running
    /// ([`Self::record_restart_intents_for_unclean_exit`]) and clear it; then
    /// record this incarnation's restore time, which binds later evidence to
    /// this incarnation. Interrupted before the commit, nothing changes and the
    /// next boot consumes the same obligation; the journal is unique by
    /// `(session, invocation)`, so a retry never dispatches twice. Returns the
    /// sessions journaled, or `None` when no obligation was pending.
    pub fn consume_watchdog_recovery_at_restore(
        &self,
        boot_id: Uuid,
        adopted: &std::collections::HashSet<Uuid>,
    ) -> Result<Option<Vec<Uuid>>> {
        self.consume_watchdog_recovery_at_restore_with(boot_id, adopted, false)
    }

    /// [`Self::consume_watchdog_recovery_at_restore`] for a start whose
    /// sidecar import could not commit a recovery decision (`unrecorded`,
    /// [`WatchdogSidecarImport::unrecorded`], #5035): the stopped daemon's
    /// turns are journaled as if the obligation were pending, so restore never
    /// fails them as crashed for want of a decision it could not write. The
    /// incarnation marker advances only in the same transaction as that
    /// journal, as for a committed obligation: evidence left unread can demand
    /// no more than journaling every turn the stopped daemon left running.
    pub fn consume_watchdog_recovery_at_restore_with(
        &self,
        boot_id: Uuid,
        adopted: &std::collections::HashSet<Uuid>,
        unrecorded: bool,
    ) -> Result<Option<Vec<Uuid>>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let journaled = if unrecorded || self.watchdog_recovery_pending()? {
            let journaled = self.record_restart_intents_for_unclean_exit(boot_id, adopted)?;
            tx.execute(
                "DELETE FROM daemon_settings WHERE key=?1",
                [WATCHDOG_RECOVERY_PENDING_KEY],
            )?;
            Some(journaled)
        } else {
            None
        };
        set_setting(
            &tx,
            WATCHDOG_INCARNATION_RESTORED_AT_KEY,
            &Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
        )?;
        #[cfg(target_os = "macos")]
        set_setting(
            &tx,
            INCARNATION_RESTORED_OS_BOOT_KEY,
            &rsid_core::os_boot::macos_boot_session_uuid()
                .map(|id| id.to_string())
                .unwrap_or_default(),
        )?;
        tx.commit()?;
        Ok(journaled)
    }

    pub fn latest_daemon_restart_record(&self) -> Result<Option<DaemonRestartRecordV1>> {
        latest(&self.conn)
    }
}

// RSI-RELEASED-MIGRATION-BEGIN: v128-watchdog-restart-migration
/// Install the restart catalog transactionally from the exact V127 source.
pub(crate) fn apply_v128_migration(store: &Store) -> Result<()> {
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
    let version: i32 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version != 127 {
        return Err(DaemonError::Store(format!(
            "V128 watchdog restart migration requires V127 source, found V{version}"
        )));
    }
    migrate_v128(&tx)?;
    tx.execute("PRAGMA user_version = 128", [])?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn migrate_v128(conn: &Connection) -> Result<()> {
    for (_, _, ddl) in CATALOG_OBJECTS {
        conn.execute_batch(ddl)?;
    }
    validate_v128_catalog(conn)
}
// RSI-RELEASED-MIGRATION-END: v128-watchdog-restart-migration

/// Refuse changed or missing restart-evidence objects on every Store reopen.
pub(crate) fn validate_v128_catalog(conn: &Connection) -> Result<()> {
    for (kind, name, expected_sql) in CATALOG_OBJECTS {
        let actual: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type=?1 AND name=?2",
                params![kind, name],
                |row| row.get(0),
            )
            .map_err(|_| DaemonError::Store(format!("V128 {name} is missing")))?;
        if actual != expected_sql {
            return Err(DaemonError::Store(format!(
                "V128 {name} definition mismatch"
            )));
        }
    }
    Ok(())
}

/// Commit one record before the sidecar importer removes its file. Replaying an
/// identical ID is safe; divergent evidence under the same ID is an error.
/// Reached only through the test-seam [`Store::persist_daemon_restart_record`]
/// and this file's tests (#909).
#[cfg(any(test, feature = "test-seam"))]
pub(crate) fn insert(conn: &Connection, record: &RestartRecord) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    insert_checked(&tx, record)?;
    tx.commit()?;
    Ok(())
}

/// Boot-level watchdog recovery obligation (#4769): present from the import of
/// the stopped incarnation's evidence until restore has journaled its turns.
pub const WATCHDOG_RECOVERY_PENDING_KEY: &str = "watchdog_restart_recovery_pending";
/// When the current (or last) incarnation restored its sessions; evidence
/// observed before it belongs to an earlier incarnation (#4769).
pub const WATCHDOG_INCARNATION_RESTORED_AT_KEY: &str = "daemon_incarnation_restored_at";
/// Internal proof marker, committed beside the restore timestamp. An empty
/// value invalidates an older proof when the kernel identity is unavailable.
pub const INCARNATION_RESTORED_OS_BOOT_KEY: &str = "daemon_incarnation_restored_os_boot_uuid";

pub use crate::store_support::restart_record::recovery_outcome::{
    RetainedWatchdogSidecar, WATCHDOG_RECOVERY_UNRECORDED, WatchdogRecoveryUnrecorded,
    WatchdogSidecarImport,
};

fn restored_at(conn: &Connection) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT value FROM daemon_settings WHERE key=?1",
            [WATCHDOG_INCARNATION_RESTORED_AT_KEY],
            |row| row.get(0),
        )
        .optional()?)
}

fn set_setting(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO daemon_settings (key, value, updated_at) VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        params![
            key,
            value,
            Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true)
        ],
    )?;
    Ok(())
}

/// Whether a watchdog ID is already decided, so that no later sidecar under it
/// (a reappearing, repaired, corrupt or divergent file) re-asserts recovery
/// (#5032). Decided once, permanently, by either of two durable rows:
///
/// - its committed evidence in `daemon_restart_records` (#903). An import
///   decides in the transaction that commits the evidence, and that table
///   refuses UPDATE and DELETE, so the fence never expires and needs no
///   `daemon_settings` row per trip;
/// - a per-ID [`sidecar_decision_key`] row, written only for a sidecar whose
///   evidence was not committed (unreadable, corrupt, invalid, oversize or a
///   failed insert: its time may be unknown), and kept after that sidecar is
///   later repaired and imported. Rows earlier imports wrote stay and still
///   fence.
///
/// The pending obligation survives until restore journals the stopped turns;
/// a retry before restore therefore needs no second decision. A rolled-back
/// import leaves neither row, so its retry decides afresh. Directory listing
/// failures have no identified file and do not go through this fence.
fn sidecar_decided(tx: &Connection, id: Uuid) -> Result<bool> {
    Ok(tx.query_row(
        SIDECAR_DECIDED_SQL,
        params![sidecar_decision_key(id), id.to_string()],
        |row| row.get(0),
    )?)
}

const SIDECAR_DECIDED_SQL: &str = "SELECT EXISTS(SELECT 1 FROM daemon_settings WHERE key=?1)
     OR EXISTS(SELECT 1 FROM daemon_restart_records WHERE id=?2)";

/// Internal recovery evidence, never an operator setting: the per-ID decision
/// of a sidecar whose evidence was not committed.
fn sidecar_decision_key(id: Uuid) -> String {
    format!("watchdog_restart_sidecar_decided:{id}")
}

/// The idempotent insert inside the caller's transaction.
fn insert_checked(tx: &Connection, record: &RestartRecord) -> Result<()> {
    if record.version != 1 {
        return Err(DaemonError::Store(
            "unsupported watchdog restart record version".to_owned(),
        ));
    }
    tx.execute(
        "INSERT INTO daemon_restart_records
         (id, version, observed_at, last_healthy_at, failed_probes_json)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(id) DO NOTHING",
        params![
            record.id.to_string(),
            record.version,
            record
                .observed_at
                .to_rfc3339_opts(SecondsFormat::Nanos, true),
            record
                .last_healthy_at
                .to_rfc3339_opts(SecondsFormat::Nanos, true),
            serde_json::to_string(&record.failed_probes)?,
        ],
    )?;
    let existing = read_by_id(&tx, record.id)?
        .ok_or_else(|| DaemonError::Store("watchdog restart insert disappeared".to_owned()))?;
    if existing != *record {
        return Err(DaemonError::Store(
            "watchdog restart ID has divergent evidence".to_owned(),
        ));
    }
    Ok(())
}

/// Return the most recent committed restart for health and manager reads.
pub(crate) fn latest(conn: &Connection) -> Result<Option<DaemonRestartRecordV1>> {
    let sql = format!(
        "SELECT {COLUMNS} FROM daemon_restart_records ORDER BY observed_at DESC, id DESC LIMIT 1"
    );
    let row = conn.query_row(&sql, [], read_row).optional()?;
    row.map(|record| record.map(public_record)).transpose()
}

fn read_by_id(conn: &Connection, id: Uuid) -> Result<Option<RestartRecord>> {
    let sql = format!("SELECT {COLUMNS} FROM daemon_restart_records WHERE id=?1");
    conn.query_row(&sql, [id.to_string()], read_row)
        .optional()?
        .transpose()
}

fn read_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<RestartRecord>> {
    let id: String = row.get(0)?;
    let version: u8 = row.get(1)?;
    let observed_at: String = row.get(2)?;
    let last_healthy_at: String = row.get(3)?;
    let failed_probes: String = row.get(4)?;
    Ok((|| {
        Ok(RestartRecord {
            version,
            id: Uuid::parse_str(&id).map_err(|error| DaemonError::Store(error.to_string()))?,
            observed_at: parse_time(&observed_at)?,
            last_healthy_at: parse_time(&last_healthy_at)?,
            failed_probes: serde_json::from_str(&failed_probes)?,
        })
    })())
}

fn parse_time(value: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .map(|time| time.with_timezone(&Utc))
        .map_err(|error| DaemonError::Store(error.to_string()))
}

fn public_record(record: RestartRecord) -> DaemonRestartRecordV1 {
    DaemonRestartRecordV1 {
        id: record.id,
        observed_at: record.observed_at,
        last_healthy_at: record.last_healthy_at,
        failed_probes: record.failed_probes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store_support::restart_record::{
        import_pending_restart_records, sidecar_path, write_restart_record,
    };

    fn fixture() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        migrate_v128(&conn).unwrap();
        conn
    }

    fn record(id: Uuid, observed_at: &str) -> RestartRecord {
        RestartRecord {
            version: 1,
            id,
            observed_at: parse_time(observed_at).unwrap(),
            last_healthy_at: parse_time("2026-09-23T10:00:00.000000001Z").unwrap(),
            failed_probes: vec!["store_probe_timeout".to_owned()],
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn identical_replay_commits_once_but_divergent_id_is_rejected() {
        let conn = fixture();
        let first = record(Uuid::new_v4(), "2026-09-23T10:01:00.000000001Z");
        insert(&conn, &first).unwrap();
        insert(&conn, &first).unwrap();
        let mut conflicting = first.clone();
        conflicting.failed_probes = vec!["rpc_timeout".to_owned()];
        assert!(insert(&conn, &conflicting).is_err());
        let count: i64 = conn
            .query_row("SELECT count(*) FROM daemon_restart_records", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(
            latest(&conn).unwrap().unwrap().failed_probes,
            first.failed_probes
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn latest_uses_observation_time_and_preserves_nanoseconds() {
        let conn = fixture();
        assert!(latest(&conn).unwrap().is_none());
        let newer = record(Uuid::new_v4(), "2026-09-23T10:02:00.123456789Z");
        let older = record(Uuid::new_v4(), "2026-09-23T10:01:00.000000001Z");
        insert(&conn, &newer).unwrap();
        insert(&conn, &older).unwrap();
        let observed = latest(&conn).unwrap().unwrap();
        assert_eq!(observed.id, newer.id);
        assert_eq!(observed.observed_at, newer.observed_at);
        assert_eq!(observed.last_healthy_at, newer.last_healthy_at);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn sidecar_replay_commits_then_unlinks_and_duplicate_replay_is_idempotent() {
        let directory = tempfile::tempdir().unwrap();
        let conn = fixture();
        let restart = record(Uuid::new_v4(), "2026-09-23T10:02:00.123456789Z");
        let path = sidecar_path(directory.path(), restart.id);
        write_restart_record(&path, &restart).unwrap();

        let replay = || {
            import_pending_restart_records(directory.path(), |item| {
                insert(&conn, item).map_err(std::io::Error::other)
            })
        };
        assert_eq!(replay().unwrap(), vec![restart.clone()]);
        assert!(!path.exists());
        assert_eq!(latest(&conn).unwrap().unwrap().id, restart.id);

        // A crash after commit but before unlink can present the same sidecar
        // again on the next boot. The row remains single and unchanged.
        write_restart_record(&path, &restart).unwrap();
        assert_eq!(replay().unwrap(), vec![restart]);
        let count: i64 = conn
            .query_row("SELECT count(*) FROM daemon_restart_records", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 1);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn migrated_evidence_is_immutable() {
        let conn = fixture();
        let restart = record(Uuid::new_v4(), "2026-09-23T10:02:00.123456789Z");
        insert(&conn, &restart).unwrap();
        assert!(
            conn.execute(
                "UPDATE daemon_restart_records SET failed_probes_json='[]' WHERE id=?1",
                [restart.id.to_string()],
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "DELETE FROM daemon_restart_records WHERE id=?1",
                [restart.id.to_string()],
            )
            .is_err()
        );
        assert_eq!(
            latest(&conn).unwrap().unwrap().failed_probes,
            restart.failed_probes
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn catalog_validation_detects_changed_restart_index() {
        let conn = fixture();
        conn.execute_batch(
            "DROP INDEX daemon_restart_records_latest;
             CREATE INDEX daemon_restart_records_latest ON daemon_restart_records(id);",
        )
        .unwrap();
        assert!(
            validate_v128_catalog(&conn)
                .unwrap_err()
                .to_string()
                .contains("V128 daemon_restart_records_latest definition mismatch")
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn store_api_reads_committed_restart_evidence() {
        let store = Store::open_in_memory().unwrap();
        assert!(store.latest_daemon_restart_record().unwrap().is_none());
        let restart = record(Uuid::new_v4(), "2026-09-23T10:02:00.123456789Z");
        store.persist_daemon_restart_record(&restart).unwrap();
        let observed = store.latest_daemon_restart_record().unwrap().unwrap();
        assert_eq!(observed.id, restart.id);
        assert_eq!(observed.failed_probes, restart.failed_probes);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn store_replays_v128_from_exact_v127_and_rejects_catalog_drift_on_reopen() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("seed.db");
        let store = Store::open(&database).unwrap();
        // Rewind the current migration tail so V128 can be replayed from V127.
        crate::store::tests::rewind_post_v121_tail_to(&store.conn, 128);
        store
            .conn
            .execute_batch(
                "DROP TRIGGER daemon_restart_records_no_update;
                 DROP TRIGGER daemon_restart_records_no_delete;
                 DROP INDEX daemon_restart_records_latest;
                 DROP TABLE daemon_restart_records;
                 PRAGMA user_version = 127;",
            )
            .unwrap();
        drop(store);

        let reopened = Store::open(&database).unwrap();
        assert_eq!(
            reopened
                .conn
                .query_row("PRAGMA user_version", [], |row| row.get::<_, i32>(0))
                .unwrap(),
            crate::store::LATEST_SCHEMA_VERSION
        );
        validate_v128_catalog(&reopened.conn).unwrap();
        reopened
            .conn
            .execute_batch(
                "DROP INDEX daemon_restart_records_latest;
                 CREATE INDEX daemon_restart_records_latest ON daemon_restart_records(id);",
            )
            .unwrap();
        drop(reopened);
        assert!(Store::open(&database).is_err());
    }

    /// Distinct lifetime trips the #903 tests import before checking a fence.
    const LIFETIME_TRIPS: usize = 40;

    fn decision_rows(store: &Store) -> i64 {
        store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM daemon_settings
                 WHERE key GLOB 'watchdog_restart_sidecar_decided:*'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn settings_rows(store: &Store) -> i64 {
        store
            .conn
            .query_row("SELECT COUNT(*) FROM daemon_settings", [], |row| row.get(0))
            .unwrap()
    }

    fn restore(store: &Store) -> Option<Vec<Uuid>> {
        store
            .consume_watchdog_recovery_at_restore(Uuid::new_v4(), &std::collections::HashSet::new())
            .unwrap()
    }

    /// One genuine watchdog trip of the incarnation that just stopped: a fresh
    /// ID observed now, after the last restore.
    fn trip(dir: &Path) -> RestartRecord {
        let now = Utc::now();
        let trip = RestartRecord {
            version: 1,
            id: Uuid::new_v4(),
            observed_at: now,
            last_healthy_at: now,
            failed_probes: vec!["store_probe_timeout".to_owned()],
        };
        write_restart_record(&sidecar_path(dir, trip.id), &trip).unwrap();
        trip
    }

    /// Import and restore `LIFETIME_TRIPS` genuine trips, one per boot; each
    /// recovers its own incarnation.
    fn many_imported_trips(store: &Store, dir: &Path) {
        for _ in 0..LIFETIME_TRIPS {
            let trip = trip(dir);
            let import = store.import_watchdog_restart_sidecars(dir);
            assert_eq!(import.applicable, vec![trip.id]);
            assert_eq!(restore(store), Some(Vec::new()));
        }
    }

    /// #903: the decision store is bounded. Durably imported trips are fenced
    /// by their immutable evidence row, so lifetime trips leave the settings
    /// table at the size one trip leaves it, while every trip still recovers.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn many_imported_trips_leave_a_bounded_decision_store_903() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open_test_fixture(&directory.path().join("seed.db")).unwrap();
        let first = trip(directory.path());
        assert_eq!(
            store
                .import_watchdog_restart_sidecars(directory.path())
                .applicable,
            vec![first.id]
        );
        assert_eq!(restore(&store), Some(Vec::new()));
        let after_one_trip = settings_rows(&store);

        many_imported_trips(&store, directory.path());

        assert_eq!(settings_rows(&store), after_one_trip);
        assert_eq!(decision_rows(&store), 0);
        let evidence: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM daemon_restart_records", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(evidence, LIFETIME_TRIPS as i64 + 1);
    }

    /// #903 keeps #5032: an unknown-time sidecar keeps its permanent per-ID
    /// fence however many trips are imported after it, so its later repair
    /// is history; a genuine fresh-ID trip after all of them still recovers.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn an_unknown_time_sidecar_stays_fenced_after_many_imports_903() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open_test_fixture(&directory.path().join("seed.db")).unwrap();
        let unknown = Uuid::new_v4();
        let path = sidecar_path(directory.path(), unknown);
        std::fs::write(&path, b"corrupt evidence").unwrap();
        assert_eq!(
            store
                .import_watchdog_restart_sidecars(directory.path())
                .applicable,
            vec![unknown]
        );
        assert_eq!(restore(&store), Some(Vec::new()));

        many_imported_trips(&store, directory.path());

        let retry = store.import_watchdog_restart_sidecars(directory.path());
        assert_eq!(retry.retained.len(), 1);
        assert_eq!(retry.retained[0].id, unknown);
        assert!(!retry.retained[0].applies);
        assert_eq!(restore(&store), None);
        // Repaired with a time that would classify it as a new trip.
        std::fs::remove_file(&path).unwrap();
        let repaired = RestartRecord {
            version: 1,
            id: unknown,
            observed_at: Utc::now() + chrono::Duration::seconds(1), // test-host-dependencies: allow restore stamps the live clock; a new trip must follow it
            last_healthy_at: Utc::now(),
            failed_probes: vec!["rpc_timeout".to_owned()],
        };
        write_restart_record(&path, &repaired).unwrap();
        let import = store.import_watchdog_restart_sidecars(directory.path());
        assert_eq!(import.imported, vec![repaired]);
        assert_eq!(import.history_only, vec![unknown]);
        assert_eq!(restore(&store), None);
        assert_eq!(decision_rows(&store), 1);

        let fresh = trip(directory.path());
        assert_eq!(
            store
                .import_watchdog_restart_sidecars(directory.path())
                .applicable,
            vec![fresh.id]
        );
        assert_eq!(restore(&store), Some(Vec::new()));
    }

    /// #903 keeps #5032: an imported trip's file that reappears after many
    /// later trips (a failed unlink, a restored backup) stays history,
    /// whether it reappears intact, corrupt or rewritten with a new time.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn a_reappearing_imported_sidecar_stays_history_after_many_imports_903() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open_test_fixture(&directory.path().join("seed.db")).unwrap();
        let old = trip(directory.path());
        let path = sidecar_path(directory.path(), old.id);
        assert_eq!(
            store
                .import_watchdog_restart_sidecars(directory.path())
                .applicable,
            vec![old.id]
        );
        assert_eq!(restore(&store), Some(Vec::new()));

        many_imported_trips(&store, directory.path());

        write_restart_record(&path, &old).unwrap();
        let intact = store.import_watchdog_restart_sidecars(directory.path());
        assert_eq!(intact.imported, vec![old.clone()]);
        assert_eq!(intact.history_only, vec![old.id]);
        assert_eq!(restore(&store), None);

        std::fs::write(&path, b"corrupt evidence").unwrap();
        let corrupt = store.import_watchdog_restart_sidecars(directory.path());
        assert_eq!(corrupt.retained.len(), 1);
        assert_eq!(corrupt.retained[0].id, old.id);
        assert!(!corrupt.retained[0].applies);
        assert_eq!(restore(&store), None);

        std::fs::remove_file(&path).unwrap();
        let mut rewritten = old.clone();
        rewritten.observed_at = Utc::now() + chrono::Duration::seconds(1); // test-host-dependencies: allow restore stamps the live clock; a new trip must follow it
        write_restart_record(&path, &rewritten).unwrap();
        let divergent = store.import_watchdog_restart_sidecars(directory.path());
        assert_eq!(divergent.retained.len(), 1);
        assert!(divergent.retained[0].import_error.contains("divergent"));
        assert!(!divergent.retained[0].applies);
        assert_eq!(restore(&store), None);
        assert_eq!(decision_rows(&store), 0);
    }

    /// #903 keeps #4769/#5032: an import retried before restore (its unlink
    /// failed and the boot stopped) keeps the one obligation, and an import
    /// whose transaction rolled back is decided afresh by its retry.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn retry_and_rollback_before_restore_keep_the_recovery_903() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("seed.db");
        let store = Store::open_test_fixture(&database).unwrap();
        many_imported_trips(&store, directory.path());
        let cut = trip(directory.path());
        assert_eq!(
            store
                .import_watchdog_restart_sidecars(directory.path())
                .applicable,
            vec![cut.id]
        );
        drop(store); // The boot stops after import, before restore.
        let store = Store::open_test_fixture(&database).unwrap();
        write_restart_record(&sidecar_path(directory.path(), cut.id), &cut).unwrap();
        let retry = store.import_watchdog_restart_sidecars(directory.path());
        assert_eq!(retry.history_only, vec![cut.id]);
        assert!(store.watchdog_recovery_pending().unwrap());
        assert_eq!(restore(&store), Some(Vec::new()));

        let rolled_back = trip(directory.path());
        store
            .conn
            .execute_batch(&format!(
                "CREATE TEMP TRIGGER refuse_watchdog_obligation_903
                 BEFORE INSERT ON main.daemon_settings
                 WHEN NEW.key = '{WATCHDOG_RECOVERY_PENDING_KEY}'
                 BEGIN SELECT RAISE(ABORT, 'injected obligation failure'); END"
            ))
            .unwrap();
        let failed = store.import_watchdog_restart_sidecars(directory.path());
        assert_eq!(
            failed.unrecorded.unwrap().sidecars,
            vec![sidecar_path(directory.path(), rolled_back.id)]
        );
        store
            .conn
            .execute_batch("DROP TRIGGER temp.refuse_watchdog_obligation_903")
            .unwrap();
        let retry = store.import_watchdog_restart_sidecars(directory.path());
        assert_eq!(retry.imported, vec![rolled_back.clone()]);
        assert_eq!(retry.applicable, vec![rolled_back.id]);
        assert_eq!(restore(&store), Some(Vec::new()));
        assert_eq!(decision_rows(&store), 0);
    }
}
