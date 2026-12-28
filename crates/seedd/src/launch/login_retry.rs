//! A Claude turn refused for its login, in a sandbox that holds a copy of it,
//! gets that copy renewed and one more try: the operator's own CLI may have
//! renewed the login since the last sweep, which ends the old access token.
//!
//! The try is a second admitted invocation (one admits one CLI run) in the
//! same turn: the session stays `Running`, and Claude resumes its conversation.

use rsid_store::store_support::provider_defaults::{
    PROVIDER_AUTH_INVALID_STOP_REASON, PROVIDER_LOGIN_REQUIRED_STOP_REASON,
};

use super::*;

const RETRYING: &str = "Claude refused this session's login. Its copy of your login was renewed and the turn is tried once more.";
const SIGN_IN: &str = "Claude refused this session's login. Sign in again on the host (run `claude`, then `/login`), then continue the session.";

/// The second try: what takes the place of the first one's.
pub(super) struct Attempt {
    pub permit: AdmissionPermit,
    pub process: ProviderProcess,
    pub kill_guard: ProcessTerminateGuard,
    pub events: mpsc::Receiver<StreamEvent>,
    pub token_guard: crate::tokens::TurnTokenGuard,
    pub redaction_guard: crate::tokens::RedactionVerifierGuard,
    /// The conversation it resumes, when the first try got as far as naming one.
    pub native: Option<String>,
}

pub(super) enum Retry {
    Started(Box<Attempt>),
    /// No copy to renew, or no second start: the first try's end stands.
    No,
    /// The second provider could not be proven gone; the row is left to recovery.
    Unproven(Uuid, String),
}

fn refused(session: &Session, result: TerminalResult) -> bool {
    session.provider == SessionProvider::Claude
        && matches!(result, TerminalResult::ProviderError)
        && matches!(
            session.stop_reason.as_deref(),
            Some(PROVIDER_AUTH_INVALID_STOP_REASON | PROVIDER_LOGIN_REQUIRED_STOP_REASON)
        )
}

async fn say(daemon: &Daemon, session_id: Uuid, sequence: &mut i32, text: &str) {
    *sequence += 1;
    let event = ConversationEvent {
        id: 0,
        session_id,
        sequence: *sequence,
        event_type: EventType::System,
        role: None,
        content: format!("[{}] {text}", rsi_common::identity::DAEMON_BINARY),
        tool_name: None,
        tool_input: None,
        created_at: chrono::Utc::now(),
        offload_id: None,
        tool_use_id: None,
        metadata: None,
    };
    if let Err(error) = daemon.persistence.insert_event(event).await {
        tracing::warn!(%session_id, %error, "could not record a login notice");
    }
}

/// Tell the operator what to do about a turn that ends refused for its login.
pub(super) async fn ask_for_login(
    daemon: &Daemon,
    session: &Session,
    result: TerminalResult,
    sequence: &mut i32,
) {
    if refused(session, result) {
        say(daemon, session.id, sequence, SIGN_IN).await;
    }
}

/// Put the operator's current login into the sandbox's copy. `false` when the
/// sandbox has none or the operator has nothing usable to give.
async fn renew_copy(daemon: &Daemon, session: &Session) -> bool {
    let Some(root) = session.sandbox_root.clone() else {
        return false;
    };
    let base = daemon.sandboxes.base().to_owned();
    let session_id = session.id;
    let renewed = tokio::task::spawn_blocking(move || {
        checked_login_root(&base, session_id, &root)?;
        rsid_providers::worker_isolation::renew_claude_login_copy(&root)
    })
    .await
    .map_err(|error| error.to_string())
    .and_then(|result| result);
    renewed.unwrap_or_else(|detail| {
        tracing::warn!(%session_id, %detail, "could not renew the sandbox login copy");
        false
    })
}

/// What the stream loop of a turn holds when its provider has said its last.
pub(super) struct Ended<'a> {
    pub session: &'a mut Session,
    pub result: TerminalResult,
    pub config: &'a LaunchConfig,
    pub permit: &'a AdmissionPermit,
    pub process: &'a mut ProviderProcess,
    pub kill_guard: &'a mut ProcessTerminateGuard,
    pub token_guard: &'a crate::tokens::TurnTokenGuard,
    pub sequence: &'a mut i32,
    pub wall_ms: Option<u64>,
}

/// Start the second try of a turn refused for its login, if it may have one.
pub(super) async fn retry(
    daemon: &Arc<Daemon>,
    cancel: &CancellationToken,
    slot: &Arc<TurnSlot>,
    ended: Ended<'_>,
) -> Retry {
    let Ended {
        session,
        result,
        config,
        permit,
        process,
        kill_guard,
        token_guard,
        sequence,
        wall_ms,
    } = ended;
    tracing::warn!(?result, stop = ?session.stop_reason, provider = ?session.provider, "LOCAL entry");
    if !refused(session, result) || process.is_in_process() {
        return Retry::No;
    }
    let session_id = session.id;
    let old = permit.invocation_id();
    token_guard.revoke();
    let (_, _, alive, stopped) =
        settle_provider_process(process, kill_guard, cancel, None, daemon, session_id, slot).await;
    // The first provider is proven gone before a second one starts.
    if alive
        || stopped.is_some()
        || clear_start(daemon, session_id, old, Ok(true))
            .await
            .is_err()
    {
        return Retry::No;
    }
    if !renew_copy(daemon, session).await {
        return Retry::No;
    }
    say(daemon, session_id, sequence, RETRYING).await;
    let error_class = Some("provider_auth_invalid".into());
    let done = session_invocation_completion(session, SessionStatus::Failed, wall_ms, error_class);
    if let Err(error) = complete_checked(daemon, permit, done).await {
        tracing::warn!(%session_id, %error, "could not close the refused invocation");
        return Retry::No;
    }
    match start(daemon, slot, session, config, old).await {
        Ok(attempt) => Retry::Started(Box::new(attempt)),
        Err((error, None)) => {
            tracing::warn!(%session_id, %error, "the retry with a renewed login did not start");
            let text = format!("The retry did not start: {error}");
            say(daemon, session_id, sequence, &text).await;
            Retry::No
        }
        Err((error, Some(invocation))) => Retry::Unproven(invocation, error.to_string()),
    }
}

/// Admit, mint and spawn the second try. The error names its invocation when
/// its provider could not be proven gone.
async fn start(
    daemon: &Arc<Daemon>,
    slot: &Arc<TurnSlot>,
    session: &Session,
    first: &LaunchConfig,
    old: Uuid,
) -> std::result::Result<Attempt, (DaemonError, Option<Uuid>)> {
    let session_id = session.id;
    let provider = session.provider;
    let purpose = ModelInvocationPurpose::SessionContinueResume;
    let native = session.claude_session_id.clone();
    let mut config = first.clone();
    config.model_invocation_purpose = purpose;
    config.model_invocation_dedup_key = Some(format!("{purpose}:{session_id}:login_renewed:{old}"));
    config.model_invocation_request_fingerprint = None;
    if let Some(native) = native.clone() {
        config.resume_session_id = Some(native);
        config.inject_harness_preamble = false;
        config.query = format!(
            "The login was refused and has been renewed. Carry on with this request from where you stopped, without repeating work already done:\n\n{}",
            first.query
        );
    }
    let facts = LaunchAdmissionFacts {
        session_id,
        provider,
        resolved_project_id: session.project_id,
        trigger: "login_renewed",
        parent_invocation_id: None,
        retry_of_invocation_id: Some(old),
    };
    let gate = daemon
        .sandboxes
        .spawn_gate()
        .await
        .map_err(|error| (error, None))?;
    let permit = match admit_turn(daemon, &mut config, &facts, Some(session), false).await {
        Ok(AdmissionDecision::Admitted(permit)) => permit,
        Ok(AdmissionDecision::Duplicate { invocation_id }) => {
            let detail = format!("duplicate {invocation_id}");
            return Err((refusal("continue_duplicate", detail), None));
        }
        Err(error) => return Err((error, None)),
    };
    let invocation = permit.invocation_id();
    let _ = slot.relaunched.set(invocation);
    let prepared = daemon
        .write(move |db| db.set_session_model_invocation(session_id, Some(invocation)))
        .await
        .and_then(|()| daemon.tokens.mint(session_id, invocation));
    let (bearer, token_guard, redaction_guard) = match prepared {
        Ok(minted) => minted,
        Err(error) => {
            permit.release_dispatch_hold();
            let _ = close_failed(daemon, &permit, false).await;
            return Err((error, None));
        }
    };
    config.rsi_session_token = Some(bearer);
    // The turn already holds its slot; this stands in for the reservation a
    // quarantined start keeps, and releases nothing when dropped.
    let mut held = Some(TurnReservation {
        daemon: Arc::clone(daemon),
        slot: Arc::clone(slot),
        session_id,
        attach_tx: None,
    });
    let started = spawn_checked(
        daemon,
        gate,
        provider,
        &config,
        &permit,
        &mut held,
        None,
        &token_guard,
    )
    .await;
    match started {
        Ok((spawned, events, _)) => {
            let process = ProviderProcess::from(spawned);
            let kill_guard = process.terminate_on_drop();
            Ok(Attempt {
                permit,
                process,
                kill_guard,
                events,
                token_guard,
                redaction_guard,
                native,
            })
        }
        Err(failure) => {
            token_guard.revoke();
            let proven = match failure.quarantined {
                Some(reaped) => matches!(reaped.await, Ok((_, true))),
                None => true,
            };
            if !proven {
                return Err((failure.error, Some(invocation)));
            }
            let _ = close_failed(daemon, &permit, failure.possible_start).await;
            let _ = daemon.persistence.barrier().await;
            redaction_guard.untrack();
            Err((failure.error, None))
        }
    }
}
