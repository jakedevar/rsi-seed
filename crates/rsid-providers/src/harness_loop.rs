// #9667: the daemon side of the native Harness loop for a daemon without `rsid`'s session manager: fenced file tools, per-call admission, no CLI, shell, network or control tool.

use std::any::Any;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use rsi_common::model_control::{InvocationOwner, ModelInvocationPurpose};
use rsi_common::rpc::{AgentTransportBearer, INVALID_PARAMS};
use rsi_common::types::{ConversationEvent, SessionProvider};
use rsi_common::worker_fs_isolation::WorkerFsIsolationMode;
use rsid_harness::agent_loop::{LoopParams, run_loop};
use rsid_harness::arguments::{invalid_arguments_message, validate_with_schema};
use rsid_harness::compaction::{
    CompactionError, SummaryOutcome, SummaryTransport, summary_outcome,
};
use rsid_harness::ports::{
    Admission, FaultKind, GateDigest, GateOutcome, HostedCapabilities, LoopFault, LoopTools,
    ModelPort,
};
use rsid_harness::tools::policy::ToolPolicyRuntime;
use rsid_harness::tools::truncation::truncate_text;
use rsid_harness::tools::{
    HarnessTool, ToolContext, ToolExecutionMode, ToolPolicy, apply_patch, file, glob, grep,
    list_files, suggest_tool_names,
};
use rsid_harness::types::{
    ChatMessage, ChatRequest, ChatResponse, HarnessToolSpec, StreamChunk, TokenUsage, ToolResult,
};
use rsid_store::model_control::call_control::{
    AdmittedModelCall, ModelCallControl, ModelCallKind, ModelCallSettlement, ModelCallUsage,
    StoreBackedModelCallControl,
};
use rsid_store::model_control::{AdmissionPermit, ModelPrice, PriceBasis};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::claude::{LaunchConfig, StreamEvent};
use crate::config::{OpenRouterRoute, RuntimeConfig};
use crate::error::{DaemonError, Result};
use crate::harness_api::errors::{ProviderError, ProviderErrorExt as _};
use crate::harness_api::provider::ApiProvider;
use crate::provider_spawn::{FreshCliLauncher, HarnessProcess};
use crate::worker_isolation::{
    HostToolFence, InProcessRoute, host_tool_fence, run_confined_tool, unconfinable,
};

mod catalog;
mod endpoint;
pub mod keys;
use catalog::{Profile, Selection, Tool};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteRefusal {
    pub code: &'static str,
    pub detail: String,
}

impl RouteRefusal {
    fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }

    #[must_use]
    pub fn into_daemon_error(self) -> DaemonError {
        DaemonError::StructuredRpc {
            rpc_code: INVALID_PARAMS,
            message: self.to_string(),
            data: serde_json::json!({ "code": self.code, "detail": self.detail }),
        }
    }
}

impl std::fmt::Display for RouteRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

// #9667: the ABI at which `seedd` starts a fenced launch (`sandbox::fence_floor`).
const MIN_LANDLOCK_ABI: i64 = 9;

fn fence_refusal(mode: WorkerFsIsolationMode, abi: Option<i64>) -> Option<RouteRefusal> {
    if mode != WorkerFsIsolationMode::Enforce {
        return Some(RouteRefusal::new(
            "harness_fence_required",
            "the Harness runs its tools inside the daemon, so it starts only with worker_fs_isolation `enforce`",
        ));
    }
    (!cfg!(target_os = "linux") || abi.is_none_or(|abi| abi < MIN_LANDLOCK_ABI)).then(|| {
        RouteRefusal::new(
            "harness_fence_unsupported",
            format!(
                "the Harness needs Linux with Landlock ABI {MIN_LANDLOCK_ABI} to fence its tools"
            ),
        )
    })
}

/// `named` is the home as the operator gave it, `memory_excluded` whether a
/// core dump of this process leaves its memory out.
pub fn initialize(home: &Path, named: &Path, memory_excluded: bool) -> std::io::Result<()> {
    keys::initialize(home, named, memory_excluded)?;
    #[cfg(feature = "harness-fixture")]
    {
        let vault = crate::vault::VaultHandleBuilder::new(Arc::default())
            .env(|_| {
                eprintln!("fixture credential variable read");
                None
            })
            .open()
            .expect("file-less fixture vault");
        assert!(crate::vault::install_global(vault).is_ok());
        eprintln!("fixture credential observer installed");
    }
    if let Err(error) = catalog::get() {
        tracing::error!(%error, "Harness unavailable");
    }
    Ok(())
}

fn resolve(
    runtime: &RuntimeConfig,
    model: Option<&str>,
) -> std::result::Result<Selection<'static>, RouteRefusal> {
    let selected = catalog::get()?.select(model, Profile::price)?;
    let id = &selected.profile.model;
    keys::RouteKey(selected.route).resolve(&selected.route.endpoint)?;
    selected
        .route
        .preflight(id, runtime.openrouter_route_resolution(id).0, true)?;
    if let Some(reason) = selected
        .route
        .operator_refusal(runtime)
        .or_else(|| {
            runtime
                .launch_model_refusal(SessionProvider::Harness, model)
                .map(|detail| RouteRefusal::new("harness_operator_refused", detail))
        })
        .or_else(|| {
            fence_refusal(
                runtime.worker_fs_isolation(),
                rsid_leaf::worker_fs_isolation::landlock::kernel_abi(),
            )
        })
    {
        return Err(reason);
    }
    Ok(selected)
}

#[must_use]
pub fn launch_refusal(runtime: &RuntimeConfig, model: Option<&str>) -> Option<RouteRefusal> {
    resolve(runtime, model).err()
}

// #9667: what discovery and health show: a fence probe that last failed counts, while a launch probes again.
#[must_use]
pub fn offer_refusal(runtime: &RuntimeConfig, model: &str) -> Option<RouteRefusal> {
    launch_refusal(runtime, Some(model)).or_else(|| {
        rsid_leaf::worker_fs_isolation::state::last_probe()
            .filter(|probe| !probe.ok)
            .map(|_| {
                RouteRefusal::new(
                    "harness_fence_unsupported",
                    "the last worker fence probe on this host failed",
                )
            })
    })
}

#[must_use]
pub fn approved_models() -> Vec<(String, String)> {
    catalog::get()
        .map(catalog::Catalog::menu)
        .unwrap_or_default()
}

#[must_use]
pub fn available(runtime: &RuntimeConfig) -> bool {
    approved_models()
        .iter()
        .any(|(id, _)| offer_refusal(runtime, id).is_none())
}

// #9667: built before a message is committed, with every refusal behind it; `start_harness_turn` consumes it and cannot fail.
pub struct HarnessTurn {
    permit: AdmissionPermit,
    history: Option<Vec<ChatMessage>>,
    model: String,
    working_dir: std::path::PathBuf,
    fence: HostToolFence,
    provider: Arc<dyn ApiProvider>,
    system_prompt: String,
    token_limit: u64,
    selected: Selection<'static>,
}

impl HarnessTurn {
    // #9667: `events` are the stored turns of a continued session; the caller holds the configuration still until the start.
    pub fn prepare(
        runtime: &RuntimeConfig,
        config: &LaunchConfig,
        permit: AdmissionPermit,
        events: Option<&[ConversationEvent]>,
    ) -> Result<Self> {
        let refuse = |code, detail: &str| Err(RouteRefusal::new(code, detail).into_daemon_error());
        let selected =
            resolve(runtime, config.model.as_deref()).map_err(RouteRefusal::into_daemon_error)?;
        let profile = selected.profile;
        if let Some(option) = undurable_option(
            config.system_prompt.as_deref(),
            config.configured_context_window,
        ) {
            return Err(option.into_daemon_error());
        }
        let (Some(model), Some(working_dir), Some(_)) = (
            config.model.clone(),
            config.working_dir.clone(),
            config.execution_scratch.as_ref(),
        ) else {
            return refuse(
                "harness_sandbox_required",
                "a Harness turn runs only in its own authenticated Seed sandbox",
            );
        };
        let Some(fence) = host_tool_fence(
            runtime.worker_fs_isolation(),
            InProcessRoute::Harness,
            config,
        )?
        else {
            return refuse("harness_fence_required", "the tool fence is not in force");
        };
        let grown = rsid_ops::seed_instructions::for_tokenless_seed_launch(config)?;
        let system_prompt = rsid_ops::seed_instructions::merge_system_prompt(grown.as_ref(), None)
            .map_or_else(
                || profile.prompt.clone(),
                |text| format!("{}\n\n{text}", profile.prompt),
            );
        Ok(Self {
            permit,
            history: events.map(rsid_harness::history::rebuild_history),
            token_limit: crate::openrouter::catalog_context_length(&model)
                .map_or(profile.context_tokens, |n| n.min(profile.context_tokens)),
            provider: selected.route.provider(profile)?,
            selected,
            model,
            working_dir,
            fence,
            system_prompt,
        })
    }
}

// #9667: options no later turn could honour, because a session keeps no durable copy of them.
#[must_use]
pub fn undurable_option(
    system_prompt: Option<&str>,
    configured_context_window: Option<u64>,
) -> Option<RouteRefusal> {
    let option = if system_prompt.is_some_and(|text| !text.trim().is_empty()) {
        "system_prompt"
    } else if configured_context_window.is_some() {
        "configured_context_window"
    } else {
        return None;
    };
    Some(RouteRefusal::new(
        "launch_option_not_supported",
        format!("`{option}` is not kept across turns of a Harness session, so it is refused"),
    ))
}

fn fault_from(error: DaemonError) -> LoopFault {
    let kind = match &error {
        DaemonError::PolicyDenied(reason) => FaultKind::PolicyDenied(reason.clone()),
        DaemonError::StreamFallbackRequired(reason) => {
            FaultKind::StreamFallbackRequired(reason.clone())
        }
        DaemonError::ChannelClosed => FaultKind::ChannelClosed,
        DaemonError::Process(message) => FaultKind::Process(message.clone()),
        _ => FaultKind::Other,
    };
    let provider = ProviderError::from_daemon_error(&error);
    let provider_message = match &error {
        DaemonError::StructuredRpc { data, .. } if provider.is_some() => data
            .get("provider_message")
            .and_then(serde_json::Value::as_str),
        _ => None,
    };
    LoopFault::new(kind, error.to_string())
        .with_provider(provider)
        .with_provider_message(provider_message)
        .with_origin(Box::new(error))
}

fn terminal_event(mut fault: LoopFault) -> StreamEvent {
    let dispatch = fault
        .take_origin()
        .and_then(|origin| origin.downcast::<DaemonError>().ok())
        .and_then(|error| crate::launch_dispatch::refusal_class(&error));
    let data = if let Some(class) = dispatch {
        serde_json::json!({
            "error": fault.to_string(),
            "source": "daemon_dispatch",
            "terminal": true,
            "error_class": class,
        })
    } else if let Some(error) = fault.provider_error() {
        serde_json::json!({
            "error": format!("provider_error:{}", error.safe_detail_code()),
            "source": "harness",
            "terminal": true,
            "error_class": error.class,
            "http_status": error.http_status,
            "retry_after_ms": error.retry_after_ms,
            "detail_code": error.safe_detail_code(),
        })
    } else {
        serde_json::json!({
            "error": fault.to_string(),
            "source": "harness",
            "terminal": true,
        })
    };
    StreamEvent {
        event_type: "process_error".into(),
        data,
    }
}

fn call_usage(usage: &TokenUsage, price: (ModelPrice, PriceBasis)) -> ModelCallUsage {
    ModelCallUsage {
        harness_price: Some(price),
        input_tokens: (usage.reported.prompt || usage.prompt_tokens > 0)
            .then_some(usage.prompt_tokens),
        output_tokens: (usage.reported.output || usage.completion_tokens > 0)
            .then_some(usage.completion_tokens),
        cache_creation_tokens: (usage.reported.cache_creation || usage.cache_creation_tokens > 0)
            .then_some(usage.cache_creation_tokens),
        cache_read_tokens: (usage.reported.cache_read || usage.cache_read_tokens > 0)
            .then_some(usage.cache_read_tokens),
        reasoning_tokens: (usage.reported.reasoning || usage.reasoning_tokens > 0)
            .then_some(usage.reasoning_tokens),
        estimated_cost_usd: usage.cost_usd,
        ..ModelCallUsage::default()
    }
}

struct Model {
    selected: Selection<'static>,
    provider: Arc<dyn ApiProvider>,
    control: Arc<dyn ModelCallControl>,
}

#[async_trait]
impl SummaryTransport for Model {
    async fn summarize(
        &self,
        request: &ChatRequest,
        admission_key: &str,
        transcript: &str,
        cancel: &CancellationToken,
    ) -> std::result::Result<SummaryOutcome, CompactionError> {
        let failed = |error: DaemonError| CompactionError(error.to_string());
        let admitted = match self
            .control
            .admit(ModelCallKind::Compaction, admission_key, transcript, None)
            .await
        {
            Ok(call) => call,
            Err(DaemonError::PolicyDenied(reason)) => {
                tracing::warn!(%reason, "Harness compaction summary denied by model-call policy");
                return Ok(SummaryOutcome::PolicyDenied);
            }
            Err(error) => return Err(failed(error)),
        };
        let (settlement, execution) = admitted.into_parts();
        let answer = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                self.control.fail(settlement, "interrupted").await.map_err(failed)?;
                return Ok(SummaryOutcome::Interrupted);
            }
            answer = self.provider.chat(request, execution) => answer,
        };
        match answer {
            Ok(response) => {
                self.control
                    .complete(settlement, call_usage(&response.usage, self.selected.price))
                    .await
                    .map_err(failed)?;
                Ok(summary_outcome(&response))
            }
            Err(error) => {
                self.control
                    .fail(settlement, "compaction_failed")
                    .await
                    .map_err(failed)?;
                Ok(SummaryOutcome::Failed(error.to_string()))
            }
        }
    }
}

#[async_trait]
impl ModelPort for Model {
    fn model_is_priced(&self, model: &str) -> Option<bool> {
        Some(self.selected.profile.model == model)
    }

    fn provider_name(&self) -> String {
        self.provider.name().to_owned()
    }

    fn supports_native_tools(&self) -> bool {
        self.provider.supports_native_tools()
    }

    fn supports_streaming(&self) -> bool {
        self.provider.supports_streaming()
    }

    fn accepts_tool_choice_none(&self) -> bool {
        self.provider.accepts_tool_choice_none()
    }

    fn default_max_output_tokens(&self) -> Option<u32> {
        self.provider.default_max_output_tokens()
    }

    fn output_token_caps(&self) -> Option<(u32, u32)> {
        Some((
            self.selected.profile.output_tokens,
            self.selected.profile.recovery_output_tokens,
        ))
    }

    // #9667: provider-hosted web tools run outside the fence, so none is offered.
    fn hosted_capabilities(&self, _model: &str) -> HostedCapabilities {
        HostedCapabilities::default()
    }

    fn single_request(&self) -> bool {
        self.control.single_request()
    }

    async fn admit_primary(
        &self,
        dedup_hint: &str,
        fingerprint_hint: &str,
        retry_of: Option<Uuid>,
    ) -> std::result::Result<Box<dyn Admission>, LoopFault> {
        let admitted = self
            .control
            .admit(
                ModelCallKind::Primary,
                dedup_hint,
                fingerprint_hint,
                retry_of,
            )
            .await
            .map_err(fault_from)?;
        Ok(Box::new(Call {
            price: self.selected.price,
            provider: Arc::clone(&self.provider),
            control: Arc::clone(&self.control),
            state: CallState::Admitted(admitted),
        }))
    }

    async fn fail_pending(&self, error_class: &str) -> std::result::Result<(), LoopFault> {
        self.control
            .fail_pending(error_class)
            .await
            .map_err(fault_from)
    }
}

enum CallState {
    Admitted(AdmittedModelCall),
    Sent(ModelCallSettlement),
    Settled,
}

struct Call {
    price: (ModelPrice, PriceBasis),
    provider: Arc<dyn ApiProvider>,
    control: Arc<dyn ModelCallControl>,
    state: CallState,
}

impl Call {
    fn take_admission(&mut self) -> std::result::Result<AdmittedModelCall, LoopFault> {
        match std::mem::replace(&mut self.state, CallState::Settled) {
            CallState::Admitted(call) => Ok(call),
            other => {
                self.state = other;
                Err(LoopFault::process(
                    "model call execution authority already spent",
                ))
            }
        }
    }

    fn settlement(&mut self) -> std::result::Result<ModelCallSettlement, LoopFault> {
        match std::mem::replace(&mut self.state, CallState::Settled) {
            CallState::Admitted(call) => Ok(call.into_parts().0),
            CallState::Sent(settlement) => Ok(settlement),
            CallState::Settled => Err(LoopFault::process("model call already settled")),
        }
    }
}

#[async_trait]
impl Admission for Call {
    fn invocation_id(&self) -> Option<Uuid> {
        match &self.state {
            CallState::Admitted(call) => call.invocation_id(),
            CallState::Sent(settlement) => settlement.invocation_id(),
            CallState::Settled => None,
        }
    }

    async fn chat(
        &mut self,
        request: &ChatRequest,
    ) -> std::result::Result<ChatResponse, LoopFault> {
        let (settlement, execution) = self.take_admission()?.into_parts();
        self.state = CallState::Sent(settlement);
        self.provider
            .chat(request, execution)
            .await
            .map_err(fault_from)
    }

    async fn stream_chat(
        &mut self,
        request: &ChatRequest,
        chunks: mpsc::Sender<StreamChunk>,
        cancel: &CancellationToken,
    ) -> std::result::Result<ChatResponse, LoopFault> {
        let (settlement, execution) = self.take_admission()?.into_parts();
        self.state = CallState::Sent(settlement);
        self.provider
            .stream_chat(request, chunks, cancel, execution)
            .await
            .map_err(fault_from)
    }

    async fn record_telemetry(
        &mut self,
        telemetry: &rsi_common::model_request_front::CallTelemetry,
    ) {
        if let Some(id) = self.invocation_id()
            && let Err(error) = self.control.record_call_telemetry(id, telemetry).await
        {
            tracing::warn!(%error, "Harness call telemetry not recorded");
        }
    }

    async fn fail(mut self: Box<Self>, error_class: &str) -> std::result::Result<(), LoopFault> {
        let settlement = self.settlement()?;
        self.control
            .fail(settlement, error_class)
            .await
            .map_err(fault_from)
    }

    async fn complete(
        mut self: Box<Self>,
        usage: &TokenUsage,
    ) -> std::result::Result<(), LoopFault> {
        let settlement = self.settlement()?;
        self.control
            .complete(settlement, call_usage(usage, self.price))
            .await
            .map_err(fault_from)
    }
}

struct FencedTools {
    output_bytes: usize,
    tools: Vec<Arc<dyn HarnessTool>>,
    fence: HostToolFence,
    policy: ToolPolicyRuntime,
    session_id: Option<Uuid>,
    bearer: Option<AgentTransportBearer>,
    in_flight: Arc<()>,
}

fn file_tools(profile: &Profile) -> Vec<Arc<dyn HarnessTool>> {
    profile
        .tools
        .iter()
        .map(|id| -> Arc<dyn HarnessTool> {
            match id {
                Tool::ReadFile => Arc::new(file::ReadFileTool),
                Tool::WriteFile => Arc::new(file::WriteFileTool),
                Tool::FileEdit => Arc::new(file::EditFileTool),
                Tool::ApplyPatch => Arc::new(apply_patch::ApplyPatchTool),
                Tool::ListFiles => Arc::new(list_files::ListFilesTool),
                Tool::Grep => Arc::new(grep::GrepTool),
                Tool::Glob => Arc::new(glob::GlobTool),
            }
        })
        .collect()
}

fn refused_result(message: String) -> ToolResult {
    ToolResult {
        success: false,
        output: String::new(),
        error_msg: Some(message),
    }
}

// #9667: a started write sees no cancellation, and the turn owns it until its I/O ends; a failed patch has rolled back by then.
async fn write_to_the_end(
    fence: &HostToolFence,
    tool: Arc<dyn HarnessTool>,
    args: serde_json::Value,
    mut context: ToolContext,
    in_flight: Arc<()>,
) -> ToolResult {
    context.cancel = CancellationToken::new();
    fence
        .run_in_process(move || {
            let _in_flight = in_flight;
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => return refused_result(format!("the write did not start: {error}")),
            };
            // #9667: dropping the runtime, unlike a background shutdown, waits for started blocking I/O.
            runtime.block_on(tool.execute_with_context(args, &context))
        })
        .await
        .unwrap_or_else(|error| refused_result(unconfinable(error)))
}

impl FencedTools {
    fn tool(&self, name: &str) -> Option<&Arc<dyn HarnessTool>> {
        self.tools.iter().find(|tool| tool.name() == name)
    }

    async fn run(&self, name: &str, args: serde_json::Value, context: ToolContext) -> ToolResult {
        if let Err(denied) = self.policy.admit_call(name, false) {
            return denied.into_tool_result();
        }
        let Some(tool) = self.tool(name).cloned() else {
            return refused_result(self.unknown_tool_message(name));
        };
        if let Ok(schema) = serde_json::from_str(tool.parameters_json()) {
            let problems = validate_with_schema(&args, &schema);
            if !problems.is_empty() {
                return refused_result(invalid_arguments_message(name, &args, &schema, &problems));
            }
        }
        let in_flight = Arc::clone(&self.in_flight);
        let mut result = if tool.execution_mode() == ToolExecutionMode::Sequential {
            if context.cancel.is_cancelled() {
                return refused_result("cancelled before the write started".into());
            }
            write_to_the_end(&self.fence, tool, args, context, in_flight).await
        } else {
            run_confined_tool(&self.fence, move || async move {
                let _in_flight = in_flight;
                tool.execute_with_context(args, &context).await
            })
            .await
            .unwrap_or_else(refused_result)
        };
        if let Some(bearer) = &self.bearer {
            result.redact_exact_secret(bearer.expose_for_transport());
        }
        result.redact_registry_credentials();
        result.output = truncate_text(&result.output, self.output_bytes, false).content;
        self.policy.record_result_bytes(result.output.len());
        result
    }
}

#[async_trait]
impl LoopTools for FencedTools {
    async fn process_turn_guard(&self) -> Box<dyn Any + Send + Sync> {
        Box::new(())
    }

    async fn take_process_notices(&self) -> Vec<String> {
        Vec::new()
    }

    fn set_context_usage(&self, _used_tokens: u64, _token_limit: u64) {}

    async fn take_compaction_focus(&self) -> Option<String> {
        None
    }

    fn specs(&self) -> Vec<HarnessToolSpec> {
        self.tools
            .iter()
            .filter(|tool| self.policy.tool_permitted(tool.name(), false).is_ok())
            .map(|tool| tool.to_spec())
            .collect()
    }

    fn filter_hosted_specs(&self, _specs: Vec<HarnessToolSpec>) -> Vec<HarnessToolSpec> {
        Vec::new()
    }

    fn context_editing_enabled(&self) -> bool {
        self.policy.policy().context_editing_enabled()
    }

    fn execution_mode(&self, name: &str) -> Option<ToolExecutionMode> {
        self.tool(name).map(|tool| tool.execution_mode())
    }

    fn admit_hosted_call(&self, name: &str) -> std::result::Result<(), String> {
        Err(format!("hosted tool `{name}` is not offered"))
    }

    fn record_hosted_result_bytes(&self, bytes: usize) {
        self.policy.record_result_bytes(bytes);
    }

    fn unknown_tool_message(&self, name: &str) -> String {
        let callable: Vec<String> = self.specs().into_iter().map(|spec| spec.name).collect();
        let near = suggest_tool_names(name, &callable);
        let hint = if near.is_empty() { &callable } else { &near };
        format!("Unknown tool: {name}. Available: {}.", hint.join(", "))
    }

    fn parameters_json(&self, name: &str) -> Option<String> {
        self.tool(name)
            .map(|tool| tool.parameters_json().to_owned())
    }

    async fn execute(
        &self,
        name: &str,
        args: serde_json::Value,
        working_dir: &Path,
        cancel: &CancellationToken,
        events: mpsc::Sender<StreamEvent>,
    ) -> ToolResult {
        let context = ToolContext {
            session_id: self.session_id,
            working_dir: working_dir.to_path_buf(),
            cancel: cancel.clone(),
            event_sink: Some(events),
            policy: ToolPolicy::default(),
        };
        self.run(name, args, context).await
    }

    async fn execute_completion_gate(
        &self,
        _gate: &rsi_common::completion_gates::CompletionGate,
        _working_dir: &Path,
        _cancel: &CancellationToken,
    ) -> GateOutcome {
        GateOutcome {
            success: false,
            output: "completion gates run a shell, which this Harness does not have".into(),
            exit_code: None,
            timed_out: false,
            cancelled: false,
        }
    }

    fn worktree_digest(&self, _working_dir: &Path) -> std::result::Result<GateDigest, String> {
        Err("no completion gate runs here".into())
    }
}

pub(crate) fn launch(
    launcher: &FreshCliLauncher,
    turn: HarnessTurn,
    config: &LaunchConfig,
) -> (HarnessProcess, mpsc::Receiver<StreamEvent>) {
    let runtime = &launcher.runtime_config;
    let provider = turn.provider;
    let selected = turn.selected;
    let profile = selected.profile;
    let launch_invocation_id = turn.permit.invocation_id();
    let control: Arc<dyn ModelCallControl> = Arc::new(StoreBackedModelCallControl::new(
        Arc::clone(&launcher.store),
        Arc::clone(&launcher.event_bus),
        launcher.model_call_settlements.clone(),
        InvocationOwner {
            session_id: config.rsi_session_id,
            project_id: config.project_id,
            ..Default::default()
        },
        "Harness",
        Some(turn.model.clone()),
        provider.name(),
        config.effort.clone(),
        "session_harness",
        turn.permit,
        ModelInvocationPurpose::SessionHarnessTurn,
        Some(ModelInvocationPurpose::SessionHarnessCompaction),
        selected.route.execution(),
    ));
    let control = selected.route.guard(launcher, control);
    let in_flight = Arc::new(());
    let tools: Arc<dyn LoopTools> = Arc::new(FencedTools {
        tools: file_tools(profile),
        output_bytes: profile.tool_output_bytes,
        fence: turn.fence,
        policy: ToolPolicyRuntime::new(runtime.harness_tool_policy_defaults()),
        session_id: config.rsi_session_id,
        bearer: config.rsi_session_token.clone(),
        in_flight: Arc::clone(&in_flight),
    });
    let conversation_history = turn.history.map(|mut history| {
        history.insert(0, ChatMessage::system(&turn.system_prompt));
        history
    });
    let params = LoopParams {
        system_prompt: turn.system_prompt,
        user_query: config.query.clone(),
        working_dir: turn.working_dir,
        model: turn.model,
        reasoning_effort: config.effort.clone(),
        max_iterations: runtime.harness_max_iterations().min(profile.iterations),
        step_budget_kind: None,
        token_limit: turn.token_limit,
        conversation_history,
        compact_budget: Some(
            runtime
                .openrouter_context_budget()
                .map_or(profile.compact_tokens, |n| n.min(profile.compact_tokens)),
        ),
        compaction: Default::default(),
        completion_gates: None,
        completion_gates_enabled: false,
        cache: Default::default(),
        session_tag: config
            .resume_session_id
            .clone()
            .or_else(|| config.rsi_session_id.map(|id| id.to_string())),
    };
    let (event_tx, event_rx) = mpsc::channel(256);
    let cancel = CancellationToken::new();
    let loop_cancel = cancel.clone();
    let task_handle = tokio::spawn(async move {
        let _ = event_tx.send(selected.event()).await;
        let port = Model {
            provider,
            control,
            selected,
        };
        let ended = run_loop(&port, tools, params, event_tx.clone(), loop_cancel, None).await;
        if let Err(fault) = ended {
            let _ = event_tx.send(terminal_event(fault)).await;
        }
    });
    (
        HarnessProcess {
            task_handle,
            cancel,
            launch_invocation_id,
            in_flight,
        },
        event_rx,
    )
}

#[cfg(test)]
#[path = "harness_loop_tests.rs"]
mod tests;
