//! Settings registry: the settings page's single source of truth.
//!
//! It holds the information architecture (groups, sections, rows) and each
//! row's summary, owner and apply class (Epic M design A.3, D.1, D.2, D.5).
//!
//! When adding or changing a row in `SETTINGS`, run
//! `node desktop/scripts/settings.mjs` from the repository root and commit
//! `desktop/src/settings.generated.ts`. Map new rows in `widgetFor` /
//! `OVERLAY_ROW_IDS` in `desktop/src/settings-model.ts` (register overlays in
//! their owning desktop view). Rows deliberately absent from the desktop
//! belong in `DESKTOP_ABSENT_ROWS` in `desktop/src/settings-model.ts`, with a
//! reason for each row. The desktop lane checks both steps.

use rsi_common::daemon_config_catalog::ApplyClass;

/// Settings rail groups, ordered by how often the operator uses them.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SettingsGroup {
    Appearance,
    Workspace,
    Models,
    SafetyAndSpend,
    AgentAutomation,
    ProvidersAndSandboxes,
    HostAndBuild,
    Integrations,
}

impl SettingsGroup {
    pub const ALL: &'static [Self] = &[
        Self::Appearance,
        Self::Workspace,
        Self::Models,
        Self::SafetyAndSpend,
        Self::AgentAutomation,
        Self::ProvidersAndSandboxes,
        Self::HostAndBuild,
        Self::Integrations,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Appearance => "APPEARANCE",
            Self::Workspace => "WORKSPACE",
            Self::Models => "MODELS & PROVIDERS",
            Self::SafetyAndSpend => "SAFETY & SPEND",
            Self::AgentAutomation => "AGENT AUTOMATION",
            Self::ProvidersAndSandboxes => "PROVIDERS & SANDBOXES",
            Self::HostAndBuild => "HOST & BUILD",
            Self::Integrations => "INTEGRATIONS",
        }
    }

    /// The operator question the group answers.
    #[must_use]
    pub const fn summary(self) -> &'static str {
        match self {
            Self::Appearance => "How does it look?",
            Self::Workspace => "What do I see in the list and a new transcript?",
            Self::Models => "Which model, provider, route and credential does each job use?",
            Self::SafetyAndSpend => "How do I stop or limit spend?",
            Self::AgentAutomation => "What does the daemon do on its own when agents fail?",
            Self::ProvidersAndSandboxes => "Where and how do agents run?",
            Self::HostAndBuild => "What do agents, builds and the merge queue use of this machine?",
            Self::Integrations => "How do I reach agents from elsewhere?",
        }
    }

    /// The group's sections in page order: the tabs the settings view shows
    /// while this group is selected in the category rail.
    pub fn sections(self) -> impl Iterator<Item = SettingsSection> {
        SettingsSection::ALL
            .iter()
            .copied()
            .filter(move |section| section.group() == self)
    }

    /// The tab a category opens on when the rail selects it.
    #[must_use]
    pub fn first_section(self) -> SettingsSection {
        self.sections()
            .next()
            .unwrap_or(SettingsSection::ThemeColors)
    }

    /// Position of the group in [`Self::ALL`] (rail order).
    #[must_use]
    pub fn position(self) -> usize {
        Self::ALL
            .iter()
            .position(|group| *group == self)
            .unwrap_or(0)
    }
}

/// Settings sections (the rail entries inside a group), in page order.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SettingsSection {
    ThemeColors,
    Screen,
    SessionList,
    TranscriptDefaults,
    InputPrompts,
    EditingMode,
    ModelRoles,
    ApiProviders,
    ApiRoutes,
    ProviderKeys,
    ProviderBilling,
    ModelControl,
    ProviderSubagents,
    SystemPrompt,
    Budgets,
    Usage,
    CloudSpend,
    RetriesRecovery,
    ContextRotation,
    StallDetection,
    MemoryDreaming,
    Scheduling,
    HealthAlerts,
    WorkerResults,
    #[serde(rename = "recursive_dag")]
    RetiredRecursiveDag,
    CodeIntelligence,
    ProviderIsolation,
    WorkerIsolation,
    ProviderSkills,
    HarnessTools,
    Benchmarks,
    ClaudeHooks,
    ClaudeSkills,
    ResourceLimits,
    BuildGovernor,
    MergeQueue,
    SandboxStorage,
    BuildCache,
    AgentBuilds,
    Satellites,
    McpServers,
}

impl SettingsSection {
    pub const ALL: &'static [Self] = &[
        Self::ThemeColors,
        Self::Screen,
        Self::SessionList,
        Self::TranscriptDefaults,
        Self::InputPrompts,
        Self::EditingMode,
        Self::ModelRoles,
        Self::ApiProviders,
        Self::ApiRoutes,
        Self::ProviderKeys,
        Self::ProviderBilling,
        Self::ModelControl,
        Self::ProviderSubagents,
        Self::SystemPrompt,
        Self::Budgets,
        Self::Usage,
        Self::CloudSpend,
        Self::RetriesRecovery,
        Self::ContextRotation,
        Self::StallDetection,
        Self::MemoryDreaming,
        Self::Scheduling,
        Self::HealthAlerts,
        Self::WorkerResults,
        Self::CodeIntelligence,
        Self::ProviderIsolation,
        Self::WorkerIsolation,
        Self::ProviderSkills,
        Self::HarnessTools,
        Self::Benchmarks,
        Self::ClaudeHooks,
        Self::ClaudeSkills,
        Self::ResourceLimits,
        Self::BuildGovernor,
        Self::MergeQueue,
        Self::SandboxStorage,
        Self::BuildCache,
        Self::AgentBuilds,
        Self::Satellites,
        Self::McpServers,
    ];

    #[must_use]
    pub const fn group(self) -> SettingsGroup {
        match self {
            Self::ThemeColors | Self::Screen => SettingsGroup::Appearance,
            Self::SessionList
            | Self::TranscriptDefaults
            | Self::InputPrompts
            | Self::EditingMode => SettingsGroup::Workspace,
            Self::ModelRoles
            | Self::ApiProviders
            | Self::ApiRoutes
            | Self::ProviderKeys
            | Self::ProviderBilling
            | Self::ModelControl
            | Self::ProviderSubagents
            | Self::SystemPrompt => SettingsGroup::Models,
            Self::Budgets | Self::Usage | Self::CloudSpend => SettingsGroup::SafetyAndSpend,
            Self::RetriesRecovery
            | Self::ContextRotation
            | Self::StallDetection
            | Self::MemoryDreaming
            | Self::Scheduling
            | Self::HealthAlerts
            | Self::WorkerResults
            | Self::RetiredRecursiveDag
            | Self::CodeIntelligence => SettingsGroup::AgentAutomation,
            Self::ProviderIsolation
            | Self::WorkerIsolation
            | Self::ProviderSkills
            | Self::HarnessTools
            | Self::Benchmarks
            | Self::ClaudeHooks
            | Self::ClaudeSkills => SettingsGroup::ProvidersAndSandboxes,
            Self::ResourceLimits
            | Self::BuildGovernor
            | Self::MergeQueue
            | Self::SandboxStorage
            | Self::BuildCache
            | Self::AgentBuilds => SettingsGroup::HostAndBuild,
            Self::Satellites | Self::McpServers => SettingsGroup::Integrations,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ThemeColors => "Theme & Colors",
            Self::Screen => "Screen",
            Self::SessionList => "Session List",
            Self::TranscriptDefaults => "Transcript Defaults",
            Self::InputPrompts => "Input & Prompts",
            Self::EditingMode => "Editing Mode",
            Self::ModelRoles => "Model Roles",
            Self::ApiProviders => "API Providers",
            Self::SystemPrompt => "System Prompt",
            Self::ModelControl => "Model Control",
            Self::Budgets => "Budgets",
            Self::Usage => "Usage",
            Self::ProviderKeys => "Provider Keys",
            Self::CloudSpend => "Cloud Spend",
            Self::RetriesRecovery => "Retries & Recovery",
            Self::ContextRotation => "Context Rotation",
            Self::StallDetection => "Stall Detection",
            Self::MemoryDreaming => "Memory & Dreaming",
            Self::Scheduling => "Scheduling",
            Self::HealthAlerts => "Health Alerts",
            Self::WorkerResults => "Worker Results",
            Self::RetiredRecursiveDag => Self::WorkerResults.label(),
            Self::CodeIntelligence => "Code Intelligence",
            Self::ProviderBilling => "Provider Billing",
            Self::ProviderIsolation => "Provider Isolation",
            Self::WorkerIsolation => "Worker Isolation",
            Self::ProviderSubagents => "Subagent Governance",
            Self::ProviderSkills => "Provider Skills",
            Self::ApiRoutes => "API Routes",
            Self::HarnessTools => "Harness Tools",
            Self::Benchmarks => "Benchmarks",
            Self::ClaudeHooks => "Claude Hooks",
            Self::ClaudeSkills => "Claude Skills",
            Self::ResourceLimits => "Resource Limits",
            Self::BuildGovernor => "Build Governor",
            Self::MergeQueue => "Queue & Deploys",
            Self::SandboxStorage => "Sandbox Storage",
            Self::BuildCache => "Build Cache",
            Self::AgentBuilds => "Agent Builds",
            Self::Satellites => "Satellites",
            Self::McpServers => "MCP Servers",
        }
    }

    #[must_use]
    pub const fn summary(self) -> &'static str {
        match self {
            Self::ThemeColors => "The built-in theme and per-role overrides.",
            Self::Screen => "Text-area background, animation styles and detail column placement.",
            Self::SessionList => "What the session navigator and cards show.",
            Self::TranscriptDefaults => "What a newly opened transcript shows.",
            Self::InputPrompts => "How typing and submitting behave.",
            Self::EditingMode => "Standard or Vim text editing in every input.",
            Self::ModelRoles => "Which model does which job.",
            Self::ApiProviders => "OpenAI-compatible endpoints for model selection.",
            Self::SystemPrompt => "The system-prompt preset applied to launches.",
            Self::ModelControl => "Stop or limit model spend daemon-wide.",
            Self::Budgets => "Model budget policies.",
            Self::Usage => "Usage telemetry and stop/cancel actions.",
            Self::ProviderKeys => "Manage provider credentials stored in the key vault.",
            Self::CloudSpend => {
                "Spend ceilings: the remote (cloud) gate daily cap and stop line, and the OpenRouter account ceiling."
            }
            Self::RetriesRecovery => "What the daemon does when a session fails or stalls.",
            Self::ContextRotation => {
                "When a session rotates to a fresh context, and the manager and worker context caps."
            }
            Self::StallDetection => "How stalled sessions are detected and nudged.",
            Self::MemoryDreaming => "Memory extraction and consolidation.",
            Self::Scheduling => "The topology executor and how child sessions are kept running.",
            Self::HealthAlerts => "Thresholds for manager health alerts.",
            Self::WorkerResults => {
                "Automatic admission of verified worker results to the merge queue."
            }
            Self::RetiredRecursiveDag => Self::WorkerResults.summary(),
            Self::CodeIntelligence => "Code-graph indexing of project source.",
            Self::ProviderBilling => "Subscription plan usage and metered billing classification.",
            Self::ProviderIsolation => "How provider processes are sandboxed and isolated.",
            Self::WorkerIsolation => {
                "The Landlock filesystem fence around worker provider processes (hub #6613)."
            }
            Self::ProviderSubagents => {
                "Which model Claude and Codex subagents run on and how many may run at once."
            }
            Self::ProviderSkills => "How new provider sessions get the repository's agent skills.",
            Self::ApiRoutes => "Provider profile, OpenRouter and Bedrock routes and their budgets.",
            Self::HarnessTools => {
                "Web access, egress, tool budgets and completion gates for Harness sessions."
            }
            Self::Benchmarks => "Container hosts and limits for benchmark Harness runs.",
            Self::ClaudeHooks => "Claude Code hooks.",
            Self::ClaudeSkills => "Claude user skills.",
            Self::ResourceLimits => "Memory and CPU limits.",
            Self::BuildGovernor => {
                "Host-load admission, CPU andon and the build governor's slots and floors."
            }
            Self::MergeQueue => {
                "Merge queue batching and gates, test-job timeouts and deploy drain limits."
            }
            Self::SandboxStorage => {
                "Sandbox disk use, project rolling synchronization, source-worktree settlement, archived sandbox purge, the stored tool-result cap and pasted-image retention."
            }
            Self::BuildCache => "Target-cache reclamation and the warm target pool.",
            Self::AgentBuilds => {
                "Project worker capacity, build parallelism, line tables and sccache for agent cargo builds."
            }
            Self::Satellites => "Registered peers, local links and cached remote sessions.",
            Self::McpServers => "MCP server definitions and credential metadata.",
        }
    }
}

/// Declares `SettingId` and `SettingId::ALL` from one list of variants, so
/// adding a setting is a single line. Page order is not encoded here: it is
/// the declaration order of the `SETTINGS` slice below (#1013), so no
/// positional ordinal is ever renumbered.
macro_rules! setting_ids {
    ($($(#[$meta:meta])* $id:ident,)+) => {
        /// One logical settings row. Dynamic lists (hooks, skills, providers,
        /// budgets, stats) are one variant each.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum SettingId {
            $($(#[$meta])* $id,)+
        }

        impl SettingId {
            /// Every setting id (guards `SETTINGS` against omissions and
            /// duplicates; carries no ordering meaning).
            pub const ALL: &'static [Self] = &[$(Self::$id,)+];
        }
    };
}

setting_ids! {
    BuiltInTheme,
    ThemeRoles,
    ResetTheme,
    TextAreaBackground,
    BackgroundColor,
    FormulationAnimation,
    FormulationSpeed,
    ActivityIndicator,
    DetailColumn,
    NavigatorPreset,
    NavigatorColumns,
    CardFields,
    SessionRetentionEnabled,
    SessionRetentionWindowHours,
    ShowSystemEvents,
    ShowThinkingEvents,
    HideToolResults,
    SubmitOnEnter,
    AutoOpenQuestionPanel,
    PromptCompiler,
    PasteRetentionReferencedDays,
    EditingMode,
    DefaultModel,
    TitleModel,
    PromptCompilerModel,
    MemoryModel,
    DreamModel,
    ClassifierModel,
    SessionSummaryModel,
    ApiProviders,
    SystemPromptPreset,
    ModelControlMode,
    EmergencyStop,
    MaxChildEffort,
    BudgetPolicies,
    UsageStats,
    UsageActions,
    ProviderCredentialSlots,
    RetryOnFailure,
    RetryMaxBackoff,
    RetryOnStall,
    ReconciliationLoop,
    ContextRotation,
    ContextRotationGlobalPct,
    ContextRotationClaudePct,
    ContextRotationCodexPct,
    CoordinatorContextCap,
    ManagerMaxTurnsPerHour,
    WorkerContextCap,
    StallDetection,
    StallClassifier,
    ClassifierIdleClaude,
    ClassifierIdleCodex,
    ClassifierCooldown,
    ClassifierMaxPerSession,
    ClassifierConfidenceFloor,
    MemorySystem,
    DreamConsolidation,
    ObservationThreshold,
    DreamCooldown,
    DreamIdle,
    DialecticEngine,
    FollowAgentCreatedProjects,
    TopologyExecutor,
    AutoDispatchReadyIssues,
    TopologyBuildNodes,
    TopologyBulkFanout,
    RsidScopeMemoryHigh,
    RsidScopeMemoryMax,
    RsidScopeMemorySwapMax,
    RsidScopeCpuWeight,
    WorkerScopeMemoryHigh,
    WorkerScopeMemoryMax,
    WorkerScopeMemorySwapMax,
    WorkerScopeCpuWeight,
    ProjectRollingSync,
    ProjectCodegraphIndexing,
    RollingQueueEnabled,
    IssueWorkerAutoEnqueue,
    TurnDetachEnabled,
    DeployDrainEnabled,
    DeployDrainHold,
    DeployRestartsPerHour,
    SupervisorShutdownGrace,
    HostLoadStatus,
    HostLoadAdmissionThreshold,
    WorkerBuildReserveGb,
    ProjectBuildHeavyCap,
    ProjectBuildHeavyLoadedCap,
    ProjectBuildHeavyLoadThreshold,
    SleepHoldEnabled,
    SleepHoldWakeHorizon,
    LateWakeThreshold,
    WorkerCpuQuotaPercent,
    HubBuildCpuPercent,
    RollingQueueBatchSize,
    RollingQueueGateTimeout,
    RollingQueueFilterBudget,
    RollingQueueFullQaInterval,
    WorkerTargetMaxGib,
    QaTargetMaxGib,
    RsiFootprintCapGib,
    CodexLiveCatalogTtl,
    CodexRateLimitPoll,
    ClaudeBillingMode,
    CodexBillingMode,
    CodexAppServerBillingMode,
    PioneerBillingMode,
    AntigravityBillingMode,

    ProviderLifecycleHooks,
    ProviderSkillDelivery,
    HarnessSkillsFamilies,
    HarnessCompactionReset,
    HarnessRecallFamilies,
    ProviderContractCanary,
    CodexRefuseUntrustedCustodyHook,
    StructuredHandoffDefault,
    JobThermalCeiling,
    HealthDiskUsedPct,
    HealthThermal,
    HealthStuckMinutes,
    HealthQaLagHours,
    HealthNoIncrementHandoffs,
    HealthNoIncrementHandoffKb,
    HealthProviderWindowUsedPct,
    JobTestTimeout,
    CpuAndonCpuMinutes,
    CpuAndonHostLoad,
    ProgramHoldWhileChildren,
    ChildKeepaliveEnabled,
    ChildKeepaliveWindow,
    HarnessWebAccess,
    HarnessEgressMode,
    HarnessWebSearchBackend,
    HarnessSearxngUrl,
    BenchDockerHosts,
    BenchEnabled,
    BenchMaxConcurrency,
    BenchLaptopHost,
    HarnessContextEditing,
    HarnessSearchCap,
    HarnessFetchCap,
    HarnessCompletionGates,
    HarnessOutputCap,
    HarnessWebCostCap,
    CodegraphIndexing,
    CodexSandbox,
    ClaudeConfigIsolation,
    CodexConfigIsolation,
    WorkerFsIsolation,
    WorkerFsIsolationExtraPaths,
    WorkerFsIsolationStatus,
    ProviderLaunchOverrides,
    ClaudeSubagentModel,
    ClaudeMaxConcurrentSubagents,
    CodexSubagentModel,
    CodexMaxConcurrentSubagents,
    ClaudeFallbackModels,
    ClaudeMaxBudgetUsd,
    ClaudePromptCacheTtl,
    ClaudePromptCacheKeepalive,
    SubscriptionSessionCostBoundUsd,
    VaultEnvCompat,
    VaultCheckTtl,
    OpenRouterRoute,
    BedrockRoute,
    BedrockClaudeEngine,
    BedrockGptEngine,
    ProviderProfile,
    ProviderLaunchClaude,
    ProviderLaunchCodex,
    ProviderLaunchPioneer,
    ProviderLaunchOpenRouter,
    ProviderLaunchBedrock,
    ProviderLaunchLocal,
    ProviderLaunchAntigravity,
    ProviderLaunchCodexAppServer,
    ProviderLaunchHarness,
    BedrockRegion,
    DuplicateIssueDecision,
    ApiRouteFallbackOpenRouter,
    ApiRouteFallbackBedrock,
    OpenRouterContextBudget,
    HarnessMaxIterations,
    SandboxStorageStatus,
    CacheReclaim,
    CacheReclaimTtl,
    CacheReclaimInterval,
    CachePressureHigh,
    CachePressureLow,
    CacheReclaimMinFreeGib,
    CacheReclaimPassLimit,
    AgentBuildJobs,
    AgentBuildLineTables,
    AgentBuildSccache,
    AgentBuildSccacheSize,
    AgentBuildSlots,
    PreviewReclaim,
    ReclaimNow,
    SourceWorktreeAutoSettlement,
    DiskPressureMinFreeGb,
    SandboxMaxSourceRoots,
    SandboxMinFreeGib,
    BuildVolumeDir,
    BuildMinFreeGib,
    TargetPoolKeep,
    TargetPoolStatus,
    McpDeferredToolThreshold,
    CloudSpendStatus,
    CloudSpendStopLine,
    CloudSpendDailyCap,
    CloudQaNoVerdictHours,
    OpenRouterSpendStatus,
    OpenRouterSpendCap,
    OpenRouterSpendWarnPct,
    ArchivedSandboxPurge,
    ErrorDispositionEnabled,
    ErrorDispositionGraceMinutes,
    ErrorDispositionContinuationBudget,
    ToolResultStorageCap,
    ClaudeHooks,
    ClaudeSkills,
    CompletedTranscriptCache,
    SatellitePolling,
    HeavyDispatchOff,
    GovernorBuildSlots,
    GovernorLanderSlots,
    GovernorCheckSlots,
    GovernorMaxLoad,
    GovernorMinFreeDisk,
    RootMinFreeDisk,
    GovernorMinAvailMem,
    GovernorMaxWorkersSlice,
    McpServerConfigurations,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingKind {
    Bool,
    Cycle,
    Edit,
    Action,
    ReadOnly,
    DynamicList,
}

impl SettingKind {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Bool => "toggle",
            Self::Cycle => "choice",
            Self::Edit => "edit",
            Self::Action => "action",
            Self::ReadOnly => "read-only",
            Self::DynamicList => "list",
        }
    }
}

/// Where a row's value lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingOwner {
    /// The TUI's `state.json`.
    Tui,
    /// One persisted daemon runtime-config field.
    Daemon(&'static str),
    /// Several persisted daemon fields edited as one row (a model role's
    /// model, provider, base URL and fallback).
    DaemonFields(&'static [&'static str]),
    /// Daemon-owned state outside the runtime config (model control, budgets,
    /// usage, sandbox storage), named by its RPC family.
    DaemonState(&'static str),
    /// A file outside rsi's own state.
    File(&'static str),
}

impl SettingOwner {
    /// The persisted daemon fields this row writes.
    #[must_use]
    pub fn daemon_fields(self) -> Vec<&'static str> {
        match self {
            Self::Daemon(field) => vec![field],
            Self::DaemonFields(fields) => fields.to_vec(),
            Self::Tui | Self::DaemonState(_) | Self::File(_) => Vec::new(),
        }
    }

    #[must_use]
    pub fn label(self) -> String {
        match self {
            Self::Tui => "TUI (state.json)".to_string(),
            Self::Daemon(field) => format!("daemon field `{field}`"),
            Self::DaemonFields(fields) => format!(
                "daemon fields {}",
                fields
                    .iter()
                    .map(|field| format!("`{field}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::DaemonState(family) => format!("daemon ({family})"),
            Self::File(path) => format!("file `{path}`"),
        }
    }
}

/// When a change to a row takes effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingApply {
    /// TUI-owned rows that act the moment they are used: a theme preview, a
    /// form or editor that commits on submit.
    Immediate,
    /// TUI-owned preference rows that stage an edit and take effect when the
    /// Settings page is applied (`w`, #2241).
    OnApply,
    /// Daemon-owned rows follow the daemon catalog's class.
    Daemon(ApplyClass),
}

impl SettingApply {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Immediate => "immediately",
            Self::OnApply => "when applied (w)",
            Self::Daemon(class) => class.label(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SettingSpec {
    pub id: SettingId,
    pub section: SettingsSection,
    pub label: &'static str,
    pub summary: &'static str,
    pub detail: Option<&'static str>,
    pub keywords: &'static [&'static str],
    pub kind: SettingKind,
    pub owner: SettingOwner,
    pub apply: SettingApply,
    pub destructive: bool,
}

impl SettingSpec {
    /// When a change to this row takes effect, as the operator reads it. An
    /// action button runs when it is activated; every other row follows its
    /// apply class (a staged edit takes effect when the page is applied).
    #[must_use]
    pub fn apply_label(&self) -> &'static str {
        if self.kind == SettingKind::Action {
            "when activated"
        } else {
            self.apply.label()
        }
    }
}

/// Every settings row, in page order (sections in `SettingsSection::ALL`
/// order).
pub static SETTINGS: &[SettingSpec] = &[
    SettingSpec {
        id: SettingId::BuiltInTheme,
        section: SettingsSection::ThemeColors,
        label: "Built-in theme",
        summary: "Selects the active built-in color theme; the preview applies immediately.",
        detail: None,
        keywords: &["theme", "palette", "colors"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Tui,
        apply: SettingApply::Immediate,
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ThemeRoles,
        section: SettingsSection::ThemeColors,
        label: "Theme roles",
        summary: "Overrides individual semantic color roles of the active theme with a live contrast check.",
        detail: Some(
            "Each role opens the theme role editor: type a hex color, Enter previews then commits, Delete resets the role.",
        ),
        keywords: &["role", "override", "contrast"],
        kind: SettingKind::DynamicList,
        owner: SettingOwner::Tui,
        apply: SettingApply::Immediate,
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ResetTheme,
        section: SettingsSection::ThemeColors,
        label: "Reset active theme",
        summary: "Clears every semantic role override while keeping the selected theme.",
        detail: None,
        keywords: &["reset", "overrides"],
        kind: SettingKind::Action,
        owner: SettingOwner::Tui,
        apply: SettingApply::Immediate,
        destructive: true,
    },
    SettingSpec {
        id: SettingId::TextAreaBackground,
        section: SettingsSection::Screen,
        label: "Text area background",
        summary: "Paints the configured background color behind text-entry surfaces.",
        detail: None,
        keywords: &["backfill", "background"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Tui,
        apply: SettingApply::OnApply,
        destructive: false,
    },
    SettingSpec {
        id: SettingId::BackgroundColor,
        section: SettingsSection::Screen,
        label: "Background color",
        summary: "Sets the hex color used when the text area background is on.",
        detail: None,
        keywords: &["hex", "backfill"],
        kind: SettingKind::Edit,
        owner: SettingOwner::Tui,
        apply: SettingApply::Immediate,
        destructive: false,
    },
    SettingSpec {
        id: SettingId::FormulationAnimation,
        section: SettingsSection::Screen,
        label: "Formulation animation",
        summary: "Reveals each new live message with a top-to-bottom wipe. Off by default.",
        detail: None,
        keywords: &["animation", "formulation", "reveal"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Tui,
        apply: SettingApply::OnApply,
        destructive: false,
    },
    SettingSpec {
        id: SettingId::FormulationSpeed,
        section: SettingsSection::Screen,
        label: "Formulation speed",
        summary: "Sets how long the formulation reveal runs when the animation is on.",
        detail: None,
        keywords: &["animation", "formulation", "duration"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Tui,
        apply: SettingApply::OnApply,
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ActivityIndicator,
        section: SettingsSection::Screen,
        label: "Activity indicator",
        summary: "Cycles Semantic and five rainbow styles, including Sonic Speed Up and Rainbow Starlight; rainbow colours are tuned to each theme.",
        detail: None,
        keywords: &["indicator", "spinner", "rainbow"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Tui,
        apply: SettingApply::OnApply,
        destructive: false,
    },
    SettingSpec {
        id: SettingId::DetailColumn,
        section: SettingsSection::Screen,
        label: "Detail column",
        summary: "Places the session-detail transcript column: Dynamic, Left Aligned or Center Aligned.",
        detail: Some(
            "Ctrl-Left / Ctrl-Right in a focused session detail move the column and switch to Dynamic; moving it to the left edge snaps to Left Aligned.",
        ),
        keywords: &["column", "align", "center", "left", "layout"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Tui,
        apply: SettingApply::OnApply,
        destructive: false,
    },
    SettingSpec {
        id: SettingId::NavigatorPreset,
        section: SettingsSection::SessionList,
        label: "Navigator preset",
        summary: "Cycles the session navigator column preset: Dense, Operations or Cost.",
        detail: Some(
            "Presets: Dense (default), Operations, Cost. Each preset sets which columns the navigator shows; the optional columns below add to it.",
        ),
        keywords: &["navigator", "columns", "preset"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Tui,
        apply: SettingApply::OnApply,
        destructive: false,
    },
    SettingSpec {
        id: SettingId::NavigatorColumns,
        section: SettingsSection::SessionList,
        label: "Navigator optional columns",
        summary: "Turns optional navigator columns on or off; J/K move the selected column, saved per preset.",
        detail: Some(
            "Optional columns: Navigator age, Navigator model, Navigator cost, Navigator work, Navigator rotation, Navigator project, Navigator created. J / K move the selected column later / earlier in the active preset's order, which is saved separately for each preset. Required columns cannot be hidden.",
        ),
        keywords: &["navigator", "columns"],
        kind: SettingKind::DynamicList,
        owner: SettingOwner::Tui,
        apply: SettingApply::OnApply,
        destructive: false,
    },
    SettingSpec {
        id: SettingId::CardFields,
        section: SettingsSection::SessionList,
        label: "Card fields",
        summary: "Chooses which facts render on session-list cards.",
        detail: Some(
            "Card fields: Cost, Turn count, Pin indicator, Rotation depth, Heat color, Description, Kind pill (TR/BUG), Docregblock pill, Accumulated work time, Created date.",
        ),
        keywords: &["card", "fields"],
        kind: SettingKind::DynamicList,
        owner: SettingOwner::Tui,
        apply: SettingApply::OnApply,
        destructive: false,
    },
    SettingSpec {
        id: SettingId::SessionRetentionEnabled,
        section: SettingsSection::SessionList,
        label: "Automatic session archive",
        summary: "Archives delivered or issue-filed terminal sessions after an idle window.",
        detail: None,
        keywords: &["archive", "retention", "sessions"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("session_retention_enabled"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::SessionRetentionWindowHours,
        section: SettingsSection::SessionList,
        label: "Archive idle hours",
        summary: "Idle hours before an eligible terminal session is archived.",
        detail: None,
        keywords: &["archive", "retention", "idle"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("session_retention_window_hours"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ShowSystemEvents,
        section: SettingsSection::TranscriptDefaults,
        label: "Show system events",
        summary: "Default visibility of system events in newly opened transcripts (zs toggles one transcript).",
        detail: None,
        keywords: &["system", "events", "transcript"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Tui,
        apply: SettingApply::OnApply,
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ShowThinkingEvents,
        section: SettingsSection::TranscriptDefaults,
        label: "Show thinking events",
        summary: "Default visibility of model thinking events in newly opened transcripts (zt toggles one transcript).",
        detail: None,
        keywords: &["thinking", "events", "transcript"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Tui,
        apply: SettingApply::OnApply,
        destructive: false,
    },
    SettingSpec {
        id: SettingId::HideToolResults,
        section: SettingsSection::TranscriptDefaults,
        label: "Hide tool results",
        summary: "Hides tool-result events in newly opened transcripts.",
        detail: None,
        keywords: &["tool", "results"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Tui,
        apply: SettingApply::OnApply,
        destructive: false,
    },
    SettingSpec {
        id: SettingId::SubmitOnEnter,
        section: SettingsSection::InputPrompts,
        label: "Submit on Enter",
        summary: "Plain Enter submits in submit-capable inputs; Shift-Enter inserts a newline. Document editors always insert a newline.",
        detail: None,
        keywords: &["enter", "submit", "newline"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Tui,
        apply: SettingApply::OnApply,
        destructive: false,
    },
    SettingSpec {
        id: SettingId::AutoOpenQuestionPanel,
        section: SettingsSection::InputPrompts,
        label: "Auto-open question panel",
        summary: "Opens a waiting session's question panel automatically when nothing else is open.",
        detail: None,
        keywords: &["question", "modal"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Tui,
        apply: SettingApply::OnApply,
        destructive: false,
    },
    SettingSpec {
        id: SettingId::PromptCompiler,
        section: SettingsSection::InputPrompts,
        label: "Prompt compiler",
        summary: "Enables prompt compilation (Ctrl-Y in the input bar); off, compile requests return nothing.",
        detail: None,
        keywords: &["compile", "processor"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Tui,
        apply: SettingApply::OnApply,
        destructive: false,
    },
    SettingSpec {
        id: SettingId::EditingMode,
        section: SettingsSection::EditingMode,
        label: "Editing mode",
        summary: "Standard edits like a normal text field (typing inserts, arrows move); Vim is the modal editing RSI was built around. Applies when you apply the page (w), with no restart; `unset` asks again at the next start.",
        detail: None,
        keywords: &["editing", "vim", "standard", "modal", "keys"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("editing_mode"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::DefaultModel,
        section: SettingsSection::ModelRoles,
        label: "Default model",
        summary: "Provider and model used for newly launched sessions.",
        detail: None,
        keywords: &["model", "default", "launch"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Tui,
        apply: SettingApply::Immediate,
        destructive: false,
    },
    SettingSpec {
        id: SettingId::TitleModel,
        section: SettingsSection::ModelRoles,
        label: "Title model",
        summary: "Provider and model that generate session titles (with a fallback model).",
        detail: None,
        keywords: &["title", "model"],
        kind: SettingKind::Edit,
        owner: SettingOwner::DaemonFields(&[
            "title_model_local",
            "title_model_provider",
            "title_model_base_url",
            "title_model_fallback",
        ]),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::PromptCompilerModel,
        section: SettingsSection::ModelRoles,
        label: "Prompt compiler model",
        summary: "Provider and model that compile and refine prompts.",
        detail: None,
        keywords: &["compile", "processor", "model"],
        kind: SettingKind::Edit,
        owner: SettingOwner::DaemonFields(&[
            "prompt_compile_model_local",
            "prompt_compile_model_provider",
            "prompt_compile_model_base_url",
        ]),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::MemoryModel,
        section: SettingsSection::ModelRoles,
        label: "Memory model",
        summary: "Provider and model that extract memory observations (and write session summaries while the Session summarizer follows it).",
        detail: None,
        keywords: &["memory", "observation", "model"],
        kind: SettingKind::Edit,
        owner: SettingOwner::DaemonFields(&[
            "memory_model_fallback",
            "memory_model_fallback_provider",
            "memory_model_fallback_base_url",
        ]),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::DreamModel,
        section: SettingsSection::ModelRoles,
        label: "Dream model",
        summary: "Provider and model that run memory consolidation and deduction.",
        detail: None,
        keywords: &["dream", "model"],
        kind: SettingKind::Edit,
        owner: SettingOwner::DaemonFields(&[
            "dream_model",
            "dream_model_provider",
            "dream_model_base_url",
        ]),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ClassifierModel,
        section: SettingsSection::ModelRoles,
        label: "Stall classifier model",
        summary: "Provider and model the stall classifier calls to judge a stalled session.",
        detail: Some(
            "Any provider or custom OpenAI-compatible provider works; a Local pick runs on the classifier's own endpoint. The next classification uses the saved pick; an in-flight classification keeps its model. The classifier's thresholds live in AGENT AUTOMATION ▸ Stall Detection.",
        ),
        keywords: &["classifier", "stall", "model", "provider"],
        kind: SettingKind::Edit,
        owner: SettingOwner::DaemonFields(&[
            "stall_classifier_model",
            "stall_classifier_model_provider",
            "stall_classifier_model_base_url",
        ]),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::SessionSummaryModel,
        section: SettingsSection::ModelRoles,
        label: "Session summarizer model",
        summary: "Provider and model that write rolling session summaries; until one is picked it follows the Memory model.",
        detail: Some(
            "Picking the Memory model's own provider and model makes it follow the Memory model again.",
        ),
        keywords: &["summary", "summarizer", "session", "model"],
        kind: SettingKind::Edit,
        owner: SettingOwner::DaemonFields(&[
            "session_summary_model",
            "session_summary_model_provider",
            "session_summary_model_base_url",
        ]),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ApiProviders,
        section: SettingsSection::ApiProviders,
        label: "API providers",
        summary: "OpenAI-compatible endpoints and keys offered by model selection; a adds, Enter edits, d deletes.",
        detail: None,
        keywords: &["provider", "openai", "endpoint", "api key"],
        kind: SettingKind::DynamicList,
        owner: SettingOwner::Tui,
        apply: SettingApply::Immediate,
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ProviderProfile,
        section: SettingsSection::ApiRoutes,
        label: "Provider profile",
        summary: "all launches every provider as before; aws_only allows only Claude Code on Amazon Bedrock (a Bedrock Claude model id), refuses every other launch with provider_profile_refused, and filters the model pickers. Set the AWS region and Bedrock key with :aws-setup.",
        detail: Some(
            "Checked at every launch, continuation, rotation and spawn. Under aws_only a Claude launch that names no model runs us.anthropic.claude-sonnet-5-v1:0.",
        ),
        keywords: &[
            "provider", "profile", "aws", "bedrock", "claude", "only", "restrict",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("provider_profile"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::BedrockRegion,
        section: SettingsSection::ApiRoutes,
        label: "Bedrock region",
        summary: "AWS region for Amazon Bedrock calls, for example us-east-1. Empty clears it and falls back to AWS_REGION read at daemon start or the aws configure region. Enter opens a text editor; :aws-setup <region> writes the same setting.",
        detail: Some(
            "Validated on write (a region such as us-east-1 or eu-central-1; anything else is refused with the daemon's reason). Read at each new Bedrock launch and check, so it applies at the next Bedrock launch with no restart; running sessions keep the region they started with. Required by the aws_only provider profile.",
        ),
        keywords: &[
            "bedrock",
            "region",
            "aws",
            "us-east-1",
            "amazon",
            "aws-setup",
        ],
        kind: SettingKind::Action,
        owner: SettingOwner::Daemon("bedrock_region"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::OpenRouterRoute,
        section: SettingsSection::ApiRoutes,
        label: "OpenRouter engine",
        summary: "Choose the engine for new OpenRouter sessions. Read or set a model override with :openrouter-route <model> [codex_cli|harness|default].",
        detail: None,
        keywords: &["openrouter", "route", "harness", "codex"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("api_route.openrouter"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::BedrockRoute,
        section: SettingsSection::ApiRoutes,
        label: "Bedrock engine",
        summary: "Choose the default engine for new Bedrock sessions: codex_cli runs GPT in Codex and Claude in Claude Code; harness runs both in RSI's Harness. The Claude and GPT engine rows override it per model family.",
        detail: None,
        keywords: &["bedrock", "route", "harness", "codex", "claude", "aws"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("api_route.bedrock"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::BedrockClaudeEngine,
        section: SettingsSection::ApiRoutes,
        label: "Bedrock Claude engine",
        summary: "Choose the engine for new Bedrock Claude sessions: claude_code runs Claude Code on Bedrock, harness runs RSI's Harness, inherit follows the Bedrock engine row.",
        detail: None,
        keywords: &[
            "bedrock",
            "claude",
            "claude code",
            "engine",
            "harness",
            "aws",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("api_route.bedrock_claude"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::BedrockGptEngine,
        section: SettingsSection::ApiRoutes,
        label: "Bedrock GPT engine",
        summary: "Choose the engine for new Bedrock GPT sessions: codex runs the Codex CLI on Bedrock, harness runs RSI's Harness, inherit follows the Bedrock engine row.",
        detail: None,
        keywords: &[
            "bedrock", "gpt", "openai", "codex", "engine", "harness", "aws",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("api_route.bedrock_gpt"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ApiRouteFallbackOpenRouter,
        section: SettingsSection::ApiRoutes,
        label: "OpenRouter Codex fallback",
        summary: "Allow a failed Harness preflight to launch OpenRouter through Codex CLI. Off (default): the launch fails loudly and never runs on Codex.",
        detail: None,
        keywords: &["openrouter", "route", "fallback", "codex", "harness"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("api_route.fallback.openrouter"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ApiRouteFallbackBedrock,
        section: SettingsSection::ApiRoutes,
        label: "Bedrock Codex fallback",
        summary: "Allow a failed Harness preflight to launch Bedrock through Codex CLI. The legacy api_route.fallback key is an alias of this setting.",
        detail: None,
        keywords: &["bedrock", "route", "fallback", "codex", "aws"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("api_route.fallback.bedrock"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::OpenRouterContextBudget,
        section: SettingsSection::ApiRoutes,
        label: "OpenRouter context budget (0 off)",
        summary: "Live-context tokens at which an OpenRouter session compacts; 0 keeps the model's own limit.",
        detail: None,
        keywords: &[
            "openrouter",
            "context",
            "budget",
            "compact",
            "cost",
            "tokens",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("openrouter_context_budget_tokens"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::DuplicateIssueDecision,
        section: SettingsSection::ApiRoutes,
        label: "Duplicate-at-filing decision",
        summary: "Decision model asked whether a new agent Issue duplicates an open one; default is empty (off: nothing is sent). Enter opens a text editor: off|shadow|act model=<id> endpoint=<URL> [act=0.95] [related=0.6] [topology=on].",
        detail: Some(
            "off logs each filing and its ten closest open Issues locally. shadow also asks the model and obeys nothing. act attaches the report as evidence to the chosen Issue at or above act, names it as possibly_related at or above related, and files normally otherwise; it stays in shadow until 200 answers are logged and the newest proposals at act are 95% correct, and keeps 5% of filings on the old path. Without endpoint nothing is sent. endpoint=https://openrouter.ai/api/alpha/decisions sends the redacted Issue text off this host under the OpenRouter spend cap; any other endpoint must be on this host and gets no credential. Never attached: P1, andon, operator-request and failure-signature reports. Reports: seed-rpc GetDecisionReport and RunDecisionReplay.",
        ),
        keywords: &[
            "decision",
            "duplicate",
            "issue",
            "jev",
            "shadow",
            "openrouter",
        ],
        kind: SettingKind::Action,
        owner: SettingOwner::Daemon("decision_duplicate_issue"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ProviderCredentialSlots,
        section: SettingsSection::ProviderKeys,
        label: "Provider credential slots",
        summary: "Twenty-three masked vault slots; s sets, r rotates, c checks, d clears after confirmation, and i imports from environment.",
        detail: None,
        keywords: &["provider", "credential", "key", "vault", "secret"],
        kind: SettingKind::DynamicList,
        owner: SettingOwner::DaemonState("key vault"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ClaudeBillingMode,
        section: SettingsSection::ProviderBilling,
        label: "Claude billing mode",
        summary: "Auto detects CLI login billing; subscription usage contributes tokens and plan windows, never billed dollars.",
        detail: Some(
            "Override auto with subscription, metered_api or cloud. Auto treats Claude OAuth and Codex ChatGPT as subscription, API-key logins as metered, and Bedrock routes as cloud. Unprobed CLI logins conservatively use subscription. This changes historical reads and budget gates immediately; stored provider estimates stay intact. Cloud routes always retain their dollar caps.",
        ),
        keywords: &["billing", "subscription", "plan", "metered", "cost"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("claude_billing_mode"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::CodexBillingMode,
        section: SettingsSection::ProviderBilling,
        label: "Codex billing mode",
        summary: "Auto detects CLI login billing; subscription usage contributes tokens and plan windows, never billed dollars.",
        detail: Some(
            "Override auto with subscription, metered_api or cloud. Auto treats Claude OAuth and Codex ChatGPT as subscription, API-key logins as metered, and Bedrock routes as cloud. Unprobed CLI logins conservatively use subscription. This changes historical reads and budget gates immediately; stored provider estimates stay intact. Cloud routes always retain their dollar caps.",
        ),
        keywords: &["billing", "subscription", "plan", "metered", "cost"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("codex_billing_mode"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::CodexAppServerBillingMode,
        section: SettingsSection::ProviderBilling,
        label: "CodexAppServer billing mode",
        summary: "Auto detects CLI login billing; subscription usage contributes tokens and plan windows, never billed dollars.",
        detail: Some(
            "Override auto with subscription, metered_api or cloud. Auto treats Claude OAuth and Codex ChatGPT as subscription, API-key logins as metered, and Bedrock routes as cloud. Unprobed CLI logins conservatively use subscription. This changes historical reads and budget gates immediately; stored provider estimates stay intact. Cloud routes always retain their dollar caps.",
        ),
        keywords: &["billing", "subscription", "plan", "metered", "cost"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("codexappserver_billing_mode"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::PioneerBillingMode,
        section: SettingsSection::ProviderBilling,
        label: "Pioneer billing mode",
        summary: "Auto detects CLI login billing; subscription usage contributes tokens and plan windows, never billed dollars.",
        detail: Some(
            "Override auto with subscription, metered_api or cloud. Auto treats Claude OAuth and Codex ChatGPT as subscription, API-key logins as metered, and Bedrock routes as cloud. Unprobed CLI logins conservatively use subscription. This changes historical reads and budget gates immediately; stored provider estimates stay intact. Cloud routes always retain their dollar caps.",
        ),
        keywords: &["billing", "subscription", "plan", "metered", "cost"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("pioneer_billing_mode"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::AntigravityBillingMode,
        section: SettingsSection::ProviderBilling,
        label: "Antigravity billing mode",
        summary: "Auto detects CLI login billing; subscription usage contributes tokens and plan windows, never billed dollars.",
        detail: Some(
            "Override auto with subscription, metered_api or cloud. Auto treats Claude OAuth and Codex ChatGPT as subscription, API-key logins as metered, and Bedrock routes as cloud. Unprobed CLI logins conservatively use subscription. This changes historical reads and budget gates immediately; stored provider estimates stay intact. Cloud routes always retain their dollar caps.",
        ),
        keywords: &["billing", "subscription", "plan", "metered", "cost"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("antigravity_billing_mode"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ClaudePromptCacheTtl,
        section: SettingsSection::ProviderBilling,
        label: "Claude prompt-cache TTL",
        summary: "Prompt-cache lifetime each new Claude CLI turn asks for: 1h (the default), 5m, or cli_default (the CLI decides; it falls to 5m when the account draws usage credits).",
        detail: Some(
            "Sets CLAUDE_CODE_PROMPT_CACHE_TTL on every fresh and resumed Claude CLI turn (#7689); cli_default leaves it unset. Subagents keep the CLI default. RSI's park and wake timing (#7524, #7607) assumes the 1-hour cache; on usage credits a 1-hour cache write costs 2x the input price instead of 1.25x.",
        ),
        keywords: &["claude", "prompt", "cache", "ttl", "1h", "5m", "credits"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("claude_prompt_cache_ttl"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ClaudePromptCacheKeepalive,
        section: SettingsSection::ProviderBilling,
        label: "Claude prompt-cache keep-alive",
        summary: "Keep an idle Claude session parked on a when.jobs_terminal wake warm: 55 minutes after its last provider call the daemon resumes it once with a one-word keep-alive, at most twice per park (default off).",
        detail: Some(
            "#7607: a session parked over an hour on a running job re-sent its whole context at the cache-write price when the job ended. The keep-alive is a cache read instead. Never sent during a deploy hold, a provider usage hold or an operator pause, to a session at its context cap, or while SEED_OFFLINE is set.",
        ),
        keywords: &[
            "claude",
            "prompt",
            "cache",
            "keepalive",
            "keep-alive",
            "park",
            "job",
            "wake",
        ],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("claude_prompt_cache_keepalive"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::SubscriptionSessionCostBoundUsd,
        section: SettingsSection::ProviderBilling,
        label: "Subscription session cost bound (USD)",
        summary: "API list-price equivalent, in USD, at which one run of a subscription-billed or metered Codex or Harness session is stopped. 0 (the default) means the built-in bound of 200 USD; no such run is unbounded. Enter opens a text editor.",
        detail: Some(
            "The daemon prices the tokens each run reports at the model's list price (a model with no documented price counts at 5/25 USD per million input/output tokens). Reaching the bound ends the session as failed with the stop reason cost_bound:subscription_session, which is not retried; a later resume starts a new run with a new count. A metered Codex or Harness session is held to the same bound and ends with the stop reason cost_bound:metered_session, where the list price is what the provider bills.",
        ),
        keywords: &[
            "subscription",
            "session",
            "spend",
            "cost",
            "bound",
            "cap",
            "usd",
        ],
        kind: SettingKind::Action,
        owner: SettingOwner::Daemon("subscription_session_cost_bound_usd"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ModelControlMode,
        section: SettingsSection::ModelControl,
        label: "Model control mode",
        summary: "Daemon-wide model control: normal, pause-background, deny-paid, local-only or stop-all.",
        detail: None,
        keywords: &["model control", "pause", "deny paid", "local only"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::DaemonState("model control"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::EmergencyStop,
        section: SettingsSection::ModelControl,
        label: "Emergency stop",
        summary: "Immediately denies new paid work and cancels every live model invocation.",
        detail: None,
        keywords: &["stop", "emergency", "cancel"],
        kind: SettingKind::Action,
        owner: SettingOwner::DaemonState("model control"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: true,
    },
    SettingSpec {
        id: SettingId::MaxChildEffort,
        section: SettingsSection::ModelControl,
        label: "Orchestration max child effort",
        summary: "Ceiling on the reasoning effort a spawned child agent may request at admission.",
        detail: None,
        keywords: &["effort", "child", "orchestration"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("orchestration_max_child_effort"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ProviderLaunchClaude,
        section: SettingsSection::ModelControl,
        label: "Claude launches",
        summary: "On (default): RSI may launch Claude sessions. Off: every new Claude launch, continuation and spawn is refused with provider_switched_off, and manager grants, auto-dispatch and reviewer selection treat Claude as ungranted until it is switched back on.",
        detail: Some(
            "Operator only (managers cannot adjust it). Read at every launch check, so a running Claude session is refused at its next continuation; the provider status reports launch_admission refused with provider_switched_off.",
        ),
        keywords: &["provider", "launch", "switch", "off", "disable", "claude"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("provider_launch.claude"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ProviderLaunchCodex,
        section: SettingsSection::ModelControl,
        label: "Codex launches",
        summary: "On (default): RSI may launch Codex sessions. Off: every new Codex launch, continuation and spawn is refused with provider_switched_off, and manager grants, auto-dispatch and reviewer selection treat Codex as ungranted until it is switched back on.",
        detail: Some(
            "Operator only (managers cannot adjust it). Read at every launch check, so a running Codex session is refused at its next continuation; the provider status reports launch_admission refused with provider_switched_off.",
        ),
        keywords: &["provider", "launch", "switch", "off", "disable", "codex"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("provider_launch.codex"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ProviderLaunchPioneer,
        section: SettingsSection::ModelControl,
        label: "Pioneer launches",
        summary: "On (default): RSI may launch Pioneer sessions. Off: every new Pioneer launch, continuation and spawn is refused with provider_switched_off, and manager grants, auto-dispatch and reviewer selection treat Pioneer as ungranted until it is switched back on.",
        detail: Some(
            "Operator only (managers cannot adjust it). Read at every launch check, so a running Pioneer session is refused at its next continuation; the provider status reports launch_admission refused with provider_switched_off.",
        ),
        keywords: &["provider", "launch", "switch", "off", "disable", "pioneer"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("provider_launch.pioneer"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ProviderLaunchOpenRouter,
        section: SettingsSection::ModelControl,
        label: "OpenRouter launches",
        summary: "On (default): RSI may launch OpenRouter sessions. Off: every new OpenRouter launch, continuation and spawn is refused with provider_switched_off, and manager grants, auto-dispatch and reviewer selection treat OpenRouter as ungranted until it is switched back on.",
        detail: Some(
            "Operator only (managers cannot adjust it). Read at every launch check, so a running OpenRouter session is refused at its next continuation; the provider status reports launch_admission refused with provider_switched_off.",
        ),
        keywords: &[
            "provider",
            "launch",
            "switch",
            "off",
            "disable",
            "openrouter",
        ],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("provider_launch.openrouter"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ProviderLaunchBedrock,
        section: SettingsSection::ModelControl,
        label: "Bedrock launches",
        summary: "On (default): RSI may launch Bedrock sessions. Off: every new Bedrock launch, continuation and spawn is refused with provider_switched_off, and manager grants, auto-dispatch and reviewer selection treat Bedrock as ungranted until it is switched back on.",
        detail: Some(
            "Operator only (managers cannot adjust it). Read at every launch check, so a running Bedrock session is refused at its next continuation; the provider status reports launch_admission refused with provider_switched_off.",
        ),
        keywords: &["provider", "launch", "switch", "off", "disable", "bedrock"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("provider_launch.bedrock"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ProviderLaunchLocal,
        section: SettingsSection::ModelControl,
        label: "Local launches",
        summary: "On (default): RSI may launch Local sessions. Off: every new Local launch, continuation and spawn is refused with provider_switched_off, and manager grants, auto-dispatch and reviewer selection treat Local as ungranted until it is switched back on.",
        detail: Some(
            "Operator only (managers cannot adjust it). Read at every launch check, so a running Local session is refused at its next continuation; the provider status reports launch_admission refused with provider_switched_off.",
        ),
        keywords: &["provider", "launch", "switch", "off", "disable", "local"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("provider_launch.local"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ProviderLaunchAntigravity,
        section: SettingsSection::ModelControl,
        label: "Antigravity launches",
        summary: "On (default): RSI may launch Antigravity sessions. Off: every new Antigravity launch, continuation and spawn is refused with provider_switched_off, and manager grants, auto-dispatch and reviewer selection treat Antigravity as ungranted until it is switched back on.",
        detail: Some(
            "Operator only (managers cannot adjust it). Read at every launch check, so a running Antigravity session is refused at its next continuation; the provider status reports launch_admission refused with provider_switched_off.",
        ),
        keywords: &[
            "provider",
            "launch",
            "switch",
            "off",
            "disable",
            "antigravity",
        ],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("provider_launch.antigravity"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ProviderLaunchCodexAppServer,
        section: SettingsSection::ModelControl,
        label: "Codex app-server launches",
        summary: "On (default): RSI may launch Codex app-server sessions. Off: every new Codex app-server launch, continuation and spawn is refused with provider_switched_off, and manager grants, auto-dispatch and reviewer selection treat Codex app-server as ungranted until it is switched back on.",
        detail: Some(
            "Operator only (managers cannot adjust it). Read at every launch check, so a running Codex app-server session is refused at its next continuation; the provider status reports launch_admission refused with provider_switched_off.",
        ),
        keywords: &[
            "provider",
            "launch",
            "switch",
            "off",
            "disable",
            "app-server",
        ],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("provider_launch.codex_app_server"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ProviderLaunchHarness,
        section: SettingsSection::ModelControl,
        label: "Harness launches",
        summary: "On (default): RSI may launch Harness sessions. Off: every new Harness launch, continuation and spawn is refused with provider_switched_off, and manager grants, auto-dispatch and reviewer selection treat Harness as ungranted until it is switched back on.",
        detail: Some(
            "Operator only (managers cannot adjust it). Read at every launch check, so a running Harness session is refused at its next continuation; the provider status reports launch_admission refused with provider_switched_off.",
        ),
        keywords: &["provider", "launch", "switch", "off", "disable", "harness"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("provider_launch.harness"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ClaudeSubagentModel,
        section: SettingsSection::ProviderSubagents,
        label: "Claude subagent model",
        summary: "Model every Claude subagent runs on (empty = inherit the parent's model, today's behaviour). Enter opens a text editor.",
        detail: Some(
            "Sets CLAUDE_CODE_SUBAGENT_MODEL for new Claude processes, so subagents run on a cheaper model than the expensive parent. Use a Claude alias (haiku, sonnet, opus) or a full model id; the daemon refuses anything else. Empty sets nothing. A running session keeps the value it started with, and the session shows the effective setting once it starts.",
        ),
        keywords: &["claude", "subagent", "model", "cost", "cheaper", "inherit"],
        kind: SettingKind::Action,
        owner: SettingOwner::Daemon("claude_subagent_model"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ClaudeMaxConcurrentSubagents,
        section: SettingsSection::ProviderSubagents,
        label: "Claude max concurrent subagents",
        summary: "Cap on Claude subagents running at once, per session (0 = Claude Code's default of 20).",
        detail: Some(
            "Sets CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS for new Claude processes (1 to 100). 0 sets nothing. A running session keeps the value it started with, and the session shows the effective cap once it starts.",
        ),
        keywords: &[
            "claude",
            "subagent",
            "concurrent",
            "fan-out",
            "cap",
            "cost",
            "limit",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("claude_max_concurrent_subagents"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::CodexSubagentModel,
        section: SettingsSection::ProviderSubagents,
        label: "Codex subagent model",
        summary: "Model every Codex subagent runs on (empty = Codex's own default). Enter opens a text editor.",
        detail: Some(
            "Passes -c agents.default_subagent_model=MODEL on every codex exec and exec resume turn, so subagents run on a cheaper model than the parent. The daemon refuses anything that is not a plain model identifier. Empty passes nothing. The session shows the effective setting once it starts.",
        ),
        keywords: &["codex", "subagent", "model", "cost", "cheaper", "agents"],
        kind: SettingKind::Action,
        owner: SettingOwner::Daemon("codex_subagent_model"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::CodexMaxConcurrentSubagents,
        section: SettingsSection::ProviderSubagents,
        label: "Codex max concurrent subagents",
        summary: "Cap on Codex subagent threads running at once, per session (0 = Codex's default).",
        detail: Some(
            "Passes -c agents.max_concurrent_threads_per_session=N on every codex exec and exec resume turn (1 to 100). 0 passes nothing. The session shows the effective cap once it starts.",
        ),
        keywords: &[
            "codex",
            "subagent",
            "concurrent",
            "threads",
            "fan-out",
            "cap",
            "cost",
            "agents",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("codex_max_concurrent_subagents"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::SystemPromptPreset,
        section: SettingsSection::SystemPrompt,
        label: "System prompt preset",
        summary: "System-prompt preset applied to launches: Default, Concise, Code Only or Caveman.",
        detail: None,
        keywords: &["system prompt", "preset"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("system_prompt_preset"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::BudgetPolicies,
        section: SettingsSection::Budgets,
        label: "Budget policies",
        summary: "Daemon model budget policies; a adds, Enter edits, d deletes (an empty list shows the add hint).",
        detail: None,
        keywords: &["budget", "tokens", "limit"],
        kind: SettingKind::DynamicList,
        owner: SettingOwner::DaemonState("model budgets"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::UsageStats,
        section: SettingsSection::Usage,
        label: "Usage and telemetry",
        summary: "Read-only daemon usage and model-control telemetry.",
        detail: None,
        keywords: &["usage", "stats", "telemetry"],
        kind: SettingKind::ReadOnly,
        owner: SettingOwner::DaemonState("usage statistics"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::UsageActions,
        section: SettingsSection::Usage,
        label: "Stop-all and cancel",
        summary: "Destructive actions from the stats view: emergency stop-all and cancel a live invocation.",
        detail: None,
        keywords: &["stop", "cancel", "invocation"],
        kind: SettingKind::Action,
        owner: SettingOwner::DaemonState("model control"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: true,
    },
    SettingSpec {
        id: SettingId::CloudSpendStatus,
        section: SettingsSection::CloudSpend,
        label: "Cloud spend",
        summary: "Remote-gate spend estimate for today (UTC) and in total, with the last run, against the caps below.",
        detail: Some(
            "Read from the spend ledger (~/.rsi-seed/cloud/spend.md). The full per-run and per-day view is the GetCloudSpend RPC.",
        ),
        keywords: &["cloud", "spend", "budget", "aws", "gate", "remote"],
        kind: SettingKind::ReadOnly,
        owner: SettingOwner::DaemonState("cloud spend"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::CloudSpendStopLine,
        section: SettingsSection::CloudSpend,
        label: "Cloud spend stop line (USD)",
        summary: "Cumulative remote-gate spend at which a new remote run is refused.",
        detail: Some(
            "Whole dollars. -/+ step through presets (to 200); Enter types any value from 1 to 100000. Editing this row leaves the daily cap alone. Replaces the stop line in the spend ledger header; rsi-cloud spend reads it from the caps file the daemon writes.",
        ),
        keywords: &["cloud", "spend", "budget", "stop", "grant", "gate"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("cloud_spend_stop_line_usd"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::CloudSpendDailyCap,
        section: SettingsSection::CloudSpend,
        label: "Cloud spend daily cap (USD)",
        summary: "Remote-gate spend per UTC day at which a new remote run is refused.",
        detail: Some(
            "Whole dollars. -/+ step through presets (to 100); Enter types any value from 1 to 100000. Editing this row leaves the stop line alone. The AWS Budget rsi-cloud-us-west-1-daily ($15) stays the external backstop.",
        ),
        keywords: &["cloud", "spend", "budget", "daily", "gate"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("cloud_spend_daily_cap_usd"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::CloudQaNoVerdictHours,
        section: SettingsSection::CloudSpend,
        label: "Cloud QA lane: suspend after no verdict (h)",
        summary: "Hours of failed cloud QA sweeps with no GREEN or RED verdict after which the cloud QA lane suspends and QA runs on the hub (0 off, else 6-168, default 24).",
        detail: Some(
            "The lane also suspends at once on spot_price_above_cap (AWS refuses the spot max price) and after 6 runs in a row with the same typed failure, whatever this value. While suspended, rolling health and the health_anomaly wake name the reason; one probe a day tries the cloud again, and a GREEN or RED verdict (a probe, or a QA cloud_sweep a manager or the operator submits) re-arms the lane. Read at each QA placement.",
        ),
        keywords: &[
            "cloud", "qa", "sweep", "suspend", "verdict", "spot", "breaker", "lane",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("cloud_qa_no_verdict_hours"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::OpenRouterSpendStatus,
        section: SettingsSection::CloudSpend,
        label: "OpenRouter spend ceiling",
        summary: "The armed OpenRouter ceiling: spent since arming, what is left and the state (off, ok, warn, reached, probe_stale).",
        detail: Some(
            "Spend is the OpenRouter account usage the daemon probes (at most once a minute) plus the cost of the calls settled since, minus the usage recorded when the cap was armed. The agent read is spend_cap on the openrouter entry of AgentGetProviderStatus.",
        ),
        keywords: &["openrouter", "spend", "ceiling", "budget", "cap", "usage"],
        kind: SettingKind::ReadOnly,
        owner: SettingOwner::DaemonState("openrouter spend"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::OpenRouterSpendCap,
        section: SettingsSection::CloudSpend,
        label: "OpenRouter spend cap (USD)",
        summary: "USD of OpenRouter spend, counted from the moment this is armed, at which the daemon stops OpenRouter-billed work. 0 (the default) is off. Enter opens a text editor.",
        detail: Some(
            "Arming (0 to a positive amount) takes a fresh probe of the OpenRouter account usage and records it as the baseline; the stop line is baseline + cap, and a failed probe refuses to arm. Changing an armed cap keeps its baseline; 0 turns it off and forgets the baseline. While armed, OpenRouter-billed launches (the OpenRouter provider on any route, and Harness sessions on the OpenRouter endpoint) are refused with openrouter_spend_cap_reached once spend plus a small per-launch reserve reaches the stop line, and also refused (openrouter_spend_cap_probe_stale) whenever the account usage could not be probed for five minutes; a running Harness session ends at its next model call past the line.",
        ),
        keywords: &[
            "openrouter",
            "spend",
            "ceiling",
            "budget",
            "cap",
            "usd",
            "limit",
            "stop",
        ],
        kind: SettingKind::Action,
        owner: SettingOwner::Daemon("openrouter_spend_cap_usd"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::OpenRouterSpendWarnPct,
        section: SettingsSection::CloudSpend,
        label: "OpenRouter spend warn line (%)",
        summary: "Percent of the OpenRouter cap at which the manager gets one notice per arming.",
        detail: None,
        keywords: &["openrouter", "spend", "warn", "notice", "percent"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("openrouter_spend_warn_pct"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::RetryOnFailure,
        section: SettingsSection::RetriesRecovery,
        label: "Retry on failure",
        summary: "Kill-switch for durable automatic retry of failed sessions.",
        detail: None,
        keywords: &["retry", "failure"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("retry_enabled"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::RetryMaxBackoff,
        section: SettingsSection::RetriesRecovery,
        label: "Retry max backoff",
        summary: "Upper bound, in milliseconds, on the delay between automatic retries.",
        detail: None,
        keywords: &["retry", "backoff", "delay"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("retry_max_backoff_ms"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::RetryOnStall,
        section: SettingsSection::RetriesRecovery,
        label: "Retry on stall",
        summary: "Runs the stall-retry handler that relaunches stalled sessions.",
        detail: None,
        keywords: &["retry", "stall"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("retry_on_stall"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ReconciliationLoop,
        section: SettingsSection::RetriesRecovery,
        label: "Reconciliation loop",
        summary: "Runs the background loop that reconciles session liveness and consistency.",
        detail: None,
        keywords: &["reconciliation", "liveness"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("reconciliation_enabled"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ErrorDispositionEnabled,
        section: SettingsSection::RetriesRecovery,
        label: "Resolve errored sessions",
        summary: "Automatically soft-delete empty failures, resume infrastructure interruptions and archive final errors while retaining diagnosis and work.",
        detail: None,
        keywords: &["error", "failed", "interrupted", "recovery"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("error_disposition_enabled"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ErrorDispositionGraceMinutes,
        section: SettingsSection::RetriesRecovery,
        label: "Error grace (minutes)",
        summary: "Minimum terminal age before disposition (1-1440 minutes, default 15).",
        detail: None,
        keywords: &["error", "failed", "interrupted", "recovery"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("error_disposition_grace_minutes"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ErrorDispositionContinuationBudget,
        section: SettingsSection::RetriesRecovery,
        label: "Error continuations per day",
        summary: "Maximum daemon continuations per session in 24 hours (0-10, default 3); drains hold continuations.",
        detail: None,
        keywords: &["error", "failed", "interrupted", "recovery"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("error_disposition_continuation_budget"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ContextRotation,
        section: SettingsSection::ContextRotation,
        label: "Context rotation",
        summary: "Near its limit, asks a manager or Epic lead to pass its seat at the next idle boundary; workers keep going on native compaction.",
        detail: Some("Manual rotation still works for any session."),
        keywords: &["rotation", "context"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("context_rotation_enabled"),
        apply: SettingApply::Daemon(ApplyClass::PartialLive),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ContextRotationGlobalPct,
        section: SettingsSection::ContextRotation,
        label: "Context rotation threshold (global)",
        summary: "Overrides Claude Code and Codex rotation thresholds when set.",
        detail: Some("Default clears the override; choose 1–99%."),
        keywords: &["rotation", "context", "threshold", "global"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("context_rotation_global_pct"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ContextRotationClaudePct,
        section: SettingsSection::ContextRotation,
        label: "Context rotation threshold (Claude Code)",
        summary: "Claude Code rotation threshold when no global override is set.",
        detail: Some("Default uses the built-in 65%; choose 1–99%."),
        keywords: &["rotation", "context", "threshold", "claude"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("context_rotation_claude_pct"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ContextRotationCodexPct,
        section: SettingsSection::ContextRotation,
        label: "Context rotation threshold (Codex)",
        summary: "Codex, Pioneer and Codex App Server rotation threshold when no global override is set.",
        detail: Some("Default uses the built-in 65%; choose 1–99%."),
        keywords: &["rotation", "context", "threshold", "codex", "pioneer"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("context_rotation_codex_pct"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::CoordinatorContextCap,
        section: SettingsSection::ContextRotation,
        label: "Coordinator context cap (0 off, 1-100 = % of window)",
        summary: "Live context at which a manager seat, area manager, Epic lead or global manager is rotated with a daemon-written handoff. Read or set a provider or model override with :context-cap <Provider[/model]> [pct|tokens|default].",
        detail: Some(
            "Default 60 (60% of the session's known context window). Values 1-100 are a percentage of the window, 32000-2000000 are tokens, 0 turns it off. An unknown window disables percentage caps. Needs context rotation on.",
        ),
        keywords: &[
            "rotation",
            "context",
            "cap",
            "coordinator",
            "manager",
            "lead",
            "handoff",
            "tokens",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("coordinator_context_cap_tokens"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ManagerMaxTurnsPerHour,
        section: SettingsSection::ContextRotation,
        label: "Manager wake-turn cap (per hour, 0 off)",
        summary: "Wake-driven turns a manager seat may start per rolling hour before the daemon coalesces its routine notices (a lead's state, work rows, non-blocked intents) into the next free slot (0 off, else 1-60, default 0).",
        detail: Some(
            "A manager cannot refuse a wake, so a turn-rate cap in prose does not hold. With a cap set, a seat that has used it keeps routine-only deliveries armed and reads them in one coalesced turn when a turn ages out of the hour. Mail, operator answers, failures, gates, merge-queue and satellite outcomes and safety anomalies are never held; one delivered past a spent cap is counted as a bypass. The seat's turns used, coalesced wakes and bypasses show in its coordinator budget (authority catalog and the global manager seat views). It applies to the next delivery; a self-armed wake (a job end or timer the seat set) is not held.",
        ),
        keywords: &[
            "manager", "seat", "turn", "wake", "rate", "cap", "hour", "coalesce", "budget",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("manager_max_turns_per_hour"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::WorkerContextCap,
        section: SettingsSection::ContextRotation,
        label: "Worker context cap (0 off, 1-100 = % of window)",
        summary: "Live context at which a worker with a launching manager or Epic lead is told to pass the baton (commit, append a handoff to its Issue, end its turn) and its launcher gets a worker_context_cap notice; a child session with no such launcher is stopped with a typed failure instead. Read or set a provider or model override with :worker-context-cap <Provider[/model]> [pct|tokens|default].",
        detail: Some(
            "Default 60 (60% of the session's known context window). Values 1-100 are a percentage of the window, 32000-2000000 are tokens, 0 turns it off. Managers may propose it within operator bounds.",
        ),
        keywords: &[
            "context", "cap", "worker", "baton", "handoff", "tokens", "percent",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("worker_context_cap_tokens"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ProviderLifecycleHooks,
        section: SettingsSection::ContextRotation,
        label: "Provider lifecycle hooks",
        summary: "Lifecycle hooks a new Claude or Codex session installs beyond the custody and mail hooks: none (default), or any set of StopFailure, PreCompact and SessionStart.",
        detail: Some(
            "StopFailure (Claude) records an API error that ended a turn as a typed provider-error row; PreCompact (Claude and Codex) records that the provider is about to compact the context, so the baton/handoff logic can act before it does. SessionStart (Claude and Codex) delivers the session's RSI preamble as hook context instead of the start of the first prompt, within the provider's 10,000-character cap per hook. Claude splits long preambles at startup part boundaries into labelled chunks with one handler each; an indivisible part that cannot fit stays in the prompt. Delivery is recorded after every chunk is claimed; a preamble the hook did not deliver goes back in the next turn's prompt. Each hook runs RSI's own seed-rpc hook command through the same per-session --settings / -c hooks.* path as the custody and mail hooks (Codex trusts it by key and hash, checked by the contract canary). A hook that fails to run is skipped: it never blocks or ends a session. none installs exactly the custody and mail hooks.",
        ),
        keywords: &[
            "provider",
            "lifecycle",
            "hook",
            "stopfailure",
            "precompact",
            "compaction",
            "baton",
            "claude",
            "codex",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("provider_lifecycle_hooks"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::HarnessCompactionReset,
        section: SettingsSection::ContextRotation,
        label: "Harness context reset",
        summary: "Model families (Harness sessions only) that compact by reset: at a small conversation budget the model writes a structured handoff recap and the conversation restarts from the system prompt, the task and instructions word for word, and the recap. Default is empty (off: the summary compaction near the window). Enter opens a text editor: family:LIMIT/THRESHOLD in tokens, e.g. deep_seek:48k/36k,all:32k/24k, or as a percent of the session context window, e.g. all:20% or open_ai:24%/18% (#8122); a threshold alone takes a limit of four thirds of it.",
        detail: Some(
            "Families: all, base, anthropic, open_ai, deep_seek, z_ai, google; a named family wins over all. The threshold counts the conversation, not the fixed system prompt and tool list. The recap is written inside the live conversation with the same tools so it can reuse the prompt cache. Harness refuses client tool calls and records any hosted calls the provider runs. A recap that fails or would not fit falls back to summary compaction. Each reset is recorded on the session's compaction row (tokens before and after, recap size, step). After arXiv 2611.05306; start loose (48k or 32k) on low-cost models (#7487). A launch whose agent role names research gets a threshold of at least 96k (at most a quarter of the model window). A bench run's own [compaction] overlay wins. Read at launch, so running sessions keep the value they started with.",
        ),
        keywords: &[
            "harness",
            "compaction",
            "reset",
            "recap",
            "handoff",
            "context",
            "tokens",
            "eocc",
        ],
        kind: SettingKind::Action,
        owner: SettingOwner::Daemon("harness_compaction_reset"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::HarnessRecallFamilies,
        section: SettingsSection::ContextRotation,
        label: "Harness recall families",
        summary: "Model families (Harness sessions only) whose sessions get the recall tool after a context reset: each reset keeps what it drops as numbered events, the recap names their range, and recall searches or range-reads them and reads a stored output by its handle. Default is empty (off). Enter opens a text editor: type all, or a comma-separated list of base, anthropic, open_ai, deep_seek, z_ai, google.",
        detail: Some(
            "Only a session that compacts by reset (Harness context reset) is offered the tool, because only a reset fills the archive it reads; a family named here without a reset budget is unchanged. The archive is held in memory by one launch (one turn), capped at 8 MiB with the oldest events leaving first, so recall answers unavailable for events an earlier turn or a daemon restart dropped. Each answer is bounded (16 KiB) and opens with a status line naming where the text came from. A session's own tool policy can still refuse the tool, and a bench run is not changed by this setting (#7515). Read at launch, so running sessions keep the value they started with.",
        ),
        keywords: &[
            "harness", "recall", "reset", "archive", "history", "family", "families", "context",
        ],
        kind: SettingKind::Action,
        owner: SettingOwner::Daemon("harness_recall_families"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::StallDetection,
        section: SettingsSection::StallDetection,
        label: "Stall detection",
        summary: "Runs the stall detector that flags sessions which stop making progress.",
        detail: None,
        keywords: &["stall", "detector"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("stall_detection_enabled"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::StallClassifier,
        section: SettingsSection::StallDetection,
        label: "Stall classifier",
        summary: "Asks a model whether a flagged session is really stalled before nudging it.",
        detail: Some(
            "Turning it on or off applies to the next detector tick and received signal. The classifier model is edited in MODELS ▸ Model Roles.",
        ),
        keywords: &["classifier", "stall", "nudge"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("stall_classifier_enabled"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ClassifierIdleClaude,
        section: SettingsSection::StallDetection,
        label: "Classifier idle threshold (Claude)",
        summary: "Idle seconds before the classifier considers a Claude session stalled.",
        detail: None,
        keywords: &["classifier", "idle", "claude"],
        kind: SettingKind::Edit,
        owner: SettingOwner::Daemon("stall_classifier_idle_secs"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ClassifierIdleCodex,
        section: SettingsSection::StallDetection,
        label: "Classifier idle threshold (Codex)",
        summary: "Idle seconds before the classifier considers a Codex session stalled.",
        detail: None,
        keywords: &["classifier", "idle", "codex"],
        kind: SettingKind::Edit,
        owner: SettingOwner::Daemon("stall_classifier_idle_secs_codex"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ClassifierCooldown,
        section: SettingsSection::StallDetection,
        label: "Classifier cooldown",
        summary: "Minimum seconds between classifier nudges to one session.",
        detail: None,
        keywords: &["classifier", "cooldown"],
        kind: SettingKind::Edit,
        owner: SettingOwner::Daemon("stall_classifier_cooldown_secs"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ClassifierMaxPerSession,
        section: SettingsSection::StallDetection,
        label: "Classifier max per session",
        summary: "Cap on classifier nudges over one session's lifetime.",
        detail: None,
        keywords: &["classifier", "max"],
        kind: SettingKind::Edit,
        owner: SettingOwner::Daemon("stall_classifier_max_per_session"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ClassifierConfidenceFloor,
        section: SettingsSection::StallDetection,
        label: "Classifier confidence floor",
        summary: "Minimum classifier confidence before a nudge is sent.",
        detail: None,
        keywords: &["classifier", "confidence"],
        kind: SettingKind::Edit,
        owner: SettingOwner::Daemon("stall_classifier_confidence_floor"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::MemorySystem,
        section: SettingsSection::MemoryDreaming,
        label: "Memory system",
        summary: "OFF stops new memory work live; ON may require a daemon restart.",
        detail: Some(
            "OFF stops automatic indexing and new observation extraction while retaining existing index search, status and file reads. ON requires a daemon restart if no memory worker was started. An existing worker can resume on its next sync.",
        ),
        keywords: &["memory"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("memory_enabled"),
        apply: SettingApply::Daemon(ApplyClass::LiveOffRestartOn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::DreamConsolidation,
        section: SettingsSection::MemoryDreaming,
        label: "Dream consolidation",
        summary: "Enables periodic memory consolidation (dreaming).",
        detail: None,
        keywords: &["dream", "consolidation"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("dream_enabled"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ObservationThreshold,
        section: SettingsSection::MemoryDreaming,
        label: "Observation threshold",
        summary: "Number of new observations that triggers a consolidation cycle.",
        detail: None,
        keywords: &["dream", "observations", "threshold"],
        kind: SettingKind::Edit,
        owner: SettingOwner::Daemon("dream_observation_threshold"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::DreamCooldown,
        section: SettingsSection::MemoryDreaming,
        label: "Dream cooldown",
        summary: "Cooldown used by the next consolidation cycle; an existing cooldown keeps its deadline.",
        detail: None,
        keywords: &["dream", "cooldown"],
        kind: SettingKind::Edit,
        owner: SettingOwner::Daemon("dream_cooldown_secs"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::DreamIdle,
        section: SettingsSection::MemoryDreaming,
        label: "Dream idle wait",
        summary: "Idle seconds the daemon waits for before starting a consolidation cycle.",
        detail: None,
        keywords: &["dream", "idle"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("dream_idle_secs"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::DialecticEngine,
        section: SettingsSection::MemoryDreaming,
        label: "Dialectic engine",
        summary: "Enables the dialectic question engine behind :ask.",
        detail: None,
        keywords: &["dialectic", "ask"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("dialectic_enabled"),
        apply: SettingApply::Daemon(ApplyClass::DaemonRestart),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::TopologyExecutor,
        section: SettingsSection::Scheduling,
        label: "Durable topology executor",
        summary: "Kill switch for the durable topology executor (#634); off, no durable execution advances or recovers and live topology runs use the legacy in-memory runner.",
        detail: None,
        keywords: &["topology", "executor", "durable", "kill switch"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("topology_executor_enabled"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::AutoDispatchReadyIssues,
        section: SettingsSection::Scheduling,
        label: "Auto-dispatch ready Issues",
        summary: "Off by default; the operator turns it on (#7216). On, the daemon also launches ready Issues without the dispatch:auto label into their issue-pipeline starter (unassigned, never run before, no review, gate, research or closure-held label; one per project per tick under the seat's caps); off, only dispatch:auto Issues are dispatched. The dispatch:manual label opts one Issue out.",
        detail: None,
        keywords: &[
            "auto-dispatch",
            "dispatch",
            "issues",
            "pipeline",
            "topology",
        ],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("auto_dispatch_ready_issues"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::SleepHoldEnabled,
        section: SettingsSection::Scheduling,
        label: "Keep macOS awake while work is pending",
        summary: "macOS only: hold one idle-sleep assertion while a session or job runs or a wake is due soon; off or elsewhere it does nothing.",
        detail: Some(
            "While any session is running, any job is running or an enabled wake is due within the wake horizon, rsid holds one PreventUserIdleSystemSleep assertion (visible in `pmset -g assertions`) so the host does not idle-sleep and delay wakes or kill workers mid-turn. It releases it when none remain, when this is turned off and at daemon shutdown. A refused assertion is logged once and never blocks work. Lid-closed sleep on battery is not prevented. The live state (held, reason, since when) is `hub.sleep_hold` in GetDaemonInfo. Other platforms never hold one.",
        ),
        keywords: &[
            "sleep",
            "idle",
            "macos",
            "caffeinate",
            "awake",
            "assertion",
            "wake",
        ],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("sleep_hold_enabled"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::SleepHoldWakeHorizon,
        section: SettingsSection::Scheduling,
        label: "Sleep-hold wake horizon (seconds)",
        summary: "An enabled wake due within this many seconds keeps the host awake (0-86400, default 3600; 0 counts only overdue wakes).",
        detail: Some(
            "Read at every 15-second sample. Running sessions and jobs hold the assertion regardless of this value; it only decides how far ahead a scheduled wake counts. A wake already overdue always counts.",
        ),
        keywords: &["sleep", "idle", "macos", "wake", "horizon"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("sleep_hold_wake_horizon_secs"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::LateWakeThreshold,
        section: SettingsSection::Scheduling,
        label: "Late-wake threshold (minutes)",
        summary: "Record a wake that fires more than this many minutes after the time its owner set (0-1440, default 10; 0 records nothing).",
        detail: Some(
            "When the scheduler picks up a wake whose stored fire time is more than this many minutes in the past, it logs the wake with both the scheduled and the fired time and keeps it in a bounded in-memory list (the newest 32, reset when the daemon restarts). The list, the all-time count and this threshold are `hub.late_wakes` in GetDaemonInfo. Only wakes whose time the owner set count: predicate (`when`) wakes re-arm on their own evaluation schedule and are skipped, as are manual triggers. Read at each pickup, so a change applies at once.",
        ),
        keywords: &["wake", "late", "delay", "sleep", "schedule", "lateness"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("late_wake_threshold_mins"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::TopologyBuildNodes,
        section: SettingsSection::Scheduling,
        label: "Topology build nodes",
        summary: "Most topology build nodes the durable executor runs at once (1-16; the page cycles 1-4).",
        detail: None,
        keywords: &["topology", "build", "concurrency", "nodes"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("topology_max_concurrent_build_nodes"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::TopologyBulkFanout,
        section: SettingsSection::Scheduling,
        label: "Topology bulk fan-out on OpenRouter (0 off)",
        summary: "Minimum leaf count for OpenRouter topology bulk fan-out; 0 disables it.",
        detail: None,
        keywords: &["topology", "openrouter", "bulk", "fan-out"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("topology_bulk_fanout_min_openrouter"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ProgramHoldWhileChildren,
        section: SettingsSection::Scheduling,
        label: "Hold program wakes while children run",
        summary: "Program-mode masters' due resume wakes wait while their spawned children run, then deliver once per keep-alive window; the wake stays armed meanwhile.",
        detail: Some(
            "The held wake stays enabled and exact, so the no-idle invariant is unchanged. It delivers when the last child settles (the child watch wakes the master) or once when the window elapses; an operator trigger-now bypasses the hold. Non-program wakes are never held.",
        ),
        keywords: &["program", "hold", "wake", "children", "idle"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("program_hold_while_children_run"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ChildKeepaliveEnabled,
        section: SettingsSection::Scheduling,
        label: "Child keep-alive valve",
        summary: "Off by default. When on, an idle parent whose children keep running gets one same-session resume per window so it can unblock hung children.",
        detail: Some(
            "The valve inserts at most one daemon-owned one-shot Resume row per window, only for a Completed parent with no other enabled resume wake, pending question, approval, pause or capacity incident, and retires it undelivered if every child settled first. It never launches a Fresh session.",
        ),
        keywords: &["keepalive", "children", "resume", "wake", "hung"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("child_keepalive_enabled"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ChildKeepaliveWindow,
        section: SettingsSection::Scheduling,
        label: "Child keep-alive window (s)",
        summary: "Length of the keep-alive and hold window (300-21600 seconds, default 1500).",
        detail: None,
        keywords: &["keepalive", "window", "hold", "children"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("child_keepalive_window_secs"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::FollowAgentCreatedProjects,
        section: SettingsSection::Scheduling,
        label: "Follow agent-created projects",
        summary: "Switches to the new project's tab when an agent creates a project (AgentCreateProject).",
        detail: Some(
            "On (default): the TUI jumps to the tab of a project an agent just created and offers, in one key, to add it to the creating global manager's grant. Off: the project still appears in the tab bar and the grant offer still shows, but the view stays where it is.",
        ),
        keywords: &["project", "agent", "created", "follow", "tab", "grant"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("follow_agent_created_projects"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::HealthDiskUsedPct,
        section: SettingsSection::HealthAlerts,
        label: "Health alert: hub disk used (%)",
        summary: "Hub root filesystem use at or above which a manager's armed health_anomaly wake fires (0 off, else 50-99 %, default 90).",
        detail: Some(
            "A manager (project manager or portfolio seat) arms one `health_anomaly` wake instead of an hourly check-in turn. The daemon evaluates it every minute with no model call and resumes the manager once, naming each condition, when one holds: this one, a PM seat stuck behind a refused succession or over its rotation threshold, blocked or overrun topology work, a hot CPU, a satellite below its disk floor, a provider fault, or a red rolling QA no Issue tracks. Takes effect at the next evaluation.",
        ),
        keywords: &[
            "health", "disk", "alert", "anomaly", "safety", "manager", "wake",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("health_disk_used_pct"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::HealthThermal,
        section: SettingsSection::HealthAlerts,
        label: "Health alert: CPU hot (C)",
        summary: "CPU temperature that, held for three minutes, fires a manager's armed health_anomaly wake (0 off, else 60-110 C, default 80).",
        detail: Some(
            "Read from the hub's hottest CPU sensor (Linux hwmon). A host with no readable sensor never fires. This is separate from the job thermal hold, which stops new jobs at a higher temperature. Takes effect at the next evaluation.",
        ),
        keywords: &[
            "health",
            "thermal",
            "temperature",
            "hot",
            "alert",
            "tctl",
            "anomaly",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("health_thermal_c"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::HealthProviderWindowUsedPct,
        section: SettingsSection::HealthAlerts,
        label: "Health alert: provider window used (%)",
        summary: "Warn when a provider plan window is projected to exhaust before reset, above this utilization (0 off, else 1-100, default 70).",
        detail: Some(
            "Uses the faster of average burn since the window opened and recent observed burn, up to 24 hours. The warning names the provider, window, projected exhaustion and reset. Takes effect at the next health evaluation.",
        ),
        keywords: &[
            "health",
            "provider",
            "window",
            "usage",
            "reset",
            "exhaustion",
            "anomaly",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("health_provider_window_used_pct"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::HealthStuckMinutes,
        section: SettingsSection::HealthAlerts,
        label: "Health alert: work stuck (min)",
        summary: "Minutes a topology execution may stay blocked, a node attempt may run past its wall limit, or a red rolling QA may go untracked before health_anomaly fires (0 off, else 5-720, default 30).",
        detail: Some(
            "Counted from the moment the execution blocked, the attempt's execution deadline passed, or the red full-library QA run finished with no open Issue tracking it. Takes effect at the next evaluation.",
        ),
        keywords: &[
            "health", "stuck", "blocked", "alert", "qa", "topology", "anomaly",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("health_stuck_minutes"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::HealthQaLagHours,
        section: SettingsSection::HealthAlerts,
        label: "Health alert: QA lag (hours)",
        summary: "Hours a published rolling change may remain uncovered by full-library QA before an alert (0 off, 1-720, default 6).",
        detail: Some(
            "The oldest uncovered publication sets the age. An open qa Issue suppresses the alert. Takes effect at the next evaluation.",
        ),
        keywords: &["health", "qa", "rolling", "lag", "alert"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("health_qa_lag_hours"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::HealthNoIncrementHandoffs,
        section: SettingsSection::HealthAlerts,
        label: "Health alert: handoffs with nothing landed",
        summary: "Final handoffs an open Issue may collect since its first launch, with nothing of it landed, before health_anomaly names it to its manager (0 off, else 2-100, default 3).",
        detail: Some(
            "Raises issue_no_increment once per Issue: the manager re-plans it instead of relaunching it. A published queue entry of the Issue, or closing it, clears the alert. Standing, tracker and statement Issues are exempt. Takes effect at the next evaluation.",
        ),
        keywords: &["health", "issue", "handoff", "landed", "increment", "alert"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("health_no_increment_handoffs"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::HealthNoIncrementHandoffKb,
        section: SettingsSection::HealthAlerts,
        label: "Health alert: handoff text with nothing landed (KB)",
        summary: "KB of handoff text an open Issue may collect since its first launch, with nothing of it landed, before health_anomaly names it to its manager (0 off, else 8-4096, default 64).",
        detail: Some(
            "The second arm of issue_no_increment: it catches an Issue whose handoffs grow in size before they grow in number. Daemon notes and intake evidence are not counted. Takes effect at the next evaluation.",
        ),
        keywords: &[
            "health",
            "issue",
            "handoff",
            "text",
            "landed",
            "increment",
            "alert",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("health_no_increment_handoff_kb"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::IssueWorkerAutoEnqueue,
        section: SettingsSection::WorkerResults,
        label: "Auto-enqueue Rsi worker results",
        summary: "Queue verified low-risk Issue worker results for the Rsi project automatically (default on).",
        detail: Some(
            "Uses the appointed manager's queue authority and wake target. Requires the latest green scoped test, the pushed sandbox head and a clean merge. Migrations and review-required paths stay with the manager. Parked landing waits raise a manager notice even when automatic admission is held.",
        ),
        keywords: &["issue", "worker", "automatic", "landing", "queue"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("issue_worker_auto_enqueue_enabled"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::StructuredHandoffDefault,
        section: SettingsSection::WorkerResults,
        label: "Schema-validated topology handoffs",
        summary: "Makes every topology session node ask the harness to validate its repeated handoff's shape, as if marked structured_handoff (default off).",
        detail: Some(
            "When a topology node's handoff is refused (handoff_invalid), the daemon continues the same session once to repeat it. With this on (or on a node marked structured_handoff) that turn carries the handoff JSON Schema: Claude gets --json-schema, Codex gets --output-schema and -o, so the harness checks the shape before RSI parses it. The parser accepts the structured payload as the handoff and still accepts a free-text one. Off launches every turn exactly as before. The effect shows in the handoff_invalid_total and handoff_observed_total counters of AgentGetDaemonInfo, by provider and structured.",
        ),
        keywords: &[
            "handoff",
            "structured",
            "schema",
            "json",
            "topology",
            "claude",
            "codex",
            "invalid",
        ],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("structured_handoff_default"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::CodegraphIndexing,
        section: SettingsSection::CodeIntelligence,
        label: "Codegraph indexing",
        summary: "Indexes project source into the code graph used by code-intelligence views.",
        detail: None,
        keywords: &["codegraph", "index", "code intelligence"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("codegraph_indexing_enabled"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ProjectCodegraphIndexing,
        section: SettingsSection::CodeIntelligence,
        label: "Project codebase index",
        summary: "Open the project editor to switch codegraph indexing off or on per project (default on).",
        detail: Some(
            "Off skips indexing of the project, drops it from the codegraph registry (code search reads are refused for it) and raises no codegraph failure notices or health Issue. Use it for a project whose root cannot be indexed, such as a home directory. A project manager can also set it with AgentUpdateProject. The daemon picks the change up within seconds; turning it on indexes the project again.",
        ),
        keywords: &["project", "codegraph", "index", "code search", "indexing"],
        kind: SettingKind::Action,
        owner: SettingOwner::DaemonState("project.codegraph_indexing.v1/<project-id>"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::CodexSandbox,
        section: SettingsSection::ProviderIsolation,
        label: "Codex sandbox",
        summary: "Sandbox policy for new Codex processes: read-only, workspace-write or danger-full-access.",
        detail: None,
        keywords: &["codex", "sandbox"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("codex_sandbox_mode"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::CodexLiveCatalogTtl,
        section: SettingsSection::ProviderIsolation,
        label: "Codex live model catalog TTL (s)",
        summary: "Seconds the per-login Codex model list is cached before it is read again (0 = bundled catalog only, default 300).",
        detail: Some(
            "The Codex model picker, the manager preflight and launch admission use the models this login can actually use, read from the Codex app-server (model/list) and falling back to non-bundled `codex debug models`. A failed read falls back to the bundled catalog, marked degraded, and never refuses a launch by itself. A model absent from a fresh live list is refused model_unavailable before any session or sandbox is created, and admitted again as soon as a later list contains it. 0 reads only the bundled catalog.",
        ),
        keywords: &["codex", "model", "catalog", "live", "login", "ttl", "cache"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("codex_live_catalog_ttl_secs"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::CodexRateLimitPoll,
        section: SettingsSection::ProviderIsolation,
        label: "Codex plan-window poll (s)",
        summary: "Seconds between reads of the Codex plan windows (0 = off, default 300).",
        detail: Some(
            "The daemon asks the Codex app-server (account/rateLimits/read, no model turn) how much of the signed-in plan's windows is used and stores them beside Claude's, so launch admission, the manager capacity view and the status bar treat both providers alike. A failed read keeps the last windows and marks them stale; a logged-out login stores nothing. 0 turns the poll off (Claude windows are unaffected).",
        ),
        keywords: &[
            "codex", "rate", "limit", "plan", "window", "usage", "capacity", "poll",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("codex_rate_limit_poll_secs"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ProviderContractCanary,
        section: SettingsSection::ProviderIsolation,
        label: "Provider CLI contract canary",
        summary: "Checks, at daemon start and when a CLI's version changes, that the installed Claude Code and Codex still honour what RSI relies on (default on).",
        detail: Some(
            "A bounded, non-billing check per CLI: Codex hook trust and the app-server handshake (hooks/list with RSI's real hook overrides: both session-flag hooks must be trusted with RSI's hash), and Claude's initialize control request plus every flag RSI passes (help text, then an unknown-option probe for hidden flags) and the non-bare ambient login. A failed check marks the provider degraded with a reason code in the provider status and the Provider Keys list, and notifies the manager. Off skips the check and reports the provider unchecked.",
        ),
        keywords: &[
            "provider", "cli", "contract", "canary", "drift", "codex", "claude", "hook", "version",
        ],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("provider_contract_canary"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::CodexRefuseUntrustedCustodyHook,
        section: SettingsSection::ProviderIsolation,
        label: "Refuse Codex launch when custody hook is untrusted",
        summary: "Refuses a Codex launch when the canary finds the installed codex-cli does not trust RSI's sandbox custody hook (default on).",
        detail: Some(
            "The custody hook stops a Codex session from switching the sandbox branch, stashing, or force-pushing. If a codex-cli update changes how it hashes hooks, the hook is silently not run. With this on, a Codex launch that needs the hook is refused with codex_hook_untrusted, codex_hook_hash_mismatch or codex_hook_missing until RSI's hash is updated; off launches Codex without custody and only reports the provider degraded. Only a definite untrusted result refuses: an unchecked or failed canary never does.",
        ),
        keywords: &[
            "codex", "custody", "hook", "trust", "refuse", "sandbox", "branch",
        ],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("codex_refuse_untrusted_custody_hook"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ClaudeConfigIsolation,
        section: SettingsSection::ProviderIsolation,
        label: "Claude project config isolation",
        summary: "Isolation of Claude project config for new Claude processes: off, settings or strict.",
        detail: None,
        keywords: &["claude", "isolation", "config"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("claude_config_isolation"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::CodexConfigIsolation,
        section: SettingsSection::ProviderIsolation,
        label: "Codex user config isolation",
        summary: "Isolation of the operator's Codex config for new Codex processes: off, user (ignore config.toml), rules (ignore execpolicy rules) or all.",
        detail: Some(
            "user passes --ignore-user-config so $CODEX_HOME/config.toml (model, profile, mcp_servers, hooks, approval_policy) is not loaded; rules passes --ignore-rules so user and project execpolicy .rules files are not loaded; all passes both. Auth still uses CODEX_HOME and every override RSI passes still applies. off adds no flag.",
        ),
        keywords: &[
            "codex",
            "isolation",
            "config",
            "rules",
            "ignore",
            "user",
            "execpolicy",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("codex_config_isolation"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ProviderLaunchOverrides,
        section: SettingsSection::ProviderIsolation,
        label: "Provider launch overrides",
        summary: "Extra Claude Code / Codex CLI launch options, from an allowlist (default none). Enter opens a JSON editor; the daemon checks each option and the editor shows its reason when it refuses.",
        detail: Some(
            "A JSON object of per-provider lists, e.g. {\"codex\":[\"model_reasoning_summary=concise\"],\"claude\":[\"--append-system-prompt=Be terse.\"]}. Claude takes the flags --append-system-prompt and --betas (passed as --flag=value; the fallback chain and spend cap have their own settings); Codex takes the config keys model_reasoning_summary, model_verbosity, service_tier, web_search, hide_agent_reasoning, show_raw_agent_reasoning and agents.enabled (passed as -c key=value). Anything that widens privilege (--dangerously-skip-permissions, --permission-mode, --add-dir, permissions.*, sandbox.*, hooks.*, approval_policy, sandbox_mode, mcp_servers.*) or that RSI sets itself (model, effort, resume, --fallback-model, --max-budget-usd, and the Codex subagent model and concurrency cap, which have their own settings) is refused with provider_launch_override_denied; any other key with provider_launch_override_unknown_key, as is a Claude flag the installed CLI does not know. Applied at the next CLI launch (each Claude turn) and recorded on the session as a launch-overrides row. Empty clears.",
        ),
        keywords: &[
            "provider",
            "launch",
            "override",
            "options",
            "flags",
            "codex",
            "claude",
            "config",
            "allowlist",
            "pass-through",
        ],
        kind: SettingKind::Action,
        owner: SettingOwner::Daemon("provider_launch_overrides"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ClaudeFallbackModels,
        section: SettingsSection::ProviderIsolation,
        label: "Claude fallback models",
        summary: "Ordered models a Claude session falls back to when its model is overloaded or unavailable, comma-separated, at most three. Default is empty (no fallback). Enter opens a text editor.",
        detail: Some(
            "Passed as --fallback-model=a,b to each new Claude CLI session (#2762); the CLI tries them in order per turn and retries the primary at the start of each turn. It does not apply to auth, billing or rate-limit errors, and is not passed to Bedrock-routed models or when the list names only the session's own model. A result that shows a chain member served part of the run adds a model_fallback_used row (from, to) to the session transcript. Running sessions keep the value they started with.",
        ),
        keywords: &[
            "claude",
            "fallback",
            "model",
            "overloaded",
            "chain",
            "unavailable",
            "retired",
        ],
        kind: SettingKind::Action,
        owner: SettingOwner::Daemon("claude_fallback_models"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ClaudeMaxBudgetUsd,
        section: SettingsSection::ProviderIsolation,
        label: "Claude spend cap per session (USD)",
        summary: "Metered usage, in USD, at which a new API- or cloud-billed Claude CLI session stops. 0 (the default) means the built-in cap of 50 USD; no metered session is uncapped. Enter opens a text editor.",
        detail: Some(
            "Passed as --max-budget-usd=<n> to each new metered Claude CLI session (#2762), subagents included; the CLI's own cost estimate decides, and the run ends with the typed stop reason provider_budget_exceeded, which is never retried automatically. Subscription billing mode ignores this dollar cap and uses plan windows instead. API- and Bedrock-billed sessions keep the cap. Running sessions keep the value they started with.",
        ),
        keywords: &["claude", "budget", "spend", "cost", "cap", "usd", "limit"],
        kind: SettingKind::Action,
        owner: SettingOwner::Daemon("claude_max_budget_usd"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::VaultEnvCompat,
        section: SettingsSection::ProviderIsolation,
        label: "Vault: legacy env fallback",
        summary: "Allow provider keys from legacy environment variables when no vault credential exists.",
        detail: None,
        keywords: &["vault", "environment", "fallback", "credential"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("vault.env_compat"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::VaultCheckTtl,
        section: SettingsSection::ProviderIsolation,
        label: "Vault: check TTL",
        summary: "Cache provider key check results for this many seconds.",
        detail: None,
        keywords: &["vault", "check", "ttl", "credential"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("vault.check_ttl_secs"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::WorkerFsIsolation,
        section: SettingsSection::WorkerIsolation,
        label: "Worker filesystem isolation",
        summary: "Linux Landlock fence for worker provider processes: enforce (default on a new install that can fence: confine Claude, Codex, CodexAppServer and Antigravity launches, refuse any launch it cannot fence), probe (canary only, never confines) or off.",
        detail: Some(
            "worker_fs_isolation closes direct reads and writes by a worker's provider process tree (the model's tools and anything it runs in-tree). On Landlock ABI 9 or newer it also denies path-based Unix connect outside an explicit list (the daemon socket, the system resolver), so the same-UID systemd user manager (systemd-run --user, any user-bus client) is out of reach and the tree cannot ask it to start an unconfined process (hub #6636); below ABI 9 the status lists user_bus_reachable and that escape stays open. Enforce is not a security boundary while any residual is listed. The daemon socket stays connectable on purpose: on Linux the daemon refuses operator-only methods to a peer inside seed-workers.slice, not to a process started outside it; on macOS to a peer in the daemon's own launchd coalition or a job's, not to a process launchd started on a worker's request; other systems have no peer check (daemon_socket_reachable, hub #6678, #1552). Each enforced Claude launch gets its own per-sandbox CLAUDE_CONFIG_DIR, and each enforced Codex or CodexAppServer launch its own per-sandbox CODEX_HOME, each holding an access-only copy of the operator's login; the shared ~/.claude, ~/.claude.json and ~/.codex are never granted, because the operator's unfenced CLIs run their hooks and MCP commands and they hold the refresh tokens. Each enforced Antigravity launch runs with its own per-sandbox HOME holding an access-only copy of the operator's Antigravity login; the shared ~/.gemini is never granted. Shared build caches stay writable (shared_cache_writable: deploy builds read the same sccache, #6911); /proc stays readable (proc_readable). Enforce grants only the session's sandbox, its target and TMPDIR, its Git worktree roots, the build-wrapper state, ~/.rsi-seed/install, the toolchain (cargo registry read-only), a per-sandbox Claude config dir, Codex home or Antigravity home (CLAUDE_CONFIG_DIR, CODEX_HOME or HOME in the sandbox TMPDIR, seeded by the daemon with an access-only login copy), the npm package scope of the provider binary read-only, ~/.ssh/config and known_hosts, read-only (no key file, no ssh agent socket: a fenced worker publishes through AgentPublishSource, #6637), and system trees read-only; ~/.aws, other sandboxes, the daemon database and every other credential store stay unreadable. The in-process Harness and Local loops (Harness, Local, OpenRouter and Bedrock on the Harness route) run their host tools under the same grants: shell, exec_command, git and the completion gate behind the exec helper, the file and search tools on a confined thread that also withholds /proc and /sys; exec_command tty is refused, and MCP stdio servers stay unfenced. macOS and Windows are refused under enforce (worker_fs_isolation_unsupported); a red canary refuses Claude, Codex, Antigravity and in-process launches (worker_fs_isolation_probe_failed); both raise the worker_fs_isolation_degraded health condition. The shared ~/.claude and ~/.claude.json (their hooks and MCP commands run outside the fence), other sandboxes, the host /dev/pts and /dev/shm are never granted; an enforced Antigravity launch gets its own private /dev/pts instance in a user and mount namespace, because agy opens its terminal by path (where the host refuses unprivileged user namespaces its run_command has no terminal; inside the namespace root-owned files appear owned by nobody). Only the published guard binaries and manifests under jobs/scoped-test-rust-tools/.published are readable (never writable), the rest of jobs is not; a launch with no sandbox scratch, a planted symlink or a grant into another sandbox is refused by name. Applied at the next launch (each Claude, Codex or Antigravity turn).",
        ),
        keywords: &[
            "worker",
            "isolation",
            "filesystem",
            "landlock",
            "sandbox",
            "fence",
            "credentials",
            "enforce",
            "probe",
            "security",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("worker_fs_isolation"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::WorkerFsIsolationExtraPaths,
        section: SettingsSection::WorkerIsolation,
        label: "Worker isolation extra paths",
        summary: "Extra paths the worker fence grants (default none). Enter opens a JSON editor; the daemon refuses a path that is not canonical or would expose a never-grantable location.",
        detail: Some(
            "A JSON array, e.g. [{\"path\":\"/opt/tool\",\"access\":\"ro\"}]; access is ro (read and execute) or rw. Each path must be absolute, exist, resolve to itself (no symlink) and must not be /, the home directory, an ancestor of ~/.rsi-seed, or expose ~/.ssh keys, ~/.aws, ~/.config/gh, the daemon database, other sandboxes, $XDG_RUNTIME_DIR or the whole build volume. Use it for a path the probe reports missing instead of waiting for a release. Applied at the next launch. Empty clears.",
        ),
        keywords: &[
            "worker",
            "isolation",
            "landlock",
            "paths",
            "grant",
            "extra",
            "fence",
        ],
        kind: SettingKind::Action,
        owner: SettingOwner::Daemon("worker_fs_isolation_extra_paths"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::WorkerFsIsolationStatus,
        section: SettingsSection::WorkerIsolation,
        label: "Worker isolation status",
        summary: "State of the worker fence: mode, last canary result, Landlock ABI, confined sessions, refused launches and residuals (GetWorkerIsolationStatus).",
        detail: Some(
            "Residual daemon_socket_reachable (hub #6678, #1552: Linux refuses operator-only RPCs to a peer in seed-workers.slice, not to a process started outside it; macOS to a peer in the daemon's or a job's launchd coalition, not to a process launchd started on a worker's request; no peer check elsewhere) is always listed; user_bus_reachable (#6636) is listed while the mode is off and under Landlock ABI below 9, which cannot deny a Unix connect (on ABI 9 or newer the fence denies every pathname socket but the daemon and the resolver); config_dir_shared when a launch would use the shared ~/.claude (refused under enforce); shared_cache_writable while a shared build cache is granted rw (deploy builds read the same sccache); proc_readable (/proc is granted whole); signals_unscoped below Landlock ABI 6. RunWorkerIsolationProbe reruns the canary on demand.",
        ),
        keywords: &[
            "worker",
            "isolation",
            "status",
            "landlock",
            "canary",
            "probe",
        ],
        kind: SettingKind::ReadOnly,
        owner: SettingOwner::DaemonState("worker isolation"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ProviderSkillDelivery,
        section: SettingsSection::ProviderSkills,
        label: "Provider skill delivery",
        summary: "How a new Claude or Codex session gets the repository's agent skills: ambient (the CLI discovers them, default) or explicit (the launch names them).",
        detail: Some(
            "ambient leaves the launch argv exactly as before: the CLI finds skills from the session's working directory and the operator's home. explicit delivers the repository's skills with the launch itself and suppresses every other source, so the loaded set is exactly the delivered one whatever the working directory or the operator's home hold: Claude gets one --plugin-dir (a content-addressed plugin named rsi-skills built from .claude/skills, its skills namespaced rsi-skills:<skill>; a symlinked .claude or .claude/skills is never read) and an empty --setting-sources, which stops ~/.claude/skills, the working directory's skills and settings-enabled plugins from loading (the user and project settings files then no longer apply either); Codex gets -c skills.bundled.enabled=false and one -c skills.config override that enables the repository's .agents/skills and disables every other skill it finds (nested, symlinked, project .codex/skills, user and admin roots). A Claude plugin that cannot be built delivers no skills (never ambient ones). A Codex launch is refused with a typed skill_delivery_* reason when the skill scan cannot prove it named every skill. Claude's init plugins and plugin_errors show whether it loaded.",
        ),
        keywords: &[
            "provider",
            "skill",
            "skills",
            "plugin",
            "plugin-dir",
            "deterministic",
            "bare",
            "claude",
            "codex",
            "ambient",
            "explicit",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("provider_skill_delivery"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::HarnessSkillsFamilies,
        section: SettingsSection::ProviderSkills,
        label: "Harness skills families",
        summary: "Model families (Harness sessions only) that see the list of skills committed in their repository (.agents/skills, .claude/skills): names, descriptions and paths in the system prompt, bodies opened with read_file. Default is empty (off). Enter opens a text editor: type all, or a comma-separated list of base, anthropic, open_ai, deep_seek, z_ai, google.",
        detail: Some(
            "Only SKILL.md files committed at HEAD are listed; an uncommitted file, a symlink or a file outside those two directories never is. A skill is text: it never widens a session's tool policy. A skill body the model opened is carried forward when the conversation is compacted (#7511). Read at launch, so running sessions keep the value they started with.",
        ),
        keywords: &[
            "harness", "skills", "skill", "family", "families", "agents", "prompt",
        ],
        kind: SettingKind::Action,
        owner: SettingOwner::Daemon("harness_skills_families"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::HarnessWebAccess,
        section: SettingsSection::HarnessTools,
        label: "Harness web access",
        summary: "Default web_access for Harness sessions: enabled, hosted_only (provider-hosted tools only) or disabled (no web tool advertised or run). A session's own tool policy overrides it.",
        detail: None,
        keywords: &["harness", "web", "search", "policy", "benchmark"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("harness_web_access"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::HarnessEgressMode,
        section: SettingsSection::HarnessTools,
        label: "Harness network egress",
        summary: "Default network egress for Harness sessions: deny_private (network tools reach public addresses only; loopback, link-local, cloud metadata and private ranges are refused, after DNS and every redirect) or offline (no network tools; the shell runs in an empty network namespace). In deny_private the shell tool's network is NOT restricted: only offline isolates it. The native web_fetch tool is guarded by it (and web_search refuses offline before any request). A session's own tool policy overrides it.",
        detail: None,
        keywords: &["harness", "network", "egress", "ssrf", "offline", "policy"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("harness_egress_mode"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::HarnessWebSearchBackend,
        section: SettingsSection::HarnessTools,
        label: "Harness web search backend",
        summary: "Which search vendor backs the native web_search tool on Harness routes without a provider-hosted search: auto (the first backend whose key is set under Provider Keys, else the SearXNG instance when its URL is set), serper, exa, searxng (a self-hosted, keyless instance) or disabled. The tool is advertised only when the chosen backend is configured; otherwise the session emits a web_search_unavailable notice.",
        detail: Some(
            "Read at launch, so running sessions keep the value they started with (#2251). Auto tries Serper first, then Exa (#2252), then SearXNG (#2315).",
        ),
        keywords: &[
            "harness", "web", "search", "serper", "exa", "searxng", "backend", "key",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("harness_web_search_backend"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::HarnessSearxngUrl,
        section: SettingsSection::HarnessTools,
        label: "Harness SearXNG URL",
        summary: "Base URL of the SearXNG instance behind the keyless web_search backend. Default is unset. Enter opens a text editor: type an http(s) URL (scripts/searxng-local.sh prints the local one, http://127.0.0.1:8888); the daemon checks it and the editor shows its reason when it refuses.",
        detail: Some(
            "Run scripts/searxng-local.sh once to start a loopback-only instance with the JSON API enabled (#2315). Public SearXNG instances usually block automated JSON queries, so the local instance is the supported path. Read at launch, so running sessions keep the value they started with.",
        ),
        keywords: &[
            "harness", "web", "search", "searxng", "url", "keyless", "local",
        ],
        kind: SettingKind::Action,
        owner: SettingOwner::Daemon("harness_searxng_url"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::HarnessContextEditing,
        section: SettingsSection::HarnessTools,
        label: "Harness context editing",
        summary: "Default for Harness context editing: when on, direct-Anthropic Claude Harness sessions let the provider clear stale tool results server-side to save context. A session's own tool policy (context_editing) overrides it.",
        detail: Some(
            "Read at launch, so running sessions keep the value they started with (#1111).",
        ),
        keywords: &[
            "harness",
            "context",
            "editing",
            "clear",
            "tool results",
            "anthropic",
        ],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("harness_context_editing"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::HarnessSearchCap,
        section: SettingsSection::HarnessTools,
        label: "Harness search call cap",
        summary: "Default cap on web_search calls per Harness session, native or provider-hosted; 0 is unlimited. Exhaustion returns a typed tool error and the session continues.",
        detail: None,
        keywords: &["harness", "search", "budget", "policy"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("harness_max_search_calls"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::HarnessFetchCap,
        section: SettingsSection::HarnessTools,
        label: "Harness fetch call cap",
        summary: "Default cap on web_fetch calls per Harness session, native or provider-hosted; 0 is unlimited.",
        detail: None,
        keywords: &["harness", "fetch", "budget", "policy"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("harness_max_fetch_calls"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::HarnessCompletionGates,
        section: SettingsSection::HarnessTools,
        label: "Harness completion gates",
        summary: "Kill switch for Harness completion gates. When off, Harness sessions launched afterwards skip their configured gate commands and record a visible disabled-gate event instead.",
        detail: Some(
            "Read at launch, so running sessions keep the value they started with (#794).",
        ),
        keywords: &["harness", "completion", "gate", "verify", "kill switch"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("completion_gates_enabled"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::HarnessOutputCap,
        section: SettingsSection::HarnessTools,
        label: "Harness tool output cap (bytes)",
        summary: "Default cap on total tool output bytes per Harness session; 0 is unlimited. Once used up, further tool calls return a typed error.",
        detail: None,
        keywords: &["harness", "bytes", "output", "budget", "policy"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("harness_max_result_bytes"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::HarnessWebCostCap,
        section: SettingsSection::HarnessTools,
        label: "Harness web cost cap (micro-USD)",
        summary: "Default cap on estimated web cost per Harness session, native or provider-hosted (1000000 = 1 USD, searches estimated at 0.01 USD); 0 is unlimited.",
        detail: None,
        keywords: &["harness", "cost", "budget", "policy"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("harness_max_web_cost_usd_micros"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::McpDeferredToolThreshold,
        section: SettingsSection::HarnessTools,
        label: "MCP deferred tool threshold",
        summary: "Above this many permitted MCP tools, advertise only tool_search; revealed tools become callable.",
        detail: Some(
            "The default is 64 (raised from 32 by #8682; the paired #7506 run found deferral cost more per solved task with no solve gain); a value you set is kept. Set to 0 to always defer MCP tools. The maximum is 256, matching the per-session MCP tool cap. Tools are also deferred when their definitions together exceed 16 KiB (16 * 1024 = 16384 bytes, DEFERRED_DEFINITION_BYTES), whatever the count.",
        ),
        keywords: &["mcp", "tools", "search", "deferred", "harness"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("mcp.deferred_tool_threshold"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::HarnessMaxIterations,
        section: SettingsSection::HarnessTools,
        label: "Harness iterations per turn",
        summary: "Agent-loop steps one Harness or OpenRouter turn may take before it wraps up (10-1000).",
        detail: None,
        keywords: &[
            "harness",
            "openrouter",
            "iterations",
            "steps",
            "turn",
            "cap",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("harness_max_iterations_per_turn"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::BenchDockerHosts,
        section: SettingsSection::Benchmarks,
        label: "Benchmark docker hosts",
        summary: "Docker hosts a benchmark Harness session may run its shell tools on, comma-separated (for example ssh://arch-laptop). Default is empty: every container exec target is refused. Enter opens a text editor.",
        detail: Some(
            "A Harness session bound to a benchmark container runs shell, exec_command and write_stdin through docker -H <host> exec instead of on the daemon host (#3176). The daemon only accepts a host listed here, and also checks that the container is running, belongs to the registered compose project as service main and uses a pinned image digest. Checked at every launch, continuation and rotation, so a change applies to the next one.",
        ),
        keywords: &[
            "benchmark",
            "bench",
            "docker",
            "container",
            "host",
            "exec",
            "terminal-bench",
        ],
        kind: SettingKind::Action,
        owner: SettingOwner::Daemon("bench.docker_hosts"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::BenchEnabled,
        section: SettingsSection::Benchmarks,
        label: "Benchmark jobs enabled",
        summary: "Master switch of the bench job kind: when off (the default) no benchmark run is admitted. A run also needs the docker host allowlist, a launch grant and, for a paid run, an armed OpenRouter spend cap.",
        detail: Some(
            "The appointed manager or an Epic lead runs one pinned Terminal-Bench configuration with one bench job (#3181). The daemon checks this switch at submit and again when the job starts, so turning it off stops a queued run from starting. A run never spends beyond the budget it was admitted with.",
        ),
        keywords: &[
            "benchmark",
            "bench",
            "job",
            "enable",
            "terminal-bench",
            "harbor",
        ],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("bench.enabled"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::BenchMaxConcurrency,
        section: SettingsSection::Benchmarks,
        label: "Benchmark concurrency",
        summary: "Most Terminal-Bench trials a bench job runs at once on the laptop (1 to 8, default 4). The laptop needs 4 GB of free memory per trial plus 4 GB.",
        detail: None,
        keywords: &[
            "benchmark",
            "bench",
            "concurrency",
            "trials",
            "harbor",
            "laptop",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("bench.max_concurrency"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::BenchLaptopHost,
        section: SettingsSection::Benchmarks,
        label: "Benchmark laptop host",
        summary: "The ssh host that runs Harbor and the task containers for a bench job (default arch-laptop). A run config's docker host must be ssh:// plus this host. Enter opens a text editor.",
        detail: Some(
            "The job reaches the laptop over ssh with the hub's existing access, forwards the run's adapter socket to it, and copies the Harbor job directory back. Use a plain host name or alias, optionally user@host; options and URLs are refused.",
        ),
        keywords: &["benchmark", "bench", "laptop", "host", "ssh", "harbor"],
        kind: SettingKind::Action,
        owner: SettingOwner::Daemon("bench.laptop_host"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ClaudeHooks,
        section: SettingsSection::ClaudeHooks,
        label: "Claude hooks",
        summary: "Claude Code hooks from settings.json; Enter edits, a adds, d deletes.",
        detail: None,
        keywords: &["hooks", "claude"],
        kind: SettingKind::DynamicList,
        owner: SettingOwner::File("~/.claude/settings.json"),
        apply: SettingApply::Immediate,
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ClaudeSkills,
        section: SettingsSection::ClaudeSkills,
        label: "Claude skills",
        summary: "Claude user skills; Enter previews, e enables or disables.",
        detail: None,
        keywords: &["skills", "claude"],
        kind: SettingKind::DynamicList,
        owner: SettingOwner::File("~/.claude/skills/"),
        apply: SettingApply::Immediate,
        destructive: false,
    },
    SettingSpec {
        id: SettingId::RsidScopeMemoryHigh,
        section: SettingsSection::ResourceLimits,
        label: "rsid MemoryHigh (MiB)",
        summary: "Systemd memory pressure threshold for the rsid daemon scope; applies after restarting rsid.",
        detail: None,
        keywords: &["rsid", "memory", "systemd", "scope", "resource"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("rsid_scope_memory_high_mib"),
        apply: SettingApply::Daemon(ApplyClass::DaemonRestart),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::RsidScopeMemoryMax,
        section: SettingsSection::ResourceLimits,
        label: "rsid MemoryMax (MiB)",
        summary: "Hard systemd memory ceiling for the rsid daemon scope; applies after restarting rsid.",
        detail: None,
        keywords: &["rsid", "memory", "systemd", "scope", "resource"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("rsid_scope_memory_max_mib"),
        apply: SettingApply::Daemon(ApplyClass::DaemonRestart),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::RsidScopeMemorySwapMax,
        section: SettingsSection::ResourceLimits,
        label: "rsid MemorySwapMax (MiB)",
        summary: "Swap ceiling for the rsid daemon systemd scope; applies after restarting rsid.",
        detail: None,
        keywords: &["rsid", "swap", "systemd", "scope", "resource"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("rsid_scope_memory_swap_max_mib"),
        apply: SettingApply::Daemon(ApplyClass::DaemonRestart),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::RsidScopeCpuWeight,
        section: SettingsSection::ResourceLimits,
        label: "rsid CPUWeight",
        summary: "Relative CPU weight of the rsid daemon systemd scope; applies after restarting rsid.",
        detail: None,
        keywords: &["rsid", "cpu", "systemd", "scope", "resource"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("rsid_scope_cpu_weight"),
        apply: SettingApply::Daemon(ApplyClass::DaemonRestart),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::WorkerScopeMemoryHigh,
        section: SettingsSection::ResourceLimits,
        label: "Worker slice MemoryHigh (MiB)",
        summary: "Aggregate worker MemoryHigh, initially 55% of host RAM; applies after restarting rsid.",
        detail: None,
        keywords: &["worker", "memory", "systemd", "scope", "resource"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("worker_scope_memory_high_mib"),
        apply: SettingApply::Daemon(ApplyClass::DaemonRestart),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::WorkerScopeMemoryMax,
        section: SettingsSection::ResourceLimits,
        label: "Worker slice MemoryMax (MiB)",
        summary: "Aggregate worker MemoryMax, initially 70% of host RAM; applies after restarting rsid.",
        detail: None,
        keywords: &["worker", "memory", "systemd", "scope", "resource"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("worker_scope_memory_max_mib"),
        apply: SettingApply::Daemon(ApplyClass::DaemonRestart),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::WorkerScopeMemorySwapMax,
        section: SettingsSection::ResourceLimits,
        label: "Worker slice MemorySwapMax (MiB)",
        summary: "Aggregate worker swap ceiling; applies after restarting rsid.",
        detail: None,
        keywords: &["worker", "swap", "systemd", "scope", "resource"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("worker_scope_memory_swap_max_mib"),
        apply: SettingApply::Daemon(ApplyClass::DaemonRestart),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::WorkerScopeCpuWeight,
        section: SettingsSection::ResourceLimits,
        label: "Worker slice CPUWeight",
        summary: "Relative CPU weight of the aggregate worker slice; applies after restarting rsid.",
        detail: None,
        keywords: &["worker", "cpu", "systemd", "scope", "resource"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("worker_scope_cpu_weight"),
        apply: SettingApply::Daemon(ApplyClass::DaemonRestart),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::WorkerCpuQuotaPercent,
        section: SettingsSection::ResourceLimits,
        label: "Worker CPU quota",
        summary: "CPU cap of each worker, as a percentage of one CPU (400 = four cores, default 400; 0 disables the cap).",
        detail: Some(
            "Each worker session runs in its own systemd scope; this sets that scope's CPUQuota, so one worker's builds, tests or runaway loops cannot take more than this share of the host. A halted worker's whole scope is killed, so no descendant outlives it. Applies to workers started after the change; running workers keep their quota. Linux only: other platforms have no scope and ignore it.",
        ),
        keywords: &["worker", "cpu", "quota", "limit", "scope", "load", "cores"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("worker_cpu_quota_percent"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::HubBuildCpuPercent,
        section: SettingsSection::ResourceLimits,
        label: "Hub build CPU budget",
        summary: "Share of the host's CPUs that all cargo builds and tests RSI starts may use together, as a percentage of its logical CPUs (default 50, range 10-100).",
        detail: Some(
            "Every cargo build and test unit RSI starts (job units, scoped-test, merge-queue gates, the library QA run) runs in one systemd user slice, seed-build.slice, whose CPUQuota is this share of the host's logical CPUs (50% of 32 threads is 16 cores) at a low CPUWeight, so concurrent jobs share one budget and the desktop stays responsive. Each job also sizes its own thread count from the budget. Applying a change rewrites the slice at once, including for units already running; read it back with systemctl --user show seed-build.slice -p CPUQuotaPerSecUSec. Linux only: other platforms have no slice and report that no budget is available.",
        ),
        keywords: &[
            "build", "cpu", "budget", "slice", "hub", "load", "cores", "desktop", "cargo", "test",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("hub_build_cpu_percent"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::CompletedTranscriptCache,
        section: SettingsSection::ResourceLimits,
        label: "Completed transcript cache (bytes)",
        summary: "Daemon RAM limit for completed transcript reads; 0 disables retention.",
        detail: None,
        keywords: &["transcript", "cache", "memory", "ram"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("completed_transcript_cache_max_bytes"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::JobThermalCeiling,
        section: SettingsSection::ResourceLimits,
        label: "Job thermal hold (C)",
        summary: "CPU temperature at or above which no new build or test job starts (0 off, else 60-110 C, default 85).",
        detail: Some(
            "A job submitted while the host's hottest CPU sensor (Linux hwmon: k10temp Tctl/Tdie, coretemp) is at or above this temperature is held, shown as held_for_thermal, with no unit and no timeout clock; it starts, in submission order, once the host has stayed 5 C below the ceiling for 3 minutes (a momentary dip does not release it). It applies on the hub and on a satellite alike. Running jobs are not stopped. Hosts without a readable CPU sensor, and other platforms, never hold. Takes effect at the next job start.",
        ),
        keywords: &[
            "thermal",
            "temperature",
            "hot",
            "laptop",
            "satellite",
            "job",
            "tctl",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("job_thermal_ceiling_c"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::HostLoadAdmissionThreshold,
        section: SettingsSection::BuildGovernor,
        label: "Host load limit for new launches",
        summary: "Hold a manager's new worker launches while the host's 1-minute load average is above this (0-1024, default 40; 0 never holds).",
        detail: Some(
            "Several projects' managers share one host, and their workers build and test, so a dozen started together push the load far past the core count. While the 1-minute load plus the launches admitted in the last minute is above this limit, the daemon holds a manager's create_session (Issue workers and topology nodes included): it stays queued, never refused, shows as held: host_load in AgentManagerGetAction and AgentGetDaemonInfo, and starts on its own when the load drops, oldest first. Operator sessions, a worker's own spawns, retries and lead recovery are never held. Platforms without a load average admit everything.",
        ),
        keywords: &[
            "host",
            "load",
            "admission",
            "hold",
            "launch",
            "manager",
            "uptime",
            "busy",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("host_load_admission_threshold"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::WorkerBuildReserveGb,
        section: SettingsSection::BuildGovernor,
        label: "Worker build reserve (GiB)",
        summary: "Free disk reserved above the governor floor before a new worker launch (0-64, default 8; 0 disables reserve).",
        detail: Some(
            "Holds new manager workers and topology launches until the receiving build filesystem has the governor floor plus this target estimate. Root keeps its own physical floor. Scoped tests separately reserve projected target growth. Lead recovery and worker-owned children remain exempt.",
        ),
        keywords: &["worker", "build", "reserve", "disk", "launch", "admission"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("worker_build_reserve_gb"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::CpuAndonCpuMinutes,
        section: SettingsSection::BuildGovernor,
        label: "CPU andon: CPU-minutes per tree",
        summary: "One agent process tree (a session's provider scope or a job unit) past this many CPU-minutes is a runaway (0 off, default 240).",
        detail: Some(
            "The daemon samples cgroup CPU time once a minute (Linux; unsupported elsewhere), records a runaway_process friction event and tells the owning manager the session and a suggested halt. It never stops the tree itself.",
        ),
        keywords: &["cpu", "andon", "runaway", "test", "load"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("cpu_andon_cpu_minutes"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::CpuAndonHostLoad,
        section: SettingsSection::BuildGovernor,
        label: "CPU andon: host load",
        summary: "At or above this 1-minute host load, one agent process tree using a dominant share of it is a runaway (0 off, default 40).",
        detail: Some(
            "Same andon as the CPU-minutes trigger: a runaway_process friction event and one manager notice per tree, never an automatic stop.",
        ),
        keywords: &["cpu", "andon", "runaway", "load", "uptime"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("cpu_andon_host_load"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::GovernorBuildSlots,
        section: SettingsSection::BuildGovernor,
        label: "Build slots",
        summary: "Concurrent cargo build/test runs the resource governor admits (1-16); default 4.",
        detail: None,
        keywords: &["governor", "build", "slots", "cargo"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("governor_build_slots"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::GovernorLanderSlots,
        section: SettingsSection::BuildGovernor,
        label: "Lander slots",
        summary: "Concurrent rsi-rolling-land runs the resource governor admits (1-16); default 5.",
        detail: None,
        keywords: &["governor", "lander", "slots"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("governor_lander_slots"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::GovernorCheckSlots,
        section: SettingsSection::BuildGovernor,
        label: "Check slots",
        summary: "Concurrent cargo check runs of the fast compile-feedback lane, a pool of its own that full builds never fill (1-16); default 2.",
        detail: None,
        keywords: &["governor", "check", "slots", "cargo", "compile"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("governor_check_slots"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::GovernorMaxLoad,
        section: SettingsSection::BuildGovernor,
        label: "Governor max load (0 auto)",
        summary: "1-minute load at or above which no new build or lander starts; 0 means 1.25 x cores.",
        detail: None,
        keywords: &["governor", "load"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("governor_max_load"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::GovernorMinFreeDisk,
        section: SettingsSection::BuildGovernor,
        label: "Build min free disk (GiB)",
        summary: "Minimum free space on the build filesystem. Default 30 GiB. On a single-filesystem host this is the only governor disk floor. Set 0 to disable this floor.",
        detail: None,
        keywords: &["governor", "disk", "free"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("governor_min_free_disk_gb"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::RootMinFreeDisk,
        section: SettingsSection::BuildGovernor,
        label: "Root min free disk (GiB)",
        summary: "Minimum free space on root when a configured build volume is on a separate filesystem. Default 80 GiB. Set 0 to disable this floor.",
        detail: None,
        keywords: &["governor", "root", "disk", "free"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("root_min_free_gb"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::GovernorMinAvailMem,
        section: SettingsSection::BuildGovernor,
        label: "Governor min available memory (GB)",
        summary: "MemAvailable below which no new build or lander starts; default 16.",
        detail: None,
        keywords: &["governor", "memory", "available"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("governor_min_avail_mem_gb"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::GovernorMaxWorkersSlice,
        section: SettingsSection::BuildGovernor,
        label: "Governor max workers-slice memory (GB)",
        summary: "Anonymous + shmem memory of the workers slice at or above which no new build or lander starts (page cache is not counted); default 30.",
        detail: None,
        keywords: &["governor", "memory", "workers", "slice"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("governor_max_workers_slice_gb"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::RollingQueueEnabled,
        section: SettingsSection::MergeQueue,
        label: "Rolling merge queue",
        summary: "Daemon-owned queue that gates each enqueued source once and fast-forwards it onto rolling; off refuses new enqueues.",
        detail: Some(
            "When on, the current manager or an Epic lead enqueues an accepted source and ends the turn; the daemon runs the lander gate and wakes the owner once with the landed SHA, refusal or failing tests. Turning it off stops new enqueues and claims; entries already gating finish.",
        ),
        keywords: &["merge", "queue", "landing", "rolling", "lander"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("rolling_queue_enabled"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::RollingQueueBatchSize,
        section: SettingsSection::MergeQueue,
        label: "Merge queue batch size",
        summary: "Maximum ready sources merged into one candidate and gated together (1-8).",
        detail: None,
        keywords: &["merge", "queue", "batch", "landing"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("rolling_queue_batch_size"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::RollingQueueGateTimeout,
        section: SettingsSection::MergeQueue,
        label: "Merge queue gate timeout (min)",
        summary: "Wall-time budget of one lander run of a merge-queue batch; each bisect step gets it too (30-1440 minutes, default 60).",
        detail: Some(
            "When a lander run goes past it, the running lander is stopped and every member still suspect is refused with queue_gate_timeout, which wakes its owner; members an earlier red run had already left out go back to the queue at their position; the queue then moves on.",
        ),
        keywords: &["merge", "queue", "gate", "timeout", "landing"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("rolling_queue_gate_timeout_mins"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::RollingQueueFilterBudget,
        section: SettingsSection::MergeQueue,
        label: "Merge queue filter budget",
        summary: "Most test filters one merge-queue batch may sum before the claim stops adding members (500-50000, default 8000).",
        detail: Some(
            "Fitted to measured gate walls: a batch of this width should finish well inside the gate timeout. An expedited entry shares a gate up to the budget unless it claims fixes_tests (then members of at most 600 filters). The first queued entry is always admitted, so a wider one gates alone.",
        ),
        keywords: &["merge", "queue", "filter", "budget", "batch", "landing"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("rolling_queue_filter_budget"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::RollingQueueFullQaInterval,
        section: SettingsSection::MergeQueue,
        label: "Merge queue full-QA interval (min)",
        summary: "Minimum time between two starts of the merge queue's async full-library QA run (0-240 minutes, default 60).",
        detail: Some(
            "A landing gated on queue-derived filters or a bounded selection owes one full rsid and rsid-store library, bin and integration test run; landings published in between coalesce into the next run, which runs at a lower CPU weight than gates. 0 starts it as soon as the previous run ends.",
        ),
        keywords: &[
            "merge", "queue", "qa", "full", "library", "interval", "landing",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("rolling_queue_full_qa_interval_mins"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::QaTargetMaxGib,
        section: SettingsSection::MergeQueue,
        label: "QA target size cap (GiB)",
        summary: "Size above which the shared full-library QA build target is emptied before the next run (0 off, else 10-500 GiB, default 30).",
        detail: Some(
            "Each QA run removes the build artifacts a newer run superseded, so the target stays near one commit's footprint (about 15-20 GiB). This cap is the backstop: a target still over it is emptied before the next run starts, which then rebuilds cold. It applies on the hub and on a satellite running a QA run for the hub, and takes effect at the next QA start.",
        ),
        keywords: &[
            "qa", "target", "cap", "disk", "cargo", "build", "size", "library",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("qa_target_max_gib"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::JobTestTimeout,
        section: SettingsSection::MergeQueue,
        label: "Agent test job timeout (min)",
        summary: "Default wall-clock timeout of an agent's AgentSubmitJob test job (5-180 minutes, default 20); a manager may raise one job.",
        detail: Some(
            "Counted from the command start, excluding build-slot and sandbox/artifact-lock waits. Unit start has a separate ten-minute cap; build admission (waiting for a governor build slot) lasts the job's own timeout for a test job (at least ten minutes) and one hour for a build job, not counted against execution. Past it the daemon stops the job's unit and settles it failed with job_timed_out, which wakes its owner. A job held before launch by a deploy drain is failed job_admission_timed_out after the drain hold cap plus 5 minutes. Candidate-receipt runs keep the unit's own cap unless they name a timeout.",
        ),
        keywords: &["job", "test", "timeout", "runaway", "andon"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("job_test_timeout_mins"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::TurnDetachEnabled,
        section: SettingsSection::MergeQueue,
        label: "Detach Claude turns",
        summary: "Run new Claude CLI turns through the durable turn shim (default off).",
        detail: Some(
            "Applies to the next Claude turn. Turning it off reads provider output directly from a pipe. Experimental: enabling is unsafe until transport authority across daemon boots (#1711) lands. Sessions that ran a detached turn are kept in the trash and cannot be purged.",
        ),
        keywords: &["claude", "turn", "detach", "spool", "deploy"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("turn_detach_enabled"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::DeployDrainEnabled,
        section: SettingsSection::MergeQueue,
        label: "Hold new work while a deploy waits",
        summary: "While an agent-requested deploy waits for its quiet point, hold new child launches, child continuations, scheduled child wakes and new agent jobs.",
        detail: Some(
            "Running turns and jobs are never interrupted, and parentless operator sessions and the deploy's caller are never held. Held work runs after the deploy settles; the hold is released at the deploy's max wait even if the hub never went quiet. Held work is listed in AgentGetDaemonInfo (deploy_drain) with the reason deploy_draining. Turn off to let a deploy wait without holding anything.",
        ),
        keywords: &["deploy", "drain", "hold", "quiet", "restart"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("deploy_drain_enabled"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::DeployDrainHold,
        section: SettingsSection::MergeQueue,
        label: "Deploy hold limit (s)",
        summary: "How long an agent-requested deploy may hold new launches while it waits for its quiet point (0-3600 seconds, default 600; 0 never holds).",
        detail: Some(
            "A worker turn can run for an hour, so a deploy that held new launches until its max wait starved the manager. Past this limit the deploy keeps waiting for a quiet point (no lander, job or scoped worker mid-turn) without holding anything, then holds again only from its first quiet poll until the restart. An operator restart is not limited. The manager can also cancel its own waiting deploy (AgentRequestDeploy cancel: true).",
        ),
        keywords: &[
            "deploy", "drain", "hold", "limit", "quiet", "restart", "lull",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("deploy_drain_hold_secs"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::DeployRestartsPerHour,
        section: SettingsSection::MergeQueue,
        label: "Deploy restarts per hour",
        summary: "Deploy restarts an agent may use in a rolling hour (1-12, default 2).",
        detail: Some(
            "The supervisor uses this persisted setting for its hourly restart budget and adds one restart for rollback or watchdog recovery, with a total ceiling of 13. Past the deploy limit AgentRequestDeploy is refused deploy_restart_budget with a retry_after time (RFC3339): the moment the oldest counted restart leaves the hour. Read at each request, so an applied change takes effect on the next request.",
        ),
        keywords: &["deploy", "restart", "budget", "hour", "limit", "supervisor"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("deploy_restarts_per_hour"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::SupervisorShutdownGrace,
        section: SettingsSection::MergeQueue,
        label: "Shutdown grace (s)",
        summary: "How long the supervisor lets a daemon shutdown run before it force-ends it and restarts the daemon (60-3600 seconds, default 120).",
        detail: Some(
            "Once the daemon begins to shut down (a deploy, SIGTERM, a DRAIN restart) the supervisor allows this long. After that it sends SIGTERM again, then SIGKILL to the daemon's process group, and follows the deploy-restart path (a restart, or a rollback to the previous binary when a failed deploy exits quickly). The forced end is recorded as a forced_shutdown friction event and a manager notice on the next daemon start; it is never silent. The supervisor re-reads the value when a shutdown begins. Linux and macOS only; Windows has no supervisor.",
        ),
        keywords: &[
            "shutdown",
            "grace",
            "supervisor",
            "wedge",
            "kill",
            "restart",
            "deploy",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("supervisor_shutdown_grace_secs"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ProjectRollingSync,
        section: SettingsSection::SandboxStorage,
        label: "Project rolling sync",
        summary: "Open the project editor to control automatic rolling synchronization (default on per project).",
        detail: Some(
            "At daemon startup and after publication, fetch origin/rolling and fast-forward clean project rolling. With another branch or detached HEAD, advance only an unheld rolling ref. Dirty, diverged and mid-operation checkouts are skipped. Save the per-project switch in the project editor; it applies on the next synchronization.",
        ),
        keywords: &["project", "rolling", "sync", "startup", "fetch"],
        kind: SettingKind::Action,
        owner: SettingOwner::DaemonState("project.rolling_sync.v1/<project-id>"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::SandboxMaxSourceRoots,
        section: SettingsSection::SandboxStorage,
        label: "Maximum sandbox roots",
        summary: "Maximum direct source roots under the sandbox base before a new allocation is refused.",
        detail: None,
        keywords: &["sandbox", "allocation", "count", "capacity"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("sandbox_max_source_roots"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::SandboxMinFreeGib,
        section: SettingsSection::SandboxStorage,
        label: "Minimum free space (GiB)",
        summary: "Free filesystem space required before a new sandbox is allocated.",
        detail: None,
        keywords: &["sandbox", "allocation", "disk", "capacity"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("sandbox_min_free_gib"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::SourceWorktreeAutoSettlement,
        section: SettingsSection::SandboxStorage,
        label: "Automatic source settlement",
        summary: "Automatically removes clean, merged, terminal sandbox worktrees under disk pressure. Default on; every run has a durable receipt.",
        detail: Some(
            "Uses the same fresh Git and custody proof as manual settlement. Dirty, divergent, active or dependent work is retained. Disabling retains untouched roots, including after restart. Items already moved or removed retain exact recovery.",
        ),
        keywords: &["settlement", "worktree", "automatic", "disk"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("source_worktree_auto_settlement_enabled"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: true,
    },
    SettingSpec {
        id: SettingId::DiskPressureMinFreeGb,
        section: SettingsSection::SandboxStorage,
        label: "Disk pressure free space (GB)",
        summary: "Free-space threshold for automatic source settlement; default 100 GB (1024³ bytes per GB), capped at 25% of disk size.",
        detail: Some(
            "Machine local setting, from 1 to 4096 GB. Uses the smaller of this value and 25% of the filesystem: a 192 GB disk has a 48 GB default threshold. Settlement retains untouched roots once free space reaches the effective threshold. Pool trimming has separate controls.",
        ),
        keywords: &["disk", "pressure", "free", "threshold", "settlement"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("disk_pressure_min_free_gb"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::RsiFootprintCapGib,
        section: SettingsSection::SandboxStorage,
        label: "RSI footprint cap (GiB)",
        summary: "Allocated disk RSI's build volume, queue, sandboxes and staging may hold before scratch reclaim returns idle targets of finished jobs and sessions early (0 off, else 20-8192 GiB, default 260).",
        detail: Some(
            "Measured in allocated bytes: a dedicated build volume counts its filesystem's used figure, never du's sum (du counts each reflinked or compressed copy in full); other roots count allocated blocks. Over the cap, the hourly scratch pass reclaims idle (6 h) targets of finished jobs and sessions oldest first instead of waiting three days, until the excess is returned. A target with a running job, a live session's sandbox, an open file or a dirty or unpublished Git repository is always kept. Takes effect at the next hourly pass.",
        ),
        keywords: &[
            "footprint",
            "disk",
            "cap",
            "reclaim",
            "scratch",
            "target",
            "g3",
            "volume",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("rsi_footprint_cap_gib"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ArchivedSandboxPurge,
        section: SettingsSection::SandboxStorage,
        label: "Purge archived sandboxes",
        summary: "Every 10 minutes deletes up to 32 archived sandboxes whose commits are on rolling, or preserved on origin after 24 h unlanded.",
        detail: None,
        keywords: &["sandbox", "purge", "archive", "disk"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("archived_sandbox_purge_enabled"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: true,
    },
    SettingSpec {
        id: SettingId::ToolResultStorageCap,
        section: SettingsSection::SandboxStorage,
        label: "Stored tool-result cap (KiB)",
        summary: "Largest body of a tool result kept in the database, in KiB (0 or 4-1024, default 32); a longer one keeps its first and last half around a marker that records its original size.",
        detail: Some(
            "Tool output such as raw cargo logs is most of the database and grows it about 2 GB a month. The cap applies to every provider as a tool result is stored: only the stored copy is cut, so the live session and the TUI still see the whole output. It applies to results stored after the change; rows already stored are never rewritten. A resumed Harness session replays the stored body, marker included. 0 stores every result whole.",
        ),
        keywords: &[
            "tool", "result", "output", "cap", "database", "storage", "truncate", "size",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("tool_result_storage_cap_kib"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::PasteRetentionReferencedDays,
        section: SettingsSection::SandboxStorage,
        label: "Keep referenced pasted images (days)",
        summary: "Days the daemon keeps a pasted image that a message or conversation named (0 keeps it forever, the default; else 7-3650).",
        detail: Some(
            "Applies to images pasted through the daemon (~/.rsi-seed/paste/rsid). An image no message, conversation or enabled scheduled job ever named is removed 7 days after its last upload whatever this says. A named image is part of your conversation history, so it is removed only when this is above 0 and its last upload is older than that, and never while a queued message, a running session or an enabled scheduled job still names it. Read at each retention pass (daemon start, and after an upload at most hourly).",
        ),
        keywords: &[
            "paste",
            "image",
            "clipboard",
            "retention",
            "days",
            "cleanup",
            "screenshot",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("paste_retention_referenced_days"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: true,
    },
    SettingSpec {
        id: SettingId::SandboxStorageStatus,
        section: SettingsSection::BuildCache,
        label: "Sandbox storage",
        summary: "Shows sandbox storage usage; R refreshes it.",
        detail: None,
        keywords: &["sandbox", "storage", "disk"],
        kind: SettingKind::ReadOnly,
        owner: SettingOwner::DaemonState("sandbox storage"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::CacheReclaim,
        section: SettingsSection::BuildCache,
        label: "Sandbox cache reclaim",
        summary: "Enables periodic reclamation of sandbox build caches.",
        detail: None,
        keywords: &["reclaim", "cache"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("sandbox_build_cache_reclaim_enabled"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::CacheReclaimTtl,
        section: SettingsSection::BuildCache,
        label: "Cache reclaim TTL",
        summary: "Seconds a build cache may live before it can be reclaimed.",
        detail: None,
        keywords: &["reclaim", "ttl"],
        kind: SettingKind::Edit,
        owner: SettingOwner::Daemon("sandbox_build_cache_reclaim_ttl_secs"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::CacheReclaimInterval,
        section: SettingsSection::BuildCache,
        label: "Cache reclaim interval",
        summary: "Seconds between periodic reclaim passes.",
        detail: None,
        keywords: &["reclaim", "interval"],
        kind: SettingKind::Edit,
        owner: SettingOwner::Daemon("sandbox_build_cache_reclaim_interval_secs"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::CachePressureHigh,
        section: SettingsSection::BuildCache,
        label: "Cache pressure high",
        summary: "Disk-use percent that arms reclaim pressure.",
        detail: None,
        keywords: &["reclaim", "watermark", "high"],
        kind: SettingKind::Edit,
        owner: SettingOwner::Daemon("sandbox_build_cache_reclaim_high_watermark_pct"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::CachePressureLow,
        section: SettingsSection::BuildCache,
        label: "Cache pressure low",
        summary: "Disk-use percent that clears reclaim pressure.",
        detail: None,
        keywords: &["reclaim", "watermark", "low"],
        kind: SettingKind::Edit,
        owner: SettingOwner::Daemon("sandbox_build_cache_reclaim_low_watermark_pct"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::CacheReclaimMinFreeGib,
        section: SettingsSection::BuildCache,
        label: "Cache reclaim free space (GiB)",
        summary: "Reclaims idle RSI caches below this free-space watermark; default 110 GiB, 0 disables this trigger.",
        detail: Some(
            "Checked every minute after apply. Finished targets, unused pools and old deploy staging use their existing custody, age and consumer checks. Source worktrees and active builds stay protected. Build admission, source settlement and disk-use percentage triggers keep their own thresholds. Reclaim cannot guarantee free space when only protected data remains.",
        ),
        keywords: &["disk", "cache", "reclaim", "watermark", "free"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("cache_reclaim_min_free_gib"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::CacheReclaimPassLimit,
        section: SettingsSection::BuildCache,
        label: "Cache reclaim pass limit",
        summary: "Maximum caches deleted in one reclaim pass.",
        detail: None,
        keywords: &["reclaim", "limit"],
        kind: SettingKind::Edit,
        owner: SettingOwner::Daemon("sandbox_build_cache_reclaim_max_candidates"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::PreviewReclaim,
        section: SettingsSection::BuildCache,
        label: "Preview cache reclaim",
        summary: "Runs a dry-run reclaim pass and reports what it would free.",
        detail: None,
        keywords: &["reclaim", "preview", "dry run"],
        kind: SettingKind::Action,
        owner: SettingOwner::DaemonState("sandbox storage"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ReclaimNow,
        section: SettingsSection::BuildCache,
        label: "Reclaim sandbox caches now",
        summary: "Runs a real reclaim pass now and reports the result.",
        detail: None,
        keywords: &["reclaim", "now"],
        kind: SettingKind::Action,
        owner: SettingOwner::DaemonState("sandbox storage"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: true,
    },
    SettingSpec {
        id: SettingId::TargetPoolKeep,
        section: SettingsSection::BuildCache,
        label: "Warm build pools kept",
        summary: "Prebuilt Cargo target pools kept for seeding new workers; older ones are removed after each pool build, and only the newest survives disk pressure.",
        detail: None,
        keywords: &["sandbox", "pool", "target", "build", "cache", "disk"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("target_pool_keep"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::TargetPoolStatus,
        section: SettingsSection::BuildCache,
        label: "Warm build pools",
        summary: "Newest good pool, how many commits it trails rolling, and the pools' total size; R refreshes it.",
        detail: None,
        keywords: &["sandbox", "pool", "target", "build", "disk"],
        kind: SettingKind::ReadOnly,
        owner: SettingOwner::DaemonState("target pool"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::HostLoadStatus,
        section: SettingsSection::AgentBuilds,
        label: "Host load & thermal status",
        summary: "Live host-load admission, held waiters (queued_since and held_since), and thermal hold telemetry (hottest sensor, ceiling, release line, cooling_since, last cooldown read attempt).",
        detail: Some(
            "Mirrors AgentGetDaemonInfo host_load and host_load.thermal (temperature_c, sensor, ceiling_c, release_line_c, holding, cooling_since, cooldown_window_secs, last_sample_at, temperature_sampled_at) plus held waiters with their fairness key (queued_since) and first-held timestamp (held_since). Press R to refresh.",
        ),
        keywords: &[
            "host",
            "load",
            "thermal",
            "temperature",
            "sensor",
            "ceiling",
            "release",
            "cooling",
            "cooldown",
            "held",
            "admission",
        ],
        kind: SettingKind::ReadOnly,
        owner: SettingOwner::DaemonState("host load"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::BuildVolumeDir,
        section: SettingsSection::AgentBuilds,
        label: "Build-volume directory",
        summary: "Directory for session and job build output. Leave empty to build in each sandbox.",
        detail: Some(
            "Enter the absolute path of an existing directory you own. Restart the daemon to use it. Existing output stays in place.",
        ),
        keywords: &["build", "volume", "disk", "directory", "target", "pool"],
        kind: SettingKind::Action,
        owner: SettingOwner::Daemon("build_volume_dir"),
        apply: SettingApply::Daemon(ApplyClass::DaemonRestart),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::BuildMinFreeGib,
        section: SettingsSection::AgentBuilds,
        label: "Minimum free build space (GiB)",
        summary: "Refuse new sessions and jobs below this much free space on the build disk. Zero disables the check.",
        detail: None,
        keywords: &["build", "disk", "free", "capacity"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("build_min_free_gib"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::WorkerTargetMaxGib,
        section: SettingsSection::AgentBuilds,
        label: "Worker target budget (GiB)",
        summary: "Refuses new worker build/test jobs at this target-cache size (0 off, else 10-500 GiB, default 40).",
        detail: Some(
            "Warns at 80% on job admission and rechecks queued jobs before preparing tools. Most scoped-test targets end below 20 GiB; a wide one leaves 40-90 GiB, so the worker's next job is refused until scripts/clean-target or the daemon's settled-job reclaim returns the cache, and one target never stacks two wide runs. Counts allocated target files on Unix, logical file sizes elsewhere; excludes harness scratch and symlinks. Running tools and builds keep running. No files are deleted. An unreadable or incomplete measurement refuses admission; retry after inspection or ask the operator to adjust the budget. Takes effect on the next admission after apply.",
        ),
        keywords: &["worker", "target", "budget", "disk", "cargo", "cache"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("worker_target_max_gib"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ProjectBuildHeavyCap,
        section: SettingsSection::AgentBuilds,
        label: "Project build-heavy worker cap",
        summary: "Per-project limit on live build-heavy workers (0-64; Default follows the build slots, 0 disables the cap).",
        detail: Some(
            "Counts live Issue-bound build-heavy workers and topology session nodes in the project. At the cap, unattended session nodes wait with reason build_heavy_cap and dispatch:auto waits for capacity. First launches in an operator-requested execution count and proceed even at the cap. Review nodes and session nodes declared build_free: true (they submit no build or test job) are exempt. The lower project worker cap applies above its configured 15-minute load threshold.",
        ),
        keywords: &[
            "project",
            "build",
            "heavy",
            "cap",
            "worker",
            "concurrency",
            "launch",
            "admission",
        ],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("project_build_heavy_cap"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ProjectBuildHeavyLoadedCap,
        section: SettingsSection::AgentBuilds,
        label: "Project worker cap under load",
        summary: "Lower project build-heavy cap above the 15-minute load threshold (0-64, default 0 disables scaling).",
        detail: Some(
            "Uses the smaller of this value and the base project cap while the 15-minute host load exceeds the project load threshold. Both caps and the threshold must be nonzero. Held launches retry as capacity returns. Existing workers keep running.",
        ),
        keywords: &["project", "build", "worker", "load", "cap", "admission"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("project_build_heavy_loaded_cap"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::ProjectBuildHeavyLoadThreshold,
        section: SettingsSection::AgentBuilds,
        label: "Project worker cap load threshold",
        summary: "15-minute host load above which the lower project worker cap applies (0-1024, default 12; 0 disables scaling).",
        detail: Some(
            "Read at every admission decision on Linux and macOS. At or below the threshold, or when load readings are unavailable, the base cap applies. Configure a nonzero lower cap and base cap to enable scaling. Queued launches retry automatically as load or settings change.",
        ),
        keywords: &["project", "build", "worker", "load", "cap", "admission"],
        kind: SettingKind::Cycle,
        owner: SettingOwner::Daemon("project_build_heavy_load_threshold"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::AgentBuildJobs,
        section: SettingsSection::AgentBuilds,
        label: "Agent build jobs",
        summary: "Cargo jobs per build in a sandboxed session.",
        detail: None,
        keywords: &["cargo", "build", "jobs"],
        kind: SettingKind::Edit,
        owner: SettingOwner::Daemon("agent_build_jobs"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::AgentBuildLineTables,
        section: SettingsSection::AgentBuilds,
        label: "Agent line tables",
        summary: "Use line-tables-only debuginfo for sandbox builds.",
        detail: None,
        keywords: &["cargo", "debug"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("agent_build_line_tables_only"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::AgentBuildSccache,
        section: SettingsSection::AgentBuilds,
        label: "Worker sccache",
        summary: "Use sccache and disable incremental builds for fresh workers.",
        detail: None,
        keywords: &["cargo", "cache", "worker"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("agent_build_sccache_enabled"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::AgentBuildSccacheSize,
        section: SettingsSection::AgentBuilds,
        label: "sccache cap (GiB)",
        summary: "Machine local sccache disk cap; running sessions pick it up after the cache handover.",
        detail: Some(
            "Once active cached compiles finish, the daemon stops the one shared sccache server; the next cached compile starts it with the new cap, which trims the cache. Compiles started during the handover run uncached.",
        ),
        keywords: &["cargo", "cache", "disk"],
        kind: SettingKind::Edit,
        owner: SettingOwner::Daemon("agent_build_sccache_cache_gib"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::AgentBuildSlots,
        section: SettingsSection::AgentBuilds,
        label: "Machine build slots",
        summary: "Maximum concurrent compiler processes across agent sandboxes.",
        detail: None,
        keywords: &["cargo", "build", "slots"],
        kind: SettingKind::Edit,
        owner: SettingOwner::Daemon("agent_build_slots"),
        apply: SettingApply::Daemon(ApplyClass::NextSpawn),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::SatellitePolling,
        section: SettingsSection::Satellites,
        label: "Satellite polling",
        summary: "Global switch for hub satellite polling; off keeps registry rows and cached observations.",
        detail: Some(
            "Turning this off stops every registry-driven probe and link inspection on the next tick; paired peers and cached observations are retained and polling resumes when it is turned back on.",
        ),
        keywords: &["satellite", "poll", "polling", "peer", "network"],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("satellite_polling_enabled"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::HeavyDispatchOff,
        section: SettingsSection::Satellites,
        label: "Refuse hub heavy dispatch",
        summary: "Refuse new hub full-library QA runs on this host (default off).",
        detail: Some(
            "While on, this host answers a hub's full-library QA request with satellite_qa_heavy_dispatch_off and the hub places the run elsewhere; it also offers the hub no heavy build slot and refuses a new hub Issue run. A host at or above the job thermal ceiling refuses with satellite_qa_thermal on its own, and keeps refusing until it has stayed 5 C below the ceiling for 3 minutes. The appointed manager may set or clear this switch through ProposeDaemonSetting (built-in bound 0-1). Runs already started are not stopped. Takes effect at the next admission.",
        ),
        keywords: &[
            "heavy",
            "dispatch",
            "qa",
            "satellite",
            "hot",
            "laptop",
            "thermal",
        ],
        kind: SettingKind::Bool,
        owner: SettingOwner::Daemon("heavy_dispatch_off"),
        apply: SettingApply::Daemon(ApplyClass::Live),
        destructive: false,
    },
    SettingSpec {
        id: SettingId::McpServerConfigurations,
        section: SettingsSection::McpServers,
        label: "MCP servers",
        summary: "Daemon-configured MCP server definitions and credential metadata; a adds, Enter edits, t enables or disables.",
        detail: Some(
            "Server definitions remain disabled until enabled. Credentials are entered through a masked form and stored only in the operator vault.",
        ),
        keywords: &["mcp", "server", "credential", "vault"],
        kind: SettingKind::DynamicList,
        owner: SettingOwner::DaemonState("mcp servers"),
        apply: SettingApply::Immediate,
        destructive: false,
    },
];

#[cfg(test)]
#[allow(clippy::expect_used)] // Test fixtures fail loudly on a broken invariant.
mod tests {
    use super::*;

    /// The settings view shows one rail row per group and one tab per
    /// section: every group owns at least one tab, the tabs of all groups
    /// together are exactly `SettingsSection::ALL` in page order, and a
    /// group opens on its first tab.
    #[test]
    fn group_tabs_partition_every_section_in_page_order() {
        let mut tabs = Vec::new();
        for (position, group) in SettingsGroup::ALL.iter().enumerate() {
            let sections: Vec<SettingsSection> = group.sections().collect();
            assert!(!sections.is_empty(), "{group:?} owns at least one tab");
            assert_eq!(group.first_section(), sections[0]);
            assert_eq!(group.position(), position);
            assert!(sections.iter().all(|section| section.group() == *group));
            tabs.extend(sections);
        }
        assert_eq!(tabs, SettingsSection::ALL.to_vec());
        assert_eq!(
            SettingsGroup::AgentAutomation
                .sections()
                .collect::<Vec<_>>(),
            vec![
                SettingsSection::RetriesRecovery,
                SettingsSection::ContextRotation,
                SettingsSection::StallDetection,
                SettingsSection::MemoryDreaming,
                SettingsSection::Scheduling,
                SettingsSection::HealthAlerts,
                SettingsSection::WorkerResults,
                SettingsSection::CodeIntelligence,
            ]
        );
        assert_eq!(
            SettingsGroup::HostAndBuild.sections().collect::<Vec<_>>(),
            vec![
                SettingsSection::ResourceLimits,
                SettingsSection::BuildGovernor,
                SettingsSection::MergeQueue,
                SettingsSection::SandboxStorage,
                SettingsSection::BuildCache,
                SettingsSection::AgentBuilds,
            ]
        );
    }

    /// #1022 (hub #7093): every section that chooses a model, provider, route
    /// or provider credential lives in the one Models tab group, in this page
    /// order. Process and sandbox sections stay in Providers & Sandboxes.
    #[test]
    fn models_group_holds_every_model_provider_route_and_credential_section() {
        assert_eq!(
            SettingsGroup::Models.sections().collect::<Vec<_>>(),
            vec![
                SettingsSection::ModelRoles,
                SettingsSection::ApiProviders,
                SettingsSection::ApiRoutes,
                SettingsSection::ProviderKeys,
                SettingsSection::ProviderBilling,
                SettingsSection::ModelControl,
                SettingsSection::ProviderSubagents,
                SettingsSection::SystemPrompt,
            ]
        );
        assert_eq!(SettingsGroup::Models.label(), "MODELS & PROVIDERS");
        assert_eq!(
            SettingsGroup::ProvidersAndSandboxes
                .sections()
                .collect::<Vec<_>>(),
            vec![
                SettingsSection::ProviderIsolation,
                SettingsSection::WorkerIsolation,
                SettingsSection::ProviderSkills,
                SettingsSection::HarnessTools,
                SettingsSection::Benchmarks,
                SettingsSection::ClaudeHooks,
                SettingsSection::ClaudeSkills,
            ]
        );
        // Every row of a moved section is still declared, so search finds it.
        for section in SettingsGroup::Models.sections() {
            assert!(
                SETTINGS.iter().any(|spec| spec.section == section),
                "{section:?} keeps its rows"
            );
        }
    }

    #[test]
    fn live_apply_audit_covers_every_setting_and_converted_control() {
        // #9627: load docs/settings-live-apply-audit.md at runtime so exported Seed and standalone terminal workspaces without docs/ compile cleanly.
        let audit_path = std::path::Path::new(rsi_common::manifest_dir!())
            .join("../../docs/settings-live-apply-audit.md");
        match std::fs::read_to_string(&audit_path) {
            Ok(audit) => {
                for spec in SETTINGS {
                    assert!(
                        audit.contains(&format!("(`{:?}`)", spec.id)),
                        "{:?} audit row",
                        spec.id
                    );
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                assert!(
                    !std::path::Path::new(rsi_common::manifest_dir!())
                        .join("../../docs")
                        .exists(),
                    "docs/ exists at workspace root but {} is missing",
                    audit_path.display()
                );
            }
            Err(err) => panic!("failed to read {}: {err}", audit_path.display()),
        }
        for id in [
            SettingId::RetryOnStall,
            SettingId::StallDetection,
            SettingId::ReconciliationLoop,
            SettingId::StallClassifier,
            SettingId::ClassifierModel,
            SettingId::ClassifierIdleClaude,
            SettingId::ClassifierIdleCodex,
            SettingId::ClassifierCooldown,
            SettingId::ClassifierMaxPerSession,
            SettingId::ObservationThreshold,
            SettingId::DreamCooldown,
        ] {
            let spec = SETTINGS.iter().find(|spec| spec.id == id).unwrap();
            assert_eq!(spec.apply, SettingApply::Daemon(ApplyClass::Live), "{id:?}");
        }
    }

    #[test]
    fn every_setting_has_nonempty_summary() {
        for spec in SETTINGS {
            assert!(!spec.label.is_empty(), "{:?} has a label", spec.id);
            assert!(!spec.summary.is_empty(), "{:?} has a summary", spec.id);
            assert!(!spec.keywords.is_empty(), "{:?} has keywords", spec.id);
        }
        for section in SettingsSection::ALL {
            assert!(!section.label().is_empty() && !section.summary().is_empty());
        }
        for group in SettingsGroup::ALL {
            assert!(!group.label().is_empty() && !group.summary().is_empty());
        }
    }

    #[test]
    fn settings_are_in_section_page_order() {
        let order: Vec<usize> = SETTINGS
            .iter()
            .map(|spec| {
                SettingsSection::ALL
                    .iter()
                    .position(|section| *section == spec.section)
                    .expect("section listed in ALL")
            })
            .collect();
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(order, sorted);
        let groups: Vec<SettingsGroup> = SettingsSection::ALL
            .iter()
            .map(|section| section.group())
            .collect();
        let mut sorted_groups = groups.clone();
        sorted_groups.sort_unstable();
        assert_eq!(groups, sorted_groups, "sections are grouped in rail order");
    }

    #[test]
    fn every_section_has_at_least_one_setting() {
        for section in SettingsSection::ALL {
            assert!(
                SETTINGS.iter().any(|spec| spec.section == *section),
                "{section:?} has a row"
            );
        }
    }

    /// #1013: page order is the declaration order of `SETTINGS`; there is no
    /// positional ordinal table. Every id is declared exactly once.
    #[test]
    fn setting_ids_are_declared_exactly_once() {
        assert_eq!(SETTINGS.len(), SettingId::ALL.len());
        for id in SettingId::ALL {
            let declared = SETTINGS.iter().filter(|spec| spec.id == *id).count();
            assert_eq!(declared, 1, "{id:?} is declared once in SETTINGS");
        }
    }

    /// #1013: an entry's position is derived from declaration order, so
    /// inserting a setting shifts no other entry's relative order (two
    /// branches adding settings never renumber each other's rows).
    #[test]
    fn declaration_order_is_stable_when_an_entry_is_added() {
        let ids: Vec<SettingId> = SETTINGS.iter().map(|spec| spec.id).collect();
        let position = |order: &[SettingId], id: SettingId| {
            order.iter().position(|candidate| *candidate == id).unwrap()
        };
        let removed = ids[ids.len() / 2];
        let without: Vec<SettingId> = ids.iter().copied().filter(|id| *id != removed).collect();
        for (a, b) in ids.iter().zip(ids.iter().skip(1)) {
            if *a == removed || *b == removed {
                continue;
            }
            assert_eq!(
                position(&without, *a) < position(&without, *b),
                position(&ids, *a) < position(&ids, *b),
                "adding {removed:?} keeps {a:?} before {b:?}"
            );
        }
        // Order matches the slice itself, not any id-derived number.
        for (position, spec) in SETTINGS.iter().enumerate() {
            assert_eq!(
                SETTINGS.iter().position(|s| s.id == spec.id),
                Some(position)
            );
        }
    }

    /// VP-150: the navigator and card rows document every real option.
    #[test]
    fn navigator_and_card_details_list_every_option() {
        let detail = |id: SettingId| {
            SETTINGS
                .iter()
                .find(|spec| spec.id == id)
                .and_then(|spec| spec.detail)
                .expect("row has detail")
        };
        for preset in [
            crate::types::NavigatorPreset::Dense,
            crate::types::NavigatorPreset::Operations,
            crate::types::NavigatorPreset::Cost,
        ] {
            assert!(detail(SettingId::NavigatorPreset).contains(preset.label()));
        }
        for column in crate::types::NavigatorOptionalColumn::ALL {
            assert!(detail(SettingId::NavigatorColumns).contains(column.label()));
        }
        for field in crate::types::CardField::ALL {
            assert!(detail(SettingId::CardFields).contains(field.label()));
        }
    }

    /// hub #6678: the fence rows state the daemon-socket residual, so the
    /// claim never reads as a boundary while the socket is reachable.
    #[test]
    fn worker_isolation_rows_carry_the_claim_and_the_daemon_socket_residual() {
        let detail = |id: SettingId| {
            SETTINGS
                .iter()
                .find(|spec| spec.id == id)
                .and_then(|spec| spec.detail)
                .expect("worker isolation row has a detail")
        };
        assert!(
            detail(SettingId::WorkerFsIsolation)
                .starts_with(rsi_common::worker_fs_isolation::CLAIM),
            "the mode row leads with the claim verbatim"
        );
        let mode = detail(SettingId::WorkerFsIsolation);
        for said in [
            "a per-sandbox Claude config dir, Codex home or Antigravity home (CLAUDE_CONFIG_DIR, CODEX_HOME or HOME",
            ". macOS and Windows are refused under enforce",
            "a red canary refuses Claude, Codex, Antigravity and in-process launches",
            "(each Claude, Codex or Antigravity turn)",
        ] {
            assert!(mode.contains(said), "{said}: {mode}");
        }
        let status = detail(SettingId::WorkerFsIsolationStatus);
        for residual in rsi_common::worker_fs_isolation::ALWAYS_RESIDUALS {
            assert!(status.contains(residual), "{residual}: {status}");
        }
    }
}
