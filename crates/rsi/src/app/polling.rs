//! Connection and polling operations for App.

use super::App;
use super::ConversationPollResult;
use super::EventApplyMode;
use crate::poll_controller::PollPhase;
use crate::types::Pane;
use rsi_common::rpc::ConversationFetchCursor;
use rsi_common::types::ConversationEvent;
use std::collections::HashSet;
use uuid::Uuid;

const CONVERSATION_POLL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
/// #6615: the daemon probes sandboxes with git; ask for the result this often.
const WORKER_PRESSURE_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);

/// Re-read sooner while the rsid CPU reading still needs its second sample.
const DAEMON_CPU_FIRST_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3);

/// One bounded background Health read: worker-slice pressure for the top
/// chrome plus rsid's own resource usage for the live-activity pane.
#[derive(Debug, Clone)]
pub(crate) struct DaemonHealthRead {
    pub(crate) pressure: Option<rsi_common::rpc::WorkerSliceMemoryPressure>,
    pub(crate) resources: crate::daemon_resources::DaemonResourceSample,
    /// Outer None preserves identity and guidance across a transient failed read.
    pub(crate) daemon_info: Option<Option<rsi_common::agent_daemon_info::DaemonInfoV1>>,
    /// `None` from a degraded reply (#4948).
    pub(crate) provider_availability: Option<[(rsi_common::types::SessionProvider, bool); 9]>,
    /// A liveness-only reply (#5050): its pressure and resource fields are
    /// absent, not readings, so the last known values stay on screen.
    pub(crate) degraded: bool,
    /// The sessions this reply names as preserved at start-up; a degraded
    /// reply names them too.
    pub(crate) startup_preserved: Vec<crate::client::PreservedStartupSession>,
}

/// A background read that failed (#1380): its text, and whether the daemon's
/// transport itself was lost (a connect, read or write closure), as opposed to
/// an answered error or a slow daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BackgroundReadError {
    pub(crate) message: String,
    pub(crate) transport_lost: bool,
}

impl BackgroundReadError {
    pub(crate) fn of(error: &crate::client::ClientError) -> Self {
        Self {
            message: error.to_string(),
            transport_lost: is_connection_error(error),
        }
    }

    fn timed_out(message: &str) -> Self {
        Self {
            message: message.to_string(),
            transport_lost: false,
        }
    }
}

async fn fetch_worker_pressure(
    socket_path: std::path::PathBuf,
) -> Result<DaemonHealthRead, BackgroundReadError> {
    tokio::time::timeout(CONVERSATION_POLL_TIMEOUT, async {
        let mut client = crate::client::DaemonClient::new(socket_path);
        client
            .connect()
            .await
            .map_err(|error| BackgroundReadError::of(&error))?;
        let pid = client.peer_pid();
        let (status, startup_preserved) = client
            .get_health_status_with_preserved()
            .await
            .map_err(|error| BackgroundReadError::of(&error))?;
        let daemon_info = match client.get_daemon_info().await {
            Ok(info) => Some(Some(info)),
            Err(crate::client::ClientError::Rpc { code, .. })
                if code == rsi_common::rpc::METHOD_NOT_FOUND =>
            {
                Some(None)
            }
            Err(_) => None,
        };
        Ok(DaemonHealthRead {
            degraded: status.health_degraded.is_some(),
            provider_availability: super::daemon_provider_availability(&status),
            resources: crate::daemon_resources::DaemonResourceSample::from_health(&status, pid),
            pressure: status.worker_slice_memory_pressure,
            daemon_info,
            startup_preserved,
        })
    })
    .await
    .map_err(|_| BackgroundReadError::timed_out("worker pressure Health read timed out"))?
}

pub(super) fn is_connection_error(error: &crate::client::ClientError) -> bool {
    matches!(
        error,
        crate::client::ClientError::Io(_)
            | crate::client::ClientError::OperatorKey
            | crate::client::ClientError::OperatorSocket
            | crate::client::ClientError::NotConnected
            | crate::client::ClientError::ConnectionClosed
    )
}

async fn run_background_conversation_poll(
    socket_path: std::path::PathBuf,
    attempt: u64,
    generation: u64,
    cursors: Vec<ConversationFetchCursor>,
    batch_supported: bool,
) -> ConversationPollResult {
    run_background_conversation_poll_with_timeout(
        socket_path,
        attempt,
        generation,
        cursors,
        batch_supported,
        CONVERSATION_POLL_TIMEOUT,
    )
    .await
}

async fn run_background_conversation_poll_with_timeout(
    socket_path: std::path::PathBuf,
    attempt: u64,
    generation: u64,
    cursors: Vec<ConversationFetchCursor>,
    batch_supported: bool,
    method_timeout: std::time::Duration,
) -> ConversationPollResult {
    let mut client = crate::client::DaemonClient::new(socket_path);
    if let Err(error) = client.connect().await {
        return ConversationPollResult {
            attempt,
            generation,
            batches: Err(error.to_string()),
            batch_unsupported: false,
            connection_lost: is_connection_error(&error),
            timed_out: false,
        };
    }

    let poll = async {
        let mut batch_unsupported = false;

        if batch_supported {
            match client.get_conversations_batch(cursors.clone()).await {
                Ok(batches) => {
                    return Ok((
                        batches
                            .into_iter()
                            .map(|(session_id, events)| {
                                let since_sequence = cursors
                                    .iter()
                                    .find(|cursor| cursor.session_id == session_id)
                                    .and_then(|cursor| cursor.since_sequence);
                                (session_id, since_sequence, events)
                            })
                            .collect(),
                        false,
                    ));
                }
                Err(crate::client::ClientError::Rpc { code, .. })
                    if code == rsi_common::rpc::METHOD_NOT_FOUND =>
                {
                    batch_unsupported = true;
                }
                Err(error) => return Err((error.to_string(), is_connection_error(&error))),
            }
        }

        let mut batches = Vec::with_capacity(cursors.len());
        for cursor in cursors {
            match client
                .get_conversation(cursor.session_id, cursor.since_sequence)
                .await
            {
                Ok(events) => batches.push((cursor.session_id, cursor.since_sequence, events)),
                Err(error) => return Err((error.to_string(), is_connection_error(&error))),
            }
        }
        Ok((batches, batch_unsupported))
    };

    match tokio::time::timeout(method_timeout, poll).await {
        Ok(Ok((batches, batch_unsupported))) => ConversationPollResult {
            attempt,
            generation,
            batches: Ok(batches),
            batch_unsupported,
            connection_lost: false,
            timed_out: false,
        },
        Ok(Err((error, connection_lost))) => ConversationPollResult {
            attempt,
            generation,
            batches: Err(error),
            batch_unsupported: false,
            connection_lost,
            timed_out: false,
        },
        Err(_) => ConversationPollResult {
            attempt,
            generation,
            batches: Err(crate::client::ClientError::Timeout(method_timeout.as_secs()).to_string()),
            batch_unsupported: false,
            // A method deadline is not transport evidence. The daemon may be
            // healthy but slow; only an observed connect/read/write closure
            // withdraws readiness and starts bootstrap.
            connection_lost: false,
            timed_out: true,
        },
    }
}

impl App {
    /// Complete one bounded Health task and schedule the next without waiting
    /// for daemon I/O on the input/render task.
    pub(crate) async fn poll_worker_pressure_refresh(&mut self) {
        if self
            .worker_pressure_refresh_handle
            .as_ref()
            .is_some_and(tokio::task::JoinHandle::is_finished)
            && let Some(handle) = self.worker_pressure_refresh_handle.take()
        {
            let (pressure, resources, daemon_info, degraded) = match handle.await {
                Ok(Ok(read)) => {
                    self.apply_provider_availability(read.provider_availability);
                    self.apply_startup_preserved_sessions(read.startup_preserved);
                    (
                        read.pressure,
                        Some(read.resources),
                        read.daemon_info,
                        read.degraded,
                    )
                }
                Ok(Err(error)) => {
                    tracing::debug!(error = %error.message, "worker pressure Health refresh unavailable");
                    // #1380: with no push stream nothing else watches the
                    // transport; a closure seen here starts the reconnect.
                    if error.transport_lost && self.poll.connected {
                        self.mark_transport_lost(error.message);
                        return;
                    }
                    (None, None, None, false)
                }
                Err(error) => {
                    tracing::debug!(%error, "worker pressure Health task failed");
                    (None, None, None, false)
                }
            };
            if let Some(info) = daemon_info {
                self.apply_daemon_info(info);
            }
            // A degraded reply carries no pressure or resource readings:
            // keep the last known ones rather than clearing them (#5050).
            if !degraded && self.worker_slice_memory_pressure != pressure {
                self.worker_slice_memory_pressure = pressure;
                self.mark_dirty();
            }
            let resources = if degraded {
                self.daemon_resources.clone()
            } else {
                resources.map(|sample| {
                    crate::daemon_resources::DaemonResourceView::next(
                        self.daemon_resources.as_ref(),
                        sample,
                    )
                })
            };
            if resources
                .as_ref()
                .is_some_and(crate::daemon_resources::DaemonResourceView::awaiting_cpu)
            {
                self.worker_pressure_next_refresh_at =
                    std::time::Instant::now() + DAEMON_CPU_FIRST_INTERVAL;
            }
            if self.daemon_resources != resources {
                self.daemon_resources = resources;
                self.mark_dirty();
            }
        }
        if !self.poll.connected
            || self.worker_pressure_refresh_handle.is_some()
            || std::time::Instant::now() < self.worker_pressure_next_refresh_at
        {
            return;
        }
        self.worker_pressure_next_refresh_at =
            std::time::Instant::now() + WORKER_PRESSURE_REFRESH_INTERVAL;
        let socket_path = self.client.socket_path().to_path_buf();
        self.worker_pressure_refresh_handle =
            Some(tokio::spawn(fetch_worker_pressure(socket_path)));
    }

    /// Replace the preserved start-up sessions with what an answered Health
    /// read names. A read that failed never reaches this, so its last answer
    /// stays. A held session needs the operator, so the sections of the
    /// session list and their counts are put in order at this read.
    pub(crate) fn apply_startup_preserved_sessions(
        &mut self,
        preserved: Vec<crate::client::PreservedStartupSession>,
    ) {
        let named: std::collections::HashMap<Uuid, String> = preserved
            .into_iter()
            .map(|entry| (entry.session_id, entry.reason))
            .collect();
        if self.startup_preserved_sessions == named {
            return;
        }
        let same_sessions = named.len() == self.startup_preserved_sessions.len()
            && named
                .keys()
                .all(|id| self.startup_preserved_sessions.contains_key(id));
        self.startup_preserved_sessions = named;
        self.mark_dirty();
        if same_sessions {
            return;
        }
        self.refresh_session_browser_order_after_focus_change();
    }

    fn canonical_session_label(&self, session_id: Uuid, max_chars: usize) -> Option<String> {
        self.sessions.get(&session_id).map(|state| {
            crate::types::resolve_session_display_identity(&state.session, &self.sessions)
                .effective_title
                .chars()
                .take(max_chars)
                .collect()
        })
    }

    // --- Connection and polling ---

    /// Start the shared non-blocking startup/reconnect coordinator.
    ///
    /// Kept async for compatibility with existing call sites; it deliberately
    /// performs no RPC work on the caller task.
    pub async fn connect(&mut self) {
        self.start_bootstrap();
    }

    /// Store each observed sandbox state on its session; a session the daemon
    /// could not read keeps no badge rather than a stale one.
    #[cfg(test)]
    pub(crate) fn apply_session_git_states(
        &mut self,
        rows: Vec<rsi_common::session_git_state::SessionGitStateV1>,
    ) {
        for row in rows {
            if let Some(state) = self.sessions.get_mut(&row.session_id)
                && state.git_state != row.state
            {
                state.git_state = row.state;
                self.needs_redraw = true;
            }
        }
    }

    // --- Phase-based polling (non-blocking) ---

    /// Start a new poll cycle. Returns the first phase.
    /// ENHANCED: Only polls for actively running sessions, not navigation data.
    /// Navigation data is now handled by event-driven navigation effects and manual refresh.
    pub(crate) fn start_poll_cycle(&self) -> Option<PollPhase> {
        if self.bootstrap_should_start() {
            return Some(PollPhase::Connect);
        }

        if !self.poll.connected
            || self.conversation_poll_handle.is_some()
            || self.conversation_poll_pending_phase.is_some()
        {
            return None;
        }

        // Only poll for actively running sessions that produce output
        let active_running_ids = self.active_running_session_ids();
        if !active_running_ids.is_empty() {
            Some(PollPhase::FetchConversations {
                ids: active_running_ids,
                index: 0,
            })
        } else {
            None // No poll cycle needed
        }
    }

    /// Session IDs for the bounded catch-up poll: every running/starting leaf
    /// session, INCLUDING the focused detail session and the global manager
    /// workspace's conversation session (#1234). Push is the primary path, but a
    /// dropped push would otherwise leave an open transcript stale until the
    /// next refocus. The fetch is incremental (`since_sequence`) and batched, so
    /// the steady-state cost is one cheap empty read per cycle.
    ///
    /// Container kinds (Group/Epic) have no conversation events and are never
    /// polled; their metadata arrives via push. Sessions with an inflight focus
    /// fetch are skipped so the same transcript is not fetched twice.
    fn active_running_session_ids(&self) -> Vec<uuid::Uuid> {
        self.sessions
            .iter()
            .filter(|(id, state)| {
                let is_actively_running = matches!(
                    state.session.status,
                    rsi_common::types::SessionStatus::Running
                        | rsi_common::types::SessionStatus::Starting
                );
                let focus_fetch_owns_it = self.focus_fetch_inflight.contains(id);
                let is_container = rsi_common::is_container_kind(state.session.session_kind);
                is_actively_running && !focus_fetch_owns_it && !is_container
            })
            .map(|(id, _)| *id)
            .collect()
    }

    /// Restore the pre-bootstrap initial hydration contract without waiting on
    /// the event-loop task. Selected completed leaves are prioritized alongside
    /// active unloaded leaves; navigation-owned focus fetches remain deduped.
    pub(crate) fn start_initial_conversation_hydration(&mut self) {
        let visible = self.visible_session_ids();
        let mut cursors = Vec::new();
        let mut seen = HashSet::new();

        for session_id in visible.into_iter().chain(self.active_running_session_ids()) {
            if !seen.insert(session_id) || self.focus_fetch_inflight.contains(&session_id) {
                continue;
            }
            let Some(state) = self.sessions.get(&session_id) else {
                continue;
            };
            let unloaded = state.events.is_empty() && state.last_sequence.is_none();
            if unloaded && rsi_common::is_leaf_kind(state.session.session_kind) {
                cursors.push(ConversationFetchCursor {
                    session_id,
                    since_sequence: None,
                });
            }
        }

        self.enqueue_initial_conversation_hydration(cursors);
    }

    /// Execute one step of the poll cycle. Returns the next phase, or None if done.
    /// ENHANCED: Simplified to only handle connection and active conversation fetching.
    /// Navigation data (sessions, projects, labels) is now handled by event-driven effects.
    pub(crate) async fn poll_step(&mut self, phase: PollPhase) -> (Option<PollPhase>, bool) {
        let mut dirty = false;
        let next = match phase {
            PollPhase::Connect => {
                self.start_bootstrap();
                dirty = true;
                None
            }
            PollPhase::FetchConversations { ids, index } => {
                self.dispatch_conversation_poll_phase(ids, index);
                None
            }
        };
        (next, dirty)
    }

    /// Start one fallback conversation poll on an owned short-lived client.
    /// The task has a hard timeout and delivers a bounded result to the main
    /// event-loop task, so a withholding daemon cannot freeze input or render.
    fn start_background_conversation_poll(
        &mut self,
        cursors: Vec<ConversationFetchCursor>,
    ) -> bool {
        if cursors.is_empty() || self.conversation_poll_handle.is_some() {
            return false;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return false;
        };
        let socket_path = self.client.socket_path().to_path_buf();
        let attempt = self.bootstrap.attempt();
        self.conversation_poll_generation = self.conversation_poll_generation.saturating_add(1);
        let generation = self.conversation_poll_generation;
        self.conversation_poll_active_generation = Some(generation);
        self.conversation_poll_active_cursors = cursors.clone();
        let batch_supported = self.poll.batch_fetch_supported;
        let tx = self.conversation_poll_tx.clone();
        self.conversation_poll_handle = Some(runtime.spawn(async move {
            let result = run_background_conversation_poll(
                socket_path,
                attempt,
                generation,
                cursors,
                batch_supported,
            )
            .await;
            let _ = tx.send(result).await;
        }));
        true
    }

    fn enqueue_initial_conversation_hydration(&mut self, cursors: Vec<ConversationFetchCursor>) {
        let active: HashSet<_> = self
            .conversation_poll_active_cursors
            .iter()
            .map(|cursor| cursor.session_id)
            .collect();
        let mut queued = self
            .conversation_poll_hydration_pending
            .take()
            .unwrap_or_default();
        let mut queued_ids: HashSet<_> = queued.iter().map(|cursor| cursor.session_id).collect();
        queued.extend(cursors.into_iter().filter(|cursor| {
            !active.contains(&cursor.session_id) && queued_ids.insert(cursor.session_id)
        }));
        let mut cursors = queued;
        if cursors.is_empty() {
            return;
        }
        if self.conversation_poll_handle.is_some() {
            self.conversation_poll_hydration_pending = Some(cursors);
            return;
        }
        let remainder = if cursors.len() > super::CONVERSATION_BATCH_SIZE {
            Some(cursors.split_off(super::CONVERSATION_BATCH_SIZE))
        } else {
            None
        };
        let first_batch = cursors.clone();
        if self.start_background_conversation_poll(cursors) {
            self.conversation_poll_hydration_pending = remainder;
        } else if let Some(mut remainder) = remainder {
            // Restore the complete queue if task admission failed.
            let mut all = first_batch;
            all.append(&mut remainder);
            self.conversation_poll_hydration_pending = Some(all);
        } else {
            self.conversation_poll_hydration_pending = Some(first_batch);
        }
    }

    /// Retain later chunks in one owned continuation and start only the first
    /// accepted batch. Completion, not a one-millisecond timer, advances it.
    fn dispatch_conversation_poll_phase(&mut self, ids: Vec<Uuid>, index: usize) {
        if ids.is_empty() || self.conversation_poll_handle.is_some() {
            return;
        }
        let end = (index + super::CONVERSATION_BATCH_SIZE).min(ids.len());
        let cursors = ids[index..end]
            .iter()
            .filter_map(|session_id| {
                self.sessions
                    .get(session_id)
                    .map(|state| ConversationFetchCursor {
                        session_id: *session_id,
                        since_sequence: state.last_sequence,
                    })
            })
            .collect();
        if self.start_background_conversation_poll(cursors) && end < ids.len() {
            self.conversation_poll_pending_phase =
                Some(PollPhase::FetchConversations { ids, index: end });
        }
    }

    fn dispatch_pending_conversation_poll(&mut self) {
        if self.conversation_poll_handle.is_some() {
            return;
        }
        if let Some(PollPhase::FetchConversations { ids, index }) =
            self.conversation_poll_pending_phase.take()
        {
            self.dispatch_conversation_poll_phase(ids, index);
            return;
        }
        if let Some(mut cursors) = self.conversation_poll_hydration_pending.take() {
            let remainder = if cursors.len() > super::CONVERSATION_BATCH_SIZE {
                Some(cursors.split_off(super::CONVERSATION_BATCH_SIZE))
            } else {
                None
            };
            if self.start_background_conversation_poll(cursors.clone()) {
                self.conversation_poll_hydration_pending = remainder;
            } else {
                if let Some(mut remainder) = remainder {
                    cursors.append(&mut remainder);
                }
                self.conversation_poll_hydration_pending = Some(cursors);
            }
        }
    }

    /// Apply a completed fallback poll on the event-loop task. Transport loss
    /// is classified here, where reconnect shares the bootstrap coordinator.
    pub(crate) fn apply_conversation_poll_result(
        &mut self,
        result: ConversationPollResult,
    ) -> bool {
        if self.conversation_poll_active_generation != Some(result.generation) {
            return false;
        }
        self.conversation_poll_active_generation = None;
        self.conversation_poll_active_cursors.clear();
        self.conversation_poll_handle = None;
        if result.attempt != self.bootstrap.attempt() || !self.poll.connected {
            self.dispatch_pending_conversation_poll();
            return false;
        }
        if result.batch_unsupported {
            self.poll.batch_fetch_supported = false;
        }
        let batches = match result.batches {
            Ok(batches) => batches,
            Err(error) => {
                if result.connection_lost {
                    self.mark_transport_lost(error);
                } else if result.timed_out {
                    self.notify(error);
                    self.mark_dirty();
                } else {
                    tracing::debug!(%error, "fallback conversation poll failed");
                }
                self.dispatch_pending_conversation_poll();
                return result.timed_out;
            }
        };

        let mut dirty = false;
        for (session_id, since_sequence, events) in batches {
            let topology = self.effective_topology(session_id);
            let is_focused_detail = matches!(
                self.focused_pane(),
                Some(Pane::SessionDetail { session_id: sid }) if *sid == session_id
            );
            if let Some(state) = self.sessions.get_mut(&session_id) {
                let mode = if since_sequence.is_some() {
                    EventApplyMode::Append
                } else {
                    EventApplyMode::Replace
                };
                let changed =
                    Self::apply_session_events(state, events, mode, &self.workflows, topology);
                if changed && is_focused_detail {
                    state.last_seen_events_generation = state.events_generation;
                }
                dirty |= changed;
            }
        }
        if dirty {
            // Only demonstrable event progress reopens rejected auto-resume
            // sources. Repeated successful empty observations are not an
            // external-progress epoch and cannot create an endless retry loop.
            self.advance_auto_resume_progress();
        }
        if !dirty {
            self.request_auto_launch_resume_handoff();
        }
        self.dispatch_pending_conversation_poll();
        dirty
    }

    /// Collect session IDs visible in focused panes across all tabs.
    pub(crate) fn visible_session_ids(&self) -> Vec<Uuid> {
        let mut ids = Vec::new();
        let mut seen = HashSet::new();
        for tab in &self.tabs {
            if let Some(pane) = tab.layout.find_pane(tab.focused_pane) {
                match pane {
                    Pane::SessionDetail { session_id } => {
                        if seen.insert(*session_id) {
                            ids.push(*session_id);
                        }
                    }
                    Pane::SessionList {
                        selected_session, ..
                    } => {
                        if let Some(id) = selected_session {
                            if seen.insert(*id) {
                                ids.push(*id);
                            }
                        }
                    }
                    Pane::Settings | Pane::PromptCreator | Pane::Issues(_) => {}
                }
            }
        }
        ids
    }

    /// Handle a push event from the daemon notification stream.
    /// Returns true if the UI should redraw.
    pub fn apply_push_event(&mut self, event: rsi_common::rpc::BusEvent) -> bool {
        let result = match event.event_type.as_str() {
            "session_created" => {
                #[derive(serde::Deserialize)]
                struct CreatedInner {
                    session: rsi_common::types::Session,
                }
                if let Ok(parsed) = serde_json::from_value::<CreatedInner>(event.data) {
                    self.navigation_cache
                        .process_push_invalidation("session_created", Some(parsed.session.id));
                    if let Some(parent_id) = parsed.session.parent_id {
                        self.invalidate_hierarchy_node(Some(parent_id));
                    } else {
                        self.invalidate_hierarchy_node(None);
                    }
                    return self.upsert_session(parsed.session);
                }
                false
            }
            "conversation_event" => {
                #[derive(serde::Deserialize)]
                struct ConvInner {
                    session_id: Uuid,
                    event: ConversationEvent,
                }
                if let Ok(parsed) = serde_json::from_value::<ConvInner>(event.data) {
                    // Invalidate conversation cache for this session
                    self.navigation_cache
                        .process_push_invalidation("conversation_event", Some(parsed.session_id));

                    // Resolve effective topology before the mutable borrow below.
                    let topology = self.effective_topology(parsed.session_id);
                    // D2 (stamp-while-watching): resolve focus before the
                    // mutable borrow too.
                    let is_focused_detail = matches!(
                        self.focused_pane(),
                        Some(Pane::SessionDetail { session_id: sid }) if *sid == parsed.session_id
                    );
                    if let Some(state) = self.sessions.get_mut(&parsed.session_id) {
                        // Clear stall flag — session is producing output again
                        let cleared_stall = state.is_stalled;
                        state.is_stalled = false;
                        let changed = Self::apply_session_events(
                            state,
                            vec![parsed.event],
                            EventApplyMode::Append,
                            &self.workflows,
                            topology,
                        );
                        if changed && is_focused_detail {
                            state.last_seen_events_generation = state.events_generation;
                        }
                        if cleared_stall {
                            self.invalidate_session_browser_cache();
                        }
                        if changed {
                            self.capture_docreg_source_push(parsed.session_id);
                        }
                        return changed;
                    }
                }
                false
            }
            "session_question_raised" => {
                #[derive(serde::Deserialize)]
                struct QInner {
                    session_id: Uuid,
                    question: rsi_common::types::PendingQuestion,
                }
                if let Ok(parsed) = serde_json::from_value::<QInner>(event.data) {
                    let label = self
                        .canonical_session_label(parsed.session_id, 40)
                        .filter(|label| !label.is_empty())
                        .unwrap_or_else(|| "Session".to_string());
                    if let Some(state) = self.sessions.get_mut(&parsed.session_id) {
                        state.session.pending_question = Some(parsed.question);
                        state.session.status = rsi_common::types::SessionStatus::WaitingApproval;
                        self.push_notification(
                            crate::types::NotificationKind::Info,
                            crate::types::NotificationPriority::High,
                            format!("{}: needs your answer (gq)", label),
                            Some(parsed.session_id),
                        );
                        // The modal is bound to an awaited read of the session, so
                        // the event loop opens it after this event is applied.
                        if self.settings.auto_open_question_modal
                            && matches!(self.overlay, crate::types::OverlayState::None)
                        {
                            self.pending_lc_actions
                                .push(crate::modalkit_types::LcAction::OpenQuestionModal);
                        }
                        self.refresh_session_browser_order_after_focus_change();
                        return true;
                    }
                }
                false
            }
            "session_status_changed" => {
                #[derive(serde::Deserialize)]
                struct StatusInner {
                    session_id: Uuid,
                    new_status: rsi_common::types::SessionStatus,
                }
                if let Ok(parsed) = serde_json::from_value::<StatusInner>(event.data) {
                    if matches!(
                        parsed.new_status,
                        rsi_common::types::SessionStatus::Archived
                            | rsi_common::types::SessionStatus::Deleted
                    ) {
                        let old_parent = self
                            .sessions
                            .get(&parsed.session_id)
                            .map(|s| s.session.parent_id);
                        self.sessions.remove(&parsed.session_id);
                        self.session_order.retain(|id| *id != parsed.session_id);
                        if !self.docreg_operation_is_archiving(parsed.session_id) {
                            self.recalculate_filtered_order();
                            self.reconcile_all_session_list_selections(true);
                            self.forget_removed_session(parsed.session_id);
                            if let Some(parent_id) = old_parent {
                                self.invalidate_hierarchy_node(parent_id);
                            }
                        }
                        return true;
                    }
                    let label = self
                        .canonical_session_label(parsed.session_id, 40)
                        .filter(|label| !label.is_empty())
                        .unwrap_or_else(|| "Session".to_string());
                    if let Some(state) = self.sessions.get_mut(&parsed.session_id) {
                        let old = state.session.status;
                        state.session.status = parsed.new_status;
                        // Notify on completion
                        if parsed.new_status != rsi_common::types::SessionStatus::Running
                            && old == rsi_common::types::SessionStatus::Running
                        {
                            self.push_notification(
                                crate::types::NotificationKind::Info,
                                crate::types::NotificationPriority::Medium,
                                format!("{}: {:?}", label, parsed.new_status),
                                Some(parsed.session_id),
                            );
                        }
                        self.refresh_session_browser_order_after_focus_change();
                        return true;
                    }
                }
                false
            }
            "session_deleted" => {
                #[derive(serde::Deserialize)]
                struct DeletedInner {
                    session_id: Uuid,
                }
                if let Ok(parsed) = serde_json::from_value::<DeletedInner>(event.data) {
                    // Invalidate cache for deleted session
                    self.navigation_cache
                        .process_push_invalidation("session_deleted", Some(parsed.session_id));

                    let old_parent = self
                        .sessions
                        .get(&parsed.session_id)
                        .map(|s| s.session.parent_id);
                    self.sessions.remove(&parsed.session_id);
                    self.session_order.retain(|id| *id != parsed.session_id);
                    if !self.docreg_operation_is_archiving(parsed.session_id) {
                        self.recalculate_filtered_order();
                        self.reconcile_all_session_list_selections(true);
                        self.forget_removed_session(parsed.session_id);
                        if let Some(parent_id) = old_parent {
                            self.invalidate_hierarchy_node(parent_id);
                        }
                    } else if let Some(parent_id) = old_parent {
                        self.hierarchy_stale_nodes.insert(parent_id);
                        self.navigation_cache.invalidate_hierarchy(parent_id);
                    }
                    return true;
                }
                false
            }
            "session_archived" => {
                #[derive(serde::Deserialize)]
                struct ArchivedInner {
                    session_id: Uuid,
                }
                if let Ok(parsed) = serde_json::from_value::<ArchivedInner>(event.data) {
                    // Invalidate cache for archived session
                    self.navigation_cache
                        .process_push_invalidation("session_archived", Some(parsed.session_id));

                    self.record_docreg_archive_notification(parsed.session_id);

                    let old_parent = self
                        .sessions
                        .get(&parsed.session_id)
                        .map(|s| s.session.parent_id);
                    self.sessions.remove(&parsed.session_id);
                    self.session_order.retain(|id| *id != parsed.session_id);
                    if !self.docreg_operation_is_archiving(parsed.session_id) {
                        self.recalculate_filtered_order();
                        self.reconcile_all_session_list_selections(true);
                        self.forget_removed_session(parsed.session_id);
                        if let Some(parent_id) = old_parent {
                            self.invalidate_hierarchy_node(parent_id);
                        }
                    } else if let Some(parent_id) = old_parent {
                        self.hierarchy_stale_nodes.insert(parent_id);
                        self.navigation_cache.invalidate_hierarchy(parent_id);
                    }
                    return true;
                }
                false
            }
            "session_metadata_changed" => {
                #[derive(serde::Deserialize)]
                struct MetaInner {
                    session_id: Uuid,
                    model: Option<String>,
                    pinned_at: Option<Option<String>>,
                    project_id: Option<Option<Uuid>>,
                    parent_id: Option<Option<Uuid>>,
                    lead_session_id: Option<Option<Uuid>>,
                    rotation_disabled_at: Option<Option<String>>,
                    #[serde(default)]
                    resolved_context_budget:
                        Option<rsi_common::provider_capabilities::ResolvedContextBudget>,
                }
                if let Ok(parsed) = serde_json::from_value::<MetaInner>(event.data) {
                    if (parsed.model.is_some() || parsed.resolved_context_budget.is_some())
                        && (self
                            .coordinator_context_budgets
                            .iter()
                            .any(|s| s.session_id == parsed.session_id)
                            || self.settings_state.section
                                == crate::settings_registry::SettingsSection::ContextRotation)
                    {
                        self.request_daemon_config_refresh();
                    }
                    // Invalidate cache for metadata changes
                    self.navigation_cache.process_push_invalidation(
                        "session_metadata_changed",
                        Some(parsed.session_id),
                    );

                    let mut stale_parents: Vec<Option<Uuid>> = Vec::new();
                    if let Some(state) = self.sessions.get_mut(&parsed.session_id) {
                        let mut needs_refilter = false;
                        if let Some(model) = parsed.model {
                            state.session.model = Some(model);
                        }
                        if let Some(pinned_at) = parsed.pinned_at {
                            state.session.pinned_at = pinned_at.and_then(|s| {
                                chrono::DateTime::parse_from_rfc3339(&s)
                                    .ok()
                                    .map(|dt| dt.with_timezone(&chrono::Utc))
                            });
                            needs_refilter = true;
                        }
                        if let Some(project_id) = parsed.project_id {
                            state.session.project_id = project_id;
                            needs_refilter = true;
                        }
                        if let Some(parent_id) = parsed.parent_id {
                            if state.session.parent_id != parent_id {
                                stale_parents.push(state.session.parent_id);
                                stale_parents.push(parent_id);
                            }
                            state.session.parent_id = parent_id;
                            needs_refilter = true;
                        }
                        if let Some(lead_session_id) = parsed.lead_session_id {
                            state.session.lead_session_id = lead_session_id;
                            needs_refilter = true;
                        }
                        if let Some(rotation_disabled_at) = parsed.rotation_disabled_at {
                            state.session.rotation_disabled_at =
                                rotation_disabled_at.and_then(|s| {
                                    chrono::DateTime::parse_from_rfc3339(&s)
                                        .ok()
                                        .map(|dt| dt.with_timezone(&chrono::Utc))
                                });
                        }
                        if let Some(resolved_context_budget) = parsed.resolved_context_budget {
                            state.session.resolved_context_budget = Some(resolved_context_budget);
                        }
                        if needs_refilter {
                            self.sort_sessions(true);
                        }
                        for parent_id in stale_parents {
                            self.invalidate_hierarchy_node(parent_id);
                        }
                        return true;
                    }
                }
                false
            }
            rsi_common::agent_projects::PROJECT_CREATED_EVENT => {
                match serde_json::from_value::<rsi_common::agent_projects::ProjectCreatedEventV1>(
                    event.data,
                ) {
                    Ok(parsed) => self.note_agent_created_project(parsed),
                    Err(_) => false,
                }
            }
            "child_spawned" => {
                #[derive(serde::Deserialize)]
                struct ChildSpawnedInner {
                    parent_epic_id: Uuid,
                    child_id: Uuid,
                    kind: rsi_common::types::SessionKind,
                }
                if let Ok(parsed) = serde_json::from_value::<ChildSpawnedInner>(event.data) {
                    // Invalidate hierarchy cache for child spawn
                    self.navigation_cache
                        .process_push_invalidation("child_spawned", Some(parsed.parent_epic_id));
                    self.push_notification(
                        crate::types::NotificationKind::Info,
                        crate::types::NotificationPriority::Low,
                        format!("Spawned {:?} under Epic", parsed.kind),
                        Some(parsed.child_id),
                    );
                    self.invalidate_hierarchy_node(Some(parsed.parent_epic_id));
                    return true;
                }
                false
            }
            "context_usage_updated" => {
                use rsi_common::types::ContextUsageConfidence;

                #[derive(serde::Deserialize)]
                #[allow(dead_code)]
                struct CtxInner {
                    session_id: Uuid,
                    input_tokens: u64,
                    output_tokens: u64,
                    daemon_total: u64,
                    confidence: ContextUsageConfidence,
                    #[serde(default)]
                    context_window: u64,
                    #[serde(default)]
                    pct: f64,
                    #[serde(default)]
                    resolved_context_budget:
                        Option<rsi_common::provider_capabilities::ResolvedContextBudget>,
                }
                if let Ok(parsed) = serde_json::from_value::<CtxInner>(event.data) {
                    if parsed.context_window > 0
                        && self.coordinator_context_budgets.iter().any(|seat| {
                            seat.session_id == parsed.session_id
                                && seat.budget.window.active_tokens != parsed.context_window
                        })
                    {
                        self.request_daemon_config_refresh();
                    }
                    if let Some(state) = self.sessions.get_mut(&parsed.session_id) {
                        let api_total = parsed.input_tokens;
                        let codex = matches!(
                            state.session.provider,
                            rsi_common::types::SessionProvider::Codex
                                | rsi_common::types::SessionProvider::Pioneer
                                | rsi_common::types::SessionProvider::OpenRouter
                                | rsi_common::types::SessionProvider::Bedrock
                                | rsi_common::types::SessionProvider::CodexAppServer
                        );
                        if api_total > 0 && !codex {
                            // High-watermark persisted token totals. The visible percentage
                            // below still comes directly from the daemon event.
                            let existing = state.session.total_input_tokens.unwrap_or(0);
                            state.session.total_input_tokens = Some(existing.max(api_total));
                        }
                        if parsed.daemon_total > 0 {
                            state.session.daemon_input_tokens = Some(parsed.daemon_total);
                            state.session.daemon_output_tokens = Some(0);
                        }
                        state.session.context_usage_confidence = parsed.confidence;
                        state.session.input_tokens = (!codex
                            || parsed.input_tokens > 0
                            || parsed.confidence != ContextUsageConfidence::Missing)
                            .then_some(parsed.input_tokens);
                        state.session.output_tokens = Some(parsed.output_tokens);
                        if parsed.context_window > 0 {
                            state.session.context_window = Some(parsed.context_window);
                        }
                        if let Some(resolved_context_budget) = parsed.resolved_context_budget {
                            state.session.resolved_context_budget = Some(resolved_context_budget);
                        }

                        // Explicit presence distinguishes measured zero from unknown.
                        // Clear the persisted projection too, so it cannot revive an old pct.
                        if codex {
                            let measured = parsed.confidence != ContextUsageConfidence::Missing;
                            state.live_context_pct =
                                (measured && parsed.pct.is_finite()).then_some(parsed.pct);
                            state.session.context_fill_pct = state.live_context_pct;
                        } else if parsed.pct > 0.0
                            || parsed.input_tokens > 0
                            || parsed.daemon_total > 0
                        {
                            state.live_context_pct = Some(parsed.pct);
                        }

                        return true;
                    }
                }
                false
            }
            // V99/P1-B live path. Account-scoped, so there is no session to
            // look up — the snapshot replaces whatever the cache held for that
            // provider (latest-wins, exactly as the daemon stores it).
            "provider_rate_limit_updated" => {
                #[derive(serde::Deserialize)]
                struct RateLimitInner {
                    snapshot: rsi_common::rpc::ProviderRateLimitSnapshot,
                }
                if let Ok(parsed) = serde_json::from_value::<RateLimitInner>(event.data) {
                    self.provider_rate_limits
                        .insert(parsed.snapshot.provider, parsed.snapshot);
                    return true;
                }
                false
            }
            // #6311: the daemon says a project's Issue board may have changed.
            rsi_common::issue_workspace::ISSUE_BOARD_CHANGED_EVENT => {
                match serde_json::from_value::<rsi_common::issue_workspace::IssueBoardChangedEventV1>(
                    event.data,
                ) {
                    Ok(parsed) => self.refresh_issue_boards_on_push(Some(parsed.project_id)),
                    Err(_) => false,
                }
            }
            "subscription_reset" => {
                // Invalidate all cache data for subscription reset
                self.navigation_cache
                    .process_push_invalidation("subscription_reset", None);

                // Missed events may include board changes (#6311).
                self.refresh_issue_boards_on_push(None);
                // Trigger immediate full poll to re-sync
                true
            }
            "session_stalled" => {
                #[derive(serde::Deserialize)]
                struct StallInner {
                    session_id: Uuid,
                    #[allow(dead_code)]
                    idle_secs: u64,
                }
                if let Ok(parsed) = serde_json::from_value::<StallInner>(event.data) {
                    let label = self
                        .canonical_session_label(parsed.session_id, 40)
                        .filter(|label| !label.is_empty())
                        .unwrap_or_else(|| "Session".to_string());
                    if let Some(state) = self.sessions.get_mut(&parsed.session_id) {
                        state.is_stalled = true;
                        self.push_notification(
                            crate::types::NotificationKind::SessionStalled,
                            crate::types::NotificationPriority::Medium,
                            format!("{}: stalled ({}m idle)", label, parsed.idle_secs / 60),
                            Some(parsed.session_id),
                        );
                        self.invalidate_session_browser_cache();
                        return true;
                    }
                }
                false
            }
            // Stall classifier verdict — RSI-0XX. Ambient notification only;
            // the nudge (if any) is dispatched daemon-side via
            // continue_session, which produces its own conversation events.
            "session_classified" => {
                #[derive(serde::Deserialize)]
                struct ClassifiedInner {
                    session_id: Uuid,
                    verdict: String,
                    action_taken: String,
                    #[serde(default)]
                    confidence: f64,
                }
                if let Ok(parsed) = serde_json::from_value::<ClassifiedInner>(event.data) {
                    let label = self
                        .canonical_session_label(parsed.session_id, 40)
                        .unwrap_or_else(|| parsed.session_id.to_string().chars().take(8).collect());
                    let pct = (parsed.confidence * 100.0).clamp(0.0, 100.0) as u32;
                    self.push_notification(
                        crate::types::NotificationKind::SessionClassified,
                        crate::types::NotificationPriority::Low,
                        format!(
                            "⚖ {}: {} → {} ({}%)",
                            label, parsed.verdict, parsed.action_taken, pct
                        ),
                        Some(parsed.session_id),
                    );
                    return true;
                }
                false
            }
            "session_summary_updated" => {
                #[derive(serde::Deserialize)]
                struct SummaryInner {
                    session_id: Uuid,
                    kind: rsi_common::types::SummaryKind,
                    content: String,
                }
                if let Ok(parsed) = serde_json::from_value::<SummaryInner>(event.data) {
                    // Only update in-memory state for short summaries (displayed in session list)
                    if parsed.kind == rsi_common::types::SummaryKind::Short {
                        if let Some(state) = self.sessions.get_mut(&parsed.session_id) {
                            state.session.short_summary = Some(parsed.content);
                            return true;
                        }
                    }
                }
                false
            }
            "session_reconciled" => {
                #[derive(serde::Deserialize)]
                struct ReconciledInner {
                    session_id: Uuid,
                    old_status: rsi_common::types::SessionStatus,
                    new_status: rsi_common::types::SessionStatus,
                    reason: serde_json::Value,
                }
                if let Ok(parsed) = serde_json::from_value::<ReconciledInner>(event.data) {
                    let reason_str = parsed.reason.as_str().unwrap_or("unknown").to_string();
                    let label = self
                        .canonical_session_label(parsed.session_id, 40)
                        .unwrap_or_else(|| parsed.session_id.to_string());
                    let msg = format!(
                        "{}: reconciled ({:?} → {:?}, {})",
                        label, parsed.old_status, parsed.new_status, reason_str
                    );
                    self.push_notification(
                        crate::types::NotificationKind::Info,
                        crate::types::NotificationPriority::Medium,
                        msg,
                        Some(parsed.session_id),
                    );
                    // Update session status in the local cache if present
                    if let Some(state) = self.sessions.get_mut(&parsed.session_id) {
                        state.session.status = parsed.new_status;
                    }
                    self.refresh_session_browser_order_after_focus_change();
                    return true;
                }
                false
            }
            "scheduled_job_fired" => {
                #[derive(serde::Deserialize)]
                struct Inner {
                    job_name: String,
                    session_id: uuid::Uuid,
                }
                if let Ok(parsed) = serde_json::from_value::<Inner>(event.data) {
                    let short_id = &parsed.session_id.to_string()[..8];
                    self.push_notification(
                        crate::types::NotificationKind::Info,
                        crate::types::NotificationPriority::Medium,
                        format!("Scheduled: '{}' fired -> {}", parsed.job_name, short_id),
                        Some(parsed.session_id),
                    );
                    return true;
                }
                false
            }
            // Daemon system messages (coordinator warnings, #669 manager
            // seat alerts) were previously dropped. Priority follows level.
            "system_message" => {
                #[derive(serde::Deserialize)]
                struct Inner {
                    level: String,
                    message: String,
                }
                if let Ok(parsed) = serde_json::from_value::<Inner>(event.data) {
                    let (kind, priority) = system_message_notification(&parsed.level);
                    self.push_notification(kind, priority, parsed.message, None);
                    return true;
                }
                false
            }
            "model_invocation_admitted"
            | "model_invocation_denied"
            | "model_budget_near_limit"
            | "model_control_mode_changed"
            | "model_control_circuit_changed"
            | "model_invocation_cancellation_requested"
            | "model_invocation_cancellation_skipped"
            | "model_invocation_cancelled"
            | "model_invocation_completed" => {
                self.pending_lc_actions
                    .push(crate::modalkit_types::LcAction::RefreshUsageStats);
                if crate::settings_keys::DAEMON_FEATURE_SECTIONS
                    .contains(&self.settings_state.section)
                    || self.settings_state.section
                        == crate::settings_registry::SettingsSection::MemoryDreaming
                {
                    self.pending_lc_actions
                        .push(crate::modalkit_types::LcAction::RefreshDaemonFeatures);
                }
                true
            }
            _ => false,
        };

        // Process any pending cache invalidations from this push event
        self.navigation_cache.apply_pending_invalidations();

        result
    }

    /// Re-derive docregblock buttons from workflow stage for all workflow sessions.
    /// Called after workflow polling to catch stage changes that happen independently
    /// of conversation events (e.g. daemon advances stage after session completes).
    pub(crate) fn refresh_workflow_buttons(&mut self) -> bool {
        let mut changed = false;
        // P1.3: pre-collect (session_id, effective_topology) so the helper's
        // immutable `&self.sessions` borrow doesn't conflict with the
        // `values_mut()` mutable borrow below. Total cost: O(N) sessions for
        // the pre-collect (helper is O(depth) ≤ 16, realistic ≤ 5) plus O(N)
        // for the mutation loop — same big-O as the pre-P1.3 direct-read.
        let topo_by_session: Vec<(Uuid, Option<Uuid>)> = self
            .sessions
            .keys()
            .copied()
            .map(|sid| (sid, self.effective_topology(sid)))
            .collect();
        for (sid, wf_id_opt) in topo_by_session {
            let wf_id = match wf_id_opt {
                Some(id) => id,
                None => continue,
            };
            let workflow = match self.workflows.get(&wf_id) {
                Some(wf) => wf,
                None => continue,
            };
            let mut commands = Vec::new();
            match workflow.stage {
                rsi_common::types::WorkflowStage::ResearchComplete => {
                    if let Some(ref path) = workflow.artifact_path {
                        commands.push(format!("/plan @{}", path));
                    }
                }
                rsi_common::types::WorkflowStage::PlanComplete => {
                    if let Some(ref path) = workflow.artifact_path {
                        commands.push(format!("/implement @{}", path));
                    }
                }
                rsi_common::types::WorkflowStage::ImplementComplete => {
                    commands.push("/merge_ready".to_string());
                }
                _ => {}
            }
            if let Some(state) = self.sessions.get_mut(&sid)
                && state.docregblock_contents != commands
            {
                state.docregblock_contents = commands;
                changed = true;
            }
        }
        changed
    }
}

/// Map a daemon `system_message` level to a notification treatment:
/// `error` is High (10 s, emphasised), `warn` Medium, anything else Low.
fn system_message_notification(
    level: &str,
) -> (
    crate::types::NotificationKind,
    crate::types::NotificationPriority,
) {
    use crate::types::{NotificationKind, NotificationPriority};
    match level {
        "error" => (
            NotificationKind::OperationFailed,
            NotificationPriority::High,
        ),
        "warn" | "warning" => (NotificationKind::Info, NotificationPriority::Medium),
        _ => (NotificationKind::Info, NotificationPriority::Low),
    }
}

#[cfg(test)]
mod worker_pressure_refresh_tests {
    use super::super::App;
    use super::{BackgroundReadError, DaemonHealthRead, fetch_worker_pressure};
    use crate::client::DaemonClient;

    #[tokio::test]
    async fn local_build_warning_refreshes_and_clears_through_background_rpc() {
        use serde_json::{Value, json};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let socket_path = crate::test_support::short_socket_path("local-build");
        let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
        let server = tokio::spawn(async move {
            for step in 0..5 {
                let (stream, _) = listener.accept().await.unwrap();
                let (reader, mut writer) = stream.into_split();
                let mut reader = BufReader::new(reader);
                for method in ["GetHealthStatus", "GetDaemonInfo"] {
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    let request: Value = serde_json::from_str(&line).unwrap();
                    assert_eq!(request["method"], method);
                    let result = match method {
                        "GetHealthStatus" => json!({
                            "persistence_queue_depth": 0, "persistence_queue_capacity": 1,
                            "last_command_duration_ms": 0, "project_cache_size": 0,
                        }),
                        _ => json!({
                            "build_sha": "a".repeat(40), "started_at": "2026-10-19T00:00:00.000000000Z",
                            "uptime_secs": 1, "schema_version": 1, "disk_free": {},
                            "local_build": {
                                "sha": if step < 2 { "b".repeat(40) } else { "c".repeat(40) },
                                "path": "/fixture/rsid", "built_at": "2026-10-19T01:00:00.000000000Z",
                                "differs": step < 3,
                            },
                        }),
                    };
                    let response = if method == "GetDaemonInfo" && (step == 1 || step == 4) {
                        json!({"jsonrpc": "2.0", "id": request["id"], "error": {
                            "code": if step == 1 { -32603 } else { -32601 }, "message": "fixture unavailable",
                        }})
                    } else {
                        json!({"jsonrpc": "2.0", "id": request["id"], "result": result})
                    };
                    writer
                        .write_all(format!("{response}\n").as_bytes())
                        .await
                        .unwrap();
                }
            }
        });
        let mut app = App::new(DaemonClient::new(socket_path.clone()));
        for expected in [
            Some("bbbbbbbbb"),
            Some("bbbbbbbbb"),
            Some("ccccccccc"),
            None,
            None,
        ] {
            let read = super::fetch_worker_pressure(socket_path.clone())
                .await
                .unwrap();
            let task = tokio::spawn(async move { Ok(read) });
            // Synchronize completion so the normal input-loop poll can consume it.
            while !task.is_finished() {
                tokio::task::yield_now().await;
            }
            app.worker_pressure_refresh_handle = Some(task);
            app.poll_worker_pressure_refresh().await;
            match expected {
                Some(sha) => assert!(app.local_build_warning.as_ref().unwrap().contains(sha)),
                None => assert_eq!(app.local_build_warning, None),
            }
        }
        server.await.unwrap();
        std::fs::remove_file(socket_path).unwrap();
    }

    /// #4948: a degraded health reply at connect ("daemon alive, details
    /// stale") keeps launches open instead of marking every provider offline,
    /// and the next full background reading seeds the real availability.
    #[tokio::test]
    async fn a_degraded_bootstrap_reply_keeps_launches_until_a_full_reading() {
        use rsi_common::types::SessionProvider;
        use serde_json::{Value, json};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let temp_dir = crate::test_support::socket_tempdir().expect("temporary socket directory");
        let socket_path = temp_dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).expect("socket listener");
        let healths = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let served = std::sync::Arc::clone(&healths);
        let server = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.expect("client connection");
                let served = std::sync::Arc::clone(&served);
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let request: Value = serde_json::from_str(&line).expect("request");
                        let result = match request["method"].as_str() {
                            Some("GetDaemonCapabilities") => json!({}),
                            Some("GetHealthStatus") => {
                                let mut health = json!({
                                    "daemon_pid": 7, "persistence_queue_depth": 0,
                                    "persistence_queue_capacity": 1,
                                    "last_command_duration_ms": 0, "project_cache_size": 0,
                                });
                                if served.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                                    health["health_degraded"] = json!("the reading is slow");
                                } else {
                                    health["provider_claude_available"] = json!(true);
                                }
                                health
                            }
                            _ => json!({}),
                        };
                        let response =
                            json!({"jsonrpc": "2.0", "id": request["id"], "result": result});
                        let reply = format!("{response}\n");
                        if writer.write_all(reply.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        let mut app = App::new(DaemonClient::new(socket_path.clone()));
        app.start_bootstrap();
        let handshake =
            tokio::time::timeout(std::time::Duration::from_secs(5), app.bootstrap.recv())
                .await
                .expect("handshake result")
                .expect("bootstrap event");
        app.apply_bootstrap_event(handshake);
        assert!(app.poll.connected && app.authoritative_config_ready());
        assert_eq!(
            app.launch_prerequisite_error(SessionProvider::Codex),
            None,
            "a degraded reply leaves providers launchable"
        );

        let read = super::fetch_worker_pressure(socket_path)
            .await
            .expect("full reading");
        app.worker_pressure_refresh_handle = Some(tokio::spawn(async move { Ok(read) }));
        while !app
            .worker_pressure_refresh_handle
            .as_ref()
            .unwrap()
            .is_finished()
        {
            tokio::task::yield_now().await;
        }
        app.poll_worker_pressure_refresh().await;
        assert!(app.is_provider_available(SessionProvider::Claude));
        assert!(
            app.launch_prerequisite_error(SessionProvider::Codex)
                .is_some_and(|error| error.contains("provider unavailable")),
            "the full reading seeds the reported availability"
        );
        server.abort();
    }

    /// #5050: a liveness-only (degraded) Health reply carries no pressure or
    /// resource readings, so neither the bootstrap handshake nor a background
    /// refresh may clear the last known ones.
    #[tokio::test]
    async fn degraded_health_replies_keep_last_resource_and_pressure_readings() {
        use serde_json::{Value, json};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let temp_dir = crate::test_support::socket_tempdir().expect("temporary socket directory");
        let socket_path = temp_dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).expect("socket listener");
        let server = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.expect("client connection");
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let request: Value = serde_json::from_str(&line).expect("request");
                        let result = match request["method"].as_str() {
                            Some("GetHealthStatus") => json!({
                                "daemon_pid": 7, "persistence_queue_depth": 0,
                                "persistence_queue_capacity": 0,
                                "last_command_duration_ms": 0, "project_cache_size": 0,
                                "health_degraded": "the reading is slow",
                            }),
                            _ => json!({}),
                        };
                        let response =
                            json!({"jsonrpc": "2.0", "id": request["id"], "result": result});
                        let reply = format!("{response}\n");
                        if writer.write_all(reply.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        let full: rsi_common::rpc::HealthStatusResponse = serde_json::from_value(json!({
            "daemon_pid": 7, "persistence_queue_depth": 3,
            "persistence_queue_capacity": 64,
            "last_command_duration_ms": 12, "project_cache_size": 0,
            "process_memory": {"rss_bytes": 123_456_789u64, "allocator": "glibc"},
        }))
        .expect("full health");
        let pressure = rsi_common::rpc::WorkerSliceMemoryPressure {
            high_events: 4,
            high_events_per_minute: Some(1.5),
            full_avg60: 2.5,
        };
        let view = crate::daemon_resources::DaemonResourceView::next(
            None,
            crate::daemon_resources::DaemonResourceSample::from_health(&full, None),
        );

        let mut app = App::new(DaemonClient::new(socket_path.clone()));
        app.worker_slice_memory_pressure = Some(pressure.clone());
        app.daemon_resources = Some(view.clone());
        app.start_bootstrap();
        let handshake =
            tokio::time::timeout(std::time::Duration::from_secs(5), app.bootstrap.recv())
                .await
                .expect("handshake result")
                .expect("bootstrap event");
        app.apply_bootstrap_event(handshake);
        assert!(app.poll.connected);
        assert_eq!(app.worker_slice_memory_pressure, Some(pressure.clone()));
        assert_eq!(app.daemon_resources, Some(view.clone()));

        let read = super::fetch_worker_pressure(socket_path)
            .await
            .expect("degraded reading");
        assert!(read.degraded);
        app.worker_pressure_refresh_handle = Some(tokio::spawn(async move { Ok(read) }));
        while !app
            .worker_pressure_refresh_handle
            .as_ref()
            .unwrap()
            .is_finished()
        {
            tokio::task::yield_now().await;
        }
        app.poll_worker_pressure_refresh().await;
        assert_eq!(app.worker_slice_memory_pressure, Some(pressure));
        assert_eq!(
            app.daemon_resources
                .as_ref()
                .map(|kept| (kept.sample.rss_bytes, kept.sample.persistence_queue_depth)),
            Some((Some(123_456_789), 3)),
            "the refresh keeps the last full reading"
        );
        server.abort();
    }

    async fn finished_pressure_read(
        app: &mut App,
        outcome: Result<DaemonHealthRead, BackgroundReadError>,
    ) {
        let task = tokio::spawn(async move { outcome });
        while !task.is_finished() {
            tokio::task::yield_now().await;
        }
        app.worker_pressure_refresh_handle = Some(task);
        app.poll_worker_pressure_refresh().await;
    }

    #[tokio::test]
    async fn a_transport_error_of_the_pressure_read_marks_the_transport_lost() {
        let temp_dir = crate::test_support::socket_tempdir().expect("temporary socket directory");
        let mut app = App::new(DaemonClient::new(temp_dir.path().join("daemon.sock")));
        app.poll.connected = true;
        let failure = BackgroundReadError {
            message: "Broken pipe".to_string(),
            transport_lost: true,
        };
        finished_pressure_read(&mut app, Err(failure)).await;
        assert!(!app.poll.connected, "the poll-fed read saw the daemon go");
        assert!(app.notifications.iter().any(|notification| {
            notification
                .message
                .contains("Lost connection: Broken pipe")
        }));
    }

    #[tokio::test]
    async fn an_answered_or_slow_pressure_read_keeps_the_transport() {
        let temp_dir = crate::test_support::socket_tempdir().expect("temporary socket directory");
        let mut app = App::new(DaemonClient::new(temp_dir.path().join("daemon.sock")));
        app.poll.connected = true;
        let failure = BackgroundReadError::timed_out("worker pressure Health read timed out");
        finished_pressure_read(&mut app, Err(failure)).await;
        assert!(app.poll.connected);
    }

    #[tokio::test]
    async fn a_pressure_read_of_a_missing_socket_is_a_transport_error() {
        let temp_dir = crate::test_support::socket_tempdir().expect("temporary socket directory");
        let error = fetch_worker_pressure(temp_dir.path().join("none.sock"))
            .await
            .expect_err("no daemon listens");
        assert!(error.transport_lost, "{error:?}");
    }

    #[tokio::test]
    async fn held_health_read_keeps_one_background_refresh_and_returns_promptly() {
        let temp_dir = crate::test_support::socket_tempdir().expect("temporary socket directory");
        let socket_path = temp_dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).expect("socket listener");
        let mut app = App::new(DaemonClient::new(socket_path));
        app.poll.connected = true;

        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            app.poll_worker_pressure_refresh(),
        )
        .await
        .expect("refresh schedules without waiting for Health");
        let first_id = app
            .worker_pressure_refresh_handle
            .as_ref()
            .expect("background Health task")
            .id();
        let (_held_stream, _) =
            tokio::time::timeout(std::time::Duration::from_secs(1), listener.accept())
                .await
                .expect("background connection starts")
                .expect("accept background connection");

        app.worker_pressure_next_refresh_at = std::time::Instant::now();
        app.poll_worker_pressure_refresh().await;
        assert_eq!(
            app.worker_pressure_refresh_handle
                .as_ref()
                .expect("single background Health task")
                .id(),
            first_id
        );
    }
}

#[cfg(test)]
mod system_message_tests {
    use super::super::App;
    use crate::client::DaemonClient;
    use crate::types::NotificationPriority;
    use std::path::PathBuf;

    #[test]
    #[allow(clippy::unwrap_used)]
    fn system_message_manager_seat_raises_high_notification() {
        crate::state::DevState::clear();
        crate::state::PersistedState::default().save();
        let mut app = App::new(DaemonClient::new(PathBuf::from(
            "/tmp/test-system-message.sock",
        )));
        let message = "[manager-seat] Harness manager p: seat down: manager m Failed (manager_seat_recovery_disabled).";
        let redraw = app.apply_push_event(rsi_common::rpc::BusEvent {
            event_type: "system_message".into(),
            timestamp: chrono::Utc::now(),
            data: serde_json::json!({"level": "error", "message": message}),
        });
        assert!(redraw);
        let last = app.notifications.back().unwrap();
        assert_eq!(last.priority, NotificationPriority::High);
        assert_eq!(last.message, message);
        app.apply_push_event(rsi_common::rpc::BusEvent {
            event_type: "system_message".into(),
            timestamp: chrono::Utc::now(),
            data: serde_json::json!({"level": "info", "message": "[manager-seat] seat recovered"}),
        });
        let last = app.notifications.back().unwrap();
        assert_eq!(last.priority, NotificationPriority::Low);
        assert_eq!(last.message, "[manager-seat] seat recovered");
    }
}

#[cfg(test)]
mod conversation_poll_filter_tests {
    //! Tests for the container-kind filter applied to
    //! `active_running_session_ids` (the fallback catch-up poll list).
    //!
    //! The contract: Group/Epic containers MUST NOT appear in the
    //! conversation-fetch poll lists, regardless of their status (Running,
    //! Completed, etc.) or visibility. Leaf kinds (Story, Standard, etc.)
    //! continue to be included via the usual active/visible/filtered rules.
    //! This makes the periodic poll cycle consistent with the focus-fetch
    //! effect, which already short-circuits on `!is_leaf_kind`.
    //!
    //! Together with the existing focus-fetch on selection change
    //! (`trigger_focus_fetch_if_needed` in `app/navigation.rs`), this gives a
    //! useEffect-style "fetch when navigation node changes" pattern for
    //! leaves AND a zero-cost no-op for containers — instantaneous view
    //! switch with no redundant network request.
    use super::super::App;
    use crate::client::DaemonClient;
    use crate::poll_controller::PollPhase;
    use crate::types::{OverlayState, Pane, SessionState};
    use rsi_common::types::{Session, SessionKind, SessionProvider, SessionStatus};
    use std::path::PathBuf;
    use uuid::Uuid;

    fn test_app() -> App {
        crate::state::DevState::clear();
        crate::state::PersistedState::default().save();
        App::new(DaemonClient::new(PathBuf::from(
            "/tmp/test-poll-filter.sock",
        )))
    }

    fn mk_session(id: Uuid, kind: SessionKind, status: SessionStatus) -> Session {
        Session {
            context_fill_pct: None,
            id,
            provider: SessionProvider::Claude,
            claude_session_id: None,
            query: "test".to_string(),
            title: None,
            agent_role: None,
            epic_spawn_ordinal: None,
            description: None,
            short_summary: None,
            pending_question: None,
            pending_archive: false,
            working_dir: PathBuf::from("/tmp"),
            git_branch: None,
            status,
            project_id: None,
            session_kind: kind,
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
            total_output_tokens: None,
            total_cache_creation_tokens: None,
            total_cache_read_tokens: None,
            stop_reason: None,
            context_usage_confidence: rsi_common::types::ContextUsageConfidence::default(),
            continued_from: None,
            handoff_filepath: None,
            active_task: None,
            group_id: None,
            scheduled_job_id: None,
            pipeline_artifact: None,
            workflow_id: None,
            workflow_id_override: None,
            rotation_depth: 0,
            retry_attempt: None,
            max_retries: None,
            daemon_input_tokens: None,
            daemon_output_tokens: None,
            effort: None,
            issue_identifier: None,
            issue_url: None,
            issue_tracker_id: None,
            rating: None,
            harness_version_hash: None,
            test_passed: None,
            clippy_passed: None,
            turn_count: None,
            retry_count: None,
            approval_wait_ms: None,
            work_time_ms: None,
            approval_started_at: None,
            sandbox_kind: None,
            sandbox_root: None,
            sandbox_branch: None,
            sandbox_cleanup_state: None,
            tag: String::new(),
            tags: Vec::new(),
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
        }
    }

    fn select_main_session(app: &mut App, session_id: Uuid) {
        let selected_index = app
            .filtered_session_order
            .iter()
            .position(|id| *id == session_id)
            .expect("selected fixture session must be visible");
        let Some(Pane::SessionList {
            selected_index: pane_index,
            selected_session,
            ..
        }) = app.focused_pane_mut()
        else {
            panic!("fixture must focus a session-list pane");
        };
        *pane_index = selected_index;
        *selected_session = Some(session_id);
    }

    fn assert_main_selection(app: &App, expected_id: Uuid) {
        let expected_index = app
            .filtered_session_order
            .iter()
            .position(|id| *id == expected_id)
            .expect("selected fixture session must remain visible");
        let Some(Pane::SessionList {
            selected_index,
            selected_session,
            ..
        }) = app.focused_pane()
        else {
            panic!("fixture must focus a session-list pane");
        };
        assert_eq!(*selected_session, Some(expected_id));
        assert_eq!(*selected_index, expected_index);
    }

    #[test]
    fn poll_conversation_ids_excludes_group() {
        let mut app = test_app();
        let group_id = Uuid::new_v4();
        app.sessions.insert(
            group_id,
            SessionState::new(mk_session(
                group_id,
                SessionKind::Group,
                SessionStatus::Running,
            )),
        );
        app.filtered_session_order.push(group_id);

        let ids = app.active_running_session_ids();
        assert!(
            !ids.contains(&group_id),
            "Group containers must be filtered out of conversation polling"
        );
    }

    #[test]
    fn push_session_created_inserts_session_list_entry() {
        let mut app = test_app();
        let existing_id = Uuid::new_v4();
        app.update_sessions(vec![mk_session(
            existing_id,
            SessionKind::Standard,
            SessionStatus::Completed,
        )]);
        let session_id = Uuid::new_v4();
        let session = mk_session(session_id, SessionKind::Standard, SessionStatus::Starting);
        let event = rsi_common::rpc::BusEvent {
            event_type: "session_created".to_string(),
            timestamp: chrono::Utc::now(),
            data: serde_json::json!({ "session": session }),
        };

        assert!(app.apply_push_event(event));
        assert!(app.sessions.contains_key(&session_id));
        assert!(app.session_order.contains(&session_id));
        assert!(app.sessions.contains_key(&existing_id));
        assert!(app.session_order.contains(&existing_id));
        assert_eq!(app.sessions.len(), 2);
        assert_eq!(app.session_order.len(), 2);
    }

    #[test]
    fn push_context_usage_accepts_zero_pct_with_token_signal() {
        let mut app = test_app();
        let session_id = Uuid::new_v4();
        app.update_sessions(vec![mk_session(
            session_id,
            SessionKind::Standard,
            SessionStatus::Running,
        )]);

        let event = rsi_common::rpc::BusEvent {
            event_type: "context_usage_updated".to_string(),
            timestamp: chrono::Utc::now(),
            data: serde_json::json!({
                "session_id": session_id,
                "pct": 0.0,
                "input_tokens": 12_000,
                "output_tokens": 0,
                "daemon_total": 0,
                "confidence": rsi_common::types::ContextUsageConfidence::Full,
                "context_window": 258_400,
            }),
        };

        assert!(app.apply_push_event(event));
        let state = app.sessions.get(&session_id).unwrap();
        assert_eq!(state.live_context_pct, Some(0.0));
        assert_eq!(state.session.context_window, Some(258_400));
        assert_eq!(state.session.total_input_tokens, Some(12_000));
    }

    /// #1314: a Harness-loop session's daemon usage reaches its session-list
    /// row and its detail usage fields, for every provider the loop serves.
    #[test]
    fn push_context_usage_reaches_the_list_row_of_every_harness_loop_provider() {
        use crate::types::row::{ContextCell, compute_session_row_for_state};
        use rsi_common::types::SessionProvider;

        for provider in [
            SessionProvider::Harness,
            SessionProvider::OpenRouter,
            SessionProvider::Bedrock,
        ] {
            let mut app = test_app();
            let session_id = Uuid::new_v4();
            let mut session = mk_session(session_id, SessionKind::Standard, SessionStatus::Running);
            session.provider = provider;
            app.update_sessions(vec![session]);

            let event = rsi_common::rpc::BusEvent {
                event_type: "context_usage_updated".to_string(),
                timestamp: chrono::Utc::now(),
                data: serde_json::json!({
                    "session_id": session_id,
                    "pct": 25.0,
                    "input_tokens": 32_000,
                    "output_tokens": 300,
                    "daemon_total": 0,
                    "confidence": rsi_common::types::ContextUsageConfidence::Full,
                    "context_window": 128_000,
                }),
            };
            assert!(app.apply_push_event(event), "{provider:?}");

            let state = app.sessions.get(&session_id).unwrap();
            assert_eq!(state.session.input_tokens, Some(32_000), "{provider:?}");
            assert_eq!(state.session.context_window, Some(128_000), "{provider:?}");
            let row = compute_session_row_for_state(
                state,
                &app.sessions,
                &[],
                &crate::settings::UserSettings::default(),
            );
            match row.context_pct {
                ContextCell::Display { pct, label } => {
                    assert_eq!(pct, Some(25.0), "{provider:?}");
                    assert!(label.starts_with("25%"), "{provider:?}: {label}");
                }
                other => panic!("{provider:?} row shows no context fill: {other:?}"),
            }
        }
    }

    #[test]
    fn push_model_control_event_queues_refresh_action() {
        let mut app = test_app();
        let event = rsi_common::rpc::BusEvent {
            event_type: "model_control_mode_changed".to_string(),
            timestamp: chrono::Utc::now(),
            data: serde_json::json!({
                "previous_mode": "normal",
                "current_mode": "stop_all",
                "updated_at": chrono::Utc::now(),
            }),
        };

        assert!(app.apply_push_event(event));
        assert!(
            app.pending_lc_actions
                .contains(&crate::modalkit_types::LcAction::RefreshUsageStats)
        );
    }

    #[test]
    fn push_model_control_circuit_event_refreshes_stats_and_features() {
        let mut app = test_app();
        app.settings_state.section = crate::settings_registry::SettingsSection::ModelControl;
        let event = rsi_common::rpc::BusEvent {
            event_type: "model_control_circuit_changed".to_string(),
            timestamp: chrono::Utc::now(),
            data: serde_json::json!({
                "scope_kind": "provider",
                "scope_id": "claude",
                "state": "open",
                "reason": "quota_exhausted",
            }),
        };

        assert!(app.apply_push_event(event));
        assert!(
            app.pending_lc_actions
                .contains(&crate::modalkit_types::LcAction::RefreshUsageStats)
        );
        assert!(
            app.pending_lc_actions
                .contains(&crate::modalkit_types::LcAction::RefreshDaemonFeatures)
        );
    }

    #[test]
    fn push_session_question_raised_populates_pending_question() {
        let mut app = test_app();
        let session_id = Uuid::new_v4();
        let session = mk_session(session_id, SessionKind::Standard, SessionStatus::Running);
        app.update_sessions(vec![session]);

        let question_json = serde_json::json!({
            "questions": [
                {
                    "question": "Choose one?",
                    "header": "Question",
                    "options": [
                        {
                            "label": "Yes",
                            "description": "Proceed"
                        }
                    ],
                    "multiSelect": false
                }
            ]
        });

        let event = rsi_common::rpc::BusEvent {
            event_type: "session_question_raised".to_string(),
            timestamp: chrono::Utc::now(),
            data: serde_json::json!({
                "session_id": session_id,
                "question": question_json
            }),
        };

        assert!(app.apply_push_event(event));
        let state = app.sessions.get(&session_id).unwrap();
        assert!(state.session.pending_question.is_some());
        assert_eq!(
            state.session.status,
            rsi_common::types::SessionStatus::WaitingApproval
        );
    }

    #[test]
    fn question_push_reorders_groups_same_redraw_and_preserves_selected_uuid() {
        let mut app = test_app();
        let question_id = Uuid::new_v4();
        let running_id = Uuid::new_v4();
        let selected_recent_id = Uuid::new_v4();

        let mut question_target =
            mk_session(question_id, SessionKind::Standard, SessionStatus::Completed);
        question_target.updated_at = chrono::Utc::now() - chrono::Duration::days(20);
        let running = mk_session(running_id, SessionKind::Standard, SessionStatus::Running);
        let mut recent = mk_session(
            selected_recent_id,
            SessionKind::Standard,
            SessionStatus::Completed,
        );
        recent.updated_at = chrono::Utc::now() - chrono::Duration::days(2);
        app.update_sessions(vec![question_target, running, recent]);
        assert_eq!(
            app.filtered_session_order,
            vec![running_id, selected_recent_id, question_id]
        );
        select_main_session(&mut app, selected_recent_id);

        let event = rsi_common::rpc::BusEvent {
            event_type: "session_question_raised".to_string(),
            timestamp: chrono::Utc::now(),
            data: serde_json::json!({
                "session_id": question_id,
                "question": {
                    "questions": [{
                        "question": "Choose the relay policy?",
                        "header": "Policy",
                        "options": [],
                        "multiSelect": false
                    }]
                }
            }),
        };

        assert!(app.apply_push_event(event));
        assert_eq!(
            app.filtered_session_order,
            vec![question_id, running_id, selected_recent_id],
            "the raised question must enter Needs You before lower-priority groups immediately"
        );
        assert_main_selection(&app, selected_recent_id);
    }

    #[test]
    fn status_pushes_reorder_groups_same_redraw_and_preserve_selected_uuid() {
        for event_type in ["session_status_changed", "session_reconciled"] {
            let mut app = test_app();
            let waiting_id = Uuid::new_v4();
            let promoted_id = Uuid::new_v4();
            let selected_recent_id = Uuid::new_v4();

            let waiting = mk_session(
                waiting_id,
                SessionKind::Standard,
                SessionStatus::WaitingApproval,
            );
            let mut promoted =
                mk_session(promoted_id, SessionKind::Standard, SessionStatus::Completed);
            promoted.updated_at = chrono::Utc::now() - chrono::Duration::days(20);
            let mut recent = mk_session(
                selected_recent_id,
                SessionKind::Standard,
                SessionStatus::Completed,
            );
            recent.updated_at = chrono::Utc::now() - chrono::Duration::days(2);
            app.update_sessions(vec![promoted, recent, waiting]);
            assert_eq!(
                app.filtered_session_order,
                vec![waiting_id, selected_recent_id, promoted_id]
            );
            select_main_session(&mut app, selected_recent_id);

            let data = if event_type == "session_status_changed" {
                serde_json::json!({
                    "session_id": promoted_id,
                    "new_status": "Running"
                })
            } else {
                serde_json::json!({
                    "session_id": promoted_id,
                    "old_status": "Completed",
                    "new_status": "Running",
                    "reason": "provider recovered"
                })
            };
            let event = rsi_common::rpc::BusEvent {
                event_type: event_type.to_string(),
                timestamp: chrono::Utc::now(),
                data,
            };

            assert!(app.apply_push_event(event), "{event_type}");
            assert_eq!(
                app.filtered_session_order,
                vec![waiting_id, promoted_id, selected_recent_id],
                "{event_type} must move the running session into In Flight immediately"
            );
            assert_main_selection(&app, selected_recent_id);
        }
    }

    #[test]
    fn push_mutations_invalidate_container_focus_and_activity_same_redraw() {
        let mut app = test_app();
        let parent_id = Uuid::new_v4();
        let waiting_child_id = Uuid::new_v4();
        let running_child_id = Uuid::new_v4();
        let mut parent = mk_session(parent_id, SessionKind::Epic, SessionStatus::Completed);
        parent.title = Some("Cached parent".into());
        let mut waiting_child = mk_session(
            waiting_child_id,
            SessionKind::Task,
            SessionStatus::Completed,
        );
        waiting_child.parent_id = Some(parent_id);
        let mut running_child = mk_session(
            running_child_id,
            SessionKind::Task,
            SessionStatus::Completed,
        );
        running_child.parent_id = Some(parent_id);
        app.update_sessions(vec![parent, waiting_child, running_child]);
        app.refresh_session_focus_index();
        app.refresh_session_activity();
        assert_eq!(
            app.session_list_render.focus_index[&parent_id].attention_count,
            0
        );
        let primed_generation = app.session_list_render.focus_generation;

        let question = rsi_common::rpc::BusEvent {
            event_type: "session_question_raised".to_string(),
            timestamp: chrono::Utc::now(),
            data: serde_json::json!({
                "session_id": waiting_child_id,
                "question": {
                    "questions": [{
                        "question": "Choose a bounded policy?",
                        "header": "Policy",
                        "options": [],
                        "multiSelect": false
                    }]
                }
            }),
        };
        assert!(app.apply_push_event(question));
        assert_eq!(
            app.session_list_render.focus_generation, app.card_generation,
            "question push must rebuild the invalidated focus cache before returning"
        );
        assert_eq!(
            app.session_list_render.focus_generation, primed_generation,
            "an in-place push keeps card generation stable while refreshing its projection"
        );
        assert_eq!(
            app.session_list_render.focus_index[&parent_id].group,
            crate::types::SessionFocusGroup::NeedsYou
        );
        assert_eq!(
            app.session_list_render.focus_index[&parent_id].attention_count,
            1
        );

        let status = rsi_common::rpc::BusEvent {
            event_type: "session_status_changed".to_string(),
            timestamp: chrono::Utc::now(),
            data: serde_json::json!({
                "session_id": running_child_id,
                "new_status": "Running"
            }),
        };
        assert!(app.apply_push_event(status));
        app.refresh_session_activity();
        assert_eq!(
            app.session_list_render.focus_index[&parent_id].active_count,
            1
        );
        assert!(
            app.session_list_render
                .activity
                .as_ref()
                .is_some_and(|activity| activity.flow.needs_you >= 1)
        );
    }

    #[test]
    fn push_session_question_raised_auto_opens_when_enabled() {
        let mut app = test_app();
        app.settings.auto_open_question_modal = true;
        let session_id = Uuid::new_v4();
        let session = mk_session(session_id, SessionKind::Standard, SessionStatus::Running);
        app.update_sessions(vec![session]);

        let event = rsi_common::rpc::BusEvent {
            event_type: "session_question_raised".to_string(),
            timestamp: chrono::Utc::now(),
            data: serde_json::json!({
                "session_id": session_id,
                "question": {
                    "questions": [
                        {
                            "question": "Choose one?",
                            "header": "Question",
                            "options": [
                                { "label": "Yes", "description": "Proceed" }
                            ],
                            "multiSelect": false
                        }
                    ]
                }
            }),
        };

        assert!(app.apply_push_event(event));
        // The modal is bound to an awaited read of the session, so the event
        // only asks the event loop to open it; the whole path is covered in
        // overlay/question_publication_tests.rs.
        assert!(matches!(
            app.pending_lc_actions.as_slice(),
            [crate::modalkit_types::LcAction::OpenQuestionModal]
        ));
        assert!(matches!(app.overlay, OverlayState::None));
        assert_eq!(
            app.sessions[&session_id]
                .session
                .pending_question
                .as_ref()
                .map(|pending| pending.questions[0].question.as_str()),
            Some("Choose one?")
        );
    }

    #[test]
    fn push_session_question_raised_does_not_auto_open_over_active_overlay() {
        let mut app = test_app();
        app.settings.auto_open_question_modal = true;
        app.overlay = OverlayState::Diagnostics;
        let session_id = Uuid::new_v4();
        let session = mk_session(session_id, SessionKind::Standard, SessionStatus::Running);
        app.update_sessions(vec![session]);

        let event = rsi_common::rpc::BusEvent {
            event_type: "session_question_raised".to_string(),
            timestamp: chrono::Utc::now(),
            data: serde_json::json!({
                "session_id": session_id,
                "question": {
                    "questions": [
                        {
                            "question": "Choose one?",
                            "header": "Question",
                            "options": [],
                            "multiSelect": false
                        }
                    ]
                }
            }),
        };

        assert!(app.apply_push_event(event));
        assert!(matches!(app.overlay, OverlayState::Diagnostics));
        assert!(app.pending_lc_actions.is_empty());
        assert!(
            app.sessions
                .get(&session_id)
                .unwrap()
                .session
                .pending_question
                .is_some()
        );
    }

    #[test]
    fn poll_conversation_ids_excludes_epic() {
        let mut app = test_app();
        let epic_id = Uuid::new_v4();
        app.sessions.insert(
            epic_id,
            SessionState::new(mk_session(
                epic_id,
                SessionKind::Epic,
                SessionStatus::Running,
            )),
        );
        app.filtered_session_order.push(epic_id);

        let ids = app.active_running_session_ids();
        assert!(
            !ids.contains(&epic_id),
            "Epic containers must be filtered out of conversation polling"
        );
    }

    #[test]
    fn poll_conversation_ids_includes_story_leaf() {
        let mut app = test_app();
        let story_id = Uuid::new_v4();
        app.sessions.insert(
            story_id,
            SessionState::new(mk_session(
                story_id,
                SessionKind::Story,
                SessionStatus::Running,
            )),
        );
        app.filtered_session_order.push(story_id);

        let ids = app.active_running_session_ids();
        assert!(
            ids.contains(&story_id),
            "Story leaves MUST remain included (they have conversation events)"
        );
    }

    #[test]
    fn poll_conversation_ids_excludes_container_even_when_active() {
        // A container in Running status still must not be polled — containers
        // never produce conversation events regardless of status.
        let mut app = test_app();
        let group_id = Uuid::new_v4();
        app.sessions.insert(
            group_id,
            SessionState::new(mk_session(
                group_id,
                SessionKind::Group,
                SessionStatus::Running,
            )),
        );
        // Deliberately don't add to filtered_session_order — only the
        // "is_active" predicate would otherwise pick it up. Container filter
        // must still win.
        let ids = app.active_running_session_ids();
        assert!(
            !ids.contains(&group_id),
            "Container filter must beat the is_active inclusion rule"
        );
    }

    #[test]
    fn poll_conversation_ids_excludes_sessions_with_inflight_focus_fetch() {
        let mut app = test_app();
        let story_id = Uuid::new_v4();
        app.sessions.insert(
            story_id,
            SessionState::new(mk_session(
                story_id,
                SessionKind::Story,
                SessionStatus::Running,
            )),
        );
        app.filtered_session_order.push(story_id);

        // Pre-mark as having inflight focus fetch
        app.focus_fetch_inflight.insert(story_id);

        let ids = app.active_running_session_ids();
        assert!(
            !ids.contains(&story_id),
            "Sessions with inflight focus fetch must be excluded from polling to avoid redundant requests"
        );
    }

    #[tokio::test]
    async fn fallback_conversation_disconnect_restarts_shared_bootstrap() {
        let mut app = test_app();
        app.poll.connected = true;
        app.poll.authoritative_config_ready = true;
        app.conversation_poll_active_generation = Some(1);
        let changed = app.apply_conversation_poll_result(crate::app::ConversationPollResult {
            attempt: app.bootstrap.attempt(),
            generation: 1,
            batches: Err("connection closed by daemon".to_string()),
            batch_unsupported: false,
            connection_lost: true,
            timed_out: false,
        });

        assert!(!changed);
        assert!(!app.poll.connected);
        assert!(!app.poll.authoritative_config_ready);
        assert!(app.bootstrap.handshake_in_flight());
    }

    #[tokio::test]
    async fn initial_hydration_schedules_selected_completed_leaf() {
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        let selected = app.selected_session_id().expect("selected fixture leaf");
        app.sessions.get_mut(&selected).unwrap().session.status = SessionStatus::Completed;

        app.start_initial_conversation_hydration();

        assert!(app.conversation_poll_handle.is_some());
    }

    #[tokio::test]
    async fn initial_hydration_includes_active_unloaded_leaf_with_selected_completed_leaf() {
        let mut app = crate::app::app_test_helpers::with_session_list(2);
        let selected = app.selected_session_id().expect("selected fixture leaf");
        app.sessions.get_mut(&selected).unwrap().session.status = SessionStatus::Completed;
        let active = app.filtered_session_order[1];
        app.sessions.get_mut(&active).unwrap().session.status = SessionStatus::Running;
        app.conversation_poll_handle = Some(tokio::spawn(std::future::pending()));

        app.start_initial_conversation_hydration();

        let retained = app
            .conversation_poll_hydration_pending
            .as_ref()
            .expect("initial hydration retains its bounded batch behind live work");
        assert!(retained.iter().any(|cursor| cursor.session_id == selected));
        assert!(retained.iter().any(|cursor| cursor.session_id == active));
        app.conversation_poll_handle
            .take()
            .expect("held task")
            .abort();
    }

    #[tokio::test]
    async fn initial_hydration_advances_every_mixed_leaf_exactly_once_in_bounded_chunks() {
        let mut app = crate::app::app_test_helpers::with_session_list(6);
        app.poll.connected = true;
        let selected = app.selected_session_id().expect("selected completed leaf");
        app.sessions.get_mut(&selected).unwrap().session.status = SessionStatus::Completed;
        let expected: std::collections::HashSet<_> = app
            .sessions
            .iter()
            .filter_map(|(id, state)| {
                (state.session.status == SessionStatus::Running || *id == selected).then_some(*id)
            })
            .collect();
        assert!(expected.len() > super::super::CONVERSATION_BATCH_SIZE);

        app.start_initial_conversation_hydration();
        let mut dispatched = Vec::new();
        while let Some(generation) = app.conversation_poll_active_generation {
            let batch = app.conversation_poll_active_cursors.clone();
            assert!(batch.len() <= super::super::CONVERSATION_BATCH_SIZE);
            dispatched.extend(batch.into_iter().map(|cursor| cursor.session_id));
            app.conversation_poll_handle
                .take()
                .expect("owned hydration task")
                .abort();
            app.apply_conversation_poll_result(crate::app::ConversationPollResult {
                attempt: app.bootstrap.attempt(),
                generation,
                batches: Ok(Vec::new()),
                batch_unsupported: false,
                connection_lost: false,
                timed_out: false,
            });
        }

        let unique: std::collections::HashSet<_> = dispatched.iter().copied().collect();
        assert_eq!(unique, expected);
        assert_eq!(
            dispatched.len(),
            unique.len(),
            "every target is dispatched once"
        );
        assert!(app.conversation_poll_hydration_pending.is_none());
    }

    #[tokio::test]
    async fn stale_conversation_result_cannot_apply_across_reconnect_attempts() {
        let mut app = test_app();
        app.poll.connected = true;
        let stale_attempt = app.bootstrap.attempt();
        app.conversation_poll_active_generation = Some(1);
        app.start_bootstrap();
        assert!(app.bootstrap.attempt() > stale_attempt);

        let applied = app.apply_conversation_poll_result(crate::app::ConversationPollResult {
            attempt: stale_attempt,
            generation: 1,
            batches: Ok(Vec::new()),
            batch_unsupported: false,
            connection_lost: false,
            timed_out: false,
        });
        assert!(!applied);
        assert!(app.bootstrap.handshake_in_flight());
    }

    #[tokio::test]
    async fn queued_old_generation_cannot_clear_new_task_and_app_drop_aborts_survivor() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        struct CancellationProbe(Arc<AtomicBool>);
        impl Drop for CancellationProbe {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let cancelled = Arc::new(AtomicBool::new(false));
        let mut app = test_app();
        app.poll.connected = true;
        app.conversation_poll_generation = 2;
        app.conversation_poll_active_generation = Some(2);
        let probe = Arc::clone(&cancelled);
        app.conversation_poll_handle = Some(tokio::spawn(async move {
            let _probe = CancellationProbe(probe);
            std::future::pending::<()>().await;
        }));
        tokio::task::yield_now().await;

        let applied = app.apply_conversation_poll_result(crate::app::ConversationPollResult {
            attempt: app.bootstrap.attempt(),
            generation: 1,
            batches: Ok(Vec::new()),
            batch_unsupported: false,
            connection_lost: false,
            timed_out: false,
        });
        assert!(!applied);
        assert_eq!(app.conversation_poll_active_generation, Some(2));
        assert!(app.conversation_poll_handle.is_some());

        drop(app);
        tokio::task::yield_now().await;
        assert!(cancelled.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn slow_method_timeout_preserves_healthy_transport_readiness() {
        let temp_dir = crate::test_support::socket_tempdir().expect("temporary socket directory");
        let socket_path = temp_dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).expect("socket listener");
        let held_server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("poll client connects");
            let _held_stream = stream;
            std::future::pending::<()>().await;
        });
        let session_id = Uuid::new_v4();
        let result = super::run_background_conversation_poll_with_timeout(
            socket_path.clone(),
            0,
            1,
            vec![rsi_common::rpc::ConversationFetchCursor {
                session_id,
                since_sequence: None,
            }],
            true,
            std::time::Duration::from_millis(25),
        )
        .await;
        assert!(!result.connection_lost);

        let mut app = App::new(DaemonClient::new(socket_path));
        app.poll.connected = true;
        app.poll.authoritative_config_ready = true;
        app.poll.sessions_authoritative = true;
        app.conversation_poll_active_generation = Some(1);
        assert!(app.apply_conversation_poll_result(result));
        assert!(app.poll.connected);
        assert!(app.poll.authoritative_config_ready);
        assert!(app.poll.sessions_authoritative);
        assert!(!app.bootstrap.handshake_in_flight());
        assert!(
            app.notifications
                .back()
                .unwrap()
                .message
                .starts_with("Daemon busy (no reply in")
        );
        held_server.abort();
    }

    #[tokio::test]
    async fn fallback_reply_eof_withdraws_readiness_and_starts_reconnect() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let dir = crate::test_support::socket_tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut lines = BufReader::new(stream).lines();
            lines.next_line().await.unwrap().unwrap();
        });
        let result = super::run_background_conversation_poll_with_timeout(
            socket.clone(),
            0,
            1,
            vec![rsi_common::rpc::ConversationFetchCursor {
                session_id: Uuid::new_v4(),
                since_sequence: None,
            }],
            true,
            std::time::Duration::from_secs(1),
        )
        .await;
        assert!(result.connection_lost);
        let mut app = App::new(DaemonClient::new(socket));
        app.poll.connected = true;
        app.poll.authoritative_config_ready = true;
        app.conversation_poll_active_generation = Some(1);
        app.apply_conversation_poll_result(result);
        assert!(!app.client.is_connected());
        assert!(app.bootstrap.handshake_in_flight());
        assert_eq!(
            app.notifications.back().unwrap().kind,
            crate::types::NotificationKind::ConnectionLost
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn actual_connect_failure_withdraws_readiness_and_starts_bootstrap() {
        let temp_dir = crate::test_support::socket_tempdir().expect("temporary socket directory");
        let socket_path = temp_dir.path().join("missing.sock");
        let result = super::run_background_conversation_poll_with_timeout(
            socket_path.clone(),
            0,
            1,
            vec![rsi_common::rpc::ConversationFetchCursor {
                session_id: Uuid::new_v4(),
                since_sequence: None,
            }],
            true,
            std::time::Duration::from_millis(25),
        )
        .await;
        assert!(result.connection_lost);

        let mut app = App::new(DaemonClient::new(socket_path));
        app.poll.connected = true;
        app.poll.authoritative_config_ready = true;
        app.poll.sessions_authoritative = true;
        app.conversation_poll_active_generation = Some(1);
        assert!(!app.apply_conversation_poll_result(result));
        assert!(!app.poll.connected);
        assert!(!app.poll.authoritative_config_ready);
        assert!(!app.poll.sessions_authoritative);
        assert!(app.bootstrap.handshake_in_flight());
    }

    #[test]
    fn workflow_buttons_are_derived_for_snapshot_hydrated_leaves() {
        let mut app = test_app();
        let session_id = Uuid::new_v4();
        let workflow_id = Uuid::new_v4();
        let mut session = mk_session(session_id, SessionKind::Standard, SessionStatus::Completed);
        session.workflow_id = Some(workflow_id);
        app.sessions.insert(session_id, SessionState::new(session));
        app.workflows.insert(
            workflow_id,
            rsi_common::types::Workflow {
                id: workflow_id,
                title: "hydrated workflow".to_string(),
                stage: rsi_common::types::WorkflowStage::ResearchComplete,
                artifact_path: Some("thoughts/shared/research.md".to_string()),
                project_id: None,
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            },
        );

        assert!(app.refresh_workflow_buttons());
        assert_eq!(
            app.sessions[&session_id].docregblock_contents,
            vec!["/plan @thoughts/shared/research.md".to_string()]
        );
    }

    #[tokio::test]
    async fn fallback_poll_keeps_later_batches_pending_until_dispatch_is_accepted() {
        let mut app = test_app();
        app.poll.connected = true;
        let ids: Vec<_> = (0..(super::super::CONVERSATION_BATCH_SIZE * 2 + 1))
            .map(|_| Uuid::new_v4())
            .collect();
        for session_id in &ids {
            app.sessions.insert(
                *session_id,
                SessionState::new(mk_session(
                    *session_id,
                    SessionKind::Standard,
                    SessionStatus::Running,
                )),
            );
        }

        let phase = PollPhase::FetchConversations {
            ids: ids.clone(),
            index: 0,
        };
        let (next, _) = app.poll_step(phase).await;
        assert!(
            next.is_none(),
            "a live batch never retains a timer poll phase"
        );
        assert!(matches!(
            app.conversation_poll_pending_phase,
            Some(PollPhase::FetchConversations { index, .. })
                if index == super::super::CONVERSATION_BATCH_SIZE
        ));

        app.conversation_poll_handle
            .take()
            .expect("first task")
            .abort();
        let first_generation = app
            .conversation_poll_active_generation
            .expect("first generation");
        app.apply_conversation_poll_result(crate::app::ConversationPollResult {
            attempt: app.bootstrap.attempt(),
            generation: first_generation,
            batches: Ok(Vec::new()),
            batch_unsupported: false,
            connection_lost: false,
            timed_out: false,
        });
        assert!(
            matches!(
                app.conversation_poll_pending_phase,
                Some(PollPhase::FetchConversations { index, .. })
                    if index == super::super::CONVERSATION_BATCH_SIZE * 2
            ),
            "the second batch dispatches only from first-result application"
        );
        assert!(app.conversation_poll_handle.is_some());

        app.conversation_poll_handle
            .take()
            .expect("second task")
            .abort();
        let second_generation = app
            .conversation_poll_active_generation
            .expect("second generation");
        app.apply_conversation_poll_result(crate::app::ConversationPollResult {
            attempt: app.bootstrap.attempt(),
            generation: second_generation,
            batches: Ok(Vec::new()),
            batch_unsupported: false,
            connection_lost: false,
            timed_out: false,
        });
        assert!(app.conversation_poll_pending_phase.is_none());
        assert!(app.conversation_poll_handle.is_some());
    }

    #[tokio::test]
    async fn held_post_snapshot_conversation_poll_keeps_main_task_state_live() {
        let temp_dir = crate::test_support::socket_tempdir().expect("temporary socket directory");
        let socket_path = temp_dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).expect("socket listener");
        let held_server = tokio::spawn(async move {
            let (stream, _) = listener
                .accept()
                .await
                .expect("conversation client connects");
            let _held_stream = stream;
            std::future::pending::<()>().await;
        });
        let mut app = App::new(DaemonClient::new(socket_path));
        app.poll.connected = true;
        let session_id = Uuid::new_v4();
        app.sessions.insert(
            session_id,
            SessionState::new(mk_session(
                session_id,
                SessionKind::Standard,
                SessionStatus::Running,
            )),
        );

        let (next, _) = app
            .poll_step(PollPhase::FetchConversations {
                ids: vec![session_id],
                index: 0,
            })
            .await;
        assert!(next.is_none());
        tokio::task::yield_now().await;
        assert!(app.conversation_poll_handle.is_some());

        app.input_buffer.push_str("input remains responsive");
        app.mark_dirty();
        assert_eq!(app.input_buffer, "input remains responsive");
        assert!(app.needs_redraw);

        app.conversation_poll_handle
            .take()
            .expect("held task")
            .abort();
        held_server.abort();
    }

    #[test]
    fn poll_conversation_ids_includes_currently_focused_running_session() {
        let mut app = test_app();
        let story_id = Uuid::new_v4();
        app.sessions.insert(
            story_id,
            SessionState::new(mk_session(
                story_id,
                SessionKind::Story,
                SessionStatus::Running,
            )),
        );
        app.filtered_session_order.push(story_id);

        // Set the session as focused in detail view
        if let Some(pane) = app.focused_pane_mut() {
            *pane = crate::types::Pane::SessionDetail {
                session_id: story_id,
            };
        }

        let ids = app.active_running_session_ids();
        assert!(
            ids.contains(&story_id),
            "a dropped push must not leave the open transcript stale: the focused running session is part of the bounded catch-up poll (#1234)"
        );
    }

    #[test]
    fn poll_conversation_ids_excludes_completed_session_even_when_focused() {
        let mut app = test_app();
        let story_id = Uuid::new_v4();
        app.sessions.insert(
            story_id,
            SessionState::new(mk_session(
                story_id,
                SessionKind::Story,
                SessionStatus::Completed,
            )),
        );
        if let Some(pane) = app.focused_pane_mut() {
            *pane = crate::types::Pane::SessionDetail {
                session_id: story_id,
            };
        }
        assert!(app.active_running_session_ids().is_empty());
    }
}

#[cfg(test)]
mod startup_preserved_tests {
    use super::super::App;
    use super::BackgroundReadError;
    use rsi_common::types::SessionStatus;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use uuid::Uuid;

    const TITLES: [&str; 3] = ["held-running", "held-finished", "ordinary-row"];

    /// Three listed sessions named by `TITLES`; the second one is terminal.
    fn three_rows() -> (App, Vec<Uuid>) {
        let mut app = crate::app::app_test_helpers::with_session_list(3);
        let ids = app.filtered_session_order.clone();
        let statuses = [
            SessionStatus::Running,
            SessionStatus::Completed,
            SessionStatus::Running,
        ];
        for ((id, title), status) in ids.iter().zip(TITLES).zip(statuses) {
            let state = app.sessions.get_mut(id).expect("known session");
            state.session.title = Some(title.to_string());
            state.session.status = status;
        }
        // The fixture fills only the filtered order; a Health answer that
        // names other sessions rebuilds that one from the full order.
        app.session_order = ids.clone();
        (app, ids)
    }

    /// A full Health answer with `preserved` as its
    /// `startup_recovery_preserved_sessions`, or without the key for `None`.
    fn health_naming(preserved: Option<Value>) -> Value {
        let mut health = json!({
            "persistence_queue_depth": 0, "persistence_queue_capacity": 1,
            "last_command_duration_ms": 0, "project_cache_size": 0,
        });
        if let Some(preserved) = preserved {
            health["startup_recovery_preserved_sessions"] = preserved;
        }
        health
    }

    /// One background Health read against a stub socket that answers
    /// `GetHealthStatus` with `health`, applied as the input loop applies it.
    async fn health_read(app: &mut App, health: Value) {
        let directory = crate::test_support::socket_tempdir().expect("socket directory");
        let socket_path = directory.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("client");
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let request: Value = serde_json::from_str(&line).expect("request");
                let mut response = json!({"jsonrpc": "2.0", "id": request["id"]});
                match request["method"].as_str() {
                    Some("GetHealthStatus") => response["result"] = health.clone(),
                    _ => {
                        response["error"] = json!({"code": -32601, "message": "Method not found"});
                    }
                }
                if writer
                    .write_all(format!("{response}\n").as_bytes())
                    .await
                    .is_err()
                {
                    return;
                }
            }
        });
        let read = super::fetch_worker_pressure(socket_path)
            .await
            .expect("health read");
        finish(app, Ok(read)).await;
        server.abort();
    }

    async fn finish(app: &mut App, outcome: Result<super::DaemonHealthRead, BackgroundReadError>) {
        let task = tokio::spawn(async move { outcome });
        while !task.is_finished() {
            tokio::task::yield_now().await;
        }
        app.worker_pressure_refresh_handle = Some(task);
        app.poll_worker_pressure_refresh().await;
    }

    /// The titles of the listed rows that show `interrupt to recover`, at a
    /// terminal wide enough for the inspector and activity panes.
    fn marked_titles(app: &mut App) -> Vec<&'static str> {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let pane = app.focused_pane().expect("list pane").clone();
        let mut terminal = Terminal::new(TestBackend::new(240, 40)).expect("terminal");
        terminal
            .draw(|frame| {
                crate::ui::session::render_session_list(
                    frame,
                    frame.area(),
                    &pane,
                    true,
                    app,
                    crate::ui::session::SessionListSurface::Full,
                    None,
                );
            })
            .expect("render list");
        let buffer = terminal.backend().buffer().clone();
        // The list body alone: at this width an inspector and an activity
        // pane share the lines and name sessions too.
        let body = app.session_list_render.cards_area.expect("list body");
        let rows: Vec<String> = (body.y..body.y + body.height)
            .map(|y| {
                (body.x..body.x + body.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect()
            })
            .collect();
        // Shown by the test harness only when an assertion fails.
        println!("{}", rows.join("\n"));
        TITLES
            .into_iter()
            .filter(|title| {
                let row = rows
                    .iter()
                    .find(|row| row.contains(*title))
                    .unwrap_or_else(|| panic!("{title} is listed:\n{}", rows.join("\n")));
                row.contains("interrupt to recover")
            })
            .collect()
    }

    #[tokio::test]
    async fn a_health_answer_naming_two_preserved_sessions_marks_exactly_those_rows() {
        let (mut app, ids) = three_rows();
        assert_eq!(marked_titles(&mut app), Vec::<&str>::new());
        let health = health_naming(Some(json!([
            {"session_id": ids[0], "invocation_id": Uuid::new_v4(), "reason": "scope unproven"},
            {"session_id": ids[1], "invocation_id": null, "reason": "login_cleanup_pending"},
        ])));
        health_read(&mut app, health).await;
        assert_eq!(
            app.startup_preserved_sessions
                .get(&ids[0])
                .map(String::as_str),
            Some("scope unproven")
        );
        assert_eq!(
            app.startup_preserved_sessions
                .get(&ids[1])
                .map(String::as_str),
            Some("login_cleanup_pending")
        );
        assert_eq!(app.startup_preserved_sessions.len(), 2);
        assert_eq!(
            marked_titles(&mut app),
            ["held-running", "held-finished"],
            "the running row and the terminal row, and not the third"
        );
    }

    #[tokio::test]
    async fn a_health_answer_without_a_usable_list_marks_nothing_and_drops_the_last_one() {
        let (mut app, ids) = three_rows();
        for unusable in [
            None,
            Some(Value::Null),
            Some(json!("all")),
            Some(json!({"session_id": ids[0], "reason": "not a list"})),
            Some(json!([{"reason": "no session id"}, {"session_id": "not-a-uuid"}, 7])),
            Some(json!([])),
        ] {
            let named = health_naming(Some(json!([{"session_id": ids[2], "reason": "held"}])));
            health_read(&mut app, named).await;
            assert_eq!(marked_titles(&mut app), ["ordinary-row"]);

            health_read(&mut app, health_naming(unusable.clone())).await;
            assert!(
                app.startup_preserved_sessions.is_empty(),
                "{unusable:?} names no session"
            );
            assert_eq!(marked_titles(&mut app), Vec::<&str>::new(), "{unusable:?}");
        }
    }

    #[tokio::test]
    async fn a_degraded_answer_still_names_and_a_failed_read_keeps_the_last_answer() {
        let (mut app, ids) = three_rows();
        let mut degraded = health_naming(Some(json!([{"session_id": ids[1], "reason": "held"}])));
        degraded["health_degraded"] = json!("the reading is slow");
        health_read(&mut app, degraded).await;
        assert_eq!(marked_titles(&mut app), ["held-finished"]);

        let failure = BackgroundReadError::timed_out("worker pressure Health read timed out");
        finish(&mut app, Err(failure)).await;
        assert_eq!(marked_titles(&mut app), ["held-finished"]);
    }

    #[tokio::test]
    async fn a_confirmed_interrupt_of_a_preserved_session_reads_health_again_and_the_mark_goes() {
        let (mut app, ids) = three_rows();
        let named = health_naming(Some(
            json!([{"session_id": ids[0], "reason": "scope unproven"}]),
        ));
        health_read(&mut app, named).await;
        assert_eq!(marked_titles(&mut app), ["held-running"]);

        // A daemon that confirms the interrupt and names no session after it.
        let directory = crate::test_support::socket_tempdir().expect("socket directory");
        let socket_path = directory.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let recorded = seen.clone();
        let server = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.expect("client");
                let recorded = recorded.clone();
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let request: Value = serde_json::from_str(&line).expect("request");
                        let method = request["method"].as_str().unwrap_or_default().to_owned();
                        recorded.lock().expect("seen").push(method.clone());
                        let mut response = json!({"jsonrpc": "2.0", "id": request["id"]});
                        match method.as_str() {
                            "InterruptSession" => response["result"] = Value::Null,
                            "GetHealthStatus" => {
                                response["result"] = health_naming(Some(json!([])));
                            }
                            _ => {
                                response["error"] =
                                    json!({"code": -32601, "message": "Method not found"});
                            }
                        }
                        if writer
                            .write_all(format!("{response}\n").as_bytes())
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });
        app.client = crate::client::DaemonClient::new(socket_path);
        app.client.connect().await.expect("connect client");
        app.poll.connected = true;
        app.worker_pressure_next_refresh_at =
            std::time::Instant::now() + std::time::Duration::from_secs(600);

        app.interrupt_session_by_id(ids[0], false).await;

        assert_eq!(*seen.lock().expect("seen"), ["InterruptSession"]);
        assert!(
            app.worker_pressure_next_refresh_at <= std::time::Instant::now(),
            "the Health read is due at once"
        );
        assert_eq!(
            marked_titles(&mut app),
            ["held-running"],
            "the mark follows Health, not the interrupt"
        );

        // The input loop's next pass starts the due read; the one after its
        // answer applies it.
        app.poll_worker_pressure_refresh().await;
        let started = std::time::Instant::now();
        while !app
            .worker_pressure_refresh_handle
            .as_ref()
            .expect("the Health read started")
            .is_finished()
        {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(5),
                "the Health read finishes"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        app.poll_worker_pressure_refresh().await;
        server.abort();

        let methods = seen.lock().expect("seen").clone();
        assert!(
            methods.iter().any(|method| method == "GetHealthStatus"),
            "{methods:?}"
        );
        assert!(app.startup_preserved_sessions.is_empty());
        assert_eq!(marked_titles(&mut app), Vec::<&str>::new());
    }

    const HELD: &str = "Held for recovery: interrupt the session to recover it";

    /// Three listed sessions, `aaa` running, `bbb` completed with output the
    /// operator has not read, `ccc` failed; the first one is selected.
    fn rows_with_other_causes() -> (App, Vec<Uuid>) {
        let mut app = crate::app::app_test_helpers::with_session_list(3);
        let ids = app.filtered_session_order.clone();
        let rows = [
            ("aaa-running", SessionStatus::Running),
            ("bbb-finished", SessionStatus::Completed),
            ("ccc-failed", SessionStatus::Failed),
        ];
        for (id, (title, status)) in ids.iter().zip(rows) {
            let state = app.sessions.get_mut(id).expect("known session");
            state.session.title = Some(title.to_string());
            state.session.status = status;
        }
        let unread = app.sessions.get_mut(&ids[1]).expect("known session");
        unread.events_generation = 2;
        unread.last_seen_events_generation = 1;
        app.session_order = ids.clone();
        (app, ids)
    }

    /// A Health answer that names `held` as preserved, read and applied.
    async fn health_names(app: &mut App, held: &[Uuid]) {
        let named: Vec<Value> = held
            .iter()
            .map(|id| json!({"session_id": id, "reason": "scope unproven"}))
            .collect();
        health_read(app, health_naming(Some(json!(named)))).await;
    }

    /// The list as the navigator beside a session draws it: every screen row,
    /// one string per cell with the colour it is drawn in, and which of the
    /// rows are the list's body.
    struct Navigator {
        cells: Vec<Vec<String>>,
        colours: Vec<Vec<ratatui::style::Color>>,
        body: std::ops::Range<usize>,
    }

    /// The navigator drawn in a pane of `width` columns.
    fn navigator_cells(app: &mut App, width: u16) -> Navigator {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let _pinned = crate::ui::theme::pin_theme_state();
        let height = 24;
        let pane = app.focused_pane().expect("list pane").clone();
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        terminal
            .draw(|frame| {
                crate::ui::session::render_session_list(
                    frame,
                    frame.area(),
                    &pane,
                    true,
                    app,
                    crate::ui::session::SessionListSurface::Embedded,
                    None,
                );
            })
            .expect("render list");
        let buffer = terminal.backend().buffer().clone();
        let body = app.session_list_render.cards_area.expect("list body");
        Navigator {
            cells: (0..height)
                .map(|y| {
                    (0..width)
                        .map(|x| buffer[(x, y)].symbol().to_owned())
                        .collect()
                })
                .collect(),
            colours: (0..height)
                .map(|y| (0..width).map(|x| buffer[(x, y)].fg).collect())
                .collect(),
            body: usize::from(body.y)..usize::from(body.y + body.height),
        }
    }

    fn drawn(navigator: &Navigator) -> String {
        navigator
            .cells
            .iter()
            .map(|row| row.concat())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The screen row of the list's body that names the session whose title
    /// starts with `title`.
    fn screen_row_of(navigator: &Navigator, title: &str) -> usize {
        navigator
            .body
            .clone()
            .find(|y| navigator.cells[*y].concat().contains(title))
            .unwrap_or_else(|| panic!("{title} is listed:\n{}", drawn(navigator)))
    }

    /// The row of the list's body that names the session whose title starts
    /// with `title`.
    fn row_of<'a>(navigator: &'a Navigator, title: &str) -> &'a Vec<String> {
        &navigator.cells[screen_row_of(navigator, title)]
    }

    /// The column of the attention cell: the one under the `!` of the
    /// navigator's heading row.
    fn attention_column(navigator: &Navigator) -> usize {
        let heading = navigator
            .cells
            .iter()
            .find(|row| row.concat().contains("S  !"))
            .unwrap_or_else(|| panic!("the navigator has its heading row:\n{}", drawn(navigator)));
        heading
            .iter()
            .position(|cell| cell == "!")
            .expect("the heading names the attention column")
    }

    /// What the attention cell of that row shows.
    fn attention_cell(navigator: &Navigator, title: &str) -> String {
        row_of(navigator, title)[attention_column(navigator)].clone()
    }

    /// The column of the lifecycle icon: the one under the `S` of the
    /// heading row, which stands three cells before the `!`.
    fn lifecycle_column(navigator: &Navigator) -> usize {
        attention_column(navigator) - 3
    }

    /// What the lifecycle cell of that row shows.
    fn lifecycle_cell(navigator: &Navigator, title: &str) -> String {
        row_of(navigator, title)[lifecycle_column(navigator)].clone()
    }

    /// The colour the lifecycle cell of that row is drawn in.
    fn lifecycle_colour(navigator: &Navigator, title: &str) -> ratatui::style::Color {
        navigator.colours[screen_row_of(navigator, title)][lifecycle_column(navigator)]
    }

    #[tokio::test]
    async fn a_preserved_row_has_the_needs_you_glyph_at_a_narrow_and_a_wide_navigator() {
        let (mut app, ids) = rows_with_other_causes();
        for width in [40, 120] {
            let cells = navigator_cells(&mut app, width);
            println!("{}", drawn(&cells));
            assert_eq!(attention_cell(&cells, "aaa"), " ", "{width}: running");
            assert_eq!(attention_cell(&cells, "bbb"), "•", "{width}: unread output");
            assert_eq!(lifecycle_cell(&cells, "ccc"), "×", "{width}: failed");
            assert_eq!(
                attention_cell(&cells, "ccc"),
                " ",
                "{width}: a failure alone does not wait for the operator"
            );
        }

        // The daemon holds the completed session and the failed one.
        health_names(&mut app, &[ids[1], ids[2]]).await;
        for width in [40, 120] {
            let cells = navigator_cells(&mut app, width);
            println!("{}", drawn(&cells));
            assert_eq!(attention_cell(&cells, "aaa"), " ", "{width}: not held");
            assert_eq!(
                attention_cell(&cells, "bbb"),
                "!",
                "{width}: held, whatever else the row has to say"
            );
            assert_eq!(
                lifecycle_cell(&cells, "ccc"),
                "×",
                "{width}: held and failed"
            );
            assert_eq!(
                attention_cell(&cells, "ccc"),
                "!",
                "{width}: held and failed"
            );
        }
        let wide = navigator_cells(&mut app, 120);
        assert!(
            row_of(&wide, "bbb")
                .concat()
                .contains("interrupt to recover"),
            "a wide row also says how:\n{}",
            drawn(&wide)
        );

        // The daemon no longer names them: the unread row shows the glyph of
        // its other cause again, and the failed row has none.
        health_names(&mut app, &[]).await;
        for width in [40, 120] {
            let cells = navigator_cells(&mut app, width);
            println!("{}", drawn(&cells));
            assert_eq!(attention_cell(&cells, "aaa"), " ", "{width}");
            assert_eq!(
                attention_cell(&cells, "bbb"),
                "•",
                "{width}: unread output again"
            );
            assert_eq!(lifecycle_cell(&cells, "ccc"), "×", "{width}: still failed");
            assert_eq!(
                attention_cell(&cells, "ccc"),
                " ",
                "{width}: failed and no longer held"
            );
        }
    }

    /// The four failed sessions of the test below, by the start of their
    /// titles, each with what its attention cell shows while no hold is on
    /// it: nothing, or the glyph of its other cause. A retry is recorded on
    /// three of them (`fu-`, `fr-`, `fs-`), and no row shows it: whether a
    /// session that has failed will be tried again, its row cannot say.
    const FAILED_ROWS: [(&str, &str); 4] = [("fq-", " "), ("fu-", "•"), ("fr-", " "), ("fs-", "⧗")];

    /// Every failed row of [`FAILED_ROWS`] as the navigator draws it at 40
    /// and at 120 columns: `×` in the lifecycle column, in the colour of a
    /// failure (of a stall for the stalled one), and in the attention cell
    /// its own glyph, or `!` for a row whose title starts with one of
    /// `held_rows`.
    fn assert_failed_rows(app: &mut App, held_rows: &[&str]) {
        let (failed_colour, stalled_colour) = {
            let _pinned = crate::ui::theme::pin_theme_state();
            (
                crate::ui::theme::status_color(SessionStatus::Failed),
                crate::ui::theme::status_stalled(),
            )
        };
        for width in [40, 120] {
            let cells = navigator_cells(app, width);
            println!("{}", drawn(&cells));
            for (title, own) in FAILED_ROWS {
                let attention = if held_rows.contains(&title) { "!" } else { own };
                let colour = if title == "fs-" {
                    stalled_colour
                } else {
                    failed_colour
                };
                assert_eq!(lifecycle_cell(&cells, title), "×", "{width}: {title}");
                assert_eq!(
                    lifecycle_colour(&cells, title),
                    colour,
                    "{width}: the colour of {title}'s lifecycle icon"
                );
                assert_eq!(
                    attention_cell(&cells, title),
                    attention,
                    "{width}: the attention cell of {title}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_failed_row_has_its_lifecycle_icon_and_the_needs_you_glyph_only_while_it_is_held() {
        use rsi_common::types::SessionKind::Standard;
        const TITLES: [&str; 5] = [
            "ok-running",
            "fq-quiet",
            "fu-unread",
            "fr-retried",
            "fs-stalled",
        ];
        let running = aged_session("ok-running", Standard, SessionStatus::Running, 0);
        let quiet = aged_session("fq-quiet", Standard, SessionStatus::Failed, 20);
        // A retry is recorded on three of the four: the last of three on the
        // unread one, the second on the one with no other cause, the first
        // on the stalled one.
        let mut unread = aged_session("fu-unread", Standard, SessionStatus::Failed, 0);
        unread.retry_attempt = Some(3);
        unread.max_retries = Some(3);
        let mut retried = aged_session("fr-retried", Standard, SessionStatus::Failed, 0);
        retried.retry_attempt = Some(2);
        retried.max_retries = Some(3);
        let mut stalled = aged_session("fs-stalled", Standard, SessionStatus::Failed, 0);
        stalled.retry_attempt = Some(1);
        stalled.max_retries = Some(3);
        let sessions = vec![running, quiet, unread, retried, stalled];
        let titled: Titled = TITLES
            .into_iter()
            .zip(sessions.iter().map(|session| session.id))
            .collect();

        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.update_sessions(sessions);
        app.session_order = titled.iter().map(|(_, id)| *id).collect();
        app.recalculate_filtered_order();
        let unread_state = app
            .sessions
            .get_mut(&id_of(&titled, "fu-unread"))
            .expect("known session");
        unread_state.events_generation = 2;
        unread_state.last_seen_events_generation = 1;
        app.sessions
            .get_mut(&id_of(&titled, "fs-stalled"))
            .expect("known session")
            .is_stalled = true;

        // No hold: each failed row is history. It has `×` and stands under
        // RECENT, the twenty-day-old one too; the strip counts four failures
        // and no session that needs the operator; no key visits one.
        select_row(&mut app, id_of(&titled, "fq-quiet"));
        assert_failed_rows(&mut app, &[]);
        let screen = browser(&mut app);
        assert_eq!(
            sections(&screen, &TITLES),
            [
                ("● IN FLIGHT  1".to_string(), vec!["ok-running"]),
                (
                    "✓ RECENT  4".to_string(),
                    vec!["fq-quiet", "fr-retried", "fs-stalled", "fu-unread"]
                ),
            ]
        );
        assert_shows(&screen, "! 0   ● 1   ✓ 4   · 0   × 4");
        assert_shows(&screen, "× failed");
        assert_eq!(
            crate::app::attention::attention_session_ids(&app),
            Vec::<Uuid>::new()
        );

        // The daemon holds two of them: those two need the operator, and
        // their rows say so before their other cause.
        let held = [id_of(&titled, "fq-quiet"), id_of(&titled, "fu-unread")];
        health_names(&mut app, &held).await;
        assert_failed_rows(&mut app, &["fq-", "fu-"]);
        let screen = browser(&mut app);
        assert_eq!(
            sections(&screen, &TITLES),
            [
                ("! NEEDS YOU  2".to_string(), vec!["fq-quiet", "fu-unread"]),
                ("● IN FLIGHT  1".to_string(), vec!["ok-running"]),
                ("✓ RECENT  2".to_string(), vec!["fr-retried", "fs-stalled"]),
            ]
        );
        assert_shows(&screen, "! 2   ● 1   ✓ 2   · 0   × 4");
        assert_eq!(crate::app::attention::attention_session_ids(&app), held);

        // The daemon no longer names them: history again.
        health_names(&mut app, &[]).await;
        assert_failed_rows(&mut app, &[]);
        let screen = browser(&mut app);
        assert_shows(&screen, "! 0   ● 1   ✓ 4   · 0   × 4");
    }

    #[test]
    fn a_held_rows_reasons_name_the_hold_first_in_the_words_of_the_refused_continue() {
        let (app, ids) = rows_with_other_causes();
        let row_of_session = |id: &Uuid| {
            crate::types::row::compute_session_row_for_state(
                app.sessions.get(id).expect("state"),
                &app.sessions,
                &app.projects,
                &app.settings,
            )
        };
        let mut unread = row_of_session(&ids[1]);
        assert_eq!(unread.attention_reasons, ["Unread output"]);
        unread.hold_for_recovery(&app.sessions[&ids[1]].session);
        assert_eq!(unread.attention_reasons, [HELD, "Unread output"]);
        assert_eq!(unread.attention_glyph, "!");
        assert!(unread.interrupt_to_recover);

        let mut failed = row_of_session(&ids[2]);
        failed.hold_for_recovery(&app.sessions[&ids[2]].session);
        assert_eq!(failed.attention_reasons, [HELD, "Session failed"]);
        assert_eq!(failed.attention_glyph, "!");
    }

    /// The title on the row the navigator draws as selected.
    fn selected_title(app: &mut App) -> String {
        let navigator = navigator_cells(app, 120);
        let row = navigator.cells[navigator.body.clone()]
            .iter()
            .find(|row| row.iter().any(|cell| cell == "▌"))
            .unwrap_or_else(|| panic!("one row is selected:\n{}", drawn(&navigator)));
        let text = row.concat();
        ["aaa", "bbb", "ccc"]
            .into_iter()
            .find(|title| text.contains(title))
            .unwrap_or_else(|| panic!("the selected row names a session: {text}"))
            .to_owned()
    }

    async fn press(app: &mut App, keys: &str) {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        for key in keys.chars() {
            crate::event::step_once(app, KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE))
                .await;
        }
    }

    #[tokio::test]
    async fn the_attention_keys_reach_a_preserved_session_that_is_completed_until_health_drops_it()
    {
        let (mut app, ids) = rows_with_other_causes();
        assert_eq!(selected_title(&mut app), "aaa");
        assert_eq!(
            crate::app::attention::attention_session_ids(&app),
            Vec::<Uuid>::new(),
            "before the hold no session needs the operator: the failed one is history"
        );
        press(&mut app, "]a").await;
        assert_eq!(selected_title(&mut app), "aaa", "the key has nowhere to go");

        // Held and named by a High notice as well, it is listed once; the
        // failed session, which the same kind of notice names, is not listed.
        health_names(&mut app, &[ids[1]]).await;
        for id in [ids[1], ids[2]] {
            app.push_notification(
                crate::types::NotificationKind::Info,
                crate::types::NotificationPriority::High,
                "about a session".to_string(),
                Some(id),
            );
        }
        assert_eq!(
            crate::app::attention::attention_session_ids(&app),
            [ids[1]],
            "the held session, once; a notice adds none"
        );

        press(&mut app, "]a").await;
        assert_eq!(selected_title(&mut app), "bbb");
        press(&mut app, "]a").await;
        assert_eq!(
            selected_title(&mut app),
            "bbb",
            "the only one: the key does not stop at the failed row"
        );
        press(&mut app, "[a").await;
        assert_eq!(selected_title(&mut app), "bbb");

        // A Health answer that no longer names it.
        health_names(&mut app, &[]).await;
        assert_eq!(
            crate::app::attention::attention_session_ids(&app),
            Vec::<Uuid>::new(),
            "the list is free of the session the daemon no longer holds"
        );
        press(&mut app, "]a").await;
        assert_eq!(
            selected_title(&mut app),
            "bbb",
            "with no session left the key leaves the selection where it is"
        );
    }

    /// A session of `kind` named `title`, last changed `days_old` days ago.
    fn aged_session(
        title: &str,
        kind: rsi_common::types::SessionKind,
        status: SessionStatus,
        days_old: i64,
    ) -> rsi_common::types::Session {
        let mut session = crate::app::app_test_helpers::baseline_session(Uuid::new_v4(), kind);
        session.title = Some(title.to_string());
        session.status = status;
        session.updated_at = chrono::Utc::now() - chrono::Duration::days(days_old);
        session
    }

    /// The whole session browser at 240 columns: the list with its sections,
    /// the inspector of the selected row and the activity strip.
    struct Browser {
        screen: Vec<String>,
        body: Vec<String>,
    }

    fn browser(app: &mut App) -> Browser {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let _pinned = crate::ui::theme::pin_theme_state();
        let pane = app.focused_pane().expect("list pane").clone();
        let mut terminal = Terminal::new(TestBackend::new(240, 40)).expect("terminal");
        terminal
            .draw(|frame| {
                crate::ui::session::render_session_list(
                    frame,
                    frame.area(),
                    &pane,
                    true,
                    app,
                    crate::ui::session::SessionListSurface::Full,
                    None,
                );
            })
            .expect("render list");
        let buffer = terminal.backend().buffer().clone();
        let row = |y: u16, columns: std::ops::Range<u16>| -> String {
            columns.map(|x| buffer[(x, y)].symbol()).collect()
        };
        let body = app.session_list_render.cards_area.expect("list body");
        let browser = Browser {
            screen: (0..40).map(|y| row(y, 0..240)).collect(),
            body: (body.y..body.y + body.height)
                .map(|y| row(y, body.x..body.x + body.width))
                .collect(),
        };
        // Shown by the test harness only when an assertion fails.
        println!("{}", browser.screen.join("\n"));
        browser
    }

    /// The list's sections as drawn: each heading with its count, and under
    /// it the titles of `titles` that its rows name, by name.
    fn sections(browser: &Browser, titles: &[&'static str]) -> Vec<(String, Vec<&'static str>)> {
        const HEADINGS: [&str; 4] = ["! NEEDS YOU", "● IN FLIGHT", "✓ RECENT", "· QUIET"];
        let mut drawn: Vec<(String, Vec<&'static str>)> = Vec::new();
        for row in &browser.body {
            let text = row.trim();
            if HEADINGS.iter().any(|heading| text.starts_with(heading)) {
                let heading = text.split('─').next().unwrap_or(text).trim_end();
                drawn.push((heading.to_string(), Vec::new()));
                continue;
            }
            let Some(title) = titles.iter().find(|title| text.contains(**title)) else {
                continue;
            };
            let section = drawn
                .last_mut()
                .unwrap_or_else(|| panic!("{title} stands under a heading:\n{}", row));
            section.1.push(*title);
        }
        for section in &mut drawn {
            section.1.sort_unstable();
        }
        drawn
    }

    /// Some screen row shows `counts`: the five of the activity strip's FLOW
    /// (`✓`), or the three of a container's inspector (`Σ`).
    #[track_caller]
    fn assert_shows(browser: &Browser, counts: &str) {
        assert!(
            browser.screen.iter().any(|row| row.contains(counts)),
            "`{counts}` is on the screen:\n{}",
            browser.screen.join("\n")
        );
    }

    #[tokio::test]
    async fn a_held_session_ten_days_old_is_under_needs_you_and_counted_while_health_names_it() {
        use rsi_common::types::SessionKind::Standard;
        const TITLES: [&str; 4] = ["asks-now", "runs-now", "old-finished", "old-other"];
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        let held = aged_session("old-finished", Standard, SessionStatus::Completed, 10);
        let held_id = held.id;
        app.update_sessions(vec![
            aged_session("asks-now", Standard, SessionStatus::WaitingApproval, 0),
            aged_session("runs-now", Standard, SessionStatus::Running, 0),
            held,
            aged_session("old-other", Standard, SessionStatus::Completed, 12),
        ]);
        let quiet = |app: &mut App| {
            let drawn = browser(app);
            assert_eq!(
                sections(&drawn, &TITLES),
                [
                    ("! NEEDS YOU  1".to_string(), vec!["asks-now"]),
                    ("● IN FLIGHT  1".to_string(), vec!["runs-now"]),
                    ("· QUIET  2".to_string(), vec!["old-finished", "old-other"]),
                ]
            );
            assert_shows(&drawn, "! 1   ● 1   ✓ 0   · 2   × 0");
        };
        quiet(&mut app);

        // Health names the finished session: it moves at that read, with no
        // event about the session itself.
        let generation = app.card_generation;
        health_names(&mut app, &[held_id]).await;
        assert_eq!(app.card_generation, generation, "no card changed");
        let drawn = browser(&mut app);
        assert_eq!(
            sections(&drawn, &TITLES),
            [
                (
                    "! NEEDS YOU  2".to_string(),
                    vec!["asks-now", "old-finished"]
                ),
                ("● IN FLIGHT  1".to_string(), vec!["runs-now"]),
                ("· QUIET  1".to_string(), vec!["old-other"]),
            ]
        );
        assert_shows(&drawn, "! 2   ● 1   ✓ 0   · 1   × 0");
        let held_row = drawn
            .body
            .iter()
            .find(|row| row.contains("old-finished"))
            .expect("the held row");
        assert!(held_row.contains("interrupt to recover"), "{held_row}");

        // A Health answer with another reason for the same session moves nothing.
        let order = app.filtered_session_order.clone();
        health_read(
            &mut app,
            health_naming(Some(
                json!([{"session_id": held_id, "reason": "another reason"}]),
            )),
        )
        .await;
        assert_eq!(app.filtered_session_order, order);
        assert_eq!(
            app.startup_preserved_sessions
                .get(&held_id)
                .map(String::as_str),
            Some("another reason")
        );

        // Health names none: the session is back where its age puts it.
        health_names(&mut app, &[]).await;
        quiet(&mut app);
    }

    #[tokio::test]
    async fn a_held_child_raises_its_parents_count_and_brings_the_parent_under_needs_you() {
        use rsi_common::types::SessionKind::{Epic, Standard};
        const TITLES: [&str; 2] = ["old-epic", "old-other"];
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        let epic = aged_session("old-epic", Epic, SessionStatus::Completed, 30);
        let epic_id = epic.id;
        let mut child = aged_session("held-child", Standard, SessionStatus::Completed, 12);
        child.parent_id = Some(epic_id);
        let child_id = child.id;
        app.update_sessions(vec![
            epic,
            child,
            aged_session("old-other", Standard, SessionStatus::Completed, 12),
        ]);
        // The Epic's row is the selected one, so the inspector is the Epic's.
        let epic_row = app
            .filtered_session_order
            .iter()
            .position(|id| *id == epic_id)
            .expect("the Epic is listed");
        if let Some(crate::types::Pane::SessionList {
            selected_index,
            selected_session,
            ..
        }) = app.focused_pane_mut()
        {
            *selected_index = epic_row;
            *selected_session = Some(epic_id);
        }

        let drawn = browser(&mut app);
        assert_eq!(
            sections(&drawn, &TITLES),
            [("· QUIET  2".to_string(), vec!["old-epic", "old-other"])]
        );
        assert_shows(&drawn, "! 0   ● 0   Σ 1");
        assert_shows(&drawn, "! 0   ● 0   ✓ 0   · 2   × 0");

        health_names(&mut app, &[child_id]).await;
        assert_eq!(
            app.selected_session_id(),
            Some(epic_id),
            "the selection stays"
        );
        let drawn = browser(&mut app);
        assert_eq!(
            sections(&drawn, &TITLES),
            [
                ("! NEEDS YOU  1".to_string(), vec!["old-epic"]),
                ("· QUIET  1".to_string(), vec!["old-other"]),
            ]
        );
        assert_shows(&drawn, "! 1   ● 0   Σ 1");
        assert_shows(&drawn, "! 1   ● 0   ✓ 0   · 1   × 0");
        assert!(
            drawn.screen.iter().any(|row| row.contains("held-child")),
            "the inspector names the child that waits"
        );

        health_names(&mut app, &[]).await;
        let drawn = browser(&mut app);
        assert_eq!(
            sections(&drawn, &TITLES),
            [("· QUIET  2".to_string(), vec!["old-epic", "old-other"])]
        );
        assert_shows(&drawn, "! 0   ● 0   Σ 1");
    }

    #[tokio::test]
    async fn a_held_manager_stays_under_managers_and_search_and_labels_keep_their_order() {
        use crate::app::manager_roster::ManagerRosterEntry;
        use rsi_common::types::SessionKind::Standard;
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.settings.sort_order = crate::app::SortOrder::StalestFirst;
        let manager = aged_session("the-manager", Standard, SessionStatus::Completed, 12);
        let manager_id = manager.id;
        let held = aged_session("old-finished", Standard, SessionStatus::Completed, 12);
        let held_id = held.id;
        app.update_sessions(vec![
            manager,
            aged_session("asks-now", Standard, SessionStatus::WaitingApproval, 0),
            aged_session("old-first", Standard, SessionStatus::Completed, 20),
            held,
        ]);
        app.manager_roster.by_project.insert(
            Uuid::new_v4(),
            ManagerRosterEntry {
                session_id: manager_id,
            },
        );
        app.recalculate_filtered_order();
        let titles_in_order = |app: &App| -> Vec<String> {
            app.filtered_session_order
                .iter()
                .map(|id| app.sessions[id].session.title.clone().unwrap_or_default())
                .collect()
        };
        assert_eq!(
            titles_in_order(&app),
            ["the-manager", "asks-now", "old-first", "old-finished"]
        );

        health_names(&mut app, &[manager_id, held_id]).await;
        assert_eq!(
            titles_in_order(&app),
            ["the-manager", "old-finished", "asks-now", "old-first"],
            "the manager leads as before; under NEEDS YOU the stalest is first, as in each section"
        );
        let drawn = browser(&mut app);
        let manager_heading = drawn
            .body
            .iter()
            .position(|row| row.contains("MANAGERS 1"))
            .unwrap_or_else(|| panic!("the MANAGERS section:\n{}", drawn.body.join("\n")));
        assert!(
            drawn.body[manager_heading + 1].contains("the-manager"),
            "{}",
            drawn.body.join("\n")
        );
        assert_eq!(
            sections(&drawn, &["asks-now", "old-finished", "old-first"]),
            [
                (
                    "! NEEDS YOU  2".to_string(),
                    vec!["asks-now", "old-finished"]
                ),
                ("· QUIET  1".to_string(), vec!["old-first"]),
            ]
        );

        // By label the list keeps the order of the labels, held or not.
        health_names(&mut app, &[]).await;
        app.settings.sort_order = crate::app::SortOrder::ByLabel;
        app.sort_sessions(false);
        let by_label = titles_in_order(&app);
        health_names(&mut app, &[held_id]).await;
        assert_eq!(titles_in_order(&app), by_label);

        // A search lists its results in the order of the list, held or not.
        health_names(&mut app, &[]).await;
        app.settings.sort_order = crate::app::SortOrder::StalestFirst;
        app.sort_sessions(false);
        app.search_target = crate::types::SearchTarget::SessionList;
        app.search_query = "old".to_string();
        app.recalculate_filtered_order();
        let found = titles_in_order(&app);
        assert_eq!(found, ["old-first", "old-finished"]);
        health_names(&mut app, &[held_id]).await;
        assert_eq!(titles_in_order(&app), found);
    }

    /// The sessions of the attention keys' test, by title, in the order of
    /// the session list.
    type Titled = Vec<(&'static str, Uuid)>;

    fn id_of(titled: &Titled, title: &str) -> Uuid {
        titled
            .iter()
            .find(|(known, _)| *known == title)
            .map(|(_, id)| *id)
            .unwrap_or_else(|| panic!("{title} is one of the test's sessions"))
    }

    fn titles_of(titled: &Titled, ids: &[Uuid]) -> Vec<&'static str> {
        ids.iter()
            .map(|id| {
                titled
                    .iter()
                    .find(|(_, known)| known == id)
                    .map(|(title, _)| *title)
                    .unwrap_or_else(|| panic!("{id} is one of the test's sessions"))
            })
            .collect()
    }

    /// Put the list's selection on the row of `id`.
    fn select_row(app: &mut App, id: Uuid) {
        let row = app
            .filtered_session_order
            .iter()
            .position(|shown| *shown == id)
            .expect("the session has a row");
        let Some(crate::types::Pane::SessionList {
            selected_index,
            selected_session,
            ..
        }) = app.focused_pane_mut()
        else {
            panic!("the focused pane is the list");
        };
        *selected_index = row;
        *selected_session = Some(id);
    }

    /// One session of each kind the predicate tells apart, in this order in
    /// the session list: one with a pending question, a failed one, one that
    /// waits for approval, one that only a High notice names, a completed one
    /// the daemon holds for recovery, and a collapsed Epic with
    /// `asking_children` children that wait for approval. Health has named
    /// the held one and the notice is raised.
    async fn every_kind_of_session(asking_children: usize) -> (App, Titled) {
        use rsi_common::types::SessionKind::{Epic, Standard};
        let mut asks = aged_session("asks-question", Standard, SessionStatus::Running, 0);
        asks.pending_question = Some(rsi_common::types::PendingQuestion {
            questions: Vec::new(),
        });
        let failed = aged_session("failed-old", Standard, SessionStatus::Failed, 20);
        let approval = aged_session("asks-approval", Standard, SessionStatus::WaitingApproval, 0);
        let noticed = aged_session("noticed-only", Standard, SessionStatus::Completed, 12);
        let held = aged_session("held-finished", Standard, SessionStatus::Completed, 12);
        let epic = aged_session("the-epic", Epic, SessionStatus::Completed, 30);
        let mut sessions = vec![asks, failed, approval, noticed, held, epic];
        let mut titled: Titled = [
            "asks-question",
            "failed-old",
            "asks-approval",
            "noticed-only",
            "held-finished",
            "the-epic",
        ]
        .into_iter()
        .zip(sessions.iter().map(|session| session.id))
        .collect();
        let epic_id = id_of(&titled, "the-epic");
        for title in ["asks-inside", "asks-inside-too"]
            .into_iter()
            .take(asking_children)
        {
            let mut child = aged_session(title, Standard, SessionStatus::WaitingApproval, 0);
            child.parent_id = Some(epic_id);
            titled.push((title, child.id));
            sessions.push(child);
        }

        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.update_sessions(sessions);
        app.session_order = titled.iter().map(|(_, id)| *id).collect();
        app.recalculate_filtered_order();
        health_names(&mut app, &[id_of(&titled, "held-finished")]).await;
        app.push_notification(
            crate::types::NotificationKind::Info,
            crate::types::NotificationPriority::High,
            "about the noticed session".to_string(),
            Some(id_of(&titled, "noticed-only")),
        );
        (app, titled)
    }

    /// The whole screen at 100x30 after one full draw.
    fn whole_screen(app: &mut App) -> Vec<String> {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let (width, height) = (100u16, 30u16);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        terminal
            .draw(|frame| crate::ui::render(frame, app))
            .expect("draw");
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect())
            .collect()
    }

    /// What the focused pane shows: `row <title>` for the list, read from the
    /// row the navigator draws with the selection mark, which must be the
    /// session the selection names; `opened <title>` for a session's own
    /// view, whose title must be on the screen.
    fn shown_after_a_key(app: &mut App, titled: &Titled) -> String {
        let pane = app.focused_pane().expect("the focused pane").clone();
        if let crate::types::Pane::SessionDetail { session_id } = pane {
            let title = titles_of(titled, &[session_id])[0];
            let rows = whole_screen(app);
            assert!(
                rows.iter().any(|row| row.contains(title)),
                "the title of the opened session, {title}, is on the screen:\n{}",
                rows.join("\n")
            );
            return format!("opened {title}");
        }
        let navigator = navigator_cells(app, 120);
        let marked = navigator.cells[navigator.body.clone()]
            .iter()
            .find(|row| row.iter().any(|cell| cell == "▌"))
            .unwrap_or_else(|| panic!("one row is selected:\n{}", drawn(&navigator)))
            .concat();
        let (title, id) = titled
            .iter()
            .find(|(title, _)| marked.contains(title))
            .unwrap_or_else(|| panic!("the selected row names a session: {marked}"));
        assert_eq!(
            app.selected_session_id(),
            Some(*id),
            "the selection names the session of the marked row, {title}"
        );
        format!("row {title}")
    }

    async fn press_and_see(app: &mut App, keys: &str, titled: &Titled) -> String {
        press(app, keys).await;
        shown_after_a_key(app, titled)
    }

    #[tokio::test]
    async fn the_attention_keys_visit_the_sessions_that_need_the_operator_themselves_and_no_other()
    {
        const ROOTS: [&str; 6] = [
            "asks-question",
            "failed-old",
            "asks-approval",
            "noticed-only",
            "held-finished",
            "the-epic",
        ];
        let (mut app, titled) = every_kind_of_session(1).await;
        let targets = crate::app::attention::attention_session_ids(&app);
        assert_eq!(
            titles_of(&titled, &targets),
            [
                "asks-question",
                "asks-approval",
                "held-finished",
                "asks-inside"
            ],
            "the sessions that need the operator themselves, in the order of the session list"
        );

        // The sections, the strip and the Epic's own count say the same. Each
        // session under NEEDS YOU asks itself, and the Epic stands there for
        // its one child that asks, so the heading's number and the strip's
        // `!` number are the number of targets.
        select_row(&mut app, id_of(&titled, "the-epic"));
        let screen = browser(&mut app);
        assert_eq!(
            sections(&screen, &ROOTS),
            [
                (
                    format!("! NEEDS YOU  {}", targets.len()),
                    vec![
                        "asks-approval",
                        "asks-question",
                        "held-finished",
                        "the-epic"
                    ]
                ),
                ("✓ RECENT  1".to_string(), vec!["failed-old"]),
                ("· QUIET  1".to_string(), vec!["noticed-only"]),
            ]
        );
        assert_shows(
            &screen,
            &format!("! {}   ● 0   ✓ 1   · 1   × 1", targets.len()),
        );
        assert_shows(&screen, "! 1   ● 0   Σ 1");

        // The focus index, the keys' list and the row's glyph agree on each
        // session: the row has `!` exactly where the other two say so. The
        // failed session and the session of the High notice are no targets
        // and their rows have no `!`.
        let navigator = navigator_cells(&mut app, 120);
        for (title, needs_the_operator, cell) in [
            ("asks-question", true, "!"),
            ("asks-approval", true, "!"),
            ("held-finished", true, "!"),
            ("failed-old", false, " "),
            ("noticed-only", false, " "),
        ] {
            let id = id_of(&titled, title);
            let held = app.startup_preserved_sessions.contains_key(&id);
            assert_eq!(
                crate::types::session_needs_operator(&app.sessions[&id].session, held),
                needs_the_operator,
                "{title}: the one function"
            );
            assert_eq!(
                app.session_list_render.focus_index[&id].attention_count,
                usize::from(needs_the_operator),
                "{title}: the focus index"
            );
            assert_eq!(
                targets.contains(&id),
                needs_the_operator,
                "{title}: the keys' list"
            );
            assert_eq!(attention_cell(&navigator, title), cell, "{title}: its row");
        }
        let epic = id_of(&titled, "the-epic");
        assert_eq!(
            app.session_list_render.focus_index[&epic].attention_count, 1,
            "the Epic counts its child"
        );
        assert!(
            !targets.contains(&epic),
            "and is no target itself: its child is"
        );

        // The notice about the session that is no target is in the top bar.
        select_row(&mut app, id_of(&titled, "failed-old"));
        let rows = whole_screen(&mut app);
        assert!(
            rows[0].contains("about the noticed session"),
            "the High notice is in the top bar: {:?}",
            rows[0]
        );

        // `]a` goes round the four and stops at no other row.
        assert_eq!(shown_after_a_key(&mut app, &titled), "row failed-old");
        let mut visited = Vec::new();
        for _ in 0..5 {
            visited.push(press_and_see(&mut app, "]a", &titled).await);
        }
        assert_eq!(
            visited,
            [
                "row asks-question",
                "row asks-approval",
                "row held-finished",
                "opened asks-inside",
                "opened asks-question",
            ]
        );
        assert_eq!(
            press_and_see(&mut app, "[a", &titled).await,
            "opened asks-inside",
            "before the first one comes the last"
        );

        // `Space 1` to `Space 4` open the same four in the same order, and
        // `Space 5` has no session to open.
        for (digit, title) in [
            "asks-question",
            "asks-approval",
            "held-finished",
            "asks-inside",
        ]
        .into_iter()
        .enumerate()
        {
            let (mut app, titled) = every_kind_of_session(1).await;
            select_row(&mut app, id_of(&titled, "failed-old"));
            assert_eq!(
                press_and_see(&mut app, &format!(" {}", digit + 1), &titled).await,
                format!("opened {title}")
            );
        }
        let (mut app, titled) = every_kind_of_session(1).await;
        select_row(&mut app, id_of(&titled, "failed-old"));
        assert_eq!(
            press_and_see(&mut app, " 5", &titled).await,
            "row failed-old"
        );
    }

    #[tokio::test]
    async fn an_epic_is_one_row_under_needs_you_for_two_children_that_are_two_targets() {
        const ROOTS: [&str; 6] = [
            "asks-question",
            "failed-old",
            "asks-approval",
            "noticed-only",
            "held-finished",
            "the-epic",
        ];
        let (mut app, titled) = every_kind_of_session(2).await;
        let targets = crate::app::attention::attention_session_ids(&app);
        assert_eq!(
            titles_of(&titled, &targets),
            [
                "asks-question",
                "asks-approval",
                "held-finished",
                "asks-inside",
                "asks-inside-too"
            ]
        );

        // The heading and the strip count rows: the Epic is one row. Its own
        // count, in the inspector, is the number of its children that ask.
        // The targets are the three sessions under NEEDS YOU that ask
        // themselves and the two the Epic counts.
        select_row(&mut app, id_of(&titled, "the-epic"));
        let screen = browser(&mut app);
        assert_eq!(
            sections(&screen, &ROOTS)[0],
            (
                "! NEEDS YOU  4".to_string(),
                vec![
                    "asks-approval",
                    "asks-question",
                    "held-finished",
                    "the-epic"
                ]
            )
        );
        assert_shows(&screen, "! 4   ● 0   ✓ 1   · 1   × 1");
        assert_shows(&screen, "! 2   ● 0   Σ 2");
        assert_eq!(targets.len(), 3 + 2);
    }

    /// The titles of `titled` that the navigator lists, in the order of its
    /// rows.
    fn listed_titles(app: &mut App, titled: &Titled) -> Vec<&'static str> {
        let navigator = navigator_cells(app, 120);
        navigator.cells[navigator.body.clone()]
            .iter()
            .filter_map(|row| {
                let text = row.concat();
                titled
                    .iter()
                    .find(|(title, _)| text.contains(title))
                    .map(|(title, _)| *title)
            })
            .collect()
    }

    #[tokio::test]
    async fn an_archived_or_a_deleted_session_is_no_target_of_the_attention_keys() {
        use rsi_common::types::SessionKind::Standard;
        let sessions = vec![
            aged_session("asks-first", Standard, SessionStatus::WaitingApproval, 0),
            aged_session("held-then-archived", Standard, SessionStatus::Completed, 0),
            aged_session(
                "asks-then-deleted",
                Standard,
                SessionStatus::WaitingApproval,
                0,
            ),
        ];
        let titled: Titled = ["asks-first", "held-then-archived", "asks-then-deleted"]
            .into_iter()
            .zip(sessions.iter().map(|session| session.id))
            .collect();
        let (first, held, deleted) = (titled[0].1, titled[1].1, titled[2].1);
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.update_sessions(sessions);
        app.session_order = vec![first, held, deleted];
        app.recalculate_filtered_order();
        health_names(&mut app, &[held]).await;
        assert_eq!(
            crate::app::attention::attention_session_ids(&app),
            [first, held, deleted]
        );
        let mut all = listed_titles(&mut app, &titled);
        all.sort_unstable();
        assert_eq!(
            all,
            ["asks-first", "asks-then-deleted", "held-then-archived"]
        );

        // The daemon archives the held session. Health is not read again:
        // its last answer still names the session.
        let event = |event_type: &str, session_id: Uuid| rsi_common::rpc::BusEvent {
            event_type: event_type.to_string(),
            timestamp: chrono::Utc::now(),
            data: json!({ "session_id": session_id }),
        };
        assert!(app.apply_push_event(event("session_archived", held)));
        assert!(app.startup_preserved_sessions.contains_key(&held));
        assert_eq!(
            crate::app::attention::attention_session_ids(&app),
            [first, deleted],
            "an archived session is in neither the session map nor the order the keys walk"
        );
        assert_eq!(
            listed_titles(&mut app, &titled),
            ["asks-first", "asks-then-deleted"]
        );

        assert!(app.apply_push_event(event("session_deleted", deleted)));
        assert_eq!(
            crate::app::attention::attention_session_ids(&app),
            [first],
            "a deleted session likewise"
        );
        assert_eq!(listed_titles(&mut app, &titled), ["asks-first"]);

        select_row(&mut app, first);
        assert_eq!(
            press_and_see(&mut app, "]a", &titled).await,
            "row asks-first"
        );
        assert_eq!(
            press_and_see(&mut app, "[a", &titled).await,
            "row asks-first"
        );
    }

    /// The old harness's daemon sent `session_retrying` when it armed a retry
    /// of a failed session. The seed's daemon never retries, and the terminal
    /// does nothing with the push: no notice, no change to the session or to
    /// its row, and no redraw asked.
    #[test]
    fn a_session_retrying_push_changes_nothing() {
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        let id = app.filtered_session_order[0];
        let state = app.sessions.get_mut(&id).expect("the listed session");
        state.session.status = SessionStatus::Failed;
        // Far from every boundary of the row's age and heat, so that two rows
        // taken a moment apart are equal.
        let then = chrono::Utc::now() - chrono::Duration::hours(252);
        state.session.created_at = then;
        state.session.updated_at = then;
        let row = |app: &App| crate::types::row::compute_session_row(app, id, &app.settings);
        let record =
            |app: &App| serde_json::to_value(&app.sessions[&id].session).expect("session record");
        let notices = |app: &App| {
            app.notifications
                .iter()
                .map(|notice| notice.message.clone())
                .collect::<Vec<_>>()
        };
        let (row_before, record_before) = (row(&app), record(&app));
        assert_eq!(row_before.attention_glyph, "");
        assert_eq!(notices(&app), Vec::<String>::new());

        let push = |event_type: &str, data: Value| rsi_common::rpc::BusEvent {
            event_type: event_type.to_string(),
            timestamp: chrono::Utc::now(),
            data,
        };
        // The whole payload of the old daemon's push.
        let redraw = app.apply_push_event(push(
            "session_retrying",
            json!({
                "session_id": id,
                "attempt": 2,
                "max_retries": 3,
                "backoff_ms": 30_000,
                "reason": "provider_error",
            }),
        ));
        assert!(!redraw, "the push asks for no redraw");
        assert_eq!(notices(&app), Vec::<String>::new());
        assert_eq!(record(&app), record_before);
        assert_eq!(record_before["retry_attempt"], Value::Null);
        assert_eq!(record_before["max_retries"], Value::Null);
        assert_eq!(row(&app), row_before);

        // The same session does take a push the terminal knows: the stall.
        let redraw = app.apply_push_event(push(
            "session_stalled",
            json!({"session_id": id, "idle_secs": 300}),
        ));
        assert!(redraw);
        assert_eq!(notices(&app).len(), 1);
        assert!(
            notices(&app)[0].ends_with(": stalled (5m idle)"),
            "{:?}",
            notices(&app)
        );
        assert_eq!(row(&app).attention_glyph, "⧗");
    }
}
