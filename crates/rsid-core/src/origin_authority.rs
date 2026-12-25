use crate::error::DaemonError;
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, Transaction, functions::FunctionFlags, params};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use uuid::Uuid;

pub mod c5_marker;
use c5_marker::{C5AutofilePending, c5_autofile_pending_key};

const MALFORMED_LINEAGE_NAMESPACE: Uuid = Uuid::from_u128(0x50c3df80_188c_52a1_93de_5f63e2034516);

/// Tables whose complete SQLite catalog entries are part of the accepted V84
/// source. `scheduled_jobs` pins the older job facts the backfill reads, while
/// `tbl_name` selection also captures every owned index, trigger, and SQLite
/// auto-index. `sessions` is handled as a dependency projection below because
/// equivalent legacy migration paths preserve different CREATE statement text.
const V84_CATALOG_TABLES: &[&str] = &[
    "scheduled_jobs",
    "sandbox_custody_roots",
    "sandbox_custody_events",
    "session_execution_projections",
    "closure_programs",
    "closure_source_launch_reservations",
    "closure_sources",
    "closure_source_sessions",
    "conversation_event_provenance",
    "closure_output_validations",
    "closure_evidence",
    "closure_integration_queue",
    "closure_target_leases",
    "closure_integration_attempts",
    "integration_receipts",
    "closure_receipt_consumptions",
    "closure_final_gate_attempt_receipts",
    "closure_gate_failure_settlements",
    "closure_cleanup_proofs",
    "closure_cleanup_actions",
    "closure_operator_requests",
    "closure_events",
];

const V84_SESSION_CATALOG_OBJECTS: &[&str] = &[
    "idx_sessions_sandbox_custody_id_id",
    "idx_sessions_sandbox_root_id",
    "idx_sessions_startup_unlinked_root",
    "idx_sessions_startup_unlinked_rootless",
    "sessions_execution_projection_after_insert",
];

const V84_SESSION_DEPENDENCY_COLUMNS: &[&str] = &[
    "created_at",
    "continued_from",
    "id",
    "sandbox_branch",
    "sandbox_cleanup_state",
    "sandbox_custody_id",
    "sandbox_kind",
    "sandbox_root",
    "scheduled_job_id",
    "session_kind",
];

pub fn register_sql_functions(conn: &Connection) -> rusqlite::Result<()> {
    conn.create_scalar_function(
        "rsi_execution_origin_request_key_is_canonical",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let raw = ctx.get_raw(0);
            Ok(match raw {
                rusqlite::types::ValueRef::Null => None,
                rusqlite::types::ValueRef::Text(bytes) => Some(i32::from(
                    std::str::from_utf8(bytes).is_ok_and(is_canonical_execution_origin_request_key),
                )),
                _ => Some(0),
            })
        },
    )?;
    conn.create_scalar_function(
        "rsi_execution_origin_request_key_family",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let raw = ctx.get_raw(0);
            Ok(match raw {
                rusqlite::types::ValueRef::Null => None,
                rusqlite::types::ValueRef::Text(bytes) => std::str::from_utf8(bytes)
                    .ok()
                    .and_then(execution_origin_request_key_family),
                _ => None,
            })
        },
    )?;
    conn.create_scalar_function(
        "rsi_execution_origin_request_key_matches_claim",
        10,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let request_key: String = ctx.get(0)?;
            let claimant_kind: String = ctx.get(1)?;
            let source_session_id: String = ctx.get(2)?;
            let scheduled_job_id: Option<String> = ctx.get(3)?;
            let scheduled_fire_at: Option<String> = ctx.get(4)?;
            let rotation_id: Option<String> = ctx.get(5)?;
            let source_model_invocation_id: Option<String> = ctx.get(6)?;
            let rotation_action_digest: Option<String> = ctx.get(7)?;
            let retry_attempt: Option<i64> = ctx.get(8)?;
            let c5_marker_digest: Option<String> = ctx.get(9)?;
            Ok(i32::from(execution_origin_request_key_matches_claim(
                &request_key,
                &claimant_kind,
                &source_session_id,
                scheduled_job_id.as_deref(),
                scheduled_fire_at.as_deref(),
                rotation_id.as_deref(),
                source_model_invocation_id.as_deref(),
                rotation_action_digest.as_deref(),
                retry_attempt,
                c5_marker_digest.as_deref(),
            )))
        },
    )?;
    conn.create_scalar_function(
        "rsi_execution_origin_request_key_matches_receipt",
        4,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let request_key: String = ctx.get(0)?;
            let source_session_id: Option<String> = ctx.get(1)?;
            let scheduled_job_id: Option<String> = ctx.get(2)?;
            let scheduled_fire_at: Option<String> = ctx.get(3)?;
            Ok(i32::from(execution_origin_request_key_matches_receipt(
                &request_key,
                source_session_id.as_deref(),
                scheduled_job_id.as_deref(),
                scheduled_fire_at.as_deref(),
            )))
        },
    )?;
    conn.create_scalar_function(
        "rsi_execution_origin_controller_is_canonical",
        15,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let values = (
                ctx.get::<String>(0),
                ctx.get::<String>(1),
                ctx.get::<String>(2),
                ctx.get::<Option<String>>(3),
                ctx.get::<Option<String>>(4),
                ctx.get::<Option<i64>>(5),
                ctx.get::<Option<String>>(6),
                ctx.get::<Option<String>>(7),
                ctx.get::<Option<String>>(8),
                ctx.get::<Option<String>>(9),
                ctx.get::<Option<String>>(10),
                ctx.get::<Option<String>>(11),
                ctx.get::<Option<String>>(12),
                ctx.get::<Option<String>>(13),
                ctx.get::<Option<String>>(14),
            );
            let (
                Ok(claimant_kind),
                Ok(source_session_id),
                Ok(claimant_session_id),
                Ok(source_model_invocation_id),
                Ok(rotation_action_digest),
                Ok(retry_attempt),
                Ok(c5_marker_digest),
                Ok(controller_project_id),
                Ok(controller_idea_id),
                Ok(controller_transfer_key),
                Ok(controller_reservation_id),
                Ok(controller_candidate_session_id),
                Ok(controller_base_row_id),
                Ok(controller_base_event_id),
                Ok(controller_expires_at),
            ) = values
            else {
                return Ok(0);
            };
            Ok(i32::from(execution_origin_controller_is_canonical(
                &claimant_kind,
                &source_session_id,
                &claimant_session_id,
                source_model_invocation_id.as_deref(),
                rotation_action_digest.as_deref(),
                retry_attempt,
                c5_marker_digest.as_deref(),
                controller_project_id.as_deref(),
                controller_idea_id.as_deref(),
                controller_transfer_key.as_deref(),
                controller_reservation_id.as_deref(),
                controller_candidate_session_id.as_deref(),
                controller_base_row_id.as_deref(),
                controller_base_event_id.as_deref(),
                controller_expires_at.as_deref(),
            )))
        },
    )?;
    conn.create_scalar_function(
        "rsi_execution_origin_c5_is_canonical",
        9,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let values = (
                ctx.get::<String>(0),
                ctx.get::<Option<String>>(1),
                ctx.get::<Option<String>>(2),
                ctx.get::<Option<String>>(3),
                ctx.get::<Option<String>>(4),
                ctx.get::<Option<String>>(5),
                ctx.get::<Option<String>>(6),
                ctx.get::<Option<i64>>(7),
                ctx.get::<Option<i64>>(8),
            );
            let (
                Ok(source_session_id),
                Ok(prepared_terminal_status),
                Ok(prepared_c5_cause),
                Ok(prepared_c5_key),
                Ok(prepared_c5_value),
                Ok(prepared_c5_at),
                Ok(prepared_c5_digest),
                Ok(prepared_c5_expected_retry_count),
                Ok(prepared_c5_max_retries),
            ) = values
            else {
                return Ok(0);
            };
            Ok(i32::from(execution_origin_c5_is_canonical(
                &source_session_id,
                prepared_terminal_status.as_deref(),
                prepared_c5_cause.as_deref(),
                prepared_c5_key.as_deref(),
                prepared_c5_value.as_deref(),
                prepared_c5_at.as_deref(),
                prepared_c5_digest.as_deref(),
                prepared_c5_expected_retry_count,
                prepared_c5_max_retries,
            )))
        },
    )?;
    Ok(())
}

/// The one parser for the durable idempotency namespace.  It is deliberately
/// kept out of the DDL: a SQLite pattern is much too easy to make permissive
/// around delimiters, numeric spellings, and fixed-width components.
fn is_canonical_execution_origin_request_key(value: &str) -> bool {
    parse_execution_origin_request_key(value).is_some()
}

fn execution_origin_request_key_family(value: &str) -> Option<&'static str> {
    Some(parse_execution_origin_request_key(value)?.family())
}

/// The parsed form is the single source of truth for both the grammar check
/// and the claim/receipt provenance checks.  Do not add SQL substring parsing:
/// the request key is a security boundary and its components must be parsed
/// exactly once.
#[derive(Debug, PartialEq, Eq)]
enum ExecutionOriginRequestKey<'a> {
    Continue {
        source: &'a str,
        initial_sequence: i32,
        request_digest: &'a str,
    },
    Handoff {
        source: &'a str,
        rotation_id: Option<&'a str>,
        initial_sequence: i32,
    },
    AgentFresh {
        job_id: &'a str,
        fire_at: &'a str,
    },
    Rotation {
        source: &'a str,
        source_invocation_id: &'a str,
        rotation_id: Option<&'a str>,
        action_digest: &'a str,
    },
    AutomaticRetry {
        source: &'a str,
        retry_attempt: u8,
        c5_marker_digest: &'a str,
    },
}

impl ExecutionOriginRequestKey<'_> {
    const fn family(&self) -> &'static str {
        match self {
            Self::Continue { .. } => "continue",
            Self::Handoff { .. } => "handoff",
            Self::AgentFresh { .. } => "agent_fresh",
            Self::Rotation { .. } => "rotation",
            Self::AutomaticRetry { .. } => "automatic_retry",
        }
    }
}

fn parse_execution_origin_request_key(value: &str) -> Option<ExecutionOriginRequestKey<'_>> {
    if let Some(agent_fresh) = value.strip_prefix("agent-fresh:") {
        let (job_id, fire_at) = agent_fresh.split_once(':')?;
        return (canonical_uuid_text(job_id) && canonical_nanos_utc_timestamp(fire_at))
            .then_some(ExecutionOriginRequestKey::AgentFresh { job_id, fire_at });
    }
    let parts: Vec<_> = value.split(':').collect();
    match parts.as_slice() {
        ["continue", source, sequence, digest]
            if canonical_uuid_text(source) && canonical_digest(digest) =>
        {
            Some(ExecutionOriginRequestKey::Continue {
                source,
                initial_sequence: canonical_decimal_i32(sequence)?,
                request_digest: digest,
            })
        }
        ["handoff", source, rotation_id, sequence]
            if canonical_uuid_text(source) && canonical_optional_uuid(rotation_id) =>
        {
            Some(ExecutionOriginRequestKey::Handoff {
                source,
                rotation_id: (*rotation_id != "none").then_some(*rotation_id),
                initial_sequence: canonical_decimal_i32(sequence)?,
            })
        }
        ["rotation", source, invocation, rotation_id, digest]
            if canonical_uuid_text(source)
                && canonical_uuid_text(invocation)
                && canonical_optional_uuid(rotation_id)
                && canonical_digest(digest) =>
        {
            Some(ExecutionOriginRequestKey::Rotation {
                source,
                source_invocation_id: invocation,
                rotation_id: (*rotation_id != "none").then_some(*rotation_id),
                action_digest: digest,
            })
        }
        ["retry", source, attempt, digest]
            if canonical_uuid_text(source) && canonical_digest(digest) =>
        {
            Some(ExecutionOriginRequestKey::AutomaticRetry {
                source,
                retry_attempt: canonical_decimal_u8(attempt)?,
                c5_marker_digest: digest,
            })
        }
        _ => None,
    }
}

/// Bind every request-key component that is duplicated by a claim's durable
/// provenance.  The continue key's trailing SHA is intentionally excluded: it
/// is the request SHA, while `model_no_execution_request_digest` authenticates
/// the distinct canonical admission descriptor (accepted plan §§280-320).
pub fn execution_origin_request_key_matches_claim(
    request_key: &str,
    claimant_kind: &str,
    source_session_id: &str,
    scheduled_job_id: Option<&str>,
    scheduled_fire_at: Option<&str>,
    rotation_id: Option<&str>,
    source_model_invocation_id: Option<&str>,
    rotation_action_digest: Option<&str>,
    retry_attempt: Option<i64>,
    c5_marker_digest_column: Option<&str>,
) -> bool {
    match parse_execution_origin_request_key(request_key) {
        Some(ExecutionOriginRequestKey::Continue { source, .. }) => {
            claimant_kind == "continue" && source == source_session_id
        }
        Some(ExecutionOriginRequestKey::Handoff {
            source,
            rotation_id: key_rotation_id,
            ..
        }) => {
            claimant_kind == "handoff"
                && source == source_session_id
                && key_rotation_id == rotation_id
        }
        Some(ExecutionOriginRequestKey::AgentFresh { job_id, fire_at }) => {
            claimant_kind == "agent_fresh"
                && scheduled_job_id == Some(job_id)
                && scheduled_fire_at == Some(fire_at)
        }
        Some(ExecutionOriginRequestKey::Rotation {
            source,
            source_invocation_id,
            rotation_id: key_rotation_id,
            action_digest,
        }) => {
            claimant_kind == "rotation"
                && source == source_session_id
                && source_model_invocation_id == Some(source_invocation_id)
                && key_rotation_id == rotation_id
                && rotation_action_digest.and_then(|digest| digest.strip_prefix("sha256:"))
                    == Some(action_digest)
        }
        Some(ExecutionOriginRequestKey::AutomaticRetry {
            source,
            retry_attempt: key_retry_attempt,
            c5_marker_digest,
        }) => {
            claimant_kind == "automatic_retry"
                && source == source_session_id
                && retry_attempt == Some(i64::from(key_retry_attempt))
                && c5_marker_digest_column.and_then(|digest| digest.strip_prefix("sha256:"))
                    == Some(c5_marker_digest)
        }
        None => false,
    }
}

/// Receipt occurrences have fewer carried columns than claims.  They still
/// bind the source whenever it is carried, require the full AgentFresh job
/// occurrence, and forbid job occurrence columns for every other family.
pub fn execution_origin_request_key_matches_receipt(
    request_key: &str,
    source_session_id: Option<&str>,
    scheduled_job_id: Option<&str>,
    scheduled_fire_at: Option<&str>,
) -> bool {
    match parse_execution_origin_request_key(request_key) {
        Some(ExecutionOriginRequestKey::Continue { source, .. })
        | Some(ExecutionOriginRequestKey::Handoff { source, .. })
        | Some(ExecutionOriginRequestKey::Rotation { source, .. })
        | Some(ExecutionOriginRequestKey::AutomaticRetry { source, .. }) => {
            source_session_id.is_none_or(|carried| carried == source)
                && scheduled_job_id.is_none()
                && scheduled_fire_at.is_none()
        }
        Some(ExecutionOriginRequestKey::AgentFresh { job_id, fire_at }) => {
            scheduled_job_id == Some(job_id) && scheduled_fire_at == Some(fire_at)
        }
        None => false,
    }
}

fn canonical_uuid_text(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && [8, 13, 18, 23]
            .into_iter()
            .all(|index| bytes[index] == b'-')
        && bytes.iter().enumerate().all(|(index, byte)| {
            [8, 13, 18, 23].contains(&index) || matches!(byte, b'0'..=b'9' | b'a'..=b'f')
        })
}

fn canonical_optional_uuid(value: &str) -> bool {
    value == "none" || canonical_uuid_text(value)
}

fn canonical_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .as_bytes()
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn canonical_decimal_i32(value: &str) -> Option<i32> {
    canonical_decimal(value)?.parse().ok()
}

fn canonical_decimal_u8(value: &str) -> Option<u8> {
    canonical_decimal(value)?.parse().ok()
}

fn canonical_decimal(value: &str) -> Option<&str> {
    let bytes = value.as_bytes();
    (!bytes.is_empty()
        && bytes.iter().all(u8::is_ascii_digit)
        && (value == "0" || !value.starts_with('0'))
        && value.parse::<u64>().is_ok())
    .then_some(value)
}

fn canonical_nanos_utc_timestamp(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 30
        && matches!(
            bytes,
            [
                b'0'..=b'9',
                b'0'..=b'9',
                b'0'..=b'9',
                b'0'..=b'9',
                b'-',
                b'0'..=b'9',
                b'0'..=b'9',
                b'-',
                b'0'..=b'9',
                b'0'..=b'9',
                b'T',
                b'0'..=b'9',
                b'0'..=b'9',
                b':',
                b'0'..=b'9',
                b'0'..=b'9',
                b':',
                b'0'..=b'9',
                b'0'..=b'9',
                b'.',
                b'0'..=b'9',
                b'0'..=b'9',
                b'0'..=b'9',
                b'0'..=b'9',
                b'0'..=b'9',
                b'0'..=b'9',
                b'0'..=b'9',
                b'0'..=b'9',
                b'0'..=b'9',
                b'Z'
            ]
        )
        && DateTime::parse_from_rfc3339(value).is_ok()
}

fn canonical_uuid_value(value: &str) -> Option<Uuid> {
    canonical_uuid_text(value)
        .then(|| Uuid::parse_str(value).ok())
        .flatten()
        .filter(|parsed| parsed.to_string() == value)
}

/// Validate the complete static controller proposal carried by an origin
/// claim. Live Idea/reservation equality is deliberately left to the 01B
/// transaction; V88 owns only canonical bytes and deterministic identities.
#[allow(clippy::too_many_arguments)]
pub fn execution_origin_controller_is_canonical(
    claimant_kind: &str,
    source_session_id: &str,
    claimant_session_id: &str,
    source_model_invocation_id: Option<&str>,
    rotation_action_digest: Option<&str>,
    retry_attempt: Option<i64>,
    c5_marker_digest: Option<&str>,
    controller_project_id: Option<&str>,
    controller_idea_id: Option<&str>,
    controller_transfer_key: Option<&str>,
    controller_reservation_id: Option<&str>,
    controller_candidate_session_id: Option<&str>,
    controller_base_row_id: Option<&str>,
    controller_base_event_id: Option<&str>,
    controller_expires_at: Option<&str>,
) -> bool {
    let group = [
        controller_project_id,
        controller_idea_id,
        controller_transfer_key,
        controller_reservation_id,
        controller_candidate_session_id,
        controller_base_row_id,
        controller_base_event_id,
        controller_expires_at,
    ];
    if group.iter().all(|value| value.is_none()) {
        return true;
    }
    if group.iter().any(|value| value.is_none())
        || !matches!(claimant_kind, "rotation" | "automatic_retry")
    {
        return false;
    }

    let Some(source_session_id) = canonical_uuid_value(source_session_id) else {
        return false;
    };
    let Some(claimant_session_id) = canonical_uuid_value(claimant_session_id) else {
        return false;
    };
    let Some(_project_id) = controller_project_id.and_then(canonical_uuid_value) else {
        return false;
    };
    let Some(idea_id) = controller_idea_id.and_then(canonical_uuid_value) else {
        return false;
    };
    let transfer_key = controller_transfer_key.expect("complete controller group");
    if transfer_key.trim().is_empty() || transfer_key.len() > 256 || transfer_key.contains('\0') {
        return false;
    }
    let Some(reservation_id) = controller_reservation_id.and_then(canonical_uuid_value) else {
        return false;
    };
    let Some(candidate_session_id) = controller_candidate_session_id.and_then(canonical_uuid_value)
    else {
        return false;
    };
    let Some(base_row_id) = controller_base_row_id.and_then(canonical_decimal) else {
        return false;
    };
    if base_row_id == "0" || base_row_id.parse::<i64>().is_err() {
        return false;
    }
    if controller_base_event_id
        .and_then(canonical_uuid_value)
        .is_none()
        || !controller_expires_at.is_some_and(canonical_nanos_utc_timestamp)
    {
        return false;
    }

    let expected_key = match claimant_kind {
        "rotation" => {
            let Some(invocation_id) = source_model_invocation_id.and_then(canonical_uuid_value)
            else {
                return false;
            };
            let Some(action_digest) = rotation_action_digest
                .filter(|digest| digest.strip_prefix("sha256:").is_some_and(canonical_digest))
            else {
                return false;
            };
            format!("controller:rotation:{source_session_id}:{invocation_id}:{action_digest}")
        }
        "automatic_retry" => {
            let Some(attempt) = retry_attempt.filter(|attempt| *attempt >= 0) else {
                return false;
            };
            let Some(marker_digest) = c5_marker_digest
                .filter(|digest| digest.strip_prefix("sha256:").is_some_and(canonical_digest))
            else {
                return false;
            };
            format!("controller:retry:{source_session_id}:{attempt}:{marker_digest}")
        }
        _ => return false,
    };
    transfer_key == expected_key
        && reservation_id
            == rsi_common::types::idea_controller_reservation_id(idea_id, transfer_key)
        && candidate_session_id
            == rsi_common::types::idea_controller_candidate_session_id(reservation_id)
        && candidate_session_id == claimant_session_id
}

/// Validate the exact Failed-only C5 marker frozen into a prepared claim.
/// Parsing and reserialization reject alternate JSON spellings, field order,
/// duplicate/unknown fields, and any mismatch between carried columns.
#[allow(clippy::too_many_arguments)]
pub fn execution_origin_c5_is_canonical(
    source_session_id: &str,
    prepared_terminal_status: Option<&str>,
    prepared_c5_cause: Option<&str>,
    prepared_c5_key: Option<&str>,
    prepared_c5_value: Option<&str>,
    prepared_c5_at: Option<&str>,
    prepared_c5_digest: Option<&str>,
    prepared_c5_expected_retry_count: Option<i64>,
    prepared_c5_max_retries: Option<i64>,
) -> bool {
    #[derive(Serialize)]
    struct C5AutofilePendingV1<'a> {
        version: u8,
        source_session_id: Uuid,
        cause: &'a str,
        staged_at: &'a str,
    }

    #[derive(Serialize)]
    struct C5AutofilePendingV2<'a> {
        version: u8,
        source_session_id: Uuid,
        cause: &'a str,
        staged_at: &'a str,
        terminal_model_invocation_id: Option<Uuid>,
    }

    let group = [
        prepared_c5_cause,
        prepared_c5_key,
        prepared_c5_value,
        prepared_c5_at,
        prepared_c5_digest,
    ];
    let counts_absent =
        prepared_c5_expected_retry_count.is_none() && prepared_c5_max_retries.is_none();
    if group.iter().all(|value| value.is_none()) && counts_absent {
        return prepared_terminal_status != Some("Failed");
    }
    if group.iter().any(|value| value.is_none())
        || prepared_c5_expected_retry_count.is_none()
        || prepared_c5_max_retries.is_none()
        || prepared_terminal_status != Some("Failed")
    {
        return false;
    }

    let Some(source_session_id) = canonical_uuid_value(source_session_id) else {
        return false;
    };
    let cause = prepared_c5_cause.expect("complete C5 group");
    let key = prepared_c5_key.expect("complete C5 group");
    let value = prepared_c5_value.expect("complete C5 group");
    let staged_at = prepared_c5_at.expect("complete C5 group");
    let digest = prepared_c5_digest.expect("complete C5 group");
    let expected_retry_count = prepared_c5_expected_retry_count.expect("complete C5 group");
    let max_retries = prepared_c5_max_retries.expect("complete C5 group");
    if expected_retry_count < 0
        || max_retries < 0
        || expected_retry_count > max_retries
        || key != c5_autofile_pending_key(source_session_id)
        || !canonical_nanos_utc_timestamp(staged_at)
    {
        return false;
    }
    let Ok(pending) = C5AutofilePending::parse(value) else {
        return false;
    };
    let canonical = match pending.version() {
        1 => serde_json::to_string(&C5AutofilePendingV1 {
            version: 1,
            source_session_id,
            cause,
            staged_at,
        }),
        2 => serde_json::to_string(&C5AutofilePendingV2 {
            version: 2,
            source_session_id,
            cause,
            staged_at,
            terminal_model_invocation_id: pending.terminal_model_invocation_id(),
        }),
        _ => return false,
    };
    if pending.source_session_id != source_session_id
        || pending.cause.as_str() != cause
        || !canonical.is_ok_and(|canonical| canonical == value)
        || serde_json::from_str::<serde_json::Value>(value)
            .ok()
            .and_then(|json| {
                json.get("staged_at")
                    .and_then(|value| value.as_str())
                    .map(str::to_owned)
            })
            .as_deref()
            != Some(staged_at)
    {
        return false;
    }
    digest == sha256_text(value.as_bytes())
}

pub fn v84_catalog_fingerprint(tx: &Transaction<'_>) -> Result<String, DaemonError> {
    let mut stmt = tx.prepare(
        "SELECT type,name,tbl_name,coalesce(sql,'') FROM sqlite_master \
         WHERE type IN ('table','index','trigger') ORDER BY type,name",
    )?;
    let catalog = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?
        .filter_map(|row| match row {
            Ok((kind, name, table, sql))
                if V84_CATALOG_TABLES.contains(&table.as_str())
                    || V84_SESSION_CATALOG_OBJECTS.contains(&name.as_str()) =>
            {
                Some(Ok((kind, name, table, sql)))
            }
            Ok(_) => None,
            Err(error) => Some(Err(error)),
        })
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut digest = Sha256::new();
    for (kind, name, table, sql) in catalog {
        digest.update(kind);
        digest.update("\0");
        digest.update(name);
        digest.update("\0");
        digest.update(table);
        digest.update("\0");
        digest.update(
            sql.split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_ascii_lowercase(),
        );
        digest.update("\n");
    }
    let mut columns = tx.prepare(
        "SELECT name,type,\"notnull\",coalesce(dflt_value,''),pk,hidden \
         FROM pragma_table_xinfo('sessions') ORDER BY name",
    )?;
    let columns = columns
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })?
        .filter_map(|row| match row {
            Ok(column) if V84_SESSION_DEPENDENCY_COLUMNS.contains(&column.0.as_str()) => {
                Some(Ok(column))
            }
            Ok(_) => None,
            Err(error) => Some(Err(error)),
        })
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if columns.len() != V84_SESSION_DEPENDENCY_COLUMNS.len() {
        return Err(DaemonError::Store(
            "V85 requires every accepted V84 Session dependency column".into(),
        ));
    }
    for (name, kind, not_null, default, primary_key, hidden) in columns {
        digest.update("session-column\0");
        digest.update(name);
        digest.update("\0");
        digest.update(kind.to_ascii_lowercase());
        digest.update("\0");
        digest.update(not_null.to_string());
        digest.update("\0");
        digest.update(default.to_ascii_lowercase());
        digest.update("\0");
        digest.update(primary_key.to_string());
        digest.update("\0");
        digest.update(hidden.to_string());
        digest.update("\n");
    }
    Ok(format!("sha256:{}", hex::encode(digest.finalize())))
}

#[derive(Clone, Debug)]
struct OrdinaryRow {
    id: String,
    created_at: String,
    continued_from: Option<String>,
    scheduled_job_id: Option<String>,
    projection_ok: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeedMember {
    pub session_id: String,
    pub generation: i64,
    pub source_session_id: String,
    pub joined_at: String,
    pub edge: String,
}

#[derive(Debug, PartialEq, Eq)]
#[cfg(feature = "test-seam")]
pub struct HydratedOriginAuthority {
    pub kind: String,
    pub authority: String,
    pub owner: Option<String>,
    pub owner_generation: i64,
    pub claim_generation: i64,
    pub event_sequence: i64,
    pub phase: String,
    pub members: Vec<SeedMember>,
}

/// Read-only hydration for V85 consumers.  It deliberately validates every
/// persisted token and aggregate; corrupt rows are Store errors, never an
/// implicit idle authority.
#[cfg(feature = "test-seam")]
pub fn hydrate_authority(
    tx: &Transaction<'_>,
    kind: &str,
    authority: &str,
) -> Result<HydratedOriginAuthority, DaemonError> {
    use rusqlite::OptionalExtension;

    let authority = canonical_uuid(authority)?;
    let (owner, owner_generation, claim_generation, event_sequence, active_claim, phase, created_at, updated_at):
        (Option<String>, i64, i64, i64, Option<String>, String, String, String) = tx
        .query_row(
            "SELECT owner_session_id,owner_generation,claim_generation,event_sequence,active_claim_id,phase,created_at,updated_at FROM execution_origin_authorities WHERE authority_kind=?1 AND authority_uuid=?2",
            params![kind, authority],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?)),
        )
        .optional()?
        .ok_or_else(|| DaemonError::Store(format!("execution origin {kind}:{authority} is missing")))?;
    if !matches!(kind, "ordinary" | "sandbox")
        || !matches!(
            phase.as_str(),
            "unverified"
                | "idle"
                | "claimed"
                | "launch_ready"
                | "launching"
                | "provider_live"
                | "settling"
                | "quarantined"
        )
        || owner_generation <= 0
        || claim_generation < 0
        || event_sequence <= 0
    {
        return Err(DaemonError::Store(format!(
            "invalid execution origin aggregate {kind}:{authority}"
        )));
    }
    if canonical_time(&created_at)? != created_at || canonical_time(&updated_at)? != updated_at {
        return Err(DaemonError::Store(format!(
            "invalid execution origin timestamp {kind}:{authority}"
        )));
    }
    if let Some(owner) = &owner {
        if canonical_uuid(owner)? != *owner {
            return Err(DaemonError::Store(format!(
                "noncanonical execution origin owner `{owner}`"
            )));
        }
    } else if !matches!(phase.as_str(), "unverified" | "quarantined") {
        return Err(DaemonError::Store(format!(
            "ownerless execution origin {kind}:{authority} is not quarantined"
        )));
    }
    match (&active_claim, phase.as_str()) {
        (
            Some(claim),
            "claimed" | "launch_ready" | "launching" | "provider_live" | "settling" | "quarantined",
        ) if canonical_uuid(claim)? == *claim => {
            let matches_authority: i64 = tx.query_row(
                "SELECT count(*) FROM execution_origin_claims WHERE claim_id=?1 AND authority_kind=?2 AND authority_uuid=?3 AND phase IN ('claimed','launch_ready','launching','provider_live','settling','recovery_quarantined','quarantined')",
                params![claim, kind, authority],
                |row| row.get(0),
            )?;
            if matches_authority != 1 {
                return Err(DaemonError::Store(format!(
                    "execution origin {kind}:{authority} has inconsistent active claim"
                )));
            }
        }
        (None, "unverified" | "idle" | "quarantined") => {}
        _ => {
            return Err(DaemonError::Store(format!(
                "execution origin {kind}:{authority} has invalid active claim binding"
            )));
        }
    }
    let mut statement = tx.prepare(
        "SELECT session_id,joined_owner_generation,source_session_id,join_cause,claim_id,joined_at FROM execution_origin_members WHERE authority_kind=?1 AND authority_uuid=?2 ORDER BY joined_owner_generation,session_id",
    )?;
    let members = statement
        .query_map(params![kind, authority], |row| {
            let session_id: String = row.get(0)?;
            let generation: i64 = row.get(1)?;
            let source_session_id: String = row.get(2)?;
            let join_cause: String = row.get(3)?;
            let claim_id: Option<String> = row.get(4)?;
            let joined_at: String = row.get(5)?;
            Ok((
                session_id,
                generation,
                source_session_id,
                join_cause,
                claim_id,
                canonical_time(&joined_at)?,
            ))
        })?
        .map(|row| {
            let (session_id, generation, source_session_id, join_cause, claim_id, joined_at) = row?;
            if generation <= 0
                || canonical_uuid(&session_id)? != session_id
                || canonical_uuid(&source_session_id)? != source_session_id
                || !matches!(
                    join_cause.as_str(),
                    "v85_seed" | "lazy_seed" | "agent_fresh" | "rotation" | "automatic_retry"
                )
                || !matches!(
                    (&claim_id, join_cause.as_str()),
                    (None, "v85_seed" | "lazy_seed")
                        | (Some(_), "agent_fresh" | "rotation" | "automatic_retry")
                )
                || claim_id.as_ref().is_some_and(|claim| {
                    canonical_uuid(claim).map_or(true, |canonical| canonical != *claim)
                })
            {
                return Err(DaemonError::Store(format!(
                    "invalid execution origin member for {kind}:{authority}"
                )));
            }
            Ok(SeedMember {
                session_id,
                generation,
                source_session_id,
                joined_at,
                edge: "hydrated".into(),
            })
        })
        .collect::<Result<Vec<_>, DaemonError>>()?;
    if members.is_empty()
        || owner.as_ref().is_some_and(|selected| {
            !members.iter().any(|member| {
                member.session_id == *selected && member.generation == owner_generation
            })
        })
    {
        return Err(DaemonError::Store(format!(
            "execution origin {kind}:{authority} has inconsistent members"
        )));
    }
    let events: i64 = tx.query_row(
        "SELECT count(*) FROM execution_origin_events WHERE authority_kind=?1 AND authority_uuid=?2 AND sequence=?3 AND to_phase=?4 AND to_owner_generation=?5",
        params![kind, authority, event_sequence, phase, owner_generation],
        |row| row.get(0),
    )?;
    if events != 1 {
        return Err(DaemonError::Store(format!(
            "execution origin {kind}:{authority} has inconsistent event sequence"
        )));
    }
    let mut event_statement = tx.prepare(
        "SELECT event_id,sequence,claim_id,from_phase,to_phase,from_owner_generation,to_owner_generation,detail_json,occurred_at FROM execution_origin_events WHERE authority_kind=?1 AND authority_uuid=?2 ORDER BY sequence",
    )?;
    let events = event_statement
        .query_map(params![kind, authority], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<i64>>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, String>(8)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if events.len() != usize::try_from(event_sequence).unwrap_or(usize::MAX)
        || events.iter().enumerate().any(
            |(
                index,
                (
                    event_id,
                    sequence,
                    claim_id,
                    from_phase,
                    to_phase,
                    from_generation,
                    generation,
                    detail,
                    occurred_at,
                ),
            )| {
                canonical_uuid(event_id).map_or(true, |canonical| canonical != *event_id)
                    || *sequence != i64::try_from(index + 1).unwrap_or(-1)
                    || claim_id.as_ref().is_some_and(|claim| {
                        canonical_uuid(claim).map_or(true, |canonical| canonical != *claim)
                    })
                    || from_phase.as_ref().is_some_and(|phase| {
                        !matches!(
                            phase.as_str(),
                            "unverified"
                                | "idle"
                                | "claimed"
                                | "launch_ready"
                                | "launching"
                                | "provider_live"
                                | "settling"
                                | "quarantined"
                        )
                    })
                    || !matches!(
                        to_phase.as_str(),
                        "unverified"
                            | "idle"
                            | "claimed"
                            | "launch_ready"
                            | "launching"
                            | "provider_live"
                            | "settling"
                            | "quarantined"
                    )
                    || from_generation.is_some_and(|generation| generation <= 0)
                    || *generation <= 0
                    || serde_json::from_str::<serde_json::Value>(detail).is_err()
                    || canonical_time(occurred_at).as_deref() != Ok(occurred_at.as_str())
            },
        )
        || events.windows(2).any(|pair| {
            let (_, _, _, _, previous_phase, _, previous_generation, _, _) = &pair[0];
            let (_, _, _, from_phase, _, from_generation, _, _, _) = &pair[1];
            from_phase.as_deref() != Some(previous_phase.as_str())
                || *from_generation != Some(*previous_generation)
        })
    {
        return Err(DaemonError::Store(format!(
            "invalid execution origin event for {kind}:{authority}"
        )));
    }
    Ok(HydratedOriginAuthority {
        kind: kind.into(),
        authority,
        owner,
        owner_generation,
        claim_generation,
        event_sequence,
        phase,
        members,
    })
}

/// Backfill is intentionally a pure read/classify/insert pass.  It never uses
/// presentation order (timestamps, paths, or UUIDs) to make lineage choices.
pub fn seed_v84_authorities(tx: &Transaction<'_>) -> Result<(), DaemonError> {
    let ordinary = load_ordinary_rows(tx)?;
    let ordinary_ids = ordinary.keys().cloned().collect::<HashSet<_>>();
    let jobs = load_scheduled_job_facts(tx)?;
    // Preserve every durable edge fact.  A conflicting direct/AgentFresh
    // child is malformed, but both parents still belong to its weak component;
    // dropping either would incorrectly mint a second authority.
    let mut parents = HashMap::<String, BTreeSet<String>>::new();
    let mut edge_facts = HashMap::<String, Vec<String>>::new();
    let mut malformed = HashSet::<String>::new();

    for row in ordinary.values() {
        let direct = row.continued_from.as_ref();
        let scheduled = row.scheduled_job_id.as_ref();
        if let Some(parent) = direct {
            edge_facts
                .entry(row.id.clone())
                .or_default()
                .push(format!("continued_from:{parent}"));
            if ordinary_ids.contains(parent) {
                parents
                    .entry(row.id.clone())
                    .or_default()
                    .insert(parent.clone());
            } else {
                malformed.insert(row.id.clone());
            }
        }
        if let Some(job_id) = scheduled {
            match jobs.get(job_id) {
                Some((kind, wake)) if kind == "agent_fresh" => match wake {
                    Some(wake) if ordinary_ids.contains(wake) => {
                        edge_facts
                            .entry(row.id.clone())
                            .or_default()
                            .push(format!("agent_fresh:{job_id}:{wake}"));
                        parents
                            .entry(row.id.clone())
                            .or_default()
                            .insert(wake.clone());
                    }
                    _ => {
                        malformed.insert(row.id.clone());
                        edge_facts
                            .entry(row.id.clone())
                            .or_default()
                            .push(format!("agent_fresh:{job_id}:unresolved"));
                    }
                },
                // Fresh, including the legacy bound-Fresh spelling with a
                // wake session, is launch metadata and never an origin edge.
                Some((kind, _)) if kind == "fresh" => {}
                Some((kind, wake)) => {
                    malformed.insert(row.id.clone());
                    edge_facts.entry(row.id.clone()).or_default().push(format!(
                        "{kind}:{job_id}:{}",
                        wake.as_deref().unwrap_or("none")
                    ));
                }
                None => {
                    malformed.insert(row.id.clone());
                    edge_facts
                        .entry(row.id.clone())
                        .or_default()
                        .push(format!("unresolved:{job_id}"));
                }
            }
        }
        if !row.projection_ok {
            malformed.insert(row.id.clone());
        }
        if parents.get(&row.id).is_some_and(|facts| facts.len() != 1)
            || (direct.is_some()
                && edge_facts
                    .get(&row.id)
                    .is_some_and(|facts| facts.iter().any(|fact| fact.starts_with("agent_fresh:"))))
        {
            malformed.insert(row.id.clone());
        }
    }

    let parent_of = parents
        .iter()
        .filter_map(|(child, facts)| {
            (facts.len() == 1).then(|| (child.clone(), facts.first().expect("one parent").clone()))
        })
        .collect::<HashMap<_, _>>();

    let mut children = HashMap::<String, Vec<String>>::new();
    for (child, parent) in &parent_of {
        children
            .entry(parent.clone())
            .or_default()
            .push(child.clone());
    }
    for siblings in children.values() {
        if siblings.len() > 1 {
            malformed.extend(siblings.iter().cloned());
            if let Some(parent) = parent_of.get(&siblings[0]) {
                malformed.insert(parent.clone());
            }
        }
    }

    let mut adjacent = HashMap::<String, Vec<String>>::new();
    for id in ordinary.keys() {
        adjacent.entry(id.clone()).or_default();
    }
    for (child, facts) in &parents {
        for parent in facts {
            adjacent
                .entry(child.clone())
                .or_default()
                .push(parent.clone());
            adjacent
                .entry(parent.clone())
                .or_default()
                .push(child.clone());
        }
    }
    let mut seen = HashSet::new();
    let mut ordinary_members = HashSet::new();
    for id in ordinary.keys() {
        if !seen.insert(id.clone()) {
            continue;
        }
        let mut component = BTreeSet::new();
        let mut stack = vec![id.clone()];
        while let Some(current) = stack.pop() {
            if !component.insert(current.clone()) {
                continue;
            }
            for next in adjacent.get(&current).into_iter().flatten() {
                if seen.insert(next.clone()) {
                    stack.push(next.clone());
                }
            }
        }
        let (authority, owner, phase, members) = classify_ordinary_component(
            &component,
            &ordinary,
            &parent_of,
            &edge_facts,
            &malformed,
        )?;
        let owner_generation = owner
            .as_ref()
            .and_then(|selected| members.iter().find(|member| member.session_id == *selected))
            .map(|member| member.generation)
            .unwrap_or(1);
        ordinary_members.extend(component.iter().cloned());
        insert_seed(
            tx,
            "ordinary",
            &authority,
            owner.as_deref(),
            owner_generation,
            &phase,
            members
                .first()
                .map(|member| member.joined_at.as_str())
                .ok_or_else(|| DaemonError::Store("ordinary seed has no members".into()))?,
            &members,
        )?;
    }
    seed_sandbox_authorities(tx, &ordinary_members)?;
    Ok(())
}

fn load_ordinary_rows(tx: &Transaction<'_>) -> Result<BTreeMap<String, OrdinaryRow>, DaemonError> {
    let mut statement = tx.prepare(
        "SELECT s.id,s.created_at,s.continued_from,s.scheduled_job_id,
                p.execution_state,p.custody_id
         FROM sessions s LEFT JOIN session_execution_projections p ON p.session_id=s.id
         WHERE s.session_kind NOT IN ('Group','Epic')
           AND s.sandbox_custody_id IS NULL
           AND s.sandbox_kind IS NULL AND s.sandbox_root IS NULL
           AND s.sandbox_branch IS NULL AND s.sandbox_cleanup_state IS NULL
         ORDER BY s.id",
    )?;
    statement
        .query_map([], |row| {
            let state: Option<String> = row.get(4)?;
            let custody: Option<String> = row.get(5)?;
            Ok(OrdinaryRow {
                id: row.get(0)?,
                created_at: canonical_time(&row.get::<_, String>(1)?)?,
                continued_from: row.get(2)?,
                scheduled_job_id: row.get(3)?,
                projection_ok: state.as_deref() == Some("ordinary_unsandboxed")
                    && custody.is_none(),
            })
        })?
        .map(|row| row.map(|row| (row.id.clone(), row)))
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()
        .map_err(Into::into)
}

fn load_scheduled_job_facts(
    tx: &Transaction<'_>,
) -> Result<HashMap<String, (String, Option<String>)>, DaemonError> {
    tx.prepare("SELECT id,wake_mode,wake_session_id FROM scheduled_jobs")?
        .query_map([], |row| {
            let mode: String = row.get(1)?;
            Ok((row.get(0)?, (mode, row.get(2)?)))
        })?
        .collect::<rusqlite::Result<HashMap<_, _>>>()
        .map_err(Into::into)
}

fn classify_ordinary_component(
    component: &BTreeSet<String>,
    rows: &BTreeMap<String, OrdinaryRow>,
    parent_of: &HashMap<String, String>,
    edge_facts: &HashMap<String, Vec<String>>,
    malformed: &HashSet<String>,
) -> Result<(String, Option<String>, String, Vec<SeedMember>), DaemonError> {
    let mut bad = component.iter().any(|id| malformed.contains(id));
    let roots = component
        .iter()
        .filter(|id| {
            !parent_of.contains_key(*id)
                && rows[*id].continued_from.is_none()
                && !edge_facts
                    .get(*id)
                    .is_some_and(|facts| facts.iter().any(|fact| fact.starts_with("agent_fresh:")))
        })
        .cloned()
        .collect::<Vec<_>>();
    if roots.len() != 1 {
        bad = true;
    }
    let root = roots.first().cloned();
    let mut ordered = Vec::new();
    if let Some(root) = &root {
        let mut current = root.clone();
        let mut visited = HashSet::new();
        loop {
            if !visited.insert(current.clone()) {
                bad = true;
                break;
            }
            ordered.push(current.clone());
            let next = component
                .iter()
                .filter(|candidate| parent_of.get(*candidate) == Some(&current))
                .cloned()
                .collect::<Vec<_>>();
            if next.len() > 1 {
                bad = true;
                break;
            }
            match next.first() {
                Some(next) => current = next.clone(),
                None => break,
            }
        }
        if ordered.len() != component.len() {
            bad = true;
        }
    }
    let authority = if let Some(root) = &root {
        canonical_uuid(root)?
    } else {
        malformed_authority(component, rows, edge_facts)?
    };
    let seed_time = if bad {
        rows[component
            .first()
            .ok_or_else(|| DaemonError::Store("empty ordinary component".into()))?]
        .created_at
        .clone()
    } else {
        rows[ordered.first().expect("nonempty component")]
            .created_at
            .clone()
    };
    let members = if bad {
        component
            .iter()
            .map(|id| SeedMember {
                session_id: id.clone(),
                generation: 1,
                source_session_id: id.clone(),
                joined_at: seed_time.clone(),
                edge: edge_facts
                    .get(id)
                    .map(|facts| facts.join("|"))
                    .unwrap_or_else(|| "none".into()),
            })
            .collect()
    } else {
        ordered
            .iter()
            .enumerate()
            .map(|(index, id)| SeedMember {
                session_id: id.clone(),
                generation: i64::try_from(index + 1).expect("generation fits i64"),
                source_session_id: parent_of.get(id).cloned().unwrap_or_else(|| id.clone()),
                joined_at: seed_time.clone(),
                edge: edge_facts
                    .get(id)
                    .map(|facts| facts.join("|"))
                    .unwrap_or_else(|| "none".into()),
            })
            .collect()
    };
    let owner = (!bad).then(|| ordered.last().expect("nonempty component").clone());
    Ok((
        authority,
        owner,
        if bad { "quarantined" } else { "unverified" }.into(),
        members,
    ))
}

fn malformed_authority(
    component: &BTreeSet<String>,
    rows: &BTreeMap<String, OrdinaryRow>,
    edge_facts: &HashMap<String, Vec<String>>,
) -> Result<String, DaemonError> {
    let mut bytes = Vec::from("execution-origin-malformed-lineage/v1\0".as_bytes());
    for id in component {
        let row = &rows[id];
        bytes.extend_from_slice(id.as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(row.continued_from.as_deref().unwrap_or("none").as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(row.scheduled_job_id.as_deref().unwrap_or("none").as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(
            edge_facts
                .get(id)
                .map(|facts| facts.join("|"))
                .unwrap_or_else(|| "none".into())
                .as_bytes(),
        );
        bytes.push(b'\n');
    }
    Ok(Uuid::new_v5(&MALFORMED_LINEAGE_NAMESPACE, &bytes).to_string())
}

fn seed_sandbox_authorities(
    tx: &Transaction<'_>,
    ordinary_members: &HashSet<String>,
) -> Result<(), DaemonError> {
    let mut roots = tx.prepare("SELECT custody_id,state,owner_session_id,generation,created_at FROM sandbox_custody_roots ORDER BY custody_id")?;
    let roots = roots
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, i64>(3)?,
                canonical_time(&r.get::<_, String>(4)?)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (custody, state, owner, generation, created_at) in roots {
        let mut statement = tx.prepare("SELECT p.session_id,p.custody_generation,s.sandbox_custody_id FROM session_execution_projections p LEFT JOIN sessions s ON s.id=p.session_id WHERE p.custody_id=?1 ORDER BY p.session_id")?;
        let projections = statement
            .query_map([&custody], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut seen = HashSet::new();
        let mut malformed = state != "live" || owner.is_none();
        let mut members = Vec::new();
        for (session, projection_generation, session_custody) in projections {
            if !seen.insert(session.clone())
                || ordinary_members.contains(&session)
                || session_custody.as_deref() != Some(&custody)
            {
                return Err(DaemonError::Store(format!(
                    "V85 sandbox custody `{custody}` has a cross-domain or inconsistent projection for `{session}`"
                )));
            }
            let projection_generation = projection_generation.unwrap_or_else(|| {
                malformed = true;
                1
            });
            if projection_generation <= 0 {
                malformed = true;
            }
            let mut event_statement = tx.prepare(
                "SELECT event_kind,cause,from_owner_session_id,to_generation,occurred_at \
                 FROM sandbox_custody_events \
                 WHERE custody_id=?1 AND to_owner_session_id=?2 \
                   AND event_kind IN ('allocated','transferred') \
                 ORDER BY sequence",
            )?;
            let events = event_statement
                .query_map(params![custody, session], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, i64>(3)?,
                        canonical_time(&row.get::<_, String>(4)?)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let (event_kind, cause, source_session_id, joined_generation, joined_at) =
                match events.as_slice() {
                    [(event_kind, cause, source, joined_generation, joined_at)] => (
                        event_kind.clone(),
                        cause.clone(),
                        source.clone().unwrap_or_else(|| session.clone()),
                        *joined_generation,
                        joined_at.clone(),
                    ),
                    _ => {
                        malformed = true;
                        (
                            "missing_or_ambiguous".into(),
                            "missing_or_ambiguous".into(),
                            session.clone(),
                            1,
                            created_at.clone(),
                        )
                    }
                };
            if joined_generation <= 0
                || (state == "live" && projection_generation != joined_generation)
                || (state != "live" && projection_generation != generation)
            {
                malformed = true;
            }
            members.push(SeedMember {
                session_id: session.clone(),
                generation: joined_generation,
                source_session_id,
                joined_at,
                edge: format!("sandbox:{custody}:{event_kind}:{cause}"),
            });
        }
        if owner.as_ref().is_some_and(|id| !seen.contains(id))
            || owner.as_ref().is_some_and(|id| {
                !members
                    .iter()
                    .any(|member| member.session_id == *id && member.generation == generation)
            })
        {
            malformed = true;
        }
        // Quarantine retains durable projection generations rather than
        // rewriting history.  The authority has no selected owner, so these
        // values cannot be mistaken for a claimable owner generation.
        insert_seed(
            tx,
            "sandbox",
            &canonical_uuid(&custody)?,
            if malformed { None } else { owner.as_deref() },
            generation,
            if malformed {
                "quarantined"
            } else {
                "unverified"
            },
            &created_at,
            &members,
        )?;
    }
    Ok(())
}

fn insert_seed(
    tx: &Transaction<'_>,
    kind: &str,
    authority: &str,
    owner: Option<&str>,
    owner_generation: i64,
    phase: &str,
    created_at: &str,
    members: &[SeedMember],
) -> Result<(), DaemonError> {
    let detail = seed_detail(kind, authority, owner, members)?;
    let digest = detail
        .split("\"sha256\":\"")
        .nth(1)
        .and_then(|suffix| suffix.split('"').next())
        .ok_or_else(|| DaemonError::Store("seed detail is missing digest".into()))?;
    let authority_uuid = Uuid::parse_str(authority).map_err(|error| {
        DaemonError::Store(format!("invalid seed authority `{authority}`: {error}"))
    })?;
    let event_id = Uuid::new_v5(
        &authority_uuid,
        format!("rsi.execution-origin.seed-event/v1:{digest}").as_bytes(),
    )
    .to_string();
    if owner_generation <= 0 {
        return Err(DaemonError::Store(
            "seed owner generation must be positive".into(),
        ));
    }
    tx.execute("INSERT INTO execution_origin_authorities(authority_kind,authority_uuid,owner_session_id,owner_generation,claim_generation,event_sequence,active_claim_id,phase,boot_id,quarantine_code,created_at,updated_at) VALUES(?1,?2,?3,?4,0,1,NULL,?5,NULL,?6,?7,?7)", params![kind, authority, owner, owner_generation, phase, if phase == "quarantined" { Some("v84_seed_malformed") } else { None::<&str> }, created_at])?;
    for member in members {
        tx.execute("INSERT INTO execution_origin_members(session_id,authority_kind,authority_uuid,joined_owner_generation,source_session_id,join_cause,claim_id,joined_at) VALUES(?1,?2,?3,?4,?5,'v85_seed',NULL,?6)", params![member.session_id, kind, authority, member.generation, member.source_session_id, member.joined_at])?;
    }
    tx.execute("INSERT INTO execution_origin_events(event_id,authority_kind,authority_uuid,sequence,claim_id,from_phase,to_phase,from_owner_generation,to_owner_generation,provider_absence_evidence,event_kind,detail_json,occurred_at) VALUES(?1,?2,?3,1,NULL,NULL,?4,NULL,?5,NULL,'seeded',?6,?7)", params![event_id, kind, authority, phase, owner_generation, detail, created_at])?;
    Ok(())
}

fn canonical_uuid(value: &str) -> Result<String, DaemonError> {
    let id = Uuid::parse_str(value).map_err(|error| {
        DaemonError::Store(format!("invalid V84 session UUID `{value}`: {error}"))
    })?;
    let canonical = id.to_string();
    if canonical != value {
        return Err(DaemonError::Store(format!(
            "noncanonical V85 UUID `{value}`"
        )));
    }
    Ok(canonical)
}

#[derive(Serialize)]
struct SeedDetailMember<'a> {
    session_id: &'a str,
    edge: &'a str,
    generation: i64,
    source_session_id: &'a str,
    joined_at: &'a str,
}

#[derive(Serialize)]
struct SeedDetail<'a> {
    schema: &'static str,
    authority_kind: &'a str,
    authority_uuid: &'a str,
    owner_session_id: Option<&'a str>,
    members: Vec<SeedDetailMember<'a>>,
    sha256: String,
}

fn seed_detail(
    kind: &str,
    authority: &str,
    owner: Option<&str>,
    members: &[SeedMember],
) -> Result<String, DaemonError> {
    let mut bytes = format!(
        "execution-origin-seed/v1\0{kind}\0{authority}\0{}\0",
        owner.unwrap_or("null")
    )
    .into_bytes();
    let mut tuples = members.iter().collect::<Vec<_>>();
    tuples.sort_by_key(|member| &member.session_id);
    for member in tuples {
        bytes.extend_from_slice(
            format!(
                "{}\0{}\0{}\0{}\0{}\n",
                member.session_id,
                member.edge,
                member.generation,
                member.source_session_id,
                member.joined_at
            )
            .as_bytes(),
        );
    }
    let digest = sha256_text(&bytes);
    let mut members = members.iter().collect::<Vec<_>>();
    members.sort_by_key(|member| &member.session_id);
    let members = members
        .into_iter()
        .map(|member| SeedDetailMember {
            session_id: &member.session_id,
            edge: &member.edge,
            generation: member.generation,
            source_session_id: &member.source_session_id,
            joined_at: &member.joined_at,
        })
        .collect();
    serde_json::to_string(&SeedDetail {
        schema: "execution-origin-seed/v1",
        authority_kind: kind,
        authority_uuid: authority,
        owner_session_id: owner,
        members,
        sha256: digest,
    })
    .map_err(|error| DaemonError::Store(format!("serialize V85 seed detail: {error}")))
}

fn canonical_time(value: &str) -> Result<String, rusqlite::Error> {
    DateTime::parse_from_rfc3339(value)
        .map(|time| {
            time.with_timezone(&Utc)
                .to_rfc3339_opts(SecondsFormat::Nanos, true)
        })
        .map_err(|_| rusqlite::Error::InvalidQuery)
}

fn sha256_text(bytes: impl AsRef<[u8]>) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

#[cfg(test)]
mod tests {
    #[test]
    fn sha256_text_is_prefixed_lowercase_sha256_hex_7829() {
        assert_eq!(
            super::sha256_text("abc"),
            "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
