//! #9520 outcomes 4 and 6, #9522 outcomes 1 to 7: `LaunchSession`,
//! `ContinueSession`, queued operator-message turns, interrupts, turn bounds
//! (stream idle and whole-turn wall clock), explicit provider stop on event
//! store errors, and per-turn result/usage accounting.
//!
//! One launch path, and it is the kept one. In order, for a fresh launch and
//! for a continued turn alike:
//!
//! 1. `rsid_providers::launch_admission::launch_admission_request` builds the
//!    model-admission request, `admit_launch_invocation_with_facts` admits it;
//! 2. #9521: `crate::sandbox` gives a launch in a git repository its own
//!    sandbox from the kept allocator (fresh launch only), and
//!    `rsid_providers::starting_session::build_starting_session` makes the
//!    `Starting` row that records it, written with its custody root;
//! 3. #9521: `crate::sandbox::Sandboxes::open` authenticates the sandbox and
//!    makes its execution scratch, for a fresh launch and for a continued
//!    turn; the provider's directory and scratch come from it;
//! 4. `rsid_providers::launch_dispatch::check` takes the dispatch check and
//!    its hold, `try_acquire_spawn_guard` the single-flight guard;
//! 5. `rsid_providers::provider_spawn::spawn_provider_process` runs the
//!    preflight, the tool-policy guard and the provider's own client, which
//!    plans the worker fence (`worker_isolation`) before it spawns;
//! 6. `rsid_providers::provider_spawn::after_spawn` releases the hold and
//!    rechecks the dispatch (guarded against task aborts by
//!    `ProcessTerminateGuard`);
//! 7. each stream event goes through
//!    `rsid_providers::monitor::stream_rows::convert_recognized_stream_event`
//!    and `rsid_providers::monitor::result_usage` and is stored as it arrives;
//! 8. `rsid_providers::monitor::terminal::terminal_decision` settles the row
//!    after the `ProviderProcess` is confirmed stopped.
//!
//! What is written here is the order of those calls, the loop that reads the
//! provider's stream with interrupt and turn-bound handling, queued operator
//! messages, durable continue keys, and the refusals. Nothing here removes a
//! sandbox.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rsi_common::model_control::{ModelInvocationPurpose, ModelUsageConfidence};
use rsi_common::rpc::{ContinueSessionParams, INVALID_PARAMS, LaunchSessionParams, SeedIssueRef};
use rsi_common::session_profile::{SessionProfileId, resolve_profile};
use rsi_common::types::{
    ContextUsageConfidence, ConversationEvent, EventType, Project, Role,
    SandboxCustodyTransitionV1, SandboxKind, SandboxSpec, Session, SessionKind, SessionProvider,
    SessionStatus, TurnMetric,
};
use rsi_common::worker_fs_isolation::WorkerFsIsolationMode;
use rsid_core::error::{DaemonError, Result};
use rsid_providers::claude::{LaunchConfig, StreamEvent};
use rsid_providers::harness_loop::HarnessTurn;
use rsid_providers::launch_admission::{LaunchAdmissionFacts, launch_admission_request};
use rsid_providers::monitor::result_usage::{
    PromptTotals, ResultTurnMetric, add_cache_writes, amend_repeated_call, apply_result_usage,
    reconcile_claude_result, session_invocation_completion, session_prompt_baseline,
    settle_result_turn_metrics,
};
use rsid_providers::monitor::stream_rows::convert_recognized_stream_event;
use rsid_providers::monitor::terminal::{
    ProcessSettlementOutcome, TerminalDecision, TerminalEvidence, TerminalResult,
    TerminalRotationAction, TerminalTurnOutcome, result_evidence, terminal_decision,
};
use rsid_providers::monitor::{
    ProviderCall, TurnMetricLedger, build_turn_metric, extract_result_metadata,
    extract_token_usage, result_shortfall_usage,
};
use rsid_providers::provider::{CliProviderSession, ProviderSession};
use rsid_providers::provider_process::{
    ProcessTerminateGuard, ProviderProcess, exit_evidence_to_code,
};
use rsid_providers::provider_spawn::{
    FreshCliLauncher, QuarantineCustody, SpawnedProcess, after_spawn_with_before_stop,
    spawn_provider_process, start_harness_turn,
};
use rsid_providers::starting_session::build_starting_session;
use rsid_store::model_control::{
    AdmissionDecision, AdmissionPermit, InvocationCompletion, admit_launch_invocation_with_facts,
    admit_tentative_launch_invocation, complete_invocation,
};
use rsid_store::store::manager_actions::OperatorPause;
use rsid_store::store::turns::{AnswerTarget, ContinueAttempt, ContinueCommit};
use rsid_store::store_support::event_types::MonitorBreakReason;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::daemon::Daemon;
use crate::lifecycle::{check_durable_continue_key, continue_query_fingerprint};

#[path = "policy.rs"]
mod policy; // #9603: P4/D3c constrained turn-policy subprocess integration and P6 tail composition.

/// How long a clean stop waits for the turns it cancelled to settle.
const STOP_TURNS_GRACE: Duration = Duration::from_secs(20);
/// After the provider closed its stream, how long its process may take to
/// exit before it is stopped.
const EXIT_GRACE: Duration = Duration::from_secs(30);
/// After `InterruptSession` sends `SIGINT`, how long the provider may take to
/// exit before escalating to `SIGKILL` of its worker scope and process group.
const INTERRUPT_GRACE: Duration = Duration::from_secs(2);

fn invalid(error: impl std::fmt::Display) -> DaemonError {
    DaemonError::InvalidParam(format!("Invalid params: {error}"))
}

/// A typed refusal: `INVALID_PARAMS` whose message and `data.code` lead with
/// a stable code.
pub(crate) fn refusal(code: &'static str, detail: impl Into<String>) -> DaemonError {
    let detail = detail.into();
    DaemonError::StructuredRpc {
        rpc_code: INVALID_PARAMS,
        message: format!("{code}: {detail}"),
        data: json!({ "code": code, "detail": detail }),
    }
}

// #9764: Key prefix in `daemon_settings` storing per-session chosen launch profile (`default` | `lean`).
pub const SEED_SESSION_PROFILE_PREFIX: &str = "seed_session_profile:";

fn record_session_profile(
    conn: &rusqlite::Connection,
    session_id: Uuid,
    profile: SessionProfileId,
) -> Result<()> {
    conn.execute(
        "INSERT INTO daemon_settings (key, value, updated_at) VALUES (?1, ?2, ?3)",
        rusqlite::params![
            format!("{SEED_SESSION_PROFILE_PREFIX}{session_id}"),
            profile.as_str(),
            rsid_store::store::canonical_timestamp(chrono::Utc::now()),
        ],
    )?;
    Ok(())
}

/// The row of a session without a sandbox and its profile, visible together
/// or not at all, as `Sandboxes::insert_session` does for a sandboxed one.
fn insert_unsandboxed(
    store: &rsid_store::store::Store,
    session: &Session,
    invocation_id: Uuid,
    profile: SessionProfileId,
) -> Result<()> {
    let tx = rusqlite::Transaction::new_unchecked(
        &store.conn,
        rusqlite::TransactionBehavior::Immediate,
    )?;
    store.insert_session_with_model_invocation(session, invocation_id)?;
    record_session_profile(&tx, session.id, profile)?;
    tx.commit()?;
    Ok(())
}

/// The profile stored for `session_id`, or a refusal when `provider`, the
/// session's own or that of a helper it asks for, has no such profile.
pub fn read_session_profile(
    conn: &rusqlite::Connection,
    session_id: Uuid,
    provider: SessionProvider,
) -> Result<SessionProfileId> {
    use rusqlite::OptionalExtension as _;
    let stored: Option<String> = conn
        .query_row(
            "SELECT value FROM daemon_settings WHERE key = ?1",
            [format!("{SEED_SESSION_PROFILE_PREFIX}{session_id}")],
            |row| row.get(0),
        )
        .optional()?;
    resolve_profile(provider, stored.as_deref())
        .map_err(|error| refusal("unknown_session_profile", error))
}

fn uncertain(inv: Uuid, replayed: bool, detail: impl Into<String>) -> DaemonError {
    let d = detail.into();
    let code = "turn_attempt_uncertain";
    DaemonError::StructuredRpc {
        rpc_code: INVALID_PARAMS,
        message: format!("{code}: {d}"),
        data: json!({"code":code,"invocation_id":inv,"replayed":replayed,"detail":d}),
    }
}
fn replay_err(inv: Uuid) -> DaemonError {
    uncertain(inv, true, format!("attempt {inv} already committed"))
}

/// Why a running turn was stopped before its provider closed the stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopCause {
    DaemonStopping,
    OperatorInterrupt { immediate: bool },
    IdleTimeout,
    ToolInFlightTimeout,
    WallTimeout,
}

enum TurnState {
    /// Launch or continue is in flight between `reserve()` and `attach()`.
    /// Holding the receiver lets `stop_all()` wait for it instead of skipping
    /// it (#9522, #9520 review warning 3).
    Reserved(oneshot::Receiver<tokio::task::JoinHandle<()>>),
    /// The monitor task has been spawned and owns the provider process.
    Attached(tokio::task::JoinHandle<()>),
}

/// Stable from reservation through release, including preparation before
/// admission. A waiter keeps this generation even after the next starts.
#[derive(Default)]
pub(crate) struct TurnSlot {
    pub invocation_id: std::sync::OnceLock<Uuid>,
    pub settled: CancellationToken,
    // Serialize FU5 with final commit. G (when held) always comes first.
    pub commit: tokio::sync::Mutex<()>,
    pub retry: tokio::sync::Notify,
    // #9655: Mid-turn boundary-mail claims and confirmed-delivery inbox coordinated with `run_turn`.
    pub boundary_mail: crate::agent_boundary_mail::BoundaryMailState,
}

struct LiveTurn {
    #[cfg(target_os = "linux")]
    _tmp: Arc<rsi_worker_fence::landlock::SessionTmpPin>,
    // Exclude competing owners immediately, but an interrupt must not
    // observe a resume that will be refused during validation.
    validating: bool,
    slot: Arc<TurnSlot>,
    cancel: CancellationToken,
    stop_cause: Arc<std::sync::Mutex<Option<StopCause>>>,
    state: TurnState,
}

/// RAII reservation of a session slot in [`Turns`]. Dropping it without calling
/// [`Self::attach`] removes the entry, wakes any `InterruptSession` waiter, and
/// closes the reservation channel so `stop_all()` never hangs.
pub(crate) struct TurnReservation {
    daemon: Arc<Daemon>,
    slot: Arc<TurnSlot>,
    session_id: Uuid,
    attach_tx: Option<oneshot::Sender<tokio::task::JoinHandle<()>>>,
}

impl TurnReservation {
    pub(crate) fn validated(&self) {
        if let Some(turn) = lock(&self.daemon.turns.live).get_mut(&self.session_id)
            && Arc::ptr_eq(&turn.slot, &self.slot)
        {
            turn.validating = false;
        }
    }

    /// Publish admission under G. Shutdown can already have drained this slot.
    fn tag(&self, permit: &AdmissionPermit) {
        let _ = self.slot.invocation_id.set(permit.invocation_id());
    }

    /// Transition the reserved slot into an attached monitor task. If
    /// `stop_all()` already drained the table, hand the task handle directly to
    /// `stop_all()` over the oneshot channel so it still awaits settlement.
    fn attach(mut self, task: tokio::task::JoinHandle<()>) {
        let tx = self.attach_tx.take();
        let mut live = lock(&self.daemon.turns.live);
        if let Some(turn) = live.get_mut(&self.session_id)
            && Arc::ptr_eq(&turn.slot, &self.slot)
        {
            turn.state = TurnState::Attached(task);
        } else if let Some(tx) = tx {
            let _ = tx.send(task);
        }
    }
}

impl Drop for TurnReservation {
    fn drop(&mut self) {
        if self.attach_tx.take().is_some() {
            // Released before `attach()`: remove the reserved entry and wake waiters.
            self.daemon.turns.release(self.session_id, &self.slot);
        }
    }
}

/// The turns this daemon is running, by session.
#[derive(Default)]
pub struct Turns {
    live: std::sync::Mutex<HashMap<Uuid, LiveTurn>>,
    /// Committed `ContinueSession` keys `(session_id, key) -> (fingerprint, invocation_id)`.
    continue_keys: std::sync::Mutex<HashMap<(Uuid, String), (String, Uuid)>>,
    pub(crate) answer_keys: std::sync::Mutex<HashMap<(Uuid, Uuid), (String, Uuid)>>,
    /// Whether the worker slice has been brought up for this boot.
    #[cfg(target_os = "linux")]
    slice_ready: tokio::sync::Mutex<bool>,
}

pub(crate) fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Turns {
    /// Claim the session for one turn; `None` when it already has one.
    pub(crate) fn reserve(
        daemon: &Arc<Daemon>,
        session_id: Uuid,
        cancel: CancellationToken,
    ) -> Option<TurnReservation> {
        Self::reserve_inner(daemon, session_id, cancel, false)
    }

    fn reserve_inner(
        daemon: &Arc<Daemon>,
        session_id: Uuid,
        cancel: CancellationToken,
        validating: bool,
    ) -> Option<TurnReservation> {
        let mut live = lock(&daemon.turns.live);
        if live.contains_key(&session_id) {
            return None;
        }
        let (tx, rx) = oneshot::channel();
        let slot = Arc::<TurnSlot>::default();
        live.insert(
            session_id,
            LiveTurn {
                #[cfg(target_os = "linux")]
                _tmp: rsi_worker_fence::landlock::hold_session_tmp(session_id),
                validating,
                slot: slot.clone(),
                cancel,
                stop_cause: Arc::new(std::sync::Mutex::new(None)),
                state: TurnState::Reserved(rx),
            },
        );
        Some(TurnReservation {
            daemon: Arc::clone(daemon),
            slot,
            session_id,
            attach_tx: Some(tx),
        })
    }

    pub fn is_live(&self, session_id: Uuid) -> bool {
        lock(&self.live)
            .get(&session_id)
            .is_some_and(|turn| !turn.validating)
    }

    pub fn live_session_ids(&self) -> Vec<Uuid> {
        lock(&self.live).keys().copied().collect()
    }

    fn release(&self, session_id: Uuid, slot: &Arc<TurnSlot>) {
        let mut live = lock(&self.live);
        if matches!(live.get(&session_id), Some(t) if Arc::ptr_eq(&t.slot, slot)) {
            live.remove(&session_id);
        }
        slot.settled.cancel();
    }

    pub fn observe(&self, session_id: Uuid, attached: bool) -> Option<Arc<TurnSlot>> {
        lock(&self.live)
            .get(&session_id)
            .filter(|t| !t.validating && (!attached || matches!(t.state, TurnState::Attached(_))))
            .map(|turn| turn.slot.clone())
    }

    pub fn interrupt(&self, session_id: Uuid, slot: &Arc<TurnSlot>, immediate: bool) {
        let live = lock(&self.live);
        let Some(turn) = live.get(&session_id).filter(|t| Arc::ptr_eq(&t.slot, slot)) else {
            return; // released during the pause write
        };
        {
            let mut cause = lock(&turn.stop_cause);
            // Upgrade graceful -> immediate if InterruptSessionNow arrives second,
            // otherwise keep the first recorded cause.
            match *cause {
                None => *cause = Some(StopCause::OperatorInterrupt { immediate }),
                Some(StopCause::OperatorInterrupt { immediate: false }) if immediate => {
                    *cause = Some(StopCause::OperatorInterrupt { immediate: true });
                }
                _ => {}
            }
        }
        turn.cancel.cancel();
        turn.slot.retry.notify_one();
    }

    fn stop_cause(&self, session_id: Uuid) -> Option<StopCause> {
        let live = lock(&self.live);
        live.get(&session_id)
            .and_then(|turn| *lock(&turn.stop_cause))
    }

    pub fn count(&self) -> usize {
        lock(&self.live).len()
    }

    /// Clean stop: cancel every turn (both reserved and attached) and wait for
    /// every provider this daemon started to stop and settle before exiting.
    // #9635: Revoke all live session tokens immediately before cancelling turns.
    pub async fn stop_all(&self, tokens: &crate::tokens::TokenRegistry) {
        tokens.revoke_all();
        let turns: Vec<(Uuid, LiveTurn)> = lock(&self.live).drain().collect();
        for (_, turn) in &turns {
            let mut cause = lock(&turn.stop_cause);
            cause.get_or_insert(StopCause::DaemonStopping);
            turn.cancel.cancel();
            turn.slot.retry.notify_one();
        }
        let deadline = tokio::time::Instant::now() + STOP_TURNS_GRACE;
        for (session_id, turn) in turns {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let task = match turn.state {
                TurnState::Attached(task) => Some(task),
                TurnState::Reserved(rx) => match tokio::time::timeout(remaining, rx).await {
                    Ok(Ok(task)) => Some(task),
                    Ok(Err(_)) => None,
                    Err(_) => {
                        tracing::error!(
                            %session_id,
                            "a reserved launch/continue did not release within the stop grace"
                        );
                        None
                    }
                },
            };
            if let Some(task) = task {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if tokio::time::timeout(remaining, task).await.is_err() {
                    tracing::error!(%session_id, "a turn did not settle within the stop grace");
                }
            }
            turn.slot.settled.cancel();
        }
    }
}

fn record_unfenced(daemon: &Daemon, session_id: Uuid, invocation_id: Uuid) -> Result<()> {
    let name = format!("session {session_id}");
    crate::unfenced::starting(&daemon.home, name, invocation_id)
}

/// What this daemon launches: the command-line providers and the native
/// Harness loop. Every other route needs something this step does not have
/// (the app-server protocol, credentials routing) and is refused by name.
pub(crate) fn require_served_provider(provider: SessionProvider) -> Result<()> {
    match provider {
        SessionProvider::Claude
        | SessionProvider::Codex
        | SessionProvider::Antigravity
        | SessionProvider::Harness => Ok(()),
        other => Err(refusal(
            "provider_not_supported",
            format!(
                "this daemon launches Claude, Codex, Antigravity and Harness sessions; {other:?} is not served yet"
            ),
        )),
    }
}

fn require_harness_route(
    daemon: &Daemon,
    provider: SessionProvider,
    model: Option<&str>,
) -> Result<()> {
    if provider != SessionProvider::Harness {
        return Ok(());
    }
    rsid_providers::harness_loop::launch_refusal(&daemon.runtime, model)
        .map_or(Ok(()), |refused| Err(refused.into_daemon_error()))
}

// #9667: the Harness acts inside this daemon, so it never runs in a directory that is not its own sandbox.
fn require_harness_sandbox(
    provider: SessionProvider,
    allocated: Option<crate::sandbox::Allocated>,
) -> Result<Option<crate::sandbox::Allocated>> {
    if provider == SessionProvider::Harness && allocated.is_none() {
        return Err(refusal(
            "harness_sandbox_required",
            "a Harness session needs a working directory in a Git repository, from which it gets its own sandbox",
        ));
    }
    Ok(allocated)
}

// #9667: read before a continue commits its message, so the new prompt is never replayed as history.
async fn harness_history(
    daemon: &Daemon,
    provider: SessionProvider,
    config: &LaunchConfig,
    session_id: Uuid,
) -> Result<Option<Vec<ConversationEvent>>> {
    if provider != SessionProvider::Harness || config.resume_session_id.is_none() {
        return Ok(None);
    }
    daemon
        .read(move |store| {
            let session = store
                .get_session(session_id)?
                .ok_or(DaemonError::SessionNotFound(session_id))?;
            // #9667: the first prompt is stored on the session row, not as an event.
            let mut events = vec![ConversationEvent {
                id: 0,
                session_id,
                sequence: 0,
                event_type: EventType::Message,
                role: Some(Role::User),
                content: session.query,
                tool_name: None,
                tool_input: None,
                created_at: session.created_at,
                offload_id: None,
                tool_use_id: None,
                metadata: None,
            }];
            events.extend(store.load_events(session_id)?);
            Ok(Some(events))
        })
        .await
}

/// A session whose pinned toolchain cannot be used starts all the same. Its
/// first event says why.
async fn say_unmet_pin(
    daemon: &Daemon,
    session_id: Uuid,
    config: &LaunchConfig,
    sequence: &mut i32,
) {
    let Some(line) = rsid_providers::worker_isolation::pinned_toolchain::unmet(config) else {
        return;
    };
    match policy::record_system_event(daemon, session_id, &line, None).await {
        Ok(recorded) => *sequence = recorded,
        Err(error) => tracing::warn!(%session_id, %error, "{line}"),
    }
}

/// Options of `LaunchSession` that belong to something this step does not
/// have. Each is refused by name: accepting one and dropping it would start
/// a session that is not the one that was asked for.
fn refuse_unsupported_options(params: &LaunchSessionParams) -> Result<()> {
    // With no kind specified, SandboxSpec requests the same GitWorktree
    // that the allocator gives every repository launch.
    if let Some(SandboxSpec { kind, branch }) = &params.sandbox {
        if let Some(kind) = *kind
            && kind != SandboxKind::GitWorktree
        {
            return Err(refusal(
                "launch_option_not_supported",
                format!("`sandbox.kind` {kind:?} is not supported: only GitWorktree is available"),
            ));
        }
        if branch.is_some() {
            return Err(refusal(
                "launch_option_not_supported",
                "`sandbox.branch` is not supported: this daemon names the branch",
            ));
        }
    }
    let unsupported: [(&str, bool); 16] = [
        ("custom_provider_id", params.custom_provider_id.is_some()),
        ("openai_base_url", params.openai_base_url.is_some()),
        ("openai_api_key", params.openai_api_key.is_some()),
        ("continued_from", params.continued_from.is_some()),
        ("parent_id", params.parent_id.is_some()),
        ("workflow_id", params.workflow_id.is_some()),
        (
            "workflow_id_override",
            params.workflow_id_override.is_some(),
        ),
        ("group_id", params.group_id.is_some()),
        ("tool_policy", params.tool_policy.is_some()),
        ("completion_gates", params.completion_gates.is_some()),
        ("agent_role", params.agent_role.is_some()),
        ("auto_resume", params.auto_resume.is_some()),
        ("evidence_only", params.evidence_only.is_some()),
        (
            "required_mcp_connectors",
            params.required_mcp_connectors.is_some(),
        ),
        ("is_eval", params.is_eval == Some(true)),
        (
            "skip_context_pipeline",
            params.skip_context_pipeline == Some(true),
        ),
    ];
    if let Some((name, _)) = unsupported.iter().find(|(_, set)| *set) {
        return Err(refusal(
            "launch_option_not_supported",
            format!("`{name}` is not served by this daemon yet"),
        ));
    }
    if params.max_retries.is_some_and(|retries| retries > 0) {
        return Err(refusal(
            "launch_option_not_supported",
            "`max_retries` above 0 is not served: this daemon does not retry a failed turn",
        ));
    }
    if params
        .session_kind
        .is_some_and(|kind| kind != SessionKind::Standard)
    {
        return Err(refusal(
            "launch_option_not_supported",
            "only a Standard session can be launched",
        ));
    }
    Ok(())
}

/// The old handler's tag rule (P1.6): at least one, each normalized, sorted
/// and unique. The seed validates them and does not store them yet: the kept
/// store has no accessor for a session's tags outside its manager paths.
fn validated_tags(raw: &[String]) -> Result<Vec<String>> {
    if raw.is_empty() {
        return Err(DaemonError::InvalidParam(
            "tags required: at least one tag must be provided".to_string(),
        ));
    }
    let mut tags = Vec::with_capacity(raw.len());
    for tag in raw {
        match rsi_common::normalize_tag(tag) {
            Ok(normalized) => tags.push(normalized),
            Err(_) => return Err(DaemonError::InvalidParam(format!("tag_malformed: {tag}"))),
        }
    }
    tags.sort();
    tags.dedup();
    Ok(tags)
}

/// #9517: no session is started in, or over, the old harness's property. The
/// working directory is the one place a launch is rooted, so it passes the
/// list before anything else happens.
pub(crate) fn refuse_old_harness_directory(working_dir: &Path) -> Result<()> {
    rsi_common::identity::check_not_old_harness(working_dir)
        .map_err(|foreign| refusal("working_dir_is_old_harness_property", foreign.to_string()))
}

/// Check both spellings. Canonicalization alone loses a link placed inside
/// foreign property that points out of it. Registration shares this check.
pub(crate) fn checked_directory(path: &Path) -> Result<PathBuf> {
    refuse_old_harness_directory(path)?;
    let dir = rsid_core::path_safety::canonicalize_working_dir(path)?;
    refuse_old_harness_directory(&dir)?;
    Ok(dir)
}

/// A terminal may send both fields. Resolve the project even then, so the
/// allocator checks the working tree against the project's current path.
async fn resolve_workspace(
    daemon: &Arc<Daemon>,
    working_dir: Option<&Path>,
    project_id: Option<Uuid>,
) -> Result<(PathBuf, Option<Project>)> {
    let dir = working_dir.map(checked_directory).transpose()?;
    let mut project = match (project_id, &dir) {
        (Some(id), _) => Some(
            daemon
                .read(move |store| {
                    store.get_project(id)?.ok_or_else(|| {
                        DaemonError::InvalidParam(format!("project not found: {id}"))
                    })
                })
                .await?,
        ),
        (None, Some(dir)) => {
            let lookup = dir.clone();
            daemon
                .read(move |store| store.find_project_for_path(&lookup))
                .await?
        }
        (None, None) => {
            return Err(refusal(
                "working_dir_required",
                "give `working_dir` or a `project_id`; this daemon does not choose a directory for a session",
            ));
        }
    };
    if let Some(path) = project.as_mut().and_then(|p| p.path.as_mut()) {
        *path = checked_directory(path)?;
    }
    let working_dir = dir
        .or_else(|| project.as_ref()?.path.clone())
        .ok_or_else(|| {
            refusal(
                "working_dir_required",
                "project has no path; give `working_dir`",
            )
        })?;
    Ok((working_dir, project))
}

/// What a seed daemon does before its first command-line launch: write its
/// launcher snapshot into the seed home and bring the seed's own worker slice
/// to those limits for this boot (runtime properties, nothing persisted).
/// `ScopedWorkerCommand` refuses every CLI launch unless the two agree. Done
/// at the first launch, not at start-up, so a daemon that never launches
/// touches no systemd unit.
#[cfg(target_os = "linux")]
async fn ensure_worker_slice(daemon: &Arc<Daemon>) -> Result<()> {
    use rsid_ops::process_scope::StartupOutcome;
    let mut ready = daemon.turns.slice_ready.lock().await;
    if *ready {
        return Ok(());
    }
    let limits = crate::daemon::worker_limits()
        .map_err(|error| refusal("worker_slice_unavailable", error.to_string()))?;
    limits
        .write_launcher_snapshot()
        .map_err(|error| refusal("worker_slice_unavailable", error.to_string()))?;
    match rsid_ops::process_scope::ensure_worker_slice_for_this_boot(limits).await {
        StartupOutcome::Refused(message) => Err(refusal("worker_slice_unavailable", message)),
        outcome => {
            tracing::info!(
                ?outcome,
                slice = rsid_ops::process_scope::SCOPE_SLICE,
                "worker slice ready"
            );
            *ready = true;
            Ok(())
        }
    }
}

#[cfg(not(target_os = "linux"))]
async fn ensure_worker_slice(_daemon: &Arc<Daemon>) -> Result<()> {
    Ok(())
}

/// Admit one choice of model and effort for a turn. A resumed turn records the
/// session's prior token totals as the invocation's baseline (#7763, #1000) so
/// Model Control settles only this turn's delta. #9679: a `tentative` choice is
/// one the turn can do without; its refusal leaves only a denied audit row.
async fn admit_turn(
    daemon: &Arc<Daemon>,
    config: &mut LaunchConfig,
    facts: &LaunchAdmissionFacts<'_>,
    continued: Option<&Session>,
    tentative: bool,
) -> Result<AdmissionDecision> {
    crate::model_control::resolve_turn_choice(daemon, config, facts).await?;
    let mut request = launch_admission_request(config, facts);
    // #9667: a Harness row is one request with its own usage, not a growing session total.
    if let Some(session) = continued
        && facts.provider != SessionProvider::Harness
    {
        request.baseline_input_tokens = session_prompt_baseline(session);
        request.baseline_output_tokens = session.total_output_tokens.unwrap_or(0);
        request.baseline_cache_creation_tokens = session.total_cache_creation_tokens.unwrap_or(0);
        request.baseline_cache_read_tokens = session.total_cache_read_tokens.unwrap_or(0);
    }
    if tentative {
        return admit_tentative_launch_invocation(&daemon.store, request, &daemon.bus).await;
    }
    admit_launch_invocation_with_facts(&daemon.store, request, &daemon.bus, None, None).await
}

/// #9679: admit a turn whose plan replaced `plain`, the model and effort it had.
/// When the plan's choice is refused, the plan is dropped and its failure
/// recorded there and then. The plain choice is then admitted once, as it would
/// be with no policy, and a refusal it earns is the turn's own.
async fn admit_planned(
    daemon: &Arc<Daemon>,
    config: &mut LaunchConfig,
    facts: &LaunchAdmissionFacts<'_>,
    continued: Option<&Session>,
    plain: Option<policy::PlainChoice>,
    turn_policy: &mut policy::TurnPolicy,
) -> Result<AdmissionDecision> {
    if let Some(plain) = plain {
        if let Ok(decision) = admit_turn(daemon, config, facts, continued, true).await {
            return Ok(decision);
        }
        (config.model, config.effort) = plain;
        let is_resume = continued.is_some();
        *turn_policy = policy::refused_at_admission(daemon, facts.session_id, is_resume).await;
    }
    admit_turn(daemon, config, facts, continued, false).await
}

type ReapedSlot = oneshot::Receiver<(TurnReservation, bool)>;
struct HeldSlot(Option<(TurnReservation, oneshot::Sender<(TurnReservation, bool)>)>);
impl QuarantineCustody for HeldSlot {
    fn release_after_reap(mut self) {
        let _ = self.0.take().map(|(r, tx)| tx.send((r, true)));
    }
}
impl Drop for HeldSlot {
    fn drop(&mut self) {
        let _ = self.0.take().map(|(r, tx)| tx.send((r, false)));
    }
}

struct SpawnFailure {
    error: DaemonError,
    possible_start: bool,
    spawned: bool,
    tx_state: Option<bool>, // None = rolled back, Some(false) = committed, Some(true) = preserved
    quarantined: Option<ReapedSlot>,
}

impl From<DaemonError> for SpawnFailure {
    fn from(error: DaemonError) -> Self {
        Self {
            error,
            possible_start: false,
            spawned: false,
            tx_state: None,
            quarantined: None,
        }
    }
}

async fn run_continue_tx(
    d: &Daemon,
    tx: ContinueAttempt,
    is_agent_continue: bool,
    st: &mut Option<bool>,
) -> Result<i32> {
    use ContinueCommit::*;
    let ((sid, inv, _), key) = (tx.ids, tx.key.clone());
    let ans = tx.answer.as_ref().map(|a| a.publication_id);
    // #9661: Round-3 EC2 — Snapshot turn cancellation state before acquiring `daemon.store.lock()`
    // #9661: so an in-flight `dispatching` wake halted concurrently is withdrawn instead of committed.
    let turn_cancelled = !lock(&d.turns.live)
        .get(&sid)
        .is_some_and(|turn| !turn.cancel.is_cancelled());
    let r = d
        .write(move |s| {
            // #9646: Re-check `OperatorPause` under `daemon.store.lock()` right before
            // #9646: `commit_continue_attempt` so `AgentContinueChild` never clears a concurrent
            // #9646: operator pause (race-free with zero `rsid-store` edits).
            if is_agent_continue {
                match s.get_operator_pause(sid) {
                    Ok(OperatorPause::None) => {}
                    Ok(_) => {
                        return Ok(RolledBack(refusal(
                            "operator_paused",
                            "session is paused by operator",
                        )));
                    }
                    Err(DaemonError::SessionNotFound(_)) => {
                        return Ok(RolledBack(crate::agent_reads::session_not_found()));
                    }
                    Err(error) => return Ok(RolledBack(error)),
                }
            }
            // #9661: Round-3 EC2 — Withdraw a proven Seed wake if `AgentHalt` / `InterruptSession`
            // #9661: marked `seed_wake_withdraw_pending:<mid>` or cancelled this turn before commit.
            if let Some(mid) = tx.message_id {
                match crate::agent_wakes::withdraw_pending_wake_before_commit(
                    s,
                    mid,
                    turn_cancelled,
                ) {
                    Ok(true) => {
                        return Ok(RolledBack(refusal(
                            "model_invocation_cancelled",
                            "wake withdrawn by halt",
                        )));
                    }
                    Ok(false) => {}
                    Err(error) => return Ok(RolledBack(error)),
                }
            }
            // #9661: Blocker 5 + Round-3 EC1 — Install a connection-local TEMP TRIGGER (never
            // #9661: touching `main.sqlite_master` or `rsid-store`) BEFORE `commit_continue_attempt`
            // #9661: requiring unforgeable `seed_wake_msg:<id>` provenance so idle wake turns
            // #9661: re-attribute atomically while legacy L30 operator mail stays `source: "operator"`.
            if tx.message_id.is_some()
                && let Err(error) = s.conn.execute_batch(
                    "CREATE TEMP TRIGGER IF NOT EXISTS seed_wake_idle_event_attribution \
                     AFTER INSERT ON main.conversation_events \
                     WHEN LOWER(NEW.role) = 'user' \
                       AND NEW.metadata IS NOT NULL \
                       AND json_valid(NEW.metadata) \
                       AND json_extract(NEW.metadata, '$.source') = 'operator' \
                       AND json_extract(NEW.metadata, '$.operator_message_id') IS NOT NULL \
                       AND ( \
                           NEW.content LIKE '<rsid-daemon-message source=\"scheduled-wake\">%' \
                           OR NEW.content LIKE '<rsid-daemon-message source=\"terminal-watch\">%' \
                       ) \
                       AND EXISTS ( \
                           SELECT 1 FROM main.operator_messages m \
                           WHERE m.id = json_extract(NEW.metadata, '$.operator_message_id') \
                             AND m.idempotency_key GLOB 'seed_wake_fire:*' \
                       ) \
                       AND EXISTS ( \
                           SELECT 1 FROM main.daemon_settings ds \
                           WHERE ds.key = 'seed_wake_msg:' || json_extract(NEW.metadata, '$.operator_message_id') \
                       ) \
                     BEGIN \
                         UPDATE main.conversation_events \
                         SET metadata = json_object( \
                             'source', \
                             CASE \
                                 WHEN NEW.content LIKE '<rsid-daemon-message source=\"terminal-watch\">%' \
                                     THEN 'terminal-watch' \
                                 ELSE 'scheduled-wake' \
                             END, \
                             'operator_message_id', \
                             json_extract(NEW.metadata, '$.operator_message_id'), \
                             'delivery', \
                             'scheduled_wake' \
                         ) \
                         WHERE id = NEW.id; \
                     END;",
                )
            {
                return Ok(RolledBack(rsid_core::error::DaemonError::Store(format!(
                    "failed to install seed wake attribution trigger: {error}"
                ))));
            }
            Ok(s.commit_continue_attempt(&tx))
        })
        .await;
    let put = |id| match (ans, key) {
        (Some(p), Some((_, fp))) => drop(lock(&d.turns.answer_keys).insert((sid, p), (fp, id))),
        (None, Some((k, fp))) => drop(lock(&d.turns.continue_keys).insert((sid, k), (fp, id))),
        _ => {}
    };
    match r.unwrap_or_else(Ambiguous) {
        Committed(res) => {
            (*st, _) = (Some(false), put(inv));
            res
        }
        Replayed(orig) => {
            put(orig);
            Err(replay_err(orig))
        }
        RolledBack(DaemonError::ContinuationTargetArchived(archived_sid)) if is_agent_continue => {
            Err(refusal(
                "continuation_target_archived",
                format!("session {archived_sid} is archived"),
            ))
        }
        RolledBack(e) => Err(e),
        Ambiguous(e) => {
            *st = Some(true);
            Err(preserve(d, sid, Some(inv), e.to_string()).await)
        }
    }
}

/// Dispatch authority alone need not govern an operator's session. Recheck
/// the exact admission and the current mode even on that path.
async fn check_runnable(
    daemon: &Daemon,
    session_id: Uuid,
    permit: &AdmissionPermit,
    provider: SessionProvider,
    config: &LaunchConfig,
) -> Result<()> {
    use rsi_common::model_control::{AdmissionStatus, ModelInvocationStatus, ModelTier};
    use rsid_providers::launch_defaults::launch_provider_label;
    use rsid_store::model_control::registry;

    let id = permit.invocation_id();
    let (mode, record) = daemon
        .read(move |store| {
            Ok((
                store.current_model_control_mode()?,
                store.load_model_invocation_record(id)?,
            ))
        })
        .await?;
    let row = record.ok_or_else(|| refusal("model_invocation_missing", id.to_string()))?;
    if row.admission_status != AdmissionStatus::Admitted
        || row.status != ModelInvocationStatus::Running
        || row.owner.session_id != Some(session_id)
        || row.purpose != permit.purpose
        || row.provider != Some(launch_provider_label(provider))
        || row.model != config.model
        || row.effort != config.effort
    {
        return Err(refusal("model_invocation_not_runnable", id.to_string()));
    }
    let entry = registry::entry(permit.purpose);
    registry::enforce_mode(
        mode,
        entry.foreground,
        entry.paid_risk.is_paid_capable(),
        entry.background_paid_enabled_by_default,
        permit.model_tier == ModelTier::Local,
        permit.purpose,
    )?;
    if daemon.shutdown.is_cancelled() {
        return Err(refusal("daemon_stopping", "this daemon is stopping"));
    }
    if !lock(&daemon.turns.live)
        .get(&session_id)
        .is_some_and(|turn| {
            turn.slot.invocation_id.get() == Some(&id) && !turn.cancel.is_cancelled()
        })
    {
        return Err(refusal("model_invocation_cancelled", id.to_string()));
    }
    Ok(())
}

/// Steps 4 to 6. The spawn result, before the guarded recheck, is the
/// effect boundary. A store error from recheck has no dispatch refusal code.
#[allow(clippy::too_many_arguments)]
async fn spawn_checked(
    daemon: &Arc<Daemon>,
    gate: crate::sandbox::SpawnGate<'_>,
    provider: SessionProvider,
    config: &LaunchConfig,
    permit: &AdmissionPermit,
    res: &mut Option<TurnReservation>,
    commit_tx: Option<(ContinueAttempt, bool)>,
    token_guard: &crate::tokens::TurnTokenGuard,
) -> std::result::Result<(SpawnedProcess, mpsc::Receiver<StreamEvent>, Option<i32>), SpawnFailure> {
    let session_id = res.as_ref().expect("held reservation").session_id;
    let stamp = match rsid_providers::launch_dispatch::check(
        &daemon.store,
        session_id,
        permit,
        provider,
        config,
        None,
    )
    .await
    {
        Ok(stamp) => stamp,
        Err(refused) => {
            // #9635: Revoke minted token before returning pre-spawn dispatch refusal.
            token_guard.revoke();
            drop(gate);
            return after_spawn_with_before_stop(
                &daemon.store,
                session_id,
                permit,
                None,
                Err(refused),
                || token_guard.revoke(),
                || (),
            )
            .await
            .map(|(p, rx)| (p, rx, None))
            .map_err(SpawnFailure::from);
        }
    };
    // Keep single flight through recheck. Take config after authority and
    // keep the adapter's tuple preflight stable through synchronous spawn.
    let guard = rsid_store::store_support::spawn_single_flight::try_acquire_spawn_guard(session_id);
    let (mut possible_start, mut tx_state, mut seq) = (false, None, None);
    let mut quarantined: Option<ReapedSlot> = None;
    let launched = async {
        let guard = guard.as_ref().ok_or_else(|| {
            refusal(
                "session_turn_active",
                "a spawn is already in flight for this session",
            )
        })?;
        let events = harness_history(daemon, provider, config, session_id).await?;
        let _config = daemon.config_update.lock().await;
        check_runnable(daemon, session_id, permit, provider, config).await?;
        crate::build_output::admit(daemon.sandboxes.base(), &daemon.runtime)?;
        // #9667: a Harness turn is refused before its message is committed, under the configuration it would start with.
        let harness = (provider == SessionProvider::Harness)
            .then(|| {
                tokio::task::block_in_place(|| {
                    HarnessTurn::prepare(&daemon.runtime, config, permit.clone(), events.as_deref())
                })
            })
            .transpose()?;
        let launcher = FreshCliLauncher {
            runtime_config: Arc::clone(&daemon.runtime),
            history_state_dir: None,
            store: Arc::clone(&daemon.store),
            event_bus: Arc::clone(&daemon.bus),
            model_call_settlements: daemon.settlements.handle()?,
        };
        // #9680: an unfenced start is recorded before its process exists. The
        // spawn gate is held, so the mode is the one it starts under.
        let unfenced = provider != SessionProvider::Harness
            && daemon.runtime.worker_fs_isolation() != WorkerFsIsolationMode::Enforce;
        if unfenced {
            record_unfenced(daemon, session_id, permit.invocation_id())?;
        }
        if let Some((tx, is_agent_continue)) = commit_tx {
            seq = Some(run_continue_tx(daemon, tx, is_agent_continue, &mut tx_state).await?);
        }
        possible_start = true;
        let out = tokio::task::block_in_place(|| match harness {
            // #9667: the message is committed, so a prepared turn starts with nothing left to refuse.
            Some(turn) => Ok(start_harness_turn(&launcher, turn, config, guard, &stamp)),
            None => spawn_provider_process(provider, config, &launcher, permit, guard, &stamp),
        });
        if unfenced && let Ok((process, ..)) = &out {
            crate::unfenced::started(&daemon.home, permit.invocation_id(), process.leader_pid());
        }
        // #1633: persist macOS provider pid/start_time/argv at spawn; fail closed by stopping/reaping or quarantining custody until ESRCH.
        // #9635: Revoke the minted session token before any macOS post-fork kill signal is sent.
        #[cfg(target_os = "macos")]
        let out = crate::recovery::macos::record_spawned(
            daemon,
            session_id,
            permit.invocation_id(),
            out,
            || token_guard.revoke(),
            || {
                let (tx, rx) = oneshot::channel();
                quarantined = Some(rx);
                HeldSlot(res.take().map(|r| (r, tx)))
            },
        )
        .await;
        out
    }
    .await;
    if launched.is_err() {
        // #9635: Revoke immediately when spawn or pre-after_spawn checks fail.
        token_guard.revoke();
    }
    let spawned = launched.is_ok() || quarantined.is_some();
    if spawned {
        // Recorded above unless the mode said the fence would confine it.
        if !gate.started(session_id) && provider != SessionProvider::Harness {
            let enforced = daemon.runtime.worker_fs_isolation() == WorkerFsIsolationMode::Enforce;
            if enforced
                && let Err(error) = record_unfenced(daemon, session_id, permit.invocation_id())
            {
                tracing::error!(%session_id, %error, "an unconfined start could not be recorded");
            }
        }
    } else {
        drop(gate);
    }
    // #9635: Revoke the minted session token before `after_spawn_with_before_stop` kills or
    // #9635: drop-kills the provider on post-spawn dispatch revocation or future abort.
    after_spawn_with_before_stop(
        &daemon.store,
        session_id,
        permit,
        Some(&stamp),
        launched,
        || token_guard.revoke(),
        || {
            let (tx, rx) = oneshot::channel();
            quarantined = Some(rx);
            HeldSlot(res.take().map(|r| (r, tx)))
        },
    )
    .await
    .map(|(p, rx)| (p, rx, seq))
    .map_err(|error| {
        token_guard.revoke();
        SpawnFailure {
            error,
            possible_start,
            spawned,
            tx_state,
            quarantined,
        }
    })
}

async fn complete_checked(d: &Daemon, p: &AdmissionPermit, c: InvocationCompletion) -> Result<()> {
    use rsi_common::model_control::ModelInvocationStatus::{Cancelled, Completed, Failed};
    complete_invocation(&d.store, p, c, &d.bus).await?;
    let id = p.invocation_id();
    let rec = d.read(move |s| s.load_model_invocation_record(id)).await?;
    if !matches!(rec.map(|r| r.status), Some(Completed | Failed | Cancelled)) {
        return Err(DaemonError::Store(format!("invocation {id} stayed active")));
    }
    Ok(())
}

// The ledger has no uncertain status. Retain the durable send fence even
// though the failed accounting row alone would permit a retry.
async fn close_failed(daemon: &Daemon, permit: &AdmissionPermit, spawned: bool) -> Result<()> {
    complete_checked(
        daemon,
        permit,
        InvocationCompletion {
            error_class: Some(
                if spawned {
                    "provider_effect_uncertain"
                } else {
                    "provider_unavailable"
                }
                .into(),
            ),
            confidence: Some(ModelUsageConfidence::Unavailable),
            ..InvocationCompletion::default()
        },
    )
    .await
}

/// One running turn, from the spawned provider to the settled row.
///
/// Field declaration order matters: `kill_guard` is declared BEFORE `process`
/// so if `Turn` is ever dropped unexpectedly (for example, a cancelled task or
/// panic), `kill_guard` drops before `CliTurnProcess::drop` releases its
/// `WorkerStopHandle` and stops the provider cohort synchronously.
struct Turn {
    session: Session,
    permit: AdmissionPermit,
    // #9635: RAII token guard declared before `kill_guard` so struct drop order revokes
    // #9635: the token before killing the provider; `redaction_guard` drops after `process`.
    token_guard: crate::tokens::TurnTokenGuard,
    kill_guard: ProcessTerminateGuard,
    process: ProviderProcess,
    // #9635: Keeps live redaction verifier registered until after provider teardown/flush.
    redaction_guard: crate::tokens::RedactionVerifierGuard,
    events: mpsc::Receiver<StreamEvent>,
    /// The last sequence already stored for the session.
    sequence: i32,
    /// The highest `turn_number` already persisted in `turn_metrics`.
    prior_turn_number: i32,
    /// An earlier turn of this session produced a message or a tool call.
    prior_meaningful_output: bool,
    /// What earlier turns of this session cost, so the row totals the session.
    prior_cost_usd: Option<f64>,
    prior_num_turns: Option<u32>,
    prior_duration_ms: Option<u64>,
    prior_work_time_ms: Option<u64>,
    expected_native_session_id: Option<String>,
    queued_message_id: Option<Uuid>,
    is_answer_turn: bool,
}

fn sum<T: std::ops::Add<Output = T>>(prior: Option<T>, this: Option<T>) -> Option<T> {
    match (prior, this) {
        (Some(prior), Some(this)) => Some(prior + this),
        (prior, this) => prior.or(this),
    }
}

/// Only the exact UUID child of the verified base belongs to this session.
/// Keep the old-home check even if the worker itself planted the marker.
pub(crate) fn checked_login_root(
    base: &Path,
    session_id: Uuid,
    root: &Path,
) -> std::result::Result<(), String> {
    if root.as_os_str() != base.join(session_id.to_string()).as_os_str() {
        return Err(format!("unexpected sandbox root {}", root.display()));
    }
    rsi_common::identity::check_not_old_harness(root).map_err(|error| error.to_string())
}

/// Leave the unsettled row for retry. Expose the refusal through health and
/// let InterruptSession retry after the obstruction clears.
async fn preserve(daemon: &Daemon, session_id: Uuid, inv: Inv, detail: String) -> DaemonError {
    let error = refusal("login_cleanup_pending", detail);
    tracing::error!(%session_id, %error, "sandbox login cleanup pending");
    let mut invocation_id = inv;
    if invocation_id.is_none() {
        let f = move |s: &_| crate::recovery::recovery_invocation(s, session_id);
        invocation_id = daemon.read(f).await.unwrap_or_default();
    }
    lock(&daemon.startup_preserved).insert(
        session_id,
        crate::daemon::PreservedStartupSession {
            session_id,
            invocation_id,
            reason: error.to_string(),
        },
    );
    error
}

type Inv = Option<Uuid>;
type Res = TurnReservation;
type Clear<T = ()> = std::result::Result<T, String>;
type Done = Option<InvocationCompletion>;

pub(crate) async fn remove_login(d: &Daemon, s: &Session, inv: Inv) -> Result<()> {
    remove_sandbox_login_copy(d, s.id, inv, s.sandbox_root.as_deref()).await
}

pub(crate) async fn remove_sandbox_login_copy(
    daemon: &Daemon,
    session_id: Uuid,
    inv: Inv,
    sandbox_root: Option<&Path>,
) -> Result<()> {
    let Some(root) = sandbox_root.map(Path::to_path_buf) else {
        return Ok(());
    };
    let base = daemon.sandboxes.base().to_owned();
    let cleanup = tokio::task::spawn_blocking(move || {
        checked_login_root(&base, session_id, &root)?;
        rsid_providers::worker_isolation::claude_config::remove_session_login(&base, session_id)
    })
    .await
    .map_err(|error| error.to_string())
    .and_then(|result| result);
    match cleanup {
        Ok(_) => Ok(()),
        Err(detail) => Err(preserve(daemon, session_id, inv, detail).await),
    }
}

async fn clear_start(d: &Daemon, sid: Uuid, inv: Uuid, pre: Clear<bool>) -> Clear {
    use crate::recovery as rec;
    if !pre? {
        return Ok(());
    }
    let dir = tokio::task::block_in_place(rec::seed_worker_slice_dir)
        .ok_or_else(|| "worker slice unreadable".to_string())?;
    let (h, s) = (d.home.clone(), d.listen_path.clone());
    rec::stop_and_confirm_scope_clear(h.clone(), s.clone(), dir.clone(), inv).await?;
    rec::prove_session_clear_in_slice(h, s, dir, sid).await?;
    let reap = move || rsid_ops::reaper::reap_capacity_orphans_checked(sid);
    let done = tokio::task::spawn_blocking(reap).await;
    done.map_err(|e| e.to_string())?
        .map(drop)
        .map_err(|e| e.to_string())
}

async fn clear_clean(d: &Daemon, s: Uuid, i: Uuid, r: Option<&Path>, p: Clear<bool>) -> Result<()> {
    match clear_start(d, s, i, p).await {
        Ok(()) => remove_sandbox_login_copy(d, s, Some(i), r).await,
        Err(why) => Err(preserve(d, s, Some(i), why).await),
    }
}

enum FailedRow {
    Keep(bool),
    Settle(Session, SessionStatus, String, bool),
}
// #9646: 5th field marks fresh-launch failures whose `seed_issue_binding:<session_id>` row
// #9639: must be removed on cleanup (false for continued turns so existing bindings stay intact).
// #9646: 6th field carries a pre-provider `"pending"` `seed_agent_spawn:<caller_id>:<key_hash>`
// #9646: receipt key to delete inside `fail_start` (propagating any cleanup error).
struct FailedStart(
    Uuid,
    Option<PathBuf>,
    AdmissionPermit,
    FailedRow,
    bool,
    Option<String>,
);

pub(crate) async fn settle_row(d: &Daemon, s: &Session) -> Result<()> {
    settle_row_full(d, s, None, false).await
}
async fn settle_row_full(
    d: &Daemon,
    s: &Session,
    m: Option<(Uuid, bool)>,
    hold: bool,
) -> Result<()> {
    d.persistence
        .update_final_session_metadata(s.clone())
        .await?;
    let (sid, st, harness) = (s.id, s.status, s.provider == SessionProvider::Harness);
    d.write(move |db| {
        if harness {
            db.refresh_harness_session_usage(Some(sid))?;
        }
        db.settle_session_turn(sid, st, m, hold)
    })
    .await
}

async fn apply_failed(d: &Daemon, FailedStart(_, _, permit, row, _, _): FailedStart) -> Result<()> {
    match row {
        FailedRow::Keep(sp) => close_failed(d, &permit, sp).await,
        FailedRow::Settle(mut s, st, why, sp) => {
            close_failed(d, &permit, sp).await?;
            (s.status, s.stop_reason) = (st, Some(why));
            settle_row(d, &s).await
        }
    }
}

async fn unstart(d: &Daemon, p: AdmissionPermit, r: &Res, e: DaemonError) -> DaemonError {
    p.release_dispatch_hold();
    let f = FailedStart(r.session_id, None, p, FailedRow::Keep(false), false, None);
    let out = fail_start(d, f, &r.slot, Ok(false)).await;
    out.err().unwrap_or(e)
}

async fn fail_start(d: &Daemon, f: FailedStart, s: &Arc<TurnSlot>, p: Clear<bool>) -> Result<()> {
    let (sid, inv, clear_binding, clear_spawn_receipt) =
        (f.0, f.2.invocation_id(), f.4, f.5.clone());
    let mut out = clear_clean(d, sid, inv, f.1.as_deref(), p).await;
    let _gate = d.sandboxes.hold_spawns().await;
    let _commit = s.commit.lock().await;
    if out.is_ok()
        && let Err(e) = apply_failed(d, f).await
    {
        out = Err(preserve(d, sid, Some(inv), e.to_string()).await);
    }
    // #9639: Remove any `seed_issue_binding:<session_id>` written during a failed fresh launch
    // #9646: and any pre-provider `"pending"` `seed_agent_spawn:` receipt, propagating any cleanup
    // #9646: failure into `out` when `fail_start` was otherwise clean.
    if (clear_binding || clear_spawn_receipt.is_some())
        && let Err(e) = d
            .write(move |db| {
                if clear_binding {
                    crate::agent_issues::remove_session_issue_binding(&db.conn, sid)?;
                }
                if let Some(receipt_key) = clear_spawn_receipt {
                    db.conn.execute(
                        "DELETE FROM daemon_settings WHERE key = ?1",
                        rusqlite::params![receipt_key],
                    )?;
                }
                Ok(())
            })
            .await
        && out.is_ok()
    {
        out = Err(e);
    }
    d.turns.release(sid, s);
    out
}

fn spawn_quarantine(
    d: &Arc<Daemon>,
    rx: ReapedSlot,
    f: FailedStart,
    why: String,
    // #9635: Keep redaction verifier tracked until quarantine cleanup finishes.
    redaction_guard: Option<crate::tokens::RedactionVerifierGuard>,
) {
    let d = Arc::clone(d);
    tokio::spawn(async move {
        if let Ok((res, ok)) = rx.await {
            let _ = fail_start(&d, f, &res.slot, ok.then_some(true).ok_or(why)).await;
            let _ = d.persistence.barrier().await;
            d.notify_operator_messages();
        }
        if let Some(guard) = redaction_guard {
            guard.untrack();
        }
    });
}

fn start_monitor(
    daemon: &Arc<Daemon>,
    turn: Turn,
    cancel: CancellationToken,
    reservation: TurnReservation,
) {
    let (attached, ready) = oneshot::channel();
    let slot = reservation.slot.clone();
    let task = tokio::spawn({
        let daemon = Arc::clone(daemon);
        async move {
            // Never release the slot before attach publishes this handle.
            let _ = ready.await;
            run_turn(&daemon, turn, &cancel, &slot).await;
            // #9522 outcome 1: wake the operator-message dispatcher once this
            // turn has settled and released its slot.
            daemon.notify_operator_messages();
        }
    });
    reservation.attach(task);
    let _ = attached.send(());
}

async fn persist_turn_metric_update(
    daemon: &Arc<Daemon>,
    session_id: Uuid,
    update: Option<ResultTurnMetric>,
) {
    let result = match update {
        Some(ResultTurnMetric::Amend {
            turn_number,
            shortfall,
        }) => {
            daemon
                .persistence
                .add_result_output_to_turn_metric(session_id, turn_number, shortfall)
                .await
        }
        Some(ResultTurnMetric::Insert(metric)) => {
            daemon.persistence.insert_turn_metric(metric).await
        }
        None => Ok(()),
    };
    if let Err(error) = result {
        tracing::warn!(%session_id, %error, "could not record turn metric");
    }
}

/// Settle a provider process explicitly when stopping early (`stop_cause` is
/// `Some`) or after the stream closed (`stop_cause` is `None`), returning
/// `(settlement, exit_code, process_alive, resolved_stop_cause)`.
async fn settle_provider_process(
    process: &mut ProviderProcess,
    kill_guard: &mut ProcessTerminateGuard,
    cancel: &CancellationToken,
    stop_cause: Option<StopCause>,
    daemon: &Arc<Daemon>,
    session_id: Uuid,
    slot: &TurnSlot,
) -> (
    ProcessSettlementOutcome,
    Option<i32>,
    bool,
    Option<StopCause>,
) {
    let mut exit_code = None;
    let mut resolved_cause = stop_cause;

    let mut settlement = match resolved_cause {
        Some(
            StopCause::OperatorInterrupt { immediate: false }
            | StopCause::IdleTimeout
            | StopCause::ToolInFlightTimeout
            | StopCause::WallTimeout,
        ) => {
            // #9522 W4: graceful interrupt first (for both `InterruptSession`
            // and turn bounds) so the provider can flush its session file for a
            // later resume: send SIGINT (or cancel token), wait bounded
            // `INTERRUPT_GRACE`, then escalate to SIGKILL of the worker scope
            // and process group if the provider is still alive.
            match process.interrupt() {
                Ok(()) => {
                    match tokio::time::timeout(INTERRUPT_GRACE, process.wait_exit_evidence()).await
                    {
                        Ok(Ok(exit)) => {
                            exit_code = exit.map(exit_evidence_to_code);
                            if !process.is_alive() {
                                ProcessSettlementOutcome::ExitedAfterInterrupt
                            } else {
                                escalate_kill(process, false).await
                            }
                        }
                        Ok(Err(_)) | Err(_) => escalate_kill(process, false).await,
                    }
                }
                Err(_) => escalate_kill(process, true).await,
            }
        }
        Some(StopCause::OperatorInterrupt { immediate: true } | StopCause::DaemonStopping) => {
            escalate_kill(process, false).await
        }
        None => {
            // Stream closed on its own: wait up to `EXIT_GRACE` for natural
            // exit (preempted by an interrupt/shutdown signal), then escalate.
            let exited = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    resolved_cause = Some(
                        daemon
                            .turns
                            .stop_cause(session_id)
                            .unwrap_or(StopCause::DaemonStopping),
                    );
                    None
                }
                exited = tokio::time::timeout(EXIT_GRACE, process.wait_exit_evidence()) => {
                    exited.ok()
                }
            };
            match exited {
                Some(Ok(exit)) => {
                    exit_code = exit.map(exit_evidence_to_code);
                    if !process.is_alive() {
                        ProcessSettlementOutcome::ExitedNaturally
                    } else {
                        escalate_kill(process, false).await
                    }
                }
                Some(Err(_)) | None => escalate_kill(process, false).await,
            }
        }
    };

    if process.is_alive() {
        retain_dead(process, kill_guard, slot).await;
        settlement = ProcessSettlementOutcome::Escalated;
    }
    if exit_code.is_none() {
        exit_code = process.try_exit_status();
    }
    let alive = process.is_alive();
    if !alive {
        kill_guard.disarm();
    }
    (settlement, exit_code, alive, resolved_cause)
}

async fn retain_dead(p: &mut ProviderProcess, g: &mut ProcessTerminateGuard, s: &TurnSlot) {
    while p.is_alive() && !escalate_kill(p, false).await.is_settled() {
        let _ = tokio::time::timeout(Duration::from_millis(250), s.retry.notified()).await;
    }
    g.disarm();
}

async fn escalate_kill(
    process: &mut ProviderProcess,
    after_interrupt_failure: bool,
) -> ProcessSettlementOutcome {
    let Ok(killed) = tokio::time::timeout(Duration::from_secs(2), process.kill()).await else {
        tracing::error!("provider kill timed out during turn settlement");
        return ProcessSettlementOutcome::EscalationFailed;
    };
    match killed {
        Ok(()) if !process.is_alive() => {
            if after_interrupt_failure {
                ProcessSettlementOutcome::EscalatedAfterInterruptFailure
            } else {
                ProcessSettlementOutcome::Escalated
            }
        }
        Ok(()) => ProcessSettlementOutcome::EscalationFailed,
        Err(error) => {
            tracing::error!(%error, "provider kill failed during turn settlement");
            ProcessSettlementOutcome::EscalationFailed
        }
    }
}

type Fin = (Done, Option<(Uuid, bool)>, bool);
async fn unc(d: &Daemon, msg: Option<Uuid>) {
    if let Some(id) = msg {
        let _ = d
            .write(move |db| db.mark_operator_message_uncertain(id))
            .await;
    }
}
async fn finish_turn(d: &Daemon, s: &Session, p: &AdmissionPermit, sl: &Arc<TurnSlot>, f: Fin) {
    let (c, m, clear_hold) = f;
    let r = match c {
        Some(c) => complete_checked(d, p, c).await,
        None => Ok(()),
    };
    let r = if r.is_ok() {
        settle_row_full(d, s, m, clear_hold).await
    } else {
        r
    };
    if let Err(e) = r {
        unc(d, m.map(|(id, _)| id)).await;
        let _ = preserve(d, s.id, Some(p.invocation_id()), e.to_string()).await;
    }
    d.turns.release(s.id, sl);
}

/// Read the provider's stream to its end, storing each event as it arrives,
/// enforcing the live-reloadable stream idle bound (suspended while any tool
/// call is in flight) and optional whole-turn wall-clock bound, then settle the
/// process, decide the terminal status from the evidence and write the row.
async fn run_turn(
    daemon: &Arc<Daemon>,
    turn: Turn,
    cancel: &CancellationToken,
    slot: &Arc<TurnSlot>,
) {
    // #9522 W1: bind `process` BEFORE `kill_guard` so local variables drop in
    // reverse order: on early return or unwind, `kill_guard` fires synchronously
    // BEFORE `CliTurnProcess::drop` clears `WorkerStopHandle`'s process group.
    // #9635: Bind `redaction_guard` first so it drops last (after persistence flush),
    // #9635: and `token_guard` so it revokes on any early exit or unwind.
    let Turn {
        redaction_guard,
        mut session,
        permit,
        mut process,
        mut kill_guard,
        token_guard,
        events,
        mut sequence,
        prior_turn_number,
        prior_meaningful_output,
        prior_cost_usd,
        prior_num_turns,
        prior_duration_ms,
        prior_work_time_ms,
        expected_native_session_id: exp_native,
        queued_message_id: msg_id,
        is_answer_turn,
    } = turn;
    let started = Instant::now();
    let turn_started = tokio::time::Instant::now();
    let mut last_activity = turn_started;
    let mut config_rx = daemon.config_watch.subscribe();
    let mut in_flight_tools: HashSet<String> = HashSet::new();
    let mut in_flight_unnamed_tools: usize = 0;
    let session_id = session.id;
    if prior_turn_number == 0
        && daemon.runtime.worker_fs_isolation() == WorkerFsIsolationMode::Enforce
        && let Some(root) = session.sandbox_root.as_deref()
    {
        #[cfg(target_os = "linux")]
        let reason = rsi_worker_fence::landlock::skipped_tmp(root);
        #[cfg(not(target_os = "linux"))]
        let reason = {
            let _ = root;
            Some(format!(
                "user and mount namespaces are unavailable on {}",
                std::env::consts::OS
            ))
        };
        if let Some(reason) = reason {
            let line =
                format!("No private /tmp because {reason}. Use $TMPDIR for temporary files.");
            match policy::record_system_event(daemon, session_id, &line, None).await {
                Ok(recorded) => sequence = recorded,
                Err(error) => tracing::warn!(%session_id, %error, "{line}"),
            }
        }
    }
    let mut provider_session: Box<dyn ProviderSession> = Box::new(CliProviderSession::new(events));
    let mut stop_cause: Option<StopCause> = None;
    let mut store_error: Option<DaemonError> = None;
    let mut received_any_event = false;
    let mut received_meaningful_output = false;
    let mut current_result = TerminalResult::None;
    let (mut observed_native, mut native_mismatch, mut stdin_failed) =
        (None::<String>, false, false);
    let mut turn_cost_usd = None;
    let mut turn_num_turns = None;
    let mut turn_duration_ms = None;
    let mut turn_questions = crate::questions::TurnQuestions::default();

    // #9522 outcome 6: per-turn deduplicated usage and `turn_metrics` ledger.
    let mut prompt_totals = PromptTotals::default();
    let mut ledger = TurnMetricLedger::default();
    let mut turn_metrics: Vec<TurnMetric> = Vec::new();
    let mut turn_number = prior_turn_number;
    let mut live_prompt_tokens = session.total_prompt_tokens.unwrap_or(0);
    let mut live_output_tokens = session.total_output_tokens.unwrap_or(0);
    let codex_prior_prompt = live_prompt_tokens;
    let codex_prior_output = live_output_tokens;
    let codex_prior_cache = session.total_cache_read_tokens.unwrap_or(0);
    // Transcript polling can first observe a later model call. A fresh thread
    // starts at zero; a resumed thread starts at the persisted thread totals.
    let mut codex_bases = if exp_native.is_some() {
        [
            session.total_prompt_tokens,
            session.total_output_tokens,
            session.total_cache_read_tokens,
        ]
    } else {
        [Some(0), Some(0), Some(0)]
    };
    let mut codex_running = [None; 3];

    loop {
        // #9655: Drain any confirmed mid-turn boundary mail before awaiting the next stream event
        // #9655: so notifications arriving while persisting a prior event are never lost.
        crate::agent_boundary_mail::drain_confirmed_boundary_mail(
            daemon,
            slot,
            session_id,
            permit.invocation_id(),
            &mut sequence,
        )
        .await;

        // #9522 W4 & review 2: bounds are read live from `RuntimeConfig` (after
        // persisted settings are applied and changeable via `UpdateDaemonConfig`
        // without restart). While any tool call is in flight (`EventType::ToolUse`
        // without matching `EventType::ToolResult`), the ordinary idle bound is
        // replaced by `tool_in_flight_timeout_secs` (default 0 = off, so long
        // silent tools are not cut unless the operator opts into a bound).
        let tool_in_flight = !in_flight_tools.is_empty() || in_flight_unnamed_tools > 0;
        let wall_deadline = daemon.turn_wall_timeout().map(|d| turn_started + d);
        let (idle_deadline, idle_cause) = if tool_in_flight {
            (
                daemon
                    .turn_tool_in_flight_timeout()
                    .map(|d| last_activity + d),
                StopCause::ToolInFlightTimeout,
            )
        } else {
            (
                daemon.turn_idle_timeout().map(|d| last_activity + d),
                StopCause::IdleTimeout,
            )
        };
        let wall_sleep = async {
            match wall_deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending::<()>().await,
            }
        };
        let idle_sleep = async {
            match idle_deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending::<()>().await,
            }
        };

        let next = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                stop_cause = Some(
                    daemon
                        .turns
                        .stop_cause(session_id)
                        .unwrap_or(StopCause::DaemonStopping),
                );
                break;
            }
            changed = config_rx.changed() => {
                if changed.is_ok() {
                    continue;
                }
                // Watch sender dropped only during teardown; let stream finish.
                continue;
            }
            () = wall_sleep => {
                stop_cause = Some(StopCause::WallTimeout);
                break;
            }
            () = idle_sleep => {
                stop_cause = Some(idle_cause);
                break;
            }
            // #9655: Wake immediately on `ConfirmBoundaryMail` so transcript writes share `sequence`.
            () = slot.boundary_mail.confirm_notify.notified() => {
                crate::agent_boundary_mail::drain_confirmed_boundary_mail(
                    daemon,
                    slot,
                    session_id,
                    permit.invocation_id(),
                    &mut sequence,
                )
                .await;
                continue;
            }
            next = provider_session.next_event() => next,
        };
        let Some(stream) = next else { break };
        received_any_event = true;
        // #9522 outcome 3: every stream event from the provider counts as
        // activity (including `content_block_delta` before the continue below)
        // and resets the stream idle bound. The whole-turn wall-clock bound is
        // never reset.
        last_activity = tokio::time::Instant::now();

        if stream.event_type == "system"
            && stream.data.get("subtype").and_then(Value::as_str) == Some("init")
        {
            let native = stream.data["session_id"]
                .as_str()
                .filter(|s| !s.trim().is_empty() && !s.contains('\0'));
            if let Some(e) = exp_native.as_deref() {
                if native == Some(e) && !native_mismatch {
                    observed_native = Some(e.into());
                } else {
                    native_mismatch = true;
                }
            }
            if let Some(native) = native.filter(|n| exp_native.as_deref().is_none_or(|e| e == *n)) {
                session.claude_session_id = Some(native.to_string());
                if let Err(error) = daemon
                    .persistence
                    .update_claude_session_id(session_id, native.to_string())
                    .await
                {
                    store_error = Some(error);
                    break;
                }
            }
            if let Some(version) = stream
                .data
                .get("claude_code_version")
                .and_then(Value::as_str)
            {
                session.provider_cli_version = Some(version.to_string());
            }
        }
        if stream.event_type == "codex_token_count" {
            let info = stream.data.get("info");
            let total = info.and_then(|v| v.get("total_token_usage"));
            let last = info.and_then(|v| v.get("last_token_usage"));
            let turn = stream.data.get("turn_usage");
            for (i, (total_key, turn_key)) in [
                ("input_tokens", "input_tokens"),
                ("output_tokens", "output_tokens"),
                ("cached_input_tokens", "cache_read_tokens"),
            ]
            .into_iter()
            .enumerate()
            {
                let get = |v: Option<&Value>, key: &str| {
                    v.and_then(|v| v.get(key)).and_then(Value::as_u64)
                };
                if let (Some(total), Some(last)) = (get(total, total_key), get(last, total_key)) {
                    let base = *codex_bases[i].get_or_insert(total.saturating_sub(last));
                    codex_running[i] = Some(total.saturating_sub(base));
                } else if let Some(value) = get(turn, turn_key) {
                    codex_running[i] = Some(codex_running[i].unwrap_or(0u64).saturating_add(value));
                }
            }
            if let Some(prompt) = codex_running[0] {
                // App-server input excludes cache reads; CLI input includes them.
                let prompt = if total.is_none() {
                    prompt.saturating_add(codex_running[2].unwrap_or(0))
                } else {
                    prompt
                };
                live_prompt_tokens = codex_prior_prompt.saturating_add(prompt);
                session.total_prompt_tokens = Some(live_prompt_tokens);
            }
            if let Some(output) = codex_running[1] {
                live_output_tokens = codex_prior_output.saturating_add(output);
                session.total_output_tokens = Some(live_output_tokens);
            }
            if let Some(cache) = codex_running[2] {
                session.total_cache_read_tokens = Some(codex_prior_cache.saturating_add(cache));
            }
            if codex_running.iter().any(Option::is_some) {
                if session.context_usage_confidence == ContextUsageConfidence::Missing {
                    session.context_usage_confidence = ContextUsageConfidence::Partial;
                }
                if let Err(error) = daemon
                    .persistence
                    .update_session_snapshot_metadata(session.clone())
                    .await
                {
                    store_error = Some(error);
                    break;
                }
            }
            continue;
        }
        // A Codex result reports the same turn usage as the live snapshots.
        if session.provider == SessionProvider::Codex
            && stream.event_type == "result"
            && let Some(usage) = extract_token_usage(&stream)
        {
            if usage.reported.output {
                live_output_tokens = codex_prior_output;
            }
            if usage.reported.prompt && !usage.prompt_tokens_cumulative {
                live_prompt_tokens = codex_prior_prompt;
            }
            if usage.reported.cache_read {
                session.total_cache_read_tokens = Some(codex_prior_cache);
            }
        }
        // #9667: the loop repeats one cumulative usage on its last answer and its result; the result counts.
        let repeated = process.is_in_process() && stream.event_type == "assistant";
        if let Some(usage) = extract_token_usage(&stream).filter(|_| !repeated) {
            let step = prompt_totals.observe_step(
                session.provider,
                live_prompt_tokens,
                usage.message_id.clone(),
                &usage,
            );
            if usage.reported.prompt {
                session.context_usage_confidence = ContextUsageConfidence::Full;
                live_prompt_tokens = step.prompt_total;
                session.total_prompt_tokens = Some(live_prompt_tokens);
                session.total_input_tokens = Some(
                    session
                        .total_input_tokens
                        .unwrap_or(0)
                        .max(usage.total_input),
                );
            }
            if usage.reported.output {
                live_output_tokens = live_output_tokens.saturating_add(step.output);
                session.total_output_tokens = Some(live_output_tokens);
            }
            add_cache_writes(
                &mut session.total_cache_creation_tokens,
                usage.reported.cache_creation.then_some(step.cache_creation),
            );
            let has_ttl_split = usage.cache_creation_5m > 0 || usage.cache_creation_1h > 0;
            if has_ttl_split {
                add_cache_writes(
                    &mut session.cache_creation_5m_tokens,
                    Some(step.cache_creation_5m),
                );
                add_cache_writes(
                    &mut session.cache_creation_1h_tokens,
                    Some(step.cache_creation_1h),
                );
            }
            if usage.reported.cache_read {
                session.total_cache_read_tokens = Some(
                    session
                        .total_cache_read_tokens
                        .unwrap_or(0)
                        .saturating_add(step.cache_read),
                );
            }
            let update = match ledger.observe_call(&usage) {
                ProviderCall::New => {
                    turn_number += 1;
                    let metric = build_turn_metric(session_id, turn_number, &usage, &[], None);
                    ledger.record_call(&usage, &metric);
                    turn_metrics.push(metric.clone());
                    Some(ResultTurnMetric::Insert(metric))
                }
                ProviderCall::Repeat => amend_repeated_call(
                    &mut ledger,
                    &mut turn_metrics,
                    usage.message_id.as_deref(),
                    step,
                ),
                ProviderCall::Claimed => None,
            };
            persist_turn_metric_update(daemon, session_id, update).await;
        }
        if stream.event_type == "result" {
            let rv = stream.data["session_id"].as_str();
            native_mismatch |= exp_native
                .as_deref()
                .is_some_and(|e| rv.is_some_and(|i| !i.is_empty() && i != e));
            in_flight_tools.clear();
            in_flight_unnamed_tools = 0;
            current_result = result_evidence(&stream);
            let metadata = extract_result_metadata(&stream, session.model.as_deref());
            turn_duration_ms = metadata.duration_ms;
            turn_cost_usd = metadata.cost_usd;
            turn_num_turns = metadata.num_turns;
            session.input_tokens = metadata.final_input_tokens;
            session.output_tokens = metadata.final_output_tokens;
            if metadata.cache_creation_tokens == Some(0) {
                session.total_cache_creation_tokens.get_or_insert(0);
            }
            if metadata.cache_read_tokens == Some(0) {
                session.total_cache_read_tokens.get_or_insert(0);
            }
            session.stop_reason = metadata.stop_reason.clone();
            session.terminal_reason = metadata.terminal_reason.clone();
            if session.provider == SessionProvider::Claude
                && let Some(shortfall) = reconcile_claude_result(&mut prompt_totals, &metadata)
            {
                apply_result_usage(
                    &mut session,
                    &mut live_prompt_tokens,
                    &mut live_output_tokens,
                    shortfall,
                );
                let thinking = metadata.thinking_tokens.unwrap_or(0);
                let update = settle_result_turn_metrics(
                    &mut ledger,
                    &mut turn_metrics,
                    prompt_totals.process_totals(thinking),
                    |shortfall| {
                        let usage = result_shortfall_usage(&stream, shortfall)?;
                        turn_number += 1;
                        Some(build_turn_metric(
                            session_id,
                            turn_number,
                            &usage,
                            &[],
                            None,
                        ))
                    },
                );
                persist_turn_metric_update(daemon, session_id, update).await;
            }
        }
        if stream.event_type == "process_error" && stream.data["terminal"] == true {
            current_result = TerminalResult::ProviderError;
            stdin_failed |= stream.data["source"] == "stdin";
        }
        if matches!(
            stream.event_type.as_str(),
            "content_block_delta" | "rate_limit_event"
        ) {
            continue;
        }
        match convert_recognized_stream_event(&stream, session_id, &mut sequence) {
            Some(converted) => {
                for event in converted {
                    if matches!(event.event_type, EventType::Message | EventType::ToolUse) {
                        received_meaningful_output = true;
                    }
                    // #9522 W4: track in-flight tool calls across Claude, Codex,
                    // and Antigravity (`ToolUse` -> `ToolResult`) so the idle
                    // bound does not cut a long-running build/test/MCP tool.
                    match event.event_type {
                        EventType::ToolUse => match event.tool_use_id.as_deref() {
                            Some(id) if !id.is_empty() => {
                                in_flight_tools.insert(id.to_string());
                            }
                            _ => {
                                in_flight_unnamed_tools = in_flight_unnamed_tools.saturating_add(1);
                            }
                        },
                        EventType::ToolResult => match event.tool_use_id.as_deref() {
                            // #9522 review 2: an untracked non-empty id must
                            // NOT decrement `in_flight_unnamed_tools` (which
                            // would re-arm the idle bound while an unnamed
                            // tool still runs).
                            Some(id) if !id.is_empty() => {
                                in_flight_tools.remove(id);
                            }
                            _ => {
                                in_flight_unnamed_tools = in_flight_unnamed_tools.saturating_sub(1);
                            }
                        },
                        _ => {}
                    }
                    let inv = (permit.invocation_id(), stream.event_type.as_str());
                    let res = crate::questions::persist_turn_event(
                        daemon,
                        &mut session,
                        inv,
                        event,
                        &mut turn_questions,
                    )
                    .await;
                    if let Err(error) = res {
                        store_error = Some(error);
                        break;
                    }
                }
                if store_error.is_some() {
                    break;
                }
            }
            None => {
                sequence += 1;
                if let Err(error) = daemon
                    .persistence
                    .insert_event(ConversationEvent {
                        id: 0,
                        session_id,
                        sequence,
                        event_type: EventType::System,
                        role: None,
                        content: format!(
                            "[{}] unrecognized stream event type {:?}",
                            rsi_common::identity::DAEMON_BINARY,
                            stream.event_type
                        ),
                        tool_name: None,
                        tool_input: None,
                        created_at: chrono::Utc::now(),
                        offload_id: None,
                        tool_use_id: None,
                        metadata: None,
                    })
                    .await
                {
                    store_error = Some(error);
                    break;
                }
            }
        }
    }

    // #9635: Revoke the turn's session token immediately once the stream loop exits
    // #9635: (before store-error teardown, EXIT_GRACE, or INTERRUPT_GRACE).
    token_guard.revoke();

    // #9655: Close live boundary mail after token revocation: NEVER write post-revoke
    // #9655: `Role::User` events (which would invalidate pending questions), and settle all
    // #9655: remaining claimed `effect_possible` rows to `uncertain` before turn settlement.
    crate::agent_boundary_mail::close_and_settle_turn_boundary_mail(daemon, slot, session_id).await;

    // #9522 outcome 4: an error while storing an event stops the provider
    // explicitly BEFORE the session is marked Failed.
    if let Some(error) = store_error {
        tracing::error!(
            %session_id,
            %error,
            "event persistence failed mid-turn; stopping provider before marking session failed"
        );
        let in_process = process.is_in_process();
        retain_dead(&mut process, &mut kill_guard, slot).await;
        let root = session.sandbox_root.as_deref();
        let clean = clear_clean(
            daemon,
            session_id,
            permit.invocation_id(),
            root,
            Ok(!in_process),
        )
        .await;
        let _gate = daemon.sandboxes.hold_spawns().await;
        let _commit = slot.commit.lock().await;
        if clean.is_err() {
            unc(daemon, msg_id).await;
            let _ = daemon.persistence.barrier().await;
            redaction_guard.untrack();
            return daemon.turns.release(session_id, slot);
        }
        let wall_ms = u64::try_from(started.elapsed().as_millis()).ok();
        let status = if cancel.is_cancelled() {
            SessionStatus::Interrupted
        } else {
            SessionStatus::Failed
        };
        session.status = status;
        session.pending_question = None;
        session.stop_reason = Some(format!("event_store_failed: {error}"));
        session.cost_usd = sum(prior_cost_usd, turn_cost_usd);
        session.num_turns = sum(prior_num_turns, turn_num_turns);
        session.duration_ms = sum(prior_duration_ms, turn_duration_ms.or(wall_ms));
        session.work_time_ms = sum(prior_work_time_ms, wall_ms);
        let ec = Some("event_store_failed".into());
        let done =
            (!in_process).then(|| session_invocation_completion(&session, status, wall_ms, ec));
        let fin = (done, msg_id.map(|id| (id, false)), false);
        finish_turn(daemon, &session, &permit, slot, fin).await;
        let _ = daemon.persistence.barrier().await;
        redaction_guard.untrack();
        return;
    }

    // Record a visible system notice when a turn bound fired (best-effort).
    if let Some(bound_notice) = match stop_cause {
        Some(StopCause::IdleTimeout) => Some(format!(
            "[{}] turn stopped: stream idle bound ({} s) exceeded",
            rsi_common::identity::DAEMON_BINARY,
            daemon.turn_idle_timeout().map_or(0, |d| d.as_secs())
        )),
        Some(StopCause::ToolInFlightTimeout) => Some(format!(
            "[{}] turn stopped: tool-in-flight bound ({} s) exceeded",
            rsi_common::identity::DAEMON_BINARY,
            daemon
                .turn_tool_in_flight_timeout()
                .map_or(0, |d| d.as_secs())
        )),
        Some(StopCause::WallTimeout) => Some(format!(
            "[{}] turn stopped: whole-turn bound ({} s) exceeded",
            rsi_common::identity::DAEMON_BINARY,
            daemon.turn_wall_timeout().map_or(0, |d| d.as_secs())
        )),
        _ => None,
    } {
        sequence += 1;
        let _ = daemon
            .persistence
            .insert_event(ConversationEvent {
                id: 0,
                session_id,
                sequence,
                event_type: EventType::System,
                role: None,
                content: bound_notice,
                tool_name: None,
                tool_input: None,
                created_at: chrono::Utc::now(),
                offload_id: None,
                tool_use_id: None,
                metadata: None,
            })
            .await;
    }

    // Settle the provider process before making the terminal decision so a row
    // is never settled while its provider keeps running.
    let in_process = process.is_in_process();
    let (settlement, exit_code, process_alive, stop_cause) = settle_provider_process(
        &mut process,
        &mut kill_guard,
        cancel,
        stop_cause,
        daemon,
        session_id,
        slot,
    )
    .await;

    let inv = Some(permit.invocation_id());
    let root = session.sandbox_root.as_deref();
    let clean = clear_clean(
        daemon,
        session_id,
        permit.invocation_id(),
        root,
        Ok(!in_process),
    )
    .await;
    // Process wait and disk cleanup are outside G. An interrupt during
    // either still wins before we commit the terminal row and release.
    let _gate = daemon.sandboxes.hold_spawns().await;
    let _commit = slot.commit.lock().await;
    if clean.is_err() {
        unc(daemon, msg_id).await;
        return daemon.turns.release(session_id, slot);
    }
    let shutdown = cancel.is_cancelled().then_some(StopCause::DaemonStopping);
    let stop_cause = daemon
        .turns
        .stop_cause(session_id)
        .or(stop_cause)
        .or(shutdown);
    let timed_out = matches!(
        stop_cause,
        Some(StopCause::IdleTimeout | StopCause::ToolInFlightTimeout | StopCause::WallTimeout)
    );
    let interrupted = matches!(
        stop_cause,
        Some(StopCause::DaemonStopping | StopCause::OperatorInterrupt { .. })
    );
    let break_reason = if timed_out {
        MonitorBreakReason::StallTimeout
    } else if interrupted {
        MonitorBreakReason::Interrupted
    } else {
        MonitorBreakReason::StreamClosed
    };

    // The provider has stopped, so a tool server that refused has said why.
    if let Some(line) = session
        .sandbox_root
        .as_deref()
        .and_then(|root| crate::tool_server::take_refusal(Path::new(root)))
    {
        sequence += 1;
        let _ = daemon
            .persistence
            .insert_event(ConversationEvent {
                id: 0,
                session_id,
                sequence,
                event_type: EventType::System,
                role: None,
                content: format!(
                    "[{}] tool server {}: {line}",
                    rsi_common::identity::DAEMON_BINARY,
                    rsi_common::identity::MCP_SERVER_NAME,
                ),
                tool_name: None,
                tool_input: None,
                created_at: chrono::Utc::now(),
                offload_id: None,
                tool_use_id: None,
                metadata: None,
            })
            .await;
    }

    if let Err(error) = daemon.persistence.barrier().await {
        unc(daemon, msg_id).await;
        let _ = preserve(daemon, session_id, inv, error.to_string()).await;
        return daemon.turns.release(session_id, slot);
    }
    let clean = stop_cause.is_none()
        && !(interrupted || timed_out || process_alive || stdin_failed || native_mismatch)
        && !matches!(current_result, TerminalResult::ProviderError)
        && (exit_code == Some(0) || (exit_code.is_none() && in_process))
        && matches!(
            settlement,
            ProcessSettlementOutcome::ExitedNaturally
                | ProcessSettlementOutcome::AlreadyExited
                | ProcessSettlementOutcome::NoHandle
        )
        && session.agent_role.is_none()
        && session
            .claude_session_id
            .as_deref()
            .is_some_and(|i| !i.trim().is_empty() && !i.contains('\0'))
        && (exp_native.is_none() || observed_native.is_some());
    let effective_pending_question = if turn_questions.pending.is_some() && clean {
        match daemon
            .read(move |db| db.has_bound_pending_question_strict(session_id))
            .await
        {
            Ok(bound) => bound,
            Err(error) => {
                unc(daemon, msg_id).await;
                let _ = preserve(daemon, session_id, inv, error.to_string()).await;
                return daemon.turns.release(session_id, slot);
            }
        }
    } else {
        false
    };

    let decision = terminal_decision(TerminalEvidence {
        expected_generation: 1,
        active_generation: Some(1),
        break_reason,
        received_any_event,
        received_meaningful_output,
        prior_meaningful_output,
        current_result,
        process_handle_present: true,
        process_alive,
        exit_code,
        stream_drained: true,
        settlement,
        supports_multi_turn: false,
        turn_outcome: TerminalTurnOutcome::NotMultiTurn,
        pending_archive: false,
        stall_interrupted: timed_out,
        interrupt_requested: interrupted,
        pending_question: effective_pending_question,
        provider_exit_stop: false,
        exit_status_unreported: in_process,
        rotation_action: TerminalRotationAction::None,
    });
    let TerminalDecision::Finalize(finalize) = decision else {
        unc(daemon, msg_id).await;
        let _ = preserve(daemon, session_id, inv, format!(
            "the settled turn did not finalize (process_alive={process_alive}, settlement={settlement:?}): {decision:?}"
         )).await;
        return daemon.turns.release(session_id, slot);
    };
    let status = finalize.status;
    session.status = status;
    if status != SessionStatus::WaitingApproval {
        session.pending_question = None;
    }
    match stop_cause {
        Some(StopCause::DaemonStopping) => {
            session.stop_reason = Some("daemon_stopping".to_string());
        }
        Some(StopCause::OperatorInterrupt { .. }) => {
            session.stop_reason = Some("operator_interrupted".to_string());
        }
        Some(StopCause::IdleTimeout) => {
            session.stop_reason = Some("turn_idle_timeout".to_string());
        }
        Some(StopCause::ToolInFlightTimeout) => {
            session.stop_reason = Some("turn_tool_in_flight_timeout".to_string());
        }
        Some(StopCause::WallTimeout) => {
            session.stop_reason = Some("turn_wall_timeout".to_string());
        }
        None => {}
    }
    let wall_ms = u64::try_from(started.elapsed().as_millis()).ok();
    session.cost_usd = sum(prior_cost_usd, turn_cost_usd);
    session.num_turns = sum(prior_num_turns, turn_num_turns);
    session.duration_ms = sum(prior_duration_ms, turn_duration_ms.or(wall_ms));
    session.work_time_ms = sum(prior_work_time_ms, wall_ms);
    let mut done = None;
    if !in_process {
        let error_class_override = match stop_cause {
            Some(StopCause::IdleTimeout) => Some("turn_idle_timeout".to_string()),
            Some(StopCause::ToolInFlightTimeout) => Some("turn_tool_in_flight_timeout".to_string()),
            Some(StopCause::WallTimeout) => Some("turn_wall_timeout".to_string()),
            _ => None,
        };
        let c = session_invocation_completion(&session, status, wall_ms, error_class_override);
        done = Some(c);
    }
    let ok = !native_mismatch
        && observed_native.is_some()
        && process.prompt_transport_proven()
        && !stdin_failed;
    let m_ok = ok
        && matches!(
            status,
            SessionStatus::Completed | SessionStatus::WaitingApproval
        );
    let clear_hold = is_answer_turn && ok && clean && status == SessionStatus::Completed;
    finish_turn(
        daemon,
        &session,
        &permit,
        slot,
        (done, msg_id.map(|id| (id, m_ok)), clear_hold),
    )
    .await;
    // #9635: Untrack the live redaction verifier only after all turn events have flushed.
    let _ = daemon.persistence.barrier().await;
    redaction_guard.untrack();
    tracing::info!(%session_id, ?status, ?stop_cause, "turn settled");
}

/// `LaunchSession` -> `{ "session_id": <uuid> }` (client.rs:1144,
/// `request_launch_session`).
///
/// The answer comes once the provider process has started (or the launch was
/// refused): a refusal of the fence, the dispatch check or the provider is
/// the call's typed error, and the row it leaves is `Failed` with the reason
/// in `stop_reason`. After the answer the turn grows in the background; a
/// client polls the conversation.
pub async fn launch_session(daemon: &Arc<Daemon>, params: &Value) -> Result<Value> {
    let params: LaunchSessionParams = serde_json::from_value(params.clone()).map_err(invalid)?;
    refuse_unsupported_options(&params)?;
    let provider = params.provider.unwrap_or(SessionProvider::Claude);
    require_served_provider(provider)?;
    let session_profile = resolve_profile(provider, params.profile.as_deref())
        .map_err(|error| refusal("unknown_session_profile", error))?;
    require_harness_route(daemon, provider, params.model.as_deref())?;
    if provider == SessionProvider::Harness
        && let Some(refused) = rsid_providers::harness_loop::undurable_option(
            params.system_prompt.as_deref(),
            params.configured_context_window,
        )
    {
        return Err(refused.into_daemon_error());
    }
    let tags = validated_tags(&params.tags)?;
    // The sessions table has no project foreign key. Do not let a delete
    // detach the project's sessions before this one becomes visible.
    let registration = crate::projects::REGISTRATIONS.read().await;
    let (working_dir, project) =
        resolve_workspace(daemon, params.working_dir.as_deref(), params.project_id).await?;
    let project_id = project.as_ref().map(|p| p.id);
    let registration = project_id.map(|_| registration);
    if daemon.shutdown.is_cancelled() {
        return Err(refusal("daemon_stopping", "this daemon is stopping"));
    }
    // #9639: Resolve optional `LaunchSession.issue` inside `project_id` before admission.
    let bound_issue = if let Some(issue_ref) = params.issue {
        let Some(pid) = project_id else {
            return Err(refusal(
                "launch_issue_requires_project",
                "`issue` requires a resolved `project_id`",
            ));
        };
        let issue = daemon
            .read(move |store| {
                crate::agent_issues::resolve_unarchived_issue_in_project(
                    &store.conn,
                    pid,
                    issue_ref,
                )
            })
            .await?
            .ok_or_else(|| refusal("issue_not_found", "bound issue not found in project"))?;
        Some((issue.id, issue.display_number))
    } else {
        None
    };

    crate::build_output::admit(daemon.sandboxes.base(), &daemon.runtime)?;
    let session_id = Uuid::new_v4();
    let original_query = params.query;
    let model_pinned_by_operator = params
        .model
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    let effort_pinned_by_operator = params
        .effort
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    let mut config = LaunchConfig {
        title: params.title,
        working_dir: Some(working_dir.clone()),
        provider: Some(provider),
        model: params.model,
        configured_context_window: params.configured_context_window,
        system_prompt: params.system_prompt,
        session_kind: params.session_kind,
        project_id,
        rsi_session_id: Some(session_id),
        rsi_socket: Some(daemon.listen_path.clone()),
        effort: params.effort,
        issue_identifier: bound_issue.map(|(_, display_number)| format!("#{display_number}")),
        tags,
        inject_harness_preamble: false,
        session_profile,
        ..LaunchConfig::for_query(original_query.clone())
    };
    // #9603: Evaluate constrained turn policy before admission/sandbox allocation so a
    // #9603: tampered policy refuses cleanly before provider spawn and an accepted
    // #9603: unpinned model/effort recommendation enters admission cleanly. #9679: any
    // #9679: other policy failure leaves `config` as the plain turn has it.
    let mut turn_policy = policy::evaluate_turn_policy(
        daemon,
        policy::TurnPolicyInput {
            session_id,
            fallback_project_id: project_id,
            use_immutable_provenance_for_snapshot: false,
            launch_working_dir: Some(&working_dir),
            turn_number: 1,
            is_resume: false,
            provider,
            requested_model: config.model.clone(),
            requested_effort: config.effort.clone(),
            pin_source: policy::TurnPolicyPinSource::Explicit {
                model_pinned: model_pinned_by_operator,
                effort_pinned: effort_pinned_by_operator,
            },
            query: &original_query,
        },
    )
    .await?;
    let plain_choice = turn_policy.0.as_mut().and_then(|evaluated| {
        policy::apply_plan_model_and_effort(provider, &mut config, evaluated)
    });
    ensure_worker_slice(daemon).await?;
    let facts = LaunchAdmissionFacts {
        session_id,
        provider,
        resolved_project_id: project_id,
        trigger: "launch_session",
        parent_invocation_id: None,
        retry_of_invocation_id: None,
    };
    // REGISTRATIONS stays outermost through insert. The slice lock is
    // already gone. Reserve before admission exposes the session ID.
    let spawns = daemon.sandboxes.hold_spawns().await;
    if daemon.shutdown.is_cancelled() {
        return Err(refusal("daemon_stopping", "this daemon is stopping"));
    }
    let cancel = daemon.shutdown.child_token();
    let reservation = Turns::reserve(daemon, session_id, cancel.clone()).ok_or_else(|| {
        refusal(
            "session_turn_active",
            format!("session {session_id} already has a turn running"),
        )
    })?;
    let decision = admit_planned(
        daemon,
        &mut config,
        &facts,
        None,
        plain_choice,
        &mut turn_policy,
    )
    .await?;
    let (policy_eval, policy_failure) = turn_policy;
    let permit = match decision {
        AdmissionDecision::Admitted(permit) => permit,
        AdmissionDecision::Duplicate { invocation_id } => {
            return Err(refusal(
                "launch_duplicate",
                format!("model invocation {invocation_id} already covers this launch"),
            ));
        }
    };
    reservation.tag(&permit);
    drop(spawns);
    // #9521 outcome 1: a launch in a git repository gets its own sandbox
    // from the kept allocator, before its row exists. A launch whose sandbox
    // cannot be made does not start and leaves no row: it never falls back to
    // the operator's own checkout.
    let allocated = match daemon
        .sandboxes
        .allocate(
            &daemon.runtime,
            session_id,
            &working_dir,
            project.as_ref().and_then(|p| p.path.as_deref()),
        )
        .await
        .and_then(|allocated| match allocated {
            None if params.sandbox.is_some() => Err(refusal(
                "launch_option_not_supported",
                "`sandbox` requires a working directory in a Git repository",
            )),
            other => require_harness_sandbox(provider, other),
        }) {
        Ok(allocated) => allocated,
        Err(error) => {
            return Err(unstart(daemon, permit, &reservation, error).await);
        }
    };
    // The row's directory is the repository the sandbox was made from (the
    // custody root is bound to it); the provider runs in the sandbox.
    let row_dir = allocated
        .as_ref()
        .map_or_else(|| working_dir.clone(), |sandbox| sandbox.origin.clone());
    let session = build_starting_session(
        &config,
        session_id,
        provider,
        &row_dir,
        project_id,
        params.session_kind.unwrap_or_default(),
        None,
        0,
        allocated.as_ref().map(|sandbox| &sandbox.allocation),
        None,
        None,
    );
    // #9598: validate canonical launch working_dir is exact UTF-8 before inserting
    // the session row so immutable launch provenance can be bound without loss.
    let launch_working_dir = match working_dir.to_str() {
        Some(dir) => dir.to_string(),
        None => {
            drop(registration);
            return Err(unstart(
                daemon,
                permit,
                &reservation,
                DaemonError::InvalidParam("working_dir is not UTF-8".into()),
            )
            .await);
        }
    };
    let inserted = match allocated {
        Some(sandbox) => {
            daemon
                .sandboxes
                .insert_session(
                    &daemon.store,
                    &session,
                    sandbox,
                    permit.invocation_id(),
                    |conn| record_session_profile(conn, session_id, session_profile),
                )
                .await
        }
        None => insert_unsandboxed(
            &*daemon.store.lock().await,
            &session,
            permit.invocation_id(),
            session_profile,
        ),
    };
    if let Err(error) = inserted {
        drop(registration);
        return Err(unstart(daemon, permit, &reservation, error).await);
    }
    // #9679: the session row exists now, so a dropped policy can be named on it.
    let mut first_sequence = policy::record_policy_failure(daemon, policy_failure).await;
    // #9598, #9668: record immutable launch (working_dir, project_id) and operator
    // pin provenance durably at admission before dropping REGISTRATIONS or spawning
    // the provider (including when policy is absent/disabled).
    let provenance_recorded = {
        let store = daemon.store.lock().await;
        tokio::task::block_in_place(|| {
            store.record_session_launch_provenance(
                session_id,
                &launch_working_dir,
                project_id,
                model_pinned_by_operator,
                effort_pinned_by_operator,
            )?;
            // #9639: Record `seed_issue_binding:<session_id> -> <issue_uuid>` in `daemon_settings`
            // #9639: atomically with launch provenance before spawning the provider.
            if let (Some(pid), Some((issue_id, _))) = (project_id, bound_issue) {
                crate::agent_issues::record_session_issue_binding_tx(
                    &store.conn,
                    session_id,
                    pid,
                    issue_id,
                )?;
            }
            Ok::<(), DaemonError>(())
        })
    };
    drop(registration);
    if let Err(error) = provenance_recorded {
        permit.release_dispatch_hold();
        let root = session.sandbox_root.clone();
        let stop = format!("launch_provenance_failed: {error}");
        let row = FailedRow::Settle(session, SessionStatus::Failed, stop, false);
        let failed = FailedStart(session_id, root, permit, row, true, None);
        fail_start(daemon, failed, &reservation.slot, Ok(false)).await?;
        return Err(error);
    }
    // #9603: `sessions.query` holds only the clean user text; the admitted plan adds
    // #9603: its recall and guidance to the provider prompt alone.
    if let Some(evaluated) = policy_eval.as_ref() {
        config.query = policy::compose_provider_query(session_id, &original_query, evaluated);
    }

    // #9521: the sandbox is authenticated and its execution scratch made; the
    // provider gets both, and the fence is planned from them.
    let mut res = Some(reservation);
    // #9635: Mint a peer-bound session token and enable Seed MCP wiring before spawn.
    let mut minted_guards: Option<(
        crate::tokens::TurnTokenGuard,
        crate::tokens::RedactionVerifierGuard,
    )> = None;
    let started = match daemon
        .sandboxes
        .open(
            &daemon.store,
            &daemon.runtime,
            &session,
            SandboxCustodyTransitionV1::FreshLaunch,
        )
        .await
    {
        Ok(workspace) => {
            config.working_dir = Some(workspace.cwd);
            config.execution_scratch = workspace.scratch;
            say_unmet_pin(daemon, session_id, &config, &mut first_sequence).await;
            config.seed_agent_tools = true;
            // The gate refuses when the fence this daemon enforces cannot be
            // given (`sandbox::fence_floor`).
            match daemon.sandboxes.spawn_gate().await {
                Ok(g) => match daemon.tokens.mint(session_id, permit.invocation_id()) {
                    Ok((bearer, token_guard, redaction_guard)) => {
                        config.rsi_session_token = Some(bearer);
                        let started = spawn_checked(
                            daemon,
                            g,
                            provider,
                            &config,
                            &permit,
                            &mut res,
                            None,
                            &token_guard,
                        )
                        .await;
                        minted_guards = Some((token_guard, redaction_guard));
                        started
                    }
                    Err(error) => {
                        drop(g);
                        permit.release_dispatch_hold();
                        Err(error.into())
                    }
                },
                Err(error) => {
                    permit.release_dispatch_hold();
                    Err(error.into())
                }
            }
        }
        Err(error) => {
            permit.release_dispatch_hold();
            Err(error.into())
        }
    };
    match started {
        Ok((spawned, events, _)) => {
            let (token_guard, redaction_guard) =
                minted_guards.expect("session token minted before spawn");
            let reservation = res.expect("unquarantined launch holds reservation");
            let process = ProviderProcess::from(spawned);
            // #9522 (review warning 3): drop-kill armed across `mark_running`.
            let kill_guard = process.terminate_on_drop();
            // #9635: Rebind `token_guard` after `kill_guard` so reverse local drop order revokes
            // #9635: the token before `kill_guard` signals the child on abort across `mark_running`.
            let token_guard = token_guard;
            if let Err(error) = daemon.persistence.mark_running(session_id).await {
                tracing::warn!(%session_id, %error, "could not mark the session running");
            }
            start_monitor(
                daemon,
                Turn {
                    session,
                    permit,
                    token_guard,
                    redaction_guard,
                    kill_guard,
                    process,
                    events,
                    sequence: first_sequence,
                    prior_turn_number: 0,
                    prior_meaningful_output: false,
                    prior_cost_usd: None,
                    prior_num_turns: None,
                    prior_duration_ms: None,
                    prior_work_time_ms: None,
                    expected_native_session_id: None,
                    queued_message_id: None,
                    is_answer_turn: false,
                },
                cancel,
                reservation,
            );
            Ok(json!({ "session_id": session_id }))
        }
        Err(f) => {
            // #9635: Revoke minted token immediately on spawn failure; keep redaction guard through cleanup.
            let redaction_guard = minted_guards.map(|(token_guard, redaction_guard)| {
                token_guard.revoke();
                redaction_guard
            });
            let root = session.sandbox_root.clone();
            let stop = format!("provider_spawn_failed: {}", f.error);
            let row = FailedRow::Settle(session, SessionStatus::Failed, stop, f.spawned);
            let failed = FailedStart(session_id, root, permit, row, true, None);
            if let Some(rx) = f.quarantined {
                spawn_quarantine(daemon, rx, failed, f.error.to_string(), redaction_guard);
                return Err(f.error);
            }
            let res = res.expect("launch reservation");
            let result = fail_start(daemon, failed, &res.slot, Ok(f.possible_start)).await;
            let _ = daemon.persistence.barrier().await;
            if let Some(guard) = redaction_guard {
                guard.untrack();
            }
            result?;
            Err(f.error)
        }
    }
}

// #9646: Validated, bearer-redacted parameters for launching one leaf child session
// #9646: from a root session via `AgentSpawnChild`.
pub(crate) struct AgentChildLaunchSpec {
    pub caller_session_id: Uuid,
    pub caller_invocation_id: Uuid,
    pub working_dir: PathBuf,
    pub project: Option<Project>,
    pub project_id: Option<Uuid>,
    pub provider: SessionProvider,
    pub kind: SessionKind,
    pub query: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub session_profile: SessionProfileId,
    pub bound_issue: Option<(Uuid, i64)>,
    pub receipt_key: String,
    pub receipt_fingerprint: String,
}

// #9646: Launch one leaf child session for `AgentSpawnChild`, sharing the exact kept
// #9646: admission, sandbox allocation, launch provenance, token minting, and turn monitor
// #9646: pipeline as `launch_session`, while enforcing the atomic <=8 child cap, caller
// #9646: project + `+issue` Reach recheck, and two-state (`pending` -> `started`) receipts.
pub(crate) async fn launch_child_session(
    daemon: &Arc<Daemon>,
    spec: AgentChildLaunchSpec,
    registration: tokio::sync::RwLockReadGuard<'_, ()>,
    mut slot_guard: crate::agent_lifecycle::ChildSpawnSlotGuard,
) -> Result<Uuid> {
    if daemon.shutdown.is_cancelled() {
        return Err(refusal("daemon_stopping", "this daemon is stopping"));
    }
    crate::build_output::admit(daemon.sandboxes.base(), &daemon.runtime)?;
    let child_session_id = Uuid::new_v4();
    let original_query = spec.query;
    let mut config = LaunchConfig {
        title: None,
        working_dir: Some(spec.working_dir.clone()),
        provider: Some(spec.provider),
        model: spec.model,
        configured_context_window: None,
        system_prompt: None,
        session_kind: Some(spec.kind),
        project_id: spec.project_id,
        parent_id: Some(spec.caller_session_id),
        rsi_session_id: Some(child_session_id),
        rsi_socket: Some(daemon.listen_path.clone()),
        effort: spec.effort,
        issue_identifier: spec
            .bound_issue
            .map(|(_, display_number)| format!("#{display_number}")),
        tags: Vec::new(),
        inject_harness_preamble: false,
        session_profile: spec.session_profile,
        ..LaunchConfig::for_query(original_query.clone())
    };
    // #9646: Agent-supplied `model`/`effort` are never operator pins; keep both pin flags false.
    let mut turn_policy = policy::evaluate_turn_policy(
        daemon,
        policy::TurnPolicyInput {
            session_id: child_session_id,
            fallback_project_id: spec.project_id,
            use_immutable_provenance_for_snapshot: false,
            launch_working_dir: Some(&spec.working_dir),
            turn_number: 1,
            is_resume: false,
            provider: spec.provider,
            requested_model: config.model.clone(),
            requested_effort: config.effort.clone(),
            pin_source: policy::TurnPolicyPinSource::Explicit {
                model_pinned: false,
                effort_pinned: false,
            },
            query: &original_query,
        },
    )
    .await?;
    let plain_choice = turn_policy.0.as_mut().and_then(|evaluated| {
        policy::apply_plan_model_and_effort(spec.provider, &mut config, evaluated)
    });
    require_harness_route(daemon, spec.provider, config.model.as_deref())?;
    ensure_worker_slice(daemon).await?;
    let facts = LaunchAdmissionFacts {
        session_id: child_session_id,
        provider: spec.provider,
        resolved_project_id: spec.project_id,
        trigger: "agent_spawn_child",
        parent_invocation_id: Some(spec.caller_invocation_id),
        retry_of_invocation_id: None,
    };
    let spawns = daemon.sandboxes.hold_spawns().await;
    if daemon.shutdown.is_cancelled() {
        return Err(refusal("daemon_stopping", "this daemon is stopping"));
    }
    let cancel = daemon.shutdown.child_token();
    let reservation =
        Turns::reserve(daemon, child_session_id, cancel.clone()).ok_or_else(|| {
            refusal(
                "session_turn_active",
                format!("session {child_session_id} already has a turn running"),
            )
        })?;
    let decision = admit_planned(
        daemon,
        &mut config,
        &facts,
        None,
        plain_choice,
        &mut turn_policy,
    )
    .await?;
    let (policy_eval, policy_failure) = turn_policy;
    let permit = match decision {
        AdmissionDecision::Admitted(permit) => permit,
        AdmissionDecision::Duplicate { invocation_id } => {
            return Err(refusal(
                "launch_duplicate",
                format!("model invocation {invocation_id} already covers this launch"),
            ));
        }
    };
    reservation.tag(&permit);
    drop(spawns);

    let allocated = match daemon
        .sandboxes
        .allocate(
            &daemon.runtime,
            child_session_id,
            &spec.working_dir,
            spec.project.as_ref().and_then(|p| p.path.as_deref()),
        )
        .await
        .and_then(|allocated| require_harness_sandbox(spec.provider, allocated))
    {
        Ok(allocated) => allocated,
        Err(error) => {
            drop(registration);
            return Err(unstart(daemon, permit, &reservation, error).await);
        }
    };

    let row_dir = allocated.as_ref().map_or_else(
        || spec.working_dir.clone(),
        |sandbox| sandbox.origin.clone(),
    );
    let session = build_starting_session(
        &config,
        child_session_id,
        spec.provider,
        &row_dir,
        spec.project_id,
        spec.kind,
        None,
        0,
        allocated.as_ref().map(|sandbox| &sandbox.allocation),
        None,
        None,
    );
    let launch_working_dir = match spec.working_dir.to_str() {
        Some(dir) => dir.to_string(),
        None => {
            drop(registration);
            return Err(unstart(
                daemon,
                permit,
                &reservation,
                DaemonError::InvalidParam("working_dir is not UTF-8".into()),
            )
            .await);
        }
    };

    // #9646: Serialize `(recheck + insert + slot_guard.release)` under the per-parent async
    // #9646: cap mutex (never held across `Sandboxes::allocate`) so concurrent spawns never
    // #9646: transiently double-count a newly inserted SQLite row alongside its in-flight slot.
    let inserted = {
        let _cap_lock =
            crate::agent_lifecycle::ParentCapLockGuard::acquire(daemon, spec.caller_session_id)
                .await;
        match allocated {
            Some(sandbox) => {
                if let Err(error) = crate::agent_lifecycle::recheck_child_cap_before_insert(
                    daemon,
                    spec.caller_session_id,
                )
                .await
                {
                    drop(_cap_lock);
                    drop(registration);
                    return Err(unstart(daemon, permit, &reservation, error).await);
                }
                let res = daemon
                    .sandboxes
                    .insert_session(
                        &daemon.store,
                        &session,
                        sandbox,
                        permit.invocation_id(),
                        |conn| record_session_profile(conn, child_session_id, spec.session_profile),
                    )
                    .await;
                if res.is_ok() {
                    slot_guard.release();
                }
                res
            }
            None => {
                let store = daemon.store.lock().await;
                if let Err(error) = crate::agent_lifecycle::recheck_child_cap_holding_store(
                    daemon,
                    &store,
                    spec.caller_session_id,
                ) {
                    drop(store);
                    drop(_cap_lock);
                    drop(registration);
                    return Err(unstart(daemon, permit, &reservation, error).await);
                }
                let res = insert_unsandboxed(
                    &store,
                    &session,
                    permit.invocation_id(),
                    spec.session_profile,
                );
                if res.is_ok() {
                    slot_guard.release();
                }
                res
            }
        }
    };
    if let Err(error) = inserted {
        drop(registration);
        return Err(unstart(daemon, permit, &reservation, error).await);
    }

    let mut first_sequence = policy::record_policy_failure(daemon, policy_failure).await;

    // #9646, #9668: Atomically recheck caller's current `sessions.project_id` (guarding against
    // #9646, #9668: concurrent `UpdateSessionProject` during `Sandboxes::allocate` for both bound
    // #9646, #9668: and unbound spawns), record durable launch provenance with `(0, 0)` operator
    // #9646, #9668: pins via the shared transactional helper, optional reached `+issue` binding,
    // #9646, #9668: and `"state": "pending"` idempotency receipt in one IMMEDIATE tx.
    let provenance_recorded = {
        let store = daemon.store.lock().await;
        let caller_id = spec.caller_session_id;
        let expected_project_id = spec.project_id;
        let pending_receipt_key = spec.receipt_key.clone();
        let pending_receipt_json = json!({
            "state": "pending",
            "fingerprint": &spec.receipt_fingerprint,
            "child_session_id": child_session_id,
        })
        .to_string();
        tokio::task::block_in_place(|| -> Result<()> {
            use rusqlite::OptionalExtension;
            let tx = rusqlite::Transaction::new_unchecked(
                &store.conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            let caller_state: Option<(Option<String>, String)> = tx
                .query_row(
                    "SELECT project_id, status FROM sessions WHERE id = ?1",
                    rusqlite::params![caller_id.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((current_project_id_str, caller_status)) = caller_state else {
                return Err(crate::agent_reads::session_not_found());
            };
            if caller_status.eq_ignore_ascii_case("deleted") {
                return Err(crate::agent_reads::session_not_found());
            }
            let current_project_id = current_project_id_str
                .as_deref()
                .and_then(crate::agent_reads::parse_canonical_uuid);
            if current_project_id != expected_project_id {
                return Err(refusal(
                    "agent_spawn_project_changed",
                    "caller project changed during child launch",
                ));
            }
            let now_utc = chrono::Utc::now();
            let now = rsid_store::store::canonical_timestamp(now_utc);
            rsid_store::store::seed_memory::insert_session_launch_provenance_in_tx(
                &tx,
                child_session_id,
                &launch_working_dir,
                spec.project_id,
                false,
                false,
                now_utc,
            )?;
            if let (Some(pid), Some((issue_id, _))) = (spec.project_id, spec.bound_issue) {
                if crate::agent_issues::resolve_unarchived_issue_in_project(
                    &tx,
                    pid,
                    SeedIssueRef::Id(issue_id),
                )?
                .is_none()
                    || !crate::agent_issues::caller_reaches_issue(
                        &tx,
                        spec.caller_session_id,
                        pid,
                        issue_id,
                    )?
                {
                    return Err(refusal("issue_not_found", "issue not found"));
                }
                let binding_key = crate::agent_issues::issue_binding_key(child_session_id);
                tx.execute(
                    "INSERT INTO daemon_settings (key, value, updated_at) VALUES (?1, ?2, ?3) \
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                    rusqlite::params![binding_key, issue_id.to_string(), &now],
                )?;
            }
            tx.execute(
                "INSERT INTO daemon_settings (key, value, updated_at) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                rusqlite::params![pending_receipt_key, pending_receipt_json, &now],
            )?;
            tx.commit()?;
            Ok(())
        })
    };
    drop(registration);
    if let Err(error) = provenance_recorded {
        permit.release_dispatch_hold();
        let root = session.sandbox_root.clone();
        let stop = format!("launch_provenance_failed: {error}");
        let row = FailedRow::Settle(session, SessionStatus::Failed, stop, false);
        let failed = FailedStart(
            child_session_id,
            root,
            permit,
            row,
            true,
            Some(spec.receipt_key),
        );
        fail_start(daemon, failed, &reservation.slot, Ok(false)).await?;
        return Err(error);
    }

    if let Some(evaluated) = policy_eval.as_ref() {
        config.query = policy::compose_provider_query(child_session_id, &original_query, evaluated);
    }

    let mut res = Some(reservation);
    let mut minted_guards: Option<(
        crate::tokens::TurnTokenGuard,
        crate::tokens::RedactionVerifierGuard,
    )> = None;
    let started = match daemon
        .sandboxes
        .open(
            &daemon.store,
            &daemon.runtime,
            &session,
            SandboxCustodyTransitionV1::FreshLaunch,
        )
        .await
    {
        Ok(workspace) => {
            config.working_dir = Some(workspace.cwd);
            config.execution_scratch = workspace.scratch;
            say_unmet_pin(daemon, child_session_id, &config, &mut first_sequence).await;
            config.seed_agent_tools = true;
            match daemon.sandboxes.spawn_gate().await {
                Ok(g) => match daemon.tokens.mint(child_session_id, permit.invocation_id()) {
                    Ok((bearer, token_guard, redaction_guard)) => {
                        config.rsi_session_token = Some(bearer);
                        let started = spawn_checked(
                            daemon,
                            g,
                            spec.provider,
                            &config,
                            &permit,
                            &mut res,
                            None,
                            &token_guard,
                        )
                        .await;
                        minted_guards = Some((token_guard, redaction_guard));
                        started
                    }
                    Err(error) => {
                        drop(g);
                        permit.release_dispatch_hold();
                        Err(error.into())
                    }
                },
                Err(error) => {
                    permit.release_dispatch_hold();
                    Err(error.into())
                }
            }
        }
        Err(error) => {
            permit.release_dispatch_hold();
            Err(error.into())
        }
    };
    match started {
        Ok((spawned, events, _)) => {
            let (token_guard, redaction_guard) =
                minted_guards.expect("session token minted before spawn");
            let reservation = res.expect("unquarantined launch holds reservation");
            let process = ProviderProcess::from(spawned);
            let kill_guard = process.terminate_on_drop();
            let token_guard = token_guard;
            // #9646: Atomically record `seed_child_provider_started:<child_session_id> = "1"`
            // #9646: and promote `seed_agent_spawn:<caller_id>:<key_hash>` to `"state": "started"`
            // #9646: in one IMMEDIATE tx BEFORE `start_monitor` can observe a fast silent exit;
            // #9646: even if this write fails, durable `"state": "pending"` prevents duplicates.
            let started_marker_key =
                crate::agent_lifecycle::child_provider_started_key(child_session_id);
            let receipt_key = spec.receipt_key;
            let receipt_json = json!({
                "state": "started",
                "fingerprint": spec.receipt_fingerprint,
                "child_session_id": child_session_id,
            })
            .to_string();
            if let Err(error) = daemon
                .write(move |store| {
                    let tx = rusqlite::Transaction::new_unchecked(
                        &store.conn,
                        rusqlite::TransactionBehavior::Immediate,
                    )?;
                    let now = rsid_store::store::canonical_timestamp(chrono::Utc::now());
                    tx.execute(
                        "INSERT INTO daemon_settings (key, value, updated_at) VALUES (?1, '1', ?2) \
                         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                        rusqlite::params![started_marker_key, &now],
                    )?;
                    tx.execute(
                        "INSERT INTO daemon_settings (key, value, updated_at) VALUES (?1, ?2, ?3) \
                         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                        rusqlite::params![receipt_key, receipt_json, &now],
                    )?;
                    tx.commit()?;
                    Ok(())
                })
                .await
            {
                tracing::error!(
                    %child_session_id,
                    %error,
                    "could not promote durable AgentSpawnChild receipt after provider start"
                );
            }
            if let Err(error) = daemon.persistence.mark_running(child_session_id).await {
                tracing::warn!(%child_session_id, %error, "could not mark the child session running");
            }
            start_monitor(
                daemon,
                Turn {
                    session,
                    permit,
                    token_guard,
                    redaction_guard,
                    kill_guard,
                    process,
                    events,
                    sequence: first_sequence,
                    prior_turn_number: 0,
                    prior_meaningful_output: false,
                    prior_cost_usd: None,
                    prior_num_turns: None,
                    prior_duration_ms: None,
                    prior_work_time_ms: None,
                    expected_native_session_id: None,
                    queued_message_id: None,
                    is_answer_turn: false,
                },
                cancel,
                reservation,
            );
            Ok(child_session_id)
        }
        Err(f) => {
            let redaction_guard = minted_guards.map(|(token_guard, redaction_guard)| {
                token_guard.revoke();
                redaction_guard
            });
            let root = session.sandbox_root.clone();
            let stop = format!("provider_spawn_failed: {}", f.error);
            let row = FailedRow::Settle(session, SessionStatus::Failed, stop, f.spawned);
            // #9646: Clear pre-provider `"pending"` receipt when `spawned == false` inside `fail_start`.
            let clear_receipt = (!f.spawned).then_some(spec.receipt_key);
            let failed = FailedStart(child_session_id, root, permit, row, true, clear_receipt);
            if let Some(rx) = f.quarantined {
                spawn_quarantine(daemon, rx, failed, f.error.to_string(), redaction_guard);
                return Err(f.error);
            }
            let res = res.expect("child launch reservation");
            let result = fail_start(daemon, failed, &res.slot, Ok(f.possible_start)).await;
            let _ = daemon.persistence.barrier().await;
            if let Some(guard) = redaction_guard {
                guard.untrack();
            }
            result?;
            Err(f.error)
        }
    }
}

pub(crate) struct Resume {
    pub(crate) reservation: TurnReservation,
    cancel: CancellationToken,
    pub(crate) session: Session,
    pub(crate) session_profile: SessionProfileId,
    prior_meaningful_output: bool,
    prior_turn_number: i32,
    prior_invocation_id: Option<Uuid>,
    pub(crate) pause: OperatorPause,
}

pub(crate) fn resumable(status: SessionStatus) -> bool {
    matches!(
        status,
        SessionStatus::Completed | SessionStatus::Interrupted | SessionStatus::Failed
    )
}

/// Both callers hold G until they publish the validated slot or drop it.
/// No history, binding or pause read from before reservation is authoritative.
pub(crate) async fn reserve_resume(daemon: &Arc<Daemon>, session_id: Uuid) -> Result<Resume> {
    if daemon.shutdown.is_cancelled() {
        return Err(refusal("daemon_stopping", "this daemon is stopping"));
    }
    let cancel = daemon.shutdown.child_token();
    let reservation =
        Turns::reserve_inner(daemon, session_id, cancel.clone(), true).ok_or_else(|| {
            refusal(
                "session_turn_active",
                format!("session {session_id} already has a turn running"),
            )
        })?;
    daemon.persistence.barrier().await?;
    let (session, summary, prior_invocation_id, pause, session_profile) = daemon
        .read(move |store| {
            let session = store
                .get_session(session_id)?
                .ok_or(DaemonError::SessionNotFound(session_id))?;
            let summary = store.session_resume_summary(session_id)?;
            let prior_invocation = store.session_model_invocation_id(session_id)?;
            let pause = store.get_operator_pause(session_id)?;
            let session_profile = read_session_profile(&store.conn, session_id, session.provider)?;
            Ok((session, summary, prior_invocation, pause, session_profile))
        })
        .await?;
    // Preserve the status-specific refusals (including a still-running
    // scope at restart). Even a settled row can have cleanup pending.
    if (resumable(session.status) || session.status == SessionStatus::WaitingApproval)
        && let Some(pending) = lock(&daemon.startup_preserved).get(&session_id)
    {
        return Err(refusal(
            "startup_recovery_preserved",
            pending.reason.clone(),
        ));
    }
    Ok(Resume {
        reservation,
        cancel,
        session,
        session_profile,
        prior_meaningful_output: summary.1,
        prior_turn_number: summary.2,
        prior_invocation_id,
        pause,
    })
}

async fn check_key(d: &Arc<Daemon>, sid: Uuid, k: Option<&str>, fp: Option<&str>) -> Result<()> {
    let (Some(k), Some(fp)) = (k, fp) else {
        return Ok(());
    };
    let claim = (sid, k.to_string());
    if let Some((ex, orig)) = lock(&d.turns.continue_keys).get(&claim).cloned() {
        return Err(if ex == fp {
            replay_err(orig)
        } else {
            refusal("continue_idempotency_key_conflict", "reused")
        });
    }
    if let Some(orig) = check_durable_continue_key(d, sid, k, fp).await? {
        lock(&d.turns.continue_keys).insert(claim, (fp.into(), orig));
        return Err(replay_err(orig));
    }
    Ok(())
}

/// `ContinueSession` -> the client reads no body (client.rs:2365).
///
/// A second turn in the same session: the provider resumes its own session
/// (`resume_session_id`), the follow-up is stored as a user message after the
/// first turn's events, and the new turn's events follow it. Only a settled
/// session is continued; a running session refuses `session_turn_active` (the
/// terminal sends `QueueOperatorMessage` for that). A keyed send is admitted
/// once across daemon restarts (#9522 outcome 7).
pub async fn continue_session(daemon: &Arc<Daemon>, params: &Value) -> Result<Value> {
    let params: ContinueSessionParams = serde_json::from_value(params.clone()).map_err(invalid)?;
    if let Some(key) = params.idempotency_key.as_deref()
        && (key.is_empty() || key.len() > 128 || key.contains('\0'))
    {
        return Err(DaemonError::InvalidParam(
            "invalid continue idempotency key".into(),
        ));
    }
    let session_id = params.session_id;
    let fingerprint = params
        .idempotency_key
        .as_deref()
        .map(|_| continue_query_fingerprint(session_id, &params.query));

    // #5801 / #9522 outcome 7: check both in-memory in-flight keys and durable
    // keys persisted in `daemon_settings` BEFORE inspecting live turn status so
    // a retry after a lost reply or daemon restart is acknowledged once (and a
    // key reused with a different prompt is refused).
    let (k, fp) = (params.idempotency_key.as_deref(), fingerprint.as_deref());
    check_key(daemon, session_id, k, fp).await?;

    let spawns = daemon.sandboxes.hold_spawns().await;
    check_key(daemon, session_id, k, fp).await?;
    let resume = reserve_resume(daemon, session_id).await?;
    let session = &resume.session;
    match session.status {
        status if resumable(status) => {}
        SessionStatus::Archived => {
            return Err(DaemonError::ContinuationTargetArchived(session_id));
        }
        other => {
            return Err(refusal(
                "session_turn_active",
                format!(
                    "session {session_id} is {other:?}; only a settled session is continued (use QueueOperatorMessage to queue a message for the next turn)"
                ),
            ));
        }
    }
    let provider = session.provider;
    require_served_provider(provider)?;
    let Some(native_session) = session.claude_session_id.clone() else {
        return Err(refusal(
            "continue_without_provider_session",
            format!(
                "session {session_id} recorded no provider session to resume (its first turn never reached the provider's start)"
            ),
        ));
    };
    refuse_old_harness_directory(&session.working_dir)?;
    resume.reservation.validated();
    drop(spawns);

    start_continued_turn(
        daemon,
        resume,
        native_session,
        ContinueInput::Operator {
            query: params.query,
            idempotency_key: params.idempotency_key,
            fingerprint,
        },
    )
    .await
    .map_err(ContinueStartError::into_daemon_error)
    .map(|_| Value::Null)
}

pub(crate) async fn start_answer_turn(
    d: &Arc<Daemon>,
    resume: Resume,
    native: String,
    input: ContinueInput,
) -> Result<(Uuid, bool)> {
    let parse_id = |data: &Value| {
        data["invocation_id"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| DaemonError::Store("missing invocation_id".into()))
    };
    match start_continued_turn(d, resume, native, input).await {
        Ok(inv) => Ok((inv, false)),
        Err(ContinueStartError::PostSpawn(DaemonError::StructuredRpc { data, .. }))
            if data["code"] == "turn_attempt_uncertain" =>
        {
            Ok((parse_id(&data)?, false))
        }
        Err(ContinueStartError::PreSpawn(DaemonError::StructuredRpc { data, .. }))
            if data["code"] == "turn_attempt_uncertain" && data["replayed"] == true =>
        {
            Ok((parse_id(&data)?, true))
        }
        Err(err) => Err(err.into_daemon_error()),
    }
}

/// Fields extracted from a claimed `operator_messages` row so `launch` can
/// start a continued turn without requiring `OperatorMessage` to be exported
/// from `rsid_store::store`.
pub(crate) struct ClaimedOperatorMessage {
    pub id: Uuid,
    pub session_id: Uuid,
    pub delivered_content: String,
}

/// #9522 W3: typed outcome of attempting to start a continued turn for a
/// claimed queued operator message, separating pre-spawn refusals (no provider
/// ever started -> return to `queued`), permanent inability (retire
/// `undeliverable`), and post-spawn uncertainty (`uncertain`).
pub(crate) enum QueuedMessageDispatchOutcome {
    Started,
    PermanentUndeliverable(String),
    PreSpawnDeferred(String),
    PostSpawnUncertain(String),
}

fn short_hold_reason(error: &DaemonError) -> String {
    match error {
        DaemonError::StructuredRpc { data, message, .. } => data
            .get("code")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| message.chars().take(200).collect()),
        other => other.to_string().chars().take(200).collect(),
    }
}

enum ContinueStartError {
    PreSpawn(DaemonError),
    PostSpawn(DaemonError),
}

impl ContinueStartError {
    fn into_daemon_error(self) -> DaemonError {
        match self {
            Self::PreSpawn(e) | Self::PostSpawn(e) => e,
        }
    }
}

/// #9522 outcome 1 & W3: start a continued turn for a claimed queued operator
/// message. Shares the exact same launch, post-spawn safety, and monitor
/// machinery as `ContinueSession`.
pub(crate) async fn start_queued_operator_message_turn(
    daemon: &Arc<Daemon>,
    message: ClaimedOperatorMessage,
) -> QueuedMessageDispatchOutcome {
    let session_id = message.session_id;
    let message_id = message.id;
    let spawns = daemon.sandboxes.hold_spawns().await;
    let resume = match reserve_resume(daemon, session_id).await {
        Ok(loaded) => loaded,
        Err(DaemonError::SessionNotFound(_)) => {
            return QueuedMessageDispatchOutcome::PermanentUndeliverable(
                "target_session_not_found".to_string(),
            );
        }
        Err(error) => {
            let reason = short_hold_reason(&error);
            let _ = daemon
                .write(move |store| {
                    crate::agent_wakes::withdraw_or_requeue_pre_spawn(
                        store,
                        message_id,
                        Some(&reason),
                        false,
                    )
                })
                .await;
            return QueuedMessageDispatchOutcome::PreSpawnDeferred(short_hold_reason(&error));
        }
    };
    let session = &resume.session;
    match session.status {
        status if resumable(status) => {}
        SessionStatus::Archived | SessionStatus::Deleted => {
            return QueuedMessageDispatchOutcome::PermanentUndeliverable(
                "target_session_ended_no_successor".to_string(),
            );
        }
        other => {
            let _ = daemon
                .write(move |store| {
                    crate::agent_wakes::withdraw_or_requeue_pre_spawn(
                        store, message_id, None, false,
                    )
                })
                .await;
            return QueuedMessageDispatchOutcome::PreSpawnDeferred(format!(
                "session_turn_active:{other:?}"
            ));
        }
    }
    if resume.pause != OperatorPause::None {
        let _ = daemon
            .write(move |store| {
                crate::agent_wakes::withdraw_or_requeue_pre_spawn(store, message_id, None, false)
            })
            .await;
        return QueuedMessageDispatchOutcome::PreSpawnDeferred("operator_paused".to_string());
    }
    if require_served_provider(session.provider).is_err() {
        return QueuedMessageDispatchOutcome::PermanentUndeliverable(
            "provider_not_supported".to_string(),
        );
    }
    let Some(native_session) = session.claude_session_id.clone() else {
        return QueuedMessageDispatchOutcome::PermanentUndeliverable(
            "continue_without_provider_session".to_string(),
        );
    };
    if let Err(error) = refuse_old_harness_directory(&session.working_dir) {
        return QueuedMessageDispatchOutcome::PermanentUndeliverable(short_hold_reason(&error));
    }
    resume.reservation.validated();
    drop(spawns);
    match start_continued_turn(
        daemon,
        resume,
        native_session,
        ContinueInput::QueuedOperatorMessage(message),
    )
    .await
    {
        Ok(_) => QueuedMessageDispatchOutcome::Started,
        Err(ContinueStartError::PreSpawn(error)) => {
            QueuedMessageDispatchOutcome::PreSpawnDeferred(short_hold_reason(&error))
        }
        Err(ContinueStartError::PostSpawn(error)) => {
            QueuedMessageDispatchOutcome::PostSpawnUncertain(error.to_string())
        }
    }
}

// #9646: Start one continued turn on a controlled child via `AgentContinueChild`
// #9646: without ever clearing or overriding `OperatorPause`.
pub(crate) async fn start_agent_continued_turn(
    daemon: &Arc<Daemon>,
    resume: Resume,
    native_session: String,
    query: String,
) -> Result<Uuid> {
    start_continued_turn(
        daemon,
        resume,
        native_session,
        ContinueInput::AgentChild { query },
    )
    .await
    .map_err(ContinueStartError::into_daemon_error)
}

pub(crate) enum ContinueInput {
    Operator {
        query: String,
        idempotency_key: Option<String>,
        fingerprint: Option<String>,
    },
    QueuedOperatorMessage(ClaimedOperatorMessage),
    Answer {
        target: AnswerTarget,
        encoded: String,
        fp: String,
    },
    // #9646: Agent child continuation (`AgentContinueChild`) preserving `OperatorPause`.
    AgentChild {
        query: String,
    },
}

fn post_err(op: bool, inv: Uuid, err: DaemonError, c: Result<()>) -> ContinueStartError {
    if !op {
        return ContinueStartError::PostSpawn(c.err().unwrap_or(err));
    }
    let d = c
        .err()
        .map_or_else(|| err.to_string(), |e| format!("{err}; {e}"));
    ContinueStartError::PostSpawn(uncertain(inv, false, d))
}
async fn fail_op_spawn(
    d: &Arc<Daemon>,
    s: Session,
    p: AdmissionPermit,
    res: Option<Res>,
    fm: (SpawnFailure, Option<Uuid>),
    redaction_guard: Option<crate::tokens::RedactionVerifierGuard>,
    cancelled: bool,
) -> ContinueStartError {
    let (f, msg) = fm;
    let (sid, inv, op) = (s.id, p.invocation_id(), msg.is_none());
    let root = s.sandbox_root.clone();
    if f.tx_state == Some(true) {
        unc(d, msg).await;
        if let Some(guard) = redaction_guard {
            guard.untrack();
        }
        return if op {
            ContinueStartError::PreSpawn(uncertain(inv, false, f.error.to_string()))
        } else {
            ContinueStartError::PostSpawn(f.error)
        };
    }
    let committed = f.tx_state == Some(false);
    if let Some(mid) = msg {
        if committed {
            unc(d, Some(mid)).await;
        } else {
            let r = short_hold_reason(&f.error);
            let _ = d
                .write(move |db| {
                    crate::agent_wakes::withdraw_or_requeue_pre_spawn(db, mid, Some(&r), cancelled)
                })
                .await;
        }
    }
    let stop = format!("turn_cut_off: {}", f.error);
    let row = if committed {
        FailedRow::Settle(s, SessionStatus::Interrupted, stop, true)
    } else {
        FailedRow::Keep(false)
    };
    let failed = FailedStart(sid, root, p, row, false, None);
    if let Some(rx) = f.quarantined {
        spawn_quarantine(d, rx, failed, f.error.to_string(), redaction_guard);
        return if committed || !op {
            post_err(op, inv, f.error, Ok(()))
        } else {
            ContinueStartError::PreSpawn(uncertain(inv, false, f.error.to_string()))
        };
    }
    let c = fail_start(d, failed, &res.expect("s").slot, Ok(f.possible_start)).await;
    let _ = d.persistence.barrier().await;
    if let Some(guard) = redaction_guard {
        guard.untrack();
    }
    if committed {
        post_err(op, inv, f.error, c)
    } else {
        ContinueStartError::PreSpawn(c.err().unwrap_or(f.error))
    }
}

async fn start_continued_turn(
    daemon: &Arc<Daemon>,
    resume: Resume,
    native_session: String,
    input: ContinueInput,
) -> std::result::Result<Uuid, ContinueStartError> {
    let Resume {
        reservation,
        cancel,
        mut session,
        session_profile,
        prior_meaningful_output,
        prior_turn_number,
        prior_invocation_id,
        ..
    } = resume;
    let session_id = session.id;
    let provider = session.provider;
    let expected_native_session_id = Some(native_session.clone());
    let purpose = ModelInvocationPurpose::SessionContinueResume;
    let is_answer_turn = matches!(input, ContinueInput::Answer { .. });
    // #9646: Track agent child continuations so `run_continue_tx` never clears `OperatorPause`.
    let is_agent_continue = matches!(input, ContinueInput::AgentChild { .. });
    let mut answer_target = None;
    let (provider_prompt, dedup_suffix, op_key_for_durable, queued_message_id) = match input {
        ContinueInput::Operator {
            query,
            idempotency_key,
            fingerprint,
        } => {
            let suffix = idempotency_key
                .as_deref()
                .map_or_else(|| Uuid::new_v4().to_string(), str::to_string);
            let durable = idempotency_key.zip(fingerprint);
            (query, suffix, durable, None)
        }
        ContinueInput::QueuedOperatorMessage(message) => (
            message.delivered_content,
            format!("opmsg:{}", message.id),
            None,
            Some(message.id),
        ),
        ContinueInput::Answer {
            target,
            encoded,
            fp,
        } => {
            let k = format!("answer:{}", target.publication_id);
            answer_target = Some(target);
            (encoded, k.clone(), Some((k, fp)), None)
        }
        ContinueInput::AgentChild { query } => (query, Uuid::new_v4().to_string(), None, None),
    };
    let dedup_key = match &answer_target {
        Some(a) => format!("{purpose}:answer:{session_id}:{}", a.publication_id),
        None => format!("{purpose}:{session_id}:{dedup_suffix}"),
    };

    // #9521: a sandboxed session continues in its own sandbox, authenticated
    // again against its custody root, with its execution scratch; a session
    // without one continues in its directory (and under `enforce` the fence
    // refuses it, as it refuses its launch).
    let workspace = match daemon
        .sandboxes
        .open(
            &daemon.store,
            &daemon.runtime,
            &session,
            SandboxCustodyTransitionV1::Continue,
        )
        .await
    {
        Ok(workspace) => workspace,
        Err(error) => {
            if let Some(message_id) = queued_message_id {
                let reason = short_hold_reason(&error);
                let cancelled = cancel.is_cancelled();
                let _ = daemon
                    .write(move |store| {
                        crate::agent_wakes::withdraw_or_requeue_pre_spawn(
                            store,
                            message_id,
                            Some(&reason),
                            cancelled,
                        )
                    })
                    .await;
            }
            return Err(ContinueStartError::PreSpawn(error));
        }
    };
    let mut config = LaunchConfig {
        working_dir: Some(workspace.cwd),
        execution_scratch: workspace.scratch,
        provider: Some(provider),
        model: session.model.clone(),
        effort: session.effort.clone(),
        resume_session_id: Some(native_session),
        project_id: session.project_id,
        // #9646: Preserve `parent_id` on resumed LaunchConfig so launch dispatch classifies child turns accurately.
        parent_id: session.parent_id,
        rsi_session_id: Some(session_id),
        rsi_socket: Some(daemon.listen_path.clone()),
        model_invocation_purpose: purpose,
        model_invocation_dedup_key: Some(dedup_key),
        inject_harness_preamble: false,
        session_profile,
        ..LaunchConfig::for_query(provider_prompt.clone())
    };
    // #9603, #9668: Evaluate constrained turn policy on continue/queued turns before admission
    // #9603, #9668: and spawn. Pin provenance is resolved inside `evaluate_turn_policy` strictly
    // #9603, #9668: after `prepare_turn_policy` returns `Some(_)` so disabled policy does zero store reads.
    let turn_number = u32::try_from(prior_turn_number)
        .unwrap_or(0)
        .saturating_add(1)
        .max(2);
    let judged = policy::evaluate_turn_policy(
        daemon,
        policy::TurnPolicyInput {
            session_id,
            fallback_project_id: session.project_id,
            use_immutable_provenance_for_snapshot: true,
            launch_working_dir: None,
            turn_number,
            is_resume: true,
            provider,
            requested_model: config.model.clone(),
            requested_effort: config.effort.clone(),
            pin_source: policy::TurnPolicyPinSource::DurableOrLegacyFallback,
            query: &provider_prompt,
        },
    )
    .await;
    let mut turn_policy = match judged {
        Ok(turn_policy) => turn_policy,
        Err(error) => {
            if let Some(message_id) = queued_message_id {
                let reason = short_hold_reason(&error);
                let cancelled = cancel.is_cancelled();
                let _ = daemon
                    .write(move |store| {
                        crate::agent_wakes::withdraw_or_requeue_pre_spawn(
                            store,
                            message_id,
                            Some(&reason),
                            cancelled,
                        )
                    })
                    .await;
            }
            return Err(ContinueStartError::PreSpawn(error));
        }
    };
    let plain_choice = turn_policy.0.as_mut().and_then(|evaluated| {
        policy::apply_plan_model_and_effort(provider, &mut config, evaluated)
    });
    if let Err(error) = ensure_worker_slice(daemon).await {
        if let Some(message_id) = queued_message_id {
            let reason = short_hold_reason(&error);
            let cancelled = cancel.is_cancelled();
            let _ = daemon
                .write(move |store| {
                    crate::agent_wakes::withdraw_or_requeue_pre_spawn(
                        store,
                        message_id,
                        Some(&reason),
                        cancelled,
                    )
                })
                .await;
        }
        return Err(ContinueStartError::PreSpawn(error));
    }
    let trigger = if is_answer_turn {
        "answer_question"
    } else if is_agent_continue {
        "agent_continue_child"
    } else {
        "continue_session"
    };
    let facts = LaunchAdmissionFacts {
        session_id,
        provider,
        resolved_project_id: session.project_id,
        trigger,
        parent_invocation_id: None,
        retry_of_invocation_id: None,
    };
    // Open and slice setup finished outside G. Refuse the fence floor
    // before admission or any durable key / effect_possible write.
    let admission = async {
        let gate = daemon.sandboxes.spawn_gate().await?;
        let enforce = rsid_providers::worker_isolation::status().mode
            == rsi_common::worker_fs_isolation::WorkerFsIsolationMode::Enforce;
        if config.execution_scratch.is_none() && enforce {
            return Err(refusal("worker_fs_isolation_unsupported", "no scratch"));
        }
        if cancel.is_cancelled() {
            return Err(refusal("model_invocation_cancelled", "interrupted"));
        }
        let decision = admit_planned(
            daemon,
            &mut config,
            &facts,
            Some(&session),
            plain_choice,
            &mut turn_policy,
        )
        .await?;
        Ok((gate, decision))
    };
    let (gate, decision) = match admission.await {
        Ok(admitted) => admitted,
        Err(error) => {
            if let Some(message_id) = queued_message_id {
                let reason = short_hold_reason(&error);
                let cancelled = cancel.is_cancelled();
                let _ = daemon
                    .write(move |store| {
                        crate::agent_wakes::withdraw_or_requeue_pre_spawn(
                            store,
                            message_id,
                            Some(&reason),
                            cancelled,
                        )
                    })
                    .await;
            }
            return Err(ContinueStartError::PreSpawn(error));
        }
    };
    if let Some(evaluated) = turn_policy.0.as_ref() {
        config.query = policy::compose_provider_query(session_id, &provider_prompt, evaluated);
    }
    let permit = match decision {
        AdmissionDecision::Admitted(permit) => permit,
        AdmissionDecision::Duplicate { invocation_id } => {
            if let Some(message_id) = queued_message_id {
                drop(gate);
                unc(daemon, Some(message_id)).await;
                drop(reservation);
                return Err(ContinueStartError::PostSpawn(refusal(
                    "operator_message_duplicate",
                    format!("duplicate {invocation_id}"),
                )));
            }
            drop((gate, reservation));
            if let (Some(ans), Some((_, fp))) = (&answer_target, &op_key_for_durable) {
                if let Some(orig) =
                    crate::questions::check_answer_key(daemon, session_id, ans.publication_id, fp)
                        .await
                        .map_err(ContinueStartError::PreSpawn)?
                {
                    return Err(ContinueStartError::PreSpawn(replay_err(orig)));
                }
            } else if let Some((k, fp)) = &op_key_for_durable {
                check_key(daemon, session_id, Some(k), Some(fp))
                    .await
                    .map_err(ContinueStartError::PreSpawn)?;
            }
            let e = refusal("continue_duplicate", format!("duplicate {invocation_id}"));
            return Err(ContinueStartError::PreSpawn(e));
        }
    };

    reservation.tag(&permit);
    // #9635: Mint a fresh replacement token and enable Seed MCP wiring before spawn.
    config.seed_agent_tools = true;
    let (token_guard, redaction_guard) =
        match daemon.tokens.mint(session_id, permit.invocation_id()) {
            Ok((bearer, token_guard, redaction_guard)) => {
                config.rsi_session_token = Some(bearer);
                (token_guard, redaction_guard)
            }
            Err(error) => {
                drop(gate);
                permit.release_dispatch_hold();
                let err = fail_op_spawn(
                    daemon,
                    session,
                    permit,
                    Some(reservation),
                    (SpawnFailure::from(error), queued_message_id),
                    None,
                    cancel.is_cancelled(),
                )
                .await;
                return Err(err);
            }
        };
    let tx = ContinueAttempt {
        ids: (session_id, permit.invocation_id(), prior_invocation_id),
        expected: (session.model.clone(), session.effort.clone()),
        target: (config.model.clone(), config.effort.clone()),
        query: provider_prompt,
        key: op_key_for_durable,
        message_id: queued_message_id,
        answer: answer_target,
    };
    (session.model, session.effort) = (config.model.clone(), config.effort.clone());
    (session.stop_reason, session.terminal_reason) = (None, None);
    let mut res = Some(reservation);
    let (spawned, stream, committed_seq) = match spawn_checked(
        daemon,
        gate,
        provider,
        &config,
        &permit,
        &mut res,
        Some((tx, is_agent_continue)),
        &token_guard,
    )
    .await
    {
        Ok(spawned) => spawned,
        Err(f) => {
            // #9635: Revoke minted token immediately on spawn failure.
            token_guard.revoke();
            let err = fail_op_spawn(
                daemon,
                session,
                permit,
                res,
                (f, queued_message_id),
                Some(redaction_guard),
                cancel.is_cancelled(),
            )
            .await;
            return Err(err);
        }
    };
    let reservation = res.expect("unquarantined continue holds reservation");

    // #9522 (review warnings 1 and 3): wrap the spawned provider in
    // `ProviderProcess` and arm an RAII kill guard BEFORE any post-spawn
    // store/persistence call. On any error we kill the provider explicitly,
    // restore the session row, and close the invocation; on a task abort the
    // guard drops before `process` and stops the cohort synchronously.
    let mut process = ProviderProcess::from(spawned);
    let mut kill_guard = process.terminate_on_drop();
    // #9635: Rebind `token_guard` after `kill_guard` so reverse local drop order revokes
    // #9635: the token before `kill_guard` signals the child on abort across `post_spawn`.
    let token_guard = token_guard;
    let invocation_id = permit.invocation_id();
    let is_operator = queued_message_id.is_none();

    let post_spawn: Result<i32> = async {
        let s = session_id;
        let ok = daemon
            .read(move |db| db.mark_session_running_unless_ended(s))
            .await?;
        ok.then(|| committed_seq.expect("T"))
            .ok_or_else(|| DaemonError::Store("ended before Running".into()))
    }
    .await;

    let sequence = match post_spawn {
        Ok(sequence) => sequence,
        Err(error) => {
            // #9635: Revoke minted token before stopping the spawned provider.
            token_guard.revoke();
            tracing::error!(
                %session_id,
                %invocation_id,
                %error,
                "post-spawn continuation persistence failed; stopping spawned provider"
            );
            unc(daemon, queued_message_id).await;
            let root = session.sandbox_root.clone();
            let stop = format!("turn_cut_off: {error}");
            let row = FailedRow::Settle(session, SessionStatus::Interrupted, stop, true);
            let failed = FailedStart(session_id, root, permit, row, false, None);
            if !escalate_kill(&mut process, false).await.is_settled() {
                let (d, slot) = (Arc::clone(daemon), reservation.slot.clone());
                let (tx, rx) = oneshot::channel();
                reservation.attach(tokio::spawn(async move {
                    let _ = rx.await;
                    let mut process = process;
                    let mut kill_guard = kill_guard;
                    retain_dead(&mut process, &mut kill_guard, &slot).await;
                    let _ = fail_start(&d, failed, &slot, Ok(true)).await;
                    let _ = d.persistence.barrier().await;
                    redaction_guard.untrack();
                    d.notify_operator_messages();
                }));
                let _ = tx.send(());
                return Err(post_err(is_operator, invocation_id, error, Ok(())));
            }
            kill_guard.disarm();
            let c = fail_start(daemon, failed, &reservation.slot, Ok(true)).await;
            let _ = daemon.persistence.barrier().await;
            redaction_guard.untrack();
            return Err(post_err(is_operator, invocation_id, error, c));
        }
    };

    let (prior_cost_usd, prior_num_turns, prior_duration_ms, prior_work_time_ms) = (
        session.cost_usd,
        session.num_turns,
        session.duration_ms,
        session.work_time_ms,
    );
    session.status = SessionStatus::Running;
    session.pending_question = None;
    session.stop_reason = None;
    session.terminal_reason = None;
    start_monitor(
        daemon,
        Turn {
            session,
            permit,
            token_guard,
            redaction_guard,
            kill_guard,
            process,
            events: stream,
            sequence,
            prior_turn_number,
            prior_meaningful_output,
            prior_cost_usd,
            prior_num_turns,
            prior_duration_ms,
            prior_work_time_ms,
            expected_native_session_id,
            queued_message_id,
            is_answer_turn,
        },
        cancel,
        reservation,
    );
    Ok(invocation_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_requires_the_exact_session_directory() {
        let base = Path::new("/var/tmp/seed-sandboxes");
        let id = Uuid::new_v4();
        let root = base.join(id.to_string());
        for other in [
            base.join(Uuid::new_v4().to_string()),
            root.join("child"),
            root.join("..").join(id.to_string()),
        ] {
            assert!(checked_login_root(base, id, &other).is_err());
        }
    }
}
