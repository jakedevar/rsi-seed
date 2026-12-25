//! Durable journal and absent-root custody adoption for Epic R R-a1.
use super::Store;
use super::manager_ledger::WorkRecord;
use super::sandbox_custody::{CustodyCause, transition_terminal_root_tx};
use crate::error::{DaemonError, Result};
use chrono::{SecondsFormat, Utc};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};
use uuid::Uuid;

fn timestamp() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn sql_generation(value: u64) -> Result<i64> {
    i64::try_from(value)
        .map_err(|_| DaemonError::Store("custody generation exceeds SQLite INTEGER".into()))
}

fn sql_count(value: i64) -> Result<usize> {
    usize::try_from(value)
        .map_err(|_| DaemonError::Store("sandbox reclaim row count is invalid".into()))
}

/// #9159: decode the payload text, so a key the Value view would collapse still fails; only a record with both flags is finished.
fn finished_work_record(payload_json: &str) -> bool {
    serde_json::from_str::<WorkRecord>(payload_json)
        .is_ok_and(|work| work.acceptance.is_some() && work.integration.is_some())
}

// RSI-RELEASED-MIGRATION-BEGIN: v131-sandbox-reclaim-journal-schema
#[allow(clippy::too_many_lines)]
pub(crate) fn apply_sandbox_reclaim_journal_migration(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE sandbox_reclaim_runs (
            run_id TEXT PRIMARY KEY,
            trigger TEXT NOT NULL CHECK(trigger IN ('startup','pressure','periodic','operator','manager')),
            dry_run INTEGER NOT NULL CHECK(dry_run IN (0,1)),
            requested_max INTEGER NOT NULL CHECK(requested_max > 0),
            manager_operation_id TEXT,
            started_at TEXT NOT NULL,
            finished_at TEXT,
            stop_reason TEXT,
            free_bytes_before INTEGER CHECK(free_bytes_before IS NULL OR free_bytes_before >= 0),
            free_bytes_after INTEGER CHECK(free_bytes_after IS NULL OR free_bytes_after >= 0),
            adopted_count INTEGER NOT NULL DEFAULT 0 CHECK(adopted_count >= 0),
            reclaimed_count INTEGER NOT NULL DEFAULT 0 CHECK(reclaimed_count >= 0),
            retained_count INTEGER NOT NULL DEFAULT 0 CHECK(retained_count >= 0),
            reclaimed_bytes INTEGER NOT NULL DEFAULT 0 CHECK(reclaimed_bytes >= 0),
            row_version INTEGER NOT NULL DEFAULT 1 CHECK(row_version > 0),
            CHECK(finished_at IS NULL OR finished_at >= started_at)
        );
        CREATE TABLE sandbox_reclaim_items (
            run_id TEXT NOT NULL REFERENCES sandbox_reclaim_runs(run_id) ON DELETE RESTRICT,
            custody_id TEXT NOT NULL REFERENCES sandbox_custody_roots(custody_id) ON DELETE RESTRICT,
            generation INTEGER NOT NULL CHECK(generation > 0),
            owner_session_id TEXT REFERENCES sessions(id) ON DELETE RESTRICT,
            owner_status TEXT,
            owner_updated_at TEXT,
            class TEXT NOT NULL CHECK(class IN ('clean','dirty_preserve','absent_adopted','retained')),
            effectful INTEGER NOT NULL CHECK(effectful IN (0,1)),
            sandbox_root TEXT NOT NULL,
            sandbox_branch TEXT NOT NULL,
            branch_oid TEXT,
            preserve_ref TEXT,
            preserve_oid TEXT,
            ignored_summary_json TEXT NOT NULL DEFAULT '[]' CHECK(json_valid(ignored_summary_json)),
            bytes_estimate INTEGER NOT NULL DEFAULT 0 CHECK(bytes_estimate >= 0),
            phase TEXT NOT NULL CHECK(phase IN ('intent','target_pending','quarantined','preserved','removed','settled','retained','refused','recovery_required')),
            reason_code TEXT,
            row_version INTEGER NOT NULL DEFAULT 1 CHECK(row_version > 0),
            updated_at TEXT NOT NULL,
            PRIMARY KEY(run_id,custody_id)
        );
        CREATE TABLE sandbox_reclaim_recreations (
            recreation_id TEXT PRIMARY KEY CHECK(rsi_uuid_is_canonical(recreation_id)),
            session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE RESTRICT
                CHECK(rsi_uuid_is_canonical(session_id)),
            old_custody_id TEXT NOT NULL REFERENCES sandbox_custody_roots(custody_id) ON DELETE RESTRICT
                CHECK(rsi_uuid_is_canonical(old_custody_id)),
            new_allocation_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(new_allocation_id)),
            new_root TEXT NOT NULL UNIQUE,
            new_custody_id TEXT REFERENCES sandbox_custody_roots(custody_id) ON DELETE RESTRICT
                CHECK(new_custody_id IS NULL OR rsi_uuid_is_canonical(new_custody_id)),
            branch TEXT NOT NULL,
            recorded_oid TEXT NOT NULL
                CHECK(length(recorded_oid)=40 AND recorded_oid=lower(recorded_oid) AND recorded_oid NOT GLOB '*[^0-9a-f]*'),
            checkout_oid TEXT
                CHECK(checkout_oid IS NULL OR (length(checkout_oid)=40 AND checkout_oid=lower(checkout_oid) AND checkout_oid NOT GLOB '*[^0-9a-f]*')),
            preserve_ref TEXT,
            preserve_restored INTEGER NOT NULL CHECK(preserve_restored IN (0,1)),
            restore_skip_reason TEXT,
            phase TEXT NOT NULL CHECK(phase IN ('intent','worktree_added','linked','abandoned','refused')),
            reason_code TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            CHECK((phase='linked') = (new_custody_id IS NOT NULL)),
            CHECK(phase NOT IN ('worktree_added','linked') OR checkout_oid IS NOT NULL)
        );
        CREATE INDEX sandbox_reclaim_runs_open ON sandbox_reclaim_runs(started_at,run_id) WHERE finished_at IS NULL;
        CREATE UNIQUE INDEX sandbox_reclaim_runs_manager_operation_unique
            ON sandbox_reclaim_runs(manager_operation_id) WHERE manager_operation_id IS NOT NULL;
        CREATE INDEX sandbox_reclaim_items_phase ON sandbox_reclaim_items(phase,updated_at,run_id);
        CREATE UNIQUE INDEX sandbox_reclaim_items_one_effectful_per_generation
            ON sandbox_reclaim_items(custody_id,generation) WHERE effectful=1;
        CREATE UNIQUE INDEX sandbox_reclaim_recreations_one_open_per_session
            ON sandbox_reclaim_recreations(session_id) WHERE phase IN ('intent','worktree_added');
        CREATE TRIGGER sandbox_reclaim_runs_identity_immutable BEFORE UPDATE ON sandbox_reclaim_runs
          WHEN NEW.run_id!=OLD.run_id OR NEW.trigger!=OLD.trigger OR NEW.dry_run!=OLD.dry_run OR NEW.requested_max!=OLD.requested_max OR NEW.manager_operation_id IS NOT OLD.manager_operation_id OR NEW.started_at!=OLD.started_at
          BEGIN SELECT RAISE(ABORT,'sandbox reclaim run identity is immutable'); END;
        CREATE TRIGGER sandbox_reclaim_runs_no_delete BEFORE DELETE ON sandbox_reclaim_runs
          BEGIN SELECT RAISE(ABORT,'sandbox reclaim runs are retained'); END;
        CREATE TRIGGER sandbox_reclaim_items_identity_immutable BEFORE UPDATE ON sandbox_reclaim_items
          WHEN NEW.run_id!=OLD.run_id OR NEW.custody_id!=OLD.custody_id OR NEW.generation!=OLD.generation OR NEW.owner_session_id IS NOT OLD.owner_session_id OR NEW.owner_status IS NOT OLD.owner_status OR NEW.owner_updated_at IS NOT OLD.owner_updated_at OR NEW.class!=OLD.class OR NEW.effectful!=OLD.effectful OR NEW.sandbox_root!=OLD.sandbox_root OR NEW.sandbox_branch!=OLD.sandbox_branch OR NEW.branch_oid IS NOT OLD.branch_oid
          BEGIN SELECT RAISE(ABORT,'sandbox reclaim item identity is immutable'); END;
        CREATE TRIGGER sandbox_reclaim_items_phase_forward BEFORE UPDATE OF phase ON sandbox_reclaim_items
          WHEN NOT (
            NEW.phase=OLD.phase OR
            (OLD.phase='intent' AND NEW.phase IN ('target_pending','quarantined','settled','retained','refused','recovery_required')) OR
            (OLD.phase='target_pending' AND NEW.phase IN ('quarantined','retained','refused','recovery_required')) OR
            (OLD.phase='quarantined' AND NEW.phase IN ('preserved','removed','retained','recovery_required')) OR
            (OLD.phase='preserved' AND NEW.phase IN ('removed','retained','recovery_required')) OR
            (OLD.phase='removed' AND NEW.phase IN ('settled','recovery_required'))
          ) BEGIN SELECT RAISE(ABORT,'sandbox reclaim item phase must move forward'); END;
        CREATE TRIGGER sandbox_reclaim_items_no_delete BEFORE DELETE ON sandbox_reclaim_items
          BEGIN SELECT RAISE(ABORT,'sandbox reclaim items are retained'); END;
        CREATE TRIGGER sandbox_reclaim_recreations_identity_immutable BEFORE UPDATE ON sandbox_reclaim_recreations
          WHEN NEW.recreation_id!=OLD.recreation_id OR NEW.session_id!=OLD.session_id OR
            NEW.old_custody_id!=OLD.old_custody_id OR NEW.new_allocation_id!=OLD.new_allocation_id OR
            NEW.new_root!=OLD.new_root OR NEW.branch!=OLD.branch OR NEW.recorded_oid!=OLD.recorded_oid OR
            NEW.preserve_ref IS NOT OLD.preserve_ref OR NEW.created_at!=OLD.created_at
          BEGIN SELECT RAISE(ABORT,'sandbox reclaim recreation identity is immutable'); END;
        CREATE TRIGGER sandbox_reclaim_recreations_phase_forward BEFORE UPDATE OF phase ON sandbox_reclaim_recreations
          WHEN NOT (
            NEW.phase=OLD.phase OR
            (OLD.phase='intent' AND NEW.phase='worktree_added') OR
            (OLD.phase IN ('intent','worktree_added') AND NEW.phase IN ('abandoned','refused')) OR
            (OLD.phase='worktree_added' AND NEW.phase='linked')
          ) BEGIN SELECT RAISE(ABORT,'sandbox reclaim recreation phase must move forward'); END;
        CREATE TRIGGER sandbox_reclaim_recreations_no_delete BEFORE DELETE ON sandbox_reclaim_recreations
          BEGIN SELECT RAISE(ABORT,'sandbox reclaim recreations are retained'); END;"
    )?;
    Ok(())
}
// RSI-RELEASED-MIGRATION-END: v131-sandbox-reclaim-journal-schema

#[derive(Debug, Clone)]
pub(crate) struct AbsentRootCandidate {
    pub custody_id: Uuid,
    pub generation: u64,
    pub state: String,
    pub owner_session_id: Option<Uuid>,
    pub owner_status: Option<String>,
    pub owner_updated_at: Option<String>,
    pub sandbox_root: String,
    pub sandbox_branch: String,
    pub allocation_id: Option<String>,
    pub canonical_repo_dir: String,
}

#[derive(Debug, Clone)]
pub(crate) struct RecoveryRequiredSettlementRoot {
    pub run_id: Uuid,
    pub session_id: Uuid,
    pub sandbox_root: String,
    pub source_oid: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnrecoverableSettlementItem {
    pub run_id: String,
    pub session_id: String,
    pub source_ref: String,
    pub source_oid: String,
    pub reason_code: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdoptionOutcome {
    Adopted,
    Retained(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchivedSandboxPurgeCandidate {
    pub custody_id: Uuid,
    pub generation: u64,
    pub allocation_id: Uuid,
    pub session_id: Uuid,
    pub updated_at: String,
    pub canonical_repo_dir: String,
    pub sandbox_root: String,
    pub sandbox_branch: String,
    pub source_commit: String,
}

impl Store {
    pub fn archived_sandbox_purge_candidates(
        &self,
        after: Option<(String, Uuid)>,
        max_count: usize,
    ) -> Result<Vec<ArchivedSandboxPurgeCandidate>> {
        let max_count = u32::try_from(max_count)
            .map_err(|_| DaemonError::Store("candidate limit exceeds SQLite bounds".into()))?;
        let after_ts = after.as_ref().map(|(updated_at, _)| updated_at.as_str());
        let after_id = after.as_ref().map(|(_, session_id)| session_id.to_string());
        let mut statement = self.conn.prepare(
            "SELECT r.custody_id,r.generation,r.allocation_id,s.id,s.updated_at,
                    r.canonical_repo_dir,r.sandbox_root,r.sandbox_branch,
                    r.source_commit
               FROM sessions s
               JOIN sandbox_custody_roots r ON r.custody_id=s.sandbox_custody_id
              WHERE s.status='Archived'
                AND s.sandbox_kind='GitWorktree'
                AND s.sandbox_cleanup_state='Live'
                AND s.pending_archive=0
                AND r.state='live'
                AND r.validation_state='verified'
                AND r.owner_session_id=s.id
                AND r.reserved_effects=0
                AND r.active_effects=0
                AND NOT EXISTS (
                    SELECT 1 FROM sessions lead
                     WHERE lead.lead_session_id=s.id
                       AND lead.status NOT IN ('Archived','Deleted')
                )
                AND NOT EXISTS (
                    SELECT 1 FROM sessions child
                     WHERE child.parent_id=s.id
                       AND child.status IN ('Starting','Running','WaitingApproval')
                )
                AND (?2 IS NULL OR s.updated_at > ?2 OR (s.updated_at = ?2 AND s.id > ?3))
              ORDER BY s.updated_at ASC, s.id ASC LIMIT ?1",
        )?;
        let rows = statement.query_map(
            params![i64::from(max_count), after_ts, after_id.as_deref()],
            |row| {
                Ok(ArchivedSandboxPurgeCandidate {
                    custody_id: Uuid::parse_str(&row.get::<_, String>(0)?).map_err(|_| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Text,
                            "invalid custody UUID".into(),
                        )
                    })?,
                    generation: u64::try_from(row.get::<_, i64>(1)?).map_err(|_| {
                        rusqlite::Error::FromSqlConversionFailure(
                            1,
                            rusqlite::types::Type::Integer,
                            "invalid custody generation".into(),
                        )
                    })?,
                    allocation_id: Uuid::parse_str(&row.get::<_, String>(2)?).map_err(|_| {
                        rusqlite::Error::FromSqlConversionFailure(
                            2,
                            rusqlite::types::Type::Text,
                            "invalid allocation UUID".into(),
                        )
                    })?,
                    session_id: Uuid::parse_str(&row.get::<_, String>(3)?).map_err(|_| {
                        rusqlite::Error::FromSqlConversionFailure(
                            3,
                            rusqlite::types::Type::Text,
                            "invalid session UUID".into(),
                        )
                    })?,
                    updated_at: row.get(4)?,
                    canonical_repo_dir: row.get(5)?,
                    sandbox_root: row.get(6)?,
                    sandbox_branch: row.get(7)?,
                    source_commit: row.get(8)?,
                })
            },
        )?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// #9125: how many candidates the archived-sandbox purge has left, counted in one row with the same predicate.
    pub fn archived_sandbox_purge_backlog_count(&self) -> Result<u64> {
        let candidates: i64 = self.conn.query_row(
            "SELECT COUNT(*)
               FROM sessions s
               JOIN sandbox_custody_roots r ON r.custody_id=s.sandbox_custody_id
              WHERE s.status='Archived'
                AND s.sandbox_kind='GitWorktree'
                AND s.sandbox_cleanup_state='Live'
                AND s.pending_archive=0
                AND r.state='live'
                AND r.validation_state='verified'
                AND r.owner_session_id=s.id
                AND r.reserved_effects=0
                AND r.active_effects=0
                AND NOT EXISTS (
                    SELECT 1 FROM sessions lead
                     WHERE lead.lead_session_id=s.id
                       AND lead.status NOT IN ('Archived','Deleted')
                )
                AND NOT EXISTS (
                    SELECT 1 FROM sessions child
                     WHERE child.parent_id=s.id
                       AND child.status IN ('Starting','Running','WaitingApproval')
                )",
            [],
            |row| row.get(0),
        )?;
        u64::try_from(candidates)
            .map_err(|_| DaemonError::Store("archived sandbox backlog count is invalid".into()))
    }

    /// #9134: per candidate, whether this exact measured root is still eligible by the backlog predicate; one prepared statement serves the slice.
    pub fn archived_sandbox_purge_candidates_are_eligible(
        &self,
        candidates: &[ArchivedSandboxPurgeCandidate],
    ) -> Result<Vec<bool>> {
        let mut statement = self.conn.prepare(
            "SELECT EXISTS(SELECT 1 FROM sessions s JOIN sandbox_custody_roots r
                                  ON r.custody_id=s.sandbox_custody_id
                                  WHERE s.id=?1 AND s.sandbox_custody_id=?2
                                    AND s.status='Archived'
                                    AND s.sandbox_kind='GitWorktree'
                                    AND s.sandbox_cleanup_state='Live'
                                    AND s.pending_archive=0
                                    AND s.updated_at=?3
                                    AND r.state='live'
                                    AND r.validation_state='verified'
                                    AND r.owner_session_id=s.id
                                    AND r.generation=?4
                                    AND r.reserved_effects=0
                                    AND r.active_effects=0
                                    AND NOT EXISTS (
                                        SELECT 1 FROM sessions lead
                                         WHERE lead.lead_session_id=s.id
                                           AND lead.status NOT IN ('Archived','Deleted')
                                    )
                                    AND NOT EXISTS (
                                        SELECT 1 FROM sessions child
                                         WHERE child.parent_id=s.id
                                           AND child.status IN ('Starting','Running','WaitingApproval')
                                    ))",
        )?;
        let mut verdicts = Vec::with_capacity(candidates.len());
        for candidate in candidates {
            verdicts.push(statement.query_row(
                params![
                    candidate.session_id.to_string(),
                    candidate.custody_id.to_string(),
                    candidate.updated_at,
                    sql_generation(candidate.generation)?
                ],
                |row| row.get(0),
            )?);
        }
        Ok(verdicts)
    }

    pub fn archived_sandbox_purge_candidate_is_current(
        &self,
        candidate: &ArchivedSandboxPurgeCandidate,
    ) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions s JOIN sandbox_custody_roots r
                                  ON r.custody_id=s.sandbox_custody_id
                                  WHERE s.id=?1 AND s.sandbox_custody_id=?2
                                    AND s.status='Archived'
                                    AND s.sandbox_kind='GitWorktree'
                                    AND s.sandbox_cleanup_state='Live'
                                    AND s.pending_archive=0
                                    AND s.updated_at=?3
                                    AND r.state='live'
                                    AND r.validation_state='verified'
                                    AND r.owner_session_id=s.id
                                    AND r.generation=?4
                                    AND r.reserved_effects=0
                                    AND r.active_effects=0)",
            params![
                candidate.session_id.to_string(),
                candidate.custody_id.to_string(),
                candidate.updated_at,
                sql_generation(candidate.generation)?
            ],
            |row| row.get(0),
        )?)
    }

    /// #9125: sandbox custody purges and allocations since `since`, so a purge pass reports its rate.
    pub fn sandbox_custody_activity_since(&self, since: &str) -> Result<(u64, u64)> {
        let (purged, created) = self.conn.query_row(
            "SELECT COALESCE(SUM(event_kind='tombstoned' AND cause='purge'),0),
                    COALESCE(SUM(event_kind='allocated'),0)
               FROM sandbox_custody_events
              WHERE occurred_at >= ?1",
            [since],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )?;
        Ok((
            u64::try_from(purged)
                .map_err(|_| DaemonError::Store("custody purge count is invalid".into()))?,
            u64::try_from(created)
                .map_err(|_| DaemonError::Store("custody allocation count is invalid".into()))?,
        ))
    }

    pub fn finalize_archived_sandbox_purge(
        &mut self,
        candidate: &ArchivedSandboxPurgeCandidate,
    ) -> Result<()> {
        let transaction = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let session_archived: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions s JOIN sandbox_custody_roots r
                              ON r.custody_id=s.sandbox_custody_id
                              WHERE s.id=?1 AND s.status='Archived'
                                AND s.sandbox_kind='GitWorktree'
                                AND s.sandbox_cleanup_state='Live'
                                AND s.pending_archive=0
                                AND r.state='live'
                                AND r.validation_state='verified'
                                AND r.owner_session_id=s.id
                                AND r.generation=?2
                                AND r.reserved_effects=0
                                AND r.active_effects=0)",
            params![
                candidate.session_id.to_string(),
                sql_generation(candidate.generation)?
            ],
            |row| row.get(0),
        )?;
        if !session_archived {
            return Err(DaemonError::Store(
                "archived sandbox purge candidate changed before finalization".into(),
            ));
        }
        transition_terminal_root_tx(
            &transaction,
            candidate.custody_id,
            candidate.generation,
            CustodyCause::Purge,
            "purged",
            "tombstoned",
            "historical_purged",
            None,
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn sandbox_reclaim_run_result(&self, run_id: Uuid) -> Result<Value> {
        let run = self
            .conn
            .query_row(
                "SELECT trigger,dry_run,requested_max,started_at,finished_at,stop_reason,
                        adopted_count,reclaimed_count,retained_count,reclaimed_bytes
                   FROM sandbox_reclaim_runs WHERE run_id=?1",
                [run_id.to_string()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, bool>(1)?,
                        row.get::<_, u32>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, u32>(6)?,
                        row.get::<_, u32>(7)?,
                        row.get::<_, u32>(8)?,
                        row.get::<_, u64>(9)?,
                    ))
                },
            )
            .optional()?
            .ok_or_else(|| DaemonError::Store("sandbox reclaim run disappeared".into()))?;
        let mut statement = self.conn.prepare(
            "SELECT custody_id,generation,class,phase,reason_code,sandbox_root,sandbox_branch,branch_oid
               FROM sandbox_reclaim_items WHERE run_id=?1 ORDER BY custody_id",
        )?;
        let rows = statement.query_map([run_id.to_string()], |row| {
            Ok(json!({
                "custody_id": row.get::<_, String>(0)?,
                "generation": row.get::<_, u64>(1)?,
                "class": row.get::<_, String>(2)?,
                "phase": row.get::<_, String>(3)?,
                "reason_code": row.get::<_, Option<String>>(4)?,
                "sandbox_root": row.get::<_, String>(5)?,
                "sandbox_branch": row.get::<_, String>(6)?,
                "branch_oid": row.get::<_, Option<String>>(7)?,
            }))
        })?;
        let items = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(json!({
            "run": {
                "run_id": run_id,
                "trigger": run.0,
                "dry_run": run.1,
                "requested_max": run.2,
                "started_at": run.3,
                "finished_at": run.4,
                "stop_reason": run.5,
                "adopted_count": run.6,
                "reclaimed_count": run.7,
                "retained_count": run.8,
                "reclaimed_bytes": run.9,
            },
            "items": items,
        }))
    }

    pub(crate) fn recovery_required_settlement_roots(
        &self,
        custody_id: Uuid,
    ) -> Result<Vec<RecoveryRequiredSettlementRoot>> {
        let mut statement = self.conn.prepare(
            "SELECT run_id,session_id,sandbox_root,source_oid FROM source_worktree_settlement_items
              WHERE custody_id=?1 AND phase='recovery_required' ORDER BY run_id,sequence",
        )?;
        let rows = statement.query_map([custody_id.to_string()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        let mut roots = Vec::new();
        for row in rows {
            let (run_id, session_id, sandbox_root, source_oid) = row?;
            roots.push(RecoveryRequiredSettlementRoot {
                run_id: Uuid::parse_str(&run_id)
                    .map_err(|e| DaemonError::Store(format!("invalid settlement run UUID: {e}")))?,
                session_id: Uuid::parse_str(&session_id).map_err(|e| {
                    DaemonError::Store(format!("invalid settlement session UUID: {e}"))
                })?,
                sandbox_root,
                source_oid,
            });
        }
        Ok(roots)
    }

    pub fn unrecoverable_settlement_items(
        &self,
        projects: &[Uuid],
    ) -> Result<Vec<UnrecoverableSettlementItem>> {
        if projects.is_empty() {
            return Ok(Vec::new());
        }
        let projects_json = serde_json::to_string(
            &projects
                .iter()
                .map(Uuid::to_string)
                .collect::<Vec<String>>(),
        )
        .map_err(|e| DaemonError::Store(format!("encode project grants: {e}")))?;
        let mut statement = self.conn.prepare(
            "SELECT i.run_id,i.session_id,i.source_ref,i.source_oid,l.reason_code
               FROM source_worktree_settlement_items i
               JOIN sessions s ON s.id=i.session_id
                AND s.project_id IN (SELECT value FROM json_each(?1))
               JOIN sandbox_custody_roots r ON r.custody_id=i.custody_id AND r.state!='purged'
               JOIN sandbox_reclaim_items l ON l.rowid=(
                    SELECT max(m.rowid) FROM sandbox_reclaim_items m WHERE m.custody_id=i.custody_id)
              WHERE i.phase='recovery_required' AND l.class='retained'
                AND l.reason_code IN ('branch_missing','branch_not_direct_commit',
                                      'worktree_registered','settlement_source_not_kept')
              ORDER BY i.run_id,i.sequence LIMIT 64",
        )?;
        let rows = statement.query_map([projects_json], |row| {
            Ok(UnrecoverableSettlementItem {
                run_id: row.get(0)?,
                session_id: row.get(1)?,
                source_ref: row.get(2)?,
                source_oid: row.get(3)?,
                reason_code: row.get(4)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub(crate) fn absent_root_candidates(
        &self,
        max_count: usize,
    ) -> Result<Vec<AbsentRootCandidate>> {
        let mut stmt = self.conn.prepare(
            "SELECT r.custody_id,r.generation,r.state,r.owner_session_id,s.status,s.updated_at,
                    r.sandbox_root,r.sandbox_branch,r.allocation_id,r.canonical_repo_dir
               FROM sandbox_custody_roots r LEFT JOIN sessions s ON s.id=r.owner_session_id
              WHERE (r.state='live' AND r.validation_state='verified' AND r.validated_generation=r.generation)
                 OR (r.state='quarantined' AND r.validation_error_code='root_missing')
              ORDER BY EXISTS(SELECT 1 FROM source_worktree_settlement_items i
                               WHERE i.custody_id=r.custody_id AND i.phase='recovery_required') DESC,
                       r.custody_id LIMIT ?1")?;
        let limit = i64::try_from(max_count).unwrap_or(i64::MAX);
        let rows = stmt.query_map([limit], |row| {
            let id: String = row.get(0)?;
            let owner: Option<String> = row.get(3)?;
            Ok(AbsentRootCandidate {
                custody_id: Uuid::parse_str(&id).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?,
                generation: row.get::<_, i64>(1)?.cast_unsigned(),
                state: row.get(2)?,
                owner_session_id: owner
                    .map(|s| {
                        Uuid::parse_str(&s).map_err(|e| {
                            rusqlite::Error::FromSqlConversionFailure(
                                3,
                                rusqlite::types::Type::Text,
                                Box::new(e),
                            )
                        })
                    })
                    .transpose()?,
                owner_status: row.get(4)?,
                owner_updated_at: row.get(5)?,
                sandbox_root: row.get(6)?,
                sandbox_branch: row.get(7)?,
                allocation_id: row.get(8)?,
                canonical_repo_dir: row.get(9)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// True when `session_id` still has a durable consumer that needs the
    /// session (or its custody) preserved: a successor reservation, an active
    /// review assignment, an open cleanup/settlement row, a manager scope, a
    /// queued/running/uncertain manager operation, or an unarchived manager work fact.
    ///
    /// A queued/uncertain manager operation whose durable target (read from its
    /// `lifecycle_context` record) is a settled Archived/Deleted session and
    /// whose kind cannot consume it is inert (#2171, #2219, #2220); see
    /// `pending_manager_operation_is_inert_for`. Its operation and
    /// receipt remain retained; every other operation keeps pinning.
    /// Fails closed on query error.
    ///
    /// This is the probe for a root that exists on disk. When the root is
    /// already proven absent use
    /// [`Self::session_has_pending_consumer_for_absent_root`].
    pub fn session_has_pending_consumer(&self, session_id: &str, custody_id: Uuid) -> Result<bool> {
        self.session_pending_consumer(session_id, custody_id, false, false)
    }

    /// [`Self::session_has_pending_consumer`] for a root whose directory and
    /// git registration are already proven absent (#1086). Absence means
    /// `NotFound` on the exact path; a root that merely cannot be probed
    /// (permission denied, I/O error) is not absent and keeps the full probe.
    ///
    /// Nothing is left on disk to preserve or to restore into, so two classes
    /// of record that merely name a long-terminal session stop pinning its
    /// custody forever:
    /// - a `committed` successor reservation: the successor was established
    ///   and the predecessor's lineage is settled (the archive path's live
    ///   continuation probe already counts only `reserved`, `launching` and
    ///   `uncertain`);
    /// - an unarchived manager work fact: a ledger reference to the session,
    ///   not a lease on its sandbox. The branch ref the adoption proof requires
    ///   (or the purge's tip preservation) keeps the work itself, and the
    ///   custody row keeps the root and branch identity.
    ///
    /// Everything that could still act on the session stays: an unsettled
    /// successor reservation, a review assignment, an open cleanup or
    /// settlement row, a manager scope and a queued, running or uncertain
    /// manager operation, except the inert archived-target operations described above.
    pub fn session_has_pending_consumer_for_absent_root(
        &self,
        session_id: &str,
        custody_id: Uuid,
    ) -> Result<bool> {
        self.session_pending_consumer(session_id, custody_id, true, false)
    }

    fn session_pending_consumer(
        &self,
        session_id: &str,
        custody_id: Uuid,
        root_absent: bool,
        settlement_roots_gone: bool,
    ) -> Result<bool> {
        let dependent: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_successor_reservations WHERE predecessor_session_id=?1 AND (state IN ('reserved','launching','uncertain') OR (state='committed' AND ?3=0)))
              OR EXISTS(SELECT 1 FROM manager_review_assignments WHERE author_session_id=?1 AND state IN ('reserved','allocating','active'))
              OR EXISTS(SELECT 1 FROM archive_cleanup_runs WHERE custody_id=?2 AND phase NOT IN ('settled','refused'))
              OR EXISTS(SELECT 1 FROM source_worktree_settlement_items WHERE custody_id=?2 AND phase NOT IN ('refused','unattempted','settled') AND NOT (?4=1 AND phase='recovery_required'))
              OR EXISTS(SELECT 1 FROM harness_manager_scopes WHERE manager_session_id=?1)",
            params![
                session_id,
                custody_id.to_string(),
                i64::from(root_absent),
                i64::from(root_absent && settlement_roots_gone)
            ],
            |r| r.get(0),
        )
        .unwrap_or(true);
        Ok(dependent
            || (!root_absent && self.work_fact_holds_sandbox(session_id).unwrap_or(true))
            || self
                .session_has_pending_manager_operation(session_id, custody_id)
                .unwrap_or(true))
    }

    /// #9159: an unarchived work fact naming the session holds its sandbox except when the ledger decodes it as a Work record with both `acceptance` and `integration` set.
    fn work_fact_holds_sandbox(&self, session_id: &str) -> Result<bool> {
        let mut statement = self.conn.prepare(
            "SELECT kind,payload_json FROM harness_manager_v2_work_facts
              WHERE archived=0
                AND (instr(record_key,?1)>0 OR instr(work_key,?1)>0 OR instr(payload_json,?1)>0)",
        )?;
        let rows = statement.query_map([session_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (kind, payload_json) = row?;
            if kind != "work" || !finished_work_record(&payload_json) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn session_has_pending_manager_operation(
        &self,
        session_id: &str,
        custody_id: Uuid,
    ) -> Result<bool> {
        let mut stmt = self.conn.prepare(
            "SELECT id,kind,state,target_session_id
             FROM harness_manager_v2_operations
             WHERE state IN ('queued','running','uncertain')
               AND (target_session_id=?1 OR instr(payload_json,?1)>0 OR instr(payload_json,?2)>0)",
        )?;
        let rows = stmt
            .query_map(params![session_id, custody_id.to_string()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        for (id, kind, state, target) in rows {
            if !self.pending_manager_operation_is_inert_for(
                session_id,
                &id,
                &kind,
                &state,
                target.as_deref(),
            )? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// True when the pending operation `id` can no longer act on, or restore
    /// into, the custody of `session_id` (#2171, #2219, #2220). Everything else
    /// keeps pinning; any unreadable, missing or inconsistent evidence is
    /// `false` (the caller also treats a query error as pinned).
    ///
    /// The durable target comes from the operation's `lifecycle_context`
    /// record, the one the executor reads (`manager_action_operation`). The
    /// operation row's own `payload_json` holds only `{origin, request}`, so
    /// the target is never read from it.
    ///
    /// An operation is inert for `session_id` only when all of these hold:
    /// - it is a `queued` or `uncertain` lifecycle action (never `running`);
    /// - its context target, the row's `target_session_id` and its receipt
    ///   target agree, and `session_id` is that target or the calling agent
    ///   (attribution only; any other mention, such as a message, keeps pinning);
    /// - its kind cannot consume an Archived/Deleted target: `resume_lead`,
    ///   `pause_lead` and `retire_lead_continuations` against that exact lead
    ///   (an Archived lead fails the target gate, a changed lead fails the
    ///   fence), an `ArchiveSession` operator call for that exact session, or an
    ///   `uncertain` `create_session` that owes no launch drain (uncertain
    ///   actions are re-observed, never re-executed);
    /// - the target is Archived/Deleted with no pending archive and no
    ///   unsettled provider turn, so no provider custody is still open.
    ///
    /// A Completed/Failed/Interrupted target is resumable and keeps its root.
    fn pending_manager_operation_is_inert_for(
        &self,
        session_id: &str,
        id: &str,
        kind: &str,
        state: &str,
        row_target: Option<&str>,
    ) -> Result<bool> {
        use super::manager_actions::{MANAGER_LAUNCH_DRAIN_PENDING, ManagerActionOriginV2};
        use rsi_common::harness_manager_v2::ManagerActionV2;
        use rsi_common::manager_operator_delegation::DelegatedOperatorCallV1;

        if kind != "lifecycle_action" || !matches!(state, "queued" | "uncertain") {
            return Ok(false);
        }
        let (Ok(operation_id), Some(Ok(target))) =
            (Uuid::parse_str(id), row_target.map(Uuid::parse_str))
        else {
            return Ok(false);
        };
        // A missing lifecycle_context record leaves no durable target: pinned.
        let Some(operation) = self.manager_action_operation(operation_id)? else {
            return Ok(false);
        };
        let context = &operation.context;
        if context.target_session_id != Some(target)
            || operation.receipt.target_session_id != Some(target)
            || context.request.validate().is_err()
        {
            return Ok(false);
        }
        let caller = match &context.origin {
            ManagerActionOriginV2::Agent { caller } => Some(caller.to_string()),
            ManagerActionOriginV2::OperatingIntent { .. }
            | ManagerActionOriginV2::Project { .. } => None,
        };
        if session_id != target.to_string() && caller.as_deref() != Some(session_id) {
            return Ok(false);
        }
        let cannot_consume_archived_target = match &context.request.operation {
            ManagerActionV2::ResumeLead { expected, .. }
            | ManagerActionV2::PauseLead { expected, .. }
            | ManagerActionV2::RetireLeadContinuations { expected, .. } => {
                expected.lead_session_id == Some(target)
            }
            ManagerActionV2::OperatorCall { call, .. } => matches!(
                call.typed(),
                Ok(DelegatedOperatorCallV1::ArchiveSession(params)) if params.session_id == target
            ),
            ManagerActionV2::CreateSession { .. } => {
                state == "uncertain"
                    && operation.receipt.outcome.as_deref() != Some(MANAGER_LAUNCH_DRAIN_PENDING)
            }
            _ => false,
        };
        if !cannot_consume_archived_target {
            return Ok(false);
        }
        // Completed/Failed/Interrupted targets are resumable and still need
        // their roots. An unsettled provider turn or archive still holds custody.
        let settled: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions
                WHERE id=?1 AND status IN ('Archived','Deleted') AND pending_archive=0)
             AND NOT EXISTS(SELECT 1 FROM provider_turn_custody
                WHERE session_id=?1 AND state NOT IN ('finished','abandoned'))",
            [target.to_string()],
            |r| r.get(0),
        )?;
        Ok(settled)
    }

    pub(crate) fn absent_root_gate(
        &self,
        c: &AbsentRootCandidate,
        settlement_roots_gone: bool,
    ) -> Result<Option<&'static str>> {
        let owner = c.owner_session_id;
        if c.state == "live"
            && !matches!(
                c.owner_status.as_deref(),
                Some("Completed" | "Failed" | "Interrupted" | "Archived" | "Deleted")
            )
        {
            return Ok(Some("owner_not_terminal"));
        }
        let unsafe_effect: bool = self
            .conn
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM sandbox_custody_roots r
                     WHERE r.custody_id=?1 AND r.generation=?2
                       AND (r.reserved_effects!=0 OR r.active_effects!=0
                         OR (r.state='live' AND (r.validation_state!='verified' OR r.validated_generation!=r.generation)))
                ) OR EXISTS(
                    SELECT 1 FROM sandbox_target_reclaim_intents i
                     WHERE i.custody_id=?1 AND i.generation=?2
                       AND i.state IN ('Prepared','Staged','Deleting')
                )",
                params![c.custody_id.to_string(), sql_generation(c.generation)?],
                |r| r.get(0),
            )
            .unwrap_or(true);
        if unsafe_effect {
            return Ok(Some("custody_effect_or_reclaim_pending"));
        }
        let checks: (i64,i64,i64,i64) = self.conn.query_row(
            "SELECT count(*),sum(CASE WHEN status IN ('Completed','Failed','Interrupted','Archived','Deleted') AND pending_archive=0 THEN 1 ELSE 0 END),
             sum(CASE WHEN sandbox_kind='GitWorktree' AND working_dir=?5 AND sandbox_root=?3 AND sandbox_branch=?4 AND ((?2='live' AND sandbox_cleanup_state='Live') OR (?2='quarantined' AND sandbox_cleanup_state='Failed')) THEN 1 ELSE 0 END),
             sum(CASE WHEN ?2='live' AND session_kind IN ('Group','Epic') THEN 1 ELSE 0 END)
             FROM sessions WHERE sandbox_custody_id=?1",
            params![c.custody_id.to_string(),c.state,c.sandbox_root,c.sandbox_branch,c.canonical_repo_dir],
            |r| Ok((r.get(0)?,r.get::<_,Option<i64>>(1)?.unwrap_or(0),r.get::<_,Option<i64>>(2)?.unwrap_or(0),r.get::<_,Option<i64>>(3)?.unwrap_or(0))))?;
        if checks.0 == 0 || checks.1 != checks.0 || checks.2 != checks.0 || checks.3 != 0 {
            return Ok(Some("participant_not_terminal"));
        }
        let mut participants = self
            .conn
            .prepare("SELECT id FROM sessions WHERE sandbox_custody_id=?1")?;
        let participant_ids = participants
            .query_map([c.custody_id.to_string()], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        // Every participant id must parse before any verdict (a malformed id is
        // a hard error, never a pass).
        for id in &participant_ids {
            Uuid::parse_str(id).map_err(|error| {
                DaemonError::Store(format!("invalid participant UUID: {error}"))
            })?;
        }
        // One indexed probe for this custody's participants. The whole-corpus
        // `startup_retry_eligible_sessions` scan used to run here once per
        // candidate, 9 to 10 ms each: about 3 s of the startup restore with
        // 300 candidates (#2354). The verdict is unchanged: a participant is
        // retry eligible exactly when that scan would list it.
        if self.custody_has_retry_eligible_participant(c.custody_id)? {
            return Ok(Some("retry_eligible"));
        }
        for participant in &participant_ids {
            let lead: bool = self.conn.query_row("SELECT EXISTS(SELECT 1 FROM sessions WHERE lead_session_id=?1 AND status NOT IN ('Archived','Deleted'))",[participant],|r|r.get(0))?;
            if lead {
                return Ok(Some("live_lead"));
            }
            // The gate runs before the directory proof and again after it, and
            // only a root proven absent can be adopted, so a root still on disk
            // is retained by the proof either way (`directory_present`).
            if self.session_pending_consumer(
                participant,
                c.custody_id,
                true,
                settlement_roots_gone,
            )? {
                return Ok(Some("pending_consumer"));
            }
        }
        if let Some(owner_id) = owner {
            let dependent: bool=self.conn.query_row("SELECT EXISTS(SELECT 1 FROM agent_successor_reservations WHERE predecessor_session_id=?1 AND state IN ('reserved','launching','uncertain'))",[owner_id.to_string()],|r|r.get(0)).unwrap_or(true);
            if dependent {
                return Ok(Some("successor_reserved"));
            }
        }
        Ok(None)
    }

    /// The absent-root dependency gate and the work its proof did (hub #2940).
    pub(crate) fn absent_root_dependency_gate_with_work(
        &self,
        c: &AbsentRootCandidate,
    ) -> Result<(
        Option<&'static str>,
        super::source_worktree_v120::DependencyProofWork,
    )> {
        let (dependencies, work) = self
            .source_worktree_targeted_dependencies_for_absent_root_with_work(
                c.custody_id,
                c.generation,
            )?;
        if !dependencies.complete {
            return Ok((
                Some(
                    dependencies
                        .reason
                        .unwrap_or("dependency_evidence_incomplete"),
                ),
                work,
            ));
        }
        if dependencies.scheduled_dependency_count != 0
            || dependencies.session_path_dependency_count != 0
        {
            return Ok((Some("dependency_present"), work));
        }
        Ok((None, work))
    }

    pub(crate) fn begin_absent_adoption_run(
        &self,
        trigger: &str,
        dry_run: bool,
        max_count: usize,
        manager_operation_id: Option<Uuid>,
    ) -> Result<(Uuid, bool)> {
        let id = Uuid::new_v4();
        let requested_max = i64::try_from(max_count)
            .map_err(|_| DaemonError::InvalidParam("max_count exceeds SQLite INTEGER".into()))?;
        let inserted = self.conn.execute(
            "INSERT INTO sandbox_reclaim_runs(
                run_id,trigger,dry_run,requested_max,manager_operation_id,started_at
             ) VALUES(?1,?2,?3,?4,?5,?6)
             ON CONFLICT(manager_operation_id) WHERE manager_operation_id IS NOT NULL DO NOTHING",
            params![
                id.to_string(),
                trigger,
                i64::from(dry_run),
                requested_max,
                manager_operation_id.map(|value| value.to_string()),
                timestamp(),
            ],
        )?;
        if inserted == 1 {
            return Ok((id, true));
        }
        let manager_operation_id = manager_operation_id.ok_or_else(|| {
            DaemonError::Store(
                "sandbox reclaim run insert was ignored without an operation id".into(),
            )
        })?;
        let existing = self
            .conn
            .query_row(
                "SELECT run_id,trigger,dry_run,requested_max
                   FROM sandbox_reclaim_runs WHERE manager_operation_id=?1",
                [manager_operation_id.to_string()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, bool>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                },
            )
            .optional()?
            .ok_or_else(|| {
                DaemonError::Store("sandbox reclaim manager operation row disappeared".into())
            })?;
        if existing.1 != trigger || existing.2 != dry_run || existing.3 != requested_max {
            return Err(DaemonError::Store(
                "sandbox reclaim manager operation retry changed its request".into(),
            ));
        }
        let run_id = Uuid::parse_str(&existing.0)
            .map_err(|error| DaemonError::Store(format!("invalid reclaim run UUID: {error}")))?;
        Ok((run_id, false))
    }

    pub(crate) fn record_absent_adoption_item(
        &mut self,
        run_id: Uuid,
        c: &AbsentRootCandidate,
        branch_oid: Option<&str>,
        outcome: AdoptionOutcome,
        dry_run: bool,
    ) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let generation = sql_generation(c.generation)?;
        let now = timestamp();
        let phase = match outcome {
            AdoptionOutcome::Adopted if dry_run => "settled",
            AdoptionOutcome::Adopted => "settled",
            AdoptionOutcome::Retained(_) => "retained",
        };
        let (class, reason) = match outcome {
            AdoptionOutcome::Adopted => ("absent_adopted", Some("external_removal")),
            AdoptionOutcome::Retained(code) => ("retained", Some(code)),
        };
        let effectful = matches!(outcome, AdoptionOutcome::Adopted) && !dry_run;
        insert_absent_adoption_item_row(
            &tx, run_id, c, branch_oid, generation, class, effectful, phase, reason, &now,
        )?;
        if matches!(outcome, AdoptionOutcome::Adopted) && !dry_run {
            if c.state == "live" {
                transition_terminal_root_tx(
                    &tx,
                    c.custody_id,
                    c.generation,
                    CustodyCause::Purge,
                    "purged",
                    "tombstoned",
                    "historical_purged",
                    None,
                )?;
            } else {
                transition_quarantined_missing_root_tx(&tx, c)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Record the retained candidates of one run in a single transaction.
    ///
    /// A retained item has no custody effect: it only inserts its audit row, in
    /// the shape `record_absent_adoption_item` writes for
    /// `AdoptionOutcome::Retained`. Grouping those inserts changes how many
    /// commits the run costs, not what is recorded; the restore used to commit
    /// one per candidate, about 300 on the hub (#2354). Adopted outcomes keep
    /// their own transaction because the custody transition commits with them.
    ///
    /// With `changed_only` (#2364) a candidate whose newest journalled row already
    /// holds the same retained verdict (same generation, reason and branch tip) adds
    /// no row: a restart over unchanged candidates would otherwise append ~300
    /// identical rows. The newest row is read through
    /// `sandbox_reclaim_items_custody`, one indexed probe per candidate. Callers
    /// count the run from the decisions, not from the rows this writes.
    pub(crate) fn record_absent_adoption_retained_batch(
        &mut self,
        run_id: Uuid,
        items: &[(AbsentRootCandidate, Option<String>, &'static str)],
        changed_only: bool,
    ) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = timestamp();
        for (candidate, branch_oid, code) in items {
            let generation = sql_generation(candidate.generation)?;
            if changed_only {
                let previous: Option<(i64, String, String, Option<String>, Option<String>)> = tx
                    .prepare_cached(
                        "SELECT generation,class,phase,reason_code,branch_oid
                           FROM sandbox_reclaim_items WHERE custody_id=?1
                          ORDER BY rowid DESC LIMIT 1",
                    )?
                    .query_row(params![candidate.custody_id.to_string()], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                    })
                    .optional()?;
                if let Some((g, class, phase, reason, oid)) = previous
                    && g == generation
                    && class == "retained"
                    && phase == "retained"
                    && reason.as_deref() == Some(*code)
                    && oid.as_deref() == branch_oid.as_deref()
                {
                    continue;
                }
            }
            insert_absent_adoption_item_row(
                &tx,
                run_id,
                candidate,
                branch_oid.as_deref(),
                generation,
                "retained",
                false,
                "retained",
                Some(*code),
                &now,
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Close the run with the counts of its decisions. A retained candidate whose
    /// verdict is unchanged writes no row (#2364), so the counts cannot be read
    /// back from the journal.
    pub(crate) fn finish_absent_adoption_run(
        &self,
        run_id: Uuid,
        stop_reason: Option<&str>,
        adopted_count: usize,
        retained_count: usize,
    ) -> Result<()> {
        self.conn.execute("UPDATE sandbox_reclaim_runs SET finished_at=?2,stop_reason=?3,adopted_count=?4,retained_count=?5,row_version=row_version+1 WHERE run_id=?1",params![run_id.to_string(),timestamp(),stop_reason,i64::try_from(adopted_count).unwrap_or(i64::MAX),i64::try_from(retained_count).unwrap_or(i64::MAX)])?;
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn insert_absent_adoption_item_row(
    tx: &Transaction<'_>,
    run_id: Uuid,
    c: &AbsentRootCandidate,
    branch_oid: Option<&str>,
    generation: i64,
    class: &str,
    effectful: bool,
    phase: &str,
    reason: Option<&str>,
    now: &str,
) -> Result<()> {
    tx.prepare_cached("INSERT INTO sandbox_reclaim_items(run_id,custody_id,generation,owner_session_id,owner_status,owner_updated_at,class,effectful,sandbox_root,sandbox_branch,branch_oid,phase,reason_code,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)")?
        .execute(params![run_id.to_string(),c.custody_id.to_string(),generation,c.owner_session_id.map(|v|v.to_string()),c.owner_status,c.owner_updated_at,class,i64::from(effectful),c.sandbox_root,c.sandbox_branch,branch_oid,phase,reason,now])?;
    Ok(())
}

fn transition_quarantined_missing_root_tx(
    tx: &Transaction<'_>,
    c: &AbsentRootCandidate,
) -> Result<()> {
    let expected_generation = sql_generation(c.generation)?;
    let (sequence, error, canonical_repo_dir, sandbox_root, sandbox_branch): (
        i64,
        String,
        String,
        String,
        String,
    ) = tx
        .query_row(
            "SELECT event_sequence,validation_error_code,canonical_repo_dir,sandbox_root,sandbox_branch
               FROM sandbox_custody_roots
              WHERE custody_id=?1 AND state='quarantined' AND validation_state='invalid'
                AND validation_error_code='root_missing' AND owner_session_id IS NULL
                AND generation=?2 AND reserved_effects=0 AND active_effects=0",
            params![c.custody_id.to_string(), expected_generation],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?
        .ok_or_else(|| {
            DaemonError::Store("quarantined missing-root adoption fence lost".into())
        })?;
    let (linked, eligible, projections): (i64, i64, i64) = tx.query_row(
        "SELECT count(*),
                sum(CASE WHEN s.status IN ('Completed','Failed','Interrupted','Archived','Deleted')
                          AND s.pending_archive=0 AND s.sandbox_kind='GitWorktree'
                          AND s.working_dir=?2 AND s.sandbox_root=?3 AND s.sandbox_branch=?4
                          AND s.sandbox_cleanup_state='Failed' THEN 1 ELSE 0 END),
                (SELECT count(*) FROM session_execution_projections p
                  WHERE p.session_id IN (SELECT id FROM sessions WHERE sandbox_custody_id=?1))
           FROM sessions s WHERE s.sandbox_custody_id=?1",
        params![
            c.custody_id.to_string(),
            canonical_repo_dir,
            sandbox_root,
            sandbox_branch
        ],
        |r| {
            Ok((
                r.get(0)?,
                r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                r.get(2)?,
            ))
        },
    )?;
    if linked == 0 || eligible != linked || projections != linked {
        return Err(DaemonError::Store(
            "quarantined missing-root participants are incomplete or ineligible".into(),
        ));
    }
    let generation = c
        .generation
        .checked_add(1)
        .ok_or_else(|| DaemonError::Store("custody generation overflowed".into()))?;
    let generation = sql_generation(generation)?;
    let seq = sequence + 1;
    let now = timestamp();
    tx.execute("INSERT INTO sandbox_custody_events(event_id,custody_id,sequence,event_kind,cause,from_generation,to_generation,from_owner_session_id,to_owner_session_id,origin_session_id,scheduled_job_id,prior_state,next_state,error_code,occurred_at) VALUES(?1,?2,?3,'tombstoned','purge',?4,?5,NULL,NULL,NULL,NULL,'quarantined','purged',NULL,?6)",params![Uuid::new_v4().to_string(),c.custody_id.to_string(),seq,expected_generation,generation,now])?;
    if tx.execute("UPDATE sandbox_custody_roots SET state='purged',generation=?2,event_sequence=?3,validated_generation=?2,validated_at=?4,validation_error_code=?5,tombstoned_at=?4,updated_at=?4 WHERE custody_id=?1 AND state='quarantined' AND owner_session_id IS NULL AND generation=?6",params![c.custody_id.to_string(),generation,seq,now,error,expected_generation])?!=1{return Err(DaemonError::Store("quarantined adoption compare-and-swap lost".into()));}
    if tx.execute("UPDATE sessions SET sandbox_cleanup_state='Purged',sandbox_root=NULL,sandbox_branch=NULL,updated_at=?2 WHERE sandbox_custody_id=?1",params![c.custody_id.to_string(),now])? != sql_count(linked)? {
        return Err(DaemonError::Store("quarantined adoption session settlement incomplete".into()));
    }
    if tx.execute("UPDATE session_execution_projections SET execution_state='historical_purged',freshness='verified',effective_cwd=NULL,custody_id=?1,custody_generation=?2,validated_at=?3,error_code=NULL,updated_at=?3 WHERE session_id IN (SELECT id FROM sessions WHERE sandbox_custody_id=?1)",params![c.custody_id.to_string(),generation,now])? != sql_count(projections)? {
        return Err(DaemonError::Store("quarantined adoption projection settlement incomplete".into()));
    }
    Ok(())
}

/// What durable custody state says about an archived Session's worktree when
/// no archive cleanup run owns it (#6536). Report-only: nothing reads it to
/// decide an effect; the purge lane re-proves every candidate itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchivedWorktreeCustodyFact {
    /// Not an archived Session with a worktree still recorded: there is no
    /// worktree to explain (unarchived, not a Git worktree, or purged).
    NotApplicable,
    /// Kept out of the periodic purge by a custody fact.
    Kept {
        reason: &'static str,
        detail: Option<String>,
    },
    /// Matches the purge lane's candidate predicate: the lane's last verdict
    /// says why the worktree is still there.
    PurgeCandidate,
}

impl Store {
    /// Classify one Session against the same predicate as
    /// [`Store::archived_sandbox_purge_candidates`] and name the first clause
    /// that keeps it out (#6536). Read-only.
    pub fn archived_worktree_custody_fact(
        &self,
        session_id: Uuid,
    ) -> Result<ArchivedWorktreeCustodyFact> {
        type Row = (
            String,
            Option<String>,
            Option<String>,
            bool,
            bool,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<i64>,
            Option<i64>,
            bool,
            bool,
        );
        let row: Option<Row> = self
            .conn
            .query_row(
                "SELECT s.status, s.sandbox_kind, s.sandbox_cleanup_state,
                        s.pending_archive<>0, s.sandbox_root IS NOT NULL,
                        r.custody_id, r.state, r.validation_state, r.validation_error_code,
                        r.owner_session_id, r.reserved_effects, r.active_effects,
                        EXISTS(SELECT 1 FROM sessions lead
                                WHERE lead.lead_session_id=s.id
                                  AND lead.status NOT IN ('Archived','Deleted')),
                        EXISTS(SELECT 1 FROM sessions child
                                WHERE child.parent_id=s.id
                                  AND child.status IN ('Starting','Running','WaitingApproval'))
                   FROM sessions s
                   LEFT JOIN sandbox_custody_roots r ON r.custody_id=s.sandbox_custody_id
                  WHERE s.id=?1",
                [session_id.to_string()],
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
                        row.get(8)?,
                        row.get(9)?,
                        row.get(10)?,
                        row.get(11)?,
                        row.get(12)?,
                        row.get(13)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            status,
            sandbox_kind,
            cleanup_state,
            pending_archive,
            has_root,
            custody_id,
            root_state,
            validation_state,
            validation_error_code,
            owner,
            reserved_effects,
            active_effects,
            live_lead,
            running_child,
        )) = row
        else {
            return Ok(ArchivedWorktreeCustodyFact::NotApplicable);
        };
        if status != "Archived" || sandbox_kind.as_deref() != Some("GitWorktree") || !has_root {
            return Ok(ArchivedWorktreeCustodyFact::NotApplicable);
        }
        let kept = |reason: &'static str, detail: Option<String>| {
            Ok(ArchivedWorktreeCustodyFact::Kept { reason, detail })
        };
        match cleanup_state.as_deref() {
            Some("Live") => {}
            Some("Failed") => {
                // A quarantined root records its cause as the validation code.
                let reason = if root_state.as_deref() == Some("quarantined") {
                    "custody_quarantined"
                } else {
                    "sandbox_cleanup_failed"
                };
                return kept(reason, validation_error_code.or(root_state));
            }
            _ => return Ok(ArchivedWorktreeCustodyFact::NotApplicable),
        }
        if pending_archive {
            return kept("pending_archive", None);
        }
        if custody_id.is_none() {
            return kept("no_custody_record", None);
        }
        if root_state.as_deref() != Some("live") {
            return kept("custody_not_live", root_state);
        }
        match owner {
            None => return kept("custody_without_owner", None),
            Some(owner) if owner != session_id.to_string() => {
                // The worktree belongs to the owner's lineage now; it settles
                // with the owner, never on this Session's behalf.
                let owner_status: Option<String> = self
                    .conn
                    .query_row("SELECT status FROM sessions WHERE id=?1", [&owner], |row| {
                        row.get(0)
                    })
                    .optional()?;
                let detail = match owner_status {
                    Some(owner_status) => format!("owner {owner} {owner_status}"),
                    None => format!("owner {owner} missing"),
                };
                return kept("custody_held_by_session", Some(detail));
            }
            Some(_) => {}
        }
        if validation_state.as_deref() != Some("verified") {
            return kept(
                "custody_unverified",
                validation_error_code.or(validation_state),
            );
        }
        if reserved_effects != Some(0) || active_effects != Some(0) {
            return kept("custody_effect_in_flight", None);
        }
        if live_lead {
            return kept("live_lead_reference", None);
        }
        if running_child {
            return kept("running_child", None);
        }
        Ok(ArchivedWorktreeCustodyFact::PurgeCandidate)
    }
}

#[cfg(test)]
mod archived_worktree_custody_fact_tests {
    use super::*;
    use crate::store::sandbox_custody::{CustodyCause, NewCustodyRoot, SessionCustodyBinding};
    use crate::test_support::make_test_session;
    use rsi_common::types::{SandboxCleanupState, SandboxKind, SessionStatus};

    /// An archived Session owning a live, verified custody root: no
    /// filesystem is touched, the fact is a pure Store read.
    fn seed_archived(store: &mut Store) -> Uuid {
        let mut session = make_test_session();
        session.status = SessionStatus::Archived;
        session.working_dir = "/fixture/6536/repository".into();
        session.sandbox_kind = Some(SandboxKind::GitWorktree);
        session.sandbox_root = Some(format!("/fixture/6536/sandbox-{}", session.id).into());
        session.sandbox_branch = Some(format!("seed/{}", session.id));
        session.sandbox_cleanup_state = Some(SandboxCleanupState::Live);
        store
            .insert_session_with_custody(
                &session,
                SessionCustodyBinding::New(NewCustodyRoot {
                    custody_id: Uuid::new_v4(),
                    canonical_repo_dir: "/fixture/6536/repository".into(),
                    sandbox_root: session
                        .sandbox_root
                        .as_ref()
                        .expect("root")
                        .display()
                        .to_string(),
                    sandbox_branch: session.sandbox_branch.clone().expect("branch"),
                    repository_identity: "repo:6536-fixture".into(),
                    source_commit: "a".repeat(40),
                    cause: CustodyCause::FreshLaunch,
                }),
            )
            .expect("insert archived Session with custody");
        session.id
    }

    fn kept(reason: &'static str) -> ArchivedWorktreeCustodyFact {
        ArchivedWorktreeCustodyFact::Kept {
            reason,
            detail: None,
        }
    }

    /// #6536: the fact agrees with the purge candidate query, so a candidate is
    /// explained by the lane's verdict and nothing else.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn archived_owner_is_a_purge_candidate_and_matches_the_candidate_query() {
        let mut store = Store::open_in_memory().expect("store");
        let session_id = seed_archived(&mut store);
        assert_eq!(
            store
                .archived_worktree_custody_fact(session_id)
                .expect("fact"),
            ArchivedWorktreeCustodyFact::PurgeCandidate
        );
        let candidates = store
            .archived_sandbox_purge_candidates(None, 32)
            .expect("candidates");
        assert_eq!(
            candidates.iter().map(|c| c.session_id).collect::<Vec<_>>(),
            vec![session_id]
        );
        // #9125: the one-row backlog count names the same candidates without materializing them.
        assert_eq!(
            store
                .archived_sandbox_purge_backlog_count()
                .expect("backlog count"),
            u64::try_from(candidates.len()).expect("count fits")
        );
    }

    /// #6536: a worktree a live Session still references is kept out of the
    /// purge and the fact names the reference.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn referenced_or_pending_worktree_names_its_keeping_fact() {
        let mut store = Store::open_in_memory().expect("store");
        let child_parent = seed_archived(&mut store);
        let mut child = make_test_session();
        child.parent_id = Some(child_parent);
        child.status = SessionStatus::Running;
        store.insert_session(&child).expect("insert running child");
        assert_eq!(
            store
                .archived_worktree_custody_fact(child_parent)
                .expect("fact"),
            kept("running_child")
        );

        let led = seed_archived(&mut store);
        let mut lead = make_test_session();
        lead.lead_session_id = Some(led);
        lead.status = SessionStatus::Completed;
        store
            .insert_session(&lead)
            .expect("insert live lead pointer");
        assert_eq!(
            store.archived_worktree_custody_fact(led).expect("fact"),
            kept("live_lead_reference")
        );

        let pending = seed_archived(&mut store);
        store
            .conn
            .execute(
                "UPDATE sessions SET pending_archive=1 WHERE id=?1",
                [pending.to_string()],
            )
            .expect("mark pending archive");
        assert_eq!(
            store.archived_worktree_custody_fact(pending).expect("fact"),
            kept("pending_archive")
        );

        let candidates = store
            .archived_sandbox_purge_candidates(None, 32)
            .expect("candidates");
        assert_eq!(candidates.len(), 0, "no kept worktree is a candidate");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn unarchived_or_unknown_session_has_nothing_to_explain() {
        let store = Store::open_in_memory().expect("store");
        let session = make_test_session();
        store.insert_session(&session).expect("insert Session");
        for id in [session.id, Uuid::new_v4()] {
            assert_eq!(
                store.archived_worktree_custody_fact(id).expect("fact"),
                ArchivedWorktreeCustodyFact::NotApplicable
            );
        }
    }

    /// #9125: the pass rate reads allocations and purges from the journal inside the window only.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn custody_activity_counts_allocations_and_purges_inside_the_window_only() {
        let mut store = Store::open_in_memory().expect("store");
        let session_id = seed_archived(&mut store);
        let candidate = store
            .archived_sandbox_purge_candidates(None, 32)
            .expect("candidates")
            .into_iter()
            .find(|c| c.session_id == session_id)
            .expect("candidate");
        store
            .finalize_archived_sandbox_purge(&candidate)
            .expect("finalize purge");
        let allocation_at: String = store
            .conn
            .query_row(
                "SELECT occurred_at FROM sandbox_custody_events WHERE event_kind='allocated'",
                [],
                |row| row.get(0),
            )
            .expect("allocation timestamp");
        assert_eq!(
            store
                .sandbox_custody_activity_since(&allocation_at)
                .expect("activity"),
            (1, 1),
            "the window includes the allocation it starts at, and the purge after it"
        );
        assert_eq!(
            store
                .sandbox_custody_activity_since("0000-01-01T00:00:00.000000000Z")
                .expect("activity"),
            (1, 1)
        );
        assert_eq!(
            store
                .sandbox_custody_activity_since("9999-12-31T00:00:00.000000000Z")
                .expect("activity"),
            (0, 0)
        );
    }
}
