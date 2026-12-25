//! Responsive TUI bootstrap coordination.
//!
//! Startup and reconnect have exactly three bounded jobs: one essential
//! handshake, one session snapshot, and one sandbox-storage preview. Operator
//! config/usage refreshes are separately fenced post-readiness work; they do
//! not join startup cardinality or alter launch readiness. Tasks only perform
//! I/O; all application state is applied by the main event-loop task.

use super::App;
use crate::client::DaemonClient;
use chrono::{DateTime, Utc};
use rsi_common::model_control::ModelControlStatusReport;
use rsi_common::rpc::{DaemonCapabilities, HealthStatusResponse};
use rsi_common::sandbox_storage::{
    SandboxBuildCacheReclaimReport, SandboxBuildCacheReclaimSkipReason,
};
use rsi_common::types::{Project, Session, SessionLabel, UsageStats};
use serde_json::Value;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use uuid::Uuid;

const BOOTSTRAP_RESULT_CAPACITY: usize = 8;
const BOOTSTRAP_RETRY_DELAY: Duration = Duration::from_secs(1);
const OPTIONAL_REFRESH_TIMEOUT: Duration = Duration::from_secs(3);
/// Deadline for each essential handshake step. Longer than the optional
/// refreshes because nothing works until it succeeds, so a false timeout on a
/// loaded daemon costs a whole retry: `GetDaemonConfig` measured 191 ms on 43 KB
/// and this leaves room for about 50 times that.
const HANDSHAKE_STEP_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) fn build_skew_warning(tui: &str, daemon: Option<&str>) -> Option<String> {
    let daemon = daemon?;
    if [tui, daemon]
        .iter()
        .any(|sha| sha.is_empty() || *sha == "unknown")
        || tui == daemon
    {
        return None;
    }
    Some(format!(
        "TUI build {} differs from daemon {}. Restart with {}.",
        tui,
        daemon,
        rsi_common::identity::CLI_BINARY,
    ))
}

fn reconcile_memory_owner(
    settings: &mut crate::settings::UserSettings,
    json: &Value,
) -> Option<String> {
    if settings.memory_owner_migrated {
        return None;
    }
    let differing = [
        ("memory_enabled", serde_json::json!(settings.memory_enabled)),
        ("dream_enabled", serde_json::json!(settings.dream_enabled)),
        (
            "dream_observation_threshold",
            serde_json::json!(settings.observation_threshold),
        ),
        (
            "dream_cooldown_secs",
            serde_json::json!(settings.dream_cooldown_secs),
        ),
    ]
    .into_iter()
    .filter_map(|(field, local)| {
        json.get(field)
            .filter(|daemon| **daemon != local)
            .map(|daemon| format!("{field}={daemon}"))
    })
    .collect::<Vec<_>>();
    settings.memory_owner_migrated = true;
    (!differing.is_empty()).then(|| {
        format!(
            "Memory/dream settings now live in the daemon — kept daemon values: {}",
            differing.join(", ")
        )
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BootstrapComponentState {
    Pending,
    Loading,
    Ready,
    Error(String),
}

pub(crate) use rsi_tui_base::types::SandboxStorageStatus;

pub(crate) struct HandshakeSuccess {
    client: DaemonClient,
    capabilities: DaemonCapabilities,
    compatibility_fallback: bool,
    daemon_info: Option<rsi_common::agent_daemon_info::DaemonInfoV1>,
    health: Result<HealthStatusResponse, String>,
    /// The sessions the health answer names as preserved at start-up; `None`
    /// when that read failed.
    startup_preserved: Option<Vec<crate::client::PreservedStartupSession>>,
    config: Result<Value, String>,
}

/// Why a handshake attempt failed. Both retry; they differ in what the operator
/// is told and in whether starting a daemon could help.
pub(crate) enum HandshakeFailure {
    /// The socket could not be reached.
    Unreachable(String),
    /// A step outlived its deadline: the daemon is there but not answering.
    Busy { seconds: u64 },
}

pub(crate) struct SessionSnapshot {
    sessions: Vec<Session>,
}

pub(crate) struct SnapshotMetadata {
    projects: Result<Vec<Project>, String>,
    labels: Result<Vec<SessionLabel>, String>,
}

pub(crate) enum BootstrapEvent {
    DaemonBusy {
        attempt: u64,
        seconds: u64,
    },
    TargetPoolStatus(Result<rsi_common::target_pool::TargetPoolStatus, String>),
    Handshake {
        attempt: u64,
        result: Result<HandshakeSuccess, HandshakeFailure>,
    },
    SessionSnapshot {
        attempt: u64,
        result: Result<SessionSnapshot, String>,
    },
    SnapshotMetadata {
        attempt: u64,
        metadata: SnapshotMetadata,
    },
    SnapshotUsageStatus {
        attempt: u64,
        generation: u64,
        usage: Result<UsageStats, String>,
        model_control: Result<ModelControlStatusReport, String>,
        efficiency: Result<rsi_common::rpc::EfficiencyMetricsResponse, String>,
    },
    UsageRefresh {
        attempt: u64,
        generation: u64,
        usage: Result<UsageStats, String>,
        model_control: Result<ModelControlStatusReport, String>,
        efficiency: Result<rsi_common::rpc::EfficiencyMetricsResponse, String>,
    },
    SnapshotFinished {
        attempt: u64,
    },
    StorageStatus {
        generation: u64,
        result: Result<SandboxBuildCacheReclaimReport, String>,
    },
    DaemonConfigRefresh {
        attempt: u64,
        generation: u64,
        result: Result<Value, String>,
    },
}

/// Owns bootstrap task cardinality, retry state, and process-local freshness.
pub(crate) struct BootstrapCoordinator {
    tx: mpsc::Sender<BootstrapEvent>,
    rx: mpsc::Receiver<BootstrapEvent>,
    started_at: Instant,
    attempt: u64,
    handshake_handle: Option<JoinHandle<()>>,
    snapshot_handle: Option<JoinHandle<()>>,
    storage_handle: Option<JoinHandle<()>>,
    config_refresh_handle: Option<JoinHandle<()>>,
    usage_refresh_handle: Option<JoinHandle<()>>,
    retry_at: Option<Instant>,
    connection_error: Option<String>,
    pub(crate) config: BootstrapComponentState,
    pub(crate) sessions: BootstrapComponentState,
    initial_snapshot_applied: bool,
    usage_refresh_requested: bool,
    config_refresh_generation: u64,
    active_config_refresh_generation: Option<u64>,
    /// The client's config-write epoch when the active refresh was requested;
    /// a refresh that finishes under a different epoch raced a write (#2882).
    config_refresh_write_epoch: u64,
    usage_refresh_generation: u64,
    active_usage_refresh_generation: Option<u64>,
    /// Set when a model-control write ended without the daemon's answer: the
    /// usage-refresh generation that a status read must be newer than before
    /// a budget edit may be built from the list the terminal holds.
    status_read_owed_after: Option<u64>,
    /// The newest usage-refresh generation when the last model-control write
    /// the daemon accepted, or may have stored, came back. A status read of
    /// that generation or an older one started before the write: its mode
    /// and budget list may be older than what the terminal holds since.
    model_control_written_at: Option<u64>,
    first_frame_recorded: bool,
    storage_generation: u64,
    active_storage_generation: Option<u64>,
    storage_follow_up: bool,
    storage_requested_for_attempt: bool,
    storage_started_for_attempt: bool,
    storage_admission_ready: bool,
    active_storage_automatic: bool,
    storage_busy_retry_available: bool,
    last_storage_success_at: Option<DateTime<Utc>>,
    pub(crate) storage_status: SandboxStorageStatus,
}

impl Default for BootstrapCoordinator {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel(BOOTSTRAP_RESULT_CAPACITY);
        Self {
            tx,
            rx,
            started_at: Instant::now(),
            attempt: 0,
            handshake_handle: None,
            snapshot_handle: None,
            storage_handle: None,
            config_refresh_handle: None,
            usage_refresh_handle: None,
            retry_at: None,
            connection_error: None,
            config: BootstrapComponentState::Pending,
            sessions: BootstrapComponentState::Pending,
            initial_snapshot_applied: false,
            usage_refresh_requested: false,
            config_refresh_generation: 0,
            active_config_refresh_generation: None,
            config_refresh_write_epoch: 0,
            usage_refresh_generation: 0,
            active_usage_refresh_generation: None,
            status_read_owed_after: None,
            model_control_written_at: None,
            first_frame_recorded: false,
            storage_generation: 0,
            active_storage_generation: None,
            storage_follow_up: false,
            storage_requested_for_attempt: false,
            storage_started_for_attempt: false,
            storage_admission_ready: false,
            active_storage_automatic: false,
            storage_busy_retry_available: true,
            last_storage_success_at: None,
            storage_status: SandboxStorageStatus::Unknown,
        }
    }
}

impl Drop for BootstrapCoordinator {
    fn drop(&mut self) {
        if let Some(handle) = self.handshake_handle.take() {
            handle.abort();
        }
        if let Some(handle) = self.snapshot_handle.take() {
            handle.abort();
        }
        if let Some(handle) = self.storage_handle.take() {
            handle.abort();
        }
        if let Some(handle) = self.config_refresh_handle.take() {
            handle.abort();
        }
        self.active_config_refresh_generation = None;
        if let Some(handle) = self.usage_refresh_handle.take() {
            handle.abort();
        }
        self.active_usage_refresh_generation = None;
    }
}

impl BootstrapCoordinator {
    pub(crate) async fn recv(&mut self) -> Option<BootstrapEvent> {
        self.rx.recv().await
    }

    pub(crate) fn attempt(&self) -> u64 {
        self.attempt
    }

    pub(crate) fn elapsed_ms(&self) -> u128 {
        self.started_at.elapsed().as_millis()
    }

    pub(crate) fn handshake_in_flight(&self) -> bool {
        self.handshake_handle.is_some()
    }

    pub(crate) fn storage_refresh_in_flight(&self) -> bool {
        self.active_storage_generation.is_some()
    }

    pub(crate) fn needs_retry(&self) -> bool {
        self.retry_at.is_some()
    }

    pub(crate) fn retry_due(&self) -> bool {
        self.retry_at
            .is_some_and(|deadline| Instant::now() >= deadline)
    }

    fn schedule_retry(&mut self) {
        self.retry_at = Some(Instant::now() + BOOTSTRAP_RETRY_DELAY);
    }

    fn prepare_handshake(&mut self) -> Option<(u64, mpsc::Sender<BootstrapEvent>)> {
        if self.handshake_handle.is_some() {
            return None;
        }
        if self.retry_at.is_some() && !self.retry_due() {
            return None;
        }
        self.retry_at = None;
        self.attempt = self.attempt.saturating_add(1);
        self.storage_requested_for_attempt = false;
        self.storage_started_for_attempt = false;
        self.storage_admission_ready = false;
        self.active_storage_automatic = false;
        self.storage_busy_retry_available = true;
        if let Some(handle) = self.config_refresh_handle.take() {
            handle.abort();
        }
        self.active_config_refresh_generation = None;
        if let Some(handle) = self.usage_refresh_handle.take() {
            handle.abort();
        }
        self.active_usage_refresh_generation = None;
        if let Some(handle) = self.snapshot_handle.take() {
            handle.abort();
        }
        self.config = BootstrapComponentState::Loading;
        if !self.initial_snapshot_applied {
            self.sessions = BootstrapComponentState::Loading;
        }
        Some((self.attempt, self.tx.clone()))
    }

    fn finish_handshake(&mut self, attempt: u64) -> bool {
        if attempt != self.attempt {
            return false;
        }
        self.handshake_handle = None;
        true
    }

    fn prepare_snapshot(&mut self) -> Option<mpsc::Sender<BootstrapEvent>> {
        if self.snapshot_handle.is_some() {
            return None;
        }
        self.sessions = BootstrapComponentState::Loading;
        Some(self.tx.clone())
    }

    fn finish_snapshot(&mut self, attempt: u64) {
        if attempt == self.attempt {
            self.snapshot_handle = None;
        }
    }

    fn take_initial_snapshot_application(&mut self) -> bool {
        if self.initial_snapshot_applied {
            false
        } else {
            self.initial_snapshot_applied = true;
            true
        }
    }

    fn prepare_automatic_storage_refresh(&mut self) -> Option<(u64, mpsc::Sender<BootstrapEvent>)> {
        self.storage_requested_for_attempt = true;
        if !self.storage_admission_ready {
            self.storage_status = refreshing_storage_state(&self.storage_status);
            return None;
        }
        self.storage_started_for_attempt = true;
        if self.active_storage_generation.is_some() {
            self.storage_follow_up = true;
            return None;
        }
        self.storage_generation = self.storage_generation.saturating_add(1);
        let generation = self.storage_generation;
        self.active_storage_generation = Some(generation);
        self.active_storage_automatic = true;
        self.storage_status = refreshing_storage_state(&self.storage_status);
        Some((generation, self.tx.clone()))
    }

    /// True while the last storage preview settled successfully less than
    /// `max_age` ago and nothing newer is pending (#2604).
    fn storage_status_is_recent(&self, max_age: Duration) -> bool {
        matches!(self.storage_status, SandboxStorageStatus::Fresh { .. })
            && self.last_storage_success_at.is_some_and(|at| {
                chrono::Duration::from_std(max_age)
                    .is_ok_and(|max_age| Utc::now().signed_duration_since(at) < max_age)
            })
    }

    fn admit_automatic_storage_refresh(&mut self) -> bool {
        self.storage_admission_ready = true;
        self.storage_requested_for_attempt && !self.storage_started_for_attempt
    }

    fn begin_direct_storage_refresh(&mut self) -> u64 {
        self.storage_requested_for_attempt = true;
        if let Some(handle) = self.storage_handle.take() {
            handle.abort();
        }
        self.storage_generation = self.storage_generation.saturating_add(1);
        self.storage_follow_up = false;
        self.active_storage_generation = Some(self.storage_generation);
        self.active_storage_automatic = false;
        self.storage_status = refreshing_storage_state(&self.storage_status);
        self.storage_generation
    }

    fn finish_storage_refresh(
        &mut self,
        generation: u64,
        result: Result<SandboxBuildCacheReclaimReport, String>,
    ) -> (bool, bool, bool) {
        if self.active_storage_generation == Some(generation) {
            self.active_storage_generation = None;
            self.storage_handle = None;
        }
        if generation != self.storage_generation {
            return (false, false, false);
        }

        let retry_store_busy = self.active_storage_automatic
            && self.storage_busy_retry_available
            && result.as_ref().is_ok_and(|report| {
                report
                    .skip_counts
                    .get(&SandboxBuildCacheReclaimSkipReason::StoreBusy)
                    .copied()
                    .unwrap_or(0)
                    > 0
            });
        if retry_store_busy {
            self.storage_busy_retry_available = false;
        }
        self.active_storage_automatic = false;
        if !retry_store_busy {
            self.storage_status = match result {
                Ok(report) => {
                    let observed_at = Utc::now();
                    self.last_storage_success_at = Some(observed_at);
                    SandboxStorageStatus::Fresh {
                        report,
                        observed_at,
                    }
                }
                Err(message) => SandboxStorageStatus::Error {
                    message,
                    last_success_at: self.last_storage_success_at,
                },
            };
        }
        let follow_up = std::mem::take(&mut self.storage_follow_up) || retry_store_busy;
        (true, follow_up, retry_store_busy)
    }

    fn record_first_frame(&mut self) -> bool {
        if self.first_frame_recorded {
            false
        } else {
            self.first_frame_recorded = true;
            true
        }
    }

    fn prepare_config_refresh(&mut self) -> Option<(u64, u64, mpsc::Sender<BootstrapEvent>)> {
        if self.config_refresh_handle.is_some() {
            return None;
        }
        self.config_refresh_generation = self.config_refresh_generation.saturating_add(1);
        let generation = self.config_refresh_generation;
        self.active_config_refresh_generation = Some(generation);
        Some((self.attempt, generation, self.tx.clone()))
    }

    /// Whether the refresh requested under `write_epoch` raced a daemon-config
    /// write and so may hold a value older than the one just written.
    fn config_refresh_raced_write(&self, current_write_epoch: u64) -> bool {
        self.config_refresh_write_epoch != current_write_epoch
    }

    fn finish_config_refresh(&mut self, generation: u64) -> bool {
        if self.active_config_refresh_generation == Some(generation) {
            self.active_config_refresh_generation = None;
            self.config_refresh_handle = None;
            return true;
        }
        false
    }

    fn prepare_usage_refresh(&mut self) -> Option<(u64, u64, mpsc::Sender<BootstrapEvent>)> {
        if self.usage_refresh_handle.is_some() {
            return None;
        }
        self.usage_refresh_generation = self.usage_refresh_generation.saturating_add(1);
        let generation = self.usage_refresh_generation;
        self.active_usage_refresh_generation = Some(generation);
        Some((self.attempt, generation, self.tx.clone()))
    }

    fn prepare_snapshot_usage(&mut self) -> u64 {
        self.usage_refresh_generation = self.usage_refresh_generation.saturating_add(1);
        let generation = self.usage_refresh_generation;
        self.active_usage_refresh_generation = Some(generation);
        generation
    }

    fn finish_usage_refresh(&mut self, generation: u64) -> bool {
        if self.active_usage_refresh_generation == Some(generation) {
            self.active_usage_refresh_generation = None;
            self.usage_refresh_handle = None;
            return true;
        }
        false
    }

    /// Whether a usage refresh has been started and has not reported yet.
    pub(crate) fn usage_refresh_in_flight(&self) -> bool {
        self.usage_refresh_handle.is_some()
    }

    /// For a test outside this module: whether a usage refresh has been asked
    /// for and has not started.
    #[cfg(test)]
    pub(crate) fn usage_refresh_asked_for(&self) -> bool {
        self.usage_refresh_requested
    }

    /// A model-control write ended without the daemon's answer, so the daemon
    /// may hold what it carried: every status read asked for so far may be
    /// older than that, and one that starts from now on is owed.
    pub(crate) fn owe_a_status_read(&mut self) {
        self.note_a_model_control_write();
        self.status_read_owed_after = Some(self.usage_refresh_generation);
    }

    /// A model-control write (a mode, a stop, a budget list) the daemon
    /// accepted, or may have stored, has come back. Every status read asked
    /// for so far started before that, so none of them is applied when it
    /// reports: the terminal holds what the write stored, or waits for a
    /// read that starts from now on.
    pub(crate) fn note_a_model_control_write(&mut self) {
        self.model_control_written_at = Some(self.usage_refresh_generation);
    }

    /// Whether the status read of `generation` started before the last
    /// model-control write came back ([`Self::note_a_model_control_write`]).
    fn status_read_started_before_the_last_write(&self, generation: u64) -> bool {
        self.model_control_written_at
            .is_some_and(|written_at| generation <= written_at)
    }

    /// Whether a status read is still owed since [`Self::owe_a_status_read`].
    pub(crate) fn status_read_owed(&self) -> bool {
        self.status_read_owed_after.is_some()
    }

    /// The status read of `generation` was answered and applied. It ends what
    /// is owed only when it started after the write that was not confirmed.
    fn status_read_applied(&mut self, generation: u64) {
        if self
            .status_read_owed_after
            .is_some_and(|after| generation > after)
        {
            self.status_read_owed_after = None;
        }
    }
}

fn refreshing_storage_state(previous: &SandboxStorageStatus) -> SandboxStorageStatus {
    match previous {
        SandboxStorageStatus::Fresh {
            report,
            observed_at,
        }
        | SandboxStorageStatus::RefreshingStale {
            report,
            observed_at,
        } => SandboxStorageStatus::RefreshingStale {
            report: report.clone(),
            observed_at: observed_at.to_owned(),
        },
        SandboxStorageStatus::Unknown
        | SandboxStorageStatus::RefreshingUnknown
        | SandboxStorageStatus::Error { .. } => SandboxStorageStatus::RefreshingUnknown,
    }
}

fn compatibility_capabilities() -> DaemonCapabilities {
    DaemonCapabilities {
        batch_fetch: true,
        push_notifications: false,
        memory_search: false,
        sandbox: false,
        ..DaemonCapabilities::default()
    }
}

async fn run_handshake(
    socket_path: PathBuf,
    attempt: u64,
    tx: mpsc::Sender<BootstrapEvent>,
    step_timeout: Duration,
) {
    let result = perform_handshake(socket_path, step_timeout).await;
    let _ = tx.send(BootstrapEvent::Handshake { attempt, result }).await;
}

/// One handshake attempt over its own connection. Any step that outlives
/// `step_timeout` ends the attempt and drops the client with its unread reply,
/// so the retry's new connection can never read the abandoned answer.
async fn perform_handshake(
    socket_path: PathBuf,
    step_timeout: Duration,
) -> Result<HandshakeSuccess, HandshakeFailure> {
    handshake_with_client(DaemonClient::new(socket_path), step_timeout).await
}

async fn handshake_with_client(
    mut client: DaemonClient,
    step_timeout: Duration,
) -> Result<HandshakeSuccess, HandshakeFailure> {
    use crate::client::ClientError;

    async fn step<T>(
        step_timeout: Duration,
        future: impl std::future::Future<Output = Result<T, ClientError>>,
    ) -> Result<Result<T, ClientError>, HandshakeFailure> {
        // An optional read can reopen the socket and fail either safety check.
        match tokio::time::timeout(step_timeout, future).await {
            Ok(Err(error @ (ClientError::OperatorKey | ClientError::OperatorSocket))) => {
                Err(HandshakeFailure::Unreachable(error.to_string()))
            }
            Ok(result) => Ok(result),
            Err(_) => Err(HandshakeFailure::Busy {
                seconds: step_timeout.as_secs(),
            }),
        }
    }

    step(step_timeout, client.connect())
        .await?
        .map_err(|error| HandshakeFailure::Unreachable(error.to_string()))?;
    // Only an answered failure means an old daemon. A timeout has already
    // returned above: it says nothing about the daemon's version.
    let (capabilities, compatibility_fallback) =
        match step(step_timeout, client.get_daemon_capabilities()).await? {
            Ok(capabilities) => (capabilities, false),
            Err(_) => (compatibility_capabilities(), true),
        };
    let daemon_info = step(step_timeout, client.get_daemon_info()).await?.ok();
    let (health, startup_preserved) =
        match step(step_timeout, client.get_health_status_with_preserved()).await? {
            Ok((status, preserved)) => (Ok(status), Some(preserved)),
            Err(error) => (Err(error.to_string()), None),
        };
    let config = step(step_timeout, client.get_daemon_config())
        .await?
        .map_err(|error| error.to_string());
    Ok(HandshakeSuccess {
        client,
        capabilities,
        compatibility_fallback,
        daemon_info,
        health,
        startup_preserved,
        config,
    })
}

/// Deadline for the steps of one background read (`run_snapshot`,
/// `run_storage_status`) over its own connection. The first step that outlives
/// it reports the daemon busy once and trips the guard: every later step fails
/// at once with the same timeout instead of waiting again, and none is sent on
/// the connection, whose unread reply would answer it (#5785).
struct StepGuard {
    timeout: Duration,
    tx: mpsc::Sender<BootstrapEvent>,
    attempt: u64,
    tripped: bool,
}

impl StepGuard {
    fn new(timeout: Duration, tx: mpsc::Sender<BootstrapEvent>, attempt: u64) -> Self {
        Self {
            timeout,
            tx,
            attempt,
            tripped: false,
        }
    }

    fn timeout_error(&self) -> String {
        crate::client::ClientError::Timeout(self.timeout.as_secs()).to_string()
    }

    /// Run one step, mapping its error and any timeout to the message the
    /// event carries. The future is not polled once the guard has tripped.
    async fn run<T, E: ToString>(
        &mut self,
        future: impl std::future::Future<Output = Result<T, E>>,
    ) -> Result<T, String> {
        if self.tripped {
            return Err(self.timeout_error());
        }
        match tokio::time::timeout(self.timeout, future).await {
            Ok(result) => result.map_err(|error| error.to_string()),
            Err(_) => {
                self.tripped = true;
                let _ = self
                    .tx
                    .send(BootstrapEvent::DaemonBusy {
                        attempt: self.attempt,
                        seconds: self.timeout.as_secs(),
                    })
                    .await;
                Err(self.timeout_error())
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_snapshot(
    socket_path: PathBuf,
    attempt: u64,
    config_syncs: Vec<(String, Value)>,
    usage_request: Option<(Option<Uuid>, u64)>,
    tx: mpsc::Sender<BootstrapEvent>,
    step_timeout: Duration,
) {
    let mut guard = StepGuard::new(step_timeout, tx.clone(), attempt);
    let mut client = DaemonClient::new(socket_path);
    // A failed or silent essential step fails the snapshot, which retries on a
    // fresh connection; the client is dropped with any unread reply.
    if let Err(error) = guard.run(client.connect()).await {
        let _ = tx
            .send(BootstrapEvent::SessionSnapshot {
                attempt,
                result: Err(error),
            })
            .await;
        return;
    }

    let sessions = match guard.run(client.list_sessions()).await {
        Ok(sessions) => sessions,
        Err(error) => {
            let _ = tx
                .send(BootstrapEvent::SessionSnapshot {
                    attempt,
                    result: Err(error),
                })
                .await;
            return;
        }
    };
    if tx
        .send(BootstrapEvent::SessionSnapshot {
            attempt,
            result: Ok(SessionSnapshot { sessions }),
        })
        .await
        .is_err()
    {
        return;
    }

    // Session identity is delivered before optional corpus metadata. The main
    // task uses that result as the deterministic admission barrier for the
    // independently owned storage preview.
    let projects = guard.run(client.list_projects()).await;
    let labels = guard.run(client.list_labels()).await;
    if tx
        .send(BootstrapEvent::SnapshotMetadata {
            attempt,
            metadata: SnapshotMetadata { projects, labels },
        })
        .await
        .is_err()
    {
        return;
    }

    for (field, value) in config_syncs {
        if let Err(error) = guard.run(client.update_daemon_config(&field, value)).await {
            tracing::warn!(attempt, %field, %error, "Optional daemon config sync failed");
        }
    }

    if let Some((project_id, generation)) = usage_request {
        let usage = guard.run(client.get_usage_stats(project_id)).await;
        let model_control = guard.run(client.get_model_control_status(Some(12))).await;
        let efficiency = guard.run(client.get_efficiency_metrics_today()).await;
        if tx
            .send(BootstrapEvent::SnapshotUsageStatus {
                attempt,
                generation,
                usage,
                model_control,
                efficiency,
            })
            .await
            .is_err()
        {
            return;
        }
    }

    let _ = tx.send(BootstrapEvent::SnapshotFinished { attempt }).await;
}

async fn run_storage_status(
    socket_path: PathBuf,
    attempt: u64,
    generation: u64,
    tx: mpsc::Sender<BootstrapEvent>,
    delay: Duration,
    step_timeout: Duration,
) {
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    let pool_socket_path = socket_path.clone();
    let mut guard = StepGuard::new(step_timeout, tx.clone(), attempt);
    let mut client = DaemonClient::new(socket_path);
    // A silent daemon settles the preview as an error, which clears the
    // in-flight generation so the next refresh asks again.
    let result = async {
        guard.run(client.connect()).await?;
        guard
            .run(client.get_sandbox_storage_status())
            .await
            .map(|report| report.report().clone())
    }
    .await;
    let _ = tx
        .send(BootstrapEvent::StorageStatus { generation, result })
        .await;
    // #1882: the warm pools ride the same refresh; a failure shows in its row.
    let mut guard = StepGuard::new(step_timeout, tx.clone(), attempt);
    let mut client = DaemonClient::new(pool_socket_path);
    let pools = async {
        guard.run(client.connect()).await?;
        guard.run(client.get_target_pool_status()).await
    }
    .await;
    let _ = tx.send(BootstrapEvent::TargetPoolStatus(pools)).await;
}

async fn run_daemon_config_refresh(
    socket_path: PathBuf,
    attempt: u64,
    generation: u64,
    tx: mpsc::Sender<BootstrapEvent>,
) {
    let result = match tokio::time::timeout(OPTIONAL_REFRESH_TIMEOUT, async {
        let mut client = DaemonClient::new(socket_path);
        client.connect().await.map_err(|error| error.to_string())?;
        client
            .get_daemon_config()
            .await
            .map_err(|error| error.to_string())
    })
    .await
    {
        Ok(result) => result,
        Err(_) => {
            let _ = tx
                .send(BootstrapEvent::DaemonBusy {
                    attempt,
                    seconds: OPTIONAL_REFRESH_TIMEOUT.as_secs(),
                })
                .await;
            Err(crate::client::ClientError::Timeout(OPTIONAL_REFRESH_TIMEOUT.as_secs()).to_string())
        }
    };
    let _ = tx
        .send(BootstrapEvent::DaemonConfigRefresh {
            attempt,
            generation,
            result,
        })
        .await;
}

async fn run_usage_refresh(
    socket_path: PathBuf,
    attempt: u64,
    generation: u64,
    project_id: Option<Uuid>,
    tx: mpsc::Sender<BootstrapEvent>,
) {
    let result = tokio::time::timeout(OPTIONAL_REFRESH_TIMEOUT, async {
        let mut client = DaemonClient::new(socket_path);
        client.connect().await.map_err(|error| error.to_string())?;
        Ok::<_, String>((
            client
                .get_usage_stats(project_id)
                .await
                .map_err(|error| error.to_string()),
            client
                .get_model_control_status(Some(12))
                .await
                .map_err(|error| error.to_string()),
            client
                .get_efficiency_metrics_today()
                .await
                .map_err(|error| error.to_string()),
        ))
    })
    .await;
    let (usage, model_control, efficiency) = match result {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => (Err(error.clone()), Err(error.clone()), Err(error)),
        Err(_) => {
            let seconds = OPTIONAL_REFRESH_TIMEOUT.as_secs();
            let _ = tx
                .send(BootstrapEvent::DaemonBusy { attempt, seconds })
                .await;
            let error = crate::client::ClientError::Timeout(seconds).to_string();
            (Err(error.clone()), Err(error.clone()), Err(error))
        }
    };
    let _ = tx
        .send(BootstrapEvent::UsageRefresh {
            attempt,
            generation,
            usage,
            model_control,
            efficiency,
        })
        .await;
}

impl App {
    pub(crate) fn start_bootstrap(&mut self) {
        self.start_bootstrap_after(Duration::ZERO);
    }

    fn start_bootstrap_after(&mut self, delay: Duration) {
        let Some((attempt, tx)) = self.bootstrap.prepare_handshake() else {
            return;
        };
        self.poll.bootstrap_in_flight = true;
        self.poll.authoritative_config_ready = false;
        let socket_path = self.client.socket_path().to_path_buf();
        // #1380: a new connection may reach a daemon that serves more.
        crate::client::forget_refused_methods(&socket_path);
        tracing::info!(
            attempt,
            elapsed_ms = self.bootstrap.elapsed_ms(),
            "tui_startup_started"
        );
        self.bootstrap.handshake_handle = Some(tokio::spawn(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            run_handshake(socket_path, attempt, tx, HANDSHAKE_STEP_TIMEOUT).await;
        }));
        self.mark_dirty();
    }

    pub(crate) fn recover_daemon_if_unreachable(&mut self) {
        // Read the supervisor's durable alarm without depending on the hub.
        self.daemon_recovery.note_supervisor_backoff(
            rsi_common::supervisor_restarts::outage_notice(
                &rsi_common::supervisor_restarts::default_path(),
                chrono::Utc::now().timestamp(),
            ),
        );
        self.daemon_recovery.note_unreachable(Instant::now());
        self.mark_dirty();
    }

    pub(crate) fn apply_daemon_info(
        &mut self,
        info: Option<rsi_common::agent_daemon_info::DaemonInfoV1>,
    ) {
        self.local_build_warning = info.as_ref().and_then(|info| info.local_build_warning());
        self.stale_tui_warning = info
            .as_ref()
            .and_then(|info| info.stale_tui.as_ref())
            .map(|stale| stale.operator_warning());
        self.disk_reserve_summary = info
            .as_ref()
            .and_then(|info| info.disk_reserve.as_ref())
            .map(|history| history.operator_summary());
        self.daemon_build_sha = info.map(|info| info.build_sha);
        self.sync_storage_status_display();
        self.mark_dirty();
    }

    /// Persistent outage, version skew and local-build guidance above the main area.
    pub(crate) fn persistent_banner_text(&self) -> Option<String> {
        if let Some(
            notice @ (crate::client::OPERATOR_KEY_NOTICE | crate::client::OPERATOR_SOCKET_NOTICE),
        ) = self.bootstrap.connection_error.as_deref()
        {
            return Some(format!("{notice}. Retrying…"));
        }
        let lines: Vec<String> = [
            self.daemon_recovery.banner(self.client.socket_path()),
            build_skew_warning(env!("SEED_BUILD_SHA"), self.daemon_build_sha.as_deref()),
            self.local_build_warning.clone(),
            self.stale_tui_warning.clone(),
        ]
        .into_iter()
        .flatten()
        .collect();
        (!lines.is_empty()).then(|| lines.join("\n"))
    }

    pub(crate) fn bootstrap_should_start(&self) -> bool {
        !self.bootstrap.handshake_in_flight()
            && ((!self.poll.connected && !self.bootstrap.needs_retry())
                || self.bootstrap.retry_due())
    }

    pub(crate) fn bootstrap_polling_pending(&self) -> bool {
        self.bootstrap.handshake_in_flight()
            || self.bootstrap.needs_retry()
            || !self.poll.authoritative_config_ready
            || !self.poll.sessions_authoritative
    }

    pub(crate) fn authoritative_config_ready(&self) -> bool {
        self.poll.connected && self.poll.authoritative_config_ready
    }

    pub(crate) fn daemon_config_unavailable_reason(&self) -> String {
        match &self.bootstrap.config {
            BootstrapComponentState::Error(error) => {
                format!("Daemon configuration unavailable: {error}; draft preserved")
            }
            BootstrapComponentState::Pending | BootstrapComponentState::Loading => {
                "Daemon configuration is still loading; draft preserved".to_string()
            }
            BootstrapComponentState::Ready => {
                "Daemon configuration is unavailable; draft preserved".to_string()
            }
        }
    }

    /// #1407: mirror the daemon's provider profile into the pickers.
    pub(crate) fn sync_provider_profile(&mut self) {
        if crate::provider_profile_view::sync_from_features(&self.daemon_features) {
            self.available_models = crate::app::models_for_provider(self.selected_provider);
        }
    }

    /// #1407: on the first `aws_only` config with no Bedrock region set,
    /// prompt the first-run AWS setup once per TUI process.
    fn prompt_first_run_aws_setup(&mut self, json: &Value) {
        let aws_only = crate::provider_profile_view::current()
            == rsi_common::provider_profile::ProviderProfile::AwsOnly;
        let region_missing = json
            .get(rsi_common::provider_profile::BEDROCK_REGION_FIELD)
            .and_then(Value::as_str)
            .is_none_or(str::is_empty);
        if aws_only && region_missing && !self.aws_setup_prompted {
            self.aws_setup_prompted = true;
            self.notify(crate::action_handler::aws_setup::FIRST_RUN_PROMPT);
        }
    }

    pub(crate) fn apply_authoritative_daemon_config(&mut self, json: &Value) {
        crate::provider_billing_view::sync(json);
        self.coordinator_context_budgets = json
            .get("coordinator_context_budgets")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        self.model_role_warnings = json
            .get("model_role_warnings")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        self.setting_provenance = json
            .get("setting_provenance")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let recovered = !self.authoritative_config_ready();
        crate::settings::DaemonFeatureEntry::update_from_json(&mut self.daemon_features, json);
        self.sync_provider_profile();
        self.prompt_first_run_aws_setup(json);
        if !self.settings.memory_owner_migrated {
            if let Some(message) = reconcile_memory_owner(&mut self.settings, json) {
                self.notify(message);
            }
            crate::state::PersistedState::capture(self).save();
        }
        if crate::model_roles::adopt_daemon_role_defaults(&mut self.settings, json) {
            self.prompt_processor =
                crate::prompt_processor::build_processor(&self.settings.prompt_processor);
        }
        if let Some(slug) = json.get("system_prompt_preset").and_then(Value::as_str) {
            self.settings.system_prompt_preset =
                crate::settings::SystemPromptPreset::from_slug(slug);
        }
        self.poll.authoritative_config_ready = true;
        self.bootstrap.config = BootstrapComponentState::Ready;
        if recovered {
            self.advance_auto_resume_progress();
        }
        self.mark_dirty();
    }

    pub(crate) fn mark_daemon_config_error(&mut self, error: String) {
        self.poll.authoritative_config_ready = false;
        self.bootstrap.config = BootstrapComponentState::Error(error);
        self.bootstrap.schedule_retry();
        self.mark_dirty();
    }

    /// Classify a loss discovered by an owned background task on the main
    /// task, then reuse the same single-flight bootstrap/reconnect path.
    pub(crate) fn mark_transport_lost(&mut self, error: String) {
        if let Some(handle) = self.worker_pressure_refresh_handle.take() {
            handle.abort();
        }
        self.worker_slice_memory_pressure = None;
        self.daemon_resources = None;
        self.worker_pressure_next_refresh_at = Instant::now();
        if let Some(handle) = self.conversation_poll_handle.take() {
            handle.abort();
        }
        self.conversation_poll_active_generation = None;
        self.conversation_poll_active_cursors.clear();
        self.conversation_poll_pending_phase = None;
        self.conversation_poll_hydration_pending = None;
        self.poll.connected = false;
        self.poll.authoritative_config_ready = false;
        self.poll.sessions_authoritative = false;
        self.notification_stream = None;
        self.client.disconnect();
        self.bootstrap.connection_error = Some(error.clone());
        self.bootstrap.config = BootstrapComponentState::Pending;
        self.push_notification(
            crate::types::NotificationKind::ConnectionLost,
            crate::types::NotificationPriority::High,
            format!("Lost connection: {error}"),
            None,
        );
        // A daemon can accept every handshake and immediately drop Subscribe.
        // Reserve the attempt now, but pace the connect independently of idle polling.
        self.start_bootstrap_after(BOOTSTRAP_RETRY_DELAY);
    }

    /// #5795: the shared client reopens a closed connection by itself; when
    /// that reopen fails the daemon is unavailable. Show it (the lost-connection
    /// notice, "Connection error · retrying") and start the reconnect, from
    /// whichever call site hit it, instead of leaving a view blank or erroring.
    pub(crate) fn surface_client_transport_loss(&mut self) {
        let Some(error) = self.client.take_transport_loss() else {
            return;
        };
        if self.poll.connected {
            self.mark_transport_lost(error);
        }
    }

    /// Push-stream EOF is transport loss even when no active session would
    /// cause fallback polling to observe it. Reuse the shared single-flight
    /// reconnect coordinator on the event-loop task.
    pub(crate) fn mark_notification_stream_lost(&mut self) {
        if !self.poll.connected && self.notification_stream.is_none() {
            return;
        }
        self.notification_stream = None;
        self.mark_transport_lost("daemon notification stream closed".to_string());
    }

    pub(crate) fn apply_notification_stream_event(
        &mut self,
        event: crate::notification_stream::NotificationStreamEvent,
    ) -> bool {
        match event {
            crate::notification_stream::NotificationStreamEvent::Bus(event) => {
                let relevant_progress = matches!(
                    event.event_type.as_str(),
                    "conversation_event" | "session_status_changed" | "session_metadata_changed"
                );
                let changed = self.apply_push_event(event);
                if changed && relevant_progress {
                    self.advance_auto_resume_progress();
                }
                changed
            }
            crate::notification_stream::NotificationStreamEvent::Lost(
                crate::notification_stream::NotificationStreamLoss::Refused(reason),
            ) => {
                // The daemon will not push: the connection is fine, so it is
                // not a transport loss. Read the list by polling, as for a
                // daemon that never advertised a stream, and say so once (the
                // stream is gone, so no second report can follow).
                self.notification_stream = None;
                self.poll.push_supported = false;
                self.notify(format!(
                    "Live updates are off ({}); the session list is polled instead.",
                    reason.trim_end_matches('.')
                ));
                self.refresh_poll_fed_session_list();
                true
            }
            crate::notification_stream::NotificationStreamEvent::Lost(loss) => {
                self.notification_stream = None;
                self.mark_transport_lost(loss.message());
                true
            }
        }
    }

    /// Whether the start-up reads the daemon's custom providers: the config is
    /// authoritative and the daemon's `served_methods`, when it sent a list,
    /// names the read (#1380).
    fn asks_for_custom_providers(&self, config_ready: bool) -> bool {
        config_ready
            && self.feature_offered(crate::served_methods::DaemonFeature::CustomProvidersRead)
    }

    fn start_snapshot_followups(&mut self, attempt: u64) {
        let Some(tx) = self.bootstrap.prepare_snapshot() else {
            return;
        };
        let socket_path = self.client.socket_path().to_path_buf();
        let config_ready = self.authoritative_config_ready();
        // hub #3039: load the daemon's custom providers; the handler then
        // points each model role at its provider. #1380: not asked of a daemon
        // whose `served_methods` omits it.
        if self.asks_for_custom_providers(config_ready) {
            self.pending_lc_actions
                .push(crate::modalkit_types::LcAction::RefreshCustomProviders);
        }
        let config_syncs = if config_ready {
            self.bootstrap_config_syncs()
        } else {
            Vec::new()
        };
        let usage_wanted =
            self.bootstrap.usage_refresh_requested || self.bootstrap.status_read_owed();
        let usage_request = usage_wanted.then(|| {
            (
                self.current_project_id,
                self.bootstrap.prepare_snapshot_usage(),
            )
        });
        self.bootstrap.usage_refresh_requested = false;
        self.bootstrap.snapshot_handle = Some(tokio::spawn(run_snapshot(
            socket_path,
            attempt,
            config_syncs,
            usage_request,
            tx,
            HANDSHAKE_STEP_TIMEOUT,
        )));
    }

    /// For a test outside this module: the snapshot of a reconnect, started
    /// as the success of its handshake starts it.
    #[cfg(test)]
    pub(crate) fn start_the_snapshot_of_a_reconnect(&mut self) {
        self.start_snapshot_followups(self.bootstrap.attempt());
    }

    pub(crate) fn request_usage_stats_refresh(&mut self) {
        self.bootstrap.usage_refresh_requested = true;
        if !self.poll.connected {
            return;
        }
        let Some((attempt, generation, tx)) = self.bootstrap.prepare_usage_refresh() else {
            return;
        };
        self.bootstrap.usage_refresh_requested = false;
        let socket_path = self.client.socket_path().to_path_buf();
        let project_id = self.current_project_id;
        self.bootstrap.usage_refresh_handle = Some(tokio::spawn(run_usage_refresh(
            socket_path,
            attempt,
            generation,
            project_id,
            tx,
        )));
    }

    /// Keep the model-control status that the usage refresh or the snapshot
    /// read of `generation` brought. A read that started before the last
    /// model-control write came back is not kept: its mode and budget list
    /// may be those of before the write, and the terminal holds what the
    /// write stored. Each such write asks for a refresh of its own, which
    /// starts when this one has reported.
    fn apply_the_status_read(&mut self, generation: u64, status: ModelControlStatusReport) {
        if self
            .bootstrap
            .status_read_started_before_the_last_write(generation)
        {
            tracing::debug!(
                generation,
                "Model control status read started before the last write; not applied"
            );
            return;
        }
        crate::settings::DaemonFeatureEntry::update_model_control(
            &mut self.daemon_features,
            &status,
        );
        self.cached_model_control_status = Some(status);
        self.bootstrap.status_read_applied(generation);
    }

    /// Starts the usage refresh that was asked for while another one was
    /// running, now that that one has reported: once, however many requests
    /// came in between. The one that reported may have been answered before
    /// what the request was made for.
    fn start_the_usage_refresh_asked_for_meanwhile(&mut self) {
        if !self.bootstrap.usage_refresh_requested {
            return;
        }
        self.request_usage_stats_refresh();
    }

    /// Refresh daemon-owned settings without replacing the primary connection,
    /// restarting bootstrap, or withdrawing an already accepted launch gate.
    pub(crate) fn request_daemon_config_refresh(&mut self) {
        if !self.poll.connected {
            return;
        }
        let Some((attempt, generation, tx)) = self.bootstrap.prepare_config_refresh() else {
            return;
        };
        self.bootstrap.config_refresh_write_epoch = self.client.config_write_epoch();
        let socket_path = self.client.socket_path().to_path_buf();
        self.bootstrap.config_refresh_handle = Some(tokio::spawn(run_daemon_config_refresh(
            socket_path,
            attempt,
            generation,
            tx,
        )));
    }

    /// The TUI-owned model fields pushed at connect. A custom provider's base
    /// URL and key are not among them: the daemon resolves both for each
    /// role (`SetCustomProviderRoute`, sent after the provider list loads,
    /// hub #3039).
    fn bootstrap_config_syncs(&self) -> Vec<(String, Value)> {
        let mut syncs: Vec<(String, Value)> = vec![
            (
                "title_model_local".into(),
                serde_json::json!(self.settings.title_model_local),
            ),
            (
                "title_model_fallback".into(),
                serde_json::json!(self.settings.title_model_fallback),
            ),
            (
                "title_model_provider".into(),
                serde_json::json!(self.settings.title_model_provider),
            ),
            (
                "session_summary_model".into(),
                serde_json::json!(self.settings.session_summary_model),
            ),
            (
                "session_summary_model_provider".into(),
                serde_json::json!(self.settings.session_summary_model_provider),
            ),
            (
                "stall_classifier_model_provider".into(),
                serde_json::json!(self.settings.stall_classifier_model_provider),
            ),
            (
                "prompt_compile_model_local".into(),
                serde_json::json!(self.settings.prompt_processor.model),
            ),
            (
                "prompt_compile_model_provider".into(),
                serde_json::json!(self.settings.prompt_processor.provider),
            ),
        ];
        // #6598: a role with no saved pick (empty model) is not pushed: the
        // daemon's resolved default stays, and `apply_authoritative_daemon_config`
        // adopts it.
        syncs.retain(|(key, _)| !crate::model_roles::unset_role_sync_key(&self.settings, key));
        syncs
    }

    /// Request a storage preview unless a settled one is younger than
    /// `max_age`. Event-driven callers use this so a stream of model-call
    /// events with the Settings panel open cannot multiply the daemon's
    /// full-store scan (#2604); the handshake and explicit previews still ask
    /// unconditionally.
    pub(crate) fn request_storage_status_refresh_if_stale(&mut self, max_age: Duration) {
        if self.bootstrap.storage_status_is_recent(max_age) {
            return;
        }
        self.request_storage_status_refresh();
    }

    pub(crate) fn request_storage_status_refresh(&mut self) {
        self.request_storage_status_refresh_after(Duration::ZERO);
    }

    fn request_storage_status_refresh_after(&mut self, delay: Duration) {
        let Some((generation, tx)) = self.bootstrap.prepare_automatic_storage_refresh() else {
            self.sync_storage_status_display();
            return;
        };
        self.sync_storage_status_display();
        let socket_path = self.client.socket_path().to_path_buf();
        let attempt = self.bootstrap.attempt();
        self.bootstrap.storage_handle = Some(tokio::spawn(run_storage_status(
            socket_path,
            attempt,
            generation,
            tx,
            delay,
            HANDSHAKE_STEP_TIMEOUT,
        )));
        self.mark_dirty();
    }

    pub(crate) fn storage_refresh_in_flight(&self) -> bool {
        self.bootstrap.storage_refresh_in_flight()
    }

    pub(crate) fn begin_direct_storage_refresh(&mut self) -> u64 {
        let generation = self.bootstrap.begin_direct_storage_refresh();
        self.sync_storage_status_display();
        self.mark_dirty();
        generation
    }

    pub(crate) fn finish_direct_storage_refresh(
        &mut self,
        generation: u64,
        result: Result<SandboxBuildCacheReclaimReport, String>,
    ) {
        let (changed, follow_up, store_busy_retry) =
            self.bootstrap.finish_storage_refresh(generation, result);
        if changed {
            self.sync_storage_status_display();
            tracing::info!(
                attempt = self.bootstrap.attempt(),
                generation,
                elapsed_ms = self.bootstrap.elapsed_ms(),
                "storage_status_settled"
            );
            self.mark_dirty();
        }
        if follow_up {
            self.request_storage_status_refresh_after(if store_busy_retry {
                Duration::from_millis(25)
            } else {
                Duration::ZERO
            });
        }
    }

    fn sync_storage_status_display(&mut self) {
        crate::settings::DaemonFeatureEntry::update_sandbox_storage_status(
            &mut self.daemon_features,
            &self.bootstrap.storage_status,
        );
        if let Some(summary) = &self.disk_reserve_summary
            && let Some(entry) = self
                .daemon_features
                .iter_mut()
                .find(|entry| entry.field == "sandbox_storage_status")
            && let crate::settings::DaemonFeatureValue::Display(value) = &mut entry.value
        {
            value.push_str(" · ");
            value.push_str(summary);
        }
    }

    pub(crate) fn record_first_frame(&mut self) {
        if self.bootstrap.record_first_frame() {
            tracing::info!(
                attempt = self.bootstrap.attempt(),
                elapsed_ms = self.bootstrap.elapsed_ms(),
                "first_frame"
            );
        }
    }

    /// The keys that open the launch pop-up from the session list, read from
    /// the registry bindings of the Blank action (Normal route, which the
    /// session list uses in Standard and in Vim editing alike), e.g.
    /// "Ctrl-N or Space N". Empty when the registry binds none.
    pub(crate) fn new_session_key_hint(&self) -> String {
        use crate::action_registry::{ACTION_DESCRIPTORS, ActionId, ActionRoute};
        let Some(blank) = ACTION_DESCRIPTORS
            .iter()
            .find(|descriptor| descriptor.id == ActionId::Blank)
        else {
            return String::new();
        };
        blank
            .bindings
            .iter()
            .filter(|binding| binding.route == ActionRoute::Normal)
            .map(|binding| binding.sequence.replace("<Space>", "Space "))
            .collect::<Vec<_>>()
            .join(" or ")
    }

    /// `lead` followed by the sentence that names the keys opening the launch
    /// pop-up, or `lead` alone when no key is bound.
    pub(crate) fn press_to_create_hint(&self, lead: &str) -> String {
        let keys = self.new_session_key_hint();
        if keys.is_empty() {
            return lead.to_string();
        }
        format!("{lead} Press {keys} to create one.")
    }

    pub(crate) fn session_list_empty_message(&self) -> String {
        if !self.poll.connected {
            return match self.bootstrap.connection_error.as_deref() {
                Some(
                    crate::client::OPERATOR_KEY_NOTICE | crate::client::OPERATOR_SOCKET_NOTICE,
                )
                | None => "Connecting to daemon…".into(),
                Some(error) => format!("Connection error: {error} · retrying"),
            };
        }
        match &self.bootstrap.config {
            BootstrapComponentState::Pending | BootstrapComponentState::Loading => {
                "Loading daemon configuration…".to_string()
            }
            BootstrapComponentState::Error(error) => {
                format!("Daemon configuration error: {error}")
            }
            BootstrapComponentState::Ready => match &self.bootstrap.sessions {
                BootstrapComponentState::Pending | BootstrapComponentState::Loading => {
                    "Loading sessions…".to_string()
                }
                BootstrapComponentState::Error(error) => {
                    format!("Session loading error: {error}")
                }
                BootstrapComponentState::Ready => self.press_to_create_hint("Ready · No sessions."),
            },
        }
    }

    pub(crate) fn apply_bootstrap_event(&mut self, event: BootstrapEvent) -> bool {
        match event {
            BootstrapEvent::DaemonBusy { attempt, seconds } => {
                if attempt != self.bootstrap.attempt() {
                    return false;
                }
                self.notify(crate::client::ClientError::Timeout(seconds).to_string());
                self.mark_dirty();
                true
            }
            BootstrapEvent::Handshake { attempt, result } => {
                if !self.bootstrap.finish_handshake(attempt) {
                    return false;
                }
                self.poll.bootstrap_in_flight = false;
                match result {
                    Err(failure) => {
                        let (error, busy_seconds) = match failure {
                            HandshakeFailure::Unreachable(error) => (error, None),
                            HandshakeFailure::Busy { seconds } => (
                                crate::app::daemon_recovery::daemon_busy_message(seconds),
                                Some(seconds),
                            ),
                        };
                        self.daemon_recovery.note_busy(busy_seconds);
                        self.poll.connected = false;
                        self.poll.authoritative_config_ready = false;
                        self.notification_stream = None;
                        self.bootstrap.connection_error = Some(error.clone());
                        self.bootstrap.config = BootstrapComponentState::Pending;
                        self.bootstrap.schedule_retry();
                        tracing::warn!(attempt, %error, "TUI bootstrap connection failed");
                        self.recover_daemon_if_unreachable();
                    }
                    Ok(success) => {
                        let HandshakeSuccess {
                            client,
                            capabilities,
                            compatibility_fallback,
                            daemon_info,
                            health,
                            startup_preserved,
                            config,
                        } = success;
                        self.apply_daemon_info(daemon_info);
                        self.client = client;
                        self.poll.connected = true;
                        self.bootstrap.connection_error = None;
                        self.daemon_recovery.note_connected();
                        self.poll.batch_fetch_supported = capabilities.batch_fetch;
                        self.poll.push_supported = capabilities.push_notifications;
                        self.poll.memory_search_supported = capabilities.memory_search;
                        self.poll.sandbox_supported = capabilities.sandbox;
                        tracing::info!(
                            attempt,
                            elapsed_ms = self.bootstrap.elapsed_ms(),
                            compatibility_fallback,
                            "transport_connected"
                        );

                        if self.poll.push_supported {
                            self.notification_stream =
                                Some(crate::notification_stream::NotificationStream::spawn(
                                    self.client.socket_path(),
                                ));
                            tracing::info!("push notification stream connected");
                        } else {
                            self.notification_stream = None;
                        }
                        self.push_notification(
                            crate::types::NotificationKind::Connected,
                            crate::types::NotificationPriority::Medium,
                            "Connected to daemon".to_string(),
                            None,
                        );

                        if let Some(preserved) = startup_preserved {
                            self.apply_startup_preserved_sessions(preserved);
                        }
                        match health {
                            Ok(status) => {
                                // A degraded reply is liveness only: its absent
                                // pressure and resource fields are not readings,
                                // so keep what is known (#5050).
                                if status.health_degraded.is_none() {
                                    self.worker_slice_memory_pressure =
                                        status.worker_slice_memory_pressure.clone();
                                    // Memory and queues show at once; the first
                                    // background read (soon) adds rsid's /proc
                                    // counters so CPU can follow a few seconds later.
                                    self.daemon_resources =
                                        Some(crate::daemon_resources::DaemonResourceView::next(
                                            None,
                                            crate::daemon_resources::DaemonResourceSample::from_health(
                                                &status, None,
                                            ),
                                        ));
                                }
                                self.worker_pressure_next_refresh_at =
                                    Instant::now() + Duration::from_secs(3);
                                self.announce_daemon_restart(
                                    status.latest_daemon_restart.as_ref(),
                                    Utc::now(),
                                );
                                self.provider_availability_pending = true;
                                self.apply_provider_availability(
                                    super::daemon_provider_availability(&status),
                                );
                                // V99/P1-B cold read belongs to the response-backed
                                // bootstrap handshake: seed the latest persisted
                                // provider snapshots without restoring the former
                                // event-loop-blocking health refresh.
                                for snapshot in status.rate_limits {
                                    self.provider_rate_limits
                                        .insert(snapshot.provider, snapshot);
                                }
                            }
                            Err(error) => {
                                tracing::warn!(attempt, %error, "Provider health unavailable during bootstrap");
                            }
                        }

                        match config {
                            Ok(json) => {
                                self.apply_authoritative_daemon_config(&json);
                            }
                            Err(error) => self.mark_daemon_config_error(error),
                        }
                        tracing::info!(
                            attempt,
                            ready = self.poll.authoritative_config_ready,
                            elapsed_ms = self.bootstrap.elapsed_ms(),
                            "daemon_config_settled"
                        );
                        // Claim the automatic preview immediately after the
                        // handshake. Its RPC admission remains fenced until the
                        // identity-bearing ListSessions result settles, so it
                        // cannot occupy the daemon ahead of session identity.
                        // It does not wait for projects, labels, conversations,
                        // or any optional follow-up.
                        self.request_storage_status_refresh();
                        self.start_snapshot_followups(attempt);
                    }
                }
                self.mark_dirty();
                true
            }
            BootstrapEvent::SessionSnapshot { attempt, result } => {
                if attempt != self.bootstrap.attempt() {
                    return false;
                }
                match result {
                    Ok(snapshot) => {
                        let _ = self.update_sessions(snapshot.sessions);
                        // Snapshot hydration has no conversation event to
                        // trigger this derivation, so completed selected leaves
                        // still receive their workflow commands before render.
                        let _ = self.refresh_workflow_buttons();
                        self.bootstrap.sessions = BootstrapComponentState::Ready;
                        self.poll.sessions_authoritative = true;
                        if self.bootstrap.take_initial_snapshot_application() {
                            self.apply_pending_dev_state();
                            self.apply_pending_fold_states();
                            self.reconcile_restored_selections();
                        }
                        self.run_navigation_effect_if_changed();
                        self.start_initial_conversation_hydration();
                        tracing::info!(
                            attempt,
                            elapsed_ms = self.bootstrap.elapsed_ms(),
                            "sessions_settled"
                        );
                        if self.bootstrap.admit_automatic_storage_refresh() {
                            self.request_storage_status_refresh();
                        }
                        self.mark_dirty();
                    }
                    Err(error) => {
                        self.bootstrap.sessions = BootstrapComponentState::Error(error.clone());
                        self.poll.sessions_authoritative = false;
                        self.bootstrap.finish_snapshot(attempt);
                        self.bootstrap.schedule_retry();
                        tracing::warn!(attempt, %error, "Initial session snapshot failed");
                        self.mark_dirty();
                        if self.bootstrap.admit_automatic_storage_refresh() {
                            self.request_storage_status_refresh();
                        }
                    }
                }
                true
            }
            BootstrapEvent::SnapshotMetadata { attempt, metadata } => {
                if attempt != self.bootstrap.attempt() {
                    return false;
                }
                match metadata.projects {
                    Ok(projects) => {
                        let _ = self.update_projects(projects);
                    }
                    Err(error) => {
                        tracing::warn!(attempt, %error, "Initial project snapshot failed")
                    }
                }
                match metadata.labels {
                    Ok(labels) => self.update_labels(labels),
                    Err(error) => {
                        tracing::warn!(attempt, %error, "Initial label snapshot failed")
                    }
                }
                self.mark_dirty();
                true
            }
            BootstrapEvent::SnapshotUsageStatus {
                attempt,
                generation,
                usage,
                model_control,
                efficiency,
            } => {
                let current_generation = self.bootstrap.finish_usage_refresh(generation);
                if attempt != self.bootstrap.attempt() || !current_generation {
                    return false;
                }
                match usage {
                    Ok(stats) => self.cached_usage_stats = Some(stats),
                    Err(error) => tracing::warn!(attempt, %error, "Usage stats refresh failed"),
                }
                match efficiency {
                    Ok(metrics) => self.cached_efficiency_metrics = Some(metrics),
                    Err(error) => {
                        tracing::warn!(attempt, %error, "Efficiency metrics refresh failed")
                    }
                }
                match model_control {
                    Ok(status) => self.apply_the_status_read(generation, status),
                    Err(error) => {
                        tracing::warn!(attempt, %error, "Model control status refresh failed");
                    }
                }
                self.start_the_usage_refresh_asked_for_meanwhile();
                self.mark_dirty();
                true
            }
            BootstrapEvent::UsageRefresh {
                attempt,
                generation,
                usage,
                model_control,
                efficiency,
            } => {
                // A stale completion must not clear a newer task's handle or
                // overwrite the newer view of usage/configuration state.
                let current_generation = self.bootstrap.finish_usage_refresh(generation);
                if attempt != self.bootstrap.attempt() || !current_generation {
                    return false;
                }
                match usage {
                    Ok(stats) => self.cached_usage_stats = Some(stats),
                    Err(error) => tracing::warn!(attempt, %error, "Usage stats refresh failed"),
                }
                match efficiency {
                    Ok(metrics) => self.cached_efficiency_metrics = Some(metrics),
                    Err(error) => {
                        tracing::warn!(attempt, %error, "Efficiency metrics refresh failed")
                    }
                }
                match model_control {
                    Ok(status) => self.apply_the_status_read(generation, status),
                    Err(error) => {
                        tracing::warn!(attempt, %error, "Model control status refresh failed");
                    }
                }
                self.start_the_usage_refresh_asked_for_meanwhile();
                self.mark_dirty();
                true
            }
            BootstrapEvent::SnapshotFinished { attempt } => {
                self.bootstrap.finish_snapshot(attempt);
                false
            }
            BootstrapEvent::StorageStatus { generation, result } => {
                self.finish_direct_storage_refresh(generation, result);
                true
            }
            BootstrapEvent::TargetPoolStatus(result) => {
                crate::settings::DaemonFeatureEntry::update_target_pool_status(
                    &mut self.daemon_features,
                    &result,
                );
                self.mark_dirty();
                true
            }
            BootstrapEvent::DaemonConfigRefresh {
                attempt,
                generation,
                result,
            } => {
                let current_generation = self.bootstrap.finish_config_refresh(generation);
                if attempt != self.bootstrap.attempt() || !current_generation {
                    return false;
                }
                match result {
                    // A read that overlapped one of our own config writes may
                    // hold the pre-write value and would revert the TUI's
                    // mirror of it (#2882): drop it and read again.
                    Ok(_)
                        if self
                            .bootstrap
                            .config_refresh_raced_write(self.client.config_write_epoch()) =>
                    {
                        self.request_daemon_config_refresh();
                    }
                    Ok(json) => self.apply_authoritative_daemon_config(&json),
                    Err(error) if self.authoritative_config_ready() => {
                        tracing::warn!(attempt, %error, "Optional daemon configuration refresh failed");
                    }
                    Err(error) => self.mark_daemon_config_error(error),
                }
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserve_clock_summary_survives_storage_refresh_without_duplication() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.disk_reserve_summary = Some("100 GiB reserve · days since dip: unknown · reserve coverage: unknown · last disk-held job: unknown".into());
        for _ in 0..2 {
            app.sync_storage_status_display();
            let entry = app
                .daemon_features
                .iter()
                .find(|entry| entry.field == "sandbox_storage_status")
                .unwrap();
            let crate::settings::DaemonFeatureValue::Display(value) = &entry.value else {
                panic!("display row");
            };
            assert!(value.contains("days since dip: unknown"));
            assert!(value.contains("last disk-held job: unknown"));
            assert_eq!(value.matches("100 GiB reserve").count(), 1);
        }
    }
    use crate::settings::UserSettings;
    use rsi_common::sandbox_storage::{
        SandboxBuildCacheReclaimConfig, SandboxBuildCacheReclaimStopReason, SandboxFilesystemStats,
    };
    use std::collections::BTreeMap;

    fn daemon_memory_json() -> Value {
        serde_json::json!({
            "memory_enabled": false,
            "dream_enabled": true,
            "dream_observation_threshold": 25,
            "dream_cooldown_secs": 60
        })
    }

    #[test]
    fn memory_reconcile_on_divergence_toasts_daemon_values_and_sets_marker() {
        let mut settings = UserSettings::default();
        let Some(notice) = reconcile_memory_owner(&mut settings, &daemon_memory_json()) else {
            panic!("divergence produces a notice");
        };
        assert!(settings.memory_owner_migrated);
        for value in [
            "memory_enabled=false",
            "dream_enabled=true",
            "dream_observation_threshold=25",
            "dream_cooldown_secs=60",
        ] {
            assert!(notice.contains(value), "{value} in {notice}");
        }
    }

    #[test]
    fn memory_reconcile_when_equal_sets_marker_with_notice_count_zero() {
        let mut settings = UserSettings {
            memory_enabled: false,
            dream_enabled: true,
            observation_threshold: 25,
            dream_cooldown_secs: 60,
            ..UserSettings::default()
        };
        let notices = reconcile_memory_owner(&mut settings, &daemon_memory_json())
            .into_iter()
            .count();
        assert!(settings.memory_owner_migrated);
        assert_eq!(notices, 0);
    }

    #[test]
    fn memory_reconcile_with_marker_present_emits_no_notice() {
        let mut settings = UserSettings::default();
        assert!(reconcile_memory_owner(&mut settings, &daemon_memory_json()).is_some());
        let notices = reconcile_memory_owner(&mut settings, &daemon_memory_json())
            .into_iter()
            .count();
        assert_eq!(notices, 0);
        assert!(settings.memory_owner_migrated);
    }

    #[test]
    fn build_skew_compares_full_ids_and_handles_missing_build_metadata() {
        let sha = "a".repeat(40);
        assert_eq!(build_skew_warning(&sha, Some(&sha)), None);
        assert_eq!(build_skew_warning(&sha, None), None);
        assert_eq!(build_skew_warning("unknown", Some(&sha)), None);
        assert_eq!(build_skew_warning(&sha, Some("unknown")), None);
        assert_eq!(build_skew_warning(&sha, Some("")), None);
        let other = format!("{}b", "a".repeat(39));
        let warning = build_skew_warning(&sha, Some(&other)).unwrap();
        assert!(warning.contains("TUI build"));
        assert!(warning.ends_with("Restart with seed."), "{warning}");
    }

    #[test]
    fn a_stale_tui_on_the_daemon_host_is_shown_with_both_paths() {
        let mut app = App::new(DaemonClient::new("/nonexistent/daemon.sock".into()));
        let info = serde_json::from_value(serde_json::json!({
            "build_sha": "a".repeat(40), "started_at": "2026-10-19T00:00:00.000000000Z",
            "uptime_secs": 1, "schema_version": 1, "disk_free": {},
            "stale_tui": {"path": "/usr/local/bin/rsi", "installed": "/srv/rsi/.rsi/install/rsi"},
        }))
        .unwrap();
        app.apply_daemon_info(Some(info));
        let banner = app.persistent_banner_text().unwrap();
        assert!(banner.contains(
            "/usr/local/bin/rsi is a different build from the installed /srv/rsi/.rsi/install/rsi"
        ));
    }

    #[test]
    fn bootstrap_sync_key_set_equals_tui_owned_fields() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        // #6598: roles with no saved pick are not pushed; give each a pick.
        app.settings.title_model_local = "haiku".into();
        app.settings.prompt_processor.model = "haiku".into();
        let keys: std::collections::BTreeSet<_> = app
            .bootstrap_config_syncs()
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        let expected: std::collections::BTreeSet<_> = [
            "title_model_local",
            "title_model_fallback",
            "title_model_provider",
            "session_summary_model",
            "session_summary_model_provider",
            "stall_classifier_model_provider",
            "prompt_compile_model_local",
            "prompt_compile_model_provider",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        assert_eq!(keys, expected);
    }

    /// #6598: a role with no saved pick keeps the daemon's resolved default, so
    /// the connect push leaves its model and provider keys out.
    #[test]
    fn bootstrap_sync_skips_roles_with_no_saved_pick() {
        let app = crate::app::app_test_helpers::with_session_list(0);
        let keys: std::collections::BTreeSet<_> = app
            .bootstrap_config_syncs()
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        for key in [
            "title_model_local",
            "title_model_provider",
            "prompt_compile_model_local",
            "prompt_compile_model_provider",
        ] {
            assert!(!keys.contains(key), "{key}");
        }
    }

    fn report(considered: u32) -> SandboxBuildCacheReclaimReport {
        SandboxBuildCacheReclaimReport {
            version: 1,
            dry_run: true,
            enabled: true,
            config: SandboxBuildCacheReclaimConfig {
                enabled: true,
                ttl_secs: 21_600,
                interval_secs: 3_600,
                high_watermark_pct: 85,
                low_watermark_pct: 75,
                max_candidates: 64,
            },
            pressure_active_before: false,
            pressure_active_after: false,
            filesystem_before: SandboxFilesystemStats {
                total_bytes: 100,
                available_bytes: 40,
                used_bytes: 60,
                used_percent: 60,
            },
            filesystem_after: SandboxFilesystemStats {
                total_bytes: 100,
                available_bytes: 40,
                used_bytes: 60,
                used_percent: 60,
            },
            candidates_considered: considered,
            eligible_candidates: 0,
            skip_counts: BTreeMap::new(),
            would_reclaim_count: 0,
            would_reclaim_bytes: 0,
            staged_count: 0,
            staged_bytes: 0,
            newly_staged_count: 0,
            newly_staged_bytes: 0,
            recovered_count: 0,
            recovered_bytes: 0,
            pending_count: 0,
            pending_bytes: 0,
            fully_removed_count: 0,
            reclaimed_bytes: 0,
            stopped_at_low_watermark: false,
            candidate_budget_exhausted: false,
            stop_reason: SandboxBuildCacheReclaimStopReason::Completed,
        }
    }

    #[test]
    fn storage_status_recency_gates_event_driven_refreshes() {
        let mut coordinator = BootstrapCoordinator::default();
        coordinator.storage_admission_ready = true;
        let window = Duration::from_secs(30);
        assert!(!coordinator.storage_status_is_recent(window));
        let (generation, _) = coordinator
            .prepare_automatic_storage_refresh()
            .expect("first automatic refresh starts");
        assert!(!coordinator.storage_status_is_recent(window));
        coordinator.finish_storage_refresh(generation, Ok(report(1)));
        assert!(coordinator.storage_status_is_recent(window));
        assert!(!coordinator.storage_status_is_recent(Duration::ZERO));
        coordinator.last_storage_success_at = Some(Utc::now() - chrono::Duration::seconds(31));
        assert!(!coordinator.storage_status_is_recent(window));
    }

    #[test]
    fn sandbox_storage_status_transitions_coalesce_and_fence_generations() {
        let mut coordinator = BootstrapCoordinator::default();
        coordinator.storage_admission_ready = true;
        assert!(matches!(
            coordinator.storage_status,
            SandboxStorageStatus::Unknown
        ));

        let (first, _) = coordinator
            .prepare_automatic_storage_refresh()
            .expect("first automatic refresh starts");
        assert!(matches!(
            coordinator.storage_status,
            SandboxStorageStatus::RefreshingUnknown
        ));
        assert!(coordinator.prepare_automatic_storage_refresh().is_none());
        assert!(coordinator.storage_follow_up);

        let (changed, follow_up, _) = coordinator.finish_storage_refresh(first, Ok(report(1)));
        assert!(changed);
        assert!(follow_up);
        assert!(matches!(
            coordinator.storage_status,
            SandboxStorageStatus::Fresh { .. }
        ));

        let (second, _) = coordinator
            .prepare_automatic_storage_refresh()
            .expect("coalesced follow-up starts once");
        assert!(matches!(
            coordinator.storage_status,
            SandboxStorageStatus::RefreshingStale { .. }
        ));
        let direct = coordinator.begin_direct_storage_refresh();
        assert!(direct > second);
        assert!(coordinator.prepare_automatic_storage_refresh().is_none());
        assert!(coordinator.storage_follow_up);
        let (changed, _, _) = coordinator.finish_storage_refresh(second, Ok(report(2)));
        assert!(!changed, "older completion must be generation-fenced");
        let (changed, follow_up, _) =
            coordinator.finish_storage_refresh(direct, Err("preview failed".into()));
        assert!(changed);
        assert!(
            follow_up,
            "one coalesced refresh must follow the direct action"
        );
        assert!(matches!(
            coordinator.storage_status,
            SandboxStorageStatus::Error {
                last_success_at: Some(_),
                ..
            }
        ));

        let (retry, _) = coordinator
            .prepare_automatic_storage_refresh()
            .expect("retry after error starts");
        assert!(matches!(
            coordinator.storage_status,
            SandboxStorageStatus::RefreshingUnknown
        ));
        let (changed, follow_up, _) =
            coordinator.finish_storage_refresh(retry, Err("retry failed".into()));
        assert!(changed);
        assert!(!follow_up);
        assert!(matches!(
            coordinator.storage_status,
            SandboxStorageStatus::Error {
                last_success_at: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn automatic_storage_preview_retries_store_busy_once_per_bootstrap_attempt() {
        let mut coordinator = BootstrapCoordinator::default();
        coordinator.storage_admission_ready = true;
        let (first, _) = coordinator
            .prepare_automatic_storage_refresh()
            .expect("first automatic preview");
        let mut busy = report(1);
        busy.skip_counts
            .insert(SandboxBuildCacheReclaimSkipReason::StoreBusy, 1);
        let (changed, follow_up, store_busy_retry) =
            coordinator.finish_storage_refresh(first, Ok(busy.clone()));
        assert!(changed);
        assert!(store_busy_retry);
        assert!(
            follow_up,
            "transient snapshot-metadata contention gets one automatic retry"
        );
        assert!(matches!(
            coordinator.storage_status,
            SandboxStorageStatus::RefreshingUnknown
        ));

        let (retry, _) = coordinator
            .prepare_automatic_storage_refresh()
            .expect("bounded StoreBusy retry");
        let (changed, follow_up, store_busy_retry) =
            coordinator.finish_storage_refresh(retry, Ok(busy));
        assert!(changed);
        assert!(!follow_up, "StoreBusy retry is bounded for this attempt");
        assert!(!store_busy_retry);

        coordinator.prepare_handshake();
        assert!(
            coordinator.storage_busy_retry_available,
            "a new bootstrap attempt owns a fresh bounded retry"
        );
    }

    #[test]
    fn initial_snapshot_restoration_is_apply_once() {
        let mut coordinator = BootstrapCoordinator::default();
        assert!(coordinator.take_initial_snapshot_application());
        assert!(!coordinator.take_initial_snapshot_application());
    }

    #[test]
    fn a_status_read_owed_is_ended_only_by_a_read_that_started_after_it_was_owed() {
        let mut coordinator = BootstrapCoordinator::default();
        assert!(!coordinator.status_read_owed());
        let (_, running, _) = coordinator
            .prepare_usage_refresh()
            .expect("a usage refresh starts");

        coordinator.owe_a_status_read();
        assert!(coordinator.status_read_owed());
        coordinator.status_read_applied(running);
        assert!(
            coordinator.status_read_owed(),
            "a read that was running when the answer was lost may be older than the write"
        );

        let with_a_snapshot = coordinator.prepare_snapshot_usage();
        coordinator.status_read_applied(with_a_snapshot);
        assert!(
            !coordinator.status_read_owed(),
            "the read that comes with a reconnect's snapshot started after the write"
        );

        coordinator.owe_a_status_read();
        coordinator.status_read_applied(with_a_snapshot);
        assert!(coordinator.status_read_owed());
        let (_, later, _) = coordinator
            .prepare_usage_refresh()
            .expect("a later usage refresh starts");
        coordinator.status_read_applied(later);
        assert!(!coordinator.status_read_owed());
    }

    #[test]
    fn a_status_read_is_older_than_a_write_when_it_started_before_the_write_came_back() {
        let mut coordinator = BootstrapCoordinator::default();
        let (_, first, _) = coordinator
            .prepare_usage_refresh()
            .expect("a usage refresh starts");
        assert!(
            !coordinator.status_read_started_before_the_last_write(first),
            "with no write every read is applied"
        );

        coordinator.note_a_model_control_write();
        assert!(coordinator.status_read_started_before_the_last_write(first));
        assert!(
            !coordinator.status_read_owed(),
            "an accepted write holds no edit back"
        );
        let with_a_snapshot = coordinator.prepare_snapshot_usage();
        assert!(!coordinator.status_read_started_before_the_last_write(with_a_snapshot));

        // A write the daemon did not confirm is a write too.
        coordinator.owe_a_status_read();
        assert!(coordinator.status_read_started_before_the_last_write(with_a_snapshot));
        let (_, later, _) = coordinator
            .prepare_usage_refresh()
            .expect("a later usage refresh starts");
        assert!(!coordinator.status_read_started_before_the_last_write(later));
    }

    #[test]
    fn optional_refresh_generations_do_not_clear_or_replace_newer_work() {
        let mut coordinator = BootstrapCoordinator::default();
        coordinator.attempt = 7;

        let snapshot_usage = coordinator.prepare_snapshot_usage();
        let (_, usage_first, _) = coordinator
            .prepare_usage_refresh()
            .expect("first usage refresh starts");
        assert!(
            !coordinator.finish_usage_refresh(snapshot_usage),
            "an older snapshot usage result cannot settle newer optional work"
        );
        assert_eq!(
            coordinator.active_usage_refresh_generation,
            Some(usage_first)
        );
        coordinator.usage_refresh_handle = None;
        assert!(coordinator.finish_usage_refresh(usage_first));
        let (_, usage_second, _) = coordinator
            .prepare_usage_refresh()
            .expect("second usage refresh starts");
        assert!(!coordinator.finish_usage_refresh(usage_first));
        assert_eq!(
            coordinator.active_usage_refresh_generation,
            Some(usage_second)
        );
        assert!(coordinator.finish_usage_refresh(usage_second));

        let (_, config_first, _) = coordinator
            .prepare_config_refresh()
            .expect("first config refresh starts");
        coordinator.config_refresh_handle = None;
        assert!(coordinator.finish_config_refresh(config_first));
        let (_, config_second, _) = coordinator
            .prepare_config_refresh()
            .expect("second config refresh starts");
        assert!(!coordinator.finish_config_refresh(config_first));
        assert_eq!(
            coordinator.active_config_refresh_generation,
            Some(config_second)
        );
        assert!(coordinator.finish_config_refresh(config_second));
    }

    #[test]
    fn post_handshake_storage_preview_survives_a_prehandshake_direct_request() {
        let mut coordinator = BootstrapCoordinator::default();
        let direct_generation = coordinator.begin_direct_storage_refresh();
        let _ = coordinator.prepare_handshake().expect("handshake starts");

        assert!(!coordinator.storage_started_for_attempt);
        assert!(coordinator.prepare_automatic_storage_refresh().is_none());
        assert!(coordinator.admit_automatic_storage_refresh());
        assert!(coordinator.prepare_automatic_storage_refresh().is_none());
        assert!(coordinator.storage_follow_up);
        let (_, follow_up, _) =
            coordinator.finish_storage_refresh(direct_generation, Ok(report(3)));
        assert!(
            follow_up,
            "post-handshake preview remains scheduled after direct work"
        );
    }

    #[test]
    fn automatic_storage_is_owned_post_handshake_but_admitted_after_session_identity() {
        let mut coordinator = BootstrapCoordinator::default();
        let _ = coordinator.prepare_handshake().expect("handshake starts");

        assert!(coordinator.prepare_automatic_storage_refresh().is_none());
        assert!(coordinator.storage_requested_for_attempt);
        assert!(!coordinator.storage_started_for_attempt);
        assert!(coordinator.active_storage_generation.is_none());
        assert!(matches!(
            coordinator.storage_status,
            SandboxStorageStatus::RefreshingUnknown
        ));

        assert!(coordinator.admit_automatic_storage_refresh());
        let (generation, _) = coordinator
            .prepare_automatic_storage_refresh()
            .expect("identity settlement admits the automatic preview");
        assert_eq!(coordinator.active_storage_generation, Some(generation));
        assert!(coordinator.storage_started_for_attempt);
    }

    #[tokio::test]
    async fn essential_handshake_is_single_flight_and_retry_bounded() {
        let mut coordinator = BootstrapCoordinator::default();
        let (attempt, _) = coordinator.prepare_handshake().expect("first handshake");
        coordinator.handshake_handle = Some(tokio::spawn(async {}));
        assert!(coordinator.prepare_handshake().is_none());
        assert_eq!(coordinator.attempt(), attempt);
        coordinator.handshake_handle.take().unwrap().abort();
        coordinator.schedule_retry();
        assert!(coordinator.prepare_handshake().is_none());
        coordinator.retry_at = Some(Instant::now());
        let (retry_attempt, _) = coordinator
            .prepare_handshake()
            .expect("one retry starts after its bounded delay");
        assert_eq!(retry_attempt, attempt + 1);
    }

    #[tokio::test]
    async fn subscribe_key_loss_delays_the_next_connection() {
        use crate::notification_stream::{NotificationStreamEvent, NotificationStreamLoss};
        let (_dir, socket, listener) = handshake_socket();
        let mut app = unreachable_app();
        app.client = DaemonClient::new(socket);
        app.poll.connected = true;
        let started = Instant::now();
        let loss = NotificationStreamLoss::Subscribe("operator_key_invalid".into());
        assert!(app.apply_notification_stream_event(NotificationStreamEvent::Lost(loss)));
        assert!(!app.poll.connected);
        assert!(!app.bootstrap_should_start());
        let _connection = tokio::time::timeout(BOOTSTRAP_RETRY_DELAY * 3, listener.accept())
            .await
            .expect("reconnect without a poll")
            .unwrap();
        assert!(started.elapsed() >= BOOTSTRAP_RETRY_DELAY);
    }

    /// Answer `count` `UpdateDaemonConfig` calls with ok on one connection.
    async fn answer_config_writes(listener: tokio::net::UnixListener, count: usize) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let Ok((stream, _)) = listener.accept().await else {
            panic!("client never connected");
        };
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        for _ in 0..count {
            let Ok(Some(line)) = lines.next_line().await else {
                return;
            };
            let Ok(request) = serde_json::from_str::<Value>(&line) else {
                panic!("bad request: {line}");
            };
            let response = serde_json::json!({
                "jsonrpc": "2.0",
                "id": request["id"],
                "result": {"ok": true},
            });
            let Ok(()) = write.write_all(format!("{response}\n").as_bytes()).await else {
                panic!("failed to answer");
            };
        }
    }

    /// #2882: a `GetDaemonConfig` read that was in flight while this TUI wrote
    /// `editing_mode` holds the pre-write value. Applying it reverted the
    /// cached setting, so the composer kept the previous mode until some later
    /// refresh. The stale result is dropped and read again instead.
    #[tokio::test]
    async fn a_config_read_that_raced_a_write_never_reverts_the_written_value() {
        use crate::settings::DaemonFeatureEntry;
        use rsi_common::editing_mode::EditingMode;

        let Ok(dir) = crate::test_support::socket_tempdir() else {
            panic!("tempdir");
        };
        let socket = dir.path().join("daemon.sock");
        let Ok(listener) = tokio::net::UnixListener::bind(&socket) else {
            panic!("bind");
        };
        let server = tokio::spawn(answer_config_writes(listener, 1));
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.client = crate::client::DaemonClient::new(socket);
        let Ok(()) = app.client.connect().await else {
            panic!("connect");
        };
        app.poll.connected = true;
        app.poll.authoritative_config_ready = true;
        DaemonFeatureEntry::update_from_json(
            &mut app.daemon_features,
            &serde_json::json!({ "editing_mode": "vim" }),
        );

        // A refresh starts and reads "vim" ...
        app.request_daemon_config_refresh();
        let attempt = app.bootstrap.attempt();
        let generation = app.bootstrap.active_config_refresh_generation;
        let Some(generation) = generation else {
            panic!("a refresh is active");
        };
        // ... then this TUI writes "standard" and mirrors it ...
        let Ok(()) = app
            .client
            .update_daemon_config("editing_mode", serde_json::json!("standard"))
            .await
        else {
            panic!("write");
        };
        DaemonFeatureEntry::update_from_json(
            &mut app.daemon_features,
            &serde_json::json!({ "editing_mode": "standard" }),
        );
        // ... and only then the stale "vim" read arrives.
        app.apply_bootstrap_event(BootstrapEvent::DaemonConfigRefresh {
            attempt,
            generation,
            result: Ok(serde_json::json!({ "editing_mode": "vim" })),
        });
        assert_eq!(app.editing_mode(), Some(EditingMode::Standard));
        // The dropped read is replaced by a fresh one.
        assert_ne!(
            app.bootstrap.active_config_refresh_generation,
            Some(generation)
        );
        assert!(app.bootstrap.active_config_refresh_generation.is_some());
        let Ok(()) = server.await else {
            panic!("server");
        };
    }

    fn unreachable_app() -> App {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.client = crate::client::DaemonClient::new(PathBuf::from("/nonexistent/daemon.sock"));
        app
    }

    fn fail_handshake(app: &mut App) {
        app.bootstrap.retry_at = None;
        let _ = app.bootstrap.prepare_handshake();
        let attempt = app.bootstrap.attempt();
        app.apply_bootstrap_event(BootstrapEvent::Handshake {
            attempt,
            result: Err(HandshakeFailure::Unreachable(
                "No such file or directory".into(),
            )),
        });
    }

    #[tokio::test]
    async fn bad_operator_key_names_the_file_once_and_keeps_retrying() {
        let mut app = unreachable_app();
        let _ = app.bootstrap.prepare_handshake();
        app.apply_bootstrap_event(BootstrapEvent::Handshake {
            attempt: app.bootstrap.attempt(),
            result: Err(HandshakeFailure::Unreachable(
                crate::client::ClientError::OperatorKey.to_string(),
            )),
        });
        let banner = app.persistent_banner_text().unwrap();
        assert_eq!(banner.lines().count(), 1);
        assert!(banner.contains("daemon.operator-key"));
        assert!(
            !app.session_list_empty_message()
                .contains("daemon.operator-key")
        );
        assert!(app.bootstrap.needs_retry());
    }

    #[tokio::test]
    async fn no_daemon_shows_one_line_naming_the_socket_and_keeps_the_reconnect_loop() {
        let mut app = unreachable_app();
        assert_eq!(app.persistent_banner_text(), None);
        fail_handshake(&mut app);
        let banner = app
            .persistent_banner_text()
            .expect("a banner after a failed handshake");
        assert_eq!(
            banner,
            "No daemon answers at /nonexistent/daemon.sock; retrying"
        );
        assert!(!banner.contains('\n'));
        assert!(
            app.bootstrap.needs_retry(),
            "the reconnect loop keeps going"
        );
        for _ in 0..3 {
            fail_handshake(&mut app);
        }
        assert_eq!(
            app.persistent_banner_text().as_deref(),
            Some(banner.as_str())
        );
        assert!(app.bootstrap.needs_retry());
    }

    #[tokio::test]
    async fn a_failed_handshake_starts_no_launch_event_and_no_process() {
        let mut app = unreachable_app();
        fail_handshake(&mut app);
        fail_handshake(&mut app);
        let waited = tokio::time::timeout(Duration::from_millis(200), app.bootstrap.recv()).await;
        assert!(waited.is_err(), "no background launch reports back");
    }

    /// Long enough for the in-process replies below, short enough to wait out.
    const TEST_STEP_TIMEOUT: Duration = Duration::from_secs(1);

    fn handshake_socket() -> (tempfile::TempDir, PathBuf, tokio::net::UnixListener) {
        let Ok(dir) = crate::test_support::socket_tempdir() else {
            panic!("tempdir");
        };
        let socket = dir.path().join("daemon.sock");
        let Ok(listener) = tokio::net::UnixListener::bind(&socket) else {
            panic!("bind");
        };
        (dir, socket, listener)
    }

    /// Answer requests until `hang_on` arrives, then hold the socket open and
    /// silent. Returns every (method, id) the connection received.
    async fn answer_until(
        stream: tokio::net::UnixStream,
        hang_on: Option<&str>,
    ) -> Vec<(String, i64)> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let mut seen = Vec::new();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(request) = serde_json::from_str::<Value>(&line) else {
                panic!("bad request: {line}");
            };
            let method = request["method"].as_str().unwrap_or_default().to_string();
            seen.push((method.clone(), request["id"].as_i64().unwrap_or_default()));
            if hang_on == Some(method.as_str()) {
                // The client gives up and closes; the loop's next read ends.
                continue;
            }
            let result = if method == "GetDaemonCapabilities" {
                serde_json::json!(DaemonCapabilities::default())
            } else if ["ListSessions", "ListProjects", "ListLabels"].contains(&method.as_str()) {
                serde_json::json!([])
            } else {
                serde_json::json!({})
            };
            let response = serde_json::json!({
                "jsonrpc": "2.0",
                "id": request["id"],
                "result": result,
            });
            if write
                .write_all(format!("{response}\n").as_bytes())
                .await
                .is_err()
            {
                break;
            }
        }
        seen
    }

    fn assert_busy_within_deadline(
        result: Result<HandshakeSuccess, HandshakeFailure>,
        started: Instant,
    ) {
        let elapsed = started.elapsed();
        assert!(
            matches!(
                result,
                Err(HandshakeFailure::Busy { seconds })
                    if seconds == TEST_STEP_TIMEOUT.as_secs()
            ),
            "a silent daemon ends the attempt as busy"
        );
        assert!(
            elapsed >= TEST_STEP_TIMEOUT && elapsed < TEST_STEP_TIMEOUT * 4,
            "the attempt ended at its deadline, after {elapsed:?}"
        );
    }

    /// Each step gets its own deadline, and a timeout fails the whole attempt:
    /// on capabilities it is not an old daemon, and on health or config it is
    /// not a connected TUI holding a client with an unread reply.
    #[tokio::test]
    async fn every_handshake_step_that_goes_silent_fails_the_attempt_as_busy() {
        for method in [
            "GetDaemonCapabilities",
            "GetDaemonInfo",
            "GetHealthStatus",
            "GetDaemonConfig",
        ] {
            let (_dir, socket, listener) = handshake_socket();
            let server = tokio::spawn(async move {
                let Ok((stream, _)) = listener.accept().await else {
                    panic!("client never connected");
                };
                answer_until(stream, Some(method)).await
            });
            let started = Instant::now();
            let result = perform_handshake(socket, TEST_STEP_TIMEOUT).await;
            assert_busy_within_deadline(result, started);
            let Ok(seen) = server.await else {
                panic!("server panicked");
            };
            assert_eq!(
                seen.last().map(|(seen, _)| seen.as_str()),
                Some(method),
                "the attempt stopped at the silent step"
            );
        }
    }

    /// A socket that accepts and never replies, end to end through the event
    /// the main task applies: retry scheduled, in-flight cleared, the operator
    /// told the daemon is busy, and nothing started over the live daemon.
    #[tokio::test]
    async fn a_socket_that_never_replies_ends_in_a_retry_and_shows_the_daemon_busy() {
        let (_dir, socket, listener) = handshake_socket();
        let server = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                panic!("client never connected");
            };
            // Hold the connection open without reading or answering.
            std::future::pending::<()>().await;
            drop(stream);
        });
        let mut app = unreachable_app();
        let Some((attempt, tx)) = app.bootstrap.prepare_handshake() else {
            panic!("handshake starts");
        };
        app.poll.bootstrap_in_flight = true;
        app.bootstrap.handshake_handle = Some(tokio::spawn(run_handshake(
            socket,
            attempt,
            tx,
            TEST_STEP_TIMEOUT,
        )));
        let started = Instant::now();
        let Ok(Some(event)) =
            tokio::time::timeout(TEST_STEP_TIMEOUT * 4, app.bootstrap.recv()).await
        else {
            panic!("the attempt reports back within its deadline");
        };
        assert!(started.elapsed() >= TEST_STEP_TIMEOUT);
        assert!(app.apply_bootstrap_event(event));

        assert!(!app.poll.bootstrap_in_flight);
        assert!(!app.bootstrap.handshake_in_flight());
        assert!(app.bootstrap.needs_retry());
        assert!(!app.poll.connected);
        assert_eq!(
            app.session_list_empty_message(),
            "Connection error: Daemon busy (no reply in 1 s) · retrying"
        );
        assert_eq!(
            app.persistent_banner_text().as_deref(),
            Some("Daemon busy (no reply in 1 s); retrying")
        );
        server.abort();
    }

    /// The retry opens a new connection whose ids restart, so a reply abandoned
    /// on the first connection cannot answer it.
    #[tokio::test]
    async fn a_retry_after_a_timeout_runs_on_a_fresh_connection() {
        let (_dir, socket, listener) = handshake_socket();
        let server = tokio::spawn(async move {
            let Ok((first, _)) = listener.accept().await else {
                panic!("first attempt never connected");
            };
            let silent = tokio::spawn(answer_until(first, Some("GetDaemonCapabilities")));
            let Ok((second, _)) = listener.accept().await else {
                panic!("retry never connected");
            };
            let retried = answer_until(second, None).await;
            (silent.await, retried)
        });
        let started = Instant::now();
        let first = perform_handshake(socket.clone(), TEST_STEP_TIMEOUT).await;
        assert_busy_within_deadline(first, started);

        let Ok(retry) = perform_handshake(socket, TEST_STEP_TIMEOUT).await else {
            panic!("the retry reaches a daemon that answers");
        };
        assert!(!retry.compatibility_fallback);
        assert!(retry.client.is_connected());
        assert!(retry.config.is_ok());
        drop(retry);

        let Ok((Ok(silent), retried)) = server.await else {
            panic!("server panicked");
        };
        assert_eq!(silent, vec![("GetDaemonCapabilities".to_string(), 1)]);
        assert_eq!(
            retried.first(),
            Some(&("GetDaemonCapabilities".to_string(), 1)),
            "the retry is a new client on a new connection"
        );
    }

    #[tokio::test]
    async fn unsafe_reopen_during_handshake_ends_with_one_socket_notice() {
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::{AsyncBufReadExt, BufReader};

        let (dir, socket, listener) = handshake_socket();
        let key = dir.path().join(rsi_common::identity::OPERATOR_KEY_FILENAME);
        std::fs::write(&key, [7; 32]).unwrap();
        for path in [&key, &socket] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut lines = BufReader::new(stream).lines();
            let line = lines.next_line().await.unwrap().unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], "GetDaemonCapabilities");
            // EOF forces a safe read to reopen, now against an unsafe endpoint.
            std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o666)).unwrap();
        });
        let client = DaemonClient::for_test_daemon(dir.path());
        let result = handshake_with_client(client, TEST_STEP_TIMEOUT).await;
        server.await.unwrap();
        let mut app = unreachable_app();
        let (attempt, _) = app.bootstrap.prepare_handshake().unwrap();
        app.apply_bootstrap_event(BootstrapEvent::Handshake { attempt, result });
        let notice = crate::client::OPERATOR_SOCKET_NOTICE;
        assert_eq!(
            app.persistent_banner_text().unwrap(),
            format!("{notice}. Retrying…")
        );
        assert!(!app.session_list_empty_message().contains(notice));
        assert!(app.bootstrap.needs_retry());
    }

    #[tokio::test]
    async fn operator_key_refusal_ends_every_handshake_step() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        for refused in [
            "GetDaemonCapabilities",
            "GetDaemonInfo",
            "GetHealthStatus",
            "GetDaemonConfig",
        ] {
            let (_dir, socket, listener) = handshake_socket();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                while let Some(line) = lines.next_line().await.unwrap() {
                    let request: Value = serde_json::from_str(&line).unwrap();
                    let mut response = serde_json::json!({"jsonrpc":"2.0","id":request["id"]});
                    if request["method"] == refused {
                        response["error"] =
                            serde_json::json!({"code":-32600,"message":"operator_key_invalid"});
                    } else {
                        response["result"] = serde_json::json!({});
                    }
                    write
                        .write_all(format!("{response}\n").as_bytes())
                        .await
                        .unwrap();
                    if request["method"] == refused {
                        return;
                    }
                }
                panic!("never received {refused}");
            });
            let result = perform_handshake(socket, TEST_STEP_TIMEOUT).await;
            assert!(
                matches!(result, Err(HandshakeFailure::Unreachable(ref message))
                if message == crate::client::OPERATOR_KEY_NOTICE),
                "{refused}"
            );
            server.await.unwrap();
        }
    }

    /// An answered capabilities failure is still how an old daemon looks.
    #[tokio::test]
    async fn an_answered_capabilities_error_still_selects_the_compatibility_fallback() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (_dir, socket, listener) = handshake_socket();
        let server = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                panic!("client never connected");
            };
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(request) = serde_json::from_str::<Value>(&line) else {
                    panic!("bad request: {line}");
                };
                let response = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": request["id"],
                    "error": {"code": -32601, "message": "Method not found"},
                });
                let _ = write.write_all(format!("{response}\n").as_bytes()).await;
            }
        });
        let Ok(success) = perform_handshake(socket, TEST_STEP_TIMEOUT).await else {
            panic!("an answering old daemon completes the handshake");
        };
        assert!(success.compatibility_fallback);
        drop(success);
        server.abort();
    }

    /// Collect the events a background read sends, stopping at `done` or after
    /// `limit`.
    async fn collect_events(
        rx: &mut mpsc::Receiver<BootstrapEvent>,
        limit: Duration,
        done: impl Fn(&BootstrapEvent) -> bool,
    ) -> Vec<BootstrapEvent> {
        let mut events = Vec::new();
        let deadline = tokio::time::Instant::now() + limit;
        while let Ok(Some(event)) = tokio::time::timeout_at(deadline, rx.recv()).await {
            let last = done(&event);
            events.push(event);
            if last {
                break;
            }
        }
        events
    }

    /// An essential snapshot step that goes silent reports the daemon busy and
    /// fails the snapshot, which is what schedules the retry (#5785).
    #[tokio::test]
    async fn a_snapshot_whose_session_list_goes_silent_reports_busy_and_fails_for_retry() {
        let (_dir, socket, listener) = handshake_socket();
        let server = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                panic!("client never connected");
            };
            answer_until(stream, Some("ListSessions")).await
        });
        let (tx, mut rx) = mpsc::channel(BOOTSTRAP_RESULT_CAPACITY);
        let started = Instant::now();
        let task = tokio::spawn(run_snapshot(
            socket,
            7,
            Vec::new(),
            None,
            tx,
            TEST_STEP_TIMEOUT,
        ));
        let events = collect_events(&mut rx, TEST_STEP_TIMEOUT * 4, |event| {
            matches!(event, BootstrapEvent::SessionSnapshot { .. })
        })
        .await;
        assert!(started.elapsed() >= TEST_STEP_TIMEOUT);
        assert!(
            matches!(
                events.first(),
                Some(BootstrapEvent::DaemonBusy { attempt: 7, seconds })
                    if *seconds == TEST_STEP_TIMEOUT.as_secs()
            ),
            "the operator is told the daemon is busy"
        );
        let expected = crate::client::ClientError::Timeout(TEST_STEP_TIMEOUT.as_secs()).to_string();
        assert!(
            matches!(
                events.get(1),
                Some(BootstrapEvent::SessionSnapshot { attempt: 7, result: Err(error) })
                    if *error == expected
            ),
            "the snapshot fails with the timeout so it retries"
        );
        assert!(task.await.is_ok(), "the read ends instead of hanging");
        let Ok(seen) = server.await else {
            panic!("server panicked");
        };
        assert_eq!(
            seen.last().map(|(method, _)| method.as_str()),
            Some("ListSessions")
        );
    }

    /// An optional step that goes silent still settles the snapshot: the
    /// sessions arrive, the busy notice is sent once, the remaining steps are
    /// not sent on the connection, and the task finishes so a later snapshot is
    /// not blocked by a stuck handle.
    #[tokio::test]
    async fn a_snapshot_whose_optional_step_goes_silent_still_finishes() {
        let (_dir, socket, listener) = handshake_socket();
        let server = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                panic!("client never connected");
            };
            answer_until(stream, Some("ListProjects")).await
        });
        let (tx, mut rx) = mpsc::channel(BOOTSTRAP_RESULT_CAPACITY);
        let task = tokio::spawn(run_snapshot(
            socket,
            3,
            Vec::new(),
            Some((None, 1)),
            tx,
            TEST_STEP_TIMEOUT,
        ));
        let events = collect_events(&mut rx, TEST_STEP_TIMEOUT * 4, |event| {
            matches!(event, BootstrapEvent::SnapshotFinished { .. })
        })
        .await;
        assert!(
            matches!(
                events.last(),
                Some(BootstrapEvent::SnapshotFinished { attempt: 3 })
            ),
            "the snapshot finishes"
        );
        assert!(events.iter().any(|event| matches!(
            event,
            BootstrapEvent::SessionSnapshot {
                attempt: 3,
                result: Ok(_)
            }
        )));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, BootstrapEvent::DaemonBusy { attempt: 3, .. }))
                .count(),
            1,
            "busy is reported once, not once per later step"
        );
        assert!(events.iter().any(|event| matches!(
            event,
            BootstrapEvent::SnapshotMetadata { metadata, .. }
                if metadata.projects.is_err() && metadata.labels.is_err()
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            BootstrapEvent::SnapshotUsageStatus { usage: Err(_), .. }
        )));
        assert!(task.await.is_ok());
        let Ok(seen) = server.await else {
            panic!("server panicked");
        };
        assert_eq!(
            seen.last().map(|(method, _)| method.as_str()),
            Some("ListProjects"),
            "nothing was sent after the silent step"
        );
    }

    /// A silent storage scan settles as an error that clears the in-flight
    /// generation, and the operator is told the daemon is busy.
    #[tokio::test]
    async fn a_storage_status_that_goes_silent_settles_as_an_error_and_reports_busy() {
        let (_dir, socket, listener) = handshake_socket();
        let server = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                panic!("client never connected");
            };
            answer_until(stream, Some("GetSandboxStorageStatus")).await
        });
        let (tx, mut rx) = mpsc::channel(BOOTSTRAP_RESULT_CAPACITY);
        let task = tokio::spawn(run_storage_status(
            socket,
            5,
            9,
            tx,
            Duration::ZERO,
            TEST_STEP_TIMEOUT,
        ));
        let events = collect_events(&mut rx, TEST_STEP_TIMEOUT * 4, |event| {
            matches!(event, BootstrapEvent::StorageStatus { .. })
        })
        .await;
        assert!(matches!(
            events.first(),
            Some(BootstrapEvent::DaemonBusy { attempt: 5, .. })
        ));
        let expected = crate::client::ClientError::Timeout(TEST_STEP_TIMEOUT.as_secs()).to_string();
        let Some(BootstrapEvent::StorageStatus { generation, result }) = events.get(1) else {
            panic!("the storage status settles");
        };
        assert_eq!(*generation, 9);
        assert_eq!(result.as_ref().err(), Some(&expected));

        let mut coordinator = BootstrapCoordinator::default();
        coordinator.storage_generation = 9;
        coordinator.active_storage_generation = Some(9);
        let (changed, _, _) = coordinator.finish_storage_refresh(9, Err(expected.clone()));
        assert!(changed);
        assert!(coordinator.active_storage_generation.is_none());
        assert!(matches!(
            coordinator.storage_status,
            SandboxStorageStatus::Error { ref message, .. } if *message == expected
        ));
        task.abort();
        server.abort();
    }
    #[test]
    fn a_config_read_with_no_write_in_between_is_applied() {
        let mut coordinator = BootstrapCoordinator::default();
        coordinator.config_refresh_write_epoch = 4;
        assert!(!coordinator.config_refresh_raced_write(4));
        assert!(coordinator.config_refresh_raced_write(6));
    }

    fn restart_record(age: chrono::Duration) -> rsi_common::rpc::DaemonRestartRecordV1 {
        let observed_at = Utc::now() - age;
        rsi_common::rpc::DaemonRestartRecordV1 {
            id: Uuid::new_v4(),
            observed_at,
            last_healthy_at: observed_at - chrono::Duration::minutes(3), // test-host-dependencies: allow offsets are minutes to days from the 1 h window, far beyond test runtime
            failed_probes: vec!["store_probe_timeout".to_string()],
        }
    }

    /// Run one successful handshake whose health read carries `restart`.
    fn handshake_with_restart(
        app: &mut App,
        restart: Option<&rsi_common::rpc::DaemonRestartRecordV1>,
    ) {
        let health: HealthStatusResponse = serde_json::from_value(serde_json::json!({
            "persistence_queue_depth": 0,
            "persistence_queue_capacity": 1,
            "last_command_duration_ms": 0,
            "project_cache_size": 0,
            "latest_daemon_restart": restart,
        }))
        .expect("health fixture");
        app.bootstrap.retry_at = None;
        let _ = app.bootstrap.prepare_handshake();
        let attempt = app.bootstrap.attempt();
        app.apply_bootstrap_event(BootstrapEvent::Handshake {
            attempt,
            result: Ok(HandshakeSuccess {
                client: DaemonClient::new(PathBuf::from("/nonexistent/daemon.sock")),
                capabilities: compatibility_capabilities(),
                compatibility_fallback: true,
                daemon_info: None,
                health: Ok(health),
                startup_preserved: None,
                config: Err("not read in this test".to_string()),
            }),
        });
    }

    fn restart_notifications(app: &App) -> Vec<&crate::types::Notification> {
        app.notifications
            .iter()
            .filter(|n| n.message.starts_with("Daemon watchdog restarted"))
            .collect()
    }

    #[tokio::test]
    async fn a_ten_day_old_watchdog_restart_is_a_dated_low_priority_entry_not_a_header_banner() {
        let mut app = unreachable_app();
        let restart = restart_record(chrono::Duration::days(10));
        handshake_with_restart(&mut app, Some(&restart));

        let shown = restart_notifications(&app);
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].priority, crate::types::NotificationPriority::Low);
        assert!(
            shown[0].message.contains("10 d ago"),
            "{}",
            shown[0].message
        );
        assert!(
            shown[0].message.contains("store_probe_timeout"),
            "{}",
            shown[0].message
        );
        // The header shows only Medium and above.
        assert!(
            app.notifications
                .iter()
                .all(|n| n.priority < crate::types::NotificationPriority::High)
        );
    }

    #[tokio::test]
    async fn a_fresh_watchdog_restart_is_a_high_priority_banner_with_its_age() {
        let mut app = unreachable_app();
        let restart = restart_record(chrono::Duration::minutes(5));
        handshake_with_restart(&mut app, Some(&restart));

        let shown = restart_notifications(&app);
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].priority, crate::types::NotificationPriority::High);
        assert!(
            shown[0].message.contains("5 min ago"),
            "{}",
            shown[0].message
        );
        assert_eq!(app.announced_daemon_restart, Some(restart.id));
    }

    #[tokio::test]
    async fn a_reconnect_does_not_announce_the_same_restart_at_high_priority_again() {
        let mut app = unreachable_app();
        let restart = restart_record(chrono::Duration::minutes(5));
        handshake_with_restart(&mut app, Some(&restart));
        handshake_with_restart(&mut app, Some(&restart));

        let shown = restart_notifications(&app);
        assert_eq!(shown.len(), 2);
        assert_eq!(shown[0].priority, crate::types::NotificationPriority::High);
        assert_eq!(shown[1].priority, crate::types::NotificationPriority::Low);
    }

    #[tokio::test]
    async fn a_restart_after_the_last_healthy_sighting_is_news_even_beyond_the_window() {
        let mut app = unreachable_app();
        // This TUI saw a healthy daemon (no restart yet) three hours ago.
        app.last_healthy_daemon_seen_at = Some(Utc::now() - chrono::Duration::hours(3)); // test-host-dependencies: allow production reads Utc::now at bootstrap; margins are hours
        let restart = restart_record(chrono::Duration::hours(2));
        handshake_with_restart(&mut app, Some(&restart));

        let shown = restart_notifications(&app);
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].priority, crate::types::NotificationPriority::High);
        assert!(shown[0].message.contains("2 h ago"), "{}", shown[0].message);
    }

    #[tokio::test]
    async fn a_restart_older_than_the_last_healthy_sighting_is_not_news() {
        let mut app = unreachable_app();
        app.last_healthy_daemon_seen_at = Some(Utc::now() - chrono::Duration::minutes(10)); // test-host-dependencies: allow production reads Utc::now at bootstrap; margins are hours
        let restart = restart_record(chrono::Duration::hours(2));
        handshake_with_restart(&mut app, Some(&restart));

        let shown = restart_notifications(&app);
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].priority, crate::types::NotificationPriority::Low);
        assert!(shown[0].message.contains("2 h ago"), "{}", shown[0].message);
    }

    fn app_on(socket: &str) -> (App, std::path::PathBuf) {
        let socket = std::path::PathBuf::from(socket);
        let app = App::new(DaemonClient::new(socket.clone()));
        (app, socket)
    }

    #[test]
    fn custom_providers_are_asked_of_a_daemon_with_no_list() {
        let (app, socket) = app_on("/nonexistent/hiding-rule/s05-absent.sock");
        crate::served_methods::forget_served_methods(&socket);
        assert!(app.asks_for_custom_providers(true));
        assert!(!app.asks_for_custom_providers(false));
    }

    #[test]
    fn custom_providers_are_not_asked_of_a_daemon_that_does_not_list_them() {
        let (app, socket) = app_on("/nonexistent/hiding-rule/s05-missing.sock");
        crate::served_methods::record_served_methods(
            &socket,
            Some(["ListSessions".to_string()].into_iter().collect()),
        );
        let asked = app.asks_for_custom_providers(true);
        crate::served_methods::forget_served_methods(&socket);
        assert!(!asked);
    }

    #[test]
    fn custom_providers_are_asked_of_a_daemon_that_lists_them() {
        let (app, socket) = app_on("/nonexistent/hiding-rule/s05-listed.sock");
        crate::served_methods::record_served_methods(
            &socket,
            Some(["ListCustomProviders".to_string()].into_iter().collect()),
        );
        let asked = app.asks_for_custom_providers(true);
        crate::served_methods::forget_served_methods(&socket);
        assert!(asked);
    }
}
