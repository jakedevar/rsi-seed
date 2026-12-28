//! #9520: the socket server. One task per connection, requests of one
//! connection answered in order (the terminal's client matches replies by id
//! on an ordered stream). The frame reader and peer classifier are the kept
//! ones (`rsid_leaf::rpc_peer_scope`), so the wire protocol is the one the
//! kept client code speaks: one JSON-RPC 2.0 object per line each way.
//!
//! Every request gets an answer: a served method its result or a typed error,
//! every other method `METHOD_NOT_FOUND` at once. Nothing waits on a
//! subsystem that is not there.

use std::sync::Arc;
use std::time::{Duration, Instant};

use rsi_common::rpc::{
    INTERNAL_ERROR, INVALID_PARAMS, METHOD_NOT_FOUND, RpcError, RpcRequest, RpcResponse, STORE_BUSY,
};
use rsid_core::error::DaemonError;
use rsid_leaf::rpc_peer_scope::{PeerIdentity, PeerScope, read_rpc_frame_for_peer};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::JoinSet;

use crate::authority::{self, Access};
use crate::daemon::{Daemon, Res};

/// The old daemon's idle close (`handle_connection`): the terminal's client
/// reopens a connection idle for 60 s, well inside this.
const IDLE_CLOSE: Duration = Duration::from_secs(120);
/// A whole 32 MiB request fits at 3.2 MiB/s on the local socket. Start only
/// once the first byte is buffered, independently of dispatch and reply.
const FRAME_TIMEOUT: Duration = Duration::from_secs(10);
/// Keep all 64 slots (including subscribers) for the operator. Only a full
/// operator pool pauses accept. Restricted peers share a separate small pool
/// for health probes and get no task at all when it is full.
const MAX_UNRESTRICTED: usize = 64;
const MAX_RESTRICTED: usize = 8;
/// Enough for a probe even with a 10 s frame, 8 s read and 10 s reply.
/// Starts at admission and never resets, even on a successful request.
const RESTRICTED_LIFETIME: Duration = Duration::from_secs(30);
/// A served read answers within this or says the store is busy. The terminal
/// gives up a start-up step after 10 s of silence; an answered error is not
/// silence.
const READ_DEADLINE: Duration = Duration::from_secs(8);
/// How long a clean stop waits for connections to finish the request they
/// are answering.
const STOP_GRACE: Duration = Duration::from_secs(5);
// #9621: Cap idle frame buffer capacity per connection (8 KiB restricted, 64 KiB unrestricted).
const MAX_RETAINED_FRAME_CAPACITY_RESTRICTED: usize = 8 * 1024;
const MAX_RETAINED_FRAME_CAPACITY_UNRESTRICTED: usize = 64 * 1024;

type Handled = rsid_core::error::Result<serde_json::Value>;

async fn handle(
    daemon: &Arc<Daemon>,
    request: &RpcRequest,
    access: Access,
    subscription: &mut Option<crate::live::Subscription>,
) -> Option<Handled> {
    use crate::{lifecycle, reading, startup_calls as startup};
    Some(match request.method.as_str() {
        "GetDaemonCapabilities" => startup::capabilities(),
        "GetDaemonInfo" => startup::daemon_info(daemon).await,
        "GetHealthStatus" => {
            let mut result = startup::health(daemon).await;
            if access == Access::Operator
                && let Ok(serde_json::Value::Object(ref mut map)) = result
            {
                // #9522 W2: additive diagnostic key ignored by `HealthStatusResponse`
                // wire readers, naming every session preserved fail-closed at start-up.
                let preserved = daemon.preserved_startup_sessions();
                map.insert(
                    "startup_recovery_preserved_sessions".to_string(),
                    serde_json::to_value(preserved).unwrap_or_else(|_| serde_json::json!([])),
                );
            }
            result
        }
        "GetDaemonConfig" => startup::get_config(daemon).await,
        "UpdateDaemonConfig" => {
            let result = startup::update_config(daemon, &request.params).await;
            if result.is_ok() {
                daemon.notify_config_updated();
            }
            result
        }
        "GetUsageStats" => startup::usage_stats(daemon, &request.params).await,
        "GetModelControlStatus" => startup::model_control_status(daemon, &request.params).await,
        "GetEfficiencyMetrics" => startup::efficiency_metrics(daemon, &request.params).await,
        "GetSandboxStorageStatus" => startup::sandbox_storage_status(daemon, &request.params),
        "GetTargetPoolStatus" => startup::target_pool_status(),
        "ListSessions" => reading::list_sessions(daemon, &request.params).await,
        "ListProjects" => reading::list_projects(daemon).await,
        name if crate::projects::METHODS.contains(&name) => {
            crate::projects::handle(daemon, request).await
        }
        "ListLabels" => reading::list_labels(daemon).await,
        "GetSession" => reading::get_session(daemon, &request.params).await,
        "GetConversation" => reading::get_conversation(daemon, &request.params).await,
        "GetConversationsSince" => reading::get_conversations_since(daemon, &request.params).await,
        "QueueOperatorMessage" => lifecycle::queue_operator_message(daemon, &request.params).await,
        "ListOperatorMessages" => lifecycle::list_operator_messages(daemon, &request.params).await,
        "EditOperatorMessage" => lifecycle::edit_operator_message(daemon, &request.params).await,
        "WithdrawOperatorMessage" => {
            lifecycle::withdraw_operator_message(daemon, &request.params).await
        }
        method if crate::model_control::METHODS.contains(&method) => {
            crate::model_control::handle(daemon, request).await
        }
        method if crate::live::METHODS.contains(&method) => {
            crate::live::handle(daemon, request, subscription).await
        }
        method if crate::issues::METHODS.contains(&method) => {
            crate::issues::handle(daemon, request).await
        }
        method if crate::memory::METHODS.contains(&method) => {
            crate::memory::handle(daemon, request, access).await
        }
        method if crate::session_edits::METHODS.contains(&method) => {
            crate::session_edits::handle(daemon, request).await
        }
        _ => return None,
    })
}

fn error_response(
    request: &RpcRequest,
    code: i32,
    message: String,
    data: Option<serde_json::Value>,
) -> RpcResponse {
    RpcResponse::error(
        request.id.clone(),
        RpcError {
            code,
            message,
            data,
        },
    )
}

/// The old daemon's mapping, by name (`handle_request_inner`): a structured
/// error keeps its code and data, a bad parameter and an unknown session are
/// `INVALID_PARAMS`, everything else `INTERNAL_ERROR`.
fn daemon_error_response(request: &RpcRequest, error: &DaemonError) -> RpcResponse {
    let (code, data) = match error {
        DaemonError::StructuredRpc { rpc_code, data, .. } => (*rpc_code, Some(data.clone())),
        DaemonError::InvalidParam(_) | DaemonError::SessionNotFound(_) => (INVALID_PARAMS, None),
        _ => (INTERNAL_ERROR, None),
    };
    error_response(request, code, error.to_string(), data)
}

/// Answer one screened request.
async fn respond(
    daemon: &Arc<Daemon>,
    request: &RpcRequest,
    frame: &str,
    access: Access,
    subscription: &mut Option<crate::live::Subscription>,
    claim_handoff: Option<Arc<std::sync::Mutex<crate::agent_boundary_mail::ClaimReplyHandoff>>>,
) -> RpcResponse {
    let started = Instant::now();
    // #9635: Tokened `Access::Agent` calls route EXCLUSIVELY through `agent::handle` (SEED_VERBS only)
    // #9635: and can never reach operator Launch/Continue/Answer/Interrupt or operator `handle()`.
    if let Access::Agent {
        session_id,
        invocation_id,
    } = access
    {
        let handoff = claim_handoff.unwrap_or_else(|| {
            Arc::new(std::sync::Mutex::new(
                crate::agent_boundary_mail::ClaimReplyHandoff::default(),
            ))
        });
        let outcome = tokio::time::timeout(
            READ_DEADLINE,
            crate::agent::handle(daemon, request, session_id, invocation_id, handoff),
        )
        .await;
        daemon.note_command(started);
        return match outcome {
            Ok(Ok(result)) => RpcResponse::success(request.id.clone(), result),
            Ok(Err(error)) => daemon_error_response(request, &error),
            Err(_) => error_response(
                request,
                INTERNAL_ERROR,
                format!(
                    "{STORE_BUSY}: `{}` did not finish within {} s; nothing partial was returned",
                    request.method,
                    READ_DEADLINE.as_secs()
                ),
                Some(serde_json::json!({
                    "code": STORE_BUSY,
                    "retryable": true,
                    "retry_after_ms": 1000,
                })),
            ),
        };
    }
    if access != Access::Operator && crate::harness_keys::METHODS.contains(&request.method.as_str())
    {
        return daemon_error_response(
            request,
            &crate::launch::refusal(
                "operator_key_required",
                "Harness keys require operator authority",
            ),
        );
    }
    if access != Access::Operator && crate::goal_tree::METHODS.contains(&request.method.as_str()) {
        return daemon_error_response(
            request,
            &crate::launch::refusal(
                "operator_key_required",
                "goal tree calls require operator authority",
            ),
        );
    }
    // Keep both operations operator-only even if the public read list grows.
    if access != Access::Operator
        && matches!(
            request.method.as_str(),
            "GetModelControlStatus" | "UpdateModelControlPolicy"
        )
    {
        return daemon_error_response(
            request,
            &crate::launch::refusal(
                "operator_key_required",
                "model control requires operator authority",
            ),
        );
    }
    // A launch answers when its provider has started or it was refused; each
    // step of it is bounded by the kept code it calls (the fence canary is the
    // longest), so it is not cut at the read deadline, which would leave a
    // provider running behind an error.
    let outcome = match request.method.as_str() {
        // A store write may finish after a read timeout. Await its actual outcome.
        method if crate::harness_keys::METHODS.contains(&method) => Ok(Some(
            crate::harness_keys::handle(daemon, method, frame).await,
        )),
        method if crate::goal_tree::METHODS.contains(&method) => Ok(Some(
            crate::goal_tree::handle(daemon, request).await,
        )),
        "UpdateModelControlPolicy" => Ok(Some(
            crate::model_policy::update(daemon, &request.params, frame).await,
        )),
        "LaunchSession" => {
            let launched = crate::launch::launch_session(daemon, &request.params).await;
            if launched.is_ok()
                && let Some(owner) = &daemon.owner
            {
                owner.launched.cancel();
            }
            Ok(Some(launched))
        }
        "ContinueSession" => Ok(Some(
            crate::launch::continue_session(daemon, &request.params).await,
        )),
        "AnswerQuestion" => Ok(Some(
            crate::questions::answer_question(daemon, &request.params).await,
        )),
        "InterruptSession" => Ok(Some(
            crate::lifecycle::interrupt_session(daemon, &request.params).await,
        )),
        "InterruptSessionNow" => Ok(Some(
            crate::lifecycle::interrupt_session_now(daemon, &request.params).await,
        )),
        _ => {
            tokio::time::timeout(READ_DEADLINE, handle(daemon, request, access, subscription)).await
        }
    };
    daemon.note_command(started);
    match outcome {
        Ok(Some(Ok(result))) => RpcResponse::success(request.id.clone(), result),
        Ok(Some(Err(error))) => daemon_error_response(request, &error),
        Ok(None) => error_response(
            request,
            METHOD_NOT_FOUND,
            format!("Method not found: {}", request.method),
            None,
        ),
        Err(_) => error_response(
            request,
            INTERNAL_ERROR,
            format!(
                "{STORE_BUSY}: `{}` did not finish within {} s; nothing partial was returned",
                request.method,
                READ_DEADLINE.as_secs()
            ),
            Some(serde_json::json!({
                "code": STORE_BUSY,
                "retryable": true,
                "retry_after_ms": 1000,
            })),
        ),
    }
}

// #9635: Resolve accepted peer scope plus exact Linux worker unit name (None off Linux).
fn peer_identity(stream: &UnixStream) -> PeerIdentity {
    PeerIdentity::of_stream(stream)
}

/// Conversation replies have no size cap. Allow 10 s plus one second per
/// complete 4 MiB of serialized JSON, fixed before the first write.
fn write_timeout(bytes: usize) -> Duration {
    Duration::from_secs(10 + (bytes / (4 * 1024 * 1024)) as u64)
}

/// On stop, finish ready I/O but don't spend the drain grace on a stuck peer.
async fn socket_io<T>(
    daemon: &Daemon,
    limit: Duration,
    io: impl Future<Output = std::io::Result<T>>,
) -> Option<T> {
    tokio::select! {
        biased;
        result = tokio::time::timeout(limit, io) => result.ok()?.ok(),
        () = daemon.shutdown.cancelled() => None,
    }
}

// #9621: Clear frame buffer and release excess capacity above the peer retention cap.
fn reset_frame_buffer(frame: &mut Vec<u8>, peer: PeerScope) {
    let max_retained = if peer == PeerScope::Unrestricted {
        MAX_RETAINED_FRAME_CAPACITY_UNRESTRICTED
    } else {
        MAX_RETAINED_FRAME_CAPACITY_RESTRICTED
    };
    frame.fill(0);
    frame.clear();
    if frame.capacity() > max_retained {
        frame.shrink_to(max_retained);
    }
}

async fn serve_connection(daemon: Arc<Daemon>, stream: UnixStream, peer: PeerIdentity) {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let mut frame = Vec::new();
    loop {
        // Idle between requests: wait for the first byte of the next one, the
        // stop, or the idle close. `fill_buf` consumes nothing.
        let buffered = tokio::select! {
            biased;
            filled = reader.fill_buf() => filled.ok().map(<[u8]>::len),
            () = daemon.shutdown.cancelled() => None,
            () = tokio::time::sleep(IDLE_CLOSE) => None,
        };
        if buffered.is_none_or(|len| len == 0) {
            break;
        }
        // #9621: Enforce per-peer wire frame cap (32 MiB unrestricted, 256 KiB restricted).
        let read = read_rpc_frame_for_peer(peer.scope, &mut reader, &mut writer, &mut frame);
        let Some(Some(line)) = socket_io(&daemon, FRAME_TIMEOUT, read).await else {
            break;
        };
        if line.trim().is_empty() {
            reset_frame_buffer(&mut frame, peer.scope);
            continue;
        }
        let mut subscription = None;
        let mut claim_guard = None;
        let response = match authority::admit(&daemon, &peer, line).await {
            Ok((request, access)) => {
                if let Access::Agent {
                    session_id,
                    invocation_id,
                } = access
                {
                    // #9655: Construct RAII `ClaimReplyGuard` BEFORE calling `agent::handle` so any
                    // #9655: timeout, cancellation, error, or write failure settles claimed rows `uncertain`.
                    claim_guard = Some(crate::agent_boundary_mail::ClaimReplyGuard::new(
                        Arc::clone(&daemon),
                        session_id,
                        invocation_id,
                    ));
                }
                let handoff = claim_guard.as_ref().map(|guard| guard.handoff());
                respond(&daemon, &request, line, access, &mut subscription, handoff).await
            }
            Err(refusal) => refusal,
        };
        // #9655: If a handler errored or timed out, abandon handoff and settle claimed IDs `uncertain` immediately.
        if response.error.is_some()
            && let Some(guard) = claim_guard.take()
        {
            guard.abort_and_settle().await;
        }
        let Ok(json) = serde_json::to_string(&response) else {
            if let Some(guard) = claim_guard.take() {
                guard.abort_and_settle().await;
            }
            break;
        };
        let written = async {
            writer.write_all(json.as_bytes()).await?;
            writer.write_all(b"\n").await?;
            writer.flush().await
        };
        if socket_io(&daemon, write_timeout(json.len()), written)
            .await
            .is_none()
        {
            // #9655: Socket write/flush failed on `ClaimBoundaryMail`; abandon handoff and settle `uncertain` now.
            if let Some(guard) = claim_guard.take() {
                guard.abort_and_settle().await;
            }
            break;
        }
        // #9655: Promote claimed entries from `WritingReply` -> `Confirmable` and disarm
        // #9655: `ClaimReplyGuard` ONLY after the full response is written and flushed cleanly.
        if let Some(guard) = claim_guard.take() {
            guard.mark_flushed();
        }
        // #9621: Clear and cap retained frame capacity after writing each response.
        reset_frame_buffer(&mut frame, peer.scope);
        if let Some(subscription) = subscription {
            subscription.stream(&daemon, &mut reader, &mut writer).await;
            break;
        }
    }
}

/// #9621: Accept until a termination signal (or an owned daemon is due to
/// #9621: stop), then stop accepting new connections, cancel blocked socket I/O,
/// #9621: and give open handlers up to `STOP_GRACE` to finish and flush ready
/// #9621: replies before the caller removes the socket.
pub async fn serve(daemon: Arc<Daemon>, listener: UnixListener) -> Res<()> {
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut hangup = signal(SignalKind::hangup())?;
    let mut unrestricted = JoinSet::new();
    let mut restricted = JoinSet::new();
    // Pinned outside the loop: an accept must not restart the run's time limit.
    let owner_due = async {
        match &daemon.owner {
            Some(owner) => owner.stop_due().await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(owner_due);
    let reason = loop {
        tokio::select! {
            biased;
            _ = terminate.recv() => break "SIGTERM",
            _ = interrupt.recv() => break "SIGINT",
            _ = hangup.recv() => break "SIGHUP",
            reason = &mut owner_due => break reason,
            // With biased selection, drain ready completions even under a
            // continuous stream of new connects. Signals still win first.
            Some(_) = unrestricted.join_next(), if !unrestricted.is_empty() => {}
            Some(_) = restricted.join_next(), if !restricted.is_empty() => {}
            accepted = listener.accept(), if unrestricted.len() < MAX_UNRESTRICTED => match accepted {
                Ok((stream, _)) => {
                    let peer = peer_identity(&stream);
                    // #9621: Reject over-capacity restricted peers before cloning Arc<Daemon> or building serve_connection.
                    if peer.scope != PeerScope::Unrestricted {
                        if restricted.len() >= MAX_RESTRICTED {
                            continue;
                        }
                        let connection = serve_connection(Arc::clone(&daemon), stream, peer);
                        restricted.spawn(tokio::time::timeout(RESTRICTED_LIFETIME, connection));
                    } else {
                        let connection = serve_connection(Arc::clone(&daemon), stream, peer);
                        unrestricted.spawn(connection);
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "accept failed");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            },
        }
    };
    eprintln!("seedd stopping: {reason}");
    daemon.shutdown.cancel();
    drop(listener);
    let drained = tokio::time::timeout(STOP_GRACE, async {
        while unrestricted.join_next().await.is_some() {}
        while restricted.join_next().await.is_some() {}
    })
    .await;
    if drained.is_err() {
        tracing::warn!("connections still open after the stop grace; closing them");
        tokio::join!(unrestricted.shutdown(), restricted.shutdown());
    }
    Ok(())
}
