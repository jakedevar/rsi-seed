//! Tab/split layout operations for App.

use super::{App, replace_node};
use crate::types::{Pane, PaneId, SplitDirection, SplitNode, Tab};
use uuid::Uuid;

impl App {
    /// Generate a new unique PaneId.
    pub fn alloc_pane_id(&mut self) -> PaneId {
        let id = PaneId(self.next_pane_id);
        self.next_pane_id += 1;
        id
    }

    /// Get the active tab.
    pub fn active_tab(&self) -> &Tab {
        &self.tabs[self.active_tab]
    }

    /// Get the active tab mutably.
    pub fn active_tab_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active_tab]
    }

    /// Get the pane ID used for user interactions.
    /// When `detail_list_focused` is true and the real focused pane is a
    /// SessionDetail, this returns the SessionList pane ID instead, so all
    /// existing action handlers (nav, fold, search, lifecycle, etc.)
    /// automatically operate on the session list clone within the detail view.
    ///
    /// If no SessionList pane exists in the layout tree (single-pane detail
    /// view), returns `DETAIL_LIST_SENTINEL` which maps to the tab-stored
    /// `session_list_state` via `Tab::find_pane[_mut]()`.
    pub fn interaction_pane_id(&self) -> PaneId {
        let tab = self.active_tab();
        if self.detail_list_focused {
            if matches!(
                tab.layout.find_pane(tab.focused_pane),
                Some(Pane::SessionDetail { .. })
            ) {
                // First check if there's a real SessionList pane in the tree (split layout)
                for pid in tab.layout.leaf_ids() {
                    if matches!(tab.layout.find_pane(pid), Some(Pane::SessionList { .. })) {
                        return pid;
                    }
                }
                // No SessionList in tree — use the tab-stored session list state
                return crate::types::DETAIL_LIST_SENTINEL;
            }
        }
        tab.focused_pane
    }

    /// Get the focused pane in the active tab.
    /// Proxied through `interaction_pane_id()` so that when the detail list
    /// is focused, this returns the SessionList pane (from tree or tab state).
    pub fn focused_pane(&self) -> Option<&Pane> {
        let id = self.interaction_pane_id();
        self.active_tab().find_pane(id)
    }

    /// Get the focused pane mutably in the active tab.
    /// Proxied through `interaction_pane_id()`.
    pub fn focused_pane_mut(&mut self) -> Option<&mut Pane> {
        let id = self.interaction_pane_id();
        self.active_tab_mut().find_pane_mut(id)
    }

    /// Bump the card generation counter to invalidate session list height caches.
    pub fn invalidate_card_cache(&mut self) {
        self.card_generation = self.card_generation.wrapping_add(1);
    }

    /// Whether the focused pane is a session list.
    pub fn focused_pane_is_session_list(&self) -> bool {
        matches!(self.focused_pane(), Some(Pane::SessionList { .. }))
    }

    /// Get the session list pane mutably from the current tab, regardless of focus.
    /// Checks layout tree first, falls back to tab-stored `session_list_state`.
    pub fn session_list_pane_mut(&mut self) -> &mut crate::types::Pane {
        let tab = &self.tabs[self.active_tab];
        // Check if any leaf in the layout tree is a SessionList
        for pid in tab.layout.leaf_ids() {
            if matches!(
                tab.layout.find_pane(pid),
                Some(crate::types::Pane::SessionList { .. })
            ) {
                return self.tabs[self.active_tab]
                    .layout
                    .find_pane_mut(pid)
                    .unwrap();
            }
        }
        // No SessionList in tree — use the tab-stored session list state
        &mut self.tabs[self.active_tab].session_list_state
    }

    /// Get the currently selected session ID from the focused pane.
    pub fn selected_session_id(&self) -> Option<Uuid> {
        match self.focused_pane()? {
            Pane::SessionList {
                selected_session, ..
            } => *selected_session,
            Pane::SessionDetail { session_id } => Some(*session_id),
            Pane::Settings | Pane::PromptCreator | Pane::Issues(_) => None,
        }
    }

    /// Get the working directory of the focused session (if any).
    pub fn focused_session_working_dir(&self) -> Option<std::path::PathBuf> {
        match self.focused_pane() {
            Some(Pane::SessionDetail { session_id }) => self
                .sessions
                .get(session_id)
                .map(|s| s.session.working_dir.clone()),
            _ => self
                .selected_session_id()
                .and_then(|id| self.sessions.get(&id))
                .map(|s| s.session.working_dir.clone()),
        }
    }

    /// Get the cached viewport height of the currently focused session detail pane.
    /// Returns None if the focused pane is not a session detail or the session doesn't exist.
    pub fn focused_session_viewport(&self) -> Option<usize> {
        match self.focused_pane()? {
            Pane::SessionDetail { session_id } => self
                .sessions
                .get(session_id)
                .map(|s| s.last_viewport_height),
            _ => None,
        }
    }

    /// Get the currently selected session state.
    pub fn selected_session_state(&self) -> Option<&crate::types::SessionState> {
        self.selected_session_id()
            .and_then(|id| self.sessions.get(&id))
    }

    /// Resolve the effective topology for a session by walking its
    /// `parent_id` chain to the first ancestor with `workflow_id.is_some()`.
    /// Honors `workflow_id_override` first (returns it immediately if set).
    /// Mirrors `rsid::session::hierarchy_ops::effective_topology_with_override`.
    ///
    /// Returns `None` if the session is unknown, no ancestor carries a
    /// topology, or the walk hits the depth cap (cycle protection).
    ///
    /// Per P1.3 (topology-on-epic): consumers must derive on read rather
    /// than trust `state.session.workflow_id`, which is `None` on every
    /// child spawned after the kill-the-copy change.
    pub fn effective_topology(&self, session_id: Uuid) -> Option<Uuid> {
        let state = self.sessions.get(&session_id)?;
        if state.session.workflow_id_override.is_some() {
            return state.session.workflow_id_override;
        }
        if state.session.workflow_id.is_some() {
            return state.session.workflow_id;
        }
        let mut cursor: Option<Uuid> = state.session.parent_id;
        let mut depth: u32 = 1;
        while let Some(pid) = cursor {
            if depth >= super::MAX_HIERARCHY_DEPTH {
                tracing::warn!(
                    %session_id,
                    depth,
                    "App::effective_topology depth cap reached — possible parent_id cycle"
                );
                return None;
            }
            let ancestor = self.sessions.get(&pid)?;
            if ancestor.session.workflow_id.is_some() {
                return ancestor.session.workflow_id;
            }
            cursor = ancestor.session.parent_id;
            depth += 1;
        }
        None
    }

    // --- Tab operations ---

    /// Create a new tab with a session list pane.
    pub fn create_tab(&mut self) {
        let pane_id = self.alloc_pane_id();
        let list_pane = Pane::SessionList {
            selected_index: 0,
            selected_session: self.session_id_at(0),
            scroll_offset: 0,
            active_zone: Default::default(),
            archive_selected_index: 0,
            jobs_selected_index: 0,
        };
        let tab = Tab {
            name: format!("[{}]", self.tabs.len() + 1),
            session_list_state: list_pane.clone(),
            layout: SplitNode::Leaf {
                pane: list_pane,
                id: pane_id,
            },
            focused_pane: pane_id,
            project_id: self.active_project_id(),
            detail_split_offset: 0,
            layout_x_offset_adj: 0,
            session_list_width_pct: 0,
            descent_path: Vec::new(),
            bottom_focus_target: crate::types::BottomZone::Off,
            mini_dag_focus: None,
        };
        self.tabs.push(tab);
        self.active_tab = self.tabs.len() - 1;
    }

    /// Open a session directly in a new tab's detail view.
    pub fn open_session_in_new_tab(&mut self, session_id: Uuid) {
        // Auto-scroll to bottom when entering session detail
        if let Some(state) = self.sessions.get_mut(&session_id) {
            state.follow_tail = true;
            // D2: stamp-on-entry — this session's detail view is now seen.
            state.last_seen_events_generation = state.events_generation;
        }
        let pane_id = self.alloc_pane_id();
        let tab = Tab {
            name: String::new(),
            session_list_state: Tab::default_session_list_state(),
            layout: SplitNode::Leaf {
                pane: Pane::SessionDetail { session_id },
                id: pane_id,
            },
            focused_pane: pane_id,
            project_id: self.active_project_id(),
            detail_split_offset: 0,
            layout_x_offset_adj: 0,
            session_list_width_pct: 0,
            descent_path: Vec::new(),
            bottom_focus_target: crate::types::BottomZone::Off,
            mini_dag_focus: None,
        };
        self.tabs.push(tab);
        self.active_tab = self.tabs.len() - 1;
        self.sync_project_filter();
        self.last_viewed_session = Some(session_id);
        self.push_jumplist(session_id);
        self.run_navigation_effect_if_changed();
    }

    /// Open a session in a new vertical split pane.
    pub fn open_session_in_new_split(&mut self, session_id: Uuid) {
        if let Some(state) = self.sessions.get_mut(&session_id) {
            state.follow_tail = true;
            // D2: stamp-on-entry — this session's detail view is now seen.
            state.last_seen_events_generation = state.events_generation;
        }

        let new_pane_id = self.alloc_pane_id();
        let split_id = self.alloc_pane_id();

        let tab = &mut self.tabs[self.active_tab];
        let focused = tab.focused_pane;

        tab.layout = replace_node(tab.layout.clone(), focused, |original| SplitNode::Split {
            direction: SplitDirection::Vertical,
            first: Box::new(original),
            second: Box::new(SplitNode::Leaf {
                pane: Pane::SessionDetail { session_id },
                id: new_pane_id,
            }),
            id: split_id,
        });

        tab.focused_pane = new_pane_id;

        self.last_viewed_session = Some(session_id);
        self.push_jumplist(session_id);
        self.run_navigation_effect_if_changed();
    }

    /// Switch to the next workspace (L / gt).
    pub fn next_tab(&mut self) {
        if self.tabs.len() <= 1 {
            return;
        }
        self.active_tab = (self.active_tab + 1) % self.tabs.len();
        self.detail_list_focused = false;
        self.sync_project_filter();
        // View-switch effect: each tab carries its own descent_path,
        // so changing tabs is a navigation-node change. Fire the
        // useEffect-style dependency check so the new tab's active
        // node gets a targeted refresh.
        self.run_navigation_effect_if_changed();
    }

    /// Switch to the previous workspace (H / gT).
    pub fn prev_tab(&mut self) {
        if self.tabs.len() <= 1 {
            return;
        }
        self.active_tab = if self.active_tab == 0 {
            self.tabs.len() - 1
        } else {
            self.active_tab - 1
        };
        self.detail_list_focused = false;
        self.sync_project_filter();
        // View-switch effect: see `next_tab` for rationale.
        self.run_navigation_effect_if_changed();
    }

    /// Close the active workspace. If it's the last, quit.
    pub fn close_tab(&mut self) {
        if self.tabs.len() <= 1 {
            self.quit = true;
            return;
        }
        self.tabs.remove(self.active_tab);
        if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len() - 1;
        }
        self.prune_pre_issues_panes_of_closed_leaves();
        self.sync_project_filter();
        self.run_navigation_effect_if_changed();
    }

    /// Drop every entry of `pre_issues_panes` whose key is not a live leaf of
    /// some tab: the pane an Issues workspace replaced is of no use once its
    /// leaf is closed. Only the leaf id is asked. A live leaf keeps its
    /// entry whatever it shows now: Settings can lie over the Issues
    /// workspace, and a session can be written over it (#1380).
    pub(super) fn prune_pre_issues_panes_of_closed_leaves(&mut self) {
        let live: std::collections::HashSet<PaneId> = self
            .tabs
            .iter()
            .flat_map(|tab| tab.layout.leaf_ids())
            .collect();
        self.pre_issues_panes
            .retain(|pane_id, _| live.contains(pane_id));
    }

    // --- Split operations ---

    /// Split the focused pane. New pane opens a session list.
    pub fn split_focused(&mut self, direction: SplitDirection) {
        // Collect data from self before taking &mut tab (avoids borrow conflicts)
        let new_id = self.alloc_pane_id();
        let split_id = self.alloc_pane_id();
        let first_session = self.session_id_at(0);

        let tab = &mut self.tabs[self.active_tab];
        let focused = tab.focused_pane;

        // Find and replace the focused leaf with a split containing the original + new pane
        tab.layout = replace_node(tab.layout.clone(), focused, |original| SplitNode::Split {
            direction,
            first: Box::new(original),
            second: Box::new(SplitNode::Leaf {
                pane: Pane::SessionList {
                    selected_index: 0,
                    selected_session: first_session,
                    scroll_offset: 0,
                    active_zone: Default::default(),
                    archive_selected_index: 0,
                    jobs_selected_index: 0,
                },
                id: new_id,
            }),
            id: split_id,
        });

        // Keep focus on the original pane
    }

    /// Close the focused pane. If it's the only pane in the tab, close the tab.
    pub fn close_focused_pane(&mut self) {
        let focused = self.tabs[self.active_tab].focused_pane;
        let leaf_ids = self.tabs[self.active_tab].layout.leaf_ids();

        if leaf_ids.len() <= 1 {
            // Only one pane — close the tab
            self.close_tab();
            return;
        }

        // Find the next pane to focus
        let current_idx = leaf_ids.iter().position(|id| *id == focused).unwrap_or(0);
        let next_focus = if current_idx + 1 < leaf_ids.len() {
            leaf_ids[current_idx + 1]
        } else {
            leaf_ids[current_idx.saturating_sub(1)]
        };

        let tab = &mut self.tabs[self.active_tab];
        if let Some(new_layout) = tab.layout.clone().remove_pane(focused) {
            tab.layout = new_layout;
            tab.focused_pane = next_focus;
        }
        self.prune_pre_issues_panes_of_closed_leaves();
        self.run_navigation_effect_if_changed();
    }

    /// Close all panes except the focused one (:only).
    pub fn close_other_panes(&mut self) {
        let tab = &self.tabs[self.active_tab];
        let focused = tab.focused_pane;
        // Clone the focused pane's data, then replace layout
        if let Some(pane) = tab.layout.find_pane(focused).cloned() {
            self.tabs[self.active_tab].layout = SplitNode::Leaf { pane, id: focused };
        }
        self.prune_pre_issues_panes_of_closed_leaves();
    }

    /// Move focus to the neighboring pane in the given direction.
    pub fn focus_neighbor(&mut self, direction: super::NavDirection) {
        let tab = &mut self.tabs[self.active_tab];
        let leaf_ids = tab.layout.leaf_ids();
        if leaf_ids.len() <= 1 {
            return;
        }

        let current_idx = leaf_ids
            .iter()
            .position(|id| *id == tab.focused_pane)
            .unwrap_or(0);

        // Simplified: Left/Up goes to previous leaf, Right/Down goes to next leaf.
        // Full directional awareness requires position tracking (deferred to modalkit Phase 4C).
        let next_idx = match direction {
            super::NavDirection::Left | super::NavDirection::Up => {
                if current_idx > 0 {
                    current_idx - 1
                } else {
                    leaf_ids.len() - 1
                }
            }
            super::NavDirection::Right | super::NavDirection::Down => {
                (current_idx + 1) % leaf_ids.len()
            }
        };

        tab.focused_pane = leaf_ids[next_idx];
        self.run_navigation_effect_if_changed();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn two_issues_entries_on_live_leaves() -> (App, PaneId, PaneId) {
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        app.tabs[app.active_tab].project_id = Some(Uuid::new_v4());
        let session_id = app.selected_session_id().expect("a session in the list");
        let first = app.open_or_focus_issues();
        assert!(
            app.open_session_in_current_pane(session_id),
            "a session is written over the clean Issues leaf, whose entry stays"
        );
        app.split_focused(SplitDirection::Vertical);
        app.focus_neighbor(crate::app::NavDirection::Right);
        let second = app.open_or_focus_issues();
        assert_ne!(
            first, second,
            "the second Issues workspace has its own leaf"
        );
        assert_eq!(app.active_tab().focused_pane, second);
        assert_eq!(
            kept(&app),
            vec![first, second],
            "each leaf an Issues workspace was opened on has its entry"
        );
        (app, first, second)
    }

    fn kept(app: &App) -> Vec<PaneId> {
        let mut ids: Vec<PaneId> = app.pre_issues_panes.keys().copied().collect();
        ids.sort_by_key(|id| id.0);
        ids
    }

    #[tokio::test]
    async fn closing_the_focused_pane_drops_its_issues_entry_and_keeps_the_entry_of_the_leaf_that_lives()
     {
        let (mut app, first, second) = two_issues_entries_on_live_leaves();
        app.close_focused_pane();
        assert_eq!(
            app.active_tab().layout.leaf_ids(),
            vec![first],
            "the focused leaf {second:?} is closed"
        );
        assert_eq!(
            kept(&app),
            vec![first],
            "the closed leaf's entry is gone; the live leaf keeps its entry though it shows a session now"
        );
    }

    #[tokio::test]
    async fn closing_the_other_panes_drops_their_issues_entries_and_keeps_the_focused_leafs() {
        let (mut app, first, second) = two_issues_entries_on_live_leaves();
        app.close_other_panes();
        assert_eq!(
            app.active_tab().layout.leaf_ids(),
            vec![second],
            "only the focused leaf is left: {first:?} is closed"
        );
        assert_eq!(
            kept(&app),
            vec![second],
            "the closed leaf's entry is gone and the focused leaf keeps its own"
        );
    }

    #[tokio::test]
    async fn closing_a_tab_drops_the_issues_entries_of_its_leaves_and_keeps_those_of_the_other_tabs()
     {
        let (mut app, first, second) = two_issues_entries_on_live_leaves();
        app.create_tab();
        let third = app.open_or_focus_issues();
        assert_eq!(
            kept(&app),
            vec![first, second, third],
            "the new tab's Issues workspace has its entry too"
        );
        app.close_tab();
        assert_eq!(app.tabs.len(), 1, "the new tab is closed");
        assert_eq!(
            kept(&app),
            vec![first, second],
            "the closed tab's entry is gone and the entries of the tab that lives stay"
        );
    }

    fn project(name: &str) -> rsi_common::types::Project {
        rsi_common::types::Project {
            id: Uuid::new_v4(),
            name: name.into(),
            path: None,
            description: None,
            color: rsi_common::types::Project::DEFAULT_COLOR.into(),
            context_files: None,
            created_at: chrono::DateTime::UNIX_EPOCH,
            updated_at: chrono::DateTime::UNIX_EPOCH,
        }
    }

    #[tokio::test]
    async fn a_projects_list_without_a_tabs_project_removes_the_tab_with_its_issues_entries_and_keeps_those_of_the_other_tab()
     {
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        let stays = project("stays");
        let leaves = project("leaves");
        assert!(
            app.update_projects(vec![stays.clone(), leaves.clone()]),
            "the projects list holds both projects"
        );
        app.tabs[app.active_tab].project_id = Some(stays.id);
        let first = app.open_or_focus_issues();
        app.open_project_workspace(leaves.id);
        let second = app.open_or_focus_issues();
        assert_eq!(
            (app.tabs.len(), app.active_tab),
            (2, 1),
            "two project tabs, the second one active"
        );
        assert_eq!(
            kept(&app),
            vec![first, second],
            "an Issues entry on a leaf of each tab"
        );

        assert!(
            app.update_projects(vec![stays.clone()]),
            "the projects list came back without one project: a tab was removed"
        );
        assert_eq!(
            app.tabs
                .iter()
                .map(|tab| tab.project_id)
                .collect::<Vec<_>>(),
            vec![Some(stays.id)],
            "the tab of the project that is gone is removed"
        );
        assert_eq!(
            app.active_tab, 0,
            "the active tab is the one tab that is left"
        );
        assert_eq!(
            kept(&app),
            vec![first],
            "the removed tab's entry is gone and the other tab's entry stays"
        );
        assert!(
            app.restore_pre_issues_pane(),
            "the Issues workspace of the tab that is left still closes onto the pane it replaced"
        );
    }

    #[tokio::test]
    async fn when_the_only_tab_loses_its_project_no_leaf_closes_and_every_issues_entry_stays() {
        let (mut app, first, second) = two_issues_entries_on_live_leaves();
        assert!(
            app.update_projects(Vec::new()),
            "the only tab's project is not in the list"
        );
        assert_eq!(app.tabs.len(), 1, "the only tab is not removed");
        assert_eq!(app.tabs[0].project_id, None, "it shows every project now");
        let mut leaves = app.active_tab().layout.leaf_ids();
        leaves.sort_by_key(|id| id.0);
        assert_eq!(leaves, vec![first, second], "no leaf closed");
        assert_eq!(
            kept(&app),
            vec![first, second],
            "every entry stays: each is under a live leaf"
        );
    }

    const A: usize = 0;
    const B: usize = 1;
    const C: usize = 2;
    const D: usize = 3;

    fn four_project_tabs_of_two_sessions_each() -> (App, Vec<rsi_common::types::Project>) {
        let mut app = crate::app::app_test_helpers::with_session_list(8);
        let projects: Vec<_> = ["a", "b", "c", "d"].into_iter().map(project).collect();
        app.session_order = app.filtered_session_order.clone();
        for (idx, id) in app.session_order.clone().into_iter().enumerate() {
            app.sessions
                .get_mut(&id)
                .expect("a fixture session")
                .session
                .project_id = Some(projects[idx / 2].id);
        }
        assert!(
            app.update_projects(projects.clone()),
            "the projects list holds the four projects"
        );
        app.tabs[0].project_id = Some(projects[A].id);
        for project in &projects[1..] {
            app.open_project_workspace(project.id);
        }
        assert_eq!(
            app.tabs
                .iter()
                .map(|tab| tab.project_id)
                .collect::<Vec<_>>(),
            projects
                .iter()
                .map(|project| Some(project.id))
                .collect::<Vec<_>>(),
            "four project tabs in the order A B C D"
        );
        (app, projects)
    }

    type ListCursor = (usize, Option<Uuid>, usize);

    fn list_cursor(pane: &Pane) -> ListCursor {
        let Pane::SessionList {
            selected_index,
            selected_session,
            scroll_offset,
            ..
        } = pane
        else {
            panic!("a session list pane, found {pane:?}");
        };
        (*selected_index, *selected_session, *scroll_offset)
    }

    fn put_the_cursor_on_the_second_session(pane: &mut Pane, second: Uuid) {
        let Pane::SessionList {
            selected_index,
            selected_session,
            scroll_offset,
            ..
        } = pane
        else {
            panic!("a session list pane, found {pane:?}");
        };
        *selected_index = 1;
        *selected_session = Some(second);
        *scroll_offset = 1;
    }

    fn cursors_of_the_active_tab(app: &App) -> (ListCursor, ListCursor) {
        let tab = app.active_tab();
        (
            list_cursor(
                tab.layout
                    .find_pane(tab.focused_pane)
                    .expect("the focused pane"),
            ),
            list_cursor(&tab.session_list_state),
        )
    }

    struct OperatorsTab {
        leaf: PaneId,
        project: Uuid,
        second_session: Uuid,
    }

    fn stand_on_the_second_session_of_tab(app: &mut App, index: usize) -> OperatorsTab {
        app.active_tab = index;
        app.sync_project_filter();
        assert_eq!(
            app.filtered_session_order.len(),
            2,
            "the tab's project has two sessions"
        );
        let second_session = app.session_id_at(1).expect("the second session");
        let tab = &mut app.tabs[index];
        let leaf = tab.focused_pane;
        put_the_cursor_on_the_second_session(
            tab.layout.find_pane_mut(leaf).expect("the focused pane"),
            second_session,
        );
        put_the_cursor_on_the_second_session(&mut tab.session_list_state, second_session);
        OperatorsTab {
            leaf,
            project: tab.project_id.expect("a project tab"),
            second_session,
        }
    }

    fn without(
        projects: &[rsi_common::types::Project],
        gone: &[usize],
    ) -> Vec<rsi_common::types::Project> {
        projects
            .iter()
            .enumerate()
            .filter(|(index, _)| !gone.contains(index))
            .map(|(_, project)| project.clone())
            .collect()
    }

    fn assert_the_operator_is_still_on_their_tab_with_the_cursor_where_it_was(
        app: &App,
        operators: &OperatorsTab,
        index_after: usize,
    ) {
        assert_eq!(
            app.active_tab, index_after,
            "the active index follows the operator's tab"
        );
        assert_eq!(
            app.active_tab().focused_pane,
            operators.leaf,
            "the active tab is the tab the operator was on"
        );
        assert_eq!(app.active_tab().project_id, Some(operators.project));
        assert_eq!(
            app.current_project_id,
            Some(operators.project),
            "the filter is the operator's project"
        );
        let stands = (1, Some(operators.second_session), 1);
        assert_eq!(
            cursors_of_the_active_tab(app),
            (stands, stands),
            "the list cursor and scroll stand on the second session, in the pane and in the tab's kept list state"
        );
    }

    #[tokio::test]
    async fn on_the_third_tab_when_the_second_tabs_project_goes_the_operator_stays_on_their_tab_with_the_cursor_where_it_was_and_the_list_is_recalculated_and_saved()
     {
        let (mut app, projects) = four_project_tabs_of_two_sessions_each();
        let operators = stand_on_the_second_session_of_tab(&mut app, C);
        let arrived = Uuid::new_v4();
        let mut session = crate::app::app_test_helpers::baseline_session(
            arrived,
            rsi_common::types::SessionKind::Standard,
        );
        session.project_id = Some(operators.project);
        app.sessions
            .insert(arrived, crate::types::SessionState::new(session));
        app.session_order.push(arrived);
        assert_eq!(
            crate::state::PersistedState::load().state.active_tab,
            C,
            "the saved state names the third tab before the list comes"
        );

        assert!(
            app.update_projects(without(&projects, &[B])),
            "a tab was removed"
        );
        assert_eq!(app.tabs.len(), 3, "the second tab is removed");
        assert_the_operator_is_still_on_their_tab_with_the_cursor_where_it_was(&app, &operators, 1);
        assert_eq!(
            app.filtered_session_order.len(),
            3,
            "the filtered order is recalculated: it holds the session that arrived for this project"
        );
        assert!(app.filtered_session_order.contains(&arrived));
        let saved = crate::state::PersistedState::load().state;
        assert_eq!(
            (saved.active_tab, saved.current_project_id),
            (1, Some(operators.project)),
            "the state is saved with the operator's tab at its new index"
        );
    }

    #[tokio::test]
    async fn on_the_first_tab_when_a_later_tabs_project_goes_the_operator_stays_on_the_first_tab_with_the_cursor_where_it_was()
     {
        let (mut app, projects) = four_project_tabs_of_two_sessions_each();
        let operators = stand_on_the_second_session_of_tab(&mut app, A);
        assert!(
            app.update_projects(without(&projects, &[C])),
            "a tab was removed"
        );
        assert_eq!(app.tabs.len(), 3, "the third tab is removed");
        assert_the_operator_is_still_on_their_tab_with_the_cursor_where_it_was(&app, &operators, 0);
    }

    #[tokio::test]
    async fn on_the_second_tab_when_the_first_and_third_tabs_projects_go_in_one_list_the_operator_stays_on_their_tab_at_index_zero()
     {
        let (mut app, projects) = four_project_tabs_of_two_sessions_each();
        let operators = stand_on_the_second_session_of_tab(&mut app, B);
        assert!(
            app.update_projects(without(&projects, &[A, C])),
            "two tabs were removed"
        );
        assert_eq!(
            app.tabs
                .iter()
                .map(|tab| tab.project_id)
                .collect::<Vec<_>>(),
            vec![Some(projects[B].id), Some(projects[D].id)],
            "the first and the third tab are removed"
        );
        assert_the_operator_is_still_on_their_tab_with_the_cursor_where_it_was(&app, &operators, 0);
    }

    fn assert_the_operator_is_on_the_tab_of(
        app: &App,
        project: &rsi_common::types::Project,
        index_after: usize,
    ) {
        assert_eq!(app.active_tab, index_after);
        assert_eq!(
            app.active_tab().project_id,
            Some(project.id),
            "the active tab is the tab of project {}",
            project.name
        );
        assert_eq!(
            app.current_project_id,
            Some(project.id),
            "the filter is that tab's project"
        );
        assert_eq!(
            app.filtered_session_order.len(),
            2,
            "the list shows that project's two sessions"
        );
        let first = (0, app.session_id_at(0), 0);
        assert_eq!(
            cursors_of_the_active_tab(app),
            (first, first),
            "that tab's cursor is synced to its first session, as a tab switch does"
        );
    }

    #[tokio::test]
    async fn on_the_second_tab_when_its_own_project_goes_the_operator_is_on_the_tab_that_takes_its_place_with_that_tabs_filter()
     {
        let (mut app, projects) = four_project_tabs_of_two_sessions_each();
        stand_on_the_second_session_of_tab(&mut app, B);
        assert!(
            app.update_projects(without(&projects, &[B])),
            "a tab was removed"
        );
        assert_eq!(app.tabs.len(), 3, "the operator's tab is removed");
        assert_the_operator_is_on_the_tab_of(&app, &projects[C], 1);
    }

    #[tokio::test]
    async fn on_the_last_tab_when_its_own_project_goes_the_operator_is_on_the_tab_that_is_last_now()
    {
        let (mut app, projects) = four_project_tabs_of_two_sessions_each();
        stand_on_the_second_session_of_tab(&mut app, D);
        assert!(
            app.update_projects(without(&projects, &[D])),
            "a tab was removed"
        );
        assert_eq!(app.tabs.len(), 3, "the operator's tab is removed");
        assert_the_operator_is_on_the_tab_of(&app, &projects[C], 2);
    }

    #[tokio::test]
    async fn on_the_third_tab_when_the_first_three_tabs_projects_go_in_one_list_the_operator_is_on_the_one_tab_that_is_left()
     {
        let (mut app, projects) = four_project_tabs_of_two_sessions_each();
        stand_on_the_second_session_of_tab(&mut app, C);
        assert!(
            app.update_projects(without(&projects, &[A, B, C])),
            "three tabs were removed"
        );
        assert_eq!(app.tabs.len(), 1, "only the fourth tab is left");
        assert_the_operator_is_on_the_tab_of(&app, &projects[D], 0);
    }

    fn assert_the_deleted_project_is_gone_and_named(
        app: &App,
        deleted: &rsi_common::types::Project,
        projects_left: usize,
    ) {
        assert!(
            app.projects.iter().all(|project| project.id != deleted.id),
            "the deleted project is not in the projects list"
        );
        assert_eq!(app.projects.len(), projects_left, "the other projects stay");
        assert!(
            app.tabs
                .iter()
                .all(|tab| tab.project_id != Some(deleted.id)),
            "no tab names the deleted project"
        );
        assert_eq!(
            app.notifications
                .back()
                .map(|notice| notice.message.clone()),
            Some(format!("Deleted project: {}", deleted.name)),
            "the operator is told which project was deleted"
        );
    }

    #[tokio::test]
    async fn after_the_daemon_deleted_another_tabs_project_that_tab_is_gone_at_once_and_the_operator_stays_on_their_tab_with_the_cursor_where_it_was()
     {
        let (mut app, projects) = four_project_tabs_of_two_sessions_each();
        let operators = stand_on_the_second_session_of_tab(&mut app, C);
        app.forget_deleted_project(projects[B].id);
        assert_eq!(app.tabs.len(), 3, "the deleted project's tab is removed");
        assert_the_deleted_project_is_gone_and_named(&app, &projects[B], 3);
        assert_the_operator_is_still_on_their_tab_with_the_cursor_where_it_was(&app, &operators, 1);
    }

    #[tokio::test]
    async fn after_the_daemon_deleted_the_project_of_the_operators_own_tab_that_tab_is_gone_and_the_operator_is_on_the_tab_that_takes_its_place()
     {
        let (mut app, projects) = four_project_tabs_of_two_sessions_each();
        stand_on_the_second_session_of_tab(&mut app, B);
        app.forget_deleted_project(projects[B].id);
        assert_eq!(app.tabs.len(), 3, "the deleted project's tab is removed");
        assert_the_deleted_project_is_gone_and_named(&app, &projects[B], 3);
        assert_the_operator_is_on_the_tab_of(&app, &projects[C], 1);
    }

    #[tokio::test]
    async fn after_the_daemon_deleted_the_project_of_the_only_tab_the_tab_stays_and_shows_every_project()
     {
        let mut app = crate::app::app_test_helpers::with_session_list(2);
        let only = project("only");
        let other = project("other");
        assert!(
            app.update_projects(vec![only.clone(), other.clone()]),
            "the projects list holds both projects"
        );
        app.tabs[0].project_id = Some(only.id);
        app.sync_project_filter();
        assert_eq!(
            app.current_project_id,
            Some(only.id),
            "the one tab shows the project that is about to be deleted"
        );

        app.forget_deleted_project(only.id);
        assert_eq!(app.tabs.len(), 1, "the only tab is not removed");
        assert_the_deleted_project_is_gone_and_named(&app, &only, 1);
        assert_eq!(
            (app.tabs[0].project_id, app.current_project_id),
            (None, None),
            "the tab and the filter name no project: the tab shows every project"
        );
        assert_eq!(app.tab_display_name(0), "all");
    }

    async fn settings_over_an_issues_workspace() -> (App, PaneId, Pane) {
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        app.tabs[app.active_tab].project_id = Some(Uuid::new_v4());
        let leaf = app.active_tab().focused_pane;
        let replaced = app
            .active_tab()
            .layout
            .find_pane(leaf)
            .cloned()
            .expect("the focused pane");
        assert_eq!(
            app.open_or_focus_issues(),
            leaf,
            "the Issues workspace replaced the focused leaf"
        );
        crate::action_handler::dispatch_lc_action(
            &mut app,
            crate::modalkit_types::LcAction::OpenSettings,
        )
        .await;
        assert!(
            matches!(
                app.active_tab().layout.find_pane(leaf),
                Some(Pane::Settings)
            ),
            "Settings is written over the Issues workspace"
        );
        assert_eq!(
            kept(&app),
            vec![leaf],
            "the leaf's Issues entry is kept under Settings"
        );
        (app, leaf, replaced)
    }

    fn assert_closing_settings_and_then_the_issues_workspace_gives_the_replaced_pane_back(
        app: &mut App,
        leaf: PaneId,
        replaced: &Pane,
    ) {
        assert_eq!(
            app.active_tab().focused_pane,
            leaf,
            "the leaf that shows Settings is focused"
        );
        crate::settings_keys::close_settings(app);
        assert!(
            matches!(
                app.active_tab().layout.find_pane(leaf),
                Some(Pane::Issues(_))
            ),
            "closing Settings shows the Issues workspace again"
        );
        assert!(app.restore_pre_issues_pane(), "the Issues workspace closes");
        assert_eq!(
            app.active_tab().layout.find_pane(leaf),
            Some(replaced),
            "and the leaf shows the pane the workspace replaced"
        );
        assert_eq!(kept(app), Vec::<PaneId>::new(), "the entry is used up");
    }

    #[tokio::test]
    async fn closing_another_pane_keeps_the_issues_entry_of_a_live_leaf_that_shows_settings_and_closing_both_gives_the_replaced_pane_back()
     {
        let (mut app, leaf, replaced) = settings_over_an_issues_workspace().await;
        app.split_focused(SplitDirection::Vertical);
        app.focus_neighbor(crate::app::NavDirection::Right);
        let other = app.open_or_focus_issues();
        assert_ne!(other, leaf, "the second pane has its own Issues workspace");
        assert_eq!(kept(&app), vec![leaf, other]);
        app.close_focused_pane();
        assert_eq!(
            app.active_tab().layout.leaf_ids(),
            vec![leaf],
            "the second pane is closed"
        );
        assert_eq!(
            kept(&app),
            vec![leaf],
            "the closed leaf's entry is gone; the live leaf keeps its entry though it shows Settings now"
        );
        assert_closing_settings_and_then_the_issues_workspace_gives_the_replaced_pane_back(
            &mut app, leaf, &replaced,
        );
    }

    #[tokio::test]
    async fn closing_a_tab_keeps_the_issues_entry_of_a_live_leaf_that_shows_settings_and_closing_both_gives_the_replaced_pane_back()
     {
        let (mut app, leaf, replaced) = settings_over_an_issues_workspace().await;
        app.create_tab();
        let other = app.open_or_focus_issues();
        assert_eq!(
            kept(&app),
            vec![leaf, other],
            "the new tab's Issues workspace has its entry too"
        );
        app.close_tab();
        assert_eq!(app.tabs.len(), 1, "the new tab is closed");
        assert_eq!(
            kept(&app),
            vec![leaf],
            "the closed tab's entry is gone; the live leaf keeps its entry though it shows Settings now"
        );
        assert_closing_settings_and_then_the_issues_workspace_gives_the_replaced_pane_back(
            &mut app, leaf, &replaced,
        );
    }

    #[tokio::test]
    async fn closing_the_other_panes_keeps_the_issues_entry_of_the_focused_leaf_that_shows_settings_and_closing_both_gives_the_replaced_pane_back()
     {
        let (mut app, leaf, replaced) = settings_over_an_issues_workspace().await;
        app.split_focused(SplitDirection::Vertical);
        app.focus_neighbor(crate::app::NavDirection::Right);
        let other = app.open_or_focus_issues();
        assert_eq!(kept(&app), vec![leaf, other]);
        app.focus_neighbor(crate::app::NavDirection::Left);
        assert_eq!(
            app.active_tab().focused_pane,
            leaf,
            "the focus is back on the leaf that shows Settings"
        );
        app.close_other_panes();
        assert_eq!(
            app.active_tab().layout.leaf_ids(),
            vec![leaf],
            "only the focused leaf is left"
        );
        assert_eq!(
            kept(&app),
            vec![leaf],
            "the closed leaf's entry is gone; the focused leaf keeps its entry though it shows Settings now"
        );
        assert_closing_settings_and_then_the_issues_workspace_gives_the_replaced_pane_back(
            &mut app, leaf, &replaced,
        );
    }
}
