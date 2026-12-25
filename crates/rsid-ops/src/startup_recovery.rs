//! Diagnostic-only boot after an uncertain recovery inventory. This service
//! owns no SessionManager, Store, scheduler or provider capability. Returning
//! into normal startup is impossible: it serves until shutdown. The caller
//! retains its database singleton lease for the entire await.

use crate::instance_guard::InheritedListener;
use rsi_common::rpc::{RpcError, RpcErrorData, RpcRequest, RpcResponse};
use rsid_core::error::{DaemonError, Result};
use rsid_store::store::Store;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinSet;

pub const RECOVERY_HELD: &str = "provider_cohort_recovery_held";
const MAX_REQUEST: u64 = 64 * 1024;
const MAX_CLIENTS: usize = 32;
const CLIENT_WAIT: Duration = Duration::from_secs(2);

/// Finish the process-first inventory boundary before any provider probe.
/// A false result means diagnostic serving shut down; startup must return.
pub async fn finish_inventory(
    inventory: Result<usize>,
    path: &Path,
    inherited: &mut Option<InheritedListener>,
    store: &Store,
) -> Result<bool> {
    let reaped = match inventory {
        #[cfg(not(target_os = "linux"))]
        Err(error @ DaemonError::StartupProviderInventory(_)) => {
            serve_on_path(path, inherited.take(), error, diagnostics(store)).await?;
            return Ok(false);
        }
        result => result?,
    };
    #[cfg(target_os = "linux")]
    let _ = (path, inherited, store);
    if reaped > 0 {
        tracing::warn!(
            reaped,
            "Reaped Store-owned provider/tool orphan(s) before provider probes"
        );
    }
    Ok(true)
}

/// Keep Linux's fatal inventory error and non-Linux's diagnostic hold at the
/// restore boundary. The diagnostic dispatch is compiled out on Linux.
pub async fn hold_restore(
    listener: UnixListener,
    pending: Option<UnixStream>,
    error: DaemonError,
    diagnostics: serde_json::Value,
) -> Result<()> {
    #[cfg(not(target_os = "linux"))]
    return serve(listener, pending, error, diagnostics).await;
    #[cfg(target_os = "linux")]
    {
        let _ = (listener, pending, diagnostics);
        Err(error)
    }
}

/// Bind a daemon-owned socket after the caller's incumbent check and unlink.
pub fn bind_private_socket(path: &Path) -> Result<UnixListener> {
    let listener = UnixListener::bind(path)?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Used before normal startup has bound its socket. The instance lease and
/// incumbent socket check must already have succeeded, as in ordinary boot.
pub async fn serve_on_path(
    path: &Path,
    inherited: Option<InheritedListener>,
    error: DaemonError,
    diagnostics: serde_json::Value,
) -> Result<()> {
    let (listener, pending) = match inherited {
        Some(inherited) => (
            UnixListener::from_std(inherited.listener)?,
            inherited.pending.map(UnixStream::from_std).transpose()?,
        ),
        None => {
            if path.exists() {
                tokio::fs::remove_file(path).await?;
            }
            (bind_private_socket(path)?, None)
        }
    };
    serve(listener, pending, error, diagnostics).await
}

/// Used also at restore's second inventory boundary. No recovery retry runs
/// here: even after uncertainty clears, recovery requires a fresh proof on a
/// later boot. No request can mutate the held sessions, intents or worktrees.
pub async fn serve(
    listener: UnixListener,
    pending: Option<UnixStream>,
    error: DaemonError,
    diagnostics: serde_json::Value,
) -> Result<()> {
    if !matches!(error, DaemonError::StartupProviderInventory(_)) {
        return Err(error);
    }
    let started_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
    tracing::error!(code = RECOVERY_HELD, %error, "Recovery held; daemon diagnostics are available; restart after resolving process uncertainty");
    tracing::info!(
        startup_milestone = "request_ready",
        code = RECOVERY_HELD,
        "Diagnostic-only daemon ready"
    );
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut clients = JoinSet::new();
    if let Some(stream) = pending {
        clients.spawn(serve_client(
            stream,
            started_at.clone(),
            diagnostics.clone(),
        ));
    }
    loop {
        tokio::select! {
            result = tokio::signal::ctrl_c() => { result?; break; }
            _ = terminate.recv() => break,
            Some(_) = clients.join_next(), if !clients.is_empty() => {}
            incoming = listener.accept() => {
                let (stream, _) = incoming?;
                if clients.len() < MAX_CLIENTS {
                    clients.spawn(serve_client(stream, started_at.clone(), diagnostics.clone()));
                }
            }
        }
    }
    clients.shutdown().await;
    tracing::info!("Diagnostic-only daemon shutdown complete");
    Ok(())
}

async fn serve_client(stream: UnixStream, started_at: String, diagnostics: serde_json::Value) {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    loop {
        let mut line = Vec::new();
        // `take` bounds allocation even for a client that never sends newline.
        let read = tokio::time::timeout(
            CLIENT_WAIT,
            (&mut reader).take(MAX_REQUEST).read_until(b'\n', &mut line),
        )
        .await;
        if !matches!(read, Ok(Ok(n)) if n > 0) || line.last() != Some(&b'\n') {
            return;
        }
        let response = match serde_json::from_slice::<RpcRequest>(&line) {
            Ok(request) if request.jsonrpc == "2.0" => {
                response(&request, &started_at, &diagnostics)
            }
            _ => RpcResponse::error(
                None,
                RpcError {
                    code: rsi_common::rpc::INVALID_REQUEST,
                    message: "Invalid JSON-RPC request".into(),
                    data: None,
                },
            ),
        };
        let Ok(mut bytes) = serde_json::to_vec(&response) else {
            return;
        };
        bytes.push(b'\n');
        if !matches!(
            tokio::time::timeout(CLIENT_WAIT, writer.write_all(&bytes)).await,
            Ok(Ok(()))
        ) {
            return;
        }
    }
}

pub fn diagnostics(store: &Store) -> serde_json::Value {
    match crate::process_recovery::holding_rows(store) {
        Ok(mut rows) => {
            let truncated = rows.len() > 256;
            rows.truncate(256);
            serde_json::json!({
                "holding_rows": rows, "holding_rows_truncated": truncated,
                "remedy": "Stop rsid before offline recovery. Reboot to prove an old recorded boot cohort gone, or use rsid --attest-recovery-absent --receipt <new-file>. Review the saved baseline and attest all process additions/changes through commit with --receipt <file> --confirm <digest> --attest-process-churn. Stop uncertain processes instead of attesting. Restart rsid after resolving the hold.",
            })
        }
        Err(_) => serde_json::json!({"holding_rows_unavailable": true,
            "remedy": "Stop rsid and inspect the recovery database before restarting; holding-row inspection failed."}),
    }
}

fn response(
    request: &RpcRequest,
    started_at: &str,
    diagnostics: &serde_json::Value,
) -> RpcResponse {
    // Only the existing unattributed operator/watchdog health read is exposed.
    // Tokened callers never gain an operator surface through this service.
    if request.method == "GetHealthStatus" && request.session_token.is_none() {
        return RpcResponse::success(
            request.id.clone(),
            serde_json::json!({
                "daemon_pid": std::process::id(),
                "daemon_started_at": started_at,
                "persistence_queue_depth": 0,
                "persistence_queue_capacity": 0,
                "last_command_duration_ms": 0,
                "project_cache_size": 0,
                "health_degraded": RECOVERY_HELD,
                "recovery": diagnostics,
            }),
        );
    }
    RpcResponse::error(request.id.clone(), RpcError {
        code: rsi_common::rpc::REMOTE_BUSY,
        message: "Recovery is held because the previous provider cohort could not be proved absent; only daemon health is available. Resolve process uncertainty and restart the daemon.".into(),
        data: Some(serde_json::to_value(RpcErrorData {
            code: RECOVERY_HELD.into(),
            resource_type: Some("daemon_recovery".into()),
            resource_id: None,
            retryable: true,
            details: None,
        }).expect("serializable recovery hold")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_is_degraded_and_every_other_request_is_held() {
        let health = response(
            &RpcRequest::new("GetHealthStatus", serde_json::Value::Null),
            "now",
            &serde_json::Value::Null,
        );
        let status: rsi_common::rpc::HealthStatusResponse =
            serde_json::from_value(health.result.unwrap()).unwrap();
        assert_eq!(status.health_degraded.as_deref(), Some(RECOVERY_HELD));
        assert_eq!(status.provider_availability(), None);
        for method in [
            "ContinueSession",
            "LaunchSession",
            "DeleteSession",
            "AgentContinueChild",
            "GetDaemonInfo",
            "ListSessions",
        ] {
            let reply = response(
                &RpcRequest::new(method, serde_json::Value::Null),
                "now",
                &serde_json::Value::Null,
            );
            let data: RpcErrorData =
                serde_json::from_value(reply.error.unwrap().data.unwrap()).unwrap();
            assert_eq!(data.code, RECOVERY_HELD);
        }
    }
}
