//! #9522 outcomes 1, 2 and 7: operator message queue, session interrupts, and
//! durable continuation idempotency keys across daemon restarts.
//!
//! Wire types match `crates/rsi-tui-base/src/client.rs` (at `54767c1d6148`)
//! unchanged:
//! - `QueueOperatorMessage`    -> `OperatorMessage` (`OperatorMessageView`, client.rs:2393)
//! - `ListOperatorMessages`    -> `Vec<OperatorMessage>` (`Vec<OperatorMessageView>`, client.rs:2443)
//! - `EditOperatorMessage`     -> `OperatorMessage` (`OperatorMessageView`, client.rs:2456)
//! - `WithdrawOperatorMessage` -> `OperatorMessage` (`OperatorMessageView`, client.rs:2470)
//! - `InterruptSession`        -> `null` (client.rs:1999)
//! - `InterruptSessionNow`     -> `{ "cancelled": true }` (client.rs:2483)

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use rsi_common::rpc::INVALID_PARAMS;
use rsi_common::session_token_redaction::{
    redact_session_tokens_exhaustive, redact_session_tokens_in_json_exhaustive,
};
use rsi_common::types::{SessionProvider, SessionStatus};
use rsid_core::error::{DaemonError, Result};
use rsid_store::model_control::hash_request_fingerprint;
use rsid_store::store::manager_actions::OperatorPause;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::daemon::Daemon;
use crate::launch::QueuedMessageDispatchOutcome;

/// Maximum time an `InterruptSession` / `InterruptSessionNow` RPC waits for the
/// cancelled turn task to stop its provider and flush settlement.
const INTERRUPT_WAIT_CAP: Duration = Duration::from_secs(15);
/// Fallback tick for the operator-message dispatcher; normal wakeups are
/// immediate via `daemon.notify_operator_messages()`.
const DISPATCH_FALLBACK_TICK: Duration = Duration::from_secs(2);
/// Initial and maximum backoff after a transient pre-spawn refusal (cleared
/// immediately when `UpdateDaemonConfig` or a new user action fires).
const TRANSIENT_RETRY_BASE: Duration = Duration::from_secs(5);
const TRANSIENT_RETRY_MAX: Duration = Duration::from_secs(60);

fn invalid(error: impl std::fmt::Display) -> DaemonError {
    DaemonError::InvalidParam(format!("Invalid params: {error}"))
}

fn refusal(code: &'static str, detail: impl Into<String>) -> DaemonError {
    let detail = detail.into();
    DaemonError::StructuredRpc {
        rpc_code: INVALID_PARAMS,
        message: format!("{code}: {detail}"),
        data: json!({ "code": code, "detail": detail }),
    }
}

// #9655: One-way SHA-256 hex digest helper for operator message idempotency keys & content.
fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

// #9655: `daemon_settings` receipt key storing the raw-content SHA-256 digest for
// #9655: `QueueOperatorMessage` idempotency across live-bearer redaction and token revocation.
fn operator_message_digest_key(session_id: Uuid, idempotency_key: &str) -> String {
    format!(
        "seed_opmsg_digest:{session_id}:{}",
        sha256_hex(idempotency_key.as_bytes())
    )
}

// #9655: Exact content validation matching `rsid_store::store::operator_messages::valid_content`.
fn validate_operator_message_content(content: &str) -> Result<()> {
    if content.trim().is_empty() || content.len() > 65536 || content.contains('\0') {
        return Err(DaemonError::InvalidParam(
            "operator message must contain 1 to 65536 bytes of text".into(),
        ));
    }
    Ok(())
}

// #9655: Exact idempotency conflict error matching `operator_messages::key_reused_with_different_content`.
fn operator_message_idempotency_conflict() -> DaemonError {
    refusal(
        "operator_message_idempotency_conflict",
        "operator message idempotency key reused with different content",
    )
}

// #9655: Look up stored `seed_opmsg_digest:<sid>:<key_hash>` for `session_id` (falling back
// #9655: to `original_session_id` if a queued row was rebound across rotation lineage).
fn load_operator_message_digest(
    store: &rsid_store::store::Store,
    session_id: Uuid,
    original_session_id: Option<Uuid>,
    idempotency_key: &str,
) -> Result<Option<String>> {
    let primary_key = operator_message_digest_key(session_id, idempotency_key);
    let primary: Option<String> = store
        .conn
        .query_row(
            "SELECT value FROM daemon_settings WHERE key = ?1",
            params![&primary_key],
            |row| row.get(0),
        )
        .optional()?;
    if primary.is_some() {
        return Ok(primary);
    }
    if let Some(orig_sid) = original_session_id
        && orig_sid != session_id
    {
        let fallback_key = operator_message_digest_key(orig_sid, idempotency_key);
        return store
            .conn
            .query_row(
                "SELECT value FROM daemon_settings WHERE key = ?1",
                params![&fallback_key],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into);
    }
    Ok(None)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct QueueOperatorMessageParams {
    session_id: Uuid,
    content: String,
    idempotency_key: String,
}

#[derive(Debug, Deserialize)]
struct ListOperatorMessagesParams {
    session_id: Uuid,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EditOperatorMessageParams {
    message_id: Uuid,
    content: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WithdrawOperatorMessageParams {
    message_id: Uuid,
}

fn default_hard_pause() -> OperatorPause {
    OperatorPause::Hard
}

#[derive(Debug, Deserialize)]
struct InterruptSessionParams {
    session_id: Uuid,
    #[serde(default = "default_hard_pause")]
    pause_level: OperatorPause,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InterruptNowParams {
    session_id: Uuid,
    confirmation: String,
}

/// `QueueOperatorMessage` -> `OperatorMessage` (`OperatorMessageView`, client.rs:2399).
///
/// Stores the message durably via the kept `Store::queue_operator_message`.
/// Refuses immediately if the target session is already terminal and can never
/// accept a follow-up (non-CLI provider, archived/deleted, or no recorded
/// provider session id). If the session is currently running, the message waits
/// until the turn settles cleanly (never delivered into an interrupted turn).
/// If the session is idle, this explicit operator send clears any prior
/// operator pause and wakes the dispatcher immediately to start the next turn.
pub async fn queue_operator_message(daemon: &Arc<Daemon>, params: &Value) -> Result<Value> {
    let params: QueueOperatorMessageParams =
        serde_json::from_value(params.clone()).map_err(invalid)?;
    // #9655: Validate raw content and idempotency key before redaction or DB lookup.
    validate_operator_message_content(&params.content)?;
    if params.idempotency_key.is_empty()
        || params.idempotency_key.len() > 128
        || params.idempotency_key.contains('\0')
        || params.idempotency_key.starts_with("satellite-relay:")
        || params
            .idempotency_key
            .starts_with(crate::agent_wakes::SEED_WAKE_FIRE_KEY_PREFIX)
    {
        return Err(DaemonError::InvalidParam(
            "invalid operator message idempotency key".into(),
        ));
    }
    let session_id = params.session_id;
    let raw_digest = sha256_hex(params.content.as_bytes());
    let digest_key = operator_message_digest_key(session_id, &params.idempotency_key);
    let spawns = daemon.sandboxes.hold_spawns().await;
    let is_live = daemon.turns.is_live(session_id)
        || crate::recovery::preserved(daemon, session_id).is_some();
    let (message, inserted) = {
        let mut store = daemon.store.lock().await;
        // Finish the write in this poll. READ_DEADLINE must not detach it from G.
        tokio::task::block_in_place(|| {
            // #9655: Exhaustively redact live session bearers at ingress inside the store
            // #9655: critical section so zero plaintext bearer persists in `operator_messages`.
            let redacted_content = redact_session_tokens_exhaustive(&params.content).into_owned();

            // #9655: Check direct `(session_id, idempotency_key)` replay via raw-content SHA-256
            // #9655: digest first so exact retries succeed across live-at-ingress redaction,
            // #9655: claim-time scrubbing, and post-turn bearer revocation, while changed
            // #9655: content under the same key fails closed with idempotency conflict.
            let existing_row: Option<(String, Option<String>)> = store
                .conn
                .query_row(
                    "SELECT original_content, original_session_id FROM operator_messages \
                     WHERE session_id = ?1 AND idempotency_key = ?2",
                    params![session_id.to_string(), &params.idempotency_key],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if let Some((existing_orig, orig_sid_raw)) = existing_row {
                let orig_sid = orig_sid_raw
                    .as_deref()
                    .and_then(|s| Uuid::parse_str(s).ok());
                let stored_digest = load_operator_message_digest(
                    &store,
                    session_id,
                    orig_sid,
                    &params.idempotency_key,
                )?;
                let matched = match stored_digest {
                    Some(stored) => stored == raw_digest,
                    // #9655: Legacy pre-digest rows fall back to original_content equality.
                    None => existing_orig == params.content || existing_orig == redacted_content,
                };
                if !matched {
                    return Err(operator_message_idempotency_conflict());
                }
                if let Some(ex) = store.replay_operator_message(
                    session_id,
                    &existing_orig,
                    &params.idempotency_key,
                )? {
                    return Ok((ex, false));
                }
            } else {
                // #9655: Check rotation-lineage replay (`#8724`), honoring stored raw digests.
                match store.replay_operator_message(
                    session_id,
                    &redacted_content,
                    &params.idempotency_key,
                ) {
                    Ok(Some(ex)) => {
                        if let Some(stored) = load_operator_message_digest(
                            &store,
                            ex.session_id,
                            ex.original_session_id,
                            &params.idempotency_key,
                        )? && stored != raw_digest
                        {
                            return Err(operator_message_idempotency_conflict());
                        }
                        return Ok((ex, false));
                    }
                    Ok(None) => {}
                    Err(conflict_err) => {
                        let is_conflict = matches!(
                            &conflict_err,
                            DaemonError::StructuredRpc { data, .. }
                                if data.get("code").and_then(Value::as_str)
                                    == Some("operator_message_idempotency_conflict")
                        );
                        if !is_conflict {
                            return Err(conflict_err);
                        }
                        // #9655: A lineage member may hold redacted `original_content` after
                        // #9655: bearer revocation; verify via its stored raw-content digest.
                        let mut stmt = store.conn.prepare(
                            "SELECT session_id, original_content, original_session_id \
                             FROM operator_messages WHERE idempotency_key = ?1",
                        )?;
                        let candidates: Vec<(String, String, Option<String>)> = stmt
                            .query_map(params![&params.idempotency_key], |row| {
                                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                            })?
                            .collect::<rusqlite::Result<_>>()?;
                        drop(stmt);
                        for (row_sid_raw, row_orig, orig_sid_raw) in candidates {
                            let Some(row_sid) = Uuid::parse_str(&row_sid_raw).ok() else {
                                continue;
                            };
                            let orig_sid = orig_sid_raw
                                .as_deref()
                                .and_then(|s| Uuid::parse_str(s).ok());
                            if load_operator_message_digest(
                                &store,
                                row_sid,
                                orig_sid,
                                &params.idempotency_key,
                            )?
                            .as_deref()
                                == Some(raw_digest.as_str())
                                && let Ok(Some(ex)) = store.replay_operator_message(
                                    session_id,
                                    &row_orig,
                                    &params.idempotency_key,
                                )
                            {
                                return Ok((ex, false));
                            }
                        }
                        return Err(conflict_err);
                    }
                }
            }

            let session = store
                .get_session(session_id)?
                .ok_or(DaemonError::SessionNotFound(session_id))?;
            if !matches!(
                session.provider,
                SessionProvider::Claude
                    | SessionProvider::Codex
                    | SessionProvider::Antigravity
                    | SessionProvider::Harness
            ) {
                return Err(refusal(
                    "provider_not_supported",
                    format!(
                        "session {session_id} uses {:?}, which this daemon cannot continue",
                        session.provider
                    ),
                ));
            }
            if matches!(
                session.status,
                SessionStatus::Archived | SessionStatus::Deleted
            ) {
                return Err(refusal(
                    "session_cannot_accept_messages",
                    format!("session {session_id} is {:?}", session.status),
                ));
            }
            let terminal = matches!(
                session.status,
                SessionStatus::Completed | SessionStatus::Interrupted | SessionStatus::Failed
            );
            if terminal && session.claude_session_id.is_none() {
                return Err(refusal(
                    "continue_without_provider_session",
                    format!("session {session_id} recorded no provider session to resume"),
                ));
            }
            let (message, inserted) = store.queue_operator_message_with_resume(
                session_id,
                &redacted_content,
                &params.idempotency_key,
                !is_live && terminal,
            )?;
            if inserted {
                // #9655: Persist one-way raw-content SHA-256 digest (zero plaintext bearer)
                // #9655: so identical retries remain idempotent even after redaction/revocation.
                let now = rsid_store::store::canonical_timestamp(chrono::Utc::now());
                store.conn.execute(
                    "INSERT INTO daemon_settings (key, value, updated_at) VALUES (?1, ?2, ?3) \
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                    params![&digest_key, &raw_digest, &now],
                )?;
            }
            Ok((message, inserted))
        })?
    };
    drop(spawns);
    if inserted && !is_live {
        daemon.notify_operator_messages();
    }
    let value = serde_json::to_value(message)?;
    Ok(redact_session_tokens_in_json_exhaustive(&value).unwrap_or(value))
}

/// `ListOperatorMessages` -> `Vec<OperatorMessage>` (`Vec<OperatorMessageView>`, client.rs:2443).
pub async fn list_operator_messages(daemon: &Arc<Daemon>, params: &Value) -> Result<Value> {
    let params: ListOperatorMessagesParams =
        serde_json::from_value(params.clone()).map_err(invalid)?;
    let messages = daemon
        .read(move |store| store.list_operator_messages(params.session_id))
        .await?;
    let value = serde_json::to_value(messages)?;
    Ok(redact_session_tokens_in_json_exhaustive(&value).unwrap_or(value))
}

/// `EditOperatorMessage` -> `OperatorMessage` (`OperatorMessageView`, client.rs:2456).
pub async fn edit_operator_message(daemon: &Arc<Daemon>, params: &Value) -> Result<Value> {
    let params: EditOperatorMessageParams =
        serde_json::from_value(params.clone()).map_err(invalid)?;
    // #9655: Validate raw content before redacting live bearers; leaves original digest untouched.
    validate_operator_message_content(&params.content)?;
    let message = daemon
        .write(move |store| {
            let redacted_content = redact_session_tokens_exhaustive(&params.content).into_owned();
            store.edit_operator_message(params.message_id, &redacted_content)
        })
        .await?;
    let value = serde_json::to_value(message)?;
    Ok(redact_session_tokens_in_json_exhaustive(&value).unwrap_or(value))
}

/// `WithdrawOperatorMessage` -> `OperatorMessage` (`OperatorMessageView`, client.rs:2476).
///
/// Withdraws a `queued` message, OR (#9522 W3) dismisses an `uncertain` message
/// after the operator has inspected the session transcript (moving `uncertain`
/// -> `withdrawn` and immediately waking the dispatcher so later queued
/// messages on that session unblock and deliver).
pub async fn withdraw_operator_message(daemon: &Arc<Daemon>, params: &Value) -> Result<Value> {
    let params: WithdrawOperatorMessageParams =
        serde_json::from_value(params.clone()).map_err(invalid)?;
    let message_id = params.message_id;
    let (message, unblocked_uncertain) = daemon
        .write(
            move |store| match store.withdraw_operator_message(message_id) {
                Ok(message) => Ok((message, false)),
                Err(queued_err) => match store.dismiss_uncertain_operator_message(message_id) {
                    Ok(message) => Ok((message, true)),
                    Err(_) => Err(queued_err),
                },
            },
        )
        .await?;
    if unblocked_uncertain {
        daemon.notify_operator_messages();
    }
    Ok(serde_json::to_value(message)?)
}

/// `InterruptSession` -> `null` (client.rs:1999).
///
/// Records the operator pause durably first so any queued operator message
/// stays queued and is neither lost nor immediately dispatched after the
/// interrupted turn settles, then requests a graceful stop (`SIGINT` with a
/// bounded grace before `SIGKILL` escalation) and waits for the turn to settle.
pub async fn interrupt_session(daemon: &Arc<Daemon>, params: &Value) -> Result<Value> {
    let params: InterruptSessionParams = serde_json::from_value(params.clone()).map_err(invalid)?;
    if params.pause_level == OperatorPause::None {
        return Err(DaemonError::InvalidParam(
            "interrupt_pause_level_required".into(),
        ));
    }
    interrupt_live_session(daemon, params.session_id, params.pause_level, false).await?;
    Ok(Value::Null)
}

/// `InterruptSessionNow` -> `{ "cancelled": true }` (client.rs:2483).
///
/// Requires exact confirmation `"INTERRUPT NOW"`, records a hard operator
/// pause, and escalates directly to `SIGKILL` of the provider process group
/// and worker scope before settling the session via the kept terminal decision.
pub async fn interrupt_session_now(daemon: &Arc<Daemon>, params: &Value) -> Result<Value> {
    let params: InterruptNowParams = serde_json::from_value(params.clone()).map_err(invalid)?;
    if params.confirmation != "INTERRUPT NOW" {
        return Err(DaemonError::InvalidParam(
            "type INTERRUPT NOW to confirm cancellation".into(),
        ));
    }
    interrupt_live_session(daemon, params.session_id, OperatorPause::Hard, true).await?;
    Ok(json!({ "cancelled": true }))
}

// #9646: Distinguish operator `InterruptSession` (records `OperatorPause`) from
// #9646: `AgentHalt` (leaves `OperatorPause` untouched, withdraws armed unprotected wakes,
// #9646: and returns immediately on self-halt without awaiting `slot.settled`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InterruptMode {
    Operator(OperatorPause),
    AgentHalt { self_halt: bool },
}

// #9646: Atomically record `session_halt_requested:<target_id>` and disable any enabled
// #9646: unprotected `scheduled_jobs` targeting `target_id` without ever mutating
// #9646: `manager_operator_pause:<target_id>`.
pub(crate) fn record_agent_halt_and_withdraw_wakes(
    store: &rsid_store::store::Store,
    target_id: Uuid,
) -> Result<usize> {
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
    let sid = target_id.to_string();
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1 AND lower(status) <> 'deleted')",
        params![&sid],
        |row| row.get(0),
    )?;
    if !exists {
        return Err(crate::agent_reads::session_not_found());
    }
    let now = rsid_store::store::canonical_timestamp(chrono::Utc::now());
    let halt_key = format!("session_halt_requested:{sid}");
    tx.execute(
        "INSERT INTO daemon_settings (key, value, updated_at) VALUES (?1, ?2, ?3) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        params![&halt_key, &now, &now],
    )?;
    let disabled = crate::agent_wakes::disable_unprotected_wakes_in_tx(
        store,
        &tx,
        target_id,
        &now,
        "disabled_by_halt",
    )?;
    tx.commit()?;
    Ok(disabled)
}

// #9661: Serialize `OperatorPause` identically to `rsid-store` (`"false"` / `"soft"` / `"hard"`).
fn operator_pause_str(pause: OperatorPause) -> &'static str {
    match pause {
        OperatorPause::None => "false",
        OperatorPause::Soft => "soft",
        OperatorPause::Hard => "hard",
    }
}

// #9661: Atomically record operator interrupt (`session_halt_requested`, `OperatorPause`) AND
// #9661: withdraw enabled unprotected Seed wakes (`disabled_by_operator_interrupt`) in one tx.
fn record_operator_interrupt_and_withdraw_wakes(
    store: &rsid_store::store::Store,
    target_id: Uuid,
    pause_level: OperatorPause,
) -> Result<usize> {
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
    let sid = target_id.to_string();
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)",
        params![&sid],
        |row| row.get(0),
    )?;
    if !exists {
        return Err(DaemonError::SessionNotFound(target_id));
    }
    let now = rsid_store::store::canonical_timestamp(chrono::Utc::now());
    let halt_key = format!("session_halt_requested:{sid}");
    let pause_key = format!("manager_operator_pause:{sid}");
    tx.execute(
        "INSERT INTO daemon_settings (key, value, updated_at) VALUES (?1, ?2, ?3) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        params![&halt_key, &now, &now],
    )?;
    tx.execute(
        "INSERT INTO daemon_settings (key, value, updated_at) VALUES (?1, ?2, ?3) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        params![&pause_key, operator_pause_str(pause_level), &now],
    )?;
    let disabled = crate::agent_wakes::disable_unprotected_wakes_in_tx(
        store,
        &tx,
        target_id,
        &now,
        "disabled_by_operator_interrupt",
    )?;
    tx.commit()?;
    Ok(disabled)
}

// #9661: Atomically handle operator `InterruptSession` on a parked (`WaitingApproval`) or idle
// #9661: session: when `WaitingApproval`, verifies zero active `model_invocations`, records
// #9661: `session_halt_requested` + `OperatorPause`, withdraws armed unprotected wakes, clears
// #9661: pending question, and transitions to `Interrupted`; when already idle, still withdraws
// #9661: armed unprotected wakes without mutating `OperatorPause` and returns `Ok((false, n))`.
fn operator_interrupt_clear_waiting_and_withdraw_wakes(
    store: &rsid_store::store::Store,
    target_id: Uuid,
    pause_level: OperatorPause,
) -> Result<(bool, usize)> {
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
    let sid = target_id.to_string();
    let status: Option<String> = tx
        .query_row(
            "SELECT status FROM sessions WHERE id = ?1",
            params![&sid],
            |row| row.get(0),
        )
        .optional()?;
    let Some(status) = status else {
        return Err(DaemonError::SessionNotFound(target_id));
    };
    let now = rsid_store::store::canonical_timestamp(chrono::Utc::now());
    if status == "WaitingApproval" {
        let active_inv: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM model_invocations WHERE session_id = ?1 AND status IN ('running','cancellation_requested'))",
            params![&sid],
            |row| row.get(0),
        )?;
        if active_inv {
            let detail = "active model invocation exists for waiting session";
            let data = json!({
                "code": "provider_stop_unconfirmed",
                "detail": detail,
                "pause_recorded": false,
                "targets": [{
                    "session_id": target_id,
                    "invocation_id": null,
                    "state": "unknown",
                    "reason": detail,
                }],
            });
            return Err(DaemonError::StructuredRpc {
                rpc_code: INVALID_PARAMS,
                message: format!("provider_stop_unconfirmed: {detail}"),
                data,
            });
        }
        let halt_key = format!("session_halt_requested:{sid}");
        let pause_key = format!("manager_operator_pause:{sid}");
        tx.execute(
            "INSERT INTO daemon_settings (key, value, updated_at) VALUES (?1, ?2, ?3) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            params![&halt_key, &now, &now],
        )?;
        tx.execute(
            "INSERT INTO daemon_settings (key, value, updated_at) VALUES (?1, ?2, ?3) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            params![&pause_key, operator_pause_str(pause_level), &now],
        )?;
        let disabled = crate::agent_wakes::disable_unprotected_wakes_in_tx(
            store,
            &tx,
            target_id,
            &now,
            "disabled_by_operator_interrupt",
        )?;
        tx.execute(
            "UPDATE sessions SET pending_question_json = NULL, updated_at = ?1 \
             WHERE id = ?2 AND pending_question_json IS NOT NULL",
            params![&now, &sid],
        )?;
        tx.execute(
            "UPDATE pending_question_publications SET state = 'cleared', updated_at = ?1 \
             WHERE session_id = ?2 AND state != 'cleared'",
            params![&now, &sid],
        )?;
        let archived_key =
            rsid_store::store::error_disposition::error_disposition_archived_key(target_id);
        tx.execute(
            "DELETE FROM daemon_settings WHERE key = ?1",
            params![archived_key],
        )?;
        tx.execute(
            "UPDATE sessions SET status = 'Interrupted', stop_reason = 'operator_interrupted', updated_at = ?1 \
             WHERE id = ?2 AND status = 'WaitingApproval'",
            params![&now, &sid],
        )?;
        tx.commit()?;
        return Ok((true, disabled));
    }
    let disabled = crate::agent_wakes::disable_unprotected_wakes_in_tx(
        store,
        &tx,
        target_id,
        &now,
        "disabled_by_operator_interrupt",
    )?;
    tx.commit()?;
    Ok((false, disabled))
}

// #9646: Atomically execute `AgentHalt` for a parked (`WaitingApproval`) or idle/terminal
// #9646: target inside ONE single IMMEDIATE transaction: records `session_halt_requested`,
// #9646: disables unprotected wakes, and when `WaitingApproval` verifies zero active
// #9646: `model_invocations`, clears pending question + error disposition archive, and
// #9646: transitions status -> `Interrupted` (`stop_reason = 'agent_halted'`) WITHOUT ever
// #9646: touching `manager_operator_pause:<sid>` (preserving absent/`false`/`soft`/`hard`/`answer_hold` byte-for-byte).
fn agent_halt_clear_waiting_and_withdraw_wakes(
    store: &rsid_store::store::Store,
    target_id: Uuid,
) -> Result<(bool, usize)> {
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
    let sid = target_id.to_string();
    let status: Option<String> = tx
        .query_row(
            "SELECT status FROM sessions WHERE id = ?1",
            params![&sid],
            |row| row.get(0),
        )
        .optional()?;
    let Some(status) = status else {
        return Err(crate::agent_reads::session_not_found());
    };
    if status.eq_ignore_ascii_case("deleted") {
        return Err(crate::agent_reads::session_not_found());
    }
    let now = rsid_store::store::canonical_timestamp(chrono::Utc::now());
    let halt_key = format!("session_halt_requested:{sid}");

    if status == "WaitingApproval" {
        let active_inv: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM model_invocations WHERE session_id = ?1 AND status IN ('running','cancellation_requested'))",
            params![&sid],
            |row| row.get(0),
        )?;
        if active_inv {
            let detail = "active model invocation exists for waiting session";
            let data = json!({
                "code": "provider_stop_unconfirmed",
                "detail": detail,
                "pause_recorded": false,
                "targets": [{
                    "session_id": target_id,
                    "invocation_id": null,
                    "state": "unknown",
                    "reason": detail,
                }],
            });
            return Err(DaemonError::StructuredRpc {
                rpc_code: INVALID_PARAMS,
                message: format!("provider_stop_unconfirmed: {detail}"),
                data,
            });
        }
        tx.execute(
            "INSERT INTO daemon_settings (key, value, updated_at) VALUES (?1, ?2, ?3) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            params![&halt_key, &now, &now],
        )?;
        let disabled = crate::agent_wakes::disable_unprotected_wakes_in_tx(
            store,
            &tx,
            target_id,
            &now,
            "disabled_by_halt",
        )?;
        tx.execute(
            "UPDATE sessions SET pending_question_json = NULL, updated_at = ?1 \
             WHERE id = ?2 AND pending_question_json IS NOT NULL",
            params![&now, &sid],
        )?;
        tx.execute(
            "UPDATE pending_question_publications SET state = 'cleared', updated_at = ?1 \
             WHERE session_id = ?2 AND state != 'cleared'",
            params![&now, &sid],
        )?;
        let archived_key =
            rsid_store::store::error_disposition::error_disposition_archived_key(target_id);
        tx.execute(
            "DELETE FROM daemon_settings WHERE key = ?1",
            params![archived_key],
        )?;
        tx.execute(
            "UPDATE sessions SET status = 'Interrupted', stop_reason = 'agent_halted', updated_at = ?1 \
             WHERE id = ?2 AND status = 'WaitingApproval'",
            params![&now, &sid],
        )?;
        tx.commit()?;
        return Ok((true, disabled));
    }

    tx.execute(
        "INSERT INTO daemon_settings (key, value, updated_at) VALUES (?1, ?2, ?3) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        params![&halt_key, &now, &now],
    )?;
    let disabled = crate::agent_wakes::disable_unprotected_wakes_in_tx(
        store,
        &tx,
        target_id,
        &now,
        "disabled_by_halt",
    )?;
    tx.commit()?;
    Ok((false, disabled))
}

// #9646: Execute `AgentHalt` for a controlled child or self without ever mutating
// #9646: `OperatorPause`, revoking target's token before SIGINT, disabling armed unprotected
// #9646: wakes, and returning immediately on self-halt without awaiting `slot.settled`.
pub(crate) async fn agent_halt_session(
    daemon: &Arc<Daemon>,
    target_id: Uuid,
    self_halt: bool,
) -> Result<()> {
    use tokio::time::{Instant, timeout_at};
    let deadline = Instant::now() + INTERRUPT_WAIT_CAP;
    let stop = Arc::new(Interrupt {
        session_id: target_id,
        mode: InterruptMode::AgentHalt { self_halt },
        slot: daemon.turns.observe(target_id, false),
        recovery: crate::recovery::preserved(daemon, target_id),
        recorded: Default::default(),
        deadline,
    });
    let work = tokio::spawn({
        let daemon = daemon.clone();
        let stop = stop.clone();
        async move { stop.run(&daemon, false).await }
    });
    match timeout_at(deadline, work).await {
        Ok(Ok(result)) => result,
        _ => Err(stop.unconfirmed()),
    }
}

async fn interrupt_live_session(
    daemon: &Arc<Daemon>,
    session_id: Uuid,
    pause_level: OperatorPause,
    immediate: bool,
) -> Result<()> {
    use tokio::time::{Instant, timeout_at};
    let deadline = Instant::now() + INTERRUPT_WAIT_CAP;
    let stop = Arc::new(Interrupt {
        session_id,
        mode: InterruptMode::Operator(pause_level),
        slot: daemon.turns.observe(session_id, false),
        recovery: crate::recovery::preserved(daemon, session_id),
        recorded: Default::default(),
        deadline,
    });
    // An admitted store write or session reaper must keep its guards even
    // if the RPC runs out of time. Pending gate waits have their own cutoff.
    let work = tokio::spawn({
        let daemon = daemon.clone();
        let stop = stop.clone();
        async move { stop.run(&daemon, immediate).await }
    });
    match timeout_at(deadline, work).await {
        Ok(Ok(result)) => result,
        _ => Err(stop.unconfirmed()),
    }
}

pub(crate) struct Interrupt {
    pub session_id: Uuid,
    mode: InterruptMode,
    slot: Option<Arc<crate::launch::TurnSlot>>,
    recovery: Option<Option<Uuid>>,
    recorded: AtomicU8, // 0 untouched, 1 committing, 2 durable
    deadline: tokio::time::Instant,
}

impl Interrupt {
    pub async fn gate<'a>(
        &self,
        daemon: &'a Daemon,
        left: &mut Duration,
    ) -> Result<tokio::sync::MutexGuard<'a, ()>> {
        let start = tokio::time::Instant::now();
        let end = self.deadline.min(start + *left);
        tokio::select! {
            biased;
            () = tokio::time::sleep_until(end) => Err(self.unconfirmed()),
            guard = daemon.sandboxes.hold_spawns() => {
                if tokio::time::Instant::now() >= end {
                    return Err(self.unconfirmed());
                }
                *left = left.saturating_sub(start.elapsed());
                Ok(guard)
            }
        }
    }

    pub async fn pause(&self, daemon: &Daemon) -> Result<()> {
        let store = tokio::time::timeout_at(self.deadline, daemon.store.lock())
            .await
            .map_err(|_| self.unconfirmed())?;
        if tokio::time::Instant::now() >= self.deadline {
            return Err(self.unconfirmed());
        }
        self.recorded.store(1, Ordering::Release);
        let write_result = match self.mode {
            // #9661: Record operator interrupt + OperatorPause AND withdraw armed unprotected wakes atomically.
            InterruptMode::Operator(pause_level) => tokio::task::block_in_place(|| {
                record_operator_interrupt_and_withdraw_wakes(&store, self.session_id, pause_level)
            }),
            // #9646: Record halt intent and disable unprotected wakes without touching OperatorPause.
            InterruptMode::AgentHalt { .. } => tokio::task::block_in_place(|| {
                record_agent_halt_and_withdraw_wakes(&store, self.session_id)
            }),
        };
        let disabled_wakes =
            write_result.inspect_err(|_| self.recorded.store(0, Ordering::Release))?;
        self.recorded.store(2, Ordering::Release);
        drop(store);
        if disabled_wakes > 0 {
            daemon.notify_operator_messages();
        }
        Ok(())
    }

    fn invocation(&self) -> Option<Uuid> {
        self.recovery
            .unwrap_or_else(|| self.slot.as_ref()?.invocation_id.get().copied())
    }

    fn unconfirmed(&self) -> DaemonError {
        let idle = self.slot.is_none() && self.recovery.is_none();
        let missed = "Interrupt timed out. The operator pause was not recorded";
        let code = "provider_stop_unconfirmed";
        let (code, detail, recorded) = match self.recorded.load(Ordering::Acquire) {
            0 if idle => ("session_not_running", missed, Some(false)),
            0 => ("interrupt_gate_timeout", missed, Some(false)),
            1 => (code, "Pause write still pending. Stop unconfirmed", None),
            _ => (code, "Pause recorded. Stop unconfirmed", Some(true)),
        };
        DaemonError::StructuredRpc {
            rpc_code: INVALID_PARAMS,
            message: format!("{code}: {detail}"),
            data: json!({"code":code,"detail":detail,"pause_recorded":recorded,
                "targets":[{"session_id":self.session_id,"invocation_id":self.invocation(),
                    "state":"unknown","reason":detail}]}),
        }
    }

    async fn within<T>(&self, f: impl std::future::Future<Output = T>) -> Result<T> {
        tokio::time::timeout_at(self.deadline, f)
            .await
            .map_err(|_| self.unconfirmed())
    }
    async fn recover(&self, d: &Arc<Daemon>, exp: Option<Uuid>, left: &mut Duration) -> Result<()> {
        crate::recovery::try_recover_preserved_session(d, self, exp, left).await?;
        self.confirm_clear(d, exp).await
    }
    async fn clear_parked(
        &self,
        d: &Arc<Daemon>,
        g: tokio::sync::MutexGuard<'_, ()>,
    ) -> Result<bool> {
        let sid = self.session_id;
        if crate::recovery::preserved(d, sid).is_some() {
            return Err(self.unconfirmed());
        }
        let Some(_res) = crate::launch::Turns::reserve(d, sid, d.shutdown.child_token()) else {
            return Err(refusal("session_turn_active", "turn started concurrently"));
        };
        self.within(d.persistence.barrier()).await??;
        let store = self.within(d.store.lock()).await?;
        if tokio::time::Instant::now() >= self.deadline {
            return Err(self.unconfirmed());
        }
        let (ok, disabled_wakes) = match self.mode {
            // #9661: Atomically clear `WaitingApproval` (if parked) and withdraw armed unprotected wakes.
            InterruptMode::Operator(pause_level) => tokio::task::block_in_place(|| {
                operator_interrupt_clear_waiting_and_withdraw_wakes(&store, sid, pause_level)
            })?,
            // #9646: Atomically clear `WaitingApproval` (if parked) and withdraw armed unprotected
            // #9646: wakes inside ONE single IMMEDIATE transaction WITHOUT mutating `manager_operator_pause:<sid>`.
            InterruptMode::AgentHalt { .. } => tokio::task::block_in_place(|| {
                agent_halt_clear_waiting_and_withdraw_wakes(&store, sid)
            })?,
        };
        if matches!(self.mode, InterruptMode::AgentHalt { .. }) {
            d.tokens.revoke_session(sid);
        }
        // #9664: Stop any active background Seed jobs owned by the halted/interrupted session.
        let cancelled_jobs = d.jobs.cancel_session_jobs(sid);
        drop((store, _res, g));
        if ok {
            self.recorded.store(2, Ordering::Release);
        }
        if ok || disabled_wakes > 0 || cancelled_jobs > 0 {
            d.notify_operator_messages();
        }
        Ok(ok)
    }

    async fn run(&self, daemon: &Arc<Daemon>, immediate: bool) -> Result<()> {
        let session_id = self.session_id;
        let mut left = Duration::from_secs(2);
        if let Some(expected) = self.recovery {
            return self.recover(daemon, expected, &mut left).await;
        }
        let mut gate = self.gate(daemon, &mut left).await;
        // FU5 can bypass G only once spawn and attach are irrevocable. Pin
        // final commit while rechecking the exact slot, pausing and cancelling.
        let live_slot;
        let slot = if let Some(slot) = &self.slot {
            slot
        } else {
            let g = gate?;
            if let Some(expected) = crate::recovery::preserved(daemon, session_id) {
                drop(g);
                return self.recover(daemon, expected, &mut left).await;
            }
            if let Some(live) = daemon.turns.observe(session_id, false) {
                gate = Ok(g);
                live_slot = live;
                &live_slot
            } else if self.clear_parked(daemon, g).await? {
                return Ok(());
            } else {
                return Err(refusal(
                    "session_not_running",
                    format!("session {session_id} has no running turn to interrupt"),
                ));
            }
        };
        if gate.is_err() && daemon.turns.observe(session_id, true).is_none() {
            return Err(self.unconfirmed());
        }
        let commit = slot.commit.lock().await;
        let current = daemon.turns.observe(session_id, gate.is_err());
        if !current.is_some_and(|s| Arc::ptr_eq(&s, slot)) {
            drop(commit);
            if self.clear_parked(daemon, gate?).await? {
                return Ok(());
            }
            return Err(refusal("session_not_running", "turn already settled"));
        }
        if let Err(error) = self.pause(daemon).await {
            // A failed FU5 write still owes the caller the no-pause timeout.
            tracing::warn!(%session_id, %error, "operator pause failed");
            return Err(gate.err().map(|_| self.unconfirmed()).unwrap_or(error));
        }
        // #9635: Revoke the session's active token BEFORE signalling SIGINT/SIGKILL to the provider.
        daemon.tokens.revoke_session(session_id);
        // #9664: Stop any active background Seed jobs owned by the halted/interrupted session.
        let _ = daemon.jobs.cancel_session_jobs(session_id);
        daemon.turns.interrupt(session_id, slot, immediate);
        // #9646: On in-turn self-halt return immediately after token revocation + SIGINT dispatch
        // #9646: without awaiting `slot.settled.cancelled()` so MCP/RPC callers never deadlock 15s.
        if matches!(self.mode, InterruptMode::AgentHalt { self_halt: true }) {
            drop(commit);
            drop(gate);
            return Ok(());
        }
        let settled = slot.settled.cancelled();
        drop(commit);
        drop(gate);
        self.within(settled).await?;
        let inv = slot.invocation_id.get().copied();
        self.confirm_clear(daemon, inv).await?;
        let is_wait = move |s: &rsid_store::store::Store| {
            Ok(s.get_session(session_id)?
                .is_some_and(|r| r.status == SessionStatus::WaitingApproval))
        };
        if self.within(daemon.read(is_wait)).await?? {
            let g = self.gate(daemon, &mut left).await?;
            if let Some(expected) = crate::recovery::preserved(daemon, session_id) {
                drop(g);
                return self.recover(daemon, expected, &mut left).await;
            }
            if daemon.turns.observe(session_id, false).is_some() {
                return Err(self.unconfirmed());
            }
            let _ = self.clear_parked(daemon, g).await?;
            self.confirm_clear(daemon, inv).await?;
        }
        Ok(())
    }

    async fn confirm_clear(&self, daemon: &Daemon, inv: Option<Uuid>) -> Result<()> {
        use rsi_common::model_control::ModelInvocationStatus::{Cancelled, Completed, Failed};
        let session_id = self.session_id;
        if crate::recovery::preserved(daemon, session_id).is_some()
            || daemon.shutdown.is_cancelled()
        {
            return Err(self.unconfirmed());
        }
        let Some(id) = inv.or_else(|| self.invocation()) else {
            return Ok(());
        };
        let row = daemon
            .read(move |s| s.load_model_invocation_record(id))
            .await;
        let clear = matches!(row, Ok(Some(r)) if r.owner.session_id == Some(session_id)
            && matches!(r.status, Completed | Failed | Cancelled));
        clear.then_some(()).ok_or_else(|| self.unconfirmed())
    }
}

/// Background dispatcher for queued operator messages (#9522 outcome 1 & W3).
///
/// Event-driven via `daemon.operator_messages_notify` (fired on
/// `QueueOperatorMessage` for an idle session, `UpdateDaemonConfig`,
/// `WithdrawOperatorMessage` of an `uncertain` row, every turn settlement,
/// `ContinueSession`, and once at startup after recovery) with a short
/// fallback tick and exponential per-session backoff for transient pre-spawn
/// refusals (cleared immediately on `UpdateDaemonConfig`).
pub async fn run_operator_message_dispatcher(daemon: Arc<Daemon>) {
    let mut backoff: HashMap<Uuid, (Instant, u32)> = HashMap::new();
    let mut config_rx = daemon.config_watch.subscribe();
    loop {
        if daemon.shutdown.is_cancelled() {
            break;
        }
        // #9661: Blocker 1 — Run ordinary queued mail dispatch BEFORE evaluating due Seed wakes
        // #9661: so eligible queued child mail claims its turn before parent `on_terminal` watches
        // #9661: evaluate; if wakes fire, dispatch again in the same pass so idle wakes start immediately.
        if let Err(error) = dispatch_operator_messages_once(&daemon, &mut backoff).await {
            tracing::warn!(%error, "operator message dispatch pass failed");
        }
        let wake_pass = match crate::agent_wakes::evaluate_due_wakes_once(&daemon).await {
            Ok(pass) => pass,
            Err(error) => {
                tracing::warn!(%error, "seed wakes evaluation pass failed");
                crate::agent_wakes::WakeEvalPass {
                    sleep_for: crate::agent_wakes::WAKE_RUNNER_MAX_TICK,
                    fired_any: false,
                    has_more: false,
                }
            }
        };
        if wake_pass.fired_any
            && let Err(error) = dispatch_operator_messages_once(&daemon, &mut backoff).await
        {
            tracing::warn!(%error, "post-wake operator message dispatch pass failed");
        }
        if wake_pass.has_more {
            daemon.notify_operator_messages();
        }
        let next_tick = DISPATCH_FALLBACK_TICK.min(wake_pass.sleep_for);
        tokio::select! {
            biased;
            () = daemon.shutdown.cancelled() => break,
            changed = config_rx.changed() => {
                if changed.is_ok() {
                    // Config changed (e.g. worker_fs_isolation switched off):
                    // retry deferred sessions immediately on the next pass.
                    backoff.clear();
                }
            }
            () = daemon.operator_messages_notify.notified() => {
                backoff.clear();
            }
            () = tokio::time::sleep(next_tick) => {}
        }
    }
}

/// Claim and start at most one turn per eligible settled, non-paused session
/// that has a queued operator message (bounded per pass).
pub async fn dispatch_operator_messages_once(
    daemon: &Arc<Daemon>,
    backoff: &mut HashMap<Uuid, (Instant, u32)>,
) -> Result<usize> {
    if daemon.shutdown.is_cancelled() {
        return Ok(0);
    }
    // #9655: Retry any boundary-claimed rows whose earlier `uncertain` settlement failed
    // #9655: (surviving `TurnSlot` release without waiting for daemon restart).
    crate::agent_boundary_mail::drain_deferred_uncertain_mail(daemon).await;
    let now = Instant::now();
    backoff.retain(|_, (until, _)| *until > now);
    let mut dispatched = 0_usize;
    let mut attempted = 0_usize;
    let mut skipped: Vec<Uuid> = backoff.keys().copied().collect();
    skipped.extend(daemon.turns.live_session_ids());
    skipped.extend(crate::recovery::preserved_session_ids(daemon));
    while attempted < 16 {
        if daemon.shutdown.is_cancelled() {
            break;
        }
        let skipped_snapshot = skipped.clone();
        let next = daemon
            .read(move |store| {
                store.next_terminal_operator_message_session_excluding(&skipped_snapshot)
            })
            .await?;
        let Some(session_id) = next else {
            break;
        };
        if daemon.turns.is_live(session_id)
            || crate::recovery::preserved(daemon, session_id).is_some()
        {
            skipped.push(session_id);
            continue;
        }
        // Hold queued messages while an operator pause (from InterruptSession
        // or InterruptSessionNow) is active: the message is neither lost nor
        // auto-dispatched until the operator resumes or sends a new message.
        let paused = daemon
            .read(move |store| Ok(store.get_operator_pause(session_id)? != OperatorPause::None))
            .await?;
        if paused {
            skipped.push(session_id);
            continue;
        }
        let claimed = daemon
            .write(move |store| -> Result<Option<(_, bool)>> {
                let Some(message) = store.claim_operator_message(session_id)? else {
                    return Ok(None);
                };
                // #9661: Round-3 EC1 — Detect proven daemon-fired Seed wake envelopes
                // #9661: (`seed_wake_fire:*` + unforgeable `seed_wake_msg:<id>` provenance)
                // #9661: so legacy pre-L31 operator mail keeps normal operator delivery.
                let is_seed_wake: bool = store
                    .conn
                    .query_row(
                        "SELECT m.idempotency_key GLOB 'seed_wake_fire:*' \
                                AND EXISTS ( \
                                    SELECT 1 FROM main.daemon_settings ds \
                                    WHERE ds.key = 'seed_wake_msg:' || m.id \
                                ) \
                         FROM main.operator_messages m WHERE m.id = ?1",
                        params![message.id.to_string()],
                        |row| row.get(0),
                    )
                    .optional()?
                    .unwrap_or(false)
                    && matches!(
                        rsi_common::daemon_message::daemon_message_source(&message.content),
                        Some(
                            crate::agent_wakes::SEED_WAKE_SOURCE_RESUME
                                | crate::agent_wakes::SEED_WAKE_SOURCE_TERMINAL
                        )
                    );
                Ok(Some((message, is_seed_wake)))
            })
            .await?;
        let Some((message, is_seed_wake)) = claimed else {
            skipped.push(session_id);
            continue;
        };
        attempted += 1;
        let message_id = message.id;
        let msg_session_id = message.session_id;
        let delivered_content = if is_seed_wake {
            message.content
        } else {
            message.into_delivered_content()
        };
        let claimed_message = crate::launch::ClaimedOperatorMessage {
            id: message_id,
            session_id: msg_session_id,
            delivered_content,
        };
        match crate::launch::start_queued_operator_message_turn(daemon, claimed_message).await {
            QueuedMessageDispatchOutcome::Started => {
                backoff.remove(&session_id);
                dispatched += 1;
            }
            QueuedMessageDispatchOutcome::PermanentUndeliverable(reason) => {
                tracing::warn!(
                    %session_id,
                    %message_id,
                    %reason,
                    "retiring queued operator message as undeliverable (session cannot accept follow-ups)"
                );
                let _ = daemon
                    .write(move |store| {
                        store.mark_operator_message_undeliverable(message_id, &reason)
                    })
                    .await;
                backoff.remove(&session_id);
            }
            QueuedMessageDispatchOutcome::PreSpawnDeferred(reason) => {
                let attempts = backoff
                    .get(&session_id)
                    .map_or(0, |(_, n)| *n)
                    .saturating_add(1);
                let delay = TRANSIENT_RETRY_BASE
                    .saturating_mul(
                        1_u32
                            .checked_shl(attempts.saturating_sub(1).min(4))
                            .unwrap_or(16),
                    )
                    .min(TRANSIENT_RETRY_MAX);
                if attempts == 1 {
                    tracing::warn!(
                        %session_id,
                        %message_id,
                        %reason,
                        retry_in_secs = delay.as_secs(),
                        "queued operator message deferred before spawn (returned to queued)"
                    );
                } else {
                    tracing::debug!(
                        %session_id,
                        %message_id,
                        %reason,
                        attempts,
                        retry_in_secs = delay.as_secs(),
                        "queued operator message still deferred before spawn"
                    );
                }
                backoff.insert(session_id, (Instant::now() + delay, attempts));
                skipped.push(session_id);
            }
            QueuedMessageDispatchOutcome::PostSpawnUncertain(reason) => {
                tracing::warn!(
                    %session_id,
                    %message_id,
                    %reason,
                    "queued operator message failed after effect boundary; settling uncertain (operator may dismiss via WithdrawOperatorMessage)"
                );
                let _ = daemon
                    .write(move |store| store.mark_operator_message_uncertain(message_id))
                    .await;
                skipped.push(session_id);
            }
        }
    }
    Ok(dispatched)
}

// Outcome 7 / Part 6 (F8): durable ContinueSession idempotency keys

pub fn continue_query_fingerprint(session_id: Uuid, query: &str) -> String {
    let session = session_id.to_string();
    hash_request_fingerprint(&["continue_session", &session, query])
}

pub async fn check_durable_continue_key(
    daemon: &Arc<Daemon>,
    session_id: Uuid,
    key: &str,
    fingerprint: &str,
) -> Result<Option<Uuid>> {
    let (k, fp) = (key.to_string(), fingerprint.to_string());
    daemon
        .read(move |s| s.check_durable_continue_key(session_id, &k, &fp))
        .await
}
