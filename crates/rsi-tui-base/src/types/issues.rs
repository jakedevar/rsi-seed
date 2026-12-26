//! Durable and transient state for the first-class Issue workspace pane.

use std::collections::{BTreeMap, BTreeSet};

use rsi_common::issue_workspace::{
    ArchiveIssueRequestV1, CreateIssueV2RequestV1, IssueDependencyCursorV1,
    IssueDependencyDirectionV1, IssueDependencyMutationRequestV1, IssueDependencyPageV1,
    IssueWorkspaceCursorV1, IssueWorkspacePageV1, IssueWorkspaceProvenanceV1,
    IssueWorkspaceReadinessFilterV1, IssueWorkspaceSortV1, PageDirectionV1, RestoreIssueRequestV1,
    UpdateIssueRequestV1, UpdateIssueStatusV2RequestV1,
};
use rsi_common::types::{Issue, IssueArchiveFilterV1, IssueEventV1, IssueStatus};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const ISSUE_WORKSPACE_PAGE_CACHE_LIMIT: usize = 3;
pub const ISSUE_WORKSPACE_FOCUSED_REFRESH_MS: i64 = 5_000;
pub const ISSUE_WORKSPACE_STALE_AFTER_MS: i64 = 15_000;
/// #6311: the board re-reads on the daemon's `issue_board_changed` event, so
/// its timer is only a net for a push gap: a TUI reconnect, a lagged stream
/// (also re-read on `subscription_reset`) or a write the daemon does not note
/// (a worker session ending). A minute bounds how long such a miss shows.
pub const ISSUE_BOARD_FALLBACK_REFRESH_MS: i64 = 60_000;
pub const ISSUE_BOARD_STALE_AFTER_MS: i64 = 90_000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueWorkspaceTab {
    #[default]
    #[serde(alias = "dispatched", alias = "sync", alias = "strategy")]
    Local,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueWorkspaceFocus {
    #[default]
    Table,
    Inspector,
    Editor,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueInspectorSection {
    #[default]
    BlockedBy,
    Blocks,
    Events,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum IssueWorkspaceLoadState {
    #[default]
    Loading,
    Fresh,
    Stale,
    Error,
    AccessDenied,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueLocalFilters {
    #[serde(default)]
    pub statuses: Vec<IssueStatus>,
    #[serde(default)]
    pub priorities: Vec<u8>,
    #[serde(default)]
    pub readiness: IssueWorkspaceReadinessFilterV1,
    #[serde(default)]
    pub assignee: Option<String>,
    #[serde(default)]
    pub unassigned: bool,
    #[serde(default)]
    pub labels_all: Vec<String>,
    /// #2381: keep an Issue that carries at least one of these labels.
    #[serde(default)]
    pub labels_any: Vec<String>,
    #[serde(default)]
    pub provenance: Vec<IssueWorkspaceProvenanceV1>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub archive: IssueArchiveFilterV1,
    #[serde(default)]
    pub sort: IssueWorkspaceSortV1,
}

/// The labels that mark an Issue the operator asked for or must decide (#2381).
pub const OPERATOR_REQUEST_LABEL: &str = "operator-request";
pub const OPERATOR_DECISION_LABEL: &str = "operator-decision";

impl IssueLocalFilters {
    /// Whether the one-key operator filter (`O`) is on: exactly the two
    /// operator labels, matched as "any of".
    #[must_use]
    pub fn operator_only(&self) -> bool {
        self.labels_any.len() == 2
            && self.labels_any.iter().any(|l| l == OPERATOR_REQUEST_LABEL)
            && self.labels_any.iter().any(|l| l == OPERATOR_DECISION_LABEL)
    }

    /// Turn the operator filter on or off, leaving every other filter alone.
    pub fn toggle_operator_only(&mut self) {
        if self.operator_only() {
            self.labels_any.clear();
        } else {
            self.labels_any = vec![
                OPERATOR_REQUEST_LABEL.to_string(),
                OPERATOR_DECISION_LABEL.to_string(),
            ];
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueLocalPaneState {
    #[serde(default)]
    pub selected_issue_id: Option<Uuid>,
    #[serde(default)]
    pub selected_row: usize,
    #[serde(default)]
    pub scroll_offset: usize,
    #[serde(default)]
    pub inspector_scroll_offset: usize,
    #[serde(default)]
    pub inspector_section: IssueInspectorSection,
    #[serde(default)]
    pub filters: IssueLocalFilters,
    #[serde(default)]
    pub inspector_open: bool,
    #[serde(default)]
    pub selected_associated_session_id: Option<Uuid>,
    #[serde(default)]
    pub saved_view: Option<IssueWorkspaceSavedView>,
    #[serde(default)]
    pub mine_assignee: Option<String>,
    #[serde(default)]
    pub page_anchor: IssueWorkspacePageAnchor,
    /// #5433: table (default) or the kanban board.
    #[serde(default)]
    pub view: super::IssueLocalView,
    #[serde(default)]
    pub board: super::IssueBoardSelection,
    /// #6298: how the board groups the cards of each column.
    #[serde(default)]
    pub board_lane: super::IssueBoardLane,
    /// #6298: per-column WIP limits; a column with no entry has none.
    #[serde(default)]
    pub board_wip: std::collections::BTreeMap<rsi_common::issue_workspace::IssueBoardColumnV1, u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueWorkspaceSavedView {
    Ready,
    Blocked,
    Mine,
    Recent,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "cursor", rename_all = "snake_case")]
pub enum IssueWorkspacePageAnchor {
    #[default]
    Start,
    End,
    Cursor(IssueWorkspaceCursorV1),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum IssueWorkspaceDataKind {
    LocalPage,
    SelectedIssue,
    BlockedBy,
    Blocks,
    Events,
    /// #2420: the stored handoff records of the inspected Issue.
    Handoffs,
    DependencyCandidates,
    AssociatedSession,
    Mutation,
    /// #5433: the board read (`GetIssueBoard`) and a card move (`MoveIssue`).
    Board,
    BoardMove,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueWorkspaceLocalRequestIdentity {
    pub project_id: Uuid,
    pub filters: IssueLocalFilters,
    pub page_anchor: IssueWorkspacePageAnchor,
    pub direction: PageDirectionV1,
    pub cursor: Option<IssueWorkspaceCursorV1>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IssueWorkspaceRequestIdentity {
    Local(IssueWorkspaceLocalRequestIdentity),
    Issue(Uuid),
    Dependency {
        issue_id: Uuid,
        direction: IssueDependencyDirectionV1,
        page_direction: PageDirectionV1,
        cursor: Option<IssueDependencyCursorV1>,
    },
    Events {
        issue_id: Uuid,
        after_sequence: Option<i64>,
    },
    Handoffs {
        issue_id: Uuid,
    },
    DependencyCandidates {
        issue_id: Uuid,
        query: String,
    },
    AssociatedSession(Uuid),
    Mutation(String),
    /// The project whose board was read.
    Board(Uuid),
    /// The idempotency key of the move in flight.
    BoardMove(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IssueWorkspaceDataState {
    pub load_state: IssueWorkspaceLoadState,
    pub error: Option<String>,
    pub last_refresh_ms: Option<i64>,
    pub last_good_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IssueEditorMode {
    Create,
    Edit { issue_id: Uuid, row_version: i64 },
    Status { issue_id: Uuid, row_version: i64 },
    Dependency { issue_id: Uuid },
    Filter,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueEditorState {
    pub mode: IssueEditorMode,
    pub title: String,
    pub body: String,
    pub priority: Option<u8>,
    pub assignee: Option<String>,
    pub labels: Vec<String>,
    pub status: Option<IssueStatus>,
    pub dependency_issue_id: Option<Uuid>,
    pub dependency_direction: rsi_common::issue_workspace::IssueDependencyDirectionV1,
    pub dependency_candidates: Vec<rsi_common::issue_workspace::IssueWorkspaceRowV1>,
    pub dependency_selected_row: usize,
    pub dependency_text: String,
    pub filter_draft: Option<IssueLocalFilters>,
    pub filter_saved_view: Option<IssueWorkspaceSavedView>,
    pub filter_mine_assignee: Option<String>,
    pub base_issue: Option<Issue>,
    pub latest_issue: Option<Issue>,
    pub stale_conflict: bool,
    pub active_field: usize,
    pub dirty: bool,
    pub discard_armed: bool,
    pub retry_key: String,
    pub error: Option<String>,
    pub submitted: bool,
    /// The vim textarea behind the focused text field (#3421). View state:
    /// the fields above stay the source of truth.
    pub text: crate::form_text::FormText,
}

impl IssueEditorState {
    /// How the focused field is edited, or `None` when it is not a text field
    /// (a choice, a status, the candidate list). The Issue title is limited
    /// here, in the TUI editor only; the daemon's own limit is unchanged.
    #[must_use]
    pub fn text_field_spec(&self) -> Option<crate::form_text::FieldSpec> {
        use crate::form_text::FieldSpec;
        match self.mode {
            IssueEditorMode::Status { .. } => None,
            IssueEditorMode::Dependency { .. } => {
                (self.active_field == 1).then_some(FieldSpec::SINGLE_LINE)
            }
            IssueEditorMode::Filter => {
                matches!(self.active_field, 1 | 2 | 3 | 5 | 6 | 7).then_some(FieldSpec::SINGLE_LINE)
            }
            IssueEditorMode::Create | IssueEditorMode::Edit { .. } => {
                Some(match self.active_field {
                    0 => FieldSpec {
                        multiline: false,
                        max_chars: Some(crate::form_text::ISSUE_TITLE_LIMIT),
                    },
                    1 => FieldSpec::MULTILINE,
                    _ => FieldSpec::SINGLE_LINE,
                })
            }
        }
    }

    /// Whether a help key (`?`) opens contextual help in this editor now.
    /// `false` means the focused text field takes the key: the field is a
    /// text field, no mutation is pending, and Standard editing is on, or the
    /// field is not at rest in normal mode (insert or replace mode, a
    /// half-typed command, a selection, an open `/` `?` `:` line, the one
    /// command an insert-mode `CTRL-O` waits for). A text field with no
    /// surface loaded for it is not at rest. Nothing is synced here: the key
    /// handler and the hint row each sync the text first, then ask (#1380).
    #[must_use]
    pub fn help_key_opens_help(&self, mutation_pending: bool, standard: bool) -> bool {
        if mutation_pending || self.text_field_spec().is_none() {
            return true;
        }
        if standard {
            return false;
        }
        self.text
            .surface_for(self.active_field)
            .is_some_and(|surface| {
                surface.mode == crate::types::PopupMode::Normal
                    && surface.vim_state.is_idle()
                    && surface.vim_state.ctrl_o.is_none()
            })
    }

    /// Whether the focused text field owns the editing chords now: `CTRL-H`,
    /// `CTRL-O`, `CTRL-I`, `Ctrl-Left`, `Ctrl-Right`, `Shift-Up` and
    /// `Shift-Down` go to the field, not to the global key table (the pane
    /// focus, the session jumplist, the transcript event selection). `true`
    /// exactly when the field is a text field, no mutation is pending,
    /// Standard editing is off, and the surface loaded for the field is in
    /// insert mode (Replace mode included) or waits for the one command of
    /// an insert-mode `CTRL-O`. A text field with no surface loaded for it
    /// owns nothing. Nothing is synced here: the key path syncs the text
    /// before it reads the global table, then asks (#1380).
    #[must_use]
    pub fn text_field_owns_editing_chords(&self, mutation_pending: bool, standard: bool) -> bool {
        if mutation_pending || standard || self.text_field_spec().is_none() {
            return false;
        }
        self.text
            .surface_for(self.active_field)
            .is_some_and(|surface| {
                surface.mode == crate::types::PopupMode::Insert
                    || surface.vim_state.ctrl_o.is_some()
            })
    }

    /// Whether this form holds unsaved work, so that nothing may replace or
    /// reset it without asking: `true` exactly when the form is dirty and no
    /// mutation is pending. Every form mode counts, as Esc asks before it
    /// discards in every mode. With a mutation pending the form is frozen and
    /// its content is already on its way, so leaving it loses nothing the
    /// operator can still change (#1380).
    #[must_use]
    pub fn holds_unsaved_work(&self, mutation_pending: bool) -> bool {
        self.dirty && !mutation_pending
    }

    /// Point the text surface at the focused field, or drop it when the focused
    /// field is not a text field. A surface that already shows the field's text
    /// keeps its cursor, mode and undo history.
    pub fn sync_text(&mut self, standard: bool) {
        match self.text_field_spec() {
            Some(spec) => {
                let value = self.active_text().to_string();
                self.text.load(self.active_field, &value, spec, standard);
            }
            None => self.text.clear(),
        }
    }

    /// The text of the focused field (the same string the key handler edits).
    #[must_use]
    pub fn active_text(&self) -> &str {
        match self.mode {
            IssueEditorMode::Dependency { .. } | IssueEditorMode::Filter => &self.dependency_text,
            _ => match self.active_field {
                0 => &self.title,
                1 => &self.body,
                _ => &self.dependency_text,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueCancelConfirmation {
    pub issue_id: Uuid,
    pub display_number: i64,
    pub armed_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssuePendingDependencyMutation {
    pub request: IssueDependencyMutationRequestV1,
    pub origin_issue_id: Uuid,
    pub direction: rsi_common::issue_workspace::IssueDependencyDirectionV1,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IssuePendingMutation {
    Create(CreateIssueV2RequestV1),
    Update(UpdateIssueRequestV1),
    Status(UpdateIssueStatusV2RequestV1),
    Archive(ArchiveIssueRequestV1),
    Restore(RestoreIssueRequestV1),
    AddDependency(IssuePendingDependencyMutation),
    RemoveDependency(IssuePendingDependencyMutation),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueDependencyReconciliation {
    pub origin_issue_id: Uuid,
    pub direction: rsi_common::issue_workspace::IssueDependencyDirectionV1,
    pub pending_kinds: BTreeSet<IssueWorkspaceDataKind>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueWorkspaceCachedPage {
    pub cursor: Option<IssueWorkspaceCursorV1>,
    pub page: IssueWorkspacePageV1,
}

/// Parse an Issue number as the operator types it: `2377`, `#2377` or the
/// `issue:#2377` link form (#2381). `None` for anything else, including `0`.
#[must_use]
pub fn parse_issue_number(input: &str) -> Option<i64> {
    let text = input.trim();
    let text = text.strip_prefix("issue:").unwrap_or(text);
    let text = text.strip_prefix('#').unwrap_or(text);
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse::<i64>().ok().filter(|number| *number >= 1)
}

/// A go-to-number request in flight (#2381): the Local page was narrowed to
/// `#N` across every status and archive state, and the row with that number is
/// selected and opened when the page arrives. The filters it replaced come back
/// when the number does not exist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueNumberJump {
    pub number: i64,
    pub restore_filters: IssueLocalFilters,
    pub restore_saved_view: Option<IssueWorkspaceSavedView>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IssueWorkspaceTransient {
    /// #2381: the focused item of the inspector (a collapsible section or a
    /// related Issue) and the sections opened so far, keyed by Issue.
    pub detail_cursor: usize,
    pub detail_cursor_issue: Option<Uuid>,
    pub detail_expanded: BTreeSet<(Uuid, usize)>,
    /// Set when a key moved the cursor, so the next render scrolls it into view.
    pub detail_follow: bool,
    /// Issue numbers left behind by following a related link, for `B`.
    pub detail_history: Vec<i64>,
    pub pending_number_jump: Option<IssueNumberJump>,
    pub data_states: BTreeMap<IssueWorkspaceDataKind, IssueWorkspaceDataState>,
    pub page_cache: Vec<IssueWorkspaceCachedPage>,
    pub current_page: Option<IssueWorkspacePageV1>,
    pub selected_issue: Option<Issue>,
    pub selected_issue_target: Option<Uuid>,
    pub missing_selected_issue_id: Option<Uuid>,
    pub blocked_by: Option<IssueDependencyPageV1>,
    pub blocked_by_target: Option<Uuid>,
    pub blocks: Option<IssueDependencyPageV1>,
    pub blocks_target: Option<Uuid>,
    pub events: Vec<IssueEventV1>,
    pub events_target: Option<Uuid>,
    pub events_after_sequence: Option<i64>,
    pub events_next_after_sequence: Option<i64>,
    /// #2420: stored handoff records of `handoffs_target`, oldest first, and how
    /// many the Issue holds in all (the page may be shorter).
    pub handoffs: Vec<rsi_common::types::IssueHandoffV1>,
    pub handoffs_target: Option<Uuid>,
    pub handoffs_total: i64,
    pub blocked_by_cursor: Option<IssueDependencyCursorV1>,
    pub blocks_cursor: Option<IssueDependencyCursorV1>,
    pub generations: BTreeMap<IssueWorkspaceDataKind, u64>,
    pub in_flight: BTreeSet<IssueWorkspaceDataKind>,
    pub desired_requests: BTreeMap<IssueWorkspaceDataKind, IssueWorkspaceRequestIdentity>,
    pub local_viewport_rows: usize,
    pub inspector_viewport_rows: usize,
    pub editor: Option<IssueEditorState>,
    pub cancel_confirmation: Option<IssueCancelConfirmation>,
    pub archive_confirmation: Option<IssueCancelConfirmation>,
    pub pending_yank: bool,
    pub pending_jump: bool,
    pub pending_mutation: Option<IssuePendingMutation>,
    pub mutation_retry_error: Option<String>,
    pub dependency_reconciliation: Option<IssueDependencyReconciliation>,
    pub deferred_inspector_target: Option<Uuid>,
    pub page_direction: Option<PageDirectionV1>,
    /// #5433: the last board read, the move in flight and its outcome.
    pub board: Option<rsi_common::issue_workspace::IssueBoardV1>,
    pub pending_board_move: Option<rsi_common::issue_workspace::MoveIssueRequestV1>,
    pub board_notice: Option<super::IssueBoardNotice>,
    pub board_viewport_rows: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueWorkspaceState {
    #[serde(default)]
    pub project_id: Option<Uuid>,
    #[serde(default)]
    pub active_tab: IssueWorkspaceTab,
    #[serde(default)]
    pub focus: IssueWorkspaceFocus,
    #[serde(default)]
    pub local: IssueLocalPaneState,
    #[serde(skip)]
    pub transient: IssueWorkspaceTransient,
}

impl IssueWorkspaceState {
    #[must_use]
    pub fn new(project_id: Option<Uuid>) -> Self {
        Self {
            project_id,
            active_tab: IssueWorkspaceTab::Local,
            focus: IssueWorkspaceFocus::Table,
            local: IssueLocalPaneState::default(),
            transient: IssueWorkspaceTransient::default(),
        }
    }

    pub fn normalize_after_restore(&mut self) {
        self.transient = IssueWorkspaceTransient::default();
        let inspector_open = match self.active_tab {
            IssueWorkspaceTab::Local => self.local.inspector_open,
        };
        self.focus = match (self.focus, inspector_open) {
            (IssueWorkspaceFocus::Inspector | IssueWorkspaceFocus::Editor, true) => {
                IssueWorkspaceFocus::Inspector
            }
            _ => IssueWorkspaceFocus::Table,
        };
        for kind in [
            IssueWorkspaceDataKind::LocalPage,
            IssueWorkspaceDataKind::Board,
        ] {
            self.transient.data_states.insert(
                kind,
                IssueWorkspaceDataState {
                    load_state: IssueWorkspaceLoadState::Stale,
                    ..IssueWorkspaceDataState::default()
                },
            );
        }
    }

    /// Whether this workspace's open form holds unsaved work by
    /// [`IssueEditorState::holds_unsaved_work`] (#1380).
    #[must_use]
    pub fn form_holds_unsaved_work(&self) -> bool {
        let mutation_pending = self.transient.pending_mutation.is_some();
        self.transient
            .editor
            .as_ref()
            .is_some_and(|editor| editor.holds_unsaved_work(mutation_pending))
    }

    pub fn rebind_project(&mut self, project_id: Option<Uuid>) {
        if self.project_id == project_id {
            return;
        }
        self.project_id = project_id;
        self.local.selected_issue_id = None;
        self.local.selected_associated_session_id = None;
        self.local.selected_row = 0;
        self.local.scroll_offset = 0;
        self.local.inspector_scroll_offset = 0;
        self.local.inspector_open = false;
        self.local.page_anchor = IssueWorkspacePageAnchor::Start;
        self.local.board = super::IssueBoardSelection::default();
        self.focus = IssueWorkspaceFocus::Table;
        self.transient = IssueWorkspaceTransient::default();
        self.transient.page_direction = Some(PageDirectionV1::Forward);
    }

    /// What the Local tab reads: its table page, or the board (#5433).
    #[must_use]
    pub fn local_data_kind(&self) -> IssueWorkspaceDataKind {
        match self.local.view {
            super::IssueLocalView::Table => IssueWorkspaceDataKind::LocalPage,
            super::IssueLocalView::Board => IssueWorkspaceDataKind::Board,
        }
    }

    /// Whether the Local tab shows the board.
    #[must_use]
    pub fn board_view(&self) -> bool {
        self.active_tab == IssueWorkspaceTab::Local
            && self.local.view == super::IssueLocalView::Board
    }

    pub fn cache_page(
        &mut self,
        cursor: Option<IssueWorkspaceCursorV1>,
        page: IssueWorkspacePageV1,
    ) {
        self.transient
            .page_cache
            .retain(|cached| cached.cursor != cursor);
        self.transient
            .page_cache
            .push(IssueWorkspaceCachedPage { cursor, page });
        if self.transient.page_cache.len() > ISSUE_WORKSPACE_PAGE_CACHE_LIMIT {
            self.transient.page_cache.remove(0);
        }
    }

    #[must_use]
    pub fn generation(&self, kind: IssueWorkspaceDataKind) -> u64 {
        self.transient
            .generations
            .get(&kind)
            .copied()
            .unwrap_or_default()
    }

    pub fn begin_request(
        &mut self,
        kind: IssueWorkspaceDataKind,
        identity: IssueWorkspaceRequestIdentity,
    ) -> Option<u64> {
        let generation = self.generation(kind).wrapping_add(1);
        self.transient.generations.insert(kind, generation);
        self.transient.desired_requests.insert(kind, identity);
        if !self.transient.in_flight.insert(kind) {
            return None;
        }
        Some(generation)
    }

    #[must_use]
    pub fn request_identity(
        &self,
        kind: IssueWorkspaceDataKind,
    ) -> Option<&IssueWorkspaceRequestIdentity> {
        self.transient.desired_requests.get(&kind)
    }

    #[must_use]
    pub fn load_state(&self, kind: IssueWorkspaceDataKind) -> IssueWorkspaceLoadState {
        self.transient
            .data_states
            .get(&kind)
            .map(|state| state.load_state)
            .unwrap_or_default()
    }

    #[must_use]
    pub fn data_error(&self, kind: IssueWorkspaceDataKind) -> Option<&str> {
        self.transient
            .data_states
            .get(&kind)
            .and_then(|state| state.error.as_deref())
    }

    pub fn data_state_mut(&mut self, kind: IssueWorkspaceDataKind) -> &mut IssueWorkspaceDataState {
        self.transient.data_states.entry(kind).or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_workspace_serde_preserves_durable_state_and_normalizes_transient_state() {
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        let mut state = IssueWorkspaceState::new(Some(project_id));
        state.focus = IssueWorkspaceFocus::Inspector;
        state.local.selected_issue_id = Some(issue_id);
        state.local.scroll_offset = 7;
        state.local.inspector_scroll_offset = 11;
        state.local.inspector_open = true;
        state.local.filters.query = Some("visible issue".to_string());
        state
            .data_state_mut(IssueWorkspaceDataKind::LocalPage)
            .load_state = IssueWorkspaceLoadState::Fresh;

        let mut saved = serde_json::to_value(&state).unwrap();
        saved["active_tab"] = serde_json::json!("dispatched");
        let mut restored: IssueWorkspaceState = serde_json::from_value(saved).unwrap();
        restored.normalize_after_restore();

        assert_eq!(restored.project_id, Some(project_id));
        assert_eq!(restored.active_tab, IssueWorkspaceTab::Local);
        assert_eq!(restored.focus, IssueWorkspaceFocus::Inspector);
        assert_eq!(restored.local.selected_issue_id, Some(issue_id));
        assert_eq!(restored.local.scroll_offset, 7);
        assert_eq!(restored.local.inspector_scroll_offset, 11);
        assert_eq!(
            restored.local.filters.query.as_deref(),
            Some("visible issue")
        );
        assert_eq!(
            restored.load_state(IssueWorkspaceDataKind::LocalPage),
            IssueWorkspaceLoadState::Stale
        );
        assert!(restored.transient.page_cache.is_empty());
    }

    #[test]
    fn issue_workspace_restore_normalizes_transient_editor_and_closed_inspector_focus() {
        let project_id = Uuid::new_v4();
        let mut open: IssueWorkspaceState = serde_json::from_value(serde_json::json!({
            "project_id": project_id,
            "focus": "editor",
            "local": { "inspector_open": true }
        }))
        .unwrap();
        open.normalize_after_restore();
        assert_eq!(open.focus, IssueWorkspaceFocus::Inspector);

        let mut closed: IssueWorkspaceState = serde_json::from_value(serde_json::json!({
            "project_id": project_id,
            "focus": "inspector",
            "local": { "inspector_open": false }
        }))
        .unwrap();
        closed.normalize_after_restore();
        assert_eq!(closed.focus, IssueWorkspaceFocus::Table);
    }

    #[test]
    fn issue_workspace_cache_is_bounded_and_request_is_one_in_flight() {
        let mut state = IssueWorkspaceState::new(Some(Uuid::new_v4()));
        for display_number in 1..=4 {
            state.cache_page(
                Some(IssueWorkspaceCursorV1::DisplayNumberAsc {
                    display_number,
                    issue_id: Uuid::from_u128(display_number as u128),
                }),
                IssueWorkspacePageV1 {
                    rows: Vec::new(),
                    previous_cursor: None,
                    next_cursor: None,
                },
            );
        }
        assert_eq!(
            state.transient.page_cache.len(),
            ISSUE_WORKSPACE_PAGE_CACHE_LIMIT
        );
        assert!(matches!(
            state
                .transient
                .page_cache
                .first()
                .map(|cached| &cached.cursor),
            Some(Some(IssueWorkspaceCursorV1::DisplayNumberAsc {
                display_number: 2,
                ..
            }))
        ));
        assert_eq!(
            state.begin_request(
                IssueWorkspaceDataKind::LocalPage,
                IssueWorkspaceRequestIdentity::Local(IssueWorkspaceLocalRequestIdentity {
                    project_id: state.project_id.unwrap(),
                    filters: state.local.filters.clone(),
                    page_anchor: IssueWorkspacePageAnchor::Start,
                    direction: PageDirectionV1::Forward,
                    cursor: None,
                }),
            ),
            Some(1)
        );
        let identity = state
            .request_identity(IssueWorkspaceDataKind::LocalPage)
            .cloned()
            .unwrap();
        assert_eq!(
            state.begin_request(IssueWorkspaceDataKind::LocalPage, identity),
            None
        );
    }

    fn issue_editor(mode: IssueEditorMode, active_field: usize) -> IssueEditorState {
        IssueEditorState {
            mode,
            title: "abc".to_string(),
            body: String::new(),
            priority: None,
            assignee: None,
            labels: Vec::new(),
            status: None,
            dependency_issue_id: None,
            dependency_direction: IssueDependencyDirectionV1::BlockedBy,
            dependency_candidates: Vec::new(),
            dependency_selected_row: 0,
            dependency_text: "abc".to_string(),
            filter_draft: None,
            filter_saved_view: None,
            filter_mine_assignee: None,
            base_issue: None,
            latest_issue: None,
            stale_conflict: false,
            active_field,
            dirty: false,
            discard_armed: false,
            retry_key: String::new(),
            error: None,
            submitted: false,
            text: Default::default(),
        }
    }

    fn create_title_after(keys: &[crossterm::event::KeyEvent]) -> IssueEditorState {
        let mut editor = issue_editor(IssueEditorMode::Create, 0);
        let spec = editor.text_field_spec().expect("the title is a text field");
        editor.sync_text(false);
        for key in keys {
            editor.text.handle_key(*key, spec, false);
        }
        editor
    }

    #[test]
    fn a_help_key_opens_help_on_a_text_field_at_rest_a_field_that_is_not_text_and_a_pending_mutation()
     {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let plain = |c: char| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        let ctrl_o = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
        let text_states: [(&str, Vec<KeyEvent>, &str, bool); 7] = [
            ("insert mode", vec![], "INSERT", false),
            ("replace mode", vec![esc, plain('R')], "REPLACE", false),
            ("at rest in normal mode", vec![esc], "NORMAL", true),
            ("a half-typed f", vec![esc, plain('f')], "NORMAL", false),
            ("a selection", vec![esc, plain('v')], "VISUAL", false),
            ("after CTRL-O", vec![ctrl_o], "(INSERT)", false),
            ("an open / line", vec![esc, plain('/')], "NORMAL", false),
        ];
        for (name, keys, label, help) in text_states {
            let editor = create_title_after(&keys);
            assert_eq!(
                editor.text.mode_label(),
                label,
                "{name}: the state the keys reach"
            );
            assert_eq!(
                editor.text.content().as_deref(),
                Some("abc"),
                "{name}: the keys change no text"
            );
            assert_eq!(editor.help_key_opens_help(false, false), help, "{name}");
            assert!(
                editor.help_key_opens_help(true, false),
                "{name}: with a mutation pending the key is help"
            );
            assert!(
                !editor.help_key_opens_help(false, true),
                "{name}: in Standard editing a text field takes the key"
            );
        }

        let mut standard = issue_editor(IssueEditorMode::Create, 0);
        standard.sync_text(true);
        assert_eq!(standard.text.mode_label(), "EDIT");
        assert!(
            !standard.help_key_opens_help(false, true),
            "Standard editing on a text field: the field takes the key"
        );
        assert!(
            standard.help_key_opens_help(true, true),
            "Standard editing with a mutation pending: help"
        );

        let not_text = [
            ("the Filter form's saved view", IssueEditorMode::Filter, 0),
            ("the Filter form's readiness", IssueEditorMode::Filter, 4),
            (
                "the Dependency form's direction",
                IssueEditorMode::Dependency {
                    issue_id: Uuid::nil(),
                },
                0,
            ),
            (
                "the Status form",
                IssueEditorMode::Status {
                    issue_id: Uuid::nil(),
                    row_version: 1,
                },
                0,
            ),
        ];
        for (name, mode, field) in not_text {
            let mut editor = issue_editor(mode, field);
            assert!(editor.text_field_spec().is_none(), "{name} is not text");
            for standard in [false, true] {
                editor.sync_text(standard);
                assert!(
                    editor.help_key_opens_help(false, standard),
                    "{name}, Standard editing {standard}: help"
                );
            }
        }

        let unloaded = issue_editor(IssueEditorMode::Create, 0);
        assert!(unloaded.text.surface().is_none());
        assert!(
            !unloaded.help_key_opens_help(false, false),
            "a text field with no surface loaded is not at rest"
        );
        let mut loaded_for_the_title = create_title_after(&[esc]);
        assert!(loaded_for_the_title.help_key_opens_help(false, false));
        loaded_for_the_title.active_field = 1;
        assert!(
            !loaded_for_the_title.help_key_opens_help(false, false),
            "a surface at rest that is loaded for another field does not count for this one"
        );
    }

    #[test]
    fn a_text_field_owns_the_editing_chords_in_insert_and_replace_mode_and_after_ctrl_o_only() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let plain = |c: char| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        let ctrl_o = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
        let text_states: [(&str, Vec<KeyEvent>, &str, bool); 8] = [
            ("insert mode", vec![], "INSERT", true),
            ("replace mode", vec![esc, plain('R')], "REPLACE", true),
            ("after CTRL-O", vec![ctrl_o], "(INSERT)", true),
            (
                "after CTRL-O with its / line open",
                vec![ctrl_o, plain('/')],
                "(INSERT)",
                true,
            ),
            ("at rest in normal mode", vec![esc], "NORMAL", false),
            ("a half-typed f", vec![esc, plain('f')], "NORMAL", false),
            ("a selection", vec![esc, plain('v')], "VISUAL", false),
            (
                "an open / line from normal mode",
                vec![esc, plain('/')],
                "NORMAL",
                false,
            ),
        ];
        for (name, keys, label, owns) in text_states {
            let editor = create_title_after(&keys);
            assert_eq!(
                editor.text.mode_label(),
                label,
                "{name}: the state the keys reach"
            );
            assert_eq!(
                editor.text.content().as_deref(),
                Some("abc"),
                "{name}: the keys change no text"
            );
            assert_eq!(
                editor.text_field_owns_editing_chords(false, false),
                owns,
                "{name}"
            );
            assert!(
                !editor.text_field_owns_editing_chords(true, false),
                "{name}: with a mutation pending the field owns no chord"
            );
            assert!(
                !editor.text_field_owns_editing_chords(false, true),
                "{name}: in Standard editing the field owns no chord by this rule"
            );
        }

        let mut standard = issue_editor(IssueEditorMode::Create, 0);
        standard.sync_text(true);
        assert_eq!(standard.text.mode_label(), "EDIT");
        assert!(
            !standard.text_field_owns_editing_chords(false, true),
            "a surface synced in Standard editing owns no chord by this rule"
        );

        let not_text = [
            ("the Filter form's saved view", IssueEditorMode::Filter, 0),
            ("the Filter form's readiness", IssueEditorMode::Filter, 4),
            (
                "the Dependency form's direction",
                IssueEditorMode::Dependency {
                    issue_id: Uuid::nil(),
                },
                0,
            ),
            (
                "the Status form",
                IssueEditorMode::Status {
                    issue_id: Uuid::nil(),
                    row_version: 1,
                },
                0,
            ),
        ];
        for (name, mode, field) in not_text {
            let mut editor = issue_editor(mode, field);
            assert!(editor.text_field_spec().is_none(), "{name} is not text");
            editor.sync_text(false);
            assert!(
                !editor.text_field_owns_editing_chords(false, false),
                "{name}: a field that is not text owns no chord"
            );
        }

        let text_fields_of_the_other_forms = [
            ("the Filter form's search text", IssueEditorMode::Filter, 1),
            (
                "the Dependency form's text",
                IssueEditorMode::Dependency {
                    issue_id: Uuid::nil(),
                },
                1,
            ),
        ];
        for (name, mode, field) in text_fields_of_the_other_forms {
            let mut editor = issue_editor(mode, field);
            editor.sync_text(false);
            assert_eq!(editor.text.mode_label(), "INSERT", "{name}");
            assert!(
                editor.text_field_owns_editing_chords(false, false),
                "{name}: a one-line text field in insert mode owns the chords"
            );
        }

        let unloaded = issue_editor(IssueEditorMode::Create, 0);
        assert!(unloaded.text.surface().is_none());
        assert!(
            !unloaded.text_field_owns_editing_chords(false, false),
            "a text field with no surface loaded owns nothing: the key path loads it first"
        );
        let mut loaded = unloaded;
        loaded.sync_text(false);
        assert!(
            loaded.text_field_owns_editing_chords(false, false),
            "once synced the same field is in insert mode and owns the chords"
        );
        loaded.active_field = 1;
        assert!(
            !loaded.text_field_owns_editing_chords(false, false),
            "a surface in insert mode that is loaded for another field does not count for this one"
        );
    }

    #[test]
    fn a_form_holds_unsaved_work_exactly_when_it_is_dirty_and_no_mutation_is_pending_in_every_form_mode()
     {
        let issue_id = Uuid::from_u128(7);
        let modes = [
            ("Create", IssueEditorMode::Create),
            (
                "Edit",
                IssueEditorMode::Edit {
                    issue_id,
                    row_version: 3,
                },
            ),
            (
                "Status",
                IssueEditorMode::Status {
                    issue_id,
                    row_version: 3,
                },
            ),
            ("Dependency", IssueEditorMode::Dependency { issue_id }),
            ("Filter", IssueEditorMode::Filter),
        ];
        for (name, mode) in modes {
            let mut editor = issue_editor(mode, 0);
            assert!(
                !editor.holds_unsaved_work(false),
                "{name}: a clean form holds no unsaved work"
            );
            assert!(
                !editor.holds_unsaved_work(true),
                "{name}: a clean form with a mutation pending holds none either"
            );
            editor.dirty = true;
            assert!(
                editor.holds_unsaved_work(false),
                "{name}: a dirty form holds unsaved work"
            );
            assert!(
                !editor.holds_unsaved_work(true),
                "{name}: a dirty form whose mutation is pending is frozen and holds none"
            );
            editor.discard_armed = true;
            editor.stale_conflict = true;
            assert!(
                editor.holds_unsaved_work(false),
                "{name}: an armed discard or a stale draft is still unsaved work until it is discarded"
            );
        }
    }

    #[test]
    fn a_workspace_reports_its_forms_unsaved_work_and_none_without_a_form_or_with_a_mutation_pending()
     {
        let mut state = IssueWorkspaceState::new(Some(Uuid::from_u128(1)));
        assert!(
            !state.form_holds_unsaved_work(),
            "no form is open: nothing is unsaved"
        );
        state.transient.editor = Some(issue_editor(IssueEditorMode::Create, 0));
        assert!(
            !state.form_holds_unsaved_work(),
            "a clean form holds no unsaved work"
        );
        if let Some(editor) = state.transient.editor.as_mut() {
            editor.dirty = true;
        }
        assert!(
            state.form_holds_unsaved_work(),
            "a dirty form holds unsaved work"
        );
        state.transient.pending_mutation =
            Some(IssuePendingMutation::Archive(ArchiveIssueRequestV1 {
                project_id: Uuid::from_u128(1),
                issue_id: Uuid::from_u128(7),
                expected_row_version: 3,
                idempotency_key: "retry".to_string(),
            }));
        assert!(
            !state.form_holds_unsaved_work(),
            "the workspace's own pending mutation is the one the form's rule is asked with"
        );
    }
}
