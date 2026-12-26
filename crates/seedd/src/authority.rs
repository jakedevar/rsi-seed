//! Operator authority for one start of this daemon (#9554).
// #9635: Extended with peer-bound session token admission (R1 + token checks (a)-(c)).
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rsi_common::identity::OPERATOR_KEY_FILENAME;
use rsi_common::rpc::{INVALID_PARAMS, INVALID_REQUEST, RpcError, RpcRequest, RpcResponse};
use rsi_common::types::SessionStatus;
use rsid_leaf::rpc_peer_scope::{PeerIdentity, PeerScope, TOKENLESS_WORKER_READS};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::daemon::Daemon;

// #9635: Upper bound for store liveness check during token admission.
const ADMIT_STORE_TIMEOUT: Duration = Duration::from_secs(8);

pub struct OperatorKey([u8; 32]);

impl OperatorKey {
    /// Under the home lock, before bind. Create exclusively, then rename over
    /// the directory entry without opening the old inode (even a hard link).
    /// Both names fall under the fence's `daemon.` never-grant rule.
    pub fn rotate(home: &Path) -> io::Result<Self> {
        let mut key = [0; 32];
        getrandom::fill(&mut key).map_err(|e| io::Error::other(e.to_string()))?;
        let mut file = tempfile::Builder::new()
            .prefix("daemon.")
            .tempfile_in(home)?;
        file.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
        file.write_all(&key)?;
        file.persist(home.join(OPERATOR_KEY_FILENAME))?;
        Ok(Self(Sha256::digest(key).into()))
    }

    fn matches(&self, presented: &str) -> bool {
        let mut key = [0; 32];
        hex::decode_to_slice(presented, &mut key).is_ok()
            && bool::from(self.0.ct_eq(Sha256::digest(key).as_slice()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Public,
    Operator,
    // #9635: Admitted peer-bound session token for one live `(session_id, invocation_id)`.
    Agent {
        session_id: Uuid,
        invocation_id: Uuid,
    },
}

/// Classify each frame afresh. Only the peer floor is connection-wide.
/// #9534 already resolves the exact same-unit exception at accept.
// #9635: Enforce R1 operator/tokenless boundary and tokened checks (a) peer scope + exact Linux
// #9635: worker unit, (b) live SHA-256 verifier lookup, and (c) live store row + invocation match.
pub async fn admit(
    daemon: &Arc<Daemon>,
    peer: &PeerIdentity,
    line: &str,
) -> Result<(RpcRequest, Access), RpcResponse> {
    let mut request = serde_json::from_str::<RpcRequest>(line).map_err(|_| {
        RpcResponse::error(
            None,
            RpcError {
                code: INVALID_PARAMS,
                message: "Failed to parse request".into(),
                data: None,
            },
        )
    })?;
    let refuse = |code: &str| {
        RpcResponse::error(
            request.id.clone(),
            RpcError {
                code: INVALID_REQUEST,
                message: code.into(),
                data: Some(serde_json::json!({ "code": code })),
            },
        )
    };
    if let Some(presented) = request.operator_key.take() {
        if request.session_token.is_some() {
            return Err(refuse("credential_conflict"));
        }
        if peer.scope != PeerScope::Unrestricted {
            return Err(refuse("operator_key_from_agent_scope"));
        }
        if !daemon
            .operator_key
            .matches(presented.expose_for_transport())
        {
            return Err(refuse("operator_key_invalid"));
        }
        return Ok((request, Access::Operator));
    }
    if let Some(presented) = request.session_token.take() {
        match peer.scope {
            PeerScope::Unrestricted => return Err(refuse("tokened_unrestricted_refused")),
            PeerScope::Job => return Err(refuse("session_token_from_job_scope")),
            PeerScope::Worker => {}
        }
        let Some(entry) = daemon.tokens.lookup(presented.expose_for_transport()) else {
            return Err(refuse("agent_verb_unknown_session_token"));
        };
        // #9635: On Linux require exact `seed-worker-<invocation_id>-<nonce>.scope` peer match.
        if entry.expected_worker_unit.is_some()
            && peer.worker_unit.as_deref() != entry.expected_worker_unit.as_deref()
        {
            return Err(refuse("session_token_scope_mismatch"));
        }
        let session_id = entry.session_id;
        let expected_invocation_id = entry.invocation_id;
        let live = tokio::time::timeout(
            ADMIT_STORE_TIMEOUT,
            daemon.read(move |store| {
                let Some(session) = store.get_session(session_id)? else {
                    return Ok(false);
                };
                if !matches!(
                    session.status,
                    SessionStatus::Starting | SessionStatus::Running
                ) {
                    return Ok(false);
                }
                Ok(store.session_model_invocation_id(session_id)? == Some(expected_invocation_id))
            }),
        )
        .await
        .ok()
        .and_then(std::result::Result::ok)
        .unwrap_or(false);
        if !live {
            return Err(refuse("agent_session_not_live"));
        }
        // #9635: Re-check the live token entry after awaiting `daemon.read` to close the
        // #9635: TOCTOU window where revocation fires while `admit` waits on the store lock.
        let Some(rechecked) = daemon.tokens.lookup(presented.expose_for_transport()) else {
            return Err(refuse("agent_verb_unknown_session_token"));
        };
        if rechecked.session_id != session_id || rechecked.invocation_id != expected_invocation_id {
            return Err(refuse("agent_verb_unknown_session_token"));
        }
        if rechecked.expected_worker_unit.is_some()
            && peer.worker_unit.as_deref() != rechecked.expected_worker_unit.as_deref()
        {
            return Err(refuse("session_token_scope_mismatch"));
        }
        return Ok((
            request,
            Access::Agent {
                session_id: rechecked.session_id,
                invocation_id: rechecked.invocation_id,
            },
        ));
    }
    // #9635: R1 converse: tokenless calls get ONLY `TOKENLESS_WORKER_READS` as `Access::Public`.
    if TOKENLESS_WORKER_READS.contains(&request.method.as_str()) {
        return Ok((request, Access::Public));
    }
    if peer.scope != PeerScope::Unrestricted {
        return Err(PeerScope::refusal(&request));
    }
    Err(refuse("operator_key_required"))
}
