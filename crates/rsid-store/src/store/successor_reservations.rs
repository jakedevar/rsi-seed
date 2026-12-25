//! Durable master-successor reservations and the atomic Epic baton transfer.

use super::row_mappers::{SESSION_COLUMNS, map_session_row, session_provider_to_str};
pub use super::sessions::insert_session_on;
use super::sessions::{OwningEpicTopologyError, resolve_owning_epic_topology_tx};
use super::{Store, parse_timestamp};
use crate::error::{DaemonError, Result};
use chrono::{DateTime, Utc};
use rsi_common::agent_coordination::{
    AgentReserveSuccessorRequestV1, AgentReserveSuccessorResultV1, AgentSuccessorStateV1,
};
use rsi_common::types::{Session, SessionKind};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const AGENT_SUCCESSOR_RECONCILE_PAGE_MAX: usize = 256;

mod unpublished;
pub use unpublished::{
    UNPUBLISHED_SUCCESSOR_ADMISSION_DENIED, UNPUBLISHED_SUCCESSOR_CLEANUP,
    UnpublishedSuccessorCleanupClaim,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentSuccessorReservationIds {
    pub reservation_id: Uuid,
    pub candidate_session_id: Uuid,
    pub transition_id: Uuid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentSuccessorLaunchIds {
    pub launch_attempt_id: Uuid,
    pub model_invocation_id: Uuid,
    pub transition_id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSuccessorReservation {
    pub reservation_id: Uuid,
    pub predecessor_session_id: Uuid,
    pub epic_id: Uuid,
    pub candidate_session_id: Uuid,
    pub caller_key_digest: String,
    pub request: AgentReserveSuccessorRequestV1,
    pub request_fingerprint: String,
    pub candidate_kind: SessionKind,
    pub inherited_launch_json: String,
    pub expected_lead_session_id: Uuid,
    pub expected_lead_generation: u64,
    pub state: AgentSuccessorStateV1,
    pub state_version: u64,
    pub launch_attempt_id: Option<Uuid>,
    pub model_invocation_id: Option<Uuid>,
    pub establishment_evidence_json: Option<String>,
    pub establishment_digest: Option<String>,
    pub published_at: Option<DateTime<Utc>>,
    pub terminal_reason: Option<String>,
    pub safe_error_class: Option<String>,
    pub reserved_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl AgentSuccessorReservation {
    #[must_use]
    pub fn receipt(&self, deduplicated: bool) -> AgentReserveSuccessorResultV1 {
        AgentReserveSuccessorResultV1 {
            reservation_id: self.reservation_id,
            predecessor_session_id: self.predecessor_session_id,
            epic_id: self.epic_id,
            candidate_session_id: self.candidate_session_id,
            kind: self.candidate_kind,
            state: self.state,
            state_version: self.state_version,
            deduplicated,
            safe_error_class: self.safe_error_class.clone(),
        }
    }

    pub fn inherited_launch(&self) -> Result<InheritedLaunchWitness> {
        serde_json::from_str(&self.inherited_launch_json).map_err(|error| {
            DaemonError::Store(format!(
                "agent successor frozen launch witness is invalid: {error}"
            ))
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReserveAgentSuccessorOutcome {
    Reserved(AgentSuccessorReservation),
    Replayed(AgentSuccessorReservation),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimAgentSuccessorOutcome {
    Claimed(AgentSuccessorReservation),
    NotReady(AgentSuccessorReservation),
    Stale(AgentSuccessorReservation),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentSuccessorCursor {
    pub updated_at: DateTime<Utc>,
    pub reservation_id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSuccessorPage {
    pub reservations: Vec<AgentSuccessorReservation>,
    pub next_cursor: Option<AgentSuccessorCursor>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentSuccessorCommitFault {
    AfterAuditInsert,
    AfterCandidateValidation,
    AfterLeadCas,
    AfterAggregateCas,
    BeforeCommit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InheritedLaunchWitness {
    provider: String,
    pub working_dir: String,
    pub project_id: Option<Uuid>,
    pub sandbox_kind: Option<String>,
    pub(crate) sandbox_root: Option<String>,
    pub(crate) sandbox_branch: Option<String>,
    pub(crate) sandbox_cleanup_state: Option<String>,
    pub workflow_id: Option<Uuid>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub agent_role: Option<String>,
    #[serde(default)]
    pub epic_spawn_ordinal: Option<u32>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub is_eval: bool,
    #[serde(default)]
    pub rotation_disabled_at: Option<DateTime<Utc>>,
}

impl InheritedLaunchWitness {
    pub fn provider(&self) -> Result<rsi_common::types::SessionProvider> {
        match self.provider.as_str() {
            "Claude" => Ok(rsi_common::types::SessionProvider::Claude),
            "Codex" => Ok(rsi_common::types::SessionProvider::Codex),
            "Pioneer" => Ok(rsi_common::types::SessionProvider::Pioneer),
            "OpenRouter" => Ok(rsi_common::types::SessionProvider::OpenRouter),
            "Bedrock" => Ok(rsi_common::types::SessionProvider::Bedrock),
            "Local" => Ok(rsi_common::types::SessionProvider::Local),
            "Antigravity" => Ok(rsi_common::types::SessionProvider::Antigravity),
            "CodexAppServer" => Ok(rsi_common::types::SessionProvider::CodexAppServer),
            "Harness" => Ok(rsi_common::types::SessionProvider::Harness),
            _ => Err(DaemonError::Store(
                "agent successor frozen provider is invalid".into(),
            )),
        }
    }
}

pub const RESERVATION_SELECT: &str = "reservation_id,predecessor_session_id,epic_id,candidate_session_id,caller_key_digest,request_json,request_fingerprint,candidate_kind,inherited_launch_json,expected_lead_session_id,expected_lead_generation,state,state_version,launch_attempt_id,model_invocation_id,establishment_evidence_json,establishment_digest,published_at,terminal_reason,safe_error_class,reserved_at,updated_at";

fn parse_uuid(raw: String, field: &str) -> rusqlite::Result<Uuid> {
    Uuid::parse_str(&raw).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid {field}: {error}"),
            )),
        )
    })
}

fn parse_optional_uuid(raw: Option<String>, field: &str) -> rusqlite::Result<Option<Uuid>> {
    raw.map(|value| parse_uuid(value, field)).transpose()
}

pub fn map_reservation(row: &rusqlite::Row<'_>) -> rusqlite::Result<AgentSuccessorReservation> {
    let request_json: String = row.get(5)?;
    let request = serde_json::from_str(&request_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, Box::new(error))
    })?;
    let candidate_kind_raw: String = row.get(7)?;
    let candidate_kind =
        super::row_mappers::str_to_session_kind(&candidate_kind_raw).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                7,
                rusqlite::types::Type::Text,
                Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    error.to_string(),
                )),
            )
        })?;
    let state_raw: String = row.get(11)?;
    let state = AgentSuccessorStateV1::from_str_exact(&state_raw).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            11,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid successor state: {state_raw}"),
            )),
        )
    })?;
    let timestamp = |column: usize, raw: String| {
        parse_timestamp(&raw).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                column,
                rusqlite::types::Type::Text,
                Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, error)),
            )
        })
    };
    let published_raw: Option<String> = row.get(17)?;
    Ok(AgentSuccessorReservation {
        reservation_id: parse_uuid(row.get(0)?, "reservation_id")?,
        predecessor_session_id: parse_uuid(row.get(1)?, "predecessor_session_id")?,
        epic_id: parse_uuid(row.get(2)?, "epic_id")?,
        candidate_session_id: parse_uuid(row.get(3)?, "candidate_session_id")?,
        caller_key_digest: row.get(4)?,
        request,
        request_fingerprint: row.get(6)?,
        candidate_kind,
        inherited_launch_json: row.get(8)?,
        expected_lead_session_id: parse_uuid(row.get(9)?, "expected_lead_session_id")?,
        expected_lead_generation: u64::try_from(row.get::<_, i64>(10)?).map_err(|_| {
            rusqlite::Error::IntegralValueOutOfRange(10, row.get::<_, i64>(10).unwrap_or(-1))
        })?,
        state,
        state_version: u64::try_from(row.get::<_, i64>(12)?).map_err(|_| {
            rusqlite::Error::IntegralValueOutOfRange(12, row.get::<_, i64>(12).unwrap_or(-1))
        })?,
        launch_attempt_id: parse_optional_uuid(row.get(13)?, "launch_attempt_id")?,
        model_invocation_id: parse_optional_uuid(row.get(14)?, "model_invocation_id")?,
        establishment_evidence_json: row.get(15)?,
        establishment_digest: row.get(16)?,
        published_at: published_raw.map(|raw| timestamp(17, raw)).transpose()?,
        terminal_reason: row.get(18)?,
        safe_error_class: row.get(19)?,
        reserved_at: timestamp(20, row.get(20)?)?,
        updated_at: timestamp(21, row.get(21)?)?,
    })
}

pub fn get_session_on(tx: &Transaction<'_>, session_id: Uuid) -> Result<Option<Session>> {
    let row = tx
        .query_row(
            &format!("SELECT {SESSION_COLUMNS} FROM sessions WHERE id=?1"),
            [session_id.to_string()],
            map_session_row,
        )
        .optional()?;
    row.map(super::row_mappers::SessionRow::into_session)
        .transpose()
}

pub fn owning_epic(tx: &Transaction<'_>, caller: &Session) -> Result<Session> {
    resolve_owning_epic_topology_tx(tx, caller).map_err(|error| {
        let message = match error {
            OwningEpicTopologyError::MissingOwningEpic => "agent_successor_missing_owning_epic",
            OwningEpicTopologyError::Cycle => "agent_successor_hierarchy_cycle",
            OwningEpicTopologyError::MissingAncestor => {
                "agent_successor_missing_hierarchy_ancestor"
            }
            OwningEpicTopologyError::IllegalEdge => "agent_successor_illegal_hierarchy_edge",
            OwningEpicTopologyError::MultipleOwningEpics => "agent_successor_multiple_owning_epics",
            OwningEpicTopologyError::DepthExceeded => "agent_successor_hierarchy_depth_exceeded",
        };
        DaemonError::PolicyDenied(message.into())
    })
}

pub fn inherited_launch_json(caller: &Session) -> Result<String> {
    let working_dir = caller.working_dir.to_str().ok_or_else(|| {
        DaemonError::Store("agent successor working directory is not UTF-8".into())
    })?;
    serde_json::to_string(&InheritedLaunchWitness {
        provider: session_provider_to_str(caller.provider).to_string(),
        working_dir: working_dir.to_string(),
        project_id: caller.project_id,
        sandbox_kind: caller.sandbox_kind.map(|kind| format!("{kind:?}")),
        sandbox_root: caller
            .sandbox_root
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        sandbox_branch: caller.sandbox_branch.clone(),
        sandbox_cleanup_state: caller
            .sandbox_cleanup_state
            .map(|state| format!("{state:?}")),
        workflow_id: caller.workflow_id,
        model: caller.model.clone(),
        effort: caller.effort.clone(),
        agent_role: caller.agent_role.clone(),
        epic_spawn_ordinal: caller.epic_spawn_ordinal,
        tags: caller.tags.clone(),
        is_eval: caller.is_eval,
        rotation_disabled_at: caller.rotation_disabled_at,
    })
    .map_err(Into::into)
}

/// One predecessor, one continuation.
///
/// The successor-reservation kernel is authoritative for Epic lead lineage: a
/// predecessor with a live or committed reservation already owns, or is about
/// to own, its single `continued_from` successor. Every other turnover
/// mechanism — and every later reservation under a different idempotency key —
/// must refuse rather than give that predecessor a second successor. Two
/// receipted successors are exactly what makes `manager_lineage_tip` return
/// `manager_lineage_ambiguous`, which is load-bearing across harness-manager
/// v1.
///
/// `failed` is deliberately excluded. A settled reservation transferred no
/// authority, yet its candidate row keeps `continued_from` forever (the
/// terminal settlement re-writes it, `settle_agent_successor` below), so
/// treating it as a published continuation would permanently disable context
/// rotation for any session whose baton handoff once failed.
///
/// The refusal names the earliest reservation, matching the V111 convergence
/// rule that the lowest `expected_lead_generation` is canonical.
pub fn reject_agent_successor_predecessor_continuation_on(
    connection: &Connection,
    predecessor_session_id: Uuid,
) -> Result<()> {
    let reservation_id = connection
        .query_row(
            "SELECT reservation_id FROM agent_successor_reservations
             WHERE predecessor_session_id=?1
               AND state IN ('reserved','launching','uncertain','committed')
             ORDER BY reserved_at,reservation_id LIMIT 1",
            [predecessor_session_id.to_string()],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    if let Some(reservation_id) = reservation_id {
        return Err(DaemonError::PolicyDenied(format!(
            "agent_successor_predecessor_already_continued:{predecessor_session_id}:{reservation_id}"
        )));
    }
    Ok(())
}

pub(super) fn reject_nonterminal_agent_successor_epic_lead_mutation_on(
    connection: &Connection,
    epic_id: Uuid,
) -> Result<()> {
    let reservation_id = connection
        .query_row(
            "SELECT reservation_id FROM agent_successor_reservations
             WHERE epic_id=?1 AND state IN ('reserved','launching','uncertain')
             LIMIT 1",
            [epic_id.to_string()],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    if let Some(reservation_id) = reservation_id {
        return Err(DaemonError::PolicyDenied(format!(
            "agent_successor_epic_lead_locked:{epic_id}:{reservation_id}"
        )));
    }
    Ok(())
}

pub(super) fn reject_nonterminal_agent_successor_lead_clear_on(
    connection: &Connection,
    lead_session_id: Uuid,
) -> Result<()> {
    let reservation_id = connection
        .query_row(
            "SELECT r.reservation_id
             FROM agent_successor_reservations r
             JOIN sessions epic ON epic.id=r.epic_id
             WHERE epic.lead_session_id=?1
               AND r.state IN ('reserved','launching','uncertain')
             LIMIT 1",
            [lead_session_id.to_string()],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    if let Some(reservation_id) = reservation_id {
        return Err(DaemonError::PolicyDenied(format!(
            "agent_successor_epic_lead_locked:{lead_session_id}:{reservation_id}"
        )));
    }
    Ok(())
}

impl Store {
    pub fn reject_nonterminal_agent_successor_candidate_topology_mutation(
        &self,
        candidate_session_id: Uuid,
    ) -> Result<()> {
        let reservation_id = self
            .conn
            .query_row(
                "SELECT reservation_id FROM agent_successor_reservations
                 WHERE (candidate_session_id=?1 OR expected_lead_session_id=?1)
                   AND state IN ('reserved','launching','uncertain')
                 LIMIT 1",
                [candidate_session_id.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if let Some(reservation_id) = reservation_id {
            return Err(DaemonError::PolicyDenied(format!(
                "agent_successor_candidate_topology_locked:{candidate_session_id}:{reservation_id}"
            )));
        }
        Ok(())
    }

    pub fn reject_nonterminal_agent_successor_epic_lead_mutation(
        &self,
        epic_id: Uuid,
    ) -> Result<()> {
        reject_nonterminal_agent_successor_epic_lead_mutation_on(&self.conn, epic_id)
    }

    pub fn reject_nonterminal_agent_successor_lead_clear(
        &self,
        lead_session_id: Uuid,
    ) -> Result<()> {
        reject_nonterminal_agent_successor_lead_clear_on(&self.conn, lead_session_id)
    }

    pub fn get_agent_successor(
        &self,
        reservation_id: Uuid,
    ) -> Result<Option<AgentSuccessorReservation>> {
        Ok(self.conn.query_row(
            &format!("SELECT {RESERVATION_SELECT} FROM agent_successor_reservations WHERE reservation_id=?1"),
            [reservation_id.to_string()], map_reservation,
        ).optional()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::types::SessionProvider;

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn inherited_launch_witness_round_trips_the_caller_provider_and_tags() {
        let mut caller = crate::store::tests::make_test_session();
        caller.provider = SessionProvider::Codex;
        caller.tags = vec!["successor".into()];
        let json = inherited_launch_json(&caller).unwrap();
        let witness: InheritedLaunchWitness = serde_json::from_str(&json).unwrap();
        assert_eq!(witness.provider().unwrap(), SessionProvider::Codex);
        assert_eq!(witness.tags, vec!["successor".to_string()]);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn successor_guards_admit_a_store_with_no_reservations() {
        let store = Store::open_in_memory().unwrap();
        let id = Uuid::new_v4();
        store
            .reject_nonterminal_agent_successor_candidate_topology_mutation(id)
            .unwrap();
        store
            .reject_nonterminal_agent_successor_epic_lead_mutation(id)
            .unwrap();
        store
            .reject_nonterminal_agent_successor_lead_clear(id)
            .unwrap();
        reject_agent_successor_predecessor_continuation_on(&store.conn, id).unwrap();
        assert!(store.get_agent_successor(id).unwrap().is_none());
    }
}
