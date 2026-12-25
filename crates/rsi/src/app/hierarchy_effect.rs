//! Navigation-scoped hierarchy data effects.
//!
//! This is intentionally shaped like a small `useEffect` dependency array:
//! derive the active navigation node, compare it to the previous key, and
//! dispatch exactly the fetch owned by that key.

use super::{App, HierarchyFetchResult, NavigationEffectNode};
use crate::types::Pane;
use rsi_common::types::Session;
use uuid::Uuid;

impl App {
    /// Run the fetch effect for the current active navigation node if and
    /// only if the dependency key changed.
    pub(crate) fn run_navigation_effect_if_changed(&mut self) {
        // Check if navigation dependencies changed (useEffect-like)
        let focused_pane = self.focused_pane();
        let selected_session = self.selected_session_id();
        let descent_path = &self.tabs[self.active_tab].descent_path;
        let active_tab = self.active_tab;

        let new_deps = crate::app::cache::NavigationDependencies::from_app_state(
            focused_pane,
            selected_session,
            descent_path,
            active_tab,
        );

        if !self.navigation_cache.dependencies_changed(new_deps) {
            return; // Dependencies unchanged, no effect needed
        }

        let node = self.active_navigation_effect_node();
        self.navigation_effect_node = Some(node.clone());

        match node {
            NavigationEffectNode::Root => {
                // Check cache first for immediate rendering
                match self.navigation_cache.get_hierarchy(None) {
                    None => {
                        self.trigger_hierarchy_fetch_if_needed(None, true);
                    }
                    Some(entry) => {
                        if entry.freshness() == crate::app::cache::CacheFreshness::Cached {
                            self.trigger_hierarchy_fetch_if_needed(None, true);
                        }
                    }
                }
            }
            NavigationEffectNode::Container(id) => {
                // Check cache first for immediate rendering
                match self.navigation_cache.get_hierarchy(Some(id)) {
                    None => {
                        self.trigger_hierarchy_fetch_if_needed(Some(id), true);
                    }
                    Some(entry) => {
                        if entry.freshness() == crate::app::cache::CacheFreshness::Cached {
                            self.trigger_hierarchy_fetch_if_needed(Some(id), true);
                        }
                    }
                }
            }
            NavigationEffectNode::Leaf(id) => {
                // Check cache first for immediate rendering
                match self.navigation_cache.get_conversation(id) {
                    None => {
                        self.trigger_focus_fetch_if_needed(id);
                    }
                    Some(entry) => {
                        if entry.freshness() == crate::app::cache::CacheFreshness::Cached {
                            self.trigger_focus_fetch_if_needed(id);
                        }
                    }
                }
                // Trigger model segments fetch for SessionDetail panes
                self.trigger_model_segments_fetch_if_needed(id);
            }
        }
    }

    /// Mark a parent node stale. If it is currently active, schedule the
    /// targeted child refresh immediately; otherwise the next navigation into
    /// that node will fetch it.
    pub(crate) fn invalidate_hierarchy_node(&mut self, parent_id: Option<Uuid>) {
        self.hierarchy_stale_nodes.insert(parent_id);

        // Invalidate cache entry
        self.navigation_cache.invalidate_hierarchy(parent_id);

        match self.active_navigation_effect_node() {
            NavigationEffectNode::Root if parent_id.is_none() => {
                self.trigger_hierarchy_fetch_if_needed(parent_id, false);
            }
            NavigationEffectNode::Container(id) if parent_id == Some(id) => {
                self.trigger_hierarchy_fetch_if_needed(parent_id, false);
            }
            _ => {}
        }
    }

    /// A full `ListSessions` response is an authoritative hierarchy snapshot.
    pub(crate) fn mark_hierarchy_snapshot_loaded(&mut self) {
        self.hierarchy_loaded_nodes.clear();
        self.hierarchy_loaded_nodes.insert(None);

        for (id, state) in &self.sessions {
            self.hierarchy_loaded_nodes.insert(state.session.parent_id);
            if rsi_common::is_container_kind(state.session.session_kind) {
                self.hierarchy_loaded_nodes.insert(Some(*id));
            }
        }
        self.hierarchy_stale_nodes.clear();
    }

    /// Consume a targeted child-list fetch result.
    pub(crate) fn apply_hierarchy_fetch_result(&mut self, result: HierarchyFetchResult) -> bool {
        self.hierarchy_fetch_inflight.remove(&result.parent_id);
        let sessions = match result.sessions {
            Ok(sessions) => sessions,
            Err(err) => {
                self.navigation_cache
                    .clear_hierarchy_fetch_inflight(result.parent_id);
                tracing::debug!(
                    parent_id = ?result.parent_id,
                    error = %err,
                    "hierarchy_fetch error"
                );
                // #1380: with no push stream this poll is what sees the daemon
                // go; a closure starts the reconnect.
                if let Some(lost) = result.transport_lost
                    && self.poll.connected
                {
                    self.mark_transport_lost(lost);
                }
                return false;
            }
        };

        // Cache the fetched hierarchy data
        self.navigation_cache
            .cache_hierarchy(result.parent_id, sessions.clone());

        // #1380: without `ListSessionChildren` the root answer is the whole
        // `ListSessions` list, so a session it no longer holds is gone, as the
        // snapshot treats it.
        let whole_list =
            result.parent_id.is_none() && self.client.method_refused("ListSessionChildren");
        let kept: std::collections::HashSet<Uuid> =
            sessions.iter().map(|session| session.id).collect();
        let pruned = whole_list && self.remove_sessions_absent_from(&kept);
        let dirty = self.upsert_hierarchy_sessions(sessions);
        if pruned {
            self.sort_sessions(true);
            self.invalidate_card_cache();
        }
        let dirty = dirty || pruned;
        self.hierarchy_loaded_nodes.insert(result.parent_id);
        self.hierarchy_stale_nodes.remove(&result.parent_id);
        dirty
    }

    pub(crate) fn active_navigation_effect_node(&self) -> NavigationEffectNode {
        if let Some(Pane::SessionDetail { session_id }) = self.focused_pane() {
            return NavigationEffectNode::Leaf(*session_id);
        }

        self.tabs
            .get(self.active_tab)
            .and_then(|tab| tab.descent_path.last().copied())
            .map(NavigationEffectNode::Container)
            .unwrap_or(NavigationEffectNode::Root)
    }

    /// Immediately trigger a hierarchy fetch for immediate navigation response.
    /// Always dispatches regardless of loaded/stale state to eliminate lag on nav changes.
    ///
    /// This is the immediate-response counterpart to the periodic effect system.
    /// Navigation actions call this to fetch hierarchy data instantly instead of
    /// waiting for the next poll cycle, eliminating the "epic appears but not selectable"
    /// delay and the main session list delay on back-out navigation.
    pub(crate) fn trigger_hierarchy_fetch_immediate(&mut self, parent_id: Option<Uuid>) {
        if !self.poll.connected || !self.hierarchy_fetch_is_served(parent_id) {
            return;
        }
        if self.hierarchy_fetch_inflight.contains(&parent_id) {
            return;
        }
        if self.navigation_cache.is_hierarchy_fetch_inflight(parent_id) {
            return;
        }

        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };

        self.spawn_hierarchy_fetch(&runtime, parent_id, "hierarchy_fetch_immediate");
    }

    fn trigger_hierarchy_fetch_if_needed(&mut self, parent_id: Option<Uuid>, force: bool) {
        if !self.poll.connected || !self.hierarchy_fetch_is_served(parent_id) {
            return;
        }
        if self.hierarchy_fetch_inflight.contains(&parent_id) {
            return;
        }
        if self.navigation_cache.is_hierarchy_fetch_inflight(parent_id) {
            return;
        }
        let loaded = self.hierarchy_loaded_nodes.contains(&parent_id);
        let stale = self.hierarchy_stale_nodes.contains(&parent_id);
        if !force && loaded && !stale {
            return;
        }

        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };

        self.spawn_hierarchy_fetch(&runtime, parent_id, "hierarchy_fetch_dispatch");
    }

    /// Whether a hierarchy fetch for `parent_id` can be answered. A daemon
    /// that refuses `ListSessionChildren` (the seed's first daemon serves no
    /// such method) still answers the root from `ListSessions`; a container's
    /// children have no other source.
    fn hierarchy_fetch_is_served(&self, parent_id: Option<Uuid>) -> bool {
        parent_id.is_none() || !self.client.method_refused("ListSessionChildren")
    }

    /// Dispatch one hierarchy fetch on its own connection; the result comes
    /// back through `hierarchy_fetch_rx`.
    fn spawn_hierarchy_fetch(
        &mut self,
        runtime: &tokio::runtime::Handle,
        parent_id: Option<Uuid>,
        label: &'static str,
    ) {
        self.hierarchy_fetch_inflight.insert(parent_id);
        self.navigation_cache
            .mark_hierarchy_fetch_inflight(parent_id);
        let socket_path = self.client.socket_path().to_path_buf();
        let tx = self.hierarchy_fetch_tx.clone();
        tracing::trace!(
            target = "rsi::profile",
            parent_id = ?parent_id,
            "{label}"
        );
        runtime.spawn(async move {
            let outcome = tokio::time::timeout(std::time::Duration::from_secs(3), async {
                let mut client = crate::client::DaemonClient::new(socket_path);
                match client.connect().await {
                    Ok(()) => fetch_hierarchy_sessions(&mut client, parent_id).await,
                    Err(e) => Err(e),
                }
            })
            .await;
            let (sessions, transport_lost) = match outcome {
                Ok(Ok(sessions)) => (Ok(sessions), None),
                Ok(Err(error)) => {
                    let failure = super::polling::BackgroundReadError::of(&error);
                    let lost = failure.transport_lost.then(|| failure.message.clone());
                    (Err(failure.message), lost)
                }
                Err(_) => (Err("hierarchy fetch timed out".to_string()), None),
            };
            let _ = tx.send(HierarchyFetchResult {
                parent_id,
                sessions,
                transport_lost,
            });
        });
    }

    /// True when nothing but polling keeps the session list current: the
    /// daemon advertises no push stream, so no `session_created` or status
    /// event will ever arrive. The seed's first daemon is such a daemon.
    pub(crate) fn session_list_is_poll_fed(&self) -> bool {
        self.poll.connected
            && self.poll.sessions_authoritative
            && !self.poll.push_supported
            && self.notification_stream.is_none()
    }

    /// Read the session list again when only polling keeps it current. Called
    /// on every poll tick and after the terminal's own launch or continue, so
    /// a row the daemon created or settled appears without a push event.
    pub(crate) fn refresh_poll_fed_session_list(&mut self) {
        if self.session_list_is_poll_fed() {
            self.trigger_hierarchy_fetch_immediate(None);
        }
    }

    fn upsert_hierarchy_sessions(&mut self, sessions: Vec<Session>) -> bool {
        let mut changed = false;
        // Without a push stream no `conversation_event` arrives either: a
        // session that settled, or that another client continued, has events
        // this terminal has not read. Only running sessions are polled for
        // events, so each such session gets one more incremental read.
        let poll_fed = self.session_list_is_poll_fed();
        let mut transcripts_behind = Vec::new();

        for session in sessions {
            let id = session.id;
            if let Some(state) = self.sessions.get_mut(&id) {
                let old_parent_id = state.session.parent_id;
                let old_updated_at = state.session.updated_at;
                let old_status = state.session.status;
                let old_lead = state.session.lead_session_id;
                let old_project = state.session.project_id;
                let prev_total_input = state.session.total_input_tokens;

                changed |= old_parent_id != session.parent_id
                    || old_updated_at != session.updated_at
                    || old_status != session.status
                    || old_lead != session.lead_session_id
                    || old_project != session.project_id;

                let polled_for_events = matches!(
                    session.status,
                    rsi_common::types::SessionStatus::Running
                        | rsi_common::types::SessionStatus::Starting
                );
                if poll_fed
                    && state.last_sequence.is_some()
                    && (old_status != session.status
                        || (old_updated_at != session.updated_at && !polled_for_events))
                {
                    transcripts_behind.push(id);
                }

                state.session = session;
                if let Some(prev) = prev_total_input {
                    let new_val = state.session.total_input_tokens.unwrap_or(0);
                    if prev > new_val {
                        state.session.total_input_tokens = Some(prev);
                    }
                }
            } else {
                self.session_order.push(id);
                let mut new_state = crate::types::SessionState::new(session);
                new_state.show_system_events = self.settings.default_show_system_events;
                new_state.show_thinking_events = self.settings.default_show_thinking_events;
                new_state.show_tool_results = !self.settings.default_hide_tool_results;
                self.sessions.insert(id, new_state);
                // A launch this terminal placed in a new tab or split opens
                // when its row arrives, here as on the push path.
                if let Some(placement) = self.accepted_launch_placements.remove(&id) {
                    self.apply_launch_placement(id, placement);
                }
                changed = true;
            }
        }

        if changed {
            self.sort_sessions(true);
            self.invalidate_card_cache();
        }
        for id in transcripts_behind {
            self.trigger_focus_fetch_if_needed(id);
        }
        changed
    }

    /// Invalidate all cached navigation data and mark for refresh.
    /// Used by manual refresh actions to force immediate updates.
    pub(crate) fn invalidate_all_cache(&mut self) {
        // Clear navigation cache
        self.navigation_cache.invalidate_all_hierarchy();
        self.navigation_cache.invalidate_all_conversations();

        // Clear loaded state to force refresh
        self.hierarchy_loaded_nodes.clear();
        self.hierarchy_stale_nodes.insert(None);

        // Mark all nodes as stale for immediate refresh
        for (_, state) in &self.sessions {
            self.hierarchy_stale_nodes.insert(state.session.parent_id);
        }
    }

    /// Trigger comprehensive navigation refresh including sessions, projects, and labels.
    /// This replaces the periodic poll cycle for user-controlled updates.
    pub(crate) async fn trigger_full_navigation_refresh(&mut self) {
        if !self.poll.connected {
            return;
        }

        // Trigger immediate fetches for all navigation data
        self.trigger_hierarchy_fetch_immediate(None);
        self.trigger_projects_fetch_immediate().await;
        self.trigger_labels_fetch_immediate().await;

        // Run navigation effect to update current view
        self.run_navigation_effect_if_changed();
    }

    /// Trigger immediate projects fetch for manual refresh.
    pub(crate) async fn trigger_projects_fetch_immediate(&mut self) -> bool {
        if !self.poll.connected {
            return false;
        }

        match self.client.list_projects().await {
            Ok(projects) => {
                let changed = self.update_projects(projects);
                if changed {
                    self.mark_dirty();
                }
                changed
            }
            Err(err) => {
                self.push_notification(
                    crate::types::NotificationKind::OperationFailed,
                    crate::types::NotificationPriority::High,
                    format!("Failed to refresh projects: {}", err),
                    None,
                );
                false
            }
        }
    }

    /// Trigger immediate labels fetch for manual refresh.
    pub(crate) async fn trigger_labels_fetch_immediate(&mut self) -> bool {
        if !self.poll.connected {
            return false;
        }

        match self.client.list_labels().await {
            Ok(labels) => {
                self.update_labels(labels);
                self.mark_dirty();
                true
            }
            Err(err) => {
                self.push_notification(
                    crate::types::NotificationKind::OperationFailed,
                    crate::types::NotificationPriority::High,
                    format!("Failed to refresh labels: {}", err),
                    None,
                );
                false
            }
        }
    }
}

/// The sessions a hierarchy fetch for `parent_id` applies. A daemon without
/// `ListSessionChildren` answers the root from `ListSessions`, the snapshot
/// start-up already reads. The client remembers the refusal per socket, and
/// it is consulted here, so the refused method is asked once per connection
/// attempt and never again.
async fn fetch_hierarchy_sessions(
    client: &mut crate::client::DaemonClient,
    parent_id: Option<Uuid>,
) -> Result<Vec<Session>, crate::client::ClientError> {
    if parent_id.is_none() && client.method_refused("ListSessionChildren") {
        return client.list_sessions().await;
    }
    match client.list_session_children(parent_id).await {
        Err(error) if parent_id.is_none() && error.is_method_not_found() => {
            client.list_sessions().await
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::DaemonClient;
    use std::path::PathBuf;

    fn test_app() -> App {
        crate::state::DevState::clear();
        crate::state::PersistedState::default().save();
        App::new(DaemonClient::new(PathBuf::from(
            "/tmp/test-hierarchy-effect.sock",
        )))
    }

    #[test]
    fn hierarchy_seeding_honours_default_show_system_events() {
        for enabled in [false, true] {
            let mut app = test_app();
            app.settings.default_show_system_events = enabled;
            let id = Uuid::new_v4();
            let session = crate::app::app_test_helpers::baseline_session(
                id,
                rsi_common::types::SessionKind::Standard,
            );
            app.upsert_hierarchy_sessions(vec![session]);
            assert_eq!(app.sessions[&id].show_system_events, enabled);
        }
    }

    #[test]
    fn hierarchy_seeding_honours_default_show_thinking_events() {
        for enabled in [false, true] {
            let mut app = test_app();
            app.settings.default_show_thinking_events = enabled;
            let id = Uuid::new_v4();
            let session = crate::app::app_test_helpers::baseline_session(
                id,
                rsi_common::types::SessionKind::Standard,
            );
            app.upsert_hierarchy_sessions(vec![session]);
            assert_eq!(app.sessions[&id].show_thinking_events, enabled);
        }
    }

    #[tokio::test]
    async fn navigation_switch_fetches_container_even_when_snapshot_loaded() {
        let mut app = test_app();
        let container_id = Uuid::new_v4();
        app.poll.connected = true;
        app.hierarchy_loaded_nodes.insert(Some(container_id));
        app.tabs[app.active_tab].descent_path = vec![container_id];

        app.run_navigation_effect_if_changed();

        assert_eq!(
            app.navigation_effect_node,
            Some(NavigationEffectNode::Container(container_id))
        );
        assert!(
            app.hierarchy_fetch_inflight.contains(&Some(container_id)),
            "view-switch fetch must not be suppressed by loaded snapshot state"
        );
    }

    #[tokio::test]
    async fn unchanged_navigation_node_does_not_refetch_container() {
        let mut app = test_app();
        let container_id = Uuid::new_v4();
        app.poll.connected = true;
        app.tabs[app.active_tab].descent_path = vec![container_id];

        app.run_navigation_effect_if_changed();
        app.hierarchy_fetch_inflight.clear();
        app.run_navigation_effect_if_changed();

        assert!(
            app.hierarchy_fetch_inflight.is_empty(),
            "dependency key equality should suppress duplicate fetches"
        );
    }

    #[tokio::test]
    async fn immediate_hierarchy_fetch_triggers_without_dependency_checks() {
        let mut app = test_app();
        let container_id = Uuid::new_v4();
        app.poll.connected = true;
        // Pre-mark the container as loaded to test that immediate fetch bypasses this check
        app.hierarchy_loaded_nodes.insert(Some(container_id));

        app.trigger_hierarchy_fetch_immediate(Some(container_id));

        assert!(
            app.hierarchy_fetch_inflight.contains(&Some(container_id)),
            "immediate fetch must trigger regardless of loaded state"
        );
    }

    #[tokio::test]
    async fn immediate_hierarchy_fetch_respects_inflight_gate() {
        let mut app = test_app();
        let container_id = Uuid::new_v4();
        app.poll.connected = true;
        app.hierarchy_fetch_inflight.insert(Some(container_id));

        app.trigger_hierarchy_fetch_immediate(Some(container_id));

        assert_eq!(
            app.hierarchy_fetch_inflight.len(),
            1,
            "immediate fetch must not start duplicate requests"
        );
    }

    #[tokio::test]
    async fn a_transport_error_of_a_hierarchy_fetch_marks_the_transport_lost() {
        let mut app = test_app();
        app.poll.connected = true;
        app.apply_hierarchy_fetch_result(HierarchyFetchResult {
            parent_id: None,
            sessions: Err("Broken pipe".to_string()),
            transport_lost: Some("Broken pipe".to_string()),
        });
        assert!(!app.poll.connected, "the poll-fed list saw the daemon go");
        assert!(app.notifications.iter().any(|notification| {
            notification
                .message
                .contains("Lost connection: Broken pipe")
        }));
    }

    #[tokio::test]
    async fn an_answered_error_of_a_hierarchy_fetch_keeps_the_transport() {
        let mut app = test_app();
        app.poll.connected = true;
        app.apply_hierarchy_fetch_result(HierarchyFetchResult {
            parent_id: None,
            sessions: Err("hierarchy fetch timed out".to_string()),
            transport_lost: None,
        });
        assert!(app.poll.connected);
    }

    fn app_with_two_sessions(socket: &str, listed: &[&str]) -> (App, PathBuf, Uuid, Uuid) {
        crate::state::DevState::clear();
        crate::state::PersistedState::default().save();
        let socket = PathBuf::from(socket);
        crate::served_methods::record_served_methods(
            &socket,
            Some(listed.iter().map(|method| method.to_string()).collect()),
        );
        let mut app = App::new(DaemonClient::new(socket.clone()));
        let (kept, gone) = (Uuid::new_v4(), Uuid::new_v4());
        let sessions = [kept, gone].map(|id| {
            crate::app::app_test_helpers::baseline_session(
                id,
                rsi_common::types::SessionKind::Standard,
            )
        });
        app.upsert_hierarchy_sessions(sessions.to_vec());
        assert!(app.sessions.contains_key(&gone));
        (app, socket, kept, gone)
    }

    fn root_answer(app: &mut App, ids: &[Uuid]) {
        let sessions = ids
            .iter()
            .map(|id| {
                crate::app::app_test_helpers::baseline_session(
                    *id,
                    rsi_common::types::SessionKind::Standard,
                )
            })
            .collect();
        app.apply_hierarchy_fetch_result(HierarchyFetchResult {
            parent_id: None,
            sessions: Ok(sessions),
            transport_lost: None,
        });
    }

    #[test]
    fn a_poll_fed_root_answer_drops_the_sessions_it_no_longer_lists() {
        let (mut app, socket, kept, gone) = app_with_two_sessions(
            "/nonexistent/hiding-rule/prune-whole-list.sock",
            &["ListSessions"],
        );
        root_answer(&mut app, &[kept]);
        crate::served_methods::forget_served_methods(&socket);
        assert!(app.sessions.contains_key(&kept));
        assert!(!app.sessions.contains_key(&gone));
        assert!(!app.session_order.contains(&gone));
    }

    #[test]
    fn a_root_answer_of_the_children_method_is_not_the_whole_list() {
        let (mut app, socket, kept, gone) = app_with_two_sessions(
            "/nonexistent/hiding-rule/prune-children.sock",
            &["ListSessions", "ListSessionChildren"],
        );
        root_answer(&mut app, &[kept]);
        crate::served_methods::forget_served_methods(&socket);
        assert!(app.sessions.contains_key(&gone), "nested sessions stay");
    }
}
