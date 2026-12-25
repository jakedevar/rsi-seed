//! Operator authority for one start of this daemon (#9554).
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use rsi_common::identity::OPERATOR_KEY_FILENAME;
use rsi_common::rpc::{INVALID_PARAMS, INVALID_REQUEST, RpcError, RpcRequest, RpcResponse};
use rsid_leaf::rpc_peer_scope::{PeerScope, TOKENLESS_WORKER_READS};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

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

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Public,
    Operator,
}

/// Classify each frame afresh. Only the peer floor is connection-wide.
/// #9534 already resolves the exact same-unit exception at accept.
pub fn admit(
    peer: PeerScope,
    line: &str,
    key: &OperatorKey,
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
        if peer != PeerScope::Unrestricted {
            return Err(refuse("operator_key_from_agent_scope"));
        }
        if !key.matches(presented.expose_for_transport()) {
            return Err(refuse("operator_key_invalid"));
        }
        return Ok((request, Access::Operator));
    }
    if TOKENLESS_WORKER_READS.contains(&request.method.as_str()) {
        return Ok((request, Access::Public));
    }
    if request.session_token.is_some() {
        return Err(refuse("session_token_not_supported"));
    }
    if !peer.admits(&request) {
        return Err(PeerScope::refusal(&request));
    }
    Err(refuse("operator_key_required"))
}
