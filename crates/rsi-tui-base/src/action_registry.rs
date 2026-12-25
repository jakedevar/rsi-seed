//! Shared action identity, metadata, context, and availability policy.
//!
//! Split out of `rsi` by #4228 slice 3: the descriptors, bindings, help routes
//! and availability policy over a captured `ActionContext` live here; `rsi`'s
//! `action_registry` re-exports them and keeps what reads `App` or
//! `OverlayState` (`ActionContextFromApp::from_app`, `overlay_help_routing`,
//! `request_from_lc_action`, `all_commands_sections`).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use uuid::Uuid;

use crate::served_methods::{DaemonFeature, HiddenFeatures};
use crate::settings_registry::SettingsSection;

use crate::types::{DAEMON_FEATURE_SECTIONS, InputMode, Pane, SessionListZone, SettingsFocus};
use crate::ui::theme_roles::ThemeRole;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ActionId {
    ContextHelp,
    AllCommands,
    OpenManual,
    MoveDown,
    MoveUp,
    JumpTop,
    JumpBottom,
    Search,
    Open,
    Close,
    NavigateBack,
    NavigateForward,
    ToggleSetting,
    SettingsAdd,
    SettingsDelete,
    SettingsEnable,
    SettingsMoveColumnUp,
    SettingsMoveColumnDown,
    SettingsStepNext,
    SettingsStepPrevious,
    SettingsPreviousCategory,
    SettingsNextCategory,
    SettingsApply,
    SettingsRefresh,
    ProviderKeySet,
    ProviderKeyRotate,
    ProviderKeyCheck,
    ProviderKeyImport,
    SettingsSearch,
    SettingsNextMatch,
    SettingsPrevMatch,
    Refresh,
    OpenThemePicker,
    OpenIssuesWorkspace,
    OpenIssueNumber,
    EditThemeRole,
    ResetThemeRole,
    ResetActiveTheme,
    IssueOpenSession,
    IssueRefresh,
    IssueSelectFormValue,
    IssueRetryMutation,
    IssueInspectorNextSection,
    IssueInspectorPreviousPage,
    IssueInspectorNextPage,
    IssueNew,
    IssueEdit,
    IssueStatus,
    IssueReopen,
    IssuePriority,
    IssueAssignee,
    IssueLabels,
    IssueDependencies,
    IssueReloadLatest,
    IssueRebaseDraft,
    IssueArmCancel,
    IssueCancel,
    IssueArchive,
    IssueConfirmArchive,
    IssueRestore,
    IssueYankArm,
    IssueCopyUuid,
    IssueCopyNumber,
    IssueSearch,
    IssueGoToNumber,
    IssueOperatorFilter,
    IssueDetailNext,
    IssueDetailPrevious,
    IssueDetailActivate,
    IssueDetailBack,
    IssueFilter,
    IssueSort,
    IssueJumpArm,
    IssueJumpStart,
    IssueJumpEnd,
    IssueBoardToggle,
    IssueBoardColumnLeft,
    IssueBoardColumnRight,
    IssueBoardMoveLeft,
    IssueBoardMoveRight,
    IssueBoardMoveUp,
    IssueBoardMoveDown,
    IssueBoardDone,
    IssueBoardLanes,
    IssueBoardWipLimit,
    ScheduleNew,
    ScheduleEdit,
    ScheduleToggle,
    ScheduleTrigger,
    ScheduleArmDelete,
    ScheduleDelete,
    ScheduleRefresh,
    ScheduleToggleHistory,
    ScheduleLoadMore,
    ThemeRoleCommit,
    ThemeRoleReset,
    InterruptSession,
    HardInterruptSession,
    DowngradeOperatorPause,
    ClearOperatorPause,
    ClearProviderUsageHold,
    ContinueSession,
    TogglePin,
    ArchiveSession,
    UnarchiveSession,
    AscendHierarchy,
    CopySessionUuid,
    DeleteSession,
    RotateSession,
    AbandonRotation,
    ExternalReports,
    SeedMemory,
    Archives,
    Model,
    Sessions,
    Alerts,
    Quit,
    Projects,
    Project,
    Blank,
    ProjectNew,
    ProjectEdit,
    ProjectDelete,
    Intake,
    GotoSession,
    AwsSetup,
    ContextCap,
    WorkerContextCap,
    LaunchAllow,
    OpenRouterRoute,
    SettingsCommand,
    StopAll,
    Hooks,
    Skills,
    Diagnostics,
    Terminal,
    Rate,
    Split,
    VSplit,
    ClosePane,
    OnlyPane,
    TabNew,
    TabClose,
    TabNext,
    TabPrev,
    SearchNext,
    SearchPrev,
    NextAttention,
    PrevAttention,
    JumpAttention,
    NextLabelGroup,
    PrevLabelGroup,
    GoToMainZone,
    GoToJobsZone,
    RecentCompletions,
    NavigateRight,
    AscendOrBack,
    SortPicker,
    Trash,
    EnterInputInsert,
    EnterSessionNormal,
    PromptPreview,
    NextUserMessage,
    PrevUserMessage,
    OpenFold,
    CloseFold,
    ToggleFold,
    CloseAllFolds,
    OpenAllFolds,
    ToggleSystemEvents,
    ToggleThinkingEvents,
    ToggleDaemonNotices,
    SessionInfo,
    RenameSession,
    ModelDropdown,
    SwitchSessionModel,
    SandboxDiff,
    ReassignProject,
    ToggleRotation,
    TodoPanel,
    TodoNext,
    TodoPrev,
    TodoOpenLink,
    TodoDone,
    TodoDismiss,
    TodoCopy,
    TodoRun,
    TodoCopyAll,
    TodoAcknowledge,
    TodoPopup,
    TodoUndo,
    CommitAndPush,
    OpenSessionInNewTab,
    GitPanel,
    Btop,
    FileExplorer,
    Telescope,
    OpenRecentFile,
    PromptCreator,
    CommandPalette,
    QuestionModal,
    ScheduleBrowserOpen,
    CreateGroup,
    CreateEpic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ActionRoute {
    Normal,
    Settings,
    IssueTracker,
    ScheduleBrowser,
    ThemeRoleEditor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionBinding {
    pub sequence: &'static str,
    pub route: ActionRoute,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionPayload {
    None,
    Uuid(Uuid),
    Index(usize),
    ThemeRole(ThemeRole),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionRequest {
    pub id: ActionId,
    pub payload: ActionPayload,
}

impl ActionRequest {
    pub const fn plain(id: ActionId) -> Self {
        Self {
            id,
            payload: ActionPayload::None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AvailabilitySelector {
    Always,
    ContextHelp,
    SessionList,
    Settings,
    IssueTracker,
    IssueLocal,
    IssueLocalSelection,
    IssueLocalActiveSelection,
    IssueLocalDependencySelection,
    IssueLocalTerminalSelection,
    IssueLocalArchivedTerminalSelection,
    IssueCancelConfirmation,
    IssueArchiveConfirmation,
    IssueSelection,
    IssueLinkedSession,
    IssueStaleEditor,
    IssueRefresh,
    IssueFormSelection,
    IssueRetryMutation,
    IssueLocalInspector,
    /// #5433: the Local tab shows the board, its table hidden.
    IssueBoard,
    /// The board with a selected card that a move may write.
    IssueBoardSelection,
    /// `IssueLocalActiveSelection` in the table view only (its key moves the board cursor).
    IssueLocalTableActiveSelection,
    ScheduleBrowser,
    ScheduleSelection,
    SchedulePendingDelete,
    ThemeRoleEditor,
    ThemeRoleOverride,
    Connected,
    ContextualOpen,
    SettingsSurface,
    SettingsCategories,
    SettingsItems,
    SettingsForward,
    SettingsEditable,
    SettingsAdd,
    SettingsDelete,
    SettingsEnable,
    SettingsMoveColumn,
    SettingsApply,
    SettingsRefresh,
    ProviderKeys,
    Navigation,
    SessionListConnected,
    ContinueSessionMutation,
    RunningLeafSessionMutation,
    PinSessionMutation,
    ArchiveSessionMutation,
    ArchivedSessionListMutation,
    HierarchyAscend,
    CopySessionUuid,
    ScheduleMutation,
}

#[derive(Debug, Clone, Copy)]
pub struct ActionDescriptor {
    pub id: ActionId,
    pub label: &'static str,
    /// One operator-facing sentence: the manual body text and the
    /// all-commands row text. `label` stays the short name.
    pub summary: &'static str,
    pub category: &'static str,
    pub bindings: &'static [ActionBinding],
    pub command_aliases: &'static [&'static str],
    pub command_argument: CommandArgument,
    pub availability: AvailabilitySelector,
    pub show_in_help: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandArgument {
    None,
    Optional,
    Required,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionAvailability {
    Available(ActionRequest),
    Unavailable { reason: &'static str },
}

#[derive(Debug, Clone, Copy)]
pub struct AvailableAction {
    pub descriptor: &'static ActionDescriptor,
    pub request: ActionRequest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionSurface {
    SessionList,
    Settings,
    IssueTracker,
    ScheduleBrowser,
    ThemeRoleEditor,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelpOrigin {
    SessionList,
    SessionDetail,
    PromptCreator,
    InputOverlay,
    /// An overlay state with no discovery catalog route; the exemption names
    /// why and where its keys are documented.
    OverlayExempt(OverlayHelpExemption),
    /// An overlay whose own handler is described by `OVERLAY_HELP_ROUTES`.
    OverlayClass(OverlayHelpClass),
    SettingsCategories,
    SettingsItems,
    IssueTracker,
    ScheduleBrowser,
    ThemeRoleEditor,
    Other,
}

impl HelpOrigin {
    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            Self::OverlayClass(class) => {
                overlay_help_route(class).map_or("Active Overlay", |route| route.title)
            }
            Self::SessionList => "Session List",
            Self::SessionDetail => "Session Detail",
            Self::PromptCreator => "Prompt Creator",
            Self::InputOverlay => "Input Overlay",
            Self::OverlayExempt(_) => "Active Overlay",
            Self::SettingsCategories => "Settings / Categories",
            Self::SettingsItems => "Settings / Items",
            Self::IssueTracker => "Issues",
            Self::ScheduleBrowser => "Scheduled Jobs",
            Self::ThemeRoleEditor => "Theme Role Editor",
            Self::Other => "Current View",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionMode {
    Normal,
    Text,
    Search,
    PendingDelete,
    PendingArchive,
    PendingYank,
    PendingJump,
    RoleEdit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionPane {
    SessionList,
    SessionDetail,
    Settings,
    PromptCreator,
    Issues,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionFocus {
    SessionList,
    SessionDetail,
    DetailListProxy,
    SettingsCategories,
    SettingsItems,
    PromptCreator,
    IssueList,
    ScheduleList,
    ThemeRoleInput,
    ThemeRoleCommitted,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionSelectionKind {
    Session,
    SettingRow,
    Issue,
    ScheduledJob,
    ThemeRole,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionIssueStatus {
    Active,
    Terminal,
    Other,
}

/// The help-context pane kind of a layout pane (`None` when no pane is focused).
pub fn pane_kind(pane: Option<&Pane>) -> ActionPane {
    match pane {
        Some(Pane::SessionList { .. }) => ActionPane::SessionList,
        Some(Pane::SessionDetail { .. }) => ActionPane::SessionDetail,
        Some(Pane::Settings) => ActionPane::Settings,
        Some(Pane::PromptCreator) => ActionPane::PromptCreator,
        Some(Pane::Issues(_)) => ActionPane::Issues,
        None => ActionPane::None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionContext {
    pub surface: ActionSurface,
    pub origin: HelpOrigin,
    pub mode: ActionMode,
    pub input_mode: InputMode,
    pub focus: ActionFocus,
    /// Physical focused pane and interaction-proxied pane are intentionally distinct.
    pub physical_pane: ActionPane,
    pub interaction_pane: ActionPane,
    pub active_tab_index: usize,
    pub project_id: Option<Uuid>,
    pub session_list_zone: Option<SessionListZone>,
    /// Focused detail has empty normal-mode input and a selected list row.
    pub session_detail_actions_available: bool,
    pub hierarchy_descended: bool,
    pub help_search_active: bool,
    pub role_editor_text_entry: bool,
    pub overlay_blocks_normal_actions: bool,
    pub operator: bool,
    pub connected: bool,
    pub authoritative_config_ready: bool,
    pub storage_refresh_in_flight: bool,
    pub batch_fetch_supported: bool,
    pub push_supported: bool,
    pub memory_search_supported: bool,
    pub sandbox_supported: bool,
    pub has_selection: bool,
    pub selection_kind: ActionSelectionKind,
    pub selected_id: Option<Uuid>,
    pub selected_session_kind: Option<rsi_common::types::SessionKind>,
    pub selected_session_status: Option<rsi_common::types::SessionStatus>,
    pub selected_session_pinned: bool,
    pub selected_session_leaf: bool,
    pub selected_session_container: bool,
    pub selected_session_has_lead: bool,
    pub selected_issue_session_id: Option<Uuid>,
    pub selected_issue_status: Option<ActionIssueStatus>,
    pub selected_issue_archived: Option<bool>,
    pub issue_loading: bool,
    pub issue_tab: Option<crate::types::IssueWorkspaceTab>,
    pub issue_stale_editor: bool,
    pub issue_form_selectable: bool,
    pub issue_retry_pending: bool,
    pub issue_inspector: bool,
    /// #5433: the Local tab shows the kanban board.
    pub issue_board: bool,
    pub selected_schedule_enabled: Option<bool>,
    pub schedule_loading: bool,
    pub selected_theme_role: Option<ThemeRole>,
    pub selected_theme_role_overridden: bool,
    pub settings_selected_index: usize,
    pub settings_category: SettingsSection,
    pub settings_focus: SettingsFocus,
    pub settings_row_exists: bool,
    pub settings_row_editable: bool,
    pub settings_row_deletable: bool,
    pub settings_row_enableable: bool,
    /// The selected row is a numeric daemon setting: `-` / `+` step it
    /// like a slider, staged until `w` (#3468); `h` / `l` only move focus.
    pub settings_row_numeric: bool,
    /// Staged Settings edits not yet applied (#2241).
    pub settings_pending: usize,
    /// The later features the daemon's `served_methods` takes away (#1380);
    /// empty when the daemon sent no list.
    pub hidden_features: HiddenFeatures,
}

impl Default for ActionContext {
    fn default() -> Self {
        Self {
            surface: ActionSurface::Other,
            origin: HelpOrigin::Other,
            mode: ActionMode::Normal,
            input_mode: InputMode::Normal,
            focus: ActionFocus::None,
            physical_pane: ActionPane::None,
            interaction_pane: ActionPane::None,
            active_tab_index: 0,
            project_id: None,
            session_list_zone: None,
            session_detail_actions_available: false,
            hierarchy_descended: false,
            help_search_active: false,
            role_editor_text_entry: false,
            overlay_blocks_normal_actions: false,
            operator: true,
            connected: true,
            authoritative_config_ready: true,
            storage_refresh_in_flight: false,
            batch_fetch_supported: true,
            push_supported: false,
            memory_search_supported: false,
            sandbox_supported: false,
            has_selection: false,
            selection_kind: ActionSelectionKind::None,
            selected_id: None,
            selected_session_kind: None,
            selected_session_status: None,
            selected_session_pinned: false,
            selected_session_leaf: false,
            selected_session_container: false,
            selected_session_has_lead: false,
            selected_issue_session_id: None,
            selected_issue_status: None,
            selected_issue_archived: None,
            issue_loading: false,
            issue_tab: None,
            issue_stale_editor: false,
            issue_form_selectable: false,
            issue_retry_pending: false,
            issue_inspector: false,
            issue_board: false,
            selected_schedule_enabled: None,
            schedule_loading: false,
            selected_theme_role: None,
            selected_theme_role_overridden: false,
            settings_selected_index: 0,
            settings_category: SettingsSection::ThemeColors,
            settings_focus: SettingsFocus::Categories,
            settings_row_exists: false,
            settings_row_editable: false,
            settings_row_deletable: false,
            settings_row_enableable: false,
            settings_row_numeric: false,
            settings_pending: 0,
            hidden_features: HiddenFeatures::default(),
        }
    }
}

const fn binding(sequence: &'static str, route: ActionRoute) -> ActionBinding {
    ActionBinding { sequence, route }
}

const CONTEXT_HELP: &[ActionBinding] = &[
    binding("?", ActionRoute::Normal),
    binding("Ctrl-Alt-G", ActionRoute::Normal),
    binding("Ctrl-Alt-G", ActionRoute::Settings),
    binding("?", ActionRoute::Settings),
    binding("Ctrl-Alt-G", ActionRoute::IssueTracker),
    binding("?", ActionRoute::IssueTracker),
    binding("Ctrl-Alt-G", ActionRoute::ScheduleBrowser),
    binding("?", ActionRoute::ScheduleBrowser),
    binding("Ctrl-Alt-G", ActionRoute::ThemeRoleEditor),
    binding("?", ActionRoute::ThemeRoleEditor),
];
const MOVE_DOWN: &[ActionBinding] = &[
    binding("j", ActionRoute::Normal),
    binding("j", ActionRoute::Settings),
    binding("j", ActionRoute::IssueTracker),
    binding("j", ActionRoute::ScheduleBrowser),
];
const MOVE_UP: &[ActionBinding] = &[
    binding("k", ActionRoute::Normal),
    binding("k", ActionRoute::Settings),
    binding("k", ActionRoute::IssueTracker),
    binding("k", ActionRoute::ScheduleBrowser),
];
const JUMP_TOP: &[ActionBinding] = &[binding("gg", ActionRoute::Normal)];
const JUMP_BOTTOM: &[ActionBinding] = &[binding("G", ActionRoute::Normal)];
const OPEN: &[ActionBinding] = &[
    binding("Enter", ActionRoute::Normal),
    binding("L", ActionRoute::Normal),
    binding("Enter", ActionRoute::Settings),
];
const SETTINGS_BACK: &[ActionBinding] = &[binding("h", ActionRoute::Settings)];
const SETTINGS_FORWARD: &[ActionBinding] = &[binding("l", ActionRoute::Settings)];
const SETTINGS_PREVIOUS_CATEGORY: &[ActionBinding] = &[binding("Left", ActionRoute::Settings)];
const SETTINGS_NEXT_CATEGORY: &[ActionBinding] = &[binding("Right", ActionRoute::Settings)];
const SETTINGS_TOGGLE: &[ActionBinding] = &[binding("Space", ActionRoute::Settings)];
const SETTINGS_ADD: &[ActionBinding] = &[binding("a", ActionRoute::Settings)];
const SETTINGS_DELETE_ITEM: &[ActionBinding] = &[binding("d", ActionRoute::Settings)];
const SETTINGS_ENABLE: &[ActionBinding] = &[binding("e", ActionRoute::Settings)];
const SETTINGS_MOVE_COLUMN_UP: &[ActionBinding] = &[binding("K", ActionRoute::Settings)];
const SETTINGS_MOVE_COLUMN_DOWN: &[ActionBinding] = &[binding("J", ActionRoute::Settings)];
const SETTINGS_STEP_NEXT: &[ActionBinding] = &[binding("+", ActionRoute::Settings)];
const SETTINGS_STEP_PREVIOUS: &[ActionBinding] = &[binding("-", ActionRoute::Settings)];
const SETTINGS_APPLY: &[ActionBinding] = &[binding("w", ActionRoute::Settings)];
const SETTINGS_REFRESH: &[ActionBinding] = &[binding("R", ActionRoute::Settings)];
const PROVIDER_KEY_SET: &[ActionBinding] = &[binding("s", ActionRoute::Settings)];
const PROVIDER_KEY_ROTATE: &[ActionBinding] = &[binding("r", ActionRoute::Settings)];
const PROVIDER_KEY_CHECK: &[ActionBinding] = &[binding("c", ActionRoute::Settings)];
const PROVIDER_KEY_IMPORT: &[ActionBinding] = &[binding("i", ActionRoute::Settings)];
const SETTINGS_SEARCH: &[ActionBinding] = &[binding("/", ActionRoute::Settings)];
const SETTINGS_NEXT_MATCH: &[ActionBinding] = &[binding("n", ActionRoute::Settings)];
const SETTINGS_PREV_MATCH: &[ActionBinding] = &[binding("N", ActionRoute::Settings)];
const NORMAL_SEARCH: &[ActionBinding] = &[binding("/", ActionRoute::Normal)];
const NORMAL_REFRESH: &[ActionBinding] = &[binding("r", ActionRoute::Normal)];
const NORMAL_THEME_PICKER: &[ActionBinding] = &[binding("<Space>T", ActionRoute::Normal)];
const NORMAL_ISSUES_WORKSPACE: &[ActionBinding] = &[binding("<Space>i", ActionRoute::Normal)];
const NORMAL_INTERRUPT: &[ActionBinding] = &[binding("x", ActionRoute::Normal)];
const NORMAL_HARD_INTERRUPT: &[ActionBinding] = &[binding("X", ActionRoute::Normal)];
const NORMAL_DOWNGRADE_PAUSE: &[ActionBinding] = &[binding("<Space>hs", ActionRoute::Normal)];
const NORMAL_CLEAR_PROVIDER_HOLD: &[ActionBinding] = &[binding("<Space>hu", ActionRoute::Normal)];
const NORMAL_CLEAR_PAUSE: &[ActionBinding] = &[binding("<Space>hc", ActionRoute::Normal)];
const NORMAL_CONTINUE: &[ActionBinding] = &[binding("<Space>c", ActionRoute::Normal)];
const NORMAL_TOGGLE_PIN: &[ActionBinding] = &[binding("P", ActionRoute::Normal)];
const NORMAL_ARCHIVE: &[ActionBinding] = &[binding("<Space>a", ActionRoute::Normal)];
const NORMAL_UNARCHIVE: &[ActionBinding] = &[binding("U", ActionRoute::Normal)];
const NORMAL_ASCEND: &[ActionBinding] = &[
    binding("-", ActionRoute::Normal),
    binding("H", ActionRoute::Normal),
];
const NORMAL_COPY_SESSION_UUID: &[ActionBinding] = &[binding("yy", ActionRoute::Normal)];

// Epic M slice (a): Normal-mode chords migrated from hand-installed
// `add_mapping` calls in keybindings.rs. Their effects live in
// `keybindings::registered_normal_effect`.
const NORMAL_DELETE_SESSION: &[ActionBinding] = &[binding("DD", ActionRoute::Normal)];
const NORMAL_ROTATE_SESSION: &[ActionBinding] = &[binding("R", ActionRoute::Normal)];
const NORMAL_ARCHIVES: &[ActionBinding] = &[binding("ga", ActionRoute::Normal)];
const NORMAL_QUIT: &[ActionBinding] = &[
    binding("ZQ", ActionRoute::Normal),
    binding("ZZ", ActionRoute::Normal),
];
const NORMAL_PROJECTS: &[ActionBinding] = &[binding("<Space>p", ActionRoute::Normal)];
const NORMAL_SETTINGS_COMMAND: &[ActionBinding] = &[binding("<Space>,", ActionRoute::Normal)];
const NORMAL_STOP_ALL: &[ActionBinding] = &[binding("<Space>X", ActionRoute::Normal)];
const NORMAL_ALERTS: &[ActionBinding] = &[binding("<Space>n", ActionRoute::Normal)];
const NORMAL_BLANK: &[ActionBinding] = &[
    binding("Ctrl-N", ActionRoute::Normal),
    binding("<Space>N", ActionRoute::Normal),
];
const NORMAL_TAB_PREV: &[ActionBinding] = &[binding("<", ActionRoute::Normal)];
const NORMAL_TAB_NEXT: &[ActionBinding] = &[binding(">", ActionRoute::Normal)];
const NORMAL_CLOSE_PANE: &[ActionBinding] = &[binding("<Space>q", ActionRoute::Normal)];
const NORMAL_SEARCH_NEXT: &[ActionBinding] = &[binding("n", ActionRoute::Normal)];
const NORMAL_SEARCH_PREV: &[ActionBinding] = &[binding("N", ActionRoute::Normal)];
const NORMAL_NEXT_ATTENTION: &[ActionBinding] = &[binding("]a", ActionRoute::Normal)];
const NORMAL_PREV_ATTENTION: &[ActionBinding] = &[binding("[a", ActionRoute::Normal)];
const NORMAL_JUMP_ATTENTION: &[ActionBinding] = &[
    binding("<Space>1", ActionRoute::Normal),
    binding("<Space>2", ActionRoute::Normal),
    binding("<Space>3", ActionRoute::Normal),
    binding("<Space>4", ActionRoute::Normal),
    binding("<Space>5", ActionRoute::Normal),
    binding("<Space>6", ActionRoute::Normal),
    binding("<Space>7", ActionRoute::Normal),
    binding("<Space>8", ActionRoute::Normal),
    binding("<Space>9", ActionRoute::Normal),
];
const NORMAL_NEXT_LABEL_GROUP: &[ActionBinding] = &[binding("]g", ActionRoute::Normal)];
const NORMAL_PREV_LABEL_GROUP: &[ActionBinding] = &[binding("[g", ActionRoute::Normal)];
const NORMAL_GO_TO_MAIN_ZONE: &[ActionBinding] = &[binding("gs", ActionRoute::Normal)];
const NORMAL_GO_TO_JOBS_ZONE: &[ActionBinding] = &[binding("gj", ActionRoute::Normal)];
const NORMAL_RECENT_COMPLETIONS: &[ActionBinding] = &[binding("gr", ActionRoute::Normal)];
const NORMAL_NAVIGATE_RIGHT: &[ActionBinding] = &[binding("l", ActionRoute::Normal)];
const NORMAL_ASCEND_OR_BACK: &[ActionBinding] = &[binding("Backspace", ActionRoute::Normal)];
const NORMAL_SORT_PICKER: &[ActionBinding] = &[binding("<Space>s", ActionRoute::Normal)];
const NORMAL_TRASH: &[ActionBinding] = &[binding("<Space>gX", ActionRoute::Normal)];
const NORMAL_ENTER_INPUT_INSERT: &[ActionBinding] = &[
    binding("i", ActionRoute::Normal),
    binding("a", ActionRoute::Normal),
    binding("o", ActionRoute::Normal),
    binding("O", ActionRoute::Normal),
];
const NORMAL_ENTER_SESSION_NORMAL: &[ActionBinding] = &[binding("e", ActionRoute::Normal)];
const NORMAL_PROMPT_PREVIEW: &[ActionBinding] = &[binding("p", ActionRoute::Normal)];
const NORMAL_NEXT_USER_MESSAGE: &[ActionBinding] = &[binding("]u", ActionRoute::Normal)];
const NORMAL_PREV_USER_MESSAGE: &[ActionBinding] = &[binding("[u", ActionRoute::Normal)];
const NORMAL_OPEN_FOLD: &[ActionBinding] = &[binding("zo", ActionRoute::Normal)];
const NORMAL_CLOSE_FOLD: &[ActionBinding] = &[binding("zc", ActionRoute::Normal)];
const NORMAL_TOGGLE_FOLD: &[ActionBinding] = &[binding("za", ActionRoute::Normal)];
const NORMAL_CLOSE_ALL_FOLDS: &[ActionBinding] = &[binding("zM", ActionRoute::Normal)];
const NORMAL_OPEN_ALL_FOLDS: &[ActionBinding] = &[binding("zR", ActionRoute::Normal)];
const NORMAL_TOGGLE_SYSTEM_EVENTS: &[ActionBinding] = &[binding("zs", ActionRoute::Normal)];
const NORMAL_TOGGLE_THINKING_EVENTS: &[ActionBinding] = &[binding("zt", ActionRoute::Normal)];
const NORMAL_TOGGLE_DAEMON_NOTICES: &[ActionBinding] = &[binding("zd", ActionRoute::Normal)];
const NORMAL_SESSION_INFO: &[ActionBinding] = &[binding("F3", ActionRoute::Normal)];
const NORMAL_RENAME_SESSION: &[ActionBinding] = &[binding("F2", ActionRoute::Normal)];
const NORMAL_MODEL_DROPDOWN: &[ActionBinding] = &[binding("Ctrl-M", ActionRoute::Normal)];
const NORMAL_SWITCH_SESSION_MODEL: &[ActionBinding] = &[binding("<Space>mm", ActionRoute::Normal)];
const NORMAL_REASSIGN_PROJECT: &[ActionBinding] = &[binding("<Space>C", ActionRoute::Normal)];
const NORMAL_TOGGLE_ROTATION: &[ActionBinding] = &[binding("<Space>r", ActionRoute::Normal)];
const NORMAL_TODO_PANEL: &[ActionBinding] = &[binding("<Space>dt", ActionRoute::Normal)];
const NORMAL_TODO_NEXT: &[ActionBinding] = &[binding("<Space>dj", ActionRoute::Normal)];
const NORMAL_TODO_PREV: &[ActionBinding] = &[binding("<Space>dk", ActionRoute::Normal)];
const NORMAL_TODO_OPEN_LINK: &[ActionBinding] = &[binding("<Space>do", ActionRoute::Normal)];
const NORMAL_TODO_DONE: &[ActionBinding] = &[binding("<Space>dd", ActionRoute::Normal)];
const NORMAL_TODO_DISMISS: &[ActionBinding] = &[binding("<Space>dx", ActionRoute::Normal)];
const NORMAL_TODO_COPY: &[ActionBinding] = &[
    binding("<Space>dy", ActionRoute::Normal),
    binding("<Space>dc", ActionRoute::Normal),
];
const NORMAL_TODO_RUN: &[ActionBinding] = &[binding("<Space>dr", ActionRoute::Normal)];
const NORMAL_TODO_COPY_ALL: &[ActionBinding] = &[binding("<Space>dC", ActionRoute::Normal)];
const NORMAL_TODO_POPUP: &[ActionBinding] = &[binding("<Space>dv", ActionRoute::Normal)];
const NORMAL_TODO_UNDO: &[ActionBinding] = &[binding("<Space>du", ActionRoute::Normal)];
const NORMAL_TODO_ACKNOWLEDGE: &[ActionBinding] = &[binding("<Space>da", ActionRoute::Normal)];
const NORMAL_COMMIT_AND_PUSH: &[ActionBinding] = &[binding("<Space>x", ActionRoute::Normal)];
const NORMAL_OPEN_SESSION_IN_NEW_TAB: &[ActionBinding] =
    &[binding("<Space>t", ActionRoute::Normal)];
const NORMAL_GIT_PANEL: &[ActionBinding] = &[binding("<Space>gg", ActionRoute::Normal)];
const NORMAL_BTOP: &[ActionBinding] = &[binding("<Space>bb", ActionRoute::Normal)];
const NORMAL_FILE_EXPLORER: &[ActionBinding] = &[binding("<Space>e", ActionRoute::Normal)];
const NORMAL_TELESCOPE: &[ActionBinding] = &[binding("<Space><Space>", ActionRoute::Normal)];
const NORMAL_OPEN_RECENT_FILE: &[ActionBinding] = &[
    binding("gf1", ActionRoute::Normal),
    binding("gf2", ActionRoute::Normal),
    binding("gf3", ActionRoute::Normal),
    binding("gf4", ActionRoute::Normal),
    binding("gf5", ActionRoute::Normal),
    binding("gf6", ActionRoute::Normal),
    binding("gf7", ActionRoute::Normal),
    binding("gf8", ActionRoute::Normal),
    binding("gf9", ActionRoute::Normal),
];
const NORMAL_PROMPT_CREATOR: &[ActionBinding] = &[binding("<Space>gP", ActionRoute::Normal)];
const NORMAL_COMMAND_PALETTE: &[ActionBinding] = &[binding("<Space>;", ActionRoute::Normal)];
const NORMAL_QUESTION_MODAL: &[ActionBinding] = &[binding("<Space>gq", ActionRoute::Normal)];
const NORMAL_SANDBOX_DIFF: &[ActionBinding] = &[binding("<Space>gd", ActionRoute::Normal)];
const NORMAL_SCHEDULE_BROWSER_OPEN: &[ActionBinding] = &[binding("<Space>K", ActionRoute::Normal)];
const NORMAL_CREATE_GROUP: &[ActionBinding] = &[binding("<Space>G", ActionRoute::Normal)];
const NORMAL_CREATE_EPIC: &[ActionBinding] = &[binding("<Space>E", ActionRoute::Normal)];
const SETTINGS_RESET: &[ActionBinding] = &[binding("Delete", ActionRoute::Settings)];
const ISSUE_OPEN: &[ActionBinding] = &[binding("Enter", ActionRoute::IssueTracker)];
const ISSUE_REFRESH: &[ActionBinding] = &[binding("r", ActionRoute::IssueTracker)];
const ISSUE_SELECT_FORM_VALUE: &[ActionBinding] = &[binding("Enter", ActionRoute::IssueTracker)];
const ISSUE_RETRY_MUTATION: &[ActionBinding] = &[binding("Ctrl-Enter", ActionRoute::IssueTracker)];
const ISSUE_INSPECTOR_NEXT_SECTION: &[ActionBinding] = &[binding("Tab", ActionRoute::IssueTracker)];
const ISSUE_INSPECTOR_PREVIOUS_PAGE: &[ActionBinding] =
    &[binding("PageUp", ActionRoute::IssueTracker)];
const ISSUE_INSPECTOR_NEXT_PAGE: &[ActionBinding] =
    &[binding("PageDown", ActionRoute::IssueTracker)];
const ISSUE_NEW: &[ActionBinding] = &[binding("n", ActionRoute::IssueTracker)];
const ISSUE_EDIT: &[ActionBinding] = &[binding("e", ActionRoute::IssueTracker)];
const ISSUE_STATUS: &[ActionBinding] = &[binding("S", ActionRoute::IssueTracker)];
const ISSUE_REOPEN: &[ActionBinding] = &[binding("S", ActionRoute::IssueTracker)];
const ISSUE_PRIORITY: &[ActionBinding] = &[binding("p", ActionRoute::IssueTracker)];
const ISSUE_ASSIGNEE: &[ActionBinding] = &[binding("a", ActionRoute::IssueTracker)];
const ISSUE_LABELS: &[ActionBinding] = &[binding("l", ActionRoute::IssueTracker)];
const ISSUE_DEPENDENCIES: &[ActionBinding] = &[binding("b", ActionRoute::IssueTracker)];
const ISSUE_RELOAD_LATEST: &[ActionBinding] = &[binding("Ctrl-L", ActionRoute::IssueTracker)];
const ISSUE_REBASE_DRAFT: &[ActionBinding] = &[binding("Ctrl-R", ActionRoute::IssueTracker)];
const ISSUE_ARM_CANCEL: &[ActionBinding] = &[binding("d", ActionRoute::IssueTracker)];
const ISSUE_CANCEL: &[ActionBinding] = &[binding("dd", ActionRoute::IssueTracker)];
const ISSUE_ARCHIVE: &[ActionBinding] = &[binding("A", ActionRoute::IssueTracker)];
const ISSUE_CONFIRM_ARCHIVE: &[ActionBinding] = &[binding("Enter", ActionRoute::IssueTracker)];
const ISSUE_RESTORE: &[ActionBinding] = &[binding("U", ActionRoute::IssueTracker)];
const ISSUE_YANK_ARM: &[ActionBinding] = &[binding("y", ActionRoute::IssueTracker)];
const ISSUE_COPY_UUID: &[ActionBinding] = &[binding("yy", ActionRoute::IssueTracker)];
const ISSUE_COPY_NUMBER: &[ActionBinding] = &[binding("y#", ActionRoute::IssueTracker)];
const ISSUE_SEARCH: &[ActionBinding] = &[binding("/", ActionRoute::IssueTracker)];
const ISSUE_GO_TO_NUMBER: &[ActionBinding] = &[binding("#", ActionRoute::IssueTracker)];
const ISSUE_OPERATOR_FILTER: &[ActionBinding] = &[binding("O", ActionRoute::IssueTracker)];
const ISSUE_DETAIL_NEXT: &[ActionBinding] = &[binding("}", ActionRoute::IssueTracker)];
const ISSUE_DETAIL_PREVIOUS: &[ActionBinding] = &[binding("{", ActionRoute::IssueTracker)];
const ISSUE_DETAIL_ACTIVATE: &[ActionBinding] = &[binding("o", ActionRoute::IssueTracker)];
const ISSUE_DETAIL_BACK: &[ActionBinding] = &[binding("B", ActionRoute::IssueTracker)];
const ISSUE_FILTER: &[ActionBinding] = &[binding("f", ActionRoute::IssueTracker)];
const ISSUE_SORT: &[ActionBinding] = &[binding("s", ActionRoute::IssueTracker)];
const ISSUE_JUMP_ARM: &[ActionBinding] = &[binding("g", ActionRoute::IssueTracker)];
const ISSUE_JUMP_START: &[ActionBinding] = &[binding("gg", ActionRoute::IssueTracker)];
const ISSUE_JUMP_END: &[ActionBinding] = &[binding("G", ActionRoute::IssueTracker)];
const ISSUE_BOARD_TOGGLE: &[ActionBinding] = &[binding("v", ActionRoute::IssueTracker)];
const ISSUE_BOARD_COLUMN_LEFT: &[ActionBinding] = &[
    binding("h", ActionRoute::IssueTracker),
    binding("Left", ActionRoute::IssueTracker),
];
const ISSUE_BOARD_COLUMN_RIGHT: &[ActionBinding] = &[
    binding("l", ActionRoute::IssueTracker),
    binding("Right", ActionRoute::IssueTracker),
];
const ISSUE_BOARD_MOVE_LEFT: &[ActionBinding] = &[binding("H", ActionRoute::IssueTracker)];
const ISSUE_BOARD_MOVE_RIGHT: &[ActionBinding] = &[binding("L", ActionRoute::IssueTracker)];
const ISSUE_BOARD_MOVE_UP: &[ActionBinding] = &[binding("K", ActionRoute::IssueTracker)];
const ISSUE_BOARD_MOVE_DOWN: &[ActionBinding] = &[binding("J", ActionRoute::IssueTracker)];
const ISSUE_BOARD_DONE: &[ActionBinding] = &[binding("D", ActionRoute::IssueTracker)];
const ISSUE_BOARD_LANES: &[ActionBinding] = &[binding("z", ActionRoute::IssueTracker)];
const ISSUE_BOARD_WIP_LIMIT: &[ActionBinding] = &[binding("w", ActionRoute::IssueTracker)];
const SCHEDULE_NEW: &[ActionBinding] = &[binding("n", ActionRoute::ScheduleBrowser)];
const SCHEDULE_EDIT: &[ActionBinding] = &[
    binding("Enter", ActionRoute::ScheduleBrowser),
    binding("e", ActionRoute::ScheduleBrowser),
];
const SCHEDULE_TOGGLE: &[ActionBinding] = &[binding("Space", ActionRoute::ScheduleBrowser)];
const SCHEDULE_TRIGGER: &[ActionBinding] = &[binding("t", ActionRoute::ScheduleBrowser)];
const SCHEDULE_ARM_DELETE: &[ActionBinding] = &[binding("d", ActionRoute::ScheduleBrowser)];
const SCHEDULE_DELETE: &[ActionBinding] = &[binding("dd", ActionRoute::ScheduleBrowser)];
const SCHEDULE_REFRESH: &[ActionBinding] = &[binding("r", ActionRoute::ScheduleBrowser)];
const SCHEDULE_TOGGLE_HISTORY: &[ActionBinding] = &[binding("H", ActionRoute::ScheduleBrowser)];
const SCHEDULE_LOAD_MORE: &[ActionBinding] = &[binding("m", ActionRoute::ScheduleBrowser)];
const EDITOR_COMMIT: &[ActionBinding] = &[binding("Enter", ActionRoute::ThemeRoleEditor)];
const EDITOR_RESET: &[ActionBinding] = &[binding("Delete", ActionRoute::ThemeRoleEditor)];
const CLOSE: &[ActionBinding] = &[
    binding("q", ActionRoute::Settings),
    binding("Esc", ActionRoute::Settings),
    binding("q", ActionRoute::IssueTracker),
    binding("Esc", ActionRoute::IssueTracker),
    binding("q", ActionRoute::ScheduleBrowser),
    binding("Esc", ActionRoute::ScheduleBrowser),
    binding("Esc", ActionRoute::ThemeRoleEditor),
];

/// A key surface decoded by hand-written handlers, not a dispatch table.
///
/// Epic M design A.2. The manual renders each as a named
/// section that points at its hand-written narrative and says it is not
/// generated; `untabulated_surfaces_link_to_existing_narrative` keeps every
/// anchor pointing at a real `docs/keybindings.md` heading.
#[derive(Debug, Clone, Copy)]
pub struct UntabulatedKeySurface {
    pub surface: &'static str,
    pub reason: &'static str,
    /// `docs/keybindings.md` heading text (after the `#`s).
    pub narrative_anchor: &'static str,
}

pub static UNTABULATED_KEY_SURFACES: &[UntabulatedKeySurface] = &[
    UntabulatedKeySurface {
        surface: "Vim text editing (input bar and overlay editors)",
        reason: "The modalkit / textarea editing grammar (counts, motions, operators, visual mode) is not a key table.",
        narrative_anchor: "Vim Text Editing (Input Bar & Overlay)",
    },
    UntabulatedKeySurface {
        surface: "Session input bar",
        reason: "Decoded directly by the input bar and input surface handlers.",
        narrative_anchor: "Input Bar Keybindings (Session Detail View)",
    },
    UntabulatedKeySurface {
        surface: "Launch / continue prompt",
        reason: "An input-surface editor with its own mode handling.",
        narrative_anchor: "Prompt Overlay (New Session / Continue Session)",
    },
    UntabulatedKeySurface {
        surface: "Prompt creator",
        reason: "Decoded directly by the prompt creator's key handler.",
        narrative_anchor: "Prompt Creator (`<Space>gP`)",
    },
    UntabulatedKeySurface {
        surface: "File viewer (normal and insert keys)",
        reason: "Decoded directly by the file viewer; its `:` ex forms are generated.",
        narrative_anchor: "File Viewer (opened from File Explorer)",
    },
];

/// How a reserved Normal-mode sequence behaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NormalReservationKind {
    /// Cleared so it waits for the next key (its default Vim meaning would
    /// otherwise fire before a longer registered chord completes).
    Prefix,
    /// A retired chord kept as an explicit no-op so it cannot fall through to
    /// its trailing key's single-key action.
    Inert,
}

/// A Normal-mode sequence that the key machine reserves without binding an
/// action. Installed by `keybindings::install_registered_normal_bindings`.
#[derive(Debug, Clone, Copy)]
pub struct NormalKeyReservation {
    pub sequence: &'static str,
    pub kind: NormalReservationKind,
    pub reason: &'static str,
}

const fn prefix(sequence: &'static str, reason: &'static str) -> NormalKeyReservation {
    NormalKeyReservation {
        sequence,
        kind: NormalReservationKind::Prefix,
        reason,
    }
}

const fn inert(sequence: &'static str, reason: &'static str) -> NormalKeyReservation {
    NormalKeyReservation {
        sequence,
        kind: NormalReservationKind::Inert,
        reason,
    }
}

const RETIRED_LAUNCHER: &str = "retired modal launcher; the command moved under <Space>g";

pub static NORMAL_KEY_RESERVATIONS: &[NormalKeyReservation] = &[
    prefix("D", "prefix of DD (Vim's D would delete to end of line)"),
    prefix("y", "prefix of yy (Vim's y is the yank operator)"),
    prefix("<Space>", "leader key"),
    prefix("gf", "prefix of gf1..gf9 (Vim's gf would open a file path)"),
    inert(
        "<Space>gr",
        "retired; sessions are not assigned to labels from the terminal",
    ),
    inert("<Space>R", "retired; the rating overlay is `:rate`"),
    inert("<Space>S", "retired emergency-stop chord; use <Space>X"),
    inert("<Space>k", "retired; this daemon never retries a session"),
    inert("gt", "retired TaskRabbit zone chord; use gs / gj / ga"),
    inert(
        "<Space>o",
        "retired TaskRabbit launcher; use <Space>N or :blank",
    ),
    inert("g?", "retired; the dialectic overlay is `:ask`"),
    inert("gX", RETIRED_LAUNCHER),
    inert("gq", RETIRED_LAUNCHER),
    inert("gn", RETIRED_LAUNCHER),
    inert("gc", RETIRED_LAUNCHER),
    inert("gv", RETIRED_LAUNCHER),
    inert("gp", RETIRED_LAUNCHER),
    inert("gK", RETIRED_LAUNCHER),
    inert("gG", RETIRED_LAUNCHER),
    inert("gE", RETIRED_LAUNCHER),
    inert("gS", RETIRED_LAUNCHER),
    inert("gT", RETIRED_LAUNCHER),
    inert("gB", RETIRED_LAUNCHER),
];

pub static ACTION_DESCRIPTORS: &[ActionDescriptor] = &[
    ActionDescriptor {
        id: ActionId::ContextHelp,
        label: "Contextual help",
        summary: "Opens contextual help listing the keys and commands available in the current view; Ctrl-Alt-G works even while typing.",
        category: "DISCOVERY",
        bindings: CONTEXT_HELP,
        command_aliases: &["help", "keys"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::ContextHelp,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::AllCommands,
        label: "All commands",
        summary: "Opens the complete action, overlay, raw-key and file-viewer reference.",
        category: "DISCOVERY",
        bindings: &[],
        command_aliases: &["commands"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::OpenManual,
        label: "Open manual",
        summary: "Opens the generated manual in a browser, pager or PDF viewer.",
        category: "DISCOVERY",
        bindings: &[],
        command_aliases: &["manual", "man"],
        command_argument: CommandArgument::Optional,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::MoveDown,
        label: "Move selection or scroll down",
        summary: "Moves the selection down one row, or scrolls the focused view down.",
        category: "NAVIGATION",
        bindings: MOVE_DOWN,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Navigation,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::MoveUp,
        label: "Move selection or scroll up",
        summary: "Moves the selection up one row, or scrolls the focused view up.",
        category: "NAVIGATION",
        bindings: MOVE_UP,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Navigation,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::JumpTop,
        label: "Jump to first item",
        summary: "Jumps the session-list selection to the first row.",
        category: "NAVIGATION",
        bindings: JUMP_TOP,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::SessionList,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::JumpBottom,
        label: "Jump to last item",
        summary: "Jumps the session-list selection to the last row.",
        category: "NAVIGATION",
        bindings: JUMP_BOTTOM,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::SessionList,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::Open,
        label: "Open or activate selection",
        summary: "Opens the selected row: drills into a Group or Epic in place (from session detail it folds open or shut in the sidebar tree), opens a leaf session's detail, or activates the selected setting.",
        category: "CURRENT VIEW",
        bindings: OPEN,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::ContextualOpen,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::Search,
        label: "Filter sessions",
        summary: "Starts an incremental `/` filter over the session list; Enter keeps the filter, Esc clears it.",
        category: "SESSION LIST",
        bindings: NORMAL_SEARCH,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::SessionList,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::Refresh,
        label: "Refresh navigation",
        summary: "Re-fetches sessions, projects and labels from the daemon.",
        category: "SESSION LIST",
        bindings: NORMAL_REFRESH,
        command_aliases: &["refresh"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::SessionListConnected,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::OpenThemePicker,
        label: "Choose built-in theme",
        summary: "Opens the built-in theme picker; `:theme <name>` applies a theme directly.",
        category: "THEME & COLORS",
        bindings: NORMAL_THEME_PICKER,
        command_aliases: &["theme"],
        command_argument: CommandArgument::Optional,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::OpenIssuesWorkspace,
        label: "Open or focus Issues workspace",
        summary: "Opens the Issues workspace pane for the current project, or focuses it if already open.",
        category: "OPERATOR VIEWS",
        bindings: NORMAL_ISSUES_WORKSPACE,
        command_aliases: &["issues"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::OpenIssueNumber,
        label: "Open an issue by number",
        summary: "Opens the Issues workspace on the issue with the given number (`:issue 2377` or `:issue #2377`), including closed and archived issues; without a number it opens the go-to-number prompt.",
        category: "OPERATOR VIEWS",
        bindings: &[],
        command_aliases: &["issue"],
        command_argument: CommandArgument::Optional,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::CopySessionUuid,
        label: "Copy Session UUID",
        summary: "Copies the selected session's UUID; in a transcript `yy` copies the selected event's content instead.",
        category: "SESSION",
        bindings: NORMAL_COPY_SESSION_UUID,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::CopySessionUuid,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::InterruptSession,
        label: "Soft interrupt running session",
        summary: "Requests a soft stop (currently SIGINT fallback) and marks the session SOFT; a granted manager may restart it.",
        category: "SESSION",
        bindings: NORMAL_INTERRUPT,
        command_aliases: &["kill", "ki"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::RunningLeafSessionMutation,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::HardInterruptSession,
        label: "INTERRUPT NOW",
        summary: "Press twice within five seconds to cancel the active turn and mark it HARD.",
        category: "SESSION",
        bindings: NORMAL_HARD_INTERRUPT,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::RunningLeafSessionMutation,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::DowngradeOperatorPause,
        label: "Downgrade hard pause to soft",
        summary: "Changes the selected session's HARD marker to SOFT so a granted manager may restart it.",
        category: "SESSION",
        bindings: NORMAL_DOWNGRADE_PAUSE,
        command_aliases: &["pause soft"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::PinSessionMutation,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ClearOperatorPause,
        label: "Clear operator pause",
        summary: "Clears the selected session's SOFT or HARD marker; a manager seat shows its age and any held succession, and the key must be pressed twice to confirm.",
        category: "SESSION",
        bindings: NORMAL_CLEAR_PAUSE,
        command_aliases: &["pause clear"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::PinSessionMutation,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ClearProviderUsageHold,
        label: "Clear provider usage hold",
        summary: "After switching accounts, ignores the selected session’s provider’s old plan windows and releases held work. Fresh usage readings still enforce limits.",
        category: "SESSION",
        bindings: NORMAL_CLEAR_PROVIDER_HOLD,
        command_aliases: &["provider-clear-hold"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::PinSessionMutation,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ContinueSession,
        label: "Continue selected session",
        summary: "`<Space>c` sends literal `continue`; `:continue` opens a prompt, and `:continue <text>` sends text directly.",
        category: "SESSION",
        bindings: NORMAL_CONTINUE,
        command_aliases: &["continue", "cont"],
        command_argument: CommandArgument::Optional,
        availability: AvailabilitySelector::ContinueSessionMutation,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::TogglePin,
        label: "Pin or unpin selected session",
        summary: "Pins or unpins the selected session at the top of the list.",
        category: "SESSION",
        bindings: NORMAL_TOGGLE_PIN,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::PinSessionMutation,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ArchiveSession,
        label: "Archive selected session",
        summary: "Archives the selected session (reversible with U from the Archive zone).",
        category: "SESSION",
        bindings: NORMAL_ARCHIVE,
        command_aliases: &["archive", "arc"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::ArchiveSessionMutation,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::UnarchiveSession,
        label: "Unarchive selected session",
        summary: "Restores the selected archived session to the Main zone.",
        category: "SESSION",
        bindings: NORMAL_UNARCHIVE,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::ArchivedSessionListMutation,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::AscendHierarchy,
        label: "Ascend hierarchy",
        summary: "Ascends one container level in the session hierarchy; does nothing at the root.",
        category: "NAVIGATION",
        bindings: NORMAL_ASCEND,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::HierarchyAscend,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ResetThemeRole,
        label: "Reset selected role",
        summary: "Resets the selected theme role to the active theme's default color.",
        category: "THEME & COLORS",
        bindings: SETTINGS_RESET,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::ThemeRoleOverride,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::NavigateBack,
        label: "Return to categories",
        summary: "Returns focus from the settings items to the category rail. It never changes a value: on a numeric setting row use - / + to step it, staged until you apply with w.",
        category: "SETTINGS",
        bindings: SETTINGS_BACK,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::SettingsItems,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::NavigateForward,
        label: "Enter selected category",
        summary: "Moves focus from the category rail into the selected category's items. It never changes a value.",
        category: "SETTINGS",
        bindings: SETTINGS_FORWARD,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::SettingsForward,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::SettingsPreviousCategory,
        label: "Previous category",
        summary: "Selects the previous settings category from either pane, wrapping at the first. Works on every setting kind; h / l only move focus and never step a value.",
        category: "SETTINGS",
        bindings: SETTINGS_PREVIOUS_CATEGORY,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::SettingsSurface,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::SettingsNextCategory,
        label: "Next category",
        summary: "Selects the next settings category from either pane, wrapping at the last. Works on every setting kind; h / l only move focus and never step a value.",
        category: "SETTINGS",
        bindings: SETTINGS_NEXT_CATEGORY,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::SettingsSurface,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ToggleSetting,
        label: "Toggle or activate setting",
        summary: "Toggles a boolean setting, cycles a choice, types a number into a numeric row, or activates the selected settings row.",
        category: "SETTINGS",
        bindings: SETTINGS_TOGGLE,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::SettingsEditable,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::SettingsAdd,
        label: "Add item",
        summary: "Adds an item to the selected settings list (hooks, providers, budgets and similar lists).",
        category: "SETTINGS",
        bindings: SETTINGS_ADD,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::SettingsAdd,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::SettingsDelete,
        label: "Delete item",
        summary: "Deletes the selected item from a settings list; in Provider Keys, d arms and a second d confirms clearing the slot.",
        category: "SETTINGS",
        bindings: SETTINGS_DELETE_ITEM,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::SettingsDelete,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::SettingsEnable,
        label: "Enable or disable skill",
        summary: "Enables or disables the selected Claude skill.",
        category: "SETTINGS",
        bindings: SETTINGS_ENABLE,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::SettingsEnable,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::SettingsMoveColumnUp,
        label: "Move navigator column earlier",
        summary: "Moves the selected optional navigator column one place left; the order is saved per navigator preset.",
        category: "SETTINGS",
        bindings: SETTINGS_MOVE_COLUMN_UP,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::SettingsMoveColumn,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::SettingsMoveColumnDown,
        label: "Move navigator column later",
        summary: "Moves the selected optional navigator column one place right; the order is saved per navigator preset.",
        category: "SETTINGS",
        bindings: SETTINGS_MOVE_COLUMN_DOWN,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::SettingsMoveColumn,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::SettingsStepNext,
        label: "Step setting up",
        summary: "Moves the selected setting to its next value (switches on): numeric rows stop at their maximum, choices wrap. The value is staged until you apply with w.",
        category: "SETTINGS",
        bindings: SETTINGS_STEP_NEXT,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::SettingsEditable,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::SettingsStepPrevious,
        label: "Step setting down",
        summary: "Moves the selected setting to its previous value (switches off): numeric rows stop at their minimum, choices wrap. The value is staged until you apply with w.",
        category: "SETTINGS",
        bindings: SETTINGS_STEP_PREVIOUS,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::SettingsEditable,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::SettingsApply,
        label: "Apply pending settings",
        summary: "Applies every staged setting at once: ONE atomic daemon update carries every changed field with its final value (all of them take effect or none do), plus the local preferences. Esc or q discards them instead.",
        category: "SETTINGS",
        bindings: SETTINGS_APPLY,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::SettingsApply,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::SettingsRefresh,
        label: "Refresh daemon-backed state",
        summary: "Re-reads daemon-backed settings state (config, hooks, skills, storage).",
        category: "SETTINGS",
        bindings: SETTINGS_REFRESH,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::SettingsRefresh,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ProviderKeySet,
        label: "Set provider key",
        summary: "Opens the masked Set form for the selected provider key slot.",
        category: "SETTINGS",
        bindings: PROVIDER_KEY_SET,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::ProviderKeys,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ProviderKeyRotate,
        label: "Rotate provider key",
        summary: "Opens the masked Rotate form for the selected provider key slot.",
        category: "SETTINGS",
        bindings: PROVIDER_KEY_ROTATE,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::ProviderKeys,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ProviderKeyCheck,
        label: "Check provider key",
        summary: "Checks the selected provider key slot with its provider.",
        category: "SETTINGS",
        bindings: PROVIDER_KEY_CHECK,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::ProviderKeys,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ProviderKeyImport,
        label: "Import provider keys",
        summary: "Imports available provider keys from the process environment into vault slots.",
        category: "SETTINGS",
        bindings: PROVIDER_KEY_IMPORT,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::ProviderKeys,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::SettingsSearch,
        label: "Search settings",
        summary: "Opens an incremental settings query; Enter jumps to the first match at or after the cursor.",
        category: "SETTINGS",
        bindings: SETTINGS_SEARCH,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::SettingsItems,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::SettingsNextMatch,
        label: "Next settings match",
        summary: "Jumps to the next settings row matching the active query, wrapping with a notice.",
        category: "SETTINGS",
        bindings: SETTINGS_NEXT_MATCH,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::SettingsItems,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::SettingsPrevMatch,
        label: "Previous settings match",
        summary: "Jumps to the previous settings row matching the active query, wrapping with a notice.",
        category: "SETTINGS",
        bindings: SETTINGS_PREV_MATCH,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::SettingsItems,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueOpenSession,
        label: "Inspect or open linked session",
        summary: "Inspects the selected issue, or opens its linked session when one exists.",
        category: "ISSUES",
        bindings: ISSUE_OPEN,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueSelection,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueRefresh,
        label: "Refresh active Issue view",
        summary: "Refreshes the active Issues tab from the daemon.",
        category: "ISSUES",
        bindings: ISSUE_REFRESH,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueRefresh,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueSelectFormValue,
        label: "Select highlighted form value",
        summary: "Selects the highlighted value in the open issue form field.",
        category: "ISSUES",
        bindings: ISSUE_SELECT_FORM_VALUE,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueFormSelection,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueRetryMutation,
        label: "Retry identical Issue write",
        summary: "Retries the last failed issue write with the identical request and idempotency key.",
        category: "ISSUES",
        bindings: ISSUE_RETRY_MUTATION,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueRetryMutation,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueInspectorNextSection,
        label: "Select next inspector history section",
        summary: "Moves the issue inspector to its next history section.",
        category: "ISSUES",
        bindings: ISSUE_INSPECTOR_NEXT_SECTION,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocalInspector,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueInspectorPreviousPage,
        label: "Load previous inspector page",
        summary: "Loads the previous page of the issue inspector history.",
        category: "ISSUES",
        bindings: ISSUE_INSPECTOR_PREVIOUS_PAGE,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocalInspector,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueInspectorNextPage,
        label: "Load next inspector page",
        summary: "Loads the next page of the issue inspector history.",
        category: "ISSUES",
        bindings: ISSUE_INSPECTOR_NEXT_PAGE,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocalInspector,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueNew,
        label: "New issue",
        summary: "Opens the editor to create a new issue.",
        category: "ISSUES",
        bindings: ISSUE_NEW,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocal,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueEdit,
        label: "Edit issue",
        summary: "Opens the editor on the selected issue.",
        category: "ISSUES",
        bindings: ISSUE_EDIT,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocalActiveSelection,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueStatus,
        label: "Change lifecycle status",
        summary: "Changes the selected issue's lifecycle status.",
        category: "ISSUES",
        bindings: ISSUE_STATUS,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocalActiveSelection,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueReopen,
        label: "Reopen terminal issue",
        summary: "Reopens a closed or cancelled issue.",
        category: "ISSUES",
        bindings: ISSUE_REOPEN,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocalTerminalSelection,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssuePriority,
        label: "Change priority",
        summary: "Edits the selected issue's priority.",
        category: "ISSUES",
        bindings: ISSUE_PRIORITY,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocalActiveSelection,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueAssignee,
        label: "Assign or unassign",
        summary: "Assigns or unassigns the selected issue.",
        category: "ISSUES",
        bindings: ISSUE_ASSIGNEE,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocalActiveSelection,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueLabels,
        label: "Edit labels",
        summary: "Edits the selected issue's labels.",
        category: "ISSUES",
        bindings: ISSUE_LABELS,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocalTableActiveSelection,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueDependencies,
        label: "Edit dependencies",
        summary: "Edits the selected issue's blocked-by and blocks dependencies.",
        category: "ISSUES",
        bindings: ISSUE_DEPENDENCIES,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocalDependencySelection,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueReloadLatest,
        label: "Reload latest Issue projection",
        summary: "Replaces a stale draft's base with the latest server version of the issue.",
        category: "ISSUES",
        bindings: ISSUE_RELOAD_LATEST,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueStaleEditor,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueRebaseDraft,
        label: "Rebase draft onto latest Issue",
        summary: "Rebases the stale draft's edits onto the latest server version of the issue.",
        category: "ISSUES",
        bindings: ISSUE_REBASE_DRAFT,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueStaleEditor,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueArmCancel,
        label: "Arm issue cancellation",
        summary: "First `d` of `dd`: arms cancellation of the selected issue.",
        category: "ISSUES",
        bindings: ISSUE_ARM_CANCEL,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocalActiveSelection,
        show_in_help: false,
    },
    ActionDescriptor {
        id: ActionId::IssueCancel,
        label: "Cancel issue",
        summary: "Cancels the selected issue (`dd`).",
        category: "ISSUES",
        bindings: ISSUE_CANCEL,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueCancelConfirmation,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueArchive,
        label: "Archive terminal issue",
        summary: "Archives the selected terminal (closed or cancelled) issue after confirmation.",
        category: "ISSUES",
        bindings: ISSUE_ARCHIVE,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocalTerminalSelection,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueConfirmArchive,
        label: "Confirm archive",
        summary: "Confirms the pending issue archive.",
        category: "ISSUES",
        bindings: ISSUE_CONFIRM_ARCHIVE,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueArchiveConfirmation,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueRestore,
        label: "Restore archived issue",
        summary: "Restores the selected archived issue.",
        category: "ISSUES",
        bindings: ISSUE_RESTORE,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocalArchivedTerminalSelection,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueYankArm,
        label: "Start issue copy command",
        summary: "First `y` of `yy` / `y#`: starts an issue copy command.",
        category: "ISSUES",
        bindings: ISSUE_YANK_ARM,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocalSelection,
        show_in_help: false,
    },
    ActionDescriptor {
        id: ActionId::IssueCopyUuid,
        label: "Copy Issue UUID",
        summary: "Copies the selected issue's UUID (`yy`).",
        category: "ISSUES",
        bindings: ISSUE_COPY_UUID,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocalSelection,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueCopyNumber,
        label: "Copy Issue number",
        summary: "Copies the selected issue's display number (`y#`).",
        category: "ISSUES",
        bindings: ISSUE_COPY_NUMBER,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocalSelection,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueSearch,
        label: "Search local issues",
        summary: "Searches the locally loaded issues.",
        category: "ISSUES",
        bindings: ISSUE_SEARCH,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocal,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueGoToNumber,
        label: "Go to issue number",
        summary: "Prompts for an issue number and opens that issue, including closed and archived ones.",
        category: "ISSUES",
        bindings: ISSUE_GO_TO_NUMBER,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocal,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueOperatorFilter,
        label: "Show only operator requests and decisions",
        summary: "Toggles a filter that keeps only Issues labelled operator-request or operator-decision; press again to show every Issue.",
        category: "ISSUES",
        bindings: ISSUE_OPERATOR_FILTER,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocal,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueDetailNext,
        label: "Next detail item",
        summary: "Moves the inspector cursor to the next folding handoff or review section or related Issue.",
        category: "ISSUES",
        bindings: ISSUE_DETAIL_NEXT,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocalInspector,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueDetailPrevious,
        label: "Previous detail item",
        summary: "Moves the inspector cursor to the previous folding section or related Issue.",
        category: "ISSUES",
        bindings: ISSUE_DETAIL_PREVIOUS,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocalInspector,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueDetailActivate,
        label: "Open or fold detail item",
        summary: "Folds or unfolds the section under the inspector cursor, or opens the related Issue under it.",
        category: "ISSUES",
        bindings: ISSUE_DETAIL_ACTIVATE,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocalInspector,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueDetailBack,
        label: "Back to the previous Issue",
        summary: "Returns to the Issue you followed a related link from.",
        category: "ISSUES",
        bindings: ISSUE_DETAIL_BACK,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocalInspector,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueFilter,
        label: "Edit filters and saved views",
        summary: "Edits the issue filters and saved views.",
        category: "ISSUES",
        bindings: ISSUE_FILTER,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocal,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueSort,
        label: "Cycle issue sort",
        summary: "Cycles the issue sort order.",
        category: "ISSUES",
        bindings: ISSUE_SORT,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocal,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueJumpArm,
        label: "Start first-page command",
        summary: "First `g` of `gg`: starts the first-page jump.",
        category: "ISSUES",
        bindings: ISSUE_JUMP_ARM,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocal,
        show_in_help: false,
    },
    ActionDescriptor {
        id: ActionId::IssueJumpStart,
        label: "Load first issue page",
        summary: "Loads the first issue page (`gg`).",
        category: "ISSUES",
        bindings: ISSUE_JUMP_START,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocal,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueJumpEnd,
        label: "Load last issue page",
        summary: "Loads the last issue page.",
        category: "ISSUES",
        bindings: ISSUE_JUMP_END,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocal,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueBoardToggle,
        label: "Toggle issue board",
        summary: "Switches the Local Issues tab between the table and the kanban board, whose columns (Backlog, Ready, Blocked, In progress, Verifying, Landing, Done) follow the live agent pipeline.",
        category: "ISSUES",
        bindings: ISSUE_BOARD_TOGGLE,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueLocal,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueBoardColumnLeft,
        label: "Board column left",
        summary: "Moves the board cursor to the column on the left, keeping its row.",
        category: "ISSUES",
        bindings: ISSUE_BOARD_COLUMN_LEFT,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueBoard,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueBoardColumnRight,
        label: "Board column right",
        summary: "Moves the board cursor to the column on the right, keeping its row.",
        category: "ISSUES",
        bindings: ISSUE_BOARD_COLUMN_RIGHT,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueBoard,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueBoardMoveLeft,
        label: "Move card left",
        summary: "Moves the selected card to the top of the column on the left; the daemon refuses a move that contradicts live state and the board shows its reason.",
        category: "ISSUES",
        bindings: ISSUE_BOARD_MOVE_LEFT,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueBoardSelection,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueBoardMoveRight,
        label: "Move card right",
        summary: "Moves the selected card to the top of the column on the right; the daemon refuses a move that contradicts live state and the board shows its reason.",
        category: "ISSUES",
        bindings: ISSUE_BOARD_MOVE_RIGHT,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueBoardSelection,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueBoardMoveUp,
        label: "Move card up",
        summary: "Moves the selected card one place up in its column; the new order persists.",
        category: "ISSUES",
        bindings: ISSUE_BOARD_MOVE_UP,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueBoardSelection,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueBoardMoveDown,
        label: "Move card down",
        summary: "Moves the selected card one place down in its column; the new order persists.",
        category: "ISSUES",
        bindings: ISSUE_BOARD_MOVE_DOWN,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueBoardSelection,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueBoardDone,
        label: "Move card to Done",
        summary: "Moves the selected card to the top of Done, closing its Issue, unless live work holds it.",
        category: "ISSUES",
        bindings: ISSUE_BOARD_DONE,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueBoardSelection,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueBoardLanes,
        label: "Board swimlanes",
        summary: "Cycles the board's swimlanes: none, priority, label. A lane groups the cards of each column; the rank order holds inside every lane.",
        category: "ISSUES",
        bindings: ISSUE_BOARD_LANES,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueBoard,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::IssueBoardWipLimit,
        label: "Board WIP limit",
        summary: "Cycles the work-in-progress limit of the cursor's column: off, 3, 5, 8, 13. A column holding more cards than its limit is marked OVER; the limit never blocks a move.",
        category: "ISSUES",
        bindings: ISSUE_BOARD_WIP_LIMIT,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::IssueBoard,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ScheduleNew,
        label: "Create scheduled job",
        summary: "Opens the form to create a scheduled job.",
        category: "SCHEDULED JOBS",
        bindings: SCHEDULE_NEW,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::ScheduleMutation,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ScheduleEdit,
        label: "Edit selected job",
        summary: "Opens the selected scheduled job in the edit form.",
        category: "SCHEDULED JOBS",
        bindings: SCHEDULE_EDIT,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::ScheduleMutation,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ScheduleToggle,
        label: "Enable or disable job",
        summary: "Enables or disables the selected scheduled job.",
        category: "SCHEDULED JOBS",
        bindings: SCHEDULE_TOGGLE,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::ScheduleMutation,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ScheduleTrigger,
        label: "Run selected job now",
        summary: "Runs the selected scheduled job now.",
        category: "SCHEDULED JOBS",
        bindings: SCHEDULE_TRIGGER,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::ScheduleMutation,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ScheduleArmDelete,
        label: "Begin delete chord",
        summary: "First `d` of `dd`: arms deletion of the selected scheduled job.",
        category: "SCHEDULED JOBS",
        bindings: SCHEDULE_ARM_DELETE,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        // The first `d` is only a local chord arm; the daemon-backed delete
        // itself remains gated by connection/loading state below.
        availability: AvailabilitySelector::ScheduleSelection,
        show_in_help: false,
    },
    ActionDescriptor {
        id: ActionId::ScheduleDelete,
        label: "Delete selected job",
        summary: "Deletes the selected scheduled job (`dd`).",
        category: "SCHEDULED JOBS",
        bindings: SCHEDULE_DELETE,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::ScheduleMutation,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ScheduleRefresh,
        label: "Refresh scheduled jobs",
        summary: "Re-reads the scheduled jobs from the daemon.",
        category: "SCHEDULED JOBS",
        bindings: SCHEDULE_REFRESH,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Connected,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ScheduleToggleHistory,
        label: "Toggle scheduled job history",
        summary: "Switches between active jobs and every job including old disabled history.",
        category: "SCHEDULED JOBS",
        bindings: SCHEDULE_TOGGLE_HISTORY,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Connected,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ScheduleLoadMore,
        label: "Load more scheduled jobs",
        summary: "Loads the next page of scheduled jobs from the daemon.",
        category: "SCHEDULED JOBS",
        bindings: SCHEDULE_LOAD_MORE,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Connected,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ThemeRoleCommit,
        label: "Preview or commit color",
        summary: "Previews the typed color, or commits it to the role.",
        category: "THEME ROLE",
        bindings: EDITOR_COMMIT,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::ThemeRoleEditor,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ThemeRoleReset,
        label: "Reset this role",
        summary: "Resets this theme role to the active theme's default color.",
        category: "THEME ROLE",
        bindings: EDITOR_RESET,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::ThemeRoleEditor,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::Close,
        label: "Close or cancel",
        summary: "Closes the current view or cancels the pending action.",
        category: "CURRENT VIEW",
        bindings: CLOSE,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::DeleteSession,
        label: "Delete selected session",
        summary: "Deletes the selected session after the double-tap `DD` (moves it to the trash).",
        category: "SESSION",
        bindings: NORMAL_DELETE_SESSION,
        command_aliases: &["delete", "del"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::SessionList,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::RotateSession,
        label: "Rotate session context",
        summary: "Rotates the selected session into a fresh context, carrying a handoff forward.",
        category: "SESSION",
        bindings: NORMAL_ROTATE_SESSION,
        command_aliases: &["rotate", "rot"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::SessionList,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::AbandonRotation,
        label: "Abandon blocked rotation",
        summary: "Moves the selected session's blocked rotation to a fresh replacement session that takes the sandbox and the seat; `:rotation-abandon <provider>[/<model>]` picks its launch. Run twice to confirm.",
        category: "SESSION",
        bindings: &[],
        command_aliases: &["rotation-abandon"],
        command_argument: CommandArgument::Optional,
        availability: AvailabilitySelector::SessionList,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::GotoSession,
        label: "Go to session",
        summary: "`:goto <id>` opens the session with that id, or with a unique prefix of at least 8 hex characters, wherever it sits: under a folded Epic, in another project or archived. An unknown or ambiguous prefix says which.",
        category: "SESSION",
        bindings: &[],
        command_aliases: &["goto"],
        command_argument: CommandArgument::Required,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ExternalReports,
        label: "External reports",
        summary: "`:external-reports` shows the external harness-report import (#3789): the last sync, reports seen, imported and linked as duplicates, and any error; `:external-reports sync` runs one import pass now with the hub's own gh login; `:external-reports filter` filters the focused Issues pane to the `external-report` label. Imported reports are untrusted P4 Issues until triage promotes them.",
        category: "OPERATOR VIEWS",
        bindings: &[],
        command_aliases: &["external-reports"],
        command_argument: CommandArgument::Optional,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::SeedMemory,
        label: "Memory",
        summary: "`:memory` opens the Memory pop-up: what the seed remembers, each item with its kind, state and scope, and the selected item whole with where it came from. `s`, `t` and `h` filter by scope, kind and history; `r` reads the list again.",
        category: "OPERATOR VIEWS",
        bindings: &[],
        command_aliases: &["memory"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::Archives,
        label: "Open archives",
        summary: "Switches the session list to the Archive zone.",
        category: "NAVIGATION",
        bindings: NORMAL_ARCHIVES,
        command_aliases: &["archives"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::Model,
        label: "Choose model",
        summary: "Opens the model picker, or `:model <name>` selects a model for new launches.",
        category: "SESSION",
        bindings: &[],
        command_aliases: &["model", "mod"],
        command_argument: CommandArgument::Optional,
        availability: AvailabilitySelector::Always,
        show_in_help: false,
    },
    ActionDescriptor {
        id: ActionId::Sessions,
        label: "List sessions",
        summary: "Lists sessions in the session list.",
        category: "NAVIGATION",
        bindings: &[],
        command_aliases: &["sessions", "ls"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: false,
    },
    ActionDescriptor {
        id: ActionId::Alerts,
        label: "Show attention alerts",
        summary: "Toggles the notification and attention history overlay.",
        category: "NAVIGATION",
        bindings: NORMAL_ALERTS,
        command_aliases: &["alerts", "att", "attention"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::Quit,
        label: "Quit",
        summary: "Quits rsi (the daemon and its sessions keep running).",
        category: "WINDOW",
        bindings: NORMAL_QUIT,
        command_aliases: &["quit", "q", "qall", "qa", "quit!", "q!"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::Projects,
        label: "Choose project",
        summary: "Opens the project picker.",
        category: "PROJECT",
        bindings: NORMAL_PROJECTS,
        command_aliases: &["projects"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::Project,
        label: "Switch project",
        summary: "Switches to the named project, or opens the picker without a name.",
        category: "PROJECT",
        bindings: &[],
        command_aliases: &["project"],
        command_argument: CommandArgument::Optional,
        availability: AvailabilitySelector::Always,
        show_in_help: false,
    },
    ActionDescriptor {
        id: ActionId::Blank,
        label: "Launch blank session",
        summary: "Opens the blank general-purpose session prompt; `:blank <text>` launches it directly.",
        category: "SESSION",
        bindings: NORMAL_BLANK,
        command_aliases: &["blank", "bl"],
        command_argument: CommandArgument::Optional,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ProjectNew,
        label: "Create project",
        summary: "Creates a project: `:project-new <name> [path]`, or opens the form.",
        category: "PROJECT",
        bindings: &[],
        command_aliases: &["project-new"],
        command_argument: CommandArgument::Optional,
        availability: AvailabilitySelector::Always,
        show_in_help: false,
    },
    ActionDescriptor {
        id: ActionId::ProjectEdit,
        label: "Edit project",
        summary: "Edits the named or current project.",
        category: "PROJECT",
        bindings: &[],
        command_aliases: &["project-edit"],
        command_argument: CommandArgument::Optional,
        availability: AvailabilitySelector::Always,
        show_in_help: false,
    },
    ActionDescriptor {
        id: ActionId::ProjectDelete,
        label: "Delete project",
        summary: "Deletes the named project; the name argument is required.",
        category: "PROJECT",
        bindings: &[],
        command_aliases: &["project-delete"],
        command_argument: CommandArgument::Required,
        availability: AvailabilitySelector::Always,
        show_in_help: false,
    },
    ActionDescriptor {
        id: ActionId::Intake,
        label: "Operator intake",
        summary: "Hands a request to the small-model intake agent, which files it as a triaged Issue without involving the manager; only a P1 mails the manager.",
        category: "PROJECT",
        bindings: &[],
        command_aliases: &["intake"],
        command_argument: CommandArgument::Required,
        availability: AvailabilitySelector::Always,
        show_in_help: false,
    },
    ActionDescriptor {
        id: ActionId::AwsSetup,
        label: "AWS Bedrock setup",
        summary: "Stores the Bedrock region (`:aws-setup <region>`), then opens the masked Bedrock key form and verifies the setup; `:aws-setup verify [model]` runs the live check alone, and bare `:aws-setup` shows the profile and region.",
        category: "SETTINGS",
        bindings: &[],
        command_aliases: &["aws-setup"],
        command_argument: CommandArgument::Optional,
        availability: AvailabilitySelector::Always,
        show_in_help: false,
    },
    ActionDescriptor {
        id: ActionId::ContextCap,
        label: "Coordinator context cap",
        summary: "Reads, sets or clears the coordinator context cap for a provider or model (`:context-cap <Provider[/model]> [pct|tokens|0|default]`).",
        category: "SETTINGS",
        bindings: &[],
        command_aliases: &["context-cap"],
        command_argument: CommandArgument::Optional,
        availability: AvailabilitySelector::Always,
        show_in_help: false,
    },
    ActionDescriptor {
        id: ActionId::WorkerContextCap,
        label: "Worker context cap",
        summary: "Reads, sets or clears the worker baton cap for a provider or model (`:worker-context-cap <Provider[/model]> [pct|tokens|0|default]`).",
        category: "SETTINGS",
        bindings: &[],
        command_aliases: &["worker-context-cap"],
        command_argument: CommandArgument::Optional,
        availability: AvailabilitySelector::Always,
        show_in_help: false,
    },
    ActionDescriptor {
        id: ActionId::LaunchAllow,
        label: "Launch model allowlist",
        summary: "Reads or sets the operator launch-model allowlist (`:launch-allow [models]`); an empty list means unrestricted.",
        category: "SETTINGS",
        bindings: &[],
        command_aliases: &["launch-allow"],
        command_argument: CommandArgument::Optional,
        availability: AvailabilitySelector::Always,
        show_in_help: false,
    },
    ActionDescriptor {
        id: ActionId::OpenRouterRoute,
        label: "OpenRouter model route",
        summary: "Reads, sets or clears one OpenRouter model's route (`:openrouter-route <model> [route]`).",
        category: "SETTINGS",
        bindings: &[],
        command_aliases: &["openrouter-route"],
        command_argument: CommandArgument::Optional,
        availability: AvailabilitySelector::Always,
        show_in_help: false,
    },
    ActionDescriptor {
        id: ActionId::SettingsCommand,
        label: "Open settings",
        summary: "Opens the settings pane.",
        category: "SETTINGS",
        bindings: NORMAL_SETTINGS_COMMAND,
        command_aliases: &["set", "settings"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::StopAll,
        label: "Emergency stop all",
        summary: "Emergency HARD stop: denies new paid work, cancels active model invocations, and marks interrupted sessions HARD.",
        category: "SESSION",
        bindings: NORMAL_STOP_ALL,
        command_aliases: &["stopall", "stop-all"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::Hooks,
        label: "Open hook settings",
        summary: "Opens settings at the Claude hooks list.",
        category: "SETTINGS",
        bindings: &[],
        command_aliases: &["hooks"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: false,
    },
    ActionDescriptor {
        id: ActionId::Skills,
        label: "Open skill settings",
        summary: "Opens settings at the Claude skills list.",
        category: "SETTINGS",
        bindings: &[],
        command_aliases: &["skills"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: false,
    },
    ActionDescriptor {
        id: ActionId::Diagnostics,
        label: "Open diagnostics",
        summary: "Opens the diagnostics overlay.",
        category: "OPERATOR VIEWS",
        bindings: &[],
        command_aliases: &["diagnostics", "diag"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: false,
    },
    ActionDescriptor {
        id: ActionId::Terminal,
        label: "Toggle terminal",
        summary: "Toggles the embedded terminal overlay (the shell keeps running when hidden).",
        category: "WINDOW",
        bindings: &[],
        command_aliases: &["term", "terminal", "shell"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: false,
    },
    ActionDescriptor {
        id: ActionId::Rate,
        label: "Rate selected session",
        summary: "Rates the selected session 1-10: `:rate <n>`, or opens the rating overlay (digits 1-9, 0 = 10).",
        category: "SESSION",
        bindings: &[],
        command_aliases: &["rate", "r"],
        command_argument: CommandArgument::Optional,
        availability: AvailabilitySelector::Always,
        show_in_help: false,
    },
    ActionDescriptor {
        id: ActionId::Split,
        label: "Split pane horizontally",
        summary: "Splits the focused pane horizontally (handled by the pane's window commands).",
        category: "WINDOW",
        bindings: &[],
        command_aliases: &["split", "sp"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: false,
    },
    ActionDescriptor {
        id: ActionId::VSplit,
        label: "Split pane vertically",
        summary: "Splits the focused pane vertically (handled by the pane's window commands).",
        category: "WINDOW",
        bindings: &[],
        command_aliases: &["vsplit", "vs"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: false,
    },
    ActionDescriptor {
        id: ActionId::ClosePane,
        label: "Close pane",
        summary: "Closes the focused pane.",
        category: "WINDOW",
        bindings: NORMAL_CLOSE_PANE,
        command_aliases: &["close", "clo"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::OnlyPane,
        label: "Close other panes",
        summary: "Closes every pane except the focused one (handled by the pane's window commands).",
        category: "WINDOW",
        bindings: &[],
        command_aliases: &["only", "on"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: false,
    },
    ActionDescriptor {
        id: ActionId::TabNew,
        label: "Create tab",
        summary: "Opens a new tab (handled by the pane's window commands).",
        category: "WINDOW",
        bindings: &[],
        command_aliases: &["tabnew", "tabe"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: false,
    },
    ActionDescriptor {
        id: ActionId::TabClose,
        label: "Close tab",
        summary: "Closes the current tab (handled by the pane's window commands).",
        category: "WINDOW",
        bindings: &[],
        command_aliases: &["tabclose", "tabc"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: false,
    },
    ActionDescriptor {
        id: ActionId::TabNext,
        label: "Next tab",
        summary: "Switches to the next tab.",
        category: "WINDOW",
        bindings: NORMAL_TAB_NEXT,
        command_aliases: &["tabnext", "tabn"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::TabPrev,
        label: "Previous tab",
        summary: "Switches to the previous tab.",
        category: "WINDOW",
        bindings: NORMAL_TAB_PREV,
        command_aliases: &["tabprev", "tabp", "tabprevious"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::SearchNext,
        label: "Next search match",
        summary: "Moves to the next match of the confirmed `/` search.",
        category: "SESSION LIST",
        bindings: NORMAL_SEARCH_NEXT,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::SearchPrev,
        label: "Previous search match",
        summary: "Moves to the previous match of the confirmed `/` search.",
        category: "SESSION LIST",
        bindings: NORMAL_SEARCH_PREV,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::NextAttention,
        label: "Next session needing attention",
        summary: "Jumps to the next session waiting for you (approval, question or held for recovery).",
        category: "NAVIGATION",
        bindings: NORMAL_NEXT_ATTENTION,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::PrevAttention,
        label: "Previous session needing attention",
        summary: "Jumps to the previous session waiting for you.",
        category: "NAVIGATION",
        bindings: NORMAL_PREV_ATTENTION,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::JumpAttention,
        label: "Jump to attention slot N",
        summary: "Jumps to the Nth session in the attention queue (`<Space>1` to `<Space>9`; bare digits stay Vim counts).",
        category: "NAVIGATION",
        bindings: NORMAL_JUMP_ATTENTION,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::NextLabelGroup,
        label: "Next label group",
        summary: "Moves the selection to the first session of the next label group.",
        category: "SESSION LIST",
        bindings: NORMAL_NEXT_LABEL_GROUP,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::PrevLabelGroup,
        label: "Previous label group",
        summary: "Moves the selection to the first session of the previous label group.",
        category: "SESSION LIST",
        bindings: NORMAL_PREV_LABEL_GROUP,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::GoToMainZone,
        label: "Go to Main zone",
        summary: "Switches the session list to the Main zone.",
        category: "SESSION LIST",
        bindings: NORMAL_GO_TO_MAIN_ZONE,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::GoToJobsZone,
        label: "Go to Jobs zone",
        summary: "Switches the session list to the Jobs zone of scheduled-job sessions.",
        category: "SESSION LIST",
        bindings: NORMAL_GO_TO_JOBS_ZONE,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::RecentCompletions,
        label: "Recent completions",
        summary: "Focuses the recent-completions list in the right sidebar.",
        category: "SESSION LIST",
        bindings: NORMAL_RECENT_COMPLETIONS,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::NavigateRight,
        label: "Enter from list",
        summary: "Enters the selected session from the list (moves focus right).",
        category: "NAVIGATION",
        bindings: NORMAL_NAVIGATE_RIGHT,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::AscendOrBack,
        label: "Ascend or go back",
        summary: "Ascends one container level, or returns from session detail to the list at the root.",
        category: "NAVIGATION",
        bindings: NORMAL_ASCEND_OR_BACK,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::SortPicker,
        label: "Choose sort order",
        summary: "Opens the session-list sort order picker.",
        category: "SESSION LIST",
        bindings: NORMAL_SORT_PICKER,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::Trash,
        label: "Open trash",
        summary: "Opens the trash browser of deleted sessions.",
        category: "SESSION LIST",
        bindings: NORMAL_TRASH,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::EnterInputInsert,
        label: "Type into the input bar",
        summary: "Enters the input bar in insert mode: `i` insert, `a` append, `o` / `O` open a new line below / above.",
        category: "TRANSCRIPT",
        bindings: NORMAL_ENTER_INPUT_INSERT,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::EnterSessionNormal,
        label: "Session normal mode",
        summary: "Enters the selected session's detail with the input bar in normal mode.",
        category: "TRANSCRIPT",
        bindings: NORMAL_ENTER_SESSION_NORMAL,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::PromptPreview,
        label: "Preview session prompt",
        summary: "Shows the full launch prompt of the selected session.",
        category: "TRANSCRIPT",
        bindings: NORMAL_PROMPT_PREVIEW,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::NextUserMessage,
        label: "Next user message",
        summary: "Selects the next user message in the transcript.",
        category: "TRANSCRIPT",
        bindings: NORMAL_NEXT_USER_MESSAGE,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::PrevUserMessage,
        label: "Previous user message",
        summary: "Selects the previous user message in the transcript.",
        category: "TRANSCRIPT",
        bindings: NORMAL_PREV_USER_MESSAGE,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::OpenFold,
        label: "Open fold",
        summary: "Expands the selected transcript event.",
        category: "TRANSCRIPT",
        bindings: NORMAL_OPEN_FOLD,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::CloseFold,
        label: "Close fold",
        summary: "Collapses the selected transcript event.",
        category: "TRANSCRIPT",
        bindings: NORMAL_CLOSE_FOLD,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ToggleFold,
        label: "Toggle fold",
        summary: "Toggles the selected transcript event between expanded and collapsed.",
        category: "TRANSCRIPT",
        bindings: NORMAL_TOGGLE_FOLD,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::CloseAllFolds,
        label: "Close all folds",
        summary: "Collapses every event in the transcript.",
        category: "TRANSCRIPT",
        bindings: NORMAL_CLOSE_ALL_FOLDS,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::OpenAllFolds,
        label: "Open all folds",
        summary: "Expands every event in the transcript.",
        category: "TRANSCRIPT",
        bindings: NORMAL_OPEN_ALL_FOLDS,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ToggleSystemEvents,
        label: "Toggle system events",
        summary: "Shows or hides system events in this transcript.",
        category: "TRANSCRIPT",
        bindings: NORMAL_TOGGLE_SYSTEM_EVENTS,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ToggleThinkingEvents,
        label: "Toggle thinking events",
        summary: "Shows or hides model thinking events in this transcript.",
        category: "TRANSCRIPT",
        bindings: NORMAL_TOGGLE_THINKING_EVENTS,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ToggleDaemonNotices,
        label: "Toggle daemon notices",
        summary: "Shows or hides daemon-injected notices (wakes, watches, agent mail) in this transcript; hidden by default. [u and ]u never land on them.",
        category: "TRANSCRIPT",
        bindings: NORMAL_TOGGLE_DAEMON_NOTICES,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::SessionInfo,
        label: "Session info",
        summary: "Opens the session info panel: id, provider and model, working directory, project, hierarchy, rating (1-10), label, tags and context usage.",
        category: "TRANSCRIPT",
        bindings: NORMAL_SESSION_INFO,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::RenameSession,
        label: "Rename session",
        summary: "Renames the selected session inline.",
        category: "SESSION",
        bindings: NORMAL_RENAME_SESSION,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ModelDropdown,
        label: "Model dropdown",
        summary: "Opens or closes the model dropdown for the next launch (plain `M` stays free for text surfaces).",
        category: "SESSION",
        bindings: NORMAL_MODEL_DROPDOWN,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::SwitchSessionModel,
        label: "Switch session model / effort",
        summary: "Opens a picker of the models and efforts this session's provider can switch to, within the operator launch-model allowlist. It shows the current and queued model and effort and whether the switch keeps the provider conversation; Enter queues it for the next turn, never interrupting a running turn.",
        category: "SESSION",
        bindings: NORMAL_SWITCH_SESSION_MODEL,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::SandboxDiff,
        label: "Sandbox diff and bring-back",
        summary: "Opens a read-only view of what the selected session changed in its sandbox: its branch, uncommitted files, commits and diff, with the commands that bring the branch back into the project checkout. `y` copies a command; the view runs none and changes nothing.",
        category: "SESSION",
        bindings: NORMAL_SANDBOX_DIFF,
        command_aliases: &["diff"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ReassignProject,
        label: "Change session project",
        summary: "Moves the selected session to another project.",
        category: "PROJECT",
        bindings: NORMAL_REASSIGN_PROJECT,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ToggleRotation,
        label: "Toggle auto-rotation",
        summary: "Disables or re-enables automatic context rotation for the selected session.",
        category: "SESSION",
        bindings: NORMAL_TOGGLE_ROTATION,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::TodoPanel,
        label: "Operator to-do panel",
        summary: "Shows or hides the right-hand operator to-do panel in session detail; the choice is remembered. The status line always shows the open count.",
        category: "OPERATOR VIEWS",
        bindings: NORMAL_TODO_PANEL,
        command_aliases: &["todo"],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::TodoNext,
        label: "To-do: next item",
        summary: "Moves the operator to-do cursor to the next item (opens the panel first when it is hidden).",
        category: "OPERATOR VIEWS",
        bindings: NORMAL_TODO_NEXT,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::TodoPrev,
        label: "To-do: previous item",
        summary: "Moves the operator to-do cursor to the previous item.",
        category: "OPERATOR VIEWS",
        bindings: NORMAL_TODO_PREV,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::TodoOpenLink,
        label: "To-do: open link",
        summary: "Opens the selected to-do item's linked Issue, session or URL.",
        category: "OPERATOR VIEWS",
        bindings: NORMAL_TODO_OPEN_LINK,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::TodoDone,
        label: "To-do: mark done",
        summary: "Marks the selected operator to-do item done after a y/n confirmation in the to-do pop-up; `<Space>du` undoes it for 60 seconds.",
        category: "OPERATOR VIEWS",
        bindings: NORMAL_TODO_DONE,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::TodoDismiss,
        label: "To-do: dismiss",
        summary: "Dismisses the selected operator to-do item without doing it after a y/n confirmation in the to-do pop-up; `<Space>du` undoes it for 60 seconds.",
        category: "OPERATOR VIEWS",
        bindings: NORMAL_TODO_DISMISS,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::TodoCopy,
        label: "To-do: copy command",
        summary: "Yanks (copies) the selected operator to-do item's command text to the clipboard; the item stays open.",
        category: "OPERATOR VIEWS",
        bindings: NORMAL_TODO_COPY,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::TodoRun,
        label: "To-do: run commands",
        summary: "Runs the selected operator to-do item's shell commands in your terminal: the TUI steps aside, shows each command with who added it and its sha256, and runs them only after you answer y at the prompt (`sudo` asks for its password there). Every command exiting 0 marks the item done; a failure keeps it open with the exit code. Each command is logged to `~/.rsi-seed/todo-run.log`. The daemon never runs them, and only your keypress starts a run.",
        category: "OPERATOR VIEWS",
        bindings: NORMAL_TODO_RUN,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::TodoCopyAll,
        label: "To-do: copy all commands",
        summary: "Copies every open operator to-do that carries commands as one shell block (a `# title (id)` comment and a `set -e` subshell per item) to the clipboard, for pasting instead of running; the same block as `seed todo commands`.",
        category: "OPERATOR VIEWS",
        bindings: NORMAL_TODO_COPY_ALL,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::TodoPopup,
        label: "To-do: open pop-up",
        summary: "Opens the selected operator to-do item in a pop-up with its full title, priority, link and the complete command text, and the yank, done, dismiss and open-link actions.",
        category: "OPERATOR VIEWS",
        bindings: NORMAL_TODO_POPUP,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::TodoUndo,
        label: "To-do: undo close",
        summary: "Reopens the operator to-do item you just marked done or dismissed, within 60 seconds of the close.",
        category: "OPERATOR VIEWS",
        bindings: NORMAL_TODO_UNDO,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::TodoAcknowledge,
        label: "To-do: caught up",
        summary: "Clears the new and closed-since-last-visit highlights in the operator to-do panel.",
        category: "OPERATOR VIEWS",
        bindings: NORMAL_TODO_ACKNOWLEDGE,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::CommitAndPush,
        label: "Commit and push",
        summary: "Continues the selected session with `/ci_commit` to commit and push its work.",
        category: "SESSION",
        bindings: NORMAL_COMMIT_AND_PUSH,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::OpenSessionInNewTab,
        label: "Open in new tab",
        summary: "Opens the selected session in a new tab.",
        category: "WINDOW",
        bindings: NORMAL_OPEN_SESSION_IN_NEW_TAB,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::GitPanel,
        label: "Git panel (lazygit)",
        summary: "Suspends the TUI and runs lazygit in the session's working directory.",
        category: "FILES",
        bindings: NORMAL_GIT_PANEL,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::Btop,
        label: "System monitor (btop)",
        summary: "Suspends the TUI and runs btop when it is installed.",
        category: "FILES",
        bindings: NORMAL_BTOP,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::FileExplorer,
        label: "File explorer",
        summary: "Toggles the left-anchored file explorer drawer.",
        category: "FILES",
        bindings: NORMAL_FILE_EXPLORER,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::Telescope,
        label: "Find file",
        summary: "Opens the fuzzy file finder.",
        category: "FILES",
        bindings: NORMAL_TELESCOPE,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::OpenRecentFile,
        label: "Open recent file N",
        summary: "Opens the Nth most recent file (`gf1` to `gf9`).",
        category: "FILES",
        bindings: NORMAL_OPEN_RECENT_FILE,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: false,
    },
    ActionDescriptor {
        id: ActionId::PromptCreator,
        label: "Prompt creator",
        summary: "Opens the prompt creator and editor.",
        category: "FILES",
        bindings: NORMAL_PROMPT_CREATOR,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::CommandPalette,
        label: "Command palette",
        summary: "Opens the command palette, the same palette as `:`.",
        category: "DISCOVERY",
        bindings: NORMAL_COMMAND_PALETTE,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::QuestionModal,
        label: "Answer waiting question",
        summary: "Opens the question modal for a session waiting on your answer.",
        category: "OPERATOR VIEWS",
        bindings: NORMAL_QUESTION_MODAL,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::ScheduleBrowserOpen,
        label: "Scheduled jobs",
        summary: "Opens the scheduled jobs browser.",
        category: "SCHEDULED JOBS",
        bindings: NORMAL_SCHEDULE_BROWSER_OPEN,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::CreateGroup,
        label: "Create Group",
        summary: "Creates a top-level Group container.",
        category: "HIERARCHY",
        bindings: NORMAL_CREATE_GROUP,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
    ActionDescriptor {
        id: ActionId::CreateEpic,
        label: "Create Epic",
        summary: "Creates an Epic container under the current Group.",
        category: "HIERARCHY",
        bindings: NORMAL_CREATE_EPIC,
        command_aliases: &[],
        command_argument: CommandArgument::None,
        availability: AvailabilitySelector::Always,
        show_in_help: true,
    },
];

fn route_for_surface(surface: ActionSurface) -> Option<ActionRoute> {
    match surface {
        ActionSurface::SessionList => Some(ActionRoute::Normal),
        ActionSurface::Settings => Some(ActionRoute::Settings),
        ActionSurface::IssueTracker => Some(ActionRoute::IssueTracker),
        ActionSurface::ScheduleBrowser => Some(ActionRoute::ScheduleBrowser),
        ActionSurface::ThemeRoleEditor => Some(ActionRoute::ThemeRoleEditor),
        // Session detail and Prompt Creator use the normal Vim machine after
        // their local key handlers decline a key. Their actions therefore use
        // the Normal route even though they have distinct help origins.
        ActionSurface::Other => Some(ActionRoute::Normal),
    }
}

/// The request an available action `id` sends from `context`.
pub fn materialize(context: &ActionContext, id: ActionId) -> ActionRequest {
    let payload = match id {
        ActionId::IssueOpenSession => context
            .selected_issue_session_id
            .map(ActionPayload::Uuid)
            .unwrap_or(ActionPayload::None),
        ActionId::IssueCopyUuid | ActionId::IssueCopyNumber => context
            .selected_id
            .map(ActionPayload::Uuid)
            .unwrap_or(ActionPayload::None),
        ActionId::CopySessionUuid
        | ActionId::ScheduleEdit
        | ActionId::ScheduleToggle
        | ActionId::ScheduleTrigger
        | ActionId::ScheduleDelete => context
            .selected_id
            .map(ActionPayload::Uuid)
            .unwrap_or(ActionPayload::None),
        ActionId::EditThemeRole | ActionId::ResetThemeRole | ActionId::ThemeRoleReset => context
            .selected_theme_role
            .map(ActionPayload::ThemeRole)
            .unwrap_or(ActionPayload::Index(context.settings_selected_index)),
        _ => ActionPayload::None,
    };
    ActionRequest { id, payload }
}

fn session_list_action_surface(context: &ActionContext) -> bool {
    context.surface == ActionSurface::SessionList
        || (context.origin == HelpOrigin::SessionDetail && context.session_detail_actions_available)
}

/// The one line an unavailable action gives when the daemon's `served_methods`
/// lacks a method the action needs.
pub const NOT_SERVED_REASON: &str = "this daemon does not serve it";

/// The daemon feature `id` needs, when it is one of the later features that
/// the daemon's `served_methods` can take away (TERMINAL-LANE.md, "STEP 7
/// part 2c"). The Settings row actions depend on the section they run in.
#[must_use]
pub fn daemon_feature_of(id: ActionId, context: &ActionContext) -> Option<DaemonFeature> {
    let section = context.settings_category;
    let feature = match id {
        ActionId::DowngradeOperatorPause | ActionId::ClearOperatorPause => {
            DaemonFeature::OperatorPause
        }
        ActionId::ClearProviderUsageHold => DaemonFeature::UsageHold,
        ActionId::RotateSession => DaemonFeature::RotateSession,
        ActionId::AbandonRotation => DaemonFeature::AbandonRotation,
        ActionId::ToggleRotation => DaemonFeature::ToggleRotation,
        ActionId::ExternalReports => DaemonFeature::ExternalReports,
        ActionId::SeedMemory => DaemonFeature::SeedMemory,
        ActionId::Intake => DaemonFeature::Intake,
        ActionId::Rate => DaemonFeature::SessionRating,
        ActionId::CreateGroup | ActionId::CreateEpic => DaemonFeature::CreateContainer,
        ActionId::PromptCreator => DaemonFeature::PromptFiles,
        ActionId::Hooks => DaemonFeature::ClaudeHooksRead,
        ActionId::Skills => DaemonFeature::ClaudeSkillsRead,
        ActionId::ScheduleBrowserOpen
        | ActionId::ScheduleRefresh
        | ActionId::ScheduleToggleHistory
        | ActionId::ScheduleLoadMore => DaemonFeature::ScheduleBrowse,
        ActionId::ScheduleNew => DaemonFeature::ScheduleCreate,
        ActionId::ScheduleEdit => DaemonFeature::ScheduleUpdate,
        ActionId::ScheduleToggle => DaemonFeature::ScheduleToggle,
        ActionId::ScheduleTrigger => DaemonFeature::ScheduleTrigger,
        ActionId::ScheduleArmDelete | ActionId::ScheduleDelete => DaemonFeature::ScheduleDelete,
        ActionId::ProviderKeySet => DaemonFeature::ProviderKeySet,
        ActionId::ProviderKeyRotate => DaemonFeature::ProviderKeyRotate,
        ActionId::ProviderKeyCheck => DaemonFeature::ProviderKeyCheck,
        ActionId::ProviderKeyImport => DaemonFeature::ProviderKeyImport,
        ActionId::SettingsAdd => match section {
            SettingsSection::ApiProviders => DaemonFeature::CustomProvidersPut,
            SettingsSection::ClaudeHooks => DaemonFeature::ClaudeHooksWrite,
            _ => return None,
        },
        ActionId::SettingsDelete => match section {
            SettingsSection::ApiProviders => DaemonFeature::CustomProvidersDelete,
            SettingsSection::ClaudeHooks => DaemonFeature::ClaudeHooksWrite,
            SettingsSection::ClaudeSkills => DaemonFeature::ClaudeSkillDelete,
            SettingsSection::ProviderKeys => DaemonFeature::ProviderKeyClear,
            _ => return None,
        },
        ActionId::SettingsEnable if section == SettingsSection::ClaudeSkills => {
            DaemonFeature::ClaudeSkillEnable
        }
        _ => return None,
    };
    Some(feature)
}

/// True when the daemon's `served_methods` takes `descriptor` away in
/// `context`: no key, no command and no help row offers it.
#[must_use]
pub fn hidden_by_daemon(descriptor: &ActionDescriptor, context: &ActionContext) -> bool {
    daemon_feature_of(descriptor.id, context)
        .is_some_and(|feature| context.hidden_features.hides(feature))
}

pub fn availability(descriptor: &ActionDescriptor, context: &ActionContext) -> ActionAvailability {
    use AvailabilitySelector::*;
    if hidden_by_daemon(descriptor, context) {
        return ActionAvailability::Unavailable {
            reason: NOT_SERVED_REASON,
        };
    }
    let available = match descriptor.availability {
        Always => context.mode == ActionMode::Normal,
        ContextHelp => true,
        SessionList => {
            context.surface == ActionSurface::SessionList && context.mode == ActionMode::Normal
        }
        SessionListConnected => {
            context.surface == ActionSurface::SessionList
                && context.mode == ActionMode::Normal
                && context.connected
        }
        Navigation => match context.surface {
            ActionSurface::SessionList => {
                context.mode == ActionMode::Normal && context.has_selection
            }
            ActionSurface::Settings => {
                context.settings_focus == SettingsFocus::Categories || context.has_selection
            }
            ActionSurface::IssueTracker => context.has_selection && !context.issue_loading,
            ActionSurface::ScheduleBrowser => {
                context.has_selection && !context.issue_loading && !context.schedule_loading
            }
            _ => false,
        },
        ContinueSessionMutation => {
            session_list_action_surface(context)
                && context.mode == ActionMode::Normal
                && context.operator
                && context.connected
                && context.has_selection
                && context.selected_session_leaf
                && matches!(
                    context.selected_session_status,
                    Some(
                        rsi_common::types::SessionStatus::Running
                            | rsi_common::types::SessionStatus::WaitingApproval
                            | rsi_common::types::SessionStatus::Completed
                            | rsi_common::types::SessionStatus::Failed
                            | rsi_common::types::SessionStatus::Interrupted
                    )
                )
        }
        RunningLeafSessionMutation => {
            session_list_action_surface(context)
                && context.mode == ActionMode::Normal
                && context.operator
                && context.connected
                && context.has_selection
                && context.selected_session_leaf
                && matches!(
                    context.selected_session_status,
                    Some(
                        rsi_common::types::SessionStatus::Starting
                            | rsi_common::types::SessionStatus::Running
                            | rsi_common::types::SessionStatus::WaitingApproval
                    )
                )
        }
        PinSessionMutation => {
            context.surface == ActionSurface::SessionList
                && context.mode == ActionMode::Normal
                && context.operator
                && context.connected
                && context.has_selection
                && context.selected_session_status.is_some()
                && !matches!(
                    context.selected_session_status,
                    Some(rsi_common::types::SessionStatus::Deleted)
                )
        }
        ArchiveSessionMutation => {
            context.surface == ActionSurface::SessionList
                && context.mode == ActionMode::Normal
                && context.operator
                && context.connected
                && context.has_selection
                && context.selected_session_status.is_some()
                && !matches!(
                    context.selected_session_status,
                    Some(
                        rsi_common::types::SessionStatus::Archived
                            | rsi_common::types::SessionStatus::Deleted
                    )
                )
        }
        ArchivedSessionListMutation => {
            context.surface == ActionSurface::SessionList
                && context.mode == ActionMode::Normal
                && context.operator
                && context.connected
                && context.session_list_zone == Some(SessionListZone::Archive)
                && context.has_selection
                && matches!(
                    context.selected_session_status,
                    Some(rsi_common::types::SessionStatus::Archived)
                )
        }
        HierarchyAscend => {
            context.surface == ActionSurface::SessionList
                && context.mode == ActionMode::Normal
                && context.hierarchy_descended
        }
        CopySessionUuid => {
            matches!(
                context.focus,
                ActionFocus::SessionList | ActionFocus::DetailListProxy
            ) && context.selected_id.is_some()
        }
        Settings => context.surface == ActionSurface::Settings,
        IssueTracker => context.surface == ActionSurface::IssueTracker,
        IssueLocal => {
            context.surface == ActionSurface::IssueTracker
                && context.issue_tab == Some(crate::types::IssueWorkspaceTab::Local)
                && context.mode != ActionMode::Text
        }
        IssueLocalSelection => {
            context.surface == ActionSurface::IssueTracker
                && context.issue_tab == Some(crate::types::IssueWorkspaceTab::Local)
                && context.has_selection
                && context.mode != ActionMode::Text
        }
        IssueLocalActiveSelection => {
            context.surface == ActionSurface::IssueTracker
                && context.issue_tab == Some(crate::types::IssueWorkspaceTab::Local)
                && context.has_selection
                && context.mode == ActionMode::Normal
                && context.connected
                && !context.issue_retry_pending
                && context.selected_issue_status == Some(ActionIssueStatus::Active)
                && context.selected_issue_archived == Some(false)
        }
        IssueLocalDependencySelection => {
            context.surface == ActionSurface::IssueTracker
                && context.issue_tab == Some(crate::types::IssueWorkspaceTab::Local)
                && context.has_selection
                && context.mode == ActionMode::Normal
                && context.connected
                && !context.issue_retry_pending
                && !context.issue_loading
        }
        IssueLocalTerminalSelection => {
            context.surface == ActionSurface::IssueTracker
                && context.issue_tab == Some(crate::types::IssueWorkspaceTab::Local)
                && context.has_selection
                && context.mode == ActionMode::Normal
                && context.connected
                && !context.issue_retry_pending
                && context.selected_issue_status == Some(ActionIssueStatus::Terminal)
                && context.selected_issue_archived == Some(false)
        }
        IssueLocalArchivedTerminalSelection => {
            context.surface == ActionSurface::IssueTracker
                && context.issue_tab == Some(crate::types::IssueWorkspaceTab::Local)
                && context.has_selection
                && context.mode == ActionMode::Normal
                && context.connected
                && !context.issue_retry_pending
                && context.selected_issue_status == Some(ActionIssueStatus::Terminal)
                && context.selected_issue_archived == Some(true)
        }
        IssueCancelConfirmation => {
            context.surface == ActionSurface::IssueTracker
                && context.issue_tab == Some(crate::types::IssueWorkspaceTab::Local)
                && context.has_selection
                && context.mode == ActionMode::PendingDelete
                && context.connected
                && !context.issue_retry_pending
                && context.selected_issue_status == Some(ActionIssueStatus::Active)
                && context.selected_issue_archived == Some(false)
        }
        IssueArchiveConfirmation => {
            context.surface == ActionSurface::IssueTracker
                && context.issue_tab == Some(crate::types::IssueWorkspaceTab::Local)
                && context.has_selection
                && context.mode == ActionMode::PendingArchive
                && context.connected
                && !context.issue_retry_pending
                && context.selected_issue_status == Some(ActionIssueStatus::Terminal)
                && context.selected_issue_archived == Some(false)
        }
        IssueSelection => {
            context.surface == ActionSurface::IssueTracker
                && context.has_selection
                && context.mode == ActionMode::Normal
        }
        IssueLinkedSession => {
            context.surface == ActionSurface::IssueTracker
                && context.selected_issue_session_id.is_some()
        }
        IssueStaleEditor => {
            context.surface == ActionSurface::IssueTracker
                && context.mode == ActionMode::Text
                && context.issue_stale_editor
        }
        IssueRefresh => {
            context.surface == ActionSurface::IssueTracker
                && context.connected
                && context.mode == ActionMode::Normal
        }
        IssueFormSelection => {
            context.surface == ActionSurface::IssueTracker
                && context.mode == ActionMode::Text
                && context.issue_form_selectable
                && !context.issue_retry_pending
        }
        IssueRetryMutation => {
            context.surface == ActionSurface::IssueTracker
                && context.connected
                && context.issue_retry_pending
                && matches!(context.mode, ActionMode::Normal | ActionMode::Text)
        }
        IssueLocalInspector => {
            context.surface == ActionSurface::IssueTracker
                && context.issue_tab == Some(crate::types::IssueWorkspaceTab::Local)
                && context.issue_inspector
                && context.mode == ActionMode::Normal
                && context.has_selection
                && !context.issue_loading
        }
        IssueBoard => {
            context.surface == ActionSurface::IssueTracker
                && context.issue_tab == Some(crate::types::IssueWorkspaceTab::Local)
                && context.issue_board
                && !context.issue_inspector
                && context.mode == ActionMode::Normal
        }
        IssueBoardSelection => {
            context.surface == ActionSurface::IssueTracker
                && context.issue_tab == Some(crate::types::IssueWorkspaceTab::Local)
                && context.issue_board
                && !context.issue_inspector
                && context.mode == ActionMode::Normal
                && context.has_selection
                && context.connected
                && !context.issue_retry_pending
        }
        IssueLocalTableActiveSelection => {
            context.surface == ActionSurface::IssueTracker
                && context.issue_tab == Some(crate::types::IssueWorkspaceTab::Local)
                && !context.issue_board
                && context.has_selection
                && context.mode == ActionMode::Normal
                && context.connected
                && !context.issue_retry_pending
                && context.selected_issue_status == Some(ActionIssueStatus::Active)
                && context.selected_issue_archived == Some(false)
        }
        ScheduleBrowser => context.surface == ActionSurface::ScheduleBrowser,
        ScheduleSelection => {
            context.surface == ActionSurface::ScheduleBrowser && context.has_selection
        }
        SchedulePendingDelete => {
            context.surface == ActionSurface::ScheduleBrowser
                && context.has_selection
                && context.mode == ActionMode::PendingDelete
        }
        ScheduleMutation => {
            context.surface == ActionSurface::ScheduleBrowser
                && context.connected
                && !context.schedule_loading
                && match descriptor.id {
                    ActionId::ScheduleNew => true,
                    ActionId::ScheduleDelete => {
                        context.has_selection && context.mode == ActionMode::PendingDelete
                    }
                    _ => context.has_selection,
                }
        }
        ThemeRoleEditor => context.surface == ActionSurface::ThemeRoleEditor,
        ThemeRoleOverride => {
            context.surface == ActionSurface::Settings
                && context.settings_focus == SettingsFocus::Items
                && context.selected_theme_role_overridden
        }
        Connected => context.connected,
        ContextualOpen => {
            (context.surface == ActionSurface::Settings
                && context.settings_focus == SettingsFocus::Items
                && context.settings_row_editable)
                || (context.surface == ActionSurface::Settings
                    && context.settings_focus == SettingsFocus::Categories)
                || (context.surface == ActionSurface::SessionList
                    && context.mode == ActionMode::Normal
                    && context.has_selection)
                || (context.origin == HelpOrigin::SessionDetail
                    && context.session_detail_actions_available
                    && context.mode == ActionMode::Normal
                    && context.has_selection)
        }
        SettingsSurface => context.surface == ActionSurface::Settings,
        SettingsCategories => {
            context.surface == ActionSurface::Settings
                && context.settings_focus == SettingsFocus::Categories
        }
        SettingsItems => {
            context.surface == ActionSurface::Settings
                && context.settings_focus == SettingsFocus::Items
        }
        SettingsForward => {
            context.surface == ActionSurface::Settings
                && context.settings_focus == SettingsFocus::Categories
        }
        SettingsEditable => {
            context.surface == ActionSurface::Settings
                && context.settings_focus == SettingsFocus::Items
                && context.settings_row_editable
        }
        SettingsAdd => {
            context.surface == ActionSurface::Settings
                && context.settings_focus == SettingsFocus::Items
                && matches!(
                    context.settings_category,
                    SettingsSection::ApiProviders
                        | SettingsSection::ClaudeHooks
                        | SettingsSection::Budgets
                )
        }
        SettingsDelete => {
            context.surface == ActionSurface::Settings
                && context.settings_focus == SettingsFocus::Items
                && context.settings_row_deletable
                && matches!(
                    context.settings_category,
                    SettingsSection::ApiProviders
                        | SettingsSection::ClaudeHooks
                        | SettingsSection::ClaudeSkills
                        | SettingsSection::Budgets
                        | SettingsSection::ProviderKeys
                )
        }
        SettingsEnable => {
            context.surface == ActionSurface::Settings
                && context.settings_focus == SettingsFocus::Items
                && context.settings_row_enableable
                && context.settings_category == SettingsSection::ClaudeSkills
        }
        SettingsMoveColumn => {
            context.surface == ActionSurface::Settings
                && context.settings_focus == SettingsFocus::Items
                && context.settings_category == SettingsSection::SessionList
                && (1..=crate::types::NavigatorOptionalColumn::ALL.len())
                    .contains(&context.settings_selected_index)
        }
        ProviderKeys => {
            context.surface == ActionSurface::Settings
                && context.settings_focus == SettingsFocus::Items
                && context.settings_category == SettingsSection::ProviderKeys
                && context.settings_row_exists
        }
        SettingsApply => context.surface == ActionSurface::Settings && context.settings_pending > 0,
        SettingsRefresh => {
            context.surface == ActionSurface::Settings
                && context.settings_focus == SettingsFocus::Items
                && context.connected
                && (DAEMON_FEATURE_SECTIONS.contains(&context.settings_category)
                    || matches!(
                        context.settings_category,
                        SettingsSection::Usage
                            | SettingsSection::Budgets
                            | SettingsSection::MemoryDreaming
                    ))
        }
    };
    if available {
        ActionAvailability::Available(materialize(context, descriptor.id))
    } else {
        ActionAvailability::Unavailable {
            reason: match descriptor.availability {
                Connected => "daemon is disconnected",
                SessionListConnected => "navigation refresh is unavailable while disconnected",
                Navigation => "no selectable row",
                ContinueSessionMutation
                | RunningLeafSessionMutation
                | PinSessionMutation
                | ArchiveSessionMutation
                | ArchivedSessionListMutation => "selected session is not eligible for this action",
                HierarchyAscend => "already at the hierarchy root",
                ScheduleMutation => {
                    "scheduled job action is unavailable while loading or disconnected"
                }
                IssueLinkedSession => "selected issue has no linked session",
                IssueLocalSelection
                | IssueSelection
                | ScheduleSelection
                | SchedulePendingDelete => "no matching selected object",
                ThemeRoleOverride => "selected role has no override",
                ContextualOpen => "no selection to open",
                ContextHelp => "text entry owns printable question marks",
                SettingsRefresh => "daemon-backed settings are unavailable while disconnected",
                SettingsApply => "no pending settings changes",
                _ => "action is unavailable in this context",
            },
        }
    }
}

pub fn available_actions(context: &ActionContext) -> Vec<AvailableAction> {
    let route = route_for_surface(context.surface);
    ACTION_DESCRIPTORS
        .iter()
        .filter(|descriptor| descriptor.show_in_help)
        .filter(|descriptor| overlay_permits_descriptor(context, descriptor))
        .filter(|descriptor| {
            descriptor
                .bindings
                .iter()
                .any(|binding| Some(binding.route) == route)
        })
        .filter_map(|descriptor| match availability(descriptor, context) {
            ActionAvailability::Available(request) => Some(AvailableAction {
                descriptor,
                request,
            }),
            ActionAvailability::Unavailable { .. } => None,
        })
        .collect()
}

/// Count the descriptors shown by the complete help reference.
#[must_use]
pub fn all_commands_descriptor_count() -> usize {
    ACTION_DESCRIPTORS
        .iter()
        .filter(|descriptor| descriptor.id != ActionId::OpenRecentFile)
        .count()
}

/// Return every binding that applies to the captured help context.
#[must_use]
pub fn bindings_for_action(action: &AvailableAction, context: &ActionContext) -> Vec<&'static str> {
    if action.request.id == ActionId::ContextHelp
        && (matches!(context.mode, ActionMode::Text | ActionMode::Search)
            || context.role_editor_text_entry)
    {
        return vec!["Ctrl-Alt-G"];
    }
    let Some(route) = route_for_surface(context.surface) else {
        return Vec::new();
    };
    action
        .descriptor
        .bindings
        .iter()
        .filter(|binding| binding.route == route)
        .map(|binding| binding.sequence)
        .collect()
}

fn normalized_key(key: KeyEvent, context: &ActionContext) -> Option<&'static str> {
    // Legacy terminals report an uppercase byte either with no modifier or
    // with SHIFT, depending on their keyboard protocol. Treat both as the
    // same documented uppercase binding while continuing to reject every
    // other modified printable key.
    if key.modifiers == KeyModifiers::CONTROL {
        return match key.code {
            KeyCode::Char('l') => Some("Ctrl-L"),
            KeyCode::Char('r') => Some("Ctrl-R"),
            KeyCode::Enter => Some("Ctrl-Enter"),
            _ => None,
        };
    }
    if key.modifiers == (KeyModifiers::CONTROL | KeyModifiers::ALT)
        && key.code == KeyCode::Char('g')
    {
        return Some("Ctrl-Alt-G");
    }
    let shifted_uppercase = key.modifiers == KeyModifiers::SHIFT
        && matches!(
            key.code,
            KeyCode::Char(value) if value.is_ascii_uppercase() || matches!(value, '{' | '}')
        );
    if key.modifiers != KeyModifiers::NONE && !shifted_uppercase {
        return None;
    }
    if context.surface == ActionSurface::IssueTracker {
        // #5433: the board keys, registry-routed on the Issues surface only so
        // other surfaces keep their own handling of these letters.
        match key.code {
            KeyCode::Char('v') => return Some("v"),
            KeyCode::Char('H') => return Some("H"),
            KeyCode::Char('L') => return Some("L"),
            KeyCode::Char('J') => return Some("J"),
            KeyCode::Char('K') => return Some("K"),
            KeyCode::Char('D') => return Some("D"),
            KeyCode::Char('z') => return Some("z"),
            _ => {}
        }
    }
    match key.code {
        KeyCode::Char(' ') => Some("Space"),
        KeyCode::Char('d') if context.mode == ActionMode::PendingDelete => Some("dd"),
        KeyCode::Char('y') if context.mode == ActionMode::PendingYank => Some("yy"),
        KeyCode::Char('#') if context.mode == ActionMode::PendingYank => Some("y#"),
        KeyCode::Char('g') if context.mode == ActionMode::PendingJump => Some("gg"),
        KeyCode::Char('?') => Some("?"),
        KeyCode::Char('j') => Some("j"),
        KeyCode::Char('k') => Some("k"),
        KeyCode::Char('q') => Some("q"),
        KeyCode::Char('h') => Some("h"),
        KeyCode::Char('l') => Some("l"),
        KeyCode::Char('a') => Some("a"),
        KeyCode::Char('e') => Some("e"),
        KeyCode::Char('R') => Some("R"),
        KeyCode::Char('r') => Some("r"),
        KeyCode::Char('n') => Some("n"),
        KeyCode::Char('S') => Some("S"),
        KeyCode::Char('p') => Some("p"),
        KeyCode::Char('b') => Some("b"),
        KeyCode::Char('A') => Some("A"),
        KeyCode::Char('y') => Some("y"),
        KeyCode::Char('#') => Some("#"),
        KeyCode::Char('[') => Some("["),
        KeyCode::Char(']') => Some("]"),
        KeyCode::Char('f') => Some("f"),
        KeyCode::Char('s') => Some("s"),
        KeyCode::Char('g') => Some("g"),
        KeyCode::Char('G') => Some("G"),
        KeyCode::Char('O') => Some("O"),
        KeyCode::Char('o') => Some("o"),
        KeyCode::Char('B') => Some("B"),
        KeyCode::Char('{') => Some("{"),
        KeyCode::Char('}') => Some("}"),
        KeyCode::Char('t') => Some("t"),
        KeyCode::Char('d') => Some("d"),
        KeyCode::Char('x') => Some("x"),
        KeyCode::Char('X') => Some("X"),
        KeyCode::Char('P') => Some("P"),
        KeyCode::Char('U') => Some("U"),
        KeyCode::Char('T') => Some("T"),
        KeyCode::Char('/') => Some("/"),
        KeyCode::Char('-') => Some("-"),
        KeyCode::Char('+') => Some("+"),
        KeyCode::Char('w') => Some("w"),
        KeyCode::Enter => Some("Enter"),
        KeyCode::Tab => Some("Tab"),
        KeyCode::PageUp => Some("PageUp"),
        KeyCode::PageDown => Some("PageDown"),
        KeyCode::Esc => Some("Esc"),
        KeyCode::Left => Some("Left"),
        KeyCode::Right => Some("Right"),
        KeyCode::Delete => Some("Delete"),
        KeyCode::Down => Some("j"),
        KeyCode::Up => Some("k"),
        _ => None,
    }
}

pub fn request_for_key(context: &ActionContext, key: KeyEvent) -> ActionAvailability {
    let Some(route) = route_for_surface(context.surface) else {
        return ActionAvailability::Unavailable {
            reason: "no registered surface",
        };
    };
    let Some(key) = normalized_key(key, context) else {
        return ActionAvailability::Unavailable {
            reason: "key is not registered",
        };
    };
    let mut matched_binding = false;
    for descriptor in ACTION_DESCRIPTORS.iter().filter(|descriptor| {
        overlay_permits_descriptor(context, descriptor)
            && descriptor.bindings.iter().any(|binding| {
                binding.route == route
                    && binding.sequence == key
                    && (descriptor.id != ActionId::ContextHelp
                        || context_help_binding_applies(key, context))
            })
    }) {
        matched_binding = true;
        if let available @ ActionAvailability::Available(_) = availability(descriptor, context) {
            return available;
        }
    }
    if !matched_binding {
        return ActionAvailability::Unavailable {
            reason: "key is not registered",
        };
    }
    ActionAvailability::Unavailable {
        reason: "action is unavailable in this context",
    }
}

pub fn has_binding_for_key(context: &ActionContext, key: KeyEvent) -> bool {
    let Some(route) = route_for_surface(context.surface) else {
        return false;
    };
    let Some(key) = normalized_key(key, context) else {
        return false;
    };
    ACTION_DESCRIPTORS.iter().any(|descriptor| {
        overlay_permits_descriptor(context, descriptor)
            && descriptor.bindings.iter().any(|binding| {
                binding.route == route
                    && binding.sequence == key
                    && (descriptor.id != ActionId::ContextHelp
                        || context_help_binding_applies(key, context))
            })
    })
}

/// Overlays that own their key handling expose only contextual help through
/// the registry; their documented keys are discovery-only catalog entries.
fn overlay_permits_descriptor(context: &ActionContext, descriptor: &ActionDescriptor) -> bool {
    !context.overlay_blocks_normal_actions || descriptor.id == ActionId::ContextHelp
}

fn context_help_binding_applies(key: &'static str, context: &ActionContext) -> bool {
    key != "?" || (context.mode == ActionMode::Normal && !context.role_editor_text_entry)
}

pub fn descriptor_for_request(
    context: &ActionContext,
    request: ActionRequest,
) -> Option<&'static ActionDescriptor> {
    let route = route_for_surface(context.surface)?;
    ACTION_DESCRIPTORS.iter().find(|descriptor| {
        descriptor.id == request.id
            && descriptor
                .bindings
                .iter()
                .any(|binding| binding.route == route)
    })
}

pub fn recheck_request(context: &ActionContext, request: ActionRequest) -> ActionAvailability {
    descriptor_for_request(context, request)
        .map(|descriptor| availability(descriptor, context))
        .unwrap_or(ActionAvailability::Unavailable {
            reason: "action is not registered for this surface",
        })
}

pub fn request_for_alias(alias: &str) -> Option<ActionRequest> {
    ACTION_DESCRIPTORS
        .iter()
        .find(|descriptor| descriptor.command_aliases.contains(&alias))
        .map(|descriptor| ActionRequest::plain(descriptor.id))
}

/// Find the longest registered command spelling at a word boundary.
/// The rest of the input belongs to the selected descriptor's argument policy.
#[must_use]
pub fn resolve_command(input: &str) -> Option<(&'static ActionDescriptor, &str)> {
    let input = input.trim();
    ACTION_DESCRIPTORS
        .iter()
        .flat_map(|descriptor| {
            descriptor
                .command_aliases
                .iter()
                .map(move |alias| (descriptor, *alias))
        })
        .filter_map(|(descriptor, alias)| {
            input.strip_prefix(alias).and_then(|rest| {
                (rest.is_empty() || rest.starts_with(char::is_whitespace)).then_some((
                    descriptor,
                    alias.len(),
                    rest.trim(),
                ))
            })
        })
        .max_by_key(|(_, length, _)| *length)
        .map(|(descriptor, _, args)| (descriptor, args))
}

#[must_use]
pub fn command_descriptor(id: ActionId) -> Option<&'static ActionDescriptor> {
    ACTION_DESCRIPTORS
        .iter()
        .find(|descriptor| descriptor.id == id && !descriptor.command_aliases.is_empty())
}

pub fn binding_sequence(id: ActionId, route: ActionRoute) -> Option<&'static str> {
    ACTION_DESCRIPTORS
        .iter()
        .filter(|descriptor| descriptor.id == id)
        .flat_map(|descriptor| descriptor.bindings)
        .find(|binding| binding.route == route)
        .map(|binding| binding.sequence)
}

// ─── Overlay contextual help catalog (Issue #547) ───────────────────────────
//
// Overlays other than Scheduled Jobs and the Theme Role Editor own their key
// handling in `overlay::handle_overlay_key` match arms rather than through
// the action registry. The entries below describe those handlers so
// contextual help is truthful for every focusable overlay. They are
// DISCOVERY-ONLY: they are not `ActionDescriptor`s, carry no route, and are
// never consulted by `request_for_key`, `has_binding_for_key`, or the command
// palette. The overlay's own handler remains the sole executor of each key.

/// What an overlay help entry does, so help can group and tests can verify
/// every overlay advertises a way out plus at least one real action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayHelpRole {
    /// Leaves the overlay or current sub-mode.
    Close,
    /// Moves selection, focus, scroll, or field.
    Navigate,
    /// Performs an overlay-specific operation.
    Action,
    /// Edits text or a value in place.
    Edit,
}

/// One discovery-only help row: display keys, short description, role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverlayHelpEntry {
    pub keys: &'static str,
    pub label: &'static str,
    pub role: OverlayHelpRole,
}

const fn nav(keys: &'static str, label: &'static str) -> OverlayHelpEntry {
    OverlayHelpEntry {
        keys,
        label,
        role: OverlayHelpRole::Navigate,
    }
}
const fn act(keys: &'static str, label: &'static str) -> OverlayHelpEntry {
    OverlayHelpEntry {
        keys,
        label,
        role: OverlayHelpRole::Action,
    }
}
const fn edit(keys: &'static str, label: &'static str) -> OverlayHelpEntry {
    OverlayHelpEntry {
        keys,
        label,
        role: OverlayHelpRole::Edit,
    }
}
const fn close(keys: &'static str, label: &'static str) -> OverlayHelpEntry {
    OverlayHelpEntry {
        keys,
        label,
        role: OverlayHelpRole::Close,
    }
}

/// Distinct key-handling classes for overlays and overlay-like focus targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayHelpClass {
    CreateEntityNormal,
    CreateEntityInsert,
    CreateEntityBody,
    CreateEntityTopology,
    ModelPicker,
    SortPicker,
    ThemePicker,
    ProjectPicker,
    ParentPicker,
    FileExplorer,
    FileExplorerFinder,
    FileExplorerViewerFocus,
    FileViewer,
    Telescope,
    CommandPalette,
    ManagerScope,
    ManagerBoard,
    ManagerDecisions,
    ManagerPolicy,
    ManagerTextEntry,
    Notifications,
    RecentCompletions,
    QuestionNormal,
    QuestionInsert,
    TrashBrowser,
    SettlementBrowser,
    GraphNavigate,
    GraphEmpty,
    GraphDetail,
    GraphEditField,
    GraphPicker,
    ProjectForm,
    ProviderForm,
    HookForm,
    HookConflict,
    BudgetPolicyForm,
    ScheduleForm,
    RenameSession,
    TextAreaBgEditor,
    DaemonTextEditor,
    PromptPreview,
    SkillPreview,
    TodoPopup,
    Diagnostics,
    SessionInfo,
    Rating,
    Terminal,
    MemorySearch,
    AiCommand,
    AiChat,
    Dialectic,
    InputModal,
    ProviderCredentialForm,
    LaunchPrompt,
    LaunchSettings,
    ContinuePrompt,
    /// Global manager workspace (`gm`, #1213).
    GlobalManagerWorkspace,
    /// Global dashboard (`gd`, #3317).
    GlobalDashboard,
    /// Operator notice queue (`<Space>ge`, #4060).
    OperatorNotices,
    StandingDirectives,
    TopologyExperiments,
    Fleet,
    FleetFilter,
    FleetSort,
    FleetGroups,
    ModelSwitch,
    SandboxDiff,
    /// The Memory pop-up (`:memory`).
    SeedMemory,
    /// The correction form of the Memory pop-up.
    SeedMemoryCorrect,
}

impl OverlayHelpClass {
    /// Every overlay help class once, in `index()` order.
    pub const ALL: &'static [Self] = &[
        Self::CreateEntityNormal,
        Self::CreateEntityInsert,
        Self::CreateEntityBody,
        Self::CreateEntityTopology,
        Self::ModelPicker,
        Self::SortPicker,
        Self::ThemePicker,
        Self::ProjectPicker,
        Self::ParentPicker,
        Self::FileExplorer,
        Self::FileExplorerFinder,
        Self::FileExplorerViewerFocus,
        Self::FileViewer,
        Self::Telescope,
        Self::CommandPalette,
        Self::ManagerScope,
        Self::ManagerBoard,
        Self::ManagerDecisions,
        Self::ManagerPolicy,
        Self::ManagerTextEntry,
        Self::Notifications,
        Self::RecentCompletions,
        Self::QuestionNormal,
        Self::QuestionInsert,
        Self::TrashBrowser,
        Self::SettlementBrowser,
        Self::GraphNavigate,
        Self::GraphEmpty,
        Self::GraphDetail,
        Self::GraphEditField,
        Self::GraphPicker,
        Self::ProjectForm,
        Self::ProviderForm,
        Self::HookForm,
        Self::HookConflict,
        Self::BudgetPolicyForm,
        Self::ScheduleForm,
        Self::RenameSession,
        Self::TextAreaBgEditor,
        Self::PromptPreview,
        Self::SkillPreview,
        Self::Diagnostics,
        Self::SessionInfo,
        Self::Rating,
        Self::Terminal,
        Self::MemorySearch,
        Self::AiCommand,
        Self::AiChat,
        Self::Dialectic,
        Self::InputModal,
        Self::ProviderCredentialForm,
        Self::LaunchPrompt,
        Self::LaunchSettings,
        Self::ContinuePrompt,
        Self::GlobalManagerWorkspace,
        Self::Fleet,
        Self::FleetFilter,
        Self::FleetSort,
        Self::FleetGroups,
        Self::ModelSwitch,
        Self::DaemonTextEditor,
        Self::TodoPopup,
        Self::GlobalDashboard,
        Self::OperatorNotices,
        Self::StandingDirectives,
        Self::TopologyExperiments,
        Self::SandboxDiff,
        Self::SeedMemory,
        Self::SeedMemoryCorrect,
    ];

    /// Exhaustive position in `ALL` (guards `ALL` against omissions).
    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::CreateEntityNormal => 0,
            Self::CreateEntityInsert => 1,
            Self::CreateEntityBody => 2,
            Self::CreateEntityTopology => 3,
            Self::ModelPicker => 4,
            Self::SortPicker => 5,
            Self::ThemePicker => 6,
            Self::ProjectPicker => 7,
            Self::ParentPicker => 8,
            Self::FileExplorer => 9,
            Self::FileExplorerFinder => 10,
            Self::FileExplorerViewerFocus => 11,
            Self::FileViewer => 12,
            Self::Telescope => 13,
            Self::CommandPalette => 14,
            Self::ManagerScope => 15,
            Self::ManagerBoard => 16,
            Self::ManagerDecisions => 17,
            Self::ManagerPolicy => 18,
            Self::ManagerTextEntry => 19,
            Self::Notifications => 20,
            Self::RecentCompletions => 21,
            Self::QuestionNormal => 22,
            Self::QuestionInsert => 23,
            Self::TrashBrowser => 24,
            Self::SettlementBrowser => 25,
            Self::GraphNavigate => 26,
            Self::GraphEmpty => 27,
            Self::GraphDetail => 28,
            Self::GraphEditField => 29,
            Self::GraphPicker => 30,
            Self::ProjectForm => 31,
            Self::ProviderForm => 32,
            Self::HookForm => 33,
            Self::HookConflict => 34,
            Self::BudgetPolicyForm => 35,
            Self::ScheduleForm => 36,
            Self::RenameSession => 37,
            Self::TextAreaBgEditor => 38,
            Self::PromptPreview => 39,
            Self::SkillPreview => 40,
            Self::Diagnostics => 41,
            Self::SessionInfo => 42,
            Self::Rating => 43,
            Self::Terminal => 44,
            Self::MemorySearch => 45,
            Self::AiCommand => 46,
            Self::AiChat => 47,
            Self::Dialectic => 48,
            Self::InputModal => 49,
            Self::ProviderCredentialForm => 50,
            Self::LaunchPrompt => 51,
            Self::LaunchSettings => 52,
            Self::ContinuePrompt => 53,
            Self::GlobalManagerWorkspace => 54,
            Self::Fleet => 55,
            Self::FleetFilter => 56,
            Self::FleetSort => 57,
            Self::FleetGroups => 58,
            Self::ModelSwitch => 59,
            Self::DaemonTextEditor => 60,
            Self::TodoPopup => 61,
            Self::GlobalDashboard => 62,
            Self::OperatorNotices => 63,
            Self::StandingDirectives => 64,
            Self::TopologyExperiments => 65,
            Self::SandboxDiff => 66,
            Self::SeedMemory => 67,
            Self::SeedMemoryCorrect => 68,
        }
    }
}

/// A class's help title and ordered entry groups. Groups let classes share
/// one definition of common key sets instead of repeating them.
#[derive(Debug, Clone, Copy)]
pub struct OverlayHelpRoute {
    pub class: OverlayHelpClass,
    pub title: &'static str,
    pub groups: &'static [&'static [OverlayHelpEntry]],
}

impl OverlayHelpRoute {
    pub fn entries(&self) -> impl Iterator<Item = &'static OverlayHelpEntry> + '_ {
        self.groups.iter().flat_map(|group| group.iter())
    }

    /// The rows this route shows under the operator's editing mode (#1628).
    /// Vim shows `entries()` unchanged. Standard swaps the shared Vim text
    /// groups for their Standard counterparts and rewrites or drops the rows
    /// that only exist in Vim's Normal mode.
    #[must_use]
    pub fn entries_for(&self, standard: bool) -> Vec<OverlayHelpEntry> {
        if !standard {
            return self.entries().copied().collect();
        }
        if self.class == OverlayHelpClass::FileViewer {
            return FILE_VIEWER_STANDARD.to_vec();
        }
        let mut rows = Vec::new();
        for group in self.groups {
            if std::ptr::eq(*group, TEXT_SURFACE) {
                rows.extend_from_slice(TEXT_SURFACE_STANDARD);
            } else if std::ptr::eq(*group, PROMPT_TEXT_TOOLS) {
                rows.extend_from_slice(PROMPT_TEXT_TOOLS_STANDARD);
            } else {
                for entry in *group {
                    match standard_rewrite(entry) {
                        StandardRow::Keep => rows.push(*entry),
                        StandardRow::Replace(row) => rows.push(row),
                        StandardRow::Drop => {}
                    }
                }
            }
        }
        rows
    }
}

/// What a Vim-mode help row becomes under Standard editing.
enum StandardRow {
    Keep,
    Replace(OverlayHelpEntry),
    Drop,
}

/// Rows that name Vim's Normal mode have no Standard counterpart as written:
/// there is no Normal mode, so they are reworded or removed.
fn standard_rewrite(entry: &OverlayHelpEntry) -> StandardRow {
    match (entry.keys, entry.label) {
        ("Esc (normal mode), Ctrl-Q", _) => StandardRow::Replace(close("Esc, Ctrl-Q", "Close")),
        ("Esc", "Save draft and close (normal mode)") => {
            StandardRow::Replace(close("Esc", "Save draft and close"))
        }
        ("Esc", "Return to normal mode") => {
            StandardRow::Replace(close("Esc", "Save draft and close"))
        }
        ("Enter", "Insert newline (insert mode)") => {
            StandardRow::Replace(edit("Enter", "Insert newline"))
        }
        ("Ctrl-O, Tab (normal)", label) => StandardRow::Replace(nav("Ctrl-O", label)),
        ("Type, Backspace" | "Type / Backspace", label) => {
            StandardRow::Replace(edit("Type, arrows, Backspace / Delete, Ctrl-A", label))
        }
        ("Home / End", "Jump to first / last") => StandardRow::Drop,
        ("? (normal)", _) => StandardRow::Replace(act("Ctrl-Alt-G", "Show this help")),
        ("Space N (normal)", _) | ("Space e", "Close explorer (viewer normal mode)") => {
            StandardRow::Drop
        }
        _ => StandardRow::Keep,
    }
}

/// `overlay::list::handle_filter_list_nav_key`: navigation for a picker whose
/// list is filtered by typing. Printable keys (j, k, g, G) type into the filter.
const FILTER_LIST_NAV: &[OverlayHelpEntry] = &[
    nav("Down / Up, Ctrl-J / Ctrl-K", "Move selection"),
    nav("Home / End", "Jump to first / last"),
];
/// `overlay::list::handle_list_nav_key`.
const LIST_NAV: &[OverlayHelpEntry] = &[
    nav("j / k, Down / Up", "Move selection"),
    nav("g / G", "Jump to first / last"),
];
/// `overlay::handle_text_overlay_prompt_leader` for non-text overlays.
const OVERLAY_LEADER: &[OverlayHelpEntry] = &[
    act("Space N", "Close and open a blank session prompt"),
    act("Space ;", "Open the command palette"),
];
const CREATE_ENTITY_COMMON: &[OverlayHelpEntry] = &[
    act("Ctrl-Enter", "Create entity"),
    close("Ctrl-D", "Discard draft and close"),
];
/// `input_surface::handle_key` shared vim text surface.
const TEXT_SURFACE: &[OverlayHelpEntry] = &[
    edit("i / a / o", "Enter insert mode (normal mode)"),
    nav("Esc", "Return to normal mode (insert mode)"),
    nav("h j k l, w b", "Move cursor (normal mode)"),
];
/// `input_surface::standard`: the non-modal text surface (#1628).
const TEXT_SURFACE_STANDARD: &[OverlayHelpEntry] = &[
    edit("Type, Left / Right, Home / End", "Edit and move the cursor"),
    nav("Ctrl-Left / Ctrl-Right", "Move by word"),
    edit("Shift + movement, Ctrl-A", "Select; Ctrl-A selects all"),
    edit("Ctrl-C / Ctrl-X / Ctrl-V", "Copy / cut / paste"),
    edit("Ctrl-Z / Ctrl-Shift-Z", "Undo / redo"),
    edit("Backspace / Delete", "Delete a character (Ctrl: a word)"),
    nav("Esc", "Clear the selection, then close"),
];
/// The file viewer under Standard editing: always an editor, no Vim modes.
const FILE_VIEWER_STANDARD: &[OverlayHelpEntry] = &[
    close("Esc, Ctrl-Q", "Close viewer"),
    act("Ctrl-S", "Save file"),
    act("Ctrl-F", "Find"),
    nav("F3 / Shift-F3", "Next / previous match"),
    act("Alt-M", "Toggle markdown preview"),
    nav("PageDown / PageUp", "Scroll one page"),
    edit("Type, Left / Right, Home / End", "Edit and move the cursor"),
    nav("Ctrl-Left / Ctrl-Right", "Move by word"),
    edit("Shift + movement, Ctrl-A", "Select; Ctrl-A selects all"),
    edit("Ctrl-C / Ctrl-X / Ctrl-V", "Copy / cut / paste"),
    edit("Ctrl-Z / Ctrl-Shift-Z", "Undo / redo"),
    nav("Ctrl-H", "Back to the session list"),
];
const FORM_FIELDS: &[OverlayHelpEntry] = &[
    nav("Tab / Shift-Tab", "Next / previous field"),
    edit("Type, Backspace", "Edit focused field"),
];
const DIALOG_TEXT: &[OverlayHelpEntry] = &[edit("Type, Backspace", "Edit text")];
/// `overlay::handle_overlay_prompt_keys` / `handle_focused_input_prompt_keys`
/// text tools shared by launch and continue prompts.
const PROMPT_TEXT_TOOLS: &[OverlayHelpEntry] = &[
    act("Ctrl-Y", "Compile prompt"),
    act("a / d", "Accept / discard the compiled preview"),
    act("Ctrl-Shift-G", "Grammar and spelling correction"),
    act("Ctrl-A", "AI command on text"),
    act("Ctrl-Shift-A", "Ask AI about text"),
    act(
        "Ctrl-V",
        "Paste from clipboard (images become @path references)",
    ),
];
/// `PROMPT_TEXT_TOOLS` with the AI command on its Standard chord.
const PROMPT_TEXT_TOOLS_STANDARD: &[OverlayHelpEntry] = &[
    act("Ctrl-Y", "Compile prompt"),
    act("a / d", "Accept / discard the compiled preview"),
    act("Ctrl-Shift-G", "Grammar and spelling correction"),
    act("Ctrl-Alt-A", "AI command on text"),
    act("Ctrl-Shift-A", "Ask AI about text"),
    act(
        "Ctrl-V",
        "Paste from clipboard (images become @path references)",
    ),
];
const GRAPH_PAN: &[OverlayHelpEntry] = &[
    nav("H / J / K / L", "Pan graph view"),
    nav("c", "Camera follows selection"),
];
const GRAPH_TOOLS: &[OverlayHelpEntry] = &[
    act("t", "Open topology picker"),
    act("o", "Open saved-workflow picker"),
    act("r", "Run authored draft"),
    act("x", "Interrupt running execution"),
];
const MANAGER_SECTIONS: &[OverlayHelpEntry] = &[
    nav(
        "1 / 2 / 3 / 4 / 5",
        "Board / Decisions / Inbox / Inspect / Policy",
    ),
    nav("Tab / Shift-Tab", "Next / previous section"),
    nav("[ / ]", "Previous / next Inspect subsection (Inspect)"),
];
const MANAGER_LEDGER: &[OverlayHelpEntry] = &[
    act("o", "Open the selected row's session"),
    nav("n / p", "Next / previous page"),
    act("r", "Reload section"),
    nav("PageDown / PageUp", "Scroll detail"),
    close("Esc / q", "Close manager"),
];

pub static OVERLAY_HELP_ROUTES: &[OverlayHelpRoute] = &[
    OverlayHelpRoute {
        class: OverlayHelpClass::CreateEntityNormal,
        title: "Create Entity / Normal",
        groups: &[
            &[
                nav("Tab / Shift-Tab", "Next / previous field"),
                nav(
                    "n / b / k / T / t",
                    "Focus name / body / kind / tag / topology",
                ),
                edit("i", "Edit focused text field"),
                edit("h / l", "Previous / next kind (kind field)"),
                edit("Ctrl-P / Ctrl-Shift-P", "Cycle provider forward / backward"),
                edit("e / E", "Cycle effort forward / backward"),
                edit("s", "Toggle sandbox"),
                act("m", "Open model picker"),
                act("gp", "Open parent picker"),
                act("Enter", "Create entity"),
                close("Esc", "Save draft and close"),
            ],
            CREATE_ENTITY_COMMON,
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::CreateEntityInsert,
        title: "Create Entity / Insert",
        groups: &[
            &[
                edit("Type, Backspace", "Edit name or tag"),
                edit("Space / , / Tab", "Commit tag chip (tag field)"),
                nav("Esc", "Return to normal mode"),
            ],
            CREATE_ENTITY_COMMON,
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::CreateEntityBody,
        title: "Create Entity / Body",
        groups: &[
            &[
                nav("Tab / Shift-Tab", "Next / previous field"),
                edit("Enter", "Insert newline (insert mode)"),
                close("Esc", "Save draft and close (normal mode)"),
            ],
            TEXT_SURFACE,
            CREATE_ENTITY_COMMON,
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::CreateEntityTopology,
        title: "Create Entity / Topology",
        groups: &[
            &[
                edit("Type, Backspace", "Filter topologies"),
                nav("j / k, Down / Up, G", "Move selection"),
                act("Space", "Toggle topology preview"),
                act("Enter", "Choose topology and advance"),
                nav("Esc", "Clear topology and focus kind"),
            ],
            CREATE_ENTITY_COMMON,
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::ModelPicker,
        title: "Model Picker",
        groups: &[
            LIST_NAV,
            &[
                edit("/", "Filter models by name or ID"),
                nav(
                    "Up / Down / Ctrl-N / Ctrl-P",
                    "Navigate filtered models while typing a filter",
                ),
                nav("Home / End", "First / last filtered model"),
                edit(
                    "Backspace / Ctrl-W / Ctrl-U",
                    "Delete filter character / word / whole query",
                ),
                nav("Tab / Shift-Tab", "Next / previous provider"),
                act("1-9", "Select numbered model (not while typing a filter)"),
                act("Enter", "Select model"),
                close(
                    "Esc",
                    "Stop typing a filter (keeps it); else close model picker",
                ),
                close("q", "Close model picker (not while typing a filter)"),
                act(
                    "Space (check-box mode)",
                    "Check or uncheck the highlighted model (manager grant launches)",
                ),
                act(
                    "Enter (check-box mode)",
                    "Apply the checked models; Esc closes unchanged",
                ),
            ],
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::SortPicker,
        title: "Sort Picker",
        groups: &[
            LIST_NAV,
            &[
                act("Enter", "Apply sort order"),
                close("Esc / q", "Close without changing"),
            ],
            OVERLAY_LEADER,
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::ThemePicker,
        title: "Theme Picker",
        groups: &[
            &[
                nav("j / k, Down / Up", "Move and preview theme"),
                nav("g / G", "Preview first / last theme"),
                act("1-9", "Apply numbered theme"),
                act("Enter", "Apply theme"),
                close("Esc / q", "Revert preview and close"),
            ],
            OVERLAY_LEADER,
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::ProjectPicker,
        title: "Project Picker",
        groups: &[
            FILTER_LIST_NAV,
            &[
                edit("Type, Backspace", "Filter projects"),
                act("Enter", "Select project"),
                act("Ctrl-N", "New project"),
                act("Ctrl-E", "Edit highlighted project"),
                act("Ctrl-D", "Delete highlighted project"),
                close("Esc", "Close picker"),
            ],
            OVERLAY_LEADER,
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::ParentPicker,
        title: "Parent Picker",
        groups: &[
            FILTER_LIST_NAV,
            &[
                edit("Type, Backspace", "Filter parents"),
                act("Enter", "Set parent"),
                close("Esc", "Close picker"),
            ],
            OVERLAY_LEADER,
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::FileExplorer,
        title: "File Explorer",
        groups: &[
            LIST_NAV,
            &[
                nav(
                    "Ctrl-D / Ctrl-U, PageDown / PageUp",
                    "Move half / a full page",
                ),
                act("Enter / o", "Open file in the viewer, or toggle directory"),
                act("l / Right", "Expand directory or open file"),
                nav("h / Left", "Collapse directory or go to parent"),
                act("Tab", "Preview file without leaving the tree"),
                act("P", "Toggle follow preview"),
                act("z", "Collapse all directories"),
                act("R", "Refresh the tree from disk"),
            ],
            &[
                act("a", "Add file (end with / for a directory)"),
                act("A", "Add directory"),
                act("r", "Rename"),
                act("m", "Move to a project path"),
                act("c", "Copy to a project path"),
                act("d", "Delete to trash (confirm with y)"),
                act("u", "Undo last file operation"),
                act("yy / yn / yr", "Copy absolute path / name / relative path"),
                act("i", "Show size, modified time and mode"),
            ],
            &[
                act(". / H", "Toggle hidden files"),
                act("/", "Open fuzzy finder"),
                act(
                    "Ctrl-Shift-Left / Right, < / >",
                    "Narrow / widen the drawer",
                ),
                act("Ctrl-0 / =", "Reset drawer width"),
                nav("Ctrl-L", "Focus file viewer"),
                act("?", "Show explorer help"),
                close("Esc / q, Space", "Close explorer"),
            ],
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::FileExplorerFinder,
        title: "File Explorer / Finder",
        groups: &[&[
            edit("Type, Backspace", "Filter files"),
            edit("Ctrl-U / Ctrl-W", "Clear query / delete last segment"),
            nav("Down / Up, Ctrl-J / Ctrl-K", "Move selection"),
            act("Enter", "Open selected file"),
            nav("Esc", "Return to explorer tree"),
            close("Esc Esc", "Return to tree, then close explorer"),
        ]],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::FileExplorerViewerFocus,
        title: "File Explorer / Viewer Focus",
        groups: &[&[
            nav("Ctrl-H", "Focus explorer tree"),
            act("Other keys", "Go to the file viewer"),
            close("Space e", "Close explorer (viewer normal mode)"),
        ]],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::FileViewer,
        title: "File Viewer",
        groups: &[
            &[
                close("q, Space q", "Close viewer (normal mode)"),
                act("Space m", "Toggle markdown preview"),
                act("Space Space", "Open telescope file picker"),
                act("Space e", "Toggle the file explorer"),
                act("Ctrl-S", "Save file"),
                act(":", "Command mode (:w, :wq, :q, :q!, :e!, :N)"),
                act("/ / ?", "Search forward / backward"),
                nav("n / N", "Next / previous match"),
                nav("* / #", "Search word under cursor"),
                act("za / zo / zc", "Toggle / open / close fold"),
                act("zM / zR", "Close / open all folds"),
                nav("PageDown / PageUp", "Scroll one page"),
                nav("Backspace", "Back to session list"),
            ],
            TEXT_SURFACE,
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::Telescope,
        title: "Telescope",
        groups: &[
            &[
                edit("Type, Backspace", "Filter files"),
                edit("Ctrl-U", "Clear query"),
                nav("Down / Up, Ctrl-J / Ctrl-K", "Move selection"),
                act("Enter", "Open file in viewer"),
                close("Esc", "Close telescope"),
            ],
            OVERLAY_LEADER,
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::CommandPalette,
        title: "Command Palette",
        groups: &[&[
            edit("Type, Backspace", "Filter commands"),
            nav("Down / Ctrl-N, Up / Ctrl-P", "Move selection"),
            edit("Tab", "Edit command argument"),
            act("Enter", "Run selected command"),
            close("Esc", "Leave argument edit, then close"),
        ]],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::ManagerScope,
        title: "Manager Scope",
        groups: &[
            LIST_NAV,
            &[
                act("/", "Search Epics"),
                act("Space", "Toggle selected Epic"),
                act("a", "Select whole project"),
                act("Enter", "Save manager scope"),
                nav("Esc / Enter", "Finish search (search mode)"),
                close("Esc / q", "Close"),
            ],
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::ManagerBoard,
        title: "Manager Board",
        groups: &[MANAGER_SECTIONS, LIST_NAV, MANAGER_LEDGER],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::ManagerDecisions,
        title: "Manager Decisions",
        groups: &[
            MANAGER_SECTIONS,
            LIST_NAV,
            &[
                nav("h / l, Left / Right", "Highlight previous / next option"),
                act(
                    "Enter",
                    "Answer the highlighted option (or write an answer)",
                ),
                act("y", "Accept the asker's recommendation"),
                act("a", "Write your own answer"),
                act(
                    "X",
                    "Archive stale decisions (asks to confirm the count; never deletes)",
                ),
            ],
            MANAGER_LEDGER,
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::ManagerPolicy,
        title: "Manager Policy",
        groups: &[
            MANAGER_SECTIONS,
            LIST_NAV,
            &[
                edit("Enter / Space", "Edit selected policy field"),
                act(
                    "x / Delete",
                    "Remove the focused allowed model (draft only)",
                ),
                act("s", "Save policy"),
                act("r", "Reload policy"),
                close("Esc / q", "Close manager"),
            ],
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::ManagerTextEntry,
        title: "Manager / Text Entry",
        groups: &[&[
            edit("Type, Backspace", "Edit value"),
            edit("Ctrl-U", "Clear value"),
            act("Enter", "Submit"),
            close("Esc", "Cancel entry"),
        ]],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::Notifications,
        title: "Notifications",
        groups: &[
            LIST_NAV,
            &[
                nav(
                    "Ctrl-D / Ctrl-U, PageDown / PageUp",
                    "Scroll a selected notice of several lines",
                ),
                act("x", "Dismiss selected active notification"),
                act("N", "Dismiss all active notifications"),
                act("Enter", "Open linked session"),
                close("Esc / q", "Close"),
            ],
            &[
                nav("Ctrl+Arrows", "Move modal"),
                nav("Ctrl+Shift+Arrows", "Resize modal"),
                act("Ctrl+0", "Reset modal geometry"),
            ],
            OVERLAY_LEADER,
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::RecentCompletions,
        title: "Recent Completions",
        groups: &[
            LIST_NAV,
            &[
                act("Enter", "Open selected session"),
                act("i", "Return to input bar in insert mode"),
                close("Esc / q", "Close"),
            ],
            OVERLAY_LEADER,
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::QuestionNormal,
        title: "Question / Normal",
        groups: &[&[
            nav("j / k, Down / Up", "Move option cursor"),
            act("Space", "Select or toggle option"),
            act("1-9", "Select numbered option"),
            nav("Enter / Backspace", "Next / previous question"),
            edit("i", "Type a custom answer"),
            act("Ctrl-Enter", "Submit answers"),
            act("d", "Decline question"),
            close("Esc / q", "Hide question"),
        ]],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::QuestionInsert,
        title: "Question / Insert",
        groups: &[&[
            edit("Type", "Write custom answer"),
            act("Enter / Ctrl-Enter", "Submit answers"),
            edit("Shift-Enter", "Insert newline"),
            close("Esc", "Return to normal mode"),
        ]],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::TrashBrowser,
        title: "Trash",
        groups: &[
            &[
                nav("j / k, Down / Up", "Move selection"),
                nav("G", "Jump to last"),
                act("U", "Restore session"),
                act("D", "Purge session permanently"),
                close("Esc / q", "Close"),
            ],
            OVERLAY_LEADER,
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::SettlementBrowser,
        title: "Source Worktree Settlement",
        groups: &[
            &[
                nav("j / k, Down / Up", "Move selection"),
                nav("J / K, PageDown / PageUp", "Page selection"),
                act("Enter", "Audit selected worktree"),
                act("n", "Audit next custody page"),
                act("A", "Begin authorization"),
                act("r", "Refresh receipt"),
                close("Esc / q", "Close"),
            ],
            OVERLAY_LEADER,
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::GraphNavigate,
        title: "Graph Review",
        groups: &[
            &[
                nav("h j k l, arrows", "Move to neighboring node"),
                nav("[ / ]", "Predecessor / successor"),
                nav("g / G", "First / last node"),
                act("Enter", "Open node detail"),
                act("d", "Delete node"),
                act("u", "Undo edit"),
                act("z", "Toggle collapse"),
            ],
            GRAPH_TOOLS,
            GRAPH_PAN,
            &[close("q", "Close graph review")],
            OVERLAY_LEADER,
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::GraphEmpty,
        title: "Graph Review / Empty",
        groups: &[
            &[
                act("t", "Open topology picker"),
                act("o", "Open saved-workflow picker"),
            ],
            GRAPH_PAN,
            &[close("q", "Close graph review")],
            OVERLAY_LEADER,
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::GraphDetail,
        title: "Graph Review / Node Detail",
        groups: &[
            &[
                edit("i / I", "Edit node name / instructions"),
                nav("j / k, Down / Up", "Move edge selection"),
                nav("[ / ]", "Predecessor / successor"),
                act("x", "Delete edge, or interrupt while running"),
            ],
            GRAPH_TOOLS,
            GRAPH_PAN,
            &[
                nav("Esc", "Back out of detail"),
                close("q", "Close graph review"),
            ],
            OVERLAY_LEADER,
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::GraphEditField,
        title: "Graph Review / Edit Field",
        groups: &[&[
            edit("Type, Backspace", "Edit field"),
            act("Enter", "Commit field"),
            close("Esc", "Cancel edit"),
        ]],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::GraphPicker,
        title: "Graph Review / Picker",
        groups: &[
            LIST_NAV,
            &[
                nav("PageDown / Ctrl-D, PageUp / Ctrl-U", "Page selection"),
                act("Enter", "Choose item"),
                close("Esc", "Close picker"),
            ],
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::Fleet,
        title: "Fleet",
        groups: &[
            LIST_NAV,
            &[
                act("/", "Filter agents and usage groups"),
                act("Tab", "Focus agents / usage groups"),
                act("yy", "Copy selected session UUID"),
                act("s", "Choose sort column"),
                act("S", "Reverse sort"),
                act("b", "Group usage by project / provider / model"),
                act("w", "Rate window: 5 min / 1 h / 24 h"),
                act("Enter", "Open selected session"),
                act("r", "Refresh"),
                act(":", "Commands"),
                close("Esc / q", "Close fleet"),
            ],
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::FleetGroups,
        title: "Fleet usage",
        groups: &[
            LIST_NAV,
            &[
                act("/", "Filter usage groups and agents"),
                act("s", "Choose sort column"),
                act("S", "Reverse sort"),
                act("Tab / Enter", "Focus active agents"),
                act("b", "Group by project / provider / model"),
                act("w", "Rate window: 5 min / 1 h / 24 h"),
                act("r", "Refresh"),
                act(":", "Commands"),
                close("Esc / q", "Close fleet"),
            ],
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::FleetFilter,
        title: "Fleet filter",
        groups: &[&[
            act("Type / Backspace", "Edit filter"),
            close("Enter / Esc", "Finish filter"),
        ]],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::FleetSort,
        title: "Fleet sort",
        groups: &[&[
            act(
                "1 / 2 / 3 / 4 / 5",
                "Choose one of the five displayed sort columns",
            ),
            close("Esc", "Cancel sort"),
        ]],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::TopologyExperiments,
        title: "Topology experiments",
        groups: &[&[
            act("j / k", "Move the selection"),
            act(
                "Tab",
                "Cycle the Variants, Experiments and Ledger tabs (Ledger shows the selected experiment)",
            ),
            act(
                "a",
                "Approve the selected proposed variant (asks for a note)",
            ),
            act(
                "r",
                "Reject the selected proposed variant (asks for a note)",
            ),
            act(
                "R",
                "Revoke the selected approved variant (asks for a note)",
            ),
            act(
                "p",
                "Experiments: pause the selected running experiment, or resume a paused one (asks to confirm)",
            ),
            act(
                "s",
                "Experiments: stop the selected experiment (asks to confirm)",
            ),
            act("u", "Refresh the registry, the experiments and the ledger"),
            close("Esc", "Cancel the confirm or close"),
        ]],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::StandingDirectives,
        title: "Standing directives",
        groups: &[&[
            act("j / k", "Move selection or scroll full text"),
            act("Enter", "Read full text and before/after audit history"),
            act("a / e", "Add / edit an active revision"),
            act(
                "Tab / Shift-Tab",
                "Choose scope, text, provenance or expiry",
            ),
            act("Left / Right", "Choose scope in the add form"),
            act("Ctrl-S", "Save the form atomically"),
            act("x", "Expire the active directive now"),
            act("c / y", "Review full text / confirm Clear (retains audit)"),
            act("i", "Toggle expired and cleared audit rows"),
            act("R", "Refresh local scopes and directives"),
            act("n", "Queue a notice to the scope's current seat"),
            close("Esc", "Cancel form, return to list or close"),
        ]],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::GlobalManagerWorkspace,
        title: "Global Manager Workspace",
        groups: &[
            LIST_NAV,
            &[
                act("i", "Type to the selected seat's manager here"),
                act("t", "Select the console's own seat and type to it"),
                act("D", "Manage local standing directives across all scopes"),
                act("s", "Show the selected seat session's status"),
                act("x", "Halt the selected seat session (soft stop)"),
                act("X", "Halt the selected seat session now (press twice)"),
                act("a", "Archive the selected earlier seat session"),
                act(
                    "g e",
                    "Edit global manager coverage and permissions; b views budget; y on Review saves",
                ),
                act(
                    "n",
                    "Launch and appoint a manager (seat, launch, scope, grant)",
                ),
                act(
                    "b",
                    "Budget panel: every cap of the global node and each PM as used / limit, binding cap marked",
                ),
                act(
                    "b: + / 0-9",
                    "Raise the selected cap one step, or type a new limit; Enter saves the right grant and reads it back",
                ),
                act(
                    "Tab",
                    "Focus the conversation: j/k, Ctrl-D/U scroll, g/G ends",
                ),
                act(
                    "Enter / l",
                    "Open the seat's session in its project tab, or a child node's console",
                ),
                act("Backspace", "Open the parent node's console"),
                act("p", "Open the selected project's tab"),
                act("F", "Open the fleet workspace"),
                act("r", "Refresh the snapshot"),
                act(":", "Open the command palette"),
                close(
                    "Esc / q",
                    "Close (Esc leaves typing or the conversation first)",
                ),
            ],
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::GlobalDashboard,
        title: "Global Dashboard",
        groups: &[
            LIST_NAV,
            &[
                act("w", "Cycle the window: 1h, 24h, 7d"),
                act("s", "Cycle the sort: agents, tokens, cost, Issues"),
                act(
                    "c",
                    "Show the weekly scorecard (w: 7, 14 or 28 days; j/k scroll; c or Esc: back)",
                ),
                act(
                    "Enter / l",
                    "Open the selected project's tab and session list",
                ),
                act("t", "Show or hide the conversation pane"),
                act("i", "Type to the top-level manager; Enter sends"),
                act(
                    "n",
                    "Start a top-level manager (the appoint flow) when none is live",
                ),
                act(
                    "Tab",
                    "Focus the conversation: j/k, Ctrl-D/U scroll, g/G ends",
                ),
                act("gm", "Open the global manager workspace"),
                act("r", "Refresh the snapshot"),
                act(":", "Open the command palette"),
                close(
                    "Esc / q",
                    "Close (Esc leaves typing or the conversation first)",
                ),
            ],
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::OperatorNotices,
        title: "Operator Notices",
        groups: &[
            LIST_NAV,
            &[
                act(
                    "Enter / l",
                    "Read the selected report or escalation in full",
                ),
                act(
                    "r / x",
                    "Mark the selected report read (read means dismissed)",
                ),
                act("A", "Mark every unread report read (asks y to confirm)"),
                act("n", "Load the next page of older reports"),
                act("a", "Show or hide read reports and ruled escalations"),
                act("R", "Refresh the queue"),
                close("Esc / q", "Close (Esc leaves the full view first)"),
            ],
            OVERLAY_LEADER,
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::ProjectForm,
        title: "Project Form",
        groups: &[
            FORM_FIELDS,
            &[
                edit(
                    "Esc, h j k l w b e 0 $, x dd cw ciw, u",
                    "Vim editing in Name and Path: Esc leaves insert mode",
                ),
                edit("Left / Right", "Cycle color (color field)"),
                edit(
                    "Space / Left / Right",
                    "Toggle automatic rolling sync (rolling sync field)",
                ),
                act("Enter", "Save project"),
                close("Esc", "Cancel (from normal mode)"),
            ],
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::ProviderForm,
        title: "Provider Form",
        groups: &[
            &[
                nav("Tab / Shift-Tab", "Next / previous field"),
                act("Enter / Ctrl-Enter", "Save provider"),
                close("Esc (normal mode), Ctrl-Q", "Close"),
            ],
            TEXT_SURFACE,
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::ProviderCredentialForm,
        title: "Provider Key Form",
        groups: &[&[
            edit("Type / Backspace", "Edit masked credential"),
            act("Enter", "Save credential"),
            close("Esc", "Cancel and scrub"),
        ]],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::HookForm,
        title: "Hook Form",
        groups: &[
            FORM_FIELDS,
            &[
                edit("Up / Down", "Cycle event (event field)"),
                act("Enter", "Save hook"),
                close("Esc", "Close"),
            ],
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::HookConflict,
        title: "Hook Save Conflict",
        groups: &[
            &[
                act("o", "Overwrite settings on disk"),
                act("r", "Reload settings from disk"),
                close("c / Esc", "Cancel save"),
            ],
            OVERLAY_LEADER,
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::BudgetPolicyForm,
        title: "Budget Policy Form",
        groups: &[
            FORM_FIELDS,
            &[
                edit("Up / Down", "Cycle scope kind / model tier"),
                act("Enter", "Save policy"),
                close("Esc", "Close"),
            ],
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::ScheduleForm,
        title: "Schedule Form",
        groups: &[
            FORM_FIELDS,
            &[
                edit("Left / Right", "Cycle recurrence (recurrence field)"),
                act("Enter", "Save scheduled job"),
                close("Esc", "Return to Scheduled Jobs"),
            ],
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::RenameSession,
        title: "Rename Session",
        groups: &[
            DIALOG_TEXT,
            &[act("Enter", "Rename session"), close("Esc", "Cancel")],
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::TextAreaBgEditor,
        title: "Text Area Background",
        groups: &[
            &[
                edit("Type, Backspace", "Edit hex color"),
                act("Enter", "Apply color"),
                act("Delete", "Clear override"),
                close("Esc / q", "Close"),
            ],
            OVERLAY_LEADER,
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::DaemonTextEditor,
        title: "Daemon Text Setting",
        groups: &[
            DIALOG_TEXT,
            &[
                act("Enter", "Save value"),
                act("Delete", "Clear (use the default)"),
                close("Esc", "Cancel"),
            ],
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::PromptPreview,
        title: "Prompt Preview",
        groups: &[
            &[
                nav("j / k, Down / Up", "Preview next / previous session"),
                nav("G", "Preview last session"),
                nav("Ctrl-D / Ctrl-U", "Scroll preview down / up"),
                act("Enter", "Open selected session"),
                close("p / Esc / q", "Close"),
            ],
            OVERLAY_LEADER,
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::SkillPreview,
        title: "Skill Preview",
        groups: &[
            &[
                nav("j / k, Down / Up", "Scroll"),
                nav("Ctrl-D / Ctrl-U", "Half page down / up"),
                nav("g / Home, G / End", "Jump to top / bottom"),
                close("Esc / q", "Close"),
            ],
            OVERLAY_LEADER,
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::TodoPopup,
        title: "To-do Pop-up",
        groups: &[
            &[
                act("y", "Yank the command (the item stays open)"),
                act("d", "Mark done (asks y/n first)"),
                act("x", "Dismiss (asks y/n first)"),
                act("u", "Undo the last close (60 s)"),
                act("o", "Open the item's link"),
                nav("n / p", "Show next / previous item"),
                nav("j / k, Down / Up", "Scroll"),
                nav("Ctrl-D / Ctrl-U", "Scroll ten rows down / up"),
                nav("g / Home", "Jump to top"),
                act("y / Enter", "At the prompt: confirm the close"),
                close("n / Esc", "At the prompt: cancel; otherwise close"),
                close("q", "Close"),
            ],
            OVERLAY_LEADER,
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::Diagnostics,
        title: "Diagnostics",
        groups: &[&[close("Esc / q", "Close")], OVERLAY_LEADER],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::SessionInfo,
        title: "Session Info",
        groups: &[
            &[act("R", "Rate session"), close("Esc / q", "Close")],
            OVERLAY_LEADER,
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::ModelSwitch,
        title: "Switch Model / Effort",
        groups: &[
            &[
                nav("j / k, Down / Up", "Pick model"),
                nav("g / G", "First / last model"),
                edit("h / l, Left / Right", "Lower / raise effort"),
                act("Enter", "Queue switch for the next turn"),
                close("Esc / q", "Close"),
            ],
            OVERLAY_LEADER,
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::Rating,
        title: "Rate Session",
        groups: &[
            &[
                edit("1-9 / 0", "Set rating (0 = 10)"),
                edit("h / l, Left / Right", "Lower / raise rating"),
                act("Enter", "Save rating"),
                close("Esc / q", "Close"),
            ],
            OVERLAY_LEADER,
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::Terminal,
        title: "Terminal",
        groups: &[&[
            act("Other keys", "Send to the shell"),
            act("Ctrl-C", "Send interrupt to the shell"),
            close("Ctrl-\\", "Close terminal"),
        ]],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::MemorySearch,
        title: "Memory Search",
        groups: &[&[
            edit("Type, Backspace", "Search memory"),
            nav("Down / Up, Ctrl-J / Ctrl-K", "Move selection"),
            close("Esc", "Close"),
        ]],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::AiCommand,
        title: "AI Command",
        groups: &[
            DIALOG_TEXT,
            &[act("Enter", "Run instruction"), close("Esc", "Cancel")],
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::AiChat,
        title: "AI Chat",
        groups: &[
            DIALOG_TEXT,
            &[
                act("Enter", "Send question"),
                nav("Up / Down", "Scroll conversation"),
                close("Esc", "Clear input, then close"),
                close("q", "Close (empty input)"),
            ],
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::Dialectic,
        title: "Dialectic",
        groups: &[
            DIALOG_TEXT,
            &[
                act("Enter", "Send message"),
                nav("Up / Down", "Scroll"),
                close("Esc", "Clear input, then close"),
                close("q", "Close (empty input)"),
            ],
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::InputModal,
        title: "Input Modal",
        groups: &[
            &[
                act("Enter / Ctrl-Enter", "Send message"),
                close("Ctrl-Q", "Close and return text to the input bar"),
                act("Ctrl-A", "AI command on text"),
                act("Ctrl-Shift-A", "Ask AI about text"),
                act("Ctrl-Y", "Compile prompt"),
                act("Ctrl-Shift-G", "Grammar and spelling correction"),
                act("Ctrl-V", "Paste from clipboard"),
            ],
            TEXT_SURFACE,
        ],
    },
    // `overlay::launch_settings::handle_prompt_launch_keys` plus the prompt
    // handlers in `overlay/mod.rs`; the front side of a new-session prompt.
    OverlayHelpRoute {
        class: OverlayHelpClass::LaunchPrompt,
        title: "New Session Prompt",
        groups: &[
            &[
                act("Ctrl-Enter", "Launch the session"),
                act("Ctrl-T / Ctrl-S", "Launch into a new tab / split"),
                nav(
                    "Ctrl-O, Tab (normal)",
                    "Flip to launch settings: model, effort, sandbox",
                ),
                act("Ctrl-M", "Open model picker"),
                edit("Ctrl-E", "Cycle effort level"),
                edit("Ctrl-B", "Toggle sandbox (isolated git worktree)"),
                act("? (normal)", "Show this help"),
                nav("Ctrl-J / Ctrl-K", "Focus next / previous stacked prompt"),
                act("Space N (normal)", "Stack a blank prompt"),
                close("Ctrl-Q", "Close and keep the draft"),
            ],
            PROMPT_TEXT_TOOLS,
            TEXT_SURFACE,
        ],
    },
    // The settings side ("back") of a new-session prompt.
    OverlayHelpRoute {
        class: OverlayHelpClass::LaunchSettings,
        title: "New Session Settings",
        groups: &[&[
            nav("j / k, Down / Up", "Move between settings"),
            edit("h / l, Left / Right", "Change the selected setting"),
            edit("Space / Enter", "Toggle or open the selected setting"),
            edit("Ctrl-E / Ctrl-B", "Cycle effort / toggle sandbox"),
            act("Ctrl-M", "Open model picker"),
            act("Ctrl-Enter", "Launch the session"),
            act("Ctrl-T / Ctrl-S", "Launch into a new tab / split"),
            act("?", "Show this help"),
            nav("Ctrl-O / Tab / Esc", "Flip back to the prompt"),
            close("Ctrl-Q", "Close and keep the draft"),
        ]],
    },
    // A ContinueSession prompt held in `app.overlay`.
    OverlayHelpRoute {
        class: OverlayHelpClass::ContinuePrompt,
        title: "Continue Prompt",
        groups: &[
            &[
                act("Ctrl-Enter", "Send the follow-up"),
                act("? (normal)", "Show this help"),
                close("Ctrl-Q", "Close without sending"),
            ],
            PROMPT_TEXT_TOOLS,
            TEXT_SURFACE,
        ],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::SandboxDiff,
        title: "Sandbox Diff",
        groups: &[&[
            nav("j / k, Down / Up", "Scroll one row"),
            nav("Ctrl-D / Ctrl-U, PageDown / PageUp", "Scroll half a page"),
            nav("g / G", "Jump to the top / the end"),
            nav(
                "Tab / Shift-Tab",
                "Select the next / the previous Bring-Back command",
            ),
            act("y", "Copy the selected command"),
            act("r", "Read the sandbox again"),
            close("Esc / q", "Close"),
        ]],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::SeedMemory,
        title: "Memory",
        groups: &[&[
            nav("j / k, Down / Up", "Move selection"),
            nav("g / G", "Jump to first / last"),
            nav(
                "Ctrl-D / Ctrl-U, PageDown / PageUp",
                "Scroll the selected item's text",
            ),
            act("s", "Next scope: all, personal, the current project"),
            act("t", "Next kind: all, fact, decision, obligation"),
            act(
                "h",
                "History on / off: expired, superseded and deleted items",
            ),
            act("r", "Read the list again"),
            act("c", "Correct the selected item: a form with its text"),
            act("d", "Delete the selected item (asks first)"),
            act(
                "y, or Enter on Yes",
                "At the question: delete; the text is erased",
            ),
            nav(
                "Tab, Left / Right",
                "At the question: move between No and Yes",
            ),
            close("n / Esc", "At the question: keep the item"),
            close("Esc / q", "Close"),
        ]],
    },
    OverlayHelpRoute {
        class: OverlayHelpClass::SeedMemoryCorrect,
        title: "Memory / Correct",
        groups: &[
            TEXT_SURFACE,
            &[
                act("Ctrl-S", "Save the correction"),
                close("Esc", "Cancel the correction"),
            ],
        ],
    },
];

/// The single catalog route for an overlay help class.
#[must_use]
pub fn overlay_help_route(class: OverlayHelpClass) -> Option<&'static OverlayHelpRoute> {
    OVERLAY_HELP_ROUTES
        .iter()
        .find(|route| route.class == class)
}

/// Discovery-only entries for the overlay described by `context`, if any.
#[must_use]
pub fn overlay_help_for(context: &ActionContext) -> Option<&'static OverlayHelpRoute> {
    match context.origin {
        HelpOrigin::OverlayClass(class) => overlay_help_route(class),
        _ => None,
    }
}

/// How contextual help treats an overlay state.
///
/// Either a catalog class or a named exemption. Total by construction (Epic M
/// design A.2 rev3): there is no
/// `Option` and no top-level wildcard, so a new `OverlayState` variant does
/// not compile until it is classified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelpRouting {
    Routed(OverlayHelpClass),
    Exempt(OverlayHelpExemption),
}

/// Overlays whose keys are registry routes rendered as generated tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistryOverlayRoute {
    ScheduleBrowser,
    ThemeRoleEditor,
}

/// Where an exempt screen's keys are documented.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocAnchor {
    /// A generated region id of `docs/keybindings.md` / the manual.
    GeneratedRegion(&'static str),
    /// A hand-written `docs/keybindings.md` heading (text after the `#`s).
    Narrative(&'static str),
}

/// Why an overlay state has no discovery catalog route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayHelpExemption {
    /// No overlay is open.
    NoOverlay,
    /// The overlay's keys are an `ActionRoute` of the registry.
    RegistryRoute(RegistryOverlayRoute),
    /// The help overlay itself.
    HelpItself,
    /// The manager policy launch-choice catalog picker sub-mode.
    ManagerCatalogPicker,
    /// The source-worktree settlement authorization sub-mode.
    SettlementAuthorization,
    /// Operator satellite browser owns its own read-only and edit keys.
    SatelliteBrowser,
    /// The manager tree owns its navigation and in-tree action keys.
    ManagerTree,
}

impl OverlayHelpExemption {
    /// Every exemption once, in `index()` order.
    pub const ALL: &'static [Self] = &[
        Self::NoOverlay,
        Self::RegistryRoute(RegistryOverlayRoute::ScheduleBrowser),
        Self::RegistryRoute(RegistryOverlayRoute::ThemeRoleEditor),
        Self::HelpItself,
        Self::ManagerCatalogPicker,
        Self::SettlementAuthorization,
        Self::SatelliteBrowser,
        Self::ManagerTree,
    ];

    /// Exhaustive position in `ALL` (guards `ALL` against omissions).
    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::NoOverlay => 0,
            Self::RegistryRoute(RegistryOverlayRoute::ScheduleBrowser) => 1,
            Self::RegistryRoute(RegistryOverlayRoute::ThemeRoleEditor) => 2,
            Self::HelpItself => 3,
            Self::ManagerCatalogPicker => 4,
            Self::SettlementAuthorization => 5,
            Self::SatelliteBrowser => 6,
            Self::ManagerTree => 7,
        }
    }

    /// The affected overlay state or sub-mode.
    #[must_use]
    pub const fn state(self) -> &'static str {
        match self {
            Self::NoOverlay => "no overlay open",
            Self::RegistryRoute(RegistryOverlayRoute::ScheduleBrowser) => "Scheduled Jobs browser",
            Self::RegistryRoute(RegistryOverlayRoute::ThemeRoleEditor) => "Theme role editor",
            Self::HelpItself => "Keybindings help",
            Self::ManagerCatalogPicker => "Manager policy: launch-choice catalog picker",
            Self::SettlementAuthorization => "Source-worktree settlement: authorization",
            Self::SatelliteBrowser => "Satellite registry browser",
            Self::ManagerTree => "Manager tree (:manager tree)",
        }
    }

    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::NoOverlay => "The focused pane's keys apply; see the Normal-mode table.",
            Self::RegistryRoute(_) => {
                "Its keys are registry routes, rendered as their own generated table."
            }
            Self::HelpItself => "Help documents its own scroll, search and close keys.",
            Self::ManagerCatalogPicker => {
                "A picker sub-mode of the manager policy editor with its own key handling."
            }
            Self::SettlementAuthorization => {
                "A confirmation sub-mode of the settlement browser with its own key handling."
            }
            Self::SatelliteBrowser => "The browser owns its peer, link and cached session keys.",
            Self::ManagerTree => "The tree owns its fold, paging, jump and in-tree action keys.",
        }
    }

    #[must_use]
    pub const fn documented_by(self) -> DocAnchor {
        match self {
            Self::NoOverlay => DocAnchor::GeneratedRegion("normal"),
            Self::RegistryRoute(RegistryOverlayRoute::ScheduleBrowser) => {
                DocAnchor::GeneratedRegion("schedule-browser")
            }
            Self::RegistryRoute(RegistryOverlayRoute::ThemeRoleEditor) => {
                DocAnchor::GeneratedRegion("theme-role-editor")
            }
            Self::HelpItself => DocAnchor::Narrative("Keybindings Help Overlay"),
            Self::ManagerCatalogPicker => {
                DocAnchor::Narrative("Harness Manager Policy (`:manager policy`)")
            }
            Self::SettlementAuthorization => {
                DocAnchor::Narrative("Source-Worktree Settlement Authorization")
            }
            Self::SatelliteBrowser => DocAnchor::Narrative("Satellite Registry Browser"),
            Self::ManagerTree => DocAnchor::Narrative("Manager Tree"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The App-free registry resolves each command spelling to its own
    /// descriptor, with the rest of the input left as the argument (#4228:
    /// the App-bound registry tests stay in `rsi::action_registry::tests`).
    #[test]
    fn every_command_alias_resolves_to_its_descriptor() {
        let mut aliases = 0;
        for descriptor in ACTION_DESCRIPTORS {
            for alias in descriptor.command_aliases {
                aliases += 1;
                let input = format!("{alias} fixture-arg");
                let (resolved, rest) = resolve_command(&input).expect("alias resolves");
                assert!(
                    resolved
                        .command_aliases
                        .iter()
                        .any(|a| alias.starts_with(a)),
                    "{alias} resolved to {:?}",
                    resolved.id
                );
                assert_eq!(
                    command_descriptor(resolved.id).map(|d| d.id),
                    Some(resolved.id)
                );
                if resolved.id == descriptor.id {
                    assert_eq!(rest, "fixture-arg");
                    assert!(request_for_alias(alias).is_some(), "{alias}");
                }
            }
        }
        assert!(aliases > 0);
    }

    fn descriptor_of(id: ActionId) -> &'static ActionDescriptor {
        ACTION_DESCRIPTORS
            .iter()
            .find(|descriptor| descriptor.id == id)
            .expect("descriptor")
    }

    fn is_available(id: ActionId, context: &ActionContext) -> bool {
        matches!(
            availability(descriptor_of(id), context),
            ActionAvailability::Available(_)
        )
    }

    const LATER_COMMANDS: [ActionId; 5] = [
        ActionId::Rate,
        ActionId::Hooks,
        ActionId::Skills,
        ActionId::Intake,
        ActionId::ExternalReports,
    ];

    #[test]
    fn without_served_methods_the_later_actions_are_offered_as_before() {
        let socket = std::path::PathBuf::from("/nonexistent/hiding-rule/absent.sock");
        crate::served_methods::forget_served_methods(&socket);
        let context = ActionContext {
            hidden_features: HiddenFeatures::for_socket(&socket),
            ..ActionContext::default()
        };
        assert_eq!(context.hidden_features, HiddenFeatures::default());
        for id in LATER_COMMANDS {
            assert!(is_available(id, &context), "{id:?}");
            assert!(!hidden_by_daemon(descriptor_of(id), &context), "{id:?}");
        }
    }

    #[test]
    fn a_later_action_the_daemon_does_not_list_has_no_key_no_command_no_row() {
        let socket = std::path::PathBuf::from("/nonexistent/hiding-rule/missing.sock");
        // The daemon lists a method, but none of the later ones.
        crate::served_methods::record_served_methods(
            &socket,
            Some(["ListSessions".to_string()].into_iter().collect()),
        );
        let context = ActionContext {
            hidden_features: HiddenFeatures::for_socket(&socket),
            ..ActionContext::default()
        };
        crate::served_methods::forget_served_methods(&socket);
        let offered: Vec<ActionId> = available_actions(&context)
            .iter()
            .map(|action| action.descriptor.id)
            .collect();
        for id in LATER_COMMANDS {
            assert!(!is_available(id, &context), "{id:?}");
            assert!(hidden_by_daemon(descriptor_of(id), &context), "{id:?}");
            assert!(!offered.contains(&id), "{id:?} is still in the help");
            assert_eq!(
                availability(descriptor_of(id), &context),
                ActionAvailability::Unavailable {
                    reason: NOT_SERVED_REASON
                }
            );
        }
        // An action of the terminal's own is not touched.
        assert!(is_available(ActionId::OpenThemePicker, &context));
    }

    #[test]
    fn a_later_action_the_daemon_lists_is_shown() {
        let socket = std::path::PathBuf::from("/nonexistent/hiding-rule/listed.sock");
        let listed: std::collections::BTreeSet<String> = [
            DaemonFeature::SessionRating,
            DaemonFeature::ClaudeHooksRead,
            DaemonFeature::ClaudeSkillsRead,
            DaemonFeature::Intake,
            DaemonFeature::ExternalReports,
        ]
        .iter()
        .flat_map(|feature| feature.methods().iter().map(|method| method.to_string()))
        .collect();
        crate::served_methods::record_served_methods(&socket, Some(listed));
        let context = ActionContext {
            hidden_features: HiddenFeatures::for_socket(&socket),
            ..ActionContext::default()
        };
        crate::served_methods::forget_served_methods(&socket);
        for id in LATER_COMMANDS {
            assert!(is_available(id, &context), "{id:?}");
        }
    }

    #[test]
    fn a_settings_row_action_follows_the_feature_of_its_section() {
        let hidden = HiddenFeatures::of(&[DaemonFeature::ClaudeSkillDelete]);
        let skills = ActionContext {
            surface: ActionSurface::Settings,
            settings_focus: SettingsFocus::Items,
            settings_category: SettingsSection::ClaudeSkills,
            settings_row_exists: true,
            settings_row_deletable: true,
            hidden_features: hidden,
            ..ActionContext::default()
        };
        assert!(!is_available(ActionId::SettingsDelete, &skills));
        let hooks = ActionContext {
            settings_category: SettingsSection::ClaudeHooks,
            ..skills
        };
        assert!(is_available(ActionId::SettingsDelete, &hooks));
    }

    #[test]
    fn the_group_and_epic_chords_follow_create_container() {
        let hidden = ActionContext {
            hidden_features: HiddenFeatures::of(&[DaemonFeature::CreateContainer]),
            ..ActionContext::default()
        };
        let shown = ActionContext::default();
        for id in [ActionId::CreateGroup, ActionId::CreateEpic] {
            assert!(!is_available(id, &hidden), "{id:?}");
            assert!(is_available(id, &shown), "{id:?}");
        }
    }
}
