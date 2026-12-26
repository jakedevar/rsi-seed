// #9635: In-memory, verifier-only session token registry with RAII turn revocation
// #9635: and deferred redaction-verifier cleanup. Never stores plaintext bearers.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use rsi_common::rpc::AgentTransportBearer;
use rsi_common::session_token_redaction::{
    track_live_verifier, transport_verifier, untrack_live_verifier,
};
use rsid_core::error::{DaemonError, Result};
use uuid::Uuid;

// #9635: Live metadata bound to one active domain-separated token verifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenEntry {
    pub session_id: Uuid,
    pub invocation_id: Uuid,
    pub expected_worker_unit: Option<String>,
}

#[derive(Default)]
struct TokenState {
    by_verifier: HashMap<[u8; 32], TokenEntry>,
    by_session: HashMap<Uuid, [u8; 32]>,
}

// #9635: Daemon-owned in-memory token registry (empty after restart; recovery mints nothing).
#[derive(Default)]
pub struct TokenRegistry {
    state: Mutex<TokenState>,
}

impl TokenRegistry {
    // #9635: Mint a fresh 256-bit hex bearer for `(session_id, invocation_id)`, replacing
    // #9635: any prior active token for `session_id` and binding the exact Linux worker
    // #9635: scope unit name before provider spawn forks.
    pub fn mint(
        self: &Arc<Self>,
        session_id: Uuid,
        invocation_id: Uuid,
    ) -> Result<(AgentTransportBearer, TurnTokenGuard, RedactionVerifierGuard)> {
        let mut raw = [0_u8; 32];
        getrandom::fill(&mut raw)
            .map_err(|error| DaemonError::Process(format!("mint session token rng: {error}")))?;
        let plaintext = hex::encode(raw);
        let verifier = transport_verifier(&plaintext).ok_or_else(|| {
            DaemonError::Process("minted session token failed verifier derivation".to_string())
        })?;

        #[cfg(target_os = "linux")]
        let expected_worker_unit =
            Some(rsid_ops::process_scope::reserve_worker_unit_nonce(invocation_id).1);
        #[cfg(not(target_os = "linux"))]
        let expected_worker_unit: Option<String> = None;

        let entry = TokenEntry {
            session_id,
            invocation_id,
            expected_worker_unit: expected_worker_unit.clone(),
        };
        {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(previous) = state.by_session.insert(session_id, verifier) {
                state.by_verifier.remove(&previous);
            }
            // #9635: Register redaction verifier under the registry write lock so it never lags minting.
            track_live_verifier(verifier);
            state.by_verifier.insert(verifier, entry);
        }

        tracing::info!(
            %session_id,
            %invocation_id,
            worker_unit = ?expected_worker_unit,
            "minted session token"
        );

        let token_guard = TurnTokenGuard {
            registry: Arc::clone(self),
            session_id,
            invocation_id,
            verifier,
            revoked: AtomicBool::new(false),
        };
        let redaction_guard = RedactionVerifierGuard {
            verifier,
            untracked: false,
        };
        Ok((
            AgentTransportBearer::from(plaintext),
            token_guard,
            redaction_guard,
        ))
    }

    // #9635: Resolve a presented transport bearer strictly by its SHA-256 verifier.
    pub fn lookup(&self, presented_token: &str) -> Option<TokenEntry> {
        let verifier = transport_verifier(presented_token)?;
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.by_verifier.get(&verifier).cloned()
    }

    // #9649: True iff `session_id` currently holds an active verifier in the registry whose
    // #9649: entry matches both `session_id` and `invocation_id` (re-checked at write tx boundary).
    pub fn is_invocation_active(&self, session_id: Uuid, invocation_id: Uuid) -> bool {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(verifier) = state.by_session.get(&session_id) else {
            return false;
        };
        state.by_verifier.get(verifier).is_some_and(|entry| {
            entry.session_id == session_id && entry.invocation_id == invocation_id
        })
    }

    // #9635: Revoke one specific minted verifier without disturbing a newer turn's replacement token.
    pub fn revoke_verifier(&self, session_id: Uuid, verifier: &[u8; 32]) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.by_verifier.remove(verifier);
        if state.by_session.get(&session_id) == Some(verifier) {
            state.by_session.remove(&session_id);
        }
    }

    // #9635: Revoke whichever token is currently active for `session_id` (used before SIGINT/SIGKILL).
    pub fn revoke_session(&self, session_id: Uuid) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(verifier) = state.by_session.remove(&session_id) {
            state.by_verifier.remove(&verifier);
        }
    }

    // #9635: Revoke every active token immediately (used during daemon shutdown / `Turns::stop_all`).
    pub fn revoke_all(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.by_verifier.clear();
        state.by_session.clear();
    }
}

// #9635: RAII guard revoking one turn's token immediately on `revoke()` or `Drop` and
// #9635: clearing any unconsumed worker-unit nonce reservation.
pub struct TurnTokenGuard {
    registry: Arc<TokenRegistry>,
    session_id: Uuid,
    invocation_id: Uuid,
    verifier: [u8; 32],
    revoked: AtomicBool,
}

impl TurnTokenGuard {
    // #9635: Idempotently revoke this turn's token and clear any unconsumed unit nonce.
    pub fn revoke(&self) {
        if !self.revoked.swap(true, Ordering::AcqRel) {
            self.registry
                .revoke_verifier(self.session_id, &self.verifier);
            rsid_ops::process_scope::clear_reserved_worker_unit_nonce(self.invocation_id);
        }
    }
}

impl Drop for TurnTokenGuard {
    fn drop(&mut self) {
        self.revoke();
    }
}

// #9635: RAII guard keeping a minted verifier tracked in `session_token_redaction`
// #9635: until after turn event persistence has flushed (`persistence.barrier()`).
pub struct RedactionVerifierGuard {
    verifier: [u8; 32],
    untracked: bool,
}

impl RedactionVerifierGuard {
    // #9635: Stop tracking the verifier once persistence has flushed all turn events.
    pub fn untrack(mut self) {
        if !self.untracked {
            self.untracked = true;
            untrack_live_verifier(&self.verifier);
        }
    }
}

impl Drop for RedactionVerifierGuard {
    fn drop(&mut self) {
        if !self.untracked {
            self.untracked = true;
            untrack_live_verifier(&self.verifier);
        }
    }
}
