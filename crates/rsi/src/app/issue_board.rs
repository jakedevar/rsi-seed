//! #5433 (#5430 K2): the kanban board view of the Local Issues tab: its
//! bounded read, its cursor and its card moves. The model (navigation, move
//! shaping, card text) is `crate::types::issue_board`; columns and ranks come
//! only from the daemon, and every move is one `MoveIssue` it may refuse.

use rsi_common::issue_workspace::GetIssueBoardRequestV1;
use uuid::Uuid;

use super::App;
use super::issues::{
    IssueWorkspaceAsyncError, IssueWorkspaceAsyncEvent, IssueWorkspaceAsyncPayload, async_error,
    now_ms, visible_mutation_error,
};
use crate::types::{
    ISSUE_BOARD_TUI_LIMIT, IssueBoardCardMove, IssueBoardNotice, IssueLocalView,
    IssueWorkspaceDataKind, IssueWorkspaceFocus, IssueWorkspaceLoadState,
    IssueWorkspaceRequestIdentity, IssueWorkspaceState, IssueWorkspaceTab, Pane, PaneId,
    issue_board_card, issue_board_column_title, issue_board_key_move_in_lane,
    issue_board_refusal_text, navigate_issue_board_in_lane, next_issue_board_wip,
    reconcile_issue_board_selection,
};

fn board_identity(state: &IssueWorkspaceState) -> Option<IssueWorkspaceRequestIdentity> {
    state.project_id.map(IssueWorkspaceRequestIdentity::Board)
}

fn set_notice(state: &mut IssueWorkspaceState, text: impl Into<String>, error: bool) {
    state.transient.board_notice = Some(IssueBoardNotice {
        text: text.into(),
        error,
    });
}

impl App {
    /// `v`: switch the Local tab between the table and the board. The
    /// selected Issue carries over as the board cursor and back.
    pub(crate) fn toggle_issue_board(&mut self, pane_id: PaneId) {
        let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id) else {
            return;
        };
        state.active_tab = IssueWorkspaceTab::Local;
        state.transient.board_notice = None;
        state.local.view = match state.local.view {
            IssueLocalView::Table => IssueLocalView::Board,
            IssueLocalView::Board => IssueLocalView::Table,
        };
        if state.local.view == IssueLocalView::Board {
            if let Some(issue_id) = state.local.selected_issue_id {
                state.local.board.issue_id = Some(issue_id);
            }
            if let Some(board) = &state.transient.board {
                state.local.board = reconcile_issue_board_selection(board, &state.local.board);
                state.local.selected_issue_id = state.local.board.issue_id;
            }
        }
        self.request_issue_workspace_active(pane_id, false);
        self.mark_dirty();
    }

    /// Read the whole board: one bounded page per column in one call.
    pub(super) fn request_issue_board_in_tab(&mut self, tab_index: usize, pane_id: PaneId) {
        let Some(tab) = self.tabs.get_mut(tab_index) else {
            return;
        };
        let Some(Pane::Issues(state)) = tab.layout.find_pane_mut(pane_id) else {
            return;
        };
        let kind = IssueWorkspaceDataKind::Board;
        let Some(project_id) = state.project_id else {
            let data = state.data_state_mut(kind);
            data.load_state = IssueWorkspaceLoadState::Error;
            data.error = Some("No project selected".to_string());
            return;
        };
        let identity = IssueWorkspaceRequestIdentity::Board(project_id);
        let Some(generation) = state.begin_request(kind, identity.clone()) else {
            return;
        };
        let has_last_good = state
            .transient
            .data_states
            .get(&kind)
            .is_some_and(|data| data.last_good_ms.is_some());
        let data = state.data_state_mut(kind);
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
                    .get_issue_board(GetIssueBoardRequestV1 {
                        project_id,
                        column: None,
                        after: None,
                        limit: Some(ISSUE_BOARD_TUI_LIMIT),
                        done_window_hours: None,
                        initiative_id: None,
                        filters: None,
                    })
                    .await
                    .map(IssueWorkspaceAsyncPayload::Board)
                    .map_err(async_error),
            };
            let _ = tx.send(IssueWorkspaceAsyncEvent {
                pane_id,
                project_id: Some(project_id),
                data_kind: kind,
                generation,
                request_identity: identity,
                outcome,
            });
        });
    }

    /// `h`/`l` and `j`/`k` on the board. A new card under the cursor loads
    /// the inspector, as a new table row does.
    pub(crate) fn navigate_issue_board_cursor(&mut self, pane_id: PaneId, dx: isize, dy: isize) {
        let mut inspect = None;
        if let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id)
            && let Some(board) = &state.transient.board
        {
            let next = navigate_issue_board_in_lane(
                board,
                &state.local.board,
                state.local.board_lane,
                dx,
                dy,
            );
            if next.issue_id != state.local.board.issue_id {
                inspect = next.issue_id;
                state.local.selected_associated_session_id = None;
            }
            state.local.selected_issue_id = next.issue_id;
            state.local.board = next;
            state.transient.cancel_confirmation = None;
            state.transient.archive_confirmation = None;
        }
        if let Some(issue_id) = inspect {
            self.request_issue_inspector(pane_id, issue_id);
        }
        self.mark_dirty();
    }

    /// `z`: the next swimlane mode. Purely a view choice: nothing is written
    /// and the cursor stays on its card.
    pub(crate) fn cycle_issue_board_lane(&mut self, pane_id: PaneId) {
        if let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id) {
            state.local.board_lane = state.local.board_lane.next();
            let text = format!("Swimlanes: {}", state.local.board_lane.title());
            set_notice(state, text, false);
        }
        self.mark_dirty();
    }

    /// `w`: the next WIP limit of the cursor's column (off by default). The
    /// limit only marks the column; it never refuses a move.
    pub(crate) fn cycle_issue_board_wip(&mut self, pane_id: PaneId) {
        if let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id) {
            let column = state.local.board.column();
            let next = next_issue_board_wip(state.local.board_wip.get(&column).copied());
            let title = issue_board_column_title(column);
            let text = match next {
                Some(limit) => {
                    state.local.board_wip.insert(column, limit);
                    format!("{title} WIP limit: {limit}")
                }
                None => {
                    state.local.board_wip.remove(&column);
                    format!("{title} WIP limit: off")
                }
            };
            set_notice(state, text, false);
        }
        self.mark_dirty();
    }

    /// `Enter` on the board: open the inspector on the selected card.
    pub(crate) fn open_issue_board_inspector(&mut self, pane_id: PaneId) {
        let issue_id = match self.active_tab_mut().layout.find_pane_mut(pane_id) {
            Some(Pane::Issues(state)) => {
                let Some(issue_id) = state.local.board.issue_id else {
                    return;
                };
                state.local.selected_issue_id = Some(issue_id);
                state.local.inspector_open = true;
                state.focus = IssueWorkspaceFocus::Inspector;
                issue_id
            }
            _ => return,
        };
        self.reconcile_associated_session_selection(pane_id, issue_id);
        self.request_issue_inspector(pane_id, issue_id);
        self.mark_dirty();
    }

    /// `H`/`L`/`J`/`K`/`D`: move the selected card. The daemon decides; a
    /// refusal shows its reason on the board.
    pub(crate) fn move_issue_board_card(&mut self, pane_id: PaneId, card_move: IssueBoardCardMove) {
        let tab_index = self.active_tab;
        let request = {
            let Some(Pane::Issues(state)) = self.active_tab_mut().layout.find_pane_mut(pane_id)
            else {
                return;
            };
            if state.transient.pending_board_move.is_some() {
                set_notice(state, "A card move is still saving…", true);
                self.mark_dirty();
                return;
            }
            let (Some(project_id), Some(board), Some(issue_id)) = (
                state.project_id,
                state.transient.board.as_ref(),
                state.local.board.issue_id,
            ) else {
                return;
            };
            match issue_board_key_move_in_lane(
                project_id,
                board,
                issue_id,
                card_move,
                state.local.board_lane,
                Uuid::new_v4().to_string(),
            ) {
                Ok(Some(request)) => request,
                Ok(None) => return,
                Err(message) => {
                    set_notice(state, message, true);
                    self.mark_dirty();
                    return;
                }
            }
        };
        self.submit_issue_board_move(tab_index, pane_id, request);
    }

    fn submit_issue_board_move(
        &mut self,
        tab_index: usize,
        pane_id: PaneId,
        request: rsi_common::issue_workspace::MoveIssueRequestV1,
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
        let kind = IssueWorkspaceDataKind::BoardMove;
        let identity = IssueWorkspaceRequestIdentity::BoardMove(request.idempotency_key.clone());
        let Some(generation) = state.begin_request(kind, identity.clone()) else {
            return;
        };
        let number = state
            .transient
            .board
            .as_ref()
            .and_then(|board| issue_board_card(board, request.issue_id))
            .map_or(0, |card| card.display_number);
        let target = request
            .to
            .column()
            .map_or("Cancelled", issue_board_column_title);
        set_notice(
            state,
            format!("Saving move of #{number} to {target}…"),
            false,
        );
        state.transient.pending_board_move = Some(request.clone());
        let socket_path = self.client.socket_path().to_path_buf();
        let tx = self.issues_tx.clone();
        tokio::spawn(async move {
            let mut client = crate::client::DaemonClient::new(socket_path);
            let outcome = match client.connect().await {
                Err(error) => Err(async_error(error)),
                Ok(()) => client
                    .move_issue(request)
                    .await
                    .map(IssueWorkspaceAsyncPayload::BoardMove)
                    .map_err(board_move_error),
            };
            let _ = tx.send(IssueWorkspaceAsyncEvent {
                pane_id,
                project_id: Some(project_id),
                data_kind: kind,
                generation,
                request_identity: identity,
                outcome,
            });
        });
        self.mark_dirty();
    }

    /// Apply a board read or a settled move (both arrive on `issues_tx`).
    pub(super) fn apply_issue_board_event(&mut self, event: IssueWorkspaceAsyncEvent) {
        let Some(tab_index) = self.tabs.iter().position(|tab| {
            matches!(
                tab.layout.find_pane(event.pane_id),
                Some(Pane::Issues(state)) if state.project_id == event.project_id
            )
        }) else {
            return;
        };
        let mut refresh = false;
        let mut inspect = None;
        let mut refused = None;
        {
            let Some(Pane::Issues(state)) =
                self.tabs[tab_index].layout.find_pane_mut(event.pane_id)
            else {
                return;
            };
            state.transient.in_flight.remove(&event.data_kind);
            if event.data_kind == IssueWorkspaceDataKind::BoardMove {
                // A move settles once; the board is re-read whatever the outcome.
                state.transient.pending_board_move = None;
                refresh = true;
                match event.outcome {
                    Ok(IssueWorkspaceAsyncPayload::BoardMove(result)) => {
                        let target = result
                            .to
                            .column()
                            .map_or("Cancelled", issue_board_column_title);
                        set_notice(
                            state,
                            format!(
                                "Moved #{} to {target}",
                                result.mutation.issue.display_number
                            ),
                            false,
                        );
                        if state.local.inspector_open {
                            inspect = Some(result.mutation.issue.id);
                        }
                    }
                    Ok(_) => {}
                    Err(error) => {
                        set_notice(state, error.message.clone(), true);
                        refused = Some(error.message);
                    }
                }
            } else if state.generation(event.data_kind) != event.generation
                || board_identity(state).as_ref() != Some(&event.request_identity)
            {
                refresh = true;
            } else {
                let now = now_ms();
                match event.outcome {
                    Ok(IssueWorkspaceAsyncPayload::Board(board)) => {
                        let data = state.data_state_mut(event.data_kind);
                        data.error = None;
                        data.load_state = IssueWorkspaceLoadState::Fresh;
                        data.last_refresh_ms = Some(now);
                        data.last_good_ms = Some(now);
                        let selection = reconcile_issue_board_selection(&board, &state.local.board);
                        if state.board_view() {
                            if selection.issue_id != state.local.selected_issue_id
                                && state.local.inspector_open
                            {
                                inspect = selection.issue_id;
                            }
                            state.local.selected_issue_id = selection.issue_id;
                        }
                        state.local.board = selection;
                        state.transient.board = Some(board);
                    }
                    Ok(_) => {}
                    Err(error) => {
                        let has_board = state.transient.board.is_some();
                        let data = state.data_state_mut(event.data_kind);
                        data.error = Some(error.message.clone());
                        data.last_refresh_ms = Some(now);
                        data.load_state = if error.access_denied {
                            IssueWorkspaceLoadState::AccessDenied
                        } else if has_board {
                            IssueWorkspaceLoadState::Stale
                        } else {
                            IssueWorkspaceLoadState::Error
                        };
                    }
                }
            }
        }
        let board_view = matches!(
            self.tabs[tab_index].layout.find_pane(event.pane_id),
            Some(Pane::Issues(state)) if state.board_view()
        );
        if refresh && board_view {
            self.request_issue_board_in_tab(tab_index, event.pane_id);
        }
        if let Some(issue_id) = inspect {
            self.request_issue_inspector_in_tab(tab_index, event.pane_id, issue_id);
        }
        if let Some(message) = refused {
            self.notify_error(message);
        }
        self.mark_dirty();
    }
}

impl App {
    /// #6311: the daemon's `issue_board_changed` push for `project_id` (`None`:
    /// a `subscription_reset`, so any project may have changed). Every Issues
    /// pane showing that project's board re-reads it; `begin_request` folds a
    /// change that lands while a read is in flight into one more read, so a
    /// burst costs one read. Returns whether any board was asked to refresh.
    pub(crate) fn refresh_issue_boards_on_push(&mut self, project_id: Option<Uuid>) -> bool {
        let mut targets = Vec::new();
        for (tab_index, tab) in self.tabs.iter().enumerate() {
            for pane_id in tab.layout.leaf_ids() {
                if let Some(Pane::Issues(state)) = tab.layout.find_pane(pane_id)
                    && state.board_view()
                    && project_id.is_none_or(|project| state.project_id == Some(project))
                {
                    targets.push((tab_index, pane_id));
                }
            }
        }
        for &(tab_index, pane_id) in &targets {
            self.request_issue_board_in_tab(tab_index, pane_id);
        }
        !targets.is_empty()
    }
}

/// A `MoveIssue` failure as the board shows it: the typed refusal's reason
/// and next action, a typed workspace error (stale version, ...), or the
/// transport error.
fn board_move_error(error: crate::client::ClientError) -> IssueWorkspaceAsyncError {
    let refusal = error.issue_board_move_refusal();
    let mut converted = async_error(error);
    match refusal {
        Some(refusal) => {
            converted.message = issue_board_refusal_text(&refusal);
            converted.workspace = None;
        }
        None if converted.workspace.is_some() => {
            converted.message = format!("Move refused: {}", visible_mutation_error(&converted));
        }
        None => converted.message = format!("Move not confirmed: {}", converted.message),
    }
    converted
}

#[cfg(test)]
#[path = "issue_board_tests.rs"]
mod tests;
