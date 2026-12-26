// #9635: Closed T-only (`SEED_VERBS`) agent RPC dispatch for `Access::Agent` callers.
// #9646: Routes child lifecycle controls exclusively through `crate::agent_lifecycle::` under
// #9646: R2 `seed_controls` and root-only spawn, never falling through to operator handlers.

use std::sync::Arc;

use rsi_common::rpc::{INVALID_PARAMS, INVALID_REQUEST, RpcRequest};
use rsi_common::seed_verbs::{AGENT_VERB_NOT_IN_SEED, seed_authority_catalog_response};
use rsi_common::session_token_redaction::{
    redact_session_tokens_exhaustive, redact_session_tokens_in_json_exhaustive,
};
use rsid_core::error::{DaemonError, Result};
use rsid_leaf::rpc_peer_scope::REASON_WORKER_SCOPE_DENIED;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::daemon::Daemon;

// #9635: Re-export R2 `seed_controls` alongside the agent dispatcher.
#[allow(unused_imports)]
// #9635: Used by S2-S6 R2 agent handlers and tested directly in `agent_tools_s1`.
pub use crate::agent_controls::{MAX_CONTROL_DEPTH, seed_controls};

// #9652: Exhaustively scrub live session tokens from agent RPC error messages and structured data.
fn scrub_agent_error(error: DaemonError) -> DaemonError {
    match error {
        DaemonError::StructuredRpc {
            rpc_code,
            message,
            data,
        } => DaemonError::StructuredRpc {
            rpc_code,
            message: redact_session_tokens_exhaustive(&message).into_owned(),
            data: redact_session_tokens_in_json_exhaustive(&data).unwrap_or(data),
        },
        DaemonError::InvalidParam(message) => {
            DaemonError::InvalidParam(redact_session_tokens_exhaustive(&message).into_owned())
        }
        other => other,
    }
}

// #9635: Dispatch an admitted `Access::Agent` request strictly across `SEED_VERBS`.
// #9655: Passes shared `ClaimReplyHandoff` so `server.rs` settles claimed IDs `uncertain` on timeout/cancellation/write failure.
pub async fn handle(
    daemon: &Arc<Daemon>,
    request: &RpcRequest,
    session_id: Uuid,
    invocation_id: Uuid,
    claim_handoff: Arc<std::sync::Mutex<crate::agent_boundary_mail::ClaimReplyHandoff>>,
) -> Result<Value> {
    handle_inner(daemon, request, session_id, invocation_id, claim_handoff)
        .await
        .map_err(scrub_agent_error)
}

// #9652: Inner `SEED_VERBS` dispatcher wrapped by `handle` for outbound error scrubbing.
async fn handle_inner(
    daemon: &Arc<Daemon>,
    request: &RpcRequest,
    session_id: Uuid,
    invocation_id: Uuid,
    claim_handoff: Arc<std::sync::Mutex<crate::agent_boundary_mail::ClaimReplyHandoff>>,
) -> Result<Value> {
    match request.method.as_str() {
        "AgentGetAuthorityCatalog" => seed_authority_catalog_response(session_id, &request.params)
            .map_err(|(code, detail)| {
                let rpc_code = if code == AGENT_VERB_NOT_IN_SEED {
                    INVALID_REQUEST
                } else {
                    INVALID_PARAMS
                };
                DaemonError::StructuredRpc {
                    rpc_code,
                    message: format!("{code}: {detail}"),
                    data: json!({ "code": code, "detail": detail }),
                }
            }),
        // #9639: S2 Seed agent Issue verbs dispatched strictly under `Reach` / `CreatorReach`.
        "AgentGetIssue" => {
            crate::agent_issues::get_issue(daemon, session_id, &request.params).await
        }
        "AgentListIssues" => {
            crate::agent_issues::list_issues(daemon, session_id, &request.params).await
        }
        "AgentCreateIssue" => {
            crate::agent_issues::create_issue(daemon, session_id, invocation_id, &request.params)
                .await
        }
        "AgentUpdateIssue" => {
            crate::agent_issues::update_issue(daemon, session_id, invocation_id, &request.params)
                .await
        }
        "AgentUpdateIssueStatus" => {
            crate::agent_issues::update_issue_status(
                daemon,
                session_id,
                invocation_id,
                &request.params,
            )
            .await
        }
        // #9649: S2b Seed agent Issue dependency, audit event, and archive/restore verbs.
        "AgentSetIssueDependency" => {
            crate::agent_issues::set_issue_dependency(
                daemon,
                session_id,
                invocation_id,
                &request.params,
            )
            .await
        }
        "AgentListIssueEvents" => {
            crate::agent_issues::list_issue_events(daemon, session_id, &request.params).await
        }
        "AgentArchiveIssue" => {
            crate::agent_issues::archive_issue(daemon, session_id, invocation_id, &request.params)
                .await
        }
        "AgentRestoreIssue" => {
            crate::agent_issues::restore_issue(daemon, session_id, invocation_id, &request.params)
                .await
        }
        // #9642: S3/S5 Seed agent session status & event reads strictly under R2 `seed_controls`.
        "AgentGetStatus" => {
            crate::agent_reads::get_status(daemon, session_id, &request.params).await
        }
        "AgentReadSessionEvents" => {
            crate::agent_reads::read_session_events(daemon, session_id, &request.params).await
        }
        // #9646: S6/S4c Seed agent child lifecycle controls strictly under R2 `seed_controls`.
        "AgentSpawnChild" => {
            crate::agent_lifecycle::spawn_child(daemon, session_id, invocation_id, &request.params)
                .await
        }
        "AgentContinueChild" => {
            crate::agent_lifecycle::continue_child(daemon, session_id, &request.params).await
        }
        "AgentHalt" => crate::agent_lifecycle::halt(daemon, session_id, &request.params).await,
        // #9652: S6b Seed agent child messaging and terminal child archiving under R2 `seed_controls`.
        "AgentSendMessage" => {
            crate::agent_lifecycle::send_message(daemon, session_id, invocation_id, &request.params)
                .await
        }
        "AgentArchiveChild" => {
            crate::agent_lifecycle::archive_child(
                daemon,
                session_id,
                invocation_id,
                &request.params,
            )
            .await
        }
        // #9661: S4b Seed agent wakes scheduling, listing, and cancellation under R2 `seed_controls`.
        "AgentScheduleWake" => {
            crate::agent_wakes::schedule_wake(daemon, session_id, invocation_id, &request.params)
                .await
        }
        "AgentListWakes" => {
            crate::agent_wakes::list_wakes(daemon, session_id, &request.params).await
        }
        "AgentCancelWake" => {
            crate::agent_wakes::cancel_wake(daemon, session_id, invocation_id, &request.params)
                .await
        }
        // #9664: S4a Seed bounded jobs runner verbs strictly under R2 `seed_controls`.
        "AgentSubmitJob" => {
            crate::agent_jobs::submit_job(daemon, session_id, invocation_id, &request.params).await
        }
        "AgentGetJob" => crate::agent_jobs::get_job(daemon, session_id, &request.params).await,
        "AgentListJobs" => crate::agent_jobs::list_jobs(daemon, session_id, &request.params).await,
        "AgentCancelJob" => {
            crate::agent_jobs::cancel_job(daemon, session_id, invocation_id, &request.params).await
        }
        // #9635: `startup_calls::health` never attaches operator-only `startup_recovery_preserved_sessions`.
        "GetHealthStatus" => crate::startup_calls::health(daemon).await,
        "GetDaemonCapabilities" => crate::startup_calls::capabilities(),
        // #9655: S6c hook-only mid-turn boundary mail verbs (strictly self-scoped, uncataloged).
        "ClaimBoundaryMail" => {
            crate::agent_boundary_mail::claim_boundary_mail(
                daemon,
                session_id,
                invocation_id,
                &request.params,
                claim_handoff,
            )
            .await
        }
        "ConfirmBoundaryMail" => {
            crate::agent_boundary_mail::confirm_boundary_mail(
                daemon,
                session_id,
                invocation_id,
                &request.params,
            )
            .await
        }
        other if other.starts_with("Agent") => Err(DaemonError::StructuredRpc {
            rpc_code: INVALID_REQUEST,
            message: format!("{AGENT_VERB_NOT_IN_SEED}: method `{other}` is not in SEED_VERBS"),
            data: json!({
                "code": AGENT_VERB_NOT_IN_SEED,
                "method": other,
            }),
        }),
        other => Err(DaemonError::StructuredRpc {
            rpc_code: INVALID_PARAMS,
            message: format!(
                "{REASON_WORKER_SCOPE_DENIED}: method `{other}` is operator-only and cannot be called with a session token"
            ),
            data: json!({
                "code": REASON_WORKER_SCOPE_DENIED,
                "method": other,
            }),
        }),
    }
}
