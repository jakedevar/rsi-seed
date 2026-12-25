//! `AgentGetDaemonInfo` (#1045 slice 1): a read-only, secret-free description of
//! the running hub daemon, so a manager can decide whether a deploy is needed
//! without `pgrep`, `readlink` or `sha256sum` shell hacks.
//!
//! Nothing here can carry an environment value or a credential: every field is
//! a build identifier, a hash, a timestamp, a number or a closed enum string.

use serde::{Deserialize, Serialize};

/// Supervisor mode: the parent process is `rsid-supervisor.sh`, so an exit
/// code 75 restarts the daemon in place with its environment intact.
pub const DAEMON_SUPERVISOR_SCRIPT: &str = "rsid-supervisor.sh";
/// Supervisor mode: no supervising parent was recognised.
pub const DAEMON_SUPERVISOR_NONE: &str = "none";

/// Hard byte bound on the opted-in `hub.disk_reserve` history (#6625).
pub const DISK_RESERVE_HISTORY_MAX_BYTES: usize = 96 * 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonInfoFieldsV1 {
    #[default]
    Summary,
    Full,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentGetDaemonInfoRequestV1 {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<DaemonInfoFieldsV1>,
    /// Newest hours of history to carry, 1 to 720; implies history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_hours: Option<u32>,
}

impl AgentGetDaemonInfoRequestV1 {
    /// Hours of disk-reserve history asked for; `None` is the summary.
    ///
    /// # Errors
    /// `history_hours` outside 1 to 720.
    pub fn history_hours(&self) -> Result<Option<i64>, &'static str> {
        match (self.history_hours, self.fields) {
            (Some(0), _) => Err("history_hours must be 1 to 720"),
            (Some(hours), _) if hours > 720 => Err("history_hours must be 1 to 720"),
            (Some(hours), _) => Ok(Some(i64::from(hours))),
            (None, Some(DaemonInfoFieldsV1::Full)) => Ok(Some(720)),
            (None, _) => Ok(None),
        }
    }
}

/// Free space, in bytes, for the two trees the daemon writes to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonDiskFreeV1 {
    /// Free bytes on the filesystem holding the data dir (`~/.rsi-seed`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_dir_free_bytes: Option<u64>,
    /// Free bytes on the filesystem holding the sandbox base.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_base_free_bytes: Option<u64>,
}

/// 1, 5 and 15 minute load averages.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DaemonLoadV1 {
    pub one: f64,
    pub five: f64,
    pub fifteen: f64,
}

/// One daemon's identity and health.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DaemonInfoV1 {
    /// Socket admission occupancy; absent from older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_slots: Option<ConnectionSlotsV1>,
    /// Full commit SHA embedded at build time (`unknown` when the build had no
    /// git checkout and no `SEED_BUILD_SHA`).
    pub build_sha: String,
    /// Newest known local release artifact; absent when no build can be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_build: Option<LocalBuildV1>,
    /// Lowercase hex sha256 of the running executable, computed once at start.
    /// Absent when the binary could not be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_sha256: Option<String>,
    /// Daemon start time, RFC3339 with nanoseconds.
    pub started_at: String,
    pub uptime_secs: u64,
    /// `PRAGMA user_version` of the daemon's database.
    pub schema_version: i64,
    pub disk_free: DaemonDiskFreeV1,
    /// Durable Option A reserve-clock evidence; absent from older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_reserve: Option<crate::disk_reserve::DiskReserveHistoryV1>,
    /// Absent when the host exposes no load average.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load: Option<DaemonLoadV1>,
    /// `rsid-supervisor.sh` or `none`; absent when it cannot be determined.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor_mode: Option<String>,
    /// The rsid binary the supervisor relaunches (#1164); a deploy installs
    /// there or is refused as `deploy_target_mismatch`. Absent when the daemon
    /// is not under the supervisor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor_binary: Option<String>,
    /// The scripts the daemon runs from `~/.rsi-seed/bin` (`cargo-slot`,
    /// `target-pool`): whether each is installed and its content hash, so a
    /// missing or stale copy is visible after a deploy (#2722). Absent from
    /// older daemons.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub installed_tools: Vec<InstalledToolV1>,
    /// This daemon's own newest deploy (hub #2980): `deploy_id`, `sha`,
    /// `state` and, once it settled, `finished_at`, from the same
    /// `agent_deploys` row the hub reads as `satellites[].last_deploy`.
    /// A satellite confirms its own deploy here. Absent before any deploy and
    /// from older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_deploy: Option<crate::satellite::SatelliteDeployStatusV1>,
    /// Whether this daemon's build can reclaim sandbox build caches
    /// (hub #3055 part 2): [`BUILD_CACHE_RECLAIM_SUPPORTED`] on Linux and
    /// macOS, [`BUILD_CACHE_RECLAIM_UNSUPPORTED`] on a platform that compiles
    /// the fail-closed shim, where finished workers' `target/` directories are
    /// never removed automatically and the `reclaim_unsupported` health
    /// condition holds. Absent from older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_cache_reclaim: Option<String>,
    /// The host sleep assertion (#1173, hub #6175): whether this build can hold
    /// one (macOS), the operator setting, whether it is held now and why.
    /// Absent from older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleep_hold: Option<crate::sleep_hold::SleepHoldV1>,
    // #8723: a runnable `rsi` that differs from the one installed beside the daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_tui: Option<StaleTuiV1>,
    /// Wakes that fired more than `late_wake_threshold_mins` after the time the
    /// owner set, newest first (#1215, hub #6475). In memory: resets when the
    /// daemon restarts. Absent from older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub late_wakes: Option<crate::late_wakes::LateWakesV1>,
    /// #9224: the newest watchdog restart this daemon recorded for itself, the hub's own answer to `satellites[].latest_watchdog_trip`; historical evidence, absent when there is none and from older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_watchdog_trip: Option<crate::satellite::SatelliteWatchdogTripV1>,
}

/// Current general and probe-reserve seat use. Evicted reserve connections
/// can still be settling and are counted separately.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionSlotsV1 {
    pub general_used: usize,
    pub general_limit: usize,
    pub reserve_used: usize,
    pub reserve_limit: usize,
    pub reserve_evicted: usize,
}

// #8723: two files, so the operator can see which copy is old and which to run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleTuiV1 {
    pub path: String,
    pub installed: String,
}

impl StaleTuiV1 {
    #[must_use]
    pub fn operator_warning(&self) -> String {
        format!(
            "{} is a different build from the installed {}: run the installed one",
            self.path, self.installed
        )
    }
}

// #8723: a runnable regular file that is not a `#!` launcher; a FIFO or non-executable file is skipped unread.
#[must_use]
pub fn is_native_build(path: &std::path::Path) -> bool {
    use std::io::Read;
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    #[cfg(unix)]
    let executable = std::os::unix::fs::PermissionsExt::mode(&metadata.permissions()) & 0o111 != 0;
    #[cfg(not(unix))]
    let executable = true;
    let mut head = Vec::with_capacity(2);
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        rustix::fs::OFlags::NONBLOCK.bits() as i32,
    );
    metadata.is_file()
        && executable
        && options
            .open(path)
            .and_then(|file| file.take(2).read_to_end(&mut head))
            .is_ok()
        && head != b"#!"
}

/// A local build is informational only: detecting it never installs it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalBuildV1 {
    pub sha: String,
    pub path: String,
    /// Artifact modification time, RFC3339 with nanoseconds (not checkout HEAD).
    pub built_at: String,
    /// Different SHA and strictly newer than the running executable.
    pub differs: bool,
}

impl DaemonInfoV1 {
    /// Persistent operator guidance, shared by every TUI refresh.
    #[must_use]
    pub fn local_build_warning(&self) -> Option<String> {
        let build = self.local_build.as_ref().filter(|build| build.differs)?;
        Some(format!(
            "running build {}, built build {}: run make release-install",
            self.build_sha.chars().take(9).collect::<String>(),
            build.sha.chars().take(9).collect::<String>(),
        ))
    }
}

/// [`DaemonInfoV1::build_cache_reclaim`] on a build that reclaims build caches.
pub const BUILD_CACHE_RECLAIM_SUPPORTED: &str = "supported";
/// [`DaemonInfoV1::build_cache_reclaim`] on a build with the fail-closed shim.
pub const BUILD_CACHE_RECLAIM_UNSUPPORTED: &str = "unsupported";

/// One script the daemon executes from `~/.rsi-seed/bin` (#2722).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledToolV1 {
    /// File name under `~/.rsi-seed/bin` (`cargo-slot` or `target-pool`).
    pub name: String,
    /// A regular, executable file is there. A missing tool leaves the daemon
    /// without it (no warm-pool seeding without `target-pool`).
    pub installed: bool,
    /// Lowercase hex sha256 of the installed file; absent when not installed or
    /// unreadable. Compare with the hash of `scripts/<name>` at the deployed SHA.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// One paired satellite's daemon, read over the hub link at call time
/// (#1017 slice 2). An unreachable satellite (down, mid-restart, or its
/// identity no longer matches) is `reachable:false` with only a stable
/// `error` code, never a stale identity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SatelliteDaemonInfoV1 {
    /// Live activity, absent for unreachable or older satellites.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sessions_running: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workers_parked: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_jobs: Option<u32>,
    /// Latest bounded hub observation; absent on older hubs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<crate::satellite_diagnostics::SatelliteReachabilityV1>,
    /// Last reported historical trip, retained during a current outage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_watchdog_trip: Option<crate::satellite::SatelliteWatchdogTripV1>,
    /// Live host platform; absent for older or unreachable satellites.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<crate::satellite::SatellitePlatformV1>,
    pub peer_id: crate::satellite::SatelliteUuidV1,
    pub label: String,
    pub reachable: bool,
    /// RFC3339 with nanoseconds: when the hub read this over the link.
    pub checked_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uptime_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor_mode: Option<String>,
    /// The satellite's newest deploy: confirm a deploy with
    /// `state == succeeded` and `build_sha` equal to the deployed SHA.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_deploy: Option<crate::satellite::SatelliteDeployStatusV1>,
    /// `none` when a manager seat has no effective launch choices (#1941),
    /// else the smallest count; absent when the satellite seats no manager.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launches: Option<String>,
    /// Declared satellite projects' reported manager seats and saved policies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manager_policies: Option<Vec<crate::satellite_manager_policy::SatelliteManagerLaunchesV1>>,
    /// #4008: the satellite's own invocations and token totals by provider
    /// over 1h and 24h, for attributing a shared account's burn to a host.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub usage: Vec<crate::satellite::ProviderUsageRollupV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_offers: Option<crate::satellite::SatelliteExecutionOffersV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Result: the hub, plus every enabled, paired satellite for the appointed
/// manager (empty for an Epic lead and when no satellite is paired).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentGetDaemonInfoResultV1 {
    pub hub: DaemonInfoV1,
    #[serde(default)]
    pub satellites: Vec<SatelliteDaemonInfoV1>,
    /// #4008: the hub's own invocations and token totals by provider over 1h
    /// and 24h, the counterpart of each satellite row's `usage`. Absent from
    /// older daemons.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hub_usage: Vec<crate::satellite::ProviderUsageRollupV1>,
    /// Deploy drain (#1073): whether new work is held for a waiting deploy,
    /// and what is held. Absent from older daemons.
    #[serde(default)]
    pub deploy_drain: DeployDrainV1,
    /// Host-load admission (#1417): whether manager launches are held while
    /// the host's 1-minute load is above the operator's threshold, and what
    /// is held. Absent from older daemons.
    #[serde(default)]
    pub host_load: HostLoadAdmissionV1,
    /// Reports this daemon's reporting seat queued for a hub manager and what
    /// became of each (#2242). Present only for the satellite seat that may
    /// call `AgentReportToHub`; absent on a hub and for any other caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_reports: Option<crate::satellite_dispatch::SatelliteReportStatusV1>,
    /// Warm target pool state (#2773): the newest pool and, when no pool was built, the
    /// typed reason (`pool_skipped_disk_headroom` with the free, floor and expected GiB,
    /// `pool_aborted_disk_floor`), plus idle pools reclaimed for a worker waiting on the
    /// disk floor. Absent when `target-pool` is not installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_pool: Option<crate::target_pool::TargetPoolStatus>,
    /// Topology handoff counters since this daemon started (#2759):
    /// `handoff_observed_total` (a finished node's last message was parsed) and
    /// `handoff_invalid_total` (the parser refused it), each by `provider` and
    /// whether the turn that produced the message carried the handoff schema
    /// (`structured`). Absent until the first handoff is read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub handoff_counters: Vec<HandoffCounterV1>,
    /// Aggregate event-bus counters since the bus was created (#332): emitted and
    /// delivered per event kind plus the lagged total. Two reads a known time
    /// apart give exact events/s. Absent from older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bus: Option<BusStatsV1>,
    /// Process CPU baseline (#4057): CPU seconds used since start over uptime, so a
    /// regression shows at deploy. Absent from older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<DaemonProcessV1>,
    // #9145: loop counters, the busiest named Store-lock holders, and other holds.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub loops: Vec<DaemonLoopStatsV1>,
    // #9442: top CPU consumers by loop or pass name since daemon start, blocking-pool threads included.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cpu_by_pass: Vec<DaemonPassCpuV1>,
}

impl AgentGetDaemonInfoResultV1 {
    #[must_use]
    pub fn projected(
        mut self,
        now: chrono::DateTime<chrono::Utc>,
        history_hours: Option<i64>,
    ) -> Self {
        self.hub.disk_reserve = self.hub.disk_reserve.map(|disk| match history_hours {
            Some(hours) => disk.into_bounded_history(now, hours, DISK_RESERVE_HISTORY_MAX_BYTES),
            None => disk.into_summary(),
        });
        if history_hours.is_none() {
            (self.hub_usage, self.bus, self.loops, self.cpu_by_pass) =
                (Vec::new(), None, Vec::new(), Vec::new());
            for satellite in &mut self.satellites {
                (satellite.usage, satellite.diagnostics) = (Vec::new(), None);
            }
        }
        self
    }
}

/// The daemon process's own CPU use (#4057).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DaemonProcessV1 {
    /// Seconds since the daemon started.
    pub uptime_secs: u64,
    /// User + system CPU seconds the process has used; `None` where the
    /// platform cannot say (Linux only today).
    #[serde(default)]
    pub cpu_seconds: Option<f64>,
    /// `cpu_seconds / uptime_secs`: 1.0 is one core busy on average.
    #[serde(default)]
    pub cpu_cores_avg: Option<f64>,
}

// Format: loop name, holder:<static label or acquire site>, or other (remaining holds).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonLoopStatsV1 {
    pub name: String,
    // #9145: holder and other rows count each acquisition as one pass.
    pub passes: u64,
    // Format: sum of pass wall times, or sum of hold times for holder and other rows.
    pub wall_us_total: u64,
    // Format: longest pass or hold, in microseconds.
    pub wall_us_max: u64,
    /// Sum of the time the loop's passes held the Store lock, microseconds.
    pub store_lock_hold_us_total: u64,
    /// Store-lock holds longer than one second.
    pub slow_store_holds: u64,
    #[serde(default)]
    pub fallbacks: u64,
    #[serde(default)]
    pub cpu_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DaemonPassCpuV1 {
    pub name: String,
    pub cpu_ms: u64,
    pub passes: u64,
    pub cpu_ms_per_pass: f64,
}

/// One event kind's bus counters. `kind` is the closed set of `BusEvent`
/// type names (one per `DaemonEvent` variant), never a payload or a session id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BusKindStatsV1 {
    pub kind: String,
    /// `publish` calls of this kind, with or without a subscriber.
    pub emitted: u64,
    /// Receiver enqueues: the sum over `publish` calls of the receivers that
    /// held a slot for the event (an emit with no subscriber adds 0).
    pub delivered: u64,
}

/// Bounded aggregate counters of the daemon event bus (#332). Memory is the
/// number of event kinds (a compile-time closed set), whatever the traffic.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BusStatsV1 {
    /// Seconds since the counters started (the bus was created).
    pub window_secs: u64,
    /// Live subscribers now.
    pub subscribers: u64,
    pub emitted_total: u64,
    pub delivered_total: u64,
    /// Events receivers skipped because they fell behind the channel capacity,
    /// summed over receivers that report it. The channel does not say which
    /// kinds were skipped, so this has no per-kind split.
    pub lagged_total: u64,
    /// Times a receiver observed a lag (each skips `n >= 1` events).
    pub lag_events_total: u64,
    /// Kinds seen since start, sorted by name.
    #[serde(default)]
    pub by_kind: Vec<BusKindStatsV1>,
}

/// One labelled counter of the topology handoff metrics (#2759).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffCounterV1 {
    /// `handoff_observed_total` or `handoff_invalid_total`.
    pub name: String,
    /// The session provider of the node (`Claude`, `Codex`, ...).
    pub provider: String,
    /// The turn carried the handoff schema (`--json-schema` / `--output-schema`).
    pub structured: bool,
    pub value: u64,
}

/// Counter name: a finished topology node's last message was parsed as a handoff.
pub const HANDOFF_OBSERVED_TOTAL: &str = "handoff_observed_total";
/// Counter name: the handoff parser refused a finished node's last message.
pub const HANDOFF_INVALID_TOTAL: &str = "handoff_invalid_total";

/// The typed reason a manager launch is held while the host's 1-minute load
/// average is above the operator's `host_load_admission_threshold` (#1417).
pub const HOST_LOAD: &str = "host_load";

/// Default of the operator setting `host_load_admission_threshold`: the
/// 1-minute load above which manager launches are held (0 disables).
pub const HOST_LOAD_THRESHOLD_DEFAULT: u32 = 40;

/// Upper bound of `host_load_admission_threshold`.
pub const HOST_LOAD_THRESHOLD_MAX: u32 = 1024;

/// Per-launch target estimate in GiB, reserved above the governor disk floor.
pub const WORKER_BUILD_RESERVE_GB_DEFAULT: u64 = 8;
/// Upper bound of the operator's per-launch target estimate.
pub const WORKER_BUILD_RESERVE_GB_MAX: u64 = 64;

/// The typed reason a launch is held at the per-project build-heavy cap (#676).
pub const BUILD_HEAVY_CAP: &str = "build_heavy_cap";
// #8624: the stored value of an unset `project_build_heavy_cap`, which follows `governor_build_slots`; 0 is off.
pub const PROJECT_BUILD_HEAVY_CAP_UNSET: u32 = u32::MAX;
/// Upper bound of `project_build_heavy_cap`.
pub const PROJECT_BUILD_HEAVY_CAP_MAX: u32 = 64;

/// Host-load admission status (#1417). The daemon holds a manager's
/// `create_session` (queued, never refused; Issue-worker launches and
/// topology node launches included) while `load + recent_admissions` is above
/// `threshold`, and releases held launches oldest-first as the load drops.
/// A worker's own spawns, retries, successors, lead recovery and operator
/// sessions are never held.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HostLoadAdmissionV1 {
    /// Operator setting `host_load_admission_threshold`; 0 disables the hold.
    #[serde(default)]
    pub threshold: u32,
    /// False on a platform that reports no load average: everything is
    /// admitted and `load` is absent.
    #[serde(default)]
    pub supported: bool,
    /// The host's 1-minute load average when last read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load: Option<f64>,
    /// Launches admitted in the last minute that `load` has not absorbed
    /// yet; each counts one toward the comparison with `threshold`.
    #[serde(default)]
    pub recent_admissions: u32,
    /// True while new manager launches are held.
    #[serde(default)]
    pub holding: bool,
    #[serde(default)]
    pub held: Vec<HostLoadHeldWorkV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thermal: Option<ThermalStatusV1>,
    /// #7932: Disk admission by filesystem, with the legacy root fields at the top level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_disk: Option<BuildDiskStatusV1>,
    /// The build slice's memory now (#6438): the governor holds a build while
    /// `headroom_gb` (less what builds started in the last ten minutes still
    /// reserve) is below the build's expected peak. Absent where no slice is
    /// read (not Linux, slice not running) and from older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_slice_memory: Option<BuildSliceMemoryV1>,
    /// The gate tool reserve now (hub #6641): the build slot and build-slice
    /// memory only the daemon's pinned gate tool build may take (or, #4529,
    /// a staged deploy build no tool build is waiting ahead of). Absent from
    /// older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_gate_tool_reserve: Option<BuildGateToolReserveV1>,
}

/// The governor's gate tool reserve (hub #6641). The lander's and the merge
/// queue's pinned `rsi-repo-guards` build takes it, so it never waits behind
/// worker build/test runs holding every ordinary build slot; no worker lease
/// can take it. #4529: while every ordinary slot is held and no tool build
/// waits, the release build a manager staged for `AgentRequestDeploy` may.
/// It is on top of `governor_build_slots`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BuildGateToolReserveV1 {
    /// Reserved slots in effect (1, or 0 while `governor_build_slots` is 0).
    #[serde(default)]
    pub slots: u32,
    /// Reserved slots held now.
    #[serde(default)]
    pub in_use: u32,
    /// GiB of `seed-build.slice` memory every other build, check and test
    /// lease leaves free while the reserve is unused.
    #[serde(default)]
    pub memory_gb: f64,
    /// The `seed-job-<id>.service` unit of the build holding it (its job log
    /// names whether it is the tool build or a deploy build).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder_unit: Option<String>,
    /// Seconds the holder has held it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_secs: Option<u64>,
}

/// `seed-build.slice` memory as build admission reads it (#6438). Every cargo
/// build and test unit RSI starts, and the merge queue's lander scope, run in
/// this slice; its `memory.high`, not host `MemAvailable`, is what a new build
/// must fit under.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BuildSliceMemoryV1 {
    /// The slice name, `seed-build.slice`.
    pub slice: String,
    /// `memory.high` in GiB; absent when it is `max` (no limit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_high_gb: Option<f64>,
    /// `memory.current` in GiB (RAM charge, swap excluded).
    #[serde(default)]
    pub memory_current_gb: f64,
    /// File page cache in GiB the kernel drops without I/O or swap (inactive
    /// pages plus active pages no process maps, #1007), which does not count as
    /// used.
    #[serde(default)]
    pub reclaimable_gb: f64,
    /// `memory_current_gb` less `reclaimable_gb`.
    #[serde(default)]
    pub used_gb: f64,
    /// `memory.swap.current` in GiB; never counted as headroom.
    #[serde(default)]
    pub swap_gb: f64,
    /// `memory_high_gb` less `used_gb`; absent without a high.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headroom_gb: Option<f64>,
}

/// #7932: One build disk floor per filesystem, before session reserves or projected growth.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BuildDiskStatusV1 {
    #[serde(flatten)]
    pub root: BuildDiskFloorV1,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filesystems: Vec<BuildDiskFloorV1>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BuildDiskFloorV1 {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub filesystem: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filesystem_id: Option<u64>,
    /// #7932: Effective floor in GiB, with 0 disabling the floor.
    #[serde(default)]
    pub min_free_gb: u64,
    /// #7932: Free GiB when the filesystem can be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_gb: Option<f64>,
    /// #7932: Whether a build would pass this filesystem's floor now.
    #[serde(default)]
    pub open: bool,
    /// #9379: the filesystem was probed and could not be read, which is not a probe still pending.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unreadable: bool,
}

/// The typed reason a launch, continuation, wake or job is held or refused
/// while a deploy waits for its quiet point.
pub const DEPLOY_DRAINING: &str = "deploy_draining";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ThermalStatusV1 {
    #[serde(default)]
    pub temperature_c: Option<f64>,
    #[serde(default)]
    pub sensor: Option<String>,
    #[serde(default)]
    pub ceiling_c: u32,
    #[serde(default)]
    pub release_line_c: Option<u32>,
    #[serde(default)]
    pub holding: bool,
    #[serde(default)]
    pub cooling_since: Option<String>,
    #[serde(default)]
    pub cooldown_window_secs: u64,
    #[serde(default)]
    pub last_sample_at: Option<String>,
    // #9363: when temperature_c was measured; last_sample_at is the last cooldown read attempt.
    #[serde(default)]
    pub temperature_sampled_at: Option<String>,
}

impl ThermalStatusV1 {
    #[must_use]
    pub fn operator_summary(&self) -> String {
        let reading = match (self.temperature_c, self.sensor.as_deref()) {
            (Some(temp), Some(sensor)) => format!("{temp:.1} C ({sensor})"),
            (Some(temp), None) => format!("{temp:.1} C"),
            (None, _) => "no sensor".to_string(),
        };
        let limits = match (self.ceiling_c, self.release_line_c) {
            (0, _) => "ceiling off".to_string(),
            (ceiling, Some(release)) => format!("ceiling {ceiling} C, release <{release} C"),
            (ceiling, None) => format!("ceiling {ceiling} C"),
        };
        let state = if self.holding {
            match self.cooling_since.as_deref() {
                Some(since) if self.cooldown_window_secs > 0 => {
                    format!(
                        "held (cooling since {since}, {}s window)",
                        self.cooldown_window_secs
                    )
                }
                Some(since) => format!("held (cooling since {since})"),
                None => "held (not cooling)".to_string(),
            }
        } else {
            "open".to_string()
        };
        // #9377: last_sample_at is the last cooldown read attempt, not when a temperature arrived.
        let mut sample = match self.last_sample_at.as_deref() {
            Some(at) => format!("last cooldown read {at}"),
            None => "no cooldown read".to_string(),
        };
        if let (Some(_), Some(measured)) =
            (self.temperature_c, self.temperature_sampled_at.as_deref())
            && self.last_sample_at.as_deref() != Some(measured)
        {
            sample.push_str(&format!(" (temperature measured {measured})"));
        }
        format!("{reading} · {limits} · {state} · {sample}")
    }
}

impl HostLoadAdmissionV1 {
    #[must_use]
    pub fn operator_summary(&self) -> String {
        let load = match (self.supported, self.load) {
            (true, Some(load)) if self.threshold > 0 => {
                format!(
                    "load {load:.1}/{} (+{} recent)",
                    self.threshold, self.recent_admissions
                )
            }
            (true, Some(load)) => format!("load {load:.1} (limit off)"),
            _ => "load unsupported".to_string(),
        };
        let mut parts = vec![load];
        if self.held.is_empty() {
            parts.push(if self.holding { "holding" } else { "open" }.to_string());
        } else {
            let shown: Vec<String> = self
                .held
                .iter()
                .take(2)
                .map(|entry| match entry.held_since.as_deref() {
                    Some(held_since) => format!(
                        "{} held_since {} queued_since {}",
                        entry.reason, held_since, entry.queued_since
                    ),
                    None => format!("{} queued_since {}", entry.reason, entry.queued_since),
                })
                .collect();
            let extra = if self.held.len() > 2 {
                format!(" +{} more", self.held.len() - 2)
            } else {
                String::new()
            };
            parts.push(format!(
                "held {} ({}{})",
                self.held.len(),
                shown.join("; "),
                extra
            ));
        }
        if let Some(thermal) = &self.thermal {
            parts.push(format!("thermal: {}", thermal.operator_summary()));
        }
        parts.join(" · ")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostLoadHeldWorkV1 {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<uuid::Uuid>,
    #[serde(alias = "since")]
    pub queued_since: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_since: Option<String>,
    pub reason: String,
}

/// One piece of work parked behind a draining deploy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldWorkV1 {
    /// `child_spawn`, `topology_node`, `queue_batch` (merge queue held, #1128);
    /// under host-load admission (#1417) `manager_create_session` or
    /// `topology_node`.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<uuid::Uuid>,
    /// RFC3339 with nanoseconds.
    pub since: String,
    /// [`DEPLOY_DRAINING`], or [`HOST_LOAD`] under host-load admission.
    pub reason: String,
}

/// Deploy drain status (#1073). Held work runs after the deploy settles;
/// refused work (`child_launch`, `continuation`, `agent_job`) was answered with
/// `deploy_draining` and is retried by its caller. Scheduled resume wakes stay
/// as due rows and are counted in `wakes_held`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeployDrainV1 {
    /// True while worker starts, job starts or queue admission are held. Worker
    /// starts are held for at most `deploy_drain_hold_secs` from the deploy
    /// request; queue admission (#1806) and `test`/`build` job starts (#2190,
    /// #3373: every owner-requested deploy, `interrupt_workers` or not) are held
    /// for the whole staged deploy,
    /// to its deadline. After the worker window the deploy keeps waiting without
    /// holding worker starts, until its first quiet poll holds again through the swap.
    pub draining: bool,
    /// The deploy waiting for its quiet point, held or not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deploy_id: Option<uuid::Uuid>,
    /// RFC3339 with nanoseconds: the hold is released no later than this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_by: Option<String>,
    /// True while a deploy waits for its quiet point (held or not).
    #[serde(default)]
    pub waiting: bool,
    /// RFC3339 with nanoseconds: the waiting deploy gives up (settles
    /// `timed_out`) at this time if no quiet point came.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deploy_deadline_at: Option<String>,
    #[serde(default)]
    pub held: Vec<HeldWorkV1>,
    /// Why the waiting deploy has not restarted yet (#1177): the latest
    /// quiet-point blockers (`landing_in_progress`, `job_running`,
    /// `worker_mid_turn`, ...). Empty when no deploy waits or none blocks.
    /// A worker mid-turn blocks because a restart interrupts it: provider
    /// processes are not re-adopted, the interrupted turn is resumed.
    #[serde(default)]
    pub blockers: Vec<String>,
    /// Launches, continuations and jobs refused with `deploy_draining` since
    /// the daemon started.
    #[serde(default)]
    pub refused_total: u64,
    /// Scheduled resume wakes deferred (left due, not consumed) since start.
    #[serde(default)]
    pub wakes_held_total: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_build_is_optional_and_warning_tracks_the_latest_artifact() {
        let mut info: DaemonInfoV1 = serde_json::from_value(serde_json::json!({
            "build_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "started_at": "2026-10-19T00:00:00.000000000Z",
            "uptime_secs": 1, "schema_version": 1, "disk_free": {}
        }))
        .unwrap();
        assert_eq!(info.local_build, None);
        assert_eq!(info.local_build_warning(), None);
        assert!(
            serde_json::to_value(&info)
                .unwrap()
                .get("local_build")
                .is_none()
        );
        info.local_build = Some(LocalBuildV1 {
            sha: "b".repeat(40),
            path: "/fixture/rsid".into(),
            built_at: "2026-10-19T01:00:00.000000000Z".into(),
            differs: true,
        });
        assert_eq!(
            info.local_build_warning().as_deref(),
            Some("running build aaaaaaaaa, built build bbbbbbbbb: run make release-install")
        );
        let roundtrip: DaemonInfoV1 =
            serde_json::from_value(serde_json::to_value(&info).unwrap()).unwrap();
        assert_eq!(roundtrip, info);
        info.local_build.as_mut().unwrap().sha = "c".repeat(40);
        assert!(
            info.local_build_warning()
                .unwrap()
                .contains("built build ccccccccc")
        );
        info.local_build.as_mut().unwrap().differs = false;
        assert_eq!(info.local_build_warning(), None);
    }

    #[test]
    fn request_is_strictly_empty() {
        let empty =
            serde_json::from_value::<AgentGetDaemonInfoRequestV1>(serde_json::json!({})).unwrap();
        assert_eq!(empty.history_hours(), Ok(None));
        assert!(
            serde_json::from_value::<AgentGetDaemonInfoRequestV1>(serde_json::json!({"x": 1}))
                .is_err()
        );
    }

    #[test]
    fn history_is_an_explicit_opt_in() {
        let read = |value| {
            serde_json::from_value::<AgentGetDaemonInfoRequestV1>(value)
                .unwrap()
                .history_hours()
        };
        assert_eq!(read(serde_json::json!({"fields": "summary"})), Ok(None));
        assert_eq!(read(serde_json::json!({"fields": "full"})), Ok(Some(720)));
        assert_eq!(read(serde_json::json!({"history_hours": 24})), Ok(Some(24)));
        assert!(read(serde_json::json!({"history_hours": 0})).is_err());
        assert!(read(serde_json::json!({"history_hours": 721})).is_err());
        assert!(
            serde_json::from_value::<AgentGetDaemonInfoRequestV1>(
                serde_json::json!({"fields": "everything"})
            )
            .is_err()
        );
    }

    #[test]
    fn thermal_status_serializes_null_cooling_since_and_held_work_names_queued_and_held_since_9354()
    {
        let not_cooling = ThermalStatusV1 {
            temperature_c: Some(86.2),
            sensor: Some("k10temp/Tccd1".into()),
            ceiling_c: 85,
            release_line_c: Some(80),
            holding: true,
            cooling_since: None,
            cooldown_window_secs: 180,
            last_sample_at: Some("2026-12-21T08:07:00.000000000Z".into()),
            temperature_sampled_at: Some("2026-12-21T08:06:30.000000000Z".into()),
        };
        let wire = serde_json::to_value(&not_cooling).unwrap();
        assert!(wire.as_object().unwrap().contains_key("cooling_since"));
        assert_eq!(wire["cooling_since"], serde_json::Value::Null);
        assert_eq!(wire["temperature_c"], 86.2);
        assert_eq!(wire["sensor"], "k10temp/Tccd1");
        assert_eq!(wire["ceiling_c"], 85);
        assert_eq!(wire["release_line_c"], 80);
        assert_eq!(wire["holding"], true);
        assert_eq!(wire["last_sample_at"], "2026-12-21T08:07:00.000000000Z");
        assert_eq!(
            wire["temperature_sampled_at"],
            "2026-12-21T08:06:30.000000000Z"
        );
        assert!(
            not_cooling
                .operator_summary()
                .contains("(temperature measured 2026-12-21T08:06:30.000000000Z)")
        );

        let legacy: HostLoadHeldWorkV1 = serde_json::from_value(serde_json::json!({
            "kind": "topology_node",
            "since": "2026-12-21T00:25:54.000000000Z",
            "reason": "thermal"
        }))
        .unwrap();
        assert_eq!(legacy.queued_since, "2026-12-21T00:25:54.000000000Z");
        assert_eq!(legacy.held_since, None);

        let entry = HostLoadHeldWorkV1 {
            kind: "topology_node".into(),
            session_id: None,
            queued_since: "2026-12-21T00:25:54.000000000Z".into(),
            held_since: Some("2026-12-21T03:44:44.000000000Z".into()),
            reason: "thermal".into(),
        };
        let entry_wire = serde_json::to_value(&entry).unwrap();
        assert_eq!(entry_wire["queued_since"], "2026-12-21T00:25:54.000000000Z");
        assert_eq!(entry_wire["held_since"], "2026-12-21T03:44:44.000000000Z");
        assert!(entry_wire.get("since").is_none());

        let status = HostLoadAdmissionV1 {
            threshold: 40,
            supported: true,
            load: Some(5.2),
            recent_admissions: 0,
            holding: true,
            held: vec![entry],
            thermal: Some(ThermalStatusV1 {
                cooling_since: Some("2026-12-21T08:07:00.000000000Z".into()),
                ..not_cooling
            }),
            ..HostLoadAdmissionV1::default()
        };
        let summary = status.operator_summary();
        for needle in [
            "load 5.2/40",
            "thermal held_since 2026-12-21T03:44:44.000000000Z queued_since 2026-12-21T00:25:54.000000000Z",
            "86.2 C (k10temp/Tccd1)",
            "ceiling 85 C, release <80 C",
            "held (cooling since 2026-12-21T08:07:00.000000000Z, 180s window)",
            "last cooldown read 2026-12-21T08:07:00.000000000Z",
        ] {
            assert!(summary.contains(needle), "missing {needle:?} in {summary}");
        }
    }

    #[test]
    fn a_live_only_thermal_read_names_the_cooldown_attempt_and_the_measured_temperature_9377() {
        let live_only = ThermalStatusV1 {
            temperature_c: Some(78.5),
            sensor: Some("k10temp/Tccd1".into()),
            ceiling_c: 0,
            release_line_c: None,
            holding: false,
            cooling_since: None,
            cooldown_window_secs: 180,
            last_sample_at: None,
            temperature_sampled_at: Some("2026-12-21T08:06:30.000000000Z".into()),
        };
        let summary = live_only.operator_summary();
        for needle in [
            "78.5 C (k10temp/Tccd1)",
            "ceiling off",
            "no cooldown read (temperature measured 2026-12-21T08:06:30.000000000Z)",
        ] {
            assert!(summary.contains(needle), "missing {needle:?} in {summary}");
        }
    }
}
