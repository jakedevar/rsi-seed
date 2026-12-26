use crate::error::{DaemonError, Result};
use rsi_common::model_control::ModelControlMode;
use rsi_common::model_control::{
    InvocationForeground, ModelInvocationKind, ModelInvocationPurpose, PaidRisk,
};

#[derive(Debug, Clone, Copy)]
pub struct RegistryEntry {
    pub purpose: ModelInvocationPurpose,
    pub kind: ModelInvocationKind,
    pub foreground: InvocationForeground,
    pub paid_risk: PaidRisk,
    pub trigger: &'static str,
    pub owner: &'static str,
    pub provider_model_resolution: &'static str,
    pub effort: &'static str,
    pub auth_billing_path: &'static str,
    pub current_entry_point: &'static str,
    pub backends: &'static str,
    pub current_guard: &'static str,
    pub budget_attribution_target: &'static str,
    pub concurrency: &'static str,
    pub cancellation: &'static str,
    pub persistence_restart: &'static str,
    pub observability: &'static str,
    pub current_budget_enforcement: &'static str,
    pub dedup_retry: &'static str,
    pub required_admission_hook: &'static str,
    pub accounting_hook: &'static str,
    pub emergency_control: &'static str,
    pub background_paid_enabled_by_default: bool,
}

impl RegistryEntry {
    pub const fn doc_purpose(self) -> &'static str {
        self.purpose.as_str()
    }
}

const RETIRED_RECURSIVE_LIVE_TASK: RegistryEntry = row(
    ModelInvocationPurpose::RetiredRecursiveLiveTask,
    ModelInvocationKind::Orchestration,
    InvocationForeground::Background,
    PaidRisk::PaidCapable,
    "retired",
    "recursive graph, task and attempt",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    false,
);

pub const REGISTRY: [RegistryEntry; 30] = [
    row(
        ModelInvocationPurpose::SessionLaunchFresh,
        ModelInvocationKind::SessionLifecycle,
        InvocationForeground::Foreground,
        PaidRisk::PaidCapable,
        "LaunchSession RPC, TUI launch, scheduled Fresh fallback",
        "spawned session, project, parent container",
        "LaunchConfig provider/model or project workflow defaults",
        "LaunchConfig.effort or provider default",
        "provider CLI uses the operator's local login/session; OpenAI-compatible/Harness paths use configured API key/base URL; local Ollama stays on localhost without paid billing",
        "crates/rsid/src/session/launch.rs:162",
        "provider launcher, Harness, CodexAppServer",
        "leaf-kind validation, sandbox allocation, spawn single-flight",
        "session, project, parent container",
        "one active launch per session id; provider/global policies may add more caps",
        "interrupt session / cancel launch",
        "session row persists; retries, continue, and rotation remint tokens after restart",
        "session row, events, turn metrics",
        "local guards only before this change",
        "session UUID plus explicit retry lineage",
        "before ProviderLauncher::launch or CodexAppServer start-turn",
        "create admitted ledger row before provider start; attach sessions.model_invocation_id",
        "deny-paid, stop-all",
        true,
    ),
    row(
        ModelInvocationPurpose::SessionContinueResume,
        ModelInvocationKind::SessionLifecycle,
        InvocationForeground::Foreground,
        PaidRisk::PaidCapable,
        "ContinueSession, AnswerQuestion, scheduled Resume, OnTerminal watch delivery",
        "existing session and continuation lineage",
        "stored session provider/model or reconstructed resume context",
        "stored effort or provider default",
        "same auth/billing path as the original session backend",
        "crates/rsid/src/session/lifecycle.rs:561",
        "provider launcher, Harness, CodexAppServer turn",
        "single-flight continue, terminal-state checks, retry cancellation",
        "session lineage",
        "single active resume per session id",
        "interrupt session / cancel continue",
        "completed-session row persists; scheduled resume/watch may replay after restart",
        "session row, events, turn metrics",
        "local guards only before this change",
        "session id and continuation turn context",
        "before resume provider launch/start_turn",
        "write a child ledger row tied to the resumed session lineage",
        "deny-paid, stop-all",
        true,
    ),
    row(
        ModelInvocationPurpose::SessionRetryAuto,
        ModelInvocationKind::SessionLifecycle,
        InvocationForeground::Background,
        PaidRisk::PaidCapable,
        "retry timer fire, restart retry requeue",
        "root session plus retry lineage",
        "inherits failed session provider/model",
        "inherits stored effort",
        "same auth/billing path as the failed session backend",
        "crates/rsid/src/session/lifecycle.rs:1703",
        "provider launcher, Harness, CodexAppServer retry path",
        "retry_enabled kill-switch, durable retry exhaustion, bounded retry dispatcher",
        "retry lineage and root session",
        "bounded retry dispatcher plus retry-scope budget",
        "CancelRetry, interrupt, continue, AgentHalt",
        "retry exhaustion survives restart; timer fires are replay-safe by lineage",
        "SessionRetrying events, session row, retry counters",
        "kind defaults and retry exhaustion only before this change",
        "session id plus retry attempt number",
        "at timer fire and again immediately before retry launch",
        "ledger row per retry child with retry_of_invocation_id",
        "deny-paid, pause-background, stop-all",
        false,
    ),
    row(
        ModelInvocationPurpose::SessionRotateChild,
        ModelInvocationKind::SessionLifecycle,
        InvocationForeground::Foreground,
        PaidRisk::PaidCapable,
        "RotateSession and automatic context rotation",
        "rotation parent and child lineage",
        "inherits stored provider/model from the parent session",
        "inherits stored effort",
        "same auth/billing path as the rotated session backend",
        "crates/rsid/src/session/rotation.rs:1017",
        "provider launcher, Harness",
        "rotation lineage checks, spawn single-flight",
        "rotation lineage",
        "one child launch per rotation event",
        "interrupt child launch or child session",
        "rotation lineage persists across restart",
        "session rows, rotation events, bus events",
        "local rotation checks only before this change",
        "rotation child UUID",
        "before spawn_rotation_child launches the provider",
        "ledger row linked to continued_from parent session",
        "deny-paid, stop-all",
        true,
    ),
    row(
        ModelInvocationPurpose::SessionHarnessTurn,
        ModelInvocationKind::SessionLifecycle,
        InvocationForeground::Foreground,
        PaidRisk::PaidCapable,
        "Harness tool-loop follow-up provider call after the first admitted session execution",
        "existing harness-backed session lineage",
        "stored session model plus harness backend route resolution",
        "stored effort or provider default",
        "same auth/billing path as the harness-backed session backend",
        "crates/rsid/src/session/harness/agent_loop.rs:1",
        "Harness direct API",
        "per-call admission controller after the carried first permit is consumed",
        "session lineage",
        "one admitted backend call per loop iteration",
        "interrupt session / cancel turn",
        "child ledger rows persist across restart; unsettled rows reconcile conservatively",
        "session row, events, turn metrics, child invocation rows",
        "per-call store budget enforcement",
        "session id plus harness turn ordinal",
        "immediately before provider chat/stream_chat",
        "settle one ledger row per backend call",
        "deny-paid, stop-all",
        true,
    ),
    row(
        ModelInvocationPurpose::SessionHarnessCompaction,
        ModelInvocationKind::SessionLifecycle,
        InvocationForeground::Background,
        PaidRisk::PaidCapable,
        "Harness auto-compaction summary call",
        "existing harness-backed session lineage",
        "stored session model plus harness backend route resolution",
        "stored effort or provider default",
        "same auth/billing path as the harness-backed session backend",
        "crates/rsid/src/session/harness/compaction.rs:1",
        "Harness direct API",
        "per-call admission controller; local force-compaction remains non-invocation",
        "session lineage",
        "one admitted compaction call per compaction attempt",
        "interrupt session / cancel compaction",
        "child ledger rows persist across restart; denied compaction performs zero backend calls",
        "session row, events, compaction logs, child invocation rows",
        "per-call store budget enforcement",
        "session id plus compaction ordinal",
        "immediately before provider chat for compaction",
        "settle one ledger row per compaction attempt",
        "deny-paid, pause-background, stop-all",
        false,
    ),
    row(
        ModelInvocationPurpose::SessionCodexAppServerTurn,
        ModelInvocationKind::SessionLifecycle,
        InvocationForeground::Foreground,
        PaidRisk::PaidCapable,
        "CodexAppServer turn/start after the first admitted session execution",
        "existing app-server-backed session lineage",
        "stored session model plus app-server transport route",
        "stored effort or provider default",
        "same auth/billing path as the app-server-backed session backend",
        "crates/rsid-providers/src/codex_app_server.rs:187",
        "CodexAppServer turn/start",
        "per-turn admission controller after the carried first permit is consumed",
        "session lineage",
        "one admitted backend turn per turn/start request",
        "interrupt session / cancel turn",
        "child ledger rows persist across restart; unsettled rows reconcile conservatively",
        "session row, events, turn metrics, child invocation rows",
        "per-turn store budget enforcement",
        "session id plus turn ordinal",
        "immediately before each turn/start request",
        "settle one ledger row per turn/start",
        "deny-paid, stop-all",
        true,
    ),
    row(
        ModelInvocationPurpose::SessionOpenAiCompatibleTurn,
        ModelInvocationKind::SessionLifecycle,
        InvocationForeground::Foreground,
        PaidRisk::PaidCapable,
        "Local/OpenAI-compatible session tool-loop follow-up after the carried launch call",
        "existing Local-session lineage",
        "resolved OpenAI-compatible base URL and stored session model",
        "stored effort or provider default",
        "configured compatible endpoint and optional API key; the provider label follows the resolved transport",
        "crates/rsid-providers/src/openai.rs:run_agentic_loop",
        "OpenAI-compatible streaming HTTP",
        "per-call admission controller after the carried first permit is consumed",
        "session lineage",
        "one admitted HTTP call per loop iteration",
        "interrupt session / cancel turn",
        "child invocation rows persist; abandoned settlements reconcile conservatively",
        "session events, turn metrics, child invocation rows",
        "per-call store budget enforcement",
        "session id plus compatible-turn ordinal",
        "immediately before each /chat/completions request",
        "settle one ledger row per HTTP attempt",
        "deny-paid, stop-all",
        true,
    ),
    row(
        ModelInvocationPurpose::AgentSpawnChild,
        ModelInvocationKind::Orchestration,
        InvocationForeground::Foreground,
        PaidRisk::PaidCapable,
        "AgentSpawnChild, native rsi_control_spawn, directive fallback",
        "epic lead session, child session, epic container",
        "requested child provider/model or emitter defaults",
        "requested child effort or emitter default",
        "same auth/billing path as ordinary spawned provider sessions",
        "crates/rsid/src/session/agent_verbs.rs:84",
        "provider launcher",
        "agent auth guard, spawn coordinator, idempotency key",
        "epic tree, caller, child",
        "spawn coordinator and tree/provider policies",
        "AgentHalt or session interrupt",
        "idempotency survives client retry; child row persists across restart",
        "session row, bus events, spawn coordinator state",
        "spawn rate limiting only before this change",
        "caller idempotency key plus child lineage",
        "before launch_session inside guarded child spawn",
        "ledger row for child session launch parented to the caller lineage",
        "deny-paid, stop-all",
        true,
    ),
    row(
        ModelInvocationPurpose::WorkflowGraphNode,
        ModelInvocationKind::Orchestration,
        InvocationForeground::Background,
        PaidRisk::PaidCapable,
        "ExecuteWorkflow and ExecuteTopology node dispatch",
        "workflow execution and node owner",
        "node provider/model with workflow fallback",
        "node effort or workflow default",
        "same auth/billing path as spawned provider session backends",
        "crates/rsid/src/session/graph_runner.rs:368",
        "provider launcher",
        "workflow state and node readiness only before this change",
        "workflow execution, node, project",
        "workflow fan-out plus provider/global caps",
        "interrupt workflow execution or node session",
        "workflow execution state persists across restart",
        "workflow execution state and session rows",
        "no unified budget enforcement before this change",
        "node id plus attempt number",
        "before each node LaunchConfig dispatch",
        "ledger row per node attempt",
        "deny-paid, pause-background, stop-all",
        // #1773: a topology or workflow execution is started explicitly by the
        // operator or an appointed manager, and every session node names an
        // operator-allowed provider/model/effort, so its paid node launches are
        // admitted in Normal mode. DenyPaid, PauseBackground and StopAll still
        // refuse them.
        true,
    ),
    row(
        ModelInvocationPurpose::ScheduledFresh,
        ModelInvocationKind::Background,
        InvocationForeground::Background,
        PaidRisk::PaidCapable,
        "scheduled Fresh job and Resume-without-target fallback",
        "scheduled job and produced session",
        "scheduled job provider/model",
        "scheduled job effort or provider default",
        "same auth/billing path as spawned provider session backends",
        "crates/rsid-topology/src/scheduler/mod.rs:164",
        "provider launcher",
        "job enabled flag and due-time check",
        "scheduled job and produced session",
        "one fire per due slot plus provider/global caps",
        "disable job or interrupt produced session",
        "scheduled job row survives restart",
        "scheduled job state and produced session row",
        "hard-coded max_retries=3 only before this change",
        "job id plus due-fire slot",
        "before scheduler builds and launches a fresh LaunchConfig",
        "ledger row linked to scheduled_job_id",
        "deny-paid, pause-background, stop-all",
        // #8643: only the operator creates these jobs, so Normal admits them; the stronger modes refuse.
        true,
    ),
    row(
        ModelInvocationPurpose::AgentScheduleWakeFresh,
        ModelInvocationKind::Background,
        InvocationForeground::Background,
        PaidRisk::PaidCapable,
        "token-resolved AgentScheduleWake and bound native schedule_wake Fresh job",
        "scheduled job, bound origin session, and produced session",
        "bound origin provider/model copied into the scheduled job",
        "scheduled job effort or provider default",
        "same auth/billing path as spawned provider session backends",
        "crates/rsid-topology/src/scheduler/mod.rs:201",
        "provider launcher",
        "durable agent_fresh wake mode plus required origin lookup",
        "scheduled job, origin session, and produced session",
        "one fire per due slot plus provider/global caps",
        "disable one-shot job or interrupt produced session",
        "agent_fresh job row survives restart",
        "scheduled job state, model invocation, and produced session row",
        "Normal admits this explicit daemon-attributed background exception only",
        "job id plus due-fire slot",
        "before scheduler builds and launches a fresh LaunchConfig",
        "ledger row linked to scheduled_job_id",
        "deny-paid, pause-background, stop-all",
        true,
    ),
    row(
        ModelInvocationPurpose::ScheduledResumeWatch,
        ModelInvocationKind::Background,
        InvocationForeground::Background,
        PaidRisk::PaidCapable,
        "scheduled Resume and OnTerminal watch delivery",
        "scheduled job, watch target, resumed session",
        "stored provider/model of the resumed session",
        "stored session effort",
        "same auth/billing path as the resumed session backend",
        "crates/rsid/src/session/mod.rs:827",
        "provider launcher, CodexAppServer turn",
        "watch scoping and resumed-session status checks",
        "scheduled job and resumed session",
        "one delivery per watch plus provider/global caps",
        "disable watch or interrupt resumed session",
        "watch rows survive restart and may replay delivery",
        "scheduled job state, watch events, session row",
        "no unified budget enforcement before this change",
        "watch id plus wake target",
        "before resume_scheduled calls continue_session",
        "ledger row linked to scheduled_job_id and resumed session",
        "deny-paid, pause-background, stop-all",
        false,
    ),
    row(
        ModelInvocationPurpose::IssueTrackerDispatch,
        ModelInvocationKind::Background,
        InvocationForeground::Background,
        PaidRisk::PaidCapable,
        "historical dispatch records",
        "recorded session and Issue",
        "recorded provider and model",
        "recorded effort",
        "historical provider session backend",
        "retired",
        "historical provider launcher",
        "—",
        "recorded Issue and project",
        "—",
        "—",
        "historical ledger rows",
        "model invocation ledger",
        "—",
        "—",
        "—",
        "ledger row linked to issue_tracker_id and issue_identifier",
        "—",
        false,
    ),
    row(
        ModelInvocationPurpose::PromptCompile,
        ModelInvocationKind::DirectText,
        InvocationForeground::Foreground,
        PaidRisk::PaidCapable,
        "CompilePrompt RPC and prompt-compile cache miss",
        "caller id, project, prompt hash",
        "prompt-compile runtime defaults or request overrides",
        "none or request-level effort",
        "local Ollama uses localhost; paid OpenAI-compatible fallbacks use configured API key/base URL; CLI fallbacks inherit the operator login",
        "crates/rsid-jobs/src/prompt_compile/engine.rs:96",
        "Ollama generate, memory::llm fallback backends",
        "cache hit and supersede cancellation",
        "caller id, project, prompt hash",
        "one active compile per caller plus provider/global caps",
        "supersede cancellation",
        "cache and in-flight state are transient; ledger survives restart",
        "compile prompt bus events and cache",
        "cache/supersede only before this change",
        "prompt hash plus caller id",
        "before the cache-miss model call begins",
        "ledger row per cache miss or superseded compile",
        "deny-paid, stop-all",
        true,
    ),
    row(
        ModelInvocationPurpose::TextGenerateRpc,
        ModelInvocationKind::DirectText,
        InvocationForeground::Foreground,
        PaidRisk::PaidCapable,
        "GenerateText RPC and TUI text-generation caller",
        "operator or calling session",
        "RPC overrides or prompt-compile runtime defaults",
        "none",
        "local Ollama uses localhost; paid OpenAI-compatible fallbacks use configured API key/base URL; CLI fallbacks inherit the operator login",
        "crates/rsid/src/rpc.rs:5930",
        "Ollama generate, memory::llm backends",
        "RPC parameter validation",
        "operator or calling session",
        "one request per RPC plus provider/global caps",
        "request cancellation by caller disconnect or stop-all",
        "request is transient; ledger survives restart",
        "RPC response only before this change",
        "parameter validation only before this change",
        "request fingerprint if supplied",
        "before GenerateText model dispatch",
        "ledger row per GenerateText request",
        "deny-paid, stop-all",
        true,
    ),
    row(
        ModelInvocationPurpose::SessionTitle,
        ModelInvocationKind::Background,
        InvocationForeground::Background,
        PaidRisk::PaidCapable,
        "launch-time and finalize-time title/description generation",
        "session",
        "local title model or configured fallback provider/model",
        "none",
        "local Ollama uses localhost; CLI fallback uses the operator Claude login; OpenAI-compatible fallback uses configured base URL and API key",
        "crates/rsid/src/session/title.rs:130",
        "Ollama generate, Claude CLI fallback, memory::llm fallbacks",
        "empty-conversation and skip checks",
        "session",
        "one title generation per session phase",
        "skip, pause-background, stop-all",
        "title is transient unless persisted to session row; ledger survives restart",
        "session row title/description fields",
        "local skip checks only before this change",
        "session id plus title phase",
        "before native Ollama or fallback model call",
        "ledger row tied to session_id",
        "deny-paid, pause-background, stop-all",
        false,
    ),
    row(
        ModelInvocationPurpose::SessionSummary,
        ModelInvocationKind::Background,
        InvocationForeground::Background,
        PaidRisk::PaidCapable,
        "monitor threshold summarization",
        "session",
        "local memory model or configured fallback provider/model",
        "none",
        "local Ollama uses localhost; paid fallback uses configured base URL and API key or CLI login",
        "crates/rsid/src/session/summarizer.rs:194",
        "Ollama generate, memory::llm fallbacks",
        "threshold and debounce checks",
        "session",
        "one summary task per debounce window",
        "pause-background, stop-all",
        "summary rows persist; in-flight task is transient",
        "session_summaries table and monitor logs",
        "debounce only before this change",
        "session id plus summary window",
        "before fallback model call",
        "ledger row tied to session_id and summary kind",
        "deny-paid, pause-background, stop-all",
        false,
    ),
    row(
        ModelInvocationPurpose::MemoryObservationExtract,
        ModelInvocationKind::Background,
        InvocationForeground::Background,
        PaidRisk::PaidCapable,
        "memory worker observation extraction for completed sessions",
        "session and project memory index",
        "local memory model or configured fallback provider/model",
        "none",
        "local Ollama uses localhost; paid fallback uses configured base URL and API key or CLI login",
        "crates/rsid/src/observation/extractor.rs:123",
        "Ollama generate, memory::llm fallbacks",
        "event-count and extractable-text checks",
        "session and project memory",
        "one extraction window at a time",
        "pause-background, stop-all",
        "observation rows persist; worker task may replay after restart",
        "observation rows and memory worker logs",
        "min-event gating only before this change",
        "session id plus extraction window hash",
        "before fallback model call",
        "ledger row tied to session_id and project_id",
        "deny-paid, pause-background, stop-all",
        false,
    ),
    row(
        ModelInvocationPurpose::MemoryEmbeddingIndex,
        ModelInvocationKind::Embedding,
        InvocationForeground::Background,
        PaidRisk::PaidCapable,
        "memory sync embedding provider selection and embedding batches",
        "project memory index and embedding batch",
        "memory embedding config and auto-fallback selection",
        "none",
        "local Ollama embedding uses localhost; paid fallback uses configured embedding URL/API key",
        "crates/rsid-ops/src/memory/embedding/mod.rs:94",
        "Ollama embeddings, OpenAI-compatible embeddings",
        "provider availability probe only before this change",
        "project memory index and embedding batch",
        "batch-level concurrency plus provider/global caps",
        "pause-background, stop-all",
        "memory index persists; batches may replay after restart",
        "memory provider status and sync logs",
        "provider availability only before this change",
        "embedding batch id or chunk hash",
        "when selecting a paid-capable provider and before each batch request",
        "ledger row with embedding_input_count and project_id",
        "deny-paid, pause-background, stop-all",
        false,
    ),
    row(
        ModelInvocationPurpose::DreamConsolidation,
        ModelInvocationKind::Background,
        InvocationForeground::Background,
        PaidRisk::PaidCapable,
        "automatic Dream scheduler and manual TriggerDream RPC",
        "global Dream subsystem, project memory, per-phase execution",
        "dream runtime config provider/model",
        "none",
        "local-only Dream uses localhost; paid Dream uses configured provider login or API key/base URL",
        "crates/rsid-ops/src/dreamer/scheduler.rs:220",
        "memory::llm fallbacks through DreamerLlmClient",
        "dream_enabled flag, idle/session thresholds, cooldown",
        "Dream subsystem, project memory, per-phase batch",
        "single scheduler loop plus per-phase batch bounds",
        "dream shutdown, pause-background, stop-all",
        "dream state timestamp persists; active phase work must be idempotent across restart",
        "DreamStarted/DreamCompleted events and dream_state rows",
        "dream_enabled, threshold, cooldown only before this change",
        "dream run id plus phase name",
        "before each Dream phase model call",
        "ledger row per phase invocation",
        "deny-paid, pause-background, stop-all",
        false,
    ),
    row(
        ModelInvocationPurpose::StallClassifier,
        ModelInvocationKind::Background,
        InvocationForeground::Background,
        PaidRisk::PaidCapable,
        "stall detector sibling scheduler",
        "classified session",
        "stall_classifier_model_provider/stall_classifier_model runtime config; a Local pick uses the classifier API endpoint",
        "none",
        "Local pick: OpenAI-compatible chat endpoint using configured URL and API key; any other provider: its own login, key or custom provider route",
        "crates/rsid/src/stall_classifier/scheduler.rs:133",
        "direct /chat/completions POST for a Local pick; memory::llm provider routes otherwise",
        "stall_classifier_enabled and per-session cooldown/count",
        "session and stall-classifier subsystem",
        "bounded classifier channel and per-session max count",
        "disable classifier, pause-background, stop-all",
        "classifier state on the tracked session persists via session row fields",
        "SessionClassified events and stall-classifier logs",
        "enabled/cooldown/max_count only before this change",
        "session id plus classification count",
        "before complete() posts to the classifier endpoint",
        "ledger row tied to session_id",
        "deny-paid, pause-background, stop-all",
        false,
    ),
    row(
        ModelInvocationPurpose::DialecticQuery,
        ModelInvocationKind::DirectText,
        InvocationForeground::Foreground,
        PaidRisk::PaidCapable,
        "QueryMemory dialectic engine",
        "query caller and project scope",
        "dialectic runtime config model and API endpoint",
        "none",
        "OpenAI-compatible chat endpoint using configured URL and API key, or localhost local model",
        "crates/rsid/src/dialectic/mod.rs:118",
        "direct /chat/completions POST",
        "dialectic_enabled flag and max iteration count",
        "query caller and project",
        "iteration count plus provider/global caps",
        "RPC cancellation, deny-paid, stop-all",
        "query is transient; ledger survives restart for audit",
        "QueryMemory result and tool-call count",
        "enabled/max_iteration only before this change",
        "query id plus iteration index",
        "before each dialectic chat-completion round",
        "ledger row per iteration or per whole query",
        "deny-paid, stop-all",
        true,
    ),
    row(
        ModelInvocationPurpose::ModelDiscoveryClaudeProbe,
        ModelInvocationKind::Discovery,
        InvocationForeground::Foreground,
        PaidRisk::CatalogOnly,
        "DiscoverModels Claude model list probe",
        "operator model picker",
        "Claude CLI stream-json initialize model list; compiled Claude catalog fallback",
        "none",
        "operator's local Claude CLI login answers initialize with the account's model list; no prompt is sent and no model turn starts, so nothing bills",
        "crates/rsid-providers/src/claude.rs:524",
        "one bounded Claude CLI initialize control request; no model request",
        "catalog-only; 10 s bounded capture; strict MCP config, no session persistence",
        "operator model picker",
        "single-flight behind a per-binary 5-minute cache",
        "bounded capture timeout",
        "in-memory cache is lost on restart; compiled catalog fallback",
        "DiscoverModels response and logs",
        "not applicable",
        "5-minute cache; failed probe reuses the last good list, then the catalog",
        "not applicable; initialize starts no model turn",
        "none",
        "not applicable",
        false,
    ),
    row(
        ModelInvocationPurpose::AgentReserveSuccessor,
        ModelInvocationKind::Orchestration,
        InvocationForeground::Foreground,
        PaidRisk::PaidCapable,
        "AgentReserveSuccessor and native rsi_control_reserve_successor",
        "authenticated Epic lead and daemon-authored successor reservation",
        "requested successor model or predecessor model",
        "requested successor effort or predecessor effort",
        "same auth/billing path as the inherited predecessor provider",
        "crates/rsid/src/session/agent_verbs.rs",
        "provider launcher after durable successor reservation",
        "agent auth guard, durable replay key, lead-generation fence",
        "owning Epic, predecessor, stable successor candidate",
        "one active reservation per predecessor replay key",
        "reservation failure or successor reconciliation settlement",
        "reservation, invocation, and transition rows survive restart",
        "successor reservation transitions and session events",
        "model admission before the stable candidate launch",
        "predecessor plus caller idempotency-key digest",
        "before launching the reserved successor candidate",
        "stable invocation row linked to the successor reservation",
        "deny-paid, stop-all",
        true,
    ),
    row(
        ModelInvocationPurpose::RetiredQueueDeferredModelTask,
        ModelInvocationKind::Queue,
        InvocationForeground::Background,
        PaidRisk::NonInvocation,
        "Retired",
        "not applicable",
        "not applicable",
        "not applicable",
        "not applicable",
        "none",
        "none",
        "no execution route",
        "not applicable",
        "not applicable",
        "not applicable",
        "historical values remain readable",
        "historical records only",
        "not applicable",
        "not applicable",
        "not applicable",
        "not applicable",
        "not applicable",
        false,
    ),
    row(
        ModelInvocationPurpose::BenchReplaySample,
        ModelInvocationKind::DirectText,
        InvocationForeground::Foreground,
        PaidRisk::PaidCapable,
        "BenchReplaySample on an active bench run's adapter socket (rsi-eval bench replay)",
        "bench run and its project",
        "the recorded request's model, OpenRouter route only",
        "the recorded request's reasoning effort",
        "OpenRouter API key through the Harness OpenRouter transport",
        "crates/rsid-jobs/src/bench/replay.rs",
        "Harness direct API (OpenRouter)",
        "run active, allowed_launches grant, known price, per-run cap with reserved upper bound",
        "bench run and its project",
        "serialized with the run's trial admission; one call per sample id",
        "run end or socket close; an unsent sample is released",
        "replay ledger beside the run; an unsettled sample stays charged its bound",
        "replay ledger, per-sample result file, invocation row",
        "per-run cap, OpenRouter spend cap and model-control admission",
        "run id plus sample id",
        "immediately before the provider chat/stream_chat",
        "settle one ledger row per sample with the reported cost",
        "deny-paid, stop-all",
        true,
    ),
    row(
        ModelInvocationPurpose::DecisionQuestion,
        ModelInvocationKind::DirectText,
        InvocationForeground::Foreground,
        PaidRisk::PaidCapable,
        "AgentCreateIssue duplicate decision (shadow, holdout or act), operator RunDecisionReplay and a topology decision step",
        "project of the filed Issue or of the execution",
        "decision_duplicate_issue setting: model and endpoint (OpenRouter or loopback)",
        "none",
        "OpenRouter API key to openrouter.ai only; a loopback endpoint gets no credential",
        "crates/rsid-providers/src/decisions.rs",
        "Decisions API (OpenRouter or loopback)",
        "operator setting (off by default), redacted bounded state, SEED_OFFLINE for OpenRouter",
        "project of the filed Issue or of the execution",
        "one call per decision row; act waits at most the call timeout",
        "call timeout; a dropped call is settled by the settlement worker",
        "invocation row and decision_log answer",
        "invocation row, decision_log and the decision report",
        "OpenRouter spend cap and model-control admission",
        "filing Issue id, replay run id plus decision id and key order, or topology attempt key",
        "immediately before the HTTP send",
        "settle one ledger row per call with the reported cost",
        "deny-paid, local-only (loopback allowed), stop-all",
        false,
    ),
    row(
        ModelInvocationPurpose::AgentConsult,
        ModelInvocationKind::DirectText,
        InvocationForeground::Background,
        PaidRisk::PaidCapable,
        "Authenticated internal consult",
        "caller and sealed ticket",
        "exact Harness Fable 5.2 grant",
        "none",
        "isolated fake Messages transport",
        "crates/rsid/src/session/consult.rs",
        "bounded Anthropic Messages body",
        "current caller and sponsor with confirmed route",
        "all bound tickets",
        "one claim per request",
        "origin and sponsor pause before enqueue",
        "ambiguous sends retain reservation",
        "consult and invocation records",
        "reserved maximum cost",
        "caller and request key",
        "immediately before one-shot dispatch",
        "measured tokens or retained reservation",
        "deny-paid, pause-background, stop-all",
        true,
    ),
    row(
        ModelInvocationPurpose::WorkflowChainIteration,
        ModelInvocationKind::Orchestration,
        InvocationForeground::Background,
        PaidRisk::PaidCapable,
        "historical workflow iterations",
        "recorded workflow",
        "recorded provider and model",
        "recorded effort",
        "historical provider session backend",
        "retired",
        "historical workflow node launches",
        "—",
        "recorded workflow",
        "—",
        "—",
        "historical model-control records",
        "model-control status",
        "—",
        "—",
        "—",
        "recorded invocation purpose",
        "—",
        false,
    ),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PrimitiveKind {
    CliSpawn,
    HttpPost,
    RawHttpSend,
    ProviderChat,
    AppServerModelRequest,
    /// #922/#929: a network socket connect: a TCP or UDP socket's `connect`
    /// (`TcpStream::connect`/`connect_timeout`, `TcpSocket`/`UdpSocket`/socket2
    /// `Socket` `connect`), a raw-fd `libc`/`nix`/`rustix` connect, and any
    /// `.connect(..)` method call whose receiver is not proven a std/tokio
    /// Unix-domain socket (fail closed: a field-held socket, a channel
    /// endpoint). Not a model execution primitive: a production site needs an
    /// `AllowedExclusionOperation::NetworkProbe` row.
    NetworkConnect,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityConsumption {
    BindCommandSpawn,
    BindHttpSend,
    BindHttpOrProviderChat,
    ProviderChatArgument,
    SendCodexAppServer,
}

/// Runtime route identity carried by a one-use execution capability.
///
/// This is deliberately narrower than the transport family: each purpose may
/// claim only a route reachable from its closed source catalog entry, and the
/// immediate sink checks the exact route before it can execute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RuntimeExecutionRoute {
    ClaudeCli,
    CodexCli,
    AntigravityCli,
    MemoryCli,
    LocalOpenAiCompatibleHttp,
    DialecticHttp,
    StallClassifierHttp,
    OpenAiEmbeddingHttp,
    OllamaEmbeddingQueryHttp,
    OllamaEmbeddingBatchHttp,
    SessionHarnessOpenAiHttp,
    SessionHarnessOpenRouterHttp,
    SessionHarnessAnthropicHttp,
    CodexAppServer,
    DecisionsHttp,
}

#[derive(Debug, Clone, Copy)]
pub struct ExecutionBoundaryContract {
    pub id: &'static str,
    pub path: &'static str,
    pub item: &'static str,
    pub capability_type: &'static str,
    pub capability_ident: &'static str,
    pub primitive_kind: PrimitiveKind,
    pub consumption: CapabilityConsumption,
    pub runtime_route: RuntimeExecutionRoute,
    pub occurrences: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllowedExclusionOperation {
    CatalogOnly,
    HttpGetProbe,
    NetworkProbe,
    TransportSpawn,
    UtilityCliSpawn,
    LoopbackModelPost,
    NonModelHttpPost,
    /// The one POST whose URL is not a source literal: the SSRF-vetted egress
    /// hop (hub #7522). The validator admits this kind at `EGRESS_POST_SEAM`
    /// only; `proof_ident` names the vetting method the item must call.
    EgressVettedHttpPost,
    CredentialHttpProbe,
    BedrockSetupHttpProbe,
}

impl AllowedExclusionOperation {
    pub const fn description(self) -> &'static str {
        match self {
            Self::CatalogOnly => {
                "Named catalog operation; no model POST, provider chat, model CLI spawn, or AppServer model request."
            }
            Self::HttpGetProbe => "One source-bound HTTP GET and send; no paid sink family.",
            Self::NetworkProbe => {
                "One source-bound socket availability probe (TCP, UDP, or Unix connect); no paid sink family."
            }
            Self::TransportSpawn => {
                "One `codex app-server` transport spawn; no model request primitive."
            }
            Self::UtilityCliSpawn => {
                "One source-bound utility subprocess spawn; no model executable or model request primitive."
            }
            Self::LoopbackModelPost => {
                "One POST whose URL is the value returned by `ollama_url()`; no other paid sink family."
            }
            Self::NonModelHttpPost => {
                "One source-bound non-model HTTP POST/send operation; no model endpoint or provider primitive."
            }
            Self::EgressVettedHttpPost => {
                "One POST to a caller-supplied URL through the SSRF-vetted egress hop: the item vets the destination, pins its client to the vetted addresses, and uses no proxy and no automatic redirect; no model endpoint literal or provider primitive."
            }
            Self::CredentialHttpProbe => {
                "One source-bound credential check: catalog GETs or a fixed default-model Bedrock POST with one output token and a ping message."
            }
            Self::BedrockSetupHttpProbe => {
                "One source-bound Bedrock setup POST/send to the runtime InvokeModel endpoint with one output token and a ping message."
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct NonInvocationContract {
    pub id: &'static str,
    pub path: &'static str,
    pub item: &'static str,
    pub allowed_operation: AllowedExclusionOperation,
    pub proof_ident: &'static str,
    pub occurrences: usize,
}

#[derive(Debug, Clone, Copy)]
pub enum ExecutionRoute {
    Boundaries(&'static [&'static str]),
    Excluded(&'static str),
    Retired,
}

const HARNESS_BOUNDARIES: &[&str] = &[
    "session_harness_openai_request",
    "session_harness_openai_responses_request",
    "session_harness_openrouter_request",
    "session_harness_anthropic_chat",
    "session_harness_anthropic_stream",
];
const SESSION_BOUNDARIES: &[&str] = &[
    "claude_cli_launch",
    "codex_cli_launch",
    "antigravity_cli_launch",
    "local_openai_compatible_http",
    "session_harness_openai_request",
    "session_harness_openai_responses_request",
    "session_harness_openrouter_request",
    "session_harness_anthropic_chat",
    "session_harness_anthropic_stream",
    "appserver_model_request",
];
const MEMORY_BOUNDARIES: &[&str] = &[
    "memory_cli_launch",
    "session_harness_openai_request",
    "session_harness_openai_responses_request",
    "session_harness_anthropic_chat",
];
/// #6557: a Local-provider pick keeps the classifier's own HTTP boundary; any
/// other provider runs through the shared memory/helper routes.
const STALL_CLASSIFIER_BOUNDARIES: &[&str] = &[
    "stall_classifier_http",
    "memory_cli_launch",
    "session_harness_openai_request",
    "session_harness_openai_responses_request",
    "session_harness_anthropic_chat",
];
const EMBEDDING_BOUNDARIES: &[&str] = &[
    "openai_embedding_http",
    "ollama_embedding_query_http",
    "ollama_embedding_batch_http",
];

pub const fn execution_route(purpose: ModelInvocationPurpose) -> ExecutionRoute {
    match purpose {
        ModelInvocationPurpose::RetiredRecursiveLiveTask => ExecutionRoute::Boundaries(&[]),
        ModelInvocationPurpose::SessionLaunchFresh
        | ModelInvocationPurpose::SessionContinueResume
        | ModelInvocationPurpose::SessionRetryAuto
        | ModelInvocationPurpose::SessionRotateChild
        | ModelInvocationPurpose::AgentSpawnChild
        | ModelInvocationPurpose::AgentReserveSuccessor
        | ModelInvocationPurpose::WorkflowChainIteration
        | ModelInvocationPurpose::WorkflowGraphNode
        | ModelInvocationPurpose::ScheduledFresh
        | ModelInvocationPurpose::AgentScheduleWakeFresh
        | ModelInvocationPurpose::ScheduledResumeWatch
        | ModelInvocationPurpose::IssueTrackerDispatch => {
            ExecutionRoute::Boundaries(SESSION_BOUNDARIES)
        }
        ModelInvocationPurpose::SessionHarnessTurn
        | ModelInvocationPurpose::SessionHarnessCompaction => {
            ExecutionRoute::Boundaries(HARNESS_BOUNDARIES)
        }
        ModelInvocationPurpose::SessionCodexAppServerTurn => {
            ExecutionRoute::Boundaries(&["appserver_model_request"])
        }
        ModelInvocationPurpose::SessionOpenAiCompatibleTurn => {
            ExecutionRoute::Boundaries(&["local_openai_compatible_http"])
        }
        ModelInvocationPurpose::PromptCompile
        | ModelInvocationPurpose::TextGenerateRpc
        | ModelInvocationPurpose::SessionTitle
        | ModelInvocationPurpose::SessionSummary
        | ModelInvocationPurpose::MemoryObservationExtract
        | ModelInvocationPurpose::DreamConsolidation => {
            ExecutionRoute::Boundaries(MEMORY_BOUNDARIES)
        }
        ModelInvocationPurpose::MemoryEmbeddingIndex => {
            ExecutionRoute::Boundaries(EMBEDDING_BOUNDARIES)
        }
        ModelInvocationPurpose::StallClassifier => {
            ExecutionRoute::Boundaries(STALL_CLASSIFIER_BOUNDARIES)
        }
        ModelInvocationPurpose::DialecticQuery => ExecutionRoute::Boundaries(&["dialectic_http"]),
        ModelInvocationPurpose::ModelDiscoveryClaudeProbe => {
            ExecutionRoute::Excluded("claude_catalog")
        }
        ModelInvocationPurpose::RetiredQueueDeferredModelTask => ExecutionRoute::Retired,
        ModelInvocationPurpose::DecisionQuestion => ExecutionRoute::Boundaries(&["decisions_http"]),
        ModelInvocationPurpose::AgentConsult => {
            ExecutionRoute::Boundaries(&["session_harness_anthropic_chat"])
        }
        ModelInvocationPurpose::BenchReplaySample => {
            ExecutionRoute::Boundaries(&["session_harness_openrouter_request"])
        }
    }
}

pub const EXECUTION_BOUNDARIES: &[ExecutionBoundaryContract] = &[
    boundary(
        "claude_cli_launch",
        "crates/rsid-providers/src/claude.rs",
        "ClaudeClient::launch_inner",
        "CliExecutionCapability",
        "execution",
        PrimitiveKind::CliSpawn,
        CapabilityConsumption::BindCommandSpawn,
        RuntimeExecutionRoute::ClaudeCli,
    ),
    boundary(
        "codex_cli_launch",
        "crates/rsid-providers/src/codex.rs",
        "CodexClient::launch_inner",
        "CliExecutionCapability",
        "execution",
        PrimitiveKind::CliSpawn,
        CapabilityConsumption::BindCommandSpawn,
        RuntimeExecutionRoute::CodexCli,
    ),
    boundary(
        "antigravity_cli_launch",
        "crates/rsid-providers/src/agy.rs",
        "AgyClient::launch_inner",
        "CliExecutionCapability",
        "execution",
        PrimitiveKind::CliSpawn,
        CapabilityConsumption::BindCommandSpawn,
        RuntimeExecutionRoute::AntigravityCli,
    ),
    boundary(
        "memory_cli_launch",
        "crates/rsid-jobs/src/memory/llm.rs",
        "run_cancellable_cli_with_limits",
        "CliExecutionCapability",
        "execution",
        PrimitiveKind::CliSpawn,
        CapabilityConsumption::BindCommandSpawn,
        RuntimeExecutionRoute::MemoryCli,
    ),
    boundary(
        "local_openai_compatible_http",
        "crates/rsid-providers/src/openai.rs",
        "send_openai_chat_request",
        "ModelExecutionCapability",
        "execution",
        PrimitiveKind::HttpPost,
        CapabilityConsumption::BindHttpSend,
        RuntimeExecutionRoute::LocalOpenAiCompatibleHttp,
    ),
    boundary(
        "dialectic_http",
        "crates/rsid/src/dialectic/mod.rs",
        "DialecticEngine::send_admitted_request",
        "ModelExecutionCapability",
        "execution",
        PrimitiveKind::HttpPost,
        CapabilityConsumption::BindHttpSend,
        RuntimeExecutionRoute::DialecticHttp,
    ),
    boundary(
        "stall_classifier_http",
        "crates/rsid/src/stall_classifier/llm_client.rs",
        "StallClassifierLlmClient::complete",
        "ModelExecutionCapability",
        "execution",
        PrimitiveKind::HttpPost,
        CapabilityConsumption::BindHttpSend,
        RuntimeExecutionRoute::StallClassifierHttp,
    ),
    boundary(
        "openai_embedding_http",
        "crates/rsid-ops/src/memory/embedding/openai_compat.rs",
        "OpenAiCompatEmbeddingProvider::call_api",
        "AdmittedEmbeddingExecution",
        "execution",
        PrimitiveKind::HttpPost,
        CapabilityConsumption::BindHttpSend,
        RuntimeExecutionRoute::OpenAiEmbeddingHttp,
    ),
    boundary(
        "ollama_embedding_query_http",
        "crates/rsid-ops/src/memory/embedding/ollama.rs",
        "OllamaEmbeddingProvider::embed_single",
        "AdmittedEmbeddingExecution",
        "execution",
        PrimitiveKind::HttpPost,
        CapabilityConsumption::BindHttpSend,
        RuntimeExecutionRoute::OllamaEmbeddingQueryHttp,
    ),
    boundary(
        "ollama_embedding_batch_http",
        "crates/rsid-ops/src/memory/embedding/ollama.rs",
        "OllamaEmbeddingProvider::embed_multiple",
        "AdmittedEmbeddingExecution",
        "execution",
        PrimitiveKind::HttpPost,
        CapabilityConsumption::BindHttpSend,
        RuntimeExecutionRoute::OllamaEmbeddingBatchHttp,
    ),
    boundary(
        "session_harness_openai_request",
        "crates/rsid-providers/src/harness_api/providers/openai_api.rs",
        "OpenAiApiProvider::send_openai_request",
        "ModelExecutionCapability",
        "execution",
        PrimitiveKind::HttpPost,
        CapabilityConsumption::BindHttpSend,
        RuntimeExecutionRoute::SessionHarnessOpenAiHttp,
    ),
    boundary(
        "session_harness_openai_responses_request",
        "crates/rsid-providers/src/harness_api/providers/openai_responses.rs",
        "OpenAiResponsesProvider::send_request",
        "ModelExecutionCapability",
        "execution",
        PrimitiveKind::HttpPost,
        CapabilityConsumption::BindHttpSend,
        RuntimeExecutionRoute::SessionHarnessOpenAiHttp,
    ),
    boundary(
        "session_harness_openrouter_request",
        "crates/rsid-providers/src/harness_api/providers/openai_api.rs",
        "OpenAiApiProvider::send_openrouter_request",
        "ModelExecutionCapability",
        "execution",
        PrimitiveKind::HttpPost,
        CapabilityConsumption::BindHttpSend,
        RuntimeExecutionRoute::SessionHarnessOpenRouterHttp,
    ),
    boundary(
        "session_harness_anthropic_chat",
        "crates/rsid-providers/src/harness_api/providers/anthropic.rs",
        "AnthropicProvider::chat",
        "ModelExecutionCapability",
        "execution",
        PrimitiveKind::HttpPost,
        CapabilityConsumption::BindHttpSend,
        RuntimeExecutionRoute::SessionHarnessAnthropicHttp,
    ),
    boundary(
        "session_harness_anthropic_stream",
        "crates/rsid-providers/src/harness_api/providers/anthropic.rs",
        "AnthropicProvider::stream_chat",
        "ModelExecutionCapability",
        "execution",
        PrimitiveKind::HttpPost,
        CapabilityConsumption::BindHttpSend,
        RuntimeExecutionRoute::SessionHarnessAnthropicHttp,
    ),
    boundary(
        "decisions_http",
        "crates/rsid-providers/src/harness_api/decisions.rs",
        "DecisionsClient::send_request",
        "ModelExecutionCapability",
        "execution",
        PrimitiveKind::HttpPost,
        CapabilityConsumption::BindHttpSend,
        RuntimeExecutionRoute::DecisionsHttp,
    ),
    ExecutionBoundaryContract {
        id: "appserver_model_request",
        path: "crates/rsid-providers/src/codex_app_server.rs",
        item: "send_admitted_app_server_request",
        capability_type: "ModelExecutionCapability",
        capability_ident: "execution",
        primitive_kind: PrimitiveKind::AppServerModelRequest,
        consumption: CapabilityConsumption::SendCodexAppServer,
        runtime_route: RuntimeExecutionRoute::CodexAppServer,
        occurrences: 1,
    },
];

pub const NON_INVOCATIONS: &[NonInvocationContract] = &[
    exclusion(
        "build_rustc_compiler",
        "crates/rsid/src/bin/seed-build-rustc.rs",
        "compile_once",
        AllowedExclusionOperation::UtilityCliSpawn,
        "compiler_program",
    ),
    exclusion(
        "satellite_tunnel_service_probe",
        "crates/rsid-jobs/src/satellite/diagnostics.rs",
        "tunnel_state",
        AllowedExclusionOperation::UtilityCliSpawn,
        "systemctl",
    ),
    exclusion(
        "host_tuning_nvidia_memory_probe",
        "crates/rsid-jobs/src/host_tuning_probe.rs",
        "nvidia_memory_table",
        AllowedExclusionOperation::UtilityCliSpawn,
        "nvidia-smi",
    ),
    exclusion(
        "appserver_transport_spawn",
        "crates/rsid-providers/src/codex_app_server.rs",
        "CodexAppServerClient::launch_with_gate",
        AllowedExclusionOperation::TransportSpawn,
        "build_app_server_command",
    ),
    exclusion(
        "rolling_land_remote_fetch",
        "crates/rsi-lander/src/bin/rsi-rolling-land.rs",
        "remote_fetch_once",
        AllowedExclusionOperation::UtilityCliSpawn,
        "remote_git_command",
    ),
    exclusion(
        "rolling_land_remote_tip",
        "crates/rsi-lander/src/bin/rsi-rolling-land.rs",
        "remote_tip_once",
        AllowedExclusionOperation::UtilityCliSpawn,
        "remote_git_command",
    ),
    exclusion(
        "rolling_land_test_impact_tree",
        "crates/rsid-leaf/src/test_impact.rs",
        "load_tree_of",
        AllowedExclusionOperation::UtilityCliSpawn,
        "repo_git",
    ),
    exclusion(
        "rolling_land_canary_runner",
        "crates/rsi-lander/src/bin/rsi-rolling-land/canary_runner.rs",
        "spawn_runner",
        AllowedExclusionOperation::UtilityCliSpawn,
        "runner_command",
    ),
    exclusion(
        "repo_guard_run",
        "crates/rsid-ops/src/repo_guard_call.rs",
        "run_guard",
        AllowedExclusionOperation::UtilityCliSpawn,
        "exe",
    ),
    exclusion(
        "deploy_binary_build_info",
        "crates/rsid-jobs/src/deploy.rs",
        "probe_binary",
        AllowedExclusionOperation::UtilityCliSpawn,
        "--build-info",
    ),
    exclusion(
        "local_binary_build_info",
        "crates/rsid/src/local_build.rs",
        "probe",
        AllowedExclusionOperation::UtilityCliSpawn,
        "--build-info",
    ),
    exclusion(
        "job_toolchain_probe",
        "crates/rsid-jobs/src/agent_jobs/toolchain.rs",
        "probe",
        AllowedExclusionOperation::UtilityCliSpawn,
        "--version",
    ),
    exclusion(
        "scoped_test_codesign_run",
        "crates/rsid-jobs/src/agent_jobs/rust_tool/codesign.rs",
        "run_bounded",
        AllowedExclusionOperation::UtilityCliSpawn,
        "command",
    ),
    exclusion(
        "cloud_gate_teardown",
        "crates/rsid-jobs/src/agent_jobs.rs",
        "SystemdJobRuntime::destroy_cloud_host",
        AllowedExclusionOperation::UtilityCliSpawn,
        "--teardown",
    ),
    exclusion(
        "launchd_job_control",
        "crates/rsid-jobs/src/agent_jobs/launchd.rs",
        "launchctl_output",
        AllowedExclusionOperation::UtilityCliSpawn,
        "launchctl",
    ),
    exclusion(
        "rolling_queue_lander",
        "crates/rsid-jobs/src/rolling_queue.rs",
        "run_lander",
        AllowedExclusionOperation::UtilityCliSpawn,
        "--accepted",
    ),
    exclusion(
        "rolling_queue_lander_detached",
        "crates/rsid-jobs/src/rolling_queue.rs",
        "run_detached_lander",
        AllowedExclusionOperation::UtilityCliSpawn,
        "DERIVED_FILTERS_FILE_ENV",
    ),
    exclusion(
        "rolling_queue_candidate_delta",
        "crates/rsid-jobs/src/rolling_queue.rs",
        "changed_paths",
        AllowedExclusionOperation::UtilityCliSpawn,
        "git_command",
    ),
    exclusion(
        "rolling_queue_merge_probe",
        "crates/rsid-jobs/src/rolling_queue.rs",
        "run_bounded_until",
        AllowedExclusionOperation::UtilityCliSpawn,
        "command",
    ),
    exclusion(
        "wake_when_rolling_fetch",
        "crates/rsid-topology/src/scheduler/wake_when.rs",
        "git_bounded",
        AllowedExclusionOperation::UtilityCliSpawn,
        "git",
    ),
    exclusion(
        "project_files_read_only_git",
        "crates/rsid-ops/src/project_files.rs",
        "run_git_under",
        AllowedExclusionOperation::UtilityCliSpawn,
        "git",
    ),
    exclusion(
        "worker_no_result_test_process_tree",
        "crates/rsid/src/session/tests/worker_no_result.rs",
        "LiveRun::start",
        AllowedExclusionOperation::UtilityCliSpawn,
        "sleep 60 & wait",
    ),
    exclusion(
        "remote_control_utility_cli",
        "crates/rsid-ops/src/remote_control.rs",
        "run",
        AllowedExclusionOperation::UtilityCliSpawn,
        "XDG_RUNTIME_DIR",
    ),
    exclusion(
        "harness_mcp_transport",
        "crates/rsid/src/session/harness/mcp/stdio.rs",
        "StdioMcpClient::connect_in",
        AllowedExclusionOperation::UtilityCliSpawn,
        "server_command",
    ),
    exclusion(
        "integration_git_reference_transaction",
        "crates/rsid-ops/src/integration/git.rs",
        "run_reference_transaction",
        AllowedExclusionOperation::UtilityCliSpawn,
        "command_with_config",
    ),
    exclusion(
        "bounded_process_capture",
        "crates/rsid-core/src/process_control.rs",
        "capture_bounded_with_stdin",
        AllowedExclusionOperation::UtilityCliSpawn,
        "command",
    ),
    exclusion(
        "bounded_scope_command",
        "crates/rsid-core/src/process_control.rs",
        "run_bounded_scope_command",
        AllowedExclusionOperation::UtilityCliSpawn,
        "command",
    ),
    exclusion(
        "system_user_manager_main_pid",
        "crates/rsid-core/src/user_manager_identity.rs",
        "query_system_user_manager_main_pid",
        AllowedExclusionOperation::UtilityCliSpawn,
        "SYSTEMCTL",
    ),
    exclusion(
        "sandbox_git_worker_exec_probe",
        "crates/rsid-core/src/sandbox_git/worker_exec.rs",
        "run_probe_reading",
        AllowedExclusionOperation::UtilityCliSpawn,
        "probe",
    ),
    exclusion(
        "git_worker_identity_probe",
        "crates/rsid-core/src/git_worker_identity.rs",
        "exit_code_within",
        AllowedExclusionOperation::UtilityCliSpawn,
        "command",
    ),
    // #1655: run_bounded_process delegates to run_with_pack_pipe where the single git spawn lives.
    exclusion(
        "sandbox_git_bounded_process",
        "crates/rsid-store/src/sandbox/git_worktree.rs",
        "run_with_pack_pipe",
        AllowedExclusionOperation::UtilityCliSpawn,
        "command",
    ),
    // #936: zero-argument `.spawn()` calls on receivers not named
    // command/cmd/child, discovered once every such call counts.
    exclusion(
        "cold_compact_helper",
        "crates/rsid-ops/src/cold_compact.rs",
        "compact_before_exit",
        AllowedExclusionOperation::UtilityCliSpawn,
        "helper_command",
    ),
    exclusion(
        "rolling_land_publish_push",
        "crates/rsi-lander/src/bin/rsi-rolling-land.rs",
        "publish_oid",
        AllowedExclusionOperation::UtilityCliSpawn,
        "remote_git_command",
    ),
    exclusion(
        "rolling_land_remote_gate_ssh",
        "crates/rsi-lander/src/bin/rsi-rolling-land/remote_gate.rs",
        "ssh_script",
        AllowedExclusionOperation::UtilityCliSpawn,
        "ssh",
    ),
    // The harness exec tool's shell. #947: its imported constructor
    // `scoped_shell_command` (tools/shell.rs) is read as a called proof.
    exclusion(
        "harness_exec_shell",
        "crates/rsid-providers/src/harness_tools/exec.rs",
        "ProcessRegistry::start",
        AllowedExclusionOperation::UtilityCliSpawn,
        "scoped_shell_command",
    ),
    exclusion(
        "manager_ledger_git",
        "crates/rsid-jobs/src/manager_ledger_git.rs",
        "run_reach",
        AllowedExclusionOperation::UtilityCliSpawn,
        "git",
    ),
    exclusion(
        "scratch_reclaim_git_proof",
        "crates/rsid-jobs/src/agent_scratch_reclaim/gitproof.rs",
        "git_output",
        AllowedExclusionOperation::UtilityCliSpawn,
        "git",
    ),
    exclusion(
        "repo_maintenance_git",
        "crates/rsid-ops/src/repo_maintenance.rs",
        "run_git",
        AllowedExclusionOperation::UtilityCliSpawn,
        "git",
    ),
    exclusion(
        "provider_login_status_probe",
        "crates/rsid-ops/src/provider_login.rs",
        "run_contained",
        AllowedExclusionOperation::UtilityCliSpawn,
        "command",
    ),
    // #7713: the bounded `codex app-server` `account/read {"refreshToken":true}` login refresh; no model turn.
    exclusion(
        "codex_login_refresh",
        "crates/rsid-providers/src/worker_isolation/codex_login_refresh.rs",
        "run_app_server_refresh",
        AllowedExclusionOperation::UtilityCliSpawn,
        "command",
    ),
    // #5532: the bounded `sccache --stop-server` of the cache-cap handover.
    exclusion(
        "sccache_cap_stop_server",
        "crates/rsid-ops/src/sccache_cap.rs",
        "run_bounded",
        AllowedExclusionOperation::UtilityCliSpawn,
        "try_wait",
    ),
    // #1655: confined local turn-policy subprocess (SHA-256-verified image, wiped env, no model CLI).
    exclusion(
        "seed_policy_turn_runner",
        concat!("crates/rs", "id-ops/src/seed_policy_runner.rs"),
        "execute_prepared",
        AllowedExclusionOperation::UtilityCliSpawn,
        "prepared",
    ),
    exclusion(
        "topology_cargo_catalog",
        "crates/rsid-topology/src/topology/catalog.rs",
        "run_bounded",
        AllowedExclusionOperation::UtilityCliSpawn,
        "invocations",
    ),
    exclusion(
        "topology_test_guard",
        "crates/rsid-topology/src/topology/catalog.rs",
        "locate_test_guard",
        AllowedExclusionOperation::UtilityCliSpawn,
        "scripts/repo-guard",
    ),
    exclusion(
        "topology_custody_git",
        "crates/rsid-topology/src/topology/custody.rs",
        "git_with_stdin",
        AllowedExclusionOperation::UtilityCliSpawn,
        "git",
    ),
    // #8172: the deadline- and output-bounded git of a preservation snapshot; no model turn.
    exclusion(
        "topology_custody_git_bounded",
        "crates/rsid-topology/src/topology/custody.rs",
        "git_bounded",
        AllowedExclusionOperation::UtilityCliSpawn,
        "git_command",
    ),
    exclusion(
        "claude_catalog",
        "crates/rsid-providers/src/claude.rs",
        "ClaudeClient::discover_models",
        AllowedExclusionOperation::CatalogOnly,
        "probe_cli_model_catalog",
    ),
    exclusion(
        "codex_catalog",
        "crates/rsid-providers/src/codex.rs",
        "CodexClient::discover_models",
        AllowedExclusionOperation::CatalogOnly,
        "discover_models_with_reason",
    ),
    exclusion(
        "codex_config_read",
        "crates/rsid-providers/src/codex.rs",
        "probe_codex_configured_context_window",
        AllowedExclusionOperation::TransportSpawn,
        "app-server",
    ),
    exclusion(
        "codex_live_catalog",
        "crates/rsid-providers/src/codex_live_catalog.rs",
        "probe_app_server",
        AllowedExclusionOperation::TransportSpawn,
        "app-server",
    ),
    exclusion(
        "provider_contract_codex_hooks",
        "crates/rsid-providers/src/provider_contract.rs",
        "CliContractRunner::codex_hooks",
        AllowedExclusionOperation::TransportSpawn,
        "app-server",
    ),
    exclusion(
        "antigravity_catalog",
        "crates/rsid-providers/src/agy.rs",
        "AgyClient::discover_models",
        AllowedExclusionOperation::CatalogOnly,
        "models",
    ),
    // #7473: the agy CLI flag probe (`agy --help`, a local usage print).
    exclusion(
        "antigravity_cli_flag_probe",
        "crates/rsid-providers/src/agy.rs",
        "probe_cli_help",
        AllowedExclusionOperation::UtilityCliSpawn,
        "--help",
    ),
    exclusion(
        "openai_catalog_get",
        "crates/rsid-providers/src/openai.rs",
        "OpenAiClient::discover_models",
        AllowedExclusionOperation::HttpGetProbe,
        "models",
    ),
    exclusion(
        "openai_availability_probe",
        "crates/rsid-providers/src/openai.rs",
        "OpenAiClient::is_local_available",
        AllowedExclusionOperation::NetworkProbe,
        "127.0.0.1:11434",
    ),
    // #922: provider status asks whether Ollama's default loopback port
    // accepts a connect; nothing is written to the socket.
    exclusion(
        "provider_status_local_model_probe",
        "crates/rsid-ops/src/provider_status.rs",
        "probe_local_model",
        AllowedExclusionOperation::NetworkProbe,
        "127.0.0.1:11434",
    ),
    // #922: the helper-endpoint breaker asks whether anything listens on a
    // loopback port (IPv4 then IPv6 LOCALHOST); nothing is written.
    exclusion(
        "helper_endpoint_listen_probe",
        "crates/rsid-jobs/src/helper_endpoint_breaker.rs",
        "listening",
        AllowedExclusionOperation::NetworkProbe,
        "LOCALHOST",
    ),
    exclusion(
        "legacy_worker_cache_socket_probe",
        "crates/rsid-jobs/src/agent_scratch_reclaim/legacy_worker_cache.rs",
        "socket_in_use",
        AllowedExclusionOperation::NetworkProbe,
        "/proc/self/fd",
    ),
    exclusion(
        "embedding_ollama_probe",
        "crates/rsid-ops/src/memory/embedding/mod.rs",
        "probe_ollama",
        AllowedExclusionOperation::HttpGetProbe,
        "/api/tags",
    ),
    exclusion(
        "native_ollama_generate",
        "crates/rsid-jobs/src/ollama_client.rs",
        "generate",
        AllowedExclusionOperation::LoopbackModelPost,
        "ollama_url",
    ),
    exclusion(
        "native_ollama_stream",
        "crates/rsid-jobs/src/ollama_client.rs",
        "generate_stream",
        AllowedExclusionOperation::LoopbackModelPost,
        "ollama_url",
    ),
    exclusion(
        "native_ollama_warmup",
        "crates/rsid-jobs/src/ollama_client.rs",
        "warmup",
        AllowedExclusionOperation::LoopbackModelPost,
        "ollama_url",
    ),
    exclusion(
        "web_search_serper_post",
        "crates/rsid-providers/src/harness_tools/web_search/serper.rs",
        "SerperBackend::post_search",
        AllowedExclusionOperation::NonModelHttpPost,
        "SERPER_SEARCH_URL",
    ),
    exclusion(
        "web_search_exa_post",
        "crates/rsid-providers/src/harness_tools/web_search/exa.rs",
        "ExaBackend::post_search",
        AllowedExclusionOperation::NonModelHttpPost,
        "EXA_SEARCH_URL",
    ),
    exclusion(
        "harness_egress_vetted_post",
        "crates/rsid-providers/src/harness_api/egress.rs",
        "EgressFetcher::send_vetted",
        AllowedExclusionOperation::EgressVettedHttpPost,
        "vet",
    ),
    exclusion(
        "vault_credential_probe",
        "crates/rsid-config/src/vault/check.rs",
        "HttpCredentialProbe::probe",
        AllowedExclusionOperation::CredentialHttpProbe,
        "BEDROCK_DEFAULT_MODEL",
    ),
    exclusion(
        "bedrock_setup_probe",
        "crates/rsid-config/src/bedrock_setup.rs",
        "HttpBedrockInvokeProbe::invoke",
        AllowedExclusionOperation::BedrockSetupHttpProbe,
        "runtime_invoke_url",
    ),
];

const fn boundary(
    id: &'static str,
    path: &'static str,
    item: &'static str,
    capability_type: &'static str,
    capability_ident: &'static str,
    primitive_kind: PrimitiveKind,
    consumption: CapabilityConsumption,
    runtime_route: RuntimeExecutionRoute,
) -> ExecutionBoundaryContract {
    ExecutionBoundaryContract {
        id,
        path,
        item,
        capability_type,
        capability_ident,
        primitive_kind,
        consumption,
        runtime_route,
        occurrences: 1,
    }
}

pub fn purpose_allows_runtime_route(
    purpose: ModelInvocationPurpose,
    runtime_route: RuntimeExecutionRoute,
) -> bool {
    let ExecutionRoute::Boundaries(ids) = execution_route(purpose) else {
        return false;
    };
    ids.iter().any(|id| {
        EXECUTION_BOUNDARIES
            .iter()
            .any(|contract| contract.id == *id && contract.runtime_route == runtime_route)
    })
}

const fn exclusion(
    id: &'static str,
    path: &'static str,
    item: &'static str,
    allowed_operation: AllowedExclusionOperation,
    proof_ident: &'static str,
) -> NonInvocationContract {
    NonInvocationContract {
        id,
        path,
        item,
        allowed_operation,
        proof_ident,
        occurrences: 1,
    }
}

/// #6412: background purposes a session's own admitted foreground run carries.
///
/// A paid background purpose stays denied in Normal mode unless its registry
/// row enables it by default. The one exception is a purpose listed here,
/// admitted when its parent invocation is an admitted foreground invocation
/// of the same session (the Harness summary is admitted by the same control,
/// on the same route, under the same run root as the session's turns), so the
/// summary runs wherever that session's turns run (#6245 limited it to a
/// cheap-route allowlist, which left every other OpenRouter reviewer to
/// truncate into `compaction_livelock`). It stays inside the session's caps:
/// the circuit, usage-budget and OpenRouter spend-cap checks still apply.
/// Every other mode keeps its denial (pause-background, deny-paid,
/// local-only, stop-all).
pub const TURN_BOUND_BACKGROUND_PURPOSES: &[ModelInvocationPurpose] =
    &[ModelInvocationPurpose::SessionHarnessCompaction];

/// Closed source registry lookup.
///
/// The exhaustive match makes a newly added purpose a compile error until it
/// receives a row. The fixed-size array makes a row addition/removal a compile
/// error, and the identity test below catches accidental index reuse.
pub const fn entry(purpose: ModelInvocationPurpose) -> &'static RegistryEntry {
    match purpose {
        ModelInvocationPurpose::SessionLaunchFresh => &REGISTRY[0],
        ModelInvocationPurpose::SessionContinueResume => &REGISTRY[1],
        ModelInvocationPurpose::SessionRetryAuto => &REGISTRY[2],
        ModelInvocationPurpose::SessionRotateChild => &REGISTRY[3],
        ModelInvocationPurpose::SessionHarnessTurn => &REGISTRY[4],
        ModelInvocationPurpose::SessionHarnessCompaction => &REGISTRY[5],
        ModelInvocationPurpose::SessionCodexAppServerTurn => &REGISTRY[6],
        ModelInvocationPurpose::SessionOpenAiCompatibleTurn => &REGISTRY[7],
        ModelInvocationPurpose::AgentSpawnChild => &REGISTRY[8],
        ModelInvocationPurpose::WorkflowGraphNode => &REGISTRY[9],
        ModelInvocationPurpose::RetiredRecursiveLiveTask => &RETIRED_RECURSIVE_LIVE_TASK,
        ModelInvocationPurpose::ScheduledFresh => &REGISTRY[10],
        ModelInvocationPurpose::AgentScheduleWakeFresh => &REGISTRY[11],
        ModelInvocationPurpose::ScheduledResumeWatch => &REGISTRY[12],
        ModelInvocationPurpose::IssueTrackerDispatch => &REGISTRY[13],
        ModelInvocationPurpose::PromptCompile => &REGISTRY[14],
        ModelInvocationPurpose::TextGenerateRpc => &REGISTRY[15],
        ModelInvocationPurpose::SessionTitle => &REGISTRY[16],
        ModelInvocationPurpose::SessionSummary => &REGISTRY[17],
        ModelInvocationPurpose::MemoryObservationExtract => &REGISTRY[18],
        ModelInvocationPurpose::MemoryEmbeddingIndex => &REGISTRY[19],
        ModelInvocationPurpose::DreamConsolidation => &REGISTRY[20],
        ModelInvocationPurpose::StallClassifier => &REGISTRY[21],
        ModelInvocationPurpose::DialecticQuery => &REGISTRY[22],
        ModelInvocationPurpose::ModelDiscoveryClaudeProbe => &REGISTRY[23],
        ModelInvocationPurpose::AgentReserveSuccessor => &REGISTRY[24],
        ModelInvocationPurpose::RetiredQueueDeferredModelTask => &REGISTRY[25],
        ModelInvocationPurpose::BenchReplaySample => &REGISTRY[26],
        ModelInvocationPurpose::DecisionQuestion => &REGISTRY[27],
        ModelInvocationPurpose::AgentConsult => &REGISTRY[28],
        ModelInvocationPurpose::WorkflowChainIteration => &REGISTRY[29],
    }
}

const MODE_LIFT_HINT: &str = "set the mode to normal with UpdateModelControlPolicy to lift it";

pub fn enforce_mode(
    mode: ModelControlMode,
    foreground: InvocationForeground,
    paid_capable: bool,
    background_paid_enabled_by_default: bool,
    is_local: bool,
    purpose: rsi_common::model_control::ModelInvocationPurpose,
) -> Result<()> {
    match mode {
        ModelControlMode::Normal => {
            if foreground == InvocationForeground::Background
                && paid_capable
                && !is_local
                && !background_paid_enabled_by_default
            {
                return Err(DaemonError::PolicyDenied(format!(
                    "paid background model work is not enabled for {purpose} in model_control_mode normal: save a model pick for its role in Settings to authorize it"
                )));
            }
        }
        ModelControlMode::PauseBackground => {
            if foreground == InvocationForeground::Background {
                return Err(DaemonError::PolicyDenied(format!(
                    "background model work is paused for {purpose} by model_control_mode pause_background; {MODE_LIFT_HINT}"
                )));
            }
        }
        ModelControlMode::DenyPaid => {
            if paid_capable && !is_local {
                return Err(DaemonError::PolicyDenied(format!(
                    "paid model work is disabled for {purpose} by model_control_mode deny_paid; {MODE_LIFT_HINT}"
                )));
            }
        }
        ModelControlMode::LocalOnly => {
            if !is_local {
                return Err(DaemonError::PolicyDenied(format!(
                    "only local model work is allowed for {purpose} by model_control_mode local_only; {MODE_LIFT_HINT}"
                )));
            }
        }
        ModelControlMode::StopAll => {
            return Err(DaemonError::PolicyDenied(format!(
                "all model work is stopped for {purpose} by model_control_mode stop_all; {MODE_LIFT_HINT}"
            )));
        }
    }
    Ok(())
}

pub const fn lookup(purpose: ModelInvocationPurpose) -> Option<&'static RegistryEntry> {
    match purpose {
        ModelInvocationPurpose::WorkflowChainIteration
        | ModelInvocationPurpose::RetiredRecursiveLiveTask => None,
        _ => Some(entry(purpose)),
    }
}

pub fn render_markdown_table() -> String {
    let mut out = String::from(
        "| Purpose ID | Trigger | Owner | Foreground/background | Provider/model resolution | Effort | Authentication/billing path | Current entry point | Backend(s) | Paid risk | Current guard | Budget / attribution target | Concurrency | Cancellation | Persistence/restart | Observability | Current budget enforcement | Dedup / retry | Required admission hook | Accounting hook | Emergency control |\n| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |\n",
    );
    for entry in REGISTRY {
        let row = format!(
            "| `{}` | {} | {} | {} | {} | {} | {} | `{}` | {} | `{}` | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
            entry.doc_purpose(),
            entry.trigger,
            entry.owner,
            match entry.foreground {
                InvocationForeground::Foreground => "foreground",
                InvocationForeground::Background => "background",
            },
            entry.provider_model_resolution,
            entry.effort,
            entry.auth_billing_path,
            entry.current_entry_point,
            entry.backends,
            match entry.paid_risk {
                PaidRisk::PaidCapable => "paid-capable",
                PaidRisk::LocalOnly => "local-only",
                PaidRisk::CatalogOnly => "catalog-only",
                PaidRisk::NonInvocation => "non-invocation",
            },
            entry.current_guard,
            entry.budget_attribution_target,
            entry.concurrency,
            entry.cancellation,
            entry.persistence_restart,
            entry.observability,
            entry.current_budget_enforcement,
            entry.dedup_retry,
            entry.required_admission_hook,
            entry.accounting_hook,
            entry.emergency_control,
        );
        out.push_str(&row);
    }
    out
}

/// Hub #7015: what one exclusion row's shared spawn also starts, where its
/// operation's generic text alone would misdescribe a caller. The validator
/// reads the registered item, not its callers, so a caller that runs a model
/// executable through a shared utility spawn is named here, with the bound
/// that keeps it from making a model request. Rendered after the row's text.
pub const NON_INVOCATION_NOTES: &[(&str, &str)] = &[
    (
        "bounded_process_capture",
        "This spawn also runs the Antigravity operator-login refresh (`AgyRefreshRunner::run`, \
         #8895): the operator's own `agy`, a model executable, run only as `agy models`, a catalog \
         listing that starts no conversation and makes no model request, in an empty \
         daemon-private directory with `AGY_CLI_DISABLE_AUTO_UPDATE=1`.",
    ),
    (
        "provider_login_status_probe",
        "This spawn also runs the operator-login refresh (`run_claude_login_refresh`, hub #6928): \
     the operator's own `claude`, a model executable, on `-p /cost`, a local command that \
     makes no model turn. Its environment drops every inherited token, endpoint and \
     provider-route variable and points `ANTHROPIC_BASE_URL` at `https://127.0.0.1:0`, so \
     a model request cannot leave the host (hub #7015).",
    ),
    (
        "antigravity_cli_flag_probe",
        "The spawned binary is the resolved `agy`, a model executable, run only as `agy --help`: \
         a local usage print that starts no conversation and makes no model request (#7473).",
    ),
    (
        "harness_egress_vetted_post",
        "The URL is operator-configured (a remote MCP server) or named by that server (its \
         sign-in endpoints), so no source literal can prove it. The proof is the item instead: \
         this kind is admitted at `EgressFetcher::send_vetted` only, which must call `vet` once, \
         build its client with `redirect(Policy::none())`, `no_proxy()` and `resolve_to_addrs`, \
         and send once. `EgressFetcher::open` adds https-only and refuses every 3xx answer, so a \
         request header never reaches a second address (hub #7522).",
    ),
];

pub fn render_exclusion_markdown_table() -> String {
    let mut out = String::from(
        "| Contract ID | Source item | Structurally allowed operation |\n| --- | --- | --- |\n",
    );
    for contract in NON_INVOCATIONS {
        let note = NON_INVOCATION_NOTES
            .iter()
            .find(|(id, _)| *id == contract.id)
            .map(|(_, note)| format!(" {note}"))
            .unwrap_or_default();
        out.push_str(&format!(
            "| `{}` | `{}` | {} Proof identity: `{}`.{note} |\n",
            contract.id,
            contract.item,
            contract.allowed_operation.description(),
            contract.proof_ident,
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    const PURPOSES: &[ModelInvocationPurpose] = &[
        ModelInvocationPurpose::SessionLaunchFresh,
        ModelInvocationPurpose::SessionContinueResume,
        ModelInvocationPurpose::SessionRetryAuto,
        ModelInvocationPurpose::SessionRotateChild,
        ModelInvocationPurpose::SessionHarnessTurn,
        ModelInvocationPurpose::SessionHarnessCompaction,
        ModelInvocationPurpose::SessionCodexAppServerTurn,
        ModelInvocationPurpose::SessionOpenAiCompatibleTurn,
        ModelInvocationPurpose::AgentSpawnChild,
        ModelInvocationPurpose::WorkflowGraphNode,
        ModelInvocationPurpose::ScheduledFresh,
        ModelInvocationPurpose::AgentScheduleWakeFresh,
        ModelInvocationPurpose::ScheduledResumeWatch,
        ModelInvocationPurpose::IssueTrackerDispatch,
        ModelInvocationPurpose::PromptCompile,
        ModelInvocationPurpose::TextGenerateRpc,
        ModelInvocationPurpose::SessionTitle,
        ModelInvocationPurpose::SessionSummary,
        ModelInvocationPurpose::MemoryObservationExtract,
        ModelInvocationPurpose::MemoryEmbeddingIndex,
        ModelInvocationPurpose::DreamConsolidation,
        ModelInvocationPurpose::StallClassifier,
        ModelInvocationPurpose::DialecticQuery,
        ModelInvocationPurpose::ModelDiscoveryClaudeProbe,
        ModelInvocationPurpose::AgentReserveSuccessor,
        ModelInvocationPurpose::RetiredQueueDeferredModelTask,
        ModelInvocationPurpose::BenchReplaySample,
        ModelInvocationPurpose::DecisionQuestion,
        ModelInvocationPurpose::AgentConsult,
        ModelInvocationPurpose::WorkflowChainIteration,
    ];

    #[test]
    fn retired_recursive_live_task_keeps_its_wire_value_without_execution() {
        let purpose =
            serde_json::from_str::<ModelInvocationPurpose>(r#""recursive.live.task""#).unwrap();
        assert_eq!(purpose, ModelInvocationPurpose::RetiredRecursiveLiveTask);
        assert_eq!(
            serde_json::to_string(&purpose).unwrap(),
            r#""recursive.live.task""#
        );
        assert!(lookup(purpose).is_none());
        assert!(matches!(
            execution_route(purpose),
            ExecutionRoute::Boundaries([])
        ));
    }

    #[test]
    fn registry_rows_are_total_unique_and_identity_mapped() {
        assert_eq!(REGISTRY.len(), PURPOSES.len(), "no default/sentinel rows");
        let rows = REGISTRY
            .iter()
            .map(|row| row.purpose)
            .collect::<HashSet<_>>();
        assert_eq!(
            rows.len(),
            REGISTRY.len(),
            "registry purpose rows must be unique"
        );
        for purpose in PURPOSES {
            assert_eq!(entry(*purpose).purpose, *purpose);
        }
        let retired =
            serde_json::from_str::<ModelInvocationPurpose>(r#""queue.deferred_model_task""#)
                .unwrap();
        assert_eq!(
            retired,
            ModelInvocationPurpose::RetiredQueueDeferredModelTask
        );
        assert_eq!(REGISTRY[25].purpose, retired);
        assert!(matches!(execution_route(retired), ExecutionRoute::Retired));
    }

    /// Hub #7015: every exclusion note names one registered row, and the
    /// generated table names the operator-login refresh run on the row of
    /// the spawn it shares.
    #[test]
    fn exclusion_notes_name_registered_rows_and_the_login_refresh_run() {
        for (id, _) in NON_INVOCATION_NOTES {
            assert_eq!(
                NON_INVOCATIONS
                    .iter()
                    .filter(|contract| contract.id == *id)
                    .count(),
                1,
                "{id}"
            );
        }
        let table = render_exclusion_markdown_table();
        let row = table
            .lines()
            .find(|line| line.starts_with("| `provider_login_status_probe` |"))
            .expect("the status probe row");
        for expected in [
            "`run_claude_login_refresh`",
            "`-p /cost`",
            "`ANTHROPIC_BASE_URL` at `https://127.0.0.1:0`",
        ] {
            assert!(row.contains(expected), "{expected}: {row}");
        }
    }

    #[test]
    fn default_enabled_paid_background_purposes_have_controlled_admission() {
        let enabled: Vec<_> = REGISTRY
            .iter()
            .filter(|entry| {
                entry.foreground == InvocationForeground::Background
                    && entry.paid_risk == PaidRisk::PaidCapable
                    && entry.background_paid_enabled_by_default
            })
            .map(|entry| entry.purpose)
            .collect();
        assert_eq!(
            enabled,
            vec![
                ModelInvocationPurpose::WorkflowGraphNode,
                ModelInvocationPurpose::ScheduledFresh,
                ModelInvocationPurpose::AgentScheduleWakeFresh,
                ModelInvocationPurpose::AgentConsult,
            ]
        );
    }

    /// #6412: the turn-bound allowance names exactly the Harness summary, a
    /// background row that is not enabled by default.
    #[test]
    fn the_turn_bound_allowance_covers_only_the_harness_summary() {
        let compaction = ModelInvocationPurpose::SessionHarnessCompaction;
        assert_eq!(TURN_BOUND_BACKGROUND_PURPOSES, &[compaction]);
        let row = entry(compaction);
        assert_eq!(row.foreground, InvocationForeground::Background);
        assert!(!row.background_paid_enabled_by_default);
    }
}

const fn row(
    purpose: ModelInvocationPurpose,
    kind: ModelInvocationKind,
    foreground: InvocationForeground,
    paid_risk: PaidRisk,
    trigger: &'static str,
    owner: &'static str,
    provider_model_resolution: &'static str,
    effort: &'static str,
    auth_billing_path: &'static str,
    current_entry_point: &'static str,
    backends: &'static str,
    current_guard: &'static str,
    budget_attribution_target: &'static str,
    concurrency: &'static str,
    cancellation: &'static str,
    persistence_restart: &'static str,
    observability: &'static str,
    current_budget_enforcement: &'static str,
    dedup_retry: &'static str,
    required_admission_hook: &'static str,
    accounting_hook: &'static str,
    emergency_control: &'static str,
    background_paid_enabled_by_default: bool,
) -> RegistryEntry {
    RegistryEntry {
        purpose,
        kind,
        foreground,
        paid_risk,
        trigger,
        owner,
        provider_model_resolution,
        effort,
        auth_billing_path,
        current_entry_point,
        backends,
        current_guard,
        budget_attribution_target,
        concurrency,
        cancellation,
        persistence_restart,
        observability,
        current_budget_enforcement,
        dedup_retry,
        required_admission_hook,
        accounting_hook,
        emergency_control,
        background_paid_enabled_by_default,
    }
}
