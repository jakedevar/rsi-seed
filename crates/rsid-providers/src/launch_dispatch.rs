//! #4828, #4829: the provider-independent half of the dispatch-time authority
//! invariant (rsid's `session::dispatch_authority` keeps the half that owns a
//! started provider process and re-exports this one at its old paths).
//!
//! Admission checks a launch's tuple against the live grant chain, then
//! releases the store lock for context, tokens and gates. The store lock is
//! never held across a provider effect (#4889, #4890). Linearization with
//! tightenings is the in-memory authority fence
//! (`store_support::authority_fence`): a launch holds its shared side from
//! [`check`] through its first provider effect, and every grant or ceiling
//! write made through the daemon holds the exclusive side around its commit
//! ([`hold_tightening`]). So a launch is either admitted before a tightening
//! commits (then it is a running session, stopped with
//! `launch_dispatch_authority_revoked` at its next checkpoint) or checked
//! after it and refused before any effect.
//!
//! - [`check`]: the hold, then `Store::check_dispatch_authority` in one short
//!   critical section. The launch's permit carries the stamp and the hold.
//! - [`recheck`]: a checkpoint after the effect window; [`recheck_held`]: one
//!   inside it.
//! - [`DeferredDispatch`]: the App Server holds from its spawn through its
//!   first `turn/start` enqueue, with a recheck at every handshake boundary.
//! - Every later model request of an in-process or App Server session is a
//!   checkpoint in Model Control. Residual: a write made outside the daemon
//!   (raw SQL) takes no hold and is caught at the next checkpoint, since
//!   every recheck reruns the live gate.

use crate::store::manager_resources::{DispatchFence, DispatchStamp};
use rsi_common::harness_manager_v2::{
    LAUNCH_DISPATCH_AUTHORITY_REFUSED, LAUNCH_DISPATCH_AUTHORITY_REVOKED,
    LAUNCH_DISPATCH_STOP_UNCONFIRMED, ManagerLaunchChoiceV2,
};
use rsi_common::types::SessionProvider;
use rsid_core::store_lock::Mutex;
use rsid_store::model_control::AdmissionPermit;
use rsid_store::store_support::authority_fence::{AuthorityFence, LaunchHold, TighteningHold};
use uuid::Uuid;

use crate::claude::LaunchConfig;
use crate::codex_app_server::AppServerLaunchGate;
use crate::error::{DaemonError, Result};
use crate::store::Store;

/// A stamp is plain data: `'static`, `Clone` and `Send`, so it can never
/// carry a store guard across the provider start (#4889, #4890).
const _: () = {
    const fn plain_data<T: 'static + Clone + Send + Sync>() {}
    plain_data::<DispatchStamp>();
};

/// The tuple a provider is handed, in the shape admission checked.
fn dispatched_tuple(provider: SessionProvider, config: &LaunchConfig) -> ManagerLaunchChoiceV2 {
    ManagerLaunchChoiceV2 {
        provider,
        model: config.model.clone().unwrap_or_default(),
        effort: config.effort.clone(),
    }
}

/// `<code>: <detail>`, the typed refusal shape every dispatch error uses.
#[must_use]
pub fn coded(code: &str, detail: &str) -> DaemonError {
    DaemonError::InvalidParam(format!("{code}: {detail}"))
}

/// The exclusive side of the fence, for a grant, ceiling, appointment or
/// policy write: hold it around the commit only, and take it before the
/// store lock.
pub async fn hold_tightening() -> TighteningHold {
    AuthorityFence::process().hold_tightening().await
}

async fn hold_launch(code: &str) -> Result<LaunchHold> {
    AuthorityFence::process()
        .hold_launch()
        .await
        .map_err(|busy| coded(code, busy))
}

pub async fn check_resume(
    store: &Mutex<Store>,
    session_id: Uuid,
    permit: &AdmissionPermit,
    provider: SessionProvider,
    config: &mut LaunchConfig,
    fence: Option<DispatchFence>,
    scratch: &crate::worker_isolation::ScratchPlan,
) -> Result<DispatchStamp> {
    crate::worker_isolation::prepare_manager_scratch_in(store, config, false, scratch).await?;
    check(store, session_id, permit, provider, config, fence).await
}

/// Check `permit`'s dispatch right before its provider effect, with the
/// launch's own `fence`: take the launch's hold, then judge both in one short
/// store critical section. The permit carries the stamp and the hold.
///
/// # Errors
/// The fence's refusal or `launch_dispatch_authority_refused: <refusal>`;
/// the caller settles it as its launch refusal before any provider effect.
pub async fn check(
    store: &Mutex<Store>,
    session_id: Uuid,
    permit: &AdmissionPermit,
    provider: SessionProvider,
    config: &LaunchConfig,
    fence: Option<DispatchFence>,
) -> Result<DispatchStamp> {
    let hold = hold_launch(LAUNCH_DISPATCH_AUTHORITY_REFUSED).await?;
    let checked = {
        let guard = store.lock().await;
        // #7548: every provider spawn of a session passes here first, so this
        // is where its launch learns whether it is an agent's.
        crate::claude::record_managed_agent_dispatch(
            session_id,
            guard.is_managed_agent_session(session_id, config.parent_id, config.continued_from),
        );
        if let Some(route) = guard.session_resource_launch_route(session_id, provider)? {
            route
                .validate(
                    provider,
                    config.model.as_deref(),
                    config.openai_base_url.as_deref(),
                )
                .map_err(|code| DaemonError::InvalidParam(code.into()))?;
        }
        #[cfg(any(test, feature = "test-seam"))]
        run_hook_for_test(&BEFORE_DISPATCH_CHECK, session_id, &guard);
        guard.check_dispatch_authority(
            permit.invocation_id(),
            &dispatched_tuple(provider, config),
            fence,
        )
    };
    let stamp = checked.inspect_err(|error| {
        tracing::warn!(%session_id, invocation_id = %permit.invocation_id(), %error, "provider dispatch refused by the live grant chain");
    })?;
    permit.record_dispatch(stamp.clone(), Some(hold));
    #[cfg(any(test, feature = "test-seam"))]
    run_admitted_hooks_for_test(store, session_id).await;
    Ok(stamp)
}

/// A checkpoint after the launch's effect window: a fresh hold queues behind
/// every tightening waiting on the fence, so the recheck sees each of them.
///
/// # Errors
/// `launch_dispatch_authority_revoked: <refusal>`.
pub async fn recheck(store: &Mutex<Store>, session_id: Uuid, stamp: &DispatchStamp) -> Result<()> {
    let _checkpoint = hold_launch(LAUNCH_DISPATCH_AUTHORITY_REVOKED).await?;
    recheck_held(store, session_id, stamp).await
}

/// A recheck inside the launch's own effect window (its hold is held).
///
/// # Errors
/// `launch_dispatch_authority_revoked: <refusal>`.
pub async fn recheck_held(
    store: &Mutex<Store>,
    session_id: Uuid,
    stamp: &DispatchStamp,
) -> Result<()> {
    #[cfg(any(test, feature = "test-seam"))]
    if take_revocation_for_test(session_id) {
        return Err(coded(LAUNCH_DISPATCH_AUTHORITY_REVOKED, "test revocation"));
    }
    let rechecked = store.lock().await.revalidate_dispatch_authority(stamp);
    rechecked.inspect_err(|error| {
        tracing::warn!(%session_id, invocation_id = %stamp.invocation_id(), %error, "provider dispatch revoked at its checkpoint");
    })
}

/// The deferred App Server dispatch: the hold and the check at its spawn
/// boundary, a recheck under the hold at every handshake boundary up to the
/// first `turn/start`, then the hold ends and the recheck after that enqueue
/// is linearized after every waiting tightening. The permit carries the
/// stamp, so Model Control rechecks every later turn.
pub struct DeferredDispatch {
    store: std::sync::Arc<Mutex<Store>>,
    session_id: Uuid,
    permit: AdmissionPermit,
    config: LaunchConfig,
    fence: Option<DispatchFence>,
    hold: std::sync::Mutex<Option<LaunchHold>>,
}

impl DeferredDispatch {
    #[must_use]
    pub fn new(
        store: std::sync::Arc<Mutex<Store>>,
        session_id: Uuid,
        permit: AdmissionPermit,
        config: LaunchConfig,
        fence: Option<DispatchFence>,
    ) -> Self {
        Self {
            store,
            session_id,
            permit,
            config,
            fence,
            hold: std::sync::Mutex::new(None),
        }
    }

    /// One handshake boundary.
    ///
    /// # Errors
    /// The check's or a recheck's refusal.
    ///
    /// # Panics
    /// When the hold's mutex is poisoned.
    pub async fn gate(&self, checkpoint: AppServerLaunchGate) -> Result<()> {
        let Some(stamp) = self.permit.dispatch_stamp() else {
            check(
                &self.store,
                self.session_id,
                &self.permit,
                SessionProvider::CodexAppServer,
                &self.config,
                self.fence.clone(),
            )
            .await?;
            // The hold stays with this dispatch until the first turn/start.
            let hold = self.permit.take_dispatch_hold();
            *self.hold.lock().expect("dispatch hold") = hold;
            return Ok(());
        };
        if checkpoint == AppServerLaunchGate::AfterFirstTurn {
            let hold = self.hold.lock().expect("dispatch hold").take();
            drop(hold);
            return recheck(&self.store, self.session_id, &stamp).await;
        }
        recheck_held(&self.store, self.session_id, &stamp).await
    }
}

/// The invocation error class of a dispatch refusal or revocation: its typed
/// code, so the ledger names why the provider never started or was stopped.
#[must_use]
pub fn refusal_class(error: &DaemonError) -> Option<&'static str> {
    match error {
        DaemonError::InvalidParam(detail) => [
            LAUNCH_DISPATCH_STOP_UNCONFIRMED,
            LAUNCH_DISPATCH_AUTHORITY_REFUSED,
            LAUNCH_DISPATCH_AUTHORITY_REVOKED,
        ]
        .into_iter()
        .find(|code| detail.starts_with(code)),
        _ => None,
    }
}

#[cfg(any(test, feature = "test-seam"))]
type DispatchHook = Box<dyn FnOnce(&Store) + Send>;

#[cfg(any(test, feature = "test-seam"))]
type DispatchHooks =
    std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<Uuid, DispatchHook>>>;

#[cfg(any(test, feature = "test-seam"))]
static BEFORE_DISPATCH_CHECK: DispatchHooks = std::sync::LazyLock::new(Default::default);

#[cfg(any(test, feature = "test-seam"))]
static AFTER_DISPATCH_CHECK: DispatchHooks = std::sync::LazyLock::new(Default::default);

#[cfg(any(test, feature = "test-seam"))]
type AdmittedHook = Box<dyn FnOnce() -> futures::future::BoxFuture<'static, ()> + Send>;

#[cfg(any(test, feature = "test-seam"))]
static WHILE_ADMITTED: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<Uuid, AdmittedHook>>,
> = std::sync::LazyLock::new(Default::default);

#[cfg(any(test, feature = "test-seam"))]
static REVOKE_AT_RECHECK: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<Uuid>>> =
    std::sync::LazyLock::new(Default::default);

/// Run `edit` on the store right before `session_id`'s dispatch check: a
/// tightening committed before the check, which must refuse it.
///
/// # Panics
/// When the hook registry is poisoned.
#[cfg(any(test, feature = "test-seam"))]
pub fn install_before_dispatch_gate_for_test(
    session_id: Uuid,
    edit: impl FnOnce(&Store) + Send + 'static,
) {
    BEFORE_DISPATCH_CHECK
        .lock()
        .unwrap()
        .insert(session_id, Box::new(edit));
}

/// Run `edit` on the store right after `session_id`'s dispatch check passed
/// and released the store lock, before the provider effect, WITHOUT a fence
/// hold: a write made outside the daemon (raw SQL), which the next recheck
/// must catch. Panics when a store guard is still held there (#4889).
///
/// # Panics
/// When the hook registry is poisoned.
#[cfg(any(test, feature = "test-seam"))]
pub fn install_after_dispatch_check_for_test(
    session_id: Uuid,
    edit: impl FnOnce(&Store) + Send + 'static,
) {
    AFTER_DISPATCH_CHECK
        .lock()
        .unwrap()
        .insert(session_id, Box::new(edit));
}

/// Await `interleave` right after `session_id`'s dispatch check passed,
/// while the launch holds its effect window: the deterministic interleaving
/// of a tightening that must wait for the launch's first effect.
///
/// # Panics
/// When the hook registry is poisoned.
#[cfg(any(test, feature = "test-seam"))]
pub fn install_while_admitted_for_test(
    session_id: Uuid,
    interleave: impl FnOnce() -> futures::future::BoxFuture<'static, ()> + Send + 'static,
) {
    WHILE_ADMITTED
        .lock()
        .unwrap()
        .insert(session_id, Box::new(interleave));
}

/// Refuse `session_id`'s next recheck as revoked, once: a tightening the
/// recheck after its provider start sees, for a route whose settlement (not
/// whose gate) a test exercises (#4967).
///
/// # Panics
/// When the hook registry is poisoned.
#[cfg(any(test, feature = "test-seam"))]
pub fn install_revocation_at_recheck_for_test(session_id: Uuid) {
    REVOKE_AT_RECHECK.lock().unwrap().insert(session_id);
}

#[cfg(any(test, feature = "test-seam"))]
fn take_revocation_for_test(session_id: Uuid) -> bool {
    REVOKE_AT_RECHECK.lock().unwrap().remove(&session_id)
}

#[cfg(any(test, feature = "test-seam"))]
fn take_hook_for_test(hooks: &DispatchHooks, session_id: Uuid) -> Option<DispatchHook> {
    hooks.lock().unwrap().remove(&session_id)
}

#[cfg(any(test, feature = "test-seam"))]
fn run_hook_for_test(hooks: &DispatchHooks, session_id: Uuid, store: &Store) {
    if let Some(edit) = take_hook_for_test(hooks, session_id) {
        edit(store);
    }
}

#[cfg(any(test, feature = "test-seam"))]
async fn run_admitted_hooks_for_test(store: &Mutex<Store>, session_id: Uuid) {
    if let Some(edit) = take_hook_for_test(&AFTER_DISPATCH_CHECK, session_id) {
        // #4889: every caller dispatches right after this returns, so the
        // store must be free here: no guard is held across a provider start.
        let guard = store
            .try_lock()
            .expect("#4889: a store guard is held across the provider dispatch");
        edit(&guard);
    }
    let interleave = WHILE_ADMITTED.lock().unwrap().remove(&session_id);
    if let Some(interleave) = interleave {
        interleave().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dispatch_refuses_a_lost_inline_endpoint_before_any_provider_effect_5928() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let session = Uuid::new_v4();
        let model = "us.anthropic.claude-opus-5-5";
        store
            .lock()
            .await
            .freeze_session_resource_provider(
                session,
                SessionProvider::Harness,
                Some(model),
                Some("http://localhost:1234/v1"),
            )
            .unwrap();
        let permit = AdmissionPermit::for_invocation_test(Uuid::new_v4());
        // Deliberately rebuild the broken pre-fix continuation: its model is
        // Bedrock-shaped but its original custom endpoint has been dropped.
        let config = LaunchConfig {
            completion_gates: None,
            query: "continue".into(),
            title: None,
            agent_role: None,
            epic_spawn_ordinal: None,
            working_dir: None,
            provider: Some(SessionProvider::Harness),
            model: Some(model.into()),
            configured_context_window: None,
            max_turns: None,
            system_prompt: None,
            resume_session_id: None,
            session_kind: None,
            project_id: None,
            rsi_session_id: Some(session),
            rsi_socket: None,
            rsi_session_token: None,
            continued_from: None,
            openai_base_url: None,
            openai_api_key: None,
            disable_deferred_tool_loading: false,
            conversation_history: None,
            workflow_id: None,
            workflow_id_override: None,
            max_retries: None,
            group_id: None,
            parent_id: None,
            effort: None,
            issue_identifier: None,
            issue_url: None,
            issue_tracker_id: None,
            scheduled_job_id: None,
            model_invocation_owner: None,
            model_invocation_dedup_key: None,
            model_invocation_request_fingerprint: None,
            skip_project_model_default: false,
            tool_policy: None,
            model_invocation_purpose:
                rsi_common::model_control::ModelInvocationPurpose::SessionContinueResume,
            sandbox: None,
            cargo_target_dir: None,
            execution_scratch: None,
            is_eval: true,
            skip_context_pipeline: true,
            capability_class: None,
            tags: Vec::new(),
            topology_node_id: None,
            topology_iteration: 0,
            structured_handoff: false,
            exec_target: rsi_common::exec_target::ExecTarget::Host,
            bench_profile: None,
            loop_knobs: Default::default(),
            inject_harness_preamble: true,
            seed_agent_tools: false,
            session_profile: rsi_common::session_profile::SessionProfileId::Default,
        };
        let error = check(
            &store,
            session,
            &permit,
            SessionProvider::Harness,
            &config,
            None,
        )
        .await
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("session_resource_route_unavailable"),
            "{error}"
        );
        assert!(permit.dispatch_stamp().is_none());
    }
}
