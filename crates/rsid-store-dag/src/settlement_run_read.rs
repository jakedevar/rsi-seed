//! #8769: a past source-worktree settlement run's roots, read by run id for a covered seat.

use crate::Store;
use crate::error::{DaemonError, Result};
use rsi_common::cohort_settlement::{
    AGENT_SETTLEMENT_RUN_PAGE_MAX_LIMIT, AgentSettlementReceiptCountV1,
    AgentSettlementRootOutcomeV1, AgentSettlementRootReceiptV1, AgentSettlementRunPageV1,
    SourceWorktreeDispositionV1, SourceWorktreeGitOidV1, SourceWorktreeSettlementCountsV1,
    SourceWorktreeSettlementPhaseV1, SourceWorktreeSettlementRefusalV1,
    truncate_agent_settlement_detail,
};
use rsid_store::store::cohort_settlement::{
    SETTLEMENT_DEPENDENCY_SCAN_MAX_RECORDS, agent_settlement_refusal,
};
use rusqlite::OptionalExtension;
use uuid::Uuid;

fn settlement_run_not_in_scope() -> DaemonError {
    agent_settlement_refusal(
        "storage_control_not_in_scope",
        "no repository cohort in your coverage",
    )
}

#[rsid_store_ext::store_ext(SettlementRunReadStore)]
impl Store {
    /// #8769: one page of a past run's roots for a seat whose current grant covers the run's cohort.
    pub fn agent_source_worktree_settlement_run_page(
        &self,
        caller: Uuid,
        run_id: Uuid,
        after_position: Option<u32>,
        limit: u32,
    ) -> Result<AgentSettlementRunPageV1> {
        let limit = limit.clamp(1, AGENT_SETTLEMENT_RUN_PAGE_MAX_LIMIT);
        let projects = self.agent_source_worktree_projects(caller)?;
        type Header = (
            String,
            String,
            String,
            String,
            String,
            SourceWorktreeSettlementCountsV1,
            String,
            String,
            Option<String>,
        );
        let header: Option<Header> = self
            .conn
            .query_row(
                "SELECT repository_identity,canonical_repo_dir,target_ref,target_oid,state,
                        observed_count,eligible_count,retained_count,settled_count,refused_count,
                        recovery_required_count,unattempted_count,created_at,updated_at,finished_at
                   FROM source_worktree_settlement_current_runs WHERE run_id=?1",
                [run_id.to_string()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        SourceWorktreeSettlementCountsV1 {
                            observed: row.get(5)?,
                            eligible: row.get(6)?,
                            retained: row.get(7)?,
                            settled: row.get(8)?,
                            refused: row.get(9)?,
                            recovery_required: row.get(10)?,
                            unattempted: row.get(11)?,
                        },
                        row.get(12)?,
                        row.get(13)?,
                        row.get(14)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            repository_identity,
            canonical_repo_dir,
            target_ref,
            target_oid,
            state,
            counts,
            created_at,
            updated_at,
            finished_at,
        )) = header
        else {
            return Err(settlement_run_not_in_scope());
        };
        let mut covered =
            match self.authorize_agent_source_worktree_cohort(caller, &repository_identity) {
                Ok(()) => true,
                Err(DaemonError::StructuredRpc { data, .. })
                    if data["code"] == "storage_control_not_in_scope" =>
                {
                    false
                }
                Err(error) => return Err(error),
            };
        for project in &projects {
            covered |= self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM projects WHERE id=?1 AND path=?2)
                     OR EXISTS(SELECT 1 FROM source_worktree_settlement_retained_roots rr
                                JOIN sessions s ON s.id=rr.session_id
                               WHERE rr.run_id=?3 AND s.project_id=?1)
                     OR EXISTS(SELECT 1 FROM source_worktree_settlement_items i
                                JOIN sessions s ON s.id=i.session_id
                               WHERE i.run_id=?3 AND s.project_id=?1)",
                rusqlite::params![project.to_string(), canonical_repo_dir, run_id.to_string()],
                |row| row.get::<_, bool>(0),
            )?;
        }
        if !covered {
            return Err(settlement_run_not_in_scope());
        }

        let removal_present: u32 = self.conn.query_row(
            "SELECT count(*) FROM source_worktree_settlement_items WHERE run_id=?1",
            [run_id.to_string()],
            |row| row.get(0),
        )?;
        let retained_present: u32 = self.conn.query_row(
            "SELECT count(*) FROM source_worktree_settlement_retained_roots WHERE run_id=?1",
            [run_id.to_string()],
            |row| row.get(0),
        )?;
        let removal_receipts = AgentSettlementReceiptCountV1 {
            expected: counts.eligible,
            present: removal_present,
        };
        let retained_receipts = AgentSettlementReceiptCountV1 {
            expected: counts.retained,
            present: retained_present,
        };

        let start = after_position.map_or(0_i64, |position| i64::from(position) + 1);
        let limit_len = limit as usize;
        let eligible = i64::from(counts.eligible);
        let corrupt = |message: String| DaemonError::Store(message);
        let mut roots: Vec<AgentSettlementRootReceiptV1> = Vec::new();
        let mut more = false;
        {
            let mut statement = self.conn.prepare(
                "SELECT sequence,session_id,custody_id,sandbox_root,source_ref,source_oid,phase,
                        refusal_code,before_observation,after_observation,updated_at
                   FROM source_worktree_settlement_items
                  WHERE run_id=?1 AND sequence>=?2 AND sequence<?3 ORDER BY sequence",
            )?;
            let rows = statement.query_map(
                rusqlite::params![run_id.to_string(), start, eligible],
                |row| {
                    Ok((
                        row.get::<_, u32>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, String>(6)?,
                        row.get::<_, Option<String>>(7)?,
                        row.get::<_, Option<String>>(8)?,
                        row.get::<_, Option<String>>(9)?,
                        row.get::<_, String>(10)?,
                    ))
                },
            )?;
            for row in rows {
                let (
                    sequence,
                    session_id,
                    custody_id,
                    sandbox_root,
                    source_ref,
                    source_oid,
                    phase,
                    refusal_code,
                    before,
                    after,
                    recorded_at,
                ) = row?;
                let phase: SourceWorktreeSettlementPhaseV1 = phase.parse().map_err(corrupt)?;
                let root = AgentSettlementRootReceiptV1 {
                    position: sequence,
                    session_id: Uuid::parse_str(&session_id)
                        .map_err(|error| corrupt(error.to_string()))?,
                    custody_id: Uuid::parse_str(&custody_id)
                        .map_err(|error| corrupt(error.to_string()))?,
                    sandbox_root,
                    source_ref,
                    source_oid: Some(SourceWorktreeGitOidV1::parse(source_oid).map_err(corrupt)?),
                    outcome: AgentSettlementRootOutcomeV1::from_phase(&phase),
                    phase: Some(phase),
                    refusal_code: refusal_code
                        .map(|value| value.parse::<SourceWorktreeSettlementRefusalV1>())
                        .transpose()
                        .map_err(corrupt)?,
                    disposition: None,
                    detail: after
                        .or(before)
                        .map(|value| truncate_agent_settlement_detail(&value)),
                    recorded_at,
                };
                if !self.root_visible(&projects, &root)? {
                    continue;
                }
                if roots.len() == limit_len {
                    more = true;
                    break;
                }
                roots.push(root);
            }
        }
        if !more {
            let mut statement = self.conn.prepare(
                "SELECT sequence,session_id,custody_id,sandbox_root,source_ref,disposition,diagnostic
                   FROM source_worktree_settlement_retained_roots
                  WHERE run_id=?1 AND sequence>=?2 AND sequence<?3 ORDER BY sequence",
            )?;
            let rows = statement.query_map(
                rusqlite::params![
                    run_id.to_string(),
                    (start - eligible).max(0),
                    i64::from(counts.retained),
                ],
                |row| {
                    Ok((
                        row.get::<_, u32>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, Option<String>>(6)?,
                    ))
                },
            )?;
            for row in rows {
                let (
                    sequence,
                    session_id,
                    custody_id,
                    sandbox_root,
                    source_ref,
                    disposition,
                    detail,
                ) = row?;
                let root = AgentSettlementRootReceiptV1 {
                    position: counts.eligible.saturating_add(sequence),
                    session_id: Uuid::parse_str(&session_id)
                        .map_err(|error| corrupt(error.to_string()))?,
                    custody_id: Uuid::parse_str(&custody_id)
                        .map_err(|error| corrupt(error.to_string()))?,
                    sandbox_root,
                    source_ref,
                    source_oid: None,
                    outcome: AgentSettlementRootOutcomeV1::Retained,
                    phase: None,
                    refusal_code: None,
                    disposition: Some(
                        serde_json::from_value(serde_json::Value::String(disposition))
                            .map_err(|error| corrupt(error.to_string()))?,
                    ),
                    detail: detail.map(|value| truncate_agent_settlement_detail(&value)),
                    recorded_at: created_at.clone(),
                };
                if !self.root_visible(&projects, &root)? {
                    continue;
                }
                if roots.len() == limit_len {
                    more = true;
                    break;
                }
                roots.push(root);
            }
        }

        let next_after_position = more.then(|| roots[limit_len - 1].position);
        Ok(AgentSettlementRunPageV1 {
            run_id,
            repository_identity,
            state: state.parse().map_err(corrupt)?,
            target_ref,
            target_oid: SourceWorktreeGitOidV1::parse(target_oid).map_err(corrupt)?,
            counts,
            created_at,
            updated_at,
            finished_at,
            receipts_pruned: removal_receipts.present < removal_receipts.expected
                || retained_receipts.present < retained_receipts.expected,
            removal_receipts,
            retained_receipts,
            roots,
            next_after_position,
        })
    }

    fn root_visible(&self, projects: &[Uuid], root: &AgentSettlementRootReceiptV1) -> Result<bool> {
        Ok(self
            .historical_root_scope_disposition(projects, root.custody_id)?
            .is_none())
    }

    // #8769: a tombstoned root has no owner session, so only live roots keep the null-owner rule.
    fn historical_root_scope_disposition(
        &self,
        projects: &[Uuid],
        custody_id: Uuid,
    ) -> Result<Option<SourceWorktreeDispositionV1>> {
        use SourceWorktreeDispositionV1 as D;
        let mut statement = self.conn.prepare(
            "SELECT s.project_id FROM (
                 SELECT owner_session_id AS session_id FROM sandbox_custody_roots
                  WHERE custody_id=?1 AND (owner_session_id IS NOT NULL OR state='live')
                 UNION SELECT id FROM sessions WHERE sandbox_custody_id=?1
                 UNION SELECT session_id FROM source_worktree_settlement_items WHERE custody_id=?1
                 UNION SELECT session_id FROM source_worktree_settlement_retained_roots
                  WHERE custody_id=?1
             ) linked LEFT JOIN sessions s ON s.id=linked.session_id
             JOIN sandbox_custody_roots r ON r.custody_id=?1 LIMIT ?2",
        )?;
        let rows = statement.query_map(
            rusqlite::params![
                custody_id.to_string(),
                SETTLEMENT_DEPENDENCY_SCAN_MAX_RECORDS as i64 + 1
            ],
            |row| row.get::<_, Option<String>>(0),
        )?;
        let mut count = 0;
        let mut foreign = false;
        for row in rows {
            count += 1;
            let Some(project) = row?.and_then(|p| Uuid::parse_str(&p).ok()) else {
                return Ok(Some(D::RetainedUnknownOwner));
            };
            foreign |= !projects.contains(&project);
        }
        Ok(
            if count == 0 || count > SETTLEMENT_DEPENDENCY_SCAN_MAX_RECORDS {
                Some(D::RetainedUnknownOwner)
            } else if foreign {
                Some(D::RetainedForeignOwner)
            } else {
                None
            },
        )
    }
}

#[cfg(test)]
#[path = "settlement_run_read_tests.rs"]
mod tests;
