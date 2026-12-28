use crate::provider_capabilities::ResolvedContextBudget;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use uuid::Uuid;

// === Newtype ID wrappers (Phase 3.1 — Step A, additive) ===
//
// These typed identifiers prevent silent cross-ID mix-ups (e.g., passing a
// `Project.id` where a `Session.id` is expected). The wire format is
// preserved via `#[serde(transparent)]` — JSON serialization is identical to
// the inner type, so old TUI/daemon clients consuming the type-erased shape
// continue to work.
//
// Step A is purely additive: adds the types and `From`/`Display` impls. No
// existing struct fields are migrated yet — Step B (a separate commit) does
// the field migration mechanically across the workspace.
//
// Deliberately NO `Deref` impl: forcing callers to be explicit when they
// need the inner `Uuid` is the entire point of the newtype barrier.

/// Typed identifier for a `Session` row. Prevents mix-ups with other Uuid IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(transparent)]
pub struct SessionId(pub Uuid);

impl SessionId {
    /// Construct a fresh random session id.
    #[must_use]
    pub fn new() -> Self {
        SessionId(Uuid::new_v4())
    }
}
impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}
impl From<Uuid> for SessionId {
    fn from(u: Uuid) -> Self {
        SessionId(u)
    }
}
impl From<SessionId> for Uuid {
    fn from(id: SessionId) -> Self {
        id.0
    }
}

/// Typed identifier for a `ConversationEvent` DB row. Sentinel `UNSAVED`
/// represents pre-persistence events; check via `is_saved()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(transparent)]
pub struct EventId(pub i64);

impl EventId {
    /// Sentinel for events not yet written to the database.
    pub const UNSAVED: EventId = EventId(0);
    /// Returns true when the id has been assigned by the store (non-zero).
    #[inline]
    pub const fn is_saved(self) -> bool {
        self.0 != 0
    }
}
impl std::fmt::Display for EventId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}
impl From<i64> for EventId {
    fn from(n: i64) -> Self {
        EventId(n)
    }
}
impl From<EventId> for i64 {
    fn from(id: EventId) -> Self {
        id.0
    }
}

/// Typed identifier for a `Project` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(transparent)]
pub struct ProjectId(pub Uuid);

impl ProjectId {
    #[must_use]
    pub fn new() -> Self {
        ProjectId(Uuid::new_v4())
    }
}
impl std::fmt::Display for ProjectId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}
impl From<Uuid> for ProjectId {
    fn from(u: Uuid) -> Self {
        ProjectId(u)
    }
}
impl From<ProjectId> for Uuid {
    fn from(id: ProjectId) -> Self {
        id.0
    }
}

/// Typed identifier for a `Workflow` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(transparent)]
pub struct WorkflowId(pub Uuid);

impl WorkflowId {
    #[must_use]
    pub fn new() -> Self {
        WorkflowId(Uuid::new_v4())
    }
}
impl std::fmt::Display for WorkflowId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}
impl From<Uuid> for WorkflowId {
    fn from(u: Uuid) -> Self {
        WorkflowId(u)
    }
}
impl From<WorkflowId> for Uuid {
    fn from(id: WorkflowId) -> Self {
        id.0
    }
}

/// Typed identifier for a `SessionLabel` row (column name `group_id` in schema).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(transparent)]
pub struct LabelId(pub Uuid);

impl LabelId {
    #[must_use]
    pub fn new() -> Self {
        LabelId(Uuid::new_v4())
    }
}
impl std::fmt::Display for LabelId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}
impl From<Uuid> for LabelId {
    fn from(u: Uuid) -> Self {
        LabelId(u)
    }
}
impl From<LabelId> for Uuid {
    fn from(id: LabelId) -> Self {
        id.0
    }
}

/// Typed identifier for a `ScheduledJob` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(transparent)]
pub struct ScheduledJobId(pub Uuid);

impl ScheduledJobId {
    #[must_use]
    pub fn new() -> Self {
        ScheduledJobId(Uuid::new_v4())
    }
}
impl std::fmt::Display for ScheduledJobId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}
impl From<Uuid> for ScheduledJobId {
    fn from(u: Uuid) -> Self {
        ScheduledJobId(u)
    }
}
impl From<ScheduledJobId> for Uuid {
    fn from(id: ScheduledJobId) -> Self {
        id.0
    }
}

/// Project for organizing sessions.
/// Sessions have optional project_id FK enabling per-project analytics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Project {
    pub id: Uuid,
    pub name: String,
    pub path: Option<PathBuf>,
    pub description: Option<String>,
    /// Hex color for UI display (default: Catppuccin blue #89b4fa)
    pub color: String,
    /// Files to inject as project context into session system prompts.
    /// Paths are relative to project path. Read from disk at session launch.
    #[serde(default)]
    pub context_files: Option<Vec<PathBuf>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Project {
    /// Default Catppuccin blue color for new projects.
    pub const DEFAULT_COLOR: &'static str = "#89b4fa";

    /// Hub #3315: the fixed id of the built-in, permanent "RSI home" project
    /// at the daemon's `$HOME`, registered idempotently at every daemon start.
    /// Global and portfolio manager seats are launched there, without a
    /// sandbox. It is never matched by path (a launch in an unregistered
    /// directory under `$HOME` stays unscoped) and never indexed by codegraph.
    pub const HOME_ID: Uuid = Uuid::from_u128(0x0000_0000_0000_4000_8000_7273_6968_6f6d);
    /// Display name of the home project (a numbered suffix if an operator
    /// project already has this name).
    pub const HOME_NAME: &'static str = "RSI home";
    /// Refusal: the home project cannot be deleted. (Projects have no archive
    /// state, so there is no archive path to refuse.)
    pub const HOME_DELETE_REFUSED: &'static str = "home_project_delete_refused";
    /// Refusal: the home project's path is always the daemon's `$HOME`.
    pub const HOME_REPATH_REFUSED: &'static str = "home_project_repath_refused";
    /// Refusal: a session of the home project never gets a sandbox, because
    /// the operator's home directory is itself a git repository and a
    /// worktree of it is never wanted.
    pub const HOME_SANDBOX_REFUSED: &'static str = "home_project_sandbox_refused";
    /// Refusal: the home project holds no Issues. A home seat's
    /// `AgentCreateIssue` without `project_id` files into its admission
    /// project; naming the home project is refused.
    pub const HOME_ISSUE_REFUSED: &'static str = "home_project_issue_refused";
    // #8726: one-sentence refusal naming the supported cross-project route while keeping the code as the leading token.
    pub const HOME_ISSUE_REFUSED_MESSAGE: &'static str = "home_project_issue_refused: the home project holds no Issues; file one Issue in each affected granted project with AgentCreateIssue using project_id and tie them together with a shared label.";
    /// Refusal: a home seat is a portfolio seat with no project manager
    /// configuration, so `succeed_manager` does not apply; it hands its seat on
    /// with `AgentManagerAppointChild` on its own node. The daemon never runs
    /// git in `$HOME` for it.
    pub const HOME_SUCCESSION_REFUSED: &'static str = "home_project_succession_refused";

    /// Whether `id` is the built-in home project.
    pub fn is_home_id(id: Uuid) -> bool {
        id == Self::HOME_ID
    }
}

/// Label for organizing related sessions (lightweight convoy/issue tracking).
/// Sessions link to labels via optional group_id FK (column name preserved for schema compat).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionLabel {
    pub id: Uuid,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    /// Optional project scoping. When set, the label is associated with a project.
    /// Cross-project labels are allowed (project_id = None).
    #[serde(default)]
    pub project_id: Option<Uuid>,
    /// Hex color for UI display (default: Catppuccin mauve #cba6f7).
    pub color: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl SessionLabel {
    /// Default Catppuccin mauve color for new labels.
    pub const DEFAULT_COLOR: &'static str = "#cba6f7";
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingQuestion {
    pub questions: Vec<QuestionItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionItem {
    pub question: String,
    pub header: String,
    #[serde(default)]
    pub options: Vec<QuestionOption>,
    #[serde(default)]
    pub multi_select: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub label: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderModelMismatch {
    pub requested: String,
    pub reported: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    // === Cache line 1: identity + hot render fields (64 bytes) ===
    pub id: Uuid,
    pub status: SessionStatus,
    /// Session kind: Standard or TaskRabbit (one-shot).
    #[serde(default)]
    pub session_kind: SessionKind,
    #[serde(default)]
    pub provider: SessionProvider,
    #[serde(default)]
    pub context_usage_confidence: ContextUsageConfidence,
    /// Depth in context rotation chain. 0 = original session, 1 = first rotation child, etc.
    /// Auto-rotation is blocked once this reaches 4; the session is interrupted with a warning.
    #[serde(default)]
    pub rotation_depth: u32,
    /// Current retry attempt (0 = first run, 1 = first retry).
    /// Only set when max_retries > 0.
    #[serde(default)]
    pub retry_attempt: Option<u8>,
    /// Maximum auto-retry attempts for this session. 0 = no retry.
    #[serde(default)]
    pub max_retries: Option<u8>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Timestamp when session was pinned. None = unpinned.
    #[serde(default)]
    pub pinned_at: Option<DateTime<Utc>>,
    /// Retired testing-needed marker (#6603): no code sets or reads it; the stored column stays inert (no migration).
    #[serde(default)]
    pub testing_needed_at: Option<DateTime<Utc>>,
    /// Timestamp when auto-rotation was disabled for this session. None = rotation enabled (default).
    #[serde(default)]
    pub rotation_disabled_at: Option<DateTime<Utc>>,

    // === Cache line 2-3: display strings ===
    pub query: String,
    /// Haiku-generated or user-set title. Falls back to `query` for display when `None`.
    #[serde(default)]
    pub title: Option<String>,
    /// Normalized operator-facing pipeline function for a direct Epic child.
    /// This is display metadata and never an authority claim.
    #[serde(default)]
    pub agent_role: Option<String>,
    /// Immutable ordinal reserved by the owning Epic's durable logical spawn.
    /// Rotation/successor lineage rows intentionally share this value.
    #[serde(default)]
    pub epic_spawn_ordinal: Option<u32>,
    /// LLM-generated paragraph description of what the session is doing.
    /// Provides richer context than the short title.
    #[serde(default)]
    pub description: Option<String>,
    /// Latest short summary (rolling, updated every ~20 assistant messages).
    /// Daemon-populated from session_summaries table, not user-editable.
    #[serde(default)]
    pub short_summary: Option<String>,
    pub working_dir: PathBuf,
    /// Git branch name resolved from working_dir at session launch.
    /// None if working_dir is not inside a git repository.
    #[serde(default)]
    pub git_branch: Option<String>,
    #[serde(default)]
    pub model: Option<String>,

    // === Cache line 4: secondary identity ===
    pub claude_session_id: Option<String>,
    /// Optional project association for organization/analytics.
    #[serde(default)]
    pub project_id: Option<Uuid>,
    /// Parent session ID for context rotation chains.
    /// When a session is rotated, the child session's continued_from points to the parent.
    #[serde(default)]
    pub continued_from: Option<Uuid>,
    /// Hierarchical parent session ID (organizational tree — Group/Epic containers).
    /// Independent of `continued_from` (which tracks rotation chains).
    /// `None` = top-level session.
    #[serde(default)]
    pub parent_id: Option<Uuid>,
    /// Lead/orchestrator session for this container. Only meaningful when
    /// `session_kind` is `Group` or `Epic`. Points at a leaf child whose
    /// `parent_id == self.id`. `None` = no lead assigned.
    /// Maintained by daemon: auto-promoted to first launched child;
    /// re-pointed on rotation; cleared on delete.
    #[serde(default)]
    pub lead_session_id: Option<Uuid>,
    /// Path to handoff document if this session wrote one during context rotation.
    /// Populated when parent session writes a handoff file detected via Write tool interception.
    #[serde(default)]
    pub handoff_filepath: Option<String>,
    /// User-defined description of the active task. Injected into the system prompt
    /// on launch, continue, and rotation. Survives context rotation via inheritance.
    /// Set via `:context <text>` command, cleared with bare `:context`.
    #[serde(default)]
    pub active_task: Option<String>,
    /// Optional label assignment for organizing related sessions.
    /// Field name `group_id` preserved for schema compatibility.
    #[serde(default)]
    pub group_id: Option<Uuid>,
    /// Fallback single-tag for legacy callsites and the synthetic
    /// "untagged" pill (per locked decision §3.3, INDEX.md:52). Empty
    /// string means untagged. Multi-tag rollout uses `tags` (below) and
    /// the `session_tags` join table (P1.5 populates from DB).
    #[serde(default)]
    pub tag: String,
    /// Multi-tag set for this session. Populated from the `session_tags`
    /// join table during `restore_sessions` (deferred to P1.5 — this ticket
    /// leaves it empty). Per §2.1 (INDEX.md:23).
    #[serde(default)]
    pub tags: Vec<String>,
    /// ID of the scheduled job that spawned this session (if any).
    #[serde(default)]
    pub scheduled_job_id: Option<Uuid>,
    #[serde(default)]
    pub stop_reason: Option<String>,

    // === Cache line 5+: cold analytics ===
    #[serde(default)]
    pub cost_usd: Option<f64>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    // #9339: per-provider turn unit — Claude's CLI turn count, a flat 1 per Antigravity `--print` run, absent for the Codex/Harness transports.
    pub num_turns: Option<u32>,
    // Token usage from Claude's stream events (for context window tracking)
    #[serde(default)]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub output_tokens: Option<u64>,
    #[serde(default)]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_context_budget: Option<ResolvedContextBudget>,
    /// Per-call peak full prompt (context-fill numerator). Not an accumulated
    /// total. For cumulative prompt across all calls, see `total_prompt_tokens`.
    #[serde(default)]
    pub total_input_tokens: Option<u64>,
    /// Cumulative full prompt of every model call (uncached input +
    /// cache_creation + cache_read), fed per provider.
    #[serde(default)]
    pub total_prompt_tokens: Option<u64>,
    #[serde(default)]
    pub total_output_tokens: Option<u64>,
    #[serde(default)]
    pub total_cache_creation_tokens: Option<u64>,
    #[serde(default)]
    pub total_cache_read_tokens: Option<u64>,
    /// Daemon-counted input tokens (query + tool results) — no API dependency.
    #[serde(default)]
    pub daemon_input_tokens: Option<u64>,
    /// Daemon-counted output tokens (assistant text content) — no API dependency.
    #[serde(default)]
    pub daemon_output_tokens: Option<u64>,
    /// Context-window fill percentage (0.0–100.0), DERIVED ON READ by the daemon
    /// and stamped onto every `Session` it returns over RPC. The daemon is the
    /// single source of truth: live/active sessions use runtime state, idle ones
    /// are computed from persisted token fields, both through one shared formula.
    /// NOT a DB column — never persisted, never written by row mappers; `None`
    /// before the daemon stamps it. The TUI renders this value and does not
    /// recompute pct from `context_window`/token fields.
    #[serde(default)]
    pub context_fill_pct: Option<f64>,
    /// When the provider usage-limit hold on this session ends (hub #6860,
    /// #994), DERIVED ON READ by the daemon from `Store::session_usage_limit_hold`
    /// and stamped on a `Failed` session whose `stop_reason` is a typed
    /// usage-limit reason while that hold is in force. NOT a DB column; absent
    /// when there is no hold, after it ends, and from older daemons. The TUI
    /// renders it as `held until <reset>` and never recomputes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_limit_hold_until: Option<DateTime<Utc>>,
    /// Path to pipeline artifact written by this session.
    /// Set when model writes to thoughts/shared/{research,plans}/.
    /// Used by TUI to derive the next pipeline step and render action buttons.
    #[serde(default)]
    pub pipeline_artifact: Option<String>,
    /// Per-session topology override. **Deprecated semantics**: previously
    /// "workflow this session belongs to". As of P1.3 (topology-on-epic),
    /// this field is `None` for spawned children; topology is derived on
    /// read via `rsid::session::hierarchy_ops::effective_topology_with_override`
    /// (or its TUI mirror `App::effective_topology`) walking the
    /// `parent_id` chain to the owning Epic. A non-`None` value here means
    /// the user explicitly pinned a topology to this individual session
    /// (typically via the `r` keybinding on the `gv` overlay). Prefer
    /// `effective_topology_with_override` over direct reads of this field.
    #[serde(default)]
    pub workflow_id: Option<Uuid>,
    /// Per-session topology override. When `Some`, supersedes the Epic-derived
    /// topology resolved by `effective_topology_with_override`. `None` (default)
    /// means the session inherits its Epic ancestor's topology.
    #[serde(default)]
    pub workflow_id_override: Option<Uuid>,
    #[serde(default)]
    pub pending_question: Option<PendingQuestion>,
    /// Whether this session is marked for auto-archive on completion.
    /// Set via `MarkPendingArchive` RPC; daemon auto-archives when session finishes.
    #[serde(default)]
    pub pending_archive: bool,
    /// Effort level used for this session when supported by the provider.
    /// Values: provider/model-specific levels including "low", "medium", "high",
    /// "xhigh", "max", and Codex GPT-6 Astra "ultra".
    #[serde(default)]
    pub effort: Option<String>,

    // === Issue tracker fields (set for issue-driven sessions) ===
    /// External issue tracker identifier (e.g., "ENG-42"). Set for issue-driven sessions.
    #[serde(default)]
    pub issue_identifier: Option<String>,
    /// External issue tracker URL for the source issue.
    #[serde(default)]
    pub issue_url: Option<String>,
    /// Format: Issue ID as supplied by the originating tracker.
    #[serde(default)]
    pub issue_tracker_id: Option<String>,

    // === Rating + harness versioning + outcome telemetry ===
    //
    // Nullability contract (Q3 resolution): every field in this block is
    // `Option<...>` with `#[serde(default)]`. The distinction between `None`
    // (unmeasured — pre-V38/V41 row, session never ran the relevant probe,
    // or parser couldn't extract a verdict) and `Some(false)` / `Some(0)`
    // (measured, outcome was the zero/false value) is load-bearing. Any
    // downstream analytics code that treats "unmeasured" as zero must do so
    // explicitly via `.unwrap_or(0)` / `.unwrap_or(false)` — never match
    // these as implicit-zero. Rows that pre-date the relevant migration
    // will forever carry `None`, no retroactive backfill runs.
    //
    // Hook site: populated at finalize only (`finalize_session` in
    // `crates/rsid/src/session/lifecycle.rs`). There is no intra-session
    // update path — analytics see one write per session lifetime.
    /// User rating of session outcome (1–10 scale). `None` = unrated.
    #[serde(default)]
    pub rating: Option<i16>,
    /// SHA256 hash of resolved worker_preamble + command + FLYWHEEL + memory bundle at launch.
    /// Enables session reproducibility verification.
    #[serde(default)]
    pub harness_version_hash: Option<String>,
    /// Whether the final `cargo test` invocation in this session passed.
    /// `None` = session never ran `cargo test`, or the final ToolResult was
    /// unparseable. `Some(true)` / `Some(false)` = measured verdict from the
    /// last cargo-test event pair (final-invocation-wins; earlier runs are
    /// ignored). See `crates/rsid/src/session/outcome.rs` for the full parse
    /// contract. Downstream must NOT conflate `None` with `Some(false)`.
    #[serde(default)]
    pub test_passed: Option<bool>,
    /// Whether the final `cargo clippy` invocation in this session passed.
    /// `None` = session never ran `cargo clippy`, or ToolResult was empty.
    /// `Some(true)` / `Some(false)` = measured verdict. A clippy run with
    /// any line beginning `error:` is reported as `Some(false)`; warnings
    /// alone are `Some(true)`. Same None-vs-Some(false) distinction as
    /// `test_passed` — downstream must pattern-match `Option`.
    #[serde(default)]
    pub clippy_passed: Option<bool>,
    /// Total conversation turns in this session, sourced from the provider's
    /// stream-json result event (Claude `num_turns` field). `None` = provider
    /// did not emit a result event (session interrupted before completion).
    /// This is NOT `events.len()` — the events vec contains every ToolUse /
    /// ToolResult and drifts badly from the real turn count.
    // #9339: mirrors `num_turns`, so Antigravity's flat 1 per run and a Codex transport's absent value both land here unchanged.
    #[serde(default)]
    pub turn_count: Option<u32>,
    /// Snapshot of `retry_attempt` at finalize, mirrored into a cold column
    /// so analytics can join on it without reading the hot retry-state path.
    /// `None` for sessions that pre-date V38 (unmeasured). `Some(0)` for a
    /// session that finalized on its first attempt. This is NOT a per-message
    /// / tool-call retry counter — that would require per-turn instrumentation
    /// out of scope for RSI-002. See resolution Q2 in
    /// `thoughts/shared/plans/2026-04-24-rsi-002-server-telemetry-correctness.md`.
    #[serde(default)]
    pub retry_count: Option<u32>,
    /// Cumulative time (milliseconds) this session spent with an open
    /// `AskUserQuestion` (`SessionStatus::WaitingApproval`). `None` for sessions
    /// that pre-date V41. `Some(0)` for sessions that never entered approval.
    /// Resets at rotation/retry boundary — children start fresh at `Some(0)`.
    /// See `thoughts/shared/plans/2026-04-24-rsi-002-server-telemetry-correctness.md`
    /// resolution Q1.
    #[serde(default)]
    pub approval_wait_ms: Option<u64>,
    /// Wall-clock timestamp the session entered its current `WaitingApproval`
    /// interval. `Some(t)` while status == WaitingApproval and a question is
    /// open; `None` otherwise. Derived by the daemon from
    /// `TrackedSession.approval_wait_start: Option<Instant>` (re-anchored to
    /// `Utc::now() - elapsed()` on each `ListSessions` / `GetSession`
    /// projection in `crates/rsid/src/session/queries.rs`).
    ///
    /// NOT persisted to SQLite — this is a transient projection refreshed on
    /// every RPC response. `skip_serializing_if = "Option::is_none"` keeps the
    /// field absent from the JSON wire when `None`, so the existing RPC
    /// schema-lock snapshots
    /// (`crates/rsi-common/tests/snapshots/rpc_snapshots__snap_*_session*.snap`)
    /// do not see a new `null` key and do not need re-acceptance. Pre-V41
    /// clients deserialize `None` via `#[serde(default)]`; back-compatible
    /// with all existing clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_started_at: Option<DateTime<Utc>>,
    /// Accumulated active-work milliseconds for this session — wall-clock time the
    /// monitor loop spent Running MINUS AskUserQuestion (approval) wait. Daemon-side
    /// measurement (provider-agnostic); NOT the provider-reported `duration_ms`.
    /// Add-only floor, monotonic across restart/continue. `None` = unmeasured
    /// (pre-V70 row, or a Group/Epic container that never ran). `Some(0)` =
    /// measured-but-no-work-yet. Rotation/retry children start fresh at `Some(0)`.
    /// TD1 (see thoughts/shared/plans/2026-07-07-TD1-accumulated-work-time.md).
    #[serde(default)]
    pub work_time_ms: Option<u64>,

    // === Sandbox (agent isolation) ===
    /// Which sandbox variant (if any) this session uses. `None` = canonical working_dir.
    #[serde(default)]
    pub sandbox_kind: Option<SandboxKind>,
    /// Absolute path to the sandbox root (e.g. git worktree checkout). `None` when
    /// `sandbox_kind` is `None`. Provider subprocess `current_dir` resolves through
    /// this when `Some`, falling back to `working_dir` otherwise.
    #[serde(default)]
    pub sandbox_root: Option<PathBuf>,
    /// Git branch the sandbox was **assigned** at allocation (when
    /// `sandbox_kind == GitWorktree`), e.g. `rsi/<short>`. This is
    /// branch-at-creation, not a live view: it is written at allocation and
    /// on rotation/restore only and is never reconciled with the worktree's
    /// checked-out branch. Sandboxed agents must not switch branches
    /// (AGENTS.md hard rule 2), but a child that does would leave this field
    /// pointing at a branch with none of its work. To find a child's work tip
    /// read `git -C <sandbox_root> rev-parse HEAD` (or `git worktree list`,
    /// keyed on the session-UUID directory); never resolve by branch name.
    #[serde(default)]
    pub sandbox_branch: Option<String>,
    /// Cleanup state of the on-disk sandbox. Drives orphan sweep logic on daemon restart.
    #[serde(default)]
    pub sandbox_cleanup_state: Option<SandboxCleanupState>,

    /// Marks this session row as an eval replay. Excluded from production
    /// analytics and from default `ListSessions` projections. Set by
    /// `rsi-eval` via `LaunchSessionParams.is_eval=true`. Pre-V44 rows
    /// carry false (column default); never null. See RSI-006.
    #[serde(default)]
    pub is_eval: bool,

    // === Routing enforcement (RSI-010) ===
    /// Declared capability class for this session (from command frontmatter
    /// or an explicit `LaunchConfig.capability_class`). The validator hook in
    /// `crates/rsid/src/session/monitor.rs` compares this against the actual
    /// model's classified tier on `system/init` and emits a warn on mismatch.
    /// `None` for free-text / ad-hoc launches with no command binding.
    #[serde(default)]
    pub capability_class: Option<CapabilityClass>,

    // === Topology binding (P1.7) ===
    /// Topology node this session is bound to. `None` = unbound (manual spawn or
    /// pre-topology session). Identifier matches a node in the topology resolved
    /// via `effective_topology()`.
    #[serde(default)]
    pub topology_node_id: Option<String>,
    /// Iteration count for this `(epic_id, topology_node_id)` tuple.
    /// Default 0 = first iteration (or unbound). Hard-capped at
    /// `MAX_ITERATIONS = 32` at spawn time.
    #[serde(default)]
    pub topology_iteration: u32,

    // === Provider handshake (V99, P1-A) ===
    //
    // Captured from the provider's `system/init` event. These record what the
    // installed CLI *told us* it is and what it *told us* it supports, so a
    // later phase can gate a flag on advertised support instead of assuming it.
    // No backfill: a historical session's negotiated capability set is not
    // recoverable, so pre-V99 rows stay `None`/empty forever.
    /// Provider CLI version string from `system/init` (e.g. `"2.1.259"`).
    /// `None` = never observed (pre-V99 row, non-Claude provider, or a session
    /// that failed before its handshake).
    #[serde(default)]
    pub provider_cli_version: Option<String>,
    /// Capability tokens the provider CLI advertised at `system/init`
    /// (e.g. `["interrupt_receipt_v1", "msg_lifecycle_v1"]`).
    ///
    /// A `Vec` rather than an `Option<Vec>` on purpose: "advertised nothing"
    /// and "not yet observed" are both correctly answered by "this CLI has not
    /// told us it supports anything", and every consumer is a membership test.
    #[serde(default)]
    pub provider_capabilities: Vec<String>,

    // === Richer usage capture (V99, P1-C) ===
    //
    // Extracted from the final `result` event's `usage` object. All `Option`
    // with `#[serde(default)]`: `None` means unmeasured (pre-V99 row, or a
    // provider that does not report the counter), which is distinct from
    // `Some(0)`. Do not collapse the two.
    /// `usage.output_tokens_details.thinking_tokens` — extended-thinking tokens
    /// billed as output.
    #[serde(default)]
    pub thinking_tokens: Option<u64>,
    /// `usage.service_tier` (e.g. `"standard"`, `"priority"`, `"batch"`).
    #[serde(default)]
    pub service_tier: Option<String>,
    /// `usage.cache_creation.ephemeral_1h_input_tokens`.
    ///
    /// Split from the 5m counter deliberately: Claude Code drops from the 1-hour
    /// prompt-cache TTL to the 5-minute TTL once an account draws on usage
    /// credits, which materially changes the cost model for long-lived sessions.
    /// Capturing both is what makes that transition observable rather than an
    /// unexplained cost increase.
    #[serde(default)]
    pub cache_creation_1h_tokens: Option<u64>,
    /// `usage.cache_creation.ephemeral_5m_input_tokens`. See the 1h counter.
    #[serde(default)]
    pub cache_creation_5m_tokens: Option<u64>,
    /// Number of entries in the `result.permission_denials` array.
    ///
    /// A count, not the elements: the array's existence and type are observed
    /// but its element shape is not (only the empty case has ever been seen),
    /// and modelling an unobserved shape would be guesswork. Elements are
    /// deferred to P2-DENIALS pending a probe that produces a real denial.
    #[serde(default)]
    pub permission_denial_count: Option<u64>,
    /// `result.subagent_stats`, stored verbatim as a JSON string.
    ///
    /// Opaque on purpose. The shape is observed but has six nested sub-objects
    /// and a `by_type` map whose keys are unknown, so a column-per-field schema
    /// would be invented rather than known. Verbatim storage is honest and
    /// costs one column.
    #[serde(default)]
    pub subagent_stats_json: Option<String>,
    /// `result.queued_turn_count` — turns still queued when the result landed.
    #[serde(default)]
    pub queued_turn_count: Option<u64>,
    /// `result.terminal_reason` (e.g. `"completed"`). Distinct from
    /// `stop_reason`, which is the model's own stop cause for the last turn.
    #[serde(default)]
    pub terminal_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_model_mismatch: Option<ProviderModelMismatch>,
}

/// Variants of session sandbox isolation. Additional kinds (bwrap, nspawn, ...)
/// are reserved for later iterations; `GitWorktree` is the only active variant today.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[non_exhaustive]
pub enum SandboxKind {
    #[default]
    None,
    /// Isolated via `git worktree add` — filesystem-only.
    GitWorktree,
    // Reserved for future iterations. Keep variants unused-but-serializable so a
    // future daemon can read old rows without a breaking rename.
    // Bubblewrap,
    // SystemdNspawn,
}

/// Lifecycle state of a sandbox root on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[non_exhaustive]
pub enum SandboxCleanupState {
    /// Worktree/root exists on disk and is associated with a live session.
    #[default]
    Live,
    /// Cleanup attempted; filesystem removal confirmed.
    Purged,
    /// Cleanup failed; on-disk state may or may not exist. Orphan sweep retries.
    Failed,
}

/// Stable, bounded pre-effect refusal classes for sandbox custody.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxCustodyErrorCodeV1 {
    TupleIncomplete,
    HistoricalPurged,
    HistoricalTransferred,
    CleanupFailed,
    RootMissing,
    RootOutsideBase,
    RootIdentityMismatch,
    WorktreeMismatch,
    OwnershipMissing,
    OwnershipConflict,
    CustodyChanged,
    ReclaimPrepared,
    RootBusy,
    SourceRevisionUnavailable,
    SourceWorktreeDirty,
    AllocationFailed,
    PersistenceTransitionFailed,
}

impl SandboxCustodyErrorCodeV1 {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TupleIncomplete => "tuple_incomplete",
            Self::HistoricalPurged => "historical_purged",
            Self::HistoricalTransferred => "historical_transferred",
            Self::CleanupFailed => "cleanup_failed",
            Self::RootMissing => "root_missing",
            Self::RootOutsideBase => "root_outside_base",
            Self::RootIdentityMismatch => "root_identity_mismatch",
            Self::WorktreeMismatch => "worktree_mismatch",
            Self::OwnershipMissing => "ownership_missing",
            Self::OwnershipConflict => "ownership_conflict",
            Self::CustodyChanged => "custody_changed",
            Self::ReclaimPrepared => "reclaim_prepared",
            Self::RootBusy => "root_busy",
            Self::SourceRevisionUnavailable => "source_revision_unavailable",
            Self::SourceWorktreeDirty => "source_worktree_dirty",
            Self::AllocationFailed => "allocation_failed",
            Self::PersistenceTransitionFailed => "persistence_transition_failed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxCustodyTransitionV1 {
    FreshLaunch,
    AgentSpawnChild,
    Rotation,
    Retry,
    AgentFresh,
    CodexAppServerReplacement,
    RecursiveLive,
    StartupReconciliation,
    Purge,
    CleanupFailure,
    EffectRevalidation,
    Continue,
    ResumeWake,
    HandoffResume,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxCustodyRecoveryV1 {
    InspectStatus,
    CommitSource,
    RetryAfterReconcile,
    CreateNewSession,
    OperatorRepair,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxCustodyErrorV1 {
    pub version: u8,
    pub code: SandboxCustodyErrorCodeV1,
    pub session_id: Option<Uuid>,
    pub transition: SandboxCustodyTransitionV1,
    pub retryable: bool,
    pub recovery: SandboxCustodyRecoveryV1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionExecutionStateV1 {
    OrdinaryUnsandboxed,
    LiveSandboxed,
    HistoricalPurged,
    HistoricalTransferred,
    HistoricalCleanupFailed,
    Quarantined,
    Invalid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionExecutionFreshnessV1 {
    Verified,
    Unverified,
    Invalid,
}

/// Additive, cached execution projection. `Session.working_dir` remains the
/// canonical repository directory; `effective_cwd` is present only after a
/// current custody verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionExecutionStatusV1 {
    pub schema_version: u8,
    pub projection_version: u8,
    pub state: SessionExecutionStateV1,
    pub freshness: SessionExecutionFreshnessV1,
    pub canonical_repo_dir: PathBuf,
    pub effective_cwd: Option<PathBuf>,
    pub sandbox_root: Option<PathBuf>,
    pub sandbox_branch: Option<String>,
    pub custody_id: Option<Uuid>,
    pub owner_session_id: Option<Uuid>,
    pub owner_generation: Option<u64>,
    pub source_commit: Option<String>,
    pub validated_at: Option<DateTime<Utc>>,
    pub error: Option<SandboxCustodyErrorV1>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionStatusViewV1 {
    #[serde(flatten)]
    pub session: Session,
    pub execution: SessionExecutionStatusV1,
}

/// Capability class for routing enforcement (RSI-010).
///
/// Declared in `.claude/commands/*.md` frontmatter (`capability_class:`) and
/// stamped on `Session.capability_class` at launch. The validator hook in
/// `crates/rsid/src/session/monitor.rs` warns when the actual model's tier
/// disagrees with the declared class.
///
/// - `Architect` — Opus/Sol-class. Multi-file architectural work, nuanced reasoning.
/// - `Implementer` — Sonnet/Terra-class. Standard implementation / research.
/// - `LookupFast` — Haiku/Luna-class. Fast lookups, simple validation.
///
/// Bridge-scope (RSI-010): absorbed by RSI-017's orchestrator/worker split.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityClass {
    /// Opus/Sol-class — multi-file architectural decisions.
    Architect,
    /// Sonnet/Terra-class — standard implementation / research.
    Implementer,
    /// Haiku/Luna-class — fast lookups, simple validation.
    LookupFast,
}

impl CapabilityClass {
    /// Classify a model string into its capability tier.
    ///
    /// Returns `None` for unrecognized models — the validator interprets `None`
    /// as "cannot judge" and suppresses the mismatch warning for that model.
    ///
    /// Normalization: lowercases, strips a leading `anthropic/` or `openai/`
    /// provider namespace. Prefix-matches the canonical model-family tokens
    /// (`claude-opus`, `claude-sonnet`, `claude-haiku`, `claude-3-opus`,
    /// `claude-3-5-haiku`, etc.) and the OpenAI reasoning
    /// families (`gpt-4`, `gpt-5`, `o1`, `o3`). Current Codex Sol/Terra/Luna
    /// suffixes are classified before the generic GPT-5 fallback. The function
    /// is allocation-free outside the one lowercase and `O(1)` in practice.
    pub fn classify(model: &str) -> Option<Self> {
        // Normalize — classification is case-insensitive and strips a leading
        // provider namespace (e.g. "anthropic/") that some configs carry.
        let m = model.to_ascii_lowercase();
        let m = m.strip_prefix("anthropic/").unwrap_or(&m);
        let m = m.strip_prefix("openai/").unwrap_or(m);
        if m.starts_with("gemini-") || m.starts_with("google/gemini-") {
            return Some(Self::Implementer);
        }

        // Anthropic Opus family (current + legacy).
        if m.starts_with("claude-opus") || m.starts_with("claude-3-opus") {
            return Some(Self::Architect);
        }
        // Anthropic Sonnet family.
        if m.starts_with("claude-sonnet") {
            return Some(Self::Implementer);
        }
        // Anthropic Haiku family (current + 3.5 + 3.0).
        if m.starts_with("claude-haiku")
            || m.starts_with("claude-3-5-haiku")
            || m.starts_with("claude-3-haiku")
        {
            return Some(Self::LookupFast);
        }

        // #8579: every GPT-6 point release (`gpt-6.2-sol`) is tiered by its family token.
        if let Some(release) = m.strip_prefix("gpt-6") {
            let family = release.trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
            match family
                .strip_prefix('-')
                .and_then(|rest| rest.split('-').next())
            {
                Some("astra" | "sol") => return Some(Self::Architect),
                Some("terra") => return Some(Self::Implementer),
                Some("luna") => return Some(Self::LookupFast),
                _ => {}
            }
        }

        // Other OpenAI GPT-5 + O-series reasoning maps to Architect-tier.
        if m.starts_with("gpt-5") || m.starts_with("o1") || m.starts_with("o3") {
            return Some(Self::Architect);
        }
        // OpenAI GPT-4 / GPT-3 maps to Implementer-tier.
        if m.starts_with("gpt-4") || m.starts_with("gpt-3") {
            return Some(Self::Implementer);
        }

        // Unknown — validator suppresses mismatch warning.
        None
    }
}

/// Per-launch sandbox request carried by `LaunchSessionParams`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxSpec {
    /// Defaults to `GitWorktree` when spec is present but kind is unset.
    #[serde(default)]
    pub kind: Option<SandboxKind>,
    /// Optional branch name override. Default: `rsi/<session_id_short>`.
    #[serde(default)]
    pub branch: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Default)]
#[non_exhaustive]
pub enum SessionProvider {
    #[default]
    Claude,
    Codex,
    /// Pioneer inference through the Codex CLI custom-provider transport.
    Pioneer,
    /// OpenRouter inference through the Codex CLI custom-provider transport.
    OpenRouter,
    /// Amazon Bedrock Responses API through the Codex CLI custom-provider transport.
    Bedrock,
    /// Local models via Ollama or any local OpenAI-compatible server.
    Local,
    /// Google Antigravity CLI (`agy`) — subprocess-based, plain-text `--print` output.
    Antigravity,
    /// Codex via app-server bidirectional JSON-RPC protocol.
    /// Uses `codex app-server` for structured approval flows and multi-turn continuation.
    CodexAppServer,
    /// Direct API harness — owns the conversation loop, tools, and compaction.
    /// Model string determines which backend API to call (Anthropic, OpenAI, compatible).
    Harness,
}

impl SessionProvider {
    /// Canonical serde spellings, in declaration order.
    pub const CANONICAL_NAMES: &'static [&'static str] = &[
        "Claude",
        "Codex",
        "Pioneer",
        "OpenRouter",
        "Bedrock",
        "Local",
        "Antigravity",
        "CodexAppServer",
        "Harness",
    ];

    /// Parses a provider name case-insensitively (`claude`, `CLAUDE` and
    /// `Claude` are one provider); the legacy `Gemini` spelling maps to
    /// `Antigravity`. Storage keeps the canonical serde spelling.
    #[must_use]
    pub fn parse_name(name: &str) -> Option<Self> {
        Some(match name.trim().to_ascii_lowercase().as_str() {
            "claude" => Self::Claude,
            "codex" => Self::Codex,
            "pioneer" => Self::Pioneer,
            "openrouter" => Self::OpenRouter,
            "bedrock" => Self::Bedrock,
            "local" => Self::Local,
            "antigravity" | "gemini" => Self::Antigravity,
            "codexappserver" => Self::CodexAppServer,
            "harness" => Self::Harness,
            _ => return None,
        })
    }
}

impl<'de> Deserialize<'de> for SessionProvider {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        Self::parse_name(&name).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "unknown session provider {name:?} for field `provider`; accepted (case-insensitive): {}",
                Self::CANONICAL_NAMES.join(", ")
            ))
        })
    }
}

/// Categorizes sessions by their creation intent.
///
/// Leaf kinds (Standard, TaskRabbit, Bug, Story, Task, Feature, Refactor, Research)
/// are spawnable: the daemon launches a provider subprocess for them.
///
/// Container kinds (Group, Epic) are organizational nodes only;
/// they cannot be spawned as processes and only hold child sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[non_exhaustive]
pub enum SessionKind {
    #[default]
    Standard,
    TaskRabbit,
    Bug,
    /// Container kind — top-level organizational node. Children: Standard, Epic.
    Group,
    /// Container kind — holds Story/Task/Bug/Feature/Refactor/Research children under a Group.
    Epic,
    /// Leaf kind — narrative / planning unit under an Epic.
    Story,
    /// Leaf kind — work unit under an Epic.
    Task,
    /// Leaf kind — feature work (new capability, additive change).
    Feature,
    /// Leaf kind — refactor (no behavior change, structural improvement).
    Refactor,
    /// Leaf kind — research / investigation (output is findings, not code).
    Research,
}

/// Returns true if the kind is a spawnable leaf (daemon will launch a subprocess).
#[inline]
pub fn is_leaf_kind(k: SessionKind) -> bool {
    matches!(
        k,
        SessionKind::Standard
            | SessionKind::TaskRabbit
            | SessionKind::Bug
            | SessionKind::Story
            | SessionKind::Task
            | SessionKind::Feature
            | SessionKind::Refactor
            | SessionKind::Research
    )
}

/// Returns true if the kind is a container (organizational node, non-spawnable).
#[inline]
pub fn is_container_kind(k: SessionKind) -> bool {
    matches!(k, SessionKind::Group | SessionKind::Epic)
}

/// Returns the legal child-kind set for a given parent.
///
/// - `None` (root): [Standard, Group]
/// - `Some(Group)`: [Standard, Epic]
/// - `Some(Epic)`:  [Story, Task, Bug, Feature, Refactor, Research]
/// - any leaf parent: `&[]` (leaves cannot contain children)
pub fn legal_children(parent: Option<SessionKind>) -> &'static [SessionKind] {
    match parent {
        None => &[SessionKind::Standard, SessionKind::Group],
        Some(SessionKind::Group) => &[SessionKind::Standard, SessionKind::Epic],
        Some(SessionKind::Epic) => &[
            SessionKind::Story,
            SessionKind::Task,
            SessionKind::Bug,
            SessionKind::Feature,
            SessionKind::Refactor,
            SessionKind::Research,
        ],
        Some(SessionKind::Standard)
        | Some(SessionKind::TaskRabbit)
        | Some(SessionKind::Bug)
        | Some(SessionKind::Story)
        | Some(SessionKind::Task)
        | Some(SessionKind::Feature)
        | Some(SessionKind::Refactor)
        | Some(SessionKind::Research) => &[],
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum SessionStatus {
    Starting,
    Running,
    WaitingApproval,
    Completed,
    Failed,
    Interrupted,
    Archived,
    Deleted,
}

impl SessionStatus {
    /// Returns true if this status represents a terminal/final state.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Interrupted | Self::Archived
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationEvent {
    // Hot path — accessed on every render/filter
    pub id: i64,
    pub session_id: Uuid,
    pub sequence: i32,
    pub event_type: EventType,
    pub role: Option<Role>,
    pub created_at: DateTime<Utc>,
    // Display
    pub content: String,
    pub tool_name: Option<String>,
    // Cold — only populated for ToolUse events
    pub tool_input: Option<Box<serde_json::Value>>,
    /// Reference to offloaded content (compression). Set when event content has been summarized.
    #[serde(default)]
    pub offload_id: Option<String>,
    /// Provider-assigned tool call id. Set on `ToolUse` events (the block's `id`)
    /// and on `ToolResult` events (the block's `tool_use_id`), giving offline
    /// analysis a typed, indexed join key to pair a call with its result.
    ///
    /// `None` means unpairable: either the event is not tool-related, the
    /// provider did not supply an id, or the row predates the V81 migration.
    /// It is never inferred by adjacency — a guess here would be indistinguishable
    /// from ground truth downstream.
    #[serde(default)]
    pub tool_use_id: Option<String>,
    /// Free-form structured observations about this event (duration, exit code,
    /// token counts, truncation/error flags). Deliberately open-ended so future
    /// observations do not require another migration on this hot table.
    #[serde(default)]
    pub metadata: Option<Box<serde_json::Value>>,
}

/// `metadata.source` value marking a user-role transcript event as an operator
/// message the daemon delivered to a running session at a tool boundary (#1062).
pub const OPERATOR_EVENT_SOURCE: &str = "operator";

/// Metadata key of a `System` row that reports provider-session health (#2756):
/// a worker without its `rsi-agent` tools, a failed plugin or MCP server, or a
/// `system/api_retry` category. The value is an object whose `kind` names the
/// class.
pub const PROVIDER_HEALTH_METADATA_KEY: &str = "provider_health";

impl ConversationEvent {
    // #8985: a provider diagnostic is recorded as an assistant message, but the agent did not write it.
    #[must_use]
    pub fn is_agent_reply(&self) -> bool {
        self.event_type == EventType::Message
            && self.role == Some(Role::Assistant)
            && !crate::agent_session_events::is_provider_diagnostic_metadata(
                self.metadata.as_deref(),
            )
    }

    /// True for a `System` row that reports provider-session health (#2756).
    /// The TUI shows it even when ordinary system rows are hidden: it is the
    /// operator's evidence that a worker looks healthy but has no tools, or
    /// why its provider failed (#9761, a provider diagnostic).
    #[must_use]
    pub fn is_provider_health_notice(&self) -> bool {
        self.event_type == EventType::System
            && self.metadata.as_deref().is_some_and(|metadata| {
                metadata.get(PROVIDER_HEALTH_METADATA_KEY).is_some()
                    || crate::agent_session_events::is_provider_diagnostic_metadata(Some(metadata))
            })
    }

    /// True for a user-role event that carries an operator message delivered
    /// at a tool boundary; the TUI labels it "Operator" instead of "You".
    #[must_use]
    pub fn is_operator_message(&self) -> bool {
        self.role == Some(Role::User)
            && self
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("source"))
                .and_then(serde_json::Value::as_str)
                == Some(OPERATOR_EVENT_SOURCE)
    }

    /// True for a user-role `Message` whose content is a daemon envelope
    /// (wake, watch, stall nudge, agent mail). The wire role is `User` because
    /// headless providers have one inbound channel; the TUI classifies these
    /// as daemon notices, never as the operator's own turns. Uses the shared
    /// [`crate::daemon_message::is_daemon_message`] rule.
    #[must_use]
    pub fn is_daemon_notice(&self) -> bool {
        self.event_type == EventType::Message
            && self.role == Some(Role::User)
            && crate::daemon_message::is_daemon_message(&self.content)
    }
}

/// Severity stored for a session-attributed daemon diagnostic. Deliberately
/// narrower than `tracing::Level`; this is not a mirror of daemon logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum SessionDiagnosticLevelV1 {
    Warn,
    Error,
}

/// A bounded daemon diagnostic attributed to one session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionDiagnosticV1 {
    pub id: i64,
    pub session_id: Uuid,
    pub timestamp: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
    pub occurrence_count: i64,
    pub level: SessionDiagnosticLevelV1,
    pub message: String,
    pub fields: Option<serde_json::Value>,
}

/// Insert contract for a session diagnostic. The Store validates message and
/// field bounds before persisting this value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewSessionDiagnosticV1 {
    pub session_id: Uuid,
    pub timestamp: DateTime<Utc>,
    pub level: SessionDiagnosticLevelV1,
    pub message: String,
    pub fields: Option<serde_json::Value>,
}

/// A bounded page of session diagnostics. `next_after_id` is present when the
/// page reached its requested limit; requesting it may produce an empty page
/// if no further records exist.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionDiagnosticsPageV1 {
    pub diagnostics: Vec<SessionDiagnosticV1>,
    pub next_after_id: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum EventType {
    Message,
    ToolUse,
    ToolResult,
    System,
    /// Extended thinking / reasoning content from Claude.
    /// Hidden by default in detail view; rendered as a collapsed count bubble.
    Thinking,
    /// Event whose content has been offloaded (compressed).
    /// Original content stored separately; event shows `[[OFFLOAD:id]]` marker + summary.
    Compressed,
    /// Durable agent task-plan update.
    Plan,
    /// Operator-configured completion gate result.
    #[serde(rename = "CompletionGate", alias = "completiongate")]
    CompletionGate,
    CanvasPublished,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Role {
    User,
    Assistant,
}

/// Confidence classification for live context usage calculations.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ContextUsageConfidence {
    /// Daemon-counted directly from streamed content — real-time, no API dependency.
    Counted,
    /// Usage data contains both prompt and cache tokens for an exact total.
    Full,
    /// Usage data is missing cache tokens or other fields — best-effort approximation.
    Partial,
    /// API previously reported usage but no update has arrived within the daemon's
    /// staleness window (default 60s) on a Running session. The daemon keeps the
    /// last API-reported percentage but marks the reading stale; TUI renders a
    /// distinct `!` indicator. Runtime-only — never persisted to the DB; on
    /// rehydrate, the DB value resets to `Missing` (same as today).
    Stale,
    /// No usage data reported for the chunk; accumulator is stale until next update.
    #[default]
    Missing,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Approval {
    pub id: Uuid,
    pub session_id: Uuid,
    pub tool_name: String,
    pub tool_input: serde_json::Value,
    pub status: ApprovalStatus,
    pub created_at: DateTime<Utc>,
    pub resolved_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ApprovalStatus {
    Pending,
    Approved,
    Denied,
}

/// Lifecycle hook points where the daemon can intercept and mutate behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum HookPoint {
    BeforeLaunch,
    AfterLaunch,
    OnToolUse,
    BeforeToolDispatch,
    BeforeCompression,
    BeforeRotation,
    BeforeFinalize,
    BeforeArchive,
}

/// Pipeline workflow stage. Strictly forward-only progression.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum WorkflowStage {
    /// Research session launched.
    Research,
    /// Research artifact detected.
    ResearchComplete,
    /// Plan session launched or continued.
    Planning,
    /// Plan artifact detected.
    PlanComplete,
    /// Implement session launched or continued.
    Implementing,
    /// Implement session completed.
    ImplementComplete,
    /// Fully done (manual or future automation).
    Complete,
}

/// A workflow represents an "idea" — a unit of work progressing through
/// the research → plan → implement pipeline. Sessions link to workflows via FK.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Workflow {
    pub id: Uuid,
    pub title: String,
    pub stage: WorkflowStage,
    /// Path to the latest pipeline artifact (research doc, plan doc, etc.).
    /// Used by TUI to construct the next pipeline command.
    pub artifact_path: Option<String>,
    pub project_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Workflow metadata plus the editor-facing definition payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowDocument {
    pub workflow: Workflow,
    pub definition: serde_json::Value,
}

// ───────────────────────────────────────────────────────────────────────────
// Topology — DB-stored named template for executable workflow DAGs.
// Peer of `Workflow` (which tracks pipeline-stage progression). Topologies
// live on Epic containers; sessions resolve their effective topology by
// walking up `parent_id` until a non-NULL `workflow_id_override` is found
// (resolved via `effective_topology_with_override` in
// `crates/rsid/src/session/hierarchy_ops.rs`). Per locked decision §2.2
// (INDEX.md:24), topologies are DB-stored, editable via the `gv` graph
// overlay.
// ───────────────────────────────────────────────────────────────────────────

/// A named, DB-stored topology template (executable DAG with optional loop guards).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Topology {
    pub id: Uuid,
    pub name: String,
    pub definition: TopologyDefinition,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Typed (not free-form) topology definition. Round-trips through the
/// `topologies.definition_json` SQLite column via serde_json.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TopologyDefinition {
    pub nodes: Vec<TopologyNode>,
    pub edges: Vec<TopologyEdge>,
    /// Topology-level loop-guard predicate. Per §B1 (INDEX.md:40), any of
    /// per-node max_iterations / lead-emits-/halt / topology-level until
    /// can terminate the loop; daemon enforces hard cap MAX_ITERATIONS = 32.
    #[serde(default)]
    pub until: Option<UntilCondition>,
}

/// One node in a topology DAG.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TopologyNode {
    /// Stable string identifier within the topology (referenced by edges).
    pub id: String,
    /// Session kind to spawn when this node is scheduled.
    pub kind: SessionKind,
    /// Display label for graph overlay rendering.
    pub label: String,
    /// IDs of prerequisite nodes that must complete before this node fires.
    #[serde(default)]
    pub prereqs: Vec<String>,
    /// Per-node iteration cap (per §B1). None = no per-node cap; daemon's
    /// MAX_ITERATIONS = 32 still applies as a hard ceiling.
    #[serde(default)]
    pub max_iterations: Option<u32>,
    /// What to do when a child session at this node fails.
    #[serde(default)]
    pub on_failure: Option<FailurePolicy>,
    /// Opaque per-node parameter bag. Daemon performs no validation; the
    /// spawn coordinator and topology executor (Phase 5) own the contract.
    /// Examples: `audience="myself"`, `model="gpt-5"`,
    /// `max_revision_iterations=2`. Missing key on a stored topology
    /// deserializes to an empty map (`#[serde(default)]`).
    /// Do NOT add `skip_serializing_if` — empty `{}` must serialize as `{}`
    /// to keep the JSON shape stable for downstream tooling.
    #[serde(default)]
    pub params: HashMap<String, serde_json::Value>,
}

/// One directed edge in a topology DAG.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TopologyEdge {
    pub from: String,
    pub to: String,
    /// Marks the edge as part of a loop (re-fires `to` when `from` completes).
    #[serde(default)]
    pub loop_edge: bool,
}

// ─── Deterministic topology steps (#635) ────────────────────────────────────
//
// A node's typed kind lives in `TopologyNode.params["step"]` and an edge's
// routing condition in the *target* node's `params["when"]` map, keyed by the
// source node id — the same convention as `params["custody"]["from"]`. A node
// without `step` is a legacy session node; an edge without an entry is
// `success`. Both are decoded strictly: unknown fields (argv, env, a script
// path, an effect class) are hard errors, never ignored.

/// `TopologyNode.params` key holding the node's [`TopologyStep`].
pub const TOPOLOGY_STEP_PARAM: &str = "step";
/// `TopologyNode.params` key holding `{source_node_id: EdgeWhen}`.
pub const TOPOLOGY_WHEN_PARAM: &str = "when";
/// #8879: `params.build_free: true` marks a session node that submits no build or test job.
pub const TOPOLOGY_BUILD_FREE_PARAM: &str = "build_free";
/// Node parameters that would let an author choose what a command node runs
/// or how its effects are classified. Refused on every node (plan §3 rule 8).
pub const TOPOLOGY_FORBIDDEN_AUTHOR_PARAMS: &[&str] =
    &["argv", "env", "script", "script_path", "effect_class"];

/// The typed kind of one topology node.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TopologyStep {
    /// An ordinary agent session. Succeeds only on a validated
    /// `PIPELINE HANDOFF` with `status: complete` and a clean tree.
    Session {
        /// HEAD must differ from the fork commit.
        #[serde(default)]
        expects_commit: bool,
        /// Render upstream nodes' full last message into this node's prompt.
        #[serde(default)]
        pass_content: bool,
        /// #2249: settle `succeeded` only when the daemon finds a terminal
        /// `scoped_test` job owned by this node's session whose receipt
        /// `head` is the result commit and whose failures, if any, are all
        /// known failure signatures. Needs `expects_commit`. Absent when
        /// false, so stored definitions keep their canonical text.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        require_verified: bool,
        /// #2759: ask the harness to validate the handoff's shape before RSI
        /// parses it. On the turn the daemon opens to obtain a repeated
        /// handoff (the #2584 format continuation), Claude gets
        /// `--json-schema` and Codex `--output-schema` + `-o`; the parser
        /// accepts that payload as the handoff and still accepts free text.
        /// Absent when false, so stored definitions keep their canonical text
        /// and digests; the daemon setting `structured_handoff_default` makes
        /// every session node opt in.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        structured_handoff: bool,
    },
    /// One closed, daemon-owned catalog operation.
    Command { op: CatalogOp },
    /// A pure boolean over upstream typed outputs.
    Gate { condition: GateCondition },
    /// #7220: the daemon asks the decision model one typed question and takes either `fallback` or every other edge.
    Decision {
        question: String,
        options: std::collections::BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        state: Vec<String>,
        min_confidence: f64,
        fallback: String,
    },
    /// An independent review of the commit another node produced (#1641).
    /// The daemon asks the review service for an assignment, waits for its
    /// verdict, and routes `verdict_accepted` / `verdict_changes_requested`
    /// edges. It runs no agent turn of the topology's own.
    Review {
        /// Node whose result commit is reviewed.
        of: String,
        /// Explicit reviewer launch; its vendor family must differ from the
        /// author's unless `independence` is `model`.
        reviewer: ReviewerLaunch,
        /// How independent the reviewer must be of the author (#6226). Absent
        /// is `vendor_family`, so stored definitions keep their canonical text
        /// and digests.
        #[serde(default, skip_serializing_if = "ReviewIndependence::is_vendor_family")]
        independence: ReviewIndependence,
        /// Review rounds before the node blocks with
        /// `review_rounds_exhausted`.
        #[serde(default = "default_review_rounds")]
        max_rounds: u8,
    },
    /// Publish the accepted commit through the daemon merge queue (#1641 S2).
    /// The daemon enqueues on behalf of the execution's owning manager or
    /// Epic lead, waits on the queue entry without any agent turn, and
    /// branches on published versus refused. It is never an author command:
    /// the only inputs are the accepted node and optional `PACKAGE=FILTER`
    /// gate filters.
    Land {
        /// The node whose accepted commit is landed: a review node (the land
        /// node's only forward input is its `verdict_accepted` edge), or a
        /// `require_verified` session node (#2249; its `success` edge). The
        /// latter is admitted by the node's own verification receipt and never
        /// lands a source that carries a migration.
        accepted: String,
        /// `PACKAGE=FILTER` test filters for the queue entry; empty lets the
        /// lander derive the observing tests.
        #[serde(default)]
        test_filters: Vec<String>,
        /// #2260: when the queue entry publishes, close the execution's input
        /// Issue (`inputs.issue`) as the execution's owner and note the
        /// landing on the execution. The execution is refused at accept
        /// (`issue_input_required`) without that input. A refused authority is
        /// an output field of the land (`issue_close`), never a failed land.
        /// Absent when false, so stored definitions keep their canonical text
        /// and digests.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        close_issue: bool,
    },
}

/// Most review rounds one review node may allow (the store's per-revision cap).
pub const TOPOLOGY_MAX_REVIEW_ROUNDS: u8 = 3;

const fn default_review_rounds() -> u8 {
    2
}

/// How independent a review node's reviewer must be of the author node (#6226).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReviewIndependence {
    /// Plan §5.3: the reviewer's vendor family differs from the author's.
    #[default]
    VendorFamily,
    /// An explicit opt-in: a different model is enough, even of the author's
    /// vendor family (for example an Opus reviewer of a Sonnet author while
    /// the operator grants no other family). Both models must still be named.
    Model,
}

impl ReviewIndependence {
    /// Whether this is the default, plan §5.3 rule.
    #[must_use]
    pub const fn is_vendor_family(&self) -> bool {
        matches!(self, Self::VendorFamily)
    }
}

/// The explicit provider, model and effort of a review node's reviewer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReviewerLaunch {
    pub provider: SessionProvider,
    pub model: String,
    pub effort: String,
}

impl TopologyStep {
    /// Stored `topology_node_attempts.node_kind` value.
    #[must_use]
    pub const fn kind_name(&self) -> &'static str {
        match self {
            Self::Session { .. } => "session",
            Self::Command { .. } => "command",
            Self::Gate { .. } => "gate",
            // #7220: its attempt row is stored as a `gate`; the released CHECK lists no `decision`.
            Self::Decision { .. } => "decision",
            Self::Review { .. } => "review",
            Self::Land { .. } => "land",
        }
    }
}

/// Maximum length of a catalog test filter.
pub const CATALOG_FILTER_MAX_LEN: usize = 128;
/// Maximum number of crates one `rolling_baseline` names.
pub const CATALOG_MAX_CRATES: usize = 8;
/// Crates `rolling_baseline` covers when none are named.
pub const ROLLING_BASELINE_DEFAULT_CRATES: &[&str] = &["rsi-common", "rsid", "rsi"];

/// The closed command catalog (plan §3.2). The daemon builds argv and env
/// and derives the effect class; an author supplies only these typed params.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "name", rename_all = "snake_case", deny_unknown_fields)]
pub enum CatalogOp {
    CargoTestFocused {
        #[serde(rename = "crate")]
        krate: String,
        #[serde(default)]
        filter: Option<String>,
        #[serde(default)]
        lib_only: bool,
    },
    CargoClippyCrate {
        #[serde(rename = "crate")]
        krate: String,
    },
    CargoCheckCrate {
        #[serde(rename = "crate")]
        krate: String,
    },
    RollingBaseline {
        #[serde(default)]
        crates: Option<Vec<String>>,
    },
}

impl CatalogOp {
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::CargoTestFocused { .. } => "cargo_test_focused",
            Self::CargoClippyCrate { .. } => "cargo_clippy_crate",
            Self::CargoCheckCrate { .. } => "cargo_check_crate",
            Self::RollingBaseline { .. } => "rolling_baseline",
        }
    }

    /// Every crate the op names (the default set for a bare baseline).
    pub fn crates(&self) -> Vec<&str> {
        match self {
            Self::CargoTestFocused { krate, .. }
            | Self::CargoClippyCrate { krate }
            | Self::CargoCheckCrate { krate } => vec![krate.as_str()],
            Self::RollingBaseline {
                crates: Some(crates),
            } => crates.iter().map(String::as_str).collect(),
            Self::RollingBaseline { crates: None } => ROLLING_BASELINE_DEFAULT_CRATES.to_vec(),
        }
    }

    /// Syntactic parameter validation. Workspace membership is checked
    /// against the execution repository at execute time.
    ///
    /// # Errors
    ///
    /// Returns a description of the first invalid parameter.
    pub fn validate(&self) -> Result<(), String> {
        if let Self::RollingBaseline {
            crates: Some(crates),
        } = self
        {
            if crates.is_empty() || crates.len() > CATALOG_MAX_CRATES {
                return Err(format!(
                    "rolling_baseline crates must name 1..={CATALOG_MAX_CRATES} crates"
                ));
            }
            let unique: std::collections::HashSet<&String> = crates.iter().collect();
            if unique.len() != crates.len() {
                return Err("rolling_baseline crates must be unique".into());
            }
        }
        for krate in self.crates() {
            let valid = !krate.is_empty()
                && krate.len() <= 64
                && krate
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                && !krate.starts_with('-');
            if !valid {
                return Err(format!("invalid crate name {krate:?}"));
            }
        }
        if let Self::CargoTestFocused {
            filter: Some(filter),
            ..
        } = self
        {
            let valid = !filter.is_empty()
                && filter.len() <= CATALOG_FILTER_MAX_LEN
                && filter
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b':');
            if !valid {
                return Err(format!(
                    "test filter must match [A-Za-z0-9_:]{{1,{CATALOG_FILTER_MAX_LEN}}}"
                ));
            }
        }
        Ok(())
    }
}

/// Maximum nesting depth of a gate condition.
pub const GATE_MAX_DEPTH: usize = 16;
/// Maximum operands of one `and`/`or`, and values of one `in`.
pub const GATE_MAX_OPERANDS: usize = 32;

/// A closed boolean AST over upstream typed outputs (plan §3). Every `path`
/// is `nodes.<ancestor_id>.<field>[.<field>…]`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum GateCondition {
    Eq {
        path: String,
        value: serde_json::Value,
    },
    Ne {
        path: String,
        value: serde_json::Value,
    },
    In {
        path: String,
        values: Vec<serde_json::Value>,
    },
    Exists {
        path: String,
    },
    Lt {
        path: String,
        value: f64,
    },
    Le {
        path: String,
        value: f64,
    },
    Gt {
        path: String,
        value: f64,
    },
    Ge {
        path: String,
        value: f64,
    },
    And {
        args: Vec<Self>,
    },
    Or {
        args: Vec<Self>,
    },
    Not {
        arg: Box<Self>,
    },
}

impl GateCondition {
    /// Every path the condition reads, in AST order.
    #[must_use]
    pub fn paths(&self) -> Vec<&str> {
        let mut paths = Vec::new();
        self.collect_paths(&mut paths);
        paths
    }

    fn collect_paths<'a>(&'a self, paths: &mut Vec<&'a str>) {
        match self {
            Self::Eq { path, .. }
            | Self::Ne { path, .. }
            | Self::In { path, .. }
            | Self::Exists { path }
            | Self::Lt { path, .. }
            | Self::Le { path, .. }
            | Self::Gt { path, .. }
            | Self::Ge { path, .. } => paths.push(path),
            Self::And { args } | Self::Or { args } => {
                for arg in args {
                    arg.collect_paths(paths);
                }
            }
            Self::Not { arg } => arg.collect_paths(paths),
        }
    }

    /// Shape validation: bounded depth and operands, well-formed paths.
    /// Returns the referenced node ids.
    ///
    /// # Errors
    ///
    /// Returns a description of the first malformed element.
    pub fn validate(&self) -> Result<std::collections::BTreeSet<String>, String> {
        self.validate_depth(1)?;
        let mut nodes = std::collections::BTreeSet::new();
        for path in self.paths() {
            nodes.insert(gate_path_node(path)?.to_owned());
        }
        Ok(nodes)
    }

    fn validate_depth(&self, depth: usize) -> Result<(), String> {
        if depth > GATE_MAX_DEPTH {
            return Err(format!("gate condition deeper than {GATE_MAX_DEPTH}"));
        }
        match self {
            Self::And { args } | Self::Or { args } => {
                if args.is_empty() || args.len() > GATE_MAX_OPERANDS {
                    return Err(format!("and/or take 1..={GATE_MAX_OPERANDS} operands"));
                }
                args.iter()
                    .try_for_each(|arg| arg.validate_depth(depth + 1))
            }
            Self::Not { arg } => arg.validate_depth(depth + 1),
            Self::In { values, .. } if values.is_empty() || values.len() > GATE_MAX_OPERANDS => {
                Err(format!("in takes 1..={GATE_MAX_OPERANDS} values"))
            }
            Self::Lt { value, .. }
            | Self::Le { value, .. }
            | Self::Gt { value, .. }
            | Self::Ge { value, .. }
                if !value.is_finite() =>
            {
                Err("ordering comparisons need a finite number".into())
            }
            _ => Ok(()),
        }
    }
}

/// Split `nodes.<id>.<field>…` and return `<id>`.
///
/// # Errors
///
/// Returns a description when the path is not of that form.
pub fn gate_path_node(path: &str) -> Result<&str, String> {
    let mut segments = path.split('.');
    let valid_segment = |segment: &str| {
        !segment.is_empty()
            && segment.len() <= 64
            && segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    };
    let (Some("nodes"), Some(node), Some(field)) =
        (segments.next(), segments.next(), segments.next())
    else {
        return Err(format!("gate path {path:?} must be nodes.<id>.<field>"));
    };
    if !valid_segment(node) || !valid_segment(field) || !segments.all(valid_segment) {
        return Err(format!("gate path {path:?} has an invalid segment"));
    }
    Ok(node)
}

/// When an edge is taken (plan §3). An untaken edge never feeds its
/// target; a node whose incoming edges are all untaken is `skipped`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeWhen {
    #[default]
    Success,
    Failure,
    Completed,
    GateTrue,
    GateFalse,
    VerdictAccepted,
    VerdictChangesRequested,
    /// #8640: leaves a land refused `land_requires_review` (#2688) or a verified session whose head the daemon routed to review.
    ReviewRequired,
}

impl TopologyNode {
    /// The node's typed step; `None` is a legacy session node.
    ///
    /// # Errors
    ///
    /// Returns the strict decode error (unknown kind or field).
    pub fn step(&self) -> Result<Option<TopologyStep>, String> {
        self.params
            .get(TOPOLOGY_STEP_PARAM)
            .map(|value| {
                serde_json::from_value(value.clone())
                    .map_err(|error| format!("node {}: invalid step: {error}", self.id))
            })
            .transpose()
    }

    /// Routing conditions of this node's incoming edges, keyed by source.
    ///
    /// # Errors
    ///
    /// Returns the strict decode error.
    pub fn incoming_when(&self) -> Result<std::collections::BTreeMap<String, EdgeWhen>, String> {
        self.params.get(TOPOLOGY_WHEN_PARAM).map_or_else(
            || Ok(std::collections::BTreeMap::new()),
            |value| {
                serde_json::from_value(value.clone())
                    .map_err(|error| format!("node {}: invalid when: {error}", self.id))
            },
        )
    }

    /// #8879: `params.build_free`; absent is `false`.
    ///
    /// # Errors
    ///
    /// Returns an error for a non-boolean value.
    pub fn build_free(&self) -> Result<bool, String> {
        self.params
            .get(TOPOLOGY_BUILD_FREE_PARAM)
            .map_or(Ok(false), |value| {
                value
                    .as_bool()
                    .ok_or_else(|| format!("node {}: build_free must be true or false", self.id))
            })
    }
}

impl TopologyDefinition {
    /// #8879: no session node of this topology can take a build-heavy slot.
    #[must_use]
    pub fn is_build_free(&self) -> bool {
        self.nodes.iter().all(|node| {
            !matches!(node.step(), Ok(None | Some(TopologyStep::Session { .. })))
                || node.build_free() == Ok(true)
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod topology_step_tests {
    use super::*;

    #[allow(clippy::needless_pass_by_value)]
    fn node(params: serde_json::Value) -> TopologyNode {
        serde_json::from_value(serde_json::json!({
            "id": "n", "kind": "Task", "label": "n", "params": params
        }))
        .unwrap()
    }

    #[test]
    fn legacy_node_has_no_step_and_success_edges() {
        let legacy: TopologyEdge =
            serde_json::from_value(serde_json::json!({"from": "a", "to": "b"})).unwrap();
        assert!(!legacy.loop_edge);
        assert_eq!(node(serde_json::json!({})).step(), Ok(None));
        assert!(
            node(serde_json::json!({}))
                .incoming_when()
                .unwrap()
                .is_empty()
        );
        assert_eq!(EdgeWhen::default(), EdgeWhen::Success);
    }

    #[test]
    fn steps_decode_strictly() {
        let command = node(serde_json::json!({"step": {"kind": "command",
            "op": {"name": "cargo_test_focused", "crate": "rsid", "filter": "t2_", "lib_only": true}}}));
        let Some(TopologyStep::Command { op }) = command.step().unwrap() else {
            panic!("command step");
        };
        assert_eq!(op.name(), "cargo_test_focused");
        assert_eq!(op.validate(), Ok(()));
        for bad in [
            serde_json::json!({"kind": "command", "op": {"name": "cargo_check_crate", "crate": "rsid", "argv": ["sh"]}}),
            serde_json::json!({"kind": "command", "op": {"name": "cargo_check_crate", "crate": "rsid"}, "effect_class": "check"}),
            serde_json::json!({"kind": "command", "op": {"name": "shell", "crate": "rsid"}}),
            serde_json::json!({"kind": "review", "of": "node:a"}),
            serde_json::json!({"kind": "session", "env": {"X": "1"}}),
        ] {
            assert!(
                node(serde_json::json!({"step": bad.clone()}))
                    .step()
                    .is_err(),
                "{bad}"
            );
        }
        let bad_filter = CatalogOp::CargoTestFocused {
            krate: "rsid".into(),
            filter: Some("a b".into()),
            lib_only: false,
        };
        assert!(bad_filter.validate().is_err());
        let when = node(serde_json::json!({"when": {"g": "gate_false"}}));
        assert_eq!(when.incoming_when().unwrap()["g"], EdgeWhen::GateFalse);
    }

    /// #2249: stored definitions keep their canonical text. A session step
    /// that does not ask for verification serializes exactly as before the
    /// field existed, and one that does round-trips it.
    #[test]
    fn require_verified_is_omitted_when_false_and_round_trips_when_true() {
        let plain: TopologyStep = serde_json::from_value(serde_json::json!({
            "kind": "session", "expects_commit": true, "pass_content": false
        }))
        .unwrap();
        assert_eq!(
            serde_json::to_value(&plain).unwrap(),
            serde_json::json!({"kind": "session", "expects_commit": true, "pass_content": false})
        );
        let bare: TopologyStep =
            serde_json::from_value(serde_json::json!({"kind": "session"})).unwrap();
        assert!(matches!(
            bare,
            TopologyStep::Session {
                expects_commit: false,
                pass_content: false,
                require_verified: false,
                structured_handoff: false
            }
        ));

        let verified_json = serde_json::json!({
            "kind": "session", "expects_commit": true, "pass_content": false,
            "require_verified": true
        });
        let verified: TopologyStep = serde_json::from_value(verified_json.clone()).unwrap();
        assert!(matches!(
            verified,
            TopologyStep::Session {
                require_verified: true,
                ..
            }
        ));
        assert_eq!(serde_json::to_value(&verified).unwrap(), verified_json);
        // The strict decode still refuses unknown fields beside it.
        assert!(
            serde_json::from_value::<TopologyStep>(
                serde_json::json!({"kind": "session", "require_verified": true, "env": {}})
            )
            .is_err()
        );
    }

    /// #2759: `structured_handoff` is omitted when false (canonical text and
    /// digests of stored definitions are unchanged) and round-trips when true.
    #[test]
    fn structured_handoff_is_omitted_when_false_and_round_trips_when_true() {
        let plain: TopologyStep =
            serde_json::from_value(serde_json::json!({"kind": "session", "expects_commit": true}))
                .unwrap();
        assert_eq!(
            serde_json::to_value(&plain).unwrap(),
            serde_json::json!({"kind": "session", "expects_commit": true, "pass_content": false})
        );
        let json = serde_json::json!({
            "kind": "session", "expects_commit": true, "pass_content": false,
            "structured_handoff": true
        });
        let structured: TopologyStep = serde_json::from_value(json.clone()).unwrap();
        assert!(matches!(
            structured,
            TopologyStep::Session {
                structured_handoff: true,
                ..
            }
        ));
        assert_eq!(serde_json::to_value(&structured).unwrap(), json);
    }

    #[test]
    fn gate_condition_is_bounded_and_names_its_nodes() {
        let condition: GateCondition = serde_json::from_value(serde_json::json!({
            "op": "or", "args": [
                {"op": "ge", "path": "nodes.check.exit_code", "value": 1},
                {"op": "not", "arg": {"op": "exists", "path": "nodes.a.handoff.doc_path"}}
            ]
        }))
        .unwrap();
        let nodes = condition.validate().unwrap();
        assert_eq!(nodes.into_iter().collect::<Vec<_>>(), ["a", "check"]);
        let unbounded: GateCondition =
            serde_json::from_value(serde_json::json!({"op": "and", "args": []})).unwrap();
        assert!(unbounded.validate().is_err());
        assert!(gate_path_node("result.exit_code").is_err());
        assert!(
            serde_json::from_value::<GateCondition>(
                serde_json::json!({"op": "regex", "path": "nodes.a.b"})
            )
            .is_err()
        );
    }
}

/// Failure-handling policy for a topology node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailurePolicy {
    Halt,
    Retry,
    Skip,
}

/// Topology-level loop-termination predicate. Tagged-enum encoding produces
/// JSON like `{"type": "max_iterations", "value": 32}` for graph-overlay
/// editing convenience.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum UntilCondition {
    /// Lead session emitted `/halt` directive.
    LeadHalt,
    /// Reached the specified iteration count.
    MaxIterations(u32),
    /// Future: arbitrary predicate string (parser TBD in scheduler phase).
    Predicate(String),
}

/// Severity level for executable workflow validation diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum WorkflowValidationSeverity {
    Error,
    Warning,
}

impl WorkflowValidationSeverity {
    pub fn is_blocking(self) -> bool {
        matches!(self, Self::Error)
    }
}

/// Stable subject pointer for a workflow validation diagnostic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowValidationSubject {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edge_index: Option<usize>,
}

impl WorkflowValidationSubject {
    pub fn new(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            node_id: None,
            edge_index: None,
        }
    }

    pub fn with_node_id(mut self, node_id: impl Into<String>) -> Self {
        self.node_id = Some(node_id.into());
        self
    }

    pub fn with_edge_index(mut self, edge_index: usize) -> Self {
        self.edge_index = Some(edge_index);
        self
    }
}

/// Structured validation diagnostic shared across TUI preflight and daemon enforcement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowValidationDiagnostic {
    pub code: String,
    pub severity: WorkflowValidationSeverity,
    pub subject: WorkflowValidationSubject,
    pub message: String,
}

impl WorkflowValidationDiagnostic {
    pub fn is_blocking(&self) -> bool {
        self.severity.is_blocking()
    }
}

/// Validation report for executable workflow checks.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowValidationReport {
    pub executable: bool,
    #[serde(default)]
    pub diagnostics: Vec<WorkflowValidationDiagnostic>,
}

impl Default for WorkflowValidationReport {
    fn default() -> Self {
        Self {
            executable: true,
            diagnostics: Vec::new(),
        }
    }
}

impl WorkflowValidationReport {
    pub fn push(&mut self, diagnostic: WorkflowValidationDiagnostic) {
        if diagnostic.is_blocking() {
            self.executable = false;
        }
        self.diagnostics.push(diagnostic);
    }

    pub fn has_errors(&self) -> bool {
        self.diagnostics
            .iter()
            .any(WorkflowValidationDiagnostic::is_blocking)
    }

    pub fn error_count(&self) -> usize {
        self.diagnostics
            .iter()
            .filter(|diag| diag.is_blocking())
            .count()
    }

    pub fn warning_count(&self) -> usize {
        self.diagnostics
            .iter()
            .filter(|diag| matches!(diag.severity, WorkflowValidationSeverity::Warning))
            .count()
    }
}

/// Lifecycle status for a workflow execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum WorkflowExecutionStatus {
    Accepted,
    Running,
    Succeeded,
    Failed,
    Interrupted,
    /// Durable topology execution stopped on preserved work; resumable only
    /// through `ResolveTopologyAttempt` (#634, plan §3.4).
    Blocked,
}

/// Per-node execution state emitted during workflow execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum WorkflowNodeExecutionState {
    Running,
    Succeeded,
    Failed,
    /// Durable topology node on an untaken path (#635, plan §3).
    Skipped,
}

/// Typed graph execution update pushed from the daemon to the TUI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphExecutionUpdate {
    pub execution_id: Uuid,
    pub workflow_id: Uuid,
    #[serde(default)]
    pub node_id: Option<String>,
    pub sequence: u64,
    pub status: WorkflowExecutionStatus,
    #[serde(default)]
    pub node_state: Option<WorkflowNodeExecutionState>,
    #[serde(default)]
    pub finished: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub output_preview: Option<String>,
    pub updated_at: DateTime<Utc>,
}

/// Durable execution snapshot used for reconnect and reconciliation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowExecutionSnapshot {
    pub execution_id: Uuid,
    pub workflow_id: Uuid,
    pub workflow_name: String,
    pub status: WorkflowExecutionStatus,
    pub accepted_at: DateTime<Utc>,
    #[serde(default)]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub finished_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub input: Option<serde_json::Value>,
    #[serde(default)]
    pub output: Option<serde_json::Value>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub last_sequence: u64,
    #[serde(default)]
    pub updates: Vec<GraphExecutionUpdate>,
    /// Durable execution CAS version (`ResolveTopologyAttempt.expected_row_version`).
    /// `None` for in-memory dry-run executions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_version: Option<i64>,
    /// The attempt holding a `blocked` execution, when blocked on preserved work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_attempt_id: Option<Uuid>,
    /// Typed blocked reason (for example `preserved_work`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    /// #1641 S3a: a node that needs the on-call manager and has none live.
    /// Present only while the wait lasts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<TopologyOnCallWait>,
    /// #1641 S6a: node ids with an attempt reserved, launching, running or
    /// waiting (sorted). Empty once the execution is final.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub current_nodes: Vec<String>,
    /// #1641 S6a: the on-call manager seat the execution names and whether it
    /// can answer now. Absent once the execution is final.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_call: Option<TopologyOnCallView>,
    /// #1641 S6a: questions nodes put to the on-call manager, oldest first,
    /// at most [`MAX_SNAPSHOT_RULINGS`] (the newest). Digests only, never the
    /// answer text.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rulings: Vec<TopologyRulingView>,
    /// #1753: each node's latest attempt as the daemon recorded it (nodes that
    /// never launched are absent), sorted by node id. The run view reads
    /// attempt and round from here instead of inferring them from `updates`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub node_attempts: Vec<TopologyNodeAttemptView>,
}

/// A node's latest attempt in a durable run (#1753).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopologyNodeAttemptView {
    pub node_id: String,
    /// Loop iteration of the attempt (0 for the first pass).
    pub iteration: u32,
    /// Attempt number within the iteration (1 for the first launch).
    pub attempt_no: u32,
}

/// Rulings a snapshot lists (the newest are kept).
pub const MAX_SNAPSHOT_RULINGS: usize = 32;

/// The on-call seat of a run, as the run view shows it (#1641 S6a).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopologyOnCallView {
    /// The seat the execution names, or the covering portfolio seat that
    /// stands in for a project manager that is not live.
    pub seat: TopologyOnCallSeat,
    /// The live seat's session; `None` while nobody can answer.
    #[serde(default)]
    pub session_id: Option<Uuid>,
    pub live: bool,
}

/// One question a node put to the on-call manager (#1641 S6a).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopologyRulingView {
    pub node_id: String,
    pub decision_key: String,
    pub question: String,
    /// The ledger status: `pending`, `answered`, `withdrawn`, ...
    pub status: String,
    /// The kind of actor that ruled (`manager`, `operator`, ...).
    #[serde(default)]
    pub answered_by: Option<String>,
    /// `sha256:<hex>` of the answer text; the text itself is never listed.
    #[serde(default)]
    pub answer_digest: Option<String>,
}

/// The on-call manager seat an execution names (#1641 S3a). A seat
/// reference, never a session id: seats rotate.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TopologyOnCallSeat {
    /// The project's manager, else the nearest live covering portfolio seat.
    #[default]
    ProjectManager,
    /// This portfolio node's current seat, nothing else.
    Portfolio { node_id: Uuid },
}

/// Why a node that needs the on-call manager is waiting (#1641 S3a).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopologyOnCallWait {
    pub node_id: String,
    /// `no_project`, `no_live_project_manager` or `portfolio_seat_not_live`.
    pub reason: String,
    /// The seat the execution names.
    pub on_call: TopologyOnCallSeat,
    pub since: DateTime<Utc>,
}

/// Result of looking up a workflow execution snapshot after retention is applied.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[non_exhaustive]
pub enum WorkflowExecutionLookup {
    Found {
        execution: WorkflowExecutionSnapshot,
    },
    Expired {
        execution_id: Uuid,
        expired_at: DateTime<Utc>,
    },
    NotFound {
        execution_id: Uuid,
    },
}

/// Per-turn telemetry data for analytics.
/// Captures token usage, timing, and tool invocations for each model turn.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnMetric {
    pub id: i64,
    pub session_id: Uuid,
    pub turn_number: i32,
    pub input_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
    pub stop_reason: Option<String>,
    pub tools_used: Option<Vec<String>>,
    pub tool_count: u32,
    pub created_at: DateTime<Utc>,
    /// Model that produced this turn (for per-turn attribution after model switching).
    #[serde(default)]
    pub model: Option<String>,
    // === Richer usage capture (V99, P1-C) ===
    //
    // Per-turn attribution of the same signals the session-level columns carry.
    // These are `NOT NULL DEFAULT 0` counters rather than `Option`: a turn row
    // is only ever written from a usage payload we just parsed, so "absent"
    // means the provider reported no such tokens, which is genuinely zero.
    /// Extended-thinking tokens billed as output for this turn.
    #[serde(default)]
    pub thinking_tokens: u64,
    /// Prompt-cache tokens written at the 1-hour TTL for this turn.
    #[serde(default)]
    pub cache_creation_1h_tokens: u64,
    /// Prompt-cache tokens written at the 5-minute TTL for this turn.
    #[serde(default)]
    pub cache_creation_5m_tokens: u64,
    /// Service tier that served this turn, when the provider reported one.
    #[serde(default)]
    pub service_tier: Option<String>,
}

/// Model segment within a session — tracks which model produced which events.
/// Segments are defined by sequence ranges: [from_sequence, to_sequence].
/// An active segment has to_sequence = None.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelSegment {
    pub id: i64,
    pub session_id: Uuid,
    pub model_id: String,
    pub from_sequence: i32,
    pub to_sequence: Option<i32>,
    pub created_at: DateTime<Utc>,
}

/// Lifetime usage aggregate for the Settings -> Stats category (T8).
///
/// Read-only cross-session rollup computed on page-open by `GetUsageStats`
/// (`store/usage.rs::usage_stats`); no schema change, no daemon writes.
/// Every field is `#[serde(default)]` so a version-skewed daemon/TUI pair
/// (older daemon response missing a field a newer TUI expects) still
/// deserializes safely.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageStats {
    #[serde(default)]
    pub lifetime_chats: u64,
    #[serde(default)]
    pub total_cost_usd: f64,
    #[serde(default)]
    pub total_input_tokens: u64,
    #[serde(default)]
    pub total_output_tokens: u64,
    #[serde(default)]
    pub total_cache_creation_tokens: u64,
    #[serde(default)]
    pub total_cache_read_tokens: u64,
    /// Accumulated "work time", NEVER "compute time" (TD1 N-3 carry-forward —
    /// includes idle-but-Running app-server wait time).
    #[serde(default)]
    pub total_work_time_ms: u64,
    #[serde(default)]
    pub unpriced_invocations: u64,
    #[serde(default)]
    pub per_model: Vec<ModelUsage>,
    #[serde(default)]
    pub timeline: Vec<UsageBucket>,
}

/// Per-model slice of `UsageStats.per_model` (GROUP BY `sessions.model`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelUsage {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub chats: u64,
    #[serde(default)]
    pub cost_usd: f64,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_creation_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub work_time_ms: u64,
    #[serde(default)]
    pub unpriced_invocations: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unpriced_reason: Option<String>,
}

/// Per-day slice of `UsageStats.timeline` (GROUP BY `date(sessions.created_at)`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageBucket {
    /// `YYYY-MM-DD`, derived from `sessions.created_at` (RFC3339).
    #[serde(default)]
    pub day: String,
    #[serde(default)]
    pub cost_usd: f64,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_creation_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
}

/// A completed ESP Square game record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EspGame {
    pub id: Uuid,
    pub played_at: DateTime<Utc>,
    pub score: u8,
    pub rounds_played: u8,
    pub total_rounds: u8,
    pub p_value: f64,
    /// JSON array of per-round details: [{"pick": N, "target": N, "hit": bool}, ...]
    pub round_details: String,
}

/// Kind of session summary (short = rolling every 20 msgs, long = rolling every 60 msgs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum SummaryKind {
    Short,
    Long,
}

/// A rolling session summary generated by the daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: i64,
    pub session_id: Uuid,
    pub kind: SummaryKind,
    /// The summary text content.
    pub content: String,
    /// The event sequence number this summary covers through (inclusive).
    /// Used to determine which events are "new" since the last summary.
    pub covers_through_sequence: i32,
    /// Approximate token count of the summary content.
    pub token_count: u32,
    pub created_at: DateTime<Utc>,
}

/// Tier level of an extracted observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ObservationLevel {
    /// Facts directly stated in conversation text.
    Explicit,
    /// Logical necessities derived from explicit facts (Dreamer).
    Deductive,
    /// Patterns across multiple observations (Dreamer).
    Inductive,
    /// Conflicting statements detected across observations (Dreamer).
    Contradiction,
}

/// Confidence level for inductive observations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ObservationConfidence {
    Low,
    Medium,
    High,
}

/// An atomic factual observation extracted from session conversation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Observation {
    pub id: Uuid,
    pub session_id: Uuid,
    pub project_id: Option<Uuid>,
    pub level: ObservationLevel,
    pub content: String,
    /// Parent observation IDs this was derived from (deductive/inductive only).
    #[serde(default)]
    pub source_ids: Vec<Uuid>,
    /// Confidence level for inductive observations.
    #[serde(default)]
    pub confidence: Option<ObservationConfidence>,
    /// Number of times this fact has been independently derived.
    #[serde(default)]
    pub times_derived: u32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Search result for observation queries.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObservationSearchResult {
    pub observation: Observation,
    pub score: f64,
}

/// Wake mode for scheduled jobs: spawn fresh, resume the origin session, or
/// fire when a WATCHED session reaches a notify-worthy state (A8).
///
/// `OnTerminal` carries the watched-subject session id; the wake target
/// (whom to resume) stays in `ScheduledJob.wake_session_id`, bound
/// server-side to the arming caller — never agent-supplied.
///
/// `AgentFresh` is durable daemon-attributed authority provenance. Its
/// `wake_session_id` remains a required origin link for inherited state, never
/// proof of authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum WakeMode {
    #[default]
    Fresh,
    #[serde(rename = "agent_fresh")]
    AgentFresh,
    Resume,
    #[serde(rename = "on_terminal")]
    OnTerminal(Uuid),
}

/// Recurrence interval for scheduled jobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value")]
#[non_exhaustive]
pub enum Recurrence {
    Once,
    EverySeconds(u64),
    EveryMinutes(u64),
    EveryHours(u64),
    EveryDays(u64),
    EveryWeeks(u64),
    EveryMonths(u32),
    EveryYears(u32),
}

/// Schedule specification: when to first fire and how often to recur.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleSpec {
    pub recurrence: Recurrence,
    /// The anchor time — first intended fire time. Unspecified H:M:S default to 00:00:00.
    pub anchor: DateTime<Utc>,
}

/// A user-configured scheduled job that fires session launches.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduledJob {
    pub id: Uuid,
    pub name: String,
    /// The prompt/query to launch as a session when the job fires.
    pub message: String,
    pub schedule: ScheduleSpec,
    pub last_fired_at: Option<DateTime<Utc>>,
    pub next_fire_at: DateTime<Utc>,
    pub enabled: bool,
    /// Optional working directory for launched sessions.
    pub working_dir: Option<PathBuf>,
    /// Optional provider override for launched sessions.
    pub provider: Option<SessionProvider>,
    /// Optional model override for launched sessions.
    pub model: Option<String>,
    /// Optional project to associate launched sessions with.
    pub project_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Wake behavior: `Fresh` (default) spawns a new session; `AgentFresh`
    /// is a daemon-attributed fresh successor; `Resume` re-invokes the origin.
    #[serde(default)]
    pub wake_mode: WakeMode,
    /// For `Resume` jobs, the RSI session UUID to re-invoke. Agent-scheduled
    /// `AgentFresh` jobs retain their server-bound origin here so the scheduler
    /// can inherit narrow origin state before launching; generic Fresh jobs use
    /// `None` and retain the default behavior. This field is an origin link,
    /// not the privilege discriminator.
    #[serde(default)]
    pub wake_session_id: Option<Uuid>,
}

/// A persisted compiled prompt record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompiledPrompt {
    pub id: Uuid,
    /// The session this prompt was compiled for (None for Blank/TaskRabbit).
    pub session_id: Option<Uuid>,
    pub original_input: String,
    pub compiled_output: String,
    /// "complete", "incomplete:<criterion>", or "error:<kind>:<message>".
    pub contract_status: String,
    pub layer_semantic: bool,
    pub layer_syntactic: bool,
    pub layer_deictic: bool,
    pub layer_discourse: bool,
    pub layer_pragmatic: bool,
    pub accepted: bool,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Sha256Digest(String);

#[must_use]
pub fn domain_separated_sha256(domain: &str, bytes: &[u8]) -> String {
    let mut digest = Sha256::new();
    digest.update(domain.as_bytes());
    digest.update([0]);
    digest.update(bytes);
    format!("sha256:{}", hex::encode(digest.finalize()))
}

impl Sha256Digest {
    pub fn parse(value: impl Into<String>) -> Result<Self, String> {
        let value = value.into();
        let hex = value
            .strip_prefix("sha256:")
            .ok_or_else(|| "SHA-256 digest must start with sha256:".to_string())?;
        if hex.len() != 64
            || !hex
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err("SHA-256 digest must contain 64 lowercase hex characters".to_string());
        }
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn hex(&self) -> &str {
        &self.0["sha256:".len()..]
    }
}

impl std::fmt::Display for Sha256Digest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl Serialize for Sha256Digest {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Sha256Digest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::parse(value).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ControllerConfirmationKindV1 {
    InstalledProvider,
    CodexAppServerInitialized,
}

#[must_use]
pub fn idea_controller_reservation_id(idea_id: Uuid, transfer_intent_key: &str) -> Uuid {
    Uuid::new_v5(
        &idea_id,
        format!("rsi.idea.controller-reservation/v1/{transfer_intent_key}").as_bytes(),
    )
}

#[must_use]
pub fn idea_controller_candidate_session_id(reservation_id: Uuid) -> Uuid {
    Uuid::new_v5(&reservation_id, b"rsi.session.controller-candidate/v1")
}

fn canonical_json_value(value: &impl Serialize) -> Result<String, String> {
    let value = serde_json::to_value(value).map_err(|error| error.to_string())?;
    let mut output = String::new();
    write_canonical_json(&value, &mut output)?;
    Ok(output)
}

/// # Errors
/// Returns an error on serialization failure or when the canonical JSON exceeds 1 MiB.
pub fn canonical_json_bounded(value: &impl Serialize) -> Result<String, String> {
    let output = canonical_json_value(value)?;
    if output.len() > 1_048_576 {
        return Err("canonical JSON exceeds 1 MiB".to_string());
    }
    Ok(output)
}

fn write_canonical_json(value: &serde_json::Value, output: &mut String) -> Result<(), String> {
    match value {
        serde_json::Value::Null => output.push_str("null"),
        serde_json::Value::Bool(value) => output.push_str(if *value { "true" } else { "false" }),
        serde_json::Value::Number(value) => output.push_str(&value.to_string()),
        serde_json::Value::String(value) => {
            output.push_str(&serde_json::to_string(value).map_err(|error| error.to_string())?);
        }
        serde_json::Value::Array(values) => {
            output.push('[');
            for (index, value) in values.iter().enumerate() {
                if index > 0 {
                    output.push(',');
                }
                write_canonical_json(value, output)?;
            }
            output.push(']');
        }
        serde_json::Value::Object(values) => {
            output.push('{');
            let mut keys = values.keys().collect::<Vec<_>>();
            keys.sort_unstable();
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    output.push(',');
                }
                output.push_str(&serde_json::to_string(key).map_err(|error| error.to_string())?);
                output.push(':');
                write_canonical_json(&values[key], output)?;
            }
            output.push('}');
        }
    }
    Ok(())
}

// ─── Local issue tracker types (C1 / V72) ───────────────────────────────────

/// Status of a locally tracked issue.
///
/// DB strings are exactly the serde variant names
/// (`'Open' | 'InProgress' | 'Closed' | 'Cancelled'`). There is no `Blocked`
/// variant: blocked is DERIVED from `issue_deps` edges (a beads-style
/// computed property), never stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IssueStatus {
    Open,
    InProgress,
    Closed,
    Cancelled,
}

impl IssueStatus {
    /// Exact DB / serde string for this status.
    pub fn as_str(self) -> &'static str {
        match self {
            IssueStatus::Open => "Open",
            IssueStatus::InProgress => "InProgress",
            IssueStatus::Closed => "Closed",
            IssueStatus::Cancelled => "Cancelled",
        }
    }

    /// Parse the exact DB / serde string; unknown strings are an error
    /// (validation lives in Rust — the `issues` table carries no CHECK).
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "Open" => Ok(IssueStatus::Open),
            "InProgress" => Ok(IssueStatus::InProgress),
            "Closed" => Ok(IssueStatus::Closed),
            "Cancelled" => Ok(IssueStatus::Cancelled),
            other => Err(format!("Invalid issue status: {other}")),
        }
    }

    /// Terminal statuses (`Closed`/`Cancelled`) do not block dependents in
    /// the ready-work query and carry a `closed_at` timestamp.
    pub fn is_terminal(self) -> bool {
        matches!(self, IssueStatus::Closed | IssueStatus::Cancelled)
    }
}

/// A stable finding identity coupled to its artifact's SHA-256 digest.
///
/// This deliberately remains a string newtype: D04 introduces neither a
/// durable Finding table nor a new authority surface.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct IssueSourceFindingRef(String);

impl IssueSourceFindingRef {
    const PREFIX: &'static str = "finding:v1:sha256:";

    /// Parse the canonical D04 finding provenance grammar without trimming or
    /// case normalization.
    ///
    /// # Errors
    ///
    /// Returns an error when the input is not the exact canonical grammar.
    pub fn parse(value: impl Into<String>) -> Result<Self, String> {
        let value = value.into();
        let bytes = value.as_bytes();
        if !(84..=211).contains(&bytes.len()) || !bytes.is_ascii() {
            return Err("finding reference must contain 84..=211 ASCII bytes".to_string());
        }
        let Some(rest) = value.strip_prefix(Self::PREFIX) else {
            return Err("finding reference must start with finding:v1:sha256:".to_string());
        };
        let Some((hex, stable_id)) = rest.split_once(':') else {
            return Err("finding reference must contain a digest and stable id".to_string());
        };
        if hex.len() != 64
            || !hex
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err("finding reference digest must contain 64 lowercase hex characters".into());
        }
        if stable_id.is_empty()
            || stable_id.len() > 128
            || !stable_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            return Err(
                "finding reference stable id must contain 1..=128 [A-Za-z0-9._-] bytes".into(),
            );
        }
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[must_use]
    ///
    /// # Panics
    ///
    /// Panics only if a value bypasses `parse`, which the private
    /// representation prevents.
    pub fn artifact_digest(&self) -> Sha256Digest {
        Sha256Digest::parse(format!(
            "sha256:{}",
            &self.0[Self::PREFIX.len()..Self::PREFIX.len() + 64]
        ))
        .unwrap_or_else(|_| {
            unreachable!("IssueSourceFindingRef parser guarantees canonical digest")
        })
    }

    #[must_use]
    pub fn stable_id(&self) -> &str {
        &self.0[Self::PREFIX.len() + 65..]
    }
}

impl std::fmt::Display for IssueSourceFindingRef {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl std::str::FromStr for IssueSourceFindingRef {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl Serialize for IssueSourceFindingRef {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for IssueSourceFindingRef {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Self::parse(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

/// A locally tracked issue (V77 `issues` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    /// Lowercase canonical UUID, generated store-side.
    pub id: Uuid,
    /// Immutable owning project. All automation derives scope from this value.
    pub project_id: Uuid,
    /// Monotonic human-facing number, allocated inside the create transaction.
    pub display_number: i64,
    pub title: String,
    /// Description body; empty string when unset, never null.
    pub body: String,
    pub status: IssueStatus,
    /// 1=urgent .. 4=low; None=unset.
    #[serde(default)]
    pub priority: Option<u8>,
    /// Plain text tags; persisted as a JSON string array column.
    #[serde(default)]
    pub labels: Vec<String>,
    /// Session that created the issue; None = operator-created.
    #[serde(default)]
    pub created_by_session_id: Option<Uuid>,
    /// Free-form assignee string; claim/dispatch semantics live elsewhere.
    #[serde(default)]
    pub assignee: Option<String>,
    /// The optional Idea this obligation was linked to exactly once.
    #[serde(default)]
    pub idea_id: Option<Uuid>,
    /// Optional antecedent event within the linked Idea.
    #[serde(default)]
    pub source_event_id: Option<Uuid>,
    /// Optional digest-bound finding provenance.
    #[serde(default)]
    pub source_finding_ref: Option<IssueSourceFindingRef>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Set when status transitions into `Closed`/`Cancelled`; cleared on reopen.
    #[serde(default)]
    pub closed_at: Option<DateTime<Utc>>,
    /// Optimistic concurrency version. V97 starts every imported row at one.
    #[serde(default = "default_issue_row_version")]
    pub row_version: i64,
    /// Logical archive marker. Archived rows remain readable for audit/restore
    /// but are excluded from readiness and local dispatch selection.
    #[serde(default)]
    pub archived_at: Option<DateTime<Utc>>,
}

const fn default_issue_row_version() -> i64 {
    1
}

/// Fields supplied when creating a new issue. Everything else
/// (id, display_number, status=Open, timestamps) is allocated store-side.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewIssue {
    pub project_id: Uuid,
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub priority: Option<u8>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub created_by_session_id: Option<Uuid>,
    #[serde(default)]
    pub assignee: Option<String>,
    #[serde(default)]
    pub idea_id: Option<Uuid>,
    #[serde(default)]
    pub source_event_id: Option<Uuid>,
    #[serde(default)]
    pub source_finding_ref: Option<IssueSourceFindingRef>,
}

/// All-Option patch for `update_issue`; bumps `updated_at` on apply.
///
/// Clear-vs-skip encoding (C1 micro-decision): nullable columns (`priority`,
/// `assignee`) use a double `Option` — `None` = leave unchanged,
/// `Some(None)` = clear to NULL, `Some(Some(v))` = set. Non-nullable fields
/// (`title`, `body`, `labels`) use a single `Option` where `None` = leave
/// unchanged. Caveat for the C3 RPC surface: plain serde cannot express
/// `Some(None)` from JSON (`null` deserializes to outer `None`); C3 should
/// add a `double_option`-style adapter if wire-level clearing is needed.
///
/// Status changes go through `update_issue_status` (which owns the
/// `closed_at` bookkeeping), not this patch.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IssueUpdate {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub priority: Option<Option<u8>>,
    #[serde(default)]
    pub labels: Option<Vec<String>>,
    #[serde(default)]
    pub assignee: Option<Option<String>>,
}

/// A dependency edge (V72 `issue_deps` table).
///
/// Read as "`issue_id` depends on `depends_on_id`" /
/// "`depends_on_id` blocks `issue_id`".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueDep {
    pub project_id: Uuid,
    pub issue_id: Uuid,
    pub depends_on_id: Uuid,
    pub created_at: DateTime<Utc>,
}

/// Archive visibility for bounded V97 Issue pages.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum IssueArchiveFilterV1 {
    /// The default agent view: only active, unarchived Issues.
    #[default]
    Active,
    /// Only logically archived Issues.
    Archived,
    /// Both active and archived Issues.
    All,
}

/// Immutable Issue-event operation kinds stored in V97.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueEventOperationV1 {
    BaselineImported,
    Created,
    ContentUpdated,
    StatusUpdated,
    Archived,
    Restored,
    IdeaLinked,
    LegacyCreateAdopted,
}

/// Largest status-change note (#2329).
pub const ISSUE_STATUS_NOTE_MAX_BYTES_V1: usize = 2_048;

pub const ISSUE_HOLD_LABEL_PREFIX: &str = "hold:";

pub const ISSUE_DISPATCH_AUTO_LABEL: &str = "dispatch:auto";

pub const ISSUE_HOLD_LABELS: [&str; 9] = [
    "dispatch:manual",
    "manager-owned",
    "andon",
    "blocked",
    "needs-triage",
    "wontfix",
    "duplicate",
    "question",
    "discussion",
];

#[must_use]
pub fn is_issue_hold_label(label: &str) -> bool {
    let label = label.trim().to_ascii_lowercase();
    label.starts_with(ISSUE_HOLD_LABEL_PREFIX) || ISSUE_HOLD_LABELS.contains(&label.as_str())
}

/// A status-change note is nonblank, NUL-free and at most
/// [`ISSUE_STATUS_NOTE_MAX_BYTES_V1`] bytes.
pub fn validate_issue_status_note(note: &str) -> Result<(), String> {
    if note.trim().is_empty()
        || note.len() > ISSUE_STATUS_NOTE_MAX_BYTES_V1
        || note.as_bytes().contains(&0)
    {
        return Err(format!(
            "Issue status note must be nonblank, NUL-free, and at most {ISSUE_STATUS_NOTE_MAX_BYTES_V1} bytes"
        ));
    }
    Ok(())
}

/// Canonical audit-domain marker for every V97 Issue semantic request.
pub const ISSUE_SEMANTIC_REQUEST_DOMAIN_V1: &str = "rsi.issue.request/v1";

/// Explicit content patch recorded in Issue audit events. Nullable values use
/// separate clear flags so omission, set, and clear remain distinct in JSON.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueContentPatchV1 {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<u8>,
    #[serde(default)]
    pub clear_priority: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignee: Option<String>,
    #[serde(default)]
    pub clear_assignee: bool,
}

impl IssueContentPatchV1 {
    pub fn validate(&self) -> Result<(), String> {
        if self.priority.is_some() && self.clear_priority {
            return Err("priority cannot be set and cleared together".to_string());
        }
        if self.assignee.is_some() && self.clear_assignee {
            return Err("assignee cannot be set and cleared together".to_string());
        }
        if self == &Self::default() {
            return Err("Issue content update must change at least one field".to_string());
        }
        if let Some(title) = &self.title {
            if title.trim().is_empty() || title.len() > 512 || title.as_bytes().contains(&0) {
                return Err("Issue title must be nonblank, NUL-free, and at most 512 bytes".into());
            }
        }
        if let Some(body) = &self.body
            && (body.len() > 65_536 || body.as_bytes().contains(&0))
        {
            return Err("Issue body must be NUL-free and at most 65536 bytes; a bound worker whose body is full publishes its handoff with AgentUpdateIssue {handoff} alone (its own append-only record, no body copy)".into());
        }
        if let Some(labels) = &self.labels {
            if labels.len() > 64 {
                return Err("Issue labels must contain at most 64 entries".into());
            }
            if labels.iter().any(|label| {
                label.trim().is_empty() || label.len() > 128 || label.as_bytes().contains(&0)
            }) {
                return Err(
                    "Issue labels must be nonblank, NUL-free, and at most 128 bytes".into(),
                );
            }
        }
        if let Some(priority) = self.priority
            && !(1..=4).contains(&priority)
        {
            return Err("Issue priority must be 1..=4".into());
        }
        if let Some(assignee) = &self.assignee
            && (assignee.trim().is_empty()
                || assignee.len() > 256
                || assignee.as_bytes().contains(&0))
        {
            return Err("Issue assignee must be nonblank, NUL-free, and at most 256 bytes".into());
        }
        Ok(())
    }
}

/// Complete create semantics shared by ordinary, operator, and system Issue
/// writers. Actor identity remains event metadata; creator attribution is part
/// of the projection semantics and therefore belongs in the fingerprint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueCreateSemanticV1 {
    pub project_id: Uuid,
    pub issue_id: Uuid,
    pub title: String,
    pub body: String,
    pub priority: Option<u8>,
    pub labels: Vec<String>,
    pub created_by_session_id: Option<Uuid>,
    pub assignee: Option<String>,
}

/// Closed operation payload for a canonical V97 Issue semantic request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum IssueSemanticOperationV1 {
    BaselineImported {
        issue_id: Uuid,
        project_id: Uuid,
    },
    Created {
        create: IssueCreateSemanticV1,
    },
    ContentUpdated {
        issue_id: Uuid,
        expected_row_version: i64,
        patch: IssueContentPatchV1,
    },
    StatusUpdated {
        issue_id: Uuid,
        expected_row_version: i64,
        status: IssueStatus,
        /// #2329: why the status changed (closed as covered-by, duplicate,
        /// moot, landed; a reopen reason). Part of the request fingerprint, so
        /// replay with a different note conflicts.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    Archived {
        issue_id: Uuid,
        expected_row_version: i64,
    },
    Restored {
        issue_id: Uuid,
        expected_row_version: i64,
    },
    IdeaLinked {
        issue_id: Uuid,
        expected_row_version: i64,
        idea_id: Uuid,
        source_event_id: Option<Uuid>,
        source_finding_ref: Option<IssueSourceFindingRef>,
    },
}

impl IssueSemanticOperationV1 {
    #[must_use]
    pub const fn event_operation(&self) -> IssueEventOperationV1 {
        match self {
            Self::BaselineImported { .. } => IssueEventOperationV1::BaselineImported,
            Self::Created { .. } => IssueEventOperationV1::Created,
            Self::ContentUpdated { .. } => IssueEventOperationV1::ContentUpdated,
            Self::StatusUpdated { .. } => IssueEventOperationV1::StatusUpdated,
            Self::Archived { .. } => IssueEventOperationV1::Archived,
            Self::Restored { .. } => IssueEventOperationV1::Restored,
            Self::IdeaLinked { .. } => IssueEventOperationV1::IdeaLinked,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        let validate_id = |label: &str, id: Uuid| {
            if id.is_nil() {
                Err(format!("{label} must not be nil"))
            } else {
                Ok(())
            }
        };
        match self {
            Self::BaselineImported {
                issue_id,
                project_id,
            } => {
                validate_id("issue_id", *issue_id)?;
                validate_id("project_id", *project_id)
            }
            Self::Created { create } => {
                validate_id("issue_id", create.issue_id)?;
                validate_id("project_id", create.project_id)?;
                if create.title.trim().is_empty()
                    || create.title.len() > 512
                    || create.title.contains('\0')
                    || create.body.len() > 65_536
                    || create.body.contains('\0')
                    || create
                        .priority
                        .is_some_and(|priority| !(1..=4).contains(&priority))
                    || create.labels.len() > 64
                    || create.labels.iter().any(|label| {
                        label.trim().is_empty() || label.len() > 128 || label.contains('\0')
                    })
                    || create.assignee.as_ref().is_some_and(|assignee| {
                        assignee.trim().is_empty()
                            || assignee.len() > 256
                            || assignee.contains('\0')
                    })
                {
                    return Err("invalid Issue create semantics".to_string());
                }
                if create.created_by_session_id.is_some_and(|id| id.is_nil()) {
                    return Err("created_by_session_id must not be nil".to_string());
                }
                Ok(())
            }
            Self::ContentUpdated {
                issue_id,
                expected_row_version,
                patch,
            } => {
                validate_id("issue_id", *issue_id)?;
                if *expected_row_version < 1 {
                    return Err("expected_row_version must be positive".to_string());
                }
                patch.validate()
            }
            Self::StatusUpdated {
                issue_id,
                expected_row_version,
                note,
                ..
            } => {
                validate_id("issue_id", *issue_id)?;
                if *expected_row_version < 1 {
                    return Err("expected_row_version must be positive".to_string());
                }
                if let Some(note) = note {
                    validate_issue_status_note(note)?;
                }
                Ok(())
            }
            Self::Archived {
                issue_id,
                expected_row_version,
            }
            | Self::Restored {
                issue_id,
                expected_row_version,
            } => {
                validate_id("issue_id", *issue_id)?;
                if *expected_row_version < 1 {
                    return Err("expected_row_version must be positive".to_string());
                }
                Ok(())
            }
            Self::IdeaLinked {
                issue_id,
                expected_row_version,
                idea_id,
                source_event_id,
                ..
            } => {
                validate_id("issue_id", *issue_id)?;
                validate_id("idea_id", *idea_id)?;
                if *expected_row_version < 1 {
                    return Err("expected_row_version must be positive".to_string());
                }
                if source_event_id.is_some_and(|id| id.is_nil()) {
                    return Err("source_event_id must not be nil".to_string());
                }
                Ok(())
            }
        }
    }
}

/// Versioned, canonical Issue semantic request used by every event writer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueSemanticRequestV1 {
    pub domain: String,
    #[serde(flatten)]
    pub operation: IssueSemanticOperationV1,
    /// #5432: the board move this content or status update records (a rank
    /// or stage change carries an otherwise empty content patch).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board_move: Option<crate::issue_workspace::IssueBoardMoveSemanticV1>,
    // #8494: recorded as a content update with an empty patch, so no schema migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dependency: Option<IssueDependencySemanticV1>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueDependencyActionV1 {
    Add,
    Remove,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueDependencySemanticV1 {
    pub depends_on_id: Uuid,
    pub action: IssueDependencyActionV1,
}

impl IssueSemanticRequestV1 {
    #[must_use]
    pub fn new(operation: IssueSemanticOperationV1) -> Self {
        Self {
            domain: ISSUE_SEMANTIC_REQUEST_DOMAIN_V1.to_string(),
            operation,
            board_move: None,
            dependency: None,
        }
    }

    #[must_use]
    pub fn with_dependency(
        issue_id: Uuid,
        expected_row_version: i64,
        dependency: IssueDependencySemanticV1,
    ) -> Self {
        Self {
            dependency: Some(dependency),
            ..Self::new(IssueSemanticOperationV1::ContentUpdated {
                issue_id,
                expected_row_version,
                patch: IssueContentPatchV1::default(),
            })
        }
    }

    /// #5432: a board move recorded as `operation` (content or status update).
    #[must_use]
    pub fn with_board_move(
        operation: IssueSemanticOperationV1,
        board_move: crate::issue_workspace::IssueBoardMoveSemanticV1,
    ) -> Self {
        Self {
            board_move: Some(board_move),
            ..Self::new(operation)
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.domain != ISSUE_SEMANTIC_REQUEST_DOMAIN_V1 {
            return Err("invalid Issue semantic request domain".to_string());
        }
        if let Some(dependency) = &self.dependency {
            return match &self.operation {
                IssueSemanticOperationV1::ContentUpdated {
                    issue_id,
                    expected_row_version,
                    patch,
                } if *patch == IssueContentPatchV1::default()
                    && self.board_move.is_none()
                    && !issue_id.is_nil()
                    && !dependency.depends_on_id.is_nil()
                    && *issue_id != dependency.depends_on_id
                    && *expected_row_version >= 1 =>
                {
                    Ok(())
                }
                _ => Err("invalid Issue dependency change".to_string()),
            };
        }
        if let Some(board_move) = &self.board_move {
            board_move.validate()?;
            match &self.operation {
                IssueSemanticOperationV1::ContentUpdated {
                    issue_id,
                    expected_row_version,
                    patch,
                } if *patch == IssueContentPatchV1::default() => {
                    if issue_id.is_nil() || *expected_row_version < 1 {
                        return Err("invalid Issue board move identity".to_string());
                    }
                    return Ok(());
                }
                IssueSemanticOperationV1::StatusUpdated { .. } => {}
                _ => {
                    return Err(
                        "a board move records only a rank/stage or status update".to_string()
                    );
                }
            }
        }
        self.operation.validate()
    }

    pub fn canonical_json(&self) -> Result<String, String> {
        self.validate()?;
        canonical_json_value(self)
    }

    pub fn fingerprint(&self) -> Result<String, String> {
        self.validate()?;
        self.fingerprint_unvalidated()
    }

    /// Fingerprint an intake request whose submitted fields were validated before
    /// daemon provenance expanded it beyond the Issue projection's body limit.
    pub fn fingerprint_unvalidated(&self) -> Result<String, String> {
        Ok(domain_separated_sha256(
            ISSUE_SEMANTIC_REQUEST_DOMAIN_V1,
            canonical_json_value(self)?.as_bytes(),
        ))
    }
}

/// Stable outcome used by the shared exhaustive agent status matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueStatusTransitionErrorV1 {
    NoSemanticChange,
    InvalidTransition,
}

pub fn validate_agent_issue_status_transition(
    current: IssueStatus,
    target: IssueStatus,
) -> Result<(), IssueStatusTransitionErrorV1> {
    if current == target {
        return Err(IssueStatusTransitionErrorV1::NoSemanticChange);
    }
    match (current, target) {
        (
            IssueStatus::Open,
            IssueStatus::InProgress | IssueStatus::Closed | IssueStatus::Cancelled,
        )
        | (
            IssueStatus::InProgress,
            IssueStatus::Open | IssueStatus::Closed | IssueStatus::Cancelled,
        )
        | (IssueStatus::Closed | IssueStatus::Cancelled, IssueStatus::Open) => Ok(()),
        _ => Err(IssueStatusTransitionErrorV1::InvalidTransition),
    }
}

impl IssueEventOperationV1 {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BaselineImported => "baseline_imported",
            Self::Created => "created",
            Self::ContentUpdated => "content_updated",
            Self::StatusUpdated => "status_updated",
            Self::Archived => "archived",
            Self::Restored => "restored",
            Self::IdeaLinked => "idea_linked",
            Self::LegacyCreateAdopted => "legacy_create_adopted",
        }
    }

    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "baseline_imported" => Ok(Self::BaselineImported),
            "created" => Ok(Self::Created),
            "content_updated" => Ok(Self::ContentUpdated),
            "status_updated" => Ok(Self::StatusUpdated),
            "archived" => Ok(Self::Archived),
            "restored" => Ok(Self::Restored),
            "idea_linked" => Ok(Self::IdeaLinked),
            "legacy_create_adopted" => Ok(Self::LegacyCreateAdopted),
            _ => Err("invalid Issue event operation".to_string()),
        }
    }
}

/// Provenance kind for an immutable V97 Issue event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueActorKindV1 {
    Operator,
    Session,
    System,
    /// The current appointed harness manager acting through its V2
    /// `IssueCoordinate` grant. It carries its session id and request key but
    /// never an owning Epic.
    Manager,
}

impl IssueActorKindV1 {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Operator => "operator",
            Self::Session => "session",
            Self::System => "system",
            Self::Manager => "manager",
        }
    }

    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "operator" => Ok(Self::Operator),
            "session" => Ok(Self::Session),
            "system" => Ok(Self::System),
            "manager" => Ok(Self::Manager),
            _ => Err("invalid Issue event actor kind".to_string()),
        }
    }
}

/// Stable keyset cursor for Issue pages. The cursor is exclusive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueListCursorV1 {
    pub display_number: i64,
    pub issue_id: Uuid,
}

/// Bounded project-scoped Issue page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssuePageV1 {
    pub issues: Vec<Issue>,
    #[serde(default)]
    pub next_cursor: Option<IssueListCursorV1>,
}

/// Issue metadata available to live Issue-bound workers for deduplication.
/// Keep this projection explicit so full records cannot leak through transports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentIssueSummaryV1 {
    pub display_number: i64,
    /// #2052: lets a caller follow up with `AgentGetIssue {issue_id}`.
    pub id: Uuid,
    /// CAS version accepted as `expected_row_version` by Issue mutations.
    pub row_version: i64,
    pub title: String,
    pub labels: Vec<String>,
    pub status: IssueStatus,
    pub priority: Option<u8>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentIssueSummaryPageV1 {
    pub issues: Vec<AgentIssueSummaryV1>,
    #[serde(default)]
    pub next_cursor: Option<IssueListCursorV1>,
}

/// Role-dependent list projection, shared by RPC and native tools. Untagged
/// serialization preserves the full-record page shape for leads and managers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AgentIssuePageV1 {
    Full(IssuePageV1),
    Summary(AgentIssueSummaryPageV1),
}

impl AgentIssuePageV1 {
    pub fn into_full(self) -> Option<IssuePageV1> {
        match self {
            Self::Full(page) => Some(page),
            Self::Summary(_) => None,
        }
    }
}

/// Compact related-Issue projection returned by the guarded agent lookup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentIssueDependencyRefV1 {
    pub id: Uuid,
    pub display_number: i64,
    pub status: IssueStatus,
}

/// Flat, additive `AgentGetIssue` response. Flattening preserves the existing
/// Issue response fields while adding bounded dependency graph projections.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentGetIssueResultV1 {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consult_notes: Vec<ConsultNote>,
    #[serde(flatten)]
    pub issue: Issue,
    pub blocked_by: Vec<AgentIssueDependencyRefV1>,
    pub blocked_by_truncated: bool,
    pub blocks: Vec<AgentIssueDependencyRefV1>,
    pub blocks_truncated: bool,
    /// #1750: the latest [`ISSUE_HANDOFF_PAGE_V1`] stored handoff records in
    /// full, oldest first (hub #5823: with `handoffs_before_sequence`, the
    /// page of records strictly older than that sequence). A handoff record never counts against the body cap.
    #[serde(default)]
    pub handoffs: Vec<IssueHandoffV1>,
    /// Every handoff record the Issue holds (the page above is the newest).
    #[serde(default)]
    pub handoffs_total: i64,
    /// #2329: the note on the Issue's latest status change, when it carried one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_dispatch: Option<String>,
    /// Bytes the body can still grow before the 65536-byte ceiling; at zero a
    /// bound worker publishes with `AgentUpdateIssue {handoff}`.
    #[serde(default)]
    pub body_bytes_remaining: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub issue_content_digest: String,
    /// #8687: the newest typed reviews of this Issue, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reviews: Vec<crate::agent_issue_review::IssueReviewSummaryV1>,
    #[serde(default)]
    pub reviews_total: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<crate::agent_issue_review::IssueReviewDetailV1>,
}

/// The largest stored Issue handoff record, equal to the body ceiling.
pub const ISSUE_HANDOFF_MAX_BYTES_V1: usize = 65_536;
/// Idempotency-key prefix reserved for kaizen intake evidence records (#5862).
/// Only the daemon writes it (`issue_kaizen`); a caller-chosen handoff key may
/// not use it, so a record under it is trusted intake provenance and never a
/// control record that could be mistaken for, or masquerade as, a ruling.
pub const KAIZEN_INTAKE_KEY_PREFIX_V1: &str = "kaizen-intake:v1:";
// #9138: the daemon's one note per skipped `dispatch:auto` Issue and reason; only auto_dispatch_notes reads it.
pub const AUTO_DISPATCH_NOTE_KEY_PREFIX: &str = "kaizen-intake:v1:auto-dispatch:";
// #8215: the pre-#8016 decision-attachment key; records stored under it stay intake evidence.
pub const DECISION_ATTACH_KEY_PREFIX_V1: &str = "decision-attach:v1:";
pub const INTAKE_EVIDENCE_KEY_PREFIXES_V1: [&str; 2] =
    [KAIZEN_INTAKE_KEY_PREFIX_V1, DECISION_ATTACH_KEY_PREFIX_V1];

pub fn is_intake_evidence_key_v1(key: &str) -> bool {
    INTAKE_EVIDENCE_KEY_PREFIXES_V1
        .iter()
        .any(|prefix| key.starts_with(prefix))
}

// #8215: each daemon crate repeats this text as its `intake_evidence_key_sql!()`; handoff_readers_tests compares the copies.
pub fn intake_evidence_key_sql_v1() -> String {
    let globs: Vec<String> = INTAKE_EVIDENCE_KEY_PREFIXES_V1
        .iter()
        .map(|prefix| format!("idempotency_key GLOB '{prefix}*'"))
        .collect();
    format!("({})", globs.join(" OR "))
}

/// How many of the newest handoff records `AgentGetIssue` returns in full.
pub const ISSUE_HANDOFF_PAGE_V1: i64 = 3;

/// One append-only handoff published by an Issue-bound worker (#1750). It lives
/// beside the Issue body so a full body never blocks a complete handoff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueHandoffV1 {
    /// Per-Issue, starting at 1.
    pub sequence: i64,
    pub author_session_id: Uuid,
    pub body: String,
    pub created_at: DateTime<Utc>,
}

/// Receipt for `AgentUpdateIssue {handoff}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentIssueHandoffReceiptV1 {
    pub issue_id: Uuid,
    pub display_number: i64,
    pub row_version: i64,
    pub handoff_sequence: i64,
    pub handoff_bytes: i64,
    pub deduplicated: bool,
}

/// Bounded immutable Issue-history page request. Scope is injected by Store
/// authority; callers can name only the Issue and sequence cursor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueEventPageRequestV1 {
    pub issue_id: Uuid,
    #[serde(default)]
    pub after_sequence: i64,
    #[serde(default)]
    pub limit: Option<u32>,
    /// #1235: the target project of a global manager seat acting inside its
    /// operator grant. Omitted means the caller's own project. A target the
    /// daemon checks against the grant, never caller identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<Uuid>,
}

impl IssueEventPageRequestV1 {
    pub fn validated_limit(&self) -> Result<u32, String> {
        if self.issue_id.is_nil() {
            return Err("issue_id must not be nil".to_string());
        }
        if self.after_sequence < 0 {
            return Err("after_sequence must be nonnegative".to_string());
        }
        let limit = self.limit.unwrap_or(64);
        if !(1..=256).contains(&limit) {
            return Err("Issue event page limit must be 1..=256".to_string());
        }
        Ok(limit)
    }
}

/// One append-only V97 Issue event. `request` is the decoded canonical
/// semantic request and `issue` is the immutable resulting projection snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueEventV1 {
    pub id: Uuid,
    pub project_id: Uuid,
    pub issue_id: Uuid,
    pub sequence: i64,
    pub operation: IssueEventOperationV1,
    pub actor_kind: IssueActorKindV1,
    #[serde(default)]
    pub actor_session_id: Option<Uuid>,
    #[serde(default)]
    pub owning_epic_id: Option<Uuid>,
    #[serde(default)]
    pub actor_label: Option<String>,
    pub expected_row_version: i64,
    pub resulting_row_version: i64,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    pub request_fingerprint: String,
    pub occurred_at: DateTime<Utc>,
    pub request: IssueSemanticRequestV1,
    pub issue: Issue,
}

/// Bounded ascending Issue-history page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueEventPageV1 {
    pub events: Vec<IssueEventV1>,
    #[serde(default)]
    pub next_after_sequence: Option<i64>,
}

/// Filter for `list_issues`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IssueFilter {
    #[serde(default)]
    pub project_id: Option<Uuid>,
    #[serde(default)]
    pub idea_id: Option<Uuid>,
    #[serde(default)]
    pub source_event_id: Option<Uuid>,
    #[serde(default)]
    pub source_finding_ref: Option<IssueSourceFindingRef>,
    #[serde(default)]
    pub status: Option<IssueStatus>,
    #[serde(default)]
    pub created_by_session_id: Option<Uuid>,
    /// `None` preserves legacy operator behavior and returns all rows.
    #[serde(default)]
    pub archive: Option<IssueArchiveFilterV1>,
    #[serde(default)]
    pub limit: Option<u32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_issue_refused_message_leads_with_code_and_names_route_8726() {
        let message = Project::HOME_ISSUE_REFUSED_MESSAGE;
        assert!(
            message.starts_with(&format!("{}: ", Project::HOME_ISSUE_REFUSED)),
            "{message}"
        );
        assert_eq!(message.matches('.').count(), 1, "{message}");
        assert!(message.ends_with('.'), "{message}");
        assert!(message.contains("AgentCreateIssue"), "{message}");
        assert!(message.contains("project_id"), "{message}");
        assert!(message.contains("shared label"), "{message}");
    }

    #[test]
    fn test_session_deserialize_without_metadata() {
        let json = serde_json::json!({
            "id": "550e8400-e29b-41d4-a716-446655440000",
            "provider": "Claude",
            "claude_session_id": null,
            "query": "test",
            "working_dir": "/tmp",
            "status": "Running",
            "created_at": "2026-01-31T00:00:00Z",
            "updated_at": "2026-01-31T00:00:00Z"
        });
        let session: Session = serde_json::from_value(json).unwrap();
        assert!(session.cost_usd.is_none());
        assert!(session.duration_ms.is_none());
        assert!(session.num_turns.is_none());
        assert!(session.model.is_none());
        assert!(session.input_tokens.is_none());
        assert!(session.output_tokens.is_none());
        assert!(session.context_window.is_none());
        assert!(session.resolved_context_budget.is_none());
        assert!(session.total_input_tokens.is_none());
        assert!(session.total_output_tokens.is_none());
        assert!(session.total_cache_creation_tokens.is_none());
        assert!(session.total_cache_read_tokens.is_none());
        assert!(session.stop_reason.is_none());
        assert!(session.project_id.is_none());
        assert!(session.pinned_at.is_none());
        assert!(session.work_time_ms.is_none());
        assert!(session.agent_role.is_none());
        assert!(session.epic_spawn_ordinal.is_none());
    }

    #[test]
    fn test_session_deserialize_with_metadata() {
        let json = serde_json::json!({
            "id": "550e8400-e29b-41d4-a716-446655440000",
            "provider": "Claude",
            "claude_session_id": null,
            "query": "test",
            "working_dir": "/tmp",
            "status": "Completed",
            "created_at": "2026-01-31T00:00:00Z",
            "updated_at": "2026-01-31T00:00:00Z",
            "cost_usd": 0.0123,
            "duration_ms": 5000,
            "num_turns": 3,
            "model": "claude-sonnet-5",
            "input_tokens": 34728,
            "output_tokens": 512,
            "context_window": 200000,
            "total_input_tokens": 45000,
            "total_output_tokens": 2500,
            "total_cache_creation_tokens": 10000,
            "total_cache_read_tokens": 30000,
            "stop_reason": "end_turn",
            "work_time_ms": 42000
        });
        let session: Session = serde_json::from_value(json).unwrap();
        assert_eq!(session.cost_usd, Some(0.0123));
        assert_eq!(session.duration_ms, Some(5000));
        assert_eq!(session.num_turns, Some(3));
        assert_eq!(session.model, Some("claude-sonnet-5".to_string()));
        assert_eq!(session.input_tokens, Some(34728));
        assert_eq!(session.output_tokens, Some(512));
        assert_eq!(session.context_window, Some(200000));
        assert!(session.resolved_context_budget.is_none());
        assert_eq!(session.total_input_tokens, Some(45000));
        assert_eq!(session.total_output_tokens, Some(2500));
        assert_eq!(session.total_cache_creation_tokens, Some(10000));
        assert_eq!(session.total_cache_read_tokens, Some(30000));
        assert_eq!(session.work_time_ms, Some(42000));
        assert_eq!(session.stop_reason, Some("end_turn".to_string()));
    }

    #[test]
    fn test_session_provider_antigravity_serde_aliases() {
        let antigravity: SessionProvider = serde_json::from_str("\"Antigravity\"").unwrap();
        let gemini: SessionProvider = serde_json::from_str("\"Gemini\"").unwrap();

        assert_eq!(antigravity, SessionProvider::Antigravity);
        assert_eq!(gemini, SessionProvider::Antigravity);
        assert_eq!(
            serde_json::to_string(&SessionProvider::Antigravity).unwrap(),
            "\"Antigravity\""
        );
    }

    #[test]
    fn test_session_provider_deserializes_case_insensitively_and_stores_canonical() {
        for (raw, want) in [
            ("claude", SessionProvider::Claude),
            ("CLAUDE", SessionProvider::Claude),
            ("openrouter", SessionProvider::OpenRouter),
            ("codexappserver", SessionProvider::CodexAppServer),
            ("gemini", SessionProvider::Antigravity),
        ] {
            let got: SessionProvider = serde_json::from_str(&format!("\"{raw}\"")).unwrap();
            assert_eq!(got, want);
        }
        assert_eq!(
            serde_json::to_string(&SessionProvider::Claude).unwrap(),
            "\"Claude\""
        );
    }

    #[test]
    fn test_session_provider_unknown_name_error_names_field_and_spellings() {
        let error = serde_json::from_str::<SessionProvider>("\"nope\"")
            .unwrap_err()
            .to_string();
        assert!(error.contains("`provider`"), "{error}");
        for name in SessionProvider::CANONICAL_NAMES {
            assert!(error.contains(name), "{error}");
        }
    }

    #[test]
    fn test_session_provider_pioneer_serde_roundtrip() {
        let provider = SessionProvider::Pioneer;
        let Ok(json) = serde_json::to_string(&provider) else {
            panic!("Pioneer provider must serialize");
        };
        let Ok(decoded) = serde_json::from_str::<SessionProvider>(&json) else {
            panic!("Pioneer provider must deserialize");
        };

        assert_eq!(json, "\"Pioneer\"");
        assert_eq!(decoded, provider);
    }

    #[test]
    fn legal_children_hierarchy_v1_matrix_is_exact() {
        use SessionKind::*;

        assert_eq!(legal_children(None), &[Standard, Group][..]);
        assert_eq!(legal_children(Some(Group)), &[Standard, Epic][..]);
        assert_eq!(
            legal_children(Some(Epic)),
            &[Story, Task, Bug, Feature, Refactor, Research][..]
        );

        for leaf_kind in [
            Standard, TaskRabbit, Bug, Story, Task, Feature, Refactor, Research,
        ] {
            assert!(
                legal_children(Some(leaf_kind)).is_empty(),
                "{leaf_kind:?} should not accept children"
            );
        }
    }

    #[test]
    fn test_session_round_trip_serde() {
        let project_id = Uuid::parse_str("660e8400-e29b-41d4-a716-446655440001").unwrap();
        let session = Session {
            context_fill_pct: None,
            usage_limit_hold_until: None,
            id: Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap(),
            provider: SessionProvider::Claude,
            claude_session_id: Some("abc123".to_string()),
            query: "hello".to_string(),
            title: None,
            agent_role: Some("Reviewer".to_string()),
            epic_spawn_ordinal: Some(7),
            description: None,
            short_summary: None,
            working_dir: std::path::PathBuf::from("/tmp"),
            git_branch: Some("main".to_string()),
            status: SessionStatus::Completed,
            project_id: Some(project_id),
            pinned_at: None,
            testing_needed_at: None,
            rotation_disabled_at: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            cost_usd: Some(0.05),
            duration_ms: Some(12345),
            num_turns: Some(7),
            model: Some("sonnet".to_string()),
            input_tokens: Some(50000),
            output_tokens: Some(1200),
            context_window: Some(200000),
            resolved_context_budget: Some(ResolvedContextBudget {
                active_tokens: 200000,
                capacity: crate::provider_capabilities::ContextCapacity {
                    advertised_max_tokens: Some(1_050_000),
                    provider_default_tokens: Some(272_000),
                    provider_max_tokens: Some(872_000),
                    effective_percent: Some(95),
                    ..Default::default()
                },
                evidence: crate::provider_capabilities::CapabilityEvidence {
                    source: crate::provider_capabilities::CapabilitySource::ProviderCatalog,
                    source_version: Some("codex-cli 0.155.1".to_string()),
                    source_digest: Some(format!("sha256:{}", "a".repeat(64))),
                    observed_at: Some("2026-09-02T12:34:56.123456789Z".parse().unwrap()),
                    confidence: crate::provider_capabilities::CapabilityConfidence::Verified,
                },
            }),
            total_input_tokens: Some(45000),
            total_prompt_tokens: None,
            session_kind: SessionKind::Standard,
            total_output_tokens: Some(2500),
            total_cache_creation_tokens: Some(10000),
            total_cache_read_tokens: Some(30000),
            stop_reason: Some("end_turn".to_string()),
            continued_from: None,
            context_usage_confidence: ContextUsageConfidence::Missing,
            daemon_input_tokens: None,
            daemon_output_tokens: None,
            handoff_filepath: None,
            active_task: None,
            group_id: None,
            tag: String::new(),
            tags: Vec::new(),
            pipeline_artifact: None,
            workflow_id: None,
            workflow_id_override: None,
            pending_question: None,
            pending_archive: false,
            rotation_depth: 0,
            retry_attempt: None,
            max_retries: None,
            effort: None,
            issue_identifier: None,
            issue_url: None,
            issue_tracker_id: None,
            scheduled_job_id: None,
            rating: None,
            harness_version_hash: None,
            test_passed: None,
            clippy_passed: None,
            turn_count: None,
            retry_count: None,
            approval_wait_ms: None,
            approval_started_at: None,
            work_time_ms: Some(9876),
            sandbox_kind: None,
            sandbox_root: None,
            sandbox_branch: None,
            sandbox_cleanup_state: None,
            parent_id: None,
            lead_session_id: None,
            is_eval: false,
            capability_class: None,
            topology_node_id: None,
            topology_iteration: 0,
            provider_cli_version: None,
            provider_capabilities: Vec::new(),
            thinking_tokens: None,
            service_tier: None,
            cache_creation_1h_tokens: None,
            cache_creation_5m_tokens: None,
            permission_denial_count: None,
            subagent_stats_json: None,
            queued_turn_count: None,
            terminal_reason: None,
            provider_model_mismatch: None,
        };
        let json = serde_json::to_value(&session).unwrap();
        let deserialized: Session = serde_json::from_value(json).unwrap();
        assert_eq!(deserialized.work_time_ms, Some(9876));
        assert_eq!(deserialized.cost_usd, Some(0.05));
        assert_eq!(deserialized.duration_ms, Some(12345));
        assert_eq!(deserialized.num_turns, Some(7));
        assert_eq!(deserialized.model, Some("sonnet".to_string()));
        assert_eq!(deserialized.input_tokens, Some(50000));
        assert_eq!(deserialized.output_tokens, Some(1200));
        assert_eq!(deserialized.context_window, Some(200000));
        assert_eq!(
            deserialized.resolved_context_budget,
            session.resolved_context_budget
        );
        assert_eq!(deserialized.project_id, Some(project_id));
        assert_eq!(deserialized.total_input_tokens, Some(45000));
        assert_eq!(deserialized.total_output_tokens, Some(2500));
        assert_eq!(deserialized.total_cache_creation_tokens, Some(10000));
        assert_eq!(deserialized.total_cache_read_tokens, Some(30000));
        assert_eq!(deserialized.stop_reason, Some("end_turn".to_string()));
        assert_eq!(deserialized.agent_role.as_deref(), Some("Reviewer"));
        assert_eq!(deserialized.epic_spawn_ordinal, Some(7));
    }

    #[test]
    fn test_turn_metric_serde_round_trip() {
        let metric = TurnMetric {
            id: 42,
            session_id: Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap(),
            turn_number: 3,
            input_tokens: 15000,
            cache_creation_tokens: 5000,
            cache_read_tokens: 8000,
            output_tokens: 1200,
            stop_reason: Some("end_turn".to_string()),
            tools_used: Some(vec!["Read".to_string(), "Edit".to_string()]),
            tool_count: 2,
            created_at: chrono::Utc::now(),
            model: Some("claude-sonnet-5".to_string()),
            thinking_tokens: 0,
            cache_creation_1h_tokens: 0,
            cache_creation_5m_tokens: 0,
            service_tier: None,
        };
        let json = serde_json::to_value(&metric).unwrap();
        let deserialized: TurnMetric = serde_json::from_value(json).unwrap();
        assert_eq!(deserialized.id, 42);
        assert_eq!(deserialized.turn_number, 3);
        assert_eq!(deserialized.input_tokens, 15000);
        assert_eq!(deserialized.cache_creation_tokens, 5000);
        assert_eq!(deserialized.cache_read_tokens, 8000);
        assert_eq!(deserialized.output_tokens, 1200);
        assert_eq!(deserialized.stop_reason, Some("end_turn".to_string()));
        assert_eq!(
            deserialized.tools_used,
            Some(vec!["Read".to_string(), "Edit".to_string()])
        );
        assert_eq!(deserialized.tool_count, 2);
    }

    /// T8 — `GetUsageStats` wire types round-trip (F-008). Covers `UsageStats`
    /// plus its `per_model`/`timeline` nested vectors.
    #[test]
    fn test_usage_stats_serde_round_trip() {
        let stats = UsageStats {
            lifetime_chats: 42,
            total_cost_usd: 12.345,
            total_input_tokens: 100_000,
            total_output_tokens: 20_000,
            total_cache_creation_tokens: 3_000,
            total_cache_read_tokens: 4_000,
            total_work_time_ms: 3_600_000,
            unpriced_invocations: 2,
            per_model: vec![ModelUsage {
                model: "claude-sonnet-5".to_string(),
                chats: 30,
                cost_usd: 10.0,
                input_tokens: 80_000,
                output_tokens: 15_000,
                cache_creation_tokens: 2_000,
                cache_read_tokens: 3_000,
                work_time_ms: 2_400_000,
                unpriced_invocations: 2,
                unpriced_reason: Some("no_documented_price".to_string()),
            }],
            timeline: vec![UsageBucket {
                day: "2026-07-08".to_string(),
                cost_usd: 1.5,
                input_tokens: 500,
                output_tokens: 100,
                cache_creation_tokens: 10,
                cache_read_tokens: 20,
            }],
        };
        let json = serde_json::to_value(&stats).unwrap();
        let deserialized: UsageStats = serde_json::from_value(json).unwrap();
        assert_eq!(deserialized.lifetime_chats, 42);
        assert_eq!(deserialized.total_cost_usd, 12.345);
        assert_eq!(deserialized.total_input_tokens, 100_000);
        assert_eq!(deserialized.total_work_time_ms, 3_600_000);
        assert_eq!(deserialized.per_model.len(), 1);
        assert_eq!(deserialized.per_model[0].model, "claude-sonnet-5");
        assert_eq!(deserialized.unpriced_invocations, 2);
        assert_eq!(
            deserialized.per_model[0].unpriced_reason.as_deref(),
            Some("no_documented_price")
        );
        assert_eq!(deserialized.timeline.len(), 1);
        assert_eq!(deserialized.timeline[0].day, "2026-07-08");

        // Additive-field safety (F-008): every field is `#[serde(default)]`,
        // so an empty JSON object still deserializes (version-skew guard).
        let empty: UsageStats = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(empty.lifetime_chats, 0);
        assert!(empty.per_model.is_empty());
        assert!(empty.timeline.is_empty());
    }

    #[test]
    fn test_project_serde_round_trip() {
        let project = Project {
            id: Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap(),
            name: "rsi".to_string(),
            path: Some(std::path::PathBuf::from("/home/user/rsi")),
            description: Some("Claude session manager".to_string()),
            color: Project::DEFAULT_COLOR.to_string(),
            context_files: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let json = serde_json::to_value(&project).unwrap();
        let deserialized: Project = serde_json::from_value(json).unwrap();
        assert_eq!(deserialized.name, "rsi");
        assert_eq!(
            deserialized.path,
            Some(std::path::PathBuf::from("/home/user/rsi"))
        );
        assert_eq!(
            deserialized.description,
            Some("Claude session manager".to_string())
        );
        assert_eq!(deserialized.color, Project::DEFAULT_COLOR);
    }

    #[test]
    fn test_workflow_stage_serde_round_trip() {
        let stages = vec![
            WorkflowStage::Research,
            WorkflowStage::ResearchComplete,
            WorkflowStage::Planning,
            WorkflowStage::PlanComplete,
            WorkflowStage::Implementing,
            WorkflowStage::ImplementComplete,
            WorkflowStage::Complete,
        ];
        for stage in stages {
            let json = serde_json::to_value(&stage).unwrap();
            let deserialized: WorkflowStage = serde_json::from_value(json).unwrap();
            assert_eq!(deserialized, stage);
        }
    }

    #[test]
    fn test_workflow_serde_round_trip() {
        let workflow = Workflow {
            id: Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap(),
            title: "research codebase for feature X".to_string(),
            stage: WorkflowStage::ResearchComplete,
            artifact_path: Some("thoughts/shared/research/2026-03-08-feature-x.md".to_string()),
            project_id: Some(Uuid::parse_str("660e8400-e29b-41d4-a716-446655440001").unwrap()),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let json = serde_json::to_value(&workflow).unwrap();
        let deserialized: Workflow = serde_json::from_value(json).unwrap();
        assert_eq!(deserialized.id, workflow.id);
        assert_eq!(deserialized.title, "research codebase for feature X");
        assert_eq!(deserialized.stage, WorkflowStage::ResearchComplete);
        assert_eq!(
            deserialized.artifact_path,
            Some("thoughts/shared/research/2026-03-08-feature-x.md".to_string())
        );
        assert_eq!(deserialized.project_id, workflow.project_id);
    }

    #[test]
    fn test_workflow_document_round_trip() {
        let workflow = Workflow {
            id: Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap(),
            title: "graph-editor".to_string(),
            stage: WorkflowStage::Planning,
            artifact_path: None,
            project_id: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let document = WorkflowDocument {
            workflow: workflow.clone(),
            definition: serde_json::json!({
                "version": "1.0",
                "name": "graph-editor",
                "nodes": [],
                "edges": [],
                "metadata": {},
            }),
        };

        let json = serde_json::to_value(&document).unwrap();
        let deserialized: WorkflowDocument = serde_json::from_value(json).unwrap();
        assert_eq!(deserialized.workflow.id, workflow.id);
        assert_eq!(deserialized.definition["name"], "graph-editor");
    }

    /// #1641 S3a: a snapshot written before `waiting` existed still decodes,
    /// and a wait round-trips with its typed reason and seat.
    #[test]
    fn workflow_execution_snapshot_waiting_is_additive_and_typed() {
        let execution_id = Uuid::new_v4();
        let now = chrono::Utc::now();
        let old = serde_json::json!({
            "execution_id": execution_id,
            "workflow_id": Uuid::new_v4(),
            "workflow_name": "run",
            "status": "running",
            "accepted_at": now,
        });
        let snapshot: WorkflowExecutionSnapshot = serde_json::from_value(old).unwrap();
        assert!(snapshot.waiting.is_none());
        assert!(
            !serde_json::to_value(&snapshot)
                .unwrap()
                .as_object()
                .unwrap()
                .contains_key("waiting")
        );
        let node_id = Uuid::new_v4();
        let mut waiting = snapshot;
        waiting.waiting = Some(TopologyOnCallWait {
            node_id: "fix".into(),
            reason: "no_live_project_manager".into(),
            on_call: TopologyOnCallSeat::Portfolio { node_id },
            since: now,
        });
        let json = serde_json::to_value(&waiting).unwrap();
        assert_eq!(json["waiting"]["reason"], "no_live_project_manager");
        assert_eq!(json["waiting"]["on_call"]["kind"], "portfolio");
        let back: WorkflowExecutionSnapshot = serde_json::from_value(json).unwrap();
        assert_eq!(back.waiting, waiting.waiting);
    }

    #[test]
    fn test_workflow_execution_snapshot_round_trip() {
        let execution_id = Uuid::new_v4();
        let workflow_id = Uuid::new_v4();
        let now = chrono::Utc::now();
        let snapshot = WorkflowExecutionSnapshot {
            execution_id,
            workflow_id,
            workflow_name: "graph-run".to_string(),
            status: WorkflowExecutionStatus::Running,
            accepted_at: now,
            started_at: Some(now),
            finished_at: None,
            dry_run: true,
            input: Some(serde_json::json!({ "seed": 1 })),
            output: None,
            error: None,
            last_sequence: 2,
            row_version: None,
            blocked_attempt_id: None,
            blocked_reason: None,
            waiting: None,
            current_nodes: Vec::new(),
            on_call: None,
            rulings: Vec::new(),
            node_attempts: Vec::new(),
            updates: vec![GraphExecutionUpdate {
                execution_id,
                workflow_id,
                node_id: Some("plan".to_string()),
                sequence: 2,
                status: WorkflowExecutionStatus::Running,
                node_state: Some(WorkflowNodeExecutionState::Running),
                finished: false,
                error: None,
                output_preview: None,
                updated_at: now,
            }],
        };

        let json = serde_json::to_value(&snapshot).unwrap();
        let deserialized: WorkflowExecutionSnapshot = serde_json::from_value(json).unwrap();
        assert_eq!(deserialized.execution_id, execution_id);
        assert_eq!(deserialized.workflow_id, workflow_id);
        assert_eq!(deserialized.updates.len(), 1);
        assert_eq!(
            deserialized.updates[0].node_state,
            Some(WorkflowNodeExecutionState::Running)
        );
    }

    #[test]
    fn test_workflow_validation_report_round_trip() {
        let report = WorkflowValidationReport {
            executable: false,
            diagnostics: vec![
                WorkflowValidationDiagnostic {
                    code: "workflow.edge.cycle".to_string(),
                    severity: WorkflowValidationSeverity::Error,
                    subject: WorkflowValidationSubject::new("/edges"),
                    message: "workflow contains a cycle in executable edges".to_string(),
                },
                WorkflowValidationDiagnostic {
                    code: "workflow.version.unknown".to_string(),
                    severity: WorkflowValidationSeverity::Warning,
                    subject: WorkflowValidationSubject::new("/version"),
                    message: "unknown workflow version '2.0'".to_string(),
                },
            ],
        };

        let json = serde_json::to_value(&report).unwrap();
        let deserialized: WorkflowValidationReport = serde_json::from_value(json).unwrap();
        assert!(!deserialized.executable);
        assert_eq!(deserialized.error_count(), 1);
        assert_eq!(deserialized.warning_count(), 1);
    }

    #[test]
    fn test_workflow_execution_lookup_round_trip() {
        let execution_id = Uuid::new_v4();
        let workflow_id = Uuid::new_v4();
        let now = chrono::Utc::now();
        let lookup = WorkflowExecutionLookup::Found {
            execution: WorkflowExecutionSnapshot {
                execution_id,
                workflow_id,
                workflow_name: "graph-run".to_string(),
                status: WorkflowExecutionStatus::Succeeded,
                accepted_at: now,
                started_at: Some(now),
                finished_at: Some(now),
                dry_run: false,
                input: None,
                output: Some(serde_json::json!({ "ok": true })),
                error: None,
                last_sequence: 3,
                row_version: None,
                blocked_attempt_id: None,
                blocked_reason: None,
                waiting: None,
                current_nodes: Vec::new(),
                on_call: None,
                rulings: Vec::new(),
                node_attempts: Vec::new(),
                updates: Vec::new(),
            },
        };

        let json = serde_json::to_value(&lookup).unwrap();
        let deserialized: WorkflowExecutionLookup = serde_json::from_value(json).unwrap();
        match deserialized {
            WorkflowExecutionLookup::Found { execution } => {
                assert_eq!(execution.execution_id, execution_id);
                assert_eq!(execution.workflow_id, workflow_id);
            }
            _ => panic!("expected found lookup"),
        }
    }

    #[test]
    fn test_session_retry_fields_default() {
        let json = serde_json::json!({
            "id": "550e8400-e29b-41d4-a716-446655440000",
            "provider": "Claude",
            "claude_session_id": null,
            "query": "test",
            "working_dir": "/tmp",
            "status": "Running",
            "created_at": "2026-01-31T00:00:00Z",
            "updated_at": "2026-01-31T00:00:00Z"
        });
        let session: Session = serde_json::from_value(json).unwrap();
        assert!(session.retry_attempt.is_none());
        assert!(session.max_retries.is_none());
    }

    #[test]
    fn test_session_retry_fields_present() {
        let json = serde_json::json!({
            "id": "550e8400-e29b-41d4-a716-446655440000",
            "provider": "Claude",
            "claude_session_id": null,
            "query": "test",
            "working_dir": "/tmp",
            "status": "Failed",
            "created_at": "2026-01-31T00:00:00Z",
            "updated_at": "2026-01-31T00:00:00Z",
            "retry_attempt": 2,
            "max_retries": 3
        });
        let session: Session = serde_json::from_value(json).unwrap();
        assert_eq!(session.retry_attempt, Some(2));
        assert_eq!(session.max_retries, Some(3));
    }

    #[test]
    fn test_session_with_workflow_id_round_trip() {
        let wf_id = Uuid::parse_str("770e8400-e29b-41d4-a716-446655440002").unwrap();
        let json = serde_json::json!({
            "id": "550e8400-e29b-41d4-a716-446655440000",
            "provider": "Claude",
            "claude_session_id": null,
            "query": "test",
            "working_dir": "/tmp",
            "status": "Running",
            "created_at": "2026-01-31T00:00:00Z",
            "updated_at": "2026-01-31T00:00:00Z",
            "workflow_id": wf_id.to_string()
        });
        let session: Session = serde_json::from_value(json).unwrap();
        assert_eq!(session.workflow_id, Some(wf_id));
    }

    #[test]
    fn test_topology_definition_roundtrip() {
        let original = TopologyDefinition {
            nodes: vec![
                TopologyNode {
                    id: "research".to_string(),
                    kind: SessionKind::Research,
                    label: "Research phase".to_string(),
                    prereqs: vec![],
                    max_iterations: Some(5),
                    on_failure: None,
                    params: HashMap::new(),
                },
                TopologyNode {
                    id: "implement".to_string(),
                    kind: SessionKind::Task,
                    label: "Implementation".to_string(),
                    prereqs: vec!["research".to_string()],
                    max_iterations: None,
                    on_failure: Some(FailurePolicy::Retry),
                    params: HashMap::new(),
                },
            ],
            edges: vec![TopologyEdge {
                from: "research".to_string(),
                to: "implement".to_string(),
                loop_edge: true,
            }],
            until: Some(UntilCondition::LeadHalt),
        };

        let json = serde_json::to_string(&original).expect("serialize TopologyDefinition");
        let decoded: TopologyDefinition =
            serde_json::from_str(&json).expect("deserialize TopologyDefinition");

        assert_eq!(decoded, original);
    }

    #[test]
    fn test_project_deserialize_without_optional_fields() {
        let json = serde_json::json!({
            "id": "550e8400-e29b-41d4-a716-446655440000",
            "name": "test",
            "path": null,
            "description": null,
            "color": "#a6e3a1",
            "created_at": "2026-01-31T00:00:00Z",
            "updated_at": "2026-01-31T00:00:00Z"
        });
        let project: Project = serde_json::from_value(json).unwrap();
        assert_eq!(project.name, "test");
        assert!(project.path.is_none());
        assert!(project.description.is_none());
        assert_eq!(project.color, "#a6e3a1");
    }

    #[test]
    fn test_session_label_serde_round_trip() {
        let label = SessionLabel {
            id: Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap(),
            name: "auth-refactor".to_string(),
            description: Some("Refactoring authentication layer".to_string()),
            project_id: Some(Uuid::parse_str("660e8400-e29b-41d4-a716-446655440001").unwrap()),
            color: SessionLabel::DEFAULT_COLOR.to_string(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let json = serde_json::to_value(&label).unwrap();
        let deserialized: SessionLabel = serde_json::from_value(json).unwrap();
        assert_eq!(deserialized.name, "auth-refactor");
        assert_eq!(
            deserialized.description,
            Some("Refactoring authentication layer".to_string())
        );
        assert_eq!(deserialized.color, SessionLabel::DEFAULT_COLOR);
        assert!(deserialized.project_id.is_some());
    }

    #[test]
    fn test_session_with_group_id_round_trip() {
        let gid = Uuid::parse_str("880e8400-e29b-41d4-a716-446655440003").unwrap();
        let json = serde_json::json!({
            "id": "550e8400-e29b-41d4-a716-446655440000",
            "provider": "Claude",
            "claude_session_id": null,
            "query": "test",
            "working_dir": "/tmp",
            "status": "Running",
            "created_at": "2026-01-31T00:00:00Z",
            "updated_at": "2026-01-31T00:00:00Z",
            "group_id": gid.to_string()
        });
        let session: Session = serde_json::from_value(json).unwrap();
        assert_eq!(session.group_id, Some(gid));
    }

    #[test]
    fn test_observation_level_serde_roundtrip() {
        for level in [
            ObservationLevel::Explicit,
            ObservationLevel::Deductive,
            ObservationLevel::Inductive,
            ObservationLevel::Contradiction,
        ] {
            let json = serde_json::to_string(&level).unwrap();
            let deser: ObservationLevel = serde_json::from_str(&json).unwrap();
            assert_eq!(deser, level);
        }
    }

    #[test]
    fn test_observation_confidence_serde_roundtrip() {
        for conf in [
            ObservationConfidence::Low,
            ObservationConfidence::Medium,
            ObservationConfidence::High,
        ] {
            let json = serde_json::to_string(&conf).unwrap();
            let deser: ObservationConfidence = serde_json::from_str(&json).unwrap();
            assert_eq!(deser, conf);
        }
    }

    #[test]
    fn test_observation_serde_roundtrip_full() {
        let obs = Observation {
            id: Uuid::new_v4(),
            session_id: Uuid::new_v4(),
            project_id: Some(Uuid::new_v4()),
            level: ObservationLevel::Explicit,
            content: "User refactored the overlay system".to_string(),
            source_ids: vec![Uuid::new_v4(), Uuid::new_v4()],
            confidence: Some(ObservationConfidence::High),
            times_derived: 3,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let json = serde_json::to_string(&obs).unwrap();
        let deser: Observation = serde_json::from_str(&json).unwrap();
        assert_eq!(deser.id, obs.id);
        assert_eq!(deser.session_id, obs.session_id);
        assert_eq!(deser.project_id, obs.project_id);
        assert_eq!(deser.level, obs.level);
        assert_eq!(deser.content, obs.content);
        assert_eq!(deser.source_ids.len(), 2);
        assert_eq!(deser.confidence, Some(ObservationConfidence::High));
        assert_eq!(deser.times_derived, 3);
    }

    #[test]
    fn test_observation_serde_roundtrip_none_optionals() {
        let obs = Observation {
            id: Uuid::new_v4(),
            session_id: Uuid::new_v4(),
            project_id: None,
            level: ObservationLevel::Explicit,
            content: "Simple fact".to_string(),
            source_ids: vec![],
            confidence: None,
            times_derived: 1,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let json = serde_json::to_string(&obs).unwrap();
        let deser: Observation = serde_json::from_str(&json).unwrap();
        assert!(deser.project_id.is_none());
        assert!(deser.source_ids.is_empty());
        assert!(deser.confidence.is_none());
        assert_eq!(deser.times_derived, 1);
    }

    #[test]
    fn test_observation_search_result_serde_roundtrip() {
        let result = ObservationSearchResult {
            observation: Observation {
                id: Uuid::new_v4(),
                session_id: Uuid::new_v4(),
                project_id: None,
                level: ObservationLevel::Explicit,
                content: "Test observation".to_string(),
                source_ids: vec![],
                confidence: None,
                times_derived: 1,
                created_at: Utc::now(),
                updated_at: Utc::now(),
            },
            score: 0.85,
        };
        let json = serde_json::to_string(&result).unwrap();
        let deser: ObservationSearchResult = serde_json::from_str(&json).unwrap();
        assert!((deser.score - 0.85).abs() < f64::EPSILON);
        assert_eq!(deser.observation.content, "Test observation");
    }

    #[test]
    fn test_session_provider_codex_app_server_serde_roundtrip() {
        let provider = SessionProvider::CodexAppServer;
        let json = serde_json::to_string(&provider).unwrap();
        let deser: SessionProvider = serde_json::from_str(&json).unwrap();
        assert_eq!(deser, SessionProvider::CodexAppServer);
        assert_eq!(json, "\"CodexAppServer\"");
    }

    /// Round-trips a fully-populated set of sandbox fields through JSON serde
    /// to catch silent drops by `#[serde(default)]` attributes on Session.
    #[test]
    fn session_serde_sandbox_roundtrip() {
        let session = Session {
            context_fill_pct: None,
            id: Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap(),
            provider: SessionProvider::Claude,
            claude_session_id: None,
            query: "sandbox round-trip".to_string(),
            title: None,
            agent_role: None,
            epic_spawn_ordinal: None,
            description: None,
            short_summary: None,
            working_dir: std::path::PathBuf::from("/tmp/canonical"),
            git_branch: None,
            status: SessionStatus::Running,
            project_id: None,
            pinned_at: None,
            testing_needed_at: None,
            rotation_disabled_at: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            cost_usd: None,
            duration_ms: None,
            num_turns: None,
            model: None,
            input_tokens: None,
            output_tokens: None,
            context_window: None,
            resolved_context_budget: None,
            usage_limit_hold_until: None,
            total_input_tokens: None,
            total_prompt_tokens: None,
            session_kind: SessionKind::Standard,
            total_output_tokens: None,
            total_cache_creation_tokens: None,
            total_cache_read_tokens: None,
            stop_reason: None,
            continued_from: None,
            context_usage_confidence: ContextUsageConfidence::Missing,
            daemon_input_tokens: None,
            daemon_output_tokens: None,
            handoff_filepath: None,
            active_task: None,
            group_id: None,
            tag: String::new(),
            tags: Vec::new(),
            pipeline_artifact: None,
            workflow_id: None,
            workflow_id_override: None,
            pending_question: None,
            pending_archive: false,
            rotation_depth: 0,
            retry_attempt: None,
            max_retries: None,
            effort: None,
            issue_identifier: None,
            issue_url: None,
            issue_tracker_id: None,
            scheduled_job_id: None,
            rating: None,
            harness_version_hash: None,
            test_passed: None,
            clippy_passed: None,
            turn_count: None,
            retry_count: None,
            approval_wait_ms: None,
            approval_started_at: None,
            work_time_ms: None,
            sandbox_kind: Some(SandboxKind::GitWorktree),
            sandbox_root: Some(std::path::PathBuf::from("/home/j/.rsi/sandboxes/abc")),
            sandbox_branch: Some("seed/abc123".to_string()),
            sandbox_cleanup_state: Some(SandboxCleanupState::Live),
            parent_id: None,
            lead_session_id: None,
            is_eval: false,
            capability_class: None,
            topology_node_id: None,
            topology_iteration: 0,
            provider_cli_version: None,
            provider_capabilities: Vec::new(),
            thinking_tokens: None,
            service_tier: None,
            cache_creation_1h_tokens: None,
            cache_creation_5m_tokens: None,
            permission_denial_count: None,
            subagent_stats_json: None,
            queued_turn_count: None,
            terminal_reason: None,
            provider_model_mismatch: None,
        };
        let json = serde_json::to_value(&session).unwrap();
        let deser: Session = serde_json::from_value(json).unwrap();
        assert_eq!(deser.sandbox_kind, Some(SandboxKind::GitWorktree));
        assert_eq!(
            deser.sandbox_root,
            Some(std::path::PathBuf::from("/home/j/.rsi/sandboxes/abc"))
        );
        assert_eq!(deser.sandbox_branch, Some("seed/abc123".to_string()));
        assert_eq!(deser.sandbox_cleanup_state, Some(SandboxCleanupState::Live));
    }

    /// Old-client JSON (no sandbox fields at all) deserializes into a Session
    /// where every sandbox field is `None` — backward-compat for pre-V39 payloads.
    #[test]
    fn session_serde_backcompat() {
        let json = serde_json::json!({
            "id": "550e8400-e29b-41d4-a716-446655440000",
            "provider": "Claude",
            "claude_session_id": null,
            "query": "legacy",
            "working_dir": "/tmp",
            "status": "Running",
            "created_at": "2026-01-31T00:00:00Z",
            "updated_at": "2026-01-31T00:00:00Z"
        });
        let session: Session = serde_json::from_value(json).unwrap();
        assert!(session.sandbox_kind.is_none());
        assert!(session.sandbox_root.is_none());
        assert!(session.sandbox_branch.is_none());
        assert!(session.sandbox_cleanup_state.is_none());
        assert!(session.capability_class.is_none());
    }

    #[test]
    fn pending_question_serde_roundtrips_multiselect_camel_case() {
        let question = PendingQuestion {
            questions: vec![QuestionItem {
                question: "Which checks should run?".to_string(),
                header: "Checks".to_string(),
                options: vec![
                    QuestionOption {
                        label: "tests".to_string(),
                        description: "Run cargo test".to_string(),
                    },
                    QuestionOption {
                        label: "clippy".to_string(),
                        description: "Run cargo clippy".to_string(),
                    },
                ],
                multi_select: true,
            }],
        };

        let json = serde_json::to_value(&question).unwrap();
        assert_eq!(json["questions"][0]["multiSelect"], true);
        assert!(json["questions"][0].get("multi_select").is_none());

        let reloaded: PendingQuestion = serde_json::from_value(json).unwrap();
        assert_eq!(reloaded, question);
    }

    // ─── RSI-010: CapabilityClass ───────────────────────────────────────────

    #[test]
    fn capability_class_serde_snake_case() {
        assert_eq!(
            serde_json::to_string(&CapabilityClass::Architect).unwrap(),
            "\"architect\""
        );
        assert_eq!(
            serde_json::to_string(&CapabilityClass::Implementer).unwrap(),
            "\"implementer\""
        );
        assert_eq!(
            serde_json::to_string(&CapabilityClass::LookupFast).unwrap(),
            "\"lookup_fast\""
        );
        for variant in [
            CapabilityClass::Architect,
            CapabilityClass::Implementer,
            CapabilityClass::LookupFast,
        ] {
            let json = serde_json::to_string(&variant).unwrap();
            let back: CapabilityClass = serde_json::from_str(&json).unwrap();
            assert_eq!(back, variant);
        }
    }

    #[test]
    fn capability_class_classify_opus_is_architect() {
        assert_eq!(
            CapabilityClass::classify("claude-opus-4-5"),
            Some(CapabilityClass::Architect)
        );
        assert_eq!(
            CapabilityClass::classify("claude-3-opus-20240229"),
            Some(CapabilityClass::Architect)
        );
    }

    #[test]
    fn capability_class_classify_sonnet_is_implementer() {
        assert_eq!(
            CapabilityClass::classify("claude-sonnet-5"),
            Some(CapabilityClass::Implementer)
        );
    }

    #[test]
    fn capability_class_classify_haiku_is_lookup_fast() {
        assert_eq!(
            CapabilityClass::classify("claude-haiku-4-5"),
            Some(CapabilityClass::LookupFast)
        );
        assert_eq!(
            CapabilityClass::classify("claude-3-5-haiku-20241022"),
            Some(CapabilityClass::LookupFast)
        );
    }

    #[test]
    fn capability_class_classify_openai() {
        assert_eq!(
            CapabilityClass::classify("gpt-6-astra"),
            Some(CapabilityClass::Architect)
        );
        assert_eq!(
            CapabilityClass::classify("gpt-6-sol"),
            Some(CapabilityClass::Architect)
        );
        assert_eq!(
            CapabilityClass::classify("gpt-6-luna"),
            Some(CapabilityClass::LookupFast)
        );
        assert_eq!(
            CapabilityClass::classify("gpt-5"),
            Some(CapabilityClass::Architect)
        );
        assert_eq!(
            CapabilityClass::classify("o1-preview"),
            Some(CapabilityClass::Architect)
        );
        assert_eq!(
            CapabilityClass::classify("gpt-4o"),
            Some(CapabilityClass::Implementer)
        );
    }

    #[test]
    fn gemini_builds_at_the_implementer_tier_9017() {
        for model in [
            "gemini-4-neon-xhigh",
            "Gemini-4-carbon-high",
            "google/gemini-4-carbon",
        ] {
            assert_eq!(
                CapabilityClass::classify(model),
                Some(CapabilityClass::Implementer)
            );
        }
    }

    #[test]
    fn every_granted_codex_point_release_has_a_tier_8579() {
        use CapabilityClass::{Architect, Implementer, LookupFast};
        for (model, tier) in [
            ("gpt-6.2-sol", Architect),
            ("gpt-6.2-astra", Architect),
            ("gpt-6.3-astra", Architect),
            ("gpt-6.1-sol", Architect),
            ("gpt-6.1-terra", Implementer),
            ("gpt-6-luna", LookupFast),
            ("gpt-6.2-luna", LookupFast),
            ("gpt-6-astra-preview", Architect),
            ("openai/GPT-6.2-Sol", Architect),
        ] {
            assert_eq!(CapabilityClass::classify(model), Some(tier), "{model}");
        }
        assert_eq!(CapabilityClass::classify("gpt-6.2-nova"), None);
    }

    #[test]
    fn capability_class_classify_unknown_is_none() {
        assert_eq!(CapabilityClass::classify("llama-3-70b"), None);
        assert_eq!(CapabilityClass::classify(""), None);
    }

    #[test]
    fn capability_class_classify_case_insensitive_and_namespaced() {
        assert_eq!(
            CapabilityClass::classify("Claude-Opus-4-5"),
            Some(CapabilityClass::Architect)
        );
        assert_eq!(
            CapabilityClass::classify("anthropic/claude-haiku-4-5"),
            Some(CapabilityClass::LookupFast)
        );
    }

    /// V46-era JSON (no topology fields) deserializes with default values for
    /// the new P1.7 fields: `topology_node_id = None`, `topology_iteration = 0`.
    #[test]
    fn session_serde_topology_backcompat_defaults() {
        let json = serde_json::json!({
            "id": "550e8400-e29b-41d4-a716-446655440001",
            "provider": "Claude",
            "claude_session_id": null,
            "query": "legacy",
            "working_dir": "/tmp",
            "status": "Running",
            "created_at": "2026-01-31T00:00:00Z",
            "updated_at": "2026-01-31T00:00:00Z"
        });
        let session: Session = serde_json::from_value(json).unwrap();
        assert_eq!(
            session.topology_node_id, None,
            "V46-era JSON must default topology_node_id to None"
        );
        assert_eq!(
            session.topology_iteration, 0,
            "V46-era JSON must default topology_iteration to 0"
        );
    }

    /// Session with topology binding round-trips cleanly through JSON.
    #[test]
    fn session_serde_topology_roundtrip() {
        let json = serde_json::json!({
            "id": "550e8400-e29b-41d4-a716-446655440002",
            "provider": "Claude",
            "claude_session_id": null,
            "query": "bound session",
            "working_dir": "/tmp",
            "status": "Running",
            "created_at": "2026-01-31T00:00:00Z",
            "updated_at": "2026-01-31T00:00:00Z",
            "topology_node_id": "plan_v1",
            "topology_iteration": 3
        });
        let session: Session = serde_json::from_value(json).unwrap();
        assert_eq!(
            session.topology_node_id,
            Some("plan_v1".to_string()),
            "topology_node_id must round-trip"
        );
        assert_eq!(
            session.topology_iteration, 3,
            "topology_iteration must round-trip"
        );

        // Serialize back and re-read.
        let reserialized = serde_json::to_value(&session).unwrap();
        let reloaded: Session = serde_json::from_value(reserialized).unwrap();
        assert_eq!(reloaded.topology_node_id, Some("plan_v1".to_string()));
        assert_eq!(reloaded.topology_iteration, 3);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn issue_actor_kind_exact_strings_round_trip_including_manager() {
        for (kind, value) in [
            (IssueActorKindV1::Operator, "operator"),
            (IssueActorKindV1::Session, "session"),
            (IssueActorKindV1::System, "system"),
            (IssueActorKindV1::Manager, "manager"),
        ] {
            assert_eq!(kind.as_str(), value);
            assert_eq!(IssueActorKindV1::parse(value), Ok(kind));
            assert_eq!(
                serde_json::to_value(kind).unwrap(),
                serde_json::json!(value)
            );
            assert_eq!(
                serde_json::from_value::<IssueActorKindV1>(serde_json::json!(value)).unwrap(),
                kind
            );
        }
        assert!(IssueActorKindV1::parse("Manager").is_err());
        assert!(serde_json::from_value::<IssueActorKindV1>(serde_json::json!("lead")).is_err());
    }

    #[test]
    fn d04_source_finding_ref_canonical_grammar_and_serde() -> Result<(), String> {
        let value = format!("finding:v1:sha256:{}:F-D04-001", "a".repeat(64));
        let reference = IssueSourceFindingRef::parse(value.clone())?;
        assert_eq!(reference.as_str(), value);
        assert_eq!(reference.stable_id(), "F-D04-001");
        assert_eq!(
            reference.artifact_digest().as_str(),
            format!("sha256:{}", "a".repeat(64))
        );
        assert_eq!(
            serde_json::to_string(&reference).map_err(|error| error.to_string())?,
            format!("\"{value}\"")
        );
        assert!(IssueSourceFindingRef::parse(value.replace("F-D04-001", "bad space")).is_err());
        assert!(IssueSourceFindingRef::parse(value.replacen('a', "A", 1)).is_err());
        Ok(())
    }

    #[test]
    fn issue_status_transition_matrix_is_exhaustive() {
        use IssueStatus::{Cancelled, Closed, InProgress, Open};
        let statuses = [Open, InProgress, Closed, Cancelled];
        let expected = [
            [false, true, true, true],
            [true, false, true, true],
            [true, false, false, false],
            [true, false, false, false],
        ];
        for (source_index, source) in statuses.into_iter().enumerate() {
            for (target_index, target) in statuses.into_iter().enumerate() {
                let result = validate_agent_issue_status_transition(source, target);
                assert_eq!(
                    result.is_ok(),
                    expected[source_index][target_index],
                    "unexpected Issue transition decision for {source:?}->{target:?}"
                );
                if source == target {
                    assert_eq!(result, Err(IssueStatusTransitionErrorV1::NoSemanticChange));
                } else if !expected[source_index][target_index] {
                    assert_eq!(result, Err(IssueStatusTransitionErrorV1::InvalidTransition));
                }
            }
        }
    }

    #[test]
    fn persisted_json_and_digest_encoding_are_stable() -> Result<(), String> {
        let value = serde_json::json!({"z": [3, 2, 1], "a": {"y": 2, "x": 1}});
        assert_eq!(
            canonical_json_bounded(&value)?,
            r#"{"a":{"x":1,"y":2},"z":[3,2,1]}"#
        );
        assert_eq!(
            domain_separated_sha256("", b"abc"),
            "sha256:609f6e36d2405585188d5cfd761f407c7cc46a7d3f314c88270469dde315fcd1"
        );
        Ok(())
    }

    #[test]
    fn issue_semantic_request_is_typed_canonical_and_fingerprint_stable() -> Result<(), String> {
        let issue_id = Uuid::new_v4();
        let request = IssueSemanticRequestV1::new(IssueSemanticOperationV1::ContentUpdated {
            issue_id,
            expected_row_version: 7,
            patch: IssueContentPatchV1 {
                body: Some("complete semantic body".to_string()),
                clear_priority: true,
                ..IssueContentPatchV1::default()
            },
        });
        let canonical = request.canonical_json()?;
        assert_eq!(request.fingerprint()?, request.fingerprint()?);
        let decoded: IssueSemanticRequestV1 =
            serde_json::from_str(&canonical).map_err(|error| error.to_string())?;
        assert_eq!(decoded, request);
        assert_eq!(decoded.canonical_json()?, canonical);
        assert_eq!(
            request.operation.event_operation(),
            IssueEventOperationV1::ContentUpdated
        );

        let reordered = serde_json::json!({
            "patch": {"clear_priority":true,"body":"complete semantic body"},
            "expected_row_version": 7,
            "issue_id": issue_id,
            "operation": "content_updated",
            "domain": ISSUE_SEMANTIC_REQUEST_DOMAIN_V1,
        });
        let reordered: IssueSemanticRequestV1 =
            serde_json::from_value(reordered).map_err(|error| error.to_string())?;
        assert_eq!(reordered.canonical_json()?, canonical);

        for malformed in [
            serde_json::json!({
                "domain": "rsi.issue.request/v2", "operation": "archived",
                "issue_id": issue_id, "expected_row_version": 1
            }),
            serde_json::json!({
                "domain": ISSUE_SEMANTIC_REQUEST_DOMAIN_V1, "operation": "archived",
                "issue_id": Uuid::nil(), "expected_row_version": 1
            }),
            serde_json::json!({
                "domain": ISSUE_SEMANTIC_REQUEST_DOMAIN_V1, "operation": "archived",
                "issue_id": issue_id, "expected_row_version": 0
            }),
            serde_json::json!({
                "domain": ISSUE_SEMANTIC_REQUEST_DOMAIN_V1, "operation": "archived",
                "issue_id": issue_id, "expected_row_version": 1, "actor_session_id": Uuid::new_v4()
            }),
        ] {
            let parsed = serde_json::from_value::<IssueSemanticRequestV1>(malformed);
            assert!(parsed.is_err() || parsed.unwrap().validate().is_err());
        }
        Ok(())
    }

    #[test]
    fn sandbox_custody_v1_wire_is_closed_and_versioned() {
        let error = SandboxCustodyErrorV1 {
            version: 1,
            code: SandboxCustodyErrorCodeV1::OwnershipConflict,
            session_id: Some(Uuid::nil()),
            transition: SandboxCustodyTransitionV1::Rotation,
            retryable: false,
            recovery: SandboxCustodyRecoveryV1::InspectStatus,
        };
        let value = serde_json::to_value(&error).unwrap();
        assert_eq!(value["code"], "ownership_conflict");
        let reclaim = SandboxCustodyErrorCodeV1::ReclaimPrepared;
        assert_eq!(reclaim.as_str(), "reclaim_prepared");
        assert_eq!(
            serde_json::from_str::<SandboxCustodyErrorCodeV1>("\"reclaim_prepared\"").unwrap(),
            reclaim
        );
        assert!(
            serde_json::from_value::<SandboxCustodyErrorCodeV1>(serde_json::json!(
                "unbounded_error"
            ))
            .is_err()
        );
    }
}

/// V99 (P1-A / P1-C): the new `Session` / `TurnMetric` fields must be
/// backward-compatible on the wire. Every one carries `#[serde(default)]`, so
/// a payload serialized before this change — by an older daemon or an older
/// TUI in a version-skewed pair — must still deserialize.
#[cfg(test)]
mod v99_field_serde_tests {
    use super::*;

    /// A pre-V99 `Session` payload has none of the new keys. It must decode
    /// without error, with the new fields at their defaults.
    #[test]
    fn pre_v99_session_payload_still_deserializes() {
        let payload = serde_json::json!({
            "id": "0f3a1c2e-4b5d-4e6f-8091-a2b3c4d5e6f7",
            "status": "Running",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "query": "hello",
            "working_dir": "/tmp/test",
            "claude_session_id": serde_json::Value::Null,
        });

        let session: Session =
            serde_json::from_value(payload).expect("a pre-V99 payload must still decode");

        assert_eq!(session.provider_cli_version, None);
        assert!(session.provider_capabilities.is_empty());
        assert_eq!(session.thinking_tokens, None);
        assert_eq!(session.service_tier, None);
        assert_eq!(session.cache_creation_1h_tokens, None);
        assert_eq!(session.cache_creation_5m_tokens, None);
        assert_eq!(session.permission_denial_count, None);
        assert_eq!(session.subagent_stats_json, None);
        assert_eq!(session.queued_turn_count, None);
        assert_eq!(session.terminal_reason, None);
        // And the pre-existing fields still mean what they meant.
        assert_eq!(session.query, "hello");
        assert_eq!(session.status, SessionStatus::Running);
    }

    /// A payload WITH the new keys round-trips their values intact.
    #[test]
    fn v99_session_fields_round_trip_when_present() {
        let mut session: Session = serde_json::from_value(serde_json::json!({
            "id": "0f3a1c2e-4b5d-4e6f-8091-a2b3c4d5e6f7",
            "status": "Completed",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "query": "hello",
            "working_dir": "/tmp/test",
            "claude_session_id": serde_json::Value::Null,
        }))
        .expect("base payload decodes");

        session.provider_cli_version = Some("2.1.259".to_string());
        session.provider_capabilities = vec![
            "interrupt_receipt_v1".to_string(),
            "msg_lifecycle_v1".to_string(),
        ];
        session.thinking_tokens = Some(640);
        session.service_tier = Some("standard".to_string());
        session.cache_creation_1h_tokens = Some(7411);
        session.cache_creation_5m_tokens = Some(0);
        session.permission_denial_count = Some(2);
        session.subagent_stats_json = Some(r#"{"spawned":0}"#.to_string());
        session.queued_turn_count = Some(3);
        session.terminal_reason = Some("completed".to_string());

        let encoded = serde_json::to_value(&session).expect("session serializes");
        let decoded: Session = serde_json::from_value(encoded).expect("session round-trips");

        assert_eq!(decoded.provider_cli_version.as_deref(), Some("2.1.259"));
        assert_eq!(
            decoded.provider_capabilities,
            vec![
                "interrupt_receipt_v1".to_string(),
                "msg_lifecycle_v1".to_string()
            ]
        );
        assert_eq!(decoded.thinking_tokens, Some(640));
        assert_eq!(decoded.service_tier.as_deref(), Some("standard"));
        assert_eq!(decoded.cache_creation_1h_tokens, Some(7411));
        assert_eq!(decoded.cache_creation_5m_tokens, Some(0));
        assert_eq!(decoded.permission_denial_count, Some(2));
        assert_eq!(
            decoded.subagent_stats_json.as_deref(),
            Some(r#"{"spawned":0}"#)
        );
        assert_eq!(decoded.queued_turn_count, Some(3));
        assert_eq!(decoded.terminal_reason.as_deref(), Some("completed"));
    }

    #[test]
    fn pre_v99_turn_metric_payload_still_deserializes() {
        let payload = serde_json::json!({
            "id": 1,
            "session_id": "0f3a1c2e-4b5d-4e6f-8091-a2b3c4d5e6f7",
            "turn_number": 1,
            "input_tokens": 100,
            "cache_creation_tokens": 200,
            "cache_read_tokens": 300,
            "output_tokens": 50,
            "stop_reason": serde_json::Value::Null,
            "tools_used": serde_json::Value::Null,
            "tool_count": 0,
            "created_at": "2026-01-01T00:00:00Z",
        });

        let metric: TurnMetric =
            serde_json::from_value(payload).expect("a pre-V99 payload must still decode");

        assert_eq!(metric.thinking_tokens, 0);
        assert_eq!(metric.cache_creation_1h_tokens, 0);
        assert_eq!(metric.cache_creation_5m_tokens, 0);
        assert_eq!(metric.service_tier, None);
        // Pre-existing counters unchanged.
        assert_eq!(metric.input_tokens, 100);
        assert_eq!(metric.cache_creation_tokens, 200);
        assert_eq!(metric.output_tokens, 50);
    }

    #[test]
    fn v99_turn_metric_fields_round_trip_when_present() {
        let payload = serde_json::json!({
            "id": 1,
            "session_id": "0f3a1c2e-4b5d-4e6f-8091-a2b3c4d5e6f7",
            "turn_number": 1,
            "input_tokens": 100,
            "cache_creation_tokens": 200,
            "cache_read_tokens": 300,
            "output_tokens": 50,
            "stop_reason": serde_json::Value::Null,
            "tools_used": serde_json::Value::Null,
            "tool_count": 0,
            "created_at": "2026-01-01T00:00:00Z",
            "thinking_tokens": 640,
            "cache_creation_1h_tokens": 7411,
            "cache_creation_5m_tokens": 0,
            "service_tier": "standard",
        });

        let metric: TurnMetric = serde_json::from_value(payload).expect("payload decodes");
        assert_eq!(metric.thinking_tokens, 640);
        assert_eq!(metric.cache_creation_1h_tokens, 7411);
        assert_eq!(metric.cache_creation_5m_tokens, 0);
        assert_eq!(metric.service_tier.as_deref(), Some("standard"));
    }
}

/// V99 (P1-B): `HealthStatusResponse.rate_limits` is additive and defaulted,
/// so a version-skewed daemon that does not send it still decodes.
#[cfg(test)]
mod v99_rate_limit_rpc_tests {
    use crate::rpc::{HealthStatusResponse, ProviderRateLimitSnapshot, ProviderRateLimitWindow};
    use crate::types::SessionProvider;

    #[test]
    fn health_status_without_rate_limits_decodes_to_an_empty_list() {
        let payload = serde_json::json!({
            "persistence_queue_depth": 0,
            "persistence_queue_capacity": 1024,
            "last_command_duration_ms": 0,
            "project_cache_size": 0,
        });
        let response: HealthStatusResponse =
            serde_json::from_value(payload).expect("older daemon payload must decode");
        assert!(
            response.rate_limits.is_empty(),
            "an absent field means no observation, not an error"
        );
    }

    #[test]
    fn peak_window_picks_the_most_consumed_window() {
        // The status bar has room for one window; it must be the one that
        // throttles first.
        let snapshot = ProviderRateLimitSnapshot {
            provider: SessionProvider::Claude,
            status: None,
            rate_limit_type: None,
            overage_status: None,
            is_using_overage: false,
            observed_at: chrono::Utc::now(),
            windows: vec![
                ProviderRateLimitWindow {
                    window_key: "seven_day".to_string(),
                    utilization: 0.05,
                    resets_at_epoch: None,
                },
                ProviderRateLimitWindow {
                    window_key: "five_hour".to_string(),
                    utilization: 0.82,
                    resets_at_epoch: None,
                },
            ],
            stale_reason: None,
        };
        let peak = snapshot.peak_window().expect("a peak exists");
        assert_eq!(peak.window_key, "five_hour");
        assert_eq!(peak.utilization, 0.82);
    }

    #[test]
    fn peak_window_of_an_empty_snapshot_is_none() {
        let snapshot = ProviderRateLimitSnapshot {
            provider: SessionProvider::Claude,
            status: None,
            rate_limit_type: None,
            overage_status: None,
            is_using_overage: false,
            observed_at: chrono::Utc::now(),
            windows: Vec::new(),
            stale_reason: None,
        };
        assert!(snapshot.peak_window().is_none());
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsultState {
    Pending,
    Unspent,
    Unknown,
    Failed,
    Completed,
}

impl ConsultState {
    pub fn from_ledger(value: &str) -> Option<Self> {
        Some(match value {
            "reserved" | "sending" => Self::Pending,
            "unspent" => Self::Unspent,
            "unknown" => Self::Unknown,
            "failed" => Self::Failed,
            "completed" => Self::Completed,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Unspent => "unspent",
            Self::Unknown => "unknown",
            Self::Failed => "failed",
            Self::Completed => "completed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsultNote {
    pub consult_id: Uuid,
    pub state: ConsultState,
    pub model: String,
    pub settled_at: String,
    pub cost_micro_usd: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsultResult {
    pub consult_id: Uuid,
    pub state: ConsultState,
    pub model: String,
    pub source_head: String,
    pub diff_base: Option<String>,
    pub cap_reserved_micro_usd: u64,
    pub cost_micro_usd: Option<u64>,
    pub settled_at: Option<String>,
    pub reconciled_at: Option<String>,
    pub refusal: Option<String>,
    pub answer: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetConsultResultRequest {
    pub consult_id: Uuid,
}

impl GetConsultResultRequest {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.consult_id.is_nil() {
            return Err("consult_invalid_request");
        }
        Ok(())
    }
}
