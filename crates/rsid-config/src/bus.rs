use rsi_common::provider_capabilities::ResolvedContextBudget;
use rsi_common::types::{
    ContextUsageConfidence, ConversationEvent, GraphExecutionUpdate, PendingQuestion, Session,
    SessionKind, SessionStatus,
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;
use tokio::sync::broadcast;
use uuid::Uuid;

/// One bus per database file (a daemon has one; a test may route several).
static BOARD_ROUTES: Mutex<Vec<(String, Arc<EventBus>)>> = Mutex::new(Vec::new());

/// Event type constant for graph execution events.
pub const GRAPH_EXECUTION_EVENT: &str = "graph_execution";

/// Event type constant for cursor-bearing durable agent message-state events.
pub const AGENT_MESSAGE_STATE_EVENT: &str = "agent_message_state";

pub use rsi_common::issue_workspace::ISSUE_BOARD_CHANGED_EVENT;

/// How long [`EventBus::notify_issue_board_changed`] holds a project's event
/// back to fold a burst of writes into one.
pub const ISSUE_BOARD_COALESCE_MS: u64 = 150;

/// Daemon-internal typed event enum.
/// Converted to BusEvent for external transmission.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum DaemonEvent {
    SessionCreated {
        session: Session,
    },
    SessionQuestionRaised {
        session_id: Uuid,
        question: PendingQuestion,
    },
    /// An exact durable harness-manager notice was queued for its bound watch.
    ManagerNoticeQueued {
        job_id: Uuid,
    },
    SessionStatusChanged {
        session_id: Uuid,
        old_status: SessionStatus,
        new_status: SessionStatus,
    },
    ConversationEvent {
        session_id: Uuid,
        event: ConversationEvent,
    },
    GraphExecution {
        update: GraphExecutionUpdate,
    },
    /// System-level event (errors, info) not tied to a session
    SystemMessage {
        level: String,
        message: String,
    },
    /// A session was deleted from the store
    SessionDeleted {
        session_id: Uuid,
    },
    /// A session was archived (soft-deleted)
    SessionArchived {
        session_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        projection_id: Option<Uuid>,
    },
    /// A session was unarchived (restored to Completed)
    SessionUnarchived {
        session_id: Uuid,
    },
    /// Session metadata changed (pin, model, project assignment).
    SessionMetadataChanged {
        session_id: Uuid,
        model: Option<String>,
        pinned_at: Option<Option<String>>,
        project_id: Option<Option<Uuid>>,
        parent_id: Option<Option<Uuid>>,
        lead_session_id: Option<Option<Uuid>>,
        testing_needed_at: Option<Option<String>>,
        rotation_disabled_at: Option<Option<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resolved_context_budget: Option<ResolvedContextBudget>,
    },
    /// Memory index was updated after a sync operation.
    MemoryIndexUpdated {
        file_count: usize,
        chunk_count: usize,
    },
    /// A failed session is about to retry after a backoff delay.
    SessionRetrying {
        session_id: Uuid,
        attempt: u8,
        max_retries: u8,
        backoff_ms: u64,
        reason: String,
    },
    /// A transiently failed child will be resumed automatically (#1015), or
    /// its heal budget is exhausted (`not_before` is `None`). Sent to the
    /// child's parent when no manager inbox notice covers the session.
    SessionHealScheduled {
        session_id: Uuid,
        owner_session_id: Option<Uuid>,
        attempt: u32,
        max_attempts: u32,
        not_before: Option<String>,
        reason: String,
    },
    /// Real-time context usage update from the streaming hot path.
    ContextUsageUpdated {
        session_id: Uuid,
        /// Context fill percentage (0.0–100.0).
        pct: f64,
        /// Total input tokens accumulated so far (API-reported).
        input_tokens: u64,
        /// Total output tokens accumulated so far (API-reported).
        output_tokens: u64,
        /// Daemon-counted token total (input + output) from raw content.
        daemon_total: u64,
        /// Confidence level of this measurement.
        confidence: ContextUsageConfidence,
        /// Context window size used for percentage calculation.
        context_window: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resolved_context_budget: Option<ResolvedContextBudget>,
    },
    /// Account-level plan-window utilization changed (V99, P1-B).
    ///
    /// This is the LIVE path for rate-limit visibility, and it is the primary
    /// one: provider availability is refreshed at connect time only, so without
    /// a push event the TUI would never see utilization move during a session.
    /// The snapshot is account-scoped, not session-scoped — every concurrent
    /// session reports the same windows.
    ProviderRateLimitUpdated {
        snapshot: rsi_common::rpc::ProviderRateLimitSnapshot,
    },
    /// A session has been idle beyond the stall threshold.
    SessionStalled {
        session_id: Uuid,
        status: SessionStatus,
        /// Seconds since last event.
        idle_secs: u64,
    },
    /// The stall classifier emitted a verdict for an idle session. Always
    /// telemetry; nudge dispatch is a separate code path on the daemon
    /// side. The TUI renders this as an ambient notification.
    SessionClassified {
        session_id: Uuid,
        verdict: crate::store_support::event_types::Verdict,
        confidence: f64,
        /// Idle duration at classification time (seconds).
        idle_secs: u64,
        /// `"notify_only"` or `"continue"` — kept as a string for forward
        /// compatibility with future `NudgeAction` variants.
        action_taken: String,
    },
    /// A background queue task was completed.
    QueueTaskCompleted {
        work_unit_key: String,
        task_type: String,
        item_count: usize,
    },
    /// A background queue task failed after retries.
    QueueTaskFailed {
        work_unit_key: String,
        task_type: String,
        error: String,
        attempts: i32,
    },
    /// A new session summary was generated.
    SessionSummaryUpdated {
        session_id: Uuid,
        kind: rsi_common::types::SummaryKind,
        /// The summary content (short summary used for session list display).
        content: String,
    },
    /// Observations were extracted from a completed session.
    ObservationsExtracted {
        session_id: Uuid,
        count: usize,
    },
    /// A session was transitioned by the reconciliation loop.
    SessionReconciled {
        session_id: Uuid,
        old_status: SessionStatus,
        new_status: SessionStatus,
        reason: crate::store_support::event_types::ReconciliationReason,
    },
    /// A dream consolidation cycle has started.
    DreamStarted,
    /// A dream consolidation cycle has completed.
    DreamCompleted {
        observations_extracted: usize,
        deductions_created: usize,
        patterns_identified: usize,
    },
    /// A scheduled job fired and launched a session.
    ScheduledJobFired {
        job_id: uuid::Uuid,
        job_name: String,
        session_id: uuid::Uuid,
    },
    ScheduledResumeFailed {
        job_id: Uuid,
        session_id: Uuid,
        manager_session_id: Option<Uuid>,
        error_class: String,
    },
    ConsultWakeDue,
    /// Streaming token delta from an in-flight CompilePrompt request.
    CompilePromptChunk {
        request_id: Uuid,
        delta: String,
    },
    /// CompilePrompt succeeded — full result.
    CompilePromptCompleted {
        request_id: Uuid,
        result: rsi_common::prompt_compile::CompileResult,
    },
    /// CompilePrompt failed or was superseded.
    CompilePromptFailed {
        request_id: Uuid,
        error: String,
    },
    /// A sandbox orphan was detected and cleaned up. `session_id` is `None`
    /// when the on-disk sandbox dir has no corresponding DB row (pure disk
    /// orphan); `Some(uuid)` when a DB row still carried `Live` state but its
    /// owning session had reached a terminal status when the sweep ran.
    SandboxOrphanCleaned {
        session_id: Option<Uuid>,
        sandbox_root: std::path::PathBuf,
    },
    /// An Epic-lead session emitted a `<docregblock>/spawn_child …</docregblock>`
    /// directive that successfully passed validation and the daemon launched a
    /// new child session under that Epic.
    ChildSpawned {
        parent_epic_id: Uuid,
        child_id: Uuid,
        kind: SessionKind,
    },
    /// An agent registered a new project through `AgentCreateProject`
    /// (#1626). Published for agent creates only: the operator's
    /// `CreateProject` publishes nothing, so a subscriber can tell an agent
    /// acting on the operator's behalf from the operator's own action.
    ProjectCreated {
        project_id: Uuid,
        name: String,
        /// Always `"agent"`; names who created the project.
        source: String,
        /// The creating agent session (the token-resolved caller).
        created_by_session_id: Uuid,
    },
    /// A lead session emitted a `/halt` directive (or other workflow directive)
    /// inside a `<docregblock>` block. The loop executor subscribes to this
    /// event to implement `UntilCondition::LeadHalt`.
    HaltDirective {
        session_id: Uuid,
        /// The directive name, e.g. `"/halt"`.
        directive: String,
    },
    /// A duplicate provider spawn for `session_id` was suppressed: a racing
    /// resume/continue/handoff-resume blocked on the per-session single-flight
    /// lock and adopted the already-live child instead of spawning a twin.
    /// One cursor-bearing durable agent message-state fact (P2-03).
    ///
    /// Published ONLY after the owning Store transaction commits, so a
    /// subscriber can never observe a state the database would not confirm.
    /// The envelope deliberately carries no message payload — progress and
    /// state events never expose message bodies.
    AgentMessageState {
        event: rsi_common::agent_coordination::AgentMessageStateEventV1,
    },
    SessionSpawnDeduped {
        session_id: Uuid,
        /// Which spawn entry point suppressed the duplicate, e.g.
        /// "continue_session" or "resume_for_handoff_write".
        source: String,
    },
    ModelInvocationAdmitted {
        invocation_id: Uuid,
        purpose: rsi_common::model_control::ModelInvocationPurpose,
        session_id: Option<Uuid>,
    },
    ModelInvocationDenied {
        invocation_id: Uuid,
        purpose: rsi_common::model_control::ModelInvocationPurpose,
        reason: String,
        session_id: Option<Uuid>,
    },
    ModelBudgetNearLimit {
        invocation_id: Uuid,
        metric: String,
        remaining: i64,
        limit: i64,
        scope_kind: rsi_common::model_control::BudgetScopeKind,
        scope_id: Option<String>,
    },
    ModelControlModeChanged {
        previous_mode: rsi_common::model_control::ModelControlMode,
        current_mode: rsi_common::model_control::ModelControlMode,
        updated_at: String,
    },
    ModelControlCircuitChanged {
        mode: rsi_common::model_control::ModelControlMode,
        scope_kind: rsi_common::model_control::BudgetScopeKind,
        scope_id: Option<String>,
        state: String,
        reason: String,
        error_class: Option<String>,
        source: String,
        updated_at: String,
    },
    ModelInvocationCancellationRequested {
        invocation_id: Uuid,
        session_id: Option<Uuid>,
        reason: String,
        mechanism: String,
    },
    ModelInvocationCancellationSkipped {
        invocation_id: Uuid,
        session_id: Option<Uuid>,
        reason: String,
    },
    ModelInvocationCancelled {
        invocation_id: Uuid,
        session_id: Option<Uuid>,
        reason: String,
    },
    ModelInvocationCompleted {
        invocation_id: Uuid,
        error_class: Option<String>,
    },
    /// Something that can move a card on a project's Issue board changed: an
    /// Issue's content, status, rank or stage, an agent job's state, or a
    /// rolling-queue entry's state (#6311). Coalesced per project by
    /// [`EventBus::notify_issue_board_changed`]; a subscriber re-reads
    /// `GetIssueBoard` for `project_id` and treats the event as a hint, never as
    /// a description of the change.
    IssueBoardChanged {
        project_id: Uuid,
    },
    /// #9693: A goal-tree leaf that previously passed now fails.
    GoalTreeLeafRegressed {
        event_id: Uuid,
        project_id: Uuid,
        leaf_id: String,
        leaf_intent: String,
        previous_commit: Option<String>,
        commit: String,
        failed_checks: Vec<String>,
        issue: Option<u64>,
        occurred_at: chrono::DateTime<chrono::Utc>,
    },
}

impl DaemonEvent {
    /// The bus event type string of this variant: a closed set of static names,
    /// so it is safe as a bounded metrics key (no payload, no session identity).
    pub fn kind(&self) -> &'static str {
        match self {
            DaemonEvent::SessionCreated { .. } => "session_created",
            DaemonEvent::SessionQuestionRaised { .. } => "session_question_raised",
            DaemonEvent::ManagerNoticeQueued { .. } => "manager_notice_queued",
            DaemonEvent::SessionStatusChanged { .. } => "session_status_changed",
            DaemonEvent::ConversationEvent { .. } => "conversation_event",
            DaemonEvent::GraphExecution { .. } => GRAPH_EXECUTION_EVENT,
            DaemonEvent::AgentMessageState { .. } => AGENT_MESSAGE_STATE_EVENT,
            DaemonEvent::SystemMessage { .. } => "system_message",
            DaemonEvent::SessionDeleted { .. } => "session_deleted",
            DaemonEvent::SessionArchived { .. } => "session_archived",
            DaemonEvent::SessionUnarchived { .. } => "session_unarchived",
            DaemonEvent::SessionMetadataChanged { .. } => "session_metadata_changed",
            DaemonEvent::MemoryIndexUpdated { .. } => "memory_index_updated",
            DaemonEvent::SessionRetrying { .. } => "session_retrying",
            DaemonEvent::SessionHealScheduled { .. } => "session_heal_scheduled",
            DaemonEvent::ContextUsageUpdated { .. } => "context_usage_updated",
            DaemonEvent::ProviderRateLimitUpdated { .. } => "provider_rate_limit_updated",
            DaemonEvent::SessionStalled { .. } => "session_stalled",
            DaemonEvent::SessionClassified { .. } => "session_classified",
            DaemonEvent::QueueTaskCompleted { .. } => "queue_task_completed",
            DaemonEvent::QueueTaskFailed { .. } => "queue_task_failed",
            DaemonEvent::SessionSummaryUpdated { .. } => "session_summary_updated",
            DaemonEvent::ObservationsExtracted { .. } => "observations_extracted",
            DaemonEvent::SessionReconciled { .. } => "session_reconciled",
            DaemonEvent::DreamStarted => "dream_started",
            DaemonEvent::DreamCompleted { .. } => "dream_completed",
            DaemonEvent::ScheduledJobFired { .. } => "scheduled_job_fired",
            DaemonEvent::ScheduledResumeFailed { .. } => "scheduled_resume_failed",
            DaemonEvent::ConsultWakeDue => "consult_wake_due",
            DaemonEvent::CompilePromptChunk { .. } => "compile_prompt_chunk",
            DaemonEvent::CompilePromptCompleted { .. } => "compile_prompt_completed",
            DaemonEvent::CompilePromptFailed { .. } => "compile_prompt_failed",
            DaemonEvent::SandboxOrphanCleaned { .. } => "sandbox_orphan_cleaned",
            DaemonEvent::ChildSpawned { .. } => "child_spawned",
            DaemonEvent::ProjectCreated { .. } => "project_created",
            DaemonEvent::HaltDirective { .. } => "halt_directive",
            DaemonEvent::SessionSpawnDeduped { .. } => "session_spawn_deduped",
            DaemonEvent::ModelInvocationAdmitted { .. } => "model_invocation_admitted",
            DaemonEvent::ModelInvocationDenied { .. } => "model_invocation_denied",
            DaemonEvent::ModelBudgetNearLimit { .. } => "model_budget_near_limit",
            DaemonEvent::ModelControlModeChanged { .. } => "model_control_mode_changed",
            DaemonEvent::ModelControlCircuitChanged { .. } => "model_control_circuit_changed",
            DaemonEvent::ModelInvocationCancellationRequested { .. } => {
                "model_invocation_cancellation_requested"
            }
            DaemonEvent::ModelInvocationCancellationSkipped { .. } => {
                "model_invocation_cancellation_skipped"
            }
            DaemonEvent::ModelInvocationCancelled { .. } => "model_invocation_cancelled",
            DaemonEvent::ModelInvocationCompleted { .. } => "model_invocation_completed",
            DaemonEvent::IssueBoardChanged { .. } => ISSUE_BOARD_CHANGED_EVENT,
            DaemonEvent::GoalTreeLeafRegressed { .. } => {
                rsi_common::goal_tree::GOAL_TREE_LEAF_REGRESSED_EVENT
            }
        }
    }
}

impl From<DaemonEvent> for rsi_common::rpc::BusEvent {
    fn from(event: DaemonEvent) -> Self {
        Self {
            event_type: event.kind().to_string(),
            timestamp: chrono::Utc::now(),
            // Unwrap the `#[serde(tag = "type", content = "data")]` envelope so
            // consumers see the variant payload directly at `BusEvent.data.*`
            // (the `event_type` field already carries the discriminant).
            data: match serde_json::to_value(&event).unwrap_or_default() {
                serde_json::Value::Object(mut map) => {
                    map.remove("data").unwrap_or(serde_json::Value::Null)
                }
                other => other,
            },
        }
    }
}

/// Aggregate bus counters (#332). Keys are `DaemonEvent::kind()` names, a closed
/// set of static strings, so memory is bounded by the number of event variants.
/// Nothing here holds an event payload, a session id or a timestamp per event.
struct BusCounters {
    started: Instant,
    kinds: RwLock<BTreeMap<&'static str, KindCounters>>,
    lagged: AtomicU64,
    lag_events: AtomicU64,
}

#[derive(Default)]
struct KindCounters {
    emitted: AtomicU64,
    delivered: AtomicU64,
}

impl BusCounters {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            kinds: RwLock::new(BTreeMap::new()),
            lagged: AtomicU64::new(0),
            lag_events: AtomicU64::new(0),
        }
    }

    fn record_emit(&self, kind: &'static str, delivered: u64) {
        let bump = |counters: &KindCounters| {
            counters.emitted.fetch_add(1, Ordering::Relaxed);
            counters.delivered.fetch_add(delivered, Ordering::Relaxed);
        };
        {
            let kinds = self
                .kinds
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(counters) = kinds.get(kind) {
                bump(counters);
                return;
            }
        }
        let mut kinds = self
            .kinds
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        bump(kinds.entry(kind).or_default());
    }
}

pub struct EventBus {
    sender: broadcast::Sender<Arc<DaemonEvent>>,
    subscriber_count: AtomicUsize,
    counters: BusCounters,
    archive_projection_in_flight: Arc<Mutex<HashSet<Uuid>>>,
    /// Projects with an `IssueBoardChanged` scheduled but not yet published.
    board_change_pending: Mutex<HashSet<Uuid>>,
}

/// A lifecycle-scoped guard for one accepted archive projection delivery.
///
/// Durable consumer acknowledgement is the replay fence. This guard only
/// prevents a concurrent retry from applying the same projection twice while
/// that acknowledgement is still being written, so its memory use is bounded
/// by concurrent archive deliveries rather than archive history.
pub struct ArchiveProjectionDeliveryGuard {
    projection_id: Uuid,
    in_flight: Arc<Mutex<HashSet<Uuid>>>,
}

impl Drop for ArchiveProjectionDeliveryGuard {
    fn drop(&mut self) {
        self.in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.projection_id);
    }
}

impl EventBus {
    pub fn new(capacity: usize) -> Self {
        let (sender, _) = broadcast::channel::<Arc<DaemonEvent>>(capacity);
        Self {
            sender,
            subscriber_count: AtomicUsize::new(0),
            counters: BusCounters::new(),
            archive_projection_in_flight: Arc::new(Mutex::new(HashSet::new())),
            board_change_pending: Mutex::new(HashSet::new()),
        }
    }

    /// Note that a project's Issue board may have changed (#6311) and publish
    /// one [`DaemonEvent::IssueBoardChanged`] for it after
    /// [`ISSUE_BOARD_COALESCE_MS`]. Every call inside that window folds into the
    /// one scheduled event, so a burst of writes costs a subscriber one board
    /// read. This never blocks and never touches the store: the event goes out
    /// after the window, by when the writer has committed and released the store
    /// lock that the subscriber's board read queues behind. Without a Tokio
    /// runtime there is no timer, so the event is published at once.
    pub fn notify_issue_board_changed(self: &Arc<Self>, project_id: Uuid) {
        let newly_pending = self
            .board_change_pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(project_id);
        if !newly_pending {
            return;
        }
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                let bus = Arc::clone(self);
                runtime.spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(ISSUE_BOARD_COALESCE_MS))
                        .await;
                    bus.publish_issue_board_changed(project_id);
                });
            }
            Err(_) => self.publish_issue_board_changed(project_id),
        }
    }

    fn publish_issue_board_changed(&self, project_id: Uuid) {
        // Clear before publishing: a write that lands after this point
        // schedules its own event instead of being lost behind this one.
        self.board_change_pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&project_id);
        self.publish(DaemonEvent::IssueBoardChanged { project_id });
    }

    /// Route Issue-board notes for `database`'s file to `bus` (the daemon,
    /// once); a later route for the same file replaces it. A database with no
    /// file (in memory) cannot be routed.
    pub fn route_issue_board_notes(database: &Connection, bus: Arc<EventBus>) {
        let Some(path) = database_file(database) else {
            return;
        };
        let mut routes = BOARD_ROUTES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        routes.retain(|(known, _)| known != path);
        routes.push((path.to_owned(), bus));
    }

    /// Claims one projection ID until its durable consumer acknowledgement.
    pub fn begin_archive_projection_delivery(
        &self,
        projection_id: Uuid,
    ) -> Option<ArchiveProjectionDeliveryGuard> {
        let mut in_flight = self
            .archive_projection_in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !in_flight.insert(projection_id) {
            return None;
        }
        drop(in_flight);
        Some(ArchiveProjectionDeliveryGuard {
            projection_id,
            in_flight: Arc::clone(&self.archive_projection_in_flight),
        })
    }

    /// Publish an event to all subscribers.
    /// If there are no subscribers, the event is dropped silently (and still
    /// counted as emitted, delivered to nobody).
    pub fn publish(&self, event: DaemonEvent) {
        let kind = event.kind();
        let mut delivered = 0_u64;
        if self.subscriber_count.load(Ordering::Relaxed) > 0 {
            // A send error means every subscriber was dropped: delivered to 0.
            delivered = self.sender.send(Arc::new(event)).map_or(0, |n| n as u64);
        }
        self.counters.record_emit(kind, delivered);
    }

    /// A receiver observed `RecvError::Lagged(missed)`: it skipped `missed`
    /// events. The channel does not name their kinds, so this is one aggregate.
    pub fn record_lagged(&self, missed: u64) {
        self.counters.lag_events.fetch_add(1, Ordering::Relaxed);
        self.counters.lagged.fetch_add(missed, Ordering::Relaxed);
    }

    /// Bounded aggregate counters since this bus was created (#332).
    pub fn stats(&self) -> rsi_common::agent_daemon_info::BusStatsV1 {
        use rsi_common::agent_daemon_info::{BusKindStatsV1, BusStatsV1};
        let kinds = self
            .counters
            .kinds
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // BTreeMap iteration is sorted by kind, so the snapshot is stable.
        let by_kind: Vec<BusKindStatsV1> = kinds
            .iter()
            .map(|(kind, counters)| BusKindStatsV1 {
                kind: (*kind).to_string(),
                emitted: counters.emitted.load(Ordering::Relaxed),
                delivered: counters.delivered.load(Ordering::Relaxed),
            })
            .collect();
        BusStatsV1 {
            window_secs: self.counters.started.elapsed().as_secs(),
            subscribers: self.subscriber_count() as u64,
            emitted_total: by_kind.iter().map(|k| k.emitted).sum(),
            delivered_total: by_kind.iter().map(|k| k.delivered).sum(),
            lagged_total: self.counters.lagged.load(Ordering::Relaxed),
            lag_events_total: self.counters.lag_events.load(Ordering::Relaxed),
            by_kind,
        }
    }

    /// Subscribe to receive events.
    /// Remember to call `unsubscribe()` when done to maintain accurate count.
    pub fn subscribe(&self) -> broadcast::Receiver<Arc<DaemonEvent>> {
        self.subscriber_count.fetch_add(1, Ordering::Relaxed);
        self.sender.subscribe()
    }

    /// Decrement subscriber count when a subscriber is dropped.
    pub fn unsubscribe(&self) {
        self.subscriber_count.fetch_sub(1, Ordering::Relaxed);
    }

    pub fn subscriber_count(&self) -> usize {
        self.subscriber_count.load(Ordering::Relaxed)
    }
}

fn database_file(database: &Connection) -> Option<&str> {
    database.path().filter(|path| !path.is_empty())
}

/// The bus routed for this database's file; none for a bare in-memory store
/// (a tool, a test), which notes nothing.
fn board_bus(database: &Connection) -> Option<Arc<EventBus>> {
    let path = database_file(database)?;
    let routes = BOARD_ROUTES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    routes
        .iter()
        .find(|(known, _)| known == path)
        .map(|(_, bus)| Arc::clone(bus))
}

fn project_of(found: rusqlite::Result<Option<String>>) -> Option<Uuid> {
    found
        .ok()
        .flatten()
        .and_then(|id| Uuid::parse_str(&id).ok())
}

/// A job's project, else its owner session's.
fn job_project(database: &Connection, job_id: Uuid) -> Option<Uuid> {
    project_of(database.query_row(
        "SELECT COALESCE(j.project_id, s.project_id) FROM agent_jobs j \
         LEFT JOIN sessions s ON s.id=j.owner_session_id WHERE j.id=?1",
        [job_id.to_string()],
        |row| row.get(0),
    ))
}

fn queue_projects(database: &Connection, ids: impl IntoIterator<Item = Uuid>) -> Vec<Uuid> {
    let find = |id: Uuid| {
        project_of(database.query_row(
            "SELECT project_id FROM rolling_queue_entries WHERE id=?1",
            [id.to_string()],
            |row| row.get(0),
        ))
    };
    ids.into_iter().filter_map(find).collect()
}

/// A write outside a transaction that moved a job (#6311): note its project's
/// Issue board. The bus is looked up by the database file, not held in a
/// `Store` field, so every `Store` over the daemon's database reaches the one
/// bus; it coalesces and publishes later, so nothing here blocks.
pub trait BoardNotes {
    fn note_job_board_changed(&self, job_id: Uuid);
}

impl BoardNotes for Connection {
    fn note_job_board_changed(&self, job_id: Uuid) {
        if let (Some(bus), Some(project)) = (board_bus(self), job_project(self, job_id)) {
            bus.notify_issue_board_changed(project);
        }
    }
}

/// A transaction's commit, which then notes each project Issue board the write
/// may have changed (#6311). The projects are read inside the transaction; a
/// failed commit notes nothing.
pub trait BoardCommit {
    /// An Issue write (content, status, rank, stage, archive) in `project_id`.
    fn commit_noting_issue_board(self, project_id: Uuid) -> rusqlite::Result<()>;
    /// A job changed state or was created.
    fn commit_noting_job_board(self, job_id: Uuid) -> rusqlite::Result<()>;
    /// Rolling-queue entries changed state or were created.
    fn commit_noting_queue_board(self, ids: impl IntoIterator<Item = Uuid>)
    -> rusqlite::Result<()>;
}

fn commit_noting(
    tx: rusqlite::Transaction<'_>,
    projects: impl FnOnce(&Connection) -> Vec<Uuid>,
) -> rusqlite::Result<()> {
    let bus = board_bus(&tx);
    let projects = bus.as_ref().map(|_| projects(&tx)).unwrap_or_default();
    tx.commit()?;
    if let Some(bus) = &bus {
        projects
            .into_iter()
            .for_each(|project| bus.notify_issue_board_changed(project));
    }
    Ok(())
}

impl BoardCommit for rusqlite::Transaction<'_> {
    fn commit_noting_issue_board(self, project_id: Uuid) -> rusqlite::Result<()> {
        commit_noting(self, |_| vec![project_id])
    }

    fn commit_noting_job_board(self, job_id: Uuid) -> rusqlite::Result<()> {
        commit_noting(self, |db| job_project(db, job_id).into_iter().collect())
    }

    fn commit_noting_queue_board(
        self,
        ids: impl IntoIterator<Item = Uuid>,
    ) -> rusqlite::Result<()> {
        commit_noting(self, |db| queue_projects(db, ids))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::provider_capabilities::{
        CapabilityConfidence, CapabilityEvidence, CapabilitySource, ContextCapacity,
    };
    use rsi_common::types::SessionStatus;

    #[test]
    fn test_event_bus_no_subscribers() {
        let bus = EventBus::new(10);
        // Should not panic when publishing with no subscribers
        bus.publish(DaemonEvent::SessionStatusChanged {
            session_id: Uuid::new_v4(),
            old_status: SessionStatus::Starting,
            new_status: SessionStatus::Running,
        });
        assert_eq!(bus.subscriber_count(), 0);
    }

    #[test]
    fn test_event_bus_subscribe_receive() {
        let bus = EventBus::new(10);
        let mut rx = bus.subscribe();
        assert_eq!(bus.subscriber_count(), 1);

        let session_id = Uuid::new_v4();
        bus.publish(DaemonEvent::SessionStatusChanged {
            session_id,
            old_status: SessionStatus::Starting,
            new_status: SessionStatus::Running,
        });

        let event = rx.try_recv().unwrap();
        match *event {
            DaemonEvent::SessionStatusChanged { session_id: id, .. } => {
                assert_eq!(id, session_id);
            }
            _ => panic!("Wrong event type"),
        }

        bus.unsubscribe();
        assert_eq!(bus.subscriber_count(), 0);
    }

    #[test]
    fn archive_projection_delivery_guard_is_bounded_to_the_acknowledgement_lifecycle() {
        let bus = EventBus::new(10);
        let mut receiver = bus.subscribe();
        let session_id = Uuid::new_v4();
        let projection_id = Uuid::new_v4();
        let first = bus
            .begin_archive_projection_delivery(projection_id)
            .expect("first delivery claims the projection");
        assert!(
            bus.begin_archive_projection_delivery(projection_id)
                .is_none(),
            "a concurrent replay cannot claim the same logical application"
        );
        bus.publish(DaemonEvent::SessionArchived {
            session_id,
            projection_id: Some(projection_id),
        });
        let event = receiver.try_recv().expect("first stable projection");
        assert!(matches!(
            event.as_ref(),
            DaemonEvent::SessionArchived {
                session_id: actual_session,
                projection_id: Some(actual_projection),
            } if *actual_session == session_id && *actual_projection == projection_id
        ));
        drop(first);
        assert!(
            bus.archive_projection_in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            "completed delivery retains no daemon-lifetime projection history"
        );
        bus.unsubscribe();
    }

    #[test]
    fn bus_stats_count_emitted_delivered_and_lagged_by_kind_332() {
        let bus = EventBus::new(2);
        // No subscriber: emitted, delivered to nobody.
        bus.publish(DaemonEvent::DreamStarted);
        let first = bus.stats();
        assert_eq!(first.emitted_total, 1);
        assert_eq!(first.delivered_total, 0);
        assert_eq!(first.subscribers, 0);

        let mut a = bus.subscribe();
        let mut b = bus.subscribe();
        bus.publish(DaemonEvent::DreamStarted);
        bus.publish(DaemonEvent::SessionDeleted {
            session_id: Uuid::new_v4(),
        });
        let stats = bus.stats();
        assert_eq!(stats.subscribers, 2);
        assert_eq!(stats.emitted_total, 3);
        assert_eq!(stats.delivered_total, 4, "two events x two receivers");
        let kinds: Vec<(&str, u64, u64)> = stats
            .by_kind
            .iter()
            .map(|k| (k.kind.as_str(), k.emitted, k.delivered))
            .collect();
        assert_eq!(
            kinds,
            vec![("dream_started", 2, 2), ("session_deleted", 1, 2)],
            "sorted by kind, one row per kind, never per session"
        );

        // A third event overruns the capacity-2 channel for the idle receivers.
        bus.publish(DaemonEvent::DreamStarted);
        let Err(broadcast::error::TryRecvError::Lagged(missed)) = a.try_recv() else {
            panic!("receiver a must have lagged");
        };
        bus.record_lagged(missed);
        let Err(broadcast::error::TryRecvError::Lagged(missed_b)) = b.try_recv() else {
            panic!("receiver b must have lagged");
        };
        bus.record_lagged(missed_b);
        let stats = bus.stats();
        assert_eq!(stats.lag_events_total, 2);
        assert_eq!(stats.lagged_total, missed + missed_b);
        assert_eq!(stats.lagged_total, 2);
        bus.unsubscribe();
        bus.unsubscribe();
        assert_eq!(bus.stats().subscribers, 0);
    }

    #[test]
    fn bus_stats_memory_is_bounded_by_kinds_not_traffic_332() {
        let bus = EventBus::new(4);
        let mut rx = bus.subscribe();
        for _ in 0..1000 {
            bus.publish(DaemonEvent::SessionDeleted {
                session_id: Uuid::new_v4(),
            });
            let _ = rx.try_recv();
        }
        let stats = bus.stats();
        assert_eq!(stats.by_kind.len(), 1, "1000 distinct session ids, one key");
        assert_eq!(stats.emitted_total, 1000);
        assert_eq!(stats.delivered_total, 1000);
        let json = serde_json::to_string(&stats).unwrap();
        assert!(!json.contains("session_id"), "no identity in the snapshot");
        bus.unsubscribe();
    }

    #[test]
    fn test_daemon_event_to_bus_event() {
        let event = DaemonEvent::SessionStatusChanged {
            session_id: Uuid::new_v4(),
            old_status: SessionStatus::Starting,
            new_status: SessionStatus::Running,
        };
        let bus_event: rsi_common::rpc::BusEvent = event.into();
        assert_eq!(bus_event.event_type, "session_status_changed");
    }

    #[test]
    fn test_graph_execution_event_type() {
        let event = DaemonEvent::GraphExecution {
            update: GraphExecutionUpdate {
                execution_id: Uuid::new_v4(),
                workflow_id: Uuid::new_v4(),
                node_id: Some("plan".to_string()),
                sequence: 1,
                status: rsi_common::types::WorkflowExecutionStatus::Running,
                node_state: Some(rsi_common::types::WorkflowNodeExecutionState::Running),
                finished: false,
                error: None,
                output_preview: None,
                updated_at: chrono::Utc::now(),
            },
        };
        let bus_event: rsi_common::rpc::BusEvent = event.into();
        assert_eq!(bus_event.event_type, GRAPH_EXECUTION_EVENT);
    }

    #[test]
    fn test_memory_index_updated_event_type() {
        let event = DaemonEvent::MemoryIndexUpdated {
            file_count: 10,
            chunk_count: 200,
        };
        let bus_event: rsi_common::rpc::BusEvent = event.into();
        assert_eq!(bus_event.event_type, "memory_index_updated");
    }

    #[test]
    fn test_memory_index_updated_serde_roundtrip() {
        let event = DaemonEvent::MemoryIndexUpdated {
            file_count: 5,
            chunk_count: 100,
        };
        let json = serde_json::to_string(&event).unwrap();
        let deser: DaemonEvent = serde_json::from_str(&json).unwrap();
        match deser {
            DaemonEvent::MemoryIndexUpdated {
                file_count,
                chunk_count,
            } => {
                assert_eq!(file_count, 5);
                assert_eq!(chunk_count, 100);
            }
            _ => panic!("Wrong variant"),
        }
    }

    #[test]
    fn test_memory_index_updated_publish_subscribe() {
        let bus = EventBus::new(10);
        let mut rx = bus.subscribe();

        bus.publish(DaemonEvent::MemoryIndexUpdated {
            file_count: 3,
            chunk_count: 50,
        });

        let event = rx.try_recv().unwrap();
        match *event {
            DaemonEvent::MemoryIndexUpdated {
                file_count,
                chunk_count,
            } => {
                assert_eq!(file_count, 3);
                assert_eq!(chunk_count, 50);
            }
            _ => panic!("Wrong event type"),
        }

        bus.unsubscribe();
    }

    #[test]
    fn test_session_retrying_event_type() {
        let event = DaemonEvent::SessionRetrying {
            session_id: Uuid::new_v4(),
            attempt: 2,
            max_retries: 3,
            backoff_ms: 20000,
            reason: "rate limited".to_string(),
        };
        let bus_event: rsi_common::rpc::BusEvent = event.into();
        assert_eq!(bus_event.event_type, "session_retrying");
    }

    #[test]
    fn test_session_retrying_serde_roundtrip() {
        let event = DaemonEvent::SessionRetrying {
            session_id: Uuid::new_v4(),
            attempt: 1,
            max_retries: 3,
            backoff_ms: 10000,
            reason: "process exited with zero events".to_string(),
        };
        let json = serde_json::to_string(&event).unwrap();
        let deser: DaemonEvent = serde_json::from_str(&json).unwrap();
        match deser {
            DaemonEvent::SessionRetrying {
                attempt,
                max_retries,
                backoff_ms,
                ..
            } => {
                assert_eq!(attempt, 1);
                assert_eq!(max_retries, 3);
                assert_eq!(backoff_ms, 10000);
            }
            _ => panic!("Wrong variant"),
        }
    }

    #[test]
    fn context_usage_bus_keeps_scalars_and_adds_resolved_budget() {
        let budget = ResolvedContextBudget {
            active_tokens: 258_400,
            capacity: ContextCapacity::default(),
            evidence: CapabilityEvidence {
                source: CapabilitySource::RuntimeTelemetry,
                source_version: Some("codex-cli 0.155.1".to_string()),
                source_digest: Some(format!("sha256:{}", "b".repeat(64))),
                observed_at: Some(
                    "2026-09-02T12:34:56.123456789Z"
                        .parse()
                        .expect("fixed bus timestamp"),
                ),
                confidence: CapabilityConfidence::Authoritative,
            },
        };
        let event = DaemonEvent::ContextUsageUpdated {
            session_id: Uuid::new_v4(),
            pct: 13.4,
            input_tokens: 34_000,
            output_tokens: 600,
            daemon_total: 35_000,
            confidence: ContextUsageConfidence::Full,
            context_window: 258_400,
            resolved_context_budget: Some(budget.clone()),
        };

        let bus_event: rsi_common::rpc::BusEvent = event.into();
        assert_eq!(bus_event.event_type, "context_usage_updated");
        assert_eq!(bus_event.data["context_window"], 258_400);
        assert_eq!(bus_event.data["input_tokens"], 34_000);
        assert_eq!(
            serde_json::from_value::<ResolvedContextBudget>(
                bus_event.data["resolved_context_budget"].clone()
            )
            .expect("decode nested bus budget"),
            budget
        );

        let mut legacy_data = bus_event.data;
        legacy_data
            .as_object_mut()
            .expect("bus payload object")
            .remove("resolved_context_budget");
        let legacy = serde_json::json!({
            "type": "ContextUsageUpdated",
            "data": legacy_data,
        });
        assert!(matches!(
            serde_json::from_value::<DaemonEvent>(legacy).expect("decode legacy bus event"),
            DaemonEvent::ContextUsageUpdated {
                context_window: 258_400,
                resolved_context_budget: None,
                ..
            }
        ));

        let metadata_event = DaemonEvent::SessionMetadataChanged {
            session_id: Uuid::new_v4(),
            model: Some("gpt-6-astra".to_string()),
            pinned_at: None,
            project_id: None,
            parent_id: None,
            lead_session_id: None,
            testing_needed_at: None,
            rotation_disabled_at: None,
            resolved_context_budget: Some(budget.clone()),
        };
        let metadata_bus: rsi_common::rpc::BusEvent = metadata_event.into();
        assert_eq!(metadata_bus.event_type, "session_metadata_changed");
        assert_eq!(metadata_bus.data["model"], "gpt-6-astra");
        assert_eq!(
            serde_json::from_value::<ResolvedContextBudget>(
                metadata_bus.data["resolved_context_budget"].clone()
            )
            .expect("decode metadata bus budget"),
            budget
        );
    }

    #[test]
    fn test_system_message_event() {
        let event = DaemonEvent::SystemMessage {
            level: "warn".to_string(),
            message: "Test warning".to_string(),
        };
        let bus_event: rsi_common::rpc::BusEvent = event.into();
        assert_eq!(bus_event.event_type, "system_message");
    }

    #[test]
    fn test_session_stalled_event_type() {
        let event = DaemonEvent::SessionStalled {
            session_id: Uuid::new_v4(),
            status: SessionStatus::Running,
            idle_secs: 1800,
        };
        let bus_event: rsi_common::rpc::BusEvent = event.into();
        assert_eq!(bus_event.event_type, "session_stalled");
    }

    #[test]
    fn test_session_stalled_serde_roundtrip() {
        let event = DaemonEvent::SessionStalled {
            session_id: Uuid::new_v4(),
            status: SessionStatus::WaitingApproval,
            idle_secs: 3600,
        };
        let json = serde_json::to_string(&event).unwrap();
        let deser: DaemonEvent = serde_json::from_str(&json).unwrap();
        match deser {
            DaemonEvent::SessionStalled {
                status, idle_secs, ..
            } => {
                assert_eq!(status, SessionStatus::WaitingApproval);
                assert_eq!(idle_secs, 3600);
            }
            _ => panic!("Wrong variant"),
        }
    }

    #[test]
    fn test_sandbox_orphan_cleaned_event_type() {
        let event = DaemonEvent::SandboxOrphanCleaned {
            session_id: Some(Uuid::new_v4()),
            sandbox_root: std::path::PathBuf::from("/tmp/rsi-sandbox/abc"),
        };
        let bus_event: rsi_common::rpc::BusEvent = event.into();
        assert_eq!(bus_event.event_type, "sandbox_orphan_cleaned");
    }

    #[test]
    fn test_sandbox_orphan_cleaned_serde_roundtrip() {
        let root = std::path::PathBuf::from("/tmp/rsi-sandbox/deadbeef");
        let event = DaemonEvent::SandboxOrphanCleaned {
            session_id: None,
            sandbox_root: root.clone(),
        };
        let json = serde_json::to_string(&event).unwrap();
        let deser: DaemonEvent = serde_json::from_str(&json).unwrap();
        match deser {
            DaemonEvent::SandboxOrphanCleaned {
                session_id,
                sandbox_root,
            } => {
                assert!(session_id.is_none());
                assert_eq!(sandbox_root, root);
            }
            _ => panic!("Wrong variant"),
        }
    }

    #[test]
    fn test_session_classified_event_type() {
        let event = DaemonEvent::SessionClassified {
            session_id: Uuid::new_v4(),
            verdict: crate::store_support::event_types::Verdict::StalledContinue,
            confidence: 0.85,
            idle_secs: 720,
            action_taken: "continue".to_string(),
        };
        let bus_event: rsi_common::rpc::BusEvent = event.into();
        assert_eq!(bus_event.event_type, "session_classified");
    }

    #[test]
    fn test_session_classified_serde_roundtrip() {
        let event = DaemonEvent::SessionClassified {
            session_id: Uuid::new_v4(),
            verdict: crate::store_support::event_types::Verdict::Finished,
            confidence: 0.99,
            idle_secs: 600,
            action_taken: "notify_only".to_string(),
        };
        let json = serde_json::to_string(&event).unwrap();
        let deser: DaemonEvent = serde_json::from_str(&json).unwrap();
        match deser {
            DaemonEvent::SessionClassified {
                verdict,
                confidence,
                idle_secs,
                action_taken,
                ..
            } => {
                assert_eq!(
                    verdict,
                    crate::store_support::event_types::Verdict::Finished
                );
                assert!((confidence - 0.99).abs() < 1e-9);
                assert_eq!(idle_secs, 600);
                assert_eq!(action_taken, "notify_only");
            }
            _ => panic!("Wrong variant"),
        }
    }

    #[test]
    fn test_session_classified_bus_data_includes_verdict_payload() {
        let id = Uuid::new_v4();
        let event = DaemonEvent::SessionClassified {
            session_id: id,
            verdict: crate::store_support::event_types::Verdict::NeedsUser,
            confidence: 0.55,
            idle_secs: 900,
            action_taken: "notify_only".to_string(),
        };
        let bus_event: rsi_common::rpc::BusEvent = event.into();
        let data = bus_event.data;
        assert_eq!(
            data.get("verdict").and_then(|v| v.as_str()),
            Some("NeedsUser")
        );
        assert_eq!(
            data.get("session_id").and_then(|v| v.as_str()),
            Some(id.to_string().as_str())
        );
    }

    #[test]
    fn test_session_reconciled_event_type() {
        let event = DaemonEvent::SessionReconciled {
            session_id: Uuid::new_v4(),
            old_status: SessionStatus::Running,
            new_status: SessionStatus::Failed,
            reason: crate::store_support::event_types::ReconciliationReason::ProcessDied,
        };
        let bus_event: rsi_common::rpc::BusEvent = event.into();
        assert_eq!(bus_event.event_type, "session_reconciled");
    }

    #[test]
    fn test_session_reconciled_serde_roundtrip() {
        let event = DaemonEvent::SessionReconciled {
            session_id: Uuid::new_v4(),
            old_status: SessionStatus::Running,
            new_status: SessionStatus::Failed,
            reason: crate::store_support::event_types::ReconciliationReason::ProcessDied,
        };
        let json = serde_json::to_string(&event).unwrap();
        let deser: DaemonEvent = serde_json::from_str(&json).unwrap();
        match deser {
            DaemonEvent::SessionReconciled {
                new_status, reason, ..
            } => {
                assert_eq!(new_status, SessionStatus::Failed);
                assert_eq!(
                    reason,
                    crate::store_support::event_types::ReconciliationReason::ProcessDied
                );
            }
            _ => panic!("Wrong variant"),
        }
    }

    #[test]
    fn test_session_question_raised_event() {
        use rsi_common::types::PendingQuestion;

        let session_id = Uuid::new_v4();
        let question = PendingQuestion { questions: vec![] };
        let event = DaemonEvent::SessionQuestionRaised {
            session_id,
            question: question.clone(),
        };

        // Assert BusEvent mapping
        let bus_event: rsi_common::rpc::BusEvent = event.clone().into();
        assert_eq!(bus_event.event_type, "session_question_raised");

        #[derive(serde::Deserialize)]
        struct QInner {
            session_id: Uuid,
            question: PendingQuestion,
        }
        let parsed: QInner = serde_json::from_value(bus_event.data).unwrap();
        assert_eq!(parsed.session_id, session_id);
        assert_eq!(parsed.question.questions.len(), 0);

        // Assert serde round-trip
        let json = serde_json::to_string(&event).unwrap();
        let deser: DaemonEvent = serde_json::from_str(&json).unwrap();
        match deser {
            DaemonEvent::SessionQuestionRaised {
                session_id: sid,
                question: q,
            } => {
                assert_eq!(sid, session_id);
                assert_eq!(q.questions.len(), 0);
            }
            _ => panic!("Wrong variant"),
        }
    }

    fn board_changes(rx: &mut broadcast::Receiver<Arc<DaemonEvent>>) -> Vec<Uuid> {
        let mut projects = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let DaemonEvent::IssueBoardChanged { project_id } = &*event {
                projects.push(*project_id);
            }
        }
        projects
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_of_board_notes_costs_one_event_per_project() {
        let bus = Arc::new(EventBus::new(16));
        let mut rx = bus.subscribe();
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        for _ in 0..5 {
            bus.notify_issue_board_changed(first);
        }
        bus.notify_issue_board_changed(second);
        tokio::task::yield_now().await;
        assert!(
            board_changes(&mut rx).is_empty(),
            "held back for the window"
        );

        tokio::time::sleep(std::time::Duration::from_millis(
            ISSUE_BOARD_COALESCE_MS + 1,
        ))
        .await;
        let mut seen = board_changes(&mut rx);
        seen.sort();
        let mut expected = vec![first, second];
        expected.sort();
        assert_eq!(seen, expected);

        // A write after the event went out schedules the next one.
        bus.notify_issue_board_changed(first);
        tokio::time::sleep(std::time::Duration::from_millis(
            ISSUE_BOARD_COALESCE_MS + 1,
        ))
        .await;
        assert_eq!(board_changes(&mut rx), vec![first]);
    }

    /// The bus is routed by database file: a file connection reaches it, one
    /// over another file or none (in memory) notes nothing, and a transaction
    /// notes only once it has committed.
    #[test]
    fn a_commit_notes_only_the_bus_routed_for_its_database_file() {
        let directory = std::env::temp_dir().join(format!("board-routes-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let open = |name: &str| Connection::open(directory.join(name)).unwrap();
        let (mut routed, mut other, mut bare) = (
            open("routed.db"),
            open("other.db"),
            Connection::open_in_memory().unwrap(),
        );
        let bus = Arc::new(EventBus::new(8));
        let mut rx = bus.subscribe();
        EventBus::route_issue_board_notes(&routed, Arc::clone(&bus));
        EventBus::route_issue_board_notes(&bare, Arc::clone(&bus));
        for database in [&mut other, &mut bare] {
            database
                .transaction()
                .unwrap()
                .commit_noting_issue_board(Uuid::new_v4())
                .unwrap();
        }
        assert!(
            board_changes(&mut rx).is_empty(),
            "an unrouted store notes nothing"
        );

        let project = Uuid::new_v4();
        let tx = routed.transaction().unwrap();
        assert!(
            board_changes(&mut rx).is_empty(),
            "nothing before the commit"
        );
        tx.commit_noting_issue_board(project).unwrap();
        assert_eq!(board_changes(&mut rx), vec![project]);
        std::fs::remove_dir_all(&directory).unwrap();
    }
    #[test]
    fn issue_board_changed_event_carries_only_the_project() {
        let project_id = Uuid::new_v4();
        let event: rsi_common::rpc::BusEvent = DaemonEvent::IssueBoardChanged { project_id }.into();
        assert_eq!(event.event_type, ISSUE_BOARD_CHANGED_EVENT);
        assert_eq!(
            event
                .data
                .get("project_id")
                .and_then(|value| value.as_str()),
            Some(project_id.to_string().as_str())
        );
    }
}
