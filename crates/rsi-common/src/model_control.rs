use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ModelInvocationPurpose {
    #[serde(rename = "session.launch.fresh")]
    SessionLaunchFresh,
    #[serde(rename = "session.continue.resume")]
    SessionContinueResume,
    #[serde(rename = "session.retry.auto")]
    SessionRetryAuto,
    #[serde(rename = "session.rotate.child")]
    SessionRotateChild,
    #[serde(rename = "session.harness.turn")]
    SessionHarnessTurn,
    #[serde(rename = "session.harness.compaction")]
    SessionHarnessCompaction,
    #[serde(rename = "session.codex_app_server.turn")]
    SessionCodexAppServerTurn,
    #[serde(rename = "session.openai_compatible.turn")]
    SessionOpenAiCompatibleTurn,
    #[serde(rename = "agent.spawn_child")]
    AgentSpawnChild,
    #[serde(rename = "agent.reserve_successor")]
    AgentReserveSuccessor,
    #[serde(rename = "workflow.graph.node")]
    WorkflowGraphNode,
    #[serde(rename = "workflow.chain.iteration")]
    WorkflowChainIteration,
    #[serde(rename = "recursive.live.task")]
    RetiredRecursiveLiveTask,
    #[serde(rename = "scheduled.fresh")]
    ScheduledFresh,
    #[serde(rename = "agent.schedule_wake.fresh")]
    AgentScheduleWakeFresh,
    #[serde(rename = "scheduled.resume.watch")]
    ScheduledResumeWatch,
    #[serde(rename = "issue_tracker.dispatch")]
    IssueTrackerDispatch,
    #[serde(rename = "prompt.compile")]
    PromptCompile,
    #[serde(rename = "text.generate.rpc")]
    TextGenerateRpc,
    #[serde(rename = "session.title")]
    SessionTitle,
    #[serde(rename = "session.summary")]
    SessionSummary,
    #[serde(rename = "memory.observation.extract")]
    MemoryObservationExtract,
    #[serde(rename = "memory.embedding.index")]
    MemoryEmbeddingIndex,
    #[serde(rename = "dream.consolidation")]
    DreamConsolidation,
    #[serde(rename = "stall.classifier")]
    StallClassifier,
    #[serde(rename = "dialectic.query")]
    DialecticQuery,
    #[serde(rename = "model.discovery.claude_probe")]
    ModelDiscoveryClaudeProbe,
    #[serde(rename = "queue.deferred_model_task")]
    RetiredQueueDeferredModelTask,
    /// #7286: one replay-lab sample, re-asked on a bench run's adapter socket.
    #[serde(rename = "bench.replay.sample")]
    BenchReplaySample,
    #[serde(rename = "decision.question")]
    DecisionQuestion,
    #[serde(rename = "agent.consult")]
    AgentConsult,
}

impl ModelInvocationPurpose {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SessionLaunchFresh => "session.launch.fresh",
            Self::SessionContinueResume => "session.continue.resume",
            Self::SessionRetryAuto => "session.retry.auto",
            Self::SessionRotateChild => "session.rotate.child",
            Self::SessionHarnessTurn => "session.harness.turn",
            Self::SessionHarnessCompaction => "session.harness.compaction",
            Self::SessionCodexAppServerTurn => "session.codex_app_server.turn",
            Self::SessionOpenAiCompatibleTurn => "session.openai_compatible.turn",
            Self::AgentSpawnChild => "agent.spawn_child",
            Self::AgentReserveSuccessor => "agent.reserve_successor",
            Self::WorkflowChainIteration => "workflow.chain.iteration",
            Self::WorkflowGraphNode => "workflow.graph.node",
            Self::RetiredRecursiveLiveTask => "recursive.live.task",
            Self::ScheduledFresh => "scheduled.fresh",
            Self::AgentScheduleWakeFresh => "agent.schedule_wake.fresh",
            Self::ScheduledResumeWatch => "scheduled.resume.watch",
            Self::IssueTrackerDispatch => "issue_tracker.dispatch",
            Self::PromptCompile => "prompt.compile",
            Self::TextGenerateRpc => "text.generate.rpc",
            Self::SessionTitle => "session.title",
            Self::SessionSummary => "session.summary",
            Self::MemoryObservationExtract => "memory.observation.extract",
            Self::MemoryEmbeddingIndex => "memory.embedding.index",
            Self::DreamConsolidation => "dream.consolidation",
            Self::StallClassifier => "stall.classifier",
            Self::DialecticQuery => "dialectic.query",
            Self::ModelDiscoveryClaudeProbe => "model.discovery.claude_probe",
            Self::RetiredQueueDeferredModelTask => "queue.deferred_model_task",
            Self::AgentConsult => "agent.consult",
            Self::BenchReplaySample => "bench.replay.sample",
            Self::DecisionQuestion => "decision.question",
        }
    }
}

/// Background helper purposes: short in-daemon side calls (title refinement,
/// summaries, memory extraction/embedding, consolidation, classifiers) that
/// never own a session slot. They must not count against, or be refused by,
/// the manager's lead concurrency cap (#940): a failed helper whose
/// settlement is contended cannot starve real leads of spawn capacity.
pub const BACKGROUND_HELPER_PURPOSES: [ModelInvocationPurpose; 7] = [
    ModelInvocationPurpose::SessionTitle,
    ModelInvocationPurpose::SessionSummary,
    ModelInvocationPurpose::MemoryObservationExtract,
    ModelInvocationPurpose::MemoryEmbeddingIndex,
    ModelInvocationPurpose::DreamConsolidation,
    ModelInvocationPurpose::StallClassifier,
    ModelInvocationPurpose::DialecticQuery,
];

impl ModelInvocationPurpose {
    /// True for a background helper purpose exempt from the lead cohort cap.
    pub fn is_background_helper(self) -> bool {
        BACKGROUND_HELPER_PURPOSES.contains(&self)
    }

    /// JSON array of the helper purpose names, bound as SQL data in
    /// `purpose IN (SELECT value FROM json_each(?N))` so every statement stays
    /// a static literal the protected-DML audit can prove.
    pub fn background_helper_json_array() -> String {
        serde_json::to_string(
            &BACKGROUND_HELPER_PURPOSES
                .iter()
                .map(|purpose| purpose.as_str())
                .collect::<Vec<_>>(),
        )
        .expect("purpose names serialize")
    }
}

impl std::fmt::Display for ModelInvocationPurpose {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelInvocationKind {
    SessionLifecycle,
    Orchestration,
    DirectText,
    Background,
    Embedding,
    Discovery,
    Queue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InvocationForeground {
    Foreground,
    Background,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaidRisk {
    PaidCapable,
    LocalOnly,
    CatalogOnly,
    NonInvocation,
}

impl PaidRisk {
    pub const fn is_non_invocation(self) -> bool {
        matches!(self, Self::CatalogOnly | Self::NonInvocation)
    }

    pub const fn is_paid_capable(self) -> bool {
        matches!(self, Self::PaidCapable)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelControlMode {
    Normal,
    PauseBackground,
    DenyPaid,
    LocalOnly,
    StopAll,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdmissionStatus {
    Admitted,
    Denied,
    Duplicate,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelInvocationStatus {
    Running,
    CancellationRequested,
    Completed,
    Failed,
    Cancelled,
    Denied,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelUsageConfidence {
    Measured,
    Estimated,
    Partial,
    Stale,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelTier {
    Local,
    Standard,
    Premium,
}

pub fn classify_model_tier(
    provider: Option<&str>,
    backend: Option<&str>,
    model: Option<&str>,
) -> ModelTier {
    let provider = provider.unwrap_or_default().to_ascii_lowercase();
    let backend = backend.unwrap_or_default().to_ascii_lowercase();
    let model = model.unwrap_or_default().to_ascii_lowercase();
    if provider == "local" || backend == "local" || backend == "ollama" {
        return ModelTier::Local;
    }
    if provider.is_empty()
        && backend.is_empty()
        && (model.starts_with("qwen") || model.starts_with("llama"))
    {
        return ModelTier::Local;
    }
    let routed = model.rsplit('/').next().unwrap_or(&model);
    if routed.starts_with("gpt-5")
        || routed.starts_with("gpt-6")
        || routed.starts_with("claude-opus")
        || routed.starts_with("claude-sonnet")
        || routed.starts_with("gemini-")
    {
        return ModelTier::Premium;
    }
    ModelTier::Standard
}

/// #8701: the tier admission classifies a launch as (provider and backend both the provider's launch label); reviewer ranking orders by it too.
#[must_use]
pub fn admission_model_tier(
    provider: crate::types::SessionProvider,
    model: Option<&str>,
) -> ModelTier {
    let label = format!("{provider:?}");
    classify_model_tier(Some(&label), Some(&label), model)
}

/// #8701: a reviewer candidate's order key, Premium before Standard before Local; a stable sort by it keeps grant order within a tier.
#[must_use]
pub fn launch_tier_rank(launch: &crate::harness_manager_v2::ManagerLaunchChoiceV2) -> u8 {
    match admission_model_tier(launch.provider, Some(&launch.model)) {
        ModelTier::Premium => 0,
        ModelTier::Standard => 1,
        ModelTier::Local => 2,
    }
}

/// Canonical spelling for "the operator has declared no orchestration
/// child-effort ceiling", i.e. fall back to the tree root's own effort (the
/// pre-issue-#34 rule).
///
/// Stored as a real `daemon_settings` row value rather than by deleting the
/// row, so the operator surface reuses the generic write-through path
/// unchanged and the row itself documents the deliberate choice instead of
/// looking like the key was never configured.
pub const ORCHESTRATION_MAX_CHILD_EFFORT_UNSET: &str = "unset";

/// Every value the `orchestration_max_child_effort` operator setting accepts,
/// in ascending-ceiling order after the leading "unset" sentinel.
///
/// This lives in `rsi-common` because it is the shared vocabulary of three
/// separate surfaces that must not drift: the daemon's `UpdateDaemonConfig`
/// validator, the daemon's admission-time read path, and the TUI settings
/// cycle row. The TUI cannot see `rsid` internals, so a copy there would be a
/// silent drift hazard.
pub const ORCHESTRATION_MAX_CHILD_EFFORT_CHOICES: &[&str] = &[
    ORCHESTRATION_MAX_CHILD_EFFORT_UNSET,
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "ultra",
];

/// Normalize an operator-supplied orchestration child-effort ceiling to its
/// canonical spelling, or `None` if it names no legal value.
///
/// Whitespace and case are normalized, and the empty string is accepted as a
/// spelling of "unset" so that clearing the field in any surface behaves the
/// way an operator would expect. This is the validator the `UpdateDaemonConfig`
/// write path uses, so a malformed value is rejected at the boundary with a
/// clear error rather than degrading silently later at admission time.
pub fn normalize_orchestration_max_child_effort(raw: &str) -> Option<&'static str> {
    let normalized = raw.trim().to_ascii_lowercase();
    if normalized.is_empty() || normalized == ORCHESTRATION_MAX_CHILD_EFFORT_UNSET {
        return Some(ORCHESTRATION_MAX_CHILD_EFFORT_UNSET);
    }
    ORCHESTRATION_MAX_CHILD_EFFORT_CHOICES
        .iter()
        .find(|choice| **choice == normalized)
        .copied()
}

/// #4456: the top of the ceiling scale. A ceiling there bounds no effort, so
/// it is the only ceiling an effort RSI cannot rank still passes.
pub const EFFORT_CEILING_TOP: &str = "ultra";

/// Rank of an effort level on the shared ceiling scale: `low` 1 .. `max` 5,
/// the level above `max` 6 (Codex `ultra`, Claude `ultracode`), and 0 for a
/// level below `low` (`minimal`, `none`). The ceiling choices rank as the
/// daemon's admission rank does
/// (`orchestration_max_child_effort_choices_match_effort_rank`).
///
/// #4456: `None` for a word RSI does not know. Such an effort is never
/// treated as low: only the top ceiling ([`EFFORT_CEILING_TOP`]) admits it.
#[must_use]
pub fn effort_ceiling_rank(effort: &str) -> Option<u8> {
    match effort {
        "minimal" | "none" => Some(0),
        "low" => Some(1),
        "medium" => Some(2),
        "high" => Some(3),
        "xhigh" => Some(4),
        "max" => Some(5),
        "ultra" | "ultracode" => Some(6),
        _ => None,
    }
}

/// #4509: the levels Claude's `--effort` takes when the CLI has not reported
/// the model's own ladder (the compiled `claude_effort_level` list).
const CLAUDE_PIN_LEVELS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
/// #4509: the levels the Codex CLI takes as `model_reasoning_effort` (Codex,
/// CodexAppServer and Pioneer, which runs only on the Codex CLI).
const CODEX_PIN_LEVELS: &[&str] = &["low", "medium", "high", "xhigh", "max", "ultra"];
/// #4509: the levels every route of these launches carries. OpenRouter and
/// Bedrock run on the Codex CLI or on the Harness loop, whose OpenRouter
/// request sends only these three; Antigravity's `--effort` takes these; the
/// Harness Anthropic adapter maps them to an adaptive effort or a thinking
/// budget.
const SHARED_PIN_LEVELS: &[&str] = &["low", "medium", "high"];

/// #4556: the levels a non-Anthropic Harness model's resolved route carries
/// exactly (empty: the route sends no effort). The route table lives above
/// this crate (`rsid-config` `compatible_table`), so the daemon installs the
/// lookup once at start ([`install_harness_route_effort_source`]); a process
/// that installs none keeps every such route unpinnable (fail closed).
pub type HarnessRouteEffortSource = fn(&str) -> &'static [&'static str];

static HARNESS_ROUTE_EFFORT_SOURCE: std::sync::OnceLock<HarnessRouteEffortSource> =
    std::sync::OnceLock::new();

/// Install the Harness route lookup once per process; a second install is
/// ignored.
pub fn install_harness_route_effort_source(source: HarnessRouteEffortSource) {
    let _ = HARNESS_ROUTE_EFFORT_SOURCE.set(source);
}

/// The installed levels `model`'s Harness route carries, empty when none is
/// installed or the route sends no effort.
#[must_use]
pub fn harness_route_effort_levels(model: &str) -> &'static [&'static str] {
    HARNESS_ROUTE_EFFORT_SOURCE
        .get()
        .map_or(&[], |source| source(model))
}

/// #4509: whether RSI can pin a launch's effort on its provider, so that no
/// provider default or operator configuration can raise it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EffortPinSupport {
    /// The adapter passes a named effort explicitly on every launch (argv,
    /// config override or request parameter). These are the levels RSI may
    /// name for the model, in ladder order.
    Levels(Vec<String>),
    /// The provider's live ladder for the model is empty: the model takes no
    /// effort, so no ceiling applies to it.
    NoEffort,
    /// RSI cannot pin an effort for this provider and model (a Local model, a
    /// Harness route that carries no effort), so a ceiling below the top
    /// cannot be enforced on it.
    Unpinnable,
}

/// #4509: how a launch of `model` on `provider` takes a pinned effort. `live`
/// is the provider's live ladder for the model
/// ([`crate::model_utils::live_effort_ladder`]); when known it is the whole
/// truth, as the launch validation treats it. Otherwise the provider's
/// vocabulary applies, narrowed to the compiled ladder when RSI knows the
/// model. A missing static ladder is never proof of "no effort" (#4511): only
/// an empty live ladder is.
#[must_use]
pub fn effort_pin_support(
    provider: crate::types::SessionProvider,
    model: &str,
    live: Option<&[String]>,
) -> EffortPinSupport {
    use crate::types::SessionProvider as P;
    let model = if provider == P::Harness {
        crate::bedrock_model::anthropic_model_name(model).unwrap_or(model)
    } else {
        model
    };
    // #8816: the suffix of an Antigravity id is the effort agy runs (it refuses `--effort` beside it), so it is the only level a ceiling can pin.
    if provider == P::Antigravity
        && !matches!(live, Some([]))
        && let Some(suffix) = crate::model_utils::antigravity_model_effort(model)
    {
        return EffortPinSupport::Levels(vec![suffix.to_string()]);
    }
    let vocabulary = match provider {
        P::Claude => CLAUDE_PIN_LEVELS,
        P::Codex | P::CodexAppServer | P::Pioneer => CODEX_PIN_LEVELS,
        P::OpenRouter | P::Bedrock | P::Antigravity => SHARED_PIN_LEVELS,
        // The Anthropic adapter carries the effort. #4556: any other Harness
        // route carries what its resolved wire does (the installed route
        // source); a route that sends no effort cannot be bounded, so it
        // stays unpinnable.
        P::Harness if model.starts_with("claude-") => SHARED_PIN_LEVELS,
        P::Harness => match harness_route_effort_levels(model) {
            [] => return EffortPinSupport::Unpinnable,
            levels => levels,
        },
        _ => return EffortPinSupport::Unpinnable,
    };
    let levels: Vec<String> = match live {
        Some([]) => return EffortPinSupport::NoEffort,
        Some(live) => live
            .iter()
            .filter(|level| effort_ceiling_rank(level).is_some())
            .cloned()
            .collect(),
        None => {
            let known = crate::model_utils::known_effort_ladder(model);
            vocabulary
                .iter()
                .filter(|level| known.is_none_or(|ladder| ladder.contains(*level)))
                .map(|level| (*level).to_string())
                .collect()
        }
    };
    if levels.is_empty() {
        EffortPinSupport::Unpinnable
    } else {
        EffortPinSupport::Levels(levels)
    }
}

/// The rank of a ceiling that bounds something: `None` for no ceiling, the
/// top of the scale or a ceiling RSI cannot rank.
fn bounding_ceiling_rank(ceiling: Option<&str>) -> Option<u8> {
    let limit = effort_ceiling_rank(ceiling?)?;
    let top = effort_ceiling_rank(EFFORT_CEILING_TOP).unwrap_or(u8::MAX);
    (limit < top).then_some(limit)
}

/// #4509: the effort RSI pins on a launch that names none, under a ceiling
/// below the top: the model's default when RSI knows it and it is a pinnable
/// level at or below the ceiling, else the highest pinnable level at or below
/// it. RSI then names it on the provider launch, so a provider default or an
/// operator's configured effort can never raise it.
///
/// `None`: nothing to pin (no ceiling, the top ceiling, a model that takes no
/// effort) or nothing RSI can pin, which the ceiling gate refuses.
#[must_use]
pub fn pinned_effort_under_ceiling(
    provider: crate::types::SessionProvider,
    model: &str,
    ceiling: Option<&str>,
    live: Option<&[String]>,
) -> Option<String> {
    let limit = bounding_ceiling_rank(ceiling)?;
    let EffortPinSupport::Levels(levels) = effort_pin_support(provider, model, live) else {
        return None;
    };
    let within = |level: &str| effort_ceiling_rank(level).is_some_and(|rank| rank <= limit);
    if let Some(default) = crate::model_utils::default_effort_level(model)
        && within(default)
        && levels.iter().any(|level| level == default)
    {
        return Some(default.to_string());
    }
    levels
        .iter()
        .filter(|level| within(level))
        .max_by_key(|level| effort_ceiling_rank(level))
        .cloned()
}

/// #4456, #4509: the launch's effort as a refusal names it: the named effort,
/// or what an omitted one would run at.
#[must_use]
pub fn ceiling_effort_label(
    provider: crate::types::SessionProvider,
    model: &str,
    effort: Option<&str>,
) -> String {
    if let Some(effort) = effort {
        return effort.to_string();
    }
    let live = crate::model_utils::live_effort_ladder(provider, model);
    match effort_pin_support(provider, model, live.as_deref()) {
        EffortPinSupport::NoEffort => "default (the model takes no effort)",
        EffortPinSupport::Unpinnable => "default (RSI cannot pin an effort here)",
        EffortPinSupport::Levels(_) => "default (not pinned, chosen by the provider)",
    }
    .to_string()
}

/// #4353: a manager grant's explicit effort ceiling ("Max effort") in its
/// canonical spelling: one of the non-"unset" choices of
/// [`ORCHESTRATION_MAX_CHILD_EFFORT_CHOICES`], else `None`.
#[must_use]
pub fn normalize_grant_max_effort(raw: &str) -> Option<&'static str> {
    normalize_orchestration_max_child_effort(raw)
        .filter(|effort| *effort != ORCHESTRATION_MAX_CHILD_EFFORT_UNSET)
}

/// #4353: whether a launch of `model` on `provider` at `effort` stays at or
/// below `ceiling` (`None`: no ceiling, every effort is within).
///
/// #4456: fail closed. An effort RSI cannot rank passes only the top ceiling
/// ([`EFFORT_CEILING_TOP`]), and a ceiling RSI cannot rank admits no effort.
///
/// #4509: under a ceiling below the top, only an effort RSI names on the
/// provider launch is within: an omitted effort runs at whatever the provider
/// or the operator's configuration picks, so it is never within (a launch
/// path pins one first, [`pinned_effort_under_ceiling`]), and a provider or
/// model RSI cannot pin an effort on is refused whatever it names. Only a
/// model whose live ladder is empty, which positively takes no effort,
/// ignores the ceiling (#4511).
#[must_use]
pub fn effort_within_ceiling(
    provider: crate::types::SessionProvider,
    model: &str,
    effort: Option<&str>,
    ceiling: Option<&str>,
) -> bool {
    effort_within_ceiling_with(provider, model, effort, ceiling, || {
        crate::model_utils::live_effort_ladder(provider, model)
    })
}

/// [`effort_within_ceiling`] with the live ladder lookup passed in (read only
/// when the ceiling bounds something).
#[must_use]
pub fn effort_within_ceiling_with(
    provider: crate::types::SessionProvider,
    model: &str,
    effort: Option<&str>,
    ceiling: Option<&str>,
    live: impl FnOnce() -> Option<Vec<String>>,
) -> bool {
    let Some(ceiling) = ceiling else {
        return true;
    };
    if effort_ceiling_rank(ceiling).is_none() {
        return false;
    }
    let Some(limit) = bounding_ceiling_rank(Some(ceiling)) else {
        return true;
    };
    let support = effort_pin_support(provider, model, live().as_deref());
    match support {
        EffortPinSupport::NoEffort => true,
        EffortPinSupport::Unpinnable => false,
        // #4566: ranked at or below the ceiling and one of the levels the
        // adapter carries, so the provider receives exactly this effort
        // (never a dropped or coarsened one).
        EffortPinSupport::Levels(_) => effort.is_some_and(|effort| {
            effort_carried(&support, effort)
                && effort_ceiling_rank(effort).is_some_and(|rank| rank <= limit)
        }),
    }
}

/// #4564, #4566: whether a launch naming `effort` hands exactly that effort
/// to its provider: it is one of the levels the adapter names on every
/// launch ([`EffortPinSupport::Levels`]). An adapter that drops or coarsens
/// an effort (Local, a Harness route that sends none, a level outside
/// the adapter's vocabulary) does not carry it.
#[must_use]
pub fn effort_carried(support: &EffortPinSupport, effort: &str) -> bool {
    matches!(support, EffortPinSupport::Levels(levels) if levels.iter().any(|level| level == effort))
}

/// #4564: whether an allowlist entry that pins `effort` exactly admits it
/// under `ceiling`. The pin is grandfathered against the ceiling's rank
/// (#4510: an operator who wrote the exact tuple chose that effort), but
/// under any ceiling that bounds something it must still be carried
/// ([`effort_carried`]): an exact string grant is no proof that the provider
/// receives the effort, and a Local or non-Claude Harness launch would run at
/// the provider's own default. With no ceiling or the top ceiling every
/// exact pin is admitted as before; a model that positively takes no effort
/// ignores the ceiling (#4511).
#[must_use]
pub fn exact_effort_admitted_with(
    provider: crate::types::SessionProvider,
    model: &str,
    effort: Option<&str>,
    ceiling: Option<&str>,
    live: impl FnOnce() -> Option<Vec<String>>,
) -> bool {
    let Some(ceiling) = ceiling else {
        return true;
    };
    // A ceiling RSI cannot rank bounds everything (#4456).
    if effort_ceiling_rank(ceiling).is_some() && bounding_ceiling_rank(Some(ceiling)).is_none() {
        return true;
    }
    let support = effort_pin_support(provider, model, live().as_deref());
    match support {
        EffortPinSupport::NoEffort => true,
        EffortPinSupport::Unpinnable => false,
        EffortPinSupport::Levels(_) => {
            effort.is_some_and(|effort| effort_carried(&support, effort))
        }
    }
}

/// #4509: whether a launch fits `ceiling` once RSI has pinned it: it is
/// within the ceiling as named, or it names no effort and RSI can pin one at
/// or below the ceiling. What an operator surface warns on; admission itself
/// pins first and then checks [`effort_within_ceiling`].
#[must_use]
pub fn launch_fits_ceiling(
    provider: crate::types::SessionProvider,
    model: &str,
    effort: Option<&str>,
    ceiling: Option<&str>,
) -> bool {
    if effort_within_ceiling(provider, model, effort, ceiling) {
        return true;
    }
    effort.is_none() && {
        let live = crate::model_utils::live_effort_ladder(provider, model);
        pinned_effort_under_ceiling(provider, model, ceiling, live.as_deref()).is_some()
    }
}

/// #4353: the lower of two optional ceilings (`None` is no ceiling). #4456: a
/// ceiling RSI cannot rank counts as the lowest, so it is never dropped.
#[must_use]
pub fn lower_effort_ceiling<'a>(a: Option<&'a str>, b: Option<&'a str>) -> Option<&'a str> {
    let rank = |ceiling: &str| effort_ceiling_rank(ceiling).map_or(-1, i16::from);
    match (a, b) {
        (Some(a), Some(b)) if rank(b) < rank(a) => Some(b),
        (Some(a), _) => Some(a),
        (None, b) => b,
    }
}

// #4566: the effort each provider adapter actually hands its provider,
// decided once here for the adapters and the effort-ceiling invariant table
// (`rsid-store` `every_launch_path_hands_the_provider_the_admitted_effort_or_refuses_4566`).
// `Ok(Some(level))` is sent verbatim, `Ok(None)` sends none, `Err` refuses the
// launch; a requested effort is never silently dropped by the CLI adapters.

/// #4566: the effort a Claude CLI launch names in `--effort`
/// (`rsid::claude::validated_claude_effort`). A known live `ladder` is the
/// whole truth (`ultracode` only when listed, a level it omits refused); an
/// unknown one falls back to the CLI's compiled `low..max`.
pub fn claude_launch_effort(
    effort: Option<&str>,
    model: Option<&str>,
    ladder: Option<&[String]>,
) -> Result<Option<String>, String> {
    let Some(raw) = effort else {
        return Ok(None);
    };
    let model = model.unwrap_or("the default model");
    match ladder {
        Some(ladder) if ladder.iter().any(|level| level == raw) => Ok(Some(raw.to_string())),
        Some([]) => Err(format!(
            "Claude model {model} supports no effort selection; omit effort '{raw}'"
        )),
        Some(ladder) => Err(format!(
            "unsupported Claude effort '{raw}' for {model} (valid for this model: {})",
            ladder.join(", ")
        )),
        None if CLAUDE_PIN_LEVELS.contains(&raw) => Ok(Some(raw.to_string())),
        None => Err(format!(
            "unsupported Claude effort '{raw}' for {model} (valid: low, medium, high, xhigh, \
             max; ultracode only when the Claude CLI reports it for the model)"
        )),
    }
}

/// #2768, #4561, #4566: the effort a Codex CLI or `codex app-server` launch
/// names in `-c model_reasoning_effort` (`rsid::codex::validated_codex_reasoning_effort`,
/// both adapters). A known `live_ladder` (this login's `model/list`) is the
/// whole truth, `minimal` and `none` included; otherwise the effort must be in
/// the Codex vocabulary and, for a model the compiled table knows, on its
/// compiled ladder. Before #4561 the App Server mapped a live-only level
/// through the fixed vocabulary and named none, so `config.toml` ran.
pub fn codex_launch_effort(
    effort: Option<&str>,
    model: Option<&str>,
    live_ladder: Option<&[String]>,
) -> Result<Option<String>, String> {
    let Some(raw) = effort else {
        return Ok(None);
    };
    if let (Some(model), Some(ladder)) = (model, live_ladder) {
        if ladder.iter().any(|level| level == raw) {
            return Ok(Some(raw.to_string()));
        }
        let listed = if ladder.is_empty() {
            "no effort levels".to_string()
        } else {
            ladder.join(", ")
        };
        return Err(format!(
            "reasoning effort '{raw}' is unsupported for Codex model '{model}' (this login's \
             live catalog lists: {listed})"
        ));
    }
    if !CODEX_PIN_LEVELS.contains(&raw) {
        let model = model
            .map(|model| format!(" for model '{model}'"))
            .unwrap_or_default();
        return Err(format!("unsupported Codex reasoning effort '{raw}'{model}"));
    }
    // A missing or custom model passes: the Codex CLI stays the authority.
    if let Some(model) = model
        && crate::model_utils::known_codex_effort_ladder(model).is_some_and(|l| !l.contains(&raw))
    {
        return Err(format!(
            "reasoning effort '{raw}' is unsupported for Codex model '{model}'"
        ));
    }
    Ok(Some(raw.to_string()))
}

pub const AGENT_CHILD_RELAUNCH_TRIGGER: &str = "agent_child_relaunch";

const CONTINUATION_EFFORT_ORDER: &[&str] = &[
    "none",
    "minimal",
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "ultra",
    "ultracode",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContinuationEffort {
    Keep,
    Lowered { stored: String, used: String },
    Refused { stored: String, reason: String },
}

/// #8738: a stored effort the launch accepts is kept; one it refuses drops to the nearest lower effort the launch accepts, and with none the result names the remedy.
#[must_use]
pub fn continuation_effort(
    provider: crate::types::SessionProvider,
    model: Option<&str>,
    effort: Option<&str>,
    live_ladder: Option<&[String]>,
) -> ContinuationEffort {
    use crate::types::SessionProvider as P;
    let (Some(model_id), Some(stored)) = (model, effort) else {
        return ContinuationEffort::Keep;
    };
    let accepts = |candidate: &str| match provider {
        P::Claude => claude_launch_effort(Some(candidate), model, live_ladder).is_ok(),
        P::Codex | P::CodexAppServer | P::Pioneer => {
            codex_launch_effort(Some(candidate), model, live_ladder).is_ok()
        }
        _ => true,
    };
    if !matches!(
        provider,
        P::Claude | P::Codex | P::CodexAppServer | P::Pioneer
    ) || accepts(stored)
    {
        return ContinuationEffort::Keep;
    }
    let lower = CONTINUATION_EFFORT_ORDER
        .iter()
        .position(|level| *level == stored)
        .and_then(|at| {
            CONTINUATION_EFFORT_ORDER[..at]
                .iter()
                .rev()
                .find(|level| accepts(level))
        });
    match lower {
        Some(used) => ContinuationEffort::Lowered {
            stored: stored.to_string(),
            used: (*used).to_string(),
        },
        None => ContinuationEffort::Refused {
            stored: stored.to_string(),
            reason: format!(
                "continue_effort_unsupported: session effort '{stored}' is not supported by \
                 {model_id} and no lower effort of that model is; the session was not \
                 changed. Remedy: ask the operator to select a model and effort the launch \
                 grant covers for this session, or spawn the work again with AgentSpawnChild \
                 on a supported model"
            ),
        },
    }
}

/// #4566: the Local OpenAI-compatible chat request names no reasoning
/// parameter (`rsid_providers::openai::send_openai_chat_request`), so a
/// requested effort is never sent and [`effort_pin_support`] calls Local
/// unpinnable.
#[must_use]
pub const fn local_launch_effort(_effort: Option<&str>) -> Option<String> {
    None
}

/// #4566: the effort a Harness Anthropic Messages request carries
/// (`rsid_harness::providers::anthropic::build_request_body`): an
/// `adaptive`-thinking model takes it verbatim as `output_config.effort`;
/// any other gets a thinking budget distinct only for `low`, `medium` and
/// `high`. #1386: `xhigh` and `max` are coarsened to the `high` budget (never
/// below it); every other level falls back to the `medium` budget. Only the
/// verbatim levels are pinned or admitted under a ceiling, so a coarsened
/// effort is never judged as the one the provider received.
#[must_use]
pub fn harness_anthropic_launch_effort(adaptive: bool, effort: Option<&str>) -> Option<String> {
    let effort = effort?;
    if adaptive || SHARED_PIN_LEVELS.contains(&effort) {
        return Some(effort.to_string());
    }
    Some(
        match effort {
            "xhigh" | "max" => "high",
            _ => "medium",
        }
        .to_string(),
    )
}

/// #4566, #4556: the `reasoning.effort` an OpenRouter Harness request carries
/// (`rsid_harness::providers::openai_api`). `low`, `medium` and `high` go
/// verbatim; `xhigh` and `max` are coarsened to the route's top level `high`
/// instead of being dropped (a dropped effort ran at the model's own
/// default); any other level is not sent. Only the verbatim levels are
/// pinned or admitted under a ceiling ([`effort_carried`]), so a coarsened
/// effort is never judged as the one the provider received.
#[must_use]
pub fn openrouter_reasoning_effort(effort: &str) -> Option<&'static str> {
    match effort {
        "low" => Some("low"),
        "medium" => Some("medium"),
        "high" | "xhigh" | "max" => Some("high"),
        _ => None,
    }
}

/// [`openrouter_reasoning_effort`] for an optional effort, owned.
#[must_use]
pub fn openrouter_harness_launch_effort(effort: Option<&str>) -> Option<String> {
    effort
        .and_then(openrouter_reasoning_effort)
        .map(str::to_string)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetScopeKind {
    Global,
    Provider,
    Project,
    Session,
    Tree,
    Workflow,
    Subsystem,
    Retry,
    ScheduledJob,
    IssueTracker,
    RecursiveGraph,
    Operator,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetScopeRef {
    pub kind: BudgetScopeKind,
    pub scope_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct InvocationOwner {
    pub session_id: Option<Uuid>,
    pub project_id: Option<Uuid>,
    pub workflow_id: Option<Uuid>,
    pub scheduled_job_id: Option<Uuid>,
    pub issue_tracker_id: Option<String>,
    pub issue_identifier: Option<String>,
    pub topology_node_id: Option<String>,
    pub recursive_graph_id: Option<String>,
    pub recursive_task_id: Option<String>,
    pub recursive_attempt_id: Option<String>,
    pub operator: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelInvocationUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_creation_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub embedding_input_count: Option<u64>,
    pub wall_time_ms: Option<u64>,
    pub estimated_cost_usd: Option<f64>,
    pub confidence: ModelUsageConfidence,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelBudgetPolicy {
    pub scope_kind: BudgetScopeKind,
    pub scope_id: Option<String>,
    pub purpose: Option<ModelInvocationPurpose>,
    pub model_tier: Option<ModelTier>,
    pub effort: Option<String>,
    pub ceiling_model_tier: Option<ModelTier>,
    pub ceiling_effort: Option<String>,
    pub max_calls: Option<u64>,
    pub max_total_tokens: Option<u64>,
    pub max_input_tokens: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub max_cache_creation_tokens: Option<u64>,
    pub max_cache_read_tokens: Option<u64>,
    pub max_reasoning_tokens: Option<u64>,
    pub max_embedding_inputs: Option<u64>,
    pub max_wall_time_ms: Option<u64>,
    pub max_concurrency: Option<u32>,
    pub max_retries: Option<u32>,
    pub max_calls_per_window: Option<u64>,
    pub rate_window_seconds: Option<u64>,
    pub alert_threshold_ratio: Option<f64>,
}

// Manual `PartialEq`/`Eq` (not derivable as-is: `alert_threshold_ratio:
// Option<f64>` has no `Eq`, and `f64`'s `PartialEq` is not reflexive for NaN,
// which would make a derived-plus-marker `Eq` an unenforced promise). Needed
// because `LcAction::SubmitBudgetPolicy` embeds this struct and modalkit's
// `ApplicationAction` trait requires `LcAction: Eq`.
//
// Rather than asserting reflexivity as an invariant upheld elsewhere (form
// validation, RPC-boundary checks), `alert_threshold_ratio` is compared by
// bit pattern here so equality is total and reflexive for every possible
// `f64` value, including NaN and signed zero — `Eq`'s contract holds by
// construction, not by trusting that NaN never reaches this type. All other
// fields already have well-behaved `Eq` and compare structurally.
impl PartialEq for ModelBudgetPolicy {
    fn eq(&self, other: &Self) -> bool {
        self.scope_kind == other.scope_kind
            && self.scope_id == other.scope_id
            && self.purpose == other.purpose
            && self.model_tier == other.model_tier
            && self.effort == other.effort
            && self.ceiling_model_tier == other.ceiling_model_tier
            && self.ceiling_effort == other.ceiling_effort
            && self.max_calls == other.max_calls
            && self.max_total_tokens == other.max_total_tokens
            && self.max_input_tokens == other.max_input_tokens
            && self.max_output_tokens == other.max_output_tokens
            && self.max_cache_creation_tokens == other.max_cache_creation_tokens
            && self.max_cache_read_tokens == other.max_cache_read_tokens
            && self.max_reasoning_tokens == other.max_reasoning_tokens
            && self.max_embedding_inputs == other.max_embedding_inputs
            && self.max_wall_time_ms == other.max_wall_time_ms
            && self.max_concurrency == other.max_concurrency
            && self.max_retries == other.max_retries
            && self.max_calls_per_window == other.max_calls_per_window
            && self.rate_window_seconds == other.rate_window_seconds
            && self.alert_threshold_ratio.map(f64::to_bits)
                == other.alert_threshold_ratio.map(f64::to_bits)
    }
}

impl Eq for ModelBudgetPolicy {}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelInvocationRecord {
    pub id: Uuid,
    pub purpose: ModelInvocationPurpose,
    pub kind: ModelInvocationKind,
    pub foreground: InvocationForeground,
    pub paid_risk: PaidRisk,
    pub status: ModelInvocationStatus,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub backend: Option<String>,
    pub model_tier: Option<ModelTier>,
    pub effort: Option<String>,
    pub trigger: String,
    pub owner: InvocationOwner,
    pub owner_scopes: Vec<BudgetScopeRef>,
    pub dedup_key: Option<String>,
    pub request_fingerprint: Option<String>,
    pub parent_invocation_id: Option<Uuid>,
    pub retry_of_invocation_id: Option<Uuid>,
    pub raw_admission_status: String,
    pub raw_status: String,
    pub admission_status: AdmissionStatus,
    pub usage: ModelInvocationUsage,
    pub baseline_usage: ModelInvocationUsage,
    pub error_class: Option<String>,
    pub cancellation_requested_at: Option<String>,
    pub cancellation_reason: Option<String>,
    pub cancellation_mechanism: Option<String>,
    pub authorization_reason: Option<String>,
    pub policy_authorized: bool,
    pub escalation_source: Option<String>,
    pub escalation_reason: Option<String>,
    pub policy_snapshot: Option<serde_json::Value>,
    pub policy_snapshot_status: String,
    pub policy_snapshot_error: Option<String>,
    pub created_at: String,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelBudgetHeadroom {
    pub scope_kind: BudgetScopeKind,
    pub scope_id: Option<String>,
    pub purpose: Option<ModelInvocationPurpose>,
    pub model_tier: Option<ModelTier>,
    pub effort: Option<String>,
    pub source: String,
    pub authorized: bool,
    pub policy_status: String,
    pub remaining_calls: Option<i64>,
    pub remaining_active: Option<i64>,
    pub remaining_total_tokens: Option<i64>,
    pub remaining_input_tokens: Option<i64>,
    pub remaining_output_tokens: Option<i64>,
    pub remaining_embedding_inputs: Option<i64>,
    pub remaining_wall_time_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelBudgetAlert {
    pub invocation_id: Uuid,
    pub scope_kind: BudgetScopeKind,
    pub scope_id: Option<String>,
    pub purpose: Option<ModelInvocationPurpose>,
    pub metric: String,
    pub remaining: i64,
    pub limit: i64,
    pub threshold: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelInvocationView {
    pub record: ModelInvocationRecord,
    pub owner_summary: String,
    pub lineage_summary: String,
    pub scope_summary: String,
    pub denial_reason: Option<String>,
    pub stop_mechanism: String,
    pub stop_target: Option<String>,
    pub cancellation_reason: Option<String>,
    pub budget: Vec<ModelBudgetHeadroom>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelCircuitStatus {
    pub scope_kind: BudgetScopeKind,
    pub scope_id: Option<String>,
    pub state: String,
    pub reason: String,
    pub error_class: Option<String>,
    pub source: String,
    pub opened_at: Option<String>,
    pub updated_at: String,
    pub reset_at: Option<String>,
    pub cooldown_secs: Option<u64>,
    pub probe_after: Option<String>,
    #[serde(default)]
    pub trip_count: u32,
    #[serde(default)]
    pub transient_failure_count: u32,
    #[serde(default)]
    pub transient_window_started_at: Option<String>,
    #[serde(default)]
    pub probe_invocation_id: Option<Uuid>,
    #[serde(default)]
    pub probe_lease_started_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelControlStatusReport {
    pub mode: ModelControlMode,
    pub mode_updated_at: Option<String>,
    pub restart_required_fields: Vec<String>,
    pub circuit_state: String,
    pub circuit_reason: String,
    pub circuits: Vec<ModelCircuitStatus>,
    pub policies: Vec<ModelBudgetPolicy>,
    pub active_invocations: Vec<ModelInvocationView>,
    pub recent_invocations: Vec<ModelInvocationView>,
    pub recent_denials: Vec<ModelInvocationView>,
    pub recent_budget_alerts: Vec<ModelBudgetAlert>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelCancellationSkipped {
    pub invocation_id: Uuid,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelControlPolicyUpdateReport {
    pub previous_mode: ModelControlMode,
    pub current_mode: ModelControlMode,
    pub updated_at: String,
    pub live_applied: bool,
    pub restart_required_fields: Vec<String>,
    pub interrupted_sessions: Vec<Uuid>,
    pub requested_invocations: Vec<Uuid>,
    pub cancelled_invocations: Vec<Uuid>,
    pub skipped_invocations: Vec<Uuid>,
    pub skipped_details: Vec<ModelCancellationSkipped>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CancelModelInvocationReport {
    pub invocation_id: Uuid,
    pub request_recorded: bool,
    pub already_requested: bool,
    pub cancelled: bool,
    pub mechanism: String,
    pub session_id: Option<Uuid>,
    pub final_status: ModelInvocationStatus,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelInvocationList {
    pub invocations: Vec<ModelInvocationView>,
}

impl Default for ModelInvocationUsage {
    fn default() -> Self {
        Self {
            input_tokens: None,
            output_tokens: None,
            cache_creation_tokens: None,
            cache_read_tokens: None,
            reasoning_tokens: None,
            embedding_input_count: None,
            wall_time_ms: None,
            estimated_cost_usd: None,
            confidence: ModelUsageConfidence::Unavailable,
        }
    }
}

impl Default for BudgetScopeRef {
    fn default() -> Self {
        Self {
            kind: BudgetScopeKind::Global,
            scope_id: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ModelInvocationPurpose;
    use super::{ContinuationEffort, continuation_effort};
    use crate::types::SessionProvider;

    fn ladder(levels: &[&str]) -> Vec<String> {
        levels.iter().map(|level| (*level).to_string()).collect()
    }

    #[test]
    fn continuation_effort_lowers_to_the_nearest_supported_level_8738() {
        let live = ladder(&["low", "medium", "high", "max"]);
        assert_eq!(
            continuation_effort(
                SessionProvider::Claude,
                Some("claude-opus-4-6"),
                Some("xhigh"),
                Some(&live)
            ),
            ContinuationEffort::Lowered {
                stored: "xhigh".into(),
                used: "high".into()
            }
        );
        assert_eq!(
            continuation_effort(
                SessionProvider::Claude,
                Some("claude-opus-4-6"),
                Some("ultra"),
                None
            ),
            ContinuationEffort::Lowered {
                stored: "ultra".into(),
                used: "max".into()
            }
        );
        let codex = ladder(&["minimal", "medium"]);
        assert_eq!(
            continuation_effort(
                SessionProvider::Codex,
                Some("gpt-6-astra"),
                Some("high"),
                Some(&codex)
            ),
            ContinuationEffort::Lowered {
                stored: "high".into(),
                used: "medium".into()
            }
        );
    }

    #[test]
    fn continuation_effort_applies_the_codex_validation_to_pioneer_8738() {
        assert_eq!(
            continuation_effort(
                SessionProvider::Pioneer,
                Some("gpt-6-luna"),
                Some("ultra"),
                None
            ),
            ContinuationEffort::Lowered {
                stored: "ultra".into(),
                used: "max".into()
            }
        );
        assert_eq!(
            continuation_effort(
                SessionProvider::Pioneer,
                Some("gpt-6-luna"),
                Some("high"),
                None
            ),
            ContinuationEffort::Keep
        );
        assert!(matches!(
            continuation_effort(
                SessionProvider::Pioneer,
                Some("gpt-6-luna"),
                Some("bogus"),
                None
            ),
            ContinuationEffort::Refused { .. }
        ));
    }

    #[test]
    fn continuation_effort_keeps_what_the_launch_accepts_8738() {
        let live = ladder(&["low", "medium", "high", "max"]);
        for (provider, model, effort, ladder) in [
            (
                SessionProvider::Claude,
                Some("claude-opus-4-6"),
                Some("high"),
                Some(&live[..]),
            ),
            (SessionProvider::Claude, Some("claude-opus-4-6"), None, None),
            (SessionProvider::Claude, None, Some("ultra"), None),
            (
                SessionProvider::OpenRouter,
                Some("vendor/model"),
                Some("ultra"),
                None,
            ),
        ] {
            assert_eq!(
                continuation_effort(provider, model, effort, ladder),
                ContinuationEffort::Keep
            );
        }
    }

    #[test]
    fn continuation_effort_refuses_with_the_remedy_when_nothing_lower_is_supported_8738() {
        for (live, stored) in [(ladder(&["medium", "high"]), "low"), (Vec::new(), "high")] {
            match continuation_effort(
                SessionProvider::Claude,
                Some("claude-opus-4-6"),
                Some(stored),
                Some(&live),
            ) {
                ContinuationEffort::Refused {
                    stored: got,
                    reason,
                } => {
                    assert_eq!(got, stored);
                    assert!(
                        reason.starts_with("continue_effort_unsupported:"),
                        "{reason}"
                    );
                    assert!(reason.contains("Remedy:"), "{reason}");
                }
                other => panic!("expected a refusal, got {other:?}"),
            }
        }
    }

    #[test]
    fn agent_schedule_wake_fresh_has_stable_wire_value() {
        let purpose = ModelInvocationPurpose::AgentScheduleWakeFresh;
        assert_eq!(purpose.as_str(), "agent.schedule_wake.fresh");
        assert_eq!(
            serde_json::to_string(&purpose).expect("serialize purpose"),
            "\"agent.schedule_wake.fresh\""
        );
        assert_eq!(
            serde_json::from_str::<ModelInvocationPurpose>("\"agent.schedule_wake.fresh\"")
                .expect("deserialize purpose"),
            purpose
        );
    }

    #[test]
    fn session_openai_compatible_turn_has_stable_wire_value() {
        let purpose = ModelInvocationPurpose::SessionOpenAiCompatibleTurn;
        assert_eq!(purpose.as_str(), "session.openai_compatible.turn");
        assert_eq!(
            serde_json::to_string(&purpose).expect("serialize purpose"),
            "\"session.openai_compatible.turn\""
        );
        assert_eq!(
            serde_json::from_str::<ModelInvocationPurpose>("\"session.openai_compatible.turn\"")
                .expect("deserialize purpose"),
            purpose
        );
    }
}
