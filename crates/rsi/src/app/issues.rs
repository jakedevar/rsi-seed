//! Bounded, generation-fenced controller for `Pane::Issues`.

use std::time::{SystemTime, UNIX_EPOCH};

use rsi_common::issue_workspace::{
    ArchiveIssueRequestV1, CreateIssueV2RequestV1, GetIssueInProjectRequestV1,
    ISSUE_HANDOFF_LIST_DEFAULT_LIMIT, ISSUE_WORKSPACE_DEFAULT_LIMIT, IssueContentPatchV2,
    IssueDependencyCursorV1, IssueDependencyDirectionV1, IssueDependencyMutationRequestV1,
    IssueDependencyMutationResultV1, IssueDependencyPageV1, IssueWorkspaceCursorV1,
    IssueWorkspaceErrorV1, IssueWorkspacePageV1, IssueWorkspaceRowV1,
    ListIssueDependenciesRequestV1, ListIssueEventsV2RequestV1, ListIssueHandoffsRequestV1,
    ListIssueHandoffsResultV1, ListIssuesPageRequestV1, NullablePatchV1,
    OperatorIssueMutationResultV1, PageDirectionV1, RestoreIssueRequestV1, UpdateIssueRequestV1,
    UpdateIssueStatusV2RequestV1,
};
use rsi_common::types::{Issue, IssueEventPageV1, IssueStatus, Session};
use uuid::Uuid;

use super::{App, replace_node};
use crate::types::{
    ISSUE_BOARD_FALLBACK_REFRESH_MS, ISSUE_BOARD_STALE_AFTER_MS,
    ISSUE_WORKSPACE_FOCUSED_REFRESH_MS, ISSUE_WORKSPACE_STALE_AFTER_MS, IssueCancelConfirmation,
    IssueDependencyReconciliation, IssueEditorMode, IssueEditorState, IssueLocalFilters,
    IssueNumberJump, IssuePendingDependencyMutation, IssuePendingMutation, IssueWorkspaceDataKind,
    IssueWorkspaceFocus, IssueWorkspaceLoadState, IssueWorkspaceLocalRequestIdentity,
    IssueWorkspacePageAnchor, IssueWorkspaceRequestIdentity, IssueWorkspaceSavedView,
    IssueWorkspaceState, IssueWorkspaceTab, Pane, PaneId, SplitNode, parse_issue_number,
};

#[derive(Debug)]
pub enum IssueWorkspaceAsyncPayload {
    LocalPage {
        cursor: Option<IssueWorkspaceCursorV1>,
        direction: PageDirectionV1,
        page: IssueWorkspacePageV1,
    },
    SelectedIssue {
        requested_issue_id: Uuid,
        row: Option<IssueWorkspaceRowV1>,
    },
    Dependencies {
        requested_issue_id: Uuid,
        direction: IssueDependencyDirectionV1,
        page_direction: PageDirectionV1,
        cursor: Option<rsi_common::issue_workspace::IssueDependencyCursorV1>,
        page: IssueDependencyPageV1,
    },
    Events {
        requested_issue_id: Uuid,
        after_sequence: Option<i64>,
        page: IssueEventPageV1,
    },
    Handoffs {
        requested_issue_id: Uuid,
        page: ListIssueHandoffsResultV1,
    },
    DependencyCandidates {
        requested_issue_id: Uuid,
        query: String,
        page: IssueWorkspacePageV1,
    },
    AssociatedSession {
        requested_session_id: Uuid,
        session: Session,
    },
    Mutation(OperatorIssueMutationResultV1),
    DependencyMutation(IssueDependencyMutationResultV1),
    /// #5433: a board read and a settled card move.
    Board(rsi_common::issue_workspace::IssueBoardV1),
    BoardMove(rsi_common::issue_workspace::MoveIssueResultV1),
}

#[derive(Debug)]
pub struct IssueWorkspaceAsyncEvent {
    pub pane_id: PaneId,
    pub project_id: Option<Uuid>,
    pub data_kind: IssueWorkspaceDataKind,
    pub generation: u64,
    pub request_identity: IssueWorkspaceRequestIdentity,
    pub outcome: Result<IssueWorkspaceAsyncPayload, IssueWorkspaceAsyncError>,
}

#[derive(Debug)]
pub struct IssueWorkspaceAsyncError {
    pub message: String,
    pub access_denied: bool,
    pub workspace: Option<IssueWorkspaceErrorV1>,
}

pub(super) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

fn refresh_decision(
    kind: IssueWorkspaceDataKind,
    last: Option<i64>,
    in_flight: bool,
    now: i64,
) -> (bool, bool) {
    let Some(last) = last else {
        return (!in_flight, !in_flight);
    };
    // The board is refreshed by the daemon's `issue_board_changed` event; its
    // timer is a slow net for a push gap (#6311).
    let (stale_after, refresh_after) = if kind == IssueWorkspaceDataKind::Board {
        (ISSUE_BOARD_STALE_AFTER_MS, ISSUE_BOARD_FALLBACK_REFRESH_MS)
    } else {
        (
            ISSUE_WORKSPACE_STALE_AFTER_MS,
            ISSUE_WORKSPACE_FOCUSED_REFRESH_MS,
        )
    };
    let age = now.saturating_sub(last);
    (age >= stale_after, age >= refresh_after && !in_flight)
}

fn issue_data_method(kind: IssueWorkspaceDataKind) -> &'static str {
    match kind {
        IssueWorkspaceDataKind::Board => "GetIssueBoard",
        _ => "ListIssuesPage",
    }
}

pub(super) fn async_error(error: crate::client::ClientError) -> IssueWorkspaceAsyncError {
    let workspace = error.issue_workspace_error();
    let access_denied =
        workspace.as_ref().is_some_and(|data| {
            data.code == rsi_common::issue_workspace::IssueWorkspaceErrorCodeV1::AccessDenied
        }) || matches!(&error, crate::client::ClientError::Rpc { code: -32001, .. });
    IssueWorkspaceAsyncError {
        message: error.to_string(),
        access_denied,
        workspace,
    }
}

pub(super) fn visible_mutation_error(error: &IssueWorkspaceAsyncError) -> String {
    match &error.workspace {
        Some(workspace) => format!(
            "{:?}: {} — {}",
            workspace.code, error.message, workspace.next_action
        ),
        None => error.message.clone(),
    }
}

fn local_request_identity(
    project_id: Uuid,
    state: &IssueWorkspaceState,
) -> IssueWorkspaceLocalRequestIdentity {
    let direction = state.transient.page_direction.unwrap_or_else(|| {
        if matches!(&state.local.page_anchor, IssueWorkspacePageAnchor::End) {
            PageDirectionV1::Backward
        } else {
            PageDirectionV1::Forward
        }
    });
    let cursor = match &state.local.page_anchor {
        IssueWorkspacePageAnchor::Cursor(cursor) => Some(cursor.clone()),
        IssueWorkspacePageAnchor::Start | IssueWorkspacePageAnchor::End => None,
    };
    IssueWorkspaceLocalRequestIdentity {
        project_id,
        filters: state.local.filters.clone(),
        page_anchor: state.local.page_anchor.clone(),
        direction,
        cursor,
    }
}

fn mutation_identity(mutation: &IssuePendingMutation) -> String {
    match mutation {
        IssuePendingMutation::Create(request) => request.idempotency_key.clone(),
        IssuePendingMutation::Update(request) => request.idempotency_key.clone(),
        IssuePendingMutation::Status(request) => request.idempotency_key.clone(),
        IssuePendingMutation::Archive(request) => request.idempotency_key.clone(),
        IssuePendingMutation::Restore(request) => request.idempotency_key.clone(),
        IssuePendingMutation::AddDependency(pending) => {
            format!(
                "add:{}:{}",
                pending.request.issue_id, pending.request.depends_on_id
            )
        }
        IssuePendingMutation::RemoveDependency(pending) => {
            format!(
                "remove:{}:{}",
                pending.request.issue_id, pending.request.depends_on_id
            )
        }
    }
}

fn dependency_mutation_context(
    mutation: &IssuePendingMutation,
) -> Option<&IssuePendingDependencyMutation> {
    match mutation {
        IssuePendingMutation::AddDependency(pending)
        | IssuePendingMutation::RemoveDependency(pending) => Some(pending),
        _ => None,
    }
}

fn dependency_reconciliation_kinds() -> [IssueWorkspaceDataKind; 5] {
    [
        IssueWorkspaceDataKind::SelectedIssue,
        IssueWorkspaceDataKind::BlockedBy,
        IssueWorkspaceDataKind::Blocks,
        IssueWorkspaceDataKind::Events,
        IssueWorkspaceDataKind::LocalPage,
    ]
}

fn begin_dependency_reconciliation(
    state: &mut IssueWorkspaceState,
    pending: &IssuePendingDependencyMutation,
) {
    state.transient.dependency_reconciliation = Some(IssueDependencyReconciliation {
        origin_issue_id: pending.origin_issue_id,
        direction: pending.direction,
        pending_kinds: dependency_reconciliation_kinds().into_iter().collect(),
    });
    for kind in dependency_reconciliation_kinds() {
        let data = state.data_state_mut(kind);
        if data.last_good_ms.is_some() {
            data.load_state = IssueWorkspaceLoadState::Stale;
        }
    }
}

fn finish_dependency_reconciliation_kind(
    state: &mut IssueWorkspaceState,
    kind: IssueWorkspaceDataKind,
) -> Option<Uuid> {
    let completed = state
        .transient
        .dependency_reconciliation
        .as_mut()
        .is_some_and(|reconciliation| {
            reconciliation.pending_kinds.remove(&kind);
            reconciliation.pending_kinds.is_empty()
        });
    if !completed {
        return None;
    }
    let reconciliation = state.transient.dependency_reconciliation.take().unwrap();
    if state
        .transient
        .mutation_retry_error
        .as_deref()
        .is_some_and(|message| message.starts_with("ISSUE WRITE OUTCOME UNKNOWN"))
    {
        state.transient.mutation_retry_error = Some(format!(
            "ISSUE WRITE OUTCOME UNKNOWN — authoritative readback complete for {} ({:?}); Ctrl-Enter retries identical request",
            reconciliation.origin_issue_id, reconciliation.direction
        ));
    }
    state
        .local
        .selected_issue_id
        .filter(|selected| *selected != reconciliation.origin_issue_id)
}

fn dependency_reconciliation_target(
    state: &IssueWorkspaceState,
    kind: IssueWorkspaceDataKind,
) -> Option<Uuid> {
    state
        .transient
        .dependency_reconciliation
        .as_ref()
        .filter(|reconciliation| reconciliation.pending_kinds.contains(&kind))
        .map(|reconciliation| reconciliation.origin_issue_id)
}

fn issue_is_active_unarchived(issue: &Issue) -> bool {
    issue.archived_at.is_none()
        && matches!(issue.status, IssueStatus::Open | IssueStatus::InProgress)
}

fn issue_is_terminal_unarchived(issue: &Issue) -> bool {
    issue.archived_at.is_none()
        && matches!(issue.status, IssueStatus::Closed | IssueStatus::Cancelled)
}

fn issue_is_terminal_archived(issue: &Issue) -> bool {
    issue.archived_at.is_some()
        && matches!(issue.status, IssueStatus::Closed | IssueStatus::Cancelled)
}

impl App {
    /// Focus the existing workspace for this project, or replace the focused leaf.
    pub fn open_or_focus_issues(&mut self) -> PaneId {
        let project_id = self.active_project_id().or(self.current_project_id);
        let existing = {
            let tab = self.active_tab();
            tab.layout.leaf_ids().into_iter().find(|pane_id| {
                matches!(
                    tab.layout.find_pane(*pane_id),
                    Some(Pane::Issues(state)) if state.project_id == project_id
                )
            })
        };
        if let Some(pane_id) = existing {
            self.active_tab_mut().focused_pane = pane_id;
            self.consume_deferred_issue_inspector(pane_id);
            return pane_id;
        }

        let pane_id = self.active_tab().focused_pane;
        let previous = self
            .active_tab()
            .layout
            .find_pane(pane_id)
            .cloned()
            .unwrap_or_else(crate::types::Tab::default_session_list_state);
        self.pre_issues_panes.insert(pane_id, previous);
        let state = IssueWorkspaceState::new(project_id);
        let tab = self.active_tab_mut();
        tab.layout = replace_node(tab.layout.clone(), pane_id, |_| SplitNode::Leaf {
            pane: Pane::Issues(state),
            id: pane_id,
        });
        tab.focused_pane = pane_id;
        self.mark_dirty();
        self.request_issue_workspace_active(pane_id, true);
        pane_id
    }

    /// Open the Issues workspace on the Issue with this number (#2381): the
    /// one entry point behind `:issue N`, the to-do `issue:#N` link, the `#`
    /// key and a number typed into the search.
    pub(crate) fn open_issue_number(&mut self, number: i64) {
        let pane_id = self.open_or_focus_issues();
        self.begin_issue_number_jump(pane_id, number);
    }

    /// `:issue [N]`: a number opens that Issue, blank opens the go-to prompt.
    pub(crate) fn open_issue_command(&mut self, argument: &str) {
        let argument = argument.trim();
        let pane_id = self.open_or_focus_issues();
        if argument.is_empty() {
            self.open_issue_goto_editor(pane_id);
            return;
        }
        match parse_issue_number(argument) {
            Some(number) => self.begin_issue_number_jump(pane_id, number),
            None => self.notify_error(format!("Not an Issue number: {argument} (use :issue 2377)")),
        }
    }

    /// Select and open Issue `number`. Already on the visible page: select it.
    /// Otherwise narrow Local to `#N` across every status and the archive; the
    /// page that arrives selects the row, or says the number does not exist.
    pub(crate) fn begin_issue_number_jump(&mut self, pane_id: PaneId, number: i64) {
        let mut visible = None;
        let mut blocked = false;
        if let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id) {
            if state
                .transient
                .editor
                .as_ref()
                .is_some_and(|editor| !matches!(editor.mode, IssueEditorMode::Filter))
            {
                blocked = true;
            } else {
                state.active_tab = IssueWorkspaceTab::Local;
                state.transient.editor = None;
                state.transient.cancel_confirmation = None;
                state.transient.archive_confirmation = None;
                state.transient.pending_yank = false;
                state.transient.pending_jump = false;
                let position = state.transient.current_page.as_ref().and_then(|page| {
                    page.rows
                        .iter()
                        .position(|row| row.issue.display_number == number)
                });
                if let Some(position) = position {
                    let issue_id = state
                        .transient
                        .current_page
                        .as_ref()
                        .map(|page| page.rows[position].issue.id);
                    state.transient.pending_number_jump = None;
                    state.local.selected_issue_id = issue_id;
                    state.local.selected_row = position;
                    state.local.inspector_open = true;
                    state.focus = IssueWorkspaceFocus::Inspector;
                    visible = issue_id;
                } else {
                    let (restore_filters, restore_saved_view) = state
                        .transient
                        .pending_number_jump
                        .take()
                        .map(|jump| (jump.restore_filters, jump.restore_saved_view))
                        .unwrap_or_else(|| (state.local.filters.clone(), state.local.saved_view));
                    state.transient.pending_number_jump = Some(IssueNumberJump {
                        number,
                        restore_filters,
                        restore_saved_view,
                    });
                    state.local.filters = IssueLocalFilters {
                        query: Some(format!("#{number}")),
                        archive: rsi_common::types::IssueArchiveFilterV1::All,
                        ..IssueLocalFilters::default()
                    };
                    state.local.saved_view = None;
                    reset_local_pagination(state);
                    state.focus = IssueWorkspaceFocus::Table;
                }
            }
        }
        if blocked {
            self.notify("Close the open Issue form first");
            return;
        }
        if let Some(issue_id) = visible {
            self.reconcile_associated_session_selection(pane_id, issue_id);
            self.request_issue_inspector(pane_id, issue_id);
        } else {
            self.request_issue_workspace_active(pane_id, false);
        }
        self.mark_dirty();
    }

    /// `}` / `{`: move the inspector cursor over its folding sections and
    /// related Issues, wrapping at the ends.
    pub(crate) fn move_issue_detail_cursor(&mut self, pane_id: PaneId, delta: isize) {
        if let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id) {
            let count = crate::ui::issue_detail::state_items(state).len();
            if count == 0 {
                return;
            }
            let current = state.transient.detail_cursor.min(count - 1) as isize;
            state.transient.detail_cursor = (current + delta).rem_euclid(count as isize) as usize;
            state.transient.detail_follow = true;
        }
        self.mark_dirty();
    }

    /// `o`: fold or unfold the section under the cursor, or open the related
    /// Issue under it (remembering where we came from for `B`).
    pub(crate) fn activate_issue_detail_item(&mut self, pane_id: PaneId) {
        use crate::ui::issue_detail::{DetailItem, inspected_issue, state_items};
        let mut follow = None;
        if let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id) {
            let items = state_items(state);
            let Some(item) = items
                .get(
                    state
                        .transient
                        .detail_cursor
                        .min(items.len().saturating_sub(1)),
                )
                .copied()
            else {
                return;
            };
            match item {
                DetailItem::Section(_) | DetailItem::Handoff(_) => {
                    if let Some(issue_id) = state.local.selected_issue_id {
                        let key = (issue_id, item.fold_key());
                        if !state.transient.detail_expanded.remove(&key) {
                            state.transient.detail_expanded.insert(key);
                        }
                        state.transient.detail_follow = true;
                    }
                }
                DetailItem::Issue(number) => {
                    let from = inspected_issue(state).map(|issue| issue.display_number);
                    if let Some(from) = from {
                        state.transient.detail_history.push(from);
                        if state.transient.detail_history.len() > 32 {
                            state.transient.detail_history.remove(0);
                        }
                    }
                    follow = Some(number);
                }
            }
        }
        if let Some(number) = follow {
            self.begin_issue_number_jump(pane_id, number);
        }
        self.mark_dirty();
    }

    /// `B`: return to the Issue a related link was followed from.
    pub(crate) fn issue_detail_back(&mut self, pane_id: PaneId) {
        let previous = match self.active_tab_mut().layout.find_pane_mut(pane_id) {
            Some(Pane::Issues(state)) => state.transient.detail_history.pop(),
            _ => None,
        };
        match previous {
            Some(number) => self.begin_issue_number_jump(pane_id, number),
            None => self.notify("No earlier Issue to go back to"),
        }
    }

    /// The `#` key: the search prompt, primed for an Issue number.
    fn open_issue_goto_editor(&mut self, pane_id: PaneId) {
        self.open_issue_filter_editor(pane_id, 1);
        if let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id)
            && let Some(editor) = &mut state.transient.editor
            && matches!(editor.mode, IssueEditorMode::Filter)
        {
            editor.dependency_text = "#".to_string();
            if let Some(filters) = &mut editor.filter_draft {
                filters.query = Some("#".to_string());
            }
            editor.error = Some("Go to Issue: type its number · Enter opens · Esc cancels".into());
        }
    }

    /// Restore the pane replaced by the currently focused Issues workspace.
    pub fn restore_pre_issues_pane(&mut self) -> bool {
        let pane_id = self.active_tab().focused_pane;
        if !matches!(
            self.active_tab().layout.find_pane(pane_id),
            Some(Pane::Issues(_))
        ) {
            return false;
        }
        let pane = self
            .pre_issues_panes
            .remove(&pane_id)
            .unwrap_or_else(crate::types::Tab::default_session_list_state);
        let tab = self.active_tab_mut();
        tab.layout = replace_node(tab.layout.clone(), pane_id, |_| SplitNode::Leaf {
            pane,
            id: pane_id,
        });
        self.mark_dirty();
        true
    }

    /// Whether rebinding every Issues workspace to `project_id` would reset a
    /// form that holds unsaved work
    /// ([`IssueWorkspaceState::form_holds_unsaved_work`]): some Issues pane
    /// in some tab, focused or not, is bound to another project and holds
    /// such a form. A workspace already bound to `project_id` is not reset
    /// by the switch and is not asked (#1380).
    #[must_use]
    pub fn project_switch_would_drop_unsaved_form(&self, project_id: Option<Uuid>) -> bool {
        self.tabs.iter().any(|tab| {
            tab.layout.leaf_ids().into_iter().any(|pane_id| {
                matches!(
                    tab.layout.find_pane(pane_id),
                    Some(Pane::Issues(state))
                        if state.project_id != project_id && state.form_holds_unsaved_work()
                )
            })
        })
    }

    pub fn rebind_issue_workspaces(&mut self, project_id: Option<Uuid>) {
        for tab in &mut self.tabs {
            for pane_id in tab.layout.leaf_ids() {
                if let Some(Pane::Issues(state)) = tab.layout.find_pane_mut(pane_id) {
                    state.rebind_project(project_id);
                }
            }
        }
    }

    fn consume_deferred_issue_inspector(&mut self, pane_id: PaneId) -> bool {
        if self.active_tab().focused_pane != pane_id {
            return false;
        }
        let issue_id = {
            let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id)
            else {
                return false;
            };
            let Some(deferred_issue_id) = state.transient.deferred_inspector_target.take() else {
                return false;
            };
            match state.local.selected_issue_id {
                Some(issue_id) if issue_id == deferred_issue_id => issue_id,
                Some(issue_id) => {
                    state.transient.deferred_inspector_target = Some(issue_id);
                    return false;
                }
                None => return false,
            }
        };
        self.reconcile_associated_session_selection(pane_id, issue_id);
        self.request_issue_inspector(pane_id, issue_id);
        true
    }

    /// Called from a one-second event-loop cadence, never from rendering.
    pub fn issue_workspace_tick(&mut self, now: i64) {
        let pane_id = self.active_tab().focused_pane;
        if self.consume_deferred_issue_inspector(pane_id) {
            self.mark_dirty();
        }
        let Some(Pane::Issues(state)) = self.active_tab().layout.find_pane(pane_id) else {
            return;
        };
        if state
            .transient
            .cancel_confirmation
            .as_ref()
            .is_some_and(|confirmation| now.saturating_sub(confirmation.armed_at_ms) > 2_000)
            && let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id)
        {
            state.transient.cancel_confirmation = None;
        }
        let Some(Pane::Issues(state)) = self.active_tab().layout.find_pane(pane_id) else {
            return;
        };
        let kind = active_data_kind(state);
        let last = state
            .transient
            .data_states
            .get(&kind)
            .and_then(|data| data.last_refresh_ms);
        let in_flight = state.transient.in_flight.contains(&kind);
        let (mark_stale, request) = refresh_decision(kind, last, in_flight, now);
        if mark_stale
            && let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id)
        {
            state.data_state_mut(kind).load_state = IssueWorkspaceLoadState::Stale;
        }
        if request && !self.client.method_refused(issue_data_method(kind)) {
            self.request_issue_workspace_active(pane_id, false);
        }
    }

    /// #3789 `:external-reports filter`: show only Issues labelled
    /// `external-report` in the focused Issues pane. Returns false when the
    /// focused pane is not an Issues workspace.
    pub(crate) fn filter_focused_issues_to_external_reports(&mut self) -> bool {
        let pane_id = self.active_tab().focused_pane;
        let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id) else {
            return false;
        };
        state.local.filters.labels_all.clear();
        state.local.filters.labels_any = vec![rsi_common::external_report::HUB_LABEL.to_string()];
        state.local.saved_view = None;
        reset_local_pagination(state);
        self.request_issue_workspace_active(pane_id, false);
        true
    }

    pub fn request_issue_workspace_active(&mut self, pane_id: PaneId, _manual: bool) {
        let data_kind = match self.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => active_data_kind(state),
            _ => return,
        };
        self.request_issue_workspace_kind(pane_id, data_kind);
    }

    fn request_issue_workspace_kind(&mut self, pane_id: PaneId, data_kind: IssueWorkspaceDataKind) {
        self.request_issue_workspace_kind_in_tab(self.active_tab, pane_id, data_kind);
    }

    fn request_issue_workspace_kind_in_tab(
        &mut self,
        tab_index: usize,
        pane_id: PaneId,
        data_kind: IssueWorkspaceDataKind,
    ) {
        if data_kind == IssueWorkspaceDataKind::Board {
            self.request_issue_board_in_tab(tab_index, pane_id);
            return;
        }
        let Some(tab) = self.tabs.get_mut(tab_index) else {
            return;
        };
        let Some(Pane::Issues(state)) = tab.layout.find_pane_mut(pane_id) else {
            return;
        };
        let Some(project_id) = state.project_id else {
            let data = state.data_state_mut(data_kind);
            data.load_state = IssueWorkspaceLoadState::Error;
            data.error = Some("No project selected".to_string());
            return;
        };
        let local_identity = local_request_identity(project_id, state);
        let request_identity = IssueWorkspaceRequestIdentity::Local(local_identity.clone());
        let Some(generation) = state.begin_request(data_kind, request_identity.clone()) else {
            return;
        };
        let has_last_good = state
            .transient
            .data_states
            .get(&data_kind)
            .is_some_and(|data| data.last_good_ms.is_some());
        let data = state.data_state_mut(data_kind);
        data.last_refresh_ms = Some(now_ms());
        data.error = None;
        if !has_last_good {
            data.load_state = IssueWorkspaceLoadState::Loading;
        }
        let socket_path = self.client.socket_path().to_path_buf();
        let tx = self.issues_tx.clone();
        tokio::spawn(async move {
            let mut client = crate::client::DaemonClient::new(socket_path);
            let outcome = match client.connect().await {
                Err(error) => Err(async_error(error)),
                Ok(()) => client
                    .list_issues_page(ListIssuesPageRequestV1 {
                        project_id,
                        statuses: local_identity.filters.statuses.clone(),
                        priorities: local_identity.filters.priorities.clone(),
                        readiness: local_identity.filters.readiness,
                        assignee: local_identity.filters.assignee.clone(),
                        unassigned: local_identity.filters.unassigned,
                        labels_all: local_identity.filters.labels_all.clone(),
                        labels_any: local_identity.filters.labels_any.clone(),
                        provenance: local_identity.filters.provenance.clone(),
                        query: local_identity.filters.query.clone(),
                        archive: local_identity.filters.archive,
                        sort: local_identity.filters.sort,
                        direction: local_identity.direction,
                        cursor: local_identity.cursor.clone(),
                        limit: ISSUE_WORKSPACE_DEFAULT_LIMIT,
                        initiative_id: None,
                    })
                    .await
                    .map(|page| IssueWorkspaceAsyncPayload::LocalPage {
                        cursor: local_identity.cursor.clone(),
                        direction: local_identity.direction,
                        page,
                    })
                    .map_err(async_error),
            };
            let _ = tx.send(IssueWorkspaceAsyncEvent {
                pane_id,
                project_id: Some(project_id),
                data_kind,
                generation,
                request_identity,
                outcome,
            });
        });
    }

    pub fn request_issue_inspector(&mut self, pane_id: PaneId, issue_id: Uuid) {
        self.request_issue_inspector_in_tab(self.active_tab, pane_id, issue_id);
    }

    pub(super) fn request_issue_inspector_in_tab(
        &mut self,
        tab_index: usize,
        pane_id: PaneId,
        issue_id: Uuid,
    ) {
        self.request_selected_issue_in_tab(tab_index, pane_id, issue_id);
        self.request_issue_dependency_page_in_tab(
            tab_index,
            pane_id,
            issue_id,
            IssueDependencyDirectionV1::BlockedBy,
            PageDirectionV1::Forward,
            None,
        );
        self.request_issue_dependency_page_in_tab(
            tab_index,
            pane_id,
            issue_id,
            IssueDependencyDirectionV1::Blocks,
            PageDirectionV1::Forward,
            None,
        );
        self.request_issue_event_page_in_tab(tab_index, pane_id, issue_id, None);
        self.request_issue_handoffs_in_tab(tab_index, pane_id, issue_id);
    }

    fn request_issue_dependency_reconciliation_in_tab(
        &mut self,
        tab_index: usize,
        pane_id: PaneId,
        origin_issue_id: Uuid,
    ) {
        self.request_issue_inspector_in_tab(tab_index, pane_id, origin_issue_id);
        self.request_issue_workspace_kind_in_tab(
            tab_index,
            pane_id,
            IssueWorkspaceDataKind::LocalPage,
        );
    }

    fn request_selected_issue(&mut self, pane_id: PaneId, issue_id: Uuid) {
        self.request_selected_issue_in_tab(self.active_tab, pane_id, issue_id);
    }

    fn request_selected_issue_in_tab(&mut self, tab_index: usize, pane_id: PaneId, issue_id: Uuid) {
        let Some(tab) = self.tabs.get_mut(tab_index) else {
            return;
        };
        let Some(Pane::Issues(state)) = tab.layout.find_pane_mut(pane_id) else {
            return;
        };
        let Some(project_id) = state.project_id else {
            return;
        };
        let data_kind = IssueWorkspaceDataKind::SelectedIssue;
        let request_identity = IssueWorkspaceRequestIdentity::Issue(issue_id);
        let Some(generation) = state.begin_request(data_kind, request_identity.clone()) else {
            return;
        };
        state.data_state_mut(data_kind).load_state = IssueWorkspaceLoadState::Loading;
        let socket_path = self.client.socket_path().to_path_buf();
        let tx = self.issues_tx.clone();
        tokio::spawn(async move {
            let mut client = crate::client::DaemonClient::new(socket_path);
            let outcome = match client.connect().await {
                Err(error) => Err(async_error(error)),
                Ok(()) => client
                    .get_issue_in_project(GetIssueInProjectRequestV1 {
                        project_id,
                        issue_id,
                    })
                    .await
                    .map(|row| IssueWorkspaceAsyncPayload::SelectedIssue {
                        requested_issue_id: issue_id,
                        row,
                    })
                    .map_err(async_error),
            };
            let _ = tx.send(IssueWorkspaceAsyncEvent {
                pane_id,
                project_id: Some(project_id),
                data_kind,
                generation,
                request_identity,
                outcome,
            });
        });
    }

    fn request_issue_dependency_page(
        &mut self,
        pane_id: PaneId,
        issue_id: Uuid,
        direction: IssueDependencyDirectionV1,
        page_direction: PageDirectionV1,
        cursor: Option<IssueDependencyCursorV1>,
    ) {
        self.request_issue_dependency_page_in_tab(
            self.active_tab,
            pane_id,
            issue_id,
            direction,
            page_direction,
            cursor,
        );
    }

    fn request_issue_dependency_page_in_tab(
        &mut self,
        tab_index: usize,
        pane_id: PaneId,
        issue_id: Uuid,
        direction: IssueDependencyDirectionV1,
        page_direction: PageDirectionV1,
        cursor: Option<IssueDependencyCursorV1>,
    ) {
        let data_kind = match direction {
            IssueDependencyDirectionV1::BlockedBy => IssueWorkspaceDataKind::BlockedBy,
            IssueDependencyDirectionV1::Blocks => IssueWorkspaceDataKind::Blocks,
        };
        let Some(tab) = self.tabs.get_mut(tab_index) else {
            return;
        };
        let Some(Pane::Issues(state)) = tab.layout.find_pane_mut(pane_id) else {
            return;
        };
        let Some(project_id) = state.project_id else {
            return;
        };
        let request_identity = IssueWorkspaceRequestIdentity::Dependency {
            issue_id,
            direction,
            page_direction,
            cursor: cursor.clone(),
        };
        let Some(generation) = state.begin_request(data_kind, request_identity.clone()) else {
            return;
        };
        state.data_state_mut(data_kind).load_state = IssueWorkspaceLoadState::Loading;
        let socket_path = self.client.socket_path().to_path_buf();
        let tx = self.issues_tx.clone();
        tokio::spawn(async move {
            let mut client = crate::client::DaemonClient::new(socket_path);
            let outcome = match client.connect().await {
                Err(error) => Err(async_error(error)),
                Ok(()) => client
                    .list_issue_dependencies(ListIssueDependenciesRequestV1 {
                        project_id,
                        issue_id,
                        direction,
                        page_direction,
                        cursor: cursor.clone(),
                        limit: ISSUE_WORKSPACE_DEFAULT_LIMIT,
                    })
                    .await
                    .map(|page| IssueWorkspaceAsyncPayload::Dependencies {
                        requested_issue_id: issue_id,
                        direction,
                        page_direction,
                        cursor,
                        page,
                    })
                    .map_err(async_error),
            };
            let _ = tx.send(IssueWorkspaceAsyncEvent {
                pane_id,
                project_id: Some(project_id),
                data_kind,
                generation,
                request_identity,
                outcome,
            });
        });
    }

    fn request_issue_event_page(
        &mut self,
        pane_id: PaneId,
        issue_id: Uuid,
        after_sequence: Option<i64>,
    ) {
        self.request_issue_event_page_in_tab(self.active_tab, pane_id, issue_id, after_sequence);
    }

    fn request_issue_event_page_in_tab(
        &mut self,
        tab_index: usize,
        pane_id: PaneId,
        issue_id: Uuid,
        after_sequence: Option<i64>,
    ) {
        let data_kind = IssueWorkspaceDataKind::Events;
        let Some(tab) = self.tabs.get_mut(tab_index) else {
            return;
        };
        let Some(Pane::Issues(state)) = tab.layout.find_pane_mut(pane_id) else {
            return;
        };
        let Some(project_id) = state.project_id else {
            return;
        };
        let request_identity = IssueWorkspaceRequestIdentity::Events {
            issue_id,
            after_sequence,
        };
        let Some(generation) = state.begin_request(data_kind, request_identity.clone()) else {
            return;
        };
        state.data_state_mut(data_kind).load_state = IssueWorkspaceLoadState::Loading;
        let socket_path = self.client.socket_path().to_path_buf();
        let tx = self.issues_tx.clone();
        tokio::spawn(async move {
            let mut client = crate::client::DaemonClient::new(socket_path);
            let outcome = match client.connect().await {
                Err(error) => Err(async_error(error)),
                Ok(()) => client
                    .list_issue_events_v2(ListIssueEventsV2RequestV1 {
                        project_id,
                        issue_id,
                        after_sequence,
                        limit: ISSUE_WORKSPACE_DEFAULT_LIMIT,
                    })
                    .await
                    .map(|page| IssueWorkspaceAsyncPayload::Events {
                        requested_issue_id: issue_id,
                        after_sequence,
                        page,
                    })
                    .map_err(async_error),
            };
            let _ = tx.send(IssueWorkspaceAsyncEvent {
                pane_id,
                project_id: Some(project_id),
                data_kind,
                generation,
                request_identity,
                outcome,
            });
        });
    }

    /// #2420: load the stored handoff records of the inspected Issue beside the
    /// other inspector data.
    fn request_issue_handoffs_in_tab(&mut self, tab_index: usize, pane_id: PaneId, issue_id: Uuid) {
        let data_kind = IssueWorkspaceDataKind::Handoffs;
        let Some(tab) = self.tabs.get_mut(tab_index) else {
            return;
        };
        let Some(Pane::Issues(state)) = tab.layout.find_pane_mut(pane_id) else {
            return;
        };
        let Some(project_id) = state.project_id else {
            return;
        };
        let request_identity = IssueWorkspaceRequestIdentity::Handoffs { issue_id };
        let Some(generation) = state.begin_request(data_kind, request_identity.clone()) else {
            return;
        };
        state.data_state_mut(data_kind).load_state = IssueWorkspaceLoadState::Loading;
        let socket_path = self.client.socket_path().to_path_buf();
        let tx = self.issues_tx.clone();
        tokio::spawn(async move {
            let mut client = crate::client::DaemonClient::new(socket_path);
            let outcome = match client.connect().await {
                Err(error) => Err(async_error(error)),
                Ok(()) => client
                    .list_issue_handoffs(ListIssueHandoffsRequestV1 {
                        project_id,
                        issue_id,
                        after_sequence: None,
                        limit: ISSUE_HANDOFF_LIST_DEFAULT_LIMIT,
                    })
                    .await
                    .map(|page| IssueWorkspaceAsyncPayload::Handoffs {
                        requested_issue_id: issue_id,
                        page,
                    })
                    .map_err(async_error),
            };
            let _ = tx.send(IssueWorkspaceAsyncEvent {
                pane_id,
                project_id: Some(project_id),
                data_kind,
                generation,
                request_identity,
                outcome,
            });
        });
    }

    fn request_issue_dependency_candidates(
        &mut self,
        pane_id: PaneId,
        issue_id: Uuid,
        query: String,
    ) {
        self.request_issue_dependency_candidates_in_tab(self.active_tab, pane_id, issue_id, query);
    }

    fn request_issue_dependency_candidates_in_tab(
        &mut self,
        tab_index: usize,
        pane_id: PaneId,
        issue_id: Uuid,
        query: String,
    ) {
        let Some(tab) = self.tabs.get_mut(tab_index) else {
            return;
        };
        let Some(Pane::Issues(state)) = tab.layout.find_pane_mut(pane_id) else {
            return;
        };
        let Some(project_id) = state.project_id else {
            return;
        };
        let request_identity = IssueWorkspaceRequestIdentity::DependencyCandidates {
            issue_id,
            query: query.clone(),
        };
        let Some(generation) = state.begin_request(
            IssueWorkspaceDataKind::DependencyCandidates,
            request_identity.clone(),
        ) else {
            return;
        };
        state
            .data_state_mut(IssueWorkspaceDataKind::DependencyCandidates)
            .load_state = IssueWorkspaceLoadState::Loading;
        let socket_path = self.client.socket_path().to_path_buf();
        let tx = self.issues_tx.clone();
        tokio::spawn(async move {
            let mut client = crate::client::DaemonClient::new(socket_path);
            let outcome = match client.connect().await {
                Err(error) => Err(async_error(error)),
                Ok(()) => client
                    .list_issues_page(ListIssuesPageRequestV1 {
                        project_id,
                        statuses: Vec::new(),
                        priorities: Vec::new(),
                        readiness: Default::default(),
                        assignee: None,
                        unassigned: false,
                        labels_all: Vec::new(),
                        labels_any: Vec::new(),
                        provenance: Vec::new(),
                        query: (!query.trim().is_empty()).then_some(query.clone()),
                        archive: rsi_common::types::IssueArchiveFilterV1::Active,
                        sort: Default::default(),
                        direction: PageDirectionV1::Forward,
                        cursor: None,
                        limit: ISSUE_WORKSPACE_DEFAULT_LIMIT,
                        initiative_id: None,
                    })
                    .await
                    .map(|page| IssueWorkspaceAsyncPayload::DependencyCandidates {
                        requested_issue_id: issue_id,
                        query,
                        page,
                    })
                    .map_err(async_error),
            };
            let _ = tx.send(IssueWorkspaceAsyncEvent {
                pane_id,
                project_id: Some(project_id),
                data_kind: IssueWorkspaceDataKind::DependencyCandidates,
                generation,
                request_identity,
                outcome,
            });
        });
    }

    fn request_issue_associated_session(&mut self, pane_id: PaneId, session_id: Uuid) {
        self.request_issue_associated_session_in_tab(self.active_tab, pane_id, session_id);
    }

    fn request_issue_associated_session_in_tab(
        &mut self,
        tab_index: usize,
        pane_id: PaneId,
        session_id: Uuid,
    ) {
        let Some(tab) = self.tabs.get_mut(tab_index) else {
            return;
        };
        let Some(Pane::Issues(state)) = tab.layout.find_pane_mut(pane_id) else {
            return;
        };
        let Some(project_id) = state.project_id else {
            return;
        };
        let request_identity = IssueWorkspaceRequestIdentity::AssociatedSession(session_id);
        let Some(generation) = state.begin_request(
            IssueWorkspaceDataKind::AssociatedSession,
            request_identity.clone(),
        ) else {
            return;
        };
        state
            .data_state_mut(IssueWorkspaceDataKind::AssociatedSession)
            .load_state = IssueWorkspaceLoadState::Loading;
        let socket_path = self.client.socket_path().to_path_buf();
        let tx = self.issues_tx.clone();
        tokio::spawn(async move {
            let mut client = crate::client::DaemonClient::new(socket_path);
            let outcome = match client.connect().await {
                Err(error) => Err(async_error(error)),
                Ok(()) => client
                    .get_session(session_id)
                    .await
                    .map(|session| IssueWorkspaceAsyncPayload::AssociatedSession {
                        requested_session_id: session_id,
                        session,
                    })
                    .map_err(async_error),
            };
            let _ = tx.send(IssueWorkspaceAsyncEvent {
                pane_id,
                project_id: Some(project_id),
                data_kind: IssueWorkspaceDataKind::AssociatedSession,
                generation,
                request_identity,
                outcome,
            });
        });
    }

    pub fn apply_issue_workspace_event(&mut self, event: IssueWorkspaceAsyncEvent) {
        if matches!(
            event.data_kind,
            IssueWorkspaceDataKind::Board | IssueWorkspaceDataKind::BoardMove
        ) {
            self.apply_issue_board_event(event);
            return;
        }
        let Some((tab_index, _)) = self.tabs.iter().enumerate().find(|(_, tab)| {
            matches!(
                tab.layout.find_pane(event.pane_id),
                Some(Pane::Issues(state)) if state.project_id == event.project_id
            )
        }) else {
            return;
        };
        let mut inspector_selection = None;
        let mut selected_issue_refetch = None;
        let mut refresh_kinds = Vec::new();
        let mut restart = None;
        let mut dependency_reconciliation = None;
        let mut open_fetched_session = None;
        let mut notification = None;
        let mut error_notification = false;
        {
            let Some(Pane::Issues(state)) =
                self.tabs[tab_index].layout.find_pane_mut(event.pane_id)
            else {
                return;
            };
            state.transient.in_flight.remove(&event.data_kind);
            if state.generation(event.data_kind) != event.generation {
                if let Some(identity) = state.request_identity(event.data_kind).cloned() {
                    restart = Some((event.data_kind, identity));
                }
            } else {
                let current_identity = current_request_identity(state, event.data_kind);
                let payload_identity_matches = match &event.outcome {
                    Ok(payload) => {
                        payload_matches_identity(event.data_kind, payload, &event.request_identity)
                    }
                    Err(_) => true,
                };
                if current_identity.as_ref() != Some(&event.request_identity)
                    || !payload_identity_matches
                {
                    if let Some(identity) = current_identity {
                        state
                            .transient
                            .desired_requests
                            .insert(event.data_kind, identity.clone());
                        restart = Some((event.data_kind, identity));
                    }
                } else {
                    match event.outcome {
                        Ok(payload) => {
                            let refreshed_at = now_ms();
                            let data = state.data_state_mut(event.data_kind);
                            data.error = None;
                            data.load_state = IssueWorkspaceLoadState::Fresh;
                            data.last_refresh_ms = Some(refreshed_at);
                            data.last_good_ms = Some(refreshed_at);
                            match payload {
                                IssueWorkspaceAsyncPayload::LocalPage {
                                    cursor,
                                    direction,
                                    page,
                                } => {
                                    if let Some(jump) = state.transient.pending_number_jump.take() {
                                        let found = page
                                            .rows
                                            .iter()
                                            .find(|row| row.issue.display_number == jump.number);
                                        if let Some(row) = found {
                                            state.local.selected_issue_id = Some(row.issue.id);
                                            state.local.inspector_open = true;
                                            state.focus = IssueWorkspaceFocus::Inspector;
                                        } else {
                                            state.local.filters = jump.restore_filters;
                                            state.local.saved_view = jump.restore_saved_view;
                                            reset_local_pagination(state);
                                            refresh_kinds.push(IssueWorkspaceDataKind::LocalPage);
                                            notification = Some(format!(
                                                "No Issue #{} in this project",
                                                jump.number
                                            ));
                                            error_notification = true;
                                        }
                                    }
                                    let selected_position =
                                        state.local.selected_issue_id.and_then(|id| {
                                            page.rows.iter().position(|row| row.issue.id == id)
                                        });
                                    let previous_selection = state.local.selected_issue_id;
                                    state.local.selected_row =
                                        selected_position.unwrap_or_else(|| {
                                            if cursor.is_some()
                                                || matches!(
                                                    state.local.page_anchor,
                                                    IssueWorkspacePageAnchor::End
                                                )
                                            {
                                                match direction {
                                                    PageDirectionV1::Forward => 0,
                                                    PageDirectionV1::Backward => {
                                                        page.rows.len().saturating_sub(1)
                                                    }
                                                }
                                            } else {
                                                state
                                                    .local
                                                    .selected_row
                                                    .min(page.rows.len().saturating_sub(1))
                                            }
                                        });
                                    state.local.selected_issue_id = page
                                        .rows
                                        .get(state.local.selected_row)
                                        .map(|row| row.issue.id);
                                    if previous_selection != state.local.selected_issue_id {
                                        state.local.selected_associated_session_id = None;
                                    }
                                    if state.transient.dependency_reconciliation.is_none() {
                                        inspector_selection = state.local.selected_issue_id;
                                    }
                                    state.cache_page(cursor, page.clone());
                                    state.transient.current_page = Some(page);
                                    if state.board_view() {
                                        // #5433: the board cursor owns the selection.
                                        state.local.selected_issue_id = state.local.board.issue_id;
                                        if state.transient.dependency_reconciliation.is_none() {
                                            inspector_selection = state.local.selected_issue_id;
                                        }
                                    }
                                    state.transient.page_direction = None;
                                }
                                IssueWorkspaceAsyncPayload::SelectedIssue {
                                    requested_issue_id,
                                    row,
                                } => {
                                    state.transient.selected_issue_target =
                                        Some(requested_issue_id);
                                    if let Some(row) = row {
                                        let issue = row.issue;
                                        state.transient.missing_selected_issue_id = None;
                                        state.transient.selected_issue = Some(issue.clone());
                                        if let Some(editor) = &mut state.transient.editor
                                            && editor.stale_conflict
                                            && editor_target_issue_id(editor)
                                                == Some(requested_issue_id)
                                        {
                                            let base_version = editor
                                                .base_issue
                                                .as_ref()
                                                .map(|base| base.row_version)
                                                .unwrap_or_default();
                                            if issue.row_version > base_version {
                                                editor.latest_issue = Some(issue.clone());
                                                editor.error = Some(format!(
                                                    "STALE VERSION — Base v{base_version}, Latest v{}, Draft retained; Ctrl-L reload or Ctrl-R rebase",
                                                    issue.row_version
                                                ));
                                            } else {
                                                editor.latest_issue = None;
                                                editor.error = Some(format!(
                                                    "STALE VERSION — Base v{base_version}; matching Latest is not newer yet, refetching"
                                                ));
                                                selected_issue_refetch = Some(requested_issue_id);
                                            }
                                        }
                                    } else {
                                        state.transient.missing_selected_issue_id =
                                            Some(requested_issue_id);
                                        state.transient.selected_issue = None;
                                        state.transient.blocked_by = None;
                                        state.transient.blocked_by_target = None;
                                        state.transient.blocks = None;
                                        state.transient.blocks_target = None;
                                        state.transient.events.clear();
                                        state.transient.events_target = None;
                                        state.transient.events_after_sequence = None;
                                        state.transient.events_next_after_sequence = None;
                                        state.transient.handoffs.clear();
                                        state.transient.handoffs_target = None;
                                        state.transient.handoffs_total = 0;
                                        state.transient.blocked_by_cursor = None;
                                        state.transient.blocks_cursor = None;
                                        state.local.selected_associated_session_id = None;
                                        if let Some(editor) = &mut state.transient.editor
                                            && editor_target_issue_id(editor)
                                                == Some(requested_issue_id)
                                        {
                                            editor.latest_issue = None;
                                            editor.error = Some(
                                            "LATEST UNAVAILABLE — selected Issue no longer exists; refresh Local"
                                                .to_string(),
                                        );
                                        }
                                        let data = state
                                            .data_state_mut(IssueWorkspaceDataKind::SelectedIssue);
                                        data.error = Some(
                                            "SELECTED ISSUE UNAVAILABLE — refresh Local to recover"
                                                .to_string(),
                                        );
                                        data.load_state = IssueWorkspaceLoadState::Error;
                                        data.last_good_ms = None;
                                    }
                                }
                                IssueWorkspaceAsyncPayload::Dependencies {
                                    requested_issue_id,
                                    direction,
                                    cursor,
                                    page,
                                    ..
                                } => match direction {
                                    IssueDependencyDirectionV1::BlockedBy => {
                                        state.transient.blocked_by_target =
                                            Some(requested_issue_id);
                                        state.transient.blocked_by_cursor = cursor;
                                        state.transient.blocked_by = Some(page);
                                    }
                                    IssueDependencyDirectionV1::Blocks => {
                                        state.transient.blocks_target = Some(requested_issue_id);
                                        state.transient.blocks_cursor = cursor;
                                        state.transient.blocks = Some(page);
                                    }
                                },
                                IssueWorkspaceAsyncPayload::Events {
                                    requested_issue_id,
                                    after_sequence,
                                    page,
                                } => {
                                    state.transient.events_target = Some(requested_issue_id);
                                    state.transient.events_after_sequence = after_sequence;
                                    state.transient.events_next_after_sequence =
                                        page.next_after_sequence;
                                    state.transient.events = page.events;
                                }
                                IssueWorkspaceAsyncPayload::Handoffs {
                                    requested_issue_id,
                                    page,
                                } => {
                                    state.transient.handoffs_target = Some(requested_issue_id);
                                    state.transient.handoffs_total = page.total;
                                    state.transient.handoffs = page.handoffs;
                                }
                                IssueWorkspaceAsyncPayload::DependencyCandidates {
                                    requested_issue_id,
                                    query,
                                    page,
                                } => {
                                    if let Some(editor) = &mut state.transient.editor
                                        && matches!(editor.mode, IssueEditorMode::Dependency { issue_id } if issue_id == requested_issue_id)
                                        && editor.dependency_text == query
                                    {
                                        editor.dependency_candidates = page
                                            .rows
                                            .into_iter()
                                            .filter(|row| row.issue.id != requested_issue_id)
                                            .collect();
                                        editor.dependency_selected_row =
                                            editor.dependency_selected_row.min(
                                                editor
                                                    .dependency_candidates
                                                    .len()
                                                    .saturating_sub(1),
                                            );
                                        editor.dependency_issue_id = editor
                                            .dependency_candidates
                                            .get(editor.dependency_selected_row)
                                            .map(|row| row.issue.id);
                                        editor.error = None;
                                    }
                                }
                                IssueWorkspaceAsyncPayload::AssociatedSession {
                                    requested_session_id,
                                    session,
                                } => {
                                    if session.id == requested_session_id
                                        && match state.active_tab {
                                            IssueWorkspaceTab::Local => {
                                                state.local.selected_associated_session_id
                                                    == Some(requested_session_id)
                                            }
                                        }
                                    {
                                        open_fetched_session = Some(session);
                                    }
                                }
                                IssueWorkspaceAsyncPayload::Mutation(result) => {
                                    state.local.selected_issue_id = Some(result.issue.id);
                                    state.transient.selected_issue_target = Some(result.issue.id);
                                    state.transient.missing_selected_issue_id = None;
                                    state.transient.selected_issue = Some(result.issue.clone());
                                    if state.transient.events_target != Some(result.issue.id) {
                                        state.transient.events.clear();
                                        state.transient.events_target = Some(result.issue.id);
                                    }
                                    if !state
                                        .transient
                                        .events
                                        .iter()
                                        .any(|event| event.id == result.event.id)
                                    {
                                        state.transient.events.push(result.event.clone());
                                        state.transient.events.sort_by_key(|event| event.sequence);
                                    }
                                    if let Some(page) = &mut state.transient.current_page {
                                        if let Some(row) = page
                                            .rows
                                            .iter_mut()
                                            .find(|row| row.issue.id == result.issue.id)
                                        {
                                            row.issue = result.issue.clone();
                                        }
                                    }
                                    state.transient.editor = None;
                                    state.transient.pending_mutation = None;
                                    state.transient.mutation_retry_error = None;
                                    state.transient.cancel_confirmation = None;
                                    state.transient.archive_confirmation = None;
                                    inspector_selection = Some(result.issue.id);
                                    refresh_kinds.push(IssueWorkspaceDataKind::LocalPage);
                                    if state.board_view() {
                                        refresh_kinds.push(IssueWorkspaceDataKind::Board);
                                    }
                                }
                                IssueWorkspaceAsyncPayload::DependencyMutation(_) => {
                                    let pending = state
                                        .transient
                                        .pending_mutation
                                        .as_ref()
                                        .and_then(dependency_mutation_context)
                                        .cloned();
                                    state.transient.editor = None;
                                    state.transient.pending_mutation = None;
                                    state.transient.mutation_retry_error = None;
                                    if let Some(pending) = pending {
                                        begin_dependency_reconciliation(state, &pending);
                                        dependency_reconciliation = Some(pending.origin_issue_id);
                                    }
                                }
                                // #5433: board events are applied by `apply_issue_board_event`.
                                IssueWorkspaceAsyncPayload::Board(_)
                                | IssueWorkspaceAsyncPayload::BoardMove(_) => {}
                            }
                            if let Some(selected) =
                                finish_dependency_reconciliation_kind(state, event.data_kind)
                            {
                                inspector_selection = Some(selected);
                            }
                        }
                        Err(error) => {
                            if event.data_kind == IssueWorkspaceDataKind::LocalPage {
                                state.transient.pending_number_jump = None;
                            }
                            let definitive = error.workspace.is_some();
                            let uncertain_dependency = (!definitive
                                && event.data_kind == IssueWorkspaceDataKind::Mutation)
                                .then(|| {
                                    state
                                        .transient
                                        .pending_mutation
                                        .as_ref()
                                        .and_then(dependency_mutation_context)
                                        .cloned()
                                })
                                .flatten();
                            let stale = error.workspace.as_ref().is_some_and(|data| {
                                data.code
                            == rsi_common::issue_workspace::IssueWorkspaceErrorCodeV1::StaleVersion
                            });
                            if stale {
                                inspector_selection = state.local.selected_issue_id;
                            }
                            if event.data_kind == IssueWorkspaceDataKind::Mutation
                                && let Some(editor) = &mut state.transient.editor
                            {
                                editor.submitted = false;
                                editor.error = Some(if stale {
                                    editor.stale_conflict = true;
                                    editor.latest_issue = None;
                                    "STALE VERSION — fetching matching Latest; Draft retained and save disabled"
                                .to_string()
                                } else {
                                    error.message.clone()
                                });
                            }
                            if event.data_kind == IssueWorkspaceDataKind::DependencyCandidates
                                && let Some(editor) = &mut state.transient.editor
                            {
                                editor.error =
                                    Some(format!("Candidate query failed — {}", error.message));
                            }
                            if definitive {
                                state.transient.pending_mutation = None;
                                state.transient.mutation_retry_error = None;
                                if event.data_kind == IssueWorkspaceDataKind::Mutation {
                                    state.transient.dependency_reconciliation = None;
                                }
                            } else if event.data_kind == IssueWorkspaceDataKind::Mutation {
                                state.transient.mutation_retry_error = Some(format!(
                                    "ISSUE WRITE OUTCOME UNKNOWN — authoritative readback scheduled; Ctrl-Enter retries identical request: {}",
                                    error.message
                                ));
                            }
                            if let Some(pending) = uncertain_dependency {
                                begin_dependency_reconciliation(state, &pending);
                                dependency_reconciliation = Some(pending.origin_issue_id);
                            }
                            let visible_error = if definitive
                                && event.data_kind == IssueWorkspaceDataKind::Mutation
                            {
                                visible_mutation_error(&error)
                            } else {
                                error.message.clone()
                            };
                            let data = state.data_state_mut(event.data_kind);
                            data.error = Some(visible_error.clone());
                            data.load_state = if error.access_denied {
                                IssueWorkspaceLoadState::AccessDenied
                            } else if data.last_good_ms.is_some() {
                                IssueWorkspaceLoadState::Stale
                            } else {
                                IssueWorkspaceLoadState::Error
                            };
                            if event.data_kind == IssueWorkspaceDataKind::AssociatedSession {
                                notification =
                                    Some(format!("Linked session unavailable — {}", error.message));
                            } else if definitive
                                && event.data_kind == IssueWorkspaceDataKind::Mutation
                            {
                                notification =
                                    Some(format!("ISSUE WRITE FAILED — {visible_error}"));
                                error_notification = true;
                            }
                        }
                    }
                }
            }
        }
        if let Some((kind, identity)) = restart {
            self.restart_issue_workspace_request(tab_index, event.pane_id, kind, identity);
            self.mark_dirty();
            return;
        }
        if let Some(issue_id) = dependency_reconciliation {
            self.request_issue_dependency_reconciliation_in_tab(tab_index, event.pane_id, issue_id);
        }
        if let Some(issue_id) = inspector_selection {
            if tab_index == self.active_tab {
                if let Some(Pane::Issues(state)) =
                    self.tabs[tab_index].layout.find_pane_mut(event.pane_id)
                {
                    state.transient.deferred_inspector_target = None;
                }
                self.reconcile_associated_session_selection(event.pane_id, issue_id);
                self.request_issue_inspector(event.pane_id, issue_id);
            } else if let Some(Pane::Issues(state)) =
                self.tabs[tab_index].layout.find_pane_mut(event.pane_id)
            {
                state.transient.deferred_inspector_target = Some(issue_id);
            }
        }
        if tab_index == self.active_tab
            && let Some(issue_id) = selected_issue_refetch
        {
            self.request_selected_issue(event.pane_id, issue_id);
        }
        if tab_index == self.active_tab {
            for kind in refresh_kinds {
                self.request_issue_workspace_kind(event.pane_id, kind);
            }
        }
        if let Some(session) = open_fetched_session {
            let session_id = session.id;
            self.upsert_session(session);
            self.open_session_in_current_pane(session_id);
        }
        if let Some(message) = notification {
            if error_notification {
                self.notify_error(message);
            } else {
                self.notify(message);
            }
        }
        self.mark_dirty();
    }

    fn restart_issue_workspace_request(
        &mut self,
        tab_index: usize,
        pane_id: PaneId,
        kind: IssueWorkspaceDataKind,
        identity: IssueWorkspaceRequestIdentity,
    ) {
        match identity {
            IssueWorkspaceRequestIdentity::Local(_) => self.request_issue_workspace_kind_in_tab(
                tab_index,
                pane_id,
                IssueWorkspaceDataKind::LocalPage,
            ),
            IssueWorkspaceRequestIdentity::Issue(issue_id) => {
                self.request_selected_issue_in_tab(tab_index, pane_id, issue_id)
            }
            IssueWorkspaceRequestIdentity::Dependency {
                issue_id,
                direction,
                page_direction,
                cursor,
            } => self.request_issue_dependency_page_in_tab(
                tab_index,
                pane_id,
                issue_id,
                direction,
                page_direction,
                cursor,
            ),
            IssueWorkspaceRequestIdentity::Events {
                issue_id,
                after_sequence,
            } => self.request_issue_event_page_in_tab(tab_index, pane_id, issue_id, after_sequence),
            IssueWorkspaceRequestIdentity::Handoffs { issue_id } => {
                self.request_issue_handoffs_in_tab(tab_index, pane_id, issue_id)
            }
            IssueWorkspaceRequestIdentity::DependencyCandidates { issue_id, query } => {
                self.request_issue_dependency_candidates_in_tab(tab_index, pane_id, issue_id, query)
            }
            IssueWorkspaceRequestIdentity::AssociatedSession(session_id) => {
                self.request_issue_associated_session_in_tab(tab_index, pane_id, session_id)
            }
            IssueWorkspaceRequestIdentity::Mutation(_) => {
                let mutation = match self.tabs[tab_index].layout.find_pane(pane_id) {
                    Some(Pane::Issues(state)) => state.transient.pending_mutation.clone(),
                    _ => None,
                };
                if let Some(mutation) = mutation {
                    self.queue_issue_mutation_in_tab(tab_index, pane_id, mutation);
                }
            }
            IssueWorkspaceRequestIdentity::Board(_) => {
                self.request_issue_board_in_tab(tab_index, pane_id);
            }
            // A card move is never resent on its own; the operator presses the key again.
            IssueWorkspaceRequestIdentity::BoardMove(_) => {}
        }
        let _ = kind;
    }
}

fn editor_target_issue_id(editor: &IssueEditorState) -> Option<Uuid> {
    match editor.mode {
        IssueEditorMode::Edit { issue_id, .. }
        | IssueEditorMode::Status { issue_id, .. }
        | IssueEditorMode::Dependency { issue_id } => Some(issue_id),
        IssueEditorMode::Create | IssueEditorMode::Filter => None,
    }
}

fn current_request_identity(
    state: &IssueWorkspaceState,
    kind: IssueWorkspaceDataKind,
) -> Option<IssueWorkspaceRequestIdentity> {
    match kind {
        IssueWorkspaceDataKind::LocalPage => state.project_id.map(|project_id| {
            IssueWorkspaceRequestIdentity::Local(local_request_identity(project_id, state))
        }),
        IssueWorkspaceDataKind::SelectedIssue => dependency_reconciliation_target(state, kind)
            .or(state.local.selected_issue_id)
            .map(IssueWorkspaceRequestIdentity::Issue),
        IssueWorkspaceDataKind::BlockedBy => dependency_reconciliation_target(state, kind)
            .or(state.local.selected_issue_id)
            .and_then(|issue_id| {
                (dependency_reconciliation_target(state, kind).is_some()
                    || state.transient.missing_selected_issue_id != Some(issue_id))
                .then(|| {
                state
                    .request_identity(kind)
                    .filter(|identity| {
                        matches!(identity, IssueWorkspaceRequestIdentity::Dependency { issue_id: target, direction: IssueDependencyDirectionV1::BlockedBy, .. } if *target == issue_id)
                    })
                    .cloned()
                    .unwrap_or(IssueWorkspaceRequestIdentity::Dependency {
                    issue_id,
                    direction: IssueDependencyDirectionV1::BlockedBy,
                    page_direction: PageDirectionV1::Forward,
                    cursor: None,
                })
                })
            }),
        IssueWorkspaceDataKind::Blocks => dependency_reconciliation_target(state, kind)
            .or(state.local.selected_issue_id)
            .and_then(|issue_id| {
                (dependency_reconciliation_target(state, kind).is_some()
                    || state.transient.missing_selected_issue_id != Some(issue_id))
                .then(|| {
                state
                    .request_identity(kind)
                    .filter(|identity| {
                        matches!(identity, IssueWorkspaceRequestIdentity::Dependency { issue_id: target, direction: IssueDependencyDirectionV1::Blocks, .. } if *target == issue_id)
                    })
                    .cloned()
                    .unwrap_or(IssueWorkspaceRequestIdentity::Dependency {
                    issue_id,
                    direction: IssueDependencyDirectionV1::Blocks,
                    page_direction: PageDirectionV1::Forward,
                    cursor: None,
                })
                })
            }),
        IssueWorkspaceDataKind::Events => dependency_reconciliation_target(state, kind)
            .or(state.local.selected_issue_id)
            .and_then(|issue_id| {
                (dependency_reconciliation_target(state, kind).is_some()
                    || state.transient.missing_selected_issue_id != Some(issue_id))
                .then(|| {
                state
                    .request_identity(kind)
                    .filter(|identity| {
                        matches!(identity, IssueWorkspaceRequestIdentity::Events { issue_id: target, .. } if *target == issue_id)
                    })
                    .cloned()
                    .unwrap_or(IssueWorkspaceRequestIdentity::Events {
                    issue_id,
                    after_sequence: None,
                })
                })
            }),
        IssueWorkspaceDataKind::Handoffs => state
            .local
            .selected_issue_id
            .filter(|issue_id| state.transient.missing_selected_issue_id != Some(*issue_id))
            .map(|issue_id| IssueWorkspaceRequestIdentity::Handoffs { issue_id }),
        IssueWorkspaceDataKind::DependencyCandidates => {
            state
                .transient
                .editor
                .as_ref()
                .and_then(|editor| match editor.mode {
                    IssueEditorMode::Dependency { issue_id } => {
                        Some(IssueWorkspaceRequestIdentity::DependencyCandidates {
                            issue_id,
                            query: editor.dependency_text.clone(),
                        })
                    }
                    _ => None,
                })
        }
        IssueWorkspaceDataKind::AssociatedSession => match state.active_tab {
            IssueWorkspaceTab::Local => state.local.selected_associated_session_id,
        }
        .map(IssueWorkspaceRequestIdentity::AssociatedSession),
        IssueWorkspaceDataKind::Mutation => {
            state.transient.pending_mutation.as_ref().map(|mutation| {
                IssueWorkspaceRequestIdentity::Mutation(mutation_identity(mutation))
            })
        }
        IssueWorkspaceDataKind::Board => state.project_id.map(IssueWorkspaceRequestIdentity::Board),
        IssueWorkspaceDataKind::BoardMove => state
            .transient
            .pending_board_move
            .as_ref()
            .map(|request| IssueWorkspaceRequestIdentity::BoardMove(request.idempotency_key.clone())),
    }
}

fn payload_matches_identity(
    kind: IssueWorkspaceDataKind,
    payload: &IssueWorkspaceAsyncPayload,
    identity: &IssueWorkspaceRequestIdentity,
) -> bool {
    match (payload, identity) {
        (
            IssueWorkspaceAsyncPayload::LocalPage {
                cursor, direction, ..
            },
            IssueWorkspaceRequestIdentity::Local(expected),
        ) => {
            kind == IssueWorkspaceDataKind::LocalPage
                && cursor == &expected.cursor
                && direction == &expected.direction
        }
        (IssueWorkspaceAsyncPayload::Mutation(_), IssueWorkspaceRequestIdentity::Mutation(_))
        | (
            IssueWorkspaceAsyncPayload::DependencyMutation(_),
            IssueWorkspaceRequestIdentity::Mutation(_),
        ) if kind == IssueWorkspaceDataKind::Mutation => true,
        (
            IssueWorkspaceAsyncPayload::SelectedIssue {
                requested_issue_id,
                row,
            },
            IssueWorkspaceRequestIdentity::Issue(expected),
        ) => {
            kind == IssueWorkspaceDataKind::SelectedIssue
                && requested_issue_id == expected
                && row.as_ref().is_none_or(|row| row.issue.id == *expected)
        }
        (
            IssueWorkspaceAsyncPayload::Dependencies {
                requested_issue_id,
                direction,
                page_direction,
                cursor,
                ..
            },
            IssueWorkspaceRequestIdentity::Dependency {
                issue_id,
                direction: expected_direction,
                page_direction: expected_page_direction,
                cursor: expected_cursor,
            },
        ) => {
            requested_issue_id == issue_id
                && direction == expected_direction
                && page_direction == expected_page_direction
                && cursor == expected_cursor
                && matches!(
                    (kind, direction),
                    (
                        IssueWorkspaceDataKind::BlockedBy,
                        IssueDependencyDirectionV1::BlockedBy
                    ) | (
                        IssueWorkspaceDataKind::Blocks,
                        IssueDependencyDirectionV1::Blocks
                    )
                )
        }
        (
            IssueWorkspaceAsyncPayload::Events {
                requested_issue_id,
                after_sequence,
                ..
            },
            IssueWorkspaceRequestIdentity::Events {
                issue_id,
                after_sequence: expected_after_sequence,
            },
        ) => {
            kind == IssueWorkspaceDataKind::Events
                && requested_issue_id == issue_id
                && after_sequence == expected_after_sequence
        }
        (
            IssueWorkspaceAsyncPayload::Handoffs {
                requested_issue_id, ..
            },
            IssueWorkspaceRequestIdentity::Handoffs { issue_id },
        ) => kind == IssueWorkspaceDataKind::Handoffs && requested_issue_id == issue_id,
        (
            IssueWorkspaceAsyncPayload::DependencyCandidates {
                requested_issue_id,
                query,
                ..
            },
            IssueWorkspaceRequestIdentity::DependencyCandidates {
                issue_id,
                query: expected_query,
            },
        ) => {
            kind == IssueWorkspaceDataKind::DependencyCandidates
                && requested_issue_id == issue_id
                && query == expected_query
        }
        (
            IssueWorkspaceAsyncPayload::AssociatedSession {
                requested_session_id,
                session,
            },
            IssueWorkspaceRequestIdentity::AssociatedSession(expected),
        ) => {
            kind == IssueWorkspaceDataKind::AssociatedSession
                && requested_session_id == expected
                && session.id == *expected
        }
        _ => false,
    }
}

impl App {
    pub async fn handle_issue_workspace_action(
        &mut self,
        action: crate::action_registry::ActionId,
    ) -> bool {
        use crate::action_registry::ActionId;

        let pane_id = self.active_tab().focused_pane;
        let dismissed_confirmation = if action == ActionId::Close {
            match self.active_tab_mut().layout.find_pane_mut(pane_id) {
                Some(Pane::Issues(state))
                    if state.transient.cancel_confirmation.is_some()
                        || state.transient.archive_confirmation.is_some() =>
                {
                    state.transient.cancel_confirmation = None;
                    state.transient.archive_confirmation = None;
                    true
                }
                _ => false,
            }
        } else {
            false
        };
        if dismissed_confirmation {
            self.mark_dirty();
            return true;
        }
        if action == ActionId::Close {
            let retry_frozen = matches!(
                self.active_tab().layout.find_pane(pane_id),
                Some(Pane::Issues(state))
                    if state.transient.editor.is_some()
                        && state.transient.pending_mutation.is_some()
            );
            if retry_frozen {
                self.set_issue_editor_error(
                    pane_id,
                    "RETRY ENVELOPE FROZEN — Ctrl-Enter retries identical content; form cannot close",
                );
                return true;
            }
        }
        if let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id) {
            if action != ActionId::IssueReloadLatest
                && let Some(editor) = &mut state.transient.editor
            {
                editor.discard_armed = false;
            }
            if action != ActionId::IssueCancel {
                state.transient.cancel_confirmation = None;
            }
            if action != ActionId::IssueConfirmArchive {
                state.transient.archive_confirmation = None;
            }
            if !matches!(action, ActionId::IssueCopyUuid | ActionId::IssueCopyNumber) {
                state.transient.pending_yank = false;
            }
            if action != ActionId::IssueJumpStart {
                state.transient.pending_jump = false;
            }
        }
        match action {
            ActionId::MoveDown => self.move_issue_selection(pane_id, 1),
            ActionId::MoveUp => self.move_issue_selection(pane_id, -1),
            ActionId::IssueRefresh => {
                let inspector_issue = match self.active_tab().layout.find_pane(pane_id) {
                    Some(Pane::Issues(state))
                        if state.active_tab == IssueWorkspaceTab::Local
                            && state.local.inspector_open =>
                    {
                        state.local.selected_issue_id
                    }
                    _ => None,
                };
                self.request_issue_workspace_active(pane_id, false);
                if let Some(issue_id) = inspector_issue {
                    self.request_issue_inspector(pane_id, issue_id);
                }
            }
            ActionId::IssueSelectFormValue => self.select_issue_editor_value(pane_id),
            ActionId::IssueRetryMutation => {
                let pending = match self.active_tab().layout.find_pane(pane_id) {
                    Some(Pane::Issues(state)) => state.transient.pending_mutation.clone(),
                    _ => None,
                };
                if let Some(pending) = pending {
                    self.queue_issue_mutation(pane_id, pending);
                }
            }
            ActionId::IssueInspectorNextSection => {
                if let Some(Pane::Issues(state)) =
                    self.active_tab_mut().layout.find_pane_mut(pane_id)
                {
                    state.local.inspector_section = match state.local.inspector_section {
                        crate::types::IssueInspectorSection::BlockedBy => {
                            crate::types::IssueInspectorSection::Blocks
                        }
                        crate::types::IssueInspectorSection::Blocks => {
                            crate::types::IssueInspectorSection::Events
                        }
                        crate::types::IssueInspectorSection::Events => {
                            crate::types::IssueInspectorSection::BlockedBy
                        }
                    };
                }
            }
            ActionId::IssueInspectorPreviousPage => {
                self.navigate_issue_inspector_page(pane_id, false)
            }
            ActionId::IssueInspectorNextPage => self.navigate_issue_inspector_page(pane_id, true),
            ActionId::IssueOpenSession => {
                let (tab, associated_session_id, local_inspector_open, focus) =
                    match self.active_tab().layout.find_pane(pane_id) {
                        Some(Pane::Issues(state)) => (
                            state.active_tab,
                            state.local.selected_associated_session_id,
                            state.local.inspector_open,
                            state.focus,
                        ),
                        _ => return false,
                    };
                if tab == IssueWorkspaceTab::Local {
                    if local_inspector_open && focus == IssueWorkspaceFocus::Inspector {
                        if let Some(session_id) = associated_session_id {
                            if self.sessions.contains_key(&session_id) {
                                self.open_session_in_current_pane(session_id);
                            } else {
                                self.request_issue_associated_session(pane_id, session_id);
                            }
                        } else {
                            if let Some(Pane::Issues(state)) =
                                self.active_tab_mut().layout.find_pane_mut(pane_id)
                            {
                                state.focus = IssueWorkspaceFocus::Table;
                            }
                        }
                    } else if matches!(
                        self.active_tab().layout.find_pane(pane_id),
                        Some(Pane::Issues(state)) if state.board_view()
                    ) {
                        self.open_issue_board_inspector(pane_id);
                    } else {
                        let issue_id = match self.active_tab().layout.find_pane(pane_id) {
                            Some(Pane::Issues(state)) => state.local.selected_issue_id,
                            _ => None,
                        };
                        if let Some(Pane::Issues(state)) =
                            self.active_tab_mut().layout.find_pane_mut(pane_id)
                        {
                            state.local.inspector_open = true;
                            state.focus = IssueWorkspaceFocus::Inspector;
                        }
                        if let Some(issue_id) = issue_id {
                            self.reconcile_associated_session_selection(pane_id, issue_id);
                        }
                    }
                }
            }
            ActionId::IssueBoardToggle => self.toggle_issue_board(pane_id),
            ActionId::IssueBoardColumnLeft => self.navigate_issue_board_cursor(pane_id, -1, 0),
            ActionId::IssueBoardColumnRight => self.navigate_issue_board_cursor(pane_id, 1, 0),
            ActionId::IssueBoardMoveLeft => {
                self.move_issue_board_card(pane_id, crate::types::IssueBoardCardMove::Left)
            }
            ActionId::IssueBoardMoveRight => {
                self.move_issue_board_card(pane_id, crate::types::IssueBoardCardMove::Right)
            }
            ActionId::IssueBoardMoveUp => {
                self.move_issue_board_card(pane_id, crate::types::IssueBoardCardMove::Up)
            }
            ActionId::IssueBoardMoveDown => {
                self.move_issue_board_card(pane_id, crate::types::IssueBoardCardMove::Down)
            }
            ActionId::IssueBoardDone => {
                self.move_issue_board_card(pane_id, crate::types::IssueBoardCardMove::Done)
            }
            ActionId::IssueBoardLanes => self.cycle_issue_board_lane(pane_id),
            ActionId::IssueBoardWipLimit => self.cycle_issue_board_wip(pane_id),
            ActionId::IssueNew => self.open_issue_create_editor(pane_id),
            ActionId::IssueEdit => self.open_issue_edit_editor(pane_id, 0),
            ActionId::IssueStatus => self.open_issue_status_editor(pane_id),
            ActionId::IssueReopen => self.open_issue_reopen_editor(pane_id),
            ActionId::IssuePriority => self.open_issue_edit_editor(pane_id, 2),
            ActionId::IssueAssignee => self.open_issue_edit_editor(pane_id, 3),
            ActionId::IssueLabels => self.open_issue_edit_editor(pane_id, 4),
            ActionId::IssueDependencies => self.open_issue_dependency_editor(pane_id),
            ActionId::IssueReloadLatest => self.reload_issue_editor(pane_id),
            ActionId::IssueRebaseDraft => self.rebase_issue_editor(pane_id),
            ActionId::IssueArmCancel => self.arm_issue_cancel(pane_id),
            ActionId::IssueCancel => self.submit_issue_cancel(pane_id),
            ActionId::IssueArchive => self.arm_issue_archive(pane_id),
            ActionId::IssueConfirmArchive => self.submit_archive_confirmation(pane_id),
            ActionId::IssueRestore => self.submit_restore(pane_id),
            ActionId::IssueYankArm => {
                if let Some(Pane::Issues(state)) =
                    self.active_tab_mut().layout.find_pane_mut(pane_id)
                {
                    state.transient.pending_yank = true;
                    state.transient.cancel_confirmation = None;
                }
            }
            ActionId::IssueCopyUuid => self.copy_selected_issue(pane_id, false),
            ActionId::IssueCopyNumber => self.copy_selected_issue(pane_id, true),
            ActionId::IssueSearch => self.open_issue_filter_editor(pane_id, 1),
            ActionId::IssueGoToNumber => self.open_issue_goto_editor(pane_id),
            ActionId::IssueOperatorFilter => {
                if let Some(Pane::Issues(state)) =
                    self.active_tab_mut().layout.find_pane_mut(pane_id)
                {
                    state.local.filters.toggle_operator_only();
                    state.local.saved_view = None;
                    reset_local_pagination(state);
                }
                self.request_issue_workspace_active(pane_id, false);
            }
            ActionId::IssueDetailNext => self.move_issue_detail_cursor(pane_id, 1),
            ActionId::IssueDetailPrevious => self.move_issue_detail_cursor(pane_id, -1),
            ActionId::IssueDetailActivate => self.activate_issue_detail_item(pane_id),
            ActionId::IssueDetailBack => self.issue_detail_back(pane_id),
            ActionId::IssueFilter => self.open_issue_filter_editor(pane_id, 0),
            ActionId::IssueSort => {
                if let Some(Pane::Issues(state)) =
                    self.active_tab_mut().layout.find_pane_mut(pane_id)
                {
                    state.local.filters.sort = match state.local.filters.sort {
                        rsi_common::issue_workspace::IssueWorkspaceSortV1::UpdatedDesc => {
                            rsi_common::issue_workspace::IssueWorkspaceSortV1::DisplayNumberAsc
                        }
                        rsi_common::issue_workspace::IssueWorkspaceSortV1::DisplayNumberAsc => {
                            rsi_common::issue_workspace::IssueWorkspaceSortV1::PriorityAsc
                        }
                        rsi_common::issue_workspace::IssueWorkspaceSortV1::PriorityAsc => {
                            rsi_common::issue_workspace::IssueWorkspaceSortV1::UpdatedDesc
                        }
                    };
                    state.local.saved_view = None;
                    reset_local_pagination(state);
                }
                self.request_issue_workspace_active(pane_id, false);
            }
            ActionId::IssueJumpArm => {
                if let Some(Pane::Issues(state)) =
                    self.active_tab_mut().layout.find_pane_mut(pane_id)
                {
                    state.transient.pending_jump = true;
                    state.transient.pending_yank = false;
                    state.transient.cancel_confirmation = None;
                }
            }
            ActionId::IssueJumpStart => {
                if let Some(Pane::Issues(state)) =
                    self.active_tab_mut().layout.find_pane_mut(pane_id)
                {
                    state.local.page_anchor = IssueWorkspacePageAnchor::Start;
                    state.local.selected_row = 0;
                    state.transient.page_direction = Some(PageDirectionV1::Forward);
                    state.transient.pending_jump = false;
                }
                self.request_issue_workspace_active(pane_id, false);
            }
            ActionId::IssueJumpEnd => {
                if let Some(Pane::Issues(state)) =
                    self.active_tab_mut().layout.find_pane_mut(pane_id)
                {
                    state.local.page_anchor = IssueWorkspacePageAnchor::End;
                    state.local.selected_row = usize::MAX;
                    state.transient.page_direction = Some(PageDirectionV1::Backward);
                    state.transient.pending_jump = false;
                }
                self.request_issue_workspace_active(pane_id, false);
            }
            ActionId::Close => {
                let inspector_open = match self.active_tab().layout.find_pane(pane_id) {
                    Some(Pane::Issues(state)) => match state.active_tab {
                        IssueWorkspaceTab::Local => state.local.inspector_open,
                    },
                    _ => false,
                };
                if inspector_open {
                    if let Some(Pane::Issues(state)) =
                        self.active_tab_mut().layout.find_pane_mut(pane_id)
                    {
                        match state.active_tab {
                            IssueWorkspaceTab::Local => state.local.inspector_open = false,
                        }
                        state.focus = IssueWorkspaceFocus::Table;
                        state.transient.cancel_confirmation = None;
                        state.transient.archive_confirmation = None;
                    }
                } else {
                    self.restore_pre_issues_pane();
                }
            }
            _ => return false,
        }
        self.mark_dirty();
        true
    }

    /// Edit the focused text field of the Issue editor through its vim (or
    /// Standard) text surface (#3421). Returns whether the key was taken; Tab,
    /// Up/Down with no modifier in the choice forms, Enter in a one-line
    /// field, a frozen retry, Esc at rest in normal mode and non-text fields
    /// keep the form's handling. An Up or Down that carries a modifier stays
    /// with the text field of a choice form and never reaches the form's own
    /// Up/Down, which would mark the form dirty and reload the field (#1380).
    fn issue_editor_text_key(&mut self, pane_id: PaneId, key: crossterm::event::KeyEvent) -> bool {
        use crate::form_text::TextKey;
        use crossterm::event::{KeyCode, KeyModifiers};

        let standard = self.standard_editing();
        let mut refresh = None;
        let mut message = None;
        let taken = 'edit: {
            let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id)
            else {
                break 'edit false;
            };
            if state.transient.pending_mutation.is_some() {
                break 'edit false;
            }
            let Some(editor) = state.transient.editor.as_mut() else {
                break 'edit false;
            };
            let Some(spec) = editor.text_field_spec() else {
                break 'edit false;
            };
            let free_form = matches!(
                editor.mode,
                IssueEditorMode::Create | IssueEditorMode::Edit { .. }
            );
            // The engine's open `/` `:` line takes every key (#6673).
            let line_open = editor.text.cmdline_open();
            let modified_arrow = !free_form
                && matches!(key.code, KeyCode::Up | KeyCode::Down)
                && key.modifiers != KeyModifiers::NONE;
            match key.code {
                _ if line_open => {}
                KeyCode::Tab | KeyCode::BackTab => break 'edit false,
                KeyCode::Up | KeyCode::Down
                    if !free_form && key.modifiers == KeyModifiers::NONE =>
                {
                    break 'edit false;
                }
                // Enter keeps its meaning (apply a filter, pick a candidate)
                // in a one-line field; the body takes it as a new line.
                KeyCode::Enter if key.modifiers == KeyModifiers::NONE && !spec.multiline => {
                    break 'edit false;
                }
                KeyCode::Char('r')
                    if key.modifiers == KeyModifiers::CONTROL && editor.stale_conflict =>
                {
                    break 'edit false;
                }
                _ => {}
            }
            editor.sync_text(standard);
            if key.code == KeyCode::Esc && !editor.text.consumes_esc(standard) {
                break 'edit false;
            }
            let outcome = editor.text.handle_key(key, spec, standard);
            message = editor.text.take_engine_message();
            match outcome {
                TextKey::Ignored => break 'edit modified_arrow,
                TextKey::Moved => {}
                TextKey::Refused => {
                    editor.error = Some(crate::form_text::title_limit_hint());
                }
                TextKey::Edited => {
                    if let Some(text) = editor.text.content() {
                        *editor_field_mut(editor) = text;
                    }
                    sync_editor_derived(editor);
                    editor.dirty = true;
                    editor.discard_armed = false;
                    editor.error = None;
                    if matches!(editor.mode, IssueEditorMode::Dependency { .. })
                        && editor.active_field == 1
                    {
                        refresh = editor_target_issue_id(editor)
                            .map(|issue_id| (issue_id, editor.dependency_text.clone()));
                    }
                }
            }
            true
        };
        self.notify_engine_message(message);
        if let Some((issue_id, query)) = refresh {
            self.request_issue_dependency_candidates(pane_id, issue_id, query);
        }
        taken
    }

    /// Paste into the focused Issue editor text field (#3421). A one-line field
    /// takes newlines as spaces; the title takes only what fits under its limit
    /// and says so. Returns whether the editor took the paste.
    pub fn paste_into_issue_editor(&mut self, text: &str) -> bool {
        use crate::form_text::TextKey;

        let pane_id = self.active_tab().focused_pane;
        let standard = self.standard_editing();
        let mut refresh = None;
        let taken = 'paste: {
            let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id)
            else {
                break 'paste false;
            };
            let frozen = state.transient.pending_mutation.is_some();
            let Some(editor) = state.transient.editor.as_mut() else {
                break 'paste false;
            };
            let Some(spec) = editor.text_field_spec() else {
                break 'paste false;
            };
            if frozen {
                break 'paste true;
            }
            editor.sync_text(standard);
            let (result, cut) = editor.text.paste(text, spec);
            if result == TextKey::Edited {
                if let Some(content) = editor.text.content() {
                    *editor_field_mut(editor) = content;
                }
                sync_editor_derived(editor);
                editor.dirty = true;
                editor.discard_armed = false;
                editor.error = None;
                if matches!(editor.mode, IssueEditorMode::Dependency { .. })
                    && editor.active_field == 1
                {
                    refresh = editor_target_issue_id(editor)
                        .map(|issue_id| (issue_id, editor.dependency_text.clone()));
                }
            }
            if cut {
                editor.error = Some(crate::form_text::title_limit_hint());
            }
            true
        };
        if taken {
            self.mark_dirty();
        }
        if let Some((issue_id, query)) = refresh {
            self.request_issue_dependency_candidates(pane_id, issue_id, query);
        }
        taken
    }

    /// Whether the Issue editor's focused text field holds a Standard selection.
    #[must_use]
    pub fn issue_editor_has_selection(&self) -> bool {
        matches!(
            self.focused_pane(),
            Some(Pane::Issues(state))
                if state.transient.editor.as_ref().is_some_and(|editor| editor.text.has_selection())
        )
    }

    /// Whether the focused Issues pane has its editor open (a text field the
    /// Standard chords must reach before the global table).
    #[must_use]
    pub fn issue_editor_open(&self) -> bool {
        matches!(
            self.focused_pane(),
            Some(Pane::Issues(state)) if state.transient.editor.is_some()
        )
    }

    /// Whether `key` is a `Shift-Up` or `Shift-Down` that the focused Issue
    /// editor's text field takes in Standard editing (the caller checks the
    /// mode): the focused field is a text field and no mutation is pending.
    /// The key then passes the global table, where it is the transcript
    /// event selection. A Create or Edit field extends its selection by a
    /// line; a Filter or Dependency text field takes the key too, and its
    /// form's own Up/Down are the arrows with no modifier only (#1380).
    #[must_use]
    pub fn issue_editor_text_takes_shift_up_down(&self, key: crossterm::event::KeyEvent) -> bool {
        use crossterm::event::{KeyCode, KeyModifiers};

        if key.modifiers != KeyModifiers::SHIFT || !matches!(key.code, KeyCode::Up | KeyCode::Down)
        {
            return false;
        }
        let Some(Pane::Issues(state)) = self.focused_pane() else {
            return false;
        };
        if state.transient.pending_mutation.is_some() {
            return false;
        }
        state
            .transient
            .editor
            .as_ref()
            .is_some_and(|editor| editor.text_field_spec().is_some())
    }

    /// The focused Issue editor's text field has its
    /// vim engine's `/` `?` `:` line open (#6673).
    #[must_use]
    pub fn issue_editor_cmdline_open(&self) -> bool {
        matches!(
            self.focused_pane(),
            Some(Pane::Issues(state))
                if state.transient.editor.as_ref().is_some_and(|e| e.text.cmdline_open())
        )
    }

    /// Load the focused Issue editor's text surface for its focused field, as
    /// the drawing does, so the key path judges the field by the mode it is
    /// drawn in before it reads the global key table (#1380).
    pub fn sync_focused_issue_editor_text(&mut self) {
        let standard = self.standard_editing();
        let Some(Pane::Issues(state)) = self.focused_pane_mut() else {
            return;
        };
        let Some(editor) = state.transient.editor.as_mut() else {
            return;
        };
        editor.sync_text(standard);
    }

    /// Whether the focused Issue editor's text field owns the editing chords
    /// (`CTRL-H`, `CTRL-O`, `CTRL-I`, `Ctrl-Left`, `Ctrl-Right`, `Shift-Up`,
    /// `Shift-Down`), so the global key table leaves them to it. The rule is
    /// [`IssueEditorState::text_field_owns_editing_chords`]; the text is not
    /// synced here ([`Self::sync_focused_issue_editor_text`] runs first on
    /// the key path) (#1380).
    #[must_use]
    pub fn issue_editor_text_owns_editing_chords(&self) -> bool {
        let Some(Pane::Issues(state)) = self.focused_pane() else {
            return false;
        };
        let Some(editor) = state.transient.editor.as_ref() else {
            return false;
        };
        editor.text_field_owns_editing_chords(
            state.transient.pending_mutation.is_some(),
            self.standard_editing(),
        )
    }

    /// Whether the editor takes `Ctrl-L` on a draft that is not stale and
    /// does nothing with it: `true` while the text field owns the editing
    /// chords. The global table leaves the key alone then, and without this
    /// it would reach the registry, whose `Ctrl-L` (reload latest) is for a
    /// stale draft only and answers any other with a notice. The text is
    /// synced first, as for the help key (#1380).
    fn issue_editor_text_takes_ctrl_l_as_nothing(&mut self) -> bool {
        self.sync_focused_issue_editor_text();
        self.issue_editor_text_owns_editing_chords()
    }

    /// Whether a help key (`?`) opens contextual help from the Issue editor
    /// of `pane_id`, as opposed to going to its focused text field. The rule
    /// is [`IssueEditorState::help_key_opens_help`], the one the hint row
    /// draws its `? help` pointer by. The text is synced first, as the
    /// drawing syncs it, so a field no key has reached yet is judged by the
    /// mode it is drawn in (#1380).
    fn issue_editor_help_key_opens_help(&mut self, pane_id: PaneId) -> bool {
        let standard = self.standard_editing();
        let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id) else {
            return true;
        };
        let mutation_pending = state.transient.pending_mutation.is_some();
        let Some(editor) = state.transient.editor.as_mut() else {
            return true;
        };
        editor.sync_text(standard);
        editor.help_key_opens_help(mutation_pending, standard)
    }

    pub async fn handle_issue_workspace_editor_key(
        &mut self,
        key: crossterm::event::KeyEvent,
    ) -> bool {
        use crossterm::event::{KeyCode, KeyModifiers};

        let pane_id = self.active_tab().focused_pane;
        let is_editor = matches!(
            self.active_tab().layout.find_pane(pane_id),
            Some(Pane::Issues(state)) if state.transient.editor.is_some()
        );
        if !is_editor {
            return false;
        }
        // The text field's open `/` `:` line takes every key ahead of the
        // editor's `?`, Ctrl chords, Tab and Enter (#6673).
        if self.issue_editor_cmdline_open() && self.issue_editor_text_key(pane_id, key) {
            self.mark_dirty();
            return true;
        }
        if crate::overlay::launch_settings::is_help_key(key)
            && self.issue_editor_help_key_opens_help(pane_id)
        {
            if let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id)
                && let Some(editor) = &mut state.transient.editor
            {
                clear_editor_discard_arm(editor);
            }
            return false;
        }
        // Ctrl-R is redo in the text field; it rebases a stale draft only then.
        let stale_draft = matches!(
            self.active_tab().layout.find_pane(pane_id),
            Some(Pane::Issues(state))
                if state.transient.editor.as_ref().is_some_and(|editor| editor.stale_conflict)
        );
        let ctrl_l = key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('l');
        if ctrl_l && !stale_draft {
            return self.issue_editor_text_takes_ctrl_l_as_nothing();
        }
        if key.modifiers == KeyModifiers::CONTROL
            && (key.code == KeyCode::Char('l') || (key.code == KeyCode::Char('r') && stale_draft))
        {
            return false;
        }
        if key.code != KeyCode::Esc
            && let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id)
            && let Some(editor) = &mut state.transient.editor
        {
            clear_editor_discard_arm(editor);
        }
        let retry_pending = match self.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state.transient.pending_mutation.clone(),
            _ => None,
        };
        if key.code == KeyCode::Enter && key.modifiers.contains(KeyModifiers::CONTROL) {
            let stale_conflict = matches!(
                self.active_tab().layout.find_pane(pane_id),
                Some(Pane::Issues(state))
                    if state.transient.editor.as_ref().is_some_and(|editor| editor.stale_conflict)
            );
            if stale_conflict {
                self.set_issue_editor_error(
                    pane_id,
                    "SAVE DISABLED — choose Ctrl-L Reload latest or Ctrl-R Rebase draft",
                );
                return true;
            }
            if let Some(pending) = retry_pending {
                self.queue_issue_mutation(pane_id, pending);
            } else {
                self.submit_issue_editor(pane_id, false);
            }
            return true;
        }
        if key.code == KeyCode::Char('d') && key.modifiers.contains(KeyModifiers::CONTROL) {
            if let Some(pending) = retry_pending {
                self.queue_issue_mutation(pane_id, pending);
            } else {
                self.submit_issue_editor(pane_id, true);
            }
            return true;
        }
        if self.issue_editor_text_key(pane_id, key) {
            self.mark_dirty();
            return true;
        }
        if key.code == KeyCode::Enter && key.modifiers == KeyModifiers::NONE {
            return false;
        }
        let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id) else {
            return false;
        };
        let retry_frozen = state.transient.pending_mutation.is_some();
        let Some(editor) = &mut state.transient.editor else {
            return false;
        };
        if !matches!(key.code, KeyCode::Esc) {
            clear_editor_discard_arm(editor);
        }
        if retry_frozen {
            editor.error = Some(
                "RETRY ENVELOPE FROZEN — Ctrl-Enter retries identical content; form cannot close"
                    .to_string(),
            );
            return true;
        }
        match key.code {
            KeyCode::Esc => {
                if editor.dirty && !editor.discard_armed {
                    editor.discard_armed = true;
                    editor.error = Some("UNSAVED CHANGES — Esc again to discard".to_string());
                } else {
                    state.transient.editor = None;
                }
            }
            KeyCode::Tab => {
                sync_editor_derived(editor);
                editor.active_field = (editor.active_field + 1) % editor_field_count(editor);
                load_editor_scratch(editor);
                editor.discard_armed = false;
            }
            KeyCode::BackTab => {
                sync_editor_derived(editor);
                let count = editor_field_count(editor);
                editor.active_field = (editor.active_field + count - 1) % count;
                load_editor_scratch(editor);
                editor.discard_armed = false;
            }
            KeyCode::Up | KeyCode::Down if matches!(editor.mode, IssueEditorMode::Filter) => {
                cycle_filter_choice(editor, key.code == KeyCode::Down);
                editor.dirty = true;
                load_editor_scratch(editor);
            }
            KeyCode::Up | KeyCode::Down
                if matches!(editor.mode, IssueEditorMode::Dependency { .. }) =>
            {
                if editor.active_field == 0 {
                    editor.dependency_direction = match editor.dependency_direction {
                        IssueDependencyDirectionV1::BlockedBy => IssueDependencyDirectionV1::Blocks,
                        IssueDependencyDirectionV1::Blocks => IssueDependencyDirectionV1::BlockedBy,
                    };
                } else if editor.active_field == 2 && !editor.dependency_candidates.is_empty() {
                    editor.dependency_selected_row = if key.code == KeyCode::Down {
                        (editor.dependency_selected_row + 1)
                            .min(editor.dependency_candidates.len() - 1)
                    } else {
                        editor.dependency_selected_row.saturating_sub(1)
                    };
                    editor.dependency_issue_id = editor
                        .dependency_candidates
                        .get(editor.dependency_selected_row)
                        .map(|row| row.issue.id);
                }
                editor.dirty = true;
            }
            KeyCode::Up | KeyCode::Down
                if matches!(editor.mode, IssueEditorMode::Status { .. }) =>
            {
                editor.status = Some(
                    if editor
                        .base_issue
                        .as_ref()
                        .is_some_and(issue_is_terminal_unarchived)
                    {
                        IssueStatus::Open
                    } else {
                        cycle_status(
                            editor.status.unwrap_or(IssueStatus::Open),
                            key.code == KeyCode::Down,
                        )
                    },
                );
                editor.dirty = true;
                editor.discard_armed = false;
            }
            KeyCode::Backspace => {
                if editor_accepts_text(editor) {
                    editor_field_mut(editor).pop();
                    sync_editor_derived(editor);
                    editor.dirty = true;
                    editor.discard_armed = false;
                }
            }
            KeyCode::Char(character)
                if key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT =>
            {
                if editor_accepts_text(editor) {
                    editor_field_mut(editor).push(character);
                    sync_editor_derived(editor);
                    editor.dirty = true;
                    editor.discard_armed = false;
                    editor.error = None;
                }
            }
            _ => return false,
        }
        let candidate_refresh = state.transient.editor.as_ref().and_then(|editor| {
            if matches!(editor.mode, IssueEditorMode::Dependency { .. })
                && editor.active_field == 1
                && matches!(key.code, KeyCode::Char(_) | KeyCode::Backspace)
            {
                editor_target_issue_id(editor)
                    .map(|issue_id| (issue_id, editor.dependency_text.clone()))
            } else {
                None
            }
        });
        self.mark_dirty();
        if let Some((issue_id, query)) = candidate_refresh {
            self.request_issue_dependency_candidates(pane_id, issue_id, query);
        }
        true
    }

    fn move_issue_selection(&mut self, pane_id: PaneId, delta: isize) {
        let inspector_issue = match self.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state))
                if state.active_tab == IssueWorkspaceTab::Local
                    && state.local.inspector_open
                    && state.focus == IssueWorkspaceFocus::Inspector =>
            {
                state.local.selected_issue_id
            }
            _ => None,
        };
        if let Some(issue_id) = inspector_issue {
            let sessions = associated_session_ids(self, issue_id);
            if let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id) {
                state.local.inspector_scroll_offset = if delta > 0 {
                    state.local.inspector_scroll_offset.saturating_add(1)
                } else {
                    state.local.inspector_scroll_offset.saturating_sub(1)
                };
                if !sessions.is_empty() {
                    let current = state
                        .local
                        .selected_associated_session_id
                        .and_then(|id| sessions.iter().position(|candidate| *candidate == id))
                        .unwrap_or_default();
                    let next = if delta > 0 {
                        (current + 1).min(sessions.len() - 1)
                    } else {
                        current.saturating_sub(1)
                    };
                    state.local.selected_associated_session_id = Some(sessions[next]);
                }
            }
            return;
        }
        if matches!(
            self.active_tab().layout.find_pane(pane_id),
            Some(Pane::Issues(state)) if state.board_view()
        ) {
            self.navigate_issue_board_cursor(pane_id, 0, delta);
            return;
        }
        let mut selected = None;
        let mut adjacent_page = false;
        if let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id) {
            state.transient.cancel_confirmation = None;
            state.transient.archive_confirmation = None;
            state.transient.pending_yank = false;
            state.transient.pending_jump = false;
            match state.active_tab {
                IssueWorkspaceTab::Local => {
                    if let Some(page) = &state.transient.current_page {
                        let len = page.rows.len();
                        if len > 0 {
                            if delta > 0
                                && state.local.selected_row + 1 >= len
                                && let Some(cursor) = page.next_cursor.clone()
                            {
                                state.local.page_anchor = IssueWorkspacePageAnchor::Cursor(cursor);
                                state.transient.page_direction = Some(PageDirectionV1::Forward);
                                adjacent_page = true;
                            } else if delta < 0
                                && state.local.selected_row == 0
                                && let Some(cursor) = page.previous_cursor.clone()
                            {
                                state.local.page_anchor = IssueWorkspacePageAnchor::Cursor(cursor);
                                state.transient.page_direction = Some(PageDirectionV1::Backward);
                                adjacent_page = true;
                            }
                            state.local.selected_row = if delta > 0 {
                                (state.local.selected_row + 1).min(len - 1)
                            } else {
                                state.local.selected_row.saturating_sub(1)
                            };
                            selected = page
                                .rows
                                .get(state.local.selected_row)
                                .map(|row| row.issue.id);
                            state.local.selected_issue_id = selected;
                            state.local.selected_associated_session_id = None;
                        }
                    }
                }
            }
        }
        if let Some(issue_id) = selected {
            self.request_issue_inspector(pane_id, issue_id);
        }
        if adjacent_page {
            self.request_issue_workspace_active(pane_id, false);
        }
    }

    pub(super) fn reconcile_associated_session_selection(
        &mut self,
        pane_id: PaneId,
        issue_id: Uuid,
    ) {
        let sessions = associated_session_ids(self, issue_id);
        if let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id) {
            let retained = state
                .local
                .selected_associated_session_id
                .filter(|selected| sessions.contains(selected));
            state.local.selected_associated_session_id =
                retained.or_else(|| sessions.first().copied());
        }
    }

    fn select_issue_editor_value(&mut self, pane_id: PaneId) {
        // Enter in the search field applies it, so `/` then a number then Enter
        // lands on the Issue (#2381).
        let search_field = match self.active_tab_mut().layout.find_pane_mut(pane_id) {
            Some(Pane::Issues(state)) => match &mut state.transient.editor {
                Some(editor)
                    if matches!(editor.mode, IssueEditorMode::Filter)
                        && editor.active_field == 1 =>
                {
                    sync_editor_derived(editor);
                    true
                }
                _ => false,
            },
            _ => false,
        };
        if search_field {
            self.submit_issue_editor(pane_id, false);
            return;
        }
        let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id) else {
            return;
        };
        let Some(editor) = &mut state.transient.editor else {
            return;
        };
        editor.discard_armed = false;
        editor.error = match editor.mode {
            IssueEditorMode::Filter => match editor.active_field {
                0 => Some(format!(
                    "Selected saved view: {}",
                    editor
                        .filter_saved_view
                        .map(saved_view_label)
                        .unwrap_or("Custom")
                )),
                4 => editor.filter_draft.as_ref().map(|filters| {
                    format!(
                        "Selected readiness: {}",
                        readiness_filter_label(filters.readiness)
                    )
                }),
                8 => editor
                    .filter_draft
                    .as_ref()
                    .map(|filters| format!("Selected archive view: {:?}", filters.archive)),
                _ => None,
            },
            IssueEditorMode::Status { .. } => editor
                .status
                .map(|status| format!("Selected status: {}", status.as_str())),
            IssueEditorMode::Dependency { .. } if editor.active_field == 0 => Some(format!(
                "Selected dependency direction: {:?}",
                editor.dependency_direction
            )),
            IssueEditorMode::Dependency { .. } if editor.active_field == 2 => editor
                .dependency_candidates
                .get(editor.dependency_selected_row)
                .map(|row| {
                    editor.dependency_issue_id = Some(row.issue.id);
                    format!(
                        "Selected dependency: #{} {} ({})",
                        row.issue.display_number, row.issue.title, row.issue.id
                    )
                }),
            IssueEditorMode::Create
            | IssueEditorMode::Edit { .. }
            | IssueEditorMode::Dependency { .. } => None,
        };
    }

    fn navigate_issue_inspector_page(&mut self, pane_id: PaneId, forward: bool) {
        let request = match self.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state))
                if state.active_tab == IssueWorkspaceTab::Local
                    && state.local.inspector_open
                    && state.focus == IssueWorkspaceFocus::Inspector =>
            {
                let issue_id = state.local.selected_issue_id;
                issue_id.and_then(|issue_id| match state.local.inspector_section {
                    crate::types::IssueInspectorSection::BlockedBy => {
                        let cursor = (state.transient.blocked_by_target == Some(issue_id))
                            .then(|| state.transient.blocked_by.as_ref())
                            .flatten()
                            .and_then(|page| {
                                if forward {
                                    page.next_cursor.clone()
                                } else {
                                    page.previous_cursor.clone()
                                }
                            });
                        cursor.map(|cursor| {
                            (
                                issue_id,
                                Some(IssueDependencyDirectionV1::BlockedBy),
                                Some(cursor),
                                None,
                            )
                        })
                    }
                    crate::types::IssueInspectorSection::Blocks => {
                        let cursor = (state.transient.blocks_target == Some(issue_id))
                            .then(|| state.transient.blocks.as_ref())
                            .flatten()
                            .and_then(|page| {
                                if forward {
                                    page.next_cursor.clone()
                                } else {
                                    page.previous_cursor.clone()
                                }
                            });
                        cursor.map(|cursor| {
                            (
                                issue_id,
                                Some(IssueDependencyDirectionV1::Blocks),
                                Some(cursor),
                                None,
                            )
                        })
                    }
                    crate::types::IssueInspectorSection::Events
                        if state.transient.events_target == Some(issue_id) && forward =>
                    {
                        state
                            .transient
                            .events_next_after_sequence
                            .map(|after| (issue_id, None, None, Some(after)))
                    }
                    crate::types::IssueInspectorSection::Events
                        if state.transient.events_target == Some(issue_id) =>
                    {
                        state
                            .transient
                            .events_after_sequence
                            .map(|_| (issue_id, None, None, Some(0)))
                    }
                    crate::types::IssueInspectorSection::Events => None,
                })
            }
            _ => None,
        };
        let Some((issue_id, direction, cursor, events_after)) = request else {
            self.notify("No adjacent bounded inspector page");
            return;
        };
        if let Some(direction) = direction {
            self.request_issue_dependency_page(
                pane_id,
                issue_id,
                direction,
                if forward {
                    PageDirectionV1::Forward
                } else {
                    PageDirectionV1::Backward
                },
                cursor,
            );
        } else {
            self.request_issue_event_page(
                pane_id,
                issue_id,
                events_after.filter(|after| *after > 0),
            );
        }
    }

    fn selected_local_issue(&self, pane_id: PaneId) -> Option<Issue> {
        let Some(Pane::Issues(state)) = self.active_tab().layout.find_pane(pane_id) else {
            return None;
        };
        let issue_id = state.local.selected_issue_id?;
        state
            .transient
            .current_page
            .as_ref()?
            .rows
            .iter()
            .find(|row| row.issue.id == issue_id)
            .map(|row| row.issue.clone())
    }

    fn open_issue_create_editor(&mut self, pane_id: PaneId) {
        let editor = IssueEditorState {
            mode: IssueEditorMode::Create,
            title: String::new(),
            body: String::new(),
            priority: None,
            assignee: None,
            labels: Vec::new(),
            status: Some(IssueStatus::Open),
            dependency_issue_id: None,
            dependency_direction: IssueDependencyDirectionV1::BlockedBy,
            dependency_candidates: Vec::new(),
            dependency_selected_row: 0,
            dependency_text: String::new(),
            filter_draft: None,
            filter_saved_view: None,
            filter_mine_assignee: None,
            base_issue: None,
            latest_issue: None,
            stale_conflict: false,
            active_field: 0,
            dirty: false,
            discard_armed: false,
            retry_key: Uuid::new_v4().to_string(),
            error: None,
            submitted: false,
            text: Default::default(),
        };
        self.set_issue_editor(pane_id, editor);
    }

    fn open_issue_edit_editor(&mut self, pane_id: PaneId, active_field: usize) {
        let Some(issue) = self.selected_local_issue(pane_id) else {
            return;
        };
        if !issue_is_active_unarchived(&issue) {
            return;
        }
        let field_text = match active_field {
            2 => issue
                .priority
                .map(|value| value.to_string())
                .unwrap_or_default(),
            3 => issue.assignee.clone().unwrap_or_default(),
            4 => issue.labels.join(","),
            _ => String::new(),
        };
        let base_issue = issue.clone();
        let editor = IssueEditorState {
            mode: IssueEditorMode::Edit {
                issue_id: issue.id,
                row_version: issue.row_version,
            },
            title: issue.title,
            body: issue.body,
            priority: issue.priority,
            assignee: issue.assignee,
            labels: issue.labels,
            status: Some(issue.status),
            dependency_issue_id: None,
            dependency_direction: IssueDependencyDirectionV1::BlockedBy,
            dependency_candidates: Vec::new(),
            dependency_selected_row: 0,
            dependency_text: field_text,
            filter_draft: None,
            filter_saved_view: None,
            filter_mine_assignee: None,
            base_issue: Some(base_issue),
            latest_issue: None,
            stale_conflict: false,
            active_field,
            dirty: false,
            discard_armed: false,
            retry_key: Uuid::new_v4().to_string(),
            error: None,
            submitted: false,
            text: Default::default(),
        };
        self.set_issue_editor(pane_id, editor);
    }

    fn open_issue_status_editor(&mut self, pane_id: PaneId) {
        let Some(issue) = self.selected_local_issue(pane_id) else {
            return;
        };
        if !issue_is_active_unarchived(&issue) {
            return;
        }
        self.open_issue_status_editor_for(pane_id, issue, None);
    }

    fn open_issue_reopen_editor(&mut self, pane_id: PaneId) {
        let Some(issue) = self.selected_local_issue(pane_id) else {
            return;
        };
        if !issue_is_terminal_unarchived(&issue) {
            return;
        }
        self.open_issue_status_editor_for(pane_id, issue, Some(IssueStatus::Open));
    }

    fn open_issue_status_editor_for(
        &mut self,
        pane_id: PaneId,
        issue: Issue,
        selected_status: Option<IssueStatus>,
    ) {
        let base_issue = issue.clone();
        let editor = IssueEditorState {
            mode: IssueEditorMode::Status {
                issue_id: issue.id,
                row_version: issue.row_version,
            },
            title: issue.title,
            body: issue.body,
            priority: issue.priority,
            assignee: issue.assignee,
            labels: issue.labels,
            status: selected_status.or(Some(issue.status)),
            dependency_issue_id: None,
            dependency_direction: IssueDependencyDirectionV1::BlockedBy,
            dependency_candidates: Vec::new(),
            dependency_selected_row: 0,
            dependency_text: String::new(),
            filter_draft: None,
            filter_saved_view: None,
            filter_mine_assignee: None,
            base_issue: Some(base_issue),
            latest_issue: None,
            stale_conflict: false,
            active_field: 0,
            dirty: false,
            discard_armed: false,
            retry_key: Uuid::new_v4().to_string(),
            error: Some(if selected_status.is_some() {
                "Reopen selected — Ctrl-Enter submits Open".to_string()
            } else {
                "Use ↑/↓ to choose Open, In progress, Closed, or Cancelled".to_string()
            }),
            submitted: false,
            text: Default::default(),
        };
        self.set_issue_editor(pane_id, editor);
    }

    fn open_issue_dependency_editor(&mut self, pane_id: PaneId) {
        let Some(issue) = self.selected_local_issue(pane_id) else {
            return;
        };
        let issue_id = issue.id;
        let base_issue = issue.clone();
        let editor = IssueEditorState {
            mode: IssueEditorMode::Dependency { issue_id: issue.id },
            title: issue.title,
            body: issue.body,
            priority: issue.priority,
            assignee: issue.assignee,
            labels: issue.labels,
            status: Some(issue.status),
            dependency_issue_id: None,
            dependency_direction: IssueDependencyDirectionV1::BlockedBy,
            dependency_candidates: Vec::new(),
            dependency_selected_row: 0,
            dependency_text: String::new(),
            filter_draft: None,
            filter_saved_view: None,
            filter_mine_assignee: None,
            base_issue: Some(base_issue),
            latest_issue: None,
            stale_conflict: false,
            active_field: 0,
            dirty: false,
            discard_armed: false,
            retry_key: String::new(),
            error: Some(
                "Choose Blocked by/Blocks, search a bounded candidate page, then add/remove"
                    .to_string(),
            ),
            submitted: false,
            text: Default::default(),
        };
        self.set_issue_editor(pane_id, editor);
        self.request_issue_dependency_candidates(pane_id, issue_id, String::new());
    }

    fn open_issue_filter_editor(&mut self, pane_id: PaneId, active_field: usize) {
        let (filters, saved_view, mine_assignee) = match self.active_tab().layout.find_pane(pane_id)
        {
            Some(Pane::Issues(state)) => (
                state.local.filters.clone(),
                state.local.saved_view,
                state.local.mine_assignee.clone(),
            ),
            _ => return,
        };
        let editor = IssueEditorState {
            mode: IssueEditorMode::Filter,
            title: filters.query.clone().unwrap_or_default(),
            body: String::new(),
            priority: None,
            assignee: None,
            labels: Vec::new(),
            status: None,
            dependency_issue_id: None,
            dependency_direction: IssueDependencyDirectionV1::BlockedBy,
            dependency_candidates: Vec::new(),
            dependency_selected_row: 0,
            dependency_text: String::new(),
            filter_draft: Some(filters),
            filter_saved_view: saved_view,
            filter_mine_assignee: mine_assignee,
            base_issue: None,
            latest_issue: None,
            stale_conflict: false,
            active_field,
            dirty: false,
            discard_armed: false,
            retry_key: String::new(),
            error: Some("Bounded filters · ↑/↓ choices · Ctrl-Enter applies".to_string()),
            submitted: false,
            text: Default::default(),
        };
        let mut editor = editor;
        load_editor_scratch(&mut editor);
        self.set_issue_editor(pane_id, editor);
    }

    fn set_issue_editor(&mut self, pane_id: PaneId, editor: IssueEditorState) {
        let retry_frozen = matches!(
            self.active_tab().layout.find_pane(pane_id),
            Some(Pane::Issues(state)) if state.transient.pending_mutation.is_some()
        );
        if retry_frozen {
            if let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id)
                && let Some(current) = &mut state.transient.editor
            {
                current.error = Some(
                    "RETRY ENVELOPE FROZEN — Ctrl-Enter retries identical content; form cannot be replaced"
                        .to_string(),
                );
            }
            self.notify("Retry the frozen Issue request before opening another form");
            return;
        }
        if let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id) {
            state.transient.editor = Some(editor);
            state.transient.cancel_confirmation = None;
            state.transient.archive_confirmation = None;
            state.transient.pending_yank = false;
        }
    }

    fn arm_issue_cancel(&mut self, pane_id: PaneId) {
        let Some(issue) = self.selected_local_issue(pane_id) else {
            return;
        };
        if !issue_is_active_unarchived(&issue) {
            return;
        }
        if let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id) {
            state.transient.cancel_confirmation = Some(IssueCancelConfirmation {
                issue_id: issue.id,
                display_number: issue.display_number,
                armed_at_ms: now_ms(),
            });
            state.transient.pending_yank = false;
        }
        self.notify(format!("CANCEL #{} — press d again", issue.display_number));
    }

    fn submit_issue_cancel(&mut self, pane_id: PaneId) {
        let confirmation = match self.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state.transient.cancel_confirmation.clone(),
            _ => None,
        };
        let Some(confirmation) = confirmation else {
            return;
        };
        let Some(issue) = self.selected_local_issue(pane_id) else {
            return;
        };
        if !issue_is_active_unarchived(&issue)
            || issue.id != confirmation.issue_id
            || now_ms().saturating_sub(confirmation.armed_at_ms) > 2_000
        {
            return;
        }
        self.queue_issue_mutation(
            pane_id,
            IssuePendingMutation::Status(UpdateIssueStatusV2RequestV1 {
                project_id: issue.project_id,
                issue_id: issue.id,
                expected_row_version: issue.row_version,
                idempotency_key: Uuid::new_v4().to_string(),
                status: IssueStatus::Cancelled,
            }),
        );
    }

    fn arm_issue_archive(&mut self, pane_id: PaneId) {
        let Some(issue) = self.selected_local_issue(pane_id) else {
            return;
        };
        if !issue_is_terminal_unarchived(&issue) {
            return;
        }
        if let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id) {
            state.transient.archive_confirmation = Some(IssueCancelConfirmation {
                issue_id: issue.id,
                display_number: issue.display_number,
                armed_at_ms: now_ms(),
            });
            state.transient.cancel_confirmation = None;
        }
        self.notify(format!(
            "ARCHIVE #{} — press Enter to confirm",
            issue.display_number
        ));
    }

    fn submit_archive_confirmation(&mut self, pane_id: PaneId) {
        let confirmation = match self.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state.transient.archive_confirmation.clone(),
            _ => None,
        };
        let Some(confirmation) = confirmation else {
            return;
        };
        let Some(issue) = self.selected_local_issue(pane_id) else {
            return;
        };
        if !issue_is_terminal_unarchived(&issue) || issue.id != confirmation.issue_id {
            return;
        }
        if let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id) {
            state.transient.archive_confirmation = None;
        }
        self.queue_issue_mutation(
            pane_id,
            IssuePendingMutation::Archive(ArchiveIssueRequestV1 {
                project_id: issue.project_id,
                issue_id: issue.id,
                expected_row_version: issue.row_version,
                idempotency_key: Uuid::new_v4().to_string(),
            }),
        );
    }

    fn submit_restore(&mut self, pane_id: PaneId) {
        let Some(issue) = self.selected_local_issue(pane_id) else {
            return;
        };
        if !issue_is_terminal_archived(&issue) {
            return;
        }
        self.queue_issue_mutation(
            pane_id,
            IssuePendingMutation::Restore(RestoreIssueRequestV1 {
                project_id: issue.project_id,
                issue_id: issue.id,
                expected_row_version: issue.row_version,
                idempotency_key: Uuid::new_v4().to_string(),
            }),
        );
    }

    fn copy_selected_issue(&mut self, pane_id: PaneId, display_number: bool) {
        let Some(issue) = self.selected_local_issue(pane_id) else {
            return;
        };
        let (payload, toast) = issue_clipboard_payload(&issue, display_number);
        crate::clipboard::osc52_copy(&payload);
        if let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id) {
            state.transient.pending_yank = false;
        }
        self.notify_success(toast);
    }

    fn submit_issue_editor(&mut self, pane_id: PaneId, remove_dependency: bool) {
        let (project_id, editor) = match self.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => (state.project_id, state.transient.editor.clone()),
            _ => return,
        };
        let Some(project_id) = project_id else {
            return;
        };
        let Some(editor) = editor else {
            return;
        };
        if editor.stale_conflict {
            self.set_issue_editor_error(
                pane_id,
                "SAVE DISABLED — choose Ctrl-L Reload latest or Ctrl-R Rebase draft",
            );
            return;
        }
        let mutation = match editor.mode {
            IssueEditorMode::Create => {
                if editor.title.trim().is_empty() {
                    self.set_issue_editor_error(pane_id, "Title must not be blank");
                    return;
                }
                IssuePendingMutation::Create(CreateIssueV2RequestV1 {
                    project_id,
                    title: editor.title,
                    body: editor.body,
                    priority: editor.priority,
                    labels: editor.labels,
                    assignee: editor.assignee,
                    idempotency_key: editor.retry_key,
                })
            }
            IssueEditorMode::Edit {
                issue_id,
                row_version,
            } => IssuePendingMutation::Update(UpdateIssueRequestV1 {
                project_id,
                issue_id,
                expected_row_version: row_version,
                idempotency_key: editor.retry_key,
                patch: IssueContentPatchV2 {
                    title: Some(editor.title),
                    body: Some(editor.body),
                    labels: Some(editor.labels),
                    priority: editor
                        .priority
                        .map(NullablePatchV1::Set)
                        .unwrap_or(NullablePatchV1::Clear),
                    assignee: editor
                        .assignee
                        .map(NullablePatchV1::Set)
                        .unwrap_or(NullablePatchV1::Clear),
                },
            }),
            IssueEditorMode::Status {
                issue_id,
                row_version,
            } => IssuePendingMutation::Status(UpdateIssueStatusV2RequestV1 {
                project_id,
                issue_id,
                expected_row_version: row_version,
                idempotency_key: editor.retry_key,
                status: editor.status.unwrap_or(IssueStatus::Open),
            }),
            IssueEditorMode::Dependency { issue_id } => {
                let Some(candidate_id) = editor.dependency_issue_id else {
                    self.set_issue_editor_error(pane_id, "Select a bounded dependency candidate");
                    return;
                };
                let request = match editor.dependency_direction {
                    IssueDependencyDirectionV1::BlockedBy => IssueDependencyMutationRequestV1 {
                        project_id,
                        issue_id,
                        depends_on_id: candidate_id,
                    },
                    IssueDependencyDirectionV1::Blocks => IssueDependencyMutationRequestV1 {
                        project_id,
                        issue_id: candidate_id,
                        depends_on_id: issue_id,
                    },
                };
                let pending = IssuePendingDependencyMutation {
                    request,
                    origin_issue_id: issue_id,
                    direction: editor.dependency_direction,
                };
                if remove_dependency {
                    IssuePendingMutation::RemoveDependency(pending)
                } else {
                    IssuePendingMutation::AddDependency(pending)
                }
            }
            IssueEditorMode::Filter => {
                let Some(filters) = editor.filter_draft else {
                    return;
                };
                // A bare number (`2377`, `#2377`) in the search goes straight to
                // that Issue instead of filtering (#2381).
                if let Some(query) = filters.query.as_deref() {
                    if let Some(number) = parse_issue_number(query) {
                        self.begin_issue_number_jump(pane_id, number);
                        return;
                    }
                    if query.trim() == "#" {
                        self.set_issue_editor_error(pane_id, "Type an Issue number after #");
                        return;
                    }
                }
                if let Some(Pane::Issues(state)) =
                    self.active_tab_mut().layout.find_pane_mut(pane_id)
                {
                    state.transient.pending_number_jump = None;
                    state.local.filters = filters;
                    state.local.saved_view = editor.filter_saved_view;
                    state.local.mine_assignee = editor.filter_mine_assignee;
                    reset_local_pagination(state);
                    state.transient.editor = None;
                    state.focus = IssueWorkspaceFocus::Table;
                }
                self.request_issue_workspace_active(pane_id, false);
                return;
            }
        };
        self.queue_issue_mutation(pane_id, mutation);
    }

    fn set_issue_editor_error(&mut self, pane_id: PaneId, message: &str) {
        if let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id)
            && let Some(editor) = &mut state.transient.editor
        {
            editor.error = Some(message.to_string());
            editor.submitted = false;
        }
    }

    fn rebase_issue_editor(&mut self, pane_id: PaneId) {
        let latest = match self.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state
                .transient
                .editor
                .as_ref()
                .and_then(|editor| editor.latest_issue.clone()),
            _ => None,
        };
        let Some(latest) = latest else {
            self.set_issue_editor_error(pane_id, "Latest projection is still loading");
            return;
        };
        if let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id)
            && let Some(editor) = &mut state.transient.editor
        {
            match &mut editor.mode {
                IssueEditorMode::Edit {
                    issue_id,
                    row_version,
                }
                | IssueEditorMode::Status {
                    issue_id,
                    row_version,
                } if editor.stale_conflict
                    && *issue_id == latest.id
                    && editor
                        .base_issue
                        .as_ref()
                        .is_some_and(|base| latest.row_version > base.row_version) =>
                {
                    *row_version = latest.row_version;
                    editor.retry_key = Uuid::new_v4().to_string();
                    editor.submitted = false;
                    editor.stale_conflict = false;
                    editor.discard_armed = false;
                    editor.error = Some(format!(
                        "DRAFT REBASED — Base v{}, Latest v{}, Draft retained; save enabled",
                        editor
                            .base_issue
                            .as_ref()
                            .map(|base| base.row_version)
                            .unwrap_or_default(),
                        latest.row_version,
                    ));
                }
                _ => {
                    editor.error = Some(
                        "REBASE DISABLED — wait for a newer matching Latest projection".to_string(),
                    )
                }
            }
        }
    }

    fn reload_issue_editor(&mut self, pane_id: PaneId) {
        let needs_confirmation = matches!(
            self.active_tab().layout.find_pane(pane_id),
            Some(Pane::Issues(state))
                if state.transient.editor.as_ref().is_some_and(|editor| editor.dirty && !editor.discard_armed)
        );
        if needs_confirmation {
            if let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id)
                && let Some(editor) = &mut state.transient.editor
            {
                editor.discard_armed = true;
                editor.error =
                    Some("UNSAVED CHANGES — press Ctrl-L again to reload Latest".to_string());
            }
            return;
        }
        let latest = match self.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state
                .transient
                .editor
                .as_ref()
                .and_then(|editor| editor.latest_issue.clone()),
            _ => None,
        };
        let Some(latest) = latest else {
            self.set_issue_editor_error(pane_id, "Latest projection is still loading");
            return;
        };
        let mut message = None;
        if let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id) {
            state.transient.editor = None;
            state.transient.pending_mutation = None;
            message = Some(format!(
                "Reloaded Latest v{} for #{}",
                latest.row_version, latest.display_number
            ));
        }
        if let Some(message) = message {
            self.notify_success(message);
        }
    }

    fn queue_issue_mutation(&mut self, pane_id: PaneId, mutation: IssuePendingMutation) {
        self.queue_issue_mutation_in_tab(self.active_tab, pane_id, mutation);
    }

    fn queue_issue_mutation_in_tab(
        &mut self,
        tab_index: usize,
        pane_id: PaneId,
        mutation: IssuePendingMutation,
    ) {
        let (project_id, generation, request_identity) = {
            let Some(tab) = self.tabs.get_mut(tab_index) else {
                return;
            };
            let Some(Pane::Issues(state)) = tab.layout.find_pane_mut(pane_id) else {
                return;
            };
            let Some(project_id) = state.project_id else {
                return;
            };
            if let Some(pending) = &state.transient.pending_mutation
                && pending != &mutation
            {
                state.transient.mutation_retry_error = Some(
                    "RETRY ENVELOPE FROZEN — Ctrl-Enter retries the identical retained request"
                        .to_string(),
                );
                return;
            }
            let request_identity =
                IssueWorkspaceRequestIdentity::Mutation(mutation_identity(&mutation));
            let Some(generation) =
                state.begin_request(IssueWorkspaceDataKind::Mutation, request_identity.clone())
            else {
                return;
            };
            let data = state.data_state_mut(IssueWorkspaceDataKind::Mutation);
            data.error = None;
            data.load_state = IssueWorkspaceLoadState::Loading;
            state.transient.pending_mutation = Some(mutation.clone());
            state.transient.cancel_confirmation = None;
            state.transient.archive_confirmation = None;
            if let Some(editor) = &mut state.transient.editor {
                editor.submitted = true;
            }
            (project_id, generation, request_identity)
        };
        let socket_path = self.client.socket_path().to_path_buf();
        let tx = self.issues_tx.clone();
        tokio::spawn(async move {
            let mut client = crate::client::DaemonClient::new(socket_path);
            let outcome = match client.connect().await {
                Err(error) => Err(async_error(error)),
                Ok(()) => match mutation {
                    IssuePendingMutation::Create(request) => client
                        .create_issue_v2(request)
                        .await
                        .map(IssueWorkspaceAsyncPayload::Mutation)
                        .map_err(async_error),
                    IssuePendingMutation::Update(request) => client
                        .update_issue(request)
                        .await
                        .map(IssueWorkspaceAsyncPayload::Mutation)
                        .map_err(async_error),
                    IssuePendingMutation::Status(request) => client
                        .update_issue_status_v2(request)
                        .await
                        .map(IssueWorkspaceAsyncPayload::Mutation)
                        .map_err(async_error),
                    IssuePendingMutation::Archive(request) => client
                        .archive_issue(request)
                        .await
                        .map(IssueWorkspaceAsyncPayload::Mutation)
                        .map_err(async_error),
                    IssuePendingMutation::Restore(request) => client
                        .restore_issue(request)
                        .await
                        .map(IssueWorkspaceAsyncPayload::Mutation)
                        .map_err(async_error),
                    IssuePendingMutation::AddDependency(pending) => client
                        .add_issue_dependency(pending.request)
                        .await
                        .map(IssueWorkspaceAsyncPayload::DependencyMutation)
                        .map_err(async_error),
                    IssuePendingMutation::RemoveDependency(pending) => client
                        .remove_issue_dependency(pending.request)
                        .await
                        .map(IssueWorkspaceAsyncPayload::DependencyMutation)
                        .map_err(async_error),
                },
            };
            let _ = tx.send(IssueWorkspaceAsyncEvent {
                pane_id,
                project_id: Some(project_id),
                data_kind: IssueWorkspaceDataKind::Mutation,
                generation,
                request_identity,
                outcome,
            });
        });
    }
}

fn editor_field_mut(editor: &mut IssueEditorState) -> &mut String {
    match editor.mode {
        IssueEditorMode::Dependency { .. } => &mut editor.dependency_text,
        IssueEditorMode::Filter => &mut editor.dependency_text,
        _ => match editor.active_field {
            0 => &mut editor.title,
            1 => &mut editor.body,
            2 => &mut editor.dependency_text,
            3 => &mut editor.dependency_text,
            _ => &mut editor.dependency_text,
        },
    }
}

fn sync_editor_derived(editor: &mut IssueEditorState) {
    if matches!(editor.mode, IssueEditorMode::Filter) {
        let Some(filters) = &mut editor.filter_draft else {
            return;
        };
        match editor.active_field {
            1 => {
                filters.query = (!editor.dependency_text.trim().is_empty())
                    .then(|| editor.dependency_text.trim().to_string())
            }
            2 => filters.statuses = parse_issue_statuses(&editor.dependency_text),
            3 => filters.priorities = parse_issue_priorities(&editor.dependency_text),
            5 => {
                let value = editor.dependency_text.trim();
                filters.unassigned = value == "-";
                filters.assignee = (!value.is_empty() && value != "-").then(|| value.to_string());
                if editor.filter_saved_view == Some(IssueWorkspaceSavedView::Mine) {
                    editor.filter_mine_assignee = filters.assignee.clone();
                }
            }
            6 => filters.labels_all = parse_csv(&editor.dependency_text),
            7 => filters.provenance = parse_issue_provenance(&editor.dependency_text),
            _ => {}
        }
        if editor.active_field != 0
            && !(editor.active_field == 5
                && editor.filter_saved_view == Some(IssueWorkspaceSavedView::Mine))
        {
            editor.filter_saved_view = None;
        }
        return;
    }
    match editor.active_field {
        2 => {
            editor.priority = editor
                .dependency_text
                .trim()
                .parse::<u8>()
                .ok()
                .filter(|value| (1..=4).contains(value));
        }
        3 => {
            editor.assignee = (!editor.dependency_text.trim().is_empty())
                .then(|| editor.dependency_text.trim().to_string());
        }
        4 => {
            editor.labels = editor
                .dependency_text
                .split(',')
                .map(str::trim)
                .filter(|label| !label.is_empty())
                .map(str::to_string)
                .collect();
        }
        _ => {}
    }
}

fn load_editor_scratch(editor: &mut IssueEditorState) {
    if matches!(editor.mode, IssueEditorMode::Dependency { .. }) {
        return;
    }
    if matches!(editor.mode, IssueEditorMode::Filter) {
        let Some(filters) = &editor.filter_draft else {
            return;
        };
        editor.dependency_text = match editor.active_field {
            0 => editor
                .filter_saved_view
                .map(saved_view_label)
                .unwrap_or("Custom")
                .to_string(),
            1 => filters.query.clone().unwrap_or_default(),
            2 => filters
                .statuses
                .iter()
                .map(|status| status.as_str())
                .collect::<Vec<_>>()
                .join(","),
            3 => filters
                .priorities
                .iter()
                .map(u8::to_string)
                .collect::<Vec<_>>()
                .join(","),
            4 => readiness_filter_label(filters.readiness).to_string(),
            5 if filters.unassigned => "-".to_string(),
            5 => filters.assignee.clone().unwrap_or_default(),
            6 => filters.labels_all.join(","),
            7 => filters
                .provenance
                .iter()
                .map(|value| format!("{value:?}").to_ascii_lowercase())
                .collect::<Vec<_>>()
                .join(","),
            8 => format!("{:?}", filters.archive),
            _ => String::new(),
        };
        return;
    }
    editor.dependency_text = match editor.active_field {
        2 => editor
            .priority
            .map(|value| value.to_string())
            .unwrap_or_default(),
        3 => editor.assignee.clone().unwrap_or_default(),
        4 => editor.labels.join(","),
        _ => String::new(),
    };
}

fn editor_field_count(editor: &IssueEditorState) -> usize {
    match editor.mode {
        IssueEditorMode::Dependency { .. } => 3,
        IssueEditorMode::Filter => 9,
        _ => 5,
    }
}

fn editor_accepts_text(editor: &IssueEditorState) -> bool {
    match editor.mode {
        IssueEditorMode::Dependency { .. } => editor.active_field == 1,
        IssueEditorMode::Filter => matches!(editor.active_field, 1 | 2 | 3 | 5 | 6 | 7),
        _ => true,
    }
}

fn clear_editor_discard_arm(editor: &mut IssueEditorState) {
    if editor.discard_armed {
        editor.discard_armed = false;
        if editor
            .error
            .as_deref()
            .is_some_and(|error| error.starts_with("UNSAVED CHANGES —"))
        {
            editor.error = None;
        }
    }
}

fn cycle_filter_choice(editor: &mut IssueEditorState, forward: bool) {
    let Some(filters) = &mut editor.filter_draft else {
        return;
    };
    match editor.active_field {
        0 => {
            let index = match editor.filter_saved_view {
                None => 0_i8,
                Some(IssueWorkspaceSavedView::Ready) => 1,
                Some(IssueWorkspaceSavedView::Blocked) => 2,
                Some(IssueWorkspaceSavedView::Mine) => 3,
                Some(IssueWorkspaceSavedView::Recent) => 4,
            };
            editor.filter_saved_view = match (index + if forward { 1 } else { -1 }).rem_euclid(5) {
                1 => Some(IssueWorkspaceSavedView::Ready),
                2 => Some(IssueWorkspaceSavedView::Blocked),
                3 => Some(IssueWorkspaceSavedView::Mine),
                4 => Some(IssueWorkspaceSavedView::Recent),
                _ => None,
            };
            *filters = crate::types::IssueLocalFilters::default();
            match editor.filter_saved_view {
                Some(IssueWorkspaceSavedView::Ready) => {
                    filters.readiness =
                        rsi_common::issue_workspace::IssueWorkspaceReadinessFilterV1::Ready;
                }
                Some(IssueWorkspaceSavedView::Blocked) => {
                    filters.readiness =
                        rsi_common::issue_workspace::IssueWorkspaceReadinessFilterV1::Blocked;
                }
                Some(IssueWorkspaceSavedView::Mine) => {
                    if let Some(assignee) = &editor.filter_mine_assignee {
                        filters.assignee = Some(assignee.clone());
                    } else {
                        editor.active_field = 5;
                        editor.error =
                            Some("MINE — enter this pane's assignee, then Ctrl-Enter".to_string());
                    }
                }
                Some(IssueWorkspaceSavedView::Recent) => {
                    filters.sort = rsi_common::issue_workspace::IssueWorkspaceSortV1::UpdatedDesc;
                }
                None => {}
            }
        }
        4 => {
            filters.readiness = match filters.readiness {
                rsi_common::issue_workspace::IssueWorkspaceReadinessFilterV1::Any => {
                    if forward {
                        rsi_common::issue_workspace::IssueWorkspaceReadinessFilterV1::Ready
                    } else {
                        rsi_common::issue_workspace::IssueWorkspaceReadinessFilterV1::Blocked
                    }
                }
                rsi_common::issue_workspace::IssueWorkspaceReadinessFilterV1::Ready => {
                    if forward {
                        rsi_common::issue_workspace::IssueWorkspaceReadinessFilterV1::Blocked
                    } else {
                        rsi_common::issue_workspace::IssueWorkspaceReadinessFilterV1::Any
                    }
                }
                rsi_common::issue_workspace::IssueWorkspaceReadinessFilterV1::Blocked => {
                    if forward {
                        rsi_common::issue_workspace::IssueWorkspaceReadinessFilterV1::Any
                    } else {
                        rsi_common::issue_workspace::IssueWorkspaceReadinessFilterV1::Ready
                    }
                }
            };
            editor.filter_saved_view = None;
        }
        8 => {
            filters.archive = match (filters.archive, forward) {
                (rsi_common::types::IssueArchiveFilterV1::Active, true)
                | (rsi_common::types::IssueArchiveFilterV1::All, false) => {
                    rsi_common::types::IssueArchiveFilterV1::Archived
                }
                (rsi_common::types::IssueArchiveFilterV1::Archived, true)
                | (rsi_common::types::IssueArchiveFilterV1::Active, false) => {
                    rsi_common::types::IssueArchiveFilterV1::All
                }
                (rsi_common::types::IssueArchiveFilterV1::All, true)
                | (rsi_common::types::IssueArchiveFilterV1::Archived, false) => {
                    rsi_common::types::IssueArchiveFilterV1::Active
                }
            };
            editor.filter_saved_view = None;
        }
        _ => {}
    }
}

fn parse_csv(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect()
}

fn parse_issue_statuses(value: &str) -> Vec<IssueStatus> {
    parse_csv(value)
        .into_iter()
        .filter_map(|value| match value.to_ascii_lowercase().as_str() {
            "open" => Some(IssueStatus::Open),
            "inprogress" | "in_progress" | "in progress" => Some(IssueStatus::InProgress),
            "closed" => Some(IssueStatus::Closed),
            "cancelled" | "canceled" => Some(IssueStatus::Cancelled),
            _ => None,
        })
        .collect()
}

fn parse_issue_priorities(value: &str) -> Vec<u8> {
    parse_csv(value)
        .into_iter()
        .filter_map(|value| value.parse().ok())
        .filter(|value| (1..=4).contains(value))
        .collect()
}

fn parse_issue_provenance(
    value: &str,
) -> Vec<rsi_common::issue_workspace::IssueWorkspaceProvenanceV1> {
    parse_csv(value)
        .into_iter()
        .filter_map(|value| match value.to_ascii_lowercase().as_str() {
            "operator" => Some(rsi_common::issue_workspace::IssueWorkspaceProvenanceV1::Operator),
            "session" => Some(rsi_common::issue_workspace::IssueWorkspaceProvenanceV1::Session),
            "finding" => Some(rsi_common::issue_workspace::IssueWorkspaceProvenanceV1::Finding),
            _ => None,
        })
        .collect()
}

fn saved_view_label(view: IssueWorkspaceSavedView) -> &'static str {
    match view {
        IssueWorkspaceSavedView::Ready => "Ready",
        IssueWorkspaceSavedView::Blocked => "Blocked",
        IssueWorkspaceSavedView::Mine => "Mine",
        IssueWorkspaceSavedView::Recent => "Recent",
    }
}

fn readiness_filter_label(
    readiness: rsi_common::issue_workspace::IssueWorkspaceReadinessFilterV1,
) -> &'static str {
    match readiness {
        rsi_common::issue_workspace::IssueWorkspaceReadinessFilterV1::Any => "Any",
        rsi_common::issue_workspace::IssueWorkspaceReadinessFilterV1::Ready => "Ready",
        rsi_common::issue_workspace::IssueWorkspaceReadinessFilterV1::Blocked => "Blocked",
    }
}

pub(super) fn reset_local_pagination(state: &mut IssueWorkspaceState) {
    state.local.page_anchor = IssueWorkspacePageAnchor::Start;
    state.local.selected_row = 0;
    state.transient.page_direction = Some(PageDirectionV1::Forward);
}

fn associated_session_ids(app: &App, issue_id: Uuid) -> Vec<Uuid> {
    let issue_id = issue_id.to_string();
    let mut ids = app
        .sessions
        .values()
        .filter(|state| state.session.issue_tracker_id.as_deref() == Some(issue_id.as_str()))
        .map(|state| state.session.id)
        .collect::<Vec<_>>();
    ids.sort_unstable();
    ids
}

fn cycle_status(status: IssueStatus, forward: bool) -> IssueStatus {
    let index = match status {
        IssueStatus::Open => 0_i8,
        IssueStatus::InProgress => 1,
        IssueStatus::Closed => 2,
        IssueStatus::Cancelled => 3,
    };
    match (index + if forward { 1 } else { -1 }).rem_euclid(4) {
        0 => IssueStatus::Open,
        1 => IssueStatus::InProgress,
        2 => IssueStatus::Closed,
        _ => IssueStatus::Cancelled,
    }
}

#[must_use]
pub fn issue_clipboard_payload(issue: &Issue, display_number: bool) -> (String, String) {
    if display_number {
        (
            format!("#{}", issue.display_number),
            format!("issue #{} copied", issue.display_number),
        )
    } else {
        let id = issue.id.to_string();
        (id.clone(), format!("issue {id} copied"))
    }
}

fn active_data_kind(state: &IssueWorkspaceState) -> IssueWorkspaceDataKind {
    match state.active_tab {
        IssueWorkspaceTab::Local => state.local_data_kind(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action_registry::ActionContextFromApp;
    use crate::app::app_test_helpers::with_session_list;
    use crate::vim_conflict_tests::press;
    use rsi_common::issue_workspace::{IssueWorkspaceReadinessV1, IssueWorkspaceRowV1};
    use rsi_common::types::IssueEventV1;

    fn fixture_issue(project_id: Uuid, issue_id: Uuid, number: i64, title: &str) -> Issue {
        let now = chrono::Utc::now();
        Issue {
            id: issue_id,
            project_id,
            display_number: number,
            title: title.to_string(),
            body: "Visible fixture body".to_string(),
            priority: Some(2),
            labels: vec!["visible-label".to_string()],
            assignee: Some("operator".to_string()),
            status: IssueStatus::Open,
            created_by_session_id: None,
            idea_id: None,
            source_event_id: None,
            source_finding_ref: None,
            created_at: now,
            updated_at: now,
            closed_at: None,
            archived_at: None,
            row_version: 3,
        }
    }

    fn fixture_row(issue: Issue) -> IssueWorkspaceRowV1 {
        IssueWorkspaceRowV1 {
            issue,
            readiness: IssueWorkspaceReadinessV1::Ready,
            open_blocker_count: 0,
            dependent_count: 0,
        }
    }

    fn install_issue_page(app: &mut App, pane_id: PaneId, issue: Issue) {
        let state = match app.active_tab_mut().layout.find_pane_mut(pane_id) {
            Some(Pane::Issues(state)) => state,
            _ => panic!("Issues pane"),
        };
        state.transient.in_flight.clear();
        state.local.selected_issue_id = Some(issue.id);
        state.local.selected_row = 0;
        state.transient.current_page = Some(IssueWorkspacePageV1 {
            rows: vec![IssueWorkspaceRowV1 {
                issue,
                readiness: IssueWorkspaceReadinessV1::Ready,
                open_blocker_count: 0,
                dependent_count: 0,
            }],
            previous_cursor: None,
            next_cursor: None,
        });
        let data = state.data_state_mut(IssueWorkspaceDataKind::LocalPage);
        data.load_state = IssueWorkspaceLoadState::Fresh;
        data.last_good_ms = Some(now_ms());
    }

    fn jump_app() -> (App, Uuid, PaneId) {
        let mut app = with_session_list(0);
        let project_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        (app, project_id, pane_id)
    }

    fn issues_state(app: &App, pane_id: PaneId) -> &IssueWorkspaceState {
        match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state,
            _ => panic!("Issues pane"),
        }
    }

    /// The Local page the daemon would answer to the request now in flight.
    fn local_page_event(
        app: &App,
        pane_id: PaneId,
        project_id: Uuid,
        issues: Vec<Issue>,
    ) -> IssueWorkspaceAsyncEvent {
        let state = issues_state(app, pane_id);
        IssueWorkspaceAsyncEvent {
            pane_id,
            project_id: Some(project_id),
            data_kind: IssueWorkspaceDataKind::LocalPage,
            generation: state.generation(IssueWorkspaceDataKind::LocalPage),
            request_identity: state
                .request_identity(IssueWorkspaceDataKind::LocalPage)
                .cloned()
                .expect("a Local request is in flight"),
            outcome: Ok(IssueWorkspaceAsyncPayload::LocalPage {
                cursor: None,
                direction: PageDirectionV1::Forward,
                page: IssueWorkspacePageV1 {
                    rows: issues.into_iter().map(fixture_row).collect(),
                    previous_cursor: None,
                    next_cursor: None,
                },
            }),
        }
    }

    #[test]
    fn issue_numbers_parse_from_every_form_the_operator_types() {
        for (input, expected) in [
            ("2377", Some(2377)),
            ("#2377", Some(2377)),
            (" #2377 ", Some(2377)),
            ("issue:#2377", Some(2377)),
            ("issue:2377", Some(2377)),
            ("0", None),
            ("#", None),
            ("", None),
            ("23x", None),
            ("-5", None),
            ("scheduler", None),
            ("99999999999999999999", None),
        ] {
            assert_eq!(parse_issue_number(input), expected, "{input:?}");
        }
    }

    #[tokio::test]
    async fn jumping_to_a_hidden_number_narrows_local_to_that_number_across_the_archive() {
        let (mut app, _project_id, pane_id) = jump_app();
        let previous = IssueLocalFilters {
            labels_all: vec!["kept".to_string()],
            ..IssueLocalFilters::default()
        };
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id) {
            state.local.filters = previous.clone();
        }
        app.open_issue_number(2377);
        let state = issues_state(&app, pane_id);
        assert_eq!(state.local.filters.query.as_deref(), Some("#2377"));
        assert_eq!(
            state.local.filters.archive,
            rsi_common::types::IssueArchiveFilterV1::All
        );
        assert!(state.local.filters.statuses.is_empty());
        assert!(state.local.filters.labels_all.is_empty());
        let jump = state
            .transient
            .pending_number_jump
            .as_ref()
            .expect("a go-to-number request");
        assert_eq!(jump.number, 2377);
        assert_eq!(jump.restore_filters, previous);
    }

    #[tokio::test]
    async fn the_page_for_a_number_selects_that_row_and_opens_it() {
        let (mut app, project_id, pane_id) = jump_app();
        let other = fixture_issue(project_id, Uuid::new_v4(), 12, "Other");
        let target = fixture_issue(project_id, Uuid::new_v4(), 2377, "Archived target");
        app.begin_issue_number_jump(pane_id, 2377);
        let event = local_page_event(&app, pane_id, project_id, vec![other, target.clone()]);
        app.apply_issue_workspace_event(event);
        let state = issues_state(&app, pane_id);
        assert_eq!(state.local.selected_issue_id, Some(target.id));
        assert_eq!(state.local.selected_row, 1);
        assert!(state.local.inspector_open);
        assert_eq!(state.focus, IssueWorkspaceFocus::Inspector);
        assert!(state.transient.pending_number_jump.is_none());
        assert_eq!(state.local.filters.query.as_deref(), Some("#2377"));
    }

    #[tokio::test]
    async fn an_unknown_number_says_so_and_restores_the_previous_filters() {
        let (mut app, project_id, pane_id) = jump_app();
        let previous = IssueLocalFilters {
            labels_all: vec!["kept".to_string()],
            ..IssueLocalFilters::default()
        };
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id) {
            state.local.filters = previous.clone();
        }
        app.begin_issue_number_jump(pane_id, 999_999);
        let event = local_page_event(&app, pane_id, project_id, Vec::new());
        app.apply_issue_workspace_event(event);
        let state = issues_state(&app, pane_id);
        assert_eq!(state.local.filters, previous);
        assert!(state.transient.pending_number_jump.is_none());
        assert!(
            app.notifications
                .iter()
                .any(|n| n.message.contains("No Issue #999999"))
        );
    }

    #[tokio::test]
    async fn a_number_already_on_the_page_is_selected_without_a_new_filter() {
        let (mut app, project_id, pane_id) = jump_app();
        let first = fixture_issue(project_id, Uuid::new_v4(), 10, "First");
        let second = fixture_issue(project_id, Uuid::new_v4(), 11, "Second");
        install_issue_page(&mut app, pane_id, first);
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id)
            && let Some(page) = &mut state.transient.current_page
        {
            page.rows.push(fixture_row(second.clone()));
        }
        app.begin_issue_number_jump(pane_id, 11);
        let state = issues_state(&app, pane_id);
        assert_eq!(state.local.selected_issue_id, Some(second.id));
        assert!(state.local.inspector_open);
        assert!(state.transient.pending_number_jump.is_none());
        assert_eq!(state.local.filters.query, None);
    }

    #[tokio::test]
    async fn the_issue_command_takes_numbers_and_rejects_anything_else() {
        let (mut app, _project_id, pane_id) = jump_app();
        app.open_issue_command("#41");
        assert_eq!(
            issues_state(&app, pane_id)
                .transient
                .pending_number_jump
                .as_ref()
                .map(|jump| jump.number),
            Some(41)
        );
        app.open_issue_command("scheduler");
        assert!(
            app.notifications
                .iter()
                .any(|n| n.message.contains("Not an Issue number: scheduler"))
        );
        app.open_issue_command("");
        let editor = issues_state(&app, pane_id)
            .transient
            .editor
            .as_ref()
            .expect("a bare :issue opens the go-to prompt");
        assert_eq!(editor.dependency_text, "#");
    }

    #[tokio::test]
    async fn the_hash_key_prompts_and_enter_goes_to_the_typed_number() {
        let (mut app, _project_id, pane_id) = jump_app();
        assert!(
            app.handle_issue_workspace_action(crate::action_registry::ActionId::IssueGoToNumber)
                .await
        );
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id)
            && let Some(editor) = &mut state.transient.editor
        {
            assert_eq!(editor.dependency_text, "#");
            editor.dependency_text.push_str("2377");
        }
        app.select_issue_editor_value(pane_id);
        let state = issues_state(&app, pane_id);
        assert!(state.transient.editor.is_none());
        assert_eq!(
            state
                .transient
                .pending_number_jump
                .as_ref()
                .map(|jump| jump.number),
            Some(2377)
        );
    }

    #[tokio::test]
    async fn a_bare_hash_asks_for_the_number_instead_of_searching() {
        let (mut app, _project_id, pane_id) = jump_app();
        app.open_issue_goto_editor(pane_id);
        app.select_issue_editor_value(pane_id);
        let state = issues_state(&app, pane_id);
        assert!(state.transient.pending_number_jump.is_none());
        let editor = state.transient.editor.as_ref().expect("editor stays open");
        assert!(
            editor
                .error
                .as_deref()
                .is_some_and(|error| error.contains("Type an Issue number"))
        );
    }

    #[tokio::test]
    async fn a_bare_number_in_the_search_goes_to_the_issue_and_text_still_searches() {
        let (mut app, _project_id, pane_id) = jump_app();
        app.open_issue_filter_editor(pane_id, 1);
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id)
            && let Some(editor) = &mut state.transient.editor
        {
            editor.dependency_text = "2377".to_string();
        }
        app.select_issue_editor_value(pane_id);
        assert_eq!(
            issues_state(&app, pane_id)
                .transient
                .pending_number_jump
                .as_ref()
                .map(|jump| jump.number),
            Some(2377)
        );

        app.open_issue_filter_editor(pane_id, 1);
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id)
            && let Some(editor) = &mut state.transient.editor
        {
            editor.dependency_text = "scheduler".to_string();
        }
        app.select_issue_editor_value(pane_id);
        let state = issues_state(&app, pane_id);
        assert!(state.transient.pending_number_jump.is_none());
        assert_eq!(state.local.filters.query.as_deref(), Some("scheduler"));
    }

    #[test]
    fn issue_workspace_fake_clock_enforces_cadence_stale_and_one_in_flight() {
        assert_eq!(
            refresh_decision(
                IssueWorkspaceDataKind::LocalPage,
                Some(10_000),
                false,
                14_999
            ),
            (false, false)
        );
        assert_eq!(
            refresh_decision(
                IssueWorkspaceDataKind::LocalPage,
                Some(10_000),
                false,
                15_000
            ),
            (false, true)
        );
        assert_eq!(
            refresh_decision(
                IssueWorkspaceDataKind::LocalPage,
                Some(10_000),
                false,
                25_000
            ),
            (true, true)
        );
        assert_eq!(
            refresh_decision(
                IssueWorkspaceDataKind::LocalPage,
                Some(10_000),
                true,
                25_000
            ),
            (true, false)
        );
        assert_eq!(
            refresh_decision(IssueWorkspaceDataKind::LocalPage, None, false, 25_000),
            (true, true)
        );
        assert_eq!(
            refresh_decision(IssueWorkspaceDataKind::LocalPage, None, true, 25_000),
            (false, false)
        );
        // #6311: the board is pushed by the daemon; its timer is only a slow net.
        let board = IssueWorkspaceDataKind::Board;
        assert_eq!(
            refresh_decision(board, Some(10_000), false, 25_000),
            (false, false)
        );
        assert_eq!(
            refresh_decision(board, Some(10_000), false, 70_000),
            (false, true)
        );
        assert_eq!(
            refresh_decision(board, Some(10_000), false, 100_000),
            (true, true)
        );
    }

    #[tokio::test]
    async fn issue_workspace_open_focus_restore_and_project_rebind_use_physical_pane_identity() {
        let mut app = with_session_list(0);
        let project_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        assert!(matches!(
            app.active_tab().layout.find_pane(pane_id),
            Some(Pane::Issues(state)) if state.project_id == Some(project_id)
        ));
        assert_eq!(app.open_or_focus_issues(), pane_id);
        let replacement = Uuid::new_v4();
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id) {
            state.local.page_anchor =
                IssueWorkspacePageAnchor::Cursor(IssueWorkspaceCursorV1::DisplayNumberAsc {
                    display_number: 91,
                    issue_id: Uuid::new_v4(),
                });
            state.transient.page_direction = Some(PageDirectionV1::Backward);
        }
        app.rebind_issue_workspaces(Some(replacement));
        app.request_issue_workspace_active(pane_id, false);
        assert!(matches!(
            app.active_tab().layout.find_pane(pane_id),
            Some(Pane::Issues(state))
                if state.project_id == Some(replacement)
                    && state.local.page_anchor == IssueWorkspacePageAnchor::Start
                    && matches!(
                        state.request_identity(IssueWorkspaceDataKind::LocalPage),
                        Some(IssueWorkspaceRequestIdentity::Local(identity))
                            if identity.project_id == replacement
                                && identity.cursor.is_none()
                                && identity.direction == PageDirectionV1::Forward
                    )
        ));
        assert!(app.restore_pre_issues_pane());
        assert!(matches!(
            app.active_tab().layout.find_pane(pane_id),
            Some(Pane::SessionList { .. })
        ));
    }

    #[tokio::test]
    async fn issue_workspace_stale_generation_and_wrong_project_results_are_discarded() {
        let mut app = with_session_list(0);
        let project_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        let state = match app.active_tab_mut().layout.find_pane_mut(pane_id) {
            Some(Pane::Issues(state)) => state,
            _ => panic!("Issues pane"),
        };
        state.transient.in_flight.clear();
        state
            .transient
            .generations
            .insert(IssueWorkspaceDataKind::LocalPage, 2);
        let page = IssueWorkspacePageV1 {
            rows: Vec::new(),
            previous_cursor: None,
            next_cursor: None,
        };
        let request_identity = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => {
                IssueWorkspaceRequestIdentity::Local(local_request_identity(project_id, state))
            }
            _ => panic!("Issues pane"),
        };
        app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
            pane_id,
            project_id: Some(project_id),
            data_kind: IssueWorkspaceDataKind::LocalPage,
            generation: 1,
            request_identity: request_identity.clone(),
            outcome: Ok(IssueWorkspaceAsyncPayload::LocalPage {
                cursor: None,
                direction: PageDirectionV1::Forward,
                page: page.clone(),
            }),
        });
        let state = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state,
            _ => panic!("Issues pane"),
        };
        assert!(state.transient.current_page.is_none());
        app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
            pane_id,
            project_id: Some(Uuid::new_v4()),
            data_kind: IssueWorkspaceDataKind::LocalPage,
            generation: 2,
            request_identity,
            outcome: Ok(IssueWorkspaceAsyncPayload::LocalPage {
                cursor: None,
                direction: PageDirectionV1::Forward,
                page,
            }),
        });
        let state = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state,
            _ => panic!("Issues pane"),
        };
        assert!(state.transient.current_page.is_none());
    }

    #[test]
    fn issue_workspace_clipboard_payloads_are_exact_and_positive() {
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::parse_str("123e4567-e89b-12d3-a456-426614174000").unwrap();
        let issue = fixture_issue(project_id, issue_id, 184, "OSC52 visible identity");
        let (uuid_payload, uuid_toast) = issue_clipboard_payload(&issue, false);
        assert_eq!(uuid_payload, issue_id.to_string());
        assert_eq!(uuid_toast, format!("issue {issue_id} copied"));
        assert_eq!(
            crate::clipboard::encode_osc52(&uuid_payload),
            "\u{1b}]52;c;MTIzZTQ1NjctZTg5Yi0xMmQzLWE0NTYtNDI2NjE0MTc0MDAw\u{7}"
        );

        let (number_payload, number_toast) = issue_clipboard_payload(&issue, true);
        assert_eq!(number_payload, "#184");
        assert_eq!(number_toast, "issue #184 copied");
        assert_eq!(
            crate::clipboard::encode_osc52(&number_payload),
            "\u{1b}]52;c;IzE4NA==\u{7}"
        );
    }

    #[tokio::test]
    async fn issue_workspace_cancel_is_uuid_bound_and_queues_cancelled_not_delete() {
        let mut app = with_session_list(0);
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        install_issue_page(
            &mut app,
            pane_id,
            fixture_issue(project_id, issue_id, 185, "Cancel preserves provenance"),
        );
        app.handle_issue_workspace_action(crate::action_registry::ActionId::IssueArmCancel)
            .await;
        app.handle_issue_workspace_action(crate::action_registry::ActionId::IssueCancel)
            .await;
        let pending = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state.transient.pending_mutation.as_ref(),
            _ => None,
        };
        assert!(matches!(
            pending,
            Some(IssuePendingMutation::Status(request))
                if request.issue_id == issue_id && request.status == IssueStatus::Cancelled
        ));
    }

    #[tokio::test]
    async fn issue_workspace_dirty_editor_requires_two_escape_presses() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut app = with_session_list(0);
        let project_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        app.handle_issue_workspace_action(crate::action_registry::ActionId::IssueNew)
            .await;
        app.handle_issue_workspace_editor_key(KeyEvent::new(
            KeyCode::Char('V'),
            KeyModifiers::SHIFT,
        ))
        .await;
        // The first Esc leaves insert mode (#3421); only Esc from normal mode
        // asks to discard.
        app.handle_issue_workspace_editor_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .await;
        assert!(issue_editor_of(&app, pane_id).error.is_none());
        app.handle_issue_workspace_editor_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .await;
        let editor = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state.transient.editor.as_ref(),
            _ => None,
        }
        .expect("dirty editor remains visible");
        assert_eq!(
            editor.error.as_deref(),
            Some("UNSAVED CHANGES — Esc again to discard")
        );
        app.handle_issue_workspace_editor_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .await;
        assert!(matches!(
            app.active_tab().layout.find_pane(pane_id),
            Some(Pane::Issues(state)) if state.transient.editor.is_none()
        ));
    }

    fn dependency_page(
        project_id: Uuid,
        issue_id: Uuid,
        related: Issue,
        direction: IssueDependencyDirectionV1,
    ) -> IssueDependencyPageV1 {
        let dependency = match direction {
            IssueDependencyDirectionV1::BlockedBy => rsi_common::types::IssueDep {
                project_id,
                issue_id,
                depends_on_id: related.id,
                created_at: chrono::Utc::now(),
            },
            IssueDependencyDirectionV1::Blocks => rsi_common::types::IssueDep {
                project_id,
                issue_id: related.id,
                depends_on_id: issue_id,
                created_at: chrono::Utc::now(),
            },
        };
        IssueDependencyPageV1 {
            items: vec![rsi_common::issue_workspace::IssueDependencyItemV1 {
                dependency,
                related_issue: related,
            }],
            previous_cursor: None,
            next_cursor: None,
        }
    }

    fn issue_event(issue: &Issue, sequence: i64) -> IssueEventV1 {
        rsi_common::types::IssueEventV1 {
            id: Uuid::new_v4(),
            project_id: issue.project_id,
            issue_id: issue.id,
            sequence,
            operation: rsi_common::types::IssueEventOperationV1::StatusUpdated,
            actor_kind: rsi_common::types::IssueActorKindV1::Operator,
            actor_session_id: None,
            owning_epic_id: None,
            actor_label: Some("rapid-selection-fixture".to_string()),
            expected_row_version: issue.row_version.saturating_sub(1),
            resulting_row_version: issue.row_version,
            idempotency_key: None,
            request_fingerprint: "f".repeat(64),
            occurred_at: chrono::Utc::now(),
            request: rsi_common::types::IssueSemanticRequestV1::new(
                rsi_common::types::IssueSemanticOperationV1::StatusUpdated {
                    issue_id: issue.id,
                    expected_row_version: issue.row_version.saturating_sub(1),
                    status: issue.status,
                    note: None,
                },
            ),
            issue: issue.clone(),
        }
    }

    fn inspector_identity(
        kind: IssueWorkspaceDataKind,
        issue_id: Uuid,
    ) -> IssueWorkspaceRequestIdentity {
        match kind {
            IssueWorkspaceDataKind::SelectedIssue => IssueWorkspaceRequestIdentity::Issue(issue_id),
            IssueWorkspaceDataKind::BlockedBy => IssueWorkspaceRequestIdentity::Dependency {
                issue_id,
                direction: IssueDependencyDirectionV1::BlockedBy,
                page_direction: PageDirectionV1::Forward,
                cursor: None,
            },
            IssueWorkspaceDataKind::Blocks => IssueWorkspaceRequestIdentity::Dependency {
                issue_id,
                direction: IssueDependencyDirectionV1::Blocks,
                page_direction: PageDirectionV1::Forward,
                cursor: None,
            },
            IssueWorkspaceDataKind::Events => IssueWorkspaceRequestIdentity::Events {
                issue_id,
                after_sequence: None,
            },
            _ => panic!("not an inspector data kind"),
        }
    }

    #[tokio::test]
    async fn rapid_selection_restarts_all_inspector_kinds_for_b_and_applies_b_identity() {
        let mut app = with_session_list(0);
        let project_id = Uuid::new_v4();
        let a_id = Uuid::new_v4();
        let b_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        let a = fixture_issue(project_id, a_id, 201, "Issue A stale inspector");
        let b = fixture_issue(project_id, b_id, 202, "Issue B current inspector");
        let b_blocker = fixture_issue(project_id, Uuid::new_v4(), 203, "B blocker identity");
        let b_dependent = fixture_issue(project_id, Uuid::new_v4(), 204, "B dependent identity");
        {
            let state = match app.active_tab_mut().layout.find_pane_mut(pane_id) {
                Some(Pane::Issues(state)) => state,
                _ => panic!("Issues pane"),
            };
            state.transient.in_flight.clear();
            state.local.selected_issue_id = Some(a_id);
            for kind in [
                IssueWorkspaceDataKind::SelectedIssue,
                IssueWorkspaceDataKind::BlockedBy,
                IssueWorkspaceDataKind::Blocks,
                IssueWorkspaceDataKind::Events,
            ] {
                assert_eq!(
                    state.begin_request(kind, inspector_identity(kind, a_id)),
                    Some(1)
                );
            }
            state.local.selected_issue_id = Some(b_id);
            for kind in [
                IssueWorkspaceDataKind::SelectedIssue,
                IssueWorkspaceDataKind::BlockedBy,
                IssueWorkspaceDataKind::Blocks,
                IssueWorkspaceDataKind::Events,
            ] {
                assert_eq!(
                    state.begin_request(kind, inspector_identity(kind, b_id)),
                    None
                );
            }
        }

        let stale_payloads = [
            (
                IssueWorkspaceDataKind::SelectedIssue,
                IssueWorkspaceAsyncPayload::SelectedIssue {
                    requested_issue_id: a_id,
                    row: Some(fixture_row(a.clone())),
                },
            ),
            (
                IssueWorkspaceDataKind::BlockedBy,
                IssueWorkspaceAsyncPayload::Dependencies {
                    requested_issue_id: a_id,
                    direction: IssueDependencyDirectionV1::BlockedBy,
                    page_direction: PageDirectionV1::Forward,
                    cursor: None,
                    page: dependency_page(
                        project_id,
                        a_id,
                        a.clone(),
                        IssueDependencyDirectionV1::BlockedBy,
                    ),
                },
            ),
            (
                IssueWorkspaceDataKind::Blocks,
                IssueWorkspaceAsyncPayload::Dependencies {
                    requested_issue_id: a_id,
                    direction: IssueDependencyDirectionV1::Blocks,
                    page_direction: PageDirectionV1::Forward,
                    cursor: None,
                    page: dependency_page(
                        project_id,
                        a_id,
                        a.clone(),
                        IssueDependencyDirectionV1::Blocks,
                    ),
                },
            ),
            (
                IssueWorkspaceDataKind::Events,
                IssueWorkspaceAsyncPayload::Events {
                    requested_issue_id: a_id,
                    after_sequence: None,
                    page: IssueEventPageV1 {
                        events: vec![issue_event(&a, 1)],
                        next_after_sequence: None,
                    },
                },
            ),
        ];
        for (kind, payload) in stale_payloads {
            app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
                pane_id,
                project_id: Some(project_id),
                data_kind: kind,
                generation: 1,
                request_identity: inspector_identity(kind, a_id),
                outcome: Ok(payload),
            });
        }
        {
            let state = match app.active_tab().layout.find_pane(pane_id) {
                Some(Pane::Issues(state)) => state,
                _ => panic!("Issues pane"),
            };
            for kind in [
                IssueWorkspaceDataKind::SelectedIssue,
                IssueWorkspaceDataKind::BlockedBy,
                IssueWorkspaceDataKind::Blocks,
                IssueWorkspaceDataKind::Events,
            ] {
                assert_eq!(state.generation(kind), 3);
                assert_eq!(
                    state.request_identity(kind),
                    Some(&inspector_identity(kind, b_id))
                );
                assert!(state.transient.in_flight.contains(&kind));
            }
        }

        let current_payloads = [
            (
                IssueWorkspaceDataKind::SelectedIssue,
                IssueWorkspaceAsyncPayload::SelectedIssue {
                    requested_issue_id: b_id,
                    row: Some(fixture_row(b.clone())),
                },
            ),
            (
                IssueWorkspaceDataKind::BlockedBy,
                IssueWorkspaceAsyncPayload::Dependencies {
                    requested_issue_id: b_id,
                    direction: IssueDependencyDirectionV1::BlockedBy,
                    page_direction: PageDirectionV1::Forward,
                    cursor: None,
                    page: dependency_page(
                        project_id,
                        b_id,
                        b_blocker.clone(),
                        IssueDependencyDirectionV1::BlockedBy,
                    ),
                },
            ),
            (
                IssueWorkspaceDataKind::Blocks,
                IssueWorkspaceAsyncPayload::Dependencies {
                    requested_issue_id: b_id,
                    direction: IssueDependencyDirectionV1::Blocks,
                    page_direction: PageDirectionV1::Forward,
                    cursor: None,
                    page: dependency_page(
                        project_id,
                        b_id,
                        b_dependent.clone(),
                        IssueDependencyDirectionV1::Blocks,
                    ),
                },
            ),
            (
                IssueWorkspaceDataKind::Events,
                IssueWorkspaceAsyncPayload::Events {
                    requested_issue_id: b_id,
                    after_sequence: None,
                    page: IssueEventPageV1 {
                        events: vec![issue_event(&b, 9)],
                        next_after_sequence: None,
                    },
                },
            ),
        ];
        for (kind, payload) in current_payloads {
            app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
                pane_id,
                project_id: Some(project_id),
                data_kind: kind,
                generation: 3,
                request_identity: inspector_identity(kind, b_id),
                outcome: Ok(payload),
            });
        }
        let state = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state,
            _ => panic!("Issues pane"),
        };
        assert_eq!(state.transient.selected_issue_target, Some(b_id));
        assert_eq!(
            state
                .transient
                .selected_issue
                .as_ref()
                .map(|issue| issue.id),
            Some(b_id)
        );
        assert_eq!(state.transient.blocked_by_target, Some(b_id));
        assert_eq!(
            state.transient.blocked_by.as_ref().unwrap().items[0]
                .related_issue
                .title,
            "B blocker identity"
        );
        assert_eq!(state.transient.blocks_target, Some(b_id));
        assert_eq!(
            state.transient.blocks.as_ref().unwrap().items[0]
                .related_issue
                .title,
            "B dependent identity"
        );
        assert_eq!(state.transient.events_target, Some(b_id));
        assert_eq!(state.transient.events[0].issue.id, b_id);
        assert_eq!(state.transient.events[0].sequence, 9);
    }

    #[tokio::test]
    async fn missing_selected_issue_clears_inspector_identity_and_exposes_recovery_state() {
        let mut app = with_session_list(0);
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        let issue = fixture_issue(project_id, issue_id, 205, "Disappearing Issue identity");
        install_issue_page(&mut app, pane_id, issue.clone());
        let generation = {
            let state = match app.active_tab_mut().layout.find_pane_mut(pane_id) {
                Some(Pane::Issues(state)) => state,
                _ => panic!("Issues pane"),
            };
            state.transient.selected_issue_target = Some(issue_id);
            state.transient.selected_issue = Some(issue.clone());
            state.transient.blocked_by_target = Some(issue_id);
            state.transient.blocked_by = Some(dependency_page(
                project_id,
                issue_id,
                fixture_issue(project_id, Uuid::new_v4(), 206, "Old blocker identity"),
                IssueDependencyDirectionV1::BlockedBy,
            ));
            state.transient.events_target = Some(issue_id);
            state.transient.events = vec![issue_event(&issue, 1)];
            state
                .begin_request(
                    IssueWorkspaceDataKind::SelectedIssue,
                    IssueWorkspaceRequestIdentity::Issue(issue_id),
                )
                .unwrap()
        };
        app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
            pane_id,
            project_id: Some(project_id),
            data_kind: IssueWorkspaceDataKind::SelectedIssue,
            generation,
            request_identity: IssueWorkspaceRequestIdentity::Issue(issue_id),
            outcome: Ok(IssueWorkspaceAsyncPayload::SelectedIssue {
                requested_issue_id: issue_id,
                row: None,
            }),
        });
        let state = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state,
            _ => panic!("Issues pane"),
        };
        assert_eq!(state.local.selected_issue_id, Some(issue_id));
        assert_eq!(state.transient.missing_selected_issue_id, Some(issue_id));
        assert_eq!(state.transient.selected_issue, None);
        assert_eq!(state.transient.blocked_by, None);
        assert!(state.transient.events.is_empty());
        assert_eq!(
            state.load_state(IssueWorkspaceDataKind::SelectedIssue),
            IssueWorkspaceLoadState::Error
        );
        assert_eq!(
            state.data_error(IssueWorkspaceDataKind::SelectedIssue),
            Some("SELECTED ISSUE UNAVAILABLE — refresh Local to recover")
        );
        assert_eq!(
            current_request_identity(state, IssueWorkspaceDataKind::BlockedBy),
            None
        );
        assert_eq!(
            current_request_identity(state, IssueWorkspaceDataKind::Events),
            None
        );
    }

    fn local_identity_race(
        mutate: impl FnOnce(&mut IssueWorkspaceState),
    ) -> IssueWorkspaceLocalRequestIdentity {
        let mut app = with_session_list(0);
        let project_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        let old_identity = {
            let state = match app.active_tab_mut().layout.find_pane_mut(pane_id) {
                Some(Pane::Issues(state)) => state,
                _ => panic!("Issues pane"),
            };
            state.transient.in_flight.clear();
            let identity = local_request_identity(project_id, state);
            assert!(
                state
                    .begin_request(
                        IssueWorkspaceDataKind::LocalPage,
                        IssueWorkspaceRequestIdentity::Local(identity.clone()),
                    )
                    .is_some()
            );
            mutate(state);
            let newest = local_request_identity(project_id, state);
            assert_eq!(
                state.begin_request(
                    IssueWorkspaceDataKind::LocalPage,
                    IssueWorkspaceRequestIdentity::Local(newest),
                ),
                None
            );
            identity
        };
        let generation = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state.generation(IssueWorkspaceDataKind::LocalPage),
            _ => panic!("Issues pane"),
        };
        app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
            pane_id,
            project_id: Some(project_id),
            data_kind: IssueWorkspaceDataKind::LocalPage,
            generation,
            request_identity: IssueWorkspaceRequestIdentity::Local(old_identity.clone()),
            outcome: Ok(IssueWorkspaceAsyncPayload::LocalPage {
                cursor: old_identity.cursor,
                direction: old_identity.direction,
                page: IssueWorkspacePageV1 {
                    rows: vec![IssueWorkspaceRowV1 {
                        issue: fixture_issue(project_id, Uuid::new_v4(), 301, "Old request row"),
                        readiness: IssueWorkspaceReadinessV1::Ready,
                        open_blocker_count: 0,
                        dependent_count: 0,
                    }],
                    previous_cursor: None,
                    next_cursor: None,
                },
            }),
        });
        let state = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state,
            _ => panic!("Issues pane"),
        };
        assert!(state.transient.current_page.is_none());
        assert!(
            state
                .transient
                .in_flight
                .contains(&IssueWorkspaceDataKind::LocalPage)
        );
        match state
            .request_identity(IssueWorkspaceDataKind::LocalPage)
            .cloned()
            .unwrap()
        {
            IssueWorkspaceRequestIdentity::Local(identity) => identity,
            _ => panic!("Local request identity"),
        }
    }

    #[tokio::test]
    async fn local_query_change_discards_inflight_page_and_restarts_from_start() {
        let identity = local_identity_race(|state| {
            state.local.filters.query = Some("new query identity".to_string());
            reset_local_pagination(state);
        });
        assert_eq!(
            identity.filters.query.as_deref(),
            Some("new query identity")
        );
        assert_eq!(identity.page_anchor, IssueWorkspacePageAnchor::Start);
        assert_eq!(identity.cursor, None);
    }

    #[tokio::test]
    async fn local_archive_change_discards_inflight_page_and_restarts_from_start() {
        let identity = local_identity_race(|state| {
            state.local.filters.archive = rsi_common::types::IssueArchiveFilterV1::Archived;
            reset_local_pagination(state);
        });
        assert_eq!(
            identity.filters.archive,
            rsi_common::types::IssueArchiveFilterV1::Archived
        );
        assert_eq!(identity.page_anchor, IssueWorkspacePageAnchor::Start);
    }

    #[tokio::test]
    async fn local_sort_change_discards_inflight_page_and_restarts_from_start() {
        let identity = local_identity_race(|state| {
            state.local.filters.sort =
                rsi_common::issue_workspace::IssueWorkspaceSortV1::PriorityAsc;
            reset_local_pagination(state);
        });
        assert_eq!(
            identity.filters.sort,
            rsi_common::issue_workspace::IssueWorkspaceSortV1::PriorityAsc
        );
        assert_eq!(identity.page_anchor, IssueWorkspacePageAnchor::Start);
    }

    #[tokio::test]
    async fn local_page_intent_discards_inflight_start_and_restarts_at_exact_end_direction() {
        let identity = local_identity_race(|state| {
            state.local.page_anchor = IssueWorkspacePageAnchor::End;
            state.transient.page_direction = Some(PageDirectionV1::Backward);
        });
        assert_eq!(identity.page_anchor, IssueWorkspacePageAnchor::End);
        assert_eq!(identity.direction, PageDirectionV1::Backward);
        assert_eq!(identity.cursor, None);
    }

    #[tokio::test]
    async fn per_kind_success_cannot_relabel_or_erase_local_failure() {
        let mut app = with_session_list(0);
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        {
            let state = match app.active_tab_mut().layout.find_pane_mut(pane_id) {
                Some(Pane::Issues(state)) => state,
                _ => panic!("Issues pane"),
            };
            state.transient.in_flight.clear();
            state.local.selected_issue_id = Some(issue_id);
            let local = state.data_state_mut(IssueWorkspaceDataKind::LocalPage);
            local.load_state = IssueWorkspaceLoadState::Error;
            local.error = Some("local page failed visibly".to_string());
            state
                .transient
                .generations
                .insert(IssueWorkspaceDataKind::SelectedIssue, 1);
        }
        app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
            pane_id,
            project_id: Some(project_id),
            data_kind: IssueWorkspaceDataKind::SelectedIssue,
            generation: 1,
            request_identity: IssueWorkspaceRequestIdentity::Issue(issue_id),
            outcome: Ok(IssueWorkspaceAsyncPayload::SelectedIssue {
                requested_issue_id: issue_id,
                row: Some(fixture_row(fixture_issue(
                    project_id,
                    issue_id,
                    401,
                    "Inspector success identity",
                ))),
            }),
        });
        let state = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state,
            _ => panic!("Issues pane"),
        };
        assert_eq!(
            state.load_state(IssueWorkspaceDataKind::LocalPage),
            IssueWorkspaceLoadState::Error
        );
        assert_eq!(
            state.data_error(IssueWorkspaceDataKind::LocalPage),
            Some("local page failed visibly")
        );
        assert_eq!(
            state.load_state(IssueWorkspaceDataKind::SelectedIssue),
            IssueWorkspaceLoadState::Fresh
        );
        assert_eq!(state.transient.selected_issue_target, Some(issue_id));
    }

    #[tokio::test]
    async fn saved_views_capture_mine_and_custom_filters_retain_every_bounded_value() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut app = with_session_list(0);
        let project_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id) {
            state.transient.in_flight.clear();
        }
        app.open_issue_filter_editor(pane_id, 0);
        for _ in 0..3 {
            app.handle_issue_workspace_editor_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
                .await;
        }
        for character in "jake".chars() {
            app.handle_issue_workspace_editor_key(KeyEvent::new(
                KeyCode::Char(character),
                KeyModifiers::NONE,
            ))
            .await;
        }
        app.handle_issue_workspace_editor_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL))
            .await;
        {
            let state = match app.active_tab().layout.find_pane(pane_id) {
                Some(Pane::Issues(state)) => state,
                _ => panic!("Issues pane"),
            };
            assert_eq!(state.local.saved_view, Some(IssueWorkspaceSavedView::Mine));
            assert_eq!(state.local.mine_assignee.as_deref(), Some("jake"));
            assert_eq!(state.local.filters.assignee.as_deref(), Some("jake"));
            assert_eq!(state.local.page_anchor, IssueWorkspacePageAnchor::Start);
        }

        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id) {
            state.transient.in_flight.clear();
        }
        app.open_issue_filter_editor(pane_id, 1);
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id)
            && let Some(editor) = &mut state.transient.editor
        {
            editor.active_field = 1;
            editor.dependency_text = "scheduler race".to_string();
            sync_editor_derived(editor);
            editor.active_field = 2;
            editor.dependency_text = "Open,Closed".to_string();
            sync_editor_derived(editor);
            editor.active_field = 3;
            editor.dependency_text = "1,4".to_string();
            sync_editor_derived(editor);
            editor.active_field = 4;
            cycle_filter_choice(editor, true);
            editor.active_field = 5;
            editor.dependency_text = "-".to_string();
            sync_editor_derived(editor);
            editor.active_field = 6;
            editor.dependency_text = "daemon,reliability".to_string();
            sync_editor_derived(editor);
            editor.active_field = 7;
            editor.dependency_text = "operator,finding".to_string();
            sync_editor_derived(editor);
            editor.active_field = 8;
            cycle_filter_choice(editor, true);
        }
        app.submit_issue_editor(pane_id, false);
        let state = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state,
            _ => panic!("Issues pane"),
        };
        assert_eq!(state.local.saved_view, None);
        assert_eq!(state.local.filters.query.as_deref(), Some("scheduler race"));
        assert_eq!(
            state.local.filters.statuses,
            vec![IssueStatus::Open, IssueStatus::Closed]
        );
        assert_eq!(state.local.filters.priorities, vec![1, 4]);
        assert_eq!(
            state.local.filters.readiness,
            rsi_common::issue_workspace::IssueWorkspaceReadinessFilterV1::Ready
        );
        assert!(state.local.filters.unassigned);
        assert_eq!(
            state.local.filters.labels_all,
            vec!["daemon", "reliability"]
        );
        assert_eq!(state.local.filters.provenance.len(), 2);
        assert_eq!(
            state.local.filters.archive,
            rsi_common::types::IssueArchiveFilterV1::Archived
        );
        assert_eq!(state.local.page_anchor, IssueWorkspacePageAnchor::Start);
    }

    #[tokio::test]
    async fn local_associated_session_selection_enters_exact_cached_and_recovered_session() {
        let mut app = with_session_list(1);
        let session_id = app.selected_session_id().unwrap();
        let recovered = app.sessions.get(&session_id).unwrap().session.clone();
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        app.sessions
            .get_mut(&session_id)
            .unwrap()
            .session
            .issue_tracker_id = Some(issue_id.to_string());
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        install_issue_page(
            &mut app,
            pane_id,
            fixture_issue(project_id, issue_id, 501, "Associated session issue"),
        );
        app.handle_issue_workspace_action(crate::action_registry::ActionId::IssueOpenSession)
            .await;
        assert!(matches!(
            app.active_tab().layout.find_pane(pane_id),
            Some(Pane::Issues(state))
                if state.local.selected_associated_session_id == Some(session_id)
        ));
        app.handle_issue_workspace_action(crate::action_registry::ActionId::IssueOpenSession)
            .await;
        assert!(matches!(
            app.active_tab().layout.find_pane(pane_id),
            Some(Pane::SessionDetail { session_id: actual }) if *actual == session_id
        ));

        let mut app = with_session_list(1);
        let session_id = app.selected_session_id().unwrap();
        let mut recovered = recovered;
        recovered.id = session_id;
        recovered.issue_tracker_id = Some(issue_id.to_string());
        app.sessions
            .get_mut(&session_id)
            .unwrap()
            .session
            .issue_tracker_id = Some(issue_id.to_string());
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        install_issue_page(
            &mut app,
            pane_id,
            fixture_issue(project_id, issue_id, 502, "Recovered session issue"),
        );
        app.handle_issue_workspace_action(crate::action_registry::ActionId::IssueOpenSession)
            .await;
        app.sessions.remove(&session_id);
        app.handle_issue_workspace_action(crate::action_registry::ActionId::IssueOpenSession)
            .await;
        let generation = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => {
                state.generation(IssueWorkspaceDataKind::AssociatedSession)
            }
            _ => panic!("Issues pane"),
        };
        app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
            pane_id,
            project_id: Some(project_id),
            data_kind: IssueWorkspaceDataKind::AssociatedSession,
            generation,
            request_identity: IssueWorkspaceRequestIdentity::AssociatedSession(session_id),
            outcome: Ok(IssueWorkspaceAsyncPayload::AssociatedSession {
                requested_session_id: session_id,
                session: recovered,
            }),
        });
        assert!(matches!(
            app.active_tab().layout.find_pane(pane_id),
            Some(Pane::SessionDetail { session_id: actual }) if *actual == session_id
        ));
        assert!(app.sessions.contains_key(&session_id));
    }

    #[tokio::test]
    async fn stale_editor_waits_for_newer_latest_disables_save_and_rebases_with_new_key() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut app = with_session_list(0);
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        install_issue_page(
            &mut app,
            pane_id,
            fixture_issue(project_id, issue_id, 601, "Immutable Base title"),
        );
        app.open_issue_edit_editor(pane_id, 0);
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id)
            && let Some(editor) = &mut state.transient.editor
        {
            editor.title = "Retained Draft title".to_string();
            editor.dirty = true;
        }
        app.submit_issue_editor(pane_id, false);
        let (generation, request_identity, original_key) =
            match app.active_tab().layout.find_pane(pane_id) {
                Some(Pane::Issues(state)) => {
                    let editor = state.transient.editor.as_ref().unwrap();
                    (
                        state.generation(IssueWorkspaceDataKind::Mutation),
                        state
                            .request_identity(IssueWorkspaceDataKind::Mutation)
                            .cloned()
                            .unwrap(),
                        editor.retry_key.clone(),
                    )
                }
                _ => panic!("Issues pane"),
            };
        app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
            pane_id,
            project_id: Some(project_id),
            data_kind: IssueWorkspaceDataKind::Mutation,
            generation,
            request_identity,
            outcome: Err(IssueWorkspaceAsyncError {
                message: "stale version".to_string(),
                access_denied: false,
                workspace: Some(IssueWorkspaceErrorV1 {
                    code: rsi_common::issue_workspace::IssueWorkspaceErrorCodeV1::StaleVersion,
                    issue_id: Some(issue_id),
                    expected_row_version: Some(3),
                    actual_row_version: Some(4),
                    retryable: false,
                    next_action: "reload".to_string(),
                }),
            }),
        });
        let selected_generation = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => {
                let editor = state.transient.editor.as_ref().unwrap();
                assert!(editor.stale_conflict);
                assert_eq!(editor.title, "Retained Draft title");
                assert_eq!(
                    editor.base_issue.as_ref().unwrap().title,
                    "Immutable Base title"
                );
                assert_eq!(editor.retry_key, original_key);
                assert_eq!(editor.latest_issue, None);
                state.generation(IssueWorkspaceDataKind::SelectedIssue)
            }
            _ => panic!("Issues pane"),
        };
        let mut latest = fixture_issue(project_id, issue_id, 601, "Latest server title");
        latest.row_version = 4;
        app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
            pane_id,
            project_id: Some(project_id),
            data_kind: IssueWorkspaceDataKind::SelectedIssue,
            generation: selected_generation,
            request_identity: IssueWorkspaceRequestIdentity::Issue(issue_id),
            outcome: Ok(IssueWorkspaceAsyncPayload::SelectedIssue {
                requested_issue_id: issue_id,
                row: Some(fixture_row(latest)),
            }),
        });
        app.handle_issue_workspace_editor_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL))
            .await;
        {
            let state = match app.active_tab().layout.find_pane(pane_id) {
                Some(Pane::Issues(state)) => state,
                _ => panic!("Issues pane"),
            };
            let editor = state.transient.editor.as_ref().unwrap();
            assert_eq!(editor.retry_key, original_key);
            assert!(editor.error.as_deref().unwrap().contains("SAVE DISABLED"));
        }
        crate::event::step_once(
            &mut app,
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
        )
        .await;
        let state = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state,
            _ => panic!("Issues pane"),
        };
        let editor = state.transient.editor.as_ref().unwrap();
        assert!(matches!(
            editor.mode,
            IssueEditorMode::Edit { row_version: 4, .. }
        ));
        assert_ne!(editor.retry_key, original_key);
        assert_eq!(editor.title, "Retained Draft title");
        assert!(editor.error.as_deref().unwrap().contains("DRAFT REBASED"));
    }

    #[tokio::test]
    async fn help_round_trip_clears_dirty_reload_arm_before_latest_discard() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut app = with_session_list(0);
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        install_issue_page(
            &mut app,
            pane_id,
            fixture_issue(project_id, issue_id, 602, "Reload Base"),
        );
        app.open_issue_edit_editor(pane_id, 0);
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id)
            && let Some(editor) = &mut state.transient.editor
        {
            let mut latest = editor.base_issue.clone().unwrap();
            latest.row_version = 4;
            latest.title = "Reload Latest".to_string();
            editor.latest_issue = Some(latest);
            editor.stale_conflict = true;
            editor.title = "Dirty Draft".to_string();
            editor.dirty = true;
        }
        crate::event::step_once(&mut app, KeyEvent::from(KeyCode::Esc)).await;
        assert_eq!(
            issue_editor_of(&app, pane_id).text.mode_label(),
            "NORMAL",
            "Esc after the direct writes leaves the title at rest in normal mode, where ? is the editor's help"
        );
        assert_eq!(issue_editor_of(&app, pane_id).title, "Dirty Draft");
        let ctrl_l = KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL);
        crate::event::step_once(&mut app, ctrl_l).await;
        assert!(matches!(
            app.active_tab().layout.find_pane(pane_id),
            Some(Pane::Issues(state))
                if state.transient.editor.as_ref().is_some_and(|editor| editor.discard_armed)
        ));
        assert!(
            !app.handle_issue_workspace_editor_key(KeyEvent::new(
                KeyCode::Char('?'),
                KeyModifiers::NONE,
            ))
            .await
        );
        assert!(
            !issue_editor_of(&app, pane_id).discard_armed,
            "? at rest clears the discard arm"
        );
        assert_eq!(issue_editor_of(&app, pane_id).title, "Dirty Draft");
        crate::overlay::keybindings_help::open_contextual_help(&mut app);
        assert!(matches!(
            app.overlay,
            crate::types::OverlayState::KeybindingsHelp { .. }
        ));
        crate::overlay::keybindings_help::close_keybindings_help(&mut app);
        crate::event::step_once(&mut app, ctrl_l).await;
        assert!(matches!(
            app.active_tab().layout.find_pane(pane_id),
            Some(Pane::Issues(state))
                if state.transient.editor.as_ref().is_some_and(|editor| editor.discard_armed)
        ));
        crate::event::step_once(&mut app, ctrl_l).await;
        assert!(matches!(
            app.active_tab().layout.find_pane(pane_id),
            Some(Pane::Issues(state)) if state.transient.editor.is_none()
        ));
    }

    #[tokio::test]
    async fn async_local_result_under_help_preserves_exact_form_draft_and_focus() {
        let mut app = with_session_list(0);
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        app.open_issue_create_editor(pane_id);
        let (generation, request_identity) = {
            let state = match app.active_tab_mut().layout.find_pane_mut(pane_id) {
                Some(Pane::Issues(state)) => state,
                _ => panic!("Issues pane"),
            };
            state.transient.in_flight.clear();
            let editor = state.transient.editor.as_mut().unwrap();
            editor.title = "Help-retained draft identity".to_string();
            editor.body = "Help-retained draft body".to_string();
            editor.active_field = 1;
            editor.dirty = true;
            let identity =
                IssueWorkspaceRequestIdentity::Local(local_request_identity(project_id, state));
            let generation = state
                .begin_request(IssueWorkspaceDataKind::LocalPage, identity.clone())
                .unwrap();
            (generation, identity)
        };
        crate::overlay::keybindings_help::open_contextual_help(&mut app);
        assert!(matches!(
            app.overlay,
            crate::types::OverlayState::KeybindingsHelp { .. }
        ));
        app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
            pane_id,
            project_id: Some(project_id),
            data_kind: IssueWorkspaceDataKind::LocalPage,
            generation,
            request_identity,
            outcome: Ok(IssueWorkspaceAsyncPayload::LocalPage {
                cursor: None,
                direction: PageDirectionV1::Forward,
                page: IssueWorkspacePageV1 {
                    rows: vec![IssueWorkspaceRowV1 {
                        issue: fixture_issue(
                            project_id,
                            issue_id,
                            603,
                            "Fresh page applied behind help",
                        ),
                        readiness: IssueWorkspaceReadinessV1::Ready,
                        open_blocker_count: 0,
                        dependent_count: 0,
                    }],
                    previous_cursor: None,
                    next_cursor: None,
                },
            }),
        });
        crate::overlay::keybindings_help::close_keybindings_help(&mut app);
        let state = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state,
            _ => panic!("Issues pane"),
        };
        let editor = state.transient.editor.as_ref().unwrap();
        assert_eq!(editor.title, "Help-retained draft identity");
        assert_eq!(editor.body, "Help-retained draft body");
        assert_eq!(editor.active_field, 1);
        assert!(editor.dirty);
        assert_eq!(state.focus, IssueWorkspaceFocus::Table);
        assert_eq!(
            state
                .transient
                .current_page
                .as_ref()
                .and_then(|page| page.rows.first())
                .map(|row| (row.issue.id, row.issue.title.as_str())),
            Some((issue_id, "Fresh page applied behind help"))
        );
        assert_eq!(
            state.load_state(IssueWorkspaceDataKind::LocalPage),
            IssueWorkspaceLoadState::Fresh
        );
    }

    #[tokio::test]
    async fn dependency_picker_submits_exact_direction_and_keeps_server_error_visible() {
        let mut app = with_session_list(0);
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        let candidate_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        install_issue_page(
            &mut app,
            pane_id,
            fixture_issue(project_id, issue_id, 701, "Dependency source"),
        );
        app.open_issue_dependency_editor(pane_id);
        let generation = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => {
                state.generation(IssueWorkspaceDataKind::DependencyCandidates)
            }
            _ => panic!("Issues pane"),
        };
        app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
            pane_id,
            project_id: Some(project_id),
            data_kind: IssueWorkspaceDataKind::DependencyCandidates,
            generation,
            request_identity: IssueWorkspaceRequestIdentity::DependencyCandidates {
                issue_id,
                query: String::new(),
            },
            outcome: Ok(IssueWorkspaceAsyncPayload::DependencyCandidates {
                requested_issue_id: issue_id,
                query: String::new(),
                page: IssueWorkspacePageV1 {
                    rows: vec![IssueWorkspaceRowV1 {
                        issue: fixture_issue(project_id, candidate_id, 702, "Bounded candidate"),
                        readiness: IssueWorkspaceReadinessV1::Ready,
                        open_blocker_count: 0,
                        dependent_count: 0,
                    }],
                    previous_cursor: None,
                    next_cursor: None,
                },
            }),
        });
        app.submit_issue_editor(pane_id, false);
        let (mutation_generation, mutation_identity) =
            match app.active_tab().layout.find_pane(pane_id) {
                Some(Pane::Issues(state)) => {
                    assert!(matches!(
                        state.transient.pending_mutation,
                        Some(IssuePendingMutation::AddDependency(ref pending))
                            if pending.request.issue_id == issue_id
                                && pending.request.depends_on_id == candidate_id
                                && pending.origin_issue_id == issue_id
                                && pending.direction == IssueDependencyDirectionV1::BlockedBy
                    ));
                    (
                        state.generation(IssueWorkspaceDataKind::Mutation),
                        state
                            .request_identity(IssueWorkspaceDataKind::Mutation)
                            .cloned()
                            .unwrap(),
                    )
                }
                _ => panic!("Issues pane"),
            };
        app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
            pane_id,
            project_id: Some(project_id),
            data_kind: IssueWorkspaceDataKind::Mutation,
            generation: mutation_generation,
            request_identity: mutation_identity,
            outcome: Err(IssueWorkspaceAsyncError {
                message: "dependency cycle from server".to_string(),
                access_denied: false,
                workspace: Some(IssueWorkspaceErrorV1 {
                    code: rsi_common::issue_workspace::IssueWorkspaceErrorCodeV1::DependencyCycle,
                    issue_id: Some(issue_id),
                    expected_row_version: None,
                    actual_row_version: None,
                    retryable: false,
                    next_action: "choose another candidate".to_string(),
                }),
            }),
        });
        let state = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state,
            _ => panic!("Issues pane"),
        };
        let editor = state.transient.editor.as_ref().unwrap();
        assert_eq!(editor.dependency_issue_id, Some(candidate_id));
        assert_eq!(
            editor.dependency_candidates[0].issue.title,
            "Bounded candidate"
        );
        assert_eq!(
            editor.error.as_deref(),
            Some("dependency cycle from server")
        );
    }

    #[tokio::test]
    async fn dependency_picker_blocks_direction_reverses_exact_uuid_edge() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut app = with_session_list(0);
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        let candidate_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        install_issue_page(
            &mut app,
            pane_id,
            fixture_issue(project_id, issue_id, 703, "Dependency blocker"),
        );
        app.open_issue_dependency_editor(pane_id);
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id)
            && let Some(editor) = &mut state.transient.editor
        {
            editor.dependency_candidates = vec![IssueWorkspaceRowV1 {
                issue: fixture_issue(project_id, candidate_id, 704, "Dependent candidate"),
                readiness: IssueWorkspaceReadinessV1::Ready,
                open_blocker_count: 0,
                dependent_count: 0,
            }];
            editor.dependency_issue_id = Some(candidate_id);
        }
        app.handle_issue_workspace_editor_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
            .await;
        app.submit_issue_editor(pane_id, true);
        let state = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state,
            _ => panic!("Issues pane"),
        };
        assert!(matches!(
            state.transient.pending_mutation,
            Some(IssuePendingMutation::RemoveDependency(ref pending))
                if pending.request.issue_id == candidate_id
                    && pending.request.depends_on_id == issue_id
                    && pending.origin_issue_id == issue_id
                    && pending.direction == IssueDependencyDirectionV1::Blocks
        ));
    }

    #[tokio::test]
    async fn dependency_success_closes_picker_and_refetches_authoritative_graph_and_readiness() {
        let mut app = with_session_list(0);
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        let candidate_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        install_issue_page(
            &mut app,
            pane_id,
            fixture_issue(project_id, issue_id, 705, "Converging dependency source"),
        );
        app.open_issue_dependency_editor(pane_id);
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id)
            && let Some(editor) = &mut state.transient.editor
        {
            editor.dependency_candidates = vec![IssueWorkspaceRowV1 {
                issue: fixture_issue(
                    project_id,
                    candidate_id,
                    706,
                    "Converging dependency candidate",
                ),
                readiness: IssueWorkspaceReadinessV1::Ready,
                open_blocker_count: 0,
                dependent_count: 0,
            }];
            editor.dependency_issue_id = Some(candidate_id);
        }
        app.submit_issue_editor(pane_id, false);
        let (generation, request_identity) = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => (
                state.generation(IssueWorkspaceDataKind::Mutation),
                state
                    .request_identity(IssueWorkspaceDataKind::Mutation)
                    .cloned()
                    .unwrap(),
            ),
            _ => panic!("Issues pane"),
        };
        app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
            pane_id,
            project_id: Some(project_id),
            data_kind: IssueWorkspaceDataKind::Mutation,
            generation,
            request_identity,
            outcome: Ok(IssueWorkspaceAsyncPayload::DependencyMutation(
                IssueDependencyMutationResultV1 {
                    issue_id,
                    depends_on_id: candidate_id,
                    changed: true,
                },
            )),
        });
        let state = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state,
            _ => panic!("Issues pane"),
        };
        assert!(state.transient.editor.is_none());
        assert!(state.transient.pending_mutation.is_none());
        for kind in [
            IssueWorkspaceDataKind::SelectedIssue,
            IssueWorkspaceDataKind::BlockedBy,
            IssueWorkspaceDataKind::Blocks,
            IssueWorkspaceDataKind::Events,
        ] {
            assert!(state.transient.in_flight.contains(&kind));
            assert_eq!(
                state.request_identity(kind),
                Some(&inspector_identity(kind, issue_id))
            );
        }
        assert!(
            state
                .transient
                .in_flight
                .contains(&IssueWorkspaceDataKind::LocalPage)
        );
    }

    #[tokio::test]
    async fn uncertain_dependency_add_and_remove_keep_retry_and_refetch_authoritative_state() {
        for remove in [false, true] {
            let mut app = with_session_list(0);
            app.poll.connected = true;
            let project_id = Uuid::new_v4();
            let issue_id = Uuid::new_v4();
            let candidate_id = Uuid::new_v4();
            app.tabs[app.active_tab].project_id = Some(project_id);
            let pane_id = app.open_or_focus_issues();
            let issue = fixture_issue(
                project_id,
                issue_id,
                if remove { 708 } else { 707 },
                if remove {
                    "Dependency removal lost response"
                } else {
                    "Dependency addition lost response"
                },
            );
            let candidate = fixture_issue(
                project_id,
                candidate_id,
                if remove { 710 } else { 709 },
                "Authoritative dependency candidate",
            );
            install_issue_page(&mut app, pane_id, issue.clone());
            if remove
                && let Some(Pane::Issues(state)) =
                    app.active_tab_mut().layout.find_pane_mut(pane_id)
                && let Some(row) = state
                    .transient
                    .current_page
                    .as_mut()
                    .and_then(|page| page.rows.first_mut())
            {
                row.readiness = IssueWorkspaceReadinessV1::Blocked;
                row.open_blocker_count = 1;
            }
            let request = IssueDependencyMutationRequestV1 {
                project_id,
                issue_id,
                depends_on_id: candidate_id,
            };
            let pending = IssuePendingDependencyMutation {
                request,
                origin_issue_id: issue_id,
                direction: IssueDependencyDirectionV1::BlockedBy,
            };
            let frozen = if remove {
                IssuePendingMutation::RemoveDependency(pending)
            } else {
                IssuePendingMutation::AddDependency(pending)
            };
            let (generation, request_identity) =
                match app.active_tab_mut().layout.find_pane_mut(pane_id) {
                    Some(Pane::Issues(state)) => {
                        let identity =
                            IssueWorkspaceRequestIdentity::Mutation(mutation_identity(&frozen));
                        state.transient.pending_mutation = Some(frozen.clone());
                        let generation = state
                            .begin_request(IssueWorkspaceDataKind::Mutation, identity.clone())
                            .expect("mutation request");
                        (generation, identity)
                    }
                    _ => panic!("Issues pane"),
                };
            app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
                pane_id,
                project_id: Some(project_id),
                data_kind: IssueWorkspaceDataKind::Mutation,
                generation,
                request_identity,
                outcome: Err(IssueWorkspaceAsyncError {
                    message: "server committed but response was lost".to_string(),
                    access_denied: false,
                    workspace: None,
                }),
            });

            let (requests, local_generation, local_identity) =
                match app.active_tab().layout.find_pane(pane_id) {
                    Some(Pane::Issues(state)) => {
                        assert_eq!(state.transient.pending_mutation, Some(frozen.clone()));
                        assert!(state.transient.mutation_retry_error.as_deref().is_some_and(
                            |message| {
                                message
                                    .contains("OUTCOME UNKNOWN — authoritative readback scheduled")
                            }
                        ));
                        for kind in [
                            IssueWorkspaceDataKind::SelectedIssue,
                            IssueWorkspaceDataKind::BlockedBy,
                            IssueWorkspaceDataKind::Blocks,
                            IssueWorkspaceDataKind::Events,
                            IssueWorkspaceDataKind::LocalPage,
                        ] {
                            assert!(state.transient.in_flight.contains(&kind));
                        }
                        let inspector = [
                            IssueWorkspaceDataKind::SelectedIssue,
                            IssueWorkspaceDataKind::BlockedBy,
                            IssueWorkspaceDataKind::Blocks,
                            IssueWorkspaceDataKind::Events,
                        ]
                        .map(|kind| {
                            (
                                kind,
                                state.generation(kind),
                                state.request_identity(kind).cloned().unwrap(),
                            )
                        });
                        (
                            inspector,
                            state.generation(IssueWorkspaceDataKind::LocalPage),
                            state
                                .request_identity(IssueWorkspaceDataKind::LocalPage)
                                .cloned()
                                .unwrap(),
                        )
                    }
                    _ => panic!("Issues pane"),
                };

            for (kind, generation, identity) in requests {
                let payload = match kind {
                    IssueWorkspaceDataKind::SelectedIssue => {
                        IssueWorkspaceAsyncPayload::SelectedIssue {
                            requested_issue_id: issue_id,
                            row: Some(IssueWorkspaceRowV1 {
                                issue: issue.clone(),
                                readiness: if remove {
                                    IssueWorkspaceReadinessV1::Ready
                                } else {
                                    IssueWorkspaceReadinessV1::Blocked
                                },
                                open_blocker_count: if remove { 0 } else { 1 },
                                dependent_count: 0,
                            }),
                        }
                    }
                    IssueWorkspaceDataKind::BlockedBy => IssueWorkspaceAsyncPayload::Dependencies {
                        requested_issue_id: issue_id,
                        direction: IssueDependencyDirectionV1::BlockedBy,
                        page_direction: PageDirectionV1::Forward,
                        cursor: None,
                        page: if remove {
                            IssueDependencyPageV1 {
                                items: Vec::new(),
                                previous_cursor: None,
                                next_cursor: None,
                            }
                        } else {
                            dependency_page(
                                project_id,
                                issue_id,
                                candidate.clone(),
                                IssueDependencyDirectionV1::BlockedBy,
                            )
                        },
                    },
                    IssueWorkspaceDataKind::Blocks => IssueWorkspaceAsyncPayload::Dependencies {
                        requested_issue_id: issue_id,
                        direction: IssueDependencyDirectionV1::Blocks,
                        page_direction: PageDirectionV1::Forward,
                        cursor: None,
                        page: IssueDependencyPageV1 {
                            items: Vec::new(),
                            previous_cursor: None,
                            next_cursor: None,
                        },
                    },
                    IssueWorkspaceDataKind::Events => IssueWorkspaceAsyncPayload::Events {
                        requested_issue_id: issue_id,
                        after_sequence: None,
                        page: IssueEventPageV1 {
                            events: vec![issue_event(&issue, 4)],
                            next_after_sequence: None,
                        },
                    },
                    _ => unreachable!(),
                };
                app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
                    pane_id,
                    project_id: Some(project_id),
                    data_kind: kind,
                    generation,
                    request_identity: identity,
                    outcome: Ok(payload),
                });
            }
            let local_request = match local_identity.clone() {
                IssueWorkspaceRequestIdentity::Local(request) => request,
                _ => panic!("Local request identity"),
            };
            app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
                pane_id,
                project_id: Some(project_id),
                data_kind: IssueWorkspaceDataKind::LocalPage,
                generation: local_generation,
                request_identity: local_identity,
                outcome: Ok(IssueWorkspaceAsyncPayload::LocalPage {
                    cursor: local_request.cursor,
                    direction: local_request.direction,
                    page: IssueWorkspacePageV1 {
                        rows: vec![IssueWorkspaceRowV1 {
                            issue: issue.clone(),
                            readiness: if remove {
                                IssueWorkspaceReadinessV1::Ready
                            } else {
                                IssueWorkspaceReadinessV1::Blocked
                            },
                            open_blocker_count: if remove { 0 } else { 1 },
                            dependent_count: 0,
                        }],
                        previous_cursor: None,
                        next_cursor: None,
                    },
                }),
            });
            let state = match app.active_tab().layout.find_pane(pane_id) {
                Some(Pane::Issues(state)) => state,
                _ => panic!("Issues pane"),
            };
            assert_eq!(state.transient.pending_mutation, Some(frozen));
            assert!(state.transient.mutation_retry_error.is_some());
            assert_eq!(
                state
                    .transient
                    .current_page
                    .as_ref()
                    .and_then(|page| page.rows.first())
                    .map(|row| (row.issue.id, row.readiness, row.open_blocker_count)),
                Some((
                    issue_id,
                    if remove {
                        IssueWorkspaceReadinessV1::Ready
                    } else {
                        IssueWorkspaceReadinessV1::Blocked
                    },
                    if remove { 0 } else { 1 },
                ))
            );
            assert_eq!(
                state
                    .transient
                    .blocked_by
                    .as_ref()
                    .map(|page| page.items.len()),
                Some(if remove { 0 } else { 1 })
            );
            assert_eq!(state.transient.events.len(), 1);
        }
    }

    #[tokio::test]
    async fn uncertain_dependency_defers_replacement_and_fences_cursors() {
        for remove in [false, true] {
            for direction in [
                IssueDependencyDirectionV1::BlockedBy,
                IssueDependencyDirectionV1::Blocks,
            ] {
                let mut app = with_session_list(0);
                app.poll.connected = true;
                let project_id = Uuid::new_v4();
                let origin_id = Uuid::new_v4();
                let candidate_id = Uuid::new_v4();
                let replacement_id = Uuid::new_v4();
                let origin_blocked_by_cursor = IssueDependencyCursorV1 {
                    display_number: 730,
                    issue_id: Uuid::new_v4(),
                };
                let origin_blocks_cursor = IssueDependencyCursorV1 {
                    display_number: 731,
                    issue_id: Uuid::new_v4(),
                };
                let replacement_blocked_by_cursor = IssueDependencyCursorV1 {
                    display_number: 740,
                    issue_id: Uuid::new_v4(),
                };
                let replacement_blocks_cursor = IssueDependencyCursorV1 {
                    display_number: 741,
                    issue_id: Uuid::new_v4(),
                };
                app.tabs[app.active_tab].project_id = Some(project_id);
                let origin_tab = app.active_tab;
                let pane_id = app.open_or_focus_issues();
                let origin = fixture_issue(
                    project_id,
                    origin_id,
                    720,
                    "Immutable dependency reconciliation origin",
                );
                let candidate = fixture_issue(
                    project_id,
                    candidate_id,
                    721,
                    "Authoritative dependency relation",
                );
                let replacement = fixture_issue(
                    project_id,
                    replacement_id,
                    722,
                    "Ready-filter replacement selection",
                );
                install_issue_page(&mut app, pane_id, origin.clone());
                let request = match direction {
                    IssueDependencyDirectionV1::BlockedBy => IssueDependencyMutationRequestV1 {
                        project_id,
                        issue_id: origin_id,
                        depends_on_id: candidate_id,
                    },
                    IssueDependencyDirectionV1::Blocks => IssueDependencyMutationRequestV1 {
                        project_id,
                        issue_id: candidate_id,
                        depends_on_id: origin_id,
                    },
                };
                let pending = IssuePendingDependencyMutation {
                    request,
                    origin_issue_id: origin_id,
                    direction,
                };
                let frozen = if remove {
                    IssuePendingMutation::RemoveDependency(pending)
                } else {
                    IssuePendingMutation::AddDependency(pending)
                };
                let (generation, request_identity) = {
                    let state = match app.tabs[origin_tab].layout.find_pane_mut(pane_id) {
                        Some(Pane::Issues(state)) => state,
                        _ => panic!("Issues pane"),
                    };
                    state.local.filters.readiness =
                        rsi_common::issue_workspace::IssueWorkspaceReadinessFilterV1::Ready;
                    state.local.inspector_open = true;
                    state.focus = IssueWorkspaceFocus::Inspector;
                    let identity =
                        IssueWorkspaceRequestIdentity::Mutation(mutation_identity(&frozen));
                    state.transient.pending_mutation = Some(frozen.clone());
                    let generation = state
                        .begin_request(IssueWorkspaceDataKind::Mutation, identity.clone())
                        .expect("mutation request");
                    (generation, identity)
                };

                app.create_tab();
                assert_ne!(app.active_tab, origin_tab);
                app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
                    pane_id,
                    project_id: Some(project_id),
                    data_kind: IssueWorkspaceDataKind::Mutation,
                    generation,
                    request_identity,
                    outcome: Err(IssueWorkspaceAsyncError {
                        message: "server committed dependency but response was lost".to_string(),
                        access_denied: false,
                        workspace: None,
                    }),
                });

                let (inspector_requests, local_generation, local_identity) = {
                    let state = match app.tabs[origin_tab].layout.find_pane(pane_id) {
                        Some(Pane::Issues(state)) => state,
                        _ => panic!("Issues pane"),
                    };
                    assert_eq!(state.project_id, Some(project_id));
                    assert_eq!(state.transient.pending_mutation, Some(frozen.clone()));
                    let reconciliation = state
                        .transient
                        .dependency_reconciliation
                        .as_ref()
                        .expect("immutable dependency reconciliation");
                    assert_eq!(reconciliation.origin_issue_id, origin_id);
                    assert_eq!(reconciliation.direction, direction);
                    assert_eq!(
                        reconciliation.pending_kinds,
                        dependency_reconciliation_kinds().into_iter().collect()
                    );
                    let inspector = [
                        IssueWorkspaceDataKind::SelectedIssue,
                        IssueWorkspaceDataKind::BlockedBy,
                        IssueWorkspaceDataKind::Blocks,
                        IssueWorkspaceDataKind::Events,
                    ]
                    .map(|kind| {
                        assert!(state.transient.in_flight.contains(&kind));
                        assert_eq!(
                            state.request_identity(kind),
                            Some(&inspector_identity(kind, origin_id))
                        );
                        (
                            kind,
                            state.generation(kind),
                            state.request_identity(kind).cloned().unwrap(),
                        )
                    });
                    assert!(
                        state
                            .transient
                            .in_flight
                            .contains(&IssueWorkspaceDataKind::LocalPage)
                    );
                    (
                        inspector,
                        state.generation(IssueWorkspaceDataKind::LocalPage),
                        state
                            .request_identity(IssueWorkspaceDataKind::LocalPage)
                            .cloned()
                            .unwrap(),
                    )
                };

                let local_request = match local_identity.clone() {
                    IssueWorkspaceRequestIdentity::Local(identity) => identity,
                    _ => panic!("Local request identity"),
                };
                assert_eq!(local_request.project_id, project_id);
                assert_eq!(
                    local_request.filters.readiness,
                    rsi_common::issue_workspace::IssueWorkspaceReadinessFilterV1::Ready
                );
                app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
                    pane_id,
                    project_id: Some(project_id),
                    data_kind: IssueWorkspaceDataKind::LocalPage,
                    generation: local_generation,
                    request_identity: local_identity,
                    outcome: Ok(IssueWorkspaceAsyncPayload::LocalPage {
                        cursor: local_request.cursor,
                        direction: local_request.direction,
                        page: IssueWorkspacePageV1 {
                            rows: vec![fixture_row(replacement.clone())],
                            previous_cursor: None,
                            next_cursor: None,
                        },
                    }),
                });

                {
                    let state = match app.tabs[origin_tab].layout.find_pane(pane_id) {
                        Some(Pane::Issues(state)) => state,
                        _ => panic!("Issues pane"),
                    };
                    assert_eq!(state.local.selected_issue_id, Some(replacement_id));
                    let reconciliation = state
                        .transient
                        .dependency_reconciliation
                        .as_ref()
                        .expect("inspector readback still pending");
                    assert_eq!(reconciliation.origin_issue_id, origin_id);
                    assert_eq!(reconciliation.pending_kinds.len(), 4);
                    for kind in [
                        IssueWorkspaceDataKind::SelectedIssue,
                        IssueWorkspaceDataKind::BlockedBy,
                        IssueWorkspaceDataKind::Blocks,
                        IssueWorkspaceDataKind::Events,
                    ] {
                        assert_eq!(
                            current_request_identity(state, kind),
                            Some(inspector_identity(kind, origin_id))
                        );
                    }
                    assert!(state.transient.mutation_retry_error.as_deref().is_some_and(
                        |message| {
                            message.contains("OUTCOME UNKNOWN — authoritative readback scheduled")
                        }
                    ));
                }

                let readiness = if direction == IssueDependencyDirectionV1::BlockedBy && !remove {
                    IssueWorkspaceReadinessV1::Blocked
                } else {
                    IssueWorkspaceReadinessV1::Ready
                };
                for (index, (kind, generation, identity)) in
                    inspector_requests.into_iter().enumerate()
                {
                    let payload = match kind {
                        IssueWorkspaceDataKind::SelectedIssue => {
                            IssueWorkspaceAsyncPayload::SelectedIssue {
                                requested_issue_id: origin_id,
                                row: Some(IssueWorkspaceRowV1 {
                                    issue: origin.clone(),
                                    readiness,
                                    open_blocker_count: u32::from(
                                        readiness == IssueWorkspaceReadinessV1::Blocked,
                                    ),
                                    dependent_count: 0,
                                }),
                            }
                        }
                        IssueWorkspaceDataKind::BlockedBy => {
                            IssueWorkspaceAsyncPayload::Dependencies {
                                requested_issue_id: origin_id,
                                direction: IssueDependencyDirectionV1::BlockedBy,
                                page_direction: PageDirectionV1::Forward,
                                cursor: None,
                                page: {
                                    let mut page = if direction
                                        == IssueDependencyDirectionV1::BlockedBy
                                        && !remove
                                    {
                                        dependency_page(
                                            project_id,
                                            origin_id,
                                            candidate.clone(),
                                            IssueDependencyDirectionV1::BlockedBy,
                                        )
                                    } else {
                                        IssueDependencyPageV1 {
                                            items: Vec::new(),
                                            previous_cursor: None,
                                            next_cursor: None,
                                        }
                                    };
                                    page.next_cursor = Some(origin_blocked_by_cursor.clone());
                                    page
                                },
                            }
                        }
                        IssueWorkspaceDataKind::Blocks => {
                            IssueWorkspaceAsyncPayload::Dependencies {
                                requested_issue_id: origin_id,
                                direction: IssueDependencyDirectionV1::Blocks,
                                page_direction: PageDirectionV1::Forward,
                                cursor: None,
                                page: {
                                    let mut page = if direction
                                        == IssueDependencyDirectionV1::Blocks
                                        && !remove
                                    {
                                        dependency_page(
                                            project_id,
                                            origin_id,
                                            candidate.clone(),
                                            IssueDependencyDirectionV1::Blocks,
                                        )
                                    } else {
                                        IssueDependencyPageV1 {
                                            items: Vec::new(),
                                            previous_cursor: None,
                                            next_cursor: None,
                                        }
                                    };
                                    page.next_cursor = Some(origin_blocks_cursor.clone());
                                    page
                                },
                            }
                        }
                        IssueWorkspaceDataKind::Events => IssueWorkspaceAsyncPayload::Events {
                            requested_issue_id: origin_id,
                            after_sequence: None,
                            page: IssueEventPageV1 {
                                events: vec![issue_event(&origin, 5)],
                                next_after_sequence: Some(64),
                            },
                        },
                        _ => unreachable!(),
                    };
                    app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
                        pane_id,
                        project_id: Some(project_id),
                        data_kind: kind,
                        generation,
                        request_identity: identity,
                        outcome: Ok(payload),
                    });
                    if index < 3 {
                        let state = match app.tabs[origin_tab].layout.find_pane(pane_id) {
                            Some(Pane::Issues(state)) => state,
                            _ => panic!("Issues pane"),
                        };
                        assert_eq!(
                            state
                                .transient
                                .dependency_reconciliation
                                .as_ref()
                                .map(|value| value.origin_issue_id),
                            Some(origin_id)
                        );
                        assert!(
                            state
                                .transient
                                .mutation_retry_error
                                .as_deref()
                                .is_some_and(|message| message.contains("OUTCOME UNKNOWN"))
                        );
                    }
                }

                {
                    let state = match app.tabs[origin_tab].layout.find_pane(pane_id) {
                        Some(Pane::Issues(state)) => state,
                        _ => panic!("Issues pane"),
                    };
                    assert_eq!(state.local.selected_issue_id, Some(replacement_id));
                    assert_eq!(state.transient.pending_mutation, Some(frozen.clone()));
                    assert!(state.transient.dependency_reconciliation.is_none());
                    assert!(state.transient.mutation_retry_error.as_deref().is_some_and(
                        |message| {
                            message.contains("OUTCOME UNKNOWN — authoritative readback complete")
                        }
                    ));
                    assert_eq!(
                        state.transient.deferred_inspector_target,
                        Some(replacement_id)
                    );
                    assert_eq!(state.transient.selected_issue_target, Some(origin_id));
                    assert_eq!(state.transient.blocked_by_target, Some(origin_id));
                    assert_eq!(state.transient.blocks_target, Some(origin_id));
                    assert_eq!(state.transient.events_target, Some(origin_id));
                    assert_eq!(
                        state
                            .transient
                            .selected_issue
                            .as_ref()
                            .map(|issue| (issue.id, issue.title.as_str())),
                        Some((origin_id, "Immutable dependency reconciliation origin"))
                    );
                    let authoritative_relation = match direction {
                        IssueDependencyDirectionV1::BlockedBy => {
                            state.transient.blocked_by.as_ref().unwrap()
                        }
                        IssueDependencyDirectionV1::Blocks => {
                            state.transient.blocks.as_ref().unwrap()
                        }
                    };
                    assert_eq!(authoritative_relation.items.len(), usize::from(!remove));
                    if let Some(item) = authoritative_relation.items.first() {
                        assert_eq!(
                            (item.related_issue.id, item.related_issue.title.as_str()),
                            (candidate_id, "Authoritative dependency relation")
                        );
                    }
                }
                assert_ne!(app.active_tab, origin_tab);

                app.prev_tab();
                assert_eq!(app.active_tab, origin_tab);
                let origin_generation = match app.active_tab().layout.find_pane(pane_id) {
                    Some(Pane::Issues(state)) => {
                        state.generation(IssueWorkspaceDataKind::BlockedBy)
                    }
                    _ => panic!("Issues pane"),
                };
                app.navigate_issue_inspector_page(pane_id, true);
                let state = match app.active_tab().layout.find_pane(pane_id) {
                    Some(Pane::Issues(state)) => state,
                    _ => panic!("Issues pane"),
                };
                assert_eq!(
                    state.generation(IssueWorkspaceDataKind::BlockedBy),
                    origin_generation
                );
                assert_eq!(state.transient.blocked_by_target, Some(origin_id));

                app.issue_workspace_tick(now_ms());
                let replacement_requests = {
                    let state = match app.active_tab().layout.find_pane(pane_id) {
                        Some(Pane::Issues(state)) => state,
                        _ => panic!("Issues pane"),
                    };
                    assert_eq!(state.transient.deferred_inspector_target, None);
                    [
                        IssueWorkspaceDataKind::SelectedIssue,
                        IssueWorkspaceDataKind::BlockedBy,
                        IssueWorkspaceDataKind::Blocks,
                        IssueWorkspaceDataKind::Events,
                    ]
                    .map(|kind| {
                        assert!(state.transient.in_flight.contains(&kind));
                        assert_eq!(
                            state.request_identity(kind),
                            Some(&inspector_identity(kind, replacement_id))
                        );
                        (
                            kind,
                            state.generation(kind),
                            state.request_identity(kind).cloned().unwrap(),
                        )
                    })
                };

                for (kind, generation, identity) in replacement_requests {
                    let payload = match kind {
                        IssueWorkspaceDataKind::SelectedIssue => {
                            IssueWorkspaceAsyncPayload::SelectedIssue {
                                requested_issue_id: replacement_id,
                                row: Some(fixture_row(replacement.clone())),
                            }
                        }
                        IssueWorkspaceDataKind::BlockedBy => {
                            let mut page = dependency_page(
                                project_id,
                                replacement_id,
                                candidate.clone(),
                                IssueDependencyDirectionV1::BlockedBy,
                            );
                            page.next_cursor = Some(replacement_blocked_by_cursor.clone());
                            IssueWorkspaceAsyncPayload::Dependencies {
                                requested_issue_id: replacement_id,
                                direction: IssueDependencyDirectionV1::BlockedBy,
                                page_direction: PageDirectionV1::Forward,
                                cursor: None,
                                page,
                            }
                        }
                        IssueWorkspaceDataKind::Blocks => {
                            let mut page = dependency_page(
                                project_id,
                                replacement_id,
                                candidate.clone(),
                                IssueDependencyDirectionV1::Blocks,
                            );
                            page.next_cursor = Some(replacement_blocks_cursor.clone());
                            IssueWorkspaceAsyncPayload::Dependencies {
                                requested_issue_id: replacement_id,
                                direction: IssueDependencyDirectionV1::Blocks,
                                page_direction: PageDirectionV1::Forward,
                                cursor: None,
                                page,
                            }
                        }
                        IssueWorkspaceDataKind::Events => IssueWorkspaceAsyncPayload::Events {
                            requested_issue_id: replacement_id,
                            after_sequence: None,
                            page: IssueEventPageV1 {
                                events: vec![issue_event(&replacement, 96)],
                                next_after_sequence: Some(96),
                            },
                        },
                        _ => unreachable!(),
                    };
                    app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
                        pane_id,
                        project_id: Some(project_id),
                        data_kind: kind,
                        generation,
                        request_identity: identity,
                        outcome: Ok(payload),
                    });
                }

                for (section, expected_identity) in [
                    (
                        crate::types::IssueInspectorSection::BlockedBy,
                        IssueWorkspaceRequestIdentity::Dependency {
                            issue_id: replacement_id,
                            direction: IssueDependencyDirectionV1::BlockedBy,
                            page_direction: PageDirectionV1::Forward,
                            cursor: Some(replacement_blocked_by_cursor.clone()),
                        },
                    ),
                    (
                        crate::types::IssueInspectorSection::Blocks,
                        IssueWorkspaceRequestIdentity::Dependency {
                            issue_id: replacement_id,
                            direction: IssueDependencyDirectionV1::Blocks,
                            page_direction: PageDirectionV1::Forward,
                            cursor: Some(replacement_blocks_cursor.clone()),
                        },
                    ),
                    (
                        crate::types::IssueInspectorSection::Events,
                        IssueWorkspaceRequestIdentity::Events {
                            issue_id: replacement_id,
                            after_sequence: Some(96),
                        },
                    ),
                ] {
                    if let Some(Pane::Issues(state)) =
                        app.active_tab_mut().layout.find_pane_mut(pane_id)
                    {
                        state.local.inspector_section = section;
                    }
                    app.navigate_issue_inspector_page(pane_id, true);
                    let state = match app.active_tab().layout.find_pane(pane_id) {
                        Some(Pane::Issues(state)) => state,
                        _ => panic!("Issues pane"),
                    };
                    let kind = match section {
                        crate::types::IssueInspectorSection::BlockedBy => {
                            IssueWorkspaceDataKind::BlockedBy
                        }
                        crate::types::IssueInspectorSection::Blocks => {
                            IssueWorkspaceDataKind::Blocks
                        }
                        crate::types::IssueInspectorSection::Events => {
                            IssueWorkspaceDataKind::Events
                        }
                    };
                    assert_eq!(state.request_identity(kind), Some(&expected_identity));
                }

                let state = match app.active_tab().layout.find_pane(pane_id) {
                    Some(Pane::Issues(state)) => state,
                    _ => panic!("Issues pane"),
                };
                assert_eq!(state.transient.selected_issue_target, Some(replacement_id));
                assert_eq!(state.transient.blocked_by_target, Some(replacement_id));
                assert_eq!(state.transient.blocks_target, Some(replacement_id));
                assert_eq!(state.transient.events_target, Some(replacement_id));
                assert_eq!(state.transient.pending_mutation, Some(frozen));
            }
        }
    }

    fn clear_mutation_state(app: &mut App, pane_id: PaneId) {
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id) {
            state
                .transient
                .in_flight
                .remove(&IssueWorkspaceDataKind::Mutation);
            state.transient.pending_mutation = None;
            state.transient.editor = None;
        }
    }

    #[tokio::test]
    async fn archive_confirmation_enter_uses_registered_route_and_exact_terminal_uuid() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut app = with_session_list(0);
        app.poll.connected = true;
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        let mut terminal = fixture_issue(
            project_id,
            issue_id,
            800,
            "Registered archive confirmation identity",
        );
        terminal.status = IssueStatus::Closed;
        terminal.closed_at = Some(chrono::Utc::now());
        install_issue_page(&mut app, pane_id, terminal);

        crate::event::step_once(
            &mut app,
            KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT),
        )
        .await;
        let context = crate::action_registry::ActionContext::from_app(&app);
        assert_eq!(
            context.mode,
            crate::action_registry::ActionMode::PendingArchive
        );
        assert_eq!(
            crate::action_registry::request_for_key(
                &context,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            ),
            crate::action_registry::ActionAvailability::Available(
                crate::action_registry::ActionRequest::plain(
                    crate::action_registry::ActionId::IssueConfirmArchive,
                ),
            )
        );
        crate::event::step_once(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)).await;
        let state = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state,
            _ => panic!("Issues pane"),
        };
        assert_eq!(state.transient.archive_confirmation, None);
        assert!(matches!(
            state.transient.pending_mutation,
            Some(IssuePendingMutation::Archive(ref request))
                if request.project_id == project_id
                    && request.issue_id == issue_id
                    && request.expected_row_version == 3
        ));
        assert_eq!(
            state.transient.current_page.as_ref().unwrap().rows[0]
                .issue
                .title,
            "Registered archive confirmation identity"
        );
    }

    #[tokio::test]
    async fn dependency_action_opens_for_terminal_and_archived_store_authoritative_endpoints() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        for archived in [false, true] {
            let mut app = with_session_list(0);
            app.poll.connected = true;
            let project_id = Uuid::new_v4();
            let issue_id = Uuid::new_v4();
            app.tabs[app.active_tab].project_id = Some(project_id);
            let pane_id = app.open_or_focus_issues();
            let mut terminal = fixture_issue(
                project_id,
                issue_id,
                if archived { 812 } else { 811 },
                if archived {
                    "Archived dependency endpoint identity"
                } else {
                    "Terminal dependency endpoint identity"
                },
            );
            terminal.status = IssueStatus::Closed;
            terminal.closed_at = Some(chrono::Utc::now());
            terminal.archived_at = archived.then(chrono::Utc::now);
            install_issue_page(&mut app, pane_id, terminal.clone());

            crate::event::step_once(
                &mut app,
                KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE),
            )
            .await;
            let editor = match app.active_tab().layout.find_pane(pane_id) {
                Some(Pane::Issues(state)) => state
                    .transient
                    .editor
                    .as_ref()
                    .expect("dependency editor opens for Store-authoritative endpoint"),
                _ => panic!("Issues pane"),
            };
            assert!(matches!(
                editor.mode,
                IssueEditorMode::Dependency { issue_id: target } if target == issue_id
            ));
            let base = editor.base_issue.as_ref().expect("endpoint projection");
            assert_eq!(base.title, terminal.title);
            assert_eq!(base.archived_at.is_some(), archived);
        }
    }

    #[tokio::test]
    async fn inspector_navigation_updates_durable_scroll_without_resetting_table_offset() {
        let mut app = with_session_list(0);
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        install_issue_page(
            &mut app,
            pane_id,
            fixture_issue(project_id, issue_id, 813, "Durable scroll identity"),
        );
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id) {
            state.local.inspector_open = true;
            state.focus = IssueWorkspaceFocus::Inspector;
            state.local.scroll_offset = 4;
        }
        app.move_issue_selection(pane_id, 1);
        let state = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state,
            _ => panic!("Issues pane"),
        };
        assert_eq!(state.local.inspector_scroll_offset, 1);
        assert_eq!(state.local.scroll_offset, 4);
        assert_eq!(state.local.selected_issue_id, Some(issue_id));
        assert_eq!(
            state.transient.current_page.as_ref().unwrap().rows[0]
                .issue
                .title,
            "Durable scroll identity"
        );
    }

    #[tokio::test]
    async fn transport_failure_keeps_editor_and_retries_byte_identical_wire_envelope() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use tokio::io::{AsyncBufReadExt, BufReader};
        use tokio::net::UnixListener;

        let directory = crate::test_support::short_socket_dir("rsi-issue-mutation-retry-");
        let socket_path = directory.path().join("issue-mutation-retry.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();
        let (wire_tx, mut wire_rx) = tokio::sync::mpsc::unbounded_channel();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                wire_tx
                    .send(serde_json::from_str::<serde_json::Value>(line.trim()).unwrap())
                    .unwrap();
            }
        });

        let mut app = with_session_list(0);
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        app.client = crate::client::DaemonClient::new(socket_path);
        install_issue_page(
            &mut app,
            pane_id,
            fixture_issue(project_id, issue_id, 799, "Frozen retry Issue identity"),
        );
        app.open_issue_edit_editor(pane_id, 0);
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id)
            && let Some(editor) = &mut state.transient.editor
        {
            editor.title = "Frozen retry revised identity".to_string();
            editor.body = "Frozen retry body".to_string();
            editor.dirty = true;
        }
        app.submit_issue_editor(pane_id, false);
        let frozen = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state.transient.pending_mutation.clone().unwrap(),
            _ => panic!("Issues pane"),
        };
        let first_wire = tokio::time::timeout(std::time::Duration::from_secs(2), wire_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let first_event = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let event = app.issues_rx.recv().await.unwrap();
                if event.data_kind == IssueWorkspaceDataKind::Mutation {
                    break event;
                }
            }
        })
        .await
        .unwrap();
        app.apply_issue_workspace_event(first_event);

        app.handle_issue_workspace_editor_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .await;
        app.handle_issue_workspace_action(crate::action_registry::ActionId::IssueNew)
            .await;
        let state = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state,
            _ => panic!("Issues pane"),
        };
        assert_eq!(state.transient.pending_mutation, Some(frozen.clone()));
        let editor = state
            .transient
            .editor
            .as_ref()
            .expect("retry editor retained");
        assert_eq!(editor.title, "Frozen retry revised identity");
        assert!(
            editor
                .error
                .as_deref()
                .is_some_and(|error| error.contains("form cannot be replaced"))
        );

        app.handle_issue_workspace_editor_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL))
            .await;
        let second_wire = tokio::time::timeout(std::time::Duration::from_secs(2), wire_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            first_wire.get("method"),
            Some(&serde_json::json!("UpdateIssue"))
        );
        assert_eq!(second_wire.get("method"), first_wire.get("method"));
        assert_eq!(second_wire.get("params"), first_wire.get("params"));
        let frozen_json = match &frozen {
            IssuePendingMutation::Update(request) => serde_json::to_value(request).unwrap(),
            other => panic!("expected frozen update request, got {other:?}"),
        };
        assert_eq!(first_wire.get("params"), Some(&frozen_json));
        assert_eq!(
            first_wire
                .get("params")
                .and_then(|params| params.get("idempotency_key")),
            second_wire
                .get("params")
                .and_then(|params| params.get("idempotency_key"))
        );
        let second_event = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let event = app.issues_rx.recv().await.unwrap();
                if event.data_kind == IssueWorkspaceDataKind::Mutation {
                    break event;
                }
            }
        })
        .await
        .unwrap();
        app.apply_issue_workspace_event(second_event);
        assert!(matches!(
            app.active_tab().layout.find_pane(pane_id),
            Some(Pane::Issues(state))
                if state.transient.pending_mutation.as_ref() == Some(&frozen)
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn create_edit_metadata_archive_and_restore_actions_freeze_exact_requests() {
        let mut app = with_session_list(0);
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id) {
            state.transient.in_flight.clear();
        }

        app.open_issue_create_editor(pane_id);
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id)
            && let Some(editor) = &mut state.transient.editor
        {
            editor.title = "Created visible issue".to_string();
            editor.body = "Created visible body".to_string();
            editor.priority = Some(1);
            editor.assignee = Some("owner-a".to_string());
            editor.labels = vec!["created-label".to_string()];
        }
        app.submit_issue_editor(pane_id, false);
        assert!(matches!(
            app.active_tab().layout.find_pane(pane_id),
            Some(Pane::Issues(state))
                if matches!(
                    state.transient.pending_mutation,
                    Some(IssuePendingMutation::Create(ref request))
                        if request.title == "Created visible issue"
                            && request.body == "Created visible body"
                            && request.priority == Some(1)
                            && request.assignee.as_deref() == Some("owner-a")
                            && request.labels == vec!["created-label"]
                )
        ));

        clear_mutation_state(&mut app, pane_id);
        install_issue_page(
            &mut app,
            pane_id,
            fixture_issue(project_id, issue_id, 801, "Original edit identity"),
        );
        app.open_issue_edit_editor(pane_id, 0);
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id)
            && let Some(editor) = &mut state.transient.editor
        {
            editor.title = "Edited visible identity".to_string();
            editor.body = "Edited visible body".to_string();
            editor.priority = Some(4);
            editor.assignee = Some("owner-b".to_string());
            editor.labels = vec!["edited-label".to_string(), "audit".to_string()];
        }
        app.submit_issue_editor(pane_id, false);
        assert!(matches!(
            app.active_tab().layout.find_pane(pane_id),
            Some(Pane::Issues(state))
                if matches!(
                    state.transient.pending_mutation,
                    Some(IssuePendingMutation::Update(ref request))
                        if request.issue_id == issue_id
                            && request.expected_row_version == 3
                            && request.patch.title.as_deref() == Some("Edited visible identity")
                            && request.patch.body.as_deref() == Some("Edited visible body")
                            && request.patch.labels.as_deref() == Some(&["edited-label".to_string(), "audit".to_string()][..])
                )
        ));

        clear_mutation_state(&mut app, pane_id);
        let mut terminal = fixture_issue(project_id, issue_id, 801, "Terminal archive identity");
        terminal.status = IssueStatus::Closed;
        terminal.closed_at = Some(chrono::Utc::now());
        install_issue_page(&mut app, pane_id, terminal.clone());
        app.arm_issue_archive(pane_id);
        app.submit_archive_confirmation(pane_id);
        assert!(matches!(
            app.active_tab().layout.find_pane(pane_id),
            Some(Pane::Issues(state))
                if matches!(
                    state.transient.pending_mutation,
                    Some(IssuePendingMutation::Archive(ref request))
                        if request.issue_id == issue_id && request.expected_row_version == 3
                )
        ));

        clear_mutation_state(&mut app, pane_id);
        terminal.archived_at = Some(chrono::Utc::now());
        terminal.row_version = 4;
        install_issue_page(&mut app, pane_id, terminal);
        app.submit_restore(pane_id);
        assert!(matches!(
            app.active_tab().layout.find_pane(pane_id),
            Some(Pane::Issues(state))
                if matches!(
                    state.transient.pending_mutation,
                    Some(IssuePendingMutation::Restore(ref request))
                        if request.issue_id == issue_id && request.expected_row_version == 4
                )
        ));
    }

    #[tokio::test]
    async fn cancel_then_open_applies_authoritative_issue_and_both_visible_events() {
        let mut app = with_session_list(0);
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        install_issue_page(
            &mut app,
            pane_id,
            fixture_issue(project_id, issue_id, 802, "Cancel reopen identity"),
        );
        app.arm_issue_cancel(pane_id);
        app.submit_issue_cancel(pane_id);
        let (generation, identity) = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => (
                state.generation(IssueWorkspaceDataKind::Mutation),
                state
                    .request_identity(IssueWorkspaceDataKind::Mutation)
                    .cloned()
                    .unwrap(),
            ),
            _ => panic!("Issues pane"),
        };
        let mut cancelled = fixture_issue(project_id, issue_id, 802, "Cancel reopen identity");
        cancelled.status = IssueStatus::Cancelled;
        cancelled.closed_at = Some(chrono::Utc::now());
        cancelled.row_version = 4;
        app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
            pane_id,
            project_id: Some(project_id),
            data_kind: IssueWorkspaceDataKind::Mutation,
            generation,
            request_identity: identity,
            outcome: Ok(IssueWorkspaceAsyncPayload::Mutation(
                OperatorIssueMutationResultV1 {
                    issue: cancelled.clone(),
                    event: issue_event(&cancelled, 1),
                    deduplicated: false,
                },
            )),
        });
        app.open_issue_reopen_editor(pane_id);
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id)
            && let Some(editor) = &mut state.transient.editor
        {
            editor.status = Some(IssueStatus::Open);
            editor.dirty = true;
        }
        app.submit_issue_editor(pane_id, false);
        let (generation, identity) = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => {
                assert!(matches!(
                    state.transient.pending_mutation,
                    Some(IssuePendingMutation::Status(ref request))
                        if request.issue_id == issue_id
                            && request.status == IssueStatus::Open
                            && request.expected_row_version == 4
                ));
                (
                    state.generation(IssueWorkspaceDataKind::Mutation),
                    state
                        .request_identity(IssueWorkspaceDataKind::Mutation)
                        .cloned()
                        .unwrap(),
                )
            }
            _ => panic!("Issues pane"),
        };
        let mut reopened = cancelled;
        reopened.status = IssueStatus::Open;
        reopened.closed_at = None;
        reopened.row_version = 5;
        app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
            pane_id,
            project_id: Some(project_id),
            data_kind: IssueWorkspaceDataKind::Mutation,
            generation,
            request_identity: identity,
            outcome: Ok(IssueWorkspaceAsyncPayload::Mutation(
                OperatorIssueMutationResultV1 {
                    issue: reopened,
                    event: {
                        let mut event = issue_event(
                            &fixture_issue(project_id, issue_id, 802, "Cancel reopen identity"),
                            2,
                        );
                        event.issue.status = IssueStatus::Open;
                        event.issue.row_version = 5;
                        event
                    },
                    deduplicated: false,
                },
            )),
        });
        let state = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state,
            _ => panic!("Issues pane"),
        };
        assert_eq!(
            state
                .transient
                .selected_issue
                .as_ref()
                .map(|issue| issue.status),
            Some(IssueStatus::Open)
        );
        assert_eq!(
            state
                .transient
                .events
                .iter()
                .map(|event| event.sequence)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(
            state.transient.events[0].issue.status,
            IssueStatus::Cancelled
        );
        assert_eq!(state.transient.events[1].issue.status, IssueStatus::Open);
    }

    #[tokio::test]
    async fn same_identity_mutation_and_inspector_refresh_intents_restart_after_old_completion() {
        let mut app = with_session_list(0);
        app.poll.connected = true;
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        let issue = fixture_issue(project_id, issue_id, 901, "Newest mutation projection");
        install_issue_page(&mut app, pane_id, issue.clone());
        let local_identity = match app.active_tab_mut().layout.find_pane_mut(pane_id) {
            Some(Pane::Issues(state)) => {
                state.local.inspector_open = true;
                state.focus = IssueWorkspaceFocus::Inspector;
                state.transient.generations.clear();
                state.transient.desired_requests.clear();
                let identity =
                    IssueWorkspaceRequestIdentity::Local(local_request_identity(project_id, state));
                assert_eq!(
                    state.begin_request(IssueWorkspaceDataKind::LocalPage, identity.clone()),
                    Some(1)
                );
                let mutation = IssuePendingMutation::Status(UpdateIssueStatusV2RequestV1 {
                    project_id,
                    issue_id,
                    expected_row_version: issue.row_version,
                    idempotency_key: "same-identity-mutation".to_string(),
                    status: IssueStatus::InProgress,
                });
                state.transient.pending_mutation = Some(mutation.clone());
                assert_eq!(
                    state.begin_request(
                        IssueWorkspaceDataKind::Mutation,
                        IssueWorkspaceRequestIdentity::Mutation(mutation_identity(&mutation)),
                    ),
                    Some(1)
                );
                identity
            }
            _ => panic!("Issues pane"),
        };
        let mut updated = issue.clone();
        updated.status = IssueStatus::InProgress;
        updated.row_version += 1;
        let mutation_event = issue_event(&updated, 2);
        app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
            pane_id,
            project_id: Some(project_id),
            data_kind: IssueWorkspaceDataKind::Mutation,
            generation: 1,
            request_identity: IssueWorkspaceRequestIdentity::Mutation(
                "same-identity-mutation".to_string(),
            ),
            outcome: Ok(IssueWorkspaceAsyncPayload::Mutation(
                OperatorIssueMutationResultV1 {
                    issue: updated.clone(),
                    event: mutation_event,
                    deduplicated: false,
                },
            )),
        });
        let state = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state,
            _ => panic!("Issues pane"),
        };
        assert_eq!(state.generation(IssueWorkspaceDataKind::LocalPage), 2);
        assert!(
            state
                .transient
                .in_flight
                .contains(&IssueWorkspaceDataKind::LocalPage)
        );
        for kind in [
            IssueWorkspaceDataKind::SelectedIssue,
            IssueWorkspaceDataKind::BlockedBy,
            IssueWorkspaceDataKind::Blocks,
            IssueWorkspaceDataKind::Events,
        ] {
            assert_eq!(state.generation(kind), 1);
        }

        app.handle_issue_workspace_action(crate::action_registry::ActionId::IssueRefresh)
            .await;
        let state = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state,
            _ => panic!("Issues pane"),
        };
        assert_eq!(state.generation(IssueWorkspaceDataKind::LocalPage), 3);
        assert_eq!(state.generation(IssueWorkspaceDataKind::SelectedIssue), 2);

        app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
            pane_id,
            project_id: Some(project_id),
            data_kind: IssueWorkspaceDataKind::LocalPage,
            generation: 1,
            request_identity: local_identity.clone(),
            outcome: Ok(IssueWorkspaceAsyncPayload::LocalPage {
                cursor: None,
                direction: PageDirectionV1::Forward,
                page: IssueWorkspacePageV1 {
                    rows: vec![fixture_row(fixture_issue(
                        project_id,
                        Uuid::new_v4(),
                        902,
                        "Old completion must restart",
                    ))],
                    previous_cursor: None,
                    next_cursor: None,
                },
            }),
        });
        app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
            pane_id,
            project_id: Some(project_id),
            data_kind: IssueWorkspaceDataKind::SelectedIssue,
            generation: 1,
            request_identity: IssueWorkspaceRequestIdentity::Issue(issue_id),
            outcome: Ok(IssueWorkspaceAsyncPayload::SelectedIssue {
                requested_issue_id: issue_id,
                row: Some(fixture_row(fixture_issue(
                    project_id,
                    issue_id,
                    901,
                    "Old inspector completion",
                ))),
            }),
        });
        let state = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state,
            _ => panic!("Issues pane"),
        };
        assert_eq!(state.generation(IssueWorkspaceDataKind::LocalPage), 4);
        assert_eq!(state.generation(IssueWorkspaceDataKind::SelectedIssue), 3);
        assert_eq!(
            state
                .transient
                .selected_issue
                .as_ref()
                .map(|issue| &issue.title),
            Some(&updated.title)
        );
    }

    #[tokio::test]
    async fn inspector_bounded_page_actions_retain_dependency_and_event_cursors() {
        let mut app = with_session_list(0);
        app.poll.connected = true;
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        install_issue_page(
            &mut app,
            pane_id,
            fixture_issue(project_id, issue_id, 910, "Paged inspector identity"),
        );
        let next = IssueDependencyCursorV1 {
            display_number: 64,
            issue_id: Uuid::new_v4(),
        };
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id) {
            state.local.inspector_open = true;
            state.focus = IssueWorkspaceFocus::Inspector;
            state.local.inspector_section = crate::types::IssueInspectorSection::BlockedBy;
            state.transient.blocked_by_target = Some(issue_id);
            state.transient.blocked_by = Some(IssueDependencyPageV1 {
                items: Vec::new(),
                previous_cursor: None,
                next_cursor: Some(next.clone()),
            });
        }
        app.handle_issue_workspace_action(crate::action_registry::ActionId::IssueInspectorNextPage)
            .await;
        let (dependency_generation, dependency_identity) =
            match app.active_tab().layout.find_pane(pane_id) {
                Some(Pane::Issues(state)) => (
                    state.generation(IssueWorkspaceDataKind::BlockedBy),
                    state
                        .request_identity(IssueWorkspaceDataKind::BlockedBy)
                        .cloned()
                        .unwrap(),
                ),
                _ => panic!("Issues pane"),
            };
        assert_eq!(
            dependency_identity,
            IssueWorkspaceRequestIdentity::Dependency {
                issue_id,
                direction: IssueDependencyDirectionV1::BlockedBy,
                page_direction: PageDirectionV1::Forward,
                cursor: Some(next.clone()),
            }
        );
        let later = fixture_issue(project_id, Uuid::new_v4(), 265, "Dependency after first 64");
        app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
            pane_id,
            project_id: Some(project_id),
            data_kind: IssueWorkspaceDataKind::BlockedBy,
            generation: dependency_generation,
            request_identity: dependency_identity,
            outcome: Ok(IssueWorkspaceAsyncPayload::Dependencies {
                requested_issue_id: issue_id,
                direction: IssueDependencyDirectionV1::BlockedBy,
                page_direction: PageDirectionV1::Forward,
                cursor: Some(next),
                page: dependency_page(
                    project_id,
                    issue_id,
                    later.clone(),
                    IssueDependencyDirectionV1::BlockedBy,
                ),
            }),
        });
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id) {
            assert_eq!(
                state.transient.blocked_by.as_ref().unwrap().items[0]
                    .related_issue
                    .title,
                later.title
            );
            state.local.inspector_section = crate::types::IssueInspectorSection::Events;
            state.transient.events_target = Some(issue_id);
            state.transient.events_next_after_sequence = Some(64);
        }
        app.handle_issue_workspace_action(crate::action_registry::ActionId::IssueInspectorNextPage)
            .await;
        assert!(matches!(
            app.active_tab().layout.find_pane(pane_id),
            Some(Pane::Issues(state))
                if state.request_identity(IssueWorkspaceDataKind::Events)
                    == Some(&IssueWorkspaceRequestIdentity::Events {
                        issue_id,
                        after_sequence: Some(64),
                    })
        ));
    }

    #[tokio::test]
    async fn plain_enter_selects_filter_status_and_dependency_values_through_registered_keys() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut app = with_session_list(0);
        app.poll.connected = true;
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        install_issue_page(
            &mut app,
            pane_id,
            fixture_issue(project_id, issue_id, 920, "Form selection identity"),
        );

        crate::event::step_once(
            &mut app,
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE),
        )
        .await;
        crate::event::step_once(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)).await;
        crate::event::step_once(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)).await;
        assert!(matches!(
            app.active_tab().layout.find_pane(pane_id),
            Some(Pane::Issues(state))
                if state.transient.editor.as_ref().and_then(|editor| editor.error.as_deref())
                    == Some("Selected saved view: Ready")
        ));

        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id) {
            state.transient.editor = None;
            state.focus = IssueWorkspaceFocus::Table;
        }
        crate::event::step_once(
            &mut app,
            KeyEvent::new(KeyCode::Char('S'), KeyModifiers::SHIFT),
        )
        .await;
        crate::event::step_once(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)).await;
        crate::event::step_once(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)).await;
        assert!(matches!(
            app.active_tab().layout.find_pane(pane_id),
            Some(Pane::Issues(state))
                if state.transient.editor.as_ref().and_then(|editor| editor.error.as_deref())
                    == Some("Selected status: InProgress")
        ));

        let candidate_id = Uuid::new_v4();
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id) {
            state.transient.editor = None;
            state.focus = IssueWorkspaceFocus::Table;
        }
        crate::event::step_once(
            &mut app,
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE),
        )
        .await;
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id)
            && let Some(editor) = &mut state.transient.editor
        {
            editor.active_field = 2;
            editor.dependency_candidates = vec![fixture_row(fixture_issue(
                project_id,
                candidate_id,
                921,
                "Selected dependency candidate",
            ))];
            editor.dependency_selected_row = 0;
        }
        crate::event::step_once(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)).await;
        assert!(matches!(
            app.active_tab().layout.find_pane(pane_id),
            Some(Pane::Issues(state))
                if state.transient.editor.as_ref().is_some_and(|editor|
                    editor.dependency_issue_id == Some(candidate_id)
                        && editor.error.as_deref().is_some_and(|error|
                            error.contains("Selected dependency: #921 Selected dependency candidate")))
        ));
    }

    #[tokio::test]
    async fn unknown_project_create_definitively_releases_envelope_and_retains_visible_draft() {
        let mut app = with_session_list(0);
        let project_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id) {
            state.transient.in_flight.clear();
        }
        app.open_issue_create_editor(pane_id);
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id)
            && let Some(editor) = &mut state.transient.editor
        {
            editor.title = "Unknown project retained draft".to_string();
            editor.body = "Recoverable draft body".to_string();
            editor.dirty = true;
        }
        app.submit_issue_editor(pane_id, false);
        let (generation, identity) = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => (
                state.generation(IssueWorkspaceDataKind::Mutation),
                state
                    .request_identity(IssueWorkspaceDataKind::Mutation)
                    .cloned()
                    .unwrap(),
            ),
            _ => panic!("Issues pane"),
        };
        app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
            pane_id,
            project_id: Some(project_id),
            data_kind: IssueWorkspaceDataKind::Mutation,
            generation,
            request_identity: identity,
            outcome: Err(IssueWorkspaceAsyncError {
                message: "issue_workspace_error: project unavailable".to_string(),
                access_denied: false,
                workspace: Some(IssueWorkspaceErrorV1 {
                    code: rsi_common::issue_workspace::IssueWorkspaceErrorCodeV1::NotFoundInProject,
                    issue_id: Some(rsi_common::issue_workspace::operator_issue_create_id(
                        project_id,
                        "unknown-project-deterministic",
                    )),
                    expected_row_version: None,
                    actual_row_version: None,
                    retryable: false,
                    next_action: "refresh the project Issue list".to_string(),
                }),
            }),
        });
        let state = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state,
            _ => panic!("Issues pane"),
        };
        assert!(state.transient.pending_mutation.is_none());
        let editor = state.transient.editor.as_ref().expect("draft retained");
        assert_eq!(editor.title, "Unknown project retained draft");
        assert_eq!(editor.body, "Recoverable draft body");
        assert_eq!(
            editor.error.as_deref(),
            Some("issue_workspace_error: project unavailable")
        );
        assert!(!editor.submitted);
    }

    #[tokio::test]
    async fn cancel_archive_restore_transport_uncertainty_use_normal_identical_retry_route() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        for (variant, code) in [
            (
                "cancel",
                rsi_common::issue_workspace::IssueWorkspaceErrorCodeV1::InvalidTransition,
            ),
            (
                "archive",
                rsi_common::issue_workspace::IssueWorkspaceErrorCodeV1::NotTerminal,
            ),
            (
                "restore",
                rsi_common::issue_workspace::IssueWorkspaceErrorCodeV1::NotArchived,
            ),
        ] {
            let mut app = with_session_list(0);
            app.poll.connected = true;
            let project_id = Uuid::new_v4();
            let issue_id = Uuid::new_v4();
            app.tabs[app.active_tab].project_id = Some(project_id);
            let pane_id = app.open_or_focus_issues();
            let mut issue = fixture_issue(
                project_id,
                issue_id,
                930,
                &format!("{variant} immutable retry identity"),
            );
            if variant != "cancel" {
                issue.status = IssueStatus::Closed;
                issue.closed_at = Some(chrono::Utc::now());
            }
            if variant == "restore" {
                issue.archived_at = Some(chrono::Utc::now());
            }
            install_issue_page(&mut app, pane_id, issue);
            match variant {
                "cancel" => {
                    app.arm_issue_cancel(pane_id);
                    app.submit_issue_cancel(pane_id);
                }
                "archive" => {
                    app.arm_issue_archive(pane_id);
                    app.submit_archive_confirmation(pane_id);
                }
                "restore" => app.submit_restore(pane_id),
                _ => unreachable!(),
            }
            let (frozen, first_generation, identity) =
                match app.active_tab().layout.find_pane(pane_id) {
                    Some(Pane::Issues(state)) => (
                        state.transient.pending_mutation.clone().unwrap(),
                        state.generation(IssueWorkspaceDataKind::Mutation),
                        state
                            .request_identity(IssueWorkspaceDataKind::Mutation)
                            .cloned()
                            .unwrap(),
                    ),
                    _ => panic!("Issues pane"),
                };
            app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
                pane_id,
                project_id: Some(project_id),
                data_kind: IssueWorkspaceDataKind::Mutation,
                generation: first_generation,
                request_identity: identity.clone(),
                outcome: Err(IssueWorkspaceAsyncError {
                    message: format!("{variant} transport uncertain"),
                    access_denied: false,
                    workspace: None,
                }),
            });
            assert!(matches!(
                app.active_tab().layout.find_pane(pane_id),
                Some(Pane::Issues(state))
                    if state.transient.pending_mutation.as_ref() == Some(&frozen)
                        && state.transient.mutation_retry_error.as_deref().is_some_and(|error|
                            error.contains(&format!("{variant} transport uncertain")))
            ));
            crate::event::step_once(
                &mut app,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL),
            )
            .await;
            let retry_generation = match app.active_tab().layout.find_pane(pane_id) {
                Some(Pane::Issues(state)) => {
                    assert_eq!(state.transient.pending_mutation, Some(frozen.clone()));
                    assert_eq!(
                        state.request_identity(IssueWorkspaceDataKind::Mutation),
                        Some(&identity)
                    );
                    assert!(
                        state
                            .transient
                            .in_flight
                            .contains(&IssueWorkspaceDataKind::Mutation)
                    );
                    state.generation(IssueWorkspaceDataKind::Mutation)
                }
                _ => panic!("Issues pane"),
            };
            assert!(retry_generation > first_generation);
            app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
                pane_id,
                project_id: Some(project_id),
                data_kind: IssueWorkspaceDataKind::Mutation,
                generation: retry_generation,
                request_identity: identity,
                outcome: Err(IssueWorkspaceAsyncError {
                    message: format!("{variant} definitively rejected"),
                    access_denied: false,
                    workspace: Some(IssueWorkspaceErrorV1 {
                        code,
                        issue_id: Some(issue_id),
                        expected_row_version: Some(3),
                        actual_row_version: Some(4),
                        retryable: false,
                        next_action: "refresh the Issue".to_string(),
                    }),
                }),
            });
            assert!(matches!(
                app.active_tab().layout.find_pane(pane_id),
                Some(Pane::Issues(state))
                    if state.transient.pending_mutation.is_none()
                        && state.transient.mutation_retry_error.is_none()
                        && state.data_error(IssueWorkspaceDataKind::Mutation)
                            .is_some_and(|error| error.contains(&format!("{code:?}")))
            ));
            let state = match app.active_tab().layout.find_pane(pane_id) {
                Some(Pane::Issues(state)) => state,
                _ => panic!("Issues pane"),
            };
            let row = state
                .transient
                .current_page
                .as_ref()
                .and_then(|page| page.rows.first())
                .expect("authoritative row retained after definitive failure");
            assert_eq!(
                row.issue.title,
                format!("{variant} immutable retry identity")
            );
            assert_eq!(
                row.issue.status,
                if variant == "cancel" {
                    IssueStatus::Open
                } else {
                    IssueStatus::Closed
                }
            );
            assert_eq!(row.issue.archived_at.is_some(), variant == "restore");
            let notification = app.notifications.back().expect("definitive failure toast");
            assert!(notification.message.contains("ISSUE WRITE FAILED"));
            assert!(notification.message.contains(&format!("{code:?}")));
            assert!(
                notification
                    .message
                    .contains(&format!("{variant} definitively rejected"))
            );
        }
    }

    #[tokio::test]
    async fn normal_pane_stale_version_is_visible_and_preserves_issue_axes() {
        let mut app = with_session_list(0);
        app.poll.connected = true;
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        let issue = fixture_issue(project_id, issue_id, 931, "Stale cancel identity retained");
        install_issue_page(&mut app, pane_id, issue.clone());
        app.arm_issue_cancel(pane_id);
        app.submit_issue_cancel(pane_id);
        let (generation, identity) = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => (
                state.generation(IssueWorkspaceDataKind::Mutation),
                state
                    .request_identity(IssueWorkspaceDataKind::Mutation)
                    .cloned()
                    .unwrap(),
            ),
            _ => panic!("Issues pane"),
        };
        app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
            pane_id,
            project_id: Some(project_id),
            data_kind: IssueWorkspaceDataKind::Mutation,
            generation,
            request_identity: identity,
            outcome: Err(IssueWorkspaceAsyncError {
                message: "selected row version advanced".to_string(),
                access_denied: false,
                workspace: Some(IssueWorkspaceErrorV1 {
                    code: rsi_common::issue_workspace::IssueWorkspaceErrorCodeV1::StaleVersion,
                    issue_id: Some(issue_id),
                    expected_row_version: Some(3),
                    actual_row_version: Some(4),
                    retryable: false,
                    next_action: "refresh the Issue and retry".to_string(),
                }),
            }),
        });
        let state = match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state,
            _ => panic!("Issues pane"),
        };
        assert!(state.transient.pending_mutation.is_none());
        assert_eq!(state.local.selected_issue_id, Some(issue_id));
        let row = state
            .transient
            .current_page
            .as_ref()
            .and_then(|page| page.rows.first())
            .expect("authoritative row retained");
        assert_eq!(row.issue.title, "Stale cancel identity retained");
        assert_eq!(row.issue.status, IssueStatus::Open);
        assert!(row.issue.archived_at.is_none());
        assert!(
            state
                .data_error(IssueWorkspaceDataKind::Mutation)
                .is_some_and(|error| error.contains("StaleVersion"))
        );
        let notification = app.notifications.back().expect("stale failure toast");
        assert!(notification.message.contains("StaleVersion"));
        assert!(
            notification
                .message
                .contains("selected row version advanced")
        );
    }

    #[tokio::test]
    async fn the_operator_key_toggles_the_one_key_operator_filter() {
        use crate::action_registry::ActionId;
        let (mut app, _project_id, pane_id) = jump_app();
        assert!(
            app.handle_issue_workspace_action(ActionId::IssueOperatorFilter)
                .await
        );
        let filters = &issues_state(&app, pane_id).local.filters;
        assert!(filters.operator_only());
        assert_eq!(
            filters.labels_any,
            vec![
                "operator-request".to_string(),
                "operator-decision".to_string()
            ]
        );
        assert!(
            app.handle_issue_workspace_action(ActionId::IssueOperatorFilter)
                .await
        );
        let filters = &issues_state(&app, pane_id).local.filters;
        assert!(!filters.operator_only());
        assert!(filters.labels_any.is_empty());
    }

    #[tokio::test]
    async fn detail_keys_fold_sections_follow_related_issues_and_go_back() {
        use crate::action_registry::ActionId;
        let (mut app, project_id, pane_id) = jump_app();
        let mut issue = fixture_issue(project_id, Uuid::new_v4(), 7, "Parent");
        issue.body = "Intro mentions #9.\n\n## Handoff\nRESULT abc\n".to_string();
        install_issue_page(&mut app, pane_id, issue.clone());

        // The section opens, then the cursor moves on to the mentioned Issue.
        app.handle_issue_workspace_action(ActionId::IssueDetailActivate)
            .await;
        assert!(
            issues_state(&app, pane_id)
                .transient
                .detail_expanded
                .contains(&(issue.id, 1))
        );
        app.handle_issue_workspace_action(ActionId::IssueDetailNext)
            .await;
        assert_eq!(issues_state(&app, pane_id).transient.detail_cursor, 1);
        app.handle_issue_workspace_action(ActionId::IssueDetailNext)
            .await;
        assert_eq!(
            issues_state(&app, pane_id).transient.detail_cursor,
            0,
            "the cursor wraps"
        );
        app.handle_issue_workspace_action(ActionId::IssueDetailPrevious)
            .await;
        assert_eq!(issues_state(&app, pane_id).transient.detail_cursor, 1);

        // Following the link is the slice A jump, and remembers where we were.
        app.handle_issue_workspace_action(ActionId::IssueDetailActivate)
            .await;
        let state = issues_state(&app, pane_id);
        assert_eq!(
            state
                .transient
                .pending_number_jump
                .as_ref()
                .map(|jump| jump.number),
            Some(9)
        );
        assert_eq!(state.transient.detail_history, vec![7]);

        app.handle_issue_workspace_action(ActionId::IssueDetailBack)
            .await;
        let state = issues_state(&app, pane_id);
        assert_eq!(state.local.selected_issue_id, Some(issue.id));
        assert!(state.transient.detail_history.is_empty());
    }

    #[tokio::test]
    async fn a_stored_handoff_loads_collapsed_and_o_unfolds_it() {
        use crate::action_registry::ActionId;
        use crate::ui::issue_detail::{DetailItem, state_items};
        let (mut app, project_id, pane_id) = jump_app();
        let issue = fixture_issue(project_id, Uuid::new_v4(), 12, "Has a stored handoff");
        install_issue_page(&mut app, pane_id, issue.clone());
        let handoff = rsi_common::types::IssueHandoffV1 {
            sequence: 1,
            author_session_id: Uuid::new_v4(),
            body: "RESULT abc123 slice done\nTests green".to_string(),
            created_at: chrono::Utc::now(),
        };
        let identity = IssueWorkspaceRequestIdentity::Handoffs { issue_id: issue.id };
        let generation = match app.active_tab_mut().layout.find_pane_mut(pane_id) {
            Some(Pane::Issues(state)) => state
                .begin_request(IssueWorkspaceDataKind::Handoffs, identity.clone())
                .expect("no handoff read in flight"),
            _ => panic!("Issues pane"),
        };
        // A page read for another Issue is not applied to this inspector.
        app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
            pane_id,
            project_id: Some(project_id),
            data_kind: IssueWorkspaceDataKind::Handoffs,
            generation,
            request_identity: identity.clone(),
            outcome: Ok(IssueWorkspaceAsyncPayload::Handoffs {
                requested_issue_id: Uuid::new_v4(),
                page: ListIssueHandoffsResultV1 {
                    handoffs: vec![handoff.clone()],
                    next_after_sequence: None,
                    total: 1,
                },
            }),
        });
        assert!(issues_state(&app, pane_id).transient.handoffs.is_empty());

        // The mismatch restarts the read; answer the restarted one.
        let generation = issues_state(&app, pane_id).generation(IssueWorkspaceDataKind::Handoffs);
        app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
            pane_id,
            project_id: Some(project_id),
            data_kind: IssueWorkspaceDataKind::Handoffs,
            generation,
            request_identity: identity,
            outcome: Ok(IssueWorkspaceAsyncPayload::Handoffs {
                requested_issue_id: issue.id,
                page: ListIssueHandoffsResultV1 {
                    handoffs: vec![handoff.clone()],
                    next_after_sequence: None,
                    total: 1,
                },
            }),
        });
        let state = issues_state(&app, pane_id);
        assert_eq!(state.transient.handoffs, vec![handoff]);
        assert_eq!(state.transient.handoffs_target, Some(issue.id));
        assert_eq!(state_items(state), vec![DetailItem::Handoff(1)]);
        assert!(
            state.transient.detail_expanded.is_empty(),
            "a stored handoff starts collapsed"
        );

        let key = (issue.id, DetailItem::Handoff(1).fold_key());
        app.handle_issue_workspace_action(ActionId::IssueDetailActivate)
            .await;
        assert!(
            issues_state(&app, pane_id)
                .transient
                .detail_expanded
                .contains(&key)
        );
        app.handle_issue_workspace_action(ActionId::IssueDetailActivate)
            .await;
        assert!(
            !issues_state(&app, pane_id)
                .transient
                .detail_expanded
                .contains(&key)
        );
    }

    #[tokio::test]
    async fn going_back_with_no_history_says_so() {
        let (mut app, _project_id, pane_id) = jump_app();
        app.handle_issue_workspace_action(crate::action_registry::ActionId::IssueDetailBack)
            .await;
        assert!(
            app.notifications
                .back()
                .is_some_and(|notice| notice.message.contains("No earlier Issue"))
        );
        assert!(
            issues_state(&app, pane_id)
                .transient
                .detail_history
                .is_empty()
        );
    }

    fn issue_editor_of(app: &App, pane_id: PaneId) -> &IssueEditorState {
        match app.active_tab().layout.find_pane(pane_id) {
            Some(Pane::Issues(state)) => state.transient.editor.as_ref(),
            _ => None,
        }
        .expect("the editor is open")
    }

    /// Send `input` through the editor key path; `<Esc>`, `<Tab>`, `<CR>` and
    /// `<C-Enter>` name the keys that are not characters.
    async fn editor_keys(app: &mut App, input: &str) {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut rest = input;
        while !rest.is_empty() {
            let (code, modifiers, used) = if let Some(tail) = rest.strip_prefix("<Esc>") {
                (KeyCode::Esc, KeyModifiers::NONE, rest.len() - tail.len())
            } else if let Some(tail) = rest.strip_prefix("<Tab>") {
                (KeyCode::Tab, KeyModifiers::NONE, rest.len() - tail.len())
            } else if let Some(tail) = rest.strip_prefix("<CR>") {
                (KeyCode::Enter, KeyModifiers::NONE, rest.len() - tail.len())
            } else if let Some(tail) = rest.strip_prefix("<C-Enter>") {
                (
                    KeyCode::Enter,
                    KeyModifiers::CONTROL,
                    rest.len() - tail.len(),
                )
            } else if let Some(tail) = rest.strip_prefix("<C-r>") {
                (
                    KeyCode::Char('r'),
                    KeyModifiers::CONTROL,
                    rest.len() - tail.len(),
                )
            } else {
                let c = rest.chars().next().expect("a character");
                let modifiers = if c.is_uppercase() {
                    KeyModifiers::SHIFT
                } else {
                    KeyModifiers::NONE
                };
                (KeyCode::Char(c), modifiers, c.len_utf8())
            };
            app.handle_issue_workspace_editor_key(KeyEvent::new(code, modifiers))
                .await;
            rest = &rest[used..];
        }
    }

    #[tokio::test]
    async fn create_editor_edits_in_the_middle_of_a_word_undoes_and_saves_the_exact_text() {
        let mut app = with_session_list(0);
        let project_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id) {
            state.transient.in_flight.clear();
        }
        app.open_issue_create_editor(pane_id);

        // Title: insert mode at the end, then normal-mode edits in the middle.
        editor_keys(&mut app, "fix the bug<Esc>0wciwa<Esc>").await;
        assert_eq!(issue_editor_of(&app, pane_id).title, "fix a bug");
        editor_keys(&mut app, "u").await;
        assert_eq!(issue_editor_of(&app, pane_id).title, "fix the bug");
        editor_keys(&mut app, "0ciwmend<Esc>").await;
        assert_eq!(issue_editor_of(&app, pane_id).title, "mend the bug");
        // Re-enter insert mode at the end and keep typing.
        editor_keys(&mut app, "A!").await;
        assert_eq!(issue_editor_of(&app, pane_id).title, "mend the bug!");

        // Body: Enter is a new line in insert mode; edit the first line later.
        editor_keys(&mut app, "<Esc><Tab>first<CR>second<Esc>k0ciwone<Esc>").await;
        assert_eq!(issue_editor_of(&app, pane_id).body, "one\nsecond");
        assert!(issue_editor_of(&app, pane_id).dirty);

        // A one-line field never keeps a newline: Enter does nothing there.
        editor_keys(&mut app, "<Tab>2<CR>").await;
        assert_eq!(issue_editor_of(&app, pane_id).priority, Some(2));

        editor_keys(&mut app, "<C-Enter>").await;
        assert!(matches!(
            app.active_tab().layout.find_pane(pane_id),
            Some(Pane::Issues(state))
                if matches!(
                    state.transient.pending_mutation,
                    Some(IssuePendingMutation::Create(ref request))
                        if request.title == "mend the bug!"
                            && request.body == "one\nsecond"
                            && request.priority == Some(2)
                )
        ));
    }

    #[tokio::test]
    async fn edit_editor_changes_the_stored_text_in_place_and_saves_only_the_edit() {
        let mut app = with_session_list(0);
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id) {
            state.transient.in_flight.clear();
        }
        install_issue_page(
            &mut app,
            pane_id,
            fixture_issue(project_id, issue_id, 802, "Original edit identity"),
        );
        app.open_issue_edit_editor(pane_id, 0);
        assert_eq!(
            issue_editor_of(&app, pane_id).title,
            "Original edit identity"
        );
        editor_keys(&mut app, "<Esc>0wciwFixed<Esc>").await;
        assert_eq!(
            issue_editor_of(&app, pane_id).title,
            "Original Fixed identity"
        );
        editor_keys(&mut app, "<C-Enter>").await;
        assert!(matches!(
            app.active_tab().layout.find_pane(pane_id),
            Some(Pane::Issues(state))
                if matches!(
                    state.transient.pending_mutation,
                    Some(IssuePendingMutation::Update(ref request))
                        if request.issue_id == issue_id
                            && request.patch.title.as_deref() == Some("Original Fixed identity")
                )
        ));
    }

    /// The unsaved-changes guard after the textarea change (#3421): an edit in
    /// any Create field marks the editor dirty, the first Esc only leaves
    /// insert mode, Esc from normal mode warns and a third Esc discards.
    #[tokio::test]
    async fn every_create_textarea_edit_marks_the_editor_dirty_and_arms_the_discard_guard() {
        for field in 0..5 {
            let mut app = with_session_list(0);
            let project_id = Uuid::new_v4();
            app.tabs[app.active_tab].project_id = Some(project_id);
            let pane_id = app.open_or_focus_issues();
            app.open_issue_create_editor(pane_id);
            editor_keys(&mut app, &"<Tab>".repeat(field)).await;
            assert!(
                !issue_editor_of(&app, pane_id).dirty,
                "field {field}: moving between fields is not an edit"
            );
            editor_keys(&mut app, "1").await;
            assert!(
                issue_editor_of(&app, pane_id).dirty,
                "field {field}: a typed character marks the editor dirty"
            );
            editor_keys(&mut app, "<Esc>").await;
            assert_eq!(
                issue_editor_of(&app, pane_id).text.mode_label(),
                "NORMAL",
                "field {field}: the first Esc leaves insert mode"
            );
            assert!(issue_editor_of(&app, pane_id).error.is_none());
            editor_keys(&mut app, "<Esc>").await;
            assert_eq!(
                issue_editor_of(&app, pane_id).error.as_deref(),
                Some("UNSAVED CHANGES — Esc again to discard"),
                "field {field}: Esc from normal mode warns before discarding"
            );
            editor_keys(&mut app, "<Esc>").await;
            assert!(matches!(
                app.active_tab().layout.find_pane(pane_id),
                Some(Pane::Issues(state)) if state.transient.editor.is_none()
            ));
        }
    }

    /// A normal-mode operator (`x`) is an edit too: it marks an Edit form
    /// dirty, so leaving it warns first (#3421).
    #[tokio::test]
    async fn a_normal_mode_operator_marks_the_edit_editor_dirty() {
        let mut app = with_session_list(0);
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        install_issue_page(
            &mut app,
            pane_id,
            fixture_issue(project_id, issue_id, 803, "Dirty edit identity"),
        );
        app.open_issue_edit_editor(pane_id, 0);
        editor_keys(&mut app, "<Esc>").await;
        assert!(!issue_editor_of(&app, pane_id).dirty);
        editor_keys(&mut app, "0x").await;
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(editor.title, "irty edit identity");
        assert!(editor.dirty, "a normal-mode delete marks the editor dirty");
        editor_keys(&mut app, "<Esc>").await;
        assert_eq!(
            issue_editor_of(&app, pane_id).error.as_deref(),
            Some("UNSAVED CHANGES — Esc again to discard")
        );
    }

    #[tokio::test]
    async fn the_issue_title_stops_at_the_limit_with_a_hint_and_a_paste_is_cut() {
        let mut app = with_session_list(0);
        let project_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        app.open_issue_create_editor(pane_id);

        let limit = crate::form_text::ISSUE_TITLE_LIMIT;
        editor_keys(&mut app, &"a".repeat(limit - 1)).await;
        assert_eq!(
            issue_editor_of(&app, pane_id).title.chars().count(),
            limit - 1
        );
        assert!(issue_editor_of(&app, pane_id).error.is_none());
        editor_keys(&mut app, "bc").await;
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(editor.title.chars().count(), limit);
        assert!(editor.title.ends_with('b'));
        assert_eq!(
            editor.error.as_deref(),
            Some(crate::form_text::title_limit_hint().as_str())
        );

        // A paste into an emptied title is cut at the limit, with the hint.
        editor_keys(&mut app, "<Esc>dd").await;
        assert_eq!(issue_editor_of(&app, pane_id).title, "");
        editor_keys(&mut app, "i").await;
        assert!(app.paste_into_issue_editor(&"z".repeat(limit + 50)));
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(editor.title.chars().count(), limit);
        assert_eq!(
            editor.error.as_deref(),
            Some(crate::form_text::title_limit_hint().as_str())
        );

        // The body has no limit: it takes the same paste whole.
        editor_keys(&mut app, "<Esc><Tab>").await;
        assert!(app.paste_into_issue_editor(&"y".repeat(limit + 50)));
        assert_eq!(
            issue_editor_of(&app, pane_id).body.chars().count(),
            limit + 50
        );
    }

    fn create_form_app() -> (App, PaneId) {
        let mut app = with_session_list(0);
        app.tabs[app.active_tab].project_id = Some(Uuid::new_v4());
        let pane_id = app.open_or_focus_issues();
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id) {
            state.transient.in_flight.clear();
        }
        app.open_issue_create_editor(pane_id);
        (app, pane_id)
    }

    fn selected_issue_app(title: &str) -> (App, PaneId) {
        let mut app = with_session_list(0);
        let project_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        install_issue_page(
            &mut app,
            pane_id,
            fixture_issue(project_id, Uuid::new_v4(), 901, title),
        );
        (app, pane_id)
    }

    async fn question_mark_with_shift(app: &mut App) {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        crate::event::step_once(app, KeyEvent::new(KeyCode::Char('?'), KeyModifiers::SHIFT)).await;
    }

    async fn ctrl_alt_g(app: &mut App) {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        crate::event::step_once(
            app,
            KeyEvent::new(
                KeyCode::Char('g'),
                KeyModifiers::CONTROL | KeyModifiers::ALT,
            ),
        )
        .await;
    }

    fn help_is_open(app: &App) -> bool {
        matches!(
            app.overlay,
            crate::types::OverlayState::KeybindingsHelp { .. }
        )
    }

    fn no_overlay_is_open(app: &App) -> bool {
        matches!(app.overlay, crate::types::OverlayState::None)
    }

    fn field_cursor(app: &App, pane_id: PaneId) -> (usize, usize) {
        use rsi_tui_base::textarea_cursor::CursorPos;
        issue_editor_of(app, pane_id)
            .text
            .surface()
            .expect("the focused field has its text surface")
            .textarea
            .cursor_pos()
    }

    fn open_line_prefix(app: &App, pane_id: PaneId) -> Option<char> {
        issue_editor_of(app, pane_id)
            .text
            .surface()
            .and_then(|surface| surface.vim_state.cmdline.as_ref())
            .map(|line| line.prefix())
    }

    #[tokio::test]
    async fn a_question_mark_pressed_first_in_a_fresh_create_form_is_typed_into_the_title() {
        let (mut app, pane_id) = create_form_app();
        assert!(
            issue_editor_of(&app, pane_id).text.surface().is_none(),
            "no key has reached the title yet: its text surface is not loaded"
        );
        press(&mut app, "?").await;
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(
            editor.title, "?",
            "a fresh title is drawn in insert mode, so its first ? is text"
        );
        assert_eq!(editor.text.mode_label(), "INSERT");
        assert!(no_overlay_is_open(&app), "no help opens");
    }

    #[tokio::test]
    async fn in_insert_and_replace_mode_a_question_mark_with_or_without_shift_is_typed_into_the_title()
     {
        let (mut app, pane_id) = create_form_app();
        press(&mut app, "is it? yes?").await;
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(editor.title, "is it? yes?");
        assert_eq!(editor.text.mode_label(), "INSERT");
        assert!(no_overlay_is_open(&app), "a plain ? opens no help");

        let (mut app, pane_id) = create_form_app();
        press(&mut app, "is it").await;
        question_mark_with_shift(&mut app).await;
        press(&mut app, " yes").await;
        question_mark_with_shift(&mut app).await;
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(
            editor.title, "is it? yes?",
            "a ? that carries Shift is typed like the plain one"
        );
        assert_eq!(editor.text.mode_label(), "INSERT");
        assert_eq!(
            open_line_prefix(&app, pane_id),
            None,
            "and opens no search line"
        );
        assert!(no_overlay_is_open(&app), "a ? with Shift opens no help");

        let (mut app, pane_id) = create_form_app();
        press(&mut app, "abc<Esc>0R?").await;
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(editor.text.mode_label(), "REPLACE");
        assert_eq!(
            editor.title, "?bc",
            "in replace mode ? replaces the character under the cursor"
        );
        assert!(no_overlay_is_open(&app), "replace mode opens no help");
    }

    #[tokio::test]
    async fn a_question_mark_pressed_first_after_tab_into_the_body_is_typed_into_the_body() {
        let (mut app, pane_id) = create_form_app();
        press(&mut app, "<Tab>?").await;
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(editor.active_field, 1, "Tab moved to the body");
        assert_eq!(
            editor.body, "?",
            "the body just reached with Tab is drawn in insert mode, so ? is text"
        );
        assert_eq!(editor.title, "");
        assert!(no_overlay_is_open(&app), "no help opens");
    }

    #[tokio::test]
    async fn at_rest_in_normal_mode_a_question_mark_with_or_without_shift_opens_help_and_leaves_the_title()
     {
        let (mut app, pane_id) = create_form_app();
        press(&mut app, "abc<Esc>").await;
        assert_eq!(issue_editor_of(&app, pane_id).text.mode_label(), "NORMAL");
        assert_eq!(field_cursor(&app, pane_id), (0, 2));

        press(&mut app, "?").await;
        assert!(
            help_is_open(&app),
            "a plain ? at rest opens contextual help"
        );
        assert_eq!(issue_editor_of(&app, pane_id).title, "abc");
        assert_eq!(field_cursor(&app, pane_id), (0, 2));
        assert_eq!(open_line_prefix(&app, pane_id), None);

        crate::overlay::keybindings_help::close_keybindings_help(&mut app);
        assert!(no_overlay_is_open(&app));
        question_mark_with_shift(&mut app).await;
        assert!(
            help_is_open(&app),
            "a ? that carries Shift at rest opens contextual help too"
        );
        assert_eq!(issue_editor_of(&app, pane_id).title, "abc");
        assert_eq!(field_cursor(&app, pane_id), (0, 2));
        assert_eq!(
            open_line_prefix(&app, pane_id),
            None,
            "a ? that carries Shift opens no backward search line in the title"
        );
        assert_eq!(issue_editor_of(&app, pane_id).text.mode_label(), "NORMAL");
    }

    #[tokio::test]
    async fn a_question_mark_that_completes_a_half_typed_command_goes_to_the_title_and_opens_no_help()
     {
        let (mut app, pane_id) = create_form_app();
        press(&mut app, "ab?cd<Esc>").await;
        assert_eq!(issue_editor_of(&app, pane_id).title, "ab?cd");
        assert_eq!(field_cursor(&app, pane_id), (0, 4));

        press(&mut app, "0f?").await;
        assert_eq!(
            field_cursor(&app, pane_id),
            (0, 2),
            "f? puts the cursor on the ?"
        );
        assert!(no_overlay_is_open(&app), "f? opens no help");

        press(&mut app, "0t?").await;
        assert_eq!(
            field_cursor(&app, pane_id),
            (0, 1),
            "t? puts the cursor before the ?"
        );
        assert!(no_overlay_is_open(&app), "t? opens no help");

        press(&mut app, "0r?").await;
        assert_eq!(
            issue_editor_of(&app, pane_id).title,
            "?b?cd",
            "r? replaces the character under the cursor with ?"
        );
        assert!(no_overlay_is_open(&app), "r? opens no help");

        press(&mut app, "$d?").await;
        assert_eq!(
            open_line_prefix(&app, pane_id),
            Some('?'),
            "d? opens the backward search line for the motion of d, as in Vim"
        );
        assert!(no_overlay_is_open(&app), "d? opens no help");
        assert_eq!(issue_editor_of(&app, pane_id).title, "?b?cd");
        press(&mut app, "b<CR>").await;
        assert_eq!(
            issue_editor_of(&app, pane_id).title,
            "?d",
            "d?b and Enter delete from the b before the cursor up to the cursor, as in Vim"
        );
        assert_eq!(open_line_prefix(&app, pane_id), None);
        assert!(no_overlay_is_open(&app));
    }

    #[tokio::test]
    async fn with_a_selection_a_question_mark_opens_the_backward_search_line_and_no_help() {
        let (mut app, pane_id) = create_form_app();
        press(&mut app, "abc<Esc>v").await;
        assert_eq!(issue_editor_of(&app, pane_id).text.mode_label(), "VISUAL");
        press(&mut app, "?").await;
        assert_eq!(
            open_line_prefix(&app, pane_id),
            Some('?'),
            "with a selection the engine has the ?: its backward search line is open"
        );
        assert!(app.issue_editor_cmdline_open());
        assert!(no_overlay_is_open(&app), "no help opens");
        assert_eq!(issue_editor_of(&app, pane_id).title, "abc");
    }

    #[tokio::test]
    async fn in_standard_editing_a_question_mark_is_typed_and_ctrl_alt_g_opens_help_from_the_editor()
     {
        let (mut app, pane_id) = create_form_app();
        crate::settings::DaemonFeatureEntry::update_from_json(
            &mut app.daemon_features,
            &serde_json::json!({ "editing_mode": "standard" }),
        );
        assert!(app.standard_editing(), "Standard editing is on");
        press(&mut app, "a?b").await;
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(editor.title, "a?b", "Standard editing types the ?");
        assert_eq!(editor.text.mode_label(), "EDIT");
        assert!(no_overlay_is_open(&app), "a typed ? opens no help");
        ctrl_alt_g(&mut app).await;
        assert!(
            help_is_open(&app),
            "Ctrl-Alt-G opens contextual help from the editor in Standard editing"
        );
        assert_eq!(
            issue_editor_of(&app, pane_id).title,
            "a?b",
            "and leaves the draft as it was"
        );

        let (mut app, pane_id) = create_form_app();
        assert!(!app.standard_editing(), "Vim editing is on");
        press(&mut app, "ab").await;
        ctrl_alt_g(&mut app).await;
        assert!(
            help_is_open(&app),
            "Ctrl-Alt-G opens contextual help from insert mode in Vim editing"
        );
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(editor.title, "ab");
        assert_eq!(editor.text.mode_label(), "INSERT");
    }

    #[tokio::test]
    async fn on_a_field_that_is_not_text_a_question_mark_with_or_without_shift_opens_help() {
        let (mut app, pane_id) = create_form_app();
        app.open_issue_filter_editor(pane_id, 0);
        let choice = issue_editor_of(&app, pane_id).dependency_text.clone();
        assert!(
            issue_editor_of(&app, pane_id).text_field_spec().is_none(),
            "the saved view of the Filter form is a choice, not text"
        );
        press(&mut app, "?").await;
        assert!(help_is_open(&app), "a plain ? on the choice opens help");
        crate::overlay::keybindings_help::close_keybindings_help(&mut app);
        question_mark_with_shift(&mut app).await;
        assert!(
            help_is_open(&app),
            "a ? with Shift on the choice opens help"
        );
        assert_eq!(issue_editor_of(&app, pane_id).dependency_text, choice);

        let (mut app, pane_id) = selected_issue_app("Status identity");
        app.open_issue_status_editor(pane_id);
        assert!(
            matches!(
                issue_editor_of(&app, pane_id).mode,
                IssueEditorMode::Status { .. }
            ),
            "the Status form is open; it has no text field"
        );
        press(&mut app, "?").await;
        assert!(
            help_is_open(&app),
            "a plain ? in the Status form opens help"
        );
        crate::overlay::keybindings_help::close_keybindings_help(&mut app);
        question_mark_with_shift(&mut app).await;
        assert!(
            help_is_open(&app),
            "a ? with Shift in the Status form opens help"
        );
        assert_eq!(issue_editor_of(&app, pane_id).title, "Status identity");
    }

    #[tokio::test]
    async fn a_question_mark_is_typed_into_a_filter_text_field_and_into_the_dependency_text() {
        let (mut app, pane_id) = create_form_app();
        app.open_issue_filter_editor(pane_id, 1);
        press(&mut app, "a?b").await;
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(
            editor.dependency_text, "a?b",
            "the Filter form's search text takes the ?"
        );
        assert_eq!(
            editor
                .filter_draft
                .as_ref()
                .and_then(|filters| filters.query.as_deref()),
            Some("a?b")
        );
        assert!(
            no_overlay_is_open(&app),
            "no help opens over the Filter form"
        );

        let (mut app, pane_id) = selected_issue_app("Dependency source identity");
        app.open_issue_dependency_editor(pane_id);
        press(&mut app, "<Tab>a?b").await;
        let editor = issue_editor_of(&app, pane_id);
        assert!(matches!(editor.mode, IssueEditorMode::Dependency { .. }));
        assert_eq!(editor.active_field, 1, "Tab moved to the Dependency text");
        assert_eq!(
            editor.dependency_text, "a?b",
            "the Dependency text takes the ?"
        );
        assert!(
            no_overlay_is_open(&app),
            "no help opens over the Dependency form"
        );
    }

    #[tokio::test]
    async fn with_a_mutation_pending_the_editor_leaves_a_question_mark_to_help_even_in_insert_mode()
    {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let (mut app, pane_id) = create_form_app();
        editor_keys(&mut app, "abc<C-Enter>").await;
        assert!(
            issues_state(&app, pane_id)
                .transient
                .pending_mutation
                .is_some(),
            "the Create request is pending"
        );
        assert_eq!(
            issue_editor_of(&app, pane_id).text.mode_label(),
            "INSERT",
            "the title is still in insert mode"
        );
        for modifiers in [KeyModifiers::NONE, KeyModifiers::SHIFT] {
            assert!(
                !app.handle_issue_workspace_editor_key(KeyEvent::new(
                    KeyCode::Char('?'),
                    modifiers
                ))
                .await,
                "with a mutation pending the editor does not take ? ({modifiers:?})"
            );
            assert_eq!(issue_editor_of(&app, pane_id).title, "abc");
        }
    }

    #[tokio::test]
    async fn a_question_mark_typed_in_insert_mode_clears_the_discard_arm() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let (mut app, pane_id) = selected_issue_app("Reload Base");
        app.open_issue_edit_editor(pane_id, 0);
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id)
            && let Some(editor) = &mut state.transient.editor
        {
            let mut latest = editor.base_issue.clone().unwrap();
            latest.row_version = 4;
            latest.title = "Reload Latest".to_string();
            editor.latest_issue = Some(latest);
            editor.stale_conflict = true;
            editor.title = "Dirty Draft".to_string();
            editor.dirty = true;
        }
        let ctrl_l = KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL);
        crate::event::step_once(&mut app, ctrl_l).await;
        assert!(
            issue_editor_of(&app, pane_id).discard_armed,
            "Ctrl-L on a dirty stale draft arms the discard"
        );
        press(&mut app, "?").await;
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(
            editor.title, "Dirty Draft?",
            "the title was never left, so it is in insert mode and takes the ?"
        );
        assert!(
            !editor.discard_armed,
            "a ? typed in insert mode clears the discard arm"
        );
        assert!(no_overlay_is_open(&app), "no help opens");
    }

    const FORM_KEYS: &str = "Tab/Shift-Tab fields · Ctrl-Enter save · Esc cancel";
    const STATUS_KEYS: &str =
        "Tab/Shift-Tab fields · Enter select status · Ctrl-Enter save · Esc cancel";
    const FILTER_KEYS: &str =
        "Tab fields · ↑/↓ choices · Enter select · Ctrl-Enter apply · Esc cancel";
    const DEPENDENCY_KEYS: &str =
        "Tab fields · ↑/↓ choose · Enter select · Ctrl-Enter add · Ctrl-D remove · Esc cancel";

    fn with_help_pointer(keys: &str) -> String {
        format!("{keys} · ? help")
    }

    fn drawn_editor(
        app: &App,
        pane_id: PaneId,
        width: u16,
    ) -> (ratatui::buffer::Buffer, ratatui::layout::Rect) {
        use crate::ui::issues::editor_test_support::{draw_workspace, editor_inner};
        let mut state = issues_state(app, pane_id).clone();
        let screen = draw_workspace(app, &mut state, width, 40);
        let inner = editor_inner(&screen);
        (screen, inner)
    }

    fn drawn_editor_rows(app: &App, pane_id: PaneId, width: u16) -> Vec<String> {
        let (screen, inner) = drawn_editor(app, pane_id, width);
        crate::ui::issues::editor_test_support::rows_in(&screen, inner)
    }

    fn drawn_editor_border(app: &App, pane_id: PaneId) -> String {
        let (screen, inner) = drawn_editor(app, pane_id, 300);
        let border = ratatui::layout::Rect::new(inner.x - 1, inner.y - 1, inner.width + 2, 1);
        crate::ui::issues::editor_test_support::rows_in(&screen, border).remove(0)
    }

    fn keys_line(app: &App, pane_id: PaneId) -> String {
        let mut lines: Vec<String> = drawn_editor_rows(app, pane_id, 300)
            .into_iter()
            .filter(|row| row.starts_with("Tab"))
            .collect();
        assert_eq!(
            lines.len(),
            1,
            "at 300 columns the keys line of the hint is one row: {lines:?}"
        );
        lines.remove(0)
    }

    fn turn_standard_editing_on(app: &mut App) {
        crate::settings::DaemonFeatureEntry::update_from_json(
            &mut app.daemon_features,
            &serde_json::json!({ "editing_mode": "standard" }),
        );
        assert!(app.standard_editing(), "Standard editing is on");
    }

    #[tokio::test]
    async fn the_create_title_draws_the_help_pointer_exactly_when_the_next_question_mark_opens_help()
     {
        let (mut app, pane_id) = create_form_app();
        assert_eq!(
            keys_line(&app, pane_id),
            FORM_KEYS,
            "a fresh title is in insert mode: the hint is as it was before the pointer"
        );
        press(&mut app, "abc").await;
        assert_eq!(
            keys_line(&app, pane_id),
            FORM_KEYS,
            "insert mode: no pointer"
        );
        press(&mut app, "?").await;
        assert_eq!(issue_editor_of(&app, pane_id).title, "abc?");
        assert!(no_overlay_is_open(&app), "and the ? is typed");

        press(&mut app, "<Esc>").await;
        assert_eq!(issue_editor_of(&app, pane_id).text.mode_label(), "NORMAL");
        assert_eq!(
            keys_line(&app, pane_id),
            with_help_pointer(FORM_KEYS),
            "at rest in normal mode the keys line ends with the pointer"
        );
        press(&mut app, "?").await;
        assert!(help_is_open(&app), "and the ? opens help");
        assert_eq!(issue_editor_of(&app, pane_id).title, "abc?");

        let (mut app, pane_id) = create_form_app();
        press(&mut app, "abc<Esc>0R").await;
        assert_eq!(issue_editor_of(&app, pane_id).text.mode_label(), "REPLACE");
        assert_eq!(
            keys_line(&app, pane_id),
            FORM_KEYS,
            "replace mode: no pointer"
        );
        press(&mut app, "?").await;
        assert_eq!(issue_editor_of(&app, pane_id).title, "?bc");
        assert!(no_overlay_is_open(&app), "and the ? replaces a character");

        let (mut app, pane_id) = create_form_app();
        press(&mut app, "ab?cd<Esc>0f").await;
        assert_eq!(
            keys_line(&app, pane_id),
            FORM_KEYS,
            "a half-typed f: no pointer"
        );
        press(&mut app, "?").await;
        assert_eq!(field_cursor(&app, pane_id), (0, 2));
        assert!(no_overlay_is_open(&app), "and the ? completes the f");
        assert_eq!(
            keys_line(&app, pane_id),
            with_help_pointer(FORM_KEYS),
            "f? is complete: the title is at rest again and the pointer is back"
        );

        let (mut app, pane_id) = create_form_app();
        press(&mut app, "abc<Esc>v").await;
        assert_eq!(issue_editor_of(&app, pane_id).text.mode_label(), "VISUAL");
        assert_eq!(
            keys_line(&app, pane_id),
            FORM_KEYS,
            "a selection: no pointer"
        );
        press(&mut app, "?").await;
        assert_eq!(open_line_prefix(&app, pane_id), Some('?'));
        assert!(
            no_overlay_is_open(&app),
            "and the ? opens the backward search line"
        );
        assert_eq!(
            keys_line(&app, pane_id),
            FORM_KEYS,
            "the open search line: no pointer"
        );
    }

    #[tokio::test]
    async fn the_whole_screen_draws_the_help_pointer_for_a_title_at_rest_in_normal_mode() {
        use ratatui::{Terminal, backend::TestBackend};

        let (mut app, pane_id) = create_form_app();
        press(&mut app, "abc<Esc>").await;
        assert_eq!(issue_editor_of(&app, pane_id).text.mode_label(), "NORMAL");
        let mut terminal = Terminal::new(TestBackend::new(300, 40)).expect("test terminal");
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .expect("draw the whole screen");
        let screen = terminal.backend().buffer().clone();
        let rows = crate::ui::issues::editor_test_support::rows_in(&screen, screen.area);
        assert!(
            rows.iter()
                .any(|row| row
                    .contains("Tab/Shift-Tab fields · Ctrl-Enter save · Esc cancel · ? help")),
            "the screen the event loop draws has the pointer:\n{}",
            rows.join("\n")
        );
    }

    fn issues_pane_beside_a_second_pane_with_a_session_jumplist() -> (App, PaneId, Uuid) {
        let mut app = with_session_list(3);
        let order = app.filtered_session_order.clone();
        for id in &order {
            app.push_jumplist(*id);
        }
        app.jumplist_cursor = 1;
        let project_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        app.split_focused(crate::types::SplitDirection::Vertical);
        let pane_id = app.open_or_focus_issues();
        if let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id) {
            state.transient.in_flight.clear();
        }
        assert_eq!(
            app.active_tab().layout.leaf_ids().len(),
            2,
            "a second pane is beside the Issues pane, so a pane focus chord shows"
        );
        assert_eq!(
            (app.session_jumplist.len(), app.jumplist_cursor),
            (3, 1),
            "the session jumplist can move back and forward, so a jumplist chord shows"
        );
        (app, pane_id, project_id)
    }

    fn create_form_beside_a_second_pane() -> (App, PaneId) {
        let (mut app, pane_id, _) = issues_pane_beside_a_second_pane_with_a_session_jumplist();
        app.open_issue_create_editor(pane_id);
        (app, pane_id)
    }

    fn focus_jumplist_and_editor(app: &App) -> (PaneId, usize, bool) {
        (
            app.active_tab().focused_pane,
            app.jumplist_cursor,
            app.issue_editor_open(),
        )
    }

    async fn ctrl(app: &mut App, character: char) {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        crate::event::step_once(
            app,
            KeyEvent::new(KeyCode::Char(character), KeyModifiers::CONTROL),
        )
        .await;
    }

    async fn arrow(
        app: &mut App,
        code: crossterm::event::KeyCode,
        modifiers: crossterm::event::KeyModifiers,
    ) {
        crate::event::step_once(app, crossterm::event::KeyEvent::new(code, modifiers)).await;
    }

    #[tokio::test]
    async fn ctrl_o_typed_in_the_title_in_insert_mode_takes_one_command_there_and_the_session_jumplist_stays()
     {
        use crate::key_tables::{GLOBAL_KEY_INTERCEPTS, GlobalEffect, lookup};
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let ctrl_o = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
        assert_eq!(
            lookup(GLOBAL_KEY_INTERCEPTS, ctrl_o, |_| true).map(|row| row.effect),
            Some(GlobalEffect::JumpBack),
            "the global keys still have a row for Ctrl-O, read before the editor"
        );
        let (mut app, pane_id) = create_form_beside_a_second_pane();
        press(&mut app, "alpha beta").await;
        let before = focus_jumplist_and_editor(&app);
        assert_eq!(before, (pane_id, 1, true));
        crate::event::step_once(&mut app, ctrl_o).await;
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(
            editor.text.mode_label(),
            "(INSERT)",
            "the title's engine has the Ctrl-O and waits for its one command"
        );
        assert!(
            editor
                .text
                .surface()
                .is_some_and(|surface| surface.vim_state.ctrl_o.is_some()),
            "a CTRL-O command is awaited"
        );
        assert_eq!(editor.title, "alpha beta");
        assert_eq!(
            focus_jumplist_and_editor(&app),
            before,
            "the pane focus, the session jumplist cursor and the editor are as before the Ctrl-O"
        );
        assert_eq!(keys_line(&app, pane_id), FORM_KEYS);
        press(&mut app, "0").await;
        assert_eq!(
            issue_editor_of(&app, pane_id).text.mode_label(),
            "INSERT",
            "after its one motion the title is back in insert mode"
        );
        assert_eq!(
            field_cursor(&app, pane_id),
            (0, 0),
            "0 moved to the line start"
        );
        press(&mut app, "X").await;
        assert_eq!(issue_editor_of(&app, pane_id).title, "Xalpha beta");
        assert_eq!(focus_jumplist_and_editor(&app), before);
        assert!(no_overlay_is_open(&app));

        let (mut app, pane_id) = create_form_beside_a_second_pane();
        assert!(
            issue_editor_of(&app, pane_id).text.surface().is_none(),
            "a fresh form: no draw and no key has loaded the title's text surface"
        );
        let before = focus_jumplist_and_editor(&app);
        crate::event::step_once(&mut app, ctrl_o).await;
        assert_eq!(
            issue_editor_of(&app, pane_id).text.mode_label(),
            "(INSERT)",
            "a fresh title is drawn in insert mode, so a Ctrl-O typed first is the title's"
        );
        assert_eq!(focus_jumplist_and_editor(&app), before);
    }

    #[tokio::test]
    async fn after_ctrl_o_typed_in_the_title_no_pointer_is_drawn_and_a_question_mark_goes_to_the_title()
     {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let ctrl_o = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
        for modifiers in [KeyModifiers::NONE, KeyModifiers::SHIFT] {
            let question_mark = KeyEvent::new(KeyCode::Char('?'), modifiers);

            let (mut app, pane_id) = create_form_app();
            press(&mut app, "alpha beta").await;
            crate::event::step_once(&mut app, ctrl_o).await;
            assert_eq!(
                issue_editor_of(&app, pane_id).text.mode_label(),
                "(INSERT)",
                "a Ctrl-O typed in insert mode reaches the title"
            );
            let border = drawn_editor_border(&app, pane_id);
            assert!(
                border.contains(" Create Issue  (INSERT) "),
                "the border shows the mode CTRL-O waits in: {border}"
            );
            assert_eq!(
                keys_line(&app, pane_id),
                FORM_KEYS,
                "CTRL-O waits for its one command: no pointer ({modifiers:?})"
            );
            crate::event::step_once(&mut app, question_mark).await;
            assert!(no_overlay_is_open(&app), "no help opens ({modifiers:?})");
            assert_eq!(
                open_line_prefix(&app, pane_id),
                Some('?'),
                "the ? is the one command: the backward search line ({modifiers:?})"
            );
            assert_eq!(issue_editor_of(&app, pane_id).title, "alpha beta");
            assert_eq!(keys_line(&app, pane_id), FORM_KEYS, "the open line");
            press(&mut app, "alpha<CR>").await;
            assert_eq!(open_line_prefix(&app, pane_id), None);
            assert_eq!(
                issue_editor_of(&app, pane_id).text.mode_label(),
                "INSERT",
                "after Enter the title is back in insert mode ({modifiers:?})"
            );
            assert_eq!(field_cursor(&app, pane_id), (0, 0), "on the match");
            assert_eq!(keys_line(&app, pane_id), FORM_KEYS);
            assert_eq!(issue_editor_of(&app, pane_id).title, "alpha beta");

            let (mut app, pane_id) = create_form_app();
            press(&mut app, "alpha beta").await;
            crate::event::step_once(&mut app, ctrl_o).await;
            crate::event::step_once(&mut app, question_mark).await;
            assert_eq!(open_line_prefix(&app, pane_id), Some('?'));
            press(&mut app, "zq<Esc>").await;
            assert_eq!(open_line_prefix(&app, pane_id), None);
            assert_eq!(
                issue_editor_of(&app, pane_id).text.mode_label(),
                "INSERT",
                "after Esc on the line the title is back in insert mode ({modifiers:?})"
            );
            assert_eq!(field_cursor(&app, pane_id), (0, 10), "at the line end");
            assert_eq!(issue_editor_of(&app, pane_id).title, "alpha beta");
            assert!(no_overlay_is_open(&app));
            assert_eq!(keys_line(&app, pane_id), FORM_KEYS);
        }
    }

    #[tokio::test]
    async fn in_insert_mode_ctrl_h_deletes_in_the_title_and_ctrl_left_and_ctrl_right_move_by_word_there()
     {
        use crossterm::event::{KeyCode, KeyModifiers};

        let (mut app, pane_id) = create_form_beside_a_second_pane();
        press(&mut app, "alpha beta").await;
        let before = focus_jumplist_and_editor(&app);
        assert_eq!(before, (pane_id, 1, true));

        ctrl(&mut app, 'h').await;
        assert_eq!(
            issue_editor_of(&app, pane_id).title,
            "alpha bet",
            "Ctrl-H deleted the character before the cursor"
        );
        assert_eq!(
            focus_jumplist_and_editor(&app),
            before,
            "Ctrl-H did not move the pane focus"
        );

        arrow(&mut app, KeyCode::Left, KeyModifiers::CONTROL).await;
        assert_eq!(
            field_cursor(&app, pane_id),
            (0, 6),
            "Ctrl-Left moved to the start of the word"
        );
        press(&mut app, "X").await;
        assert_eq!(issue_editor_of(&app, pane_id).title, "alpha Xbet");
        arrow(&mut app, KeyCode::Left, KeyModifiers::CONTROL).await;
        arrow(&mut app, KeyCode::Left, KeyModifiers::CONTROL).await;
        assert_eq!(
            field_cursor(&app, pane_id),
            (0, 0),
            "two more Ctrl-Left reached the start of the title"
        );
        arrow(&mut app, KeyCode::Right, KeyModifiers::CONTROL).await;
        assert_eq!(
            field_cursor(&app, pane_id),
            (0, 6),
            "Ctrl-Right moved to the start of the next word"
        );
        press(&mut app, "Y").await;
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(editor.title, "alpha YXbet");
        assert_eq!(editor.text.mode_label(), "INSERT");
        assert_eq!(
            focus_jumplist_and_editor(&app),
            before,
            "no Ctrl-Left or Ctrl-Right moved the pane focus"
        );
    }

    #[tokio::test]
    async fn in_insert_mode_shift_up_and_shift_down_move_one_line_in_a_body_of_three_lines() {
        use crossterm::event::{KeyCode, KeyModifiers};

        let (mut app, pane_id) = create_form_beside_a_second_pane();
        press(&mut app, "<Tab>alpha<CR>bravo<CR>cargo").await;
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(editor.active_field, 1, "Tab moved to the body");
        assert_eq!(editor.body, "alpha\nbravo\ncargo");
        assert_eq!(editor.text.mode_label(), "INSERT");
        assert_eq!(field_cursor(&app, pane_id), (2, 5));
        let before = focus_jumplist_and_editor(&app);
        assert_eq!(before, (pane_id, 1, true));

        arrow(&mut app, KeyCode::Up, KeyModifiers::SHIFT).await;
        assert_eq!(
            field_cursor(&app, pane_id),
            (1, 5),
            "Shift-Up moved one line up"
        );
        arrow(&mut app, KeyCode::Up, KeyModifiers::SHIFT).await;
        assert_eq!(field_cursor(&app, pane_id), (0, 5), "and one more");
        arrow(&mut app, KeyCode::Down, KeyModifiers::SHIFT).await;
        assert_eq!(
            field_cursor(&app, pane_id),
            (1, 5),
            "Shift-Down moved one line down"
        );
        press(&mut app, "X").await;
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(editor.body, "alpha\nbravoX\ncargo");
        assert_eq!(editor.text.mode_label(), "INSERT");
        assert_eq!(
            focus_jumplist_and_editor(&app),
            before,
            "the pane focus, the session jumplist cursor and the editor are as before"
        );
    }

    #[tokio::test]
    async fn in_replace_mode_ctrl_h_puts_the_old_character_back_in_the_title_and_the_pane_focus_stays()
     {
        let (mut app, pane_id) = create_form_beside_a_second_pane();
        press(&mut app, "abc<Esc>0Rxy").await;
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(editor.text.mode_label(), "REPLACE");
        assert_eq!(editor.title, "xyc");
        assert_eq!(field_cursor(&app, pane_id), (0, 2));
        let before = focus_jumplist_and_editor(&app);
        assert_eq!(before, (pane_id, 1, true));

        ctrl(&mut app, 'h').await;
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(
            editor.title, "xbc",
            "Ctrl-H in replace mode put back the character the last typed one replaced"
        );
        assert_eq!(field_cursor(&app, pane_id), (0, 1));
        assert_eq!(editor.text.mode_label(), "REPLACE");
        assert_eq!(
            focus_jumplist_and_editor(&app),
            before,
            "Ctrl-H did not move the pane focus"
        );
    }

    #[tokio::test]
    async fn in_insert_mode_ctrl_i_types_nothing_into_the_title_and_does_not_move_the_session_jumplist()
     {
        let (mut app, pane_id) = create_form_beside_a_second_pane();
        press(&mut app, "abc").await;
        let before = focus_jumplist_and_editor(&app);
        assert_eq!(before, (pane_id, 1, true));

        ctrl(&mut app, 'i').await;
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(
            editor.title, "abc",
            "Ctrl-I typed no character into the title"
        );
        assert_eq!(field_cursor(&app, pane_id), (0, 3));
        assert_eq!(editor.text.mode_label(), "INSERT");
        assert_eq!(
            editor.active_field, 0,
            "Ctrl-I sent as its own key is not the form's Tab"
        );
        assert_eq!(
            focus_jumplist_and_editor(&app),
            before,
            "the session jumplist cursor did not move forward"
        );
        press(&mut app, "d").await;
        assert_eq!(
            issue_editor_of(&app, pane_id).title,
            "abcd",
            "the title goes on typing"
        );
    }

    fn make_the_edit_draft_stale_and_dirty(app: &mut App, pane_id: PaneId) {
        let Some(Pane::Issues(state)) = app.active_tab_mut().layout.find_pane_mut(pane_id) else {
            panic!("Issues pane");
        };
        let editor = state.transient.editor.as_mut().expect("the editor is open");
        let mut latest = editor
            .base_issue
            .clone()
            .expect("an Edit form has its base");
        latest.row_version = 4;
        latest.title = "Reload Latest".to_string();
        editor.latest_issue = Some(latest);
        editor.stale_conflict = true;
        editor.title = "Dirty Draft".to_string();
        editor.dirty = true;
    }

    #[tokio::test]
    async fn in_insert_mode_ctrl_l_does_nothing_on_a_draft_that_is_not_stale_and_is_still_the_reload_on_a_stale_one()
     {
        let (mut app, pane_id) = create_form_beside_a_second_pane();
        press(&mut app, "abc").await;
        let before = focus_jumplist_and_editor(&app);
        assert_eq!(before, (pane_id, 1, true));
        let notices = app.notifications.len();

        ctrl(&mut app, 'l').await;
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(editor.title, "abc", "Ctrl-L typed nothing");
        assert_eq!(field_cursor(&app, pane_id), (0, 3));
        assert_eq!(editor.text.mode_label(), "INSERT");
        assert_eq!(editor.error, None, "the form shows no message");
        assert_eq!(
            focus_jumplist_and_editor(&app),
            before,
            "Ctrl-L did not move the pane focus"
        );
        assert_eq!(
            app.notifications.len(),
            notices,
            "no notice: the key did not reach the registry's reload, which is for a stale draft"
        );
        assert!(
            !app.vim_machine_pending,
            "the key did not reach the vim keymap"
        );
        press(&mut app, "d").await;
        assert_eq!(issue_editor_of(&app, pane_id).title, "abcd");

        ctrl(&mut app, 'o').await;
        assert_eq!(issue_editor_of(&app, pane_id).text.mode_label(), "(INSERT)");
        ctrl(&mut app, 'l').await;
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(
            editor.text.mode_label(),
            "(INSERT)",
            "after Ctrl-O a Ctrl-L is taken as nothing too: the one command is still awaited"
        );
        assert_eq!(editor.title, "abcd");
        assert_eq!(focus_jumplist_and_editor(&app), before);
        assert_eq!(app.notifications.len(), notices);

        let (mut app, pane_id, project_id) =
            issues_pane_beside_a_second_pane_with_a_session_jumplist();
        install_issue_page(
            &mut app,
            pane_id,
            fixture_issue(project_id, Uuid::new_v4(), 903, "Reload Base"),
        );
        app.open_issue_edit_editor(pane_id, 0);
        make_the_edit_draft_stale_and_dirty(&mut app, pane_id);
        press(&mut app, "x").await;
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(editor.title, "Dirty Draftx");
        assert_eq!(editor.text.mode_label(), "INSERT");
        assert!(!editor.discard_armed);
        let before = focus_jumplist_and_editor(&app);
        assert_eq!(before, (pane_id, 1, true));

        ctrl(&mut app, 'l').await;
        let editor = issue_editor_of(&app, pane_id);
        assert!(
            editor.discard_armed,
            "on a dirty stale draft Ctrl-L typed in insert mode arms the reload"
        );
        assert_eq!(editor.title, "Dirty Draftx");
        assert_eq!(focus_jumplist_and_editor(&app), before);
        ctrl(&mut app, 'l').await;
        assert_eq!(
            focus_jumplist_and_editor(&app),
            (pane_id, 1, false),
            "the second Ctrl-L reloads: the form is closed and the pane focus has not moved"
        );
    }

    #[tokio::test]
    async fn at_rest_in_normal_mode_the_pane_focus_chords_run_from_the_issue_editor_and_a_jumplist_chord_is_refused_over_the_dirty_title()
     {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let focus_chords = [
            ("Ctrl-H", KeyCode::Char('h')),
            ("Ctrl-L", KeyCode::Char('l')),
            ("Ctrl-Left", KeyCode::Left),
            ("Ctrl-Right", KeyCode::Right),
        ];
        for (name, code) in focus_chords {
            let (mut app, pane_id) = create_form_beside_a_second_pane();
            press(&mut app, "abc<Esc>").await;
            assert_eq!(issue_editor_of(&app, pane_id).text.mode_label(), "NORMAL");
            crate::event::step_once(&mut app, KeyEvent::new(code, KeyModifiers::CONTROL)).await;
            assert_ne!(
                app.active_tab().focused_pane,
                pane_id,
                "{name} at rest in normal mode moves the pane focus"
            );
            let editor = issue_editor_of(&app, pane_id);
            assert_eq!(editor.title, "abc", "{name}: the draft is as it was");
            assert_eq!(editor.text.mode_label(), "NORMAL", "{name}");
        }

        for (name, character, _) in JUMPLIST_CHORDS {
            let (mut app, pane_id) = create_form_beside_a_second_pane();
            press(&mut app, "abc<Esc>").await;
            assert_eq!(issue_editor_of(&app, pane_id).text.mode_label(), "NORMAL");
            assert_eq!(app.jumplist_cursor, 1);
            let before = jump_state(&app);
            ctrl(&mut app, character).await;
            assert_the_jump_was_refused_over_the_draft(&app, pane_id, &before, name);
            let editor = issue_editor_of(&app, pane_id);
            assert_eq!(editor.title, "abc", "{name}: the draft is as it was");
            assert_eq!(editor.text.mode_label(), "NORMAL", "{name}");
        }
    }

    const UNSAVED_ISSUE_DRAFT: &str = "Unsaved Issue draft: save it (Ctrl-Enter) or discard it (Esc) before opening a session here";

    const JUMPLIST_CHORDS: [(&str, char, usize); 2] = [("Ctrl-O", 'o', 0), ("Ctrl-I", 'i', 2)];

    type JumpState = (Vec<Uuid>, usize, bool, Option<Uuid>, usize);

    fn jump_state(app: &App) -> JumpState {
        (
            app.session_jumplist.clone(),
            app.jumplist_cursor,
            app.navigating_jumplist,
            app.last_viewed_session,
            app.notifications.len(),
        )
    }

    fn assert_the_jump_was_refused_over_the_draft(
        app: &App,
        pane_id: PaneId,
        before: &JumpState,
        name: &str,
    ) {
        let (jumplist, cursor, navigating, last_viewed, notices) = before;
        assert_eq!(
            (
                &app.session_jumplist,
                app.jumplist_cursor,
                app.navigating_jumplist
            ),
            (jumplist, *cursor, *navigating),
            "{name}: the session jumplist and its cursor are as they were"
        );
        assert_eq!(
            app.last_viewed_session, *last_viewed,
            "{name}: no session was recorded as viewed"
        );
        assert_eq!(
            app.active_tab().focused_pane,
            pane_id,
            "{name}: the pane focus has not moved"
        );
        assert!(
            matches!(
                app.active_tab().layout.find_pane(pane_id),
                Some(Pane::Issues(state)) if state.transient.editor.is_some()
            ),
            "{name}: the pane is still the Issues pane with its form"
        );
        assert_eq!(
            app.notifications.len(),
            notices + 1,
            "{name}: exactly one notice was added"
        );
        assert_eq!(
            app.notifications
                .back()
                .map(|notice| notice.message.as_str()),
            Some(UNSAVED_ISSUE_DRAFT),
            "{name}: the notice names the form's own ways out"
        );
    }

    fn assert_the_jump_opened_its_session(
        app: &App,
        pane_id: PaneId,
        before: &JumpState,
        cursor: usize,
        name: &str,
    ) {
        let (jumplist, _, _, _, notices) = before;
        let session_id = jumplist[cursor];
        assert_eq!(
            (&app.session_jumplist, app.jumplist_cursor),
            (jumplist, cursor),
            "{name}: the jumplist cursor moved and the list is as it was"
        );
        assert!(
            matches!(
                app.active_tab().layout.find_pane(pane_id),
                Some(Pane::SessionDetail { session_id: shown }) if *shown == session_id
            ),
            "{name}: the pane shows the session the jumplist names"
        );
        assert_eq!(app.last_viewed_session, Some(session_id), "{name}");
        assert_eq!(
            app.notifications.len(),
            *notices,
            "{name}: a jump that opens its session shows no notice"
        );
    }

    #[tokio::test]
    async fn in_standard_editing_a_jumplist_chord_typed_in_the_middle_of_a_body_is_refused_and_the_next_character_lands_in_the_body()
     {
        for (name, character, _) in JUMPLIST_CHORDS {
            let (mut app, pane_id) = create_form_beside_a_second_pane();
            turn_standard_editing_on(&mut app);
            press(&mut app, "t<Tab>alpha").await;
            let editor = issue_editor_of(&app, pane_id);
            assert_eq!((editor.active_field, editor.body.as_str()), (1, "alpha"));
            assert_eq!(editor.text.mode_label(), "EDIT");
            let before = jump_state(&app);
            ctrl(&mut app, character).await;
            assert_the_jump_was_refused_over_the_draft(&app, pane_id, &before, name);
            press(&mut app, "x").await;
            let editor = issue_editor_of(&app, pane_id);
            assert_eq!(
                (editor.title.as_str(), editor.body.as_str()),
                ("t", "alphax"),
                "{name}: the character typed after the refused chord lands in the body"
            );
            assert_eq!(editor.active_field, 1, "{name}");
        }
    }

    #[tokio::test]
    async fn a_jumplist_chord_is_refused_over_a_form_made_dirty_on_a_field_that_is_not_text() {
        use crossterm::event::{KeyCode, KeyModifiers};

        for (name, character, _) in JUMPLIST_CHORDS {
            let (mut app, pane_id, _) = issues_pane_beside_a_second_pane_with_a_session_jumplist();
            app.open_issue_filter_editor(pane_id, 0);
            let editor = issue_editor_of(&app, pane_id);
            assert!(
                editor.text_field_spec().is_none() && !editor.dirty,
                "the Filter form opens clean on its saved view, a choice"
            );
            let saved_view = editor.filter_saved_view;
            arrow(&mut app, KeyCode::Down, KeyModifiers::NONE).await;
            let editor = issue_editor_of(&app, pane_id);
            assert_ne!(
                editor.filter_saved_view, saved_view,
                "Down moved the choice"
            );
            assert!(editor.dirty, "a changed choice is unsaved work");
            let changed = editor.filter_saved_view;
            let before = jump_state(&app);
            ctrl(&mut app, character).await;
            assert_the_jump_was_refused_over_the_draft(&app, pane_id, &before, name);
            assert_eq!(
                issue_editor_of(&app, pane_id).filter_saved_view,
                changed,
                "{name}: the changed choice is still in the form"
            );
        }

        for (name, character, _) in JUMPLIST_CHORDS {
            let (mut app, pane_id, project_id) =
                issues_pane_beside_a_second_pane_with_a_session_jumplist();
            install_issue_page(
                &mut app,
                pane_id,
                fixture_issue(project_id, Uuid::new_v4(), 942, "Status of a draft"),
            );
            app.open_issue_status_editor(pane_id);
            let editor = issue_editor_of(&app, pane_id);
            assert!(
                editor.text_field_spec().is_none() && !editor.dirty,
                "the Status form opens clean and has no text field"
            );
            let status = editor.status;
            arrow(&mut app, KeyCode::Down, KeyModifiers::NONE).await;
            let editor = issue_editor_of(&app, pane_id);
            assert_ne!(editor.status, status, "Down moved the status");
            assert!(editor.dirty, "a changed status is unsaved work");
            let changed = editor.status;
            let before = jump_state(&app);
            ctrl(&mut app, character).await;
            assert_the_jump_was_refused_over_the_draft(&app, pane_id, &before, name);
            assert_eq!(
                issue_editor_of(&app, pane_id).status,
                changed,
                "{name}: the changed status is still in the form"
            );
        }
    }

    #[tokio::test]
    async fn a_jumplist_chord_opens_its_session_over_a_clean_form_and_over_a_dirty_form_whose_mutation_is_pending()
     {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        for (name, character, cursor) in JUMPLIST_CHORDS {
            let (mut app, pane_id) = create_form_beside_a_second_pane();
            press(&mut app, "<Esc>").await;
            let editor = issue_editor_of(&app, pane_id);
            assert_eq!(editor.text.mode_label(), "NORMAL");
            assert!(
                !editor.dirty,
                "Esc left insert mode and typed nothing: the form is clean"
            );
            let before = jump_state(&app);
            ctrl(&mut app, character).await;
            assert_the_jump_opened_its_session(&app, pane_id, &before, cursor, name);
        }

        for (name, character, cursor) in JUMPLIST_CHORDS {
            let (mut app, pane_id) = create_form_beside_a_second_pane();
            press(&mut app, "abc").await;
            crate::event::step_once(
                &mut app,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL),
            )
            .await;
            let state = issues_state(&app, pane_id);
            assert!(
                state.transient.pending_mutation.is_some(),
                "the Create request is pending"
            );
            assert!(
                issue_editor_of(&app, pane_id).dirty && !state.form_holds_unsaved_work(),
                "the frozen form is dirty and holds no unsaved work by the rule"
            );
            let before = jump_state(&app);
            ctrl(&mut app, character).await;
            assert_the_jump_opened_its_session(&app, pane_id, &before, cursor, name);
        }
    }

    #[tokio::test]
    async fn a_jump_with_nowhere_to_go_stays_silent_over_a_dirty_form() {
        let (mut app, pane_id) = create_form_beside_a_second_pane();
        press(&mut app, "abc<Esc>").await;
        app.jumplist_cursor = 0;
        let before = jump_state(&app);
        ctrl(&mut app, 'o').await;
        assert_eq!(
            jump_state(&app),
            before,
            "Ctrl-O at the start of the jumplist goes nowhere and says nothing"
        );
        app.jumplist_cursor = 2;
        let before = jump_state(&app);
        ctrl(&mut app, 'i').await;
        assert_eq!(
            jump_state(&app),
            before,
            "Ctrl-I at the end of the jumplist goes nowhere and says nothing"
        );
        assert_eq!(issue_editor_of(&app, pane_id).title, "abc");
    }

    #[tokio::test]
    async fn opening_a_session_over_a_dirty_form_answers_not_opened_and_changes_nothing() {
        let (mut app, pane_id) = create_form_beside_a_second_pane();
        press(&mut app, "abc<Esc>").await;
        let session_id = app.session_jumplist[2];
        let (follow_tail, seen) = {
            let state = app
                .sessions
                .get_mut(&session_id)
                .expect("the session is loaded");
            state.follow_tail = false;
            state.events_generation = 7;
            state.last_seen_events_generation = 3;
            (state.follow_tail, state.last_seen_events_generation)
        };
        app.pane_switch_clear = false;
        let effect = app.navigation_effect_node.clone();
        let before = jump_state(&app);
        assert!(
            !app.open_session_in_current_pane(session_id),
            "the sink tells its caller the session was not opened"
        );
        assert_the_jump_was_refused_over_the_draft(&app, pane_id, &before, "the sink");
        assert_eq!(issue_editor_of(&app, pane_id).title, "abc");
        let state = app.sessions.get(&session_id).expect("still loaded");
        assert_eq!(
            (state.follow_tail, state.last_seen_events_generation),
            (follow_tail, seen),
            "the session's tail and seen stamp are untouched"
        );
        assert!(!app.pane_switch_clear, "no pane switch was flagged");
        assert_eq!(
            app.navigation_effect_node, effect,
            "no navigation effect ran"
        );

        let (mut app, pane_id) = create_form_beside_a_second_pane();
        press(&mut app, "<Esc>").await;
        let session_id = app.session_jumplist[2];
        assert!(
            app.open_session_in_current_pane(session_id),
            "over a clean form the sink opens the session and says so"
        );
        assert!(matches!(
            app.active_tab().layout.find_pane(pane_id),
            Some(Pane::SessionDetail { session_id: shown }) if *shown == session_id
        ));
    }

    #[tokio::test]
    async fn a_late_associated_session_reply_does_not_replace_a_form_made_dirty_since_it_was_asked_for()
     {
        let mut app = with_session_list(1);
        let session_id = app.selected_session_id().unwrap();
        let mut recovered = app.sessions.get(&session_id).unwrap().session.clone();
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        recovered.issue_tracker_id = Some(issue_id.to_string());
        app.sessions
            .get_mut(&session_id)
            .unwrap()
            .session
            .issue_tracker_id = Some(issue_id.to_string());
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        install_issue_page(
            &mut app,
            pane_id,
            fixture_issue(project_id, issue_id, 543, "Asked before the form"),
        );
        app.handle_issue_workspace_action(crate::action_registry::ActionId::IssueOpenSession)
            .await;
        app.sessions.remove(&session_id);
        app.handle_issue_workspace_action(crate::action_registry::ActionId::IssueOpenSession)
            .await;
        let generation =
            issues_state(&app, pane_id).generation(IssueWorkspaceDataKind::AssociatedSession);
        app.open_issue_edit_editor(pane_id, 0);
        press(&mut app, "x").await;
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(editor.title, "Asked before the formx");
        assert!(
            editor.dirty,
            "the Edit form opened since holds a typed character"
        );
        let before = jump_state(&app);
        app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
            pane_id,
            project_id: Some(project_id),
            data_kind: IssueWorkspaceDataKind::AssociatedSession,
            generation,
            request_identity: IssueWorkspaceRequestIdentity::AssociatedSession(session_id),
            outcome: Ok(IssueWorkspaceAsyncPayload::AssociatedSession {
                requested_session_id: session_id,
                session: recovered,
            }),
        });
        assert_the_jump_was_refused_over_the_draft(&app, pane_id, &before, "the late reply");
        assert_eq!(
            issue_editor_of(&app, pane_id).title,
            "Asked before the formx",
            "the draft the reply would have replaced is as it was"
        );
        assert!(
            app.sessions.contains_key(&session_id),
            "the session the reply carried is kept, so Enter opens it once the form is closed"
        );
    }

    #[tokio::test]
    async fn settings_opened_over_a_dirty_form_and_closed_again_gives_the_form_and_its_text_back() {
        use crate::modalkit_types::LcAction;

        let (mut app, pane_id) = create_form_beside_a_second_pane();
        press(&mut app, "abc<Tab>body text<Esc>").await;
        let draft = issue_editor_of(&app, pane_id).clone();
        assert_eq!(
            (draft.title.as_str(), draft.body.as_str(), draft.dirty),
            ("abc", "body text", true)
        );
        crate::action_handler::dispatch_lc_action(&mut app, LcAction::OpenSettings).await;
        assert!(
            matches!(
                app.active_tab().layout.find_pane(pane_id),
                Some(Pane::Settings)
            ),
            "Settings is written over the focused Issues pane"
        );
        crate::settings_keys::close_settings(&mut app);
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(
            (
                editor.title.as_str(),
                editor.body.as_str(),
                editor.active_field,
                editor.dirty
            ),
            ("abc", "body text", 1, true),
            "the pane Settings replaced comes back with its form, its text and its focused field"
        );
        assert_eq!(editor.mode, draft.mode);
        press(&mut app, "A!").await;
        assert_eq!(
            issue_editor_of(&app, pane_id).body,
            "body text!",
            "and the form that came back still takes keys"
        );
    }

    const UNSAVED_DRAFT_BLOCKS_THE_PROJECT_SWITCH: &str =
        "Unsaved Issue draft in the Issues pane: save or discard it before switching project";

    fn project_named(id: Uuid, name: &str) -> rsi_common::types::Project {
        rsi_common::types::Project {
            id,
            name: name.to_string(),
            path: None,
            description: None,
            color: rsi_common::types::Project::DEFAULT_COLOR.to_string(),
            context_files: None,
            created_at: Default::default(),
            updated_at: Default::default(),
        }
    }

    async fn switch_project(app: &mut App, name: &str) {
        crate::action_handler::dispatch_lc_action(
            app,
            crate::modalkit_types::LcAction::SwitchProject(name.to_string()),
        )
        .await;
    }

    fn tab_projects(app: &App) -> (Vec<Option<Uuid>>, Option<Uuid>) {
        (
            app.tabs.iter().map(|tab| tab.project_id).collect(),
            app.current_project_id,
        )
    }

    #[tokio::test]
    async fn a_project_switch_is_refused_while_an_issues_pane_that_is_not_focused_holds_a_dirty_form_of_another_project()
     {
        let (mut app, pane_id) = create_form_beside_a_second_pane();
        let other = Uuid::new_v4();
        app.projects.push(project_named(other, "Other harbour"));
        press(&mut app, "abc<Esc>").await;
        ctrl(&mut app, 'l').await;
        assert_ne!(
            app.active_tab().focused_pane,
            pane_id,
            "Ctrl-L moved the focus off the Issues pane: its form is not in the focused pane"
        );
        let bound = issues_state(&app, pane_id).project_id;
        assert_ne!(bound, Some(other));
        let projects = tab_projects(&app);
        let notices = app.notifications.len();
        switch_project(&mut app, "other harbour").await;
        assert_eq!(
            tab_projects(&app),
            projects,
            "no tab's project and no project filter changed"
        );
        let state = issues_state(&app, pane_id);
        assert_eq!(state.project_id, bound, "the workspace was not rebound");
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(
            (editor.title.as_str(), editor.dirty),
            ("abc", true),
            "the form and its text are as they were"
        );
        assert_eq!(app.notifications.len(), notices + 1, "one notice");
        assert_eq!(
            app.notifications
                .back()
                .map(|notice| notice.message.as_str()),
            Some(UNSAVED_DRAFT_BLOCKS_THE_PROJECT_SWITCH),
            "the notice says where the draft is"
        );
    }

    #[tokio::test]
    async fn a_project_switch_goes_through_over_a_clean_form() {
        let (mut app, pane_id) = create_form_beside_a_second_pane();
        let other = Uuid::new_v4();
        app.projects.push(project_named(other, "Other harbour"));
        press(&mut app, "<Esc>").await;
        assert!(!issue_editor_of(&app, pane_id).dirty, "the form is clean");
        switch_project(&mut app, "other harbour").await;
        assert!(
            tab_projects(&app).0.iter().all(|id| *id == Some(other))
                && app.current_project_id == Some(other),
            "over a clean form every tab switches project, as before"
        );
        let state = issues_state(&app, pane_id);
        assert_eq!(state.project_id, Some(other));
        assert!(
            state.transient.editor.is_none(),
            "the rebound workspace starts over, as before"
        );
        assert_eq!(
            app.notifications
                .back()
                .map(|notice| notice.message.as_str()),
            Some("Workspace: Other harbour")
        );
    }

    #[tokio::test]
    async fn a_project_switch_goes_through_over_a_dirty_form_whose_mutation_is_pending() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let (mut app, pane_id) = create_form_beside_a_second_pane();
        let other = Uuid::new_v4();
        app.projects.push(project_named(other, "Other harbour"));
        press(&mut app, "abc").await;
        crate::event::step_once(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL),
        )
        .await;
        assert!(
            issues_state(&app, pane_id)
                .transient
                .pending_mutation
                .is_some(),
            "the Create request is pending"
        );
        switch_project(&mut app, "other harbour").await;
        let state = issues_state(&app, pane_id);
        assert_eq!(
            state.project_id,
            Some(other),
            "with a mutation pending the form holds no unsaved work and the switch goes through, as before"
        );
        assert!(state.transient.editor.is_none());
    }

    #[tokio::test]
    async fn a_project_switch_to_the_project_a_workspace_is_bound_to_goes_through_and_keeps_its_dirty_form()
     {
        let (mut app, pane_id) = create_form_beside_a_second_pane();
        let bound = issues_state(&app, pane_id)
            .project_id
            .expect("the workspace is bound to the tab's project");
        app.projects.push(project_named(bound, "Home harbour"));
        press(&mut app, "abc<Esc>").await;
        assert!(issue_editor_of(&app, pane_id).dirty);
        assert!(
            !app.project_switch_would_drop_unsaved_form(Some(bound)),
            "a switch to the project the workspace is bound to resets nothing"
        );
        switch_project(&mut app, "home harbour").await;
        assert_eq!(
            app.notifications
                .back()
                .map(|notice| notice.message.as_str()),
            Some("Workspace: Home harbour"),
            "the switch to the workspace's own project goes through"
        );
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(
            (editor.title.as_str(), editor.dirty),
            ("abc", true),
            "and the form it does not reset keeps its text"
        );
    }

    #[tokio::test]
    async fn with_no_draw_between_the_keys_ctrl_h_deletes_in_an_edit_forms_title_and_body_and_moves_the_focus_from_a_field_that_is_not_text()
     {
        use crossterm::event::{KeyCode, KeyModifiers};

        let (mut app, pane_id, project_id) =
            issues_pane_beside_a_second_pane_with_a_session_jumplist();
        install_issue_page(
            &mut app,
            pane_id,
            fixture_issue(project_id, Uuid::new_v4(), 904, "Edit title"),
        );
        app.open_issue_edit_editor(pane_id, 0);
        assert!(
            issue_editor_of(&app, pane_id).text.surface().is_none(),
            "the Edit form is just open: no draw and no key has loaded the title's text surface"
        );
        let before = focus_jumplist_and_editor(&app);
        assert_eq!(before, (pane_id, 1, true));
        ctrl(&mut app, 'h').await;
        assert_eq!(
            issue_editor_of(&app, pane_id).title,
            "Edit titl",
            "Ctrl-H as the first key deletes the title's last character"
        );
        assert_eq!(focus_jumplist_and_editor(&app), before);
        press(&mut app, "<Tab>").await;
        assert_eq!(issue_editor_of(&app, pane_id).active_field, 1);
        ctrl(&mut app, 'h').await;
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(
            editor.body, "Visible fixture bod",
            "Ctrl-H right after Tab deletes the body's last character"
        );
        assert_eq!(editor.title, "Edit titl");
        assert_eq!(focus_jumplist_and_editor(&app), before);

        let (mut app, pane_id, _) = issues_pane_beside_a_second_pane_with_a_session_jumplist();
        app.open_issue_filter_editor(pane_id, 1);
        let before = focus_jumplist_and_editor(&app);
        press(&mut app, "ab").await;
        ctrl(&mut app, 'h').await;
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(
            editor.dependency_text, "a",
            "Ctrl-H deletes in the Filter form's search text"
        );
        let draft = editor.filter_draft.clone();
        let saved_view = editor.filter_saved_view;
        assert_eq!(focus_jumplist_and_editor(&app), before);
        arrow(&mut app, KeyCode::Down, KeyModifiers::SHIFT).await;
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(
            (&editor.filter_draft, editor.filter_saved_view),
            (&draft, saved_view),
            "Shift-Down in the search text stays with the field and changes no choice"
        );
        assert_eq!(editor.dependency_text, "a");
        assert_eq!(editor.text.mode_label(), "INSERT");
        assert_eq!(focus_jumplist_and_editor(&app), before);
        press(&mut app, "<Tab><Tab><Tab>").await;
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(editor.active_field, 4);
        assert!(
            editor.text_field_spec().is_none(),
            "three Tabs reach the readiness, a choice"
        );
        ctrl(&mut app, 'h').await;
        assert_ne!(
            app.active_tab().focused_pane,
            pane_id,
            "Ctrl-H right after Tab to a field that is not text moves the pane focus, as before"
        );

        let (mut app, pane_id, _) = issues_pane_beside_a_second_pane_with_a_session_jumplist();
        app.open_issue_filter_editor(pane_id, 0);
        assert!(issue_editor_of(&app, pane_id).text_field_spec().is_none());
        ctrl(&mut app, 'h').await;
        assert_ne!(
            app.active_tab().focused_pane,
            pane_id,
            "Ctrl-H on the Filter form's saved view, a choice, moves the pane focus, as before"
        );
    }

    #[tokio::test]
    async fn with_a_mutation_pending_ctrl_h_typed_in_insert_mode_still_moves_the_pane_focus() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let (mut app, pane_id) = create_form_beside_a_second_pane();
        press(&mut app, "abc").await;
        crate::event::step_once(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL),
        )
        .await;
        assert!(
            issues_state(&app, pane_id)
                .transient
                .pending_mutation
                .is_some(),
            "the Create request is pending"
        );
        assert_eq!(
            issue_editor_of(&app, pane_id).text.mode_label(),
            "INSERT",
            "the title is still in insert mode"
        );
        ctrl(&mut app, 'h').await;
        assert_ne!(
            app.active_tab().focused_pane,
            pane_id,
            "the operator can still leave a frozen form's pane with Ctrl-H"
        );
        assert_eq!(issue_editor_of(&app, pane_id).title, "abc");
    }

    #[tokio::test]
    async fn in_standard_editing_ctrl_h_typed_in_the_title_still_moves_the_pane_focus() {
        let (mut app, pane_id) = create_form_beside_a_second_pane();
        turn_standard_editing_on(&mut app);
        press(&mut app, "abc").await;
        assert_eq!(issue_editor_of(&app, pane_id).text.mode_label(), "EDIT");
        ctrl(&mut app, 'h').await;
        assert_ne!(
            app.active_tab().focused_pane,
            pane_id,
            "in Standard editing Ctrl-H is the pane focus, as before"
        );
        assert_eq!(issue_editor_of(&app, pane_id).title, "abc");
    }

    #[tokio::test]
    async fn in_standard_editing_shift_up_extends_the_selection_one_line_up_in_a_body_of_three_lines_and_shift_down_takes_it_back()
     {
        use crossterm::event::{KeyCode, KeyModifiers};

        let (mut app, pane_id) = create_form_beside_a_second_pane();
        turn_standard_editing_on(&mut app);
        press(&mut app, "<Tab>alpha<CR>bravo<CR>cargo").await;
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(editor.active_field, 1, "Tab moved to the body");
        assert_eq!(editor.body, "alpha\nbravo\ncargo");
        assert_eq!(editor.text.mode_label(), "EDIT");
        assert_eq!(field_cursor(&app, pane_id), (2, 5));
        assert!(!app.issue_editor_has_selection());
        let before = focus_jumplist_and_editor(&app);
        assert_eq!(before, (pane_id, 1, true));

        arrow(&mut app, KeyCode::Up, KeyModifiers::SHIFT).await;
        assert!(
            app.issue_editor_has_selection(),
            "Shift-Up reached the body: it holds a selection"
        );
        assert_eq!(
            field_cursor(&app, pane_id),
            (1, 5),
            "the selection reaches one line up"
        );
        arrow(&mut app, KeyCode::Down, KeyModifiers::SHIFT).await;
        assert_eq!(
            field_cursor(&app, pane_id),
            (2, 5),
            "Shift-Down takes the selection's end back down one line"
        );
        assert!(
            !app.issue_editor_has_selection(),
            "back where it began, the selection holds no text"
        );
        arrow(&mut app, KeyCode::Up, KeyModifiers::SHIFT).await;
        arrow(&mut app, KeyCode::Up, KeyModifiers::SHIFT).await;
        assert_eq!(field_cursor(&app, pane_id), (0, 5), "two lines up");
        assert!(app.issue_editor_has_selection());
        assert_eq!(
            issue_editor_of(&app, pane_id).body,
            "alpha\nbravo\ncargo",
            "selecting changes no text"
        );
        assert_eq!(
            focus_jumplist_and_editor(&app),
            before,
            "the pane focus, the session jumplist cursor and the editor are as before"
        );
    }

    #[tokio::test]
    async fn in_standard_editing_shift_up_and_shift_down_leave_a_one_line_title_as_it_is() {
        use crossterm::event::{KeyCode, KeyModifiers};

        let (mut app, pane_id) = create_form_beside_a_second_pane();
        turn_standard_editing_on(&mut app);
        press(&mut app, "abc").await;
        let before = focus_jumplist_and_editor(&app);
        assert_eq!(before, (pane_id, 1, true));
        for code in [KeyCode::Up, KeyCode::Down] {
            arrow(&mut app, code, KeyModifiers::SHIFT).await;
            let editor = issue_editor_of(&app, pane_id);
            assert_eq!(editor.title, "abc", "Shift-{code:?} changes no text");
            assert_eq!(editor.text.mode_label(), "EDIT");
            assert_eq!(
                field_cursor(&app, pane_id),
                (0, 3),
                "Shift-{code:?}: a title has one line, so the cursor has nowhere to go"
            );
            assert!(
                !app.issue_editor_has_selection(),
                "Shift-{code:?}: no text is selected"
            );
            assert_eq!(focus_jumplist_and_editor(&app), before, "Shift-{code:?}");
        }
    }

    #[tokio::test]
    async fn in_standard_editing_shift_down_stays_with_the_global_table_on_a_field_that_is_not_text_and_with_a_mutation_pending()
     {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let (mut app, pane_id, _) = issues_pane_beside_a_second_pane_with_a_session_jumplist();
        turn_standard_editing_on(&mut app);
        app.open_issue_filter_editor(pane_id, 0);
        let editor = issue_editor_of(&app, pane_id);
        assert!(editor.text_field_spec().is_none());
        let saved_view = editor.filter_saved_view;
        arrow(&mut app, KeyCode::Down, KeyModifiers::SHIFT).await;
        assert_eq!(
            issue_editor_of(&app, pane_id).filter_saved_view,
            saved_view,
            "Shift-Down on the saved view is not the form's: the choice does not move"
        );
        arrow(&mut app, KeyCode::Down, KeyModifiers::NONE).await;
        assert_ne!(
            issue_editor_of(&app, pane_id).filter_saved_view,
            saved_view,
            "the plain Down is the form's and moves the choice"
        );

        let (mut app, pane_id) = create_form_beside_a_second_pane();
        turn_standard_editing_on(&mut app);
        press(&mut app, "t<Tab>alpha<CR>bravo").await;
        crate::event::step_once(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL),
        )
        .await;
        assert!(
            issues_state(&app, pane_id)
                .transient
                .pending_mutation
                .is_some(),
            "the Create request is pending"
        );
        assert_eq!(field_cursor(&app, pane_id), (1, 5));
        let message = issue_editor_of(&app, pane_id).error.clone();
        arrow(&mut app, KeyCode::Up, KeyModifiers::SHIFT).await;
        assert_eq!(
            field_cursor(&app, pane_id),
            (1, 5),
            "with a mutation pending Shift-Up does not reach the body"
        );
        assert_eq!(
            issue_editor_of(&app, pane_id).error,
            message,
            "nor the frozen form, which would answer the key with its own message"
        );
        assert!(!app.issue_editor_has_selection());
        assert_eq!(issue_editor_of(&app, pane_id).body, "alpha\nbravo");
    }

    #[tokio::test]
    async fn shift_up_and_shift_down_in_a_filter_text_field_stay_with_the_field_and_change_no_choice_no_text_and_no_dirty_flag()
     {
        use crossterm::event::{KeyCode, KeyModifiers};

        let fields = [
            ("Statuses", 2, "op"),
            ("Priorities", 3, "9"),
            ("Provenance", 7, "ag"),
            ("Query", 1, "abc  "),
        ];
        let arrows = [("Shift-Up", KeyCode::Up), ("Shift-Down", KeyCode::Down)];
        for standard in [false, true] {
            for (field_name, field, typed) in fields {
                for (arrow_name, code) in arrows {
                    let name = format!("{arrow_name} in {field_name}, Standard editing {standard}");

                    let (mut app, pane_id, _) =
                        issues_pane_beside_a_second_pane_with_a_session_jumplist();
                    if standard {
                        turn_standard_editing_on(&mut app);
                    }
                    app.open_issue_filter_editor(pane_id, field);
                    let editor = issue_editor_of(&app, pane_id);
                    assert!(
                        editor.text_field_spec().is_some() && !editor.dirty,
                        "{name}"
                    );
                    let opened = editor.dependency_text.clone();
                    let draft = editor.filter_draft.clone();
                    let saved_view = editor.filter_saved_view;
                    let before = focus_jumplist_and_editor(&app);
                    arrow(&mut app, code, KeyModifiers::SHIFT).await;
                    let editor = issue_editor_of(&app, pane_id);
                    assert!(
                        !editor.dirty,
                        "{name}: the key does not mark a clean form dirty"
                    );
                    assert_eq!(
                        editor.dependency_text, opened,
                        "{name}: a clean form's text"
                    );
                    assert_eq!(
                        (&editor.filter_draft, editor.filter_saved_view),
                        (&draft, saved_view),
                        "{name}: a clean form's choices"
                    );
                    assert_eq!(focus_jumplist_and_editor(&app), before, "{name}");

                    let (mut app, pane_id, _) =
                        issues_pane_beside_a_second_pane_with_a_session_jumplist();
                    if standard {
                        turn_standard_editing_on(&mut app);
                    }
                    app.open_issue_filter_editor(pane_id, field);
                    press(&mut app, typed).await;
                    let editor = issue_editor_of(&app, pane_id);
                    let half_typed = format!("{opened}{typed}");
                    assert_eq!(
                        editor.dependency_text, half_typed,
                        "{name}: the characters are typed at the end of the field"
                    );
                    let draft = editor.filter_draft.clone();
                    let saved_view = editor.filter_saved_view;
                    let mode = editor.text.mode_label();
                    let before = focus_jumplist_and_editor(&app);
                    arrow(&mut app, code, KeyModifiers::SHIFT).await;
                    let editor = issue_editor_of(&app, pane_id);
                    assert_eq!(
                        editor.dependency_text, half_typed,
                        "{name}: the half-typed text is not reloaded from the draft"
                    );
                    assert_eq!(
                        editor.text.content().as_deref(),
                        Some(half_typed.as_str()),
                        "{name}: the text surface still shows what was typed"
                    );
                    assert_eq!(
                        (&editor.filter_draft, editor.filter_saved_view),
                        (&draft, saved_view),
                        "{name}: no choice and no filter changes"
                    );
                    assert_eq!(editor.text.mode_label(), mode, "{name}");
                    assert_eq!(focus_jumplist_and_editor(&app), before, "{name}");
                }
            }
        }
    }

    #[tokio::test]
    async fn shift_up_and_shift_down_in_the_dependency_text_stay_with_the_field_and_change_neither_the_direction_nor_the_candidate()
     {
        use crossterm::event::{KeyCode, KeyModifiers};

        for standard in [false, true] {
            for (arrow_name, code) in [("Shift-Up", KeyCode::Up), ("Shift-Down", KeyCode::Down)] {
                let name = format!("{arrow_name}, Standard editing {standard}");
                let (mut app, pane_id, project_id) =
                    issues_pane_beside_a_second_pane_with_a_session_jumplist();
                if standard {
                    turn_standard_editing_on(&mut app);
                }
                install_issue_page(
                    &mut app,
                    pane_id,
                    fixture_issue(project_id, Uuid::new_v4(), 905, "Dependency source"),
                );
                app.open_issue_dependency_editor(pane_id);
                press(&mut app, "<Tab>ab").await;
                let editor = issue_editor_of(&app, pane_id);
                assert_eq!(editor.active_field, 1, "Tab moved to the Dependency text");
                assert_eq!(editor.dependency_text, "ab");
                let direction = editor.dependency_direction;
                let before = focus_jumplist_and_editor(&app);
                arrow(&mut app, code, KeyModifiers::SHIFT).await;
                let editor = issue_editor_of(&app, pane_id);
                assert_eq!(
                    (
                        editor.dependency_direction,
                        editor.dependency_selected_row,
                        editor.dependency_issue_id
                    ),
                    (direction, 0, None),
                    "{name}: neither the direction nor the candidate changes"
                );
                assert_eq!(editor.dependency_text, "ab", "{name}");
                assert_eq!(focus_jumplist_and_editor(&app), before, "{name}");
            }
        }
    }

    #[tokio::test]
    async fn ctrl_o_then_esc_in_a_create_title_returns_to_insert_mode_and_neither_closes_the_form_nor_arms_a_discard()
     {
        for (name, typed, dirty) in [("a clean form", "", false), ("a dirty form", "abc", true)] {
            let (mut app, pane_id) = create_form_beside_a_second_pane();
            press(&mut app, typed).await;
            let before = focus_jumplist_and_editor(&app);
            assert_eq!(before, (pane_id, 1, true));
            press(&mut app, "<C-o>").await;
            assert_eq!(
                issue_editor_of(&app, pane_id).text.mode_label(),
                "(INSERT)",
                "{name}: CTRL-O waits for its one command"
            );
            press(&mut app, "<Esc>").await;
            assert_eq!(
                focus_jumplist_and_editor(&app),
                before,
                "{name}: the form is still open and nothing else moved"
            );
            let editor = issue_editor_of(&app, pane_id);
            assert_eq!(
                editor.text.mode_label(),
                "INSERT",
                "{name}: Esc ended the wait and the title is back in insert mode"
            );
            assert_eq!(
                (
                    editor.title.as_str(),
                    editor.dirty,
                    editor.discard_armed,
                    editor.error.as_deref()
                ),
                (typed, dirty, false, None),
                "{name}: the text is as it was and no discard is armed"
            );
            press(&mut app, "d").await;
            assert_eq!(
                issue_editor_of(&app, pane_id).title,
                format!("{typed}d"),
                "{name}: the next character is typed in the title"
            );
        }
    }

    #[tokio::test]
    async fn a_second_ctrl_o_after_ctrl_o_in_a_body_of_two_lines_opens_no_line_and_returns_to_insert_mode()
     {
        let (mut app, pane_id) = create_form_beside_a_second_pane();
        press(&mut app, "t<Tab>ab<CR>cd").await;
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!((editor.active_field, editor.body.as_str()), (1, "ab\ncd"));
        let before = focus_jumplist_and_editor(&app);
        press(&mut app, "<C-o>").await;
        assert_eq!(issue_editor_of(&app, pane_id).text.mode_label(), "(INSERT)");
        press(&mut app, "<C-o>").await;
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(
            editor.body, "ab\ncd",
            "the second Ctrl-O is not the o command: no line is opened"
        );
        assert_eq!(
            editor.text.mode_label(),
            "INSERT",
            "and the body is back in insert mode"
        );
        assert_eq!(
            focus_jumplist_and_editor(&app),
            before,
            "the session jumplist did not move either: the field owned the chord"
        );
        press(&mut app, "x").await;
        assert_eq!(
            issue_editor_of(&app, pane_id).body,
            "ab\ncdx",
            "the next character is typed where insert mode was left"
        );
    }

    #[tokio::test]
    async fn ctrl_s_and_ctrl_a_at_rest_in_an_issue_title_delete_nothing_and_change_no_mode() {
        for (name, character) in [("Ctrl-S", 's'), ("Ctrl-A", 'a')] {
            let (mut app, pane_id) = create_form_beside_a_second_pane();
            press(&mut app, "abc<Esc>").await;
            assert_eq!(issue_editor_of(&app, pane_id).text.mode_label(), "NORMAL");
            let cursor = field_cursor(&app, pane_id);
            let before = focus_jumplist_and_editor(&app);
            ctrl(&mut app, character).await;
            let editor = issue_editor_of(&app, pane_id);
            assert_eq!(editor.title, "abc", "{name}: nothing is deleted");
            assert_eq!(
                editor.text.mode_label(),
                "NORMAL",
                "{name}: no mode changes"
            );
            assert_eq!(
                field_cursor(&app, pane_id),
                cursor,
                "{name}: the cursor stays"
            );
            assert_eq!(focus_jumplist_and_editor(&app), before, "{name}");
            press(&mut app, "x").await;
            assert_eq!(
                issue_editor_of(&app, pane_id).title,
                "ab",
                "{name}: the next x is the delete under the cursor"
            );
        }
    }

    #[tokio::test]
    async fn in_standard_editing_under_a_movable_overlay_the_issue_editors_chords_are_the_global_tables()
     {
        use crossterm::event::{KeyCode, KeyModifiers};

        let (mut app, pane_id) = create_form_beside_a_second_pane();
        turn_standard_editing_on(&mut app);
        press(&mut app, "<Tab>alpha<CR>bravo<CR>cargo").await;
        arrow(&mut app, KeyCode::Up, KeyModifiers::SHIFT).await;
        assert!(
            app.issue_editor_has_selection(),
            "with no overlay Shift-Up is the body's: it selects a line up"
        );
        let cursor = field_cursor(&app, pane_id);
        ctrl_alt_g(&mut app).await;
        assert!(help_is_open(&app), "the help overlay lies over the form");
        assert!(
            !app.modal_geometries.contains_key("KeybindingsHelp"),
            "the help overlay has not been moved yet"
        );

        arrow(&mut app, KeyCode::Left, KeyModifiers::CONTROL).await;
        assert!(
            app.modal_geometries
                .get("KeybindingsHelp")
                .is_some_and(|geometry| geometry.dx < 0 && geometry.dy == 0),
            "under the overlay Ctrl-Left is the global row that moves the overlay left"
        );
        assert_eq!(
            field_cursor(&app, pane_id),
            cursor,
            "and it is not the body's word move"
        );

        let notices = app.notifications.len();
        ctrl(&mut app, 'c').await;
        assert_eq!(app.notifications.len(), notices + 1);
        assert_eq!(
            app.notifications
                .back()
                .map(|notice| notice.message.as_str()),
            Some(crate::event::ctrl_c_hint(&app)),
            "under the overlay Ctrl-C on the body's selection is the global row, the exit hint"
        );

        arrow(&mut app, KeyCode::Down, KeyModifiers::SHIFT).await;
        assert_eq!(
            field_cursor(&app, pane_id),
            cursor,
            "under the overlay Shift-Down does not reach the body"
        );
        assert!(help_is_open(&app), "the overlay is still open");
        assert_eq!(issue_editor_of(&app, pane_id).body, "alpha\nbravo\ncargo");
    }

    #[tokio::test]
    async fn in_standard_editing_ctrl_l_typed_in_the_title_still_moves_the_pane_focus() {
        let (mut app, pane_id) = create_form_beside_a_second_pane();
        turn_standard_editing_on(&mut app);
        press(&mut app, "abc").await;
        ctrl(&mut app, 'l').await;
        assert_ne!(
            app.active_tab().focused_pane,
            pane_id,
            "in Standard editing Ctrl-L on a draft that is not stale is the pane focus, as before"
        );
        assert_eq!(issue_editor_of(&app, pane_id).title, "abc");
    }

    #[tokio::test]
    async fn in_standard_editing_a_text_field_draws_no_pointer_and_a_field_that_is_not_text_draws_it()
     {
        let (mut app, pane_id) = create_form_app();
        turn_standard_editing_on(&mut app);
        assert_eq!(
            keys_line(&app, pane_id),
            FORM_KEYS,
            "Standard editing on a text field: the hint is as it was"
        );
        press(&mut app, "a?b").await;
        question_mark_with_shift(&mut app).await;
        let editor = issue_editor_of(&app, pane_id);
        assert_eq!(
            editor.title, "a?b?",
            "the ? is typed, with Shift or without"
        );
        assert_eq!(editor.text.mode_label(), "EDIT");
        assert!(no_overlay_is_open(&app), "no help opens");
        assert_eq!(keys_line(&app, pane_id), FORM_KEYS);

        let (mut app, pane_id) = selected_issue_app("Status identity");
        turn_standard_editing_on(&mut app);
        app.open_issue_status_editor(pane_id);
        assert!(
            issue_editor_of(&app, pane_id).text_field_spec().is_none(),
            "the Status form has no text field"
        );
        assert_eq!(
            keys_line(&app, pane_id),
            with_help_pointer(STATUS_KEYS),
            "Standard editing on a field that is not text: the pointer"
        );
        press(&mut app, "?").await;
        assert!(help_is_open(&app), "and the ? opens help");
    }

    #[tokio::test]
    async fn the_filter_and_dependency_forms_draw_the_help_pointer_on_a_choice_and_on_a_text_field_at_rest()
     {
        let (mut app, pane_id) = create_form_app();
        app.open_issue_filter_editor(pane_id, 0);
        assert_eq!(
            keys_line(&app, pane_id),
            with_help_pointer(FILTER_KEYS),
            "the saved view is a choice: the pointer"
        );
        press(&mut app, "?").await;
        assert!(help_is_open(&app), "and the ? opens help");
        crate::overlay::keybindings_help::close_keybindings_help(&mut app);

        press(&mut app, "<Tab>").await;
        assert_eq!(issue_editor_of(&app, pane_id).active_field, 1);
        assert_eq!(
            keys_line(&app, pane_id),
            FILTER_KEYS,
            "the query just reached with Tab is in insert mode: no pointer"
        );
        press(&mut app, "ab?").await;
        assert_eq!(issue_editor_of(&app, pane_id).dependency_text, "ab?");
        assert!(no_overlay_is_open(&app), "and the ? is typed");
        press(&mut app, "<Esc>").await;
        assert_eq!(issue_editor_of(&app, pane_id).text.mode_label(), "NORMAL");
        assert_eq!(
            keys_line(&app, pane_id),
            with_help_pointer(FILTER_KEYS),
            "the same query at rest in normal mode: the pointer"
        );
        press(&mut app, "?").await;
        assert!(help_is_open(&app), "and the ? opens help");
        assert_eq!(issue_editor_of(&app, pane_id).dependency_text, "ab?");

        let (mut app, pane_id) = selected_issue_app("Dependency source identity");
        app.open_issue_dependency_editor(pane_id);
        assert_eq!(issue_editor_of(&app, pane_id).active_field, 0);
        assert_eq!(
            keys_line(&app, pane_id),
            with_help_pointer(DEPENDENCY_KEYS),
            "the direction is a choice: the pointer"
        );
        press(&mut app, "?").await;
        assert!(help_is_open(&app), "and the ? opens help");
        crate::overlay::keybindings_help::close_keybindings_help(&mut app);
        press(&mut app, "<Tab>").await;
        assert_eq!(issue_editor_of(&app, pane_id).active_field, 1);
        assert_eq!(
            keys_line(&app, pane_id),
            DEPENDENCY_KEYS,
            "the candidate query in insert mode: no pointer"
        );
        press(&mut app, "?").await;
        assert_eq!(issue_editor_of(&app, pane_id).dependency_text, "?");
        assert!(no_overlay_is_open(&app), "and the ? is typed");
    }

    #[tokio::test]
    async fn with_a_mutation_pending_the_pointer_is_drawn_and_a_question_mark_opens_help_from_insert_mode()
     {
        let (mut app, pane_id) = create_form_app();
        editor_keys(&mut app, "abc<C-Enter>").await;
        assert!(
            issues_state(&app, pane_id)
                .transient
                .pending_mutation
                .is_some(),
            "the Create request is pending"
        );
        assert_eq!(issue_editor_of(&app, pane_id).text.mode_label(), "INSERT");
        assert_eq!(
            keys_line(&app, pane_id),
            with_help_pointer(FORM_KEYS),
            "the title is in insert mode, and the form takes no text while the request is pending"
        );
        press(&mut app, "?").await;
        assert!(help_is_open(&app), "a plain ? opens help");
        assert_eq!(issue_editor_of(&app, pane_id).title, "abc");
        crate::overlay::keybindings_help::close_keybindings_help(&mut app);
        question_mark_with_shift(&mut app).await;
        assert!(help_is_open(&app), "a ? with Shift opens help");
        assert_eq!(issue_editor_of(&app, pane_id).title, "abc");
    }

    struct EditFieldCase {
        label: &'static str,
        value: &'static str,
        cursor_at_rest: (usize, usize),
        derived: fn(&IssueEditorState) -> String,
        derived_on_arrival: &'static str,
        derived_after_one_question_mark: &'static str,
        derived_after_two_question_marks: &'static str,
    }

    fn edit_form_app() -> (App, PaneId) {
        let mut app = with_session_list(0);
        let project_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        let mut issue = fixture_issue(project_id, Uuid::new_v4(), 902, "Edit fields");
        issue.labels = vec!["ui".to_string(), "bug".to_string()];
        install_issue_page(&mut app, pane_id, issue);
        (app, pane_id)
    }

    async fn question_mark(app: &mut App, modifiers: crossterm::event::KeyModifiers) {
        use crossterm::event::{KeyCode, KeyEvent};
        crate::event::step_once(app, KeyEvent::new(KeyCode::Char('?'), modifiers)).await;
    }

    fn drawn_focused_row(app: &App, pane_id: PaneId) -> String {
        drawn_editor_rows(app, pane_id, 300)
            .into_iter()
            .find(|row| row.starts_with("> "))
            .expect("the focused field's row is drawn")
    }

    async fn question_marks_on_an_edit_field(app: &mut App, pane_id: PaneId, case: &EditFieldCase) {
        use crossterm::event::KeyModifiers;

        let label = case.label;
        let value = case.value;
        let derived = |app: &App| (case.derived)(issue_editor_of(app, pane_id));

        let editor = issue_editor_of(app, pane_id);
        assert!(matches!(editor.mode, IssueEditorMode::Edit { .. }));
        assert_eq!(
            editor.dependency_text, value,
            "{label}: on arrival the field holds the Issue's value"
        );
        assert_eq!(derived(app), case.derived_on_arrival, "{label}");
        assert!(
            editor.text.surface_for(editor.active_field).is_none(),
            "{label}: no key has reached the field, so its text surface is not loaded"
        );
        let border = drawn_editor_border(app, pane_id);
        assert!(
            border.contains(" Edit Issue  INSERT "),
            "{label}: on arrival the field is drawn in insert mode: {border}"
        );
        assert_eq!(
            drawn_focused_row(app, pane_id),
            format!("> {label}: {value}"),
            "{label}: the row on arrival"
        );
        assert_eq!(
            keys_line(app, pane_id),
            FORM_KEYS,
            "{label}: on arrival no pointer is drawn"
        );

        press(app, "<Esc>").await;
        assert_eq!(issue_editor_of(app, pane_id).text.mode_label(), "NORMAL");
        assert_eq!(field_cursor(app, pane_id), case.cursor_at_rest, "{label}");
        assert_eq!(
            keys_line(app, pane_id),
            with_help_pointer(FORM_KEYS),
            "{label}: at rest in normal mode the pointer is on the screen before the key"
        );
        assert_eq!(
            drawn_focused_row(app, pane_id),
            format!("> {label}: {value}")
        );
        for modifiers in [KeyModifiers::NONE, KeyModifiers::SHIFT] {
            question_mark(app, modifiers).await;
            assert!(
                help_is_open(app),
                "{label}: at rest a ? opens help ({modifiers:?})"
            );
            crate::overlay::keybindings_help::close_keybindings_help(app);
            let editor = issue_editor_of(app, pane_id);
            assert_eq!(
                editor.dependency_text, value,
                "{label}: the text is unchanged"
            );
            assert_eq!(editor.text.mode_label(), "NORMAL");
            assert_eq!(field_cursor(app, pane_id), case.cursor_at_rest, "{label}");
            assert_eq!(open_line_prefix(app, pane_id), None, "{label}");
            assert_eq!(
                derived(app),
                case.derived_on_arrival,
                "{label}: the derived value is unchanged"
            );
        }

        press(app, "A").await;
        assert_eq!(issue_editor_of(app, pane_id).text.mode_label(), "INSERT");
        assert_eq!(
            keys_line(app, pane_id),
            FORM_KEYS,
            "{label}: in insert mode no pointer is drawn"
        );
        question_mark(app, KeyModifiers::NONE).await;
        assert_eq!(
            issue_editor_of(app, pane_id).dependency_text,
            format!("{value}?"),
            "{label}: in insert mode a plain ? is typed"
        );
        assert_eq!(
            derived(app),
            case.derived_after_one_question_mark,
            "{label}"
        );
        question_mark(app, KeyModifiers::SHIFT).await;
        assert_eq!(
            issue_editor_of(app, pane_id).dependency_text,
            format!("{value}??"),
            "{label}: in insert mode a ? with Shift is typed"
        );
        assert_eq!(
            derived(app),
            case.derived_after_two_question_marks,
            "{label}"
        );
        assert!(no_overlay_is_open(app), "{label}: no help opens");
        assert_eq!(
            drawn_focused_row(app, pane_id),
            format!("> {label}: {value}??"),
            "{label}: the row with the typed text"
        );
        assert_eq!(keys_line(app, pane_id), FORM_KEYS);

        press(app, "<Esc>").await;
        assert_eq!(
            keys_line(app, pane_id),
            with_help_pointer(FORM_KEYS),
            "{label}: at rest again the pointer is back"
        );
        question_mark(app, KeyModifiers::NONE).await;
        assert!(help_is_open(app), "{label}: and the ? opens help");
        assert_eq!(
            issue_editor_of(app, pane_id).dependency_text,
            format!("{value}??")
        );
        assert_eq!(
            derived(app),
            case.derived_after_two_question_marks,
            "{label}"
        );
    }

    fn derived_priority(editor: &IssueEditorState) -> String {
        format!("{:?}", editor.priority)
    }

    fn derived_assignee(editor: &IssueEditorState) -> String {
        format!("{:?}", editor.assignee)
    }

    fn derived_labels(editor: &IssueEditorState) -> String {
        format!("{:?}", editor.labels)
    }

    #[tokio::test]
    async fn on_the_edit_forms_priority_reached_with_tab_a_question_mark_is_typed_in_insert_mode_and_is_help_at_rest()
     {
        let (mut app, pane_id) = edit_form_app();
        app.open_issue_edit_editor(pane_id, 0);
        press(&mut app, "<Tab><Tab>").await;
        assert_eq!(
            issue_editor_of(&app, pane_id).active_field,
            2,
            "two Tabs from the title reach the priority"
        );
        let case = EditFieldCase {
            label: "Priority",
            value: "2",
            cursor_at_rest: (0, 0),
            derived: derived_priority,
            derived_on_arrival: "Some(2)",
            derived_after_one_question_mark: "None",
            derived_after_two_question_marks: "None",
        };
        question_marks_on_an_edit_field(&mut app, pane_id, &case).await;
    }

    #[tokio::test]
    async fn on_the_edit_forms_assignee_a_question_mark_is_typed_in_insert_mode_and_is_help_at_rest()
     {
        let (mut app, pane_id) = edit_form_app();
        app.open_issue_edit_editor(pane_id, 3);
        assert_eq!(issue_editor_of(&app, pane_id).active_field, 3);
        let case = EditFieldCase {
            label: "Assignee",
            value: "operator",
            cursor_at_rest: (0, 7),
            derived: derived_assignee,
            derived_on_arrival: "Some(\"operator\")",
            derived_after_one_question_mark: "Some(\"operator?\")",
            derived_after_two_question_marks: "Some(\"operator??\")",
        };
        question_marks_on_an_edit_field(&mut app, pane_id, &case).await;
    }

    #[tokio::test]
    async fn on_the_edit_forms_labels_a_question_mark_is_typed_in_insert_mode_and_is_help_at_rest()
    {
        let (mut app, pane_id) = edit_form_app();
        app.open_issue_edit_editor(pane_id, 4);
        assert_eq!(issue_editor_of(&app, pane_id).active_field, 4);
        let case = EditFieldCase {
            label: "Labels",
            value: "ui,bug",
            cursor_at_rest: (0, 5),
            derived: derived_labels,
            derived_on_arrival: "[\"ui\", \"bug\"]",
            derived_after_one_question_mark: "[\"ui\", \"bug?\"]",
            derived_after_two_question_marks: "[\"ui\", \"bug??\"]",
        };
        question_marks_on_an_edit_field(&mut app, pane_id, &case).await;
    }
}
