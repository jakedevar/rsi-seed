// #9655: S6c mid-turn tool-boundary mail delivery (`ClaimBoundaryMail` & `ConfirmBoundaryMail`)
// #9655: in `seedd`. Enforces strict R2 self-only live-invocation authority, non-operator
// #9655: attribution on `AgentSendMessage` rows (preserving `is_daemon_notice()` in transcripts),
// #9655: exhaustive live-bearer redaction across wire and SQLite persistence, pause and
// #9655: pending-question holds inside `IMMEDIATE` transactions, sequence-safe coordination with
// #9655: `launch.rs`'s live turn loop, post-commit cancellation-safe `ClaimReplyGuard` handoff,
// #9655: commit-before-remove settlement with bounded `SQLITE_BUSY` retry, and post-revoke
// #9655: settlement of all remaining claims to `uncertain`.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use chrono::Utc;
use rsi_common::daemon_message::{AGENT_MESSAGE_SOURCE, daemon_message_source};
use rsi_common::rpc::INVALID_PARAMS;
use rsi_common::seed_verbs::{
    parse_claim_boundary_mail_request, parse_confirm_boundary_mail_request,
};
use rsi_common::session_token_redaction::{
    redact_session_tokens_exhaustive, redact_session_tokens_in_json_exhaustive,
};
use rsi_common::types::{ConversationEvent, EventType, OPERATOR_EVENT_SOURCE, Role};
use rsid_core::error::{DaemonError, Result};
use rsid_store::store::{OperatorMessageOrigin, Store, canonical_timestamp};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::agent_reads::parse_canonical_uuid;
use crate::daemon::Daemon;

// #9655: Matches `rsid_store::store::operator_messages::SATELLITE_RELAY_KEY_PREFIX`.
const SATELLITE_RELAY_KEY_PREFIX: &str = "satellite-relay:";

// #9655: Matches `rsid_store::store::operator_messages::STALE_AFTER_SECS`.
const STALE_AFTER_SECS: i64 = 3600;

// #9655: Bounded retry attempts for transient `SQLITE_BUSY` / `SQLITE_LOCKED` contention
// #9655: (on top of SQLite's connection `PRAGMA busy_timeout=10000`).
const SQLITE_BUSY_MAX_ATTEMPTS: usize = 2;

// #9655: Structured `INVALID_PARAMS` refusal with stable `data.code`.
fn structured_refusal(code: &'static str, detail: impl Into<String>) -> DaemonError {
    let detail = detail.into();
    DaemonError::StructuredRpc {
        rpc_code: INVALID_PARAMS,
        message: format!("{code}: {detail}"),
        data: json!({ "code": code, "detail": detail }),
    }
}

// #9655: True when a `DaemonError` represents transient SQLite lock contention.
fn is_sqlite_busy_or_locked(error: &DaemonError) -> bool {
    matches!(
        error,
        DaemonError::Database(rusqlite::Error::SqliteFailure(err, _))
            if matches!(
                err.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
    )
}

// #9655: Execute one `TransactionBehavior::Immediate` SQLite unit of work with bounded retry
// #9655: on `SQLITE_BUSY` / `SQLITE_LOCKED`; propagates non-retryable errors immediately.
fn run_immediate_tx_with_busy_retry<T>(
    store: &Store,
    mut op: impl FnMut(&Transaction<'_>) -> Result<T>,
) -> Result<T> {
    let mut backoff_ms = 10_u64;
    for attempt in 0..SQLITE_BUSY_MAX_ATTEMPTS {
        let attempt_res = (|| -> Result<T> {
            let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
            let out = op(&tx)?;
            tx.commit()?;
            Ok(out)
        })();
        match attempt_res {
            Ok(out) => return Ok(out),
            Err(err)
                if attempt + 1 < SQLITE_BUSY_MAX_ATTEMPTS && is_sqlite_busy_or_locked(&err) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(backoff_ms));
                backoff_ms = (backoff_ms * 2).min(160);
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!("bounded retry loop always returns on the final attempt")
}

// #9655: True iff `(session_id, invocation_id)` still holds the live token, `sessions.status`
// #9655: is `Running`, `sessions.model_invocation_id == Some(invocation_id)`,
// #9655: `pending_question_json IS NULL`, and `manager_operator_pause:<session_id>` is absent/`false`.
fn check_turn_boundary_eligible_tx(
    tokens: &crate::tokens::TokenRegistry,
    tx: &Transaction<'_>,
    session_id: Uuid,
    invocation_id: Uuid,
) -> Result<bool> {
    if !tokens.is_invocation_active(session_id, invocation_id) {
        return Ok(false);
    }
    let row: Option<(String, Option<String>, Option<String>)> = tx
        .query_row(
            "SELECT status, model_invocation_id, pending_question_json \
             FROM sessions WHERE id = ?1",
            params![session_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((status_str, model_inv_str, pending_question_json)) = row else {
        return Ok(false);
    };
    let live_inv = model_inv_str.as_deref().and_then(parse_canonical_uuid);
    if !status_str.eq_ignore_ascii_case("running")
        || live_inv != Some(invocation_id)
        || pending_question_json.is_some()
    {
        return Ok(false);
    }
    let pause_val: Option<String> = tx
        .query_row(
            "SELECT value FROM daemon_settings WHERE key = ?1",
            params![format!("manager_operator_pause:{session_id}")],
            |row| row.get(0),
        )
        .optional()?;
    if pause_val.is_some_and(|v| v != "false") {
        return Ok(false);
    }
    Ok(true)
}

// #9655: Outbound wire item returned by `ClaimBoundaryMail` inside `{"messages": [...]}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct BoundaryMail {
    message_id: Uuid,
    sender_role: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    sender_session_id: Option<Uuid>,
    queued_relay: bool,
    text: String,
}

// #9655: Outcome returned by the live turn loop after settling one `ConfirmBoundaryMail` batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfirmOutcome {
    pub confirmed_ids: Vec<Uuid>,
    pub ignored_ids: Vec<Uuid>,
}

// #9655: One confirmed-boundary delivery request queued for `run_turn`'s monotonic `sequence`.
pub(crate) struct PendingConfirm {
    pub message_ids: Vec<Uuid>,
    pub respond_to: oneshot::Sender<Result<ConfirmOutcome>>,
}

// #9655: Two-phase claim ownership inside `BoundaryMailState`: a committed `effect_possible`
// #9655: claim starts in `WritingReply` (owned by `ClaimReplyGuard` and turn-end settlement,
// #9655: NOT confirmable) and promotes to `Confirmable` ONLY once `server.rs` completes
// #9655: `writer.write_all` + `writer.flush` with `response.error.is_none()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClaimPhase {
    WritingReply,
    Confirmable,
}

#[derive(Default)]
struct BoundaryMailInner {
    // #9655: Set once `run_turn` exits its stream loop and releases live-turn boundary ownership.
    closed: bool,
    // #9655: Message IDs claimed during this turn invocation keyed to their phase; removed ONLY
    // #9655: after SQLite commits `delivered`/`uncertain` or confirms the row already settled.
    claimed: HashMap<Uuid, ClaimPhase>,
    // #9655: FIFO queue of confirmed batches awaiting monotonic `sequence += 1` delivery in `run_turn`.
    pending_confirms: VecDeque<PendingConfirm>,
}

// #9655: Per-turn coordination state embedded on `TurnSlot` (pure leaf mutex; never acquires store lock).
#[derive(Default)]
pub(crate) struct BoundaryMailState {
    inner: std::sync::Mutex<BoundaryMailInner>,
    pub(crate) confirm_notify: tokio::sync::Notify,
}

impl BoundaryMailState {
    fn lock_inner(&self) -> std::sync::MutexGuard<'_, BoundaryMailInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    // #9655: True once `run_turn` has closed live boundary-mail delivery for this slot.
    pub(crate) fn is_closed(&self) -> bool {
        self.lock_inner().closed
    }

    // #9655: Register a committed `effect_possible` claim in `WritingReply` iff the turn loop
    // #9655: has not closed yet (owned by turn-end settlement, but refused by `ConfirmBoundaryMail`
    // #9655: until `ClaimReplyGuard::mark_flushed` promotes it to `Confirmable`).
    pub(crate) fn register_writing_if_open(&self, message_id: Uuid) -> bool {
        let mut inner = self.lock_inner();
        if inner.closed {
            return false;
        }
        inner.claimed.insert(message_id, ClaimPhase::WritingReply);
        true
    }

    // #9655: Atomically promote flushed `WritingReply` claims to `Confirmable` while slot is open.
    pub(crate) fn promote_to_confirmable(&self, message_ids: &[Uuid]) -> bool {
        let mut inner = self.lock_inner();
        if inner.closed {
            return false;
        }
        for id in message_ids {
            if let Some(phase) = inner.claimed.get_mut(id)
                && *phase == ClaimPhase::WritingReply
            {
                *phase = ClaimPhase::Confirmable;
            }
        }
        true
    }

    // #9655: True ONLY when `message_id` is tracked in `ClaimPhase::Confirmable` (skips `WritingReply`).
    pub(crate) fn is_confirmable(&self, message_id: Uuid) -> bool {
        self.lock_inner().claimed.get(&message_id) == Some(&ClaimPhase::Confirmable)
    }

    // #9655: Remove one `message_id` ONLY after its SQLite settlement transaction has committed.
    pub(crate) fn remove_claimed_one(&self, message_id: Uuid) -> bool {
        self.lock_inner().claimed.remove(&message_id).is_some()
    }

    // #9655: Enqueue a confirmed batch for `run_turn` to settle with monotonic `sequence += 1`.
    pub(crate) fn enqueue_confirm(
        &self,
        message_ids: Vec<Uuid>,
    ) -> Option<oneshot::Receiver<Result<ConfirmOutcome>>> {
        let rx = {
            let mut inner = self.lock_inner();
            if inner.closed {
                return None;
            }
            let (tx, rx) = oneshot::channel();
            inner.pending_confirms.push_back(PendingConfirm {
                message_ids,
                respond_to: tx,
            });
            rx
        };
        self.confirm_notify.notify_one();
        Some(rx)
    }

    // #9655: Drain queued confirms for `run_turn` without holding the mutex across store writes.
    pub(crate) fn drain_pending_confirms(&self) -> Vec<PendingConfirm> {
        self.lock_inner().pending_confirms.drain(..).collect()
    }

    // #9655: Atomically close the slot at stream-loop exit, draining queued confirms and
    // #9655: returning a sorted snapshot of ALL remaining claimed IDs (`WritingReply` + `Confirmable`)
    // #9655: WITHOUT clearing `claimed` before SQLite settlement commits.
    pub(crate) fn close_for_settlement(&self) -> (Vec<PendingConfirm>, Vec<Uuid>) {
        let mut inner = self.lock_inner();
        inner.closed = true;
        let pending = inner.pending_confirms.drain(..).collect();
        let mut claimed: Vec<Uuid> = inner.claimed.keys().copied().collect();
        claimed.sort();
        (pending, claimed)
    }
}

// #9655: Shared handoff state between `claim_boundary_mail`'s blocking SQLite commit and
// #9655: `server.rs`'s reply flush, eliminating the post-commit timeout/cancellation race.
#[derive(Default)]
pub(crate) struct ClaimReplyHandoff {
    abandoned: bool,
    claimed_ids: Vec<Uuid>,
}

// #9655: RAII guard created in `server.rs` before calling `agent::handle` and disarmed ONLY
// #9655: after the JSON-RPC response is written and flushed to the peer Unix socket with no
// #9655: error. Any timeout, cancellation, error, or broken pipe marks `abandoned = true` and
// #9655: immediately settles claimed `effect_possible` IDs to `uncertain`.
pub(crate) struct ClaimReplyGuard {
    daemon: Arc<Daemon>,
    session_id: Uuid,
    invocation_id: Uuid,
    handoff: Arc<std::sync::Mutex<ClaimReplyHandoff>>,
    armed: bool,
}

impl ClaimReplyGuard {
    pub(crate) fn new(daemon: Arc<Daemon>, session_id: Uuid, invocation_id: Uuid) -> Self {
        Self {
            daemon,
            session_id,
            invocation_id,
            handoff: Arc::new(std::sync::Mutex::new(ClaimReplyHandoff::default())),
            armed: true,
        }
    }

    pub(crate) fn handoff(&self) -> Arc<std::sync::Mutex<ClaimReplyHandoff>> {
        Arc::clone(&self.handoff)
    }

    // #9655: Call ONLY after `writer.write_all` + `writer.flush` succeeded with
    // #9655: `response.error.is_none()`. Atomically disarms abandonment and promotes claimed
    // #9655: entries from `WritingReply` to `Confirmable` on the matching open `TurnSlot`.
    pub(crate) fn mark_flushed(mut self) {
        self.armed = false;
        let claimed_ids = {
            let mut state = self
                .handoff
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.abandoned {
                return;
            }
            std::mem::take(&mut state.claimed_ids)
        };
        if !claimed_ids.is_empty()
            && let Some(slot) = self.daemon.turns.observe(self.session_id, false)
            && slot.invocation_id.get() == Some(&self.invocation_id)
        {
            let _ = slot.boundary_mail.promote_to_confirmable(&claimed_ids);
        }
    }

    fn abandon_and_take_claimed(&mut self) -> Vec<Uuid> {
        self.armed = false;
        let mut state = self
            .handoff
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.abandoned = true;
        std::mem::take(&mut state.claimed_ids)
    }

    // #9655: Mark abandoned and await immediate `uncertain` settlement inline on error/write failure.
    pub(crate) async fn abort_and_settle(mut self) {
        let claimed_ids = self.abandon_and_take_claimed();
        if !claimed_ids.is_empty() {
            settle_failed_claim_write(
                &self.daemon,
                self.session_id,
                self.invocation_id,
                claimed_ids,
            )
            .await;
        }
    }
}

impl Drop for ClaimReplyGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let claimed_ids = self.abandon_and_take_claimed();
        if !claimed_ids.is_empty()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let daemon = Arc::clone(&self.daemon);
            let session_id = self.session_id;
            let invocation_id = self.invocation_id;
            handle.spawn(async move {
                settle_failed_claim_write(&daemon, session_id, invocation_id, claimed_ids).await;
            });
        }
    }
}

// #9655: Format relative age matching `rsid_store::store::operator_messages::format_age`.
fn format_age(seconds: i64) -> String {
    let seconds = seconds.max(0);
    let (days, hours, minutes) = (
        seconds / 86_400,
        seconds % 86_400 / 3600,
        seconds % 3600 / 60,
    );
    match (days, hours) {
        (0, 0) => format!("{minutes}m"),
        (0, _) => format!("{hours}h {minutes}m"),
        _ => format!("{days}d {hours}h"),
    }
}

// #9655: Delivery timestamp/staleness banner matching `operator_messages::delivery_header`.
fn delivery_header(
    created_at: &str,
    receiver_created_at: Option<&str>,
    now: chrono::DateTime<Utc>,
) -> String {
    let parse = |raw: &str| {
        chrono::DateTime::parse_from_rfc3339(raw)
            .ok()
            .map(|value| value.with_timezone(&Utc))
    };
    let Some(written) = parse(created_at) else {
        return format!("[message written {created_at}]");
    };
    let age = (now - written).num_seconds();
    let predates_receiver = receiver_created_at
        .and_then(parse)
        .is_some_and(|receiver| written < receiver);
    if age <= STALE_AFTER_SECS && !predates_receiver {
        return format!("[message written {created_at}]");
    }
    let before = if predates_receiver {
        ", before this session existed"
    } else {
        ""
    };
    format!(
        "[STALE message: written {created_at}, {} ago{before}. It is history, not a live instruction: confirm with the operator before acting on it.]",
        format_age(age)
    )
}

// #9655: Extract a valid non-nil sender session UUID from an `<rsid-daemon-message
// #9655: source="agent-message" ...>` opening tag (`from_session_id="..."` or `from="..."`).
fn extract_envelope_sender_session_id(content: &str) -> Option<Uuid> {
    if daemon_message_source(content) != Some(AGENT_MESSAGE_SOURCE) {
        return None;
    }
    let trimmed = content.trim_start();
    let opening = &trimmed[..trimmed.find('>')?];
    for attr in ["from_session_id=\"", "from=\""] {
        let mut search_from = 0;
        while let Some(rel) = opening[search_from..].find(attr) {
            let pos = search_from + rel;
            let boundary_ok = pos > 0 && opening.as_bytes()[pos - 1].is_ascii_whitespace();
            let val_start = pos + attr.len();
            if boundary_ok && let Some(end_rel) = opening[val_start..].find('"') {
                let raw = &opening[val_start..val_start + end_rel];
                if let Ok(uuid) = Uuid::parse_str(raw)
                    && !uuid.is_nil()
                {
                    return Some(uuid);
                }
            }
            search_from = val_start;
        }
    }
    None
}

// #9655: Row fields queried directly from `operator_messages` + `satellite_inbound_attempts`
// #9655: inside an `IMMEDIATE` transaction without naming crate-private `OperatorMessage`.
struct BoundaryRow {
    id: Uuid,
    origin: OperatorMessageOrigin,
    // #9661: Preserve `idempotency_key` and unforgeable `seed_wake_msg:<id>` provenance.
    idempotency_key: String,
    proven_seed_wake: bool,
    content: String,
    original_content: String,
    created_at: String,
    receiver_created_at: Option<String>,
}

// #9661: Return the daemon notice source (`"scheduled-wake"` | `"terminal-watch"`) when a row
// #9661: carries unforgeable `seed_wake_msg:<id>` provenance + `seed_wake_fire:*` + intact envelope.
fn seed_wake_notice_source(
    proven_seed_wake: bool,
    idempotency_key: &str,
    content: &str,
    original_content: &str,
) -> Option<&'static str> {
    if !proven_seed_wake
        || !idempotency_key.starts_with(crate::agent_wakes::SEED_WAKE_FIRE_KEY_PREFIX)
    {
        return None;
    }
    match (
        daemon_message_source(original_content),
        daemon_message_source(content),
    ) {
        (
            Some(crate::agent_wakes::SEED_WAKE_SOURCE_RESUME),
            Some(crate::agent_wakes::SEED_WAKE_SOURCE_RESUME),
        ) => Some(crate::agent_wakes::SEED_WAKE_SOURCE_RESUME),
        (
            Some(crate::agent_wakes::SEED_WAKE_SOURCE_TERMINAL),
            Some(crate::agent_wakes::SEED_WAKE_SOURCE_TERMINAL),
        ) => Some(crate::agent_wakes::SEED_WAKE_SOURCE_TERMINAL),
        _ => None,
    }
}

// #9655: Load one `operator_messages` row owned by `session_id` in `expected_state`, computing
// #9655: `OperatorMessageOrigin` with the exact relay/envelope rules of `operator_messages.rs`.
fn load_boundary_row_tx(
    tx: &Transaction<'_>,
    session_id: Uuid,
    message_id: Uuid,
    expected_state: &str,
) -> Result<Option<BoundaryRow>> {
    type RawRow = (
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        bool,
    );
    let raw: Option<RawRow> = tx
        .query_row(
            "SELECT \
                 operator_messages.content, \
                 operator_messages.original_content, \
                 operator_messages.created_at, \
                 operator_messages.idempotency_key, \
                 relay.sender_session_id, \
                 relay.hub_installation_id, \
                 (SELECT s.created_at FROM sessions s WHERE s.id = operator_messages.session_id), \
                 EXISTS ( \
                     SELECT 1 FROM main.daemon_settings ds \
                     WHERE ds.key = 'seed_wake_msg:' || operator_messages.id \
                 ) \
             FROM operator_messages \
             LEFT JOIN satellite_inbound_attempts relay \
               ON relay.message_id = CASE \
                   WHEN operator_messages.idempotency_key GLOB 'satellite-relay:*' \
                       THEN substr(operator_messages.idempotency_key, length('satellite-relay:') + 1) \
                   ELSE operator_messages.idempotency_key \
               END \
             WHERE operator_messages.id = ?1 \
               AND operator_messages.session_id = ?2 \
               AND operator_messages.state = ?3",
            params![message_id.to_string(), session_id.to_string(), expected_state],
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
        )
        .optional()?;
    let Some((
        content,
        original_content,
        created_at,
        idempotency_key,
        relay_sender,
        relay_hub,
        receiver_created_at,
        proven_seed_wake,
    )) = raw
    else {
        return Ok(None);
    };
    let relay_key = idempotency_key.starts_with(SATELLITE_RELAY_KEY_PREFIX);
    let agent_envelope = daemon_message_source(&original_content) == Some(AGENT_MESSAGE_SOURCE);
    let origin = if relay_key || agent_envelope {
        match (
            relay_sender.and_then(|id| id.parse().ok()),
            relay_hub.and_then(|id| id.parse().ok()),
        ) {
            (Some(sender_session_id), Some(hub_installation_id)) => {
                OperatorMessageOrigin::SatelliteRelay {
                    sender_session_id,
                    hub_installation_id,
                }
            }
            _ => OperatorMessageOrigin::Unknown,
        }
    } else {
        OperatorMessageOrigin::Operator
    };
    Ok(Some(BoundaryRow {
        id: message_id,
        origin,
        idempotency_key,
        proven_seed_wake,
        content,
        original_content,
        created_at,
        receiver_created_at,
    }))
}

// #9655: Map a claimed boundary row to an outbound `BoundaryMail`, preserving strict
// #9655: non-operator attribution for `AgentSendMessage` / relay rows and redacting all bearers.
fn classify_boundary_mail(row: BoundaryRow) -> BoundaryMail {
    let message_id = row.id;
    let now = Utc::now();
    // #9661: Deliver proven daemon-fired Seed wakes (`terminal-watch` / `scheduled-wake`) at tool
    // #9661: boundaries with `sender_role: "daemon"` and intact `<rsid-daemon-message>` framing.
    if seed_wake_notice_source(
        row.proven_seed_wake,
        &row.idempotency_key,
        &row.content,
        &row.original_content,
    )
    .is_some()
    {
        return BoundaryMail {
            message_id,
            sender_role: "daemon",
            sender_session_id: None,
            queued_relay: true,
            text: redact_session_tokens_exhaustive(&row.content).into_owned(),
        };
    }
    let (sender_role, sender_session_id, queued_relay, raw_text) = match row.origin {
        OperatorMessageOrigin::Operator => {
            let header = delivery_header(&row.created_at, row.receiver_created_at.as_deref(), now);
            (
                "operator",
                None,
                false,
                format!("{header}\n{}", row.content),
            )
        }
        OperatorMessageOrigin::SatelliteRelay {
            sender_session_id,
            hub_installation_id,
        } => {
            let text = if row.content == row.original_content {
                row.content
            } else {
                let header =
                    delivery_header(&row.created_at, row.receiver_created_at.as_deref(), now);
                format!(
                    "{header}\n[message from hub manager (session {sender_session_id}, hub installation {hub_installation_id})]\n{}",
                    row.content
                )
            };
            ("agent", Some(sender_session_id), true, text)
        }
        OperatorMessageOrigin::Unknown => {
            // #9655: Non-operator rows (including S6b `AgentSendMessage` `<rsid-daemon-message
            // #9655: source="agent-message" ...>`) ALWAYS render as `sender_role: "agent"`,
            // #9655: `queued_relay: true`, NEVER `"operator"`.
            let sender_session_id = extract_envelope_sender_session_id(&row.content);
            let intact_agent_envelope =
                daemon_message_source(&row.content) == Some(AGENT_MESSAGE_SOURCE);
            let text = if intact_agent_envelope {
                row.content
            } else {
                let header =
                    delivery_header(&row.created_at, row.receiver_created_at.as_deref(), now);
                format!(
                    "{header}\n[message from an unknown sender]\n{}",
                    row.content
                )
            };
            ("agent", sender_session_id, true, text)
        }
    };
    let text = redact_session_tokens_exhaustive(&raw_text).into_owned();
    BoundaryMail {
        message_id,
        sender_role,
        sender_session_id,
        queued_relay,
        text,
    }
}

// #9655: Build persisted `conversation_events` content and metadata for a confirmed boundary
// #9655: delivery. Preserves intact `<rsid-daemon-message source="agent-message" ...>` envelopes
// #9655: without any `[message from an unknown sender]` prefix so `ConversationEvent::is_daemon_notice()`
// #9655: remains `true` and TUI renders agent mail as a daemon notice rather than `"You"`.
fn build_transcript_event_payload(
    message_id: Uuid,
    origin: OperatorMessageOrigin,
    proven_seed_wake: bool,
    idempotency_key: &str,
    content: &str,
    original_content: &str,
) -> (String, Value) {
    // #9661: Preserve intact `<rsid-daemon-message source="terminal-watch|scheduled-wake">`
    // #9661: envelopes with matching daemon-notice metadata for proven Seed wake rows so
    // #9661: `is_daemon_notice() == true` and `is_operator_message() == false`.
    if let Some(source) =
        seed_wake_notice_source(proven_seed_wake, idempotency_key, content, original_content)
    {
        return (
            content.to_string(),
            json!({
                "source": source,
                "operator_message_id": message_id,
                "delivery": "tool_boundary",
            }),
        );
    }
    match origin {
        OperatorMessageOrigin::Operator => (
            content.to_string(),
            json!({
                "source": OPERATOR_EVENT_SOURCE,
                "operator_message_id": message_id,
                "delivery": "tool_boundary",
            }),
        ),
        OperatorMessageOrigin::SatelliteRelay {
            sender_session_id,
            hub_installation_id,
        } => {
            let body = if content == original_content {
                content.to_string()
            } else {
                format!(
                    "[message from hub manager (session {sender_session_id}, hub installation {hub_installation_id})]\n{content}"
                )
            };
            (
                body,
                json!({
                    "source": AGENT_MESSAGE_SOURCE,
                    "operator_message_id": message_id,
                    "sender_session_id": sender_session_id,
                    "hub_installation_id": hub_installation_id,
                    "delivery": "tool_boundary",
                }),
            )
        }
        OperatorMessageOrigin::Unknown => {
            let intact_agent_envelope = daemon_message_source(original_content)
                == Some(AGENT_MESSAGE_SOURCE)
                && daemon_message_source(content) == Some(AGENT_MESSAGE_SOURCE);
            if intact_agent_envelope {
                let mut meta = serde_json::Map::new();
                meta.insert("source".to_string(), json!(AGENT_MESSAGE_SOURCE));
                meta.insert("operator_message_id".to_string(), json!(message_id));
                meta.insert("delivery".to_string(), json!("tool_boundary"));
                if let Some(sender_session_id) = extract_envelope_sender_session_id(content) {
                    meta.insert("sender_session_id".to_string(), json!(sender_session_id));
                }
                (content.to_string(), Value::Object(meta))
            } else {
                (
                    format!("[message from an unknown sender]\n{content}"),
                    json!({
                        "source": "unattributed-queued-mail",
                        "operator_message_id": message_id,
                        "delivery": "tool_boundary",
                    }),
                )
            }
        }
    }
}

// #9655: Settle one boundary-claimed row to `uncertain` inside an `IMMEDIATE` transaction.
// #9655: Returns `Ok(true)` once SQLite transitions the row to `uncertain` OR confirms the row
// #9655: is already terminal/non-active (safe to clear from `BoundaryMailState`).
fn settle_single_uncertain_tx(tx: &Transaction<'_>, session_id: Uuid, id: Uuid) -> Result<bool> {
    let now = canonical_timestamp(Utc::now());
    let changed = tx.execute(
        "UPDATE operator_messages \
         SET state = 'uncertain', updated_at = ?1 \
         WHERE id = ?2 AND session_id = ?3 AND state IN ('dispatching', 'effect_possible')",
        params![&now, id.to_string(), session_id.to_string()],
    )?;
    if changed == 1 {
        return Ok(true);
    }
    let current_state: Option<String> = tx
        .query_row(
            "SELECT state FROM operator_messages WHERE id = ?1 AND session_id = ?2",
            params![id.to_string(), session_id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    Ok(!matches!(
        current_state.as_deref(),
        Some("dispatching" | "effect_possible")
    ))
}

// #9655: Record unsettled boundary message IDs in `daemon.deferred_uncertain_mail` (surviving
// #9655: `TurnSlot` release) and wake the operator-message dispatcher to retry settlement.
fn defer_uncertain_ids(daemon: &Daemon, ids: impl IntoIterator<Item = Uuid>) {
    let mut inserted = false;
    {
        let mut guard = daemon
            .deferred_uncertain_mail
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for id in ids {
            inserted |= guard.insert(id);
        }
    }
    if inserted {
        daemon.notify_operator_messages();
    }
}

// #9655: Settle one boundary-claimed row to `uncertain` by primary key inside an `IMMEDIATE`
// #9655: transaction (used by daemon-wide `drain_deferred_uncertain_mail`). Returns `Ok(true)`
// #9655: once SQLite commits `uncertain` OR confirms the row is no longer `dispatching`/`effect_possible`.
fn settle_deferred_uncertain_by_id_tx(tx: &Transaction<'_>, id: Uuid) -> Result<bool> {
    let now = canonical_timestamp(Utc::now());
    let changed = tx.execute(
        "UPDATE operator_messages \
         SET state = 'uncertain', updated_at = ?1 \
         WHERE id = ?2 AND state IN ('dispatching', 'effect_possible')",
        params![&now, id.to_string()],
    )?;
    if changed == 1 {
        return Ok(true);
    }
    let current_state: Option<String> = tx
        .query_row(
            "SELECT state FROM operator_messages WHERE id = ?1",
            params![id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    Ok(!matches!(
        current_state.as_deref(),
        Some("dispatching" | "effect_possible")
    ))
}

// #9655: Drain and retry any deferred `uncertain` boundary-mail settlements queued on `Daemon`.
// #9655: Removes an ID from `daemon.deferred_uncertain_mail` ONLY after SQLite commits `uncertain`
// #9655: or confirms the row is already non-active (`dispatch_operator_messages_once` & `claim_boundary_mail`).
pub(crate) async fn drain_deferred_uncertain_mail(daemon: &Arc<Daemon>) {
    let pending: Vec<Uuid> = {
        let guard = daemon
            .deferred_uncertain_mail
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.is_empty() {
            return;
        }
        let mut ids: Vec<Uuid> = guard.iter().copied().collect();
        ids.sort();
        ids
    };
    let daemon_for_write = Arc::clone(daemon);
    if let Err(error) = daemon
        .write(move |store| -> Result<()> {
            for id in pending {
                match run_immediate_tx_with_busy_retry(store, |tx| {
                    settle_deferred_uncertain_by_id_tx(tx, id)
                }) {
                    Ok(true) => {
                        daemon_for_write
                            .deferred_uncertain_mail
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remove(&id);
                    }
                    Ok(false) => {
                        tracing::warn!(
                            %id,
                            "deferred boundary mail remained active; retaining for next retry"
                        );
                    }
                    Err(err) => {
                        tracing::warn!(
                            %id,
                            %err,
                            "deferred boundary mail uncertain settlement retry failed; retaining"
                        );
                    }
                }
            }
            Ok(())
        })
        .await
    {
        tracing::warn!(%error, "deferred boundary mail drain task failed");
    }
}

// #9655: Settle claimed boundary IDs to `uncertain` in SQLite FIRST (with bounded busy retry)
// #9655: and remove each ID from `BoundaryMailState` ONLY after its SQLite transaction commits.
// #9655: Any unsettled ID is recorded in `daemon.deferred_uncertain_mail` so `TurnSlot` release
// #9655: never orphans an `effect_possible` row until daemon restart.
async fn settle_ids_uncertain_for_slot(
    daemon: &Arc<Daemon>,
    slot: Option<&Arc<crate::launch::TurnSlot>>,
    session_id: Uuid,
    ids: Vec<Uuid>,
) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let slot_for_write = slot.cloned();
    let fallback_ids = ids.clone();
    let daemon_for_write = Arc::clone(daemon);
    let write_res = daemon
        .write(move |store| -> Result<Vec<Uuid>> {
            let mut failed_ids = Vec::new();
            let mut first_err: Option<DaemonError> = None;
            for id in ids {
                match run_immediate_tx_with_busy_retry(store, |tx| {
                    settle_single_uncertain_tx(tx, session_id, id)
                }) {
                    Ok(true) => {
                        if let Some(ref s) = slot_for_write {
                            s.boundary_mail.remove_claimed_one(id);
                        }
                        daemon_for_write
                            .deferred_uncertain_mail
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remove(&id);
                    }
                    Ok(false) => {
                        failed_ids.push(id);
                        if first_err.is_none() {
                            first_err = Some(DaemonError::Store(format!(
                                "boundary mail {id} remained active after uncertain settlement attempt"
                            )));
                        }
                    }
                    Err(error) => {
                        tracing::warn!(
                            %session_id,
                            %id,
                            %error,
                            "failed to settle boundary mail to uncertain; deferring to daemon recovery queue"
                        );
                        failed_ids.push(id);
                        if first_err.is_none() {
                            first_err = Some(error);
                        }
                    }
                }
            }
            if !failed_ids.is_empty() {
                defer_uncertain_ids(&daemon_for_write, failed_ids.iter().copied());
            }
            match first_err {
                Some(error) => Err(error),
                None => Ok(failed_ids),
            }
        })
        .await;
    match write_res {
        Ok(_) => Ok(()),
        Err(error) => {
            // #9655: Also defer if the blocking write task itself failed before running per-ID loop.
            if matches!(error, DaemonError::Process(_)) {
                defer_uncertain_ids(daemon, fallback_ids);
            }
            Err(error)
        }
    }
}

// #9655: Immediately settle any claimed `ClaimBoundaryMail` IDs to `uncertain` when writing or
// #9655: flushing the response to the peer Unix socket fails or is cancelled (`server.rs`).
pub(crate) async fn settle_failed_claim_write(
    daemon: &Arc<Daemon>,
    session_id: Uuid,
    invocation_id: Uuid,
    claimed_ids: Vec<Uuid>,
) {
    if claimed_ids.is_empty() {
        return;
    }
    let matching_slot = daemon
        .turns
        .observe(session_id, false)
        .filter(|slot| slot.invocation_id.get() == Some(&invocation_id));
    if let Err(error) =
        settle_ids_uncertain_for_slot(daemon, matching_slot.as_ref(), session_id, claimed_ids).await
    {
        tracing::warn!(
            %session_id,
            %invocation_id,
            %error,
            "failed to settle abandoned ClaimBoundaryMail rows to uncertain; turn-end settlement will retry"
        );
    }
}

// #9655: Outcome of one self-contained `IMMEDIATE` boundary-delivery SQLite transaction.
enum DeliveryTxOutcome {
    Delivered,
    SettledUncertain,
    AlreadySettled,
}

// #9655: Self-contained `IMMEDIATE` SQLite transaction for confirmed boundary mail delivery:
// #9655: re-verifies live token, `Running`, `model_invocation_id`, `OperatorPause::None`, and
// #9655: `pending_question_json IS NULL`; transitions ineligible rows to `uncertain` without
// #9655: inserting a `Role::User` event or consuming `sequence`; exhaustively redacts live
// #9655: session bearers across `operator_messages` and `conversation_events`; and preserves
// #9655: `is_daemon_notice()` attribution for `AgentSendMessage` rows.
fn deliver_confirmed_boundary_message_tx(
    tx: &Transaction<'_>,
    tokens: &crate::tokens::TokenRegistry,
    session_id: Uuid,
    invocation_id: Uuid,
    message_id: Uuid,
    next_seq: i32,
) -> Result<DeliveryTxOutcome> {
    let Some(row) = load_boundary_row_tx(tx, session_id, message_id, "effect_possible")? else {
        let current_state: Option<String> = tx
            .query_row(
                "SELECT state FROM operator_messages WHERE id = ?1 AND session_id = ?2",
                params![message_id.to_string(), session_id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        if matches!(
            current_state.as_deref(),
            Some("dispatching" | "effect_possible")
        ) {
            return Err(DaemonError::Store(format!(
                "boundary mail {message_id} remained active despite missing effect_possible row"
            )));
        }
        return Ok(DeliveryTxOutcome::AlreadySettled);
    };

    if !check_turn_boundary_eligible_tx(tokens, tx, session_id, invocation_id)? {
        let now = canonical_timestamp(Utc::now());
        let changed = tx.execute(
            "UPDATE operator_messages SET state = 'uncertain', updated_at = ?1 \
             WHERE id = ?2 AND session_id = ?3 AND state = 'effect_possible'",
            params![&now, message_id.to_string(), session_id.to_string()],
        )?;
        if changed != 1 {
            return Err(DaemonError::Store(format!(
                "failed to transition ineligible boundary mail {message_id} to uncertain"
            )));
        }
        return Ok(DeliveryTxOutcome::SettledUncertain);
    }

    // #9655: Exhaustively scrub live session bearers from stored `operator_messages` columns
    // #9655: (including interior 64-hex windows inside >80-char lowercase hex runs).
    let content = redact_session_tokens_exhaustive(&row.content);
    let original_content = redact_session_tokens_exhaustive(&row.original_content);
    if matches!(content, Cow::Owned(_)) || matches!(original_content, Cow::Owned(_)) {
        tx.execute(
            "UPDATE operator_messages SET content = ?1, original_content = ?2 \
             WHERE id = ?3 AND session_id = ?4",
            params![
                content.as_ref(),
                original_content.as_ref(),
                message_id.to_string(),
                session_id.to_string(),
            ],
        )?;
    }

    let (raw_transcript_content, raw_metadata) = build_transcript_event_payload(
        message_id,
        row.origin,
        row.proven_seed_wake,
        &row.idempotency_key,
        content.as_ref(),
        original_content.as_ref(),
    );
    let redacted_content = redact_session_tokens_exhaustive(&raw_transcript_content).into_owned();
    let redacted_metadata =
        redact_session_tokens_in_json_exhaustive(&raw_metadata).unwrap_or(raw_metadata);

    let event = ConversationEvent {
        id: 0,
        session_id,
        sequence: next_seq,
        event_type: EventType::Message,
        role: Some(Role::User),
        content: redacted_content,
        tool_name: None,
        tool_input: None,
        created_at: Utc::now(),
        offload_id: None,
        tool_use_id: None,
        metadata: Some(Box::new(redacted_metadata)),
    };
    Store::insert_event_in_transaction(tx, &event, None)?;

    let now = canonical_timestamp(Utc::now());
    let changed = tx.execute(
        "UPDATE operator_messages \
         SET state = 'delivered', updated_at = ?1, delivered_at = ?1 \
         WHERE id = ?2 AND session_id = ?3 AND state = 'effect_possible'",
        params![&now, message_id.to_string(), session_id.to_string()],
    )?;
    if changed != 1 {
        return Err(DaemonError::Store(format!(
            "boundary mail {message_id} was no longer settleable to delivered"
        )));
    }
    Ok(DeliveryTxOutcome::Delivered)
}

// #9655: Drain confirmed boundary mail inside `launch.rs`'s live streaming `run_turn` loop
// #9655: using the loop's sole `sequence` counter so `(session_id, sequence)` never collides.
// #9655: Removes each ID from `BoundaryMailState` ONLY after its SQLite transaction commits.
pub(crate) async fn drain_confirmed_boundary_mail(
    daemon: &Arc<Daemon>,
    slot: &crate::launch::TurnSlot,
    session_id: Uuid,
    invocation_id: Uuid,
    sequence: &mut i32,
) {
    let batch = slot.boundary_mail.drain_pending_confirms();
    if batch.is_empty() {
        return;
    }
    // #9655: Ensure any prior queued persistence writes (`MarkSessionRunning`, `PublishQuestionEvent`)
    // #9655: have committed before checking turn eligibility inside the `IMMEDIATE` transaction.
    let _ = daemon.persistence.barrier().await;
    for req in batch {
        let mut confirmed_ids = Vec::new();
        let mut ignored_ids = Vec::new();
        let mut fatal_err = None;
        for id in req.message_ids {
            // #9655: Peek without removing — ONLY `Confirmable` claims may be confirmed (skips `WritingReply`).
            if !slot.boundary_mail.is_confirmable(id) {
                ignored_ids.push(id);
                continue;
            }
            let next_seq = *sequence + 1;
            let tokens = Arc::clone(&daemon.tokens);
            match daemon
                .write(move |store| {
                    run_immediate_tx_with_busy_retry(store, |tx| {
                        deliver_confirmed_boundary_message_tx(
                            tx,
                            &tokens,
                            session_id,
                            invocation_id,
                            id,
                            next_seq,
                        )
                    })
                })
                .await
            {
                Ok(DeliveryTxOutcome::Delivered) => {
                    slot.boundary_mail.remove_claimed_one(id);
                    *sequence = next_seq;
                    confirmed_ids.push(id);
                }
                Ok(DeliveryTxOutcome::SettledUncertain | DeliveryTxOutcome::AlreadySettled) => {
                    slot.boundary_mail.remove_claimed_one(id);
                    ignored_ids.push(id);
                }
                Err(error) => {
                    // #9655: SQLite did not commit; keep `id` in `BoundaryMailState` for turn-end retry.
                    fatal_err = Some(error);
                    break;
                }
            }
        }
        let reply = match fatal_err {
            Some(error) => Err(error),
            None => Ok(ConfirmOutcome {
                confirmed_ids,
                ignored_ids,
            }),
        };
        let _ = req.respond_to.send(reply);
    }
}

// #9655: Close live boundary mail on turn stream-loop exit (after `token_guard.revoke()`).
// #9655: NEVER inserts post-revoke `Role::User` events (which would invalidate a published
// #9655: pending question); settles ALL remaining claimed `effect_possible` rows to `uncertain`
// #9655: first (commit-before-remove), then answers any pending confirms with `confirmed: 0`.
pub(crate) async fn close_and_settle_turn_boundary_mail(
    daemon: &Arc<Daemon>,
    slot: &Arc<crate::launch::TurnSlot>,
    session_id: Uuid,
) {
    let (pending, remaining_claimed) = slot.boundary_mail.close_for_settlement();
    if !remaining_claimed.is_empty()
        && let Err(error) =
            settle_ids_uncertain_for_slot(daemon, Some(slot), session_id, remaining_claimed).await
    {
        tracing::warn!(
            %session_id,
            %error,
            "failed to settle remaining turn-end boundary mail claims to uncertain"
        );
    }
    for req in pending {
        let _ = req.respond_to.send(Ok(ConfirmOutcome {
            confirmed_ids: Vec::new(),
            ignored_ids: req.message_ids,
        }));
    }
}

// #9655: Handle `ClaimBoundaryMail` for one admitted peer-bound `(caller_session_id, caller_invocation_id)`.
// #9655: Claims at most 1 queued `operator_messages` row (`queued -> effect_possible`) inside a
// #9655: single `IMMEDIATE` transaction only when the turn is live, `Running`, unpaused, and has
// #9655: no pending question. Registers the claimed ID into `claim_handoff` atomically after
// #9655: commit; if `server.rs` already abandoned the reply, settles `uncertain` immediately.
pub async fn claim_boundary_mail(
    daemon: &Arc<Daemon>,
    caller_session_id: Uuid,
    caller_invocation_id: Uuid,
    params: &Value,
    claim_handoff: Arc<std::sync::Mutex<ClaimReplyHandoff>>,
) -> Result<Value> {
    parse_claim_boundary_mail_request(params).map_err(|(c, d)| structured_refusal(c, d))?;

    if daemon.shutdown.is_cancelled()
        || !daemon
            .tokens
            .is_invocation_active(caller_session_id, caller_invocation_id)
    {
        return Ok(json!({ "messages": [] }));
    }

    let Some(slot) = daemon.turns.observe(caller_session_id, true) else {
        return Ok(json!({ "messages": [] }));
    };
    if slot.invocation_id.get() != Some(&caller_invocation_id) || slot.boundary_mail.is_closed() {
        return Ok(json!({ "messages": [] }));
    }

    // #9655: Flush pending persistence writes (`MarkSessionRunning`, `PublishQuestionEvent`)
    // #9655: before reading `sessions.status` and `pending_question_json`.
    if daemon.persistence.barrier().await.is_err() {
        return Ok(json!({ "messages": [] }));
    }

    // #9655: Drain any deferred daemon-wide `uncertain` settlements before attempting a new claim.
    drain_deferred_uncertain_mail(daemon).await;

    let tokens = Arc::clone(&daemon.tokens);
    let shutdown = daemon.shutdown.clone();
    let slot_for_write = Arc::clone(&slot);
    let daemon_for_write = Arc::clone(daemon);

    let claimed = daemon
        .write(move |store| -> Result<Option<BoundaryRow>> {
            let is_abandoned = || {
                claim_handoff
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .abandoned
            };
            if is_abandoned()
                || shutdown.is_cancelled()
                || !tokens.is_invocation_active(caller_session_id, caller_invocation_id)
                || slot_for_write.boundary_mail.is_closed()
            {
                return Ok(None);
            }

            let committed = run_immediate_tx_with_busy_retry(store, |tx| -> Result<Option<BoundaryRow>> {
                if is_abandoned()
                    || shutdown.is_cancelled()
                    || slot_for_write.boundary_mail.is_closed()
                    || !check_turn_boundary_eligible_tx(
                        &tokens,
                        tx,
                        caller_session_id,
                        caller_invocation_id,
                    )?
                {
                    return Ok(None);
                }

                let next_id_str: Option<String> = tx
                    .query_row(
                        "SELECT id FROM operator_messages \
                         WHERE session_id = ?1 AND state = 'queued' \
                         ORDER BY created_at, id LIMIT 1",
                        params![caller_session_id.to_string()],
                        |row| row.get(0),
                    )
                    .optional()?;
                let Some(next_id_str) = next_id_str else {
                    return Ok(None);
                };
                let message_id = parse_canonical_uuid(&next_id_str).ok_or_else(|| {
                    DaemonError::Store(format!("invalid operator_messages.id: {next_id_str}"))
                })?;

                // #9655: Claim and enter `effect_possible` atomically only when no prior
                // #9655: dispatching/effect_possible/uncertain row exists on this session.
                let now = canonical_timestamp(Utc::now());
                let changed = tx.execute(
                    "UPDATE operator_messages \
                     SET state = 'effect_possible', hold_reason = NULL, hold_since = NULL, updated_at = ?1 \
                     WHERE id = ?2 AND session_id = ?3 AND state = 'queued' \
                       AND NOT EXISTS ( \
                           SELECT 1 FROM operator_messages \
                           WHERE session_id = ?3 AND state IN ('dispatching', 'effect_possible', 'uncertain') \
                       )",
                    params![&now, &next_id_str, caller_session_id.to_string()],
                )?;
                if changed != 1 {
                    return Ok(None);
                }

                let Some(mut row) =
                    load_boundary_row_tx(tx, caller_session_id, message_id, "effect_possible")?
                else {
                    return Ok(None);
                };

                // #9655: Exhaustively scrub any live session bearers inside `operator_messages`
                // #9655: (including interior 64-hex windows of >80-char lowercase hex runs).
                let scrubbed_content = redact_session_tokens_exhaustive(&row.content);
                let scrubbed_orig = redact_session_tokens_exhaustive(&row.original_content);
                if matches!(scrubbed_content, Cow::Owned(_))
                    || matches!(scrubbed_orig, Cow::Owned(_))
                {
                    let c = scrubbed_content.into_owned();
                    let o = scrubbed_orig.into_owned();
                    tx.execute(
                        "UPDATE operator_messages SET content = ?1, original_content = ?2 \
                         WHERE id = ?3 AND session_id = ?4",
                        params![&c, &o, &next_id_str, caller_session_id.to_string()],
                    )?;
                    row.content = c;
                    row.original_content = o;
                }

                // #9655: Last pre-commit abandonment check — rolling back leaves the row `queued`.
                if is_abandoned()
                    || shutdown.is_cancelled()
                    || !tokens.is_invocation_active(caller_session_id, caller_invocation_id)
                    || slot_for_write.boundary_mail.is_closed()
                {
                    return Err(DaemonError::InvalidParam(
                        "claim_boundary_mail_abandoned_pre_commit".to_string(),
                    ));
                }

                Ok(Some(row))
            });

            let row = match committed {
                Ok(Some(row)) => row,
                Ok(None) => return Ok(None),
                Err(DaemonError::InvalidParam(ref msg))
                    if msg == "claim_boundary_mail_abandoned_pre_commit" =>
                {
                    return Ok(None);
                }
                Err(error) => return Err(error),
            };

            // #9655: Post-commit handoff protocol closing the `spawn_blocking` / `server.rs`
            // #9655: timeout race: either register in `ClaimPhase::WritingReply` +
            // #9655: `claim_handoff.claimed_ids` under `claim_handoff` lock (promoted to
            // #9655: `Confirmable` ONLY after socket flush succeeds), OR if abandoned / revoked /
            // #9655: closed, settle `uncertain` immediately (deferring to `daemon.deferred_uncertain_mail`
            // #9655: if SQLite busy-exhaustion fails).
            let need_immediate_uncertain = {
                let mut h = claim_handoff
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if h.abandoned
                    || shutdown.is_cancelled()
                    || !tokens.is_invocation_active(caller_session_id, caller_invocation_id)
                {
                    true
                } else if !slot_for_write
                    .boundary_mail
                    .register_writing_if_open(row.id)
                {
                    true
                } else {
                    h.claimed_ids.push(row.id);
                    false
                }
            };
            if need_immediate_uncertain {
                match run_immediate_tx_with_busy_retry(store, |tx| {
                    settle_single_uncertain_tx(tx, caller_session_id, row.id)
                }) {
                    Ok(true) => return Ok(None),
                    Ok(false) => {
                        let _ = slot_for_write
                            .boundary_mail
                            .register_writing_if_open(row.id);
                        defer_uncertain_ids(&daemon_for_write, [row.id]);
                        return Ok(None);
                    }
                    Err(error) => {
                        let _ = slot_for_write
                            .boundary_mail
                            .register_writing_if_open(row.id);
                        defer_uncertain_ids(&daemon_for_write, [row.id]);
                        return Err(error);
                    }
                }
            }
            Ok(Some(row))
        })
        .await?;

    let Some(message) = claimed else {
        return Ok(json!({ "messages": [] }));
    };

    let item = classify_boundary_mail(message);
    let response = json!({ "messages": [item] });
    Ok(redact_session_tokens_in_json_exhaustive(&response).unwrap_or(response))
}

// #9655: Handle `ConfirmBoundaryMail` for one admitted peer-bound `(caller_session_id, caller_invocation_id)`.
// #9655: Re-verifies turn eligibility in SQLite before enqueueing, then coordinates with `run_turn`'s
// #9655: loop so `IMMEDIATE` delivery allocates a strictly monotonic `sequence` without collision.
pub async fn confirm_boundary_mail(
    daemon: &Arc<Daemon>,
    caller_session_id: Uuid,
    caller_invocation_id: Uuid,
    params: &Value,
) -> Result<Value> {
    let req =
        parse_confirm_boundary_mail_request(params).map_err(|(c, d)| structured_refusal(c, d))?;

    if !daemon
        .tokens
        .is_invocation_active(caller_session_id, caller_invocation_id)
    {
        return Err(structured_refusal(
            "agent_verb_unknown_session_token",
            "session token is no longer active",
        ));
    }

    // #9655: Deduplicate requested IDs preserving order so repeated IDs settle once.
    let mut seen = HashSet::with_capacity(req.message_ids.len());
    let unique_ids: Vec<Uuid> = req
        .message_ids
        .into_iter()
        .filter(|id| seen.insert(*id))
        .collect();
    if unique_ids.is_empty() {
        return Ok(json!({
            "confirmed": 0,
            "confirmed_ids": [],
            "ignored_ids": [],
        }));
    }

    let Some(slot) = daemon.turns.observe(caller_session_id, true) else {
        return Ok(json!({
            "confirmed": 0,
            "confirmed_ids": [],
            "ignored_ids": unique_ids,
        }));
    };
    if slot.invocation_id.get() != Some(&caller_invocation_id) || slot.boundary_mail.is_closed() {
        return Ok(json!({
            "confirmed": 0,
            "confirmed_ids": [],
            "ignored_ids": unique_ids,
        }));
    }

    // #9655: Flush pending persistence writes (`MarkSessionRunning`, `PublishQuestionEvent`)
    // #9655: before verifying turn eligibility in SQLite.
    if daemon.persistence.barrier().await.is_err() {
        return Ok(json!({
            "confirmed": 0,
            "confirmed_ids": [],
            "ignored_ids": unique_ids,
        }));
    }

    // #9655: Pre-check eligibility inside an `IMMEDIATE` SQLite transaction before enqueueing
    // #9655: onto `run_turn`; ONLY `Confirmable` claims belong to `confirm_boundary_mail`
    // #9655: (`WritingReply` claims remain owned by `ClaimReplyGuard` and are never touched here).
    let candidate_owned: Vec<Uuid> = unique_ids
        .iter()
        .copied()
        .filter(|id| slot.boundary_mail.is_confirmable(*id))
        .collect();
    let tokens = Arc::clone(&daemon.tokens);
    let daemon_for_precheck = Arc::clone(daemon);
    enum Precheck {
        Eligible,
        TokenRevoked,
        Ineligible { settled_owned: Vec<Uuid> },
    }
    let precheck = daemon
        .write(move |store| -> Result<Precheck> {
            run_immediate_tx_with_busy_retry(store, |tx| {
                if !tokens.is_invocation_active(caller_session_id, caller_invocation_id) {
                    return Ok(Precheck::TokenRevoked);
                }
                if check_turn_boundary_eligible_tx(
                    &tokens,
                    tx,
                    caller_session_id,
                    caller_invocation_id,
                )? {
                    return Ok(Precheck::Eligible);
                }
                let mut settled_owned = Vec::new();
                for id in &candidate_owned {
                    if settle_single_uncertain_tx(tx, caller_session_id, *id)? {
                        settled_owned.push(*id);
                    } else {
                        defer_uncertain_ids(&daemon_for_precheck, [*id]);
                    }
                }
                Ok(Precheck::Ineligible { settled_owned })
            })
        })
        .await?;

    match precheck {
        Precheck::TokenRevoked => {
            return Err(structured_refusal(
                "agent_verb_unknown_session_token",
                "session token is no longer active",
            ));
        }
        Precheck::Ineligible { settled_owned } => {
            for id in settled_owned {
                slot.boundary_mail.remove_claimed_one(id);
            }
            return Ok(json!({
                "confirmed": 0,
                "confirmed_ids": [],
                "ignored_ids": unique_ids,
            }));
        }
        Precheck::Eligible => {
            // #9655: If none of the requested IDs are `Confirmable` (e.g. still `WritingReply`
            // #9655: or unknown/foreign), skip waking `run_turn` and ignore them immediately.
            if !unique_ids
                .iter()
                .any(|id| slot.boundary_mail.is_confirmable(*id))
            {
                return Ok(json!({
                    "confirmed": 0,
                    "confirmed_ids": [],
                    "ignored_ids": unique_ids,
                }));
            }
        }
    }

    let Some(rx) = slot.boundary_mail.enqueue_confirm(unique_ids.clone()) else {
        return Ok(json!({
            "confirmed": 0,
            "confirmed_ids": [],
            "ignored_ids": unique_ids,
        }));
    };

    let outcome = match rx.await {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(error)) => return Err(error),
        Err(_) => ConfirmOutcome {
            confirmed_ids: Vec::new(),
            ignored_ids: unique_ids,
        },
    };
    let response = json!({
        "confirmed": outcome.confirmed_ids.len(),
        "confirmed_ids": outcome.confirmed_ids,
        "ignored_ids": outcome.ignored_ids,
    });
    Ok(redact_session_tokens_in_json_exhaustive(&response).unwrap_or(response))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::daemon_message::wrap_agent_message;

    // #9655: Verify `extract_envelope_sender_session_id` parses `from_session_id` and `from`
    // #9655: attributes on `<rsid-daemon-message source="agent-message" ...>` and rejects bogus tags.
    #[test]
    fn extract_envelope_sender_handles_from_session_id_and_from_attributes() {
        let msg_id = Uuid::new_v4();
        let sender = Uuid::new_v4();
        let wrapped = wrap_agent_message(msg_id, sender, "please check tests");
        assert_eq!(extract_envelope_sender_session_id(&wrapped), Some(sender));

        let alt = format!(
            "<rsid-daemon-message source=\"agent-message\" from=\"{sender}\">\nhi\n</rsid-daemon-message>"
        );
        assert_eq!(extract_envelope_sender_session_id(&alt), Some(sender));

        let non_boundary = format!(
            "<rsid-daemon-message source=\"agent-message\" not_from=\"{sender}\">\nhi\n</rsid-daemon-message>"
        );
        assert_eq!(extract_envelope_sender_session_id(&non_boundary), None);

        let nil_sender = format!(
            "<rsid-daemon-message source=\"agent-message\" from=\"{}\">\nhi\n</rsid-daemon-message>",
            Uuid::nil()
        );
        assert_eq!(extract_envelope_sender_session_id(&nil_sender), None);

        let invalid_uuid = "<rsid-daemon-message source=\"agent-message\" from=\"not-a-uuid\">\nhi\n</rsid-daemon-message>";
        assert_eq!(extract_envelope_sender_session_id(invalid_uuid), None);

        let plain = format!("ordinary operator message from=\"{sender}\"");
        assert_eq!(extract_envelope_sender_session_id(&plain), None);
    }

    // #9655: Verify `BoundaryMailState` enforces `WritingReply` -> `Confirmable` promotion
    // #9655: and keeps claims until commit-confirmed removal.
    #[test]
    fn boundary_mail_state_retains_claims_until_explicit_post_commit_removal() {
        let state = BoundaryMailState::default();
        let id1 = Uuid::new_v4();
        let id2 = Uuid::new_v4();
        assert!(state.register_writing_if_open(id1));
        assert!(state.register_writing_if_open(id2));
        // #9655: `WritingReply` entries are NOT confirmable until `promote_to_confirmable`.
        assert!(!state.is_confirmable(id1));
        assert!(state.promote_to_confirmable(&[id1]));
        assert!(state.is_confirmable(id1));
        assert!(!state.is_confirmable(id2));
        assert!(state.remove_claimed_one(id1));
        assert!(!state.is_confirmable(id1));

        let rx = state.enqueue_confirm(vec![id2]).expect("open enqueue");
        let (pending, claimed) = state.close_for_settlement();
        assert_eq!(pending.len(), 1);
        // #9655: Unflushed `WritingReply` claim is still owned by turn-end settlement.
        assert_eq!(claimed, vec![id2]);
        assert!(!state.promote_to_confirmable(&[id2]));
        assert!(state.remove_claimed_one(id2));
        drop(rx);

        assert!(state.is_closed());
        assert!(!state.register_writing_if_open(Uuid::new_v4()));
        assert!(state.enqueue_confirm(vec![Uuid::new_v4()]).is_none());
    }
}
