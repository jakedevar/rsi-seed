use super::*;
use crate::sandbox::custody::{CustodyClassification, CustodyService};
use crate::store::sandbox_custody::PersistedCustody;
use rsi_common::types::SessionStatus;
use rusqlite::Connection;
use std::path::PathBuf;

pub const MAX_ATTACHMENTS: usize = 16;
pub use rsid_config::consult_source::MAX_TEXT;
pub const MAX_CONTEXT: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsultScope {
    pub project: Uuid,
    pub note_issue: Uuid,
    pub(crate) repository: PathBuf,
    pub(crate) custody: Option<PersistedCustody>,
    pub inputs: Vec<Uuid>,
}

impl Store {
    pub fn consult_sponsor_operation(
        &self,
        caller: Uuid,
    ) -> Result<Option<crate::store::manager_actions::ManagerActionOperationV2>> {
        Self::live_issue_binding_for_worker_on(&self.conn, caller)?
            .map(|(_, _, id)| {
                self.manager_action_operation(id)?
                    .ok_or_else(|| DaemonError::PolicyDenied("consult_sponsor_unavailable".into()))
            })
            .transpose()
    }

    pub fn consult_issue_scope(
        &self,
        caller: Uuid,
        project: Option<Uuid>,
        target: Uuid,
        inputs: &[Uuid],
        reads_source: bool,
        expected: Option<&ConsultScope>,
    ) -> Result<(ConsultScope, Vec<String>)> {
        let tx = self.conn.unchecked_transaction()?;
        let result = self.consult_issue_scope_in(
            &tx,
            caller,
            project,
            target,
            inputs,
            reads_source,
            expected,
        )?;
        tx.commit()?;
        Ok(result)
    }

    pub fn consult_issue_scope_in(
        &self,
        tx: &Transaction<'_>,
        caller: Uuid,
        project: Option<Uuid>,
        target: Uuid,
        inputs: &[Uuid],
        reads_source: bool,
        expected: Option<&ConsultScope>,
    ) -> Result<(ConsultScope, Vec<String>)> {
        let denied = || DaemonError::PolicyDenied("consult_authority_denied".into());
        let session = self.get_session(caller)?.ok_or_else(denied)?;
        if inputs.len() > MAX_ATTACHMENTS
            || !matches!(
                session.status,
                SessionStatus::Starting | SessionStatus::Running | SessionStatus::WaitingApproval
            )
            || session.agent_role.as_deref() == Some(rsi_common::intake_agent::INTAKE_AGENT_ROLE)
            || self.displaced_manager_seat(caller)?.is_some()
            || self.session_or_custody_has_settlement_fence(caller)?
        {
            return Err(denied());
        }
        let (project, note_issue, bound) =
            Self::issue_handoff_scope_tx(tx, caller, project, Some(target), None)?;
        if !bound {
            Self::resolve_agent_issue_manager_authority_tx(tx, caller, Some(project), true)?;
            if self
                .get_harness_manager_notice_config(project)?
                .is_some_and(|seat| seat.current_session_id == Some(caller))
                && !self.manager_appointment_active(caller)?
            {
                return Err(denied());
            }
        } else if let Some((_, input)) = Self::live_topology_issue_binding_on(tx, caller)?
            && inputs.iter().any(|id| *id != input)
        {
            return Err(denied());
        }
        let own_project = session.project_id.ok_or_else(denied)?;
        if reads_source && own_project != project {
            return Err(denied());
        }
        let repository = self
            .get_project(own_project)?
            .and_then(|row| row.path)
            .ok_or_else(denied)?;
        let custody = match CustodyService::classify(&session)? {
            CustodyClassification::OrdinaryUnsandboxed => {
                if session.working_dir != repository
                    || tx.query_row(
                        "SELECT sandbox_custody_id IS NOT NULL FROM sessions WHERE id=?1",
                        [caller.to_string()],
                        |row| row.get::<_, bool>(0),
                    )?
                {
                    return Err(denied());
                }
                None
            }
            CustodyClassification::RequiresPersistedAuthentication => {
                let custody = self.live_custody_for_session(caller)?;
                if session.sandbox_root.as_deref()
                    != Some(std::path::Path::new(&custody.sandbox_root))
                    || session.sandbox_branch.as_deref() != Some(&custody.sandbox_branch)
                    || session.working_dir != std::path::Path::new(&custody.canonical_repo_dir)
                {
                    return Err(denied());
                }
                Some(custody)
            }
        };
        let available = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM issues WHERE id=?1 AND project_id=?2 AND archived_at IS NULL)",
            params![note_issue.to_string(), project.to_string()], |row| row.get::<_, bool>(0),
        )?;
        if !available {
            return Err(denied());
        }
        for &id in inputs {
            let request = AgentGetIssueRequestV1 {
                issue_id: Some(id),
                display_number: None,
                project_id: Some(project),
                handoffs_before_sequence: None,
                review_assignment_id: None,
            };
            if Self::agent_get_issue_scope_tx(tx, caller, &request)? != (project, id)
                || !tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM issues WHERE project_id=?1 AND id=?2)",
                    params![project.to_string(), id.to_string()],
                    |row| row.get::<_, bool>(0),
                )?
            {
                return Err(denied());
            }
        }
        let scope = ConsultScope {
            project,
            note_issue,
            repository,
            custody,
            inputs: inputs.to_vec(),
        };
        let mut bodies = Vec::new();
        if let Some(expected) = expected {
            if expected != &scope {
                return Err(denied());
            }
            let mut remaining = MAX_CONTEXT;
            for id in inputs {
                let body: Option<String> = tx
                    .query_row(
                        "SELECT body FROM issues WHERE id=?1 AND project_id=?2
                     AND length(CAST(body AS BLOB)) <= ?3",
                        params![id.to_string(), project.to_string(), remaining.min(MAX_TEXT)],
                        |row| row.get(0),
                    )
                    .optional()?;
                let body =
                    body.ok_or_else(|| DaemonError::InvalidParam("consult_context_limit".into()))?;
                remaining -= body.len();
                bodies.push(body);
            }
        }
        Ok((scope, bodies))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn unaffiliated_or_intake_caller_has_no_consult_note_target() {
        let store = Store::open_in_memory().unwrap();
        let mut session = crate::test_support::make_test_session();
        session.agent_role = Some(rsi_common::intake_agent::INTAKE_AGENT_ROLE.into());
        store.insert_session(&session).unwrap();
        for caller in [session.id, Uuid::new_v4()] {
            assert!(
                matches!(store.consult_issue_scope(caller, None, Uuid::new_v4(), &[], false, None),
                Err(DaemonError::PolicyDenied(code)) if code == "consult_authority_denied")
            );
        }
    }
}

impl Store {
    pub fn consult_delivery_scope(
        &self,
        tx: &Transaction<'_>,
        caller: Uuid,
        project: Uuid,
        issue: Uuid,
        inputs: &[Uuid],
    ) -> Result<bool> {
        let Some(session) = self.get_session(caller)? else {
            return Ok(false);
        };
        if matches!(
            session.status,
            SessionStatus::Archived | SessionStatus::Deleted
        ) || session.agent_role.as_deref() == Some(rsi_common::intake_agent::INTAKE_AGENT_ROLE)
            || self.displaced_manager_seat(caller)?.is_some()
            || self.session_or_custody_has_settlement_fence(caller)?
            || self.published_lineage_tip(caller)? != Some(caller)
        {
            return Ok(false);
        }
        let issue_open = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM issues WHERE id=?1 AND project_id=?2 AND archived_at IS NULL)",
            params![issue.to_string(), project.to_string()],
            |row| row.get::<_, bool>(0),
        )?;
        if !issue_open {
            return Ok(false);
        }
        let manager =
            match Self::resolve_agent_issue_manager_authority_tx(tx, caller, Some(project), true) {
                Ok(authority) => authority.project_id == project,
                Err(DaemonError::PolicyDenied(_) | DaemonError::InvalidParam(_)) => false,
                Err(error) => return Err(error),
            };
        if manager {
            if self
                .get_harness_manager_notice_config(project)?
                .is_some_and(|seat| seat.current_session_id == Some(caller))
                && !self.manager_appointment_active(caller)?
            {
                return Ok(false);
            }
        } else {
            let worker = Self::bound_issue_for_worker_on(tx, caller)? == Some((project, issue))
                && self.superseded_issue_recovery_notice(caller)?.is_none();
            if !worker
                && Self::live_topology_issue_binding_on(tx, caller)? != Some((project, issue))
            {
                return Ok(false);
            }
        }
        for &input in inputs {
            let request = AgentGetIssueRequestV1 {
                issue_id: Some(input),
                display_number: None,
                project_id: Some(project),
                handoffs_before_sequence: None,
                review_assignment_id: None,
            };
            match Self::agent_get_issue_scope_tx(tx, caller, &request) {
                Ok(scope) if scope == (project, input) => {}
                Ok(_)
                | Err(
                    DaemonError::PolicyDenied(_)
                    | DaemonError::InvalidParam(_)
                    | DaemonError::StructuredRpc { .. },
                ) => return Ok(false),
                Err(error) => return Err(error),
            }
        }
        Ok(true)
    }
}

use chrono::{DateTime, Utc};
use rsi_common::types::{
    ConsultNote, ConsultResult, ConsultState, Recurrence, ScheduleSpec, ScheduledJob, WakeMode,
};

pub enum ConsultWake {
    Other,
    Retired,
    Settled(ConsultState),
}

fn state(raw: String) -> rusqlite::Result<ConsultState> {
    ConsultState::from_ledger(&raw).ok_or(rusqlite::Error::InvalidQuery)
}

impl Store {
    pub(super) fn consult_notes(
        tx: &Transaction<'_>,
        project: Uuid,
        issue: Uuid,
    ) -> Result<Vec<ConsultNote>> {
        let mut stmt = tx.prepare(
            "SELECT r.id,r.state,r.model,d.settled_at,r.cost_micro
             FROM consult_requests r JOIN consult_deliveries d ON d.consult=r.id
             JOIN issues i ON i.id=r.note_issue AND i.project_id=r.project
             WHERE r.project=?1 AND r.note_issue=?2 AND d.note_visible=1 AND i.archived_at IS NULL
             ORDER BY r.created_at DESC,r.id LIMIT 16",
        )?;
        Ok(stmt
            .query_map(params![project.to_string(), issue.to_string()], |r| {
                Ok(ConsultNote {
                    consult_id: r
                        .get::<_, String>(0)?
                        .parse()
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    state: state(r.get(1)?)?,
                    model: r.get(2)?,
                    settled_at: r.get(3)?,
                    cost_micro_usd: r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn consult_result(&self, caller: Uuid, id: Uuid) -> Result<ConsultResult> {
        let unavailable = || DaemonError::PolicyDenied("consult_result_unavailable".into());
        let tx = self.conn.unchecked_transaction()?;
        let (project, issue, inputs): (String, String, String) = tx
            .query_row(
                "SELECT r.project,r.note_issue,d.inputs_json FROM consult_requests r
             JOIN consult_deliveries d ON d.consult=r.id
             WHERE r.id=?1 AND r.caller=?2 AND d.inputs_json IS NOT NULL",
                params![id.to_string(), caller.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?
            .ok_or_else(unavailable)?;
        if !self.consult_delivery_scope(
            &tx,
            caller,
            project.parse().map_err(|_| unavailable())?,
            issue.parse().map_err(|_| unavailable())?,
            &serde_json::from_str::<Vec<Uuid>>(&inputs)?,
        )? {
            return Err(unavailable());
        }
        let result = Self::consult_result_in(&tx, id)?;
        tx.commit()?;
        Ok(result)
    }

    pub fn consult_result_in(tx: &Connection, id: Uuid) -> Result<ConsultResult> {
        Ok(tx.query_row(
            "SELECT r.state,r.model,r.head,r.diff_base,r.reserved_micro,r.cost_micro,
                 d.settled_at,d.reconciled_at,d.refusal,r.answer
             FROM consult_requests r LEFT JOIN consult_deliveries d ON d.consult=r.id WHERE r.id=?1",
            [id.to_string()],
            |r| Ok(ConsultResult {
                consult_id: id,
                state: state(r.get(0)?)?,
                model: r.get(1)?,
                source_head: r.get(2)?,
                diff_base: r.get(3)?,
                cap_reserved_micro_usd: r.get(4)?,
                cost_micro_usd: r.get(5)?,
                settled_at: r.get(6)?,
                reconciled_at: r.get(7)?,
                refusal: r.get(8)?,
                answer: r.get(9)?,
            }),
        )?)
    }

    pub fn arm_consult_wake(
        tx: &Transaction<'_>,
        id: Uuid,
        caller: Uuid,
        project: Uuid,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let job = ScheduledJob {
            id,
            name: format!("consult-settled:{id}"),
            message: String::new(),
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
            project_id: Some(project),
            created_at: now,
            updated_at: now,
            wake_mode: WakeMode::Resume,
            wake_session_id: Some(caller),
        };
        crate::store::scheduled_jobs::insert_scheduled_job_conn(tx, &job)?;
        tx.execute(
            "UPDATE scheduled_jobs SET schedule_json=json_set(schedule_json,'$.consult_settled',?1) WHERE id=?1",
            [id.to_string()],
        )?;
        Ok(())
    }

    pub fn consult_wake_state(&self, id: Uuid, target: Option<Uuid>) -> Result<ConsultWake> {
        let tx = self.conn.unchecked_transaction()?;
        let wake = self.consult_wake_state_in(&tx, id, target)?;
        tx.commit()?;
        Ok(wake)
    }

    pub fn is_consult_wake(&self, id: Uuid) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM consult_deliveries WHERE consult=?1 AND note_visible=1)",
            [id.to_string()],
            |row| row.get(0),
        )?)
    }

    pub(in crate::store) fn consult_wake_state_in(
        &self,
        tx: &Transaction<'_>,
        id: Uuid,
        target: Option<Uuid>,
    ) -> Result<ConsultWake> {
        let row: Option<(String, String, String, String, String, bool)> = tx
            .query_row(
                "SELECT r.caller,r.project,r.note_issue,d.inputs_json,r.state,
                    EXISTS(SELECT 1 FROM scheduled_jobs j WHERE j.id=r.id AND j.enabled=1
                        AND j.wake_session_id=r.caller AND j.wake_mode='resume')
             FROM consult_deliveries d JOIN consult_requests r ON r.id=d.consult
             WHERE d.consult=?1 AND d.note_visible=1",
                [id.to_string()],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .optional()?;
        let Some((caller, project, issue, inputs, status, armed)) = row else {
            return Ok(ConsultWake::Other);
        };
        let parse = |raw: String| {
            raw.parse()
                .map_err(|_| DaemonError::Store("invalid consult identity".into()))
        };
        let caller = parse(caller)?;
        let deliver = armed
            && Some(caller) == target
            && self.consult_delivery_scope(
                tx,
                caller,
                parse(project)?,
                parse(issue)?,
                &serde_json::from_str::<Vec<Uuid>>(&inputs)?,
            )?;
        Ok(if deliver {
            ConsultWake::Settled(state(status)?)
        } else {
            ConsultWake::Retired
        })
    }
}
