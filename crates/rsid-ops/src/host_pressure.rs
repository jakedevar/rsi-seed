//! Host-pressure admission predicate (#2562): one answer to "is the host too
//! hot or too full to start more build-heavy work?".
//!
//! Two gates, both already operator settings:
//!
//! * thermal: the hottest CPU sensor is at or above `job_thermal_ceiling_c`
//!   (#2524, `rsid_core::thermal_guard`);
//! * disk pressure: free space on `/` is below the governor's
//!   `min_free_disk_gb` floor (#1014, `governor`).
//!   #8722: with no build volume the floor applies to the data and sandbox directories' filesystems, not `/`.
//!
//! The build/test/landing/cloud-gate job launcher (`agent_jobs`), a manager's
//! new `create_session` and a topology node launch all ask this module, so no
//! manager polls `sensors` or `df` before a launch. New worker launches add the
//! configured per-worker target reserve through `launch_hold_now`; job admission
//! continues to use only its floor through `hold_now`. The governor's disk gate
//! compares through [`disk_below_floor`] too, so the floor has one definition.
//! A caller HOLDS on a [`PressureHold`] (queued, never refused) and starts once
//! it clears.

use rsi_common::agent_daemon_info::{BuildDiskFloorV1, BuildDiskStatusV1};
use rsi_common::disk_filesystem::DiskSample;
use rsi_common::sandbox_storage::SandboxFilesystemStats;
use rsid_core::thermal_guard::ThermalHold;
use rsid_store::store_support::config_types::DiskFloorPolicy;

/// `held.reason` of work held by the thermal gate.
pub const THERMAL: &str = "thermal";
/// `held.reason` of work held by the disk-pressure gate.
pub const DISK_PRESSURE: &str = "disk_pressure";
/// `held.reason` of work held because the sandbox allocator refused it for free
/// space (#2920): the sandbox floor (`sandbox_min_free_gib`, scaled down on a
/// small disk), not the governor's `min_free_disk_gb`.
pub const SANDBOX_FREE_SPACE: &str = "sandbox_free_space";

const GIB: f64 = 1_073_741_824.0;

// #9379: real capacity ids stay below 2^63, so neither placeholder collides with one.
pub const UNREADABLE_FILESYSTEM_ID: u64 = u64::MAX - 1;

pub const UNREADABLE: DiskSample = DiskSample {
    filesystem_id: UNREADABLE_FILESYSTEM_ID,
    free_bytes: 0,
};

// #9379: `u64::MAX` is a filesystem no probe has measured yet, `UNREADABLE_FILESYSTEM_ID` one a probe could not read.
pub const fn placeholder_filesystem(id: u64) -> bool {
    id == u64::MAX || id == UNREADABLE_FILESYSTEM_ID
}

const PUBLISHED_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(5);

type PublishedReceivers = std::sync::Mutex<Option<(std::time::Instant, Receivers)>>;

static PUBLISHED: PublishedReceivers = std::sync::Mutex::new(None);

#[cfg(any(test, feature = "test-seam"))]
thread_local! {
    static PUBLISHED_OVERRIDE: std::cell::Cell<Option<Receivers>> = const { std::cell::Cell::new(None) };
}

const MAX_LABELS: usize = 64;

static LABELS: std::sync::Mutex<Vec<(u64, String)>> = std::sync::Mutex::new(Vec::new());

/// #8722: with no build volume, RSI writes land under the data directory and the sandbox base, so those directories pick the filesystems that carry the floor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReceiverPaths {
    pub data: std::path::PathBuf,
    pub sandbox: std::path::PathBuf,
}

impl ReceiverPaths {
    #[must_use]
    pub fn current() -> Self {
        Self {
            data: rsi_common::identity::data_dir(),
            sandbox: crate::config::sandbox_base_from_env(),
        }
    }
}

/// #8722: the capacity id and free bytes of each receiver, `root` the id of `/` (named only to label a receiver that shares it). An unreadable receiver is `UNREADABLE` (id `UNREADABLE_FILESYSTEM_ID`, no free space) on unix and `None` where the platform cannot read disks at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Receivers {
    pub data: Option<DiskSample>,
    pub sandbox: Option<DiskSample>,
    pub root: Option<u64>,
}

impl Receivers {
    #[must_use]
    pub fn read() -> Self {
        Self::read_with(&ReceiverPaths::current(), |path| {
            rsi_common::disk_filesystem::sample(path).ok()
        })
    }

    pub fn read_with(
        paths: &ReceiverPaths,
        probe: impl Fn(&std::path::Path) -> Option<DiskSample>,
    ) -> Self {
        let probe = |path: &std::path::Path| probe(path).or(cfg!(unix).then_some(UNREADABLE));
        let receivers = Self {
            data: probe(&paths.data),
            sandbox: probe(&paths.sandbox),
            root: probe(std::path::Path::new("/"))
                .filter(|disk| !placeholder_filesystem(disk.filesystem_id))
                .map(|disk| disk.filesystem_id),
        };
        let mut fresh: Vec<(u64, String)> = Vec::new();
        for (path, disk) in [
            (&paths.data, receivers.data),
            (&paths.sandbox, receivers.sandbox),
        ] {
            if let Some(disk) = disk.filter(|disk| !placeholder_filesystem(disk.filesystem_id))
                && !fresh.iter().any(|(id, _)| *id == disk.filesystem_id)
            {
                fresh.push((disk.filesystem_id, receivers.label(path, Some(disk))));
            }
        }
        let mut labels = LABELS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (id, label) in fresh {
            labels.retain(|(known, _)| *known != id);
            labels.push((id, label));
        }
        let excess = labels.len().saturating_sub(MAX_LABELS);
        labels.drain(..excess);
        drop(labels);
        receivers
    }

    /// #8722: free GiB on the data directory's filesystem; `f64::MAX` only where the platform cannot read disks.
    #[must_use]
    pub fn data_free_gb(self) -> f64 {
        self.data
            .map_or(f64::MAX, |disk| disk.free_bytes as f64 / GIB)
    }

    /// #8722: `/` when the receiver shares `/`'s filesystem, else its own path.
    fn label(self, path: &std::path::Path, disk: Option<DiskSample>) -> String {
        if disk.is_some_and(|disk| Some(disk.filesystem_id) == self.root) {
            "/".into()
        } else {
            path.display().to_string()
        }
    }

    /// #8722: the governor's sampler publishes its reading here so admission, which runs under locks, never samples a filesystem itself.
    pub fn publish(self) {
        *PUBLISHED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((std::time::Instant::now(), self));
    }

    #[must_use]
    pub fn published() -> Option<Self> {
        #[cfg(any(test, feature = "test-seam"))]
        if let Some(receivers) = PUBLISHED_OVERRIDE.with(std::cell::Cell::get) {
            return Some(receivers);
        }
        let published = *PUBLISHED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        published
            .filter(|(at, _)| at.elapsed() <= PUBLISHED_MAX_AGE)
            .map(|(_, receivers)| receivers)
    }

    #[cfg(any(test, feature = "test-seam"))]
    pub fn with_published_override<T>(receivers: Self, f: impl FnOnce() -> T) -> T {
        struct Restore(Option<Receivers>);
        impl Drop for Restore {
            fn drop(&mut self) {
                PUBLISHED_OVERRIDE.with(|slot| slot.set(self.0));
            }
        }
        let previous = PUBLISHED_OVERRIDE.with(|slot| slot.replace(Some(receivers)));
        let _restore = Restore(previous);
        f()
    }
}

/// #8722: the receiver path that last read as filesystem `id`; `None` for an id no receiver reading has named.
#[must_use]
pub fn receiver_label(id: u64) -> Option<String> {
    LABELS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find_map(|(known, label)| (*known == id).then(|| label.clone()))
}

/// Why host pressure holds a launch right now.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PressureHold {
    /// The host CPU is at or above `job_thermal_ceiling_c`.
    Thermal(ThermalHold),
    /// Free space on `/` is below the governor floor plus any launch reserve.
    DiskPressure {
        filesystem_id: Option<u64>,
        free_gb: f64,
        min_gb: u64,
        reserve_gb: u64,
    },
    /// The sandbox allocator refused a launch for free space (#2920): free space
    /// where sandboxes live is below the effective sandbox floor. `min_gb` is the
    /// floor rounded up. It clears on its own once space returns.
    SandboxFreeSpace { free_gb: f64, min_gb: u64 },
}

impl PressureHold {
    /// The wire `reason` (`thermal`, `disk_pressure` or `sandbox_free_space`).
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Thermal(_) => THERMAL,
            Self::DiskPressure { .. } => DISK_PRESSURE,
            Self::SandboxFreeSpace { .. } => SANDBOX_FREE_SPACE,
        }
    }

    /// One line for a log or an event.
    #[must_use]
    pub fn detail(self) -> String {
        match self {
            Self::Thermal(hot) => format!(
                "held for thermal: the host CPU is {:.1} C, at or above the {} C job_thermal_ceiling_c; the work starts once it cools",
                hot.temperature_c, hot.ceiling_c
            ),
            Self::DiskPressure {
                filesystem_id,
                free_gb,
                min_gb,
                reserve_gb,
            } => {
                let reserve = if reserve_gb == 0 {
                    String::new()
                } else {
                    format!(
                        "; launch reserve {reserve_gb} GiB, needed free {} GiB",
                        min_gb.saturating_add(reserve_gb)
                    )
                };
                format!(
                    "held for disk pressure: {}{reserve}; the work starts once space is freed",
                    disk_floor_detail_on(free_gb, min_gb, &filesystem_label(filesystem_id))
                )
            }
            Self::SandboxFreeSpace { free_gb, min_gb } => format!(
                "held for sandbox free space: {free_gb:.1} GiB free where sandboxes live, below the {min_gb} GiB sandbox floor; the work starts once space is freed"
            ),
        }
    }
}

pub fn filesystem_label(id: Option<u64>) -> String {
    match id {
        Some(u64::MAX) => rsid_core::build_volume::root().map_or_else(
            || "unknown filesystem".into(),
            |path| path.display().to_string(),
        ),
        Some(UNREADABLE_FILESYSTEM_ID) => "unreadable filesystem".into(),
        Some(id) => receiver_label(id).unwrap_or_else(|| format!("fs {id}")),
        None => "/".into(),
    }
}

/// GiB are binary despite the legacy `_gb` setting names. Include both byte
/// counts so a reading just below the floor stays visibly below it after rounding.
pub fn disk_floor_detail_on(free_gb: f64, min_gb: u64, filesystem: &str) -> String {
    let free_bytes = free_gb * GIB;
    let min_bytes = u128::from(min_gb) * 1_073_741_824;
    format!(
        "{free_gb:.1} GiB ({free_bytes:.0} bytes) free on {filesystem}, floor {min_gb} GiB ({min_bytes} bytes)"
    )
}

/// Whether `free_gb` is below the `min_gb` floor (the governor's disk gate).
#[must_use]
pub fn disk_below_floor(free_gb: f64, min_gb: u64) -> bool {
    free_gb < min_gb as f64
}

/// Incremental reuse reduces the job's estimated growth by a quarter of its
/// own target, capped at 2 GiB and half the floor. It never increases physical
/// free space: the configured floor must already be satisfied (#569).
pub fn own_target_credit_gb(free_gb: f64, min_gb: u64, target_bytes: u64) -> f64 {
    let floor = min_gb as f64;
    let credit = (target_bytes as f64 / GIB / 4.0).min(2.0).min(floor / 2.0);
    if free_gb.is_finite() && free_gb >= floor {
        credit
    } else {
        0.0
    }
}

/// The build disk floor against one free-space reading (#163): `free_gb` is
/// `f64::MAX` where the disk cannot be read, which reports no reading and
/// stays open. A floor of 0 disables the gate.
#[must_use]
pub fn build_disk_floor(free_gb: f64, min_gb: u64) -> BuildDiskFloorV1 {
    let readable = free_gb < f64::MAX;
    BuildDiskFloorV1 {
        filesystem: "/".into(),
        filesystem_id: None,
        min_free_gb: min_gb,
        free_gb: readable.then_some(free_gb),
        open: min_gb == 0 || !readable || !disk_below_floor(free_gb, min_gb),
        unreadable: false,
    }
}

pub fn build_disk_status(root_min_gb: u64, build_min_gb: u64) -> BuildDiskStatusV1 {
    if rsid_core::build_volume::root().is_none() {
        return receiver_status(build_min_gb, &ReceiverPaths::current(), Receivers::read());
    }
    build_disk_status_for(
        rsid_core::build_volume::root().as_deref(),
        root_min_gb,
        build_min_gb,
        filesystem_reading,
    )
}

fn build_disk_status_for(
    build_volume: Option<&std::path::Path>,
    root_min_gb: u64,
    build_min_gb: u64,
    sample: impl Fn(&std::path::Path) -> Option<FilesystemReading>,
) -> BuildDiskStatusV1 {
    let root_path = std::path::Path::new("/");
    let root_reading = sample(root_path);
    let build_reading = build_volume.and_then(&sample);
    let root_id = root_reading.map(|disk| disk.filesystem_id);
    let build_id = build_reading.map(|disk| disk.filesystem_id);
    let floors = DiskFloorPolicy::new(root_min_gb, build_min_gb, root_id, build_id);
    let mut root = disk_floor_at(root_path, floors.floor_for(root_id), root_reading);
    let mut filesystems = Vec::new();
    if let Some(path) = build_volume {
        let mut build = disk_floor_at(path, build_min_gb, build_reading);
        build.unreadable = cfg!(unix) && build_reading.is_none();
        if build.filesystem_id.is_some() && build.filesystem_id == root.filesystem_id {
            let free_gb = root
                .free_gb
                .unwrap_or(f64::MAX)
                .min(build.free_gb.unwrap_or(f64::MAX));
            let floor = build_disk_floor(free_gb, build_min_gb);
            root.min_free_gb = floor.min_free_gb;
            root.free_gb = floor.free_gb;
            root.open = floor.open;
        } else {
            build.open =
                build.open && (!cfg!(unix) || build_min_gb == 0 || build.free_gb.is_some());
            filesystems.push(build);
        }
    }
    filesystems.insert(0, root.clone());
    BuildDiskStatusV1 { root, filesystems }
}

/// #8722: the status of the filesystems receiving RSI writes when no build volume is configured; the data directory leads (it fills the legacy root fields) and a sandbox base on another filesystem follows.
fn receiver_status(min_gb: u64, paths: &ReceiverPaths, receivers: Receivers) -> BuildDiskStatusV1 {
    let row = |path: &std::path::Path, disk: Option<DiskSample>| {
        let readable = disk.filter(|disk| !placeholder_filesystem(disk.filesystem_id));
        let free_gb = readable.map_or(f64::MAX, |disk| disk.free_bytes as f64 / GIB);
        BuildDiskFloorV1 {
            filesystem: receivers.label(path, readable),
            filesystem_id: readable.map(|disk| disk.filesystem_id),
            unreadable: disk.is_some_and(|disk| disk.filesystem_id == UNREADABLE_FILESYSTEM_ID),
            open: build_disk_floor(free_gb, min_gb).open
                && (!cfg!(unix) || min_gb == 0 || readable.is_some()),
            ..build_disk_floor(free_gb, min_gb)
        }
    };
    let mut data = row(&paths.data, receivers.data);
    let mut filesystems = Vec::new();
    let sandbox = row(&paths.sandbox, receivers.sandbox);
    if sandbox.filesystem_id.is_some() && sandbox.filesystem_id == data.filesystem_id {
        let free_gb = data
            .free_gb
            .unwrap_or(f64::MAX)
            .min(sandbox.free_gb.unwrap_or(f64::MAX));
        let merged = build_disk_floor(free_gb, min_gb);
        data.free_gb = merged.free_gb;
        data.open = merged.open;
    } else {
        filesystems.push(sandbox);
    }
    filesystems.insert(0, data.clone());
    BuildDiskStatusV1 {
        root: data,
        filesystems,
    }
}

fn disk_floor_at(
    path: &std::path::Path,
    min_gb: u64,
    reading: Option<FilesystemReading>,
) -> BuildDiskFloorV1 {
    let free_gb = reading.map_or(f64::MAX, |disk| disk.stats.available_bytes as f64 / GIB);
    BuildDiskFloorV1 {
        filesystem: path.display().to_string(),
        filesystem_id: reading.map(|disk| disk.filesystem_id),
        ..build_disk_floor(free_gb, min_gb)
    }
}

/// Free GiB on `/`; `f64::MAX` where it cannot be read (nothing holds).
#[must_use]
pub fn disk_free_gb() -> f64 {
    #[cfg(unix)]
    {
        nix::sys::statvfs::statvfs("/").map_or(f64::MAX, |stats| {
            stats.blocks_available() as f64 * stats.fragment_size() as f64 / GIB
        })
    }
    #[cfg(not(unix))]
    {
        let _ = GIB;
        f64::MAX
    }
}

/// Percent of `/` in use, as `df` reports it (used over used plus available);
/// `None` where it cannot be read (#2747).
#[must_use]
pub fn disk_used_pct() -> Option<f64> {
    #[cfg(unix)]
    {
        let stats = nix::sys::statvfs::statvfs("/").ok()?;
        let fragment = stats.fragment_size() as f64;
        let used = stats.blocks().saturating_sub(stats.blocks_free()) as f64 * fragment;
        let available = stats.blocks_available() as f64 * fragment;
        let total = used + available;
        (total > 0.0).then(|| used * 100.0 / total)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// #8722: one filesystem's used percent and free GiB, both from one `statvfs`; `on_root` is true when it is `/`'s filesystem.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DiskUsage {
    pub used_pct: Option<f64>,
    pub free_gb: Option<f64>,
    pub on_root: bool,
}

/// #8722: the health readings of the filesystems receiving RSI writes: the data directory's, and the sandbox base's when that is another filesystem.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HealthDisk {
    pub data: DiskUsage,
    pub sandbox: Option<DiskUsage>,
}

#[must_use]
pub fn health_disk() -> HealthDisk {
    if rsid_core::build_volume::root().is_none() {
        return health_disk_resolving(
            &ReceiverPaths::current(),
            |path| {
                rsi_common::disk_filesystem::receiving_path(path)
                    .map_or_else(|_| path.to_path_buf(), std::path::Path::to_path_buf)
            },
            statvfs_usage,
            |path| {
                rsi_common::disk_filesystem::sample(path)
                    .ok()
                    .map(|disk| disk.filesystem_id)
            },
        );
    }
    HealthDisk {
        data: DiskUsage {
            used_pct: disk_used_pct(),
            free_gb: Some(disk_free_gb()).filter(|free| free.is_finite() && *free < f64::MAX),
            on_root: true,
        },
        sandbox: None,
    }
}

pub fn health_disk_with(
    paths: &ReceiverPaths,
    usage: impl Fn(&std::path::Path) -> Option<(Option<f64>, f64)>,
    capacity: impl Fn(&std::path::Path) -> Option<u64>,
) -> HealthDisk {
    health_disk_resolving(paths, std::path::Path::to_path_buf, usage, capacity)
}

/// #9130: `resolve` names the existing path whose filesystem receives each receiver, so a sandbox base not created yet is read from its nearest existing ancestor, the path the identity probe uses.
pub fn health_disk_resolving(
    paths: &ReceiverPaths,
    resolve: impl Fn(&std::path::Path) -> std::path::PathBuf,
    usage: impl Fn(&std::path::Path) -> Option<(Option<f64>, f64)>,
    capacity: impl Fn(&std::path::Path) -> Option<u64>,
) -> HealthDisk {
    let root = capacity(std::path::Path::new("/"));
    let reading = |path: &std::path::Path| {
        let path = resolve(path);
        let path = path.as_path();
        let usage = usage(path);
        DiskUsage {
            used_pct: usage.and_then(|(used_pct, _)| used_pct),
            free_gb: usage.map(|(_, free_gb)| free_gb),
            on_root: capacity(path).zip(root).is_none_or(|(id, root)| id == root),
        }
    };
    let shares_data = capacity(&resolve(&paths.sandbox))
        .zip(capacity(&resolve(&paths.data)))
        .is_none_or(|(sandbox, data)| sandbox == data);
    HealthDisk {
        data: reading(&paths.data),
        sandbox: (!shares_data).then(|| reading(&paths.sandbox)),
    }
}

fn statvfs_usage(path: &std::path::Path) -> Option<(Option<f64>, f64)> {
    #[cfg(unix)]
    {
        let stats = nix::sys::statvfs::statvfs(path).ok()?;
        let fragment = stats.fragment_size() as f64;
        let used = stats.blocks().saturating_sub(stats.blocks_free()) as f64 * fragment;
        let available = stats.blocks_available() as f64 * fragment;
        let total = used + available;
        Some(((total > 0.0).then(|| used * 100.0 / total), available / GIB))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// The thermal hold in force on this host now (`job_thermal_ceiling_c` against
/// the hottest CPU sensor); `None` below the ceiling, when the setting is off,
/// and where no CPU sensor can be read.
#[must_use]
pub fn thermal_hold() -> Option<ThermalHold> {
    #[cfg(any(test, feature = "test-seam"))]
    if let Some(forced) = TEST_THERMAL_HOLD.with(std::cell::Cell::get) {
        return forced;
    }
    rsid_core::thermal_guard::hold_now()
}

// Test seam: the hold this thread sees (`Some(None)` = cool), `None` = real.
#[cfg(any(test, feature = "test-seam"))]
thread_local! {
    pub static TEST_THERMAL_HOLD: std::cell::Cell<Option<Option<ThermalHold>>> =
        const { std::cell::Cell::new(None) };
}

/// The pressure hold in force now: thermal first, then disk (`min_free_disk_gb`
/// 0 disables the disk gate). `None` admits.
#[must_use]
pub fn hold_now(min_free_disk_gb: u64) -> Option<PressureHold> {
    if let Some(hot) = thermal_hold() {
        return Some(PressureHold::Thermal(hot));
    }
    if min_free_disk_gb == 0 {
        return None;
    }
    let free_gb = disk_free_gb();
    disk_hold(free_gb, min_free_disk_gb, 0)
}

/// Launches reserve one target estimate above the floor. Job admission continues
/// to call `hold_now` with no reserve. Thermal pressure keeps precedence.
#[must_use]
pub fn launch_hold_now(min_free_disk_gb: u64, reserve_gb: u64) -> Option<PressureHold> {
    if let Some(hot) = thermal_hold() {
        return Some(PressureHold::Thermal(hot));
    }
    disk_hold(disk_free_gb(), min_free_disk_gb, reserve_gb)
}

/// #7932: Check both physical floors and reserve one worker target on the receiving filesystem.
pub fn launch_hold_for_target(floors: BuildDiskFloors, reserve_gb: u64) -> Option<PressureHold> {
    if let Some(hot) = thermal_hold() {
        return Some(PressureHold::Thermal(hot));
    }
    disk_launch_hold_for_target(floors, reserve_gb)
}

// #9216: the disk floors alone, for a launch that builds nothing and so ignores heat.
pub fn disk_launch_hold_for_target(
    floors: BuildDiskFloors,
    reserve_gb: u64,
) -> Option<PressureHold> {
    floors.launch_hold(reserve_gb)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DiskFloor {
    pub filesystem_id: Option<u64>,
    pub free_gb: f64,
    pub min_gb: u64,
}

impl DiskFloor {
    fn for_sample(sample: DiskSample, min_gb: u64) -> Self {
        Self {
            filesystem_id: Some(sample.filesystem_id),
            free_gb: sample.free_bytes as f64 / GIB,
            min_gb,
        }
    }

    pub fn hold(self, reserve_gb: u64) -> Option<PressureHold> {
        disk_hold_on(self.free_gb, self.min_gb, reserve_gb, self.filesystem_id)
    }

    // #9365: the sentinel of a filesystem no probe has measured; its 0 free bytes are fabricated, never measured.
    pub fn unmeasured(self) -> bool {
        self.filesystem_id == Some(u64::MAX)
    }

    // #9379: a filesystem a probe tried and could not read, told apart from one still being measured.
    pub fn unreadable(self) -> bool {
        self.filesystem_id == Some(UNREADABLE_FILESYSTEM_ID)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct BuildDiskFloors {
    pub root: DiskFloor,
    build: Option<DiskFloor>,
    policy: DiskFloorPolicy,
}

impl BuildDiskFloors {
    pub fn read(policy: &rsid_store::store_support::config_types::GovernorPolicy) -> Self {
        let Some(volume) = rsid_core::build_volume::root() else {
            let receivers = Receivers::read();
            return Self::for_receivers(
                policy.min_free_disk_gb,
                receivers.data_free_gb(),
                receivers,
            );
        };
        let root = rsi_common::disk_filesystem::sample(std::path::Path::new("/")).ok();
        let build =
            rsi_common::disk_filesystem::sample_existing_directory(&volume).unwrap_or(UNREADABLE);
        Self::new(
            DiskFloor {
                filesystem_id: root.map(|disk| disk.filesystem_id),
                free_gb: root.map_or(f64::MAX, |disk| disk.free_bytes as f64 / GIB),
                min_gb: policy.root_min_free_gb,
            },
            policy.min_free_disk_gb,
            Some(build),
        )
    }

    /// #8722: the data directory's filesystem carries the floor and the sandbox base's does too when it is another filesystem; `data_free_gb` is the reading taken with `receivers`, never `/`'s.
    pub fn for_receivers(floor_gb: u64, data_free_gb: f64, receivers: Receivers) -> Self {
        Self::new(
            DiskFloor {
                filesystem_id: receivers.data.map(|disk| disk.filesystem_id),
                free_gb: data_free_gb,
                min_gb: floor_gb,
            },
            floor_gb,
            receivers.sandbox,
        )
    }

    pub fn new(mut root: DiskFloor, build_min_gb: u64, build: Option<DiskSample>) -> Self {
        let policy = DiskFloorPolicy::new(
            root.min_gb,
            build_min_gb,
            root.filesystem_id,
            build.map(|sample| sample.filesystem_id),
        );
        root.min_gb = policy.floor_for(root.filesystem_id);
        let build = match build {
            None => None,
            Some(disk) if root.filesystem_id == Some(disk.filesystem_id) => {
                root.free_gb = root.free_gb.min(disk.free_bytes as f64 / GIB);
                None
            }
            Some(disk) => Some(DiskFloor::for_sample(disk, build_min_gb)),
        };
        Self {
            root,
            build,
            policy,
        }
    }

    pub fn build(self) -> Option<DiskFloor> {
        self.build
    }

    pub fn target(self, target: Option<DiskSample>) -> DiskFloor {
        let Some(sample) = target else {
            return self.root;
        };
        let target =
            DiskFloor::for_sample(sample, self.policy.floor_for(Some(sample.filesystem_id)));
        if let Some(floor) = [Some(self.root), self.build]
            .into_iter()
            .flatten()
            .find(|floor| floor.filesystem_id == target.filesystem_id)
        {
            return DiskFloor {
                free_gb: floor.free_gb.min(target.free_gb),
                ..floor
            };
        }
        if self.root.filesystem_id.is_none() && self.build.is_none() {
            return DiskFloor {
                free_gb: self.root.free_gb.min(target.free_gb),
                ..target
            };
        }
        target
    }

    pub fn other_hold(self, target: DiskFloor) -> Option<DiskFloor> {
        [Some(self.root), self.build]
            .into_iter()
            .flatten()
            .find(|floor| floor.filesystem_id != target.filesystem_id && floor.hold(0).is_some())
    }

    fn launch_hold(self, reserve_gb: u64) -> Option<PressureHold> {
        let target = self.build.unwrap_or(self.root);
        self.other_hold(target)
            .and_then(|floor| floor.hold(0))
            .or_else(|| target.hold(reserve_gb))
    }
}

/// Compare a reading with the governor floor plus one launch's target estimate.
/// A zero reserve restores the job floor; a zero governor floor disables disk
/// admission, preserving the existing operator kill switch.
#[must_use]
pub fn disk_hold(free_gb: f64, min_gb: u64, reserve_gb: u64) -> Option<PressureHold> {
    disk_hold_on(free_gb, min_gb, reserve_gb, None)
}

pub fn disk_hold_on(
    free_gb: f64,
    min_gb: u64,
    reserve_gb: u64,
    filesystem_id: Option<u64>,
) -> Option<PressureHold> {
    (min_gb != 0 && disk_below_floor(free_gb, min_gb.saturating_add(reserve_gb))).then_some(
        PressureHold::DiskPressure {
            filesystem_id,
            free_gb,
            min_gb,
            reserve_gb,
        },
    )
}

// Cache reclamation is independent of admission: it starts before builds hold.
pub fn pressure_state(previous: bool, used_percent: u8, high: u8, low: u8) -> bool {
    if previous {
        used_percent > low
    } else {
        used_percent >= high
    }
}

/// Free GiB above the admission floor at which reclaim already counts as
/// under pressure: the band between "launches are held" and "launches are
/// about to be held", so reclaim starts before the hold, not after.
const RECLAIM_FLOOR_MARGIN_GB: u64 = 10;

/// Whether `available_bytes` is under the launch admission floor plus the
/// reclaim margin. A floor of 0 disables the gate, as it does for admission.
pub fn free_floor_pressure(available_bytes: u64, floor_gb: u64) -> bool {
    if floor_gb == 0 {
        return false;
    }
    let threshold_bytes = floor_gb
        .saturating_add(RECLAIM_FLOOR_MARGIN_GB)
        .saturating_mul(1 << 30);
    available_bytes < threshold_bytes
}

/// Reclaim pressure: the used-percent watermarks or the free-GB floor, whichever
/// triggers first, including the operator's independent cache watermark.
pub fn reclaim_pressure_state(
    previous: bool,
    stats: &SandboxFilesystemStats,
    config: &rsi_common::sandbox_storage::SandboxBuildCacheReclaimConfig,
    floor_gb: u64,
    watermark_gib: u64,
) -> bool {
    pressure_state(
        previous,
        stats.used_percent,
        config.high_watermark_pct,
        config.low_watermark_pct,
    ) || free_floor_pressure(stats.available_bytes, floor_gb)
        || cache_watermark_pressure(stats.available_bytes, watermark_gib)
}

pub fn cache_watermark_pressure(available_bytes: u64, watermark_gib: u64) -> bool {
    available_bytes < watermark_gib.saturating_mul(1 << 30)
}

/// The reclaim pass's pressure, kept in two parts (#1118).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReclaimPressure {
    /// The hysteresis flag: the used-percent watermarks (high to latch, low to
    /// release), the floor margin and the operator's cache watermark. Only this
    /// part is stored between passes and read back as `previous`.
    pub latched: bool,
    /// Whether this pass reclaims past the idle TTLs: the latched flag, or free
    /// space under the need of a job the disk floor holds. The need is working
    /// pressure for the pass that reads it and nothing more, so reclaim stops
    /// where the job would be admitted, and once the job is admitted or its
    /// need expires no trace of it is left to keep a host between the
    /// watermarks reclaiming down to the low one.
    pub working: bool,
}

/// What one reclaim pass reads its pressure from.
#[derive(Clone, Copy, Debug)]
pub struct ReclaimPressureInputs {
    pub config: rsi_common::sandbox_storage::SandboxBuildCacheReclaimConfig,
    pub floor_gb: u64,
    /// The operator's `cache_reclaim_min_free_gib`, a latching trigger.
    pub configured_watermark_gib: u64,
    /// Free GiB the jobs held on this filesystem need (0 when none): working
    /// pressure only, never latched.
    pub demand_gib: u64,
}

impl ReclaimPressureInputs {
    /// Read `stats` against the triggers, given the flag stored from the last
    /// reading (`previous_latched`).
    pub fn advance(
        &self,
        previous_latched: bool,
        stats: &SandboxFilesystemStats,
    ) -> ReclaimPressure {
        let latched = reclaim_pressure_state(
            previous_latched,
            stats,
            &self.config,
            self.floor_gb,
            self.configured_watermark_gib,
        );
        ReclaimPressure {
            latched,
            working: latched || cache_watermark_pressure(stats.available_bytes, self.demand_gib),
        }
    }
}

/// One filesystem's identity (`st_dev`) and usage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FilesystemReading {
    pub filesystem_id: u64,
    pub stats: SandboxFilesystemStats,
}

/// The filesystem holding `path`, or `None` when it cannot be read (a missing
/// path, a failed `statvfs`, a host without `st_dev`).
#[cfg(unix)]
#[must_use]
pub fn filesystem_reading(path: &std::path::Path) -> Option<FilesystemReading> {
    let filesystem_id = rsi_common::disk_filesystem::sample_existing_directory(path)
        .ok()?
        .filesystem_id;
    let stats = nix::sys::statvfs::statvfs(path).ok()?;
    #[allow(clippy::unnecessary_cast)] // statvfs field widths differ per target
    let fragment_size = stats.fragment_size() as u64;
    #[allow(clippy::unnecessary_cast)]
    let total_bytes = (stats.blocks() as u64).saturating_mul(fragment_size);
    #[allow(clippy::unnecessary_cast)]
    let available_bytes = (stats.blocks_available() as u64).saturating_mul(fragment_size);
    if total_bytes == 0 {
        return None;
    }
    let used_bytes = total_bytes.saturating_sub(available_bytes);
    let used_percent = ((u128::from(used_bytes) * 100) / u128::from(total_bytes)) as u8;
    Some(FilesystemReading {
        filesystem_id,
        stats: SandboxFilesystemStats {
            total_bytes,
            available_bytes,
            used_bytes,
            used_percent,
        },
    })
}

/// Portable fallback: no filesystem identity, so every caller keeps the
/// sandbox filesystem's flag.
#[cfg(not(unix))]
#[must_use]
pub fn filesystem_reading(_path: &std::path::Path) -> Option<FilesystemReading> {
    None
}

/// The `st_dev` of the filesystem holding `path`; `None` when unreadable or
/// on a host without one.
#[must_use]
pub fn filesystem_id(path: &std::path::Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        std::fs::metadata(path).ok().map(|meta| meta.dev())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// #6641: reclaim pressure judged per filesystem. The sandbox reclaim pass
/// computes one flag from the sandbox filesystem (`/` on the hub); the lander's
/// warm slots and the target pools can live on another volume (the build
/// volume) whose own use is low, and that flag alone removed them 16-24 times a
/// day. [`VolumePressure::for_path`] keeps the flag for anything on the sandbox
/// filesystem; on a different filesystem it also requires that filesystem to be
/// under reclaim pressure by the same watermarks and floors. It never adds
/// pressure the sandbox flag does not have, and a path whose filesystem cannot
/// be read keeps the sandbox flag, exactly as before.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VolumePressure {
    host_pressure: bool,
    host_filesystem: Option<u64>,
    high_watermark_pct: u8,
    low_watermark_pct: u8,
    floors: DiskFloorPolicy,
    watermark_gib: u64,
}

impl VolumePressure {
    /// `host_pressure` is the sandbox filesystem's reclaim flag and
    /// `host_filesystem` that filesystem's id; the watermarks and floors are the
    /// ones that flag was computed with.
    #[must_use]
    pub fn new(
        host_pressure: bool,
        host_filesystem: Option<u64>,
        config: &rsi_common::sandbox_storage::SandboxBuildCacheReclaimConfig,
        floors: DiskFloorPolicy,
        watermark_gib: u64,
    ) -> Self {
        Self {
            host_pressure,
            host_filesystem,
            high_watermark_pct: config.high_watermark_pct,
            low_watermark_pct: config.low_watermark_pct,
            floors,
            watermark_gib,
        }
    }

    /// The sandbox flag for every path (no filesystem is told apart).
    #[must_use]
    pub fn host_only(host_pressure: bool) -> Self {
        Self {
            host_pressure,
            host_filesystem: None,
            high_watermark_pct: 0,
            low_watermark_pct: 0,
            floors: DiskFloorPolicy::new(0, 0, None, None),
            watermark_gib: 0,
        }
    }

    /// The sandbox filesystem's own flag.
    #[must_use]
    pub fn host_pressure(&self) -> bool {
        self.host_pressure
    }

    /// Whether reclaim may treat what `path` holds as under disk pressure.
    #[must_use]
    pub fn for_path(&self, path: &std::path::Path) -> bool {
        if self.host_filesystem.is_none() {
            return self.host_pressure;
        }
        self.judge(filesystem_reading(path))
    }

    /// [`Self::for_path`] for a reading taken by the caller. A filesystem other
    /// than the sandbox's keeps its own hysteresis (the flag stays on until its
    /// use falls to the low watermark), so a volume under real pressure is
    /// freed as far as the sandbox filesystem would be.
    #[must_use]
    pub fn judge(&self, reading: Option<FilesystemReading>) -> bool {
        let separate = match (self.host_filesystem, reading) {
            (Some(host), Some(reading)) if reading.filesystem_id != host => Some(reading),
            _ => None,
        };
        let Some(reading) = separate else {
            return self.host_pressure;
        };
        let mut states = volume_states()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = states.get(&reading.filesystem_id).copied().unwrap_or(false);
        let volume =
            pressure_state(
                previous,
                reading.stats.used_percent,
                self.high_watermark_pct,
                self.low_watermark_pct,
            ) || free_floor_pressure(
                reading.stats.available_bytes,
                self.floors.floor_for(Some(reading.filesystem_id)),
            ) || cache_watermark_pressure(reading.stats.available_bytes, self.watermark_gib);
        if states.len() >= VOLUME_STATES_MAX && !states.contains_key(&reading.filesystem_id) {
            states.clear();
        }
        states.insert(reading.filesystem_id, volume);
        self.host_pressure && volume
    }
}

/// Distinct filesystems whose hysteresis is remembered; past it the memory
/// starts over (a forgotten volume starts unpressured, then follows its use).
const VOLUME_STATES_MAX: usize = 32;

fn volume_states() -> &'static std::sync::Mutex<std::collections::BTreeMap<u64, bool>> {
    static STATES: std::sync::OnceLock<std::sync::Mutex<std::collections::BTreeMap<u64, bool>>> =
        std::sync::OnceLock::new();
    STATES.get_or_init(Default::default)
}

/// Select the minute cache pass from live policy, including between full passes.
/// A failed filesystem reading leaves the ordinary finished-worker pass in place.
pub fn cache_maintenance_trigger(
    runtime: &crate::config::RuntimeConfig,
    available_bytes: Option<u64>,
) -> &'static str {
    use std::sync::atomic::Ordering;
    let watermark = runtime.cache_reclaim_min_free_gib.load(Ordering::Relaxed);
    if runtime.sandbox_build_cache_reclaim_snapshot().enabled
        && available_bytes.is_some_and(|bytes| cache_watermark_pressure(bytes, watermark))
    {
        "periodic"
    } else {
        "finished_workers"
    }
}

/// Project preview recovery onto consistent byte and percentage readings.
pub fn simulated_filesystem_after(
    before: SandboxFilesystemStats,
    reclaimed_bytes: u64,
) -> SandboxFilesystemStats {
    let available_bytes = before
        .available_bytes
        .saturating_add(reclaimed_bytes)
        .min(before.total_bytes);
    let used_bytes = before.total_bytes.saturating_sub(available_bytes);
    let used_percent = ((u128::from(used_bytes) * 100) / u128::from(before.total_bytes)) as u8;
    SandboxFilesystemStats {
        total_bytes: before.total_bytes,
        available_bytes,
        used_bytes,
        used_percent,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_minute_pass_reads_live_watermark_and_enable_policy() {
        let runtime = crate::config::RuntimeConfig::from_config(&crate::config::Config::default());
        assert_eq!(
            cache_maintenance_trigger(&runtime, Some(105 * (1 << 30))),
            "periodic"
        );
        assert_eq!(
            cache_maintenance_trigger(&runtime, Some(110 * (1 << 30))),
            "finished_workers"
        );
        assert_eq!(
            cache_maintenance_trigger(&runtime, None),
            "finished_workers"
        );
        runtime
            .update_field("cache_reclaim_min_free_gib", &serde_json::json!(0))
            .unwrap();
        assert_eq!(
            cache_maintenance_trigger(&runtime, Some(105 * (1 << 30))),
            "finished_workers"
        );
        runtime
            .update_field("cache_reclaim_min_free_gib", &serde_json::json!(120))
            .unwrap();
        assert_eq!(
            cache_maintenance_trigger(&runtime, Some(115 * (1 << 30))),
            "periodic"
        );
        runtime
            .update_field(
                "sandbox_build_cache_reclaim_enabled",
                &serde_json::json!(false),
            )
            .unwrap();
        assert_eq!(
            cache_maintenance_trigger(&runtime, Some(105 * (1 << 30))),
            "finished_workers"
        );
    }

    #[test]
    fn own_target_reuse_requires_the_full_physical_floor() {
        let gib = 1_073_741_824;
        for free in [28.3, 28.0, 27.999, (30.0 * GIB - 1.0) / GIB] {
            assert_eq!(own_target_credit_gb(free, 30, 22 * gib), 0.0);
        }
        assert_eq!(own_target_credit_gb(30.0, 30, 8 * gib), 2.0);
        assert_eq!(own_target_credit_gb(31.0, 30, 22 * gib), 2.0);
        assert_eq!(own_target_credit_gb(31.0, 30, gib), 0.25);
        assert_eq!(own_target_credit_gb(31.0, 30, 0), 0.0);
        assert_eq!(own_target_credit_gb(0.5, 1, 8 * gib), 0.0);
        assert_eq!(own_target_credit_gb(1.0, 1, 8 * gib), 0.5);
        assert_eq!(own_target_credit_gb(1.0, 0, 8 * gib), 0.0);
        assert_eq!(own_target_credit_gb(f64::NAN, 30, 8 * gib), 0.0);
        assert_eq!(own_target_credit_gb(f64::MAX, 30, 8 * gib), 2.0);
        assert_eq!(own_target_credit_gb(f64::INFINITY, 30, 8 * gib), 0.0);
    }

    #[test]
    fn disk_floor_is_a_strict_less_than() {
        assert!(disk_below_floor(29.9, 30));
        let just_below = (30.0 * GIB - 1.0) / GIB;
        assert!(disk_below_floor(just_below, 30));
        assert_eq!(
            PressureHold::DiskPressure {
                filesystem_id: None,
                free_gb: just_below,
                min_gb: 30,
                reserve_gb: 0
            }
            .detail(),
            "held for disk pressure: 30.0 GiB (32212254719 bytes) free on /, floor 30 GiB (32212254720 bytes); the work starts once space is freed"
        );
        assert!(!disk_below_floor(30.0, 30));
        assert!(!disk_below_floor(500.0, 30));
    }

    /// #163: the build floor reports 29 GiB against a 30 GiB floor as closed
    /// (the cargo-slot wait), and keeps the floor visible when it is open.
    #[test]
    fn build_disk_floor_reports_the_effective_threshold_and_its_margin() {
        let closed = build_disk_floor(29.0, 30);
        assert_eq!(
            (closed.min_free_gb, closed.free_gb, closed.open),
            (30, Some(29.0), false)
        );
        let open = build_disk_floor(30.0, 30);
        assert_eq!(
            (open.min_free_gb, open.free_gb, open.open),
            (30, Some(30.0), true)
        );
        assert!(
            build_disk_floor(1.0, 0).open,
            "a zero floor disables the gate"
        );
        let unreadable = build_disk_floor(f64::MAX, 30);
        assert_eq!((unreadable.free_gb, unreadable.open), (None, true));
    }

    fn filesystem_sample(filesystem_id: u64, free_gb: u64) -> FilesystemReading {
        FilesystemReading {
            filesystem_id,
            stats: SandboxFilesystemStats {
                total_bytes: 200 << 30,
                available_bytes: free_gb << 30,
                used_bytes: (200 - free_gb) << 30,
                used_percent: ((200 - free_gb) / 2) as u8,
            },
        }
    }

    #[test]
    fn build_disk_status_reports_distinct_filesystems_and_their_margins() {
        let volume = std::path::Path::new("/build-volume");
        let report = build_disk_status_for(Some(volume), 80, 100, |path| {
            Some(if path == volume {
                filesystem_sample(2, 99)
            } else {
                filesystem_sample(1, 81)
            })
        });
        assert_eq!(
            report.filesystems,
            [
                BuildDiskFloorV1 {
                    filesystem: "/".into(),
                    filesystem_id: Some(1),
                    min_free_gb: 80,
                    free_gb: Some(81.0),
                    open: true,
                    unreadable: false,
                },
                BuildDiskFloorV1 {
                    filesystem: volume.display().to_string(),
                    filesystem_id: Some(2),
                    min_free_gb: 100,
                    free_gb: Some(99.0),
                    open: false,
                    unreadable: false,
                },
            ]
        );
        assert_eq!(report.root, report.filesystems[0]);
    }

    #[test]
    fn build_disk_status_reports_one_floor_for_a_shared_filesystem() {
        let report =
            build_disk_status_for(Some(std::path::Path::new("/build-volume")), 80, 30, |_| {
                Some(filesystem_sample(1, 60))
            });
        assert_eq!(
            report.filesystems,
            [BuildDiskFloorV1 {
                filesystem: "/".into(),
                filesystem_id: Some(1),
                min_free_gb: 30,
                free_gb: Some(60.0),
                open: true,
                unreadable: false,
            }]
        );
    }

    #[test]
    fn root_only_and_shared_filesystems_honor_30_gib_and_saved_zero() {
        let root = DiskFloor {
            filesystem_id: Some(1),
            free_gb: 60.0,
            min_gb: 80,
        };
        let shared = DiskSample {
            filesystem_id: 1,
            free_bytes: 60 << 30,
        };
        for build in [None, Some(shared)] {
            for floor in [30, 0] {
                let floors = BuildDiskFloors::new(root, floor, build);
                assert_eq!(floors.root.min_gb, floor);
                assert_eq!(floors.launch_hold(8), None);
                assert_eq!(floors.target(Some(shared)).hold(0), None);
            }
        }
        let full_root = DiskFloor {
            free_gb: 0.0,
            ..root
        };
        assert_eq!(
            BuildDiskFloors::new(full_root, 0, None).launch_hold(8),
            None
        );
    }

    #[test]
    fn reclaim_pressure_uses_the_floor_of_the_filesystem_at_95_gib() {
        let config = rsi_common::sandbox_storage::SandboxBuildCacheReclaimConfig {
            enabled: true,
            ttl_secs: 3600,
            interval_secs: 600,
            high_watermark_pct: 85,
            low_watermark_pct: 75,
            max_candidates: 16,
        };
        let (root_id, build_id) = (793201, 793202);
        let floors = DiskFloorPolicy::new(80, 100, Some(root_id), Some(build_id));
        let root = filesystem_sample(root_id, 95);
        let build = filesystem_sample(build_id, 95);
        assert!(!reclaim_pressure_state(
            false,
            &root.stats,
            &config,
            floors.floor_for(Some(root_id)),
            0
        ));
        let pool = VolumePressure::new(true, Some(793203), &config, floors, 0);
        assert!(!pool.judge(Some(root)));
        assert!(pool.judge(Some(build)));
    }

    #[test]
    fn launch_reserve_keeps_the_job_floor_and_reports_the_margin() {
        let hold = disk_hold(35.0, 30, 8).unwrap();
        assert_eq!(
            hold,
            PressureHold::DiskPressure {
                filesystem_id: None,
                free_gb: 35.0,
                min_gb: 30,
                reserve_gb: 8
            }
        );
        assert!(
            hold.detail()
                .contains("launch reserve 8 GiB, needed free 38 GiB")
        );
        assert_eq!(disk_hold(38.0, 30, 8), None);
        assert_eq!(disk_hold(35.0, 30, 0), None);
        assert_eq!(
            disk_hold(1.0, 0, 8),
            None,
            "zero governor floor disables disk admission"
        );
        assert_eq!(disk_hold(f64::MAX, 30, 8), None, "unreadable disk admits");
        assert!(build_disk_floor(35.0, 30).open);
        TEST_THERMAL_HOLD.with(|cell| {
            cell.set(Some(Some(ThermalHold {
                temperature_c: 91.0,
                ceiling_c: 85,
            })))
        });
        assert_eq!(launch_hold_now(0, 8).unwrap().reason(), THERMAL);
        TEST_THERMAL_HOLD.with(|cell| cell.set(None));
    }

    fn launch_floors(root_free: f64, build_id: u64, build_free: u64) -> BuildDiskFloors {
        BuildDiskFloors::new(
            DiskFloor {
                filesystem_id: Some(1),
                free_gb: root_free,
                min_gb: 80,
            },
            100,
            Some(DiskSample {
                filesystem_id: build_id,
                free_bytes: build_free << 30,
            }),
        )
    }

    #[test]
    fn launch_reserve_protects_each_filesystem_without_summing_capacity() {
        let build_hold = launch_floors(150.0, 2, 99).launch_hold(8).unwrap();
        assert_eq!(
            build_hold,
            PressureHold::DiskPressure {
                filesystem_id: Some(2),
                free_gb: 99.0,
                min_gb: 100,
                reserve_gb: 8
            }
        );
        assert!(build_hold.detail().contains("free on fs 2"));
        let root_hold = launch_floors(79.0, 2, 600).launch_hold(8).unwrap();
        assert_eq!(
            root_hold,
            PressureHold::DiskPressure {
                filesystem_id: Some(1),
                free_gb: 79.0,
                min_gb: 80,
                reserve_gb: 0
            }
        );
        assert!(root_hold.detail().contains("free on fs 1"));
        assert_eq!(
            launch_floors(106.0, 1, 120).launch_hold(8),
            Some(PressureHold::DiskPressure {
                filesystem_id: Some(1),
                free_gb: 106.0,
                min_gb: 100,
                reserve_gb: 8
            })
        );
        assert_eq!(launch_floors(80.0, 2, 108).launch_hold(8), None);
        assert_eq!(launch_floors(108.0, 1, 108).launch_hold(8), None);
    }

    #[test]
    fn launch_hold_with_unknown_receiving_filesystem_holds_instead_of_using_root() {
        let hold = launch_floors(148.0, u64::MAX, 0).launch_hold(8).unwrap();
        assert_eq!(
            hold,
            PressureHold::DiskPressure {
                filesystem_id: Some(u64::MAX),
                free_gb: 0.0,
                min_gb: 100,
                reserve_gb: 8,
            }
        );
        assert!(hold.detail().contains("free on unknown filesystem"));
    }

    #[test]
    fn thermal_outranks_disk_and_reasons_are_stable() {
        let hot = ThermalHold {
            temperature_c: 91.0,
            ceiling_c: 85,
        };
        TEST_THERMAL_HOLD.with(|cell| cell.set(Some(Some(hot))));
        let hold = hold_now(0).expect("hot host holds");
        assert_eq!(hold.reason(), THERMAL);
        assert!(hold.detail().contains("91.0 C"));
        TEST_THERMAL_HOLD.with(|cell| cell.set(Some(None)));
        assert_eq!(hold_now(0), None, "cool host with the disk gate off admits");
        // A floor no host can meet holds for disk pressure.
        let hold = hold_now(u64::MAX / 2);
        if let Some(PressureHold::DiskPressure { min_gb, .. }) = hold {
            assert_eq!(hold.unwrap().reason(), DISK_PRESSURE);
            assert_eq!(min_gb, u64::MAX / 2);
        } else {
            // A host whose free space cannot be read never holds.
            assert!(disk_free_gb() >= f64::MAX / 2.0);
        }
        TEST_THERMAL_HOLD.with(|cell| cell.set(None));
    }

    fn reading(filesystem_id: u64, used_percent: u8) -> FilesystemReading {
        let total_bytes = 1_000u64 << 30;
        let used_bytes = total_bytes / 100 * u64::from(used_percent);
        FilesystemReading {
            filesystem_id,
            stats: SandboxFilesystemStats {
                total_bytes,
                available_bytes: total_bytes - used_bytes,
                used_bytes,
                used_percent,
            },
        }
    }

    fn judge_for(host_pressure: bool, host: Option<u64>) -> VolumePressure {
        let config = rsi_common::sandbox_storage::SandboxBuildCacheReclaimConfig {
            enabled: true,
            ttl_secs: 3600,
            interval_secs: 600,
            high_watermark_pct: 80,
            low_watermark_pct: 60,
            max_candidates: 16,
        };
        VolumePressure::new(
            host_pressure,
            host,
            &config,
            DiskFloorPolicy::new(0, 20, None, None),
            0,
        )
    }

    /// #6641: `/` at 85% flags pressure; a build volume at 21% is not judged
    /// by it, a build volume at 90% still is, and the sandbox filesystem keeps
    /// the flag.
    #[test]
    fn a_separate_volume_is_judged_by_its_own_use_6641() {
        let judge = judge_for(true, Some(6_641_001));
        assert!(!judge.judge(Some(reading(6_641_002, 21))));
        assert!(judge.judge(Some(reading(6_641_003, 90))));
        assert!(
            judge.judge(Some(reading(6_641_001, 21))),
            "same filesystem keeps the flag"
        );
    }

    /// #6641 invariant (3): an unreadable path, or an unknown sandbox
    /// filesystem, keeps the sandbox flag either way.
    #[test]
    fn an_unresolved_volume_keeps_the_sandbox_flag_6641() {
        for host_pressure in [true, false] {
            assert_eq!(
                judge_for(host_pressure, Some(6_641_011)).judge(None),
                host_pressure
            );
            assert_eq!(
                judge_for(host_pressure, None).judge(Some(reading(6_641_012, 21))),
                host_pressure
            );
            let only = VolumePressure::host_only(host_pressure);
            assert_eq!(only.for_path(std::path::Path::new("/")), host_pressure);
            assert_eq!(
                judge_for(host_pressure, Some(6_641_013))
                    .for_path(std::path::Path::new("/nonexistent/6641/volume")),
                host_pressure
            );
        }
    }

    /// #6641 invariant (2): a full separate volume never adds pressure the
    /// sandbox flag does not have; invariant (1): its own hysteresis keeps
    /// reclaiming until its use reaches the low watermark.
    #[test]
    fn a_separate_volume_never_adds_pressure_and_keeps_hysteresis_6641() {
        let volume = 6_641_022;
        assert!(!judge_for(false, Some(6_641_021)).judge(Some(reading(volume, 95))));
        let judge = judge_for(true, Some(6_641_021));
        assert!(
            judge.judge(Some(reading(volume, 70))),
            "on since the last pass at 95%"
        );
        assert!(
            !judge.judge(Some(reading(volume, 60))),
            "off at the low watermark"
        );
        assert!(
            !judge.judge(Some(reading(volume, 70))),
            "stays off below the high watermark"
        );
        assert!(judge.judge(Some(reading(volume, 80))));
    }

    /// #1118: a held job's need is working pressure for the pass that reads it
    /// and never part of the latched hysteresis flag. At 80% used (between the
    /// default 75/85 watermarks) with free space far above the floor and the
    /// cache watermark, the need alone makes the pass reclaim, ends the moment
    /// free space reaches it, and leaves the flag false throughout.
    #[test]
    fn a_held_jobs_need_is_working_pressure_and_never_latches_1118() {
        const GIB: u64 = 1 << 30;
        let config = rsi_common::sandbox_storage::SandboxBuildCacheReclaimConfig {
            enabled: true,
            ttl_secs: 21_600,
            interval_secs: 3_600,
            high_watermark_pct: 85,
            low_watermark_pct: 75,
            max_candidates: 64,
        };
        let stats = |available_gib: u64| SandboxFilesystemStats {
            total_bytes: 1000 * GIB,
            available_bytes: available_gib * GIB,
            used_bytes: (1000 - available_gib) * GIB,
            used_percent: ((1000 - available_gib) / 10) as u8,
        };
        let inputs = |demand_gib| ReclaimPressureInputs {
            config,
            floor_gb: 30,
            configured_watermark_gib: 0,
            demand_gib,
        };
        // 200 GiB free is 80% used: between the watermarks, far over floor+10.
        let at_80 = stats(200);
        assert_eq!(at_80.used_percent, 80);
        assert_eq!(
            inputs(0).advance(false, &at_80),
            ReclaimPressure {
                latched: false,
                working: false
            },
            "nothing is pressured without a hold"
        );
        // A 201 GiB need makes the pass reclaim, but the flag stays false.
        assert_eq!(
            inputs(201).advance(false, &at_80),
            ReclaimPressure {
                latched: false,
                working: true
            }
        );
        // Once free space reaches the need the pass has no reason to go on, and
        // the unlatched flag does not hold it there at 80% used.
        assert_eq!(
            inputs(201).advance(false, &stats(201)),
            ReclaimPressure {
                latched: false,
                working: false
            }
        );
        // After the job is admitted the need is gone: still nothing latched.
        assert_eq!(
            inputs(0).advance(false, &at_80),
            ReclaimPressure {
                latched: false,
                working: false
            }
        );
        // The hysteresis of real pressure is untouched: a flag latched earlier
        // (used% crossed the high watermark) holds until the low watermark.
        assert_eq!(
            inputs(0).advance(true, &at_80),
            ReclaimPressure {
                latched: true,
                working: true
            }
        );
        assert!(
            !inputs(0).advance(true, &stats(260)).latched,
            "74% is below the low watermark"
        );
        // A configured cache watermark still latches, as it always did.
        let mut watermark = inputs(0);
        watermark.configured_watermark_gib = 210;
        assert!(watermark.advance(false, &at_80).latched);
    }

    fn fake_disk(filesystem_id: u64, free_gib: u64) -> DiskSample {
        DiskSample {
            filesystem_id,
            free_bytes: free_gib << 30,
        }
    }

    fn fake_paths() -> ReceiverPaths {
        ReceiverPaths {
            data: "/srv/rsi/.rsi".into(),
            sandbox: "/srv/rsi/.rsi/sandboxes".into(),
        }
    }

    fn fake_receivers(root: DiskSample, data: DiskSample, sandbox: DiskSample) -> Receivers {
        Receivers::read_with(&fake_paths(), |path| match path.to_str() {
            Some("/") => Some(root),
            Some("/srv/rsi/.rsi") => Some(data),
            Some("/srv/rsi/.rsi/sandboxes") => Some(sandbox),
            _ => None,
        })
    }

    fn fake_floors(receivers: Receivers) -> BuildDiskFloors {
        BuildDiskFloors::for_receivers(30, receivers.data_free_gb(), receivers)
    }

    /// #8722: root at 12 GiB with the data on its own 90 GiB filesystem admits and reports the data filesystem.
    #[test]
    fn unset_volume_admits_and_reports_the_data_filesystem_when_root_is_low_8722() {
        let receivers = fake_receivers(
            fake_disk(872_201, 12),
            fake_disk(872_202, 90),
            fake_disk(872_202, 90),
        );
        let floors = fake_floors(receivers);
        assert_eq!(floors.launch_hold(8), None);
        assert_eq!(floors.other_hold(floors.target(None)), None);
        let status = receiver_status(30, &fake_paths(), receivers);
        assert_eq!(
            status.filesystems,
            [BuildDiskFloorV1 {
                filesystem: "/srv/rsi/.rsi".into(),
                filesystem_id: Some(872_202),
                min_free_gb: 30,
                free_gb: Some(90.0),
                open: true,
                unreadable: false,
            }]
        );
        assert_eq!(status.root, status.filesystems[0]);
    }

    /// #8722: root at 90 GiB with the data filesystem at 12 GiB holds, and the hold names the data directory and its reading.
    #[test]
    fn unset_volume_holds_and_names_the_data_filesystem_when_it_is_low_8722() {
        let receivers = fake_receivers(
            fake_disk(872_211, 90),
            fake_disk(872_212, 12),
            fake_disk(872_212, 12),
        );
        let floors = fake_floors(receivers);
        let hold = floors
            .launch_hold(0)
            .expect("the data filesystem is below its floor");
        assert_eq!(
            hold,
            PressureHold::DiskPressure {
                filesystem_id: Some(872_212),
                free_gb: 12.0,
                min_gb: 30,
                reserve_gb: 0,
            }
        );
        assert!(
            hold.detail()
                .contains("free on /srv/rsi/.rsi, floor 30 GiB"),
            "{}",
            hold.detail()
        );
        let status = receiver_status(30, &fake_paths(), receivers);
        assert_eq!(
            (
                status.root.filesystem.as_str(),
                status.root.free_gb,
                status.root.open
            ),
            ("/srv/rsi/.rsi", Some(12.0), false)
        );
    }

    /// #8722: a data directory that shares `/`'s filesystem keeps the single `/` row of a one-disk host.
    #[test]
    fn unset_volume_on_one_disk_reports_one_root_row_8722() {
        let receivers = fake_receivers(
            fake_disk(872_221, 50),
            fake_disk(872_221, 50),
            fake_disk(872_221, 50),
        );
        let status = receiver_status(30, &fake_paths(), receivers);
        assert_eq!(status.filesystems.len(), 1);
        assert_eq!(
            (
                status.root.filesystem.as_str(),
                status.root.free_gb,
                status.root.open
            ),
            ("/", Some(50.0), true)
        );
    }

    /// #8722: a sandbox base on another filesystem is a second receiver: its target is charged the launch reserve, and either receiver below its floor holds.
    #[test]
    fn a_sandbox_base_on_another_filesystem_is_judged_against_its_own_floor_8722() {
        let on_root = fake_receivers(
            fake_disk(872_231, 34),
            fake_disk(872_232, 90),
            fake_disk(872_231, 34),
        );
        let floors = fake_floors(on_root);
        assert_eq!(
            floors.launch_hold(8),
            Some(PressureHold::DiskPressure {
                filesystem_id: Some(872_231),
                free_gb: 34.0,
                min_gb: 30,
                reserve_gb: 8,
            }),
            "the target on the sandbox filesystem needs the floor plus the reserve"
        );
        assert_eq!(floors.launch_hold(0), None);
        let status = receiver_status(30, &fake_paths(), on_root);
        let rows: Vec<_> = status
            .filesystems
            .iter()
            .map(|row| (row.filesystem.as_str(), row.free_gb, row.open))
            .collect();
        assert_eq!(
            rows,
            [("/srv/rsi/.rsi", Some(90.0), true), ("/", Some(34.0), true)]
        );
        let data_low = fake_floors(fake_receivers(
            fake_disk(872_233, 90),
            fake_disk(872_234, 12),
            fake_disk(872_233, 90),
        ));
        assert_eq!(
            data_low.launch_hold(8),
            Some(PressureHold::DiskPressure {
                filesystem_id: Some(872_234),
                free_gb: 12.0,
                min_gb: 30,
                reserve_gb: 0,
            })
        );
    }

    /// #8722: health reads each receiving filesystem: data on its own volume with the sandbox base on `/` yields two readings, each paired from one filesystem; a sandbox sharing the data volume yields one.
    #[test]
    fn health_reads_the_sandbox_filesystem_when_it_is_not_the_data_volume_8722() {
        let capacity = |sandbox_id: u64| {
            move |path: &std::path::Path| match path.to_str() {
                Some("/") => Some(1),
                Some("/srv/rsi/.rsi") => Some(2),
                Some("/srv/rsi/.rsi/sandboxes") => Some(sandbox_id),
                _ => None,
            }
        };
        let usage = |path: &std::path::Path| match path.to_str() {
            Some("/srv/rsi/.rsi") => Some((Some(10.0), 90.0)),
            Some("/srv/rsi/.rsi/sandboxes") => Some((Some(96.0), 6.0)),
            _ => None,
        };
        let split = health_disk_with(&fake_paths(), usage, capacity(1));
        assert_eq!(
            split.data,
            DiskUsage {
                used_pct: Some(10.0),
                free_gb: Some(90.0),
                on_root: false
            }
        );
        assert_eq!(
            split.sandbox,
            Some(DiskUsage {
                used_pct: Some(96.0),
                free_gb: Some(6.0),
                on_root: true
            })
        );
        assert_eq!(
            health_disk_with(&fake_paths(), usage, capacity(2)).sandbox,
            None
        );
    }

    /// #9130: a sandbox base not created yet is read from its nearest existing ancestor's filesystem, and a low reading comes back on its own.
    #[test]
    fn a_missing_sandbox_base_reads_its_existing_ancestor_filesystem_9130() {
        let resolve = |path: &std::path::Path| match path.to_str() {
            Some("/srv/rsi/.rsi/sandboxes") => std::path::PathBuf::from("/mnt/other"),
            _ => path.to_path_buf(),
        };
        let usage = |path: &std::path::Path| match path.to_str() {
            Some("/srv/rsi/.rsi") => Some((Some(10.0), 90.0)),
            Some("/mnt/other") => Some((Some(96.0), 6.0)),
            _ => None,
        };
        let capacity = |path: &std::path::Path| match path.to_str() {
            Some("/") => Some(1),
            Some("/srv/rsi/.rsi") => Some(2),
            Some("/mnt/other") => Some(3),
            _ => None,
        };
        let health = health_disk_resolving(&fake_paths(), resolve, usage, capacity);
        assert_eq!(
            health.sandbox,
            Some(DiskUsage {
                used_pct: Some(96.0),
                free_gb: Some(6.0),
                on_root: false
            })
        );
        let identity = |path: &std::path::Path| path.to_path_buf();
        assert_eq!(
            health_disk_resolving(&fake_paths(), identity, usage, capacity),
            health_disk_with(&fake_paths(), usage, capacity)
        );
    }

    /// #9130: a real missing directory under a temp dir reads the ancestor's usage, a present directory reads as before.
    #[cfg(unix)]
    #[test]
    fn statvfs_usage_of_a_missing_directory_is_its_ancestors_9130() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("sandboxes/not/yet");
        let resolved = rsi_common::disk_filesystem::receiving_path(&missing).unwrap();
        assert_eq!(resolved, dir.path());
        assert!(statvfs_usage(&missing).is_none());
        let ancestor = statvfs_usage(resolved);
        assert!(ancestor.is_some());
        assert_eq!(
            rsi_common::disk_filesystem::receiving_path(dir.path()).unwrap(),
            dir.path()
        );
    }

    /// #8722: a sandbox base sharing the data filesystem is one receiver at the smaller reading.
    #[test]
    fn receivers_on_one_filesystem_coalesce_to_the_smaller_reading_8722() {
        let receivers = fake_receivers(
            fake_disk(872_241, 90),
            fake_disk(872_242, 90),
            fake_disk(872_242, 20),
        );
        let hold = fake_floors(receivers).launch_hold(0);
        assert!(matches!(
            hold,
            Some(PressureHold::DiskPressure { filesystem_id: Some(872_242), free_gb, .. }) if free_gb == 20.0
        ));
        assert_eq!(
            receiver_status(30, &fake_paths(), receivers)
                .filesystems
                .len(),
            1
        );
    }

    /// #8722: a receiver that cannot be read holds and is shown closed, never open on an unknown reading.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_receiver_holds_and_reports_closed_8722() {
        let receivers = Receivers::read_with(&fake_paths(), |path| match path.to_str() {
            Some("/srv/rsi/.rsi") => None,
            _ => Some(fake_disk(872_251, 90)),
        });
        assert_eq!(receivers.data, Some(UNREADABLE));
        assert!(fake_floors(receivers).launch_hold(0).is_some());
        let status = receiver_status(30, &fake_paths(), receivers);
        assert_eq!(
            (
                status.root.filesystem_id,
                status.root.free_gb,
                status.root.open
            ),
            (None, None, false)
        );
    }
}
