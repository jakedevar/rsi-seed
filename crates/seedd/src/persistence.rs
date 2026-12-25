//! Persistence worker and PersistenceHandle methods for session management.

use crate::error::{DaemonError, Result};
use crate::store::{SessionWriteStamp, Store};
use rsi_common::types::{
    ConversationEvent, NewSessionDiagnosticV1, Project, Session, SessionKind, SessionStatus,
    TurnMetric, WorkflowStage,
};
use rsid_leaf::profiling;
use rsid_store_dag::prelude::*;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

const LOG_TARGET: &str = "rsid::session::persistence";

const PERSISTENCE_QUEUE_CAPACITY: usize = 256;
const PERSISTENCE_WARN_THRESHOLD: f32 = 0.8;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum MetadataWriteCaller {
    Finalizer,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct MetadataBarrierScope {
    pub session_id: Uuid,
    pub caller: MetadataWriteCaller,
}

impl MetadataBarrierScope {
    const fn finalizer(session_id: Uuid) -> Self {
        Self {
            session_id,
            caller: MetadataWriteCaller::Finalizer,
        }
    }
}

#[derive(Debug)]
pub enum StoreCommand {
    InsertSession {
        session: Session,
    },
    /// Response-bearing FIFO fence. The worker performs no Store mutation;
    /// a scoped response reports that caller's failed metadata writes.
    Barrier {
        metadata_scope: Option<MetadataBarrierScope>,
        respond_to: tokio::sync::oneshot::Sender<crate::error::Result<()>>,
    },
    InsertEvent {
        event: ConversationEvent,
        provenance: Option<rsi_common::event_provenance::ConversationEventProvenanceV1>,
        respond_to: tokio::sync::oneshot::Sender<Result<i64>>,
    },
    InsertSessionDiagnostic {
        diagnostic: NewSessionDiagnosticV1,
        respond_to: tokio::sync::oneshot::Sender<Result<i64>>,
    },
    ResolveAppServerApproval {
        event: ConversationEvent,
        target: serde_json::Value,
        resolution: serde_json::Value,
        respond_to: tokio::sync::oneshot::Sender<crate::error::Result<(bool, bool)>>,
    },
    PublishAppServerApproval {
        event: ConversationEvent,
        target: serde_json::Value,
        respond_to: tokio::sync::oneshot::Sender<crate::error::Result<i64>>,
    },
    PublishQuestionEvent {
        event: ConversationEvent,
        provenance: Option<rsi_common::event_provenance::ConversationEventProvenanceV1>,
        question: rsi_common::types::PendingQuestion,
        respond_to: tokio::sync::oneshot::Sender<Result<i64>>,
    },
    UpdateSessionStatus {
        session_id: Uuid,
        status: rsi_common::types::SessionStatus,
    },
    /// The monitor's start-of-turn `Running` write; a row that has already
    /// ended keeps its status (#277).
    MarkSessionRunning {
        session_id: Uuid,
    },
    /// Terminal status and its normalized cause in one statement (#588).
    UpdateTerminalSessionStatus {
        session_id: Uuid,
        status: rsi_common::types::SessionStatus,
        cause: String,
    },
    /// Acknowledged C5 terminal failure write: status and the durable pending
    /// auto-file marker commit together before a post-disposition feed runs.
    UpdateFailedAndStageAutofile {
        session_id: Uuid,
        cause: crate::store::daemon_settings::AutofileCause,
        respond_to: tokio::sync::oneshot::Sender<
            crate::store::daemon_settings::C5TransitionResult<
                crate::store::daemon_settings::C5StageOutcome,
            >,
        >,
    },
    /// Acknowledged archival transition: status and C5 marker resolution
    /// commit in the same Store transaction.
    ArchiveAndResolveAutofile {
        session_id: Uuid,
        respond_to: tokio::sync::oneshot::Sender<
            crate::store::daemon_settings::C5TransitionResult<
                crate::store::daemon_settings::C5SuppressionOutcome,
            >,
        >,
    },
    UpdatePendingQuestion {
        session_id: Uuid,
        pending_question_json: Option<String>,
    },
    UpdateSessionKind {
        session_id: Uuid,
        kind: rsi_common::types::SessionKind,
    },
    InsertContextSnapshot {
        session_id: Uuid,
        tokens: u64,
    },
    InsertTurnMetric {
        metric: TurnMetric,
    },
    AddResultOutputToTurnMetric {
        session_id: Uuid,
        turn_number: i32,
        top_up: rsid_store_dag::metrics::TurnMetricTopUp,
    },
    UpdateClaudeSessionId {
        session_id: Uuid,
        claude_session_id: String,
        respond_to: tokio::sync::oneshot::Sender<crate::error::Result<()>>,
    },
    UpdateSessionMetadata {
        session: Session,
        include_model_and_context: bool,
        barrier_scope: Option<MetadataBarrierScope>,
        respond_to: tokio::sync::oneshot::Sender<crate::error::Result<()>>,
    },
    // #257: each session-metadata write answers with the `updated_at` stamp it
    // wrote (`None` when it failed or changed no row) so the caller can mirror
    // it into the runtime completed entry.
    UpdateSessionProject {
        session_id: Uuid,
        project_id: Option<Uuid>,
        respond_to: tokio::sync::oneshot::Sender<Option<crate::store::SessionWriteStamp>>,
    },
    UpdateSessionTitle {
        session_id: Uuid,
        title: String,
        respond_to: tokio::sync::oneshot::Sender<Option<crate::store::SessionWriteStamp>>,
    },
    /// Generated-title enrichment: fill the title only while it is absent so
    /// asynchronous generation cannot overwrite an explicit title.
    FillSessionTitleIfAbsent {
        session_id: Uuid,
        title: String,
        respond_to: tokio::sync::oneshot::Sender<Result<Option<crate::store::SessionWriteStamp>>>,
    },
    UpdateSessionDescription {
        session_id: Uuid,
        description: String,
        respond_to: tokio::sync::oneshot::Sender<Option<crate::store::SessionWriteStamp>>,
    },
    UpdateSessionRating {
        session_id: Uuid,
        rating: Option<i16>,
        respond_to: tokio::sync::oneshot::Sender<Option<crate::store::SessionWriteStamp>>,
    },
    UpdateSessionActiveTask {
        session_id: Uuid,
        active_task: Option<String>,
        respond_to: tokio::sync::oneshot::Sender<Option<crate::store::SessionWriteStamp>>,
    },
    SoftDeleteSession {
        session_id: Uuid,
        respond_to: tokio::sync::oneshot::Sender<Result<()>>,
    },
    PurgeSession {
        session_id: Uuid,
        respond_to: tokio::sync::oneshot::Sender<Result<()>>,
    },
    UndeleteSession {
        session_id: Uuid,
        respond_to: tokio::sync::oneshot::Sender<Result<Option<Session>>>,
    },
    TogglePin {
        session_id: Uuid,
        respond_to: tokio::sync::oneshot::Sender<Result<Option<String>>>,
    },
    ToggleRotationDisabled {
        session_id: Uuid,
        respond_to: tokio::sync::oneshot::Sender<Result<Option<String>>>,
    },
    InsertProject {
        project: rsi_common::types::Project,
        respond_to: tokio::sync::oneshot::Sender<Result<()>>,
    },
    UpdateProjectRow {
        project: rsi_common::types::Project,
    },
    DeleteProject {
        project_id: Uuid,
    },
    UnarchiveSession {
        session_id: Uuid,
        respond_to: tokio::sync::oneshot::Sender<Result<Option<Session>>>,
    },
    UpdateWorkflowStage {
        workflow_id: Uuid,
        stage: WorkflowStage,
        artifact_path: Option<String>,
    },
    UpdateSessionWorkflow {
        session_id: Uuid,
        workflow_id: Option<Uuid>,
        respond_to: tokio::sync::oneshot::Sender<Option<crate::store::SessionWriteStamp>>,
    },
    InsertRotationEvent {
        session_id: Uuid,
        rotation_id: String,
        phase: String,
        event_type: String,
        metadata: Option<String>,
    },
    InsertLabel {
        label: rsi_common::types::SessionLabel,
    },
    UpdateLabelRow {
        label: rsi_common::types::SessionLabel,
    },
    DeleteLabel {
        label_id: Uuid,
    },
    /// Acknowledged: the caller waits on `respond_to`, so a topology id is
    /// never returned (and a follow-up direct store write never races) before
    /// the row is committed (#6831).
    InsertTopology {
        topology: rsi_common::types::Topology,
        respond_to: tokio::sync::oneshot::Sender<crate::error::Result<()>>,
    },
    /// Acknowledged like `InsertTopology`.
    UpdateTopologyRow {
        topology: rsi_common::types::Topology,
        respond_to: tokio::sync::oneshot::Sender<crate::error::Result<()>>,
    },
    /// Acknowledged like `InsertTopology`: a read right after the delete
    /// returns never sees the row, and a failed delete reaches the caller
    /// (#6841).
    DeleteTopology {
        topology_id: Uuid,
        respond_to: tokio::sync::oneshot::Sender<crate::error::Result<()>>,
    },
    UpdateSessionLabel {
        session_id: Uuid,
        group_id: Option<Uuid>,
        respond_to: tokio::sync::oneshot::Sender<Option<crate::store::SessionWriteStamp>>,
    },
    UpdatePendingArchive {
        session_id: Uuid,
        pending_archive: bool,
    },
    InsertSessionSummary {
        summary: rsi_common::types::SessionSummary,
    },
    UpdateRetryState {
        session_id: Uuid,
        retry_attempt: Option<u8>,
        max_retries: Option<u8>,
    },
    /// Atomic tombstone after successful sandbox teardown: clears
    /// `sandbox_root` and `sandbox_branch`, and stamps
    /// `sandbox_cleanup_state = 'Purged'` in one SQL statement.
    MarkSandboxPurged {
        session_id: Uuid,
    },
}

#[derive(Clone)]
pub struct PersistenceHandle {
    tx: mpsc::Sender<StoreCommand>,
    pub pending: Arc<AtomicUsize>,
    pub last_command_duration_ms: Arc<AtomicU64>,
    pub capacity: usize,
}

impl PersistenceHandle {
    pub fn new(store: Arc<rsid_core::store_lock::Mutex<Store>>) -> Self {
        let (tx, rx) = mpsc::channel(PERSISTENCE_QUEUE_CAPACITY);
        let pending = Arc::new(AtomicUsize::new(0));
        let last_command_duration_ms = Arc::new(AtomicU64::new(0));
        spawn_persistence_worker(store, rx, pending.clone(), last_command_duration_ms.clone());
        Self {
            tx,
            pending,
            last_command_duration_ms,
            capacity: PERSISTENCE_QUEUE_CAPACITY,
        }
    }

    async fn send(&self, command: StoreCommand) -> Result<()> {
        let depth = self.pending.fetch_add(1, Ordering::SeqCst) + 1;
        let warn_threshold = (self.capacity as f32 * PERSISTENCE_WARN_THRESHOLD).ceil() as usize;
        if depth >= warn_threshold {
            tracing::warn!(
                target: LOG_TARGET,
                depth,
                capacity = self.capacity,
                "Persistence queue above {}% capacity",
                (PERSISTENCE_WARN_THRESHOLD * 100.0) as u32
            );
        }
        if let Err(_) = self.tx.send(command).await {
            self.pending.fetch_sub(1, Ordering::SeqCst);
            return Err(DaemonError::ChannelClosed);
        }
        if profiling::enabled() {
            tracing::trace!(
                target = "rsid::profile",
                depth,
                capacity = self.capacity,
                "persistence_queue_depth"
            );
        }
        Ok(())
    }

    pub async fn insert_event(&self, event: rsi_common::types::ConversationEvent) -> Result<i64> {
        let (tx, rx) = oneshot::channel();
        self.send(StoreCommand::InsertEvent {
            event,
            provenance: None,
            respond_to: tx,
        })
        .await?;
        rx.await.map_err(|_| DaemonError::ChannelClosed)?
    }

    pub async fn insert_event_with_provenance(
        &self,
        event: rsi_common::types::ConversationEvent,
        provenance: rsi_common::event_provenance::ConversationEventProvenanceV1,
    ) -> Result<i64> {
        let (tx, rx) = oneshot::channel();
        self.send(StoreCommand::InsertEvent {
            event,
            provenance: Some(provenance),
            respond_to: tx,
        })
        .await?;
        rx.await.map_err(|_| DaemonError::ChannelClosed)?
    }

    /// Persist an attributed diagnostic through the ordered persistence
    /// worker. Callers report failures directly; this does not recursively
    /// attempt to record its own failure.
    pub async fn insert_session_diagnostic(
        &self,
        diagnostic: rsi_common::types::NewSessionDiagnosticV1,
    ) -> Result<i64> {
        let (tx, rx) = oneshot::channel();
        self.send(StoreCommand::InsertSessionDiagnostic {
            diagnostic,
            respond_to: tx,
        })
        .await?;
        rx.await.map_err(|_| DaemonError::ChannelClosed)?
    }

    /// Persist one selected daemon diagnostic without changing the producer's
    /// control flow. Failures are reported to tracing and are never recorded
    /// recursively.
    pub async fn record_session_diagnostic(
        &self,
        session_id: Uuid,
        level: rsi_common::types::SessionDiagnosticLevelV1,
        message: &'static str,
    ) {
        let diagnostic = rsi_common::types::NewSessionDiagnosticV1 {
            session_id,
            timestamp: chrono::Utc::now(),
            level,
            message: message.to_string(),
            fields: None,
        };
        if let Err(error) = self.insert_session_diagnostic(diagnostic).await {
            tracing::warn!(
                target: LOG_TARGET,
                session_id = %session_id,
                error = %error,
                "Failed to persist session diagnostic"
            );
        }
    }

    pub async fn resolve_appserver_approval(
        &self,
        event: rsi_common::types::ConversationEvent,
        target: serde_json::Value,
        resolution: serde_json::Value,
    ) -> Result<(bool, bool)> {
        let (respond_to, rx) = oneshot::channel();
        self.send(StoreCommand::ResolveAppServerApproval {
            event,
            target,
            resolution,
            respond_to,
        })
        .await?;
        rx.await.map_err(|_| DaemonError::ChannelClosed)?
    }

    pub async fn publish_appserver_approval(
        &self,
        event: rsi_common::types::ConversationEvent,
        target: serde_json::Value,
    ) -> Result<i64> {
        let (respond_to, rx) = oneshot::channel();
        self.send(StoreCommand::PublishAppServerApproval {
            event,
            target,
            respond_to,
        })
        .await?;
        rx.await.map_err(|_| DaemonError::ChannelClosed)?
    }

    /// A detected question and its event share one acknowledged producer
    /// operation; the Store invalidates the old identity before event insertion.
    pub async fn publish_question_event(
        &self,
        event: rsi_common::types::ConversationEvent,
        provenance: Option<rsi_common::event_provenance::ConversationEventProvenanceV1>,
        question: rsi_common::types::PendingQuestion,
    ) -> Result<i64> {
        let (tx, rx) = oneshot::channel();
        self.send(StoreCommand::PublishQuestionEvent {
            event,
            provenance,
            question,
            respond_to: tx,
        })
        .await?;
        rx.await.map_err(|_| DaemonError::ChannelClosed)?
    }

    /// Wait until the single persistence worker has completed every command
    /// enqueued before this fence. Unscoped callers use it only for ordering;
    /// metadata callers receive their write result directly.
    pub async fn barrier(&self) -> Result<()> {
        self.barrier_with_metadata_scope(None).await
    }

    pub async fn barrier_for_final_session_metadata(&self, session_id: Uuid) -> Result<()> {
        self.barrier_with_metadata_scope(Some(MetadataBarrierScope::finalizer(session_id)))
            .await
    }

    async fn barrier_with_metadata_scope(
        &self,
        metadata_scope: Option<MetadataBarrierScope>,
    ) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.send(StoreCommand::Barrier {
            metadata_scope,
            respond_to: tx,
        })
        .await?;
        rx.await.map_err(|_| DaemonError::ChannelClosed)?
    }

    pub async fn update_status(&self, session_id: Uuid, status: SessionStatus) -> Result<()> {
        self.send(StoreCommand::UpdateSessionStatus { session_id, status })
            .await
    }

    /// The monitor's start-of-turn `Running` write (#277): queued like any
    /// status write, but a row another writer ended in the meantime keeps its
    /// terminal status (`Store::mark_session_running_unless_ended`).
    pub async fn mark_running(&self, session_id: Uuid) -> Result<()> {
        self.send(StoreCommand::MarkSessionRunning { session_id })
            .await
    }

    /// Persist a terminal status with its cause atomically (#588).
    pub async fn update_terminal_status(
        &self,
        session_id: Uuid,
        status: SessionStatus,
        cause: String,
    ) -> Result<()> {
        self.send(StoreCommand::UpdateTerminalSessionStatus {
            session_id,
            status,
            cause,
        })
        .await
    }

    pub async fn update_failed_and_stage_autofile(
        &self,
        session_id: Uuid,
        cause: crate::store::daemon_settings::AutofileCause,
    ) -> Result<()> {
        self.acknowledge_failed_and_stage_autofile(session_id, cause)
            .await
            .map(|_| ())
            .map_err(Into::into)
    }

    pub async fn acknowledge_failed_and_stage_autofile(
        &self,
        session_id: Uuid,
        cause: crate::store::daemon_settings::AutofileCause,
    ) -> crate::store::daemon_settings::C5TransitionResult<
        crate::store::daemon_settings::C5StageOutcome,
    > {
        let (tx, rx) = oneshot::channel();
        self.send(StoreCommand::UpdateFailedAndStageAutofile {
            session_id,
            cause,
            respond_to: tx,
        })
        .await
        .map_err(|source| {
            crate::store::daemon_settings::C5TransitionError::Retryable {
                operation: "stage_persistence_enqueue",
                source,
            }
        })?;
        rx.await.map_err(
            |_| crate::store::daemon_settings::C5TransitionError::Retryable {
                operation: "stage_persistence_response",
                source: DaemonError::ChannelClosed,
            },
        )?
    }

    pub async fn archive_and_resolve_autofile(&self, session_id: Uuid) -> Result<()> {
        self.acknowledge_archive_and_resolve_autofile(session_id)
            .await
            .map(|_| ())
            .map_err(Into::into)
    }

    async fn acknowledge_archive_and_resolve_autofile(
        &self,
        session_id: Uuid,
    ) -> crate::store::daemon_settings::C5TransitionResult<
        crate::store::daemon_settings::C5SuppressionOutcome,
    > {
        let (tx, rx) = oneshot::channel();
        self.send(StoreCommand::ArchiveAndResolveAutofile {
            session_id,
            respond_to: tx,
        })
        .await
        .map_err(|source| {
            crate::store::daemon_settings::C5TransitionError::Retryable {
                operation: "archive_persistence_enqueue",
                source,
            }
        })?;
        rx.await.map_err(
            |_| crate::store::daemon_settings::C5TransitionError::Retryable {
                operation: "archive_persistence_response",
                source: DaemonError::ChannelClosed,
            },
        )?
    }

    pub async fn insert_snapshot(&self, session_id: Uuid, tokens: u64) -> Result<()> {
        self.send(StoreCommand::InsertContextSnapshot { session_id, tokens })
            .await
    }

    pub async fn insert_turn_metric(&self, metric: TurnMetric) -> Result<()> {
        self.send(StoreCommand::InsertTurnMetric { metric }).await
    }

    pub async fn add_result_output_to_turn_metric(
        &self,
        session_id: Uuid,
        turn_number: i32,
        shortfall: rsid_providers::monitor::ResultShortfall,
    ) -> Result<()> {
        self.send(StoreCommand::AddResultOutputToTurnMetric {
            session_id,
            turn_number,
            top_up: shortfall.top_up(),
        })
        .await
    }

    pub async fn update_session_kind(&self, session_id: Uuid, kind: SessionKind) -> Result<()> {
        self.send(StoreCommand::UpdateSessionKind { session_id, kind })
            .await
    }

    pub async fn update_claude_session_id(
        &self,
        session_id: Uuid,
        claude_session_id: String,
    ) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.send(StoreCommand::UpdateClaudeSessionId {
            session_id,
            claude_session_id,
            respond_to: tx,
        })
        .await?;
        rx.await.map_err(|_| DaemonError::ChannelClosed)?
    }

    pub async fn update_session_metadata(&self, session: Session) -> Result<()> {
        self.write_session_metadata(session, true, None).await
    }

    pub async fn update_session_snapshot_metadata(&self, session: Session) -> Result<()> {
        self.write_session_metadata(session, false, None).await
    }

    pub async fn update_final_session_metadata(&self, session: Session) -> Result<()> {
        let scope = MetadataBarrierScope::finalizer(session.id);
        self.write_session_metadata(session, true, Some(scope))
            .await
    }

    async fn write_session_metadata(
        &self,
        session: Session,
        include_model_and_context: bool,
        barrier_scope: Option<MetadataBarrierScope>,
    ) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.send(StoreCommand::UpdateSessionMetadata {
            session,
            include_model_and_context,
            barrier_scope,
            respond_to: tx,
        })
        .await?;
        rx.await.map_err(|_| DaemonError::ChannelClosed)?
    }

    /// Compare-and-swap one model/window/evidence tuple after all older queued
    /// writes complete. Returns false when another incarnation already changed
    /// the durable tuple.
    #[allow(clippy::too_many_arguments)]
    pub async fn compare_and_update_session_model(
        &self,
        store: Arc<rsid_core::store_lock::Mutex<Store>>,
        session_id: Uuid,
        expected_model: Option<String>,
        expected_context_window: Option<u64>,
        expected_resolved_context_budget: Option<rsi_common::ResolvedContextBudget>,
        model: Option<String>,
        context_window: Option<u64>,
        resolved_context_budget: Option<rsi_common::ResolvedContextBudget>,
    ) -> Result<bool> {
        self.barrier().await?;
        run_store_op(store, move |store| {
            store.compare_and_update_session_model(
                session_id,
                expected_model.as_deref(),
                expected_context_window,
                expected_resolved_context_budget.as_ref(),
                model.as_deref(),
                context_window,
                resolved_context_budget.as_ref(),
            )
        })
        .await
    }

    /// Persist the provider handshake advertised at `system/init` (V99, P1-A).
    ///
    /// Uses the same barrier as the model tuple: both are init-time facts about
    /// the same session row, so ordering them against queued full-metadata
    /// writes matters for the same reason.
    pub async fn update_session_provider_handshake(
        &self,
        store: Arc<rsid_core::store_lock::Mutex<Store>>,
        session_id: Uuid,
        cli_version: Option<String>,
        capabilities: Vec<String>,
    ) -> Result<()> {
        self.barrier().await?;
        run_store_op(store, move |store| {
            store.update_session_provider_handshake(
                session_id,
                cli_version.as_deref(),
                &capabilities,
            )
        })
        .await
    }

    pub async fn update_session_provider_model_mismatch(
        &self,
        store: Arc<rsid_core::store_lock::Mutex<Store>>,
        session_id: Uuid,
        mismatch: Option<rsi_common::types::ProviderModelMismatch>,
    ) -> Result<()> {
        self.barrier().await?;
        run_store_op(store, move |store| {
            store.update_session_provider_model_mismatch(session_id, mismatch.as_ref())
        })
        .await
    }

    /// Send one session-metadata write and wait for the `updated_at` stamp it
    /// wrote (#257). A failed write is logged by the writer task and answers
    /// `None`, so callers keep their fire-and-forget error behaviour.
    async fn send_stamped(
        &self,
        command: impl FnOnce(oneshot::Sender<Option<SessionWriteStamp>>) -> StoreCommand,
    ) -> Result<Option<SessionWriteStamp>> {
        let (respond_to, rx) = oneshot::channel();
        self.send(command(respond_to)).await?;
        rx.await.map_err(|_| DaemonError::ChannelClosed)
    }

    pub async fn update_session_project(
        &self,
        session_id: Uuid,
        project_id: Option<Uuid>,
    ) -> Result<Option<SessionWriteStamp>> {
        self.send_stamped(|respond_to| StoreCommand::UpdateSessionProject {
            session_id,
            project_id,
            respond_to,
        })
        .await
    }

    pub async fn update_session_title(
        &self,
        session_id: Uuid,
        title: String,
    ) -> Result<Option<SessionWriteStamp>> {
        self.send_stamped(|respond_to| StoreCommand::UpdateSessionTitle {
            session_id,
            title,
            respond_to,
        })
        .await
    }

    /// Await the outcome of a generated-title fill so the caller learns whether
    /// it supplied the title (`Some` stamp) or an explicit one was already
    /// present (`None`).
    pub async fn fill_session_title_if_absent(
        &self,
        session_id: Uuid,
        title: String,
    ) -> Result<Option<SessionWriteStamp>> {
        let (respond_to, rx) = oneshot::channel();
        self.send(StoreCommand::FillSessionTitleIfAbsent {
            session_id,
            title,
            respond_to,
        })
        .await?;
        rx.await.map_err(|_| DaemonError::ChannelClosed)?
    }

    pub async fn update_session_description(
        &self,
        session_id: Uuid,
        description: String,
    ) -> Result<Option<SessionWriteStamp>> {
        self.send_stamped(|respond_to| StoreCommand::UpdateSessionDescription {
            session_id,
            description,
            respond_to,
        })
        .await
    }

    pub async fn update_session_rating(
        &self,
        session_id: Uuid,
        rating: Option<i16>,
    ) -> Result<Option<SessionWriteStamp>> {
        self.send_stamped(|respond_to| StoreCommand::UpdateSessionRating {
            session_id,
            rating,
            respond_to,
        })
        .await
    }

    pub async fn update_session_active_task(
        &self,
        session_id: Uuid,
        active_task: Option<String>,
    ) -> Result<Option<SessionWriteStamp>> {
        self.send_stamped(|respond_to| StoreCommand::UpdateSessionActiveTask {
            session_id,
            active_task,
            respond_to,
        })
        .await
    }

    pub async fn soft_delete_session(&self, session_id: Uuid) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.send(StoreCommand::SoftDeleteSession {
            session_id,
            respond_to: tx,
        })
        .await?;
        rx.await.map_err(|_| DaemonError::ChannelClosed)?
    }

    pub async fn purge_session(&self, session_id: Uuid) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.send(StoreCommand::PurgeSession {
            session_id,
            respond_to: tx,
        })
        .await?;
        rx.await.map_err(|_| DaemonError::ChannelClosed)?
    }

    pub async fn undelete_session(&self, session_id: Uuid) -> Result<Option<Session>> {
        let (tx, rx) = oneshot::channel();
        self.send(StoreCommand::UndeleteSession {
            session_id,
            respond_to: tx,
        })
        .await?;
        rx.await.map_err(|_| DaemonError::ChannelClosed)?
    }

    pub async fn toggle_pin(&self, session_id: Uuid) -> Result<Option<String>> {
        let (tx, rx) = oneshot::channel();
        self.send(StoreCommand::TogglePin {
            session_id,
            respond_to: tx,
        })
        .await?;
        rx.await.map_err(|_| DaemonError::ChannelClosed)?
    }

    pub async fn toggle_rotation_disabled(&self, session_id: Uuid) -> Result<Option<String>> {
        let (tx, rx) = oneshot::channel();
        self.send(StoreCommand::ToggleRotationDisabled {
            session_id,
            respond_to: tx,
        })
        .await?;
        rx.await.map_err(|_| DaemonError::ChannelClosed)?
    }

    pub async fn insert_project(&self, project: Project) -> Result<()> {
        // Project-scoped operations read the store immediately after creation.
        // A queue receipt is insufficient: acknowledge the committed write.
        let (tx, rx) = oneshot::channel();
        self.send(StoreCommand::InsertProject {
            project,
            respond_to: tx,
        })
        .await?;
        rx.await.map_err(|_| DaemonError::ChannelClosed)?
    }

    pub async fn update_project(&self, project: Project) -> Result<()> {
        self.send(StoreCommand::UpdateProjectRow { project }).await
    }

    pub async fn delete_project(&self, project_id: Uuid) -> Result<()> {
        self.send(StoreCommand::DeleteProject { project_id }).await
    }

    pub async fn unarchive_session(&self, session_id: Uuid) -> Result<Option<Session>> {
        let (tx, rx) = oneshot::channel();
        self.send(StoreCommand::UnarchiveSession {
            session_id,
            respond_to: tx,
        })
        .await?;
        rx.await.map_err(|_| DaemonError::ChannelClosed)?
    }

    pub async fn update_workflow_stage(
        &self,
        workflow_id: Uuid,
        stage: WorkflowStage,
        artifact_path: Option<String>,
    ) -> Result<()> {
        self.send(StoreCommand::UpdateWorkflowStage {
            workflow_id,
            stage,
            artifact_path,
        })
        .await
    }

    pub async fn update_session_workflow(
        &self,
        session_id: Uuid,
        workflow_id: Option<Uuid>,
    ) -> Result<Option<SessionWriteStamp>> {
        self.send_stamped(|respond_to| StoreCommand::UpdateSessionWorkflow {
            session_id,
            workflow_id,
            respond_to,
        })
        .await
    }

    pub async fn log_rotation_event(
        &self,
        session_id: Uuid,
        rotation_id: &str,
        phase: &str,
        event_type: &str,
        metadata: Option<String>,
    ) -> Result<()> {
        self.send(StoreCommand::InsertRotationEvent {
            session_id,
            rotation_id: rotation_id.to_string(),
            phase: phase.to_string(),
            event_type: event_type.to_string(),
            metadata,
        })
        .await
    }

    pub async fn insert_label(&self, label: rsi_common::types::SessionLabel) -> Result<()> {
        self.send(StoreCommand::InsertLabel { label }).await
    }

    pub async fn update_label(&self, label: rsi_common::types::SessionLabel) -> Result<()> {
        self.send(StoreCommand::UpdateLabelRow { label }).await
    }

    pub async fn delete_label(&self, label_id: Uuid) -> Result<()> {
        self.send(StoreCommand::DeleteLabel { label_id }).await
    }

    pub async fn insert_topology(&self, topology: rsi_common::types::Topology) -> Result<()> {
        let (respond_to, rx) = oneshot::channel();
        self.send(StoreCommand::InsertTopology {
            topology,
            respond_to,
        })
        .await?;
        rx.await.map_err(|_| DaemonError::ChannelClosed)?
    }

    pub async fn update_topology(&self, topology: rsi_common::types::Topology) -> Result<()> {
        let (respond_to, rx) = oneshot::channel();
        self.send(StoreCommand::UpdateTopologyRow {
            topology,
            respond_to,
        })
        .await?;
        rx.await.map_err(|_| DaemonError::ChannelClosed)?
    }

    pub async fn delete_topology(&self, topology_id: Uuid) -> Result<()> {
        let (respond_to, rx) = oneshot::channel();
        self.send(StoreCommand::DeleteTopology {
            topology_id,
            respond_to,
        })
        .await?;
        rx.await.map_err(|_| DaemonError::ChannelClosed)?
    }

    pub async fn update_session_label(
        &self,
        session_id: Uuid,
        group_id: Option<Uuid>,
    ) -> Result<Option<SessionWriteStamp>> {
        self.send_stamped(|respond_to| StoreCommand::UpdateSessionLabel {
            session_id,
            group_id,
            respond_to,
        })
        .await
    }

    pub async fn update_pending_archive(
        &self,
        session_id: Uuid,
        pending_archive: bool,
    ) -> Result<()> {
        self.send(StoreCommand::UpdatePendingArchive {
            session_id,
            pending_archive,
        })
        .await
    }

    pub async fn insert_session_summary(
        &self,
        summary: rsi_common::types::SessionSummary,
    ) -> Result<()> {
        self.send(StoreCommand::InsertSessionSummary { summary })
            .await
    }

    pub async fn update_retry_state(
        &self,
        session_id: Uuid,
        retry_attempt: Option<u8>,
        max_retries: Option<u8>,
    ) -> Result<()> {
        self.send(StoreCommand::UpdateRetryState {
            session_id,
            retry_attempt,
            max_retries,
        })
        .await
    }
}

fn spawn_persistence_worker(
    store: Arc<rsid_core::store_lock::Mutex<Store>>,
    mut rx: mpsc::Receiver<StoreCommand>,
    pending: Arc<AtomicUsize>,
    last_command_duration_ms: Arc<AtomicU64>,
) {
    tokio::spawn(async move {
        let mut metadata_failures = HashMap::<MetadataBarrierScope, String>::new();
        while let Some(command) = rx.recv().await {
            pending.fetch_sub(1, Ordering::SeqCst);
            let start = std::time::Instant::now();
            match command {
                StoreCommand::InsertSession { session } => {
                    if let Err(e) =
                        run_store_op(store.clone(), move |s| s.insert_session(&session)).await
                    {
                        tracing::error!(target: LOG_TARGET, error = %e, "Failed to persist session");
                    }
                }
                StoreCommand::Barrier {
                    metadata_scope,
                    respond_to,
                } => {
                    let result = metadata_scope
                        .and_then(|scope| metadata_failures.remove(&scope))
                        .map(|error| {
                            Err(DaemonError::Store(format!(
                                "metadata write before barrier failed: {error}"
                            )))
                        })
                        .unwrap_or(Ok(()));
                    let _ = respond_to.send(result);
                }
                StoreCommand::InsertEvent {
                    event,
                    provenance,
                    respond_to,
                } => {
                    let res = run_store_op(store.clone(), move |s| match provenance {
                        Some(provenance) => s.insert_event_with_provenance(&event, &provenance),
                        None => s.insert_event(&event),
                    })
                    .await;
                    let _ = respond_to.send(res);
                }
                StoreCommand::InsertSessionDiagnostic {
                    diagnostic,
                    respond_to,
                } => {
                    let res = run_store_op(store.clone(), move |s| {
                        s.insert_session_diagnostic(&diagnostic)
                    })
                    .await;
                    let _ = respond_to.send(res);
                }
                StoreCommand::ResolveAppServerApproval {
                    event,
                    target,
                    resolution,
                    respond_to,
                } => {
                    let res = run_store_op(store.clone(), move |s| {
                        let closed = s.resolve_appserver_approval(&event, &target, &resolution)?;
                        Ok((closed, s.appserver_approval_waiting(event.session_id)?))
                    })
                    .await;
                    let _ = respond_to.send(res);
                }
                StoreCommand::PublishAppServerApproval {
                    event,
                    target,
                    respond_to,
                } => {
                    let res = run_store_op(store.clone(), move |s| {
                        s.publish_appserver_approval(&event, &target)
                    })
                    .await;
                    let _ = respond_to.send(res);
                }
                StoreCommand::PublishQuestionEvent {
                    event,
                    provenance,
                    question,
                    respond_to,
                } => {
                    let res = run_store_op(store.clone(), move |s| {
                        s.publish_pending_question_event(&event, provenance.as_ref(), &question)
                    })
                    .await;
                    let _ = respond_to.send(res);
                }
                StoreCommand::UpdateSessionStatus { session_id, status } => {
                    if let Err(e) = run_store_op(store.clone(), move |s| {
                        s.update_session_status(session_id, status)
                    })
                    .await
                    {
                        tracing::error!(
                            target: LOG_TARGET,
                            error = %e,
                            session_id = %session_id,
                            "Failed to update session status"
                        );
                    }
                }
                StoreCommand::MarkSessionRunning { session_id } => {
                    match run_store_op(store.clone(), move |s| {
                        s.mark_session_running_unless_ended(session_id)
                    })
                    .await
                    {
                        Ok(true) => {}
                        Ok(false) => tracing::info!(
                            target: LOG_TARGET,
                            session_id = %session_id,
                            "Session ended before its monitor's Running write; kept its status (#277)"
                        ),
                        Err(e) => tracing::error!(
                            target: LOG_TARGET,
                            error = %e,
                            session_id = %session_id,
                            "Failed to mark session running"
                        ),
                    }
                }
                StoreCommand::UpdateTerminalSessionStatus {
                    session_id,
                    status,
                    cause,
                } => {
                    if let Err(e) = run_store_op(store.clone(), move |s| {
                        s.set_session_terminal_status(session_id, status, &cause)
                    })
                    .await
                    {
                        tracing::error!(
                            target: LOG_TARGET,
                            error = %e,
                            session_id = %session_id,
                            "Failed to update terminal session status"
                        );
                    }
                }
                StoreCommand::UpdateFailedAndStageAutofile {
                    session_id,
                    cause,
                    respond_to,
                } => {
                    let res = run_c5_store_op(store.clone(), move |s| {
                        s.update_failed_and_stage_c5_autofile(session_id, cause)
                    })
                    .await;
                    let _ = respond_to.send(res);
                }
                StoreCommand::ArchiveAndResolveAutofile {
                    session_id,
                    respond_to,
                } => {
                    let res = run_c5_store_op(store.clone(), move |s| {
                        s.archive_and_resolve_c5_autofile_pending(session_id)
                    })
                    .await;
                    let _ = respond_to.send(res);
                }
                StoreCommand::UpdatePendingQuestion {
                    session_id,
                    pending_question_json,
                } => {
                    if let Err(e) = run_store_op(store.clone(), move |s| {
                        s.update_session_pending_question_json(
                            session_id,
                            pending_question_json.as_deref(),
                        )
                    })
                    .await
                    {
                        tracing::warn!(
                            target: LOG_TARGET,
                            error = %e,
                            session_id = %session_id,
                            "Failed to persist pending question"
                        );
                    }
                }
                StoreCommand::UpdateSessionKind { session_id, kind } => {
                    if let Err(e) = run_store_op(store.clone(), move |s| {
                        s.update_session_kind(session_id, kind)
                    })
                    .await
                    {
                        tracing::warn!(
                            target: LOG_TARGET,
                            error = %e,
                            session_id = %session_id,
                            "Failed to update session kind"
                        );
                    }
                }
                StoreCommand::InsertContextSnapshot { session_id, tokens } => {
                    if let Err(e) = run_store_op(store.clone(), move |s| {
                        s.insert_context_snapshot(session_id, tokens)
                    })
                    .await
                    {
                        tracing::warn!(
                            target: LOG_TARGET,
                            error = %e,
                            session_id = %session_id,
                            "Failed to insert context snapshot"
                        );
                    }
                }
                StoreCommand::InsertTurnMetric { metric } => {
                    let sid = metric.session_id;
                    if let Err(e) =
                        run_store_op(store.clone(), move |s| s.insert_turn_metric(&metric)).await
                    {
                        tracing::warn!(
                            target: LOG_TARGET,
                            error = %e,
                            session_id = %sid,
                            "Failed to insert turn metric"
                        );
                    }
                }
                StoreCommand::AddResultOutputToTurnMetric {
                    session_id,
                    turn_number,
                    top_up,
                } => {
                    if let Err(e) = run_store_op(store.clone(), move |s| {
                        s.add_result_output_to_turn_metric(session_id, turn_number, top_up)
                    })
                    .await
                    {
                        tracing::warn!(
                            target: LOG_TARGET,
                            error = %e,
                            session_id = %session_id,
                            "Failed to add result output to turn metric"
                        );
                    }
                }
                StoreCommand::UpdateClaudeSessionId {
                    session_id,
                    claude_session_id,
                    respond_to,
                } => {
                    let result = run_store_op(store.clone(), move |s| {
                        s.update_claude_session_id(session_id, &claude_session_id)
                    })
                    .await;
                    if let Err(e) = &result {
                        tracing::warn!(
                            target: LOG_TARGET,
                            error = %e,
                            session_id = %session_id,
                            "Failed to update claude_session_id"
                        );
                    }
                    let _ = respond_to.send(result);
                }
                StoreCommand::UpdateSessionMetadata {
                    session,
                    include_model_and_context,
                    barrier_scope,
                    respond_to,
                } => {
                    let sid = session.id;
                    let result = run_store_op(store.clone(), move |s| {
                        if include_model_and_context {
                            s.update_session_metadata(&session)
                        } else {
                            s.update_session_snapshot_metadata(&session)
                        }
                    })
                    .await;
                    if let Err(e) = &result {
                        if let Some(scope) = barrier_scope {
                            metadata_failures
                                .entry(scope)
                                .or_insert_with(|| format!("session {sid}: {e}"));
                        }
                        tracing::warn!(
                            target: LOG_TARGET,
                            error = %e,
                            session_id = %sid,
                            "Failed to update session metadata"
                        );
                    }
                    let _ = respond_to.send(result);
                }
                StoreCommand::UpdateSessionProject {
                    session_id,
                    project_id,
                    respond_to,
                } => {
                    let result = run_store_op(store.clone(), move |s| {
                        s.update_session_project(session_id, project_id)
                    })
                    .await;
                    let _ = respond_to.send(stamp_or_warn(
                        result,
                        session_id,
                        "Failed to update session project",
                    ));
                }
                StoreCommand::UpdateSessionTitle {
                    session_id,
                    title,
                    respond_to,
                } => {
                    let result = run_store_op(store.clone(), move |s| {
                        s.update_session_title(session_id, &title)
                    })
                    .await;
                    let _ = respond_to.send(stamp_or_warn(
                        result,
                        session_id,
                        "Failed to persist session title",
                    ));
                }
                StoreCommand::FillSessionTitleIfAbsent {
                    session_id,
                    title,
                    respond_to,
                } => {
                    let res = run_store_op(store.clone(), move |s| {
                        s.fill_session_title_if_absent_stamped(session_id, &title)
                    })
                    .await;
                    let _ = respond_to.send(res);
                }
                StoreCommand::UpdateSessionDescription {
                    session_id,
                    description,
                    respond_to,
                } => {
                    let result = run_store_op(store.clone(), move |s| {
                        s.update_session_description(session_id, &description)
                    })
                    .await;
                    let _ = respond_to.send(stamp_or_warn(
                        result,
                        session_id,
                        "Failed to persist session description",
                    ));
                }
                StoreCommand::UpdateSessionRating {
                    session_id,
                    rating,
                    respond_to,
                } => {
                    let result = run_store_op(store.clone(), move |s| {
                        s.update_session_rating(session_id, rating)
                    })
                    .await;
                    let _ = respond_to.send(stamp_or_warn(
                        result,
                        session_id,
                        "Failed to persist session rating",
                    ));
                }
                StoreCommand::UpdateSessionActiveTask {
                    session_id,
                    active_task,
                    respond_to,
                } => {
                    let result = run_store_op(store.clone(), move |s| {
                        s.update_session_active_task(session_id, active_task.as_deref())
                    })
                    .await;
                    let _ = respond_to.send(stamp_or_warn(
                        result,
                        session_id,
                        "Failed to persist session active_task",
                    ));
                }
                StoreCommand::SoftDeleteSession {
                    session_id,
                    respond_to,
                } => {
                    let res =
                        run_store_op(store.clone(), move |s| s.soft_delete_session(session_id))
                            .await;
                    let _ = respond_to.send(res);
                }
                StoreCommand::PurgeSession {
                    session_id,
                    respond_to,
                } => {
                    let res =
                        run_store_op(store.clone(), move |s| s.purge_session(session_id)).await;
                    let _ = respond_to.send(res);
                }
                StoreCommand::UndeleteSession {
                    session_id,
                    respond_to,
                } => {
                    let res =
                        run_store_op(store.clone(), move |s| s.undelete_session(session_id)).await;
                    let _ = respond_to.send(res);
                }
                StoreCommand::TogglePin {
                    session_id,
                    respond_to,
                } => {
                    let res =
                        run_store_op(store.clone(), move |s| s.toggle_session_pin(session_id))
                            .await;
                    let _ = respond_to.send(res);
                }
                StoreCommand::ToggleRotationDisabled {
                    session_id,
                    respond_to,
                } => {
                    let res = run_store_op(store.clone(), move |s| {
                        s.toggle_session_rotation_disabled(session_id)
                    })
                    .await;
                    let _ = respond_to.send(res);
                }
                StoreCommand::InsertProject {
                    project,
                    respond_to,
                } => {
                    let res =
                        run_store_op(store.clone(), move |s| s.insert_project(&project)).await;
                    let _ = respond_to.send(res);
                }
                StoreCommand::UpdateProjectRow { project } => {
                    let pid = project.id;
                    if let Err(e) =
                        run_store_op(store.clone(), move |s| s.update_project(&project)).await
                    {
                        tracing::error!(target: LOG_TARGET, project_id = %pid, error = %e, "Failed to update project");
                    }
                }
                StoreCommand::DeleteProject { project_id } => {
                    if let Err(e) =
                        run_store_op(store.clone(), move |s| s.delete_project(project_id)).await
                    {
                        tracing::error!(target: LOG_TARGET, project_id = %project_id, error = %e, "Failed to delete project");
                    }
                }
                StoreCommand::UnarchiveSession {
                    session_id,
                    respond_to,
                } => {
                    let res =
                        run_store_op(store.clone(), move |s| s.unarchive_session(session_id)).await;
                    let _ = respond_to.send(res);
                }
                StoreCommand::UpdateWorkflowStage {
                    workflow_id,
                    stage,
                    artifact_path,
                } => {
                    if let Err(e) = run_store_op(store.clone(), move |s| {
                        s.update_workflow_stage(workflow_id, stage, artifact_path.as_deref())
                    })
                    .await
                    {
                        tracing::warn!(
                            target: LOG_TARGET,
                            workflow_id = %workflow_id,
                            error = %e,
                            "Failed to update workflow stage"
                        );
                    }
                }
                StoreCommand::UpdateSessionWorkflow {
                    session_id,
                    workflow_id,
                    respond_to,
                } => {
                    let result = run_store_op(store.clone(), move |s| {
                        s.update_session_workflow(session_id, workflow_id)
                    })
                    .await;
                    let _ = respond_to.send(stamp_or_warn(
                        result,
                        session_id,
                        "Failed to update session workflow_id",
                    ));
                }
                StoreCommand::InsertRotationEvent {
                    session_id,
                    rotation_id,
                    phase,
                    event_type,
                    metadata,
                } => {
                    if let Err(e) = run_store_op(store.clone(), move |s| {
                        s.insert_rotation_event(
                            session_id,
                            &rotation_id,
                            &phase,
                            &event_type,
                            metadata.as_deref(),
                        )
                    })
                    .await
                    {
                        tracing::warn!(target: LOG_TARGET, error = %e, "Failed to insert rotation event");
                    }
                }
                StoreCommand::InsertLabel { label } => {
                    if let Err(e) =
                        run_store_op(store.clone(), move |s| s.insert_label(&label)).await
                    {
                        tracing::error!(target: LOG_TARGET, error = %e, "Failed to insert label");
                    }
                }
                StoreCommand::UpdateLabelRow { label } => {
                    if let Err(e) =
                        run_store_op(store.clone(), move |s| s.update_label(&label)).await
                    {
                        tracing::error!(target: LOG_TARGET, error = %e, "Failed to update label");
                    }
                }
                StoreCommand::DeleteLabel { label_id } => {
                    if let Err(e) =
                        run_store_op(store.clone(), move |s| s.delete_label(label_id)).await
                    {
                        tracing::error!(target: LOG_TARGET, label_id = %label_id, error = %e, "Failed to delete label");
                    }
                }
                StoreCommand::InsertTopology {
                    topology,
                    respond_to,
                } => {
                    let result =
                        run_store_op(store.clone(), move |s| s.insert_topology(&topology)).await;
                    if let Err(e) = &result {
                        tracing::error!(target: LOG_TARGET, error = %e, "Failed to insert topology");
                    }
                    let _ = respond_to.send(result);
                }
                StoreCommand::UpdateTopologyRow {
                    topology,
                    respond_to,
                } => {
                    let result =
                        run_store_op(store.clone(), move |s| s.update_topology(&topology)).await;
                    if let Err(e) = &result {
                        tracing::error!(target: LOG_TARGET, error = %e, "Failed to update topology");
                    }
                    let _ = respond_to.send(result);
                }
                StoreCommand::DeleteTopology {
                    topology_id,
                    respond_to,
                } => {
                    let result =
                        run_store_op(store.clone(), move |s| s.delete_topology(topology_id)).await;
                    if let Err(e) = &result {
                        tracing::error!(target: LOG_TARGET, topology_id = %topology_id, error = %e, "Failed to delete topology");
                    }
                    let _ = respond_to.send(result);
                }
                StoreCommand::UpdateSessionLabel {
                    session_id,
                    group_id,
                    respond_to,
                } => {
                    let result = run_store_op(store.clone(), move |s| {
                        s.update_session_label(session_id, group_id)
                    })
                    .await;
                    let _ = respond_to.send(stamp_or_warn(
                        result,
                        session_id,
                        "Failed to update session label",
                    ));
                }
                StoreCommand::UpdatePendingArchive {
                    session_id,
                    pending_archive,
                } => {
                    if let Err(e) = run_store_op(store.clone(), move |s| {
                        s.update_pending_archive(session_id, pending_archive)
                    })
                    .await
                    {
                        tracing::warn!(
                            target: LOG_TARGET,
                            error = %e,
                            session_id = %session_id,
                            "Failed to update pending_archive"
                        );
                    }
                }
                StoreCommand::InsertSessionSummary { summary } => {
                    let sid = summary.session_id;
                    if let Err(e) =
                        run_store_op(store.clone(), move |s| s.insert_session_summary(&summary))
                            .await
                    {
                        tracing::warn!(
                            target: LOG_TARGET,
                            error = %e,
                            session_id = %sid,
                            "Failed to insert session summary"
                        );
                    }
                }
                StoreCommand::UpdateRetryState {
                    session_id,
                    retry_attempt,
                    max_retries,
                } => {
                    if let Err(e) = run_store_op(store.clone(), move |s| {
                        s.update_retry_state(session_id, retry_attempt, max_retries)
                    })
                    .await
                    {
                        tracing::warn!(
                            target: LOG_TARGET,
                            error = %e,
                            session_id = %session_id,
                            "Failed to persist retry state"
                        );
                    }
                }
                StoreCommand::MarkSandboxPurged { session_id } => {
                    if let Err(e) =
                        run_store_op(store.clone(), move |s| s.mark_sandbox_purged(session_id))
                            .await
                    {
                        tracing::warn!(
                            target: LOG_TARGET,
                            error = %e,
                            session_id = %session_id,
                            "Failed to tombstone sandbox metadata after destroy"
                        );
                    }
                }
            }
            let elapsed_ms = start.elapsed().as_millis() as u64;
            last_command_duration_ms.store(elapsed_ms, Ordering::Relaxed);
            if elapsed_ms >= 100 {
                let holder = crate::store_lock::contention_since(start);
                tracing::warn!(
                    target: LOG_TARGET,
                    elapsed_ms,
                    lock_holder = holder
                        .map_or(crate::store_lock::Label::Explicit("none"), |holder| holder
                            .label)
                        .to_string()
                        .as_str(),
                    lock_holder_held_ms = holder.map_or(0, |holder| holder.held_ms),
                    "persistence worker: slow command detected"
                );
            }
        }
    });
}

/// The stamp a session-metadata write answers with (#257): its own stamp, or
/// `None` after logging the failure the fire-and-forget arm used to log.
fn stamp_or_warn(
    result: Result<Option<SessionWriteStamp>>,
    session_id: Uuid,
    failure: &'static str,
) -> Option<SessionWriteStamp> {
    match result {
        Ok(stamp) => stamp,
        Err(e) => {
            tracing::warn!(target: LOG_TARGET, error = %e, session_id = %session_id, "{failure}");
            None
        }
    }
}

#[track_caller]
pub fn run_store_op<F, T>(
    store: Arc<rsid_core::store_lock::Mutex<Store>>,
    op: F,
) -> impl std::future::Future<Output = Result<T>>
where
    F: FnOnce(&mut Store) -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    let label = crate::store_lock::Label::Caller(std::panic::Location::caller());
    async move {
        rsid_core::loop_stats::spawn_blocking("persistence_store_op", move || {
            crate::store_lock::run_timed_blocking_with_label(&store, label, op)
        })
        .await
        .map_err(|e| DaemonError::Process(format!("Store worker join error: {e}")))?
    }
}

#[track_caller]
fn run_c5_store_op<F, T>(
    store: Arc<rsid_core::store_lock::Mutex<Store>>,
    op: F,
) -> impl std::future::Future<Output = crate::store::daemon_settings::C5TransitionResult<T>>
where
    F: FnOnce(&mut Store) -> crate::store::daemon_settings::C5TransitionResult<T> + Send + 'static,
    T: Send + 'static,
{
    let caller = std::panic::Location::caller();
    async move {
        rsid_core::loop_stats::spawn_blocking("persistence_c5_store_op", move || {
            op(&mut store.blocking_lock_at(caller))
        })
        .await
        .map_err(|source| {
            crate::store::daemon_settings::C5TransitionError::Retryable {
                operation: "persistence_store_worker_join",
                source: DaemonError::Process(format!("Store worker join error: {source}")),
            }
        })?
    }
}

// #9520: these tests use the store's test fixtures (`rsid-store/test-seam`), which
// must not be in the binary the daemon's tests drive, so they are behind a
// feature that nothing enables by default.
#[cfg(all(test, feature = "persistence-tests"))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn store_worker_hold_names_the_persistence_call_site_9145() {
        let store = Arc::new(crate::store_lock::Mutex::new(
            Store::open_in_memory().unwrap(),
        ));
        let inside = Arc::clone(&store);
        let line = line!() + 1;
        let holder = run_store_op(store, move |_| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
            loop {
                let snapshot = crate::store_lock::holder_snapshot(&inside);
                if !snapshot.starts_with("<holder table busy>")
                    || std::time::Instant::now() >= deadline
                {
                    return Ok(snapshot);
                }
                std::thread::yield_now();
            }
        })
        .await
        .unwrap();
        assert!(
            holder.contains(&format!("persistence.rs:{line} ")),
            "{holder}"
        );
    }
    use rsi_common::provider_capabilities::{
        CapabilityConfidence, CapabilityEvidence, CapabilitySource, ContextCapacity,
        ResolvedContextBudget,
    };
    use rsi_common::types::{ContextUsageConfidence, SessionProvider};
    use std::path::PathBuf;

    fn context_budget(active_tokens: u64, source: CapabilitySource) -> ResolvedContextBudget {
        let confidence = match source {
            CapabilitySource::RuntimeTelemetry | CapabilitySource::Configured => {
                CapabilityConfidence::Authoritative
            }
            CapabilitySource::OfficialDocumentation | CapabilitySource::ProviderCatalog => {
                CapabilityConfidence::Verified
            }
            CapabilitySource::RepositoryFallback | CapabilitySource::LegacyUnverified => {
                CapabilityConfidence::Degraded
            }
        };
        ResolvedContextBudget {
            active_tokens,
            capacity: ContextCapacity::default(),
            evidence: CapabilityEvidence {
                source,
                source_version: Some("codex-cli 0.155.1".to_string()),
                source_digest: Some(format!("sha256:{}", "a".repeat(64))),
                observed_at: Some(
                    "2026-09-02T12:34:56.123456789Z"
                        .parse()
                        .expect("fixed provenance timestamp"),
                ),
                confidence,
            },
        }
    }

    fn test_session(session_id: Uuid) -> Session {
        let now = chrono::Utc::now() - chrono::Duration::seconds(1);
        Session {
            context_fill_pct: None,
            usage_limit_hold_until: None,
            id: session_id,
            provider: SessionProvider::Codex,
            claude_session_id: None,
            query: "h2 model durability".to_string(),
            title: Some("unrelated title".to_string()),
            agent_role: None,
            epic_spawn_ordinal: None,
            description: None,
            short_summary: None,
            pending_question: None,
            pending_archive: false,
            working_dir: PathBuf::from("/tmp/rsi-h2-model-durability"),
            git_branch: Some("main".to_string()),
            status: SessionStatus::Running,
            project_id: None,
            pinned_at: None,
            testing_needed_at: None,
            rotation_disabled_at: None,
            session_kind: SessionKind::Task,
            created_at: now,
            updated_at: now,
            cost_usd: None,
            duration_ms: None,
            num_turns: None,
            model: Some("old-model".to_string()),
            input_tokens: None,
            output_tokens: None,
            context_window: Some(1),
            resolved_context_budget: Some(context_budget(1, CapabilitySource::Configured)),
            total_input_tokens: None,
            total_prompt_tokens: None,
            total_output_tokens: None,
            total_cache_creation_tokens: None,
            total_cache_read_tokens: None,
            stop_reason: None,
            continued_from: None,
            context_usage_confidence: ContextUsageConfidence::Missing,
            daemon_input_tokens: None,
            daemon_output_tokens: None,
            handoff_filepath: None,
            active_task: None,
            group_id: None,
            pipeline_artifact: None,
            workflow_id: None,
            workflow_id_override: None,
            rotation_depth: 0,
            retry_attempt: None,
            max_retries: None,
            effort: None,
            issue_identifier: None,
            issue_url: None,
            issue_tracker_id: None,
            scheduled_job_id: None,
            rating: None,
            harness_version_hash: None,
            test_passed: None,
            clippy_passed: None,
            turn_count: None,
            retry_count: None,
            approval_wait_ms: Some(0),
            approval_started_at: None,
            work_time_ms: None,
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

    async fn store_with_session() -> (
        Arc<rsid_core::store_lock::Mutex<Store>>,
        tempfile::TempDir,
        Session,
    ) {
        let dir = tempfile::tempdir().expect("create persistence test directory");
        let store = Arc::new(rsid_core::store_lock::Mutex::new(
            Store::open_test_fixture(&dir.path().join("seed.db"))
                .expect("open persistence test store"),
        ));
        let session = test_session(Uuid::new_v4());
        store
            .lock()
            .await
            .insert_session(&session)
            .expect("insert persistence test session");
        (store, dir, session)
    }

    #[tokio::test]
    async fn insert_project_waits_for_commit_and_reports_write_failure() {
        let (store, _dir, _) = store_with_session().await;
        let (tx, rx) = mpsc::channel(1);
        let handle = PersistenceHandle {
            tx,
            pending: Arc::new(AtomicUsize::new(0)),
            last_command_duration_ms: Arc::new(AtomicU64::new(0)),
            capacity: 1,
        };
        let now = chrono::Utc::now();
        let project = Project {
            id: Uuid::new_v4(),
            name: "Acknowledged project".to_string(),
            path: None,
            description: None,
            color: Project::DEFAULT_COLOR.to_string(),
            context_files: None,
            created_at: now,
            updated_at: now,
        };
        let insert = handle.insert_project(project.clone());
        tokio::pin!(insert);
        // No worker exists yet: enqueueing cannot mean the row committed.
        assert!(
            futures::poll!(insert.as_mut()).is_pending(),
            "project creation returned before the persistence worker committed it"
        );
        spawn_persistence_worker(
            store.clone(),
            rx,
            handle.pending.clone(),
            handle.last_command_duration_ms.clone(),
        );
        insert.await.expect("acknowledged project insert");
        let persisted = store
            .lock()
            .await
            .get_project(project.id)
            .expect("read immediately after acknowledgement")
            .expect("acknowledged project is committed");
        assert_eq!(persisted.name, project.name);
        handle
            .insert_project(project)
            .await
            .expect_err("duplicate project insertion must report the store failure");
    }

    /// #277: the monitor's start-of-turn `Running` write is queued. When a
    /// writer that goes straight to the Store ends the session before the
    /// queue applies it, the row keeps that end state; a new turn, which
    /// writes `Starting` through the same queue first, still becomes `Running`.
    #[tokio::test]
    async fn queued_running_write_keeps_an_ended_status_and_a_new_turn_still_runs() {
        let (store, _dir, session) = store_with_session().await;
        let ended = [
            SessionStatus::Completed,
            SessionStatus::Failed,
            SessionStatus::Interrupted,
            SessionStatus::Archived,
            SessionStatus::Deleted,
        ];
        let (tx, rx) = mpsc::channel(16);
        let handle = PersistenceHandle {
            tx,
            pending: Arc::new(AtomicUsize::new(0)),
            last_command_duration_ms: Arc::new(AtomicU64::new(0)),
            capacity: 16,
        };
        // No worker yet, so the monitor's write waits in the queue while the
        // session ends through the Store directly.
        handle.mark_running(session.id).await.unwrap();
        store
            .lock()
            .await
            .update_session_status(session.id, SessionStatus::Completed)
            .unwrap();
        spawn_persistence_worker(
            store.clone(),
            rx,
            handle.pending.clone(),
            handle.last_command_duration_ms.clone(),
        );
        handle.barrier().await.unwrap();
        let status = |store: &Store| store.get_session(session.id).unwrap().unwrap().status;
        assert_eq!(status(&*store.lock().await), SessionStatus::Completed);

        for end in ended {
            store
                .lock()
                .await
                .conn
                .execute(
                    "UPDATE sessions SET status=?2 WHERE id=?1",
                    rusqlite::params![session.id.to_string(), format!("{end:?}")],
                )
                .unwrap();
            handle.mark_running(session.id).await.unwrap();
            handle.barrier().await.unwrap();
            assert_eq!(status(&*store.lock().await), end);
        }

        // A new turn (launch, continue, rotation) writes Starting first, and
        // the monitor's write then moves the row to Running as before.
        handle
            .update_status(session.id, SessionStatus::Starting)
            .await
            .unwrap();
        handle.mark_running(session.id).await.unwrap();
        handle.barrier().await.unwrap();
        assert_eq!(status(&*store.lock().await), SessionStatus::Running);
    }

    #[tokio::test]
    async fn c4a_context_tuple_compare_and_swap_reports_closed_queue() {
        let (store, _dir, original) = store_with_session().await;
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let handle = PersistenceHandle {
            tx,
            pending: Arc::new(AtomicUsize::new(0)),
            last_command_duration_ms: Arc::new(AtomicU64::new(0)),
            capacity: 1,
        };

        let error = handle
            .compare_and_update_session_model(
                store.clone(),
                original.id,
                original.model.clone(),
                original.context_window,
                original.resolved_context_budget.clone(),
                Some("new-model".to_string()),
                Some(262_144),
                Some(context_budget(262_144, CapabilitySource::RuntimeTelemetry)),
            )
            .await
            .expect_err("closed queue must fail before focused write");
        assert!(matches!(error, DaemonError::ChannelClosed));

        let persisted = store
            .lock()
            .await
            .get_session(original.id)
            .expect("load model after closed queue")
            .expect("focused model session remains");
        assert_eq!(persisted.model, original.model);
        assert_eq!(persisted.context_window, original.context_window);
        assert_eq!(
            persisted.resolved_context_budget,
            original.resolved_context_budget
        );
    }

    #[tokio::test]
    async fn c4a_context_tuple_compare_and_swap_rejects_stale_generation() {
        let (store, _dir, original) = store_with_session().await;
        let handle = PersistenceHandle::new(store.clone());
        let runtime = context_budget(258_400, CapabilitySource::RuntimeTelemetry);

        assert!(
            handle
                .compare_and_update_session_model(
                    store.clone(),
                    original.id,
                    original.model.clone(),
                    original.context_window,
                    original.resolved_context_budget.clone(),
                    original.model.clone(),
                    Some(runtime.active_tokens),
                    Some(runtime.clone()),
                )
                .await
                .expect("current generation owns the tuple")
        );

        let stale_replacement = context_budget(300_000, CapabilitySource::Configured);
        assert!(
            !handle
                .compare_and_update_session_model(
                    store.clone(),
                    original.id,
                    original.model.clone(),
                    original.context_window,
                    original.resolved_context_budget.clone(),
                    original.model.clone(),
                    Some(stale_replacement.active_tokens),
                    Some(stale_replacement),
                )
                .await
                .expect("stale generation is rejected without mutation")
        );

        let persisted = store
            .lock()
            .await
            .get_session(original.id)
            .expect("load fenced context tuple")
            .expect("session remains");
        assert_eq!(persisted.context_window, Some(258_400));
        assert_eq!(persisted.resolved_context_budget, Some(runtime));
    }

    #[tokio::test]
    async fn c4a_context_tuple_write_failure_rolls_back_value_and_provenance() {
        let (store, _dir, original) = store_with_session().await;
        let handle = PersistenceHandle::new(store.clone());
        let runtime = context_budget(258_400, CapabilitySource::RuntimeTelemetry);
        store
            .lock()
            .await
            .conn
            .execute_batch(
                "CREATE TRIGGER c4a_context_tuple_fail_update\n\
                 BEFORE UPDATE OF context_window ON sessions\n\
                 BEGIN SELECT RAISE(ABORT, 'c4a injected context tuple failure'); END;",
            )
            .expect("install isolated context-tuple trigger");

        let error = handle
            .compare_and_update_session_model(
                store.clone(),
                original.id,
                original.model.clone(),
                original.context_window,
                original.resolved_context_budget.clone(),
                original.model.clone(),
                Some(runtime.active_tokens),
                Some(runtime),
            )
            .await
            .expect_err("injected tuple write must fail atomically");
        assert!(
            error
                .to_string()
                .contains("c4a injected context tuple failure")
        );

        let persisted = store
            .lock()
            .await
            .get_session(original.id)
            .expect("load rolled-back tuple")
            .expect("session remains");
        assert_eq!(persisted.context_window, original.context_window);
        assert_eq!(
            persisted.resolved_context_budget,
            original.resolved_context_budget
        );
    }

    #[tokio::test]
    async fn failed_metadata_write_fails_its_ack_and_next_barrier_then_allows_recovery() {
        let (store, _dir, original) = store_with_session().await;
        let handle = PersistenceHandle::new(store.clone());
        let mut invalid = original.clone();
        invalid.context_window = Some(0);
        invalid.permission_denial_count = Some(4);

        let write_error = handle
            .update_final_session_metadata(invalid)
            .await
            .expect_err("invalid metadata must fail its acknowledged write");
        assert!(matches!(write_error, DaemonError::InvalidParam(_)));
        let barrier_error = handle
            .barrier_for_final_session_metadata(original.id)
            .await
            .expect_err("barrier must report the preceding failed write");
        assert!(
            barrier_error
                .to_string()
                .contains("metadata write before barrier failed")
        );
        let persisted = store
            .lock()
            .await
            .get_session(original.id)
            .unwrap()
            .unwrap();
        assert_eq!(persisted.context_window, original.context_window);
        assert_eq!(persisted.permission_denial_count, None);

        let mut corrected = original.clone();
        corrected.context_window = Some(2);
        corrected.resolved_context_budget = Some(context_budget(2, CapabilitySource::Configured));
        corrected.permission_denial_count = Some(4);
        handle
            .update_final_session_metadata(corrected)
            .await
            .unwrap();
        handle
            .barrier_for_final_session_metadata(original.id)
            .await
            .unwrap();
        let persisted = store
            .lock()
            .await
            .get_session(original.id)
            .unwrap()
            .unwrap();
        assert_eq!(persisted.context_window, Some(2));
        assert_eq!(persisted.permission_denial_count, Some(4));
    }

    #[tokio::test]
    async fn metadata_failures_do_not_poison_unrelated_barriers_or_sessions() {
        let (store, _dir, original) = store_with_session().await;
        let mut other = original.clone();
        other.id = Uuid::new_v4();
        assert!(store.lock().await.insert_session(&other).is_ok());
        let handle = PersistenceHandle::new(store);

        let mut invalid_snapshot = original.clone();
        invalid_snapshot.context_window = Some(0);
        assert!(
            handle
                .update_session_metadata(invalid_snapshot)
                .await
                .is_err()
        );
        assert!(handle.barrier().await.is_ok());
        assert!(
            handle
                .barrier_for_final_session_metadata(original.id)
                .await
                .is_ok()
        );

        let mut invalid_final = original.clone();
        invalid_final.context_window = Some(0);
        assert!(
            handle
                .update_final_session_metadata(invalid_final)
                .await
                .is_err()
        );
        assert!(handle.barrier().await.is_ok());
        assert!(
            handle
                .barrier_for_final_session_metadata(other.id)
                .await
                .is_ok()
        );
        assert!(
            handle
                .barrier_for_final_session_metadata(original.id)
                .await
                .is_err()
        );
    }

    #[test]
    fn c4a_runtime_context_tuple_survives_database_reopen() {
        let directory = tempfile::tempdir().expect("create reopen directory");
        let database = directory.path().join("context-budget.db");
        let original = test_session(Uuid::new_v4());
        let runtime = context_budget(258_400, CapabilitySource::RuntimeTelemetry);
        {
            let store = Store::open_test_fixture(&database).expect("open initial store");
            store.insert_session(&original).expect("insert session");
            assert!(
                store
                    .compare_and_update_session_model(
                        original.id,
                        original.model.as_deref(),
                        original.context_window,
                        original.resolved_context_budget.as_ref(),
                        original.model.as_deref(),
                        Some(runtime.active_tokens),
                        Some(&runtime),
                    )
                    .expect("persist runtime tuple")
            );
        }

        let reopened = Store::open(&database).expect("reopen store");
        let loaded = reopened
            .get_session(original.id)
            .expect("read reopened session")
            .expect("session survived reopen");
        assert_eq!(loaded.context_window, Some(258_400));
        assert_eq!(loaded.resolved_context_budget, Some(runtime));
    }

    #[test]
    fn configured_raw_window_survives_runtime_cas_and_database_reopen() {
        let directory = tempfile::tempdir().expect("create configured reopen directory");
        let database = directory.path().join("configured-context-budget.db");
        let original = test_session(Uuid::new_v4());
        let mut configured = context_budget(380_000, CapabilitySource::Configured);
        configured.capacity.configured_tokens = Some(400_000);
        let mut runtime = context_budget(380_000, CapabilitySource::RuntimeTelemetry);
        runtime.capacity.configured_tokens = Some(400_000);
        {
            let store = Store::open_test_fixture(&database).expect("open initial store");
            store.insert_session(&original).expect("insert session");
            assert!(
                store
                    .compare_and_update_session_model(
                        original.id,
                        original.model.as_deref(),
                        original.context_window,
                        original.resolved_context_budget.as_ref(),
                        original.model.as_deref(),
                        Some(configured.active_tokens),
                        Some(&configured),
                    )
                    .expect("persist configured tuple")
            );
            assert!(
                store
                    .compare_and_update_session_model(
                        original.id,
                        original.model.as_deref(),
                        Some(configured.active_tokens),
                        Some(&configured),
                        original.model.as_deref(),
                        Some(runtime.active_tokens),
                        Some(&runtime),
                    )
                    .expect("persist runtime tuple")
            );
        }

        let reopened = Store::open(&database).expect("reopen configured store");
        let loaded = reopened
            .get_session(original.id)
            .expect("read configured session")
            .expect("configured session survived reopen");
        assert_eq!(loaded.context_window, Some(380_000));
        assert_eq!(loaded.resolved_context_budget, Some(runtime));
    }

    #[tokio::test]
    async fn diagnostic_recording_uses_ordered_persistence_worker() {
        let store = Store::open_in_memory().expect("open store");
        let session_id = Uuid::new_v4();
        store
            .insert_session(&test_session(session_id))
            .expect("insert session");
        store
            .install_session_diagnostics_schema_for_test()
            .expect("install diagnostics schema");

        let store = Arc::new(rsid_core::store_lock::Mutex::new(store));
        let persistence = PersistenceHandle::new(Arc::clone(&store));
        persistence
            .record_session_diagnostic(
                session_id,
                rsi_common::types::SessionDiagnosticLevelV1::Warn,
                "Session rotation deadline expired",
            )
            .await;
        persistence
            .record_session_diagnostic(
                session_id,
                rsi_common::types::SessionDiagnosticLevelV1::Error,
                "CodexAppServer handshake failed",
            )
            .await;

        let diagnostics = store
            .lock()
            .await
            .list_session_diagnostics(session_id, None, 10)
            .expect("read persisted diagnostic");
        assert_eq!(diagnostics.len(), 2);
        assert_eq!(diagnostics[0].session_id, session_id);
        assert_eq!(
            diagnostics[0].level,
            rsi_common::types::SessionDiagnosticLevelV1::Warn
        );
        assert_eq!(
            diagnostics[1].level,
            rsi_common::types::SessionDiagnosticLevelV1::Error
        );
        assert_eq!(diagnostics[0].message, "Session rotation deadline expired");
        assert_eq!(diagnostics[1].message, "CodexAppServer handshake failed");
    }
}
