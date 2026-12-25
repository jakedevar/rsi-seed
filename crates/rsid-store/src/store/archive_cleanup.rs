//! Durable V102 journal and V103 success projection for ordinary archive cleanup.

use super::Store;
use crate::error::{DaemonError, Result};
use crate::store::sandbox_custody::{self, CustodyCause};
use rsi_common::archive_cleanup::{
    ArchiveCleanupPhaseV1, ArchiveCleanupReceiptV1, ArchiveCleanupSafeCodeV1,
    ArchiveCleanupStatusV1,
};
use rusqlite::{Transaction, TransactionBehavior, params};
use serde::Serialize;
use uuid::Uuid;

pub use rsid_store_archive::store::archive_cleanup::{
    ARCHIVE_CLEANUP_RECOVERY_BATCH, ArchiveCleanupProjectionDelivery, ArchiveCleanupRecoveryCursor,
    ArchiveCleanupRecoveryPage, ArchiveCleanupRun, ArchiveProjectionConsumer,
    ArchiveProjectionConsumerState, NewArchiveCleanupIntent, archive_projection_id,
    archive_topology_digest, digest_field, timestamp,
};
use rsid_store_archive::store::archive_cleanup::{ArchiveCleanup, load_run_on};

#[cfg(any(test, feature = "test-seam"))]
thread_local! {
    static FAIL_NEXT_ARCHIVE_CLEANUP_FINAL_COMMIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(any(test, feature = "test-seam"))]
pub fn fail_next_archive_cleanup_final_commit() {
    FAIL_NEXT_ARCHIVE_CLEANUP_FINAL_COMMIT.with(|flag| flag.set(true));
}

#[cfg(any(test, feature = "test-seam"))]
fn archive_cleanup_final_commit_fault() -> Result<()> {
    if FAIL_NEXT_ARCHIVE_CLEANUP_FINAL_COMMIT.with(|flag| flag.replace(false)) {
        return Err(DaemonError::Store(
            "injected archive cleanup final commit failure".into(),
        ));
    }
    Ok(())
}

#[cfg(not(any(test, feature = "test-seam")))]
fn archive_cleanup_final_commit_fault() -> Result<()> {
    Ok(())
}

#[derive(Serialize)]
struct ArchiveProjectionContent<'a> {
    version: u32,
    projection_id: Uuid,
    run_id: Uuid,
    session_id: Uuid,
    custody_id: Uuid,
    custody_generation: u64,
    projection_kind: &'static str,
    receipt_digest: &'a str,
}

pub(crate) fn validate_v102_catalog(tx: &Transaction<'_>) -> Result<()> {
    let mut statement = tx.prepare(
        "SELECT type,name FROM sqlite_master
         WHERE name LIKE 'archive_cleanup_%' AND name NOT LIKE 'sqlite_autoindex_%'
         ORDER BY type,name",
    )?;
    let actual = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let expected = super::V112_ARCHIVE_CATALOG_OBJECTS
        .into_iter()
        .map(|(kind, name)| (kind.to_string(), name.to_string()))
        .collect::<Vec<_>>();
    if actual != expected {
        return Err(DaemonError::Store(format!(
            "V102 archive cleanup catalog mismatch: {actual:?}"
        )));
    }
    Ok(())
}

pub(crate) fn validate_v103_catalog(tx: &Transaction<'_>) -> Result<()> {
    let mut statement = tx.prepare(
        "SELECT type,name FROM sqlite_master
         WHERE (name LIKE 'archive_cleanup_success_projection%'
                OR name LIKE 'archive_cleanup_projection_consumer%')
           AND name NOT LIKE 'sqlite_autoindex_%'
         ORDER BY type,name",
    )?;
    let actual = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let expected = super::V113_ARCHIVE_PROJECTION_CATALOG_OBJECTS
        .into_iter()
        .map(|(kind, name)| (kind.to_string(), name.to_string()))
        .collect::<Vec<_>>();
    if actual != expected {
        return Err(DaemonError::Store(format!(
            "V103 archive projection catalog mismatch: {actual:?}"
        )));
    }
    Ok(())
}

fn insert_v103_projection_on(
    tx: &Transaction<'_>,
    run_id: Uuid,
    session_id: Uuid,
    custody_id: Uuid,
    custody_generation: u64,
    receipt_digest: &str,
    delivered: bool,
    now: &str,
) -> Result<Uuid> {
    let projection_id = archive_projection_id(run_id);
    let canonical_json = serde_json::to_string(&ArchiveProjectionContent {
        version: 1,
        projection_id,
        run_id,
        session_id,
        custody_id,
        custody_generation,
        projection_kind: "session_archived",
        receipt_digest,
    })
    .map_err(|error| DaemonError::Store(error.to_string()))?;
    let projection_digest = digest_field("archive-cleanup-success-projection-v1", &canonical_json);
    let delivery_state = if delivered { "delivered" } else { "pending" };
    let delivered_at = delivered.then_some(now);
    tx.execute(
        "INSERT INTO archive_cleanup_success_projections(
             projection_id,run_id,session_id,custody_id,custody_generation,
             projection_kind,schema_version,canonical_json,projection_digest,receipt_digest,
             delivery_state,row_version,attempt_count,first_attempt_at,last_attempt_at,
             delivered_at,created_at,updated_at)
         VALUES(?1,?2,?3,?4,?5,'session_archived',1,?6,?7,?8,?9,1,0,NULL,NULL,?10,?11,?11)",
        params![
            projection_id.to_string(),
            run_id.to_string(),
            session_id.to_string(),
            custody_id.to_string(),
            custody_generation as i64,
            canonical_json,
            projection_digest,
            receipt_digest,
            delivery_state,
            delivered_at,
            now,
        ],
    )?;
    for consumer in ArchiveProjectionConsumer::ALL {
        tx.execute(
            "INSERT INTO archive_cleanup_projection_consumers(
                 projection_id,consumer_kind,delivery_state,row_version,attempt_count,
                 first_attempt_at,last_attempt_at,delivered_at,created_at,updated_at)
             VALUES(?1,?2,?3,1,0,NULL,NULL,?4,?5,?5)",
            params![
                projection_id.to_string(),
                consumer.as_str(),
                delivery_state,
                delivered_at,
                now,
            ],
        )?;
    }
    Ok(projection_id)
}

pub(crate) fn backfill_v103_settled_projections(tx: &Transaction<'_>) -> Result<()> {
    let rows = {
        let mut statement = tx.prepare(
            "SELECT run_id,session_id,custody_id,custody_generation,receipt_digest,settled_at
             FROM archive_cleanup_runs
             WHERE phase='settled'
             ORDER BY run_id",
        )?;
        statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?
    };
    for (run_id, session_id, custody_id, generation, receipt_digest, settled_at) in rows {
        insert_v103_projection_on(
            tx,
            Uuid::parse_str(&run_id).map_err(|error| DaemonError::Store(error.to_string()))?,
            Uuid::parse_str(&session_id).map_err(|error| DaemonError::Store(error.to_string()))?,
            Uuid::parse_str(&custody_id).map_err(|error| DaemonError::Store(error.to_string()))?,
            u64::try_from(generation).map_err(|_| {
                DaemonError::Store("invalid archive projection custody generation".into())
            })?,
            &receipt_digest,
            true,
            &settled_at,
        )?;
    }
    Ok(())
}

pub(crate) fn validate_v103_projection_rows(tx: &Transaction<'_>) -> Result<()> {
    let invalid: i64 = tx.query_row(
        "SELECT count(*) FROM archive_cleanup_success_projections projection
         LEFT JOIN archive_cleanup_runs run ON run.run_id=projection.run_id
         WHERE run.run_id IS NULL OR run.phase!='settled'
            OR run.session_id!=projection.session_id OR run.custody_id!=projection.custody_id
            OR run.custody_generation!=projection.custody_generation
            OR run.receipt_digest!=projection.receipt_digest
            OR (SELECT count(*) FROM archive_cleanup_projection_consumers consumer
                WHERE consumer.projection_id=projection.projection_id)!=3",
        [],
        |row| row.get(0),
    )?;
    if invalid != 0 {
        return Err(DaemonError::Store(format!(
            "V103 archive projection validation found {invalid} invalid row(s)"
        )));
    }
    let settled: i64 = tx.query_row(
        "SELECT count(*) FROM archive_cleanup_runs WHERE phase='settled'",
        [],
        |row| row.get(0),
    )?;
    let projections: i64 = tx.query_row(
        "SELECT count(*) FROM archive_cleanup_success_projections",
        [],
        |row| row.get(0),
    )?;
    if settled != projections {
        return Err(DaemonError::Store(format!(
            "V103 archive projection cardinality mismatch: settled={settled}, projections={projections}"
        )));
    }
    Ok(())
}

impl Store {
    pub fn insert_archive_cleanup_intent(
        &mut self,
        intent: &NewArchiveCleanupIntent,
    ) -> Result<ArchiveCleanupRun> {
        ArchiveCleanup {
            conn: &mut self.conn,
        }
        .insert_archive_cleanup_intent(intent)
    }

    pub fn archive_cleanup_run(&self, run_id: Uuid) -> Result<Option<ArchiveCleanupRun>> {
        ArchiveCleanup { conn: &self.conn }.archive_cleanup_run(run_id)
    }

    pub fn latest_archive_cleanup_for_session(
        &self,
        session_id: Uuid,
    ) -> Result<Option<ArchiveCleanupRun>> {
        ArchiveCleanup { conn: &self.conn }.latest_archive_cleanup_for_session(session_id)
    }

    pub fn archive_cleanup_status(&self, session_id: Uuid) -> Result<ArchiveCleanupStatusV1> {
        ArchiveCleanup { conn: &self.conn }.archive_cleanup_status(session_id)
    }

    pub fn verify_archive_cleanup_unarchive_gate(&self, session_id: Uuid) -> Result<()> {
        ArchiveCleanup { conn: &self.conn }.verify_archive_cleanup_unarchive_gate(session_id)
    }

    pub fn current_settled_archive_cleanup_receipt(
        &self,
        session_id: Uuid,
    ) -> Result<Option<ArchiveCleanupReceiptV1>> {
        ArchiveCleanup { conn: &self.conn }.current_settled_archive_cleanup_receipt(session_id)
    }

    pub fn pending_archive_cleanup_projections(
        &self,
        session_id: Option<Uuid>,
        limit: u32,
    ) -> Result<Vec<ArchiveCleanupProjectionDelivery>> {
        ArchiveCleanup { conn: &self.conn }.pending_archive_cleanup_projections(session_id, limit)
    }

    pub fn archive_cleanup_projection_recovery_page(
        &self,
        memory_available: bool,
        limit: u32,
    ) -> Result<Vec<ArchiveCleanupProjectionDelivery>> {
        ArchiveCleanup { conn: &self.conn }
            .archive_cleanup_projection_recovery_page(memory_available, limit)
    }

    pub fn archive_cleanup_projection_session_page(
        &self,
        session_id: Uuid,
        memory_available: bool,
        limit: u32,
    ) -> Result<Vec<ArchiveCleanupProjectionDelivery>> {
        ArchiveCleanup { conn: &self.conn }.archive_cleanup_projection_session_page(
            session_id,
            memory_available,
            limit,
        )
    }

    pub fn begin_archive_cleanup_projection_consumer(
        &mut self,
        projection_id: Uuid,
        consumer: ArchiveProjectionConsumer,
    ) -> Result<bool> {
        ArchiveCleanup {
            conn: &mut self.conn,
        }
        .begin_archive_cleanup_projection_consumer(projection_id, consumer)
    }

    pub fn archive_cleanup_projection_consumer_state(
        &self,
        projection_id: Uuid,
        consumer: ArchiveProjectionConsumer,
    ) -> Result<Option<ArchiveProjectionConsumerState>> {
        ArchiveCleanup { conn: &self.conn }
            .archive_cleanup_projection_consumer_state(projection_id, consumer)
    }

    pub fn complete_archive_cleanup_projection_consumer(
        &mut self,
        projection_id: Uuid,
        consumer: ArchiveProjectionConsumer,
    ) -> Result<()> {
        ArchiveCleanup {
            conn: &mut self.conn,
        }
        .complete_archive_cleanup_projection_consumer(projection_id, consumer)
    }

    pub fn advance_archive_cleanup_phase(
        &mut self,
        run_id: Uuid,
        expected_phase: ArchiveCleanupPhaseV1,
        expected_row_version: u64,
        next_phase: ArchiveCleanupPhaseV1,
        event_code: &str,
        marker: Option<(&str, &str)>,
    ) -> Result<ArchiveCleanupRun> {
        ArchiveCleanup {
            conn: &mut self.conn,
        }
        .advance_archive_cleanup_phase(
            run_id,
            expected_phase,
            expected_row_version,
            next_phase,
            event_code,
            marker,
        )
    }

    pub fn terminate_archive_cleanup_run(
        &mut self,
        run_id: Uuid,
        expected_phase: ArchiveCleanupPhaseV1,
        expected_row_version: u64,
        next_phase: ArchiveCleanupPhaseV1,
        safe_code: ArchiveCleanupSafeCodeV1,
        detail_code: Option<&str>,
    ) -> Result<()> {
        ArchiveCleanup {
            conn: &mut self.conn,
        }
        .terminate_archive_cleanup_run(
            run_id,
            expected_phase,
            expected_row_version,
            next_phase,
            safe_code,
            detail_code,
        )
    }

    pub fn archive_cleanup_recovery_page(
        &self,
        cursor: Option<&ArchiveCleanupRecoveryCursor>,
        limit: u32,
    ) -> Result<ArchiveCleanupRecoveryPage> {
        ArchiveCleanup { conn: &self.conn }.archive_cleanup_recovery_page(cursor, limit)
    }

    pub fn archive_cleanup_lineage_successor_count(&self, session_id: Uuid) -> Result<u64> {
        ArchiveCleanup { conn: &self.conn }.archive_cleanup_lineage_successor_count(session_id)
    }

    pub fn finalize_archive_cleanup(
        &mut self,
        run_id: Uuid,
        expected_row_version: u64,
    ) -> Result<ArchiveCleanupReceiptV1> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let run = load_run_on(&tx, run_id)?.ok_or_else(|| {
            DaemonError::Store("archive cleanup finalization run is unavailable".into())
        })?;
        if run.phase != ArchiveCleanupPhaseV1::WorktreeRemoved
            || run.row_version != expected_row_version
            || run.removal_authority_json.is_none()
            || run.removal_authority_digest.is_none()
        {
            return Err(DaemonError::Store(
                "archive cleanup finalization fence is invalid".into(),
            ));
        }
        let children: i64 = tx.query_row(
            "SELECT count(*) FROM sessions WHERE parent_id=?1",
            [run.session_id.to_string()],
            |row| row.get(0),
        )?;
        let participants: i64 = tx.query_row(
            "SELECT count(*) FROM sessions WHERE sandbox_custody_id=?1",
            [run.custody_id.to_string()],
            |row| row.get(0),
        )?;
        let lineage_successors: i64 = tx.query_row(
            "SELECT count(*) FROM sessions WHERE continued_from=?1",
            [run.session_id.to_string()],
            |row| row.get(0),
        )?;
        if children != 0 || participants != 1 || lineage_successors != 0 {
            return Err(DaemonError::Store(
                "archive cleanup final Session topology changed".into(),
            ));
        }
        super::successor_reservations::reject_nonterminal_agent_successor_lead_clear_on(
            &tx,
            run.session_id,
        )?;
        let current_topology: (
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<i64>,
        ) = tx.query_row(
            "SELECT session_kind,status,updated_at,parent_id,continued_from,title,
                    agent_role,epic_spawn_ordinal FROM sessions WHERE id=?1",
            [run.session_id.to_string()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            },
        )?;
        let current_parent = current_topology
            .3
            .as_deref()
            .map(Uuid::parse_str)
            .transpose()
            .map_err(|_| DaemonError::Store("archive parent identity is malformed".into()))?;
        let current_continued = current_topology
            .4
            .as_deref()
            .map(Uuid::parse_str)
            .transpose()
            .map_err(|_| DaemonError::Store("archive lineage identity is malformed".into()))?;
        let current_ordinal = current_topology
            .7
            .map(u32::try_from)
            .transpose()
            .map_err(|_| DaemonError::Store("archive ordinal identity is malformed".into()))?;
        let current_topology_digest = archive_topology_digest(
            run.session_id,
            &current_topology.0,
            &current_topology.1,
            &current_topology.2,
            current_parent,
            current_continued,
            current_topology.5.as_deref(),
            current_topology.6.as_deref(),
            current_ordinal,
        )?;
        if current_topology_digest != run.topology_digest {
            return Err(DaemonError::Store(
                "archive cleanup final topology fence drifted".into(),
            ));
        }
        let now = timestamp();
        let changed = tx.execute(
            "UPDATE sessions SET status='Archived',pending_archive=0,
                    retry_attempt=COALESCE(max_retries,retry_attempt),updated_at=?1
             WHERE id=?2 AND status=?3 AND updated_at=?4 AND session_kind=?5
               AND sandbox_custody_id=?6 AND sandbox_kind='GitWorktree'
               AND sandbox_root=?7 AND sandbox_branch=?8 AND sandbox_cleanup_state='Live'",
            params![
                now,
                run.session_id.to_string(),
                run.session_status,
                run.session_updated_at,
                run.session_kind,
                run.custody_id.to_string(),
                run.original_root,
                run.source_ref.strip_prefix("refs/heads/").unwrap_or(""),
            ],
        )?;
        if changed != 1 {
            return Err(DaemonError::Store(
                "archive cleanup final Session fence drifted".into(),
            ));
        }
        Store::cancel_queued_recovery_for_archive_on(&tx, run.session_id)?;
        Store::resolve_c5_autofile_pending_tx(&tx, run.session_id)?;
        tx.execute(
            "UPDATE sessions SET lead_session_id=NULL,updated_at=?1
             WHERE lead_session_id=?2 AND session_kind IN ('Group','Epic')",
            params![now, run.session_id.to_string()],
        )?;
        sandbox_custody::transition_terminal_root_tx(
            &tx,
            run.custody_id,
            run.custody_generation,
            CustodyCause::Purge,
            "purged",
            "tombstoned",
            "historical_purged",
            None,
        )?;

        let receipt = run.settle(&tx, expected_row_version, &now)?;
        insert_v103_projection_on(
            &tx,
            run_id,
            receipt.session_id,
            receipt.custody_id,
            receipt.custody_generation,
            receipt.receipt_digest.as_str(),
            false,
            &now,
        )?;
        archive_cleanup_final_commit_fault()?;
        tx.commit()?;
        Ok(receipt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn archive_cleanup_status_for_a_session_without_a_run_9161() {
        let store = Store::open_in_memory().unwrap();
        let session_id = Uuid::new_v4();
        let status = store.archive_cleanup_status(session_id).unwrap();
        assert_eq!(status.session_id, session_id);
        assert_eq!(status.safe_code, ArchiveCleanupSafeCodeV1::NotApplicable);
    }
}
