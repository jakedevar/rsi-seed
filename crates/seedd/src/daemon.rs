//! #9520: what the daemon holds for its whole life, and its start-up.
//!
//! Start-up wires exactly this, in order: the refusal of own worker placement
//! (#9521), the home and its lock, daemon git configuration isolation (#9521),
//! the process ownership namespace, the store, the persisted settings, the
//! worker fence runtime and its new-install default, the sandbox base and the
//! custody settlement worker (#9521, `crate::sandbox`), the persistence worker
//! and the model-call settlement worker, start-up recovery (#9522), the
//! socket, and the queued operator-message dispatcher (#9522). Nothing that
//! deletes, prunes or reclaims workspaces is started here (the table in the
//! handoff of #9520 classes what the old daemon started and why it is absent).

use std::collections::{HashMap, HashSet};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rsi_common::identity;
use rsi_common::worker_fs_isolation::{FIELD as FENCE_FIELD, WorkerFsIsolationMode};
use rsid_core::error::DaemonError;
use rsid_core::store_lock::Mutex;
use rsid_store::bus::EventBus;
use rsid_store::config::{Config, RuntimeConfig};
use rsid_store::model_control::call_control::ModelCallSettlementWorker;
use rsid_store::store::Store;
use serde::Serialize;
use tokio::net::UnixListener;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::launch::Turns;
use crate::persistence::PersistenceHandle;

/// The commit this binary was built from (`build.rs`).
pub const BUILD_SHA: &str = env!("SEED_BUILD_SHA");

pub type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// One session left `Starting`/`Running` at start-up whose underlying scope or
/// process could not be proven owned by this home and cleared (#9522 W2).
/// Preserved fail-closed (never settled while unproven/foreign), reported in
/// start-up logs and `GetHealthStatus`, and re-checked on demand via
/// `InterruptSession` / `InterruptSessionNow` without restarting `seedd`.
#[derive(Debug, Clone, Serialize)]
pub struct PreservedStartupSession {
    pub session_id: Uuid,
    pub invocation_id: Option<Uuid>,
    pub reason: String,
}

pub struct Daemon {
    pub home: PathBuf,
    pub operator_key: crate::authority::OperatorKey,
    // #9635: Verifier-only in-memory registry for live peer-bound session tokens.
    pub tokens: Arc<crate::tokens::TokenRegistry>,
    // #9646: Per-parent active `AgentSpawnChild` slot reservations (`<= 8` direct-child cap).
    pub child_spawn_inflight: std::sync::Mutex<HashMap<Uuid, usize>>,
    // #9646: Per-`(caller, key_hash)` async mutexes serializing concurrent `AgentSpawnChild` calls.
    pub child_spawn_key_locks:
        std::sync::Mutex<HashMap<(Uuid, String), std::sync::Weak<tokio::sync::Mutex<()>>>>,
    // #9646: Per-parent async mutexes serializing slot reservation and `(recheck + insert + release)`
    // #9646: so concurrent spawns never transiently double-count a newly inserted row + in-flight slot.
    pub child_spawn_cap_locks:
        std::sync::Mutex<HashMap<Uuid, std::sync::Weak<tokio::sync::Mutex<()>>>>,
    /// The socket this daemon listens on (`identity` resolved it).
    pub listen_path: PathBuf,
    pub store: Arc<Mutex<Store>>,
    pub bus: Arc<EventBus>,
    /// A committed row could not be projected. Existing streams must resync.
    pub live_reset: tokio::sync::watch::Sender<()>,
    pub runtime: Arc<RuntimeConfig>,
    /// The one writer of session rows and events while turns run.
    pub persistence: PersistenceHandle,
    pub settlements: ModelCallSettlementWorker,
    /// #9521: the sandbox allocator, custody settlement and the record of
    /// which launches run without the fence.
    pub sandboxes: crate::sandbox::Sandboxes,
    /// The turns this daemon is running.
    pub turns: Turns,
    // #9664: S4a confined bounded jobs runner (`<= 2` concurrent processes, process-group kill).
    pub jobs: crate::agent_jobs::SeedJobs,
    /// #9522 W4: monotonic generation bumped after every `UpdateDaemonConfig`
    /// so live turns recalculate bounds immediately without a restart and the
    /// operator-message dispatcher clears transient refusal backoffs.
    pub config_watch: tokio::sync::watch::Sender<u64>,
    /// #9522 W2: sessions preserved fail-closed during start-up recovery.
    pub startup_preserved: std::sync::Mutex<HashMap<Uuid, PreservedStartupSession>>,
    // #9655: Boundary-claimed `effect_possible` message IDs whose immediate or turn-end
    // #9655: `uncertain` settlement failed in SQLite, retained past `TurnSlot` release so
    // #9655: `dispatch_operator_messages_once` and `claim_boundary_mail` retry them.
    pub deferred_uncertain_mail: std::sync::Mutex<HashSet<Uuid>>,
    // #9661: Rotating `(created_at, id)` keyset cursor for fair Seed wake scanning across
    // #9661: passes so held wakes can never starve later due wakes.
    pub wake_runner_cursor: std::sync::Mutex<Option<(String, String)>>,
    /// #9522 outcome 1: wakes the queued operator-message dispatcher.
    pub operator_messages_notify: Arc<tokio::sync::Notify>,
    pub started: Instant,
    pub started_at: chrono::DateTime<chrono::Utc>,
    /// Cancelled once, when a termination signal arrives.
    pub shutdown: CancellationToken,
    /// One `UpdateDaemonConfig` at a time: validate, persist, publish.
    pub config_update: tokio::sync::Mutex<()>,
    pub last_command_ms: AtomicU64,
    pub last_poll_payload_bytes: AtomicU64,
    pub last_poll_event_count: AtomicU64,
    /// Held for the life of the process: one daemon per home.
    _home_lock: std::fs::File,
}

/// #9516: the limits of the seed's worker slice: the kept default for this
/// host's memory, no swap, the kept default CPU weight.
#[cfg(target_os = "linux")]
pub fn worker_limits() -> Res<rsid_ops::process_scope::WorkerScopeLimits> {
    let (high, max) = rsi_common::worker_memory::default_limits_mib();
    Ok(rsid_ops::process_scope::WorkerScopeLimits::new(
        high, max, 0, 20,
    )?)
}

/// The home directory (owner only) and the lock that makes this process the
/// one daemon of that home. Whoever holds the lock may replace a socket file
/// an earlier daemon left behind.
fn claim_home(home: &Path) -> Res<std::fs::File> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(home)?;
    let lock_path = home.join(format!("{}.lock", identity::DAEMON_BINARY));
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&lock_path)?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(std::fs::TryLockError::WouldBlock) => Err(format!(
            "another {} already serves the home {}",
            identity::DAEMON_BINARY,
            home.display()
        )
        .into()),
        Err(std::fs::TryLockError::Error(error)) => {
            Err(format!("cannot lock {}: {error}", lock_path.display()).into())
        }
    }
}

/// The socket path is the one `identity` resolved and checked; here it must
/// also lie inside the home and must not be a symlink (whatever it points at:
/// a dangling link into an old home is not resolved by the identity check).
/// What stands at the socket path now: `Ok(true)` a socket file (an earlier
/// daemon of this home left it), `Ok(false)` nothing. Anything else refuses the
/// start. Read before the store is opened, so a refused path costs nothing.
fn inspect_socket_path(home: &Path, socket: &Path) -> Res<bool> {
    if !socket.starts_with(home) {
        return Err(format!(
            "the socket {} is not inside the seed home {}; this daemon listens only inside its home",
            socket.display(),
            home.display()
        )
        .into());
    }
    match std::fs::symlink_metadata(socket) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(format!(
                "the socket path {} is a symbolic link; refusing to bind or remove it",
                socket.display()
            )
            .into());
        }
        Ok(meta) if meta.file_type().is_socket() => Ok(true),
        Ok(_) => Err(format!(
            "{} exists and is not a socket; refusing to replace it",
            socket.display()
        )
        .into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("cannot inspect {}: {error}", socket.display()).into()),
    }
}

/// Bind the seed's socket, replacing only a socket file of this home.
fn bind_socket(home: &Path, socket: &Path) -> Res<UnixListener> {
    if inspect_socket_path(home, socket)? {
        // A socket file left by an earlier daemon of this home (we hold the
        // home's lock). #9517: no delete without asking the list.
        identity::check_not_old_harness(socket)?;
        std::fs::remove_file(socket)?;
    }
    let listener = UnixListener::bind(socket)?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Remove the socket this process bound (clean stop). The path was checked at
/// bind; the list is asked again because this is a delete (#9517).
pub fn remove_socket(socket: &Path) {
    if let Err(refusal) = identity::check_not_old_harness(socket) {
        tracing::error!(%refusal, "not removing the socket");
        return;
    }
    match std::fs::symlink_metadata(socket) {
        Ok(meta) if meta.file_type().is_socket() => {
            if let Err(error) = std::fs::remove_file(socket) {
                tracing::warn!(%error, socket = %socket.display(), "could not remove the socket");
            }
        }
        _ => {}
    }
}

/// #9084 by name, with one change the seed makes on purpose: a home that has
/// never stored `worker_fs_isolation` stores `enforce`, whether or not this
/// host can fence. The old daemon stored `off` where the host could not; the
/// seed runs beside the operator's live data, and an unfenced agent session
/// is held back only by a text scan of its commands (#9517), so running
/// unfenced is something the operator sets, never a default. A stored value
/// always wins.
fn resolve_fence_default(
    store: &Store,
    runtime: &RuntimeConfig,
) -> rsid_core::error::Result<Option<WorkerFsIsolationMode>> {
    if store.get_daemon_setting(FENCE_FIELD)?.is_some() {
        return Ok(None);
    }
    let mode = WorkerFsIsolationMode::Enforce;
    rsid_store::store::daemon_settings::persist_runtime_config_value(
        store,
        FENCE_FIELD,
        &serde_json::json!(mode.as_str()),
    )?;
    *runtime.worker_fs_isolation.write() = mode;
    Ok(Some(mode))
}

impl Daemon {
    /// Everything before start-up recovery and binding the socket. Any error
    /// here ends the process before it listens.
    fn start(bound: &identity::Bound, named: &std::path::Path) -> Res<Arc<Self>> {
        // Review 6d777bc2: inside its own worker slice the peer screen is off.
        crate::sandbox::refuse_own_worker_placement()?;
        let home_lock = claim_home(&bound.home)?;
        // Review ed09d636: before any git runs, the daemon's git is taken off
        // the user's and the system's configuration.
        crate::sandbox::isolate_daemon_git(&bound.home)?;
        inspect_socket_path(&bound.home, &bound.socket)?;
        // Before any external command can be spawned (kept rule): children
        // carry this daemon's ownership namespace, derived from its socket.
        identity::initialize_process_ownership_namespace(&bound.socket)?;

        let config = Config::from_env();
        let memory_excluded = rsi_common::harness_keys::disable_core_dumps()?;
        if !memory_excluded {
            tracing::warn!(
                "/proc is not writable: a core dump of this daemon could hold its memory, so it keeps no Harness key"
            );
        }
        rsid_providers::harness_loop::initialize(&bound.home, named, memory_excluded)?;
        let runtime = RuntimeConfig::from_config(&config);
        // #9591: open `seed.db` via the Seed-owned baseline schema entrypoint
        // so `seedd` skips the 238 legacy startup migrations and catalog validators.
        let store = Store::open_seed(&identity::database_path())?;
        let applied =
            rsid_store::store::daemon_settings::apply_persisted_runtime_config(&store, &runtime)?;
        // Outcome 5: every provider launch reads the fence mode from the
        // installed runtime; without this call a CLI launch is silently `off`.
        rsid_providers::worker_isolation::install_runtime(Arc::clone(&runtime));
        let fence_default = resolve_fence_default(&store, &runtime)?;
        crate::harness_keys::check_mode(&bound.home, runtime.worker_fs_isolation())?;
        tracing::info!(
            persisted_settings = applied,
            worker_fs_isolation = runtime.worker_fs_isolation().as_str(),
            stored_now = fence_default.is_some(),
            stall_detection_enabled = runtime.stall_detection_enabled.load(Ordering::Relaxed),
            stall_timeout_running_secs = runtime.stall_timeout_running_secs.load(Ordering::Relaxed),
            tool_in_flight_timeout_secs =
                runtime.tool_in_flight_timeout_secs.load(Ordering::Relaxed),
            turn_max_duration_secs = runtime.turn_max_duration_secs.load(Ordering::Relaxed),
            "settings applied"
        );

        let bus = Arc::new(EventBus::new(config.event_buffer_size.max(1)));
        // #9639: Route SQLite `BoardCommit` Issue board notifications onto `daemon.bus`.
        store.set_issue_board_notifier(Arc::clone(&bus));
        let (live_reset, _) = tokio::sync::watch::channel(());
        let store = Arc::new(crate::live::observe(
            store,
            Arc::clone(&bus),
            live_reset.clone(),
        )?);
        // #9521: the sandbox base is checked and made before the socket exists.
        let sandboxes = crate::sandbox::Sandboxes::start(&bound.home, Arc::clone(&store))?;
        let persistence = PersistenceHandle::new(Arc::clone(&store));
        let settlements = ModelCallSettlementWorker::new(Arc::clone(&store), Arc::clone(&bus))?;
        let (config_watch, _) = tokio::sync::watch::channel(0_u64);
        let daemon = Arc::new(Self {
            home: bound.home.clone(),
            operator_key: crate::authority::OperatorKey::rotate(&bound.home)?,
            tokens: Arc::new(crate::tokens::TokenRegistry::default()),
            child_spawn_inflight: std::sync::Mutex::new(HashMap::new()),
            child_spawn_key_locks: std::sync::Mutex::new(HashMap::new()),
            child_spawn_cap_locks: std::sync::Mutex::new(HashMap::new()),
            listen_path: bound.socket.clone(),
            store,
            bus,
            live_reset,
            runtime,
            persistence,
            settlements,
            sandboxes,
            turns: Turns::default(),
            jobs: crate::agent_jobs::SeedJobs::new(),
            config_watch,
            startup_preserved: std::sync::Mutex::new(HashMap::new()),
            deferred_uncertain_mail: std::sync::Mutex::new(HashSet::new()),
            wake_runner_cursor: std::sync::Mutex::new(None),
            operator_messages_notify: Arc::new(tokio::sync::Notify::new()),
            started: Instant::now(),
            started_at: chrono::Utc::now(),
            shutdown: CancellationToken::new(),
            config_update: tokio::sync::Mutex::new(()),
            last_command_ms: AtomicU64::new(0),
            last_poll_payload_bytes: AtomicU64::new(0),
            last_poll_event_count: AtomicU64::new(0),
            _home_lock: home_lock,
        });
        Ok(daemon)
    }

    /// Live stream idle bound (`None` when `stall_detection_enabled == false`
    /// or `stall_timeout_running_secs == 0`). Read after persisted settings are
    /// applied and updated live via `UpdateDaemonConfig` without restart (#9522 W4).
    pub fn turn_idle_timeout(&self) -> Option<Duration> {
        if !self.runtime.stall_detection_enabled.load(Ordering::Relaxed) {
            return None;
        }
        let secs = self
            .runtime
            .stall_timeout_running_secs
            .load(Ordering::Relaxed);
        (secs > 0).then(|| Duration::from_secs(secs))
    }

    /// Live optional silence bound while a tool call is in flight (`None` by
    /// default when `tool_in_flight_timeout_secs == 0`, keeping the idle bound
    /// suspended until the tool returns). Updated live via `UpdateDaemonConfig`
    /// without restart (#9522 review 2).
    pub fn turn_tool_in_flight_timeout(&self) -> Option<Duration> {
        let secs = self
            .runtime
            .tool_in_flight_timeout_secs
            .load(Ordering::Relaxed);
        (secs > 0).then(|| Duration::from_secs(secs))
    }

    /// Live optional whole-turn wall-clock bound (`None` by default when
    /// `turn_max_duration_secs == 0`). Updated live via `UpdateDaemonConfig`
    /// without restart (#9522 W4).
    pub fn turn_wall_timeout(&self) -> Option<Duration> {
        let secs = self.runtime.turn_max_duration_secs.load(Ordering::Relaxed);
        (secs > 0).then(|| Duration::from_secs(secs))
    }

    /// Wake live turns and the operator-message dispatcher after
    /// `UpdateDaemonConfig` publishes new values.
    pub fn notify_config_updated(&self) {
        self.config_watch
            .send_modify(|epoch| *epoch = epoch.wrapping_add(1));
        self.notify_operator_messages();
    }

    /// Snapshot of sessions preserved fail-closed during start-up recovery.
    pub fn preserved_startup_sessions(&self) -> Vec<PreservedStartupSession> {
        let guard = self
            .startup_preserved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut list: Vec<PreservedStartupSession> = guard.values().cloned().collect();
        list.sort_by_key(|entry| entry.session_id);
        list
    }

    /// One store read on a blocking thread, so a slow query never parks an
    /// executor thread that serves other connections.
    pub async fn read<T, F>(&self, read: F) -> rsid_core::error::Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Store) -> rsid_core::error::Result<T> + Send + 'static,
    {
        let store = Arc::clone(&self.store);
        tokio::task::spawn_blocking(move || {
            let guard = store.blocking_lock();
            read(&guard)
        })
        .await
        .map_err(|error| DaemonError::Process(format!("store read task: {error}")))?
    }

    /// One mutable store operation on a blocking thread.
    pub async fn write<T, F>(&self, write: F) -> rsid_core::error::Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Store) -> rsid_core::error::Result<T> + Send + 'static,
    {
        let store = Arc::clone(&self.store);
        tokio::task::spawn_blocking(move || {
            let mut guard = store.blocking_lock();
            write(&mut guard)
        })
        .await
        .map_err(|error| DaemonError::Process(format!("store write task: {error}")))?
    }

    pub fn notify_operator_messages(&self) {
        self.operator_messages_notify.notify_one();
    }

    pub fn note_command(&self, started: Instant) {
        let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_command_ms.store(elapsed, Ordering::Relaxed);
    }

    pub fn started_at_rfc3339(&self) -> String {
        self.started_at
            .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
    }
}

/// How often a live run's login copy is renewed, in seconds; 1 to 60.
const LOGIN_SWEEP_INTERVAL_ENV: &str = "SEED_LOGIN_SWEEP_INTERVAL_SECS";

fn login_sweep_interval() -> Res<Duration> {
    let limit = rsid_providers::worker_isolation::SWEEP_INTERVAL;
    let Some(value) = std::env::var_os(LOGIN_SWEEP_INTERVAL_ENV) else {
        return Ok(limit);
    };
    value
        .to_str()
        .and_then(|text| text.parse().ok())
        .filter(|secs| (1..=limit.as_secs()).contains(secs))
        .map(Duration::from_secs)
        .ok_or_else(|| {
            format!(
                "{LOGIN_SWEEP_INTERVAL_ENV} must be a number of seconds from 1 to {}",
                limit.as_secs()
            )
            .into()
        })
}

/// Start, run start-up recovery before binding the socket, serve until a
/// termination signal, stop cleanly.
pub async fn run(bound: &identity::Bound, named: &std::path::Path) -> Res<()> {
    let daemon = Daemon::start(bound, named)?;
    // #9522 W2: run start-up recovery BEFORE binding the socket. A hard
    // recovery error refuses to start with one clear line rather than serving
    // requests with wedged rows. Sessions whose scope is proven foreign or
    // could not be confirmed stopped are preserved fail-closed, named clearly
    // on stderr and in `GetHealthStatus`, and re-checked on demand via
    // `InterruptSession` / `InterruptSessionNow`.
    if let Err(error) = crate::recovery::recover_at_startup(&daemon).await {
        eprintln!("seedd start-up recovery failed; refusing to serve: {error}");
        return Err(error.into());
    }
    // hub #9750: a daemon that was killed removed none of its runs' login
    // copies. They all go, also where recovery could not confirm the old run
    // stopped: a copy left behind is the fault.
    rsid_providers::worker_isolation::remove_left_copies(daemon.sandboxes.base());
    let interval = login_sweep_interval()?;
    let listener = bind_socket(&bound.home, &bound.socket)?;
    let copies = tokio::spawn(rsid_providers::worker_isolation::run_live_copy_loop(
        interval,
    ));
    let preserved_count = daemon.preserved_startup_sessions().len();
    eprintln!(
        "seedd listening: socket={} pid={} worker_fs_isolation={} turn_idle_timeout_secs={} tool_in_flight_timeout_secs={} turn_wall_timeout_secs={} startup_preserved={}",
        daemon.listen_path.display(),
        std::process::id(),
        daemon.runtime.worker_fs_isolation().as_str(),
        daemon.turn_idle_timeout().map_or(0, |d| d.as_secs()),
        daemon
            .turn_tool_in_flight_timeout()
            .map_or(0, |d| d.as_secs()),
        daemon.turn_wall_timeout().map_or(0, |d| d.as_secs()),
        preserved_count,
    );
    let dispatcher = tokio::spawn(crate::lifecycle::run_operator_message_dispatcher(
        Arc::clone(&daemon),
    ));
    daemon.notify_operator_messages();
    let served = crate::server::serve(Arc::clone(&daemon), listener).await;
    // The stop: stop accepting new queued-message dispatches, stop every
    // provider this daemon started and settle its session, flush the last
    // writes to the database, then remove the socket.
    let _ = tokio::time::timeout(Duration::from_secs(5), dispatcher).await;
    let running = daemon.turns.count();
    daemon.turns.stop_all(&daemon.tokens).await;
    copies.abort();
    // #9664: Stop any running Seed job process groups cleanly before barrier/exit.
    daemon.jobs.stop_all().await;
    // #9521: every custody effect release already queued reaches the database.
    daemon.sandboxes.stop().await;
    if let Err(error) = daemon.persistence.barrier().await {
        tracing::error!(%error, "the last writes may not have reached the database");
    }
    remove_socket(&daemon.listen_path);
    eprintln!("seedd stopped: turns_stopped={running} socket removed");
    served
}
