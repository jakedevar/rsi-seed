//! #8753: open a session by id wherever it sits, for `:goto` and the to-do open action.
use super::App;
use crate::types::{OverlayState, Pane, SearchTarget, SessionListZone, SessionState};
use rsi_common::agent_id_ref::{ID_PREFIX_MIN, IdRef, classify_id_ref};
use rsi_common::operator_todos::OPERATOR_TODO_SESSION_PREFIX;
use rsi_common::session_refs::ResolveSessionIdPrefixResultV1;
use rsi_common::types::{SessionStatus, is_container_kind};
use uuid::Uuid;

const MAX_ANCESTORS: usize = 64;

const NAMED_CANDIDATES: usize = 4;

/// Why [`App::open_session_anywhere`] did not show a session. The two kinds
/// are told apart by type, not by their text: a caller shows a session that
/// is not there as an error and a refusal over unsaved work as the plain
/// notice of the rule (#1380).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SessionNotOpened {
    /// The session is not there: the daemon does not have it, or it was
    /// deleted. The text says which.
    Unavailable(String),
    /// The pane the session would open in holds this unsaved work.
    UnsavedWork(super::navigation::UnsavedWork),
}

impl App {
    pub(crate) async fn goto_session(&mut self, input: &str) {
        let text = input.trim();
        let text = text
            .strip_prefix(OPERATOR_TODO_SESSION_PREFIX)
            .unwrap_or(text);
        let id = match classify_id_ref(text) {
            IdRef::Full(id) => id,
            IdRef::Prefix(hex) => match self.client.resolve_session_id_prefix(&hex).await {
                Ok(found) => match found.session_ids.as_slice() {
                    [id] => *id,
                    [] => {
                        self.notify_error(format!(
                            "Unknown session: no session id starts with {text}"
                        ));
                        return;
                    }
                    _ => {
                        self.notify_error(ambiguous(text, &found));
                        return;
                    }
                },
                Err(error) => {
                    self.notify_error(format!("Could not look up session {text}: {error}"));
                    return;
                }
            },
            IdRef::TooShort => {
                self.notify_error(format!(
                    "Session prefix {text} is too short: give at least {ID_PREFIX_MIN} hex characters"
                ));
                return;
            }
            IdRef::Invalid => {
                if text.is_empty() {
                    self.notify("Usage: :goto <session id or unique prefix>");
                } else {
                    self.notify_error(format!("Not a session id: {text}"));
                }
                return;
            }
        };
        match self.open_session_anywhere(id).await {
            Ok(()) => {}
            Err(SessionNotOpened::Unavailable(why)) => self.notify_error(why),
            Err(SessionNotOpened::UnsavedWork(work)) => self.notify(work.session_refusal()),
        }
    }

    /// # Errors
    /// Why the session is not shown, by kind: it is not there
    /// ([`SessionNotOpened::Unavailable`], with the message for the operator),
    /// or the pane it would open in holds unsaved work
    /// ([`SessionNotOpened::UnsavedWork`], [`App::focused_pane_unsaved_work`]).
    /// That pane is asked once the session's project tab has the focus, and
    /// before the list is unfolded: a refusal leaves the overlay closed and
    /// that tab the active one (#1380).
    pub(crate) async fn open_session_anywhere(&mut self, id: Uuid) -> Result<(), SessionNotOpened> {
        self.load_session_row(id)
            .await
            .map_err(SessionNotOpened::Unavailable)?;
        let mut ancestors: Vec<Uuid> = Vec::new();
        let mut current = id;
        while ancestors.len() < MAX_ANCESTORS {
            let Some(parent) = self
                .sessions
                .get(&current)
                .and_then(|state| state.session.parent_id)
            else {
                break;
            };
            if parent == id
                || ancestors.contains(&parent)
                || self.load_session_row(parent).await.is_err()
            {
                break;
            }
            ancestors.push(parent);
            current = parent;
        }
        let project = self
            .sessions
            .get(&id)
            .and_then(|state| state.session.project_id);
        self.overlay = OverlayState::None;
        crate::overlay::global_manager_workspace::focus_project_tab(self, project);
        if let Some(work) = self.focused_pane_unsaved_work() {
            self.mark_dirty();
            return Err(SessionNotOpened::UnsavedWork(work));
        }
        self.unfold_down_to(id, &ancestors);
        self.open_session_in_current_pane(id);
        self.select_list_row(id);
        self.trigger_focus_fetch_if_needed(id);
        self.mark_dirty();
        Ok(())
    }

    async fn load_session_row(&mut self, id: Uuid) -> Result<(), String> {
        if self.sessions.contains_key(&id) {
            return Ok(());
        }
        let session = self
            .client
            .get_session(id)
            .await
            .map_err(|error| format!("Session {id} is unavailable: {error}"))?;
        if session.status == SessionStatus::Deleted {
            return Err(format!("Session {id} was deleted"));
        }
        self.upsert_session(session.clone());
        self.sessions
            .entry(id)
            .or_insert_with(|| SessionState::new(session));
        Ok(())
    }

    // #8753: containers unfold in place; any other ancestor has to be drilled into.
    fn unfold_down_to(&mut self, target: Uuid, ancestors: &[Uuid]) {
        if self.search_target == SearchTarget::SessionList {
            self.search_query.clear();
        }
        let in_place = |id: &Uuid| {
            self.sessions.get(id).is_some_and(|state| {
                is_container_kind(state.session.session_kind)
                    && state.session.status != SessionStatus::Archived
                    && self.session_order.contains(id)
            })
        };
        let barrier = ancestors.iter().position(|id| !in_place(id));
        let unfold = barrier.map_or(ancestors, |at| &ancestors[..at]);
        for id in unfold {
            if let Some(state) = self.sessions.get_mut(id) {
                state.list_card_expanded = true;
            }
        }
        let path = barrier.map_or_else(Vec::new, |at| {
            ancestors[at..].iter().rev().copied().collect()
        });
        self.tabs[self.active_tab].descent_path = path;
        self.recalculate_filtered_order();
        let archived = self
            .sessions
            .get(&target)
            .is_some_and(|state| state.session.status == SessionStatus::Archived);
        if archived && !self.filtered_archived_order.contains(&target) {
            self.filtered_archived_order.push(target);
        }
        self.reconcile_all_session_list_selections(false);
        self.invalidate_card_cache();
    }

    // #8753: lifecycle keys in a detail view act on the selected row, so select the one shown.
    fn select_list_row(&mut self, id: Uuid) {
        let main = self.session_index_of(&id);
        let archive = self
            .filtered_archived_order
            .iter()
            .position(|other| *other == id);
        let tab = &mut self.tabs[self.active_tab];
        let leaves = tab.layout.leaf_ids();
        let select = |pane: &mut Pane| {
            if let Pane::SessionList {
                selected_index,
                selected_session,
                active_zone,
                archive_selected_index,
                ..
            } = pane
            {
                *selected_session = Some(id);
                if let Some(at) = main {
                    *selected_index = at;
                    *active_zone = SessionListZone::Main;
                } else if let Some(at) = archive {
                    *archive_selected_index = at;
                    *active_zone = SessionListZone::Archive;
                }
            }
        };
        for leaf in leaves {
            if let Some(pane) = tab.layout.find_pane_mut(leaf) {
                select(pane);
            }
        }
        select(&mut tab.session_list_state);
    }
}

fn ambiguous(text: &str, found: &ResolveSessionIdPrefixResultV1) -> String {
    let named = found
        .session_ids
        .iter()
        .take(NAMED_CANDIDATES)
        .map(|id| id.to_string()[..13].to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let more = if found.truncated || found.session_ids.len() > NAMED_CANDIDATES {
        " and more"
    } else {
        ""
    };
    format!("Ambiguous session prefix {text}: matches {named}{more}; type more characters")
}

#[cfg(test)]
#[path = "session_jump_tests.rs"]
mod tests;
