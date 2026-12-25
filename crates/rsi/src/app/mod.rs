//! TUI application state.

mod agent_projects;
pub(crate) mod attention;
pub(crate) mod bootstrap;
mod cache;
pub mod daemon_recovery;
mod handoff;
mod hierarchy_effect;
mod issue_board;
pub(crate) mod issues;
mod jumplist;
mod layout;
pub(crate) mod manager_roster;
mod model_discovery;
pub use model_discovery::ModelDiscoveryNotice;
pub(crate) use model_discovery::{discover_model_rows_or_builtin, discover_models_or_builtin};
mod models;
pub(crate) use models::harness_route_ladder;
mod navigation;
mod notifications;
mod polling;
mod projects;
mod search;
mod session_actions;
mod session_jump;
mod sessions;
mod state;
pub(crate) mod todo;
mod unsent_continue_keys;

pub(crate) use handoff::{DocregOperationContext, DocregOperationResult, PendingDocregOperation};
pub(crate) use navigation::SidebarFold;
pub(crate) use notifications::NoticeBeingRead;
pub(crate) use session_actions::{
    InteractiveLaunchOrigin, InteractiveLaunchResult, LaunchOptions, LaunchPlacement,
    PendingInteractiveLaunch, STARTUP_RECOVERY_PRESERVED_LINE, turn_attempt_uncertain_line,
};

#[cfg(test)]
mod tests;

#[cfg(test)]
mod navigation_delay_test;

#[cfg(test)]
mod interrupt_reply_tests;

#[cfg(test)]
mod queued_message_tests;

#[cfg(test)]
mod reconnect_tests;

#[cfg(test)]
mod session_edit_wire_tests;

#[cfg(test)]
mod stub_daemon_tests;

#[cfg(test)]
mod uncertain_attempt_tests;

#[cfg(test)]
pub(crate) mod app_test_helpers;

use crate::client::DaemonClient;
use crate::keybindings::{LcKeyManager, build_key_manager};
use crate::profiling::CacheCounters;
use crate::settings::UserSettings;
use crate::state::{DevState, PersistedState};
use crate::types::{
    GraphDraft, InputMode, OverlayState, Pane, PaneId, SearchTarget, SessionState, SplitNode, Tab,
};
use crate::ui::theme;
use rsi_common::rpc::ProviderRateLimitSnapshot;
use rsi_common::types::{Session, SessionProvider};
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use uuid::Uuid;

/// Maximum walk depth for `App::effective_topology` traversal.
/// Mirrors `rsid::session::hierarchy_ops::MAX_HIERARCHY_DEPTH = 16`
/// without cross-crate import (TUI cannot import from `rsid`).
/// Distinct from `MAX_HIER_DEPTH` (mini-DAG render cap) and
/// `MAX_SPAWN_DEPTH` (daemon spawn policy).
pub(crate) const MAX_HIERARCHY_DEPTH: u32 = 16;

pub use rsi_tui_base::types::SortOrder;

pub use rsi_tui_base::model_catalog::*;

const PIONEER_RETIRED_AUTO_MODEL: &str = "pioneer/auto";

/// Maximum number of conversations fetched per RPC batch.
pub(crate) const CONVERSATION_BATCH_SIZE: usize = 4;

/// Describes how fetched events should be applied to session state.
#[derive(Debug, Clone, Copy)]
pub(super) enum EventApplyMode {
    Replace,
    Append,
}

/// Result envelope for an on-demand conversation fetch dispatched on
/// focus change (RSI hierarchy nav latency refactor: Option A).
///
/// The `since_sequence` captures `state.last_sequence` at the moment of
/// dispatch so the receiver picks the matching `EventApplyMode` (Replace
/// if None, Append if Some) without re-reading state, which may have
/// raced between dispatch and result delivery.
///
/// `events` carries either the fetched payload or a stringified error.
/// On error the inflight set is cleared but no state mutation happens --
/// the next periodic poll cycle retries.
#[derive(Debug)]
pub struct FocusFetchResult {
    pub session_id: Uuid,
    pub since_sequence: Option<i32>,
    pub events: Result<Vec<rsi_common::types::ConversationEvent>, String>,
}

/// One bounded fallback-poll result. The task owns its short-lived client and
/// returns only data/error classification; the event-loop task mutates App.
#[derive(Debug)]
pub struct ConversationPollResult {
    /// Bootstrap/connection attempt that owned this request. Results from an
    /// earlier transport generation must not replace a newer snapshot.
    pub attempt: u64,
    /// Monotonic owner generation for the exact task that produced this
    /// result. A queued older completion cannot settle a newer task.
    pub generation: u64,
    pub batches:
        Result<Vec<(Uuid, Option<i32>, Vec<rsi_common::types::ConversationEvent>)>, String>,
    pub batch_unsupported: bool,
    pub connection_lost: bool,
    pub timed_out: bool,
}

/// Completion from an owned, bounded `/resume_handoff` launch dispatch.
/// The event-loop task owns deduplication; the task only performs socket I/O.
pub struct AutoResumeHandoffResult {
    pub generation: u64,
    pub source_session_id: Uuid,
    pub accepted: Result<Uuid, String>,
    pub model_warning: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct DocregCommandOccurrence {
    pub command: String,
    pub ordinal: usize,
}

#[derive(Debug, Default)]
struct DocregLaunchProgress {
    accepted: HashSet<DocregCommandOccurrence>,
    restore_required: bool,
}

use rsi_common::docreg_commands::assistant_docregblock_commands as conversation_docregblock_contents;

/// Result envelope for a model segments fetch triggered by navigation to a SessionDetail.
/// Contains the fetched segments or an error, keyed by session_id.
#[derive(Debug)]
pub struct ModelSegmentsFetchResult {
    pub session_id: Uuid,
    pub segments: Result<Vec<rsi_common::types::ModelSegment>, String>,
}

/// Dependency key for the navigation-scoped fetch effect (the React
/// `useEffect(deps=[active_node])` analogue used by
/// `App::run_navigation_effect_if_changed`).
///
/// - `Root`         → no descent (the top-level Group/Standard list)
/// - `Container(id)` → descended into the Group/Epic identified by `id`
/// - `Leaf(id)`      → a leaf-detail pane is focused (Story/Standard/...)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum NavigationEffectNode {
    Root,
    Container(Uuid),
    Leaf(Uuid),
}

/// Result envelope for a targeted `ListSessionChildren` dispatched by the
/// navigation hierarchy-fetch effect. Mirrors `FocusFetchResult` semantics:
/// `parent_id` keys the inflight set and `Result` carries either the
/// fetched sessions or a stringified error.
#[derive(Debug)]
pub struct HierarchyFetchResult {
    pub parent_id: Option<Uuid>,
    pub sessions: Result<Vec<Session>, String>,
    /// Set when the failure was the daemon's transport, not an answer or a
    /// slow read: the error text that starts the reconnect (#1380).
    pub transport_lost: Option<String>,
}

#[derive(Debug)]
pub struct SettingsModelDiscoveryResult {
    pub item_idx: usize,
    pub provider: SessionProvider,
    pub custom_provider_index: Option<usize>,
    pub models: Vec<(String, String)>,
    /// Set when the read failed and `models` is the built-in list.
    pub notice: Option<ModelDiscoveryNotice>,
}

pub(crate) struct ClassifierConfigResult {
    pub generation: u64,
    pub model_id: String,
    pub provider: SessionProvider,
    pub custom_provider_id: Option<uuid::Uuid>,
    pub accepted: Result<(), String>,
}

pub(crate) struct PendingClassifierConfig {
    pub generation: u64,
    pub model_id: String,
    pub provider: SessionProvider,
    pub custom_provider_id: Option<uuid::Uuid>,
    pub restore_dropdown: crate::types::ModelDropdownState,
}

#[derive(Debug)]
pub struct ModelDiscoveryResult {
    pub provider: SessionProvider,
    pub models: Vec<(String, String)>,
    pub effort_capabilities: Vec<rsi_common::model_utils::ModelEffortCapabilities>,
    /// Set when the read failed (`models` is then the built-in list) or the
    /// daemon marked its answer degraded.
    pub notice: Option<ModelDiscoveryNotice>,
}

#[derive(Debug, Default, Clone)]
pub struct AppMetrics {
    pub last_render_ms: Option<f64>,
    pub last_poll_ms: Option<f64>,
    pub last_cache_hit_rate: Option<f64>,
}

impl AppMetrics {
    pub fn record_render(&mut self, elapsed: Duration, counters: CacheCounters) {
        self.last_render_ms = Some(elapsed.as_secs_f64() * 1000.0);
        let total = counters.total();
        self.last_cache_hit_rate = if total > 0 {
            Some(counters.hits as f64 / total as f64)
        } else {
            None
        };
    }
}

/// Navigation direction for focus movement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavDirection {
    Left,
    Right,
    Up,
    Down,
}

/// Top-level application state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalRequest {
    Lazygit(std::path::PathBuf),
    Btop,
    Pager(std::path::PathBuf),
}

pub struct App {
    /// Daemon connection
    pub client: DaemonClient,
    /// Connection and capability state (connected flag, batch-fetch support).
    pub poll: crate::poll_controller::PollController,
    /// Typed startup/reconnect coordinator and process-local storage freshness.
    pub(crate) bootstrap: bootstrap::BootstrapCoordinator,
    /// Launch-time terminal color capability; stable for editor assessments.
    pub terminal_color_capability: crate::ui::theme_roles::TerminalColorCapability,

    /// Sessions indexed by ID, with ordered list of IDs
    pub sessions: HashMap<Uuid, SessionState>,
    pub session_order: Vec<Uuid>,
    /// Persisted operator pause markers read separately from Session snapshots.
    pub operator_pauses: HashMap<Uuid, crate::client::OperatorPauseLevel>,
    /// Age/setter/held-succession detail behind `operator_pauses` (#1541).
    pub operator_pause_info: HashMap<Uuid, crate::client::OperatorPauseInfo>,
    /// Pending `<Space>hc` confirmation (session, when).
    pub(crate) clear_pause_confirmation: Option<(Uuid, std::time::Instant)>,
    pub operator_messages: HashMap<Uuid, Vec<crate::client::OperatorMessageView>>,
    /// #5795: the idempotency key of a queued-message draft whose send failed,
    /// per session with the SHA-256 of its exact text. Resending the same
    /// draft reuses the key, so a first attempt the daemon did apply is never
    /// delivered twice. Kept in the state file too, with the continue keys.
    pub(crate) unsent_queue_keys: HashMap<Uuid, crate::state::unconfirmed_sends::UnconfirmedSend>,
    /// #5801: the key of each `ContinueSession` whose outcome is unknown, per
    /// session. It lives here, not in the client, because a reconnect replaces
    /// the client.
    pub(crate) unsent_continue_keys: unsent_continue_keys::UnsentContinueKeys,
    pub(crate) interrupt_now_confirmation: Option<(Uuid, std::time::Instant)>,
    /// #1176: the pending `:rotation-abandon` confirmation (session, target, when).
    pub(crate) abandon_rotation_confirmation: Option<(Uuid, Option<String>, std::time::Instant)>,

    /// Index from `parent_id` -> ordered list of direct children. Key `None`
    /// means top-level sessions (no parent); key `Some(uuid)` means children
    /// of that container. Order within each bucket matches `session_order`.
    ///
    /// Rebuilt by `rebuild_children_index()` at the end of `sort_sessions`
    /// and at the top of `recalculate_filtered_order`, so any push-handler
    /// path that mutates session_order / parent_id without calling sort
    /// still sees a consistent index when the filter pipeline runs. The
    /// index is a derived view -- never mutated incrementally.
    pub children_by_parent: HashMap<Option<Uuid>, Vec<Uuid>>,

    /// Workflow status cache indexed by workflow ID.
    pub workflows: HashMap<Uuid, rsi_common::types::Workflow>,
    /// History filter the Scheduled Jobs view last loaded with, so returning
    /// from the schedule form restores it (#954 B).
    pub schedule_include_history: bool,
    /// Held scheduled wakes by job id, refreshed when the schedule browser opens (#794 S3).
    pub schedule_holds:
        std::collections::HashMap<uuid::Uuid, rsi_common::child_autonomy::ScheduledJobHoldV1>,
    /// Graph editor drafts keyed by primary draft identity.
    pub graph_drafts: HashMap<Uuid, GraphDraft>,
    /// Most recently active graph draft. Reopened by `gv` until an explicit open/clone flow exists.
    pub active_graph_draft_id: Option<Uuid>,
    /// Active and recent workflow execution snapshots keyed by execution ID.
    pub graph_executions: HashMap<Uuid, rsi_common::types::WorkflowExecutionSnapshot>,

    /// Tab/split layout
    pub tabs: Vec<Tab>,
    pub active_tab: usize,
    pub next_pane_id: u64,

    /// UI state
    pub input_mode: InputMode,
    pub quit: bool,
    /// Dirty flag: when true, the next render tick will redraw the terminal.
    /// Set by any state mutation; cleared after each draw.
    pub needs_redraw: bool,
    /// When true, the main loop should kick off background model discovery.
    pub needs_model_refresh: bool,
    /// Model/effort switches the operator queued from session detail that the
    /// daemon has not applied yet (Issue #681). The status line shows the
    /// queued tuple until the session's effective model and effort match it.
    pub pending_model_switches: HashMap<Uuid, rsi_common::rpc::PendingSessionModelUpdate>,
    /// Optional one-shot provider target for prompt-local model discovery.
    pub model_refresh_provider: Option<SessionProvider>,
    /// Receiver for background model discovery results.
    pub model_discovery_rx: Option<tokio::sync::oneshot::Receiver<ModelDiscoveryResult>>,
    /// Receiver for Agent Actors row-specific provider discovery results.
    pub settings_model_discovery_rx:
        Option<tokio::sync::oneshot::Receiver<SettingsModelDiscoveryResult>>,
    /// When true, the main loop should kick off background local (Ollama) model discovery.
    pub needs_local_model_refresh: bool,
    /// Receiver for background local model discovery results.
    pub local_model_discovery_rx: Option<
        tokio::sync::oneshot::Receiver<(Vec<(String, String)>, Option<ModelDiscoveryNotice>)>,
    >,
    /// Set by the renderer when a loading bar is painted; keeps redraws
    /// flowing at ~30 fps so the animation stays smooth.
    pub has_loading_bar: bool,
    /// Set by the renderer when a formulation animation is active; keeps
    /// redraws flowing at ~30 fps during the ~200 ms grow animation.
    pub has_formulation_animation: bool,
    /// Whether HUD rails are currently rendered (used for status bar fallback).
    pub hud_rails_visible: bool,
    /// When true, all actions (navigation, fold, search, lifecycle, etc.)
    /// operate on the session list clone within the session detail view
    /// instead of the detail content. Toggled by Backspace. Implemented via
    /// `interaction_pane_id()` which transparently proxies `focused_pane()`
    /// to the SessionList pane.
    pub detail_list_focused: bool,

    /// When set, the event loop will suspend the TUI and run an external program.
    pub pending_external: Option<ExternalRequest>,
    /// #6018: the to-do whose commands the operator asked to run (set only by
    /// the run key); the event loop runs it with the terminal suspended.
    pub pending_todo_run: Option<rsi_common::operator_todos::OperatorTodoV1>,
    /// Manual opening is deferred until event dispatch returns.
    pub pending_manual: Option<crate::manual::open::ManualMode>,

    /// #1406: when the last paste finished, compared only for paste events no key release separates.
    pub last_paste_instant: std::time::Instant,

    /// #1406: a Ctrl-V press was taken and its V key release has not arrived yet.
    pub(crate) paste_awaiting_release: bool,

    /// #1406: every paste reads the clipboard through this, so a test never reads the operator's.
    pub(crate) clipboard_reader: fn(&std::path::Path) -> crate::clipboard::ClipboardContent,

    /// Active prompt processor, built from `settings.prompt_processor` at startup.
    /// `None` means disabled or misconfigured.
    pub prompt_processor: Option<Box<dyn crate::prompt_processor::PromptProcessor>>,

    /// Oneshot receiver for an in-flight prompt compilation task.
    /// Carries the overlay surface id so results are routed to the right popup.
    pub prompt_compile_rx: Option<(
        uuid::Uuid,
        String,
        tokio::sync::oneshot::Receiver<Result<crate::prompt_processor::CompileResult, String>>,
    )>,

    /// Oneshot receiver for an in-progress input-bar prompt compilation.
    /// Carries the session_id and original input so the result is delivered to the right bar.
    pub input_bar_compile_rx: Option<(
        uuid::Uuid,
        String,
        tokio::sync::oneshot::Receiver<Result<crate::prompt_processor::CompileResult, String>>,
    )>,

    /// Oneshot receiver for an in-flight AI command transformation.
    /// Carries the source provenance so the result lands on the correct InputSurface.
    pub ai_command_rx: Option<(
        crate::types::AiAssistantSource,
        tokio::sync::oneshot::Receiver<Result<String, String>>,
    )>,

    /// Oneshot receiver for an in-flight AI chat response.
    pub ai_chat_rx: Option<tokio::sync::oneshot::Receiver<Result<String, String>>>,

    /// Input buffers
    pub input_buffer: String,
    pub command_buffer: String,

    /// Active search query (used in Search input mode)
    pub search_query: String,
    /// What the current search is targeting
    pub search_target: SearchTarget,
    /// For session detail: event indices of matches
    pub search_matches: Vec<usize>,
    /// Current match index for n/N navigation
    pub search_match_cursor: usize,

    /// Last-known render/poll metrics (SEED_PROFILE only).
    pub metrics: AppMetrics,

    /// Draw counts by dirty reason (#332); always on, bounded, no payloads.
    pub draw_stats: crate::draw_stats::DrawStats,

    // --- Notification System ---
    /// Active notifications (newest at back). TTL-expired entries pruned each render frame.
    pub notifications: std::collections::VecDeque<crate::types::Notification>,
    /// Monotonic ID counter for notifications.
    pub next_notification_id: u64,
    /// The screen the last render tick saw, and the first notification id that
    /// tick had not seen: a notice older than that belongs to the screen the
    /// operator left (#1380).
    pub(crate) notice_screen: Option<notifications::ScreenKey>,
    pub(crate) notice_floor: u64,
    /// The notice the notification list last drew on more than one row, set
    /// by that draw: the queue does not know the list's width (#1380).
    pub(crate) notice_being_read: Option<notifications::NoticeBeingRead>,
    /// The cells the top bar's last draw had for a one-line notice; a wider
    /// one was cut there. Written by that draw alone (`ui::render_top_chrome`,
    /// which holds the App immutably) and read by the queue alone
    /// (`push_notification`), which computes no layout. `u16::MAX` until a bar
    /// has been drawn (#1380).
    pub(crate) notice_room_in_the_bar: std::cell::Cell<u16>,
    /// Dismissed/expired notifications for history overlay. Capped at 100.
    pub notification_history: Vec<crate::types::Notification>,

    /// modalkit key manager for vim keybinding dispatch
    pub key_manager: LcKeyManager,
    /// True when the vim machine is mid-sequence (e.g., Space pressed, waiting for next key).
    /// When set, the input bar bypasses its own normal-mode handling so leader sequences
    /// (like Space+g) pass through to the vim machine.
    pub vim_machine_pending: bool,
    /// Initial leader key, retained through nested sequences such as Space+g.
    pub vim_machine_prefix: Option<char>,

    /// Active overlay (popup, prompt, etc.). Captures all input when not None.
    pub overlay: OverlayState,
    /// Suspended overlays beneath the active one.
    pub overlay_stack: Vec<OverlayState>,
    /// Pending overlay-local leader prefix (`Space`) for text-area overlays.
    pub overlay_leader_pending: bool,
    /// Whether an overlay was visible on the previous frame (for cleanup clears).
    pub overlay_visible_last_frame: bool,

    /// Simultaneously visible input overlays (Blank prompts), oldest first.
    /// These render as a vertical stack and are navigable with Ctrl+J/Ctrl+K.
    pub input_overlays: Vec<OverlayState>,
    /// Index of the focused input overlay in `input_overlays` (receives key input).
    pub focused_input_idx: usize,
    /// Set when the focused pane switches type (e.g. SessionList → SessionDetail)
    /// or when the terminal is resized / re-shown (i3 hide/show cycle).
    /// Triggers a full-frame clear on the next render to flush stale terminal cells
    /// that ratatui's diff algorithm can't detect (transparent backgrounds, or
    /// compositor surface resets after window visibility changes).
    pub pane_switch_clear: bool,
    /// Last known terminal dimensions (cols, rows). Used to detect size changes
    /// even when crossterm's `CEvent::Resize` is dropped (known i3/Ghostty issue).
    pub last_terminal_size: (u16, u16),

    /// Selected model for new session launches (None = default).
    pub selected_model: Option<String>,
    /// Selected provider for new session launches.
    pub selected_provider: SessionProvider,
    /// Selected effort level for new reasoning-capable sessions.
    /// None = provider default. Claude uses "max"; Codex supports model-dependent top efforts.
    pub selected_effort: Option<String>,
    /// #2758: new Claude/Codex sessions launch read-only (the operator-only
    /// `cli_access` tool policy). Session-local and off by default; toggled with
    /// `R` in the create-entity form. A provider that cannot enforce it is
    /// refused by the daemon, never launched unrestricted.
    pub launch_read_only: bool,
    /// Index into `settings.custom_providers` when a custom provider is selected.
    /// `None` means a built-in provider (Claude/Codex/Pioneer/Local/etc.) is active.
    pub custom_provider_index: Option<usize>,
    /// Availability map reported by daemon health check.
    pub provider_availability: HashMap<SessionProvider, bool>,
    /// The availability above awaits a full health reading: the connect's
    /// reply was degraded, so the next background read seeds it (#4948).
    pub(crate) provider_availability_pending: bool,
    /// Latest account-level plan-window utilization per provider (V99, P1-B).
    ///
    /// Seeded from `GetHealthStatus` on connect and then kept current by the
    /// `provider_rate_limit_updated` push event — the push path is what makes
    /// this live, since health status is only fetched at connect time.
    pub provider_rate_limits: HashMap<SessionProvider, ProviderRateLimitSnapshot>,
    /// Latest bounded background Health read for the aggregate worker slice.
    pub(crate) worker_slice_memory_pressure: Option<rsi_common::rpc::WorkerSliceMemoryPressure>,
    /// Sessions the last answered Health read named as preserved at start-up,
    /// each with its reason; an interrupt makes the daemon check one again.
    pub(crate) startup_preserved_sessions: HashMap<Uuid, String>,
    /// When this TUI process last read a healthy daemon at bootstrap. A
    /// watchdog restart is news only if it happened after this (#3485).
    pub(crate) last_healthy_daemon_seen_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The watchdog restart already announced at high priority; later
    /// reconnects show it as a plain, dated entry (#3485).
    pub(crate) announced_daemon_restart: Option<uuid::Uuid>,
    pub(crate) worker_pressure_refresh_handle: Option<
        tokio::task::JoinHandle<Result<polling::DaemonHealthRead, polling::BackgroundReadError>>,
    >,
    pub(crate) worker_pressure_next_refresh_at: std::time::Instant,
    /// rsid resource usage from the same background Health read, for the
    /// session browser's live-activity pane.
    pub(crate) daemon_resources: Option<crate::daemon_resources::DaemonResourceView>,
    pub(crate) local_build_warning: Option<String>,
    pub(crate) stale_tui_warning: Option<String>,
    pub(crate) daemon_build_sha: Option<String>,
    pub(crate) disk_reserve_summary: Option<String>,
    /// #3433: a running TUI starts the daemon (or shows how) when its socket
    /// stays unreachable.
    pub daemon_recovery: daemon_recovery::DaemonRecovery,

    /// Dynamically discovered models (model_id, display_name) for selected provider.
    /// Falls back to provider-specific static model lists if discovery fails.
    pub available_models: Vec<(String, String)>,
    /// #1407: the first-run AWS setup prompt was shown this process.
    pub(crate) aws_setup_prompted: bool,
    /// Issue #1628: the required first-start editing-mode modal, while open.
    pub editing_mode_prompt: Option<crate::editing_mode_prompt::EditingModePrompt>,
    /// Cursor and selection of the focused single-line text field under
    /// Standard editing (#1628).
    pub field_edit: crate::field_edit::FieldEdit,
    /// Issue #1628: the first-start rule ran this process.
    pub(crate) editing_mode_resolved: bool,
    /// Issue #1628: an existing install detected as Vim; written to the daemon
    /// by the event loop on its next async step.
    pub(crate) pending_editing_mode_default: Option<rsi_common::editing_mode::EditingMode>,
    /// #1407: `:aws-setup` opened the Bedrock credential form; verify the
    /// setup once that credential is stored.
    pub(crate) aws_setup_verify_pending: bool,
    /// Live effort metadata keyed by provider; discovery replaces that provider's catalog.
    pub model_effort_capabilities:
        HashMap<SessionProvider, Vec<rsi_common::model_utils::ModelEffortCapabilities>>,
    /// Dynamically discovered local (Ollama) models, independent of selected_provider.
    /// Always reflects what Ollama reports via GET /v1/models.
    pub local_models: Vec<(String, String)>,

    /// State for the global model dropdown (anchored to status bar).
    pub model_dropdown: crate::types::ModelDropdownState,
    /// Cached anchor rect for model segment in status bar (computed during render).
    pub model_segment_rect: Option<ratatui::layout::Rect>,

    /// Discovered slash commands from .claude/commands/ and .claude/skills/
    pub available_commands: Vec<crate::suggestions::CommandSuggestion>,

    // --- Project filtering ---
    /// All projects fetched from daemon.
    pub projects: Vec<rsi_common::types::Project>,
    pub(crate) manager_roster: manager_roster::ManagerRoster,

    /// All session labels from daemon (refreshed on poll).
    pub labels: Vec<rsi_common::types::SessionLabel>,

    /// Current project filter. None = show all sessions.
    pub current_project_id: Option<Uuid>,

    /// Filtered session order (subset of session_order matching current_project_id).
    /// Recalculated when project filter or sessions change.
    pub filtered_session_order: Vec<Uuid>,

    /// Archived sessions loaded from daemon for the Archive zone.
    pub filtered_archived_order: Vec<Uuid>,

    /// Sessions spawned by scheduled jobs for the Jobs zone.
    pub filtered_jobs_order: Vec<Uuid>,

    /// Last session detail that was focused (for `i` in session list).
    pub last_viewed_session: Option<Uuid>,

    // --- Jumplist (Ctrl+O / Ctrl+I) ---
    /// Session jumplist for Ctrl+O / Ctrl+I navigation.
    /// Ordered list of visited session IDs with a cursor.
    pub session_jumplist: Vec<Uuid>,
    pub jumplist_cursor: usize,
    /// Flag: true during jump_back/jump_forward to suppress recording.
    pub navigating_jumplist: bool,

    /// Stashed session view state from dev-state hot-reload, applied after first poll.
    pub pending_dev_views: Option<HashMap<String, crate::state::SessionViewState>>,

    /// Stashed fold states from PersistedState, applied after first poll.
    pub pending_fold_states: Option<HashMap<String, bool>>,

    /// Per-modal geometry deltas keyed by PromptPurpose variant name.
    pub modal_geometries: HashMap<String, crate::types::ModalGeometry>,

    /// File explorer drawer width chosen with its resize keys (`None` uses
    /// the default). Persisted so the drawer reopens at the same width.
    pub file_explorer_width: Option<u16>,

    /// Operator to-do panel state (#1747 S2).
    pub todo_panel: crate::todo_panel::TodoPanel,
    /// Background `OperatorTodoList` read, single flight.
    pub(crate) todo_refresh_handle: Option<
        tokio::task::JoinHandle<
            Result<rsi_common::operator_todos::OperatorTodoListResultV1, String>,
        >,
    >,
    /// Background `OperatorTodoClose` calls in flight.
    pub(crate) todo_close_handles: Vec<
        tokio::task::JoinHandle<
            Result<rsi_common::operator_todos::OperatorTodoV1, (uuid::Uuid, String)>,
        >,
    >,
    /// Background `OperatorTodoReopen` calls (the undo) in flight.
    pub(crate) todo_reopen_handles:
        Vec<tokio::task::JoinHandle<Result<rsi_common::operator_todos::OperatorTodoV1, String>>>,
    pub(crate) todo_next_refresh_at: std::time::Instant,

    /// Last-used modal dropdown values (P2.4). Restored from `PersistedState`
    /// at startup; rewritten on every successful modal submit.
    pub modal_defaults: crate::state::ModalDefaults,

    /// Draft text preserved across Blank popup open/close cycles.
    pub blank_draft: Vec<String>,

    /// Draft state for the unified entity-creation modal preserved across
    /// Esc + re-open cycles (locked decision §B7). Cleared on `<C-d>` and
    /// on successful submit. Mirrors the `blank_draft` shape.
    pub create_entity_draft: Option<crate::types::CreateEntityDraft>,

    /// Snapshot of the in-flight `CreateEntityForm` overlay state when a
    /// sub-overlay (parent picker, etc.) is open on top. Set by
    /// `overlay::create_entity_form::push_to_sub_overlay`, consumed by the
    /// sub-overlay's close path which writes back the chosen value and
    /// restores the form to `app.overlay`. NEVER persisted.
    pub create_entity_form_pending: Option<Box<crate::types::OverlayState>>,

    /// One response-bearing interactive launch. UI destruction and placement
    /// are committed only after the matching generation returns a session ID.
    pub(crate) interactive_launch_generation: u64,
    pub(crate) interactive_launch_pending: Option<PendingInteractiveLaunch>,
    pub(crate) interactive_launch_handle: Option<tokio::task::JoinHandle<()>>,
    pub(crate) interactive_launch_tx: tokio::sync::mpsc::Sender<InteractiveLaunchResult>,
    pub(crate) interactive_launch_rx: tokio::sync::mpsc::Receiver<InteractiveLaunchResult>,
    /// Placement intent keyed by the exact daemon-returned identity. A push
    /// for an unrelated new session can never consume this map entry.
    pub(crate) accepted_launch_placements: HashMap<Uuid, LaunchPlacement>,

    /// Accepted replacement launches retained while their terminal docreg
    /// source remains retryable. Stable command-occurrence identities survive
    /// append/reorder edits, so a retry cannot duplicate an accepted launch.
    /// A raced archive also leaves an explicit response-backed restore bit.
    docreg_launch_progress: HashMap<Uuid, DocregLaunchProgress>,
    pub(crate) docreg_operation_generation: u64,
    pub(crate) docreg_operation_pending: Option<PendingDocregOperation>,
    docreg_operation_context: Option<DocregOperationContext>,
    pub(crate) docreg_operation_handle: Option<tokio::task::JoinHandle<()>>,
    pub(crate) docreg_operation_tx: tokio::sync::mpsc::Sender<DocregOperationResult>,
    pub(crate) docreg_operation_rx: tokio::sync::mpsc::Receiver<DocregOperationResult>,

    /// Sessions already auto-launched via `/resume_handoff` docregblock.
    /// Prevents re-triggering on subsequent poll cycles.
    pub(crate) auto_launched_handoff_sessions: HashSet<Uuid>,

    /// Centralized user settings (sort order, center layout, status bar, etc.).
    pub settings: UserSettings,

    /// Settings pane navigation state (category, selected item, focus panel).
    pub settings_state: crate::types::SettingsState,

    /// Stashed pane content to restore when settings is closed.
    pub pre_settings_pane: Option<Pane>,

    /// Prompt creator/editor navigation state.
    pub prompt_creator_state: crate::types::PromptCreatorState,
    /// File viewer for the prompt creator (independent of session file viewers).
    pub prompt_creator_viewer: Option<crate::types::FileViewerState>,
    /// Stashed pane content to restore when prompt creator is closed.
    pub pre_prompt_creator_pane: Option<Pane>,

    /// Pane content replaced by an Issues workspace, keyed by physical leaf.
    pub pre_issues_panes: HashMap<PaneId, Pane>,

    /// Cached daemon feature toggles for the DaemonFeatures settings category.
    /// Populated on first entry to the category; refreshed on each entry.
    pub daemon_features: Vec<crate::settings::DaemonFeatureEntry>,
    pub coordinator_context_budgets: Vec<rsi_common::coordinator_budget::CoordinatorSeatBudgetV1>,
    /// #7242: per helper role, why its primary pick is denied by admission
    /// policy (read-only mirror of the daemon config `model_role_warnings`).
    pub model_role_warnings: std::collections::BTreeMap<String, String>,
    pub setting_provenance: std::collections::BTreeMap<
        String,
        rsi_common::manager_daemon_settings::SettingProvenanceV1,
    >,

    /// One response-bearing classifier mutation. The daemon-owned mirror and
    /// dropdown lifecycle are committed only by its generation-matched result.
    pub(crate) classifier_config_generation: u64,
    pub(crate) classifier_config_pending: Option<PendingClassifierConfig>,
    pub(crate) classifier_config_handle: Option<tokio::task::JoinHandle<()>>,
    pub(crate) classifier_config_tx: tokio::sync::mpsc::Sender<ClassifierConfigResult>,
    pub(crate) classifier_config_rx: tokio::sync::mpsc::Receiver<ClassifierConfigResult>,

    /// Deferred LcActions enqueued by synchronous key handlers (e.g. settings_keys)
    /// that need async dispatch. Drained by the event loop after the key handler returns.
    pub pending_lc_actions: Vec<crate::modalkit_types::LcAction>,

    /// A `project_created` agent event awaiting its async follow step
    /// (project refresh, tab switch, grant offer; #1626).
    pub(crate) pending_agent_project: Option<rsi_common::agent_projects::ProjectCreatedEventV1>,

    /// Push notification stream from daemon (second socket connection).
    /// `Some` when daemon supports push and connection is active.
    pub notification_stream: Option<crate::notification_stream::NotificationStream>,

    /// Sessions currently being fetched on-demand via the focus-change
    /// effect (RSI hierarchy nav latency refactor: Option A). Guards
    /// against duplicate dispatches when the user rapidly re-focuses the
    /// same session. Cleared when the result arrives (success OR error).
    pub focus_fetch_inflight: HashSet<Uuid>,

    /// Sessions whose transcript is read once more when the read in flight
    /// ends, however it ends: a turn attempt was answered "uncertain" while
    /// that read was in flight, so its answer can be from before the attempt.
    /// One entry per session, whatever the number of uncertain answers; taken
    /// out when the read in flight ends.
    pub(crate) transcript_reads_owed: HashSet<Uuid>,

    /// Sender half of the focus-fetch result channel. Cloned into spawned
    /// fetch tasks; held by `App` so it never closes.
    pub focus_fetch_tx: tokio::sync::mpsc::UnboundedSender<FocusFetchResult>,

    /// Receiver half of the focus-fetch result channel. Polled by a
    /// `select!` arm in `event::run_event_loop`.
    pub focus_fetch_rx: tokio::sync::mpsc::UnboundedReceiver<FocusFetchResult>,

    /// The periodic fallback poll is one owned, cancellable task rather than
    /// an awaited RPC in the event loop.
    pub conversation_poll_handle: Option<tokio::task::JoinHandle<()>>,
    pub(crate) conversation_poll_generation: u64,
    pub(crate) conversation_poll_active_generation: Option<u64>,
    pub(crate) conversation_poll_active_cursors: Vec<rsi_common::rpc::ConversationFetchCursor>,
    pub conversation_poll_tx: tokio::sync::mpsc::Sender<ConversationPollResult>,
    pub conversation_poll_rx: tokio::sync::mpsc::Receiver<ConversationPollResult>,
    /// One retained cycle continuation makes multi-batch fallback polling
    /// event-driven without a timer retry loop while work is in flight.
    pub conversation_poll_pending_phase: Option<crate::poll_controller::PollPhase>,
    /// A selected/active initial hydration batch that arrived behind a live
    /// poll. It is bounded to one normal conversation batch.
    pub conversation_poll_hydration_pending: Option<Vec<rsi_common::rpc::ConversationFetchCursor>>,

    /// A single owned launch task keeps auto-resume RPC writes off the event
    /// loop. Sessions are marked deduplicated only after its accepted result.
    pub auto_resume_handoff_handle: Option<tokio::task::JoinHandle<()>>,
    pub(crate) auto_resume_handoff_generation: u64,
    pub(crate) auto_resume_handoff_active_generation: Option<u64>,
    pub auto_resume_handoff_inflight: HashSet<Uuid>,
    /// Failed docreg sources are skipped until a demonstrable external
    /// progress epoch (conversation/status/metadata/config recovery).
    pub auto_resume_handoff_failed: HashMap<Uuid, u64>,
    pub(crate) auto_resume_progress_epoch: u64,
    pub auto_resume_handoff_tx: tokio::sync::mpsc::Sender<AutoResumeHandoffResult>,
    pub auto_resume_handoff_rx: tokio::sync::mpsc::Receiver<AutoResumeHandoffResult>,

    /// Sessions currently having model segments fetched on-demand via the
    /// SessionDetail focus effect. Guards against duplicate dispatches when
    /// rapidly switching between the same session detail panes.
    pub model_segments_fetch_inflight: HashSet<Uuid>,

    /// Sender half of the model segments fetch result channel.
    pub model_segments_fetch_tx: tokio::sync::mpsc::UnboundedSender<ModelSegmentsFetchResult>,

    /// Receiver half of the model segments fetch result channel.
    pub model_segments_fetch_rx: tokio::sync::mpsc::UnboundedReceiver<ModelSegmentsFetchResult>,

    /// How many times the Sandbox Diff view was opened or read again. A
    /// result names the opening it answers.
    pub sandbox_diff_opening: u64,

    /// Sender half of the Sandbox Diff result channel.
    pub sandbox_diff_tx:
        tokio::sync::mpsc::UnboundedSender<crate::overlay::sandbox_diff::SandboxDiffResult>,

    /// Receiver half of the Sandbox Diff result channel.
    pub sandbox_diff_rx:
        tokio::sync::mpsc::UnboundedReceiver<crate::overlay::sandbox_diff::SandboxDiffResult>,

    /// How many list requests the Memory pop-up has made. An answer names the
    /// request it answers.
    pub seed_memory_requests: u64,

    /// Sender half of the Memory pop-up's answer channel.
    pub seed_memory_tx:
        tokio::sync::mpsc::UnboundedSender<crate::overlay::seed_memory::SeedMemoryRead>,

    /// Receiver half of the Memory pop-up's answer channel.
    pub seed_memory_rx:
        tokio::sync::mpsc::UnboundedReceiver<crate::overlay::seed_memory::SeedMemoryRead>,

    /// Last `NavigationEffectNode` that ran the hierarchy/detail fetch
    /// effect. Mirrors a React `useEffect([deps])` guard: when the active
    /// navigation node (Root / Container / Leaf) is unchanged, no fetch
    /// fires — eliminating redundant network requests on idle re-renders.
    pub(crate) navigation_effect_node: Option<NavigationEffectNode>,

    /// Parent nodes currently being refreshed via on-demand
    /// `ListSessionChildren` after a hierarchy view switch. Mirrors
    /// `focus_fetch_inflight` for the container-children-fetch path.
    pub hierarchy_fetch_inflight: HashSet<Option<Uuid>>,

    /// Parent nodes whose children list is known to match the daemon
    /// snapshot. Full `ListSessions` marks all nodes loaded; a targeted
    /// `ListSessionChildren` marks just one node. Membership is the
    /// "data is fresh, skip refetch" gate.
    pub hierarchy_loaded_nodes: HashSet<Option<Uuid>>,

    /// Parent nodes dirtied by push events (`session_metadata_changed`,
    /// `child_spawned`, etc.). Re-entering an otherwise-loaded node
    /// fetches only when stale, so push handles incrementals and the
    /// nav effect only does targeted refreshes.
    pub hierarchy_stale_nodes: HashSet<Option<Uuid>>,

    /// Sender half for targeted hierarchy children fetch results.
    /// Cloned into spawned `ListSessionChildren` tasks.
    pub hierarchy_fetch_tx: tokio::sync::mpsc::UnboundedSender<HierarchyFetchResult>,

    /// Receiver half polled by `event::run_event_loop`'s `select!` arm.
    pub hierarchy_fetch_rx: tokio::sync::mpsc::UnboundedReceiver<HierarchyFetchResult>,

    /// Generation-fenced Issue workspace results from dedicated daemon clients.
    pub issues_tx: tokio::sync::mpsc::UnboundedSender<issues::IssueWorkspaceAsyncEvent>,
    pub issues_rx: tokio::sync::mpsc::UnboundedReceiver<issues::IssueWorkspaceAsyncEvent>,

    /// Navigation data cache for immediate rendering with background updates.
    /// Provides React useEffect-like dependency tracking and push notification-driven invalidation.
    pub navigation_cache: cache::NavigationDataCache,

    /// Directory for storing pasted clipboard images (~/.rsi-seed/paste/).
    pub paste_dir: std::path::PathBuf,

    /// Cached render state for the session list card layout.
    pub session_list_render: crate::types::SessionListRenderState,

    /// Bumped on any card-affecting state change (fold toggle, session data update).
    /// Consumed by ZoneRenderState cache invalidation.
    pub card_generation: u64,

    /// Embedded terminal emulator (lazy-spawned on first toggle).
    pub terminal: Option<crate::terminal::EmbeddedTerminal>,
    /// Receiver for PTY output bytes from the reader thread.
    pub terminal_rx: Option<tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>>,

    /// The daemon's view of `~/.claude/settings.json` hooks (`ListClaudeHooks`,
    /// hub #3039) for the Settings -> Hooks category. Fetched on first read;
    /// replaced by every save; cleared by an explicit reload.
    pub cached_claude_hooks: Option<rsi_common::operator_config::ClaudeHooksView>,
    /// A `ListClaudeHooks` was asked for since the cache was last cleared, so
    /// render does not queue one per frame (also after a failed fetch).
    pub claude_hooks_requested: bool,
    /// Flattened hook rows derived from `cached_claude_hooks`. Recomputed
    /// on every `cached_claude_settings_rows()` call after the cache is
    /// (re)populated; `&[HookRow]` is returned to the renderer.
    pub cached_hook_rows: Vec<crate::claude_config::HookRow>,
    /// The daemon user's `~/.claude/skills/` listing (`ListSkills`, local
    /// #91) for the Settings -> Skills category; fetched on first read.
    pub cached_user_skills: Option<Vec<crate::claude_config::SkillEntry>>,
    /// A `ListSkills` was asked for since the cache was last cleared, so
    /// render does not queue one per frame (also after a failed fetch).
    pub claude_skills_requested: bool,

    /// Cached lifetime usage aggregate for the Settings -> Stats category
    /// (T8). Populated on first entry to the category; refreshed on each
    /// entry (mirrors `daemon_features`/`RefreshDaemonFeatures`).
    pub cached_usage_stats: Option<rsi_common::types::UsageStats>,

    /// Cached `GetEfficiencyMetrics` for today (UTC) in Settings -> Stats
    /// (#1018). Refreshed with `cached_usage_stats`.
    pub cached_efficiency_metrics: Option<rsi_common::rpc::EfficiencyMetricsResponse>,

    /// Cached model-control/operator status for Settings -> Stats and
    /// Settings -> Daemon Features live controls.
    pub cached_model_control_status: Option<rsi_common::model_control::ModelControlStatusReport>,

    /// Cached key-vault credential list for Settings -> Provider Keys
    /// (#694 K1b). Populated on first entry to the category and on every
    /// `RefreshProviderCredentials`/Set/Rotate/Clear/Check/Import round-trip
    /// (same shape as `cached_model_control_status`). Never carries a secret
    /// — `ListProviderCredentialsResult` is metadata-only by construction.
    pub cached_provider_credentials:
        Option<rsi_common::provider_credentials::ListProviderCredentialsResult>,
    /// Cached provider CLI login state for the Provider Keys login rows
    /// (#2753): state, method and check time per provider, never account text.
    pub cached_provider_login: Option<rsi_common::provider_login::ProviderLoginStateResultV1>,
    pub cached_provider_accounts: Option<Vec<rsi_common::provider_accounts::ProviderAccount>>,
    /// Cached provider CLI contract canary state for the Provider Keys contract
    /// rows (#2755): state, reason code, CLI version and check time per provider.
    pub cached_provider_contract:
        Option<rsi_common::provider_contract::ProviderContractStateResultV1>,
    /// Cached MCP server definitions and secret-free credential metadata.
    pub cached_mcp_servers: Option<rsi_common::mcp::ListMcpServersResult>,
    /// #7516: what the project roots declare (`ListProjectMcpServers`), shown
    /// after the operator's own servers in Settings -> MCP Servers.
    pub cached_project_mcp_servers: Option<rsi_common::mcp_project::ListProjectMcpServersResult>,
}

/// Replace any `Pane::Settings` leaves with `SessionList` so settings panes
/// are never persisted across restarts or hot-reloads.
fn sanitize_tabs(mut tabs: Vec<Tab>) -> Vec<Tab> {
    for tab in &mut tabs {
        sanitize_node(&mut tab.layout);
    }
    tabs
}

fn sanitize_node(node: &mut SplitNode) {
    match node {
        SplitNode::Leaf { pane, .. } => {
            if matches!(pane, Pane::Settings | Pane::PromptCreator) {
                *pane = Pane::SessionList {
                    selected_index: 0,
                    selected_session: None,
                    scroll_offset: 0,
                    active_zone: Default::default(),
                    archive_selected_index: 0,
                    jobs_selected_index: 0,
                };
            } else if let Pane::Issues(state) = pane {
                state.normalize_after_restore();
            }
        }
        SplitNode::Split { first, second, .. } => {
            sanitize_node(first);
            sanitize_node(second);
        }
    }
}

/// Replace a node in the split tree by PaneId, applying a transformation.
pub(crate) fn replace_node(
    node: SplitNode,
    target: PaneId,
    replacement: impl FnOnce(SplitNode) -> SplitNode,
) -> SplitNode {
    match node {
        SplitNode::Leaf { id, .. } if id == target => replacement(node),
        SplitNode::Split {
            direction,
            first,
            second,
            id,
        } => {
            if first.find_pane(target).is_some() || first.id() == target {
                SplitNode::Split {
                    direction,
                    first: Box::new(replace_node(*first, target, replacement)),
                    second,
                    id,
                }
            } else {
                SplitNode::Split {
                    direction,
                    first,
                    second: Box::new(replace_node(*second, target, replacement)),
                    id,
                }
            }
        }
        other => other,
    }
}

impl Drop for App {
    fn drop(&mut self) {
        if let Some(handle) = self.worker_pressure_refresh_handle.take() {
            handle.abort();
        }
        if let Some(handle) = self.todo_refresh_handle.take() {
            handle.abort();
        }
        for handle in self.todo_close_handles.drain(..) {
            handle.abort();
        }
        for handle in self.todo_reopen_handles.drain(..) {
            handle.abort();
        }
        if let Some(handle) = self.conversation_poll_handle.take() {
            handle.abort();
        }
        self.conversation_poll_active_generation = None;
        self.conversation_poll_active_cursors.clear();
        if let Some(handle) = self.auto_resume_handoff_handle.take() {
            handle.abort();
        }
        self.auto_resume_handoff_active_generation = None;
        if let Some(handle) = self.interactive_launch_handle.take() {
            handle.abort();
        }
        if let Some(handle) = self.docreg_operation_handle.take() {
            handle.abort();
        }
        if let Some(handle) = self.classifier_config_handle.take() {
            handle.abort();
        }
    }
}

/// Each provider's flag in a health answer, all nine of them (the wire type's
/// own list stops at seven and leaves out the Codex app server and the
/// Harness), or `None` for a degraded answer, which does not report them.
pub(crate) fn daemon_provider_availability(
    status: &rsi_common::rpc::HealthStatusResponse,
) -> Option<[(SessionProvider, bool); 9]> {
    let seven = status.provider_availability()?;
    let [a, b, c, d, e, f, g] = seven;
    Some([
        a,
        b,
        c,
        d,
        e,
        f,
        g,
        (
            SessionProvider::CodexAppServer,
            status.provider_codex_app_server_available,
        ),
        (SessionProvider::Harness, status.provider_harness_available),
    ])
}

impl App {
    /// Track global dispatch without confusing a nested key with its leader.
    pub fn update_vim_machine_pending(&mut self, key: crossterm::event::KeyEvent, pending: bool) {
        if !pending {
            self.vim_machine_prefix = None;
        } else if self.vim_machine_prefix.is_none() {
            self.vim_machine_prefix = match key.code {
                crossterm::event::KeyCode::Char(prefix @ (' ' | 'g' | 'G')) => Some(prefix),
                _ => None,
            };
        }
        self.vim_machine_pending = pending;
    }

    pub fn new(client: DaemonClient) -> Self {
        Self::starting_with(client, PersistedState::load())
    }

    /// The app of a start that read `loaded` as its kept state. When the
    /// state file could not be read, the app has the defaults and one
    /// notice that says what became of the file.
    pub(crate) fn starting_with(client: DaemonClient, loaded: crate::state::LoadedState) -> Self {
        let crate::state::LoadedState {
            state: persisted,
            unreadable,
        } = loaded;
        let initial_pane_id = PaneId(0);
        let list_pane = Pane::SessionList {
            selected_index: 0,
            selected_session: None,
            scroll_offset: 0,
            active_zone: Default::default(),
            archive_selected_index: 0,
            jobs_selected_index: 0,
        };
        let initial_tab = Tab {
            name: "[1]".to_string(),
            session_list_state: list_pane.clone(),
            layout: SplitNode::Leaf {
                pane: list_pane,
                id: initial_pane_id,
            },
            focused_pane: initial_pane_id,
            project_id: None,
            detail_split_offset: 0,
            layout_x_offset_adj: 0,
            session_list_width_pct: 0,
            descent_path: Vec::new(),
            bottom_focus_target: crate::types::BottomZone::Off,
            mini_dag_focus: None,
        };

        // Discover commands at startup
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("/"));
        let available_commands = crate::suggestions::discover_commands(&cwd);

        // Try to restore dev state for hot-reload
        let dev_state = DevState::load();

        let (
            tabs,
            active_tab,
            next_pane_id,
            last_viewed_session,
            selected_model,
            selected_provider,
            selected_effort,
            current_project_id,
            pending_dev_views,
            pending_fold_states,
            session_jumplist,
            jumplist_cursor,
            settings,
            theme_name,
            active_graph_draft_id,
            restored_graph_drafts,
            restored_create_entity_draft,
        ) = if let Some(ds) = dev_state {
            DevState::clear();
            let tabs = if ds.tabs.is_empty() {
                vec![initial_tab]
            } else {
                ds.tabs
            };
            let active_tab = ds.active_tab.min(tabs.len().saturating_sub(1));
            let next_pane_id = ds.next_pane_id.max(1);
            let pending = if ds.session_views.is_empty() {
                None
            } else {
                Some(ds.session_views)
            };
            let mut settings = ds.settings.clone();
            settings.sort_order = ds.sort_order;
            (
                tabs,
                active_tab,
                next_pane_id,
                ds.last_viewed_session,
                ds.selected_model,
                ds.selected_provider.unwrap_or(SessionProvider::Claude),
                ds.selected_effort,
                ds.current_project_id.or(persisted.current_project_id),
                pending,
                None, // pending_fold_states (DevState has fold state in session_views)
                ds.session_jumplist,
                ds.jumplist_cursor,
                settings,
                ds.theme_flavor.or(persisted.theme_flavor.clone()),
                ds.active_graph_draft_id,
                ds.graph_drafts
                    .into_iter()
                    .map(|draft| {
                        let draft = draft.normalize_after_restore();
                        (draft.draft_id, draft)
                    })
                    .collect::<HashMap<_, _>>(),
                ds.create_entity_draft,
            )
        } else {
            let restored = crate::state::emergency_drafts::load();
            let tabs = if persisted.tabs.is_empty() {
                vec![initial_tab]
            } else {
                persisted.tabs.clone()
            };
            let active_tab = persisted.active_tab.min(tabs.len().saturating_sub(1));
            let next_pane_id = persisted.next_pane_id.max(1);
            let mut settings = persisted.settings.clone();
            settings.sort_order = persisted.sort_order;
            let fold_states = if persisted.session_fold_states.is_empty() {
                None
            } else {
                Some(persisted.session_fold_states.clone())
            };
            (
                tabs,
                active_tab,
                next_pane_id,
                persisted.last_viewed_session,
                persisted.selected_model.clone(),
                persisted
                    .selected_provider
                    .unwrap_or(SessionProvider::Claude),
                persisted.selected_effort.clone(),
                persisted.current_project_id,
                None, // pending_dev_views (only from DevState)
                fold_states,
                persisted.session_jumplist.clone(),
                persisted
                    .jumplist_cursor
                    .min(persisted.session_jumplist.len().saturating_sub(1)),
                settings,
                persisted.theme_flavor.clone(),
                restored.active_graph_draft_id,
                // Cold start — check for emergency graph drafts from a previous crash/exit
                restored.drafts,
                None,
            )
        };

        let active_graph_draft_id = active_graph_draft_id
            .filter(|draft_id| restored_graph_drafts.contains_key(draft_id))
            .or_else(|| restored_graph_drafts.keys().next().copied());

        // Sanitize: replace any persisted Settings panes with SessionList fallback.
        let tabs = sanitize_tabs(tabs);

        let mut provider_availability = HashMap::new();
        provider_availability.insert(SessionProvider::Claude, true);
        provider_availability.insert(SessionProvider::Codex, true);
        provider_availability.insert(SessionProvider::Pioneer, true);
        provider_availability.insert(SessionProvider::OpenRouter, true);
        provider_availability.insert(SessionProvider::Bedrock, true);
        provider_availability.insert(SessionProvider::Local, true);
        provider_availability.insert(SessionProvider::Antigravity, true);

        let selected_model = if selected_provider == SessionProvider::Pioneer
            && selected_model.as_deref() == Some(PIONEER_RETIRED_AUTO_MODEL)
        {
            Some(PIONEER_MODELS[0].0.to_string())
        } else {
            selected_model
        };

        // Default effort based on model when not persisted
        let selected_effort =
            selected_effort.or_else(|| default_effort_for_model(selected_model.as_deref()));

        // Navigation-scoped fetch channels: conversation fetches for leaf
        // detail views and child-list fetches for root/container views.
        let (focus_fetch_tx, focus_fetch_rx) = tokio::sync::mpsc::unbounded_channel();
        let (conversation_poll_tx, conversation_poll_rx) = tokio::sync::mpsc::channel(1);
        let (auto_resume_handoff_tx, auto_resume_handoff_rx) = tokio::sync::mpsc::channel(1);
        let (interactive_launch_tx, interactive_launch_rx) = tokio::sync::mpsc::channel(1);
        let (docreg_operation_tx, docreg_operation_rx) = tokio::sync::mpsc::channel(1);
        let (classifier_config_tx, classifier_config_rx) = tokio::sync::mpsc::channel(1);
        let (hierarchy_fetch_tx, hierarchy_fetch_rx) = tokio::sync::mpsc::unbounded_channel();

        // Model segments fetch channel for event-driven SessionDetail model segments loading
        let (model_segments_fetch_tx, model_segments_fetch_rx) =
            tokio::sync::mpsc::unbounded_channel();
        let (sandbox_diff_tx, sandbox_diff_rx) = tokio::sync::mpsc::unbounded_channel();
        let (seed_memory_tx, seed_memory_rx) = tokio::sync::mpsc::unbounded_channel();
        let (issues_tx, issues_rx) = tokio::sync::mpsc::unbounded_channel();

        // The keys of the sends whose outcome was unknown when the terminal
        // last ran: an unchanged retry travels under its first key again.
        let (unsent_continue_keys, unsent_queue_keys) =
            unsent_continue_keys::kept_before_this_start(chrono::Utc::now());

        let mut app = Self {
            client,
            poll: crate::poll_controller::PollController::default(),
            bootstrap: bootstrap::BootstrapCoordinator::default(),
            terminal_color_capability:
                crate::ui::theme_roles::TerminalColorCapability::from_launch_environment(),
            sessions: HashMap::new(),
            session_order: Vec::new(),
            operator_pauses: HashMap::new(),
            operator_pause_info: HashMap::new(),
            clear_pause_confirmation: None,
            operator_messages: HashMap::new(),
            unsent_queue_keys,
            unsent_continue_keys,
            interrupt_now_confirmation: None,
            abandon_rotation_confirmation: None,
            workflows: HashMap::new(),
            schedule_include_history: false,
            schedule_holds: std::collections::HashMap::new(),
            graph_drafts: restored_graph_drafts,
            active_graph_draft_id,
            graph_executions: HashMap::new(),
            tabs,
            active_tab,
            next_pane_id,
            input_mode: InputMode::Normal,
            quit: false,
            needs_redraw: true, // Draw on first frame
            needs_model_refresh: false,
            pending_model_switches: HashMap::new(),
            model_refresh_provider: None,
            model_discovery_rx: None,
            settings_model_discovery_rx: None,
            needs_local_model_refresh: true,
            local_model_discovery_rx: None,
            has_loading_bar: false,
            has_formulation_animation: false,
            hud_rails_visible: false,
            detail_list_focused: false,
            pending_external: None,
            pending_todo_run: None,
            pending_manual: None,
            last_paste_instant: std::time::Instant::now() - std::time::Duration::from_secs(1),
            paste_awaiting_release: false,
            clipboard_reader: crate::clipboard::read_clipboard,
            prompt_processor: crate::prompt_processor::build_processor(&settings.prompt_processor),
            prompt_compile_rx: None,
            input_bar_compile_rx: None,
            ai_command_rx: None,
            ai_chat_rx: None,
            input_buffer: String::new(),
            command_buffer: String::new(),
            search_query: String::new(),
            search_target: SearchTarget::default(),
            search_matches: Vec::new(),
            search_match_cursor: 0,
            metrics: AppMetrics::default(),
            draw_stats: crate::draw_stats::DrawStats::new(),
            notifications: std::collections::VecDeque::new(),
            next_notification_id: 0,
            notice_screen: None,
            notice_floor: 0,
            notice_being_read: None,
            notice_room_in_the_bar: std::cell::Cell::new(u16::MAX),
            notification_history: Vec::new(),
            key_manager: build_key_manager(),
            vim_machine_pending: false,
            vim_machine_prefix: None,
            overlay: OverlayState::None,
            overlay_stack: Vec::new(),
            overlay_leader_pending: false,
            overlay_visible_last_frame: false,
            input_overlays: Vec::new(),
            focused_input_idx: 0,
            pane_switch_clear: false,
            last_terminal_size: (0, 0),
            selected_model,
            selected_provider,
            selected_effort,
            launch_read_only: false,
            custom_provider_index: None,
            provider_availability,
            provider_availability_pending: false,
            provider_rate_limits: HashMap::new(),
            worker_slice_memory_pressure: None,
            startup_preserved_sessions: HashMap::new(),
            last_healthy_daemon_seen_at: None,
            announced_daemon_restart: None,
            worker_pressure_refresh_handle: None,
            worker_pressure_next_refresh_at: std::time::Instant::now(),
            daemon_resources: None,
            local_build_warning: None,
            stale_tui_warning: None,
            daemon_build_sha: None,
            disk_reserve_summary: None,
            daemon_recovery: daemon_recovery::DaemonRecovery::default(),
            available_models: models_for_provider(selected_provider),
            aws_setup_prompted: false,
            editing_mode_prompt: None,
            field_edit: crate::field_edit::FieldEdit::default(),
            editing_mode_resolved: false,
            pending_editing_mode_default: None,
            aws_setup_verify_pending: false,
            model_effort_capabilities: HashMap::new(),
            local_models: models_for_provider(SessionProvider::Local),
            model_dropdown: crate::types::ModelDropdownState::default(),
            model_segment_rect: None,
            available_commands,
            projects: Vec::new(),
            manager_roster: manager_roster::ManagerRoster::default(),
            labels: Vec::new(),
            current_project_id,
            filtered_session_order: Vec::new(),
            filtered_archived_order: Vec::new(),
            filtered_jobs_order: Vec::new(),
            last_viewed_session,
            session_jumplist,
            jumplist_cursor,
            navigating_jumplist: false,
            pending_dev_views,
            pending_fold_states,
            modal_geometries: persisted.modal_geometries.clone(),
            file_explorer_width: persisted.file_explorer_width,
            todo_panel: crate::todo_panel::TodoPanel::restored(
                !persisted.todo_panel_hidden,
                persisted.todo_last_visit,
            ),
            todo_refresh_handle: None,
            todo_close_handles: Vec::new(),
            todo_reopen_handles: Vec::new(),
            todo_next_refresh_at: std::time::Instant::now(),
            modal_defaults: persisted.modal_defaults.clone(),
            blank_draft: Vec::new(),
            create_entity_draft: restored_create_entity_draft,
            create_entity_form_pending: None,
            interactive_launch_generation: 0,
            interactive_launch_pending: None,
            interactive_launch_handle: None,
            interactive_launch_tx,
            interactive_launch_rx,
            accepted_launch_placements: HashMap::new(),
            docreg_launch_progress: HashMap::new(),
            docreg_operation_generation: 0,
            docreg_operation_pending: None,
            docreg_operation_context: None,
            docreg_operation_handle: None,
            docreg_operation_tx,
            docreg_operation_rx,
            auto_launched_handoff_sessions: HashSet::new(),
            settings,
            settings_state: crate::types::SettingsState::from_navigation(
                persisted.settings_navigation.clone(),
            ),
            pre_settings_pane: None,
            prompt_creator_state: crate::types::PromptCreatorState::default(),
            prompt_creator_viewer: None,
            pre_prompt_creator_pane: None,
            pre_issues_panes: HashMap::new(),
            daemon_features: crate::settings::DaemonFeatureEntry::defaults(),
            coordinator_context_budgets: Vec::new(),
            model_role_warnings: std::collections::BTreeMap::new(),
            setting_provenance: std::collections::BTreeMap::new(),
            classifier_config_generation: 0,
            classifier_config_pending: None,
            classifier_config_handle: None,
            classifier_config_tx,
            classifier_config_rx,
            pending_lc_actions: Vec::new(),
            pending_agent_project: None,
            notification_stream: None,
            paste_dir: {
                let dir = rsi_common::identity::data_path("paste", "paste");
                let _ = std::fs::create_dir_all(&dir);
                dir
            },
            session_list_render: crate::types::SessionListRenderState::default(),
            card_generation: 0,
            terminal: None,
            terminal_rx: None,
            cached_claude_hooks: None,
            claude_hooks_requested: false,
            cached_hook_rows: Vec::new(),
            cached_user_skills: None,
            claude_skills_requested: false,
            cached_usage_stats: None,
            cached_efficiency_metrics: None,
            cached_model_control_status: None,
            cached_provider_credentials: None,
            cached_provider_login: None,
            cached_provider_accounts: None,
            cached_provider_contract: None,
            cached_mcp_servers: None,
            cached_project_mcp_servers: None,
            children_by_parent: HashMap::new(),
            focus_fetch_inflight: HashSet::new(),
            transcript_reads_owed: HashSet::new(),
            focus_fetch_tx,
            focus_fetch_rx,
            conversation_poll_handle: None,
            conversation_poll_generation: 0,
            conversation_poll_active_generation: None,
            conversation_poll_active_cursors: Vec::new(),
            conversation_poll_tx,
            conversation_poll_rx,
            conversation_poll_pending_phase: None,
            conversation_poll_hydration_pending: None,
            auto_resume_handoff_handle: None,
            auto_resume_handoff_generation: 0,
            auto_resume_handoff_active_generation: None,
            auto_resume_handoff_inflight: HashSet::new(),
            auto_resume_handoff_failed: HashMap::new(),
            auto_resume_progress_epoch: 0,
            auto_resume_handoff_tx,
            auto_resume_handoff_rx,
            model_segments_fetch_inflight: HashSet::new(),
            model_segments_fetch_tx,
            model_segments_fetch_rx,
            sandbox_diff_opening: 0,
            sandbox_diff_tx,
            sandbox_diff_rx,
            seed_memory_requests: 0,
            seed_memory_tx,
            seed_memory_rx,
            navigation_effect_node: None,
            hierarchy_fetch_inflight: HashSet::new(),
            hierarchy_loaded_nodes: HashSet::new(),
            hierarchy_stale_nodes: HashSet::new(),
            hierarchy_fetch_tx,
            hierarchy_fetch_rx,
            issues_tx,
            issues_rx,
            navigation_cache: cache::NavigationDataCache::new(),
        };

        theme::apply_startup_theme_state(
            theme_name.as_deref(),
            &persisted.theme_role_overrides.registered(),
        );

        if let Some(unreadable) = unreadable {
            app.notify_error(unreadable.notice());
        }

        app
    }

    /// Reload the prompt list from the daemon (`ListPromptFiles`) and clamp
    /// the selected index. A failed read shows an error and an empty list.
    pub async fn refresh_prompts(&mut self) {
        self.prompt_creator_state.prompts = match self.client.list_prompt_files().await {
            Ok(listing) => {
                let dir = std::path::PathBuf::from(&listing.dir);
                listing
                    .files
                    .iter()
                    .map(|entry| crate::prompt_creator::prompt_meta_from_entry(&dir, entry))
                    .collect()
            }
            Err(e) => {
                self.notify_error(format!("Failed to list prompts: {e}"));
                Vec::new()
            }
        };
        if !self.prompt_creator_state.prompts.is_empty() {
            self.prompt_creator_state.selected_index = self
                .prompt_creator_state
                .selected_index
                .min(self.prompt_creator_state.prompts.len() - 1);
        } else {
            self.prompt_creator_state.selected_index = 0;
        }
    }

    /// The flattened hook rows of the daemon's hooks view. Asks the daemon
    /// for the view on first use (render never blocks on it) and returns an
    /// empty slice until it arrives.
    pub fn cached_claude_settings_rows(&mut self) -> &[crate::claude_config::HookRow] {
        match &self.cached_claude_hooks {
            Some(view) => {
                self.cached_hook_rows = crate::claude_config::flatten_hooks(&view.hooks);
            }
            None => {
                self.request_claude_hooks_refresh();
                self.cached_hook_rows.clear();
            }
        }
        &self.cached_hook_rows
    }

    /// Queue one `ListClaudeHooks` unless one was already asked for since the
    /// cache was cleared.
    pub fn request_claude_hooks_refresh(&mut self) {
        if !self.claude_hooks_requested {
            self.claude_hooks_requested = true;
            self.pending_lc_actions
                .push(crate::modalkit_types::LcAction::RefreshClaudeHooks);
        }
    }

    /// Store a hooks view the daemon returned (a list or a save).
    pub fn set_claude_hooks(&mut self, view: rsi_common::operator_config::ClaudeHooksView) {
        self.cached_hook_rows = crate::claude_config::flatten_hooks(&view.hooks);
        self.cached_claude_hooks = Some(view);
        self.mark_dirty();
    }

    /// The daemon's `~/.claude/skills/` listing (`ListSkills`). Asks the
    /// daemon on first use (render never blocks on it) and returns an empty
    /// slice until it arrives.
    pub fn cached_user_skills(&mut self) -> &[crate::claude_config::SkillEntry] {
        if self.cached_user_skills.is_none() && !self.claude_skills_requested {
            self.claude_skills_requested = true;
            self.pending_lc_actions
                .push(crate::modalkit_types::LcAction::RefreshClaudeSkills);
        }
        self.cached_user_skills.as_deref().unwrap_or(&[])
    }

    /// Store a skills listing the daemon returned.
    pub fn set_user_skills(&mut self, listing: &rsi_common::input_assets::ListSkillsResponseV1) {
        self.cached_user_skills = Some(crate::claude_config::skill_entries(listing));
        self.mark_dirty();
    }

    /// Drop the cached hooks view so the next read asks the daemon again.
    pub fn invalidate_claude_settings_cache(&mut self) {
        self.cached_claude_hooks = None;
        self.claude_hooks_requested = false;
        self.cached_hook_rows.clear();
    }

    pub fn push_current_overlay(&mut self) {
        if !matches!(self.overlay, OverlayState::None) {
            let current = std::mem::replace(&mut self.overlay, OverlayState::None);
            self.overlay_stack.push(current);
        }
        self.overlay_leader_pending = false;
    }

    pub fn restore_previous_overlay(&mut self) {
        self.overlay = self.overlay_stack.pop().unwrap_or(OverlayState::None);
        self.overlay_leader_pending = false;
    }

    pub fn previous_overlay(&self) -> Option<&OverlayState> {
        self.overlay_stack.last()
    }

    /// Returns `true` if any overlay (regular or input stack) is active.
    pub fn any_overlay_active(&self) -> bool {
        !matches!(self.overlay, OverlayState::None) || !self.input_overlays.is_empty()
    }

    /// Get a reference to the focused input overlay (if any).
    pub fn focused_input_overlay(&self) -> Option<&OverlayState> {
        self.input_overlays.get(self.focused_input_idx)
    }

    /// Get a mutable reference to the focused input overlay (if any).
    pub fn focused_input_overlay_mut(&mut self) -> Option<&mut OverlayState> {
        let idx = self.focused_input_idx;
        self.input_overlays.get_mut(idx)
    }

    /// Find an overlay-backed input surface by its stable overlay id.
    pub fn overlay_input_surface_mut(
        &mut self,
        overlay_id: Uuid,
    ) -> Option<&mut crate::input_surface::InputSurface> {
        match &mut self.overlay {
            OverlayState::Prompt {
                overlay_id: id,
                surface,
                ..
            }
            | OverlayState::InputModal {
                overlay_id: id,
                surface,
                ..
            } if *id == overlay_id => return Some(surface),
            _ => {}
        }

        self.input_overlays
            .iter_mut()
            .find_map(|overlay| match overlay {
                OverlayState::Prompt {
                    overlay_id: id,
                    surface,
                    ..
                } if *id == overlay_id => Some(surface),
                _ => None,
            })
    }

    /// Apply a completed prompt compilation result to the original launching surface.
    pub fn apply_prompt_compile_result(
        &mut self,
        overlay_id: Uuid,
        outcome: Result<crate::prompt_processor::CompileResult, String>,
        original_input: Option<String>,
    ) {
        let notification = {
            let Some(surface) = self.overlay_input_surface_mut(overlay_id) else {
                return;
            };

            surface.correction_in_flight = false;

            match outcome {
                Ok(compile_result) => {
                    let mut notification = None;
                    if !compile_result.layer_validation.all_present() {
                        let missing = compile_result.layer_validation.missing().join(", ");
                        notification = Some(format!("Compiler: weak layers [{missing}]"));
                    }

                    match &compile_result.contract {
                        crate::prompt_processor::OutputContract::Complete => {
                            if let Some(ref orig) = original_input {
                                surface.corrected_compile_context =
                                    Some(crate::input_surface::CompileContext {
                                        original_input: orig.clone(),
                                        contract_status: compile_result.contract.to_status_string(),
                                        layer_semantic: compile_result.layer_validation.semantic,
                                        layer_syntactic: compile_result.layer_validation.syntactic,
                                        layer_deictic: compile_result.layer_validation.deictic,
                                        layer_discourse: compile_result.layer_validation.discourse,
                                        layer_pragmatic: compile_result.layer_validation.pragmatic,
                                    });
                            }
                            surface.corrected_preview = Some(compile_result.compiled);
                        }
                        crate::prompt_processor::OutputContract::Incomplete { criterion } => {
                            if notification.is_none() {
                                notification = Some(format!("Compiled (INCOMPLETE: {criterion})"));
                            }
                            if let Some(ref orig) = original_input {
                                surface.corrected_compile_context =
                                    Some(crate::input_surface::CompileContext {
                                        original_input: orig.clone(),
                                        contract_status: compile_result.contract.to_status_string(),
                                        layer_semantic: compile_result.layer_validation.semantic,
                                        layer_syntactic: compile_result.layer_validation.syntactic,
                                        layer_deictic: compile_result.layer_validation.deictic,
                                        layer_discourse: compile_result.layer_validation.discourse,
                                        layer_pragmatic: compile_result.layer_validation.pragmatic,
                                    });
                            }
                            surface.corrected_preview = Some(compile_result.compiled);
                        }
                        crate::prompt_processor::OutputContract::Error { kind, message } => {
                            notification = Some(format!("Compile ERROR [{kind}]: {message}"));
                        }
                        _ => {
                            notification =
                                Some("Compile result: unknown contract variant".to_string());
                        }
                    }

                    notification
                }
                Err(err) => {
                    if let Some(desc) = err.strip_prefix("Ambiguous intent: ") {
                        surface.corrected_preview = Some(format!("CLARIFY:\n- {desc}"));
                        None
                    } else {
                        Some(format!("Prompt compilation failed: {err}"))
                    }
                }
            }
        };

        if let Some(message) = notification {
            self.notify(message);
        }
    }

    /// Apply a completed AI command result to the original launching surface.
    pub fn apply_ai_command_result(
        &mut self,
        source: crate::types::AiAssistantSource,
        outcome: Result<String, String>,
    ) {
        match outcome {
            Ok(transformed) => match source {
                crate::types::AiAssistantSource::InputBar(session_id) => {
                    if let Some(state) = self.sessions.get_mut(&session_id) {
                        state.input_bar.surface.corrected_preview = Some(transformed);
                    }
                }
                crate::types::AiAssistantSource::OverlaySurface(overlay_id) => {
                    if let Some(surface) = self.overlay_input_surface_mut(overlay_id) {
                        surface.corrected_preview = Some(transformed);
                    }
                }
            },
            Err(err) => self.notify(format!("AI command failed: {err}")),
        }
    }

    /// Remove the focused input overlay and adjust the focus index.
    pub fn remove_focused_input_overlay(&mut self) -> Option<OverlayState> {
        if self.focused_input_idx >= self.input_overlays.len() {
            return None;
        }
        let removed = self.input_overlays.remove(self.focused_input_idx);
        if self.input_overlays.is_empty() {
            self.focused_input_idx = 0;
        } else {
            self.focused_input_idx = self.focused_input_idx.min(self.input_overlays.len() - 1);
        }
        Some(removed)
    }

    pub(crate) fn provider_label(provider: SessionProvider) -> &'static str {
        match provider {
            SessionProvider::Claude => "Claude",
            SessionProvider::Codex => "Codex",
            SessionProvider::Pioneer => "Pioneer",
            SessionProvider::OpenRouter => "OpenRouter",
            SessionProvider::Bedrock => "Bedrock",
            SessionProvider::Local => "Local",
            SessionProvider::Antigravity => "Antigravity",
            SessionProvider::CodexAppServer => "Codex(AS)",
            SessionProvider::Harness => "Harness",
            _ => "?",
        }
    }

    pub(crate) fn remaining_docreg_launches(
        &mut self,
        session_id: Uuid,
        commands: &[DocregCommandOccurrence],
    ) -> Vec<DocregCommandOccurrence> {
        let progress = self.docreg_launch_progress.entry(session_id).or_default();
        commands
            .iter()
            .filter(|command| !progress.accepted.contains(*command))
            .cloned()
            .collect()
    }

    pub(crate) fn record_docreg_launch_accepted(
        &mut self,
        session_id: Uuid,
        command: DocregCommandOccurrence,
    ) {
        self.docreg_launch_progress
            .entry(session_id)
            .or_default()
            .accepted
            .insert(command);
    }

    pub(crate) fn docreg_launches_complete(
        &self,
        session_id: Uuid,
        commands: &[DocregCommandOccurrence],
    ) -> bool {
        self.docreg_launch_progress
            .get(&session_id)
            .is_none_or(|progress| {
                commands.is_empty() || commands.iter().all(|c| progress.accepted.contains(c))
            })
    }

    pub(crate) fn docreg_restore_required(&self, session_id: Uuid) -> bool {
        self.docreg_launch_progress
            .get(&session_id)
            .is_some_and(|progress| progress.restore_required)
    }

    pub(crate) fn set_docreg_restore_required(&mut self, session_id: Uuid, required: bool) {
        self.docreg_launch_progress
            .entry(session_id)
            .or_default()
            .restore_required = required;
    }

    pub(crate) fn clear_docreg_launch_progress(&mut self, session_id: Uuid) {
        self.docreg_launch_progress.remove(&session_id);
    }

    pub fn is_provider_available(&self, provider: SessionProvider) -> bool {
        self.provider_availability
            .get(&provider)
            .copied()
            .unwrap_or(true)
    }

    /// #1380: whether the daemon's `served_methods` lets `feature` be offered.
    /// With no list from the daemon every feature is offered and an unserved
    /// method shows the daemon's one line, as before the field existed.
    pub(crate) fn feature_offered(&self, feature: crate::served_methods::DaemonFeature) -> bool {
        feature.offered(self.client.socket_path())
    }

    /// Whether the daemon is a seed daemon, which sandboxes every launch: its
    /// capabilities answer carried a `served_methods` list, the same sign the
    /// terminal uses to tell it apart elsewhere. The launch sandbox is then
    /// fixed on; with no list (an older daemon) it stays the operator's choice
    /// gated by the daemon's `sandbox` capability.
    pub(crate) fn sandbox_fixed_on(&self) -> bool {
        crate::served_methods::lists_served_methods(self.client.socket_path())
    }

    /// The one line a Sandbox toggle answers on a seed daemon.
    pub(crate) const SANDBOX_FIXED_NOTICE: &'static str = "Sandbox is always on for this daemon";

    /// #4948: seed provider availability from a health reply while it is
    /// pending. A degraded reply means "daemon alive, details stale": it
    /// keeps the current values and leaves the seed pending.
    pub(crate) fn apply_provider_availability(
        &mut self,
        availability: Option<[(SessionProvider, bool); 9]>,
    ) {
        if !self.provider_availability_pending {
            return;
        }
        if let Some(availability) = availability {
            // The pickers offer only the providers the daemon says it can run.
            crate::provider_profile_view::set_daemon_providers(Some(
                availability
                    .iter()
                    .filter(|(_, available)| *available)
                    .map(|(provider, _)| *provider)
                    .collect(),
            ));
            self.provider_availability.extend(availability);
            self.provider_availability_pending = false;
        }
    }

    pub(crate) fn apply_session_events(
        state: &mut crate::types::SessionState,
        mut events: Vec<rsi_common::types::ConversationEvent>,
        mode: EventApplyMode,
        workflows: &HashMap<Uuid, rsi_common::types::Workflow>,
        // P1.3: pre-resolved effective topology for `state.session.id`.
        // Caller must invoke `App::effective_topology(session_id)` before
        // taking the `&mut state` borrow that lands here, since the helper
        // needs `&self.sessions` and the mutable session borrow conflicts
        // otherwise. `None` means no Epic ancestor carried a topology
        // (the common case for ad-hoc sessions).
        effective_topology: Option<Uuid>,
    ) -> bool {
        let mut changed = false;
        match mode {
            EventApplyMode::Replace => {
                let needs_update = state.events.len() != events.len()
                    || state.events.last().map(|e| e.id) != events.last().map(|e| e.id);
                if needs_update {
                    state.events = events;
                    changed = true;
                }
            }
            EventApplyMode::Append => {
                let mut appended = false;
                let mut last_sequence = state
                    .last_sequence
                    .or_else(|| state.events.last().map(|e| e.sequence));
                for event in events.drain(..) {
                    if let Some(seq) = last_sequence {
                        if event.sequence <= seq {
                            continue;
                        }
                    }
                    last_sequence = Some(event.sequence);
                    state.events.push(event);
                    appended = true;
                }
                if appended {
                    changed = true;
                }
            }
        }

        if changed {
            state.events_generation += 1;
            state.last_sequence = state.events.last().map(|e| e.sequence);
        }

        // Arm the formulation reveal when a new renderable event arrives while
        // the session is active (Running/Starting). The renderer drops it
        // unplayed when `UserSettings::formulation_anim_enabled` is off.
        if changed && matches!(mode, EventApplyMode::Append) {
            let is_active = matches!(
                state.session.status,
                rsi_common::types::SessionStatus::Running
                    | rsi_common::types::SessionStatus::Starting,
            );
            if is_active {
                if let Some((idx, event)) = state.events.iter().enumerate().last() {
                    let renderable = matches!(
                        event.event_type,
                        rsi_common::types::EventType::Message
                            | rsi_common::types::EventType::ToolUse
                            | rsi_common::types::EventType::ToolResult,
                    );
                    if renderable {
                        state.formulation = Some(crate::types::FormulationState {
                            event_index: idx,
                            started_at_ms: chrono::Utc::now().timestamp_millis(),
                        });
                    }
                }
            }
        }

        // Derive pipeline commands from workflow stage.
        // This runs unconditionally because workflow stage can change independently
        // of conversation events (e.g. daemon detects artifact after session completes).
        // P1.3: read effective topology (Epic-rooted derive-on-read) instead of
        // `state.session.workflow_id`, which is `None` on every spawned child
        // after the kill-the-copy change.
        let mut commands = conversation_docregblock_contents(&state.events);
        if let Some(wf_id) = effective_topology {
            if let Some(workflow) = workflows.get(&wf_id) {
                match workflow.stage {
                    rsi_common::types::WorkflowStage::ResearchComplete => {
                        if let Some(ref path) = workflow.artifact_path {
                            let command = format!("/plan @{}", path);
                            if !commands.contains(&command) {
                                commands.push(command);
                            }
                        }
                    }
                    rsi_common::types::WorkflowStage::PlanComplete => {
                        if let Some(ref path) = workflow.artifact_path {
                            let command = format!("/implement @{}", path);
                            if !commands.contains(&command) {
                                commands.push(command);
                            }
                        }
                    }
                    rsi_common::types::WorkflowStage::ImplementComplete => {
                        let command = "/merge_ready".to_string();
                        if !commands.contains(&command) {
                            commands.push(command);
                        }
                    }
                    _ => {}
                }
            }
        }
        if state.docregblock_contents != commands {
            state.docregblock_contents = commands;
            changed = true;
        }

        changed
    }

    // === Modal geometry helpers ===

    /// Returns the persistence key for the active overlay's geometry, if supported.
    pub fn current_overlay_geometry_key(&self) -> Option<String> {
        // Check primary overlay first
        if let OverlayState::Prompt { purpose, .. } = &self.overlay {
            return Some(Self::geometry_key_for_purpose(purpose));
        }
        if matches!(self.overlay, OverlayState::InputModal { .. }) {
            return Some("InputModal".to_string());
        }
        if !matches!(self.overlay, OverlayState::None) {
            return Self::regular_overlay_geometry_key(&self.overlay).map(str::to_string);
        }
        // Then check focused input overlay
        if let Some(OverlayState::Prompt { purpose, .. }) = self.focused_input_overlay() {
            return Some(Self::geometry_key_for_purpose(purpose));
        }
        if matches!(
            self.focused_input_overlay(),
            Some(OverlayState::InputModal { .. })
        ) {
            return Some("InputModal".to_string());
        }
        None
    }

    /// Stable saved-geometry key for each standalone overlay window.
    /// Drawers and gutter focus are pane surfaces, so they keep their layout.
    pub(crate) fn regular_overlay_geometry_key(overlay: &OverlayState) -> Option<&'static str> {
        Some(match overlay {
            OverlayState::ThemePicker { .. } => "ThemePicker",
            OverlayState::ThemeRoleEditor { .. } => "ThemeRoleEditor",
            OverlayState::TextAreaBgEditor { .. } => "TextAreaBgEditor",
            OverlayState::DaemonTextEditor { .. } => "DaemonTextEditor",
            OverlayState::ProjectPicker { .. } => "ProjectPicker",
            OverlayState::KeybindingsHelp { .. } => "KeybindingsHelp",
            OverlayState::SortPicker { .. } => "SortPicker",
            OverlayState::PromptPreview { .. } => "PromptPreview",
            OverlayState::SourceWorktreeSettlement(..) => "SourceWorktreeSettlement",
            OverlayState::SatelliteRegistry(..) => "SatelliteRegistry",
            OverlayState::ManagerTree(..) => "ManagerTree",
            OverlayState::Fleet(..) => "Fleet",
            OverlayState::StandingDirectives(..) => "StandingDirectives",
            OverlayState::GlobalManagerWorkspace(..) => "GlobalManagerWorkspace",
            OverlayState::GlobalDashboard(..) => "GlobalDashboard",
            OverlayState::HarnessManagerV2(..) => "HarnessManagerV2",
            OverlayState::HarnessManagerScope(..) => "HarnessManagerScope",
            OverlayState::TrashBrowser { .. } => "TrashBrowser",
            OverlayState::NotificationBrowser { .. } => "NotificationBrowser",
            OverlayState::ProjectForm { .. } => "ProjectForm",
            OverlayState::ProviderForm { .. } => "ProviderForm",
            OverlayState::HookForm { .. } => "HookForm",
            OverlayState::HookConflictPrompt { .. } => "HookConflictPrompt",
            OverlayState::BudgetPolicyForm { .. } => "BudgetPolicyForm",
            OverlayState::ProviderCredentialForm { .. } => "ProviderCredentialForm",
            OverlayState::McpServerForm { .. } => "McpServerForm",
            OverlayState::McpServerSecretForm { .. } => "McpServerSecretForm",
            OverlayState::SkillPreview { .. } => "SkillPreview",
            OverlayState::TodoPopup(..) => "TodoPopup",
            OverlayState::Diagnostics => "Diagnostics",
            OverlayState::MemorySearch { .. } => "MemorySearch",
            OverlayState::RenameSession { .. } => "RenameSession",
            OverlayState::QuestionModal { .. } => "QuestionModal",
            OverlayState::AiCommand { .. } => "AiCommand",
            OverlayState::AiChat { .. } => "AiChat",
            OverlayState::GraphReview { .. } => "GraphReview",
            OverlayState::Telescope { .. } => "Telescope",
            OverlayState::CommandPalette { .. } => "CommandPalette",
            OverlayState::Dialectic { .. } => "Dialectic",
            OverlayState::ScheduleBrowser { .. } => "ScheduleBrowser",
            OverlayState::ScheduleForm { .. } => "ScheduleForm",
            OverlayState::Terminal => "Terminal",
            OverlayState::RatingOverlay { .. } => "RatingOverlay",
            OverlayState::SessionInfoPanel { .. } => "SessionInfoPanel",
            OverlayState::ModelSwitch(..) => "ModelSwitch",
            OverlayState::SandboxDiff(..) => "SandboxDiff",
            OverlayState::SeedMemory(..) => "SeedMemory",
            OverlayState::CreateEntityForm { .. } => "CreateEntityForm",
            OverlayState::ParentPicker { .. } => "ParentPicker",
            OverlayState::None
            | OverlayState::Prompt { .. }
            | OverlayState::InputModal { .. }
            | OverlayState::FileExplorer(..)
            | OverlayState::OperatorNotices(..)
            | OverlayState::TopologyExperiments(..)
            | OverlayState::RecentCompletions { .. } => return None,
        })
    }

    /// Convert a PromptPurpose to its geometry persistence key.
    pub fn geometry_key_for_purpose(purpose: &crate::types::PromptPurpose) -> String {
        match purpose {
            crate::types::PromptPurpose::Blank => "Blank".to_string(),
            crate::types::PromptPurpose::ContinueSession(_) => "ContinueSession".to_string(),
            // Phase 4: typed-leaf prompts share a geometry slot per kind so
            // window position is stable across creations of the same kind.
            crate::types::PromptPurpose::CreateTyped { kind, .. } => {
                format!("CreateTyped:{:?}", kind)
            }
        }
    }

    /// Look up the geometry for the active overlay, returning defaults if absent.
    pub fn current_overlay_geometry(&self) -> crate::types::ModalGeometry {
        self.current_overlay_geometry_key()
            .and_then(|key| self.modal_geometries.get(&key).cloned())
            .unwrap_or_default()
    }

    /// Adjust the active overlay's geometry by the given deltas and persist.
    pub fn adjust_overlay_geometry(&mut self, ddx: i16, ddy: i16, ddw: i16, ddh: i16) {
        if let Some(key) = self.current_overlay_geometry_key() {
            let geom = self.modal_geometries.entry(key).or_default();
            geom.dx += ddx;
            geom.dy += ddy;
            geom.dw += ddw;
            geom.dh += ddh;
            crate::state::PersistedState::capture(self).save();
        }
    }

    /// Reset the active overlay's geometry to defaults.
    pub fn reset_overlay_geometry(&mut self) {
        if let Some(key) = self.current_overlay_geometry_key() {
            self.modal_geometries.remove(&key);
            crate::state::PersistedState::capture(self).save();
        }
    }
}

/// Returns the default effort level for a given model, or `None` if effort is not supported.
fn default_effort_for_model(model: Option<&str>) -> Option<String> {
    rsi_common::model_utils::default_effort_level(model?).map(|s| s.to_string())
}
