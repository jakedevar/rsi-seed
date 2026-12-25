//! #7552: a portfolio seat (the global manager is one) passes itself with
//! `AgentReserveSuccessor`, the voluntary counterpart of an Epic lead's
//! reservation. The seat has no Epic, so nothing is reserved against one: the
//! request is a `Due` cap record marked voluntary, and the daemon's ordinary
//! idle-boundary coordinator rotation carries it out exactly like a cap
//! crossing (one successor per record under its `rotation_id`, the
//! daemon-written handoff, and the grant, tier mail and obligations moved in
//! the successor's publication transaction). Standing directives live on the
//! node scope and need no move.

use crate::config::RuntimeConfig;
use crate::error::{DaemonError, Result};
use crate::store::Store;
use crate::store::context_settings::{CapRotation, CapState, CoordinatorRole, VoluntaryCapRequest};
use chrono::{DateTime, Utc};
use rsi_common::agent_coordination::{
    AGENT_SUCCESSOR_PORTFOLIO_FIELD_UNSUPPORTED, AGENT_SUCCESSOR_PORTFOLIO_KIND_MISMATCH,
    AGENT_SUCCESSOR_PORTFOLIO_ROTATION_DISABLED, AGENT_SUCCESSOR_PORTFOLIO_ROTATION_FAILED,
    AGENT_SUCCESSOR_PORTFOLIO_SEAT_MISMATCH, AgentPortfolioRotationStateV1,
    AgentPortfolioSeatRotationV1, AgentReserveSuccessorRequestV1, AgentSuccessorSeatV1,
};
use rsi_common::daemon_handoff::CoordinatorSeatV1;
use rsi_common::types::Session;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior};
use std::sync::atomic::Ordering;
use uuid::Uuid;

/// #2791: stale Epic lead pointers to topology or non-lead workers confer no seat.
pub fn coordinator_role(store: &Store, session_id: Uuid) -> Result<Option<CoordinatorRole>> {
    let epic: Option<String> = store
        .conn
        .query_row(
            "SELECT id FROM sessions WHERE session_kind='Epic' AND lead_session_id=?1
               AND status NOT IN ('Archived','Deleted')
               AND NOT EXISTS (SELECT 1 FROM topology_node_attempts WHERE session_id=?1)
             ORDER BY id LIMIT 1",
            [session_id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(epic) = epic
        && !store.is_non_lead_worker_session(session_id)?
    {
        let epic_id =
            Uuid::parse_str(&epic).map_err(|error| DaemonError::Store(error.to_string()))?;
        return Ok(Some(CoordinatorRole::Lead { epic_id }));
    }
    let Some(project_id) = store.get_session(session_id)?.and_then(|s| s.project_id) else {
        return Ok(None);
    };
    let manager = store
        .get_harness_manager_notice_config(project_id)?
        .and_then(|config| config.current_session_id);
    Ok((manager == Some(session_id)).then_some(CoordinatorRole::Manager))
}

pub fn capped_seat(store: &Store, session_id: Uuid) -> Result<Option<CoordinatorSeatV1>> {
    match coordinator_role(store, session_id)? {
        Some(CoordinatorRole::Lead { epic_id }) => {
            return Ok(Some(CoordinatorSeatV1::EpicLead { epic_id }));
        }
        Some(CoordinatorRole::Manager) => return Ok(Some(CoordinatorSeatV1::ProjectManager)),
        None => {}
    }
    if store.portfolio_seat_grant(session_id)?.is_some() {
        return Ok(Some(CoordinatorSeatV1::GlobalManager));
    }
    let nodes: Vec<(String, String)> = {
        let mut statement = store.conn.prepare(
            "SELECT id, seat_root_session_id FROM manager_nodes
             WHERE state='active' AND parent_node_id IS NOT NULL ORDER BY id",
        )?;
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?
    };
    for (node, root) in nodes {
        let (Ok(node_id), Ok(root)) = (Uuid::parse_str(&node), Uuid::parse_str(&root)) else {
            continue;
        };
        if store.manager_lineage_tip(root).ok() == Some(session_id) {
            return Ok(Some(CoordinatorSeatV1::AreaManager { node_id }));
        }
    }
    Ok(None)
}

fn digest(parts: &[&str]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part.as_bytes());
    }
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

/// The successor inherits the seat's launch from its node grant (the policy's
/// succession launch, else a copy), exactly as at the cap.
fn reject_launch_fields(request: &AgentReserveSuccessorRequestV1, session: &Session) -> Result<()> {
    for (field, present) in [
        ("model", request.model.is_some()),
        ("effort", request.effort.is_some()),
        ("topology_node", request.topology_node.is_some()),
        ("iteration", request.iteration.is_some()),
        ("tags", request.tags.is_some()),
    ] {
        if present {
            return Err(DaemonError::InvalidParam(format!(
                "{AGENT_SUCCESSOR_PORTFOLIO_FIELD_UNSUPPORTED}:{field}"
            )));
        }
    }
    if request.kind != session.session_kind {
        let kind = serde_json::to_value(session.session_kind)?;
        return Err(DaemonError::InvalidParam(format!(
            "{AGENT_SUCCESSOR_PORTFOLIO_KIND_MISMATCH}:{}",
            kind.as_str().unwrap_or("unknown")
        )));
    }
    Ok(())
}

fn next_step(state: AgentPortfolioRotationStateV1, blocked: Option<&str>) -> String {
    match (state, blocked) {
        (AgentPortfolioRotationStateV1::Queued, Some(reason)) => format!(
            "Queued, but held now by {reason}. Publish your handoff, then end your turn; the daemon rotates the seat at the first idle boundary after the hold clears."
        ),
        (AgentPortfolioRotationStateV1::Queued, None) => "Queued. Publish your handoff (your final message is carried to the successor), then end your turn now: the daemon rotates this seat at its next idle boundary and starts one successor holding your grant, tier mail and wakes.".into(),
        (AgentPortfolioRotationStateV1::Rotating, _) => {
            "The daemon is starting your successor; end your turn.".into()
        }
        (AgentPortfolioRotationStateV1::Rotated, _) => {
            "Your successor holds the seat; end your turn.".into()
        }
        (AgentPortfolioRotationStateV1::Cleared, _) => "This rotation request has settled without a rotation. A new idempotency key queues a new rotation if you still want one.".into(),
    }
}

/// Why an automatic cap rotation of `session` must not run now, read from
/// durable state: the operator's pause (soft or hard) and rotation-disable
/// are not part of the idle fence, and review or source ownership can
/// arrive after planning.
pub fn cap_rotation_blocked(store: &Store, session: &Session) -> Result<Option<&'static str>> {
    use crate::store::manager_actions::OperatorPause;
    let durable_disabled: Option<String> = store
        .conn
        .query_row(
            "SELECT rotation_disabled_at FROM sessions WHERE id=?1",
            [session.id.to_string()],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    if durable_disabled.is_some() || session.rotation_disabled_at.is_some() {
        return Ok(Some("rotation_disabled"));
    }
    if store.get_operator_pause(session.id)? != OperatorPause::None {
        return Ok(Some("operator_paused"));
    }
    // #3972: a voluntary `succeed_manager` that is reserved, executing,
    // established or awaiting cleanup for this seat owns the baton. The cap
    // rotation stands down (the request returns to due, never a failed
    // attempt) instead of racing it with a second successor that would take
    // the custody the queued one needs; once the succession settles blocked
    // or failed the cap rotation resumes, and once it commits the seat has
    // passed and the cap record clears.
    if store.session_has_unresolved_manager_succession(session.id)? {
        return Ok(Some("manager_succession_pending"));
    }
    store.automatic_rotation_protection(session.id)
}

/// A replay of the same key and request returns the record it wrote; a
/// changed request under that key conflicts. While any rotation of the
/// seat is already due or rotating, a new key returns it (deduplicated): a
/// seat never gets two successors. A failed rotation stays with the
/// operator.
///
/// # Errors
/// The `agent_successor_portfolio_*` refusals, an idempotency conflict, or
/// a persistence failure.
pub fn reserve_portfolio_seat_rotation(
    store: &Store,
    caller: Uuid,
    request: &AgentReserveSuccessorRequestV1,
    config: Option<&RuntimeConfig>,
    budget: impl Fn(&Session) -> (u64, Option<f64>),
    now: DateTime<Utc>,
) -> Result<Option<AgentPortfolioSeatRotationV1>> {
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
    let caller_key_digest = digest(&[
        "agent.successor.portfolio.idempotency.v1",
        &caller.to_string(),
        &request.idempotency_key,
    ]);
    let existing = store.get_context_cap_rotation(caller)?;
    let same_key = |record: &CapRotation| {
        record
            .voluntary
            .as_ref()
            .is_some_and(|v| v.caller_key_digest == caller_key_digest)
    };
    let cleared_replay = existing
        .as_ref()
        .is_some_and(|record| record.state == CapState::Cleared && same_key(record));
    if !cleared_replay {
        if store.portfolio_seat_grant(caller)?.is_none() {
            return Ok(None);
        }
        match capped_seat(store, caller)? {
            Some(CoordinatorSeatV1::EpicLead { .. }) => return Ok(None),
            Some(CoordinatorSeatV1::GlobalManager) => {}
            _ => {
                return Err(DaemonError::PolicyDenied(
                    AGENT_SUCCESSOR_PORTFOLIO_SEAT_MISMATCH.into(),
                ));
            }
        }
    }
    request
        .validate()
        .map_err(|class| DaemonError::InvalidParam(class.into()))?;
    let session = store
        .get_session(caller)?
        .ok_or(DaemonError::SessionNotFound(caller))?;
    if !cleared_replay {
        reject_launch_fields(request, &session)?;
        let enabled = config.is_none_or(|c| c.context_rotation_enabled.load(Ordering::Relaxed));
        if !enabled {
            return Err(DaemonError::PolicyDenied(
                AGENT_SUCCESSOR_PORTFOLIO_ROTATION_DISABLED.into(),
            ));
        }
    }
    let request_fingerprint = digest(&[
        "agent.successor.portfolio.request.v1",
        &serde_json::to_string(request)?,
    ]);
    let (record, deduplicated) = match existing {
        Some(record) if same_key(&record) => {
            if record.voluntary.as_ref().map(|v| &v.request_fingerprint)
                != Some(&request_fingerprint)
            {
                return Err(DaemonError::InvalidParam(format!(
                    "agent_successor_idempotency_conflict:{caller}"
                )));
            }
            (record, true)
        }
        // #8041: a Due record for another seat is cleared as seat_passed, so it is replaced.
        Some(record)
            if record.state == CapState::Rotating
                || (record.state == CapState::Due
                    && record.seat == CoordinatorSeatV1::GlobalManager) =>
        {
            (record, true)
        }
        Some(record) if record.state == CapState::Rotated => {
            let successor = record.successor.map(|id| id.to_string());
            return Err(DaemonError::PolicyDenied(format!(
                "agent_successor_predecessor_already_continued:{caller}:{}",
                successor.as_deref().unwrap_or("unknown")
            )));
        }
        Some(record) if record.state == CapState::Failed => {
            return Err(DaemonError::PolicyDenied(format!(
                "{AGENT_SUCCESSOR_PORTFOLIO_ROTATION_FAILED}:{}",
                record.reason.as_deref().unwrap_or("unknown")
            )));
        }
        _ => {
            let (window, fill_pct) = budget(&session);
            let model = session.model.as_deref();
            let cap =
                config.and_then(|c| c.coordinator_context_cap(session.provider, model, window));
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let measured = fill_pct.map_or(0, |pct| {
                ((pct.clamp(0.0, 100.0) / 100.0) * window as f64) as u64
            });
            let record = CapRotation {
                state: CapState::Due,
                seat: CoordinatorSeatV1::GlobalManager,
                measured_tokens: measured,
                cap_tokens: cap.unwrap_or(window).max(1),
                crossed_at: now,
                attempts: 0,
                requested_at: None,
                successor: None,
                reason: Some("voluntary".into()),
                rotation_id: None,
                fence: None,
                dispatched_by: None,
                voluntary: Some(VoluntaryCapRequest {
                    caller_key_digest,
                    request_fingerprint,
                    requested_at: now,
                }),
            };
            store.set_context_cap_rotation(caller, &record)?;
            (record, false)
        }
    };
    let state = match record.state {
        CapState::Rotating => AgentPortfolioRotationStateV1::Rotating,
        CapState::Rotated => AgentPortfolioRotationStateV1::Rotated,
        CapState::Cleared => AgentPortfolioRotationStateV1::Cleared,
        _ => AgentPortfolioRotationStateV1::Queued,
    };
    let blocked_reason = match state {
        AgentPortfolioRotationStateV1::Queued => cap_rotation_blocked(store, &session)?,
        _ => None,
    };
    let node_id = store
        .portfolio_node_for_seat(caller)?
        .map(|node| node.node_id);
    tx.commit()?;
    Ok(Some(AgentPortfolioSeatRotationV1 {
        seat: AgentSuccessorSeatV1::Portfolio,
        predecessor_session_id: caller,
        node_id,
        state,
        rotation_id: record.rotation_id,
        successor_session_id: record.successor,
        blocked_reason: blocked_reason.map(str::to_string),
        cleared_reason: if state == AgentPortfolioRotationStateV1::Cleared {
            record.reason
        } else {
            None
        },
        deduplicated,
        next_step: next_step(state, blocked_reason),
    }))
}

#[cfg(test)]
#[path = "portfolio_rotation_tests.rs"]
mod tests;
