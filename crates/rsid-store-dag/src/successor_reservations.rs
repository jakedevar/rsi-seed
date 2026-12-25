use crate::Store;
use crate::error::{DaemonError, Result};
use chrono::{SecondsFormat, Utc};
use rsi_common::agent_coordination::{AgentReserveSuccessorRequestV1, AgentSuccessorStateV1};
use rsi_common::types::{Session, SessionKind, SessionStatus, is_leaf_kind, legal_children};
use rsid_store::store::row_mappers::{session_kind_to_str, str_to_session_status};
use rsid_store::store::sandbox_custody::{
    CustodyRootGuard, SessionCustodyBinding, bind_on, lock_custody_root,
};
use rsid_store::store::successor_reservations::{
    AGENT_SUCCESSOR_RECONCILE_PAGE_MAX, AgentSuccessorCommitFault, AgentSuccessorCursor,
    AgentSuccessorLaunchIds, AgentSuccessorPage, AgentSuccessorReservation,
    AgentSuccessorReservationIds, ClaimAgentSuccessorOutcome, ReserveAgentSuccessorOutcome,
    get_session_on, inherited_launch_json, insert_session_on, map_reservation, owning_epic,
    reject_agent_successor_predecessor_continuation_on,
};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

mod unpublished;
pub use unpublished::UnpublishedSuccessorStore;

#[cfg(any(test, feature = "test-seam"))]
thread_local! {
    static COMMIT_FAULT: std::cell::RefCell<Option<AgentSuccessorCommitFault>> = const { std::cell::RefCell::new(None) };
}

#[cfg(any(test, feature = "test-seam"))]
pub fn successor_test_fail_next_commit(fault: AgentSuccessorCommitFault) {
    COMMIT_FAULT.with(|slot| *slot.borrow_mut() = Some(fault));
}

#[cfg(any(test, feature = "test-seam"))]
fn commit_fault(fault: AgentSuccessorCommitFault) -> Result<()> {
    if COMMIT_FAULT.with(|slot| {
        if *slot.borrow() == Some(fault) {
            *slot.borrow_mut() = None;
            true
        } else {
            false
        }
    }) {
        return Err(DaemonError::Store(format!(
            "injected successor authority commit fault: {fault:?}"
        )));
    }
    Ok(())
}

#[cfg(not(any(test, feature = "test-seam")))]
fn commit_fault(_: AgentSuccessorCommitFault) -> Result<()> {
    Ok(())
}

// #9161: copy of rsid_store successor_reservations::RESERVATION_SELECT; `reservation_select_copy_matches_rsid_store` pins it.
pub(crate) const RESERVATION_SELECT: &str = "reservation_id,predecessor_session_id,epic_id,candidate_session_id,caller_key_digest,request_json,request_fingerprint,candidate_kind,inherited_launch_json,expected_lead_session_id,expected_lead_generation,state,state_version,launch_attempt_id,model_invocation_id,establishment_evidence_json,establishment_digest,published_at,terminal_reason,safe_error_class,reserved_at,updated_at";

pub(crate) fn digest(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part.as_bytes());
    }
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

pub(crate) fn now_string() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn get_reservation_on(
    tx: &Transaction<'_>,
    reservation_id: Uuid,
) -> Result<Option<AgentSuccessorReservation>> {
    Ok(tx
        .query_row(
            &format!(
                "SELECT {RESERVATION_SELECT} FROM agent_successor_reservations WHERE reservation_id=?1"
            ),
            [reservation_id.to_string()],
            map_reservation,
        )
        .optional()?)
}

/// Prove the complete generation-one custody aggregate required for a
/// successor provider effect or Epic-lead transfer. The public Session tuple,
/// immutable allocation event, authoritative root, SQL-only link, and cached
/// execution projection must all describe the same candidate-owned worktree.
fn agent_successor_live_custody_matches_on(
    tx: &Transaction<'_>,
    candidate_session_id: Uuid,
) -> Result<bool> {
    tx.query_row(
        "SELECT EXISTS(
             SELECT 1
             FROM sessions s
             JOIN sandbox_custody_roots r ON r.custody_id=s.sandbox_custody_id
             JOIN sandbox_custody_events e
               ON e.custody_id=r.custody_id AND e.sequence=1
             JOIN session_execution_projections p ON p.session_id=s.id
             WHERE s.id=?1
               AND s.sandbox_kind='GitWorktree'
               AND s.sandbox_cleanup_state='Live'
               AND s.working_dir=r.canonical_repo_dir
               AND s.sandbox_root=r.sandbox_root
               AND s.sandbox_branch=r.sandbox_branch
               AND r.allocation_id=s.id
               AND r.owner_session_id=s.id
               AND r.state='live'
               AND r.generation=1
               AND r.validation_state='verified'
               AND r.validated_generation=1
               AND r.validated_at IS NOT NULL
               AND r.validation_error_code IS NULL
               AND r.repository_identity<>''
               AND r.source_commit<>''
               AND e.event_kind='allocated'
               AND e.cause='fresh_launch'
               AND e.from_generation IS NULL
               AND e.to_generation=1
               AND e.from_owner_session_id IS NULL
               AND e.to_owner_session_id=s.id
               AND e.prior_state IS NULL
               AND e.next_state='live'
               AND e.error_code IS NULL
               AND p.schema_version=1
               AND p.projection_version=1
               AND p.execution_state='live_sandboxed'
               AND p.freshness='verified'
               AND p.canonical_repo_dir=r.canonical_repo_dir
               AND p.effective_cwd=r.sandbox_root
               AND p.custody_id=r.custody_id
               AND p.custody_generation=r.generation
               AND p.validated_at IS NOT NULL
               AND p.error_code IS NULL
         )",
        [candidate_session_id.to_string()],
        |row| row.get(0),
    )
    .map_err(Into::into)
}

fn authority_digest(record: &AgentSuccessorReservation, next: AgentSuccessorStateV1) -> String {
    digest(&[
        "agent.successor.authority.v1",
        &record.reservation_id.to_string(),
        &record.predecessor_session_id.to_string(),
        &record.epic_id.to_string(),
        &record.expected_lead_generation.to_string(),
        next.as_str(),
    ])
}

fn insert_transition(
    tx: &Transaction<'_>,
    record: &AgentSuccessorReservation,
    transition_id: Uuid,
    from: Option<AgentSuccessorStateV1>,
    to: AgentSuccessorStateV1,
    version: u64,
    reason: Option<&str>,
    at: &str,
) -> Result<()> {
    tx.execute(
        "INSERT INTO agent_successor_transitions
         (transition_id,reservation_id,state_version,from_state,to_state,authority_digest,launch_attempt_id,model_invocation_id,reason,created_at)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        params![
            transition_id.to_string(),
            record.reservation_id.to_string(),
            i64::try_from(version).map_err(|_| DaemonError::InvalidParam("agent successor version overflow".into()))?,
            from.map(AgentSuccessorStateV1::as_str),
            to.as_str(),
            authority_digest(record, to),
            record.launch_attempt_id.map(|id| id.to_string()),
            record.model_invocation_id.map(|id| id.to_string()),
            reason,
            at,
        ],
    )?;
    Ok(())
}

#[rsid_store_ext::store_ext(SuccessorReservationStore)]
impl Store {
    /// Persist the stable candidate, exact invocation binding, frozen tags,
    /// and its distinct generation-one custody root as one pre-provider-effect
    /// boundary. Generic launch finalization must never be responsible for any
    /// member of the successor authority witness.
    pub fn insert_agent_successor_session_with_custody(
        &self,
        reservation: &AgentSuccessorReservation,
        session: &Session,
        invocation_id: Uuid,
        binding: SessionCustodyBinding,
    ) -> Result<()> {
        self.insert_agent_successor_session_with_custody_holding(
            reservation,
            session,
            invocation_id,
            binding,
            None,
        )
    }

    /// [`Self::insert_agent_successor_session_with_custody`] for a caller that
    /// already holds the new root's custody stripe (see
    /// `Store::insert_direct_session_with_custody_and_invocation_holding`).
    pub fn insert_agent_successor_session_with_custody_holding(
        &self,
        reservation: &AgentSuccessorReservation,
        session: &Session,
        invocation_id: Uuid,
        binding: SessionCustodyBinding,
        held: Option<CustodyRootGuard>,
    ) -> Result<()> {
        let custody_id = match &binding {
            SessionCustodyBinding::New(root) => root.custody_id,
            SessionCustodyBinding::Ordinary
            | SessionCustodyBinding::Reuse { .. }
            | SessionCustodyBinding::Transfer { .. } => {
                return Err(DaemonError::Store(
                    "agent successor persistence requires a new custody root".into(),
                ));
            }
        };
        let _root_guard = held.unwrap_or_else(|| lock_custody_root(custody_id));
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let current = get_reservation_on(&tx, reservation.reservation_id)?.ok_or_else(|| {
            DaemonError::InvalidParam(format!(
                "agent_successor_unknown:{}",
                reservation.reservation_id
            ))
        })?;
        let frozen = current.inherited_launch()?;
        let expected_tags = current
            .request
            .tags
            .clone()
            .unwrap_or_else(|| frozen.tags.clone());
        if current.state != reservation.state
            || current.state_version != reservation.state_version
            || !matches!(
                current.state,
                AgentSuccessorStateV1::Launching | AgentSuccessorStateV1::Uncertain
            )
            || current.launch_attempt_id.is_none()
            || current.launch_attempt_id != reservation.launch_attempt_id
            || current.model_invocation_id != Some(invocation_id)
            || current.model_invocation_id != reservation.model_invocation_id
            || session.id != current.candidate_session_id
            || session.session_kind != current.candidate_kind
            || session.parent_id != Some(current.epic_id)
            || session.continued_from != Some(current.predecessor_session_id)
            || session.provider != frozen.provider()?
            || session.project_id != frozen.project_id
            || session.working_dir.as_path() != std::path::Path::new(&frozen.working_dir)
            || session.query != current.request.query
            || session.model != current.request.model.clone().or(frozen.model)
            || session.effort != current.request.effort.clone().or(frozen.effort)
            || session.tags != expected_tags
            || session.topology_node_id != current.request.topology_node
            || session.topology_iteration != current.request.iteration.unwrap_or(0)
            || session.status != SessionStatus::Starting
            || (frozen.rotation_disabled_at.is_some()
                && session.rotation_disabled_at != frozen.rotation_disabled_at)
        {
            return Err(DaemonError::InvalidParam(
                "agent_successor_pre_effect_binding_mismatch".into(),
            ));
        }
        let invocation_matches: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM model_invocations
             WHERE id=?1 AND session_id=?2 AND purpose='agent.reserve_successor'
               AND admission_status='admitted' AND status='running')",
            params![invocation_id.to_string(), session.id.to_string()],
            |row| row.get(0),
        )?;
        if !invocation_matches {
            return Err(DaemonError::InvalidParam(
                "agent_successor_pre_effect_invocation_mismatch".into(),
            ));
        }
        insert_session_on(&tx, session)?;
        let bound = tx.execute(
            "UPDATE sessions SET model_invocation_id=?1,updated_at=?2 WHERE id=?3",
            params![
                invocation_id.to_string(),
                now_string(),
                session.id.to_string()
            ],
        )?;
        if bound != 1 {
            return Err(DaemonError::Store(
                "agent successor candidate invocation binding failed".into(),
            ));
        }
        for tag in &session.tags {
            tx.execute(
                "INSERT OR IGNORE INTO session_tags(session_id,tag) VALUES(?1,?2)",
                params![session.id.to_string(), tag],
            )?;
        }
        bind_on(&tx, session.id, binding)?;
        tx.commit()?;
        Ok(())
    }

    /// Freshly prove the exact durable baton witness immediately before a
    /// provider effect. The transaction covers the reservation aggregate, the
    /// candidate incarnation, its admitted invocation, and the predecessor's
    /// still-exclusive Epic lead generation.
    pub fn validate_agent_successor_provider_effect_fence(
        &self,
        expected: &AgentSuccessorReservation,
        invocation_id: Uuid,
    ) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let current = get_reservation_on(&tx, expected.reservation_id)?.ok_or_else(|| {
            DaemonError::PolicyDenied(format!(
                "agent_successor_provider_effect_reservation_missing:{}",
                expected.reservation_id
            ))
        })?;
        if current.predecessor_session_id != expected.predecessor_session_id
            || current.epic_id != expected.epic_id
            || current.candidate_session_id != expected.candidate_session_id
            || current.caller_key_digest != expected.caller_key_digest
            || current.request_fingerprint != expected.request_fingerprint
            || current.candidate_kind != expected.candidate_kind
            || current.inherited_launch_json != expected.inherited_launch_json
            || current.expected_lead_session_id != expected.expected_lead_session_id
            || current.expected_lead_generation != expected.expected_lead_generation
            || current.state != expected.state
            || !matches!(
                current.state,
                AgentSuccessorStateV1::Launching | AgentSuccessorStateV1::Uncertain
            )
            || current.state_version != expected.state_version
            || current.launch_attempt_id != expected.launch_attempt_id
            || current.model_invocation_id != Some(invocation_id)
            || current.model_invocation_id != expected.model_invocation_id
        {
            return Err(DaemonError::PolicyDenied(format!(
                "agent_successor_provider_effect_reservation_mismatch:{}",
                expected.reservation_id
            )));
        }

        let frozen = current.inherited_launch()?;
        let mut expected_tags = current
            .request
            .tags
            .clone()
            .unwrap_or_else(|| frozen.tags.clone());
        let candidate = get_session_on(&tx, current.candidate_session_id)?.ok_or_else(|| {
            DaemonError::PolicyDenied(format!(
                "agent_successor_provider_effect_candidate_missing:{}",
                current.candidate_session_id
            ))
        })?;
        let candidate_invocation: Option<String> = tx.query_row(
            "SELECT model_invocation_id FROM sessions WHERE id=?1",
            [candidate.id.to_string()],
            |row| row.get(0),
        )?;
        let mut durable_tags = tx
            .prepare("SELECT tag FROM session_tags WHERE session_id=?1 ORDER BY tag")?
            .query_map([candidate.id.to_string()], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        durable_tags.sort();
        expected_tags.sort();
        let invocation_id_string = invocation_id.to_string();
        if candidate.id != current.candidate_session_id
            || candidate.session_kind != current.candidate_kind
            || !is_leaf_kind(candidate.session_kind)
            || candidate.parent_id != Some(current.epic_id)
            || candidate.continued_from != Some(current.predecessor_session_id)
            || candidate.provider != frozen.provider()?
            || candidate.project_id != frozen.project_id
            || candidate.agent_role != frozen.agent_role
            || candidate.epic_spawn_ordinal != frozen.epic_spawn_ordinal
            || candidate.working_dir.as_path() != std::path::Path::new(&frozen.working_dir)
            || candidate.query != current.request.query
            || candidate.model != current.request.model.clone().or(frozen.model)
            || candidate.effort != current.request.effort.clone().or(frozen.effort)
            || durable_tags != expected_tags
            || candidate.workflow_id != frozen.workflow_id
            || candidate.topology_node_id != current.request.topology_node
            || candidate.topology_iteration != current.request.iteration.unwrap_or(0)
            || candidate.is_eval != frozen.is_eval
            || candidate.status != SessionStatus::Starting
            || (frozen.rotation_disabled_at.is_some()
                && candidate.rotation_disabled_at != frozen.rotation_disabled_at)
            || candidate_invocation.as_deref() != Some(invocation_id_string.as_str())
        {
            return Err(DaemonError::PolicyDenied(format!(
                "agent_successor_provider_effect_candidate_mismatch:{}",
                current.candidate_session_id
            )));
        }
        if !agent_successor_live_custody_matches_on(&tx, candidate.id)? {
            return Err(DaemonError::PolicyDenied(
                "agent_successor_custody_mismatch".into(),
            ));
        }

        let invocation_matches: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM model_invocations
             WHERE id=?1 AND session_id=?2 AND purpose='agent.reserve_successor'
               AND admission_status='admitted' AND status='running')",
            params![invocation_id_string, candidate.id.to_string()],
            |row| row.get(0),
        )?;
        let epic = get_session_on(&tx, current.epic_id)?.ok_or_else(|| {
            DaemonError::PolicyDenied(format!(
                "agent_successor_provider_effect_epic_missing:{}",
                current.epic_id
            ))
        })?;
        let lead_generation: i64 = tx.query_row(
            "SELECT generation FROM epic_lead_generations WHERE epic_id=?1",
            [current.epic_id.to_string()],
            |row| row.get(0),
        )?;
        if !invocation_matches
            || epic.session_kind != SessionKind::Epic
            || epic.lead_session_id != Some(current.expected_lead_session_id)
            || current.expected_lead_session_id != current.predecessor_session_id
            || u64::try_from(lead_generation).ok() != Some(current.expected_lead_generation)
        {
            return Err(DaemonError::PolicyDenied(format!(
                "agent_successor_provider_effect_authority_mismatch:{}",
                current.reservation_id
            )));
        }
        tx.commit()?;
        Ok(())
    }

    pub fn reserve_agent_successor(
        &self,
        caller_session_id: Uuid,
        request: &AgentReserveSuccessorRequestV1,
        ids: AgentSuccessorReservationIds,
    ) -> Result<ReserveAgentSuccessorOutcome> {
        request
            .validate()
            .map_err(|class| DaemonError::InvalidParam(class.into()))?;
        if !is_leaf_kind(request.kind)
            || !legal_children(Some(SessionKind::Epic)).contains(&request.kind)
        {
            return Err(DaemonError::InvalidParam(
                "agent_successor_kind_must_be_epic_leaf".into(),
            ));
        }
        if ids.reservation_id.is_nil()
            || ids.candidate_session_id.is_nil()
            || ids.transition_id.is_nil()
        {
            return Err(DaemonError::InvalidParam(
                "agent_successor_preallocated_ids_must_be_non_nil".into(),
            ));
        }
        let request_json = serde_json::to_string(request)?;
        let request_fingerprint = digest(&["agent.successor.request.v1", &request_json]);
        let caller_key_digest = digest(&[
            "agent.successor.idempotency.v1",
            &caller_session_id.to_string(),
            &request.idempotency_key,
        ]);
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        if let Some(existing) = tx
            .query_row(
                &format!("SELECT {RESERVATION_SELECT} FROM agent_successor_reservations WHERE predecessor_session_id=?1 AND caller_key_digest=?2"),
                params![caller_session_id.to_string(), caller_key_digest],
                map_reservation,
            )
            .optional()?
        {
            if existing.request_fingerprint != request_fingerprint || existing.request != *request {
                return Err(DaemonError::InvalidParam(format!(
                    "agent_successor_idempotency_conflict:{}",
                    existing.reservation_id
                )));
            }
            tx.commit()?;
            return Ok(ReserveAgentSuccessorOutcome::Replayed(existing));
        }

        // Idempotence above is keyed by (predecessor, caller_key_digest), so an
        // exact replay has already returned. A *different* key from the same
        // predecessor would otherwise reserve, launch and commit a second
        // candidate — a second receipted `continued_from` successor, which is
        // the branch `manager_lineage_tip` refuses. Observed once in the
        // operator database at Epic lead generations 2 and 7, three days apart,
        // after the predecessor legitimately reacquired the lead. The earliest
        // reservation is canonical, here and in the V111 convergence.
        reject_agent_successor_predecessor_continuation_on(&tx, caller_session_id)?;

        let mut caller = get_session_on(&tx, caller_session_id)?
            .ok_or(DaemonError::SessionNotFound(caller_session_id))?;
        {
            let mut statement =
                tx.prepare("SELECT tag FROM session_tags WHERE session_id=?1 ORDER BY tag")?;
            caller.tags = statement
                .query_map([caller_session_id.to_string()], |row| row.get(0))?
                .collect::<std::result::Result<Vec<String>, _>>()?;
            caller.tag = caller.tags.first().cloned().unwrap_or_default();
        }
        if !is_leaf_kind(caller.session_kind) {
            return Err(DaemonError::PolicyDenied(
                "agent_successor_predecessor_must_be_leaf".into(),
            ));
        }
        let epic = owning_epic(&tx, &caller)?;
        if epic.lead_session_id != Some(caller_session_id) {
            return Err(DaemonError::PolicyDenied(
                "agent_successor_caller_is_not_current_epic_lead".into(),
            ));
        }
        let generation: i64 = tx.query_row(
            "SELECT generation FROM epic_lead_generations WHERE epic_id=?1",
            [epic.id.to_string()],
            |row| row.get(0),
        )?;
        let generation = u64::try_from(generation).map_err(|_| {
            DaemonError::Store("agent successor Epic lead generation is invalid".into())
        })?;
        let inherited_launch_json = inherited_launch_json(&caller)?;
        let now = now_string();
        tx.execute(
            "INSERT INTO agent_successor_reservations
             (reservation_id,predecessor_session_id,epic_id,candidate_session_id,caller_key_digest,request_json,request_fingerprint,candidate_kind,inherited_launch_json,expected_lead_session_id,expected_lead_generation,state,state_version,reserved_at,updated_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?2,?10,'reserved',1,?11,?11)",
            params![
                ids.reservation_id.to_string(), caller_session_id.to_string(), epic.id.to_string(),
                ids.candidate_session_id.to_string(), caller_key_digest, request_json,
                request_fingerprint, session_kind_to_str(request.kind), inherited_launch_json,
                i64::try_from(generation).map_err(|_| DaemonError::Store("agent successor generation overflow".into()))?, now,
            ],
        )?;
        let record = get_reservation_on(&tx, ids.reservation_id)?
            .ok_or_else(|| DaemonError::Store("reserved agent successor disappeared".into()))?;
        insert_transition(
            &tx,
            &record,
            ids.transition_id,
            None,
            AgentSuccessorStateV1::Reserved,
            1,
            None,
            &now,
        )?;
        tx.commit()?;
        Ok(ReserveAgentSuccessorOutcome::Reserved(record))
    }

    pub fn find_agent_successors_by_predecessor(
        &self,
        predecessor_session_id: Uuid,
    ) -> Result<Vec<AgentSuccessorReservation>> {
        let mut statement = self.conn.prepare(&format!(
            "SELECT {RESERVATION_SELECT} FROM agent_successor_reservations WHERE predecessor_session_id=?1 ORDER BY reserved_at,reservation_id"
        ))?;
        Ok(statement
            .query_map([predecessor_session_id.to_string()], map_reservation)?
            .collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn list_reconcilable_agent_successors(
        &self,
        cursor: Option<AgentSuccessorCursor>,
        limit: usize,
    ) -> Result<AgentSuccessorPage> {
        if limit == 0 || limit > AGENT_SUCCESSOR_RECONCILE_PAGE_MAX {
            return Err(DaemonError::InvalidParam(format!(
                "agent_successor_reconcile_limit_must_be_1_to_{AGENT_SUCCESSOR_RECONCILE_PAGE_MAX}"
            )));
        }
        let cursor_at =
            cursor.map(|value| value.updated_at.to_rfc3339_opts(SecondsFormat::Nanos, true));
        let cursor_id = cursor.map(|value| value.reservation_id.to_string());
        let mut statement = self.conn.prepare(&format!(
            "SELECT {RESERVATION_SELECT} FROM agent_successor_reservations
             WHERE state IN ('reserved','launching','uncertain')
               AND (?1 IS NULL OR updated_at>?1 OR (updated_at=?1 AND reservation_id>?2))
             ORDER BY updated_at,reservation_id LIMIT ?3"
        ))?;
        let mut reservations = statement
            .query_map(
                params![
                    cursor_at,
                    cursor_id,
                    i64::try_from(limit).unwrap_or(i64::MAX)
                ],
                map_reservation,
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let next_cursor = (reservations.len() == limit)
            .then(|| {
                reservations.last().map(|record| AgentSuccessorCursor {
                    updated_at: record.updated_at,
                    reservation_id: record.reservation_id,
                })
            })
            .flatten();
        reservations.shrink_to_fit();
        Ok(AgentSuccessorPage {
            reservations,
            next_cursor,
        })
    }

    pub fn claim_agent_successor_launch(
        &self,
        reservation_id: Uuid,
        expected_version: u64,
        ids: AgentSuccessorLaunchIds,
    ) -> Result<ClaimAgentSuccessorOutcome> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let Some(mut record) = get_reservation_on(&tx, reservation_id)? else {
            return Err(DaemonError::InvalidParam(format!(
                "agent_successor_unknown:{reservation_id}"
            )));
        };
        if record.state != AgentSuccessorStateV1::Reserved
            || record.state_version != expected_version
        {
            tx.commit()?;
            return Ok(ClaimAgentSuccessorOutcome::Stale(record));
        }
        let status_raw: String = tx.query_row(
            "SELECT status FROM sessions WHERE id=?1",
            [record.predecessor_session_id.to_string()],
            |row| row.get(0),
        )?;
        let status = str_to_session_status(&status_raw)?;
        match status {
            SessionStatus::Starting | SessionStatus::Running | SessionStatus::WaitingApproval => {
                tx.commit()?;
                return Ok(ClaimAgentSuccessorOutcome::NotReady(record));
            }
            SessionStatus::Completed
            | SessionStatus::Failed
            | SessionStatus::Interrupted
            | SessionStatus::Archived
            | SessionStatus::Deleted => {}
            _ => {
                return Err(DaemonError::Store(format!(
                    "agent successor predecessor has unsupported status: {status:?}"
                )));
            }
        }
        let now = now_string();
        let next_version = expected_version
            .checked_add(1)
            .ok_or_else(|| DaemonError::Store("agent successor version overflow".into()))?;
        record.launch_attempt_id = Some(ids.launch_attempt_id);
        record.model_invocation_id = Some(ids.model_invocation_id);
        let changed = tx.execute(
            "UPDATE agent_successor_reservations SET state='launching',state_version=?1,launch_attempt_id=?2,model_invocation_id=?3,updated_at=?4
             WHERE reservation_id=?5 AND state='reserved' AND state_version=?6",
            params![i64::try_from(next_version).unwrap_or(i64::MAX), ids.launch_attempt_id.to_string(), ids.model_invocation_id.to_string(), now, reservation_id.to_string(), i64::try_from(expected_version).unwrap_or(i64::MAX)],
        )?;
        if changed != 1 {
            return Err(DaemonError::Store(
                "agent successor claim CAS lost inside immediate transaction".into(),
            ));
        }
        insert_transition(
            &tx,
            &record,
            ids.transition_id,
            Some(record.state),
            AgentSuccessorStateV1::Launching,
            next_version,
            None,
            &now,
        )?;
        let claimed = get_reservation_on(&tx, reservation_id)?
            .ok_or_else(|| DaemonError::Store("claimed agent successor disappeared".into()))?;
        tx.commit()?;
        Ok(ClaimAgentSuccessorOutcome::Claimed(claimed))
    }

    pub fn settle_agent_successor_uncertain(
        &self,
        reservation_id: Uuid,
        expected_version: u64,
        launch_attempt_id: Uuid,
        transition_id: Uuid,
        reason: &str,
        safe_error_class: &str,
    ) -> Result<AgentSuccessorReservation> {
        self.settle_agent_successor(
            reservation_id,
            expected_version,
            launch_attempt_id,
            transition_id,
            AgentSuccessorStateV1::Uncertain,
            reason,
            safe_error_class,
            false,
        )
    }

    pub fn settle_agent_successor_failed(
        &self,
        reservation_id: Uuid,
        expected_version: u64,
        launch_attempt_id: Uuid,
        transition_id: Uuid,
        reason: &str,
        safe_error_class: &str,
    ) -> Result<AgentSuccessorReservation> {
        self.settle_agent_successor(
            reservation_id,
            expected_version,
            launch_attempt_id,
            transition_id,
            AgentSuccessorStateV1::Failed,
            reason,
            safe_error_class,
            false,
        )
    }

    /// Terminally settle a successor that definitively failed before provider
    /// establishment. The candidate row and reservation transition together,
    /// so restart cannot expose a nonterminal candidate for a failed baton.
    pub fn settle_agent_successor_establishment_failed(
        &self,
        reservation_id: Uuid,
        expected_version: u64,
        launch_attempt_id: Uuid,
        transition_id: Uuid,
        reason: &str,
        safe_error_class: &str,
    ) -> Result<AgentSuccessorReservation> {
        self.settle_agent_successor(
            reservation_id,
            expected_version,
            launch_attempt_id,
            transition_id,
            AgentSuccessorStateV1::Failed,
            reason,
            safe_error_class,
            true,
        )
    }

    fn settle_agent_successor(
        &self,
        reservation_id: Uuid,
        expected_version: u64,
        launch_attempt_id: Uuid,
        transition_id: Uuid,
        next: AgentSuccessorStateV1,
        reason: &str,
        safe_error_class: &str,
        terminalize_candidate: bool,
    ) -> Result<AgentSuccessorReservation> {
        if reason.len() > 256 || safe_error_class.len() > 128 {
            return Err(DaemonError::InvalidParam(
                "agent successor settlement reason/error class exceeds bound".into(),
            ));
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let record = get_reservation_on(&tx, reservation_id)?.ok_or_else(|| {
            DaemonError::InvalidParam(format!("agent_successor_unknown:{reservation_id}"))
        })?;
        if record.state_version != expected_version
            || record.launch_attempt_id != Some(launch_attempt_id)
            || !record.state.may_transition_to(next)
        {
            return Err(DaemonError::InvalidParam(format!(
                "agent_successor_settlement_stale:{reservation_id}"
            )));
        }
        let next_version = expected_version
            .checked_add(1)
            .ok_or_else(|| DaemonError::Store("agent successor version overflow".into()))?;
        let now = now_string();
        if terminalize_candidate {
            tx.execute(
                "UPDATE sessions SET lead_session_id=NULL,updated_at=?1 WHERE lead_session_id=?2",
                params![now, record.candidate_session_id.to_string()],
            )?;
            let candidate_changed = tx.execute(
                "UPDATE sessions
                 SET status='Failed',stop_reason=?1,parent_id=?2,continued_from=?3,updated_at=?4
                 WHERE id=?5 AND status IN ('Starting','Running','WaitingApproval')",
                params![
                    reason,
                    record.epic_id.to_string(),
                    record.predecessor_session_id.to_string(),
                    now,
                    record.candidate_session_id.to_string()
                ],
            )?;
            let candidate_is_terminal = candidate_changed == 0
                && tx
                    .query_row(
                        "SELECT status IN ('Completed','Failed','Interrupted','Archived','Deleted') FROM sessions WHERE id=?1",
                        [record.candidate_session_id.to_string()],
                        |row| row.get::<_, bool>(0),
                    )
                    .optional()?
                    .unwrap_or(false);
            if candidate_changed != 1 && !candidate_is_terminal {
                return Err(DaemonError::Store(format!(
                    "agent_successor_candidate_terminal_settlement_failed:{}",
                    record.candidate_session_id
                )));
            }
        }
        let changed = tx.execute(
            "UPDATE agent_successor_reservations SET state=?1,state_version=?2,terminal_reason=?3,safe_error_class=?4,updated_at=?5
             WHERE reservation_id=?6 AND state=?7 AND state_version=?8 AND launch_attempt_id=?9",
            params![next.as_str(), i64::try_from(next_version).unwrap_or(i64::MAX), reason, safe_error_class, now, reservation_id.to_string(), record.state.as_str(), i64::try_from(expected_version).unwrap_or(i64::MAX), launch_attempt_id.to_string()],
        )?;
        if changed != 1 {
            return Err(DaemonError::Store(
                "agent successor settlement CAS lost inside immediate transaction".into(),
            ));
        }
        insert_transition(
            &tx,
            &record,
            transition_id,
            Some(record.state),
            next,
            next_version,
            Some(reason),
            &now,
        )?;
        let settled = get_reservation_on(&tx, reservation_id)?
            .ok_or_else(|| DaemonError::Store("settled agent successor disappeared".into()))?;
        tx.commit()?;
        Ok(settled)
    }

    pub fn commit_agent_successor_authority(
        &self,
        reservation_id: Uuid,
        expected_version: u64,
        launch_attempt_id: Uuid,
        transition_id: Uuid,
        establishment_evidence: &serde_json::Value,
    ) -> Result<AgentSuccessorReservation> {
        let evidence_json = serde_json::to_string(establishment_evidence)?;
        if !establishment_evidence.is_object()
            || establishment_evidence
                .as_object()
                .is_some_and(serde_json::Map::is_empty)
        {
            return Err(DaemonError::InvalidParam(
                "agent_successor_establishment_evidence_required".into(),
            ));
        }
        let evidence_digest = digest(&["agent.successor.establishment.v1", &evidence_json]);
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let record = get_reservation_on(&tx, reservation_id)?.ok_or_else(|| {
            DaemonError::InvalidParam(format!("agent_successor_unknown:{reservation_id}"))
        })?;
        if record.state_version != expected_version
            || !matches!(
                record.state,
                AgentSuccessorStateV1::Launching | AgentSuccessorStateV1::Uncertain
            )
            || record.launch_attempt_id != Some(launch_attempt_id)
        {
            return Err(DaemonError::InvalidParam(format!(
                "agent_successor_commit_stale:{reservation_id}"
            )));
        }
        let model_invocation_id = record.model_invocation_id.ok_or_else(|| {
            DaemonError::Store("agent successor launching row has no invocation".into())
        })?;
        let next_version = expected_version
            .checked_add(1)
            .ok_or_else(|| DaemonError::Store("agent successor version overflow".into()))?;
        let now = now_string();
        let candidate = get_session_on(&tx, record.candidate_session_id)?
            .ok_or_else(|| DaemonError::InvalidParam("agent_successor_candidate_missing".into()))?;
        if candidate.session_kind != record.candidate_kind
            || !is_leaf_kind(candidate.session_kind)
            || candidate.parent_id != Some(record.epic_id)
            || candidate.continued_from != Some(record.predecessor_session_id)
            || !matches!(
                candidate.status,
                SessionStatus::Starting | SessionStatus::Running | SessionStatus::WaitingApproval
            )
        {
            return Err(DaemonError::InvalidParam(
                "agent_successor_candidate_topology_mismatch".into(),
            ));
        }
        let invocation_matches: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM model_invocations WHERE id=?1 AND session_id=?2 AND purpose='agent.reserve_successor' AND admission_status='admitted')",
            params![model_invocation_id.to_string(), candidate.id.to_string()], |row| row.get(0),
        )?;
        let candidate_invocation: Option<String> = tx.query_row(
            "SELECT model_invocation_id FROM sessions WHERE id=?1",
            [candidate.id.to_string()],
            |row| row.get(0),
        )?;
        if !invocation_matches
            || candidate_invocation.as_deref() != Some(&model_invocation_id.to_string())
        {
            return Err(DaemonError::InvalidParam(
                "agent_successor_model_invocation_mismatch".into(),
            ));
        }
        if !agent_successor_live_custody_matches_on(&tx, candidate.id)? {
            return Err(DaemonError::InvalidParam(
                "agent_successor_custody_mismatch".into(),
            ));
        }
        commit_fault(AgentSuccessorCommitFault::AfterCandidateValidation)?;

        let changed = tx.execute(
            "UPDATE sessions SET lead_session_id=?1,updated_at=?2 WHERE id=?3 AND session_kind='Epic' AND lead_session_id=?4
             AND EXISTS(SELECT 1 FROM epic_lead_generations WHERE epic_id=?3 AND generation=?5)",
            params![record.candidate_session_id.to_string(), now, record.epic_id.to_string(), record.expected_lead_session_id.to_string(), i64::try_from(record.expected_lead_generation).unwrap_or(i64::MAX)],
        )?;
        if changed != 1 {
            drop(tx);
            let _ = self.settle_stale_authority(record.clone(), transition_id);
            return Err(DaemonError::PolicyDenied(format!(
                "agent_successor_authority_stale:{reservation_id}"
            )));
        }
        let next_generation: i64 = tx.query_row(
            "SELECT generation FROM epic_lead_generations WHERE epic_id=?1",
            [record.epic_id.to_string()],
            |row| row.get(0),
        )?;
        if u64::try_from(next_generation).ok() != record.expected_lead_generation.checked_add(1) {
            return Err(DaemonError::Store(
                "agent successor lead generation trigger did not advance exactly once".into(),
            ));
        }
        commit_fault(AgentSuccessorCommitFault::AfterLeadCas)?;
        let aggregate_changed = tx.execute(
            "UPDATE agent_successor_reservations SET state='committed',state_version=?1,establishment_evidence_json=?2,establishment_digest=?3,terminal_reason=NULL,safe_error_class=NULL,updated_at=?4
             WHERE reservation_id=?5 AND state=?6 AND state_version=?7 AND launch_attempt_id=?8 AND model_invocation_id=?9",
            params![i64::try_from(next_version).unwrap_or(i64::MAX), evidence_json, evidence_digest, now, reservation_id.to_string(), record.state.as_str(), i64::try_from(expected_version).unwrap_or(i64::MAX), launch_attempt_id.to_string(), model_invocation_id.to_string()],
        )?;
        if aggregate_changed != 1 {
            return Err(DaemonError::Store(
                "agent successor authority aggregate CAS lost".into(),
            ));
        }
        commit_fault(AgentSuccessorCommitFault::AfterAggregateCas)?;
        let mut transition_record = record.clone();
        transition_record.establishment_evidence_json = Some(evidence_json);
        transition_record.establishment_digest = Some(evidence_digest);
        insert_transition(
            &tx,
            &transition_record,
            transition_id,
            Some(record.state),
            AgentSuccessorStateV1::Committed,
            next_version,
            None,
            &now,
        )?;
        commit_fault(AgentSuccessorCommitFault::AfterAuditInsert)?;
        let committed = get_reservation_on(&tx, reservation_id)?
            .ok_or_else(|| DaemonError::Store("committed agent successor disappeared".into()))?;
        commit_fault(AgentSuccessorCommitFault::BeforeCommit)?;
        tx.commit()?;
        Ok(committed)
    }

    fn settle_stale_authority(
        &self,
        record: AgentSuccessorReservation,
        transition_id: Uuid,
    ) -> Result<()> {
        let Some(attempt) = record.launch_attempt_id else {
            return Ok(());
        };
        self.settle_agent_successor_failed(
            record.reservation_id,
            record.state_version,
            attempt,
            transition_id,
            "authority witness changed before baton transfer",
            "agent_successor_authority_stale",
        )
        .map(|_| ())
    }
}

#[cfg(test)]
#[path = "successor_reservations_tests.rs"]
mod tests;
