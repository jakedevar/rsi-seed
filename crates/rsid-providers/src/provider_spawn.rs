//! The single provider-spawn chokepoint (#9512) and what follows a spawn
//! (#9520: [`after_spawn`], moved from `rsid::session::dispatch_authority`,
//! and the launcher impl of [`FreshCliLauncher`]). Moved whole from
//! `rsid::session::provider_spawn`: the dispatch `match`, the launcher trait,
//! the tool-policy guard and the client arms of the fresh launcher that need
//! no session-manager state. `rsid` keeps the launchers that read its manager
//! and the Harness arm, and converts [`SpawnedProcess`] into its own process
//! enum, which also carries the app-server and scripted test variants.

use std::sync::Arc;
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::agy::{AgyClient, AgyProcess};
use crate::claude::{ClaudeClient, ClaudeProcess, LaunchConfig, StreamEvent};
use crate::codex::{CodexClient, CodexProcess};
use crate::error::{DaemonError, Result};
use crate::openai::{OpenAiClient, OpenAiProcess};
use crate::spawn_preflight::{
    ProviderToolPolicy, bedrock_vendor_preflight, codex_custody_refusal_with,
    openrouter_harness_preflight,
};
use crate::store::Store;
use rsi_common::types::SessionProvider;
use rsid_store::model_control::call_control::{
    ModelCallControl, ModelCallSettlementHandle, StoreBackedModelCallControl,
};
use rsid_store::model_control::registry::RuntimeExecutionRoute;
use rsid_store::model_control::{AdmissionPermit, CliExecutionCapability};
use rsid_store::store_support::spawn_single_flight::SpawnGuard;

/// Process handle for a harness session (task-based, like OpenAiProcess).
pub struct HarnessProcess {
    pub task_handle: tokio::task::JoinHandle<()>,
    pub cancel: tokio_util::sync::CancellationToken,
    pub launch_invocation_id: Uuid,
    // #9667: shared with every running tool thread, which an aborted task cannot stop.
    pub in_flight: Arc<()>,
}

impl HarnessProcess {
    pub fn interrupt(&self) -> Result<()> {
        self.cancel.cancel();
        Ok(())
    }

    pub async fn kill(&mut self) -> Result<()> {
        self.cancel.cancel();
        self.task_handle.abort();
        Ok(())
    }

    pub fn is_finished(&self) -> bool {
        self.task_handle.is_finished() && Arc::strong_count(&self.in_flight) == 1
    }
}

/// What [`spawn_provider_process`] started: one variant per process shape the
/// dispatch can produce.
pub enum SpawnedProcess {
    Claude(ClaudeProcess),
    Codex(CodexProcess),
    Local(OpenAiProcess),
    Antigravity(AgyProcess),
    Harness(HarnessProcess),
}

/// The single provider-dispatch chokepoint. Performs the provider `match` +
/// `client.launch()` exactly once and wraps the result in [`ProviderProcess`].
///
/// `_guard` is a **mandatory single-flight witness**: this fn cannot be called
/// without an acquired [`SpawnGuard`], so every provider subprocess is created
/// inside a guarded span by construction. The caller retains ownership of the
/// guard and controls its drop timing (fn-return for the `tokio::spawn`-monitor
/// sites; explicit drop-before-inline-monitor for the two rotation sites). The
/// borrow ends when this fn returns, before the caller's `active.insert` and any
/// `drop(spawn_guard)`, so guard lifetime is unchanged at every call site.
///
/// Returns `(ProviderProcess, event_rx)` for CLI-shaped providers. The
/// `CodexAppServer` *deferred/async* spawn (the background task in `launch.rs`)
/// is intentionally NOT routed here — its shape is `(…, impl ProviderSession)`,
/// incompatible with `(…, rx)`. `CodexAppServer` reaching *this* fn (continue /
/// rotation) falls back to the Codex CLI, matching pre-refactor behavior.
// The Codex and CodexAppServer→Codex-fallback arms share a body but are kept
// distinct so the fallback stays self-documenting (mirrors the removed per-site
// dispatch); do not merge them.
#[allow(clippy::match_same_arms)]
pub fn spawn_provider_process<L: ProviderLauncher>(
    provider: SessionProvider,
    config: &LaunchConfig,
    inner: &L,
    admission_permit: &AdmissionPermit,
    _guard: &SpawnGuard,
    // #4828, #4829: the live grant chain admitted this exact dispatch in a
    // short check that released the store lock; the caller revalidates the
    // stamp right after this returns. No store guard is held across it.
    _dispatch: &rsid_store::store::manager_resources::DispatchStamp,
) -> Result<(SpawnedProcess, mpsc::Receiver<StreamEvent>)> {
    provider_spawn_preflight(provider, config, inner)?;
    if let Some(id) = config.rsi_session_id {
        rsi_common::seat_mcp::begin_invocation(id, config.loop_knobs.evidence_only.is_some());
    }
    // #2759: the turn the topology executor opened to obtain a node's handoff
    // carries the handoff schema, on the CLIs that take one (Claude
    // `--json-schema`, Codex `--output-schema`). Every other launch, and every
    // other provider, is unchanged.
    let structured_config;
    let config = if matches!(
        provider,
        SessionProvider::Claude
            | SessionProvider::Codex
            | SessionProvider::Pioneer
            | SessionProvider::CodexAppServer
    ) && config
        .rsi_session_id
        .is_some_and(crate::structured_handoff::take_for_launch)
    {
        structured_config = LaunchConfig {
            structured_handoff: true,
            ..config.clone()
        };
        &structured_config
    } else {
        config
    };
    // #792: a session with a tool policy may only run on the Harness loop.
    let guarded = ToolPolicyGuard { inner, provider };
    let launcher = &guarded;
    // #694 K1: an authoritative invalid/exhausted credential check is a
    // launch-time admission refusal, never a mid-run crash.
    crate::vault::admit_provider_spawn(provider, config)?;
    match provider {
        SessionProvider::Claude => {
            let (p, rx) = launcher.launch_claude(
                config,
                admission_permit.claim_cli_execution(RuntimeExecutionRoute::ClaudeCli)?,
            )?;
            Ok((SpawnedProcess::Claude(p), rx))
        }
        SessionProvider::Codex => {
            let (p, rx) = launcher.launch_codex(
                config,
                admission_permit.claim_cli_execution(RuntimeExecutionRoute::CodexCli)?,
            )?;
            Ok((SpawnedProcess::Codex(p), rx))
        }
        SessionProvider::Pioneer => {
            let (p, rx) = launcher.launch_codex(
                config,
                admission_permit.claim_cli_execution(RuntimeExecutionRoute::CodexCli)?,
            )?;
            Ok((SpawnedProcess::Codex(p), rx))
        }
        SessionProvider::Bedrock => {
            // Codex and the Bedrock Responses Harness speak only the
            // OpenAI-compatible API. Fresh launches move Claude models to
            // Claude Code or the Harness provider before this point.
            bedrock_vendor_preflight(config)?;
            let model = config
                .model
                .as_deref()
                .unwrap_or(crate::bedrock::BEDROCK_DEFAULT_MODEL);
            if launcher.runtime_config().bedrock_route_for(model)
                == crate::config::OpenRouterRoute::Harness
            {
                let preflight = if model.trim().is_empty() {
                    Err("unsupported_model")
                } else if !launcher.bedrock_region_available() {
                    Err("missing_region")
                } else if !launcher.bedrock_credential_available() {
                    Err("missing_credential")
                } else {
                    Ok(())
                };
                if let Err(cause) = preflight {
                    if !launcher.runtime_config().bedrock_fallback_enabled() {
                        return Err(DaemonError::InvalidParam(format!(
                            "Bedrock harness route preflight: {cause}"
                        )));
                    }
                    let (p, rx) = launcher.launch_codex(
                        config,
                        admission_permit.claim_cli_execution(RuntimeExecutionRoute::CodexCli)?,
                    )?;
                    return Ok((SpawnedProcess::Codex(p), prepend_fallback_events(rx, cause)));
                }
                let (p, rx) = launcher.launch_harness(config)?;
                return Ok((SpawnedProcess::Harness(p), rx));
            }
            let (p, rx) = launcher.launch_codex(
                config,
                admission_permit.claim_cli_execution(RuntimeExecutionRoute::CodexCli)?,
            )?;
            Ok((SpawnedProcess::Codex(p), rx))
        }
        SessionProvider::OpenRouter => {
            let model = config
                .model
                .as_deref()
                .unwrap_or(rsid_store::store_support::provider_defaults::OPENROUTER_DEFAULT_MODEL);
            let (route, source) = launcher.runtime_config().openrouter_route_resolution(model);
            let selection =
                |engine, fallback_cause| rsid_leaf::api_route_selection::RouteSelection {
                    engine,
                    configured_route: route.as_str(),
                    source: source.as_str(),
                    fallback_cause,
                };
            // The operator's explicit `codex_cli` route (global or per model) is
            // an opt-in, not a fallback; it is recorded with its source.
            if route == crate::config::OpenRouterRoute::CodexCli {
                let (p, rx) = launcher.launch_codex(
                    config,
                    admission_permit.claim_cli_execution(RuntimeExecutionRoute::CodexCli)?,
                )?;
                note_route_selection(config, selection("codex_cli", None));
                return Ok((SpawnedProcess::Codex(p), rx));
            }
            let preflight =
                openrouter_harness_preflight(model, launcher.openrouter_credential_available());
            if let Err(cause) = preflight {
                // #3141: a failed Harness preflight is a loud typed refusal
                // unless the operator opted into the Codex CLI fallback.
                if !launcher.runtime_config().openrouter_fallback_enabled() {
                    return Err(DaemonError::OpenRouterRoutePreflight { cause });
                }
                let (p, rx) = launcher.launch_codex(
                    config,
                    admission_permit.claim_cli_execution(RuntimeExecutionRoute::CodexCli)?,
                )?;
                note_route_selection(config, selection("codex_cli", Some(cause)));
                return Ok((SpawnedProcess::Codex(p), prepend_fallback_events(rx, cause)));
            }
            let (p, rx) = launcher.launch_harness(config)?;
            note_route_selection(config, selection("harness", None));
            Ok((SpawnedProcess::Harness(p), rx))
        }
        // Local is an in-process OpenAI-compatible HTTP task, not a CLI child.
        // Its per-request admission is intentionally outside this CLI/process
        // slice and cannot consume this execution capability.
        SessionProvider::Local => {
            let (p, rx) = launcher.launch_local(config, admission_permit.clone())?;
            Ok((SpawnedProcess::Local(p), rx))
        }
        SessionProvider::Antigravity => {
            let (p, rx) = launcher.launch_agy(
                config,
                admission_permit.claim_cli_execution(RuntimeExecutionRoute::AntigravityCli)?,
            )?;
            Ok((SpawnedProcess::Antigravity(p), rx))
        }
        // Continue/rotation route CodexAppServer to the Codex CLI. `launch_session`
        // intercepts CodexAppServer as its deferred path BEFORE calling this fn, so
        // this arm is only reached from continue/rotation — mirroring the old
        // per-site Codex-CLI fallback.
        SessionProvider::CodexAppServer => {
            let (p, rx) = launcher.launch_codex(
                config,
                admission_permit.claim_cli_execution(RuntimeExecutionRoute::CodexCli)?,
            )?;
            Ok((SpawnedProcess::Codex(p), rx))
        }
        // Harness is an in-process API loop. Its explicit per-turn controller
        // remains outside this CLI/process slice.
        SessionProvider::Harness => {
            let (p, rx) = launcher.launch_harness(config)?;
            Ok((SpawnedProcess::Harness(p), rx))
        }
        // `SessionProvider` is `#[non_exhaustive]`; an unknown provider is
        // rejected rather than silently spawned.
        other => Err(DaemonError::InvalidParam(format!(
            "unsupported provider for spawn: {other:?}"
        ))),
    }
}

// #9667: the Harness twin of `spawn_provider_process`: it takes the same witnesses and a turn whose checks all ran before its message was committed, so it admits nothing, builds no fence and has no error to return.
pub fn start_harness_turn(
    launcher: &FreshCliLauncher,
    turn: crate::harness_loop::HarnessTurn,
    config: &LaunchConfig,
    _guard: &SpawnGuard,
    _dispatch: &rsid_store::store::manager_resources::DispatchStamp,
) -> (SpawnedProcess, mpsc::Receiver<StreamEvent>) {
    if let Some(id) = config.rsi_session_id {
        rsi_common::seat_mcp::begin_invocation(id, config.loop_knobs.evidence_only.is_some());
    }
    let (process, events) = crate::harness_loop::launch(launcher, turn, config);
    (SpawnedProcess::Harness(process), events)
}

/// #3141: record the route an OpenRouter launch took for its session's monitor.
fn note_route_selection(
    config: &LaunchConfig,
    selection: rsid_leaf::api_route_selection::RouteSelection,
) {
    if let Some(session_id) = config.rsi_session_id {
        rsid_leaf::api_route_selection::note_selected(session_id, selection);
    }
}

pub fn prepend_fallback_events(
    mut source: mpsc::Receiver<StreamEvent>,
    cause: &'static str,
) -> mpsc::Receiver<StreamEvent> {
    let (tx, rx) = mpsc::channel(256);
    for event in [
        StreamEvent {
            event_type: "route_fallback".into(),
            data: serde_json::json!({"from":"harness","to":"codex_cli","reason":cause}),
        },
        StreamEvent {
            event_type: "credential_cli_exposure".into(),
            data: serde_json::json!({"reason":"fallback"}),
        },
    ] {
        let _ = tx.try_send(event);
    }
    tokio::spawn(async move {
        while let Some(event) = source.recv().await {
            if tx.send(event).await.is_err() {
                break;
            }
        }
    });
    rx
}

/// Parametrizes the genuine per-site launch differences behind a closed set of
/// two impls: [`CachedLauncher`] (the `&self` sites, reusing the manager's
/// cached provider clients) and [`FreshLauncher`] (the rotation sites, building
/// fresh clients inline). Each leaf launches one provider and returns the same
/// `(Process, event_rx)` pair the primitive wraps.
pub trait ProviderLauncher {
    fn runtime_config(&self) -> &crate::config::RuntimeConfig;
    /// #792: the launching session's Harness tool policy, if any. A session
    /// with a policy may only be started on the Harness loop, where it is
    /// enforced; [`ToolPolicyGuard`] refuses every other provider process.
    fn session_tool_policy(&self) -> Option<&rsi_common::harness_tool_policy::HarnessToolPolicy> {
        None
    }
    /// #2755: the refusal of a Codex CLI launch that would run without the
    /// sandbox custody hook because the installed codex-cli does not trust it,
    /// or `None`. The default asks the process-wide canary; a launcher that
    /// owns a private service overrides it.
    fn codex_custody_refusal(&self, config: &LaunchConfig) -> Option<String> {
        codex_custody_refusal_with(
            crate::provider_contract::ProviderContractService::global(),
            self.runtime_config(),
            config,
        )
    }
    fn bedrock_credential_available(&self) -> bool {
        crate::vault::global().resolvable(crate::vault::Slot::Bedrock)
    }
    fn bedrock_region_available(&self) -> bool {
        crate::bedrock::region().is_ok()
    }
    fn openrouter_credential_available(&self) -> bool {
        crate::openrouter::openrouter_credential().is_ok()
    }
    fn launch_claude(
        &self,
        config: &LaunchConfig,
        execution: CliExecutionCapability,
    ) -> Result<(ClaudeProcess, mpsc::Receiver<StreamEvent>)>;
    fn launch_codex(
        &self,
        config: &LaunchConfig,
        execution: CliExecutionCapability,
    ) -> Result<(CodexProcess, mpsc::Receiver<StreamEvent>)>;
    fn launch_local(
        &self,
        config: &LaunchConfig,
        initial_admission_permit: AdmissionPermit,
    ) -> Result<(OpenAiProcess, mpsc::Receiver<StreamEvent>)>;
    fn launch_agy(
        &self,
        config: &LaunchConfig,
        execution: CliExecutionCapability,
    ) -> Result<(AgyProcess, mpsc::Receiver<StreamEvent>)>;
    fn launch_harness(
        &self,
        config: &LaunchConfig,
    ) -> Result<(HarnessProcess, mpsc::Receiver<StreamEvent>)>;
}

/// #792, #2758: wraps a launcher so a session under a tool policy only starts a
/// process that can enforce every field the policy sets. The Harness loop
/// enforces the Harness fields; the Claude and Codex CLIs enforce `cli_access`
/// (the guard hands them a config that carries the resolved policy, so a
/// continue, rotation or retry maps it exactly like a fresh launch); every other
/// route (Local, Antigravity, a Harness -> Codex CLI fallback of a restricted
/// session) is refused before any effect with
/// `tool_policy_unsupported_for_provider:<what>`.
struct ToolPolicyGuard<'a, L> {
    inner: &'a L,
    /// The session's provider, needed to decide whether the daemon-wide
    /// defaults (never stored) put it under a policy.
    provider: SessionProvider,
}

impl<L: ProviderLauncher> ToolPolicyGuard<'_, L> {
    fn policy(&self) -> ProviderToolPolicy<'_> {
        ProviderToolPolicy::new(
            self.provider,
            self.inner.runtime_config(),
            self.inner.session_tool_policy(),
        )
    }
}

struct PreflightProbe<'a, L>(&'a L);
impl<L: ProviderLauncher> crate::spawn_preflight::ProviderSpawnProbe for PreflightProbe<'_, L> {
    fn runtime_config(&self) -> &crate::config::RuntimeConfig {
        self.0.runtime_config()
    }
    fn session_tool_policy(&self) -> Option<&rsi_common::harness_tool_policy::HarnessToolPolicy> {
        self.0.session_tool_policy()
    }
    fn codex_custody_refusal(&self, config: &LaunchConfig) -> Option<String> {
        self.0.codex_custody_refusal(config)
    }
    fn bedrock_credential_available(&self) -> bool {
        self.0.bedrock_credential_available()
    }
    fn bedrock_region_available(&self) -> bool {
        self.0.bedrock_region_available()
    }
    fn openrouter_credential_available(&self) -> bool {
        self.0.openrouter_credential_available()
    }
}
fn provider_spawn_preflight<L: ProviderLauncher>(
    provider: SessionProvider,
    config: &LaunchConfig,
    inner: &L,
) -> Result<()> {
    crate::spawn_preflight::provider_spawn_preflight(provider, config, &PreflightProbe(inner))
}
pub fn successor_provider_preflight<L: ProviderLauncher>(
    provider: SessionProvider,
    config: &LaunchConfig,
    inner: &L,
) -> Result<()> {
    crate::spawn_preflight::successor_provider_preflight(provider, config, &PreflightProbe(inner))
}

impl<L: ProviderLauncher> ProviderLauncher for ToolPolicyGuard<'_, L> {
    fn runtime_config(&self) -> &crate::config::RuntimeConfig {
        self.inner.runtime_config()
    }
    fn codex_custody_refusal(&self, config: &LaunchConfig) -> Option<String> {
        self.inner.codex_custody_refusal(config)
    }
    fn session_tool_policy(&self) -> Option<&rsi_common::harness_tool_policy::HarnessToolPolicy> {
        self.inner.session_tool_policy()
    }
    fn bedrock_credential_available(&self) -> bool {
        self.inner.bedrock_credential_available()
    }
    fn bedrock_region_available(&self) -> bool {
        self.inner.bedrock_region_available()
    }
    fn openrouter_credential_available(&self) -> bool {
        self.inner.openrouter_credential_available()
    }
    fn launch_claude(
        &self,
        config: &LaunchConfig,
        execution: CliExecutionCapability,
    ) -> Result<(ClaudeProcess, mpsc::Receiver<StreamEvent>)> {
        ProviderToolPolicy::refuse_container(config)?;
        let config = self.policy().cli_config(config)?;
        self.inner.launch_claude(&config, execution)
    }
    fn launch_codex(
        &self,
        config: &LaunchConfig,
        execution: CliExecutionCapability,
    ) -> Result<(CodexProcess, mpsc::Receiver<StreamEvent>)> {
        ProviderToolPolicy::refuse_container(config)?;
        let config = self.policy().cli_config(config)?;
        if let Some(refusal) = self.inner.codex_custody_refusal(&config) {
            tracing::warn!("Codex launch refused: the custody hook is not trusted (#2755)");
            return Err(DaemonError::PolicyDenied(refusal));
        }
        self.inner.launch_codex(&config, execution)
    }
    fn launch_local(
        &self,
        config: &LaunchConfig,
        initial_admission_permit: AdmissionPermit,
    ) -> Result<(OpenAiProcess, mpsc::Receiver<StreamEvent>)> {
        ProviderToolPolicy::refuse_container(config)?;
        self.policy().refuse_if_policy()?;
        self.fence_gate(crate::worker_isolation::InProcessRoute::Local, config)?;
        self.inner.launch_local(config, initial_admission_permit)
    }
    fn launch_agy(
        &self,
        config: &LaunchConfig,
        execution: CliExecutionCapability,
    ) -> Result<(AgyProcess, mpsc::Receiver<StreamEvent>)> {
        ProviderToolPolicy::refuse_container(config)?;
        self.policy().refuse_if_policy()?;
        self.inner.launch_agy(config, execution)
    }
    fn launch_harness(
        &self,
        config: &LaunchConfig,
    ) -> Result<(HarnessProcess, mpsc::Receiver<StreamEvent>)> {
        // The Harness loop has no read-only CLI sandbox to apply; a policy that
        // asks for one must not start here and run unrestricted.
        if let Some(refusal) = rsi_common::harness_tool_policy::provider_policy_refusal(
            SessionProvider::Harness,
            self.inner.session_tool_policy(),
        ) {
            return Err(ProviderToolPolicy::refusal(&refusal));
        }
        use crate::worker_isolation::InProcessRoute;
        let route = match self.provider {
            SessionProvider::OpenRouter => InProcessRoute::OpenRouterHarness,
            SessionProvider::Bedrock => InProcessRoute::BedrockHarness,
            _ => InProcessRoute::Harness,
        };
        self.fence_gate(route, config)?;
        self.inner.launch_harness(config)
    }
}

impl<L: ProviderLauncher> ToolPolicyGuard<'_, L> {
    /// #6677: every in-process loop (Harness, Local, the OpenRouter and Bedrock
    /// Harness routes) passes the worker filesystem fence gate before it
    /// starts, so `enforce` refuses what it cannot fence instead of reporting
    /// `enforcing` for tools that run unfenced on the host. The mode comes
    /// from this launcher's runtime config, the same `Arc` the daemon installs
    /// for the CLI seam at start.
    fn fence_gate(
        &self,
        route: crate::worker_isolation::InProcessRoute,
        config: &LaunchConfig,
    ) -> Result<()> {
        crate::worker_isolation::in_process_gate(
            self.inner.runtime_config().worker_fs_isolation(),
            route,
            config,
        )
    }
}

/// The client arms of the fresh launcher (`rsid`'s `FreshLauncher`) that build
/// their provider client inline and need no session-manager state.
pub struct FreshCliLauncher {
    pub runtime_config: Arc<crate::config::RuntimeConfig>,
    pub history_state_dir: Option<std::path::PathBuf>,
    pub store: Arc<rsid_core::store_lock::Mutex<Store>>,
    pub event_bus: Arc<crate::bus::EventBus>,
    pub model_call_settlements: ModelCallSettlementHandle,
}

impl FreshCliLauncher {
    pub fn launch_claude(
        &self,
        config: &LaunchConfig,
        execution: CliExecutionCapability,
    ) -> Result<(ClaudeProcess, mpsc::Receiver<StreamEvent>)> {
        ClaudeClient::new(Arc::clone(&self.runtime_config))?.launch(config, execution)
    }

    pub fn launch_codex(
        &self,
        config: &LaunchConfig,
        execution: CliExecutionCapability,
    ) -> Result<(CodexProcess, mpsc::Receiver<StreamEvent>)> {
        CodexClient::new(Arc::clone(&self.runtime_config))?
            .with_history_state_dir(self.history_state_dir.clone())
            .launch(config, execution)
    }

    pub fn launch_local(
        &self,
        config: &LaunchConfig,
        initial_admission_permit: AdmissionPermit,
    ) -> Result<(OpenAiProcess, mpsc::Receiver<StreamEvent>)> {
        let client = match &config.openai_base_url {
            Some(url) => OpenAiClient::with_config(url.clone(), config.openai_api_key.clone())?,
            None => OpenAiClient::new_local()?,
        };
        let model = config
            .model
            .clone()
            .unwrap_or_else(|| "qwen3:14b".to_string());
        let launch_invocation_id = initial_admission_permit.invocation_id();
        let control: Arc<dyn ModelCallControl> = Arc::new(StoreBackedModelCallControl::new(
            Arc::clone(&self.store),
            Arc::clone(&self.event_bus),
            self.model_call_settlements.clone(),
            rsi_common::model_control::InvocationOwner {
                session_id: config.rsi_session_id,
                project_id: config.project_id,
                ..Default::default()
            },
            client.resolved_provider_label(),
            Some(model),
            "openai_compatible_api",
            config.effort.clone(),
            "session_openai_compatible",
            initial_admission_permit,
            rsi_common::model_control::ModelInvocationPurpose::SessionOpenAiCompatibleTurn,
            None,
            RuntimeExecutionRoute::LocalOpenAiCompatibleHttp,
        ));
        client.launch(config, control, launch_invocation_id)
    }

    pub fn launch_agy(
        &self,
        config: &LaunchConfig,
        execution: CliExecutionCapability,
    ) -> Result<(AgyProcess, mpsc::Receiver<StreamEvent>)> {
        AgyClient::new()?
            .with_runtime_config(self.runtime_config.clone())
            .launch(config, execution)
    }
}

/// #9520: the fresh CLI launcher is a complete launcher for a daemon that has
/// no session manager: the four client arms are the kept ones and the Harness
/// arm refuses by name, because [`start_harness_turn`] starts a prepared turn.
impl ProviderLauncher for FreshCliLauncher {
    fn runtime_config(&self) -> &crate::config::RuntimeConfig {
        &self.runtime_config
    }
    fn launch_claude(
        &self,
        config: &LaunchConfig,
        execution: CliExecutionCapability,
    ) -> Result<(ClaudeProcess, mpsc::Receiver<StreamEvent>)> {
        Self::launch_claude(self, config, execution)
    }
    fn launch_codex(
        &self,
        config: &LaunchConfig,
        execution: CliExecutionCapability,
    ) -> Result<(CodexProcess, mpsc::Receiver<StreamEvent>)> {
        Self::launch_codex(self, config, execution)
    }
    fn launch_local(
        &self,
        config: &LaunchConfig,
        initial_admission_permit: AdmissionPermit,
    ) -> Result<(OpenAiProcess, mpsc::Receiver<StreamEvent>)> {
        Self::launch_local(self, config, initial_admission_permit)
    }
    fn launch_agy(
        &self,
        config: &LaunchConfig,
        execution: CliExecutionCapability,
    ) -> Result<(AgyProcess, mpsc::Receiver<StreamEvent>)> {
        Self::launch_agy(self, config, execution)
    }
    fn launch_harness(
        &self,
        _config: &LaunchConfig,
    ) -> Result<(HarnessProcess, mpsc::Receiver<StreamEvent>)> {
        Err(DaemonError::InvalidParam(
            "harness_loop_unavailable: a Harness turn starts only once it is prepared".into(),
        ))
    }
}

impl SpawnedProcess {
    /// A provider whose agent loop runs inside the daemon process (Local,
    /// Harness): it has no child process and no exit status.
    #[must_use]
    pub const fn is_in_process(&self) -> bool {
        matches!(self, Self::Local(_) | Self::Harness(_))
    }

    /// The OS process that leads this turn's process group, if it has one.
    #[must_use]
    pub fn leader_pid(&self) -> Option<u32> {
        match self {
            Self::Claude(process) | Self::Codex(process) | Self::Antigravity(process) => {
                process.pid()
            }
            Self::Local(_) | Self::Harness(_) => None,
        }
    }

    /// Stop the provider now.
    ///
    /// # Errors
    /// The provider's own kill error.
    pub async fn kill(&mut self) -> Result<()> {
        match self {
            Self::Claude(process) | Self::Codex(process) | Self::Antigravity(process) => {
                process.kill().await
            }
            Self::Local(process) => process.kill().await,
            Self::Harness(process) => process.kill().await,
        }
    }

    /// Whether the provider is still running. A child whose state cannot be
    /// read counts as alive: the caller is deciding whether a stop is proven.
    pub fn is_alive(&mut self) -> bool {
        match self {
            Self::Claude(process) | Self::Codex(process) | Self::Antigravity(process) => {
                !matches!(process.try_wait(), Ok(Some(_)))
            }
            Self::Local(process) => !process.is_finished(),
            Self::Harness(process) => !process.is_finished(),
        }
    }

    /// Arm an RAII guard that stops this provider if dropped before being
    /// disarmed (#9522).
    #[must_use]
    pub fn terminate_on_drop(&self) -> crate::provider_process::ProcessTerminateGuard {
        use crate::provider_process::ProcessTerminateGuard;
        match self {
            Self::Claude(process) | Self::Codex(process) | Self::Antigravity(process) => {
                ProcessTerminateGuard::cli(process.terminate_on_drop())
            }
            Self::Local(process) => {
                let (abort, cancel) = process.abort_handle();
                ProcessTerminateGuard::in_process(abort, cancel)
            }
            Self::Harness(process) => ProcessTerminateGuard::in_process(
                process.task_handle.abort_handle(),
                process.cancel.clone(),
            ),
        }
    }
}

pub trait QuarantineCustody: Send + 'static {
    fn release_after_reap(self);
}

impl QuarantineCustody for () {
    fn release_after_reap(self) {}
}

/// After a synchronous provider spawn of a checked dispatch (`stamp` is
/// `None` only when the check refused, and `launched` is then that refusal).
/// A CLI provider's spawn was its first effect: its hold ends and the recheck
/// is linearized after every waiting tightening. An in-process provider keeps
/// its hold until its first model request and is rechecked under it. On a
/// refusal the provider is stopped ([`stop_revoked`]) and the refusal is
/// returned: the provider had started, so the caller settles it as a
/// revocation after start, never as an effect that did not happen.
///
/// #9520: moved from `rsid::session::dispatch_authority` (41-80 at rolling
/// f54825d337), where it was typed on `rsid`'s process enum. The one thing it
/// took from the session manager, the quarantine of the session's worktree
/// while an unconfirmed stop is reaped, is now the caller's `quarantine`: it
/// is called only when the stop could not be confirmed, and what it returns
// #9635: RAII helper ensuring `before_stop` (e.g., session token revocation) runs before
// #9635: any post-spawn kill signal or drop-kill guard fires on error or task cancellation.
struct BeforeStopGuard<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> BeforeStopGuard<F> {
    fn disarm(&mut self) {
        self.0.take();
    }

    fn run_now(&mut self) {
        if let Some(callback) = self.0.take() {
            callback();
        }
    }
}

impl<F: FnOnce()> Drop for BeforeStopGuard<F> {
    fn drop(&mut self) {
        self.run_now();
    }
}

/// is held until the reaper sees the provider gone.
///
/// # Errors
/// The launch error, or the dispatch refusal of the recheck
/// (`launch_dispatch_authority_revoked`, or
/// `launch_dispatch_authority_revoked_stop_unconfirmed` when the provider
/// could not be confirmed stopped).
pub async fn after_spawn<Q: QuarantineCustody>(
    store: &rsid_core::store_lock::Mutex<Store>,
    session_id: Uuid,
    permit: &AdmissionPermit,
    stamp: Option<&rsid_store::store::manager_resources::DispatchStamp>,
    launched: Result<(SpawnedProcess, mpsc::Receiver<StreamEvent>)>,
    quarantine: impl FnOnce() -> Q,
) -> Result<(SpawnedProcess, mpsc::Receiver<StreamEvent>)> {
    after_spawn_with_before_stop(
        store,
        session_id,
        permit,
        stamp,
        launched,
        || (),
        quarantine,
    )
    .await
}

// #9635: Variant of [`after_spawn`] that runs `before_stop` prior to stopping or drop-killing
// #9635: the spawned child (used by `seedd` to revoke minted session tokens before signalling).
pub async fn after_spawn_with_before_stop<Q: QuarantineCustody>(
    store: &rsid_core::store_lock::Mutex<Store>,
    session_id: Uuid,
    permit: &AdmissionPermit,
    stamp: Option<&rsid_store::store::manager_resources::DispatchStamp>,
    launched: Result<(SpawnedProcess, mpsc::Receiver<StreamEvent>)>,
    before_stop: impl FnOnce(),
    quarantine: impl FnOnce() -> Q,
) -> Result<(SpawnedProcess, mpsc::Receiver<StreamEvent>)> {
    use crate::launch_dispatch::{recheck, recheck_held};

    let mut before_stop = BeforeStopGuard(Some(before_stop));
    let (process, events) = match launched {
        Ok(pair) => pair,
        Err(error) => {
            before_stop.run_now();
            permit.release_dispatch_hold();
            return Err(error);
        }
    };
    let Some(stamp) = stamp else {
        before_stop.disarm();
        return Ok((process, events));
    };
    // #9522 (review warning 3): keep an RAII kill guard armed across `recheck`
    // so aborting this future (for example after shutdown `STOP_GRACE`) drops
    // the guard before `process` and stops the spawned cohort synchronously.
    let mut kill_guard = process.terminate_on_drop();
    // #9635: Bind `before_stop` AFTER `kill_guard` so drop-order on future abort runs
    // #9635: `before_stop` (token revocation) strictly before `kill_guard` signals the child.
    let mut before_stop = before_stop;
    let rechecked = if process.is_in_process() {
        recheck_held(store, session_id, stamp).await
    } else {
        permit.release_dispatch_hold();
        recheck(store, session_id, stamp).await
    };
    match rechecked {
        Ok(()) => {
            before_stop.disarm();
            kill_guard.disarm();
            Ok((process, events))
        }
        Err(error) => {
            before_stop.run_now();
            permit.release_dispatch_hold();
            drop(events);
            Err(stop_revoked(session_id, process, kill_guard, error, quarantine).await)
        }
    }
}

/// One stop attempt polls this often (50 times) for the provider's exit.
const STOP_POLL: std::time::Duration =
    std::time::Duration::from_millis(if cfg!(test) { 20 } else { 100 });

/// #4922, #4967: stop a provider whose dispatch was revoked after it
/// started, and confirm it stopped. Unconfirmed, the error names
/// `launch_dispatch_authority_revoked_stop_unconfirmed`, the caller's
/// quarantine is taken before it returns, and a reaper keeps the process and
/// stops it until it is gone, then lifts the quarantine. It never gives up
/// while the process lives.
async fn stop_revoked<Q: QuarantineCustody>(
    session_id: Uuid,
    mut process: SpawnedProcess,
    mut kill_guard: crate::provider_process::ProcessTerminateGuard,
    error: DaemonError,
    quarantine: impl FnOnce() -> Q,
) -> DaemonError {
    use rsi_common::harness_manager_v2::LAUNCH_DISPATCH_STOP_UNCONFIRMED;

    if stop_confirmed(&mut process).await {
        kill_guard.disarm();
        return error;
    }
    tracing::error!(%session_id, %error, "a provider whose dispatch was revoked could not be confirmed stopped; reaping it");
    let quarantine = quarantine();
    tokio::spawn(async move {
        // #9522 W1: bind `process` BEFORE `kill_guard` so locals drop in
        // reverse order (`kill_guard` fires before `process` releases its stop handle).
        let quarantine = quarantine;
        let mut process = process;
        let mut kill_guard = kill_guard;
        while !stop_confirmed(&mut process).await {
            tokio::time::sleep(STOP_POLL * 5).await;
        }
        kill_guard.disarm();
        tracing::info!(%session_id, "revoked provider stopped by its reaper");
        quarantine.release_after_reap();
    });
    crate::launch_dispatch::coded(LAUNCH_DISPATCH_STOP_UNCONFIRMED, &error.to_string())
}

/// Kill `process` and wait (bounded) until it is no longer alive.
async fn stop_confirmed(process: &mut SpawnedProcess) -> bool {
    let Ok(killed) = tokio::time::timeout(STOP_POLL * 20, process.kill()).await else {
        return !process.is_alive();
    };
    if let Err(error) = killed {
        tracing::warn!(%error, "could not stop a provider whose dispatch was revoked");
    }
    for _ in 0..20 {
        if !process.is_alive() {
            return true;
        }
        tokio::time::sleep(STOP_POLL).await;
    }
    false
}

#[cfg(test)]
mod after_spawn_tests {
    use super::*;

    /// Moved with `after_spawn` from `rsid::session::dispatch_authority`.
    #[test]
    fn an_unconfirmed_stop_reads_as_its_dispatch_refusal_8525() {
        use rsi_common::harness_manager_v2::LAUNCH_DISPATCH_STOP_UNCONFIRMED;
        let error =
            crate::launch_dispatch::coded(LAUNCH_DISPATCH_STOP_UNCONFIRMED, "provider still alive");
        assert_eq!(
            crate::launch_dispatch::refusal_class(&error),
            Some(LAUNCH_DISPATCH_STOP_UNCONFIRMED)
        );
    }

    /// #9522 (review warning 3): aborting an in-flight `after_spawn` task while
    /// it awaits `recheck` must terminate the spawned child process group
    /// synchronously on drop instead of stranding a live provider.
    #[tokio::test]
    async fn aborting_after_spawn_during_recheck_kills_spawned_child() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(rsid_core::store_lock::Mutex::new(
            Store::open_test_fixture(&dir.path().join("seed.db")).expect("open fixture"),
        ));
        let bus = Arc::new(crate::bus::EventBus::new(16));
        let session_id = Uuid::new_v4();
        let config = LaunchConfig::for_query("abort test");
        let facts = crate::launch_admission::LaunchAdmissionFacts {
            session_id,
            provider: SessionProvider::Claude,
            resolved_project_id: None,
            trigger: "test",
            parent_invocation_id: None,
            retry_of_invocation_id: None,
        };
        let request = crate::launch_admission::launch_admission_request(&config, &facts);
        let permit = match rsid_store::model_control::admit_launch_invocation_with_facts(
            &store, request, &bus, None, None,
        )
        .await
        .expect("admit")
        {
            rsid_store::model_control::AdmissionDecision::Admitted(permit) => permit,
            other => panic!("expected admitted permit, got {other:?}"),
        };
        let stamp = crate::launch_dispatch::check(
            &store,
            session_id,
            &permit,
            SessionProvider::Claude,
            &config,
            None,
        )
        .await
        .expect("dispatch check");

        // Spawn a real subprocess in its own process group.
        let mut cmd = tokio::process::Command::new("/bin/sleep");
        cmd.arg("60");
        rsid_core::process_control::configure_tokio_process_group(
            &mut cmd,
            rsid_core::process_control::ProcessContainment::Group,
        )
        .expect("configure process group");
        let child = cmd.spawn().expect("spawn sleep");
        let pid = child.id().expect("child pid") as i32;
        let stop = rsid_core::process_control::WorkerStopHandle::new(Some(pid as u32), None);
        let spawned = SpawnedProcess::Claude(ClaudeProcess::direct(child, stop));
        let (_tx, rx) = mpsc::channel(1);

        // Hold the store lock so `after_spawn` blocks inside `recheck`.
        let store_hold = store.lock().await;
        let store_for_task = Arc::clone(&store);
        let task = tokio::spawn(async move {
            let _ = after_spawn(
                &store_for_task,
                session_id,
                &permit,
                Some(&stamp),
                Ok((spawned, rx)),
                || (),
            )
            .await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok(),
            "child must be alive while after_spawn is blocked in recheck"
        );

        // Abort the task (as `serve()` does after `STOP_GRACE`) and wait briefly.
        task.abort();
        let _ = task.await;
        drop(store_hold);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            let dead = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                Err(_) => true,
                Ok(stat) => stat
                    .rfind(')')
                    .and_then(|idx| stat[idx + 1..].split_whitespace().next())
                    .is_some_and(|state| matches!(state, "Z" | "X")),
            };
            if dead {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("spawned child pid {pid} stayed alive after aborting after_spawn");
    }

    #[tokio::test]
    async fn quarantine_holds_custody_until_revoked_child_exits() {
        struct Token(Option<tokio::sync::oneshot::Sender<bool>>);
        impl QuarantineCustody for Token {
            fn release_after_reap(mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(true);
                }
            }
        }
        impl Drop for Token {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(false);
                }
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(rsid_core::store_lock::Mutex::new(
            Store::open_test_fixture(&dir.path().join("seed.db")).expect("open fixture"),
        ));
        let bus = Arc::new(crate::bus::EventBus::new(16));
        let session_id = Uuid::new_v4();
        let config = LaunchConfig::for_query("quarantine test");
        let facts = crate::launch_admission::LaunchAdmissionFacts {
            session_id,
            provider: SessionProvider::Claude,
            resolved_project_id: None,
            trigger: "test",
            parent_invocation_id: None,
            retry_of_invocation_id: None,
        };
        let request = crate::launch_admission::launch_admission_request(&config, &facts);
        let permit = match rsid_store::model_control::admit_launch_invocation_with_facts(
            &store, request, &bus, None, None,
        )
        .await
        .expect("admit")
        {
            rsid_store::model_control::AdmissionDecision::Admitted(permit) => permit,
            other => panic!("expected admitted permit, got {other:?}"),
        };
        let stamp = crate::launch_dispatch::check(
            &store,
            session_id,
            &permit,
            SessionProvider::Claude,
            &config,
            None,
        )
        .await
        .expect("dispatch check");
        crate::launch_dispatch::install_revocation_at_recheck_for_test(session_id);

        let mut cmd = tokio::process::Command::new("/bin/sleep");
        cmd.arg("60");
        rsid_core::process_control::configure_tokio_process_group(
            &mut cmd,
            rsid_core::process_control::ProcessContainment::Group,
        )
        .expect("configure process group");
        let child = cmd.spawn().expect("spawn sleep");
        let pid = child.id().expect("child pid") as i32;
        // Empty stop handle keeps the child alive through `stop_confirmed`.
        let stop = rsid_core::process_control::WorkerStopHandle::new(None, None);
        let spawned = SpawnedProcess::Claude(ClaudeProcess::direct(child, stop));
        let (_tx, rx) = mpsc::channel(1);
        let (q_tx, mut q_rx) = tokio::sync::oneshot::channel();
        let Err(err) = after_spawn(
            &store,
            session_id,
            &permit,
            Some(&stamp),
            Ok((spawned, rx)),
            || Token(Some(q_tx)),
        )
        .await
        else {
            panic!("revoked stop must enter quarantine");
        };
        assert_eq!(
            crate::launch_dispatch::refusal_class(&err),
            Some(rsi_common::harness_manager_v2::LAUNCH_DISPATCH_STOP_UNCONFIRMED)
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(q_rx.try_recv().is_err(), "custody released while alive");
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), nix::sys::signal::SIGKILL)
            .expect("kill child");
        let reaped = tokio::time::timeout(std::time::Duration::from_secs(5), q_rx)
            .await
            .expect("reaper notified")
            .expect("channel ok");
        assert!(reaped, "reaper must release via release_after_reap");
    }
}
