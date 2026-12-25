//! Independent settlement of an exact legacy state, never invented lifecycle
//! evidence. The unique-key audit is the authority; any relevant state change
//! invalidates it. No audit is an exemption for live sessions or reservations.
use super::{hash_query, refused};
use rsid_core::error::{DaemonError, Result};
use rsid_store::store::Store;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use uuid::Uuid;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Settlement {
    version: u32,
    session_id: Uuid,
    state_digest: String,
}

pub(super) fn requires_legacy_action(store: &Store, session: Uuid) -> Result<bool> {
    let foreign: bool = store.conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sessions s JOIN model_invocations m ON m.id=s.model_invocation_id
           WHERE s.id=?1 AND (m.session_id IS NULL OR m.session_id<>s.id OR m.invocation_kind<>'session_lifecycle'))
         OR EXISTS(SELECT 1 FROM daemon_restart_intents i JOIN model_invocations m ON m.id=i.invocation_id
           WHERE i.session_id=?1 AND (m.session_id IS NULL OR m.session_id<>i.session_id OR m.invocation_kind<>'session_lifecycle'))",
        [session.to_string()], |r| r.get(0))?;
    if foreign {
        return Err(refused(
            "legacy invocation crosses session scope; reservations preserved",
        ));
    }
    Ok(store.conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sessions s WHERE s.id=?1 AND
          NOT EXISTS(SELECT 1 FROM model_invocations m WHERE m.id=s.model_invocation_id
            AND m.session_id=s.id AND m.invocation_kind='session_lifecycle' AND m.admission_status='admitted'))",
        [session.to_string()], |r| r.get(0))?)
}

// All preserved relevant records, including terminal history and the complete
// succession relationships selected by the ordinary v3 state digest as well.
pub(super) fn fingerprint(store: &Store, session: Uuid) -> Result<String> {
    let mut hash = Sha256::new();
    hash.update(b"rsi-legacy-recovery-settlement/v1\0");
    let database = match store.conn.path() {
        Some(path) if !path.is_empty() => std::path::Path::new(path).canonicalize()?,
        _ => std::path::PathBuf::from(":memory:"),
    };
    hash.update(serde_json::to_vec(&database)?);
    let mut bytes = 0;
    for sql in [
        "SELECT * FROM sessions WHERE id=?1 ORDER BY id",
        "SELECT * FROM model_invocations WHERE session_id=?1 ORDER BY id",
        "SELECT * FROM provider_turn_custody WHERE session_id=?1 ORDER BY invocation_id",
        "SELECT * FROM daemon_restart_intents WHERE session_id=?1 ORDER BY id",
        "SELECT * FROM agent_child_relaunch_intents WHERE tip_session_id=?1 ORDER BY request_id",
        "SELECT * FROM sandbox_custody_roots WHERE owner_session_id=?1 OR custody_id IN (SELECT sandbox_custody_id FROM sessions WHERE id=?1) ORDER BY custody_id",
        super::SUCCESSION_RECORDS,
    ] {
        hash_query(store, sql, &[&session.to_string()], &mut hash, &mut bytes)?;
    }
    // Canonical paths catch changes to symlink ancestors as well as row edits.
    hash.update(serde_json::to_vec(&super::exclusive_roots(
        store,
        &BTreeSet::from([session.to_string()]),
    )?)?);
    Ok(format!("sha256:{}", hex::encode(hash.finalize())))
}

fn quiescent(store: &Store, session: Uuid) -> Result<bool> {
    Ok(store.conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1
            AND status IN ('Completed','Archived','Interrupted','Failed','Deleted','WaitingApproval'))
         AND NOT EXISTS(SELECT 1 FROM sessions WHERE id=?1 AND status='WaitingApproval'
            AND NOT EXISTS(SELECT 1 FROM model_invocations m WHERE m.id=sessions.model_invocation_id
              AND m.session_id=sessions.id AND m.status IN ('completed','failed') AND m.completed_at IS NOT NULL))
         AND NOT EXISTS(SELECT 1 FROM model_invocations WHERE session_id=?1
            AND invocation_kind='session_lifecycle' AND admission_status='admitted'
            AND status IN ('running','cancellation_requested'))
         AND NOT EXISTS(SELECT 1 FROM provider_turn_custody WHERE session_id=?1 AND state IN ('live','adopted'))",
        [session.to_string()], |r| r.get(0))?)
}

pub(super) fn prepare_settlement(store: &Store, session: Uuid) -> Result<Settlement> {
    if !quiescent(store, session)? {
        return Err(refused(
            "selected legacy lifecycle or custody remains active",
        ));
    }
    // Only preserved recovery journals may remain. Additional invocations or
    // custody must actually settle; they can never be masked by an audit.
    if crate::process_recovery::holding_rows_for(store, Some(session))?
        .iter()
        .any(|row| {
            !matches!(
                row["kind"].as_str(),
                Some("restart_intent" | "relaunch_intent")
            )
        })
    {
        return Err(refused("unsettled selected legacy obligation"));
    }
    Ok(Settlement {
        version: 1,
        session_id: session,
        state_digest: fingerprint(store, session)?,
    })
}

/// Called inside the caller's consistent SQLite read/write transaction. Output
/// is used only for session/recovery-journal exemptions, never custody or open
/// invocation exemptions. Corrupt/unsupported evidence grants no exemption.
pub(crate) fn settled_sessions(store: &Store, session: Option<Uuid>) -> Result<BTreeSet<String>> {
    let sessions = match session {
        Some(session) => BTreeSet::from([session]),
        None => {
            let rows = crate::process_recovery::unattested_holding_rows(store)?;
            if rows.len() > 256 {
                return Err(refused("legacy current obligation bound exceeded"));
            }
            rows.iter()
                .map(|row| {
                    row["session_id"]
                        .as_str()
                        .and_then(|id| Uuid::parse_str(id).ok())
                        .ok_or_else(|| refused("legacy obligation has no valid session"))
                })
                .collect::<Result<BTreeSet<_>>>()?
        }
    };
    let mut result = BTreeSet::new();
    for session in sessions {
        if session_is_settled(store, session)? {
            result.insert(session.to_string());
        }
    }
    Ok(result)
}

const AUDIT_LIMIT: usize = 256;

// These expressions match the covering index installed by the forward schema
// migration. INDEXED BY fails closed if the index is unavailable: silently
// falling back would reintroduce an unbounded historical scan. CASE protects
// malformed JSON in both the index build and subsequent audit writes.
macro_rules! matching_audits {
    () => {
        "FROM daemon_settings INDEXED BY recovery_legacy_session_evidence
         WHERE key GLOB 'recovery_absence_attestation:*'
         AND CASE WHEN json_valid(value) THEN json_extract(value,'$.version')=4
         AND json_extract(value,'$.settlement')='operator_attested_absence'
         AND json_extract(value,'$.actor')='offline_operator'
         AND json_extract(value,'$.attestation_scope')='baseline_and_all_process_churn_through_commit'
         AND json_array_length(value,'$.sessions')=1
         AND json_extract(value,'$.sessions[0]')=json_extract(value,'$.legacy_settlement.session_id')
         ELSE 0 END
         AND json_extract(value,'$.legacy_settlement.session_id')=?1"
    };
}

// The index materializes this bounded projection, so reading even a matching
// audit never loads/parses its potentially 16 MiB process inventory at startup.
macro_rules! settlement_projection {
    () => {
        "CASE WHEN length(CAST(json_extract(value,'$.legacy_settlement') AS BLOB))<=4096
         THEN json_extract(value,'$.legacy_settlement') END"
    };
}

const CAPACITY_QUERY: &str = concat!(
    "SELECT count(*) FROM (SELECT 1 ",
    matching_audits!(),
    " LIMIT ?2)"
);
const EVIDENCE_QUERY: &str = concat!(
    "SELECT ",
    settlement_projection!(),
    " ",
    matching_audits!(),
    " ORDER BY key LIMIT ?2"
);

/// The confirmation caller holds the SQLite write transaction, so no other
/// confirmation can consume this slot between the check and audit INSERT.
pub(super) fn ensure_audit_capacity(store: &Store, session: Uuid) -> Result<()> {
    let count: usize = store.conn.query_row(
        CAPACITY_QUERY,
        rusqlite::params![session.to_string(), AUDIT_LIMIT],
        |row| row.get(0),
    )?;
    if count >= AUDIT_LIMIT {
        return Err(DaemonError::StructuredRpc {
            rpc_code: -32602,
            message: "recovery_attestation_audit_limit: confirmation refused; preserve audit history and use ordinary lifecycle recovery or upgrade recovery support".into(),
            data: serde_json::json!({
                "code":"recovery_attestation_audit_limit",
                "session_id":session,
                "limit":AUDIT_LIMIT,
                "retryable":false,
                "next_action":"preserve audit history; use ordinary lifecycle recovery or upgrade recovery support before confirming again"
            }),
        });
    }
    Ok(())
}

// Select only this session's evidence. The sentinel bounds each current
// obligation independently; stale sessions never consume another's allowance.
fn session_is_settled(store: &Store, session: Uuid) -> Result<bool> {
    let mut query = store.conn.prepare(EVIDENCE_QUERY)?;
    let records = query.query_map(
        rusqlite::params![session.to_string(), AUDIT_LIMIT + 1],
        |row| row.get::<_, Option<String>>(0),
    )?;
    let mut settlements = Vec::new();
    for (index, record) in records.enumerate() {
        if index >= AUDIT_LIMIT {
            tracing::warn!(%session, code="legacy_audit_record_bound", "legacy evidence exceeds lookup bound; recovery hold retained");
            return Ok(false);
        }
        let Some(record) = record? else {
            tracing::warn!(%session, code="legacy_audit_byte_bound", "legacy evidence exceeds byte bound; recovery hold retained");
            return Ok(false);
        };
        let Ok(settlement) = serde_json::from_str::<Settlement>(&record) else {
            continue;
        };
        if settlement.version == 1 && settlement.session_id == session {
            settlements.push(settlement);
        }
    }
    if settlements.is_empty() || !quiescent(store, session)? {
        return Ok(false);
    }
    // The current fingerprint is independent of audit history. Calculate it
    // once, after checking the whole per-session bound, never once per audit.
    let current = fingerprint(store, session)?;
    Ok(settlements
        .iter()
        .any(|record| record.state_digest == current))
}

#[cfg(test)]
mod reopen_tests;

#[cfg(test)]
mod bounded_lookup_tests;
