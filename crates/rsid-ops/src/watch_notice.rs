//! What one terminal watch tells its owner (#782).
//!
//! [`compose_watch_line`] writes the `[rsid-watch]` line. A line never arrives
//! bare: a watched session with no title and an arm with no note still names
//! the session, the recorded cause and where to look.
//!
//! [`settle_failed_mail_watch`] handles a mail delivery watch whose delivery
//! session reached `Failed`. One watch covers every message from one sender to
//! one delivery session, and a failed session proves nothing about any one of
//! them, so each message is judged by its own row and latest attempt. A message
//! that did not settle gets one retained notice row, keyed by the message id.
//! The watch then speaks once for the whole batch (#5761): one digest line
//! delivered by the original watch to a sender who can still act, or one
//! undelivered-wake escalation (manager seat, else operator to-do) when the
//! sender cannot. The digest names the first entries and points at the
//! per-message rows, which keep every coordinate. The work per fire is bounded:
//! evidence is read in keyset pages and at most `NOTICE_WRITES_PER_PASS` new
//! rows are written, the rest on the next fire.

use chrono::{DateTime, Duration, Utc};
use rsi_common::types::{Recurrence, ScheduleSpec, ScheduledJob, Session, SessionStatus, WakeMode};
use rusqlite::params;
use uuid::Uuid;

use crate::error::Result;
use crate::store::Store;

/// Stop reason of a worker whose reported RESULT commit could not be resolved.
pub const RESULT_SHA_UNKNOWN: &str = "result_sha_unknown";
/// Terminal reason of a turn the provider ended at a rejected tool call.
pub const PROVIDER_TOOL_REJECTED_REASON: &str = "provider_tool_rejected";

/// How long a message may stay in flight after its delivery session failed. The
/// spawn settlement and the restart reconciler seal such attempts on their own,
/// so a notice sent earlier could report a message that is about to settle.
const SETTLEMENT_GRACE_MINUTES: i64 = 10;
const NOTICE_DETAIL_MAX_BYTES: usize = 200;
const NOTICE_NAME_PREFIX: &str = "mail-delivery-notice:";
const DIGEST_NAME_PREFIX: &str = "mail-delivery-digest:";
/// Rows read per evidence statement.
const EVIDENCE_PAGE: usize = 64;
/// New notice rows one fire may write while it holds the Store lock.
const NOTICE_WRITES_PER_PASS: usize = 64;
/// Messages a digest names in full; the rest are counted and point at their rows.
const DIGEST_MAX_ENTRIES: usize = 16;
const NOTICE_NAMESPACE: Uuid = Uuid::from_u128(0x0782_5d1a_4e7c_5b09_9c31_7a2e_60f4_d8b3);

/// One `[rsid-watch]` message line for a fire-ready watched session.
#[must_use]
pub fn compose_watch_line(
    session: &Session,
    retry_eligible: Option<bool>,
    question_pending: bool,
    sandbox_worktree_dirty: Option<bool>,
    stranded_note: Option<&str>,
    arm_message: &str,
) -> String {
    let id_str = session.id.to_string();
    let uuid8 = &id_str[..8];
    let title = session.title.as_deref().unwrap_or("");
    let mut annotations: Vec<String> = Vec::new();
    if session.stop_reason.as_deref() == Some(RESULT_SHA_UNKNOWN) {
        annotations.push("result-sha: result_sha_unknown".into());
    }
    if let Some(reason) = session
        .stop_reason
        .as_deref()
        .and_then(|reason| reason.strip_prefix("daemon_restart_resume:"))
        .filter(|reason| rsi_common::friction::is_friction_code(reason))
    {
        annotations.push(format!("restart-resume: {reason}"));
    }
    if let Some(eligible) = retry_eligible {
        annotations.push(format!("retry-eligible: {eligible}"));
    }
    if question_pending {
        annotations.push("question-pending: true".to_string());
    }
    // #31: the provider ended the turn at a rejected tool call. The lead
    // gets the typed cause and the exact id to continue before it archives
    // the child; a dirty sandbox is named just below.
    if session.terminal_reason.as_deref() == Some(PROVIDER_TOOL_REJECTED_REASON) {
        annotations.push(format!(
            "stopped-at-rejected-tool: true; recover: AgentContinueChild {}",
            session.id
        ));
    }
    if sandbox_worktree_dirty == Some(true) {
        annotations.push("sandbox-worktree-dirty: true".to_string());
    }
    // #1555: a bound worker that ended without a report and has nothing of
    // its own left to resume it.
    if let Some(note) = stranded_note {
        annotations.push(note.to_string());
    }
    let ann = if annotations.is_empty() {
        String::new()
    } else {
        format!(" ({})", annotations.join(", "))
    };
    let mut line = format!(
        "[rsid-watch] {:?} {} \"{}\" → {:?}{}",
        session.session_kind, uuid8, title, session.status, ann
    );
    let note = arm_message.trim();
    if !note.is_empty() {
        line.push_str(" — note: ");
        line.push_str(note);
    }
    if note.is_empty() && title.trim().is_empty() {
        line.push_str(" — ");
        line.push_str(&bare_watch_coordinate(session));
    }
    line
}

// #9072: format the [rsid-watch] line for a fallback failed spawn that has no child row.
#[must_use]
pub fn compose_fallback_failed_spawn_watch_line(
    request: &crate::store::agent_coordination::AgentSpawnRequestRecord,
    arm_message: &str,
) -> String {
    let id_str = request.child_session_id.to_string();
    let uuid8 = &id_str[..8];
    let class = request
        .safe_error_class
        .as_deref()
        .unwrap_or("launch_failed");
    let mut line = format!("[rsid-watch] {:?} {} \"\" → Failed", request.kind, uuid8);
    let note = arm_message.trim();
    if !note.is_empty() {
        line.push_str(" — note: ");
        line.push_str(note);
    }
    line.push_str(&format!(
        " — spawn_request_id={} safe_error_class={class}",
        request.spawn_request_id
    ));
    line
}

pub fn compose_store_watch_line(
    store: &Store,
    row: &Session,
    retry_eligible: Option<bool>,
    question_pending: bool,
    job: &ScheduledJob,
    armed_on: Uuid,
) -> Result<String> {
    let failed_spawn = if row.status == SessionStatus::Failed {
        store
            .find_agent_spawn_request_by_child(row.id)?
            .filter(|request| {
                request.state == rsi_common::agent_coordination::AgentSpawnStateV1::Failed
                    && request.safe_error_class.as_deref()
                        != Some(crate::store::agent_coordination::AGENT_SPAWN_CANCELLED_CLASS)
            })
    } else {
        None
    };
    let dirty = store.terminal_sandbox_worktree_dirty(row.id)?;
    let stranded = store.worker_watch_note(row)?;
    let mut line = compose_watch_line(
        row,
        retry_eligible,
        question_pending,
        dirty,
        stranded.as_deref(),
        &job.message,
    );
    if let Some(request) = failed_spawn {
        let class = request
            .safe_error_class
            .as_deref()
            .unwrap_or("launch_failed");
        line.push_str(&format!(
            " — spawn_request_id={} safe_error_class={class}",
            request.spawn_request_id
        ));
    }
    if armed_on != row.id {
        line.push_str(" — lineage: ");
        line.push_str(&armed_on.to_string());
        line.push('→');
        line.push_str(&row.id.to_string());
        if let Some(path) = row.handoff_filepath.as_deref() {
            line.push_str("; handoff: ");
            line.push_str(path);
        }
    }
    Ok(line)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchDecision {
    Fire {
        retry_eligible: Option<bool>,
        question_pending: bool,
    },
    NotReady,
    Abandon,
}

#[must_use]
pub const fn watch_fire_decision(
    status: Option<SessionStatus>,
    retry_eligible: bool,
    live_retry_timer: bool,
) -> WatchDecision {
    use SessionStatus as S;
    match status {
        None => WatchDecision::Abandon,
        Some(S::Completed | S::Interrupted | S::Archived | S::Deleted) => WatchDecision::Fire {
            retry_eligible: None,
            question_pending: false,
        },
        Some(S::Failed) => {
            if retry_eligible && live_retry_timer {
                WatchDecision::NotReady
            } else {
                WatchDecision::Fire {
                    retry_eligible: Some(retry_eligible),
                    question_pending: false,
                }
            }
        }
        Some(S::WaitingApproval) => WatchDecision::Fire {
            retry_eligible: None,
            question_pending: true,
        },
        Some(S::Starting | S::Running | _) => WatchDecision::NotReady,
    }
}

pub fn evaluate_store_watch_decision(
    store: &Store,
    watched: Uuid,
    live_retry_timer: bool,
    ordinary_child_watch: bool,
    watch_owner: Uuid,
    now: DateTime<Utc>,
) -> Result<(WatchDecision, Option<Session>)> {
    let row = store.get_session(watched)?;
    let retry_eligible = row.as_ref().is_some_and(|s| {
        let max = s.max_retries.unwrap_or(0);
        max > 0 && s.retry_attempt.unwrap_or(0) < max
    });
    let mut decision = watch_fire_decision(
        row.as_ref().map(|s| s.status),
        retry_eligible,
        live_retry_timer,
    );
    if matches!(decision, WatchDecision::Fire { .. })
        && row
            .as_ref()
            .is_some_and(|s| s.status == SessionStatus::Failed)
        && store
            .capacity_recovery_holds_watch(watched, now)
            .unwrap_or(false)
    {
        decision = WatchDecision::NotReady;
    }
    if matches!(decision, WatchDecision::Fire { .. })
        && row
            .as_ref()
            .is_some_and(|s| s.status == SessionStatus::Completed)
        && store.no_result_wake_pending(watched).unwrap_or(false)
    {
        decision = WatchDecision::NotReady;
    }
    if ordinary_child_watch
        && matches!(decision, WatchDecision::Fire { .. })
        && let Some(session) = row.as_ref()
        && store.worker_terminal_watch_pending(session)?
    {
        decision = WatchDecision::NotReady;
    }
    if ordinary_child_watch
        && matches!(decision, WatchDecision::Fire { .. })
        && let Some(session) = row.as_ref()
        && (store.global_seat_reads_manager(watch_owner, watched)?
            || store.portfolio_seat_reach(watch_owner, watched, false)?)
        && store.portfolio_terminal_watch_pending(session)?
    {
        decision = WatchDecision::NotReady;
    }
    Ok((decision, row))
}

/// #782: what a line with no title and no arm note says instead of nothing.
fn bare_watch_coordinate(session: &Session) -> String {
    let cause = session
        .terminal_reason
        .as_deref()
        .or(session.stop_reason.as_deref())
        .unwrap_or("not recorded");
    format!(
        "no title or arm note; session {} cause: {}; inspect: AgentReadSessionEvents",
        session.id,
        clip(cause, NOTICE_DETAIL_MAX_BYTES)
    )
}

fn clip(text: &str, max: usize) -> &str {
    let mut end = max.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Why one message did not settle. The set is closed: `as_str` is the token a
/// notice carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnsettledReason {
    /// Failed, and no attempt evidence says it could have reached the recipient.
    Failed,
    /// Expired, and no attempt evidence says it could have reached the recipient.
    Expired,
    /// It may or may not have reached the recipient. Never a delivery or failure claim.
    EffectPossible,
    /// Still queued or claimed with no send started, after the grace period.
    Unsettled,
}

impl UnsettledReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Failed => "delivery_failed",
            Self::Expired => "delivery_expired",
            Self::EffectPossible => "delivery_effect_possible",
            Self::Unsettled => "delivery_unsettled",
        }
    }

    const fn action(self) -> &'static str {
        match self {
            Self::Failed | Self::Expired => {
                "No delivery effect is recorded; resend with AgentSendMessage if it still matters."
            }
            Self::EffectPossible => {
                "The message may have reached the recipient; check with AgentReadSessionEvents \
                 before resending."
            }
            Self::Unsettled => {
                "Delivery had not settled; check with AgentReadSessionEvents before resending."
            }
        }
    }
}

/// One message's row and the latest attempt, on this delivery session.
struct MessageEvidence {
    message: Uuid,
    recipient: Uuid,
    state: String,
    error_class: Option<String>,
    attempt_state: String,
    disposition: Option<String>,
    effect_classification: Option<String>,
    provider_error_class: Option<String>,
    effect_possible: bool,
    send_started: bool,
    /// #1023: the message was rendered into a delivered resume turn, so the
    /// recipient may have acted on it whatever its attempt later settled as.
    rendered_in_resume_turn: bool,
}

/// The verdict on one message.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Settled,
    InFlight,
    Notify(UnsettledReason),
}

impl MessageEvidence {
    fn verdict(&self, grace_over: bool) -> Verdict {
        match self.state.as_str() {
            "acknowledged" => Verdict::Settled,
            "failed" => self.closed_verdict(UnsettledReason::Failed),
            "expired" => self.closed_verdict(UnsettledReason::Expired),
            "uncertain" => Verdict::Notify(UnsettledReason::EffectPossible),
            _ if !grace_over => Verdict::InFlight,
            "injected" => Verdict::Notify(UnsettledReason::EffectPossible),
            _ if self.effect_possible || self.send_started || self.rendered_in_resume_turn => {
                Verdict::Notify(UnsettledReason::EffectPossible)
            }
            _ => Verdict::Notify(UnsettledReason::Unsettled),
        }
    }

    fn closed_verdict(&self, reason: UnsettledReason) -> Verdict {
        if self.effect_possible || self.rendered_in_resume_turn {
            return Verdict::Notify(UnsettledReason::EffectPossible);
        }
        Verdict::Notify(reason)
    }

    /// Typed fields only: the payload never reaches a notice.
    fn detail(&self) -> String {
        let mut detail = format!(
            "message_state={} attempt_state={}",
            self.state, self.attempt_state
        );
        for (label, value) in [
            ("disposition", &self.disposition),
            ("effect", &self.effect_classification),
            ("provider_error", &self.provider_error_class),
            ("error", &self.error_class),
        ] {
            let Some(value) = value else { continue };
            detail.push_str(&format!(" {label}={value}"));
        }
        if self.rendered_in_resume_turn {
            detail.push_str(" rendered_in_resume_turn=true");
        }
        clip(&detail, NOTICE_DETAIL_MAX_BYTES).to_string()
    }

    fn notice(&self, reason: UnsettledReason, delivery: Uuid) -> String {
        format!(
            "[mail-delivery-settlement] reason={} message={} delivery_session={delivery} \
             recipient={} detail: {}. {}",
            reason.as_str(),
            self.message,
            self.recipient,
            self.detail(),
            reason.action(),
        )
    }
}

/// Keyset position in `(created_at, id)` order.
type EvidenceCursor = (String, String);

/// One page of evidence after `after`: the parsed rows, the cursor of the last
/// row read and how many rows were read. A page shorter than `limit` is the last.
fn message_evidence_page(
    store: &Store,
    owner: Uuid,
    delivery: Uuid,
    after: Option<&EvidenceCursor>,
    limit: usize,
) -> Result<(Vec<MessageEvidence>, Option<EvidenceCursor>, usize)> {
    let mut statement = store.conn.prepare(
        "SELECT id, target_session_id, state, safe_error_class, attempt_state,
                terminal_disposition, effect_classification, provider_error_class,
                effect_possible, send_started, created_at, rendered
           FROM (
                SELECT m.id, m.target_session_id, m.state, m.safe_error_class,
                       a.attempt_state, a.terminal_disposition, a.effect_classification,
                       a.provider_error_class,
                       a.effect_possible_at IS NOT NULL
                         OR a.effect_classification IS 'effect_possible' AS effect_possible,
                       a.dispatching_at IS NOT NULL AS send_started, m.created_at,
                       EXISTS(SELECT 1 FROM resume_turn_mail_renderings r
                               WHERE r.message_id=m.id) AS rendered
                  FROM agent_message_delivery_attempts a
                  JOIN agent_messages m ON m.id=a.message_id
                 WHERE m.owner_session_id=?1 AND a.delivery_session_id=?2
                   AND a.attempt_number=(SELECT max(latest.attempt_number)
                                           FROM agent_message_delivery_attempts latest
                                          WHERE latest.message_id=a.message_id)
                UNION ALL
                -- #1028 (hub #7114): mail shown in a resume turn of this delivery
                -- session that never got an attempt there (a turn-end-only
                -- provider, or a final handoff with no tool call) settles with no
                -- attempt row, so the display fact is its only evidence.
                SELECT m.id, m.target_session_id, m.state, m.safe_error_class,
                       'none', NULL, NULL, NULL, 0, 0, m.created_at, 1
                  FROM agent_messages m
                 WHERE m.owner_session_id=?1
                   AND EXISTS(SELECT 1 FROM resume_turn_mail_renderings r
                               WHERE r.message_id=m.id AND r.delivery_session_id=?2)
                   AND NOT EXISTS(SELECT 1 FROM agent_message_delivery_attempts a
                                   WHERE a.message_id=m.id AND a.delivery_session_id=?2)
                )
          WHERE (?3 IS NULL OR (created_at, id) > (?3, ?4))
          ORDER BY created_at, id
          LIMIT ?5",
    )?;
    let limit_sql = i64::try_from(limit).unwrap_or(i64::MAX);
    let rows = statement.query_map(
        params![
            owner.to_string(),
            delivery.to_string(),
            after.map(|(at, _)| at.as_str()),
            after.map(|(_, id)| id.as_str()),
            limit_sql,
        ],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(10)?,
                MessageEvidence {
                    message: Uuid::nil(),
                    recipient: Uuid::nil(),
                    state: row.get(2)?,
                    error_class: row.get(3)?,
                    attempt_state: row.get(4)?,
                    disposition: row.get(5)?,
                    effect_classification: row.get(6)?,
                    provider_error_class: row.get(7)?,
                    effect_possible: row.get(8)?,
                    send_started: row.get(9)?,
                    rendered_in_resume_turn: row.get(11)?,
                },
            ))
        },
    )?;
    let mut evidence = Vec::new();
    let mut cursor = None;
    let mut read = 0;
    for row in rows {
        let (message, recipient, created_at, mut item) = row?;
        read += 1;
        cursor = Some((created_at, message.clone()));
        let (Ok(message), Ok(recipient)) = (Uuid::parse_str(&message), Uuid::parse_str(&recipient))
        else {
            continue;
        };
        item.message = message;
        item.recipient = recipient;
        evidence.push(item);
    }
    Ok((evidence, cursor, read))
}

/// A mail delivery watch at fire time.
pub struct MailWatchFire<'a> {
    pub job_id: Uuid,
    /// The sender: `wake_session_id` of the watch.
    pub owner: Uuid,
    /// The sender's current lineage tip.
    pub sender_tip: Uuid,
    /// The session the watch is armed on, which the attempts name.
    pub delivery: Uuid,
    /// The delivery session's lineage tip, whose row decided the fire.
    pub subject: &'a Session,
}

/// What the watch does after its messages were judged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MailWatchSettlement {
    /// A message is still inside the grace period, or this fire spent its write
    /// budget and the rest follow on the next: keep the watch armed.
    InFlight,
    /// The original watch must deliver this one digest line and await
    /// confirmation. The line covers every unsettled message of the watch.
    Deliver(Vec<String>),
    /// This many messages are covered by one durable escalation, so the watch
    /// can retire.
    Noticed(usize),
    /// Not a failed mail watch, or every message settled: an ordinary watch.
    Clear,
}

/// Give every unsettled message of a failed mail watch its retained notice row
/// and the whole batch one digest. A replay finds the rows by id and writes
/// nothing new.
///
/// # Errors
/// A persistence error, or `operator_todo_limit` from the escalation. The
/// notice rows stay, so the next fire retries only the escalation.
pub fn settle_failed_mail_watch(
    store: &Store,
    watch: &MailWatchFire<'_>,
    now: DateTime<Utc>,
) -> Result<MailWatchSettlement> {
    if watch.subject.status != SessionStatus::Failed || !store.automatic_watch(watch.job_id)?.mail {
        return Ok(MailWatchSettlement::Clear);
    }
    let grace_over = now - watch.subject.updated_at >= Duration::minutes(SETTLEMENT_GRACE_MINUTES);
    let mut unsettled: Vec<(MessageEvidence, UnsettledReason)> = Vec::new();
    let mut cursor: Option<EvidenceCursor> = None;
    loop {
        let (page, next, read) = message_evidence_page(
            store,
            watch.owner,
            watch.delivery,
            cursor.as_ref(),
            EVIDENCE_PAGE,
        )?;
        for item in page {
            match item.verdict(grace_over) {
                Verdict::InFlight => return Ok(MailWatchSettlement::InFlight),
                Verdict::Settled => {}
                Verdict::Notify(reason) => unsettled.push((item, reason)),
            }
        }
        match next {
            Some(next) if read == EVIDENCE_PAGE => cursor = Some(next),
            _ => break,
        }
    }
    if unsettled.is_empty() {
        return Ok(MailWatchSettlement::Clear);
    }
    let mut budget = NOTICE_WRITES_PER_PASS;
    for (item, reason) in &unsettled {
        if !ensure_notice(store, watch, item, *reason, now, &mut budget)? {
            return Ok(MailWatchSettlement::InFlight);
        }
    }
    let digest = digest_text(watch.delivery, &unsettled);
    if !sender_cannot_act(store, watch)? {
        return Ok(MailWatchSettlement::Deliver(vec![digest]));
    }
    let row = digest_row(store, watch, unsettled[0].0.message, digest, now)?;
    let refusal = match unsettled.as_slice() {
        [(_, only)] => only.as_str(),
        _ => "delivery_unsettled_batch",
    };
    store.escalate_undelivered_wake(&row, refusal, now)?;
    Ok(MailWatchSettlement::Noticed(unsettled.len()))
}

/// One line for the whole batch. A single message keeps its own notice text.
fn digest_text(delivery: Uuid, unsettled: &[(MessageEvidence, UnsettledReason)]) -> String {
    if let [(item, reason)] = unsettled {
        return item.notice(*reason, delivery);
    }
    let mut text = format!(
        "[mail-delivery-settlement] {} messages did not settle; delivery_session={delivery}; ",
        unsettled.len()
    );
    let entries: Vec<String> = unsettled
        .iter()
        .take(DIGEST_MAX_ENTRIES)
        .map(|(item, reason)| {
            format!(
                "reason={} message={} recipient={}",
                reason.as_str(),
                item.message,
                item.recipient
            )
        })
        .collect();
    text.push_str(&entries.join("; "));
    if unsettled.len() > DIGEST_MAX_ENTRIES {
        text.push_str(&format!(
            "; +{} more, each kept in the scheduled job named {NOTICE_NAME_PREFIX}<message id>",
            unsettled.len() - DIGEST_MAX_ENTRIES
        ));
    }
    let mut actions: Vec<&str> = Vec::new();
    for (_, reason) in unsettled {
        if !actions.contains(&reason.action()) {
            actions.push(reason.action());
        }
    }
    text.push_str(". ");
    text.push_str(&actions.join(" "));
    text
}

/// Whether a sibling watch must stay out of another watch's delivery: a moot
/// watch retires on its own tick, and a failed mail watch owes its per-message
/// notices first.
///
/// # Errors
/// A persistence error.
pub fn sibling_keeps_out(store: &Store, watch: &MailWatchFire<'_>) -> Result<bool> {
    if watch.subject.status == SessionStatus::Failed && store.automatic_watch(watch.job_id)?.mail {
        return Ok(true);
    }
    sender_cannot_act(store, watch)
}

/// The sender finished its work (#2501) or left the live set.
///
/// Call again under the recipient's spawn guard before delivery effects.
/// # Errors
/// A persistence error.
pub fn sender_cannot_act(store: &Store, watch: &MailWatchFire<'_>) -> Result<bool> {
    // #9043: a settled topology node never takes another turn, so its retained mail watch must escalate the failed delivery instead of resuming it.
    if store.mail_watch_owner_settled(watch.job_id)? {
        return Ok(true);
    }
    let retired = store.get_session(watch.sender_tip)?.is_some_and(|sender| {
        matches!(
            sender.status,
            SessionStatus::Archived | SessionStatus::Deleted
        )
    });
    if retired {
        return Ok(true);
    }
    store.finished_worker_launcher_watch(
        watch.sender_tip,
        &[watch.delivery, watch.subject.id],
        watch.job_id,
    )
}

/// A disabled per-message record and dedupe key. Only the original terminal
/// watch delivers, retaining confirmation, bounded recovery and routing on
/// every fire. Inserting this row is never evidence of delivery. Returns false,
/// writing nothing, when the row is missing and `budget` is spent.
fn ensure_notice(
    store: &Store,
    watch: &MailWatchFire<'_>,
    item: &MessageEvidence,
    reason: UnsettledReason,
    now: DateTime<Utc>,
    budget: &mut usize,
) -> Result<bool> {
    let id = Uuid::new_v5(&NOTICE_NAMESPACE, item.message.as_bytes());
    if store.get_scheduled_job(&id)?.is_some() {
        return Ok(true);
    }
    if *budget == 0 {
        return Ok(false);
    }
    *budget -= 1;
    store.insert_scheduled_job(&disabled_row(
        store,
        watch,
        id,
        format!("{NOTICE_NAME_PREFIX}{}", item.message),
        item.notice(reason, watch.delivery),
        now,
    )?)?;
    Ok(true)
}

/// The batch digest an escalation retains, keyed by sender and delivery
/// session. A replay reuses the first row.
fn digest_row(
    store: &Store,
    watch: &MailWatchFire<'_>,
    first_message: Uuid,
    digest: String,
    now: DateTime<Utc>,
) -> Result<ScheduledJob> {
    let mut key = watch.owner.as_bytes().to_vec();
    key.extend_from_slice(watch.delivery.as_bytes());
    let id = Uuid::new_v5(&NOTICE_NAMESPACE, &key);
    if let Some(existing) = store.get_scheduled_job(&id)? {
        return Ok(existing);
    }
    let row = disabled_row(
        store,
        watch,
        id,
        // The name is what the escalation shows, so it carries one coordinate.
        format!(
            "{DIGEST_NAME_PREFIX}{}:{}:first-message={first_message}",
            watch.delivery, watch.owner
        ),
        digest,
        now,
    )?;
    store.insert_scheduled_job(&row)?;
    Ok(row)
}

fn disabled_row(
    store: &Store,
    watch: &MailWatchFire<'_>,
    id: Uuid,
    name: String,
    message: String,
    now: DateTime<Utc>,
) -> Result<ScheduledJob> {
    let project_id = store
        .get_session(watch.sender_tip)?
        .and_then(|sender| sender.project_id);
    Ok(ScheduledJob {
        id,
        name,
        message,
        schedule: ScheduleSpec {
            recurrence: Recurrence::Once,
            anchor: now,
        },
        last_fired_at: None,
        next_fire_at: now,
        enabled: false,
        working_dir: None,
        provider: None,
        model: None,
        project_id,
        created_at: now,
        updated_at: now,
        wake_mode: WakeMode::Resume,
        wake_session_id: Some(watch.sender_tip),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::agent_coordination::{
        ClaimAgentMessageOutcome, ClaimAgentMessageRequest, NoEffectDisposition,
    };
    use crate::store::manager_coordinator::tests::fixture;
    use rsi_common::agent_coordination::{
        AgentMessageStateV1, AgentSendMessageRequestV1, BoundaryAdmissionV1,
        BoundaryCapabilityKindV1, BoundaryClassificationV1, BoundaryProviderKindV1,
        MessageAttemptFenceV1,
    };
    use rsi_common::types::{ConversationEvent, EventType, Role, SessionKind};
    use rsid_store::test_support::test_session;

    const PAYLOAD: &str = "the private mail body";

    struct Mail {
        store: Store,
        owner: Uuid,
        target: Uuid,
        invocation: Option<Uuid>,
    }

    fn insert_task(store: &Store, parent: Option<Uuid>, project: Option<Uuid>) -> Uuid {
        let mut row = test_session(Uuid::new_v4(), std::path::PathBuf::from("/tmp"));
        row.session_kind = SessionKind::Task;
        row.status = SessionStatus::Running;
        row.parent_id = parent;
        row.project_id = project;
        store.insert_session(&row).expect("insert session");
        row.id
    }

    impl Mail {
        fn new() -> Self {
            let store = Store::open_in_memory().expect("store");
            let owner = insert_task(&store, None, None);
            let target = insert_task(&store, None, None);
            Self {
                store,
                owner,
                target,
                invocation: None,
            }
        }

        /// A sender with a parent, so its handoff can finish it (#2501).
        fn with_covered_sender(project: Option<Uuid>, store: Store) -> Self {
            let parent = insert_task(&store, None, project);
            let owner = insert_task(&store, Some(parent), project);
            let target = insert_task(&store, None, project);
            Self {
                store,
                owner,
                target,
                invocation: None,
            }
        }

        /// Accept and claim through the real transactions.
        fn claim(&mut self, key: &str) -> (Uuid, MessageAttemptFenceV1) {
            let invocation = Uuid::new_v4();
            let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
            self.store
                .conn
                .execute(
                    "INSERT INTO model_invocations (
                         id, purpose, invocation_kind, foreground, paid_risk,
                         admission_status, status, trigger_source, session_id,
                         policy_snapshot_json, created_at, started_at
                     ) VALUES (?1, 'agent.message.delivery', 'model', 'background', 'paid_capable',
                         'admitted', 'running', 'watch_notice_tests', ?2, '{}', ?3, ?3)",
                    params![invocation.to_string(), self.target.to_string(), now],
                )
                .expect("insert invocation");
            let message = self
                .store
                .accept_agent_message(
                    self.owner,
                    None,
                    &AgentSendMessageRequestV1 {
                        target_session_id: self.target,
                        message: PAYLOAD.to_string(),
                        idempotency_key: key.to_string(),
                        expires_at: None,
                    },
                )
                .expect("accept")
                .receipt()
                .message_id;
            let outcome = self
                .store
                .claim_agent_message_exact(&ClaimAgentMessageRequest {
                    message_id: message,
                    owner_session_id: self.owner,
                    logical_root_session_id: self.target,
                    expected_state_version: 0,
                    expected_current_attempt_number: None,
                    delivery_session_id: self.target,
                    expected_session_generation: 0,
                    expected_prior_model_invocation_id: self.invocation,
                    delivery_model_invocation_id: invocation,
                    delivery_boot_id: Uuid::new_v4(),
                    claim_token: Uuid::new_v4(),
                    provider_kind: BoundaryProviderKindV1::Harness,
                    claim_expires_at: Utc::now() + Duration::seconds(120),
                    authority_id: Uuid::new_v4(),
                })
                .expect("claim");
            let ClaimAgentMessageOutcome::Claimed(fence) = outcome else {
                panic!("the claim must commit: {outcome:?}");
            };
            self.invocation = Some(invocation);
            (message, fence)
        }

        fn admit(
            &self,
            fence: &MessageAttemptFenceV1,
            classification: BoundaryClassificationV1,
            disposition: NoEffectDisposition,
        ) {
            self.store
                .record_agent_message_admission(
                    fence,
                    &BoundaryAdmissionV1 {
                        provider_kind: BoundaryProviderKindV1::Harness,
                        capability_kind: BoundaryCapabilityKindV1::HarnessToolBoundary,
                        delivery_session_id: fence.delivery_session_id,
                        session_generation: fence.delivery_session_generation,
                        model_invocation_id: fence.delivery_model_invocation_id,
                        native_turn_id: None,
                        classification,
                        provider_error_class: None,
                    },
                    disposition,
                    Uuid::new_v4(),
                )
                .expect("admission");
        }

        fn fail_with_no_effect(&self, fence: &MessageAttemptFenceV1) {
            self.admit(
                fence,
                BoundaryClassificationV1::RejectedBeforeEffect,
                NoEffectDisposition::Failed,
            );
        }

        fn watch_id(&self) -> Uuid {
            self.store
                .list_scheduled_jobs()
                .unwrap()
                .into_iter()
                .find(|job| {
                    job.wake_session_id == Some(self.owner)
                        && job.wake_mode == WakeMode::OnTerminal(self.target)
                })
                .expect("the claim armed the delivery watch")
                .id
        }

        fn settle_at(&self, now: DateTime<Utc>) -> MailWatchSettlement {
            self.store
                .update_session_status(self.target, SessionStatus::Failed)
                .expect("fail the delivery session");
            let subject = self.store.get_session(self.target).unwrap().unwrap();
            settle_failed_mail_watch(
                &self.store,
                &MailWatchFire {
                    job_id: self.watch_id(),
                    owner: self.owner,
                    sender_tip: self.owner,
                    delivery: self.target,
                    subject: &subject,
                },
                now,
            )
            .expect("settle")
        }

        fn settle(&self) -> MailWatchSettlement {
            self.settle_at(Utc::now())
        }

        fn after_grace(&self) -> MailWatchSettlement {
            self.settle_at(Utc::now() + Duration::minutes(SETTLEMENT_GRACE_MINUTES + 1))
        }

        fn notices(&self) -> Vec<ScheduledJob> {
            self.store
                .list_scheduled_jobs()
                .unwrap()
                .into_iter()
                .filter(|job| job.name.starts_with(NOTICE_NAME_PREFIX))
                .collect()
        }

        fn write_handoff(&self) {
            let at = (Utc::now() + Duration::seconds(1))
                .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
            self.store
                .conn
                .execute(
                    "INSERT INTO conversation_events(session_id,sequence,event_type,role,content,created_at)
                     VALUES(?1,1,'Message','Assistant',?2,?3)",
                    params![
                        self.owner.to_string(),
                        "PIPELINE HANDOFF — IMPLEMENTATION:\nstatus: complete",
                        at
                    ],
                )
                .expect("insert handoff");
        }
    }

    #[test]
    fn a_failed_message_gets_one_notice_with_reason_and_coordinate_for_a_live_sender() {
        let mut mail = Mail::new();
        let (message, fence) = mail.claim("one");
        mail.fail_with_no_effect(&fence);

        assert_delivery(mail.settle(), 1);
        assert_delivery(mail.settle(), 1);

        let notices = mail.notices();
        assert_eq!(notices.len(), 1, "a replay writes no second notice");
        let notice = &notices[0];
        assert!(!notice.enabled, "the original watch owns delivery");
        assert_eq!(notice.wake_session_id, Some(mail.owner));
        assert_eq!(notice.wake_mode, WakeMode::Resume);
        for fact in [
            "reason=delivery_failed".to_string(),
            format!("message={message}"),
            format!("delivery_session={}", mail.target),
            format!("recipient={}", mail.target),
        ] {
            assert!(notice.message.contains(&fact), "{fact}: {}", notice.message);
        }
        assert!(!notice.message.contains(PAYLOAD));
    }

    fn assert_delivery(settlement: MailWatchSettlement, count: usize) {
        let MailWatchSettlement::Deliver(messages) = settlement else {
            panic!("original watch must deliver: {settlement:?}");
        };
        assert_eq!(messages.len(), count);
        assert!(
            messages
                .iter()
                .all(|message| message.contains("[mail-delivery-settlement]"))
        );
    }

    fn assert_one_digest(settlement: MailWatchSettlement) -> String {
        let MailWatchSettlement::Deliver(mut lines) = settlement else {
            panic!("original watch must deliver: {settlement:?}");
        };
        assert_eq!(lines.len(), 1, "one digest line for the whole batch");
        lines.remove(0)
    }

    #[test]
    fn two_messages_sharing_a_watch_get_one_digest_and_keep_their_own_rows() {
        let mut mail = Mail::new();
        let (first, first_fence) = mail.claim("first");
        let (second, second_fence) = mail.claim("second");
        mail.fail_with_no_effect(&first_fence);
        mail.fail_with_no_effect(&second_fence);

        let digest = assert_one_digest(mail.settle());
        assert_eq!(assert_one_digest(mail.settle()), digest, "replay");
        for message in [first, second] {
            assert!(digest.contains(&format!("message={message}")), "{digest}");
        }
        assert!(digest.contains("2 messages"), "{digest}");

        let notices = mail.notices();
        assert_eq!(notices.len(), 2, "every coordinate keeps its own row");
        for message in [first, second] {
            let matching = notices
                .iter()
                .filter(|notice| notice.message.contains(&format!("message={message}")))
                .count();
            assert_eq!(matching, 1, "{message} has its own notice");
        }
    }

    /// Fail `count` messages on the one delivery session.
    fn failed_batch(mail: &mut Mail, count: usize) -> Vec<Uuid> {
        (0..count)
            .map(|index| {
                let (message, fence) = mail.claim(&format!("batch-{index}"));
                mail.fail_with_no_effect(&fence);
                message
            })
            .collect()
    }

    fn escalations(mail: &Mail) -> Vec<ScheduledJob> {
        mail.store
            .list_scheduled_jobs()
            .unwrap()
            .into_iter()
            .filter(|job| job.name.starts_with("gone-wake-escalation:"))
            .collect()
    }

    #[test]
    fn a_large_batch_for_a_live_sender_is_one_bounded_digest_over_all_rows() {
        let mut mail = Mail::new();
        let total = NOTICE_WRITES_PER_PASS + EVIDENCE_PAGE + 3;
        let messages = failed_batch(&mut mail, total);

        let mut ticks = 0;
        let digest = loop {
            ticks += 1;
            assert!(ticks <= 4, "settlement must keep progressing");
            match mail.settle() {
                MailWatchSettlement::InFlight => {
                    assert!(mail.notices().len() <= ticks * NOTICE_WRITES_PER_PASS);
                }
                other => break assert_one_digest(other),
            }
        };
        assert_eq!(ticks, 3, "each fire writes at most the budget");
        assert_eq!(mail.notices().len(), total, "no coordinate is dropped");
        assert!(digest.contains(&format!("{total} messages")), "{digest}");
        assert!(
            digest.contains(&format!("+{} more", total - DIGEST_MAX_ENTRIES)),
            "{digest}"
        );
        assert!(
            digest.contains(&format!("message={}", messages[0])),
            "{digest}"
        );
        assert!(
            !digest.contains(&format!("message={}", messages[total - 1])),
            "the digest stays bounded: {digest}"
        );
        assert!(digest.len() < 4096, "{}", digest.len());
    }

    #[test]
    fn a_large_finished_sender_batch_is_one_todo_that_survives_a_full_list_and_replay() {
        let store = Store::open_in_memory().expect("store");
        let mut mail = Mail::with_covered_sender(None, store);
        let total = NOTICE_WRITES_PER_PASS + 6;
        failed_batch(&mut mail, total);
        mail.write_handoff();
        let cap = rsi_common::operator_todos::OPERATOR_TODO_MAX_OPEN_PER_SCOPE;
        let fillers: Vec<String> = (0..cap).map(|index| format!("filler-{index}")).collect();
        for key in &fillers {
            mail.store
                .operator_todo_system_notice(key, None, "filler", "fill the list", 3)
                .expect("filler");
        }

        // The first fire writes the budget of rows and waits for the rest.
        assert_eq!(mail.settle(), MailWatchSettlement::InFlight);
        // The next fire writes the remaining rows, but a full list refuses the
        // one escalation.
        let job_id = mail.watch_id();
        let fire = |mail: &Mail| {
            let subject = mail.store.get_session(mail.target).unwrap().unwrap();
            settle_failed_mail_watch(
                &mail.store,
                &MailWatchFire {
                    job_id,
                    owner: mail.owner,
                    sender_tip: mail.owner,
                    delivery: mail.target,
                    subject: &subject,
                },
                Utc::now(),
            )
        };
        assert!(fire(&mail).is_err(), "a full list propagates the refusal");
        assert_eq!(mail.notices().len(), total, "the rows stay for the retry");

        mail.store
            .operator_todo_system_resolve(&fillers[0], "capacity drained")
            .expect("free one slot");
        assert_eq!(
            fire(&mail).expect("progress after capacity drains"),
            MailWatchSettlement::Noticed(total)
        );
        assert_eq!(
            fire(&mail).expect("replay"),
            MailWatchSettlement::Noticed(total)
        );
        let open = mail.store.operator_todo_list(None).unwrap().open;
        let ours: Vec<_> = open
            .iter()
            .filter(|todo| !todo.title.starts_with("filler"))
            .collect();
        assert_eq!(ours.len(), 1, "one item for {total} messages");
    }

    #[test]
    fn a_finished_sender_batch_gets_one_manager_escalation() {
        let store = Store::open_in_memory().expect("store");
        let (config, _) = fixture(&store, Default::default());
        let seat = config.current_session_id.unwrap();
        let mut mail = Mail::with_covered_sender(Some(config.project_id), store);
        let messages = failed_batch(&mut mail, 3);
        mail.write_handoff();

        assert_eq!(mail.settle(), MailWatchSettlement::Noticed(3));
        assert_eq!(mail.settle(), MailWatchSettlement::Noticed(3), "replay");

        let escalations = escalations(&mail);
        assert_eq!(escalations.len(), 1);
        assert_eq!(escalations[0].wake_session_id, Some(seat));
        for message in messages {
            assert!(
                escalations[0].message.contains(&message.to_string()),
                "{}",
                escalations[0].message
            );
        }
        assert_eq!(mail.notices().len(), 3);
    }

    #[test]
    fn an_acknowledged_message_gets_no_notice() {
        let mut mail = Mail::new();
        let (_, fence) = mail.claim("ack");
        mail.admit(
            &fence,
            BoundaryClassificationV1::AdmittedEffectPossible,
            NoEffectDisposition::Requeue,
        );
        let event = ConversationEvent {
            id: 0,
            session_id: mail.target,
            sequence: 1,
            event_type: EventType::Message,
            role: Some(Role::Assistant),
            created_at: Utc::now(),
            content: "the provider answered".to_string(),
            tool_name: None,
            tool_input: None,
            offload_id: None,
            tool_use_id: None,
            metadata: None,
        };
        mail.store
            .insert_event_and_acknowledge_agent_message(&fence, &event, None, None, Uuid::new_v4())
            .expect("acknowledge");

        assert_eq!(mail.settle(), MailWatchSettlement::Clear);
        assert!(mail.notices().is_empty());
    }

    /// #1032: a message shown in a resume turn and then expired with a NULL
    /// attempt is never claimed, so only the display arms the sender's mail
    /// watch. Show, expire, fire that watch: the sender gets the notice.
    #[test]
    fn mail_shown_then_expired_with_no_attempt_notifies_the_sender_when_the_watch_fires() {
        let mail = Mail::new();
        let message = mail
            .store
            .accept_agent_message(
                mail.owner,
                None,
                &AgentSendMessageRequestV1 {
                    target_session_id: mail.target,
                    message: PAYLOAD.to_string(),
                    idempotency_key: "shown-then-expired".to_string(),
                    expires_at: Some(
                        DateTime::parse_from_rfc3339("2020-01-01T00:00:00Z")
                            .expect("fixed timestamp")
                            .with_timezone(&Utc),
                    ),
                },
            )
            .expect("accept")
            .receipt()
            .message_id;
        assert!(
            mail.store
                .list_scheduled_jobs()
                .unwrap()
                .iter()
                .all(|job| !mail.store.automatic_watch(job.id).unwrap().mail),
            "an unclaimed message arms no watch by itself"
        );

        mail.store
            .record_resume_mail_rendered(Uuid::new_v4(), mail.target, &[message])
            .expect("record the display");
        // Replaying the display reuses the one enabled watch.
        mail.store
            .record_resume_mail_rendered(Uuid::new_v4(), mail.target, &[message])
            .expect("replay the display");
        let watches: Vec<ScheduledJob> = mail
            .store
            .list_scheduled_jobs()
            .unwrap()
            .into_iter()
            .filter(|job| mail.store.automatic_watch(job.id).unwrap().mail && job.enabled)
            .collect();
        assert_eq!(watches.len(), 1, "the display arms one reusable watch");
        let watch = &watches[0];
        assert_eq!(watch.wake_session_id, Some(mail.owner));
        assert_eq!(watch.wake_mode, WakeMode::OnTerminal(mail.target));

        mail.store
            .expire_queued_agent_message_v1(message, Uuid::new_v4())
            .expect("the reconciler expires the unclaimed message");

        // The delivery session ends; the armed watch fires through settlement.
        mail.store
            .update_session_status(mail.target, SessionStatus::Failed)
            .expect("fail the delivery session");
        let subject = mail.store.get_session(mail.target).unwrap().unwrap();
        let settlement = settle_failed_mail_watch(
            &mail.store,
            &MailWatchFire {
                job_id: watch.id,
                owner: mail.owner,
                sender_tip: mail.owner,
                delivery: mail.target,
                subject: &subject,
            },
            Utc::now(),
        )
        .expect("settle");
        let line = assert_one_digest(settlement);
        for fact in [
            "reason=delivery_effect_possible".to_string(),
            format!("message={message}"),
            format!("delivery_session={}", mail.target),
            "rendered_in_resume_turn=true".to_string(),
        ] {
            assert!(line.contains(&fact), "{fact}: {line}");
        }
        assert!(!line.contains(PAYLOAD));
        assert_eq!(mail.notices().len(), 1, "one retained notice row");
    }
    #[test]
    fn an_uncertain_attempt_is_reported_as_effect_possible_at_once() {
        let mut mail = Mail::new();
        let (_, fence) = mail.claim("uncertain");
        mail.store
            .mark_agent_message_attempt_dispatching(&fence)
            .expect("dispatching");
        mail.store
            .mark_crashed_agent_message_attempt_uncertain_v1(
                fence.message_id,
                1,
                AgentMessageStateV1::Claimed,
                Uuid::new_v4(),
                Uuid::new_v4(),
            )
            .expect("uncertain");

        assert_delivery(mail.settle(), 1);
        let notice = &mail.notices()[0].message;
        assert!(
            notice.contains("reason=delivery_effect_possible"),
            "{notice}"
        );
        assert!(notice.contains("may have reached"), "{notice}");
        assert!(!notice.contains("reason=delivery_failed"), "{notice}");
    }

    #[test]
    fn an_in_flight_message_holds_the_watch_until_the_grace_period_ends() {
        let mut mail = Mail::new();
        mail.claim("in-flight");
        assert_eq!(mail.settle(), MailWatchSettlement::InFlight);
        assert!(mail.notices().is_empty());

        assert_delivery(mail.after_grace(), 1);
        let notice = mail.notices()[0].message.clone();
        assert!(notice.contains("reason=delivery_unsettled"), "{notice}");
    }

    #[test]
    fn an_in_flight_message_past_its_send_start_is_effect_possible_after_grace() {
        let mut mail = Mail::new();
        let (_, fence) = mail.claim("sent");
        mail.store
            .mark_agent_message_attempt_dispatching(&fence)
            .expect("dispatching");

        assert_delivery(mail.after_grace(), 1);
        let notice = mail.notices()[0].message.clone();
        assert!(
            notice.contains("reason=delivery_effect_possible"),
            "{notice}"
        );
    }

    #[test]
    fn a_finished_sender_gets_no_wake_and_the_manager_seat_gets_one_escalation() {
        let store = Store::open_in_memory().expect("store");
        let (config, _) = fixture(&store, Default::default());
        let seat = config.current_session_id.unwrap();
        let mut mail = Mail::with_covered_sender(Some(config.project_id), store);
        let (message, fence) = mail.claim("finished");
        mail.fail_with_no_effect(&fence);
        mail.write_handoff();

        assert_eq!(mail.settle(), MailWatchSettlement::Noticed(1));
        assert_eq!(mail.settle(), MailWatchSettlement::Noticed(1), "replay");

        let notices = mail.notices();
        assert_eq!(notices.len(), 1);
        assert!(!notices[0].enabled, "the finished sender is not woken");
        let escalations: Vec<_> = mail
            .store
            .list_scheduled_jobs()
            .unwrap()
            .into_iter()
            .filter(|job| job.name.starts_with("gone-wake-escalation:"))
            .collect();
        assert_eq!(escalations.len(), 1);
        assert_eq!(escalations[0].wake_session_id, Some(seat));
        assert!(escalations[0].message.contains("reason=delivery_failed"));
        assert!(escalations[0].message.contains(&message.to_string()));
    }

    // #9043: a settled topology node keeps its mail watch only as the failed-delivery notice, so a live sender that owns no further turn escalates instead of being woken.
    #[test]
    fn a_settled_node_owner_escalates_its_failed_mail_instead_of_waking_9043() {
        let store = Store::open_in_memory().expect("store");
        let (config, _) = fixture(&store, Default::default());
        let mut mail = Mail::with_covered_sender(Some(config.project_id), store);
        let (message, fence) = mail.claim("settled-owner");
        mail.fail_with_no_effect(&fence);
        rsid_core::automatic_watch::mark_owner_settled_on(
            &mail.store.conn,
            mail.watch_id(),
            "topology_settled",
        )
        .expect("mark owner settled");

        assert_eq!(mail.settle(), MailWatchSettlement::Noticed(1));
        assert_eq!(mail.settle(), MailWatchSettlement::Noticed(1), "replay");
        let notices = mail.notices();
        assert_eq!(notices.len(), 1);
        assert!(!notices[0].enabled, "a settled owner is never woken");
        let escalations = escalations(&mail);
        assert_eq!(escalations.len(), 1, "{escalations:?}");
        assert!(escalations[0].message.contains(&message.to_string()));
    }

    #[test]
    fn a_finished_sender_with_no_manager_leaves_one_operator_todo() {
        let store = Store::open_in_memory().expect("store");
        let mut mail = Mail::with_covered_sender(None, store);
        let (message, fence) = mail.claim("no-seat");
        mail.fail_with_no_effect(&fence);
        mail.write_handoff();

        mail.settle();
        mail.settle();

        let open = mail.store.operator_todo_list(None).unwrap().open;
        assert_eq!(open.len(), 1);
        assert!(
            open[0].how.contains(&message.to_string()),
            "{}",
            open[0].how
        );
    }

    #[test]
    fn a_requeued_message_holds_the_watch_while_it_can_still_be_delivered() {
        let mut mail = Mail::new();
        let (_, fence) = mail.claim("requeued");
        mail.admit(
            &fence,
            BoundaryClassificationV1::RejectedBeforeEffect,
            NoEffectDisposition::Requeue,
        );
        assert_eq!(mail.settle(), MailWatchSettlement::InFlight);
    }

    fn evidence(state: &str, effect_possible: bool, send_started: bool) -> MessageEvidence {
        MessageEvidence {
            message: Uuid::nil(),
            recipient: Uuid::nil(),
            state: state.to_string(),
            error_class: None,
            attempt_state: "terminal".to_string(),
            disposition: None,
            effect_classification: None,
            provider_error_class: None,
            effect_possible,
            send_started,
            rendered_in_resume_turn: false,
        }
    }

    #[test]
    fn verdicts_never_claim_failure_for_an_effect_possible_attempt() {
        use UnsettledReason::{EffectPossible, Expired, Failed, Unsettled};
        let notify = Verdict::Notify;
        for (state, effect, sent, grace, expected) in [
            ("acknowledged", false, false, false, Verdict::Settled),
            ("failed", false, false, false, notify(Failed)),
            ("failed", true, true, false, notify(EffectPossible)),
            ("expired", false, false, false, notify(Expired)),
            ("expired", true, true, false, notify(EffectPossible)),
            ("uncertain", true, true, false, notify(EffectPossible)),
            ("injected", true, true, false, Verdict::InFlight),
            ("injected", true, true, true, notify(EffectPossible)),
            ("claimed", false, false, false, Verdict::InFlight),
            ("claimed", false, false, true, notify(Unsettled)),
            ("claimed", false, true, true, notify(EffectPossible)),
            ("queued", false, false, true, notify(Unsettled)),
        ] {
            assert_eq!(
                evidence(state, effect, sent).verdict(grace),
                expected,
                "{state} effect={effect} sent={sent} grace_over={grace}"
            );
        }
    }

    /// #1023: mail shown to the recipient in its resume turn is never reported
    /// as a settled-without-effect failure or expiry, whatever its attempt says.
    #[test]
    fn mail_shown_in_a_resume_turn_is_reported_as_possibly_acted_on() {
        for state in ["failed", "expired"] {
            let mut item = evidence(state, false, false);
            item.rendered_in_resume_turn = true;
            assert_eq!(
                item.verdict(false),
                Verdict::Notify(UnsettledReason::EffectPossible),
                "{state}"
            );
            assert!(item.detail().contains("rendered_in_resume_turn=true"));
        }
    }

    impl Mail {
        /// Accept mail with a durable expiry in the past and no claim, so it
        /// never gets an attempt row.
        fn accept_attempt_less(&self, key: &str, past_expiry: bool) -> Uuid {
            let expires_at = past_expiry.then(|| {
                DateTime::parse_from_rfc3339("2020-01-01T00:00:00Z")
                    .expect("fixed timestamp")
                    .with_timezone(&Utc)
            });
            self.store
                .accept_agent_message(
                    self.owner,
                    None,
                    &AgentSendMessageRequestV1 {
                        target_session_id: self.target,
                        message: PAYLOAD.to_string(),
                        idempotency_key: key.to_string(),
                        expires_at,
                    },
                )
                .expect("accept")
                .receipt()
                .message_id
        }

        fn show_in_resume_turn(&self, message: Uuid) {
            self.store
                .record_resume_mail_rendered(Uuid::new_v4(), self.target, &[message])
                .expect("record the display");
        }
    }

    /// #1028 (hub #7114): mail shown in a resume turn that then expires with no
    /// attempt row still reaches the sender, as effect-possible with the display
    /// fact; the same expiry without a display writes no notice.
    #[test]
    fn attempt_less_expired_mail_shown_in_a_resume_turn_is_reported_as_shown() {
        let mail = Mail::new();
        let unshown = mail.accept_attempt_less("unshown", true);
        let shown = mail.accept_attempt_less("shown", true);
        for message in [unshown, shown] {
            mail.store
                .expire_queued_agent_message_v1(message, Uuid::new_v4())
                .expect("expire with a null attempt");
        }
        mail.show_in_resume_turn(shown);

        let digest = assert_one_digest(mail.settle());
        assert!(digest.contains(&format!("message={shown}")), "{digest}");
        assert!(!digest.contains(&unshown.to_string()), "{digest}");
        for fact in [
            "reason=delivery_effect_possible",
            "message_state=expired",
            "attempt_state=none",
            "rendered_in_resume_turn=true",
        ] {
            assert!(digest.contains(fact), "{fact}: {digest}");
        }
        assert!(!digest.contains(PAYLOAD));
    }

    /// The same display, with the message still queued when the grace ends,
    /// is effect-possible rather than merely unsettled.
    #[test]
    fn attempt_less_queued_mail_shown_in_a_resume_turn_is_effect_possible_after_grace() {
        let mail = Mail::new();
        let shown = mail.accept_attempt_less("shown-queued", false);
        mail.show_in_resume_turn(shown);
        let digest = assert_one_digest(mail.after_grace());
        assert!(
            digest.contains("reason=delivery_effect_possible"),
            "{digest}"
        );
        assert!(digest.contains("rendered_in_resume_turn=true"), "{digest}");
    }

    #[test]
    fn notice_detail_is_bounded_on_a_character_boundary() {
        let mut item = evidence("failed", false, false);
        item.provider_error_class = Some("é".repeat(400));
        assert!(item.detail().len() <= NOTICE_DETAIL_MAX_BYTES);
        assert!(item.detail().starts_with("message_state=failed"));
    }

    fn bare_row() -> Session {
        let mut row = test_session(Uuid::new_v4(), std::path::PathBuf::from("/tmp"));
        row.title = None;
        row.status = SessionStatus::Failed;
        row
    }

    #[test]
    fn a_watch_line_with_no_title_or_note_names_the_session_and_cause() {
        let mut row = bare_row();
        row.terminal_reason = Some("provider_exit".to_string());
        let line = compose_watch_line(&row, Some(false), false, None, None, "  ");
        assert!(line.contains(&row.id.to_string()), "{line}");
        assert!(line.contains("cause: provider_exit"), "{line}");
        assert!(line.contains("AgentReadSessionEvents"), "{line}");

        row.terminal_reason = None;
        let line = compose_watch_line(&row, Some(false), false, None, None, "");
        assert!(line.contains("cause: not recorded"), "{line}");
    }

    #[test]
    fn a_titled_or_noted_watch_line_keeps_its_form() {
        let mut row = bare_row();
        let noted = compose_watch_line(&row, None, false, None, None, "the arm note");
        assert!(noted.ends_with(" — note: the arm note"), "{noted}");
        row.title = Some("worker".to_string());
        let titled = compose_watch_line(&row, None, false, None, None, "");
        assert!(titled.ends_with("\"worker\" → Failed"), "{titled}");
    }
}
