//! #9023: A manager without worktree custody gets a private session root so no project or home directory needs a write grant.

use crate::config::RuntimeConfig;
use crate::error::{DaemonError, Result};
use crate::sandbox::custody::CustodyEffectPermit;
use nix::fcntl::{OFlag, open, openat, renameat};
use nix::sys::stat::{Mode, SFlag, fchmod, fstat, mkdirat};
use nix::unistd::{UnlinkatFlags, mkdir, unlinkat};
use rsi_common::identity::{SESSION_TEMP_DIR_NAME, SESSION_TEMP_IS_EXTERNAL, session_temp_root};
use rsi_common::worker_fs_isolation::WorkerFsIsolationMode;
use std::ffi::OsString;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, LazyLock, Mutex as StdMutex};
use tokio::process::Command;

// `mode_t` is `u32` on Linux but `u16` on macOS/BSD; type this from the
// platform's actual `libc::mode_t` alias instead of hardcoding a width so it
// matches both `fchmod`'s parameter type and `stat.st_mode`'s field type on
// every target.
const PRIVATE_DIRECTORY_MODE: nix::libc::mode_t = 0o700;
const TMPFS_MAGIC: i64 = 0x0102_1994;
/// The build settings a session's shell received, read back for its job
/// units (`agent_jobs`). Kept at the authenticated sandbox root, outside
/// disposable Cargo output. Only names in [`RECORDED_BUILD_ENV`] are honoured.
pub const BUILD_ENV_RECORD: &str = ".rsi-build-env.json";
/// Every variable [`SandboxExecutionScratch::stamp_build_env`] may set.
pub const RECORDED_BUILD_ENV: &[&str] = &[
    "SEED_TARGET_POOL_ROOT",
    "SEED_BUILD_VOLUME_DIR",
    "CARGO_BUILD_JOBS",
    "CARGO_PROFILE_DEV_DEBUG",
    "CARGO_PROFILE_TEST_DEBUG",
    "CARGO_INCREMENTAL",
    "RUSTC_WRAPPER",
    "SEED_BUILD_SLOTS",
    "SEED_BUILD_SLOT_ROOT",
    "SEED_BUILD_SCCACHE",
    "SCCACHE_CACHE_SIZE",
    "SCCACHE_DIR",
    "SCCACHE_SERVER_UDS",
    "SCCACHE_CLIENT_SIDE",
];
const RAMFS_MAGIC: i64 = 0x8584_58f6;
const POOL_FENCED_ENV: &str = "SEED_TARGET_POOL_FENCED";
const SEED_GIT_PROBE_BOUND: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxExecutionScratch {
    root: PathBuf,
    manager: Option<(PathBuf, String)>,
    target: PathBuf,
    temp: PathBuf,
    root_identity: PinnedDirectory,
    target_identity: PinnedDirectory,
    temp_identity: PinnedDirectory,
    build_env: Option<AgentBuildEnvironment>,
    /// The custody-recorded Git common directory of the sandbox's repository
    /// (#2746); the trusted anchor for the Git paths a provider may write.
    git_common_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AgentBuildEnvironment {
    jobs: u32,
    line_tables_only: bool,
    worker: bool,
    wrapper: Option<PathBuf>,
    slots: u32,
    sccache: Option<PathBuf>,
    cache_gib: u32,
    /// Operator setting `target_pool_keep`: warm pools `target-pool` keeps.
    pool_keep: u64,
    // #8881: under `worker_fs_isolation = enforce` the host seeder builds no worker tree.
    fenced: bool,
}

impl AgentBuildEnvironment {
    fn from_runtime(runtime: &RuntimeConfig, worker: bool) -> Self {
        let cache_enabled = runtime.agent_build_sccache_enabled.load(Ordering::Relaxed);
        Self {
            jobs: runtime.agent_build_jobs.load(Ordering::Relaxed),
            line_tables_only: runtime.agent_build_line_tables_only.load(Ordering::Relaxed),
            worker,
            wrapper: installed_build_wrapper(),
            slots: runtime.agent_build_slots.load(Ordering::Relaxed),
            sccache: cache_enabled
                .then(|| executable_on_path("sccache"))
                .flatten(),
            cache_gib: runtime
                .agent_build_sccache_cache_gib
                .load(Ordering::Relaxed),
            pool_keep: runtime.target_pool_keep.load(Ordering::Relaxed),
            fenced: cfg!(target_os = "linux")
                && runtime.worker_fs_isolation() == WorkerFsIsolationMode::Enforce,
        }
    }

    // #8881: `target-pool` reads this and never builds or records a sandbox checkout.
    fn stamp_pool_fence(&self, command: &mut std::process::Command) {
        if self.fenced {
            command.env(POOL_FENCED_ENV, "1");
        } else {
            command.env_remove(POOL_FENCED_ENV);
        }
    }

    /// The daemon-owned build settings: `Some(value)` is set, `None` is removed from
    /// an inherited environment.
    fn env_values(&self) -> Vec<(&'static str, Option<String>)> {
        let home = Some(rsi_common::identity::home());
        let cache = home.as_deref().filter(|_| self.sccache.is_some()).and_then(|home| {
            match rsid_core::build_volume::prepare_worker_cache(home) {
                Ok(cache) => Some(cache),
                Err(error) => {
                    tracing::warn!(%error, "worker compiler cache unavailable; compiling uncached");
                    None
                }
            }
        });
        self.env_values_with_cache(home.as_deref(), cache.as_ref())
    }

    fn env_values_with_cache(
        &self,
        home: Option<&Path>,
        cache: Option<&rsid_core::build_volume::WorkerCachePaths>,
    ) -> Vec<(&'static str, Option<String>)> {
        let build = self;
        let path = |path: &Path| Some(path.display().to_string());
        let sccache = build.sccache.as_deref().filter(|_| cache.is_some());
        let mut values = vec![
            ("CARGO_BUILD_JOBS", Some(build.jobs.to_string())),
            (
                "CARGO_PROFILE_DEV_DEBUG",
                build
                    .line_tables_only
                    .then(|| "line-tables-only".to_string()),
            ),
            (
                "CARGO_INCREMENTAL",
                (build.worker || build.sccache.is_some()).then(|| "0".to_string()),
            ),
        ];
        if let Some(volume) = rsid_core::build_volume::root() {
            values.push(("SEED_BUILD_VOLUME_DIR", path(&volume)));
            values.push(("SEED_TARGET_POOL_ROOT", path(&volume.join("target-pool"))));
        }
        if build.worker {
            // #1296: the stripped test profile is a Linux-only worker override;
            // macOS targets keep full debug info in their test builds, so the
            // stamp must not carry the variable there. This is the one source
            // of truth: launchd tuning and the scoped runner's passthrough
            // both follow the record this writes.
            if cfg!(target_os = "linux") {
                values.push(("CARGO_PROFILE_TEST_DEBUG", Some("0".to_string())));
            }
        }
        if let Some(wrapper) = &build.wrapper {
            values.push(("RUSTC_WRAPPER", path(wrapper)));
            values.push(("SEED_BUILD_SLOTS", Some(build.slots.to_string())));
            if let Some(home) = home {
                values.push(("SEED_BUILD_SLOT_ROOT", path(&build_slot_root(home))));
            }
            values.push(("SEED_BUILD_SCCACHE", sccache.and_then(path)));
        } else {
            values.push(("RUSTC_WRAPPER", sccache.and_then(path)));
            values.push(("SEED_BUILD_SCCACHE", None));
        }
        values.extend([
            (
                "SCCACHE_CACHE_SIZE",
                sccache.map(|_| format!("{}G", build.cache_gib)),
            ),
            ("SCCACHE_DIR", cache.and_then(|cache| path(&cache.dir))),
            (
                "SCCACHE_SERVER_UDS",
                cache.and_then(|cache| path(&cache.socket)),
            ),
            ("SCCACHE_CLIENT_SIDE", sccache.map(|_| "1".to_string())),
        ]);
        values
    }
}

fn build_slot_root(seed_home: &Path) -> PathBuf {
    seed_home.join("build-slots")
}

// #8823: the daemon's own spellings of the build paths it stamps, for callers that bind them.
#[derive(Debug, Clone, Default)]
pub struct DaemonBuildPaths {
    pub wrappers: Vec<PathBuf>,
    pub slot_root: Option<PathBuf>,
    pub cache_dir: Option<PathBuf>,
}

#[must_use]
pub fn daemon_build_paths() -> DaemonBuildPaths {
    DaemonBuildPaths {
        wrappers: [installed_build_wrapper(), executable_on_path("sccache")]
            .into_iter()
            .flatten()
            .collect(),
        slot_root: Some(build_slot_root(&rsi_common::identity::home())),
        cache_dir: rsid_core::build_volume::prepare_worker_cache(&rsi_common::identity::data_dir())
            .ok()
            .map(|cache| cache.dir),
    }
}

fn executable_on_path(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = rsi_common::identity::env_var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| {
            candidate
                .metadata()
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

/// How long build admission waits for `target-pool seed` (a real seed takes ~10 s).
const SEED_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

#[cfg(any(test, feature = "test-seam"))]
fn target_pool_scripts_for_test()
-> &'static std::sync::Mutex<std::collections::HashMap<PathBuf, PathBuf>> {
    static SCRIPTS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<PathBuf, PathBuf>>,
    > = std::sync::OnceLock::new();
    SCRIPTS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Substitute one root's next seed command without changing process-global
/// HOME/PATH or invoking the installed pool builder in a launch test.
#[cfg(any(test, feature = "test-seam"))]
pub fn install_target_pool_script_for_test(root: PathBuf, script: PathBuf) {
    target_pool_scripts_for_test()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(root, script);
}

const EXCLUDE_CAP: u64 = 1 << 20;
const GIT_POINTER_CAP: u64 = 16 << 10;

fn planted(path: &Path, why: &str) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("refused {}: {why} (#8881)", path.display()),
    )
}

fn directory_flags() -> OFlag {
    OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW
}

const SYMLINK_HOP_CAP: usize = 40;

// #8936: walk a worker-named path from `/` one physical component at a time and refuse any step that lands inside `forbidden`.
fn resolve_outside(path: &Path, forbidden: &Path, shown: &Path) -> std::io::Result<PathBuf> {
    use std::path::Component;

    let entries = |path: &Path| -> Vec<OsString> {
        path.components()
            .filter_map(|part| match part {
                Component::Normal(name) => Some(name.to_os_string()),
                Component::ParentDir => Some(OsString::from("..")),
                _ => None,
            })
            .rev()
            .collect()
    };
    let mut pending = entries(path);
    let mut current = PathBuf::from("/");
    let mut hops = 0;
    while let Some(name) = pending.pop() {
        if name == ".." {
            current.pop();
            continue;
        }
        current.push(&name);
        if current.starts_with(forbidden) {
            return Err(planted(
                shown,
                "it names a Git directory inside the sandbox",
            ));
        }
        if std::fs::symlink_metadata(&current)?
            .file_type()
            .is_symlink()
        {
            hops += 1;
            if hops > SYMLINK_HOP_CAP {
                return Err(planted(shown, "it follows too many links"));
            }
            let target = std::fs::read_link(&current)?;
            current.pop();
            if target.is_absolute() {
                current = PathBuf::from("/");
            }
            pending.extend(entries(&target));
        }
    }
    Ok(current)
}

// #8936: no component of the path is followed as a link, so a swap after the resolve cannot redirect the open.
fn open_directory_nofollow(path: &Path) -> std::io::Result<OwnedFd> {
    use std::path::Component;

    let mut directory = open(
        "/",
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?;
    for part in path.components() {
        match part {
            Component::RootDir => {}
            Component::Normal(name) => {
                directory = openat(directory.as_fd(), name, directory_flags(), Mode::empty())?;
            }
            _ => return Err(planted(path, "it is not a resolved absolute path")),
        }
    }
    Ok(directory)
}

// #8881: the `.git` pointer is worker-writable: a linked worktree counts only when its `gitdir` points back here.
fn open_git_common_directory(
    root: &Path,
    recorded: Option<&Path>,
) -> std::io::Result<Option<OwnedFd>> {
    use rsid_core::bounded_read::read_text_bounded_nofollow;

    let dot_git = root.join(".git");
    let kind = match std::fs::symlink_metadata(&dot_git) {
        Ok(meta) => meta.file_type(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let canonical_root = std::fs::canonicalize(root)?;
    if kind.is_dir() {
        // #8897: below the opened root, `.git` is one no-follow component, so a swapped path never redirects the write.
        let root_fd = open(
            &canonical_root,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| {
            planted(
                &canonical_root,
                &format!("cannot open the sandbox root: {error}"),
            )
        })?;
        return openat(root_fd.as_fd(), ".git", directory_flags(), Mode::empty())
            .map(Some)
            .map_err(|error| planted(&dot_git, &format!("cannot open the directory: {error}")));
    }
    let common = if kind.is_file() {
        let pointer = read_text_bounded_nofollow(&dot_git, GIT_POINTER_CAP)?;
        let admin = pointer
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("gitdir:"))
            .ok_or_else(|| planted(&dot_git, "it names no Git directory"))?;
        let admin = resolve_outside(
            &canonical_root.join(admin.trim()),
            &canonical_root,
            &dot_git,
        )?;
        let back = read_text_bounded_nofollow(&admin.join("gitdir"), GIT_POINTER_CAP)?;
        if std::fs::canonicalize(admin.join(back.trim()))? != canonical_root.join(".git") {
            return Err(planted(&dot_git, "it names another worktree's directory"));
        }
        admin
            .parent()
            .filter(|parent| parent.file_name().is_some_and(|name| name == "worktrees"))
            .and_then(Path::parent)
            .ok_or_else(|| planted(&dot_git, "it names no linked worktree directory"))?
            .to_path_buf()
    } else {
        return Err(planted(&dot_git, "it is not a directory or a regular file"));
    };
    // #8897: a sandbox's own Git dir is `<root>/.git`; a worktree admin dir beneath the root is the worker's forgery.
    if common.starts_with(&canonical_root) {
        return Err(planted(
            &dot_git,
            "it names a Git directory inside the sandbox",
        ));
    }
    if let Some(recorded) = recorded
        && std::fs::canonicalize(recorded).ok().as_deref() != Some(common.as_path())
    {
        return Err(planted(
            &dot_git,
            "it names a Git directory custody did not record",
        ));
    }
    open_directory_nofollow(&common)
        .map(Some)
        .map_err(|error| planted(&common, &format!("cannot open the directory: {error}")))
}

fn read_exclude(
    directory: BorrowedFd<'_>,
    shown: &Path,
) -> std::io::Result<Option<(String, Mode)>> {
    use std::io::Read;

    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK;
    let file = match openat(directory, "exclude", flags, Mode::empty()) {
        Ok(fd) => std::fs::File::from(fd),
        Err(nix::errno::Errno::ENOENT) => return Ok(None),
        Err(error) => return Err(planted(shown, &format!("cannot open it: {error}"))),
    };
    let stat = fstat(file.as_fd())?;
    if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG {
        return Err(planted(shown, "it is not a regular file"));
    }
    let mut text = String::new();
    file.take(EXCLUDE_CAP + 1).read_to_string(&mut text)?;
    if text.len() as u64 > EXCLUDE_CAP {
        return Err(planted(shown, "it is over the size cap"));
    }
    Ok(Some((text, Mode::from_bits_truncate(stat.st_mode & 0o777))))
}

// #8881: a planted link or hard link is displaced, never opened or written through.
fn replace_file_at(
    directory: BorrowedFd<'_>,
    name: &str,
    bytes: &[u8],
    mode: Mode,
) -> std::io::Result<()> {
    use std::io::Write;

    let temporary = format!("{name}.{}", uuid::Uuid::new_v4().simple());
    let flags =
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
    let mut file = std::fs::File::from(openat(directory, temporary.as_str(), flags, mode)?);
    let written = file
        .write_all(bytes)
        .and_then(|()| fchmod(file.as_fd(), mode).map_err(std::io::Error::from))
        .and_then(|()| {
            renameat(directory, temporary.as_str(), directory, name).map_err(std::io::Error::from)
        });
    if written.is_err() {
        let _ = unlinkat(directory, temporary.as_str(), UnlinkatFlags::NoRemoveDir);
    }
    written
}

/// Make Git ignore the daemon's own root-level build stamp and scratch for the worktree
/// at `root`, so a sandbox is never dirty from a file the harness wrote
/// (#3759, #6091). Idempotent; anchored patterns match only the root entries.
// #8881: a missing repository changes nothing; a planted link, FIFO or oversized file is an `InvalidData` refusal.
pub fn exclude_build_env_record(root: &Path) -> std::io::Result<()> {
    exclude_build_env_record_against(root, None)
}

// #8936: with custody's recorded common directory, a linked worktree must name exactly that one.
fn exclude_build_env_record_against(root: &Path, recorded: Option<&Path>) -> std::io::Result<()> {
    let Some(common) = open_git_common_directory(root, recorded)? else {
        return Ok(());
    };
    let shown = root.join(".git/info/exclude");
    match mkdirat(common.as_fd(), "info", Mode::from_bits_truncate(0o755)) {
        Ok(()) | Err(nix::errno::Errno::EEXIST) => {}
        Err(error) => return Err(error.into()),
    }
    let info = openat(common.as_fd(), "info", directory_flags(), Mode::empty())
        .map_err(|error| planted(&shown, &format!("cannot open its directory: {error}")))?;
    let (mut text, mode) = read_exclude(info.as_fd(), &shown)?
        .unwrap_or_else(|| (String::new(), Mode::from_bits_truncate(0o644)));
    let missing: Vec<_> = [format!("/{BUILD_ENV_RECORD}"), "/.rsi-tmp/".to_string()]
        .into_iter()
        .filter(|line| !text.lines().any(|entry| entry == line))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&missing.join("\n"));
    text.push('\n');
    replace_file_at(info.as_fd(), "exclude", text.as_bytes(), mode)
}

/// A target the seeder may fill: absent, or holding only the daemon's own
/// scratch and records.
fn target_is_unseeded(target: &Path) -> bool {
    target_is_unseeded_for_placement(target, rsid_core::build_volume::root().is_some())
}

const UNSEEDED_ENTRIES: [&str; 7] = [
    ".rsi-tmp",
    BUILD_ENV_RECORD,
    "CACHEDIR.TAG",
    ".rsi-scratch-record",
    ".seed-job-admission.lock",
    ".rsi-scoped-compiled",
    ".rsid-test-shards.lock",
];

fn target_is_unseeded_for_placement(target: &Path, configured: bool) -> bool {
    match std::fs::read_dir(target) {
        Ok(entries) => entries.filter_map(|entry| entry.ok()).all(|entry| {
            let name = entry.file_name();
            UNSEEDED_ENTRIES.iter().any(|known| name == *known) || (configured && name == ".t")
        }),
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

/// `bin/target-pool` inside the seed home.
fn installed_target_pool() -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let candidate = rsi_common::identity::home().join("bin/target-pool");
    candidate
        .metadata()
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .then_some(candidate)
}

fn pool_environment() -> Vec<(&'static str, PathBuf)> {
    rsid_core::build_volume::root().map_or_else(Vec::new, |volume| {
        vec![
            ("SEED_TARGET_POOL_ROOT", volume.join("target-pool")),
            ("SEED_BUILD_VOLUME_DIR", volume),
        ]
    })
}

/// The warm pools' disk and age, as `target-pool summary` reports them, for the
/// operator's Sandbox Storage settings (#1882). Blocking; None when the script
/// is not installed or fails.
pub fn target_pool_summary() -> Option<serde_json::Value> {
    let script = installed_target_pool()?;
    let output = std::process::Command::new(script)
        .arg("summary")
        .envs(pool_environment())
        .stdin(std::process::Stdio::null())
        .env_remove("SEED_SESSION_TOKEN")
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| serde_json::from_slice(&output.stdout).ok())
        .flatten()
}

/// One pool garbage-collection pass: keep the newest `keep` pools per project across
/// every pool directory (#7574), or only the newest one under disk `pressure`. A pool
/// a seed is reading is skipped by the script, never waited on. Blocking; returns the
/// script's JSON report (`removed`, `skipped_in_use`, `unattributed`, `unregistered`)
/// or None when it did not run.
pub fn run_target_pool_gc(keep: u64, pressure: bool) -> Option<serde_json::Value> {
    let script = installed_target_pool()?;
    let mut command = std::process::Command::new(script);
    command
        .arg("gc")
        .envs(pool_environment())
        .arg("--keep")
        .arg(keep.to_string())
        .arg("--json")
        .stdin(std::process::Stdio::null())
        .env_remove("SEED_SESSION_TOKEN");
    if pressure {
        command.arg("--pressure");
    }
    let output = command.output().ok()?;
    output
        .status
        .success()
        .then(|| serde_json::from_slice(&output.stdout).ok())
        .flatten()
}

/// One pool refresh pass (#2707): `target-pool refresh` starts a detached build at
/// the `origin/rolling` tip when no pool is within half the seed distance of it. The
/// script checks the free-space floor itself and the build runs in the build slice,
/// so this never waits for a build. Blocking; returns the script's JSON report
/// (`refresh`: one entry per pool directory) or None when it did not run.
pub fn run_target_pool_refresh(runtime: &RuntimeConfig, keep: u64) -> Option<serde_json::Value> {
    let script = installed_target_pool()?;
    let output = target_pool_refresh_command(&script, runtime, keep)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| serde_json::from_slice(&output.stdout).ok())
        .flatten()
}

/// The `target-pool refresh` command with the build settings a worker's seed gets.
/// The pool key hashes `CARGO_INCREMENTAL` and the `CARGO_PROFILE_*` settings, and
/// the build the refresh starts inherits what it is given, so a refresh in the
/// daemon's own environment would build a pool no worker seed matches (#2716).
fn target_pool_refresh_command(
    script: &Path,
    runtime: &RuntimeConfig,
    keep: u64,
) -> std::process::Command {
    let mut command = std::process::Command::new(script);
    let pool_env = pool_environment();
    let pool = pool_env
        .iter()
        .find(|(key, _)| *key == "SEED_TARGET_POOL_ROOT")
        .map(|(_, path)| path.clone())
        .or_else(|| {
            rsi_common::identity::env_var_os("SEED_TARGET_POOL_ROOT")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| Some(rsi_common::identity::home().join("target-pool")));
    let floors = runtime.governor_policy().path_disk_floors();
    let worker_floor = pool.as_deref().map_or_else(
        || floors.floor_for(None),
        |path| floors.floor_for_path(path),
    );
    command
        .arg("refresh")
        .envs(pool_env)
        .env("SEED_TARGET_POOL_KEEP", keep.to_string())
        // A pool build must leave the workers the floor their cargo-slot admission holds
        // (the operator's governor_min_free_disk_gb), whatever its own floor is (#2773).
        .env(
            "SEED_TARGET_POOL_WORKER_FLOOR_GIB",
            worker_floor.to_string(),
        )
        .stdin(std::process::Stdio::null())
        .env_remove("SEED_SESSION_TOKEN");
    let build = AgentBuildEnvironment::from_runtime(runtime, true);
    build.stamp_pool_fence(&mut command);
    for (name, value) in build.env_values() {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    command
}

fn installed_build_wrapper() -> Option<PathBuf> {
    // #9516: beside this executable or not at all; never from PATH.
    rsi_common::identity::sibling_helper(rsi_common::identity::HELPER_BUILD_RUSTC)
        .filter(|wrapper| wrapper.is_file())
}

// #8881: the record is worker-writable and the seeder runs unfenced: only inert values or the daemon's own paths pass.
fn replayable(name: &str, value: &str, stamped: &[(&'static str, Option<String>)]) -> bool {
    if stamped
        .iter()
        .any(|(own, set)| *own == name && set.as_deref() == Some(value))
    {
        return true;
    }
    let path = Path::new(value);
    match name {
        "CARGO_BUILD_JOBS" | "SEED_BUILD_SLOTS" => value.parse::<u16>().is_ok(),
        "CARGO_INCREMENTAL" | "SCCACHE_CLIENT_SIDE" => matches!(value, "0" | "1"),
        "CARGO_PROFILE_DEV_DEBUG" | "CARGO_PROFILE_TEST_DEBUG" => matches!(
            value,
            "0" | "1"
                | "2"
                | "true"
                | "false"
                | "none"
                | "limited"
                | "full"
                | "line-tables-only"
                | "line-directives-only"
        ),
        "SCCACHE_CACHE_SIZE" => value
            .strip_suffix(['K', 'M', 'G', 'T'])
            .unwrap_or(value)
            .parse::<u32>()
            .is_ok(),
        "RUSTC_WRAPPER" | "SEED_BUILD_SCCACHE" => {
            value.is_empty() || daemon_build_paths().wrappers.iter().any(|own| own == path)
        }
        "SEED_BUILD_SLOT_ROOT" => build_slot_root(&rsi_common::identity::home()) == path,
        "SCCACHE_DIR" | "SCCACHE_SERVER_UDS" => {
            rsid_core::build_volume::prepare_worker_cache(&rsi_common::identity::data_dir())
                .is_ok_and(|cache| cache.dir == path || cache.socket == path)
        }
        _ => false,
    }
}

// #8881: the seeder runs git in a worker-writable tree, so it inherits the daemon's sandbox-git hardening.
fn sandbox_git_environment(
    root: &Path,
) -> std::result::Result<Vec<(OsString, Option<OsString>)>, String> {
    use rsid_core::sandbox_git::{BaseEnv, ProbeBounds, harden_command, plan_worker_exec_disarm};

    let mut git = std::process::Command::new("git");
    git.arg("-C").arg(root).arg("status");
    harden_command(&mut git);
    let bounds = ProbeBounds {
        deadline: Some(std::time::Instant::now() + SEED_GIT_PROBE_BOUND),
        base: BaseEnv::Daemon,
    };
    plan_worker_exec_disarm(&mut git, bounds, |_| {})?;
    Ok(git
        .get_envs()
        .map(|(name, value)| (name.to_owned(), value.map(ToOwned::to_owned)))
        .collect())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    device: u64,
    inode: u64,
}

/// Keep the inode allocated for the descriptor's lifetime: device/inode numbers
/// alone can be reused immediately after an empty directory is removed. Shared
/// ownership keeps clones pinned without opening more descriptors. These are
/// not locks: reclaim may still unlink the target and all of its contents.
#[derive(Debug, Clone)]
struct PinnedDirectory {
    identity: FileIdentity,
    _fd: Arc<OwnedFd>,
}

impl PartialEq for PinnedDirectory {
    fn eq(&self, other: &Self) -> bool {
        self.identity == other.identity
    }
}

impl Eq for PinnedDirectory {}

impl SandboxExecutionScratch {
    /// Prepare the fixed scratch layout beneath an already authenticated
    /// custody root.  All child creation and inspection is descriptor-relative
    /// and no caller-controlled path enters this API.
    #[cfg(any(test, feature = "test-seam"))]
    fn prepare(root: &Path) -> Result<Self> {
        Self::prepare_recorded(root, None)
    }

    // #8939: custody's recorded common directory reaches the first exclude write, so a forged worktree is refused before any write.
    fn prepare_recorded(root: &Path, recorded: Option<&Path>) -> Result<Self> {
        Self::prepare_target(
            root,
            rsid_core::build_volume::allocate_worker(root)?,
            recorded,
        )
    }

    fn prepare_target(root: &Path, target: PathBuf, recorded: Option<&Path>) -> Result<Self> {
        let scratch = Self::prepare_layout(root, open_directory(root, None)?, target, recorded)?;
        if let Err(error) = exclude_build_env_record_against(root, recorded) {
            tracing::warn!(root = %root.display(), %error, "cannot exclude the build stamp from git status");
        }
        Ok(scratch)
    }

    pub const MANAGER_DIR: &'static str = ".manager-scratch";
    pub const MANAGER_OWNER: &'static str = ".manager-owner";
    pub const MANAGER_SCRATCH_SETTLE: std::time::Duration = std::time::Duration::from_secs(15 * 60);

    pub fn for_manager(
        base: &Path,
        session: uuid::Uuid,
        project_dir: &Path,
        seat: &str,
    ) -> Result<Self> {
        let prepared = prepare_manager_base(base, session)?;
        let _fence = claim_manager_root(&prepared.key);
        prepare_manager_claimed(base, prepared, session, project_dir, seat)
    }

    /// #9042: async manager scratch preparation awaits the per-root fence and runs blocking filesystem work off the async worker threads.
    pub async fn for_manager_async(
        base: &Path,
        session: uuid::Uuid,
        project_dir: &Path,
        seat: &str,
    ) -> Result<Self> {
        let base_owned = base.to_path_buf();
        let prepared =
            tokio::task::spawn_blocking(move || prepare_manager_base(&base_owned, session))
                .await
                .map_err(|error| rejected(&format!("manager scratch task failed: {error}")))??;
        let fence = claim_manager_root_async(&prepared.key).await;
        let base_owned = base.to_path_buf();
        let project_owned = project_dir.to_path_buf();
        let seat_owned = seat.to_owned();
        tokio::task::spawn_blocking(move || {
            let _fence = fence;
            prepare_manager_claimed(&base_owned, prepared, session, &project_owned, &seat_owned)
        })
        .await
        .map_err(|error| rejected(&format!("manager scratch task failed: {error}")))?
    }

    #[cfg(any(test, feature = "test-seam"))]
    pub fn claim_manager_root_for_test(
        base: &Path,
        session: uuid::Uuid,
    ) -> Result<(impl Drop + use<>, ManagerRootWaiter)> {
        let prepared = prepare_manager_base(base, session)?;
        let claim = claim_manager_root(&prepared.key);
        let waiter = ManagerRootWaiter(Arc::downgrade(&claim.slot));
        Ok((claim, waiter))
    }

    pub fn manager_project_dir(&self) -> Option<&Path> {
        self.manager.as_ref().map(|(project, _)| project.as_path())
    }

    /// #9035: the exact private root a manager seat of `session` uses.
    #[must_use]
    pub fn manager_root(base: &Path, session: uuid::Uuid) -> PathBuf {
        base.join(Self::MANAGER_DIR).join(session.to_string())
    }

    /// #9035: remove one retired manager root, only a real directory at exactly `<base>/.manager-scratch/<session>`, never a symlink, never a root a launch still holds or just prepared.
    pub fn reclaim_manager(base: &Path, session: uuid::Uuid) -> Result<bool> {
        let managers = base.join(Self::MANAGER_DIR);
        let root = Self::manager_root(base, session);
        match std::fs::symlink_metadata(&managers) {
            Ok(metadata) if metadata.file_type().is_dir() => {}
            Ok(_) => {
                return Err(DaemonError::Process(format!(
                    "manager scratch directory {} is not a directory",
                    managers.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        }
        let exact = std::fs::canonicalize(&managers)
            .map_err(|error| DaemonError::Process(format!("manager scratch directory: {error}")))?;
        if exact != std::fs::canonicalize(base)?.join(Self::MANAGER_DIR) {
            return Err(DaemonError::Process(format!(
                "manager scratch root {} is not its exact private path",
                root.display()
            )));
        }
        // #9042: fence on the canonical root path so canonical and non-canonical bases exclude each other.
        let _fence = claim_manager_root(&exact.join(session.to_string()));
        match std::fs::symlink_metadata(&root) {
            Ok(metadata) if metadata.file_type().is_dir() => {}
            Ok(_) => {
                return Err(DaemonError::Process(format!(
                    "manager scratch root {} is not a directory",
                    root.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        }
        if std::fs::canonicalize(&root)?.parent() != Some(exact.as_path()) {
            return Err(DaemonError::Process(format!(
                "manager scratch root {} is not its exact private path",
                root.display()
            )));
        }
        let root_fd = open_directory(&root, None)?;
        let owner = read_manager_owner(root_fd.as_fd())?;
        drop(root_fd);
        // #9035: a root whose owner is another session, or one younger than the settle window, is kept for the launch that may still hold it.
        if let Some(owner) = owner
            && owner != session
        {
            return Err(DaemonError::Process(format!(
                "manager scratch root {} is owned by session {owner}",
                root.display()
            )));
        }
        if !manager_root_settled(&root)? {
            return Ok(false);
        }
        std::fs::remove_dir_all(&root).map_err(|error| {
            DaemonError::Process(format!(
                "cannot reclaim manager scratch root {}: {error}",
                root.display()
            ))
        })?;
        Ok(true)
    }

    pub fn manager_seat(&self) -> Option<&str> {
        self.manager.as_ref().map(|(_, seat)| seat.as_str())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn prepare_layout(
        root: &Path,
        root_fd: OwnedFd,
        target: PathBuf,
        recorded: Option<&Path>,
    ) -> Result<Self> {
        let root_identity = inspect_directory(root_fd.as_fd(), "sandbox root")?;
        let external = target != root.join("target");
        let target_fd = if external {
            open_target(root_fd.as_fd(), &target, external)?
        } else {
            ensure_directory(root_fd.as_fd(), "target")?
        };
        let target_identity = inspect_directory(target_fd.as_fd(), "target")?;
        require_private_mode(target_fd.as_fd(), "target")?;
        // #6091: provider scratch must outlive Cargo target reclamation,
        // including reclamation after this descriptor has been stamped onto
        // a resumed process. Never repair TMPDIR by creating an unregistered
        // build target: keep scratch beneath the authenticated sandbox root.
        let temp = session_temp_root(root);
        let temp_fd = if SESSION_TEMP_IS_EXTERNAL {
            ensure_external_temp_directory(&temp)?
        } else {
            ensure_directory(root_fd.as_fd(), SESSION_TEMP_DIR_NAME)?
        };
        let temp_label = temp.file_name().unwrap_or_default().to_string_lossy();
        let temp_identity = inspect_directory(temp_fd.as_fd(), &temp_label)?;
        require_private_mode(temp_fd.as_fd(), &temp_label)?;
        require_scratch_devices(root_identity, target_identity, temp_identity, external)?;
        Ok(Self {
            root: root.to_path_buf(),
            manager: None,
            temp,
            target,
            root_identity: PinnedDirectory {
                identity: root_identity,
                _fd: Arc::new(root_fd),
            },
            target_identity: PinnedDirectory {
                identity: target_identity,
                _fd: Arc::new(target_fd),
            },
            temp_identity: PinnedDirectory {
                identity: temp_identity,
                _fd: Arc::new(temp_fd),
            },
            build_env: None,
            git_common_dir: recorded.map(Path::to_path_buf),
        })
    }

    /// Derive scratch only from a typed, authenticated ContextRead permit.
    /// Ordinary custody has no daemon-selected target and therefore receives
    /// no execution scratch or TMPDIR stamp.
    pub fn from_context_permit(permit: &CustodyEffectPermit) -> Result<Option<Self>> {
        if !permit.is_context_read() {
            return Err(rejected(
                "execution scratch requires a ContextRead effect permit",
            ));
        }
        let Some(target) = permit.cargo_target_dir() else {
            return Ok(None);
        };
        if target != permit.effective_cwd().join("target") {
            return Err(rejected(
                "ContextRead target does not match authenticated custody root",
            ));
        }
        Ok(Some(Self::prepare_recorded(
            permit.effective_cwd(),
            permit.git_common_dir(),
        )?))
    }

    /// The custody-recorded Git common directory, when the sandbox is a Git
    /// worktree.
    pub fn git_common_dir(&self) -> Option<&Path> {
        self.git_common_dir.as_deref()
    }

    /// Record a Git common directory the way custody does (tests only).
    #[cfg(any(test, feature = "test-seam"))]
    pub fn with_git_common_dir_for_test(mut self, common: PathBuf) -> Self {
        self.git_common_dir = Some(common);
        self
    }

    #[cfg(any(test, feature = "test-seam"))]
    pub fn prepare_for_test(root: &Path) -> Result<Self> {
        Self::prepare(root)
    }

    pub fn target(&self) -> &Path {
        &self.target
    }
    /// An operator-selected target outside this descriptor's custody root.
    pub fn external_target(&self) -> Option<&Path> {
        (self.target != self.root.join("target")).then_some(self.target.as_path())
    }
    pub fn temp(&self) -> &Path {
        &self.temp
    }

    /// The temp-root variables every provider and Harness command receives:
    /// `TMPDIR` and Git's discovery ceiling at that same directory (#901, see
    /// [`rsi_common::identity::ENV_GIT_CEILING_DIRECTORIES`]). A temporary
    /// directory below the root is then no repository, while the sandbox root
    /// (not below the ceiling) is discovered as before.
    pub fn temp_env(&self) -> [(&'static str, &Path); 2] {
        [
            (rsi_common::identity::ENV_TMPDIR, self.temp.as_path()),
            (
                rsi_common::identity::ENV_GIT_CEILING_DIRECTORIES,
                self.temp.as_path(),
            ),
        ]
    }

    /// Attach daemon-owned build defaults only after the custody permit has
    /// established this sandbox's scratch directory.
    pub fn with_build_env(mut self, runtime: &RuntimeConfig, worker: bool) -> Self {
        self.build_env = Some(AgentBuildEnvironment::from_runtime(runtime, worker));
        self
    }

    /// The daemon-owned build settings for this sandbox: `Some(value)` is set,
    /// `None` is removed from an inherited environment.
    fn build_env_values(&self) -> Vec<(&'static str, Option<String>)> {
        self.build_env
            .as_ref()
            .map(AgentBuildEnvironment::env_values)
            .unwrap_or_default()
    }

    /// Stamp the build settings onto a provider command and record them in
    /// `<sandbox>/.rsi-build-env.json`, so a job unit the session submits builds
    /// exactly as its shell does, even after `cargo clean` (#1741, #2401).
    pub fn stamp_build_env(&self, cmd: &mut Command) {
        let values = self.build_env_values();
        for (name, value) in &values {
            match value {
                Some(value) => cmd.env(name, value),
                None => cmd.env_remove(name),
            };
        }
        if self.build_env.is_some() {
            if let Err(error) = self.record_build_env(&values) {
                tracing::warn!(
                    target = %self.target.display(),
                    %error,
                    "cannot record the sandbox build environment for job units"
                );
            }
        }
    }

    fn record_build_env(&self, values: &[(&'static str, Option<String>)]) -> std::io::Result<()> {
        let set: serde_json::Map<String, serde_json::Value> = values
            .iter()
            .filter_map(|(name, value)| {
                value
                    .as_ref()
                    .map(|value| (name.to_string(), serde_json::Value::String(value.clone())))
            })
            .collect();
        if let Err(error) =
            exclude_build_env_record_against(&self.root, self.git_common_dir.as_deref())
        {
            tracing::warn!(root = %self.root.display(), %error, "cannot exclude the build stamp from git status");
        }
        let body = serde_json::to_vec_pretty(&serde_json::json!({ "version": 1, "env": set }))?;
        // #8881: neither the stamp's name nor its directory is followed through a planted link.
        let mode = Mode::from_bits_truncate(0o600);
        let mut directories = vec![&self.root];
        if self.target != self.root.join("target") {
            directories.insert(0, &self.target);
        }
        for directory in directories {
            let fd = open_directory(directory, None).map_err(std::io::Error::other)?;
            replace_file_at(fd.as_fd(), BUILD_ENV_RECORD, &body, mode)?;
        }
        Ok(())
    }

    /// The `target-pool seed` command with exactly the build settings the session
    /// receives, so it picks (and, when none matches, builds) a pool keyed the same way.
    fn target_pool_seed_command(&self, script: &Path, build: &AgentBuildEnvironment) -> Command {
        let mut command = Command::new(script);
        command
            .arg("seed")
            .arg("--sandbox")
            .arg(&self.root)
            .arg("--target")
            .arg(&self.target)
            // The pool build this seed may start garbage-collects with the
            // operator's keep count (#1882).
            .envs(pool_environment())
            .env("SEED_TARGET_POOL_KEEP", build.pool_keep.to_string())
            .env("CARGO_TARGET_DIR", &self.target)
            .env("TMPDIR", &self.temp)
            .env_remove("SEED_SESSION_TOKEN")
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        // #8881: a pool build compiles this tree on the host.
        if !build.fenced {
            command.arg("--build-missing");
        }
        build.stamp_pool_fence(command.as_std_mut());
        for (name, value) in self.build_env_values() {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        command
    }

    /// Seed this worker's empty target from the warm target pool (#1741):
    /// run the installed `target-pool seed` with exactly the build settings
    /// the session receives, so it picks a pool built the same way, and let it
    /// start a pool build for this commit when none matches. Best effort: a
    /// missing script, a timeout or a failure leaves an empty target and the
    /// session builds cold as before. Returns the seeder's one-line summary.
    pub async fn seed_target_from_pool(
        &self,
        recorded_env: Option<&[(String, String)]>,
    ) -> Option<String> {
        let build = self.build_env.as_ref()?;
        if !build.worker
            || !self.root.join("Cargo.toml").is_file()
            || !target_is_unseeded(&self.target)
        {
            return None;
        }
        // Share the job admission and artifact fences: another job waits until
        // seeding finishes, and an already active build is left alone. Open
        // relative to the authenticated target, never through a lock symlink.
        self.revalidate().ok()?;
        let target_fd = open_directory(&self.target, None).ok()?;
        let mut locks = Vec::new();
        for name in [".seed-job-admission.lock", ".rsid-test-shards.lock"] {
            let fd = openat(
                target_fd.as_fd(),
                name,
                OFlag::O_CREAT
                    | OFlag::O_RDWR
                    | OFlag::O_NOFOLLOW
                    | OFlag::O_CLOEXEC
                    | OFlag::O_NONBLOCK,
                Mode::from_bits_truncate(0o600),
            )
            .ok()?;
            let file = std::fs::File::from(fd);
            let stat = fstat(file.as_fd()).ok()?;
            if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG {
                return None;
            }
            file.try_lock().ok()?;
            locks.push(file);
        }
        self.revalidate().ok()?;
        if !target_is_unseeded(&self.target) {
            return None;
        }
        #[cfg(any(test, feature = "test-seam"))]
        let script = target_pool_scripts_for_test()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.root)
            .or_else(installed_target_pool)?;
        #[cfg(not(any(test, feature = "test-seam")))]
        let script = installed_target_pool()?;
        let mut command = self.target_pool_seed_command(&script, build);
        if let Some(recorded_env) = recorded_env {
            // Placement is already stamped from this boot's pin. Only replay
            // build profiles: even an empty or pre-restart record must keep it.
            let stamped = self.build_env_values();
            let placement =
                |name: &str| matches!(name, "SEED_TARGET_POOL_ROOT" | "SEED_BUILD_VOLUME_DIR");
            for name in RECORDED_BUILD_ENV {
                if !placement(name) && !recorded_env.iter().any(|(key, _)| key == name) {
                    command.env_remove(name);
                }
            }
            for (name, value) in recorded_env {
                if !RECORDED_BUILD_ENV.contains(&name.as_str()) || placement(name) {
                    continue;
                }
                if replayable(name, value, &stamped) {
                    command.env(name, value);
                } else {
                    tracing::warn!(root = %self.root.display(), %name, "ignored a recorded build setting the daemon does not stamp");
                }
            }
        }
        if build.fenced {
            let root = self.root.clone();
            let probe = tokio::task::spawn_blocking(move || sandbox_git_environment(&root));
            match probe.await.ok()? {
                Ok(environment) => {
                    for (name, value) in environment {
                        match value {
                            Some(value) => command.env(name, value),
                            None => command.env_remove(name),
                        };
                    }
                }
                Err(why) => return Some(format!("target-pool seed refused: {why}")),
            }
        }
        let outcome = tokio::time::timeout(SEED_TIMEOUT, command.output()).await;
        let summary = match outcome {
            Ok(Ok(output)) if output.status.success() => {
                String::from_utf8_lossy(&output.stdout).trim().to_string()
            }
            Ok(Ok(output)) => format!(
                "target-pool seed exited {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
            Ok(Err(error)) => format!("target-pool seed could not start: {error}"),
            Err(_) => format!(
                "target-pool seed timed out after {}s",
                SEED_TIMEOUT.as_secs()
            ),
        };
        tracing::info!(root = %self.root.display(), %summary, "warm target pool seed");
        Some(summary)
    }

    /// Reopen all fixed names below the pinned root and compare their exact
    /// identities immediately before command construction.  Replacement,
    /// symlinks, device drift, and tmpfs/ramfs all fail closed.
    pub fn revalidate(&self) -> Result<()> {
        let root_fd = open_directory(&self.root, None)?;
        let root_identity = inspect_directory(root_fd.as_fd(), "sandbox root")?;
        let external = self.target != self.root.join("target");
        let target_fd = open_target(root_fd.as_fd(), &self.target, external)?;
        let target_identity = inspect_directory(target_fd.as_fd(), "target")?;
        require_private_mode(target_fd.as_fd(), "target")?;
        let temp_fd = open_directory(&self.temp, None)?;
        let temp_label = self.temp.file_name().unwrap_or_default().to_string_lossy();
        let temp_identity = inspect_directory(temp_fd.as_fd(), &temp_label)?;
        require_private_mode(temp_fd.as_fd(), &temp_label)?;
        if root_identity != self.root_identity.identity
            || target_identity != self.target_identity.identity
            || temp_identity != self.temp_identity.identity
        {
            return Err(rejected(
                "execution scratch identity drifted after preparation",
            ));
        }
        require_scratch_devices(root_identity, target_identity, temp_identity, external)?;
        Ok(())
    }

    /// [`Self::revalidate`] for a long-lived shell (#6154). While the original
    /// pins hold this returns `Ok(None)`. When `target` or `.rsi-tmp` no longer
    /// matches its pin because a job of this same sandbox removed and recreated
    /// it (or reclaim removed it), the directory is re-adopted under the rules
    /// [`Self::prepare`] applies at launch and the re-pinned descriptor is
    /// returned for this command, so the shell is not refused for the rest of
    /// the session. Still refused, naming the path, the cause and a recovery
    /// step: a replaced sandbox root, a symlink or non-directory, a directory
    /// owned by another user, one on another device or on tmpfs/ramfs, and mode
    /// drift of a directory that still holds its original pin. An external
    /// (build-volume) target is never created here.
    pub fn revalidate_or_repin(&self) -> Result<Option<Self>> {
        if self.revalidate().is_ok() {
            return Ok(None);
        }
        self.repin_recreated().map(Some)
    }

    fn repin_recreated(&self) -> Result<Self> {
        let root_fd = open_directory(&self.root, None)
            .map_err(|error| scratch_refusal(&self.root, &reason_of(error), RECOVER_RELAUNCH))?;
        let root_identity = inspect_directory(root_fd.as_fd(), "sandbox root")
            .map_err(|error| scratch_refusal(&self.root, &reason_of(error), RECOVER_RELAUNCH))?;
        if root_identity != self.root_identity.identity {
            return Err(scratch_refusal(
                &self.root,
                "sandbox root was replaced after preparation",
                RECOVER_RELAUNCH,
            ));
        }
        let external = self.target != self.root.join("target");
        let (target_fd, target_identity) = if external {
            let fd = open_directory(&self.target, None).map_err(|error| {
                scratch_refusal(&self.target, &reason_of(error), RECOVER_RELAUNCH)
            })?;
            let identity =
                adopt_directory(fd.as_fd(), self.target_identity.identity, false, "target")
                    .map_err(|reason| scratch_refusal(&self.target, &reason, RECOVER_RELAUNCH))?;
            (fd, identity)
        } else {
            repin_child(
                root_fd.as_fd(),
                "target",
                &self.target,
                self.target_identity.identity,
            )?
        };
        let (temp_fd, temp_identity) = repin_session_temp(self, root_fd.as_fd())?;
        require_scratch_devices(root_identity, target_identity, temp_identity, external)
            .map_err(|error| scratch_refusal(&self.root, &reason_of(error), RECOVER_RESTORE))?;
        Ok(Self {
            root: self.root.clone(),
            manager: self.manager.clone(),
            target: self.target.clone(),
            temp: self.temp.clone(),
            root_identity: PinnedDirectory {
                identity: root_identity,
                _fd: Arc::new(root_fd),
            },
            target_identity: PinnedDirectory {
                identity: target_identity,
                _fd: Arc::new(target_fd),
            },
            temp_identity: PinnedDirectory {
                identity: temp_identity,
                _fd: Arc::new(temp_fd),
            },
            build_env: self.build_env.clone(),
            git_common_dir: self.git_common_dir.clone(),
        })
    }
}

const RECOVER_RESTORE: &str = "remove that path (the next shell command recreates it) or replace it with a real directory owned by this user on the sandbox-root device, then retry";
const RECOVER_RELAUNCH: &str = "the shell cannot continue in this sandbox; hand off and ask the manager to relaunch the session";

/// A re-pin refusal that names the path, the cause and the recovery step.
fn scratch_refusal(path: &Path, reason: &str, recovery: &str) -> DaemonError {
    rejected(&format!(
        "{}: {reason}; recovery: {recovery}",
        path.display()
    ))
}

fn reason_of(error: DaemonError) -> String {
    match error {
        DaemonError::ExecutionScratchUnavailable(message) => message
            .strip_prefix("sandbox execution scratch rejected: ")
            .map(str::to_string)
            .unwrap_or(message),
        other => other.to_string(),
    }
}

/// Re-pin one fixed child of the pinned sandbox root, opened relative to it
/// and never through a symlink. A missing child is recreated exactly as
/// [`SandboxExecutionScratch::prepare`] creates it.
fn repin_child(
    root_fd: BorrowedFd<'_>,
    name: &str,
    path: &Path,
    pinned: FileIdentity,
) -> Result<(OwnedFd, FileIdentity)> {
    match mkdirat(root_fd, name, Mode::S_IRWXU) {
        Ok(()) | Err(nix::errno::Errno::EEXIST) => {}
        Err(error) => {
            return Err(scratch_refusal(
                path,
                &format!("cannot recreate {name}: {error}"),
                RECOVER_RESTORE,
            ));
        }
    }
    let fd = open_directory(Path::new(name), Some(root_fd)).map_err(|error| {
        scratch_refusal(
            path,
            &format!(
                "{} (a symlink or non-directory is never adopted)",
                reason_of(error)
            ),
            RECOVER_RESTORE,
        )
    })?;
    let identity = adopt_directory(fd.as_fd(), pinned, true, name)
        .map_err(|reason| scratch_refusal(path, &reason, RECOVER_RESTORE))?;
    Ok((fd, identity))
}

/// Accept a directory for re-pinning. One still holding its original pin
/// must keep mode 0700. A recreated one must be a real disk-backed directory
/// owned by this daemon's user; `repair_mode` restores 0700 on it, as
/// `prepare` does for a directory it adopts.
fn adopt_directory(
    fd: BorrowedFd<'_>,
    pinned: FileIdentity,
    repair_mode: bool,
    label: &str,
) -> std::result::Result<FileIdentity, String> {
    let identity = inspect_directory(fd, label).map_err(reason_of)?;
    if identity != pinned {
        let stat = fstat(fd).map_err(|error| format!("cannot stat {label}: {error}"))?;
        let euid = nix::unistd::geteuid().as_raw();
        if stat.st_uid != euid {
            return Err(format!(
                "{label} was recreated owned by uid {}, not this daemon's uid {euid}",
                stat.st_uid
            ));
        }
        if repair_mode {
            fchmod(fd, Mode::S_IRWXU)
                .map_err(|error| format!("cannot set {label} mode: {error}"))?;
        }
    }
    require_private_mode(fd, label).map_err(reason_of)?;
    Ok(identity)
}

fn rejected(reason: &str) -> DaemonError {
    DaemonError::ExecutionScratchUnavailable(format!(
        "sandbox execution scratch rejected: {reason}"
    ))
}

fn open_directory(path: &Path, parent: Option<BorrowedFd<'_>>) -> Result<OwnedFd> {
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
    match parent {
        Some(fd) => openat(fd, path, flags, Mode::empty()),
        None => open(path, flags, Mode::empty()),
    }
    .map_err(|error| {
        rejected(&format!(
            "cannot open directory {}: {error}",
            path.display()
        ))
    })
}

fn ensure_directory(parent: BorrowedFd<'_>, name: &str) -> Result<OwnedFd> {
    match mkdirat(parent, name, Mode::S_IRWXU) {
        Ok(()) | Err(nix::errno::Errno::EEXIST) => {}
        Err(error) => return Err(rejected(&format!("cannot create {name}: {error}"))),
    }
    let fd = open_directory(Path::new(name), Some(parent))?;
    fchmod(fd.as_fd(), Mode::S_IRWXU)
        .map_err(|error| rejected(&format!("cannot set {name} mode: {error}")))?;
    Ok(fd)
}

fn require_private_mode(fd: BorrowedFd<'_>, label: &str) -> Result<()> {
    let stat = fstat(fd).map_err(|error| rejected(&format!("cannot stat {label}: {error}")))?;
    if (stat.st_mode & 0o7777) != PRIVATE_DIRECTORY_MODE {
        return Err(rejected(&format!("{label} mode is not 0700")));
    }
    Ok(())
}

fn repin_session_temp(
    scratch: &SandboxExecutionScratch,
    root_fd: BorrowedFd<'_>,
) -> Result<(OwnedFd, FileIdentity)> {
    let (temp, pinned) = (&scratch.temp, scratch.temp_identity.identity);
    if !SESSION_TEMP_IS_EXTERNAL {
        return repin_child(root_fd, SESSION_TEMP_DIR_NAME, temp, pinned);
    }
    repin_external_temp(temp, pinned)
}

// #1642: external temp repin adopts only a new dir owned by this user with no group/world write bits; in-place drift stays refused.
fn repin_external_temp(temp: &Path, pinned: FileIdentity) -> Result<(OwnedFd, FileIdentity)> {
    let label = temp.display().to_string();
    match mkdir(temp, Mode::S_IRWXU) {
        Ok(()) | Err(nix::errno::Errno::EEXIST) => {}
        Err(error) => {
            return Err(scratch_refusal(
                temp,
                &format!("cannot recreate {label}: {error}"),
                RECOVER_RESTORE,
            ));
        }
    }
    let fd = open_directory(temp, None).map_err(|error| {
        scratch_refusal(
            temp,
            &format!(
                "{} (a symlink or non-directory is never adopted)",
                reason_of(error)
            ),
            RECOVER_RESTORE,
        )
    })?;
    if !owned_by_this_user(fd.as_fd()) {
        return Err(scratch_refusal(
            temp,
            &format!("{label} is owned by another user"),
            RECOVER_RESTORE,
        ));
    }
    let stat = fstat(fd.as_fd()).map_err(|error| {
        scratch_refusal(
            temp,
            &format!("cannot stat {label}: {error}"),
            RECOVER_RESTORE,
        )
    })?;
    if (stat.st_mode & 0o022) != 0 {
        return Err(scratch_refusal(
            temp,
            &format!("{label} is group- or world-writable"),
            RECOVER_RESTORE,
        ));
    }
    let identity = adopt_directory(fd.as_fd(), pinned, true, &label)
        .map_err(|reason| scratch_refusal(temp, &reason, RECOVER_RESTORE))?;
    Ok((fd, identity))
}

// #8750: a shared base such as `/tmp` means a foreign-owned or symlinked directory is refused, never adopted.
fn ensure_external_temp_directory(path: &Path) -> Result<OwnedFd> {
    let label = path.display().to_string();
    match mkdir(path, Mode::S_IRWXU) {
        Ok(()) | Err(nix::errno::Errno::EEXIST) => {}
        Err(error) => return Err(rejected(&format!("cannot create {label}: {error}"))),
    }
    let fd = open_directory(path, None)?;
    if !owned_by_this_user(fd.as_fd()) {
        return Err(rejected(&format!("{label} is owned by another user")));
    }
    require_private_mode(fd.as_fd(), &label)?;
    Ok(fd)
}

fn owned_by_this_user(fd: BorrowedFd<'_>) -> bool {
    #[cfg(test)]
    if tests::probed_foreign_owner(fd) {
        return false;
    }
    fstat(fd).is_ok_and(|stat| stat.st_uid == nix::unistd::geteuid().as_raw())
}

// #8750: a session temp root outside the sandbox root is reclaimed where that root is removed.
pub(crate) fn reclaim_session_temp(root: &Path) -> Result<bool> {
    if !SESSION_TEMP_IS_EXTERNAL {
        return Ok(false);
    }
    reclaim_external_temp(&session_temp_root(root))
}

fn reclaim_external_temp(path: &Path) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let fd = open_directory(path, None)?;
    if !owned_by_this_user(fd.as_fd()) {
        tracing::warn!(path = %path.display(), "session temp dir owned by another user; kept");
        return Ok(false);
    }
    drop(fd);
    std::fs::remove_dir_all(path).map_err(|error| {
        DaemonError::Process(format!(
            "cannot remove session temp directory {}: {error}",
            path.display()
        ))
    })?;
    Ok(true)
}

struct ManagerRootSlot {
    key: PathBuf,
    held: StdMutex<bool>,
    sync_ready: Condvar,
    async_ready: tokio::sync::Notify,
}

impl Drop for ManagerRootSlot {
    fn drop(&mut self) {
        let mut map = MANAGER_ROOT_CLAIMS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if map
            .get(&self.key)
            .is_some_and(|weak| weak.strong_count() == 0)
        {
            map.remove(&self.key);
        }
    }
}

static MANAGER_ROOT_CLAIMS: LazyLock<
    StdMutex<std::collections::HashMap<PathBuf, std::sync::Weak<ManagerRootSlot>>>,
> = LazyLock::new(|| StdMutex::new(std::collections::HashMap::new()));

struct ManagerRootClaim {
    slot: Arc<ManagerRootSlot>,
}

// #9047: a claimant holds its own slot reference while it waits, so a second reference is contention.
#[cfg(any(test, feature = "test-seam"))]
pub struct ManagerRootWaiter(std::sync::Weak<ManagerRootSlot>);

#[cfg(any(test, feature = "test-seam"))]
impl ManagerRootWaiter {
    pub async fn wait_for_waiter(&self) {
        while self.0.strong_count() < 2 {
            tokio::task::yield_now().await;
        }
    }
}

impl Drop for ManagerRootClaim {
    fn drop(&mut self) {
        *self
            .slot
            .held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
        self.slot.sync_ready.notify_all();
        self.slot.async_ready.notify_waiters();
    }
}

fn manager_root_slot(key: &Path) -> Arc<ManagerRootSlot> {
    let mut map = MANAGER_ROOT_CLAIMS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(slot) = map.get(key).and_then(std::sync::Weak::upgrade) {
        return slot;
    }
    let slot = Arc::new(ManagerRootSlot {
        key: key.to_path_buf(),
        held: StdMutex::new(false),
        sync_ready: Condvar::new(),
        async_ready: tokio::sync::Notify::new(),
    });
    map.insert(key.to_path_buf(), Arc::downgrade(&slot));
    slot
}

fn canonical_manager_root_key(base: &Path, session: uuid::Uuid) -> Result<PathBuf> {
    Ok(std::fs::canonicalize(base)?
        .join(SandboxExecutionScratch::MANAGER_DIR)
        .join(session.to_string()))
}

struct PreparedManagerBase {
    key: PathBuf,
    base_identity: FileIdentity,
    managers_fd: OwnedFd,
    managers_identity: FileIdentity,
}

fn prepare_manager_base(base: &Path, session: uuid::Uuid) -> Result<PreparedManagerBase> {
    std::fs::create_dir_all(base)?;
    let base_fd = open_directory(base, None)?;
    // #9047: ancestors are compared by identity only, because disk scratch may be mounted below a tmpfs base.
    let base_identity = directory_identity(base_fd.as_fd(), "manager scratch base")?;
    let managers_fd = ensure_directory(base_fd.as_fd(), SandboxExecutionScratch::MANAGER_DIR)?;
    let managers_identity = directory_identity(managers_fd.as_fd(), "managers directory")?;
    let canonical_base = std::fs::canonicalize(base)?;
    let canonical_fd = open_directory(&canonical_base, None)?;
    if directory_identity(canonical_fd.as_fd(), "manager scratch base")? != base_identity {
        return Err(rejected("manager scratch base changed during preparation"));
    }
    let key = canonical_base
        .join(SandboxExecutionScratch::MANAGER_DIR)
        .join(session.to_string());
    Ok(PreparedManagerBase {
        key,
        base_identity,
        managers_fd,
        managers_identity,
    })
}

fn prepare_manager_claimed(
    base: &Path,
    prepared: PreparedManagerBase,
    session: uuid::Uuid,
    project_dir: &Path,
    seat: &str,
) -> Result<SandboxExecutionScratch> {
    // #9047: recheck the reopened directories, canonical key and root pin after the claim wait; launch revalidates the pin at use.
    let reopened = open_directory(base, None)?;
    let managers_name = Path::new(SandboxExecutionScratch::MANAGER_DIR);
    let managers = || open_directory(managers_name, Some(reopened.as_fd()));
    if directory_identity(reopened.as_fd(), "manager scratch base")? != prepared.base_identity
        || directory_identity(managers()?.as_fd(), "managers directory")?
            != prepared.managers_identity
    {
        return Err(rejected(
            "manager scratch base changed while waiting for claim",
        ));
    }
    if canonical_manager_root_key(base, session)? != prepared.key {
        return Err(rejected(
            "manager scratch canonical path changed while waiting for claim",
        ));
    }
    let id = session.to_string();
    let root = base.join(SandboxExecutionScratch::MANAGER_DIR).join(&id);
    let dir = ensure_directory(prepared.managers_fd.as_fd(), &id)?;
    // #9035: the durable starting owner is recorded before any scratch is allocated, so a reclaim pass never mistakes a launch in flight for an abandoned root.
    write_manager_owner(dir.as_fd(), session)?;
    let mut scratch =
        SandboxExecutionScratch::prepare_layout(&root, dir, root.join("target"), None)?;
    scratch.revalidate()?;
    scratch.manager = Some((project_dir.to_path_buf(), seat.to_owned()));
    Ok(scratch)
}

// #9035: a launch and a reclaim of one manager root exclude each other, so a removal never deletes scratch a launch is allocating.
fn claim_manager_root(key: &Path) -> ManagerRootClaim {
    let slot = manager_root_slot(key);
    let mut held = slot
        .held
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    while *held {
        held = slot
            .sync_ready
            .wait(held)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
    *held = true;
    drop(held);
    ManagerRootClaim { slot }
}

// #9042: async callers await release on the per-root slot instead of parking a tokio worker thread on a blocking Condvar.
async fn claim_manager_root_async(key: &Path) -> ManagerRootClaim {
    let slot = manager_root_slot(key);
    loop {
        let notified = slot.async_ready.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        {
            let mut held = slot
                .held
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !*held {
                *held = true;
                break;
            }
        }
        notified.await;
    }
    ManagerRootClaim { slot }
}

// #9035: the owner marker goes through the root descriptor, so a planted link cannot redirect the write outside the root.
fn write_manager_owner(root_fd: BorrowedFd<'_>, session: uuid::Uuid) -> Result<()> {
    use std::io::Write;
    let flags =
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_TRUNC | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
    let fd = openat(
        root_fd,
        SandboxExecutionScratch::MANAGER_OWNER,
        flags,
        Mode::from_bits_truncate(0o600),
    )
    .map_err(|error| rejected(&format!("cannot record the manager root owner: {error}")))?;
    std::fs::File::from(fd)
        .write_all(format!("{session}\n").as_bytes())
        .map_err(|error| rejected(&format!("cannot write the manager root owner: {error}")))?;
    Ok(())
}

// #9035: a marker that is absent or unreadable is not an owner claim; a claim there names the session it belongs to.
fn read_manager_owner(root_fd: BorrowedFd<'_>) -> Result<Option<uuid::Uuid>> {
    use std::io::Read;
    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
    let fd = match openat(
        root_fd,
        SandboxExecutionScratch::MANAGER_OWNER,
        flags,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(nix::errno::Errno::ENOENT) => return Ok(None),
        Err(error) => {
            return Err(rejected(&format!(
                "cannot open the manager root owner: {error}"
            )));
        }
    };
    let mut text = String::new();
    std::fs::File::from(fd)
        .take(64)
        .read_to_string(&mut text)
        .map_err(|error| rejected(&format!("cannot read the manager root owner: {error}")))?;
    text.trim()
        .parse()
        .map(Some)
        .map_err(|_| rejected("the manager root owner is not a session id"))
}

// #9035: the settle window runs from the newest of the root's own mtime and its owner marker, so a launch that just wrote either keeps the root.
fn manager_root_settled(root: &Path) -> Result<bool> {
    let mut newest = std::fs::symlink_metadata(root)?.modified()?;
    if let Ok(owner) = std::fs::symlink_metadata(root.join(SandboxExecutionScratch::MANAGER_OWNER))
    {
        newest = newest.max(owner.modified()?);
    }
    Ok(std::time::SystemTime::now()
        .duration_since(newest)
        .is_ok_and(|age| age >= SandboxExecutionScratch::MANAGER_SCRATCH_SETTLE))
}

fn require_same_device(
    root_identity: FileIdentity,
    child_identity: FileIdentity,
    label: &str,
) -> Result<()> {
    if child_identity.device != root_identity.device {
        return Err(rejected(&format!(
            "{label} crosses the sandbox-root device"
        )));
    }
    Ok(())
}

fn open_target(root_fd: BorrowedFd<'_>, target: &Path, external: bool) -> Result<OwnedFd> {
    if external {
        open_directory(target, None)
    } else {
        open_directory(Path::new("target"), Some(root_fd))
    }
}

fn require_scratch_devices(
    root: FileIdentity,
    target: FileIdentity,
    temp: FileIdentity,
    external: bool,
) -> Result<()> {
    if !external {
        require_same_device(root, target, "target")?;
    }
    if !SESSION_TEMP_IS_EXTERNAL {
        require_same_device(root, temp, SESSION_TEMP_DIR_NAME)?;
    }
    Ok(())
}

fn inspect_directory(fd: BorrowedFd<'_>, label: &str) -> Result<FileIdentity> {
    let identity = directory_identity(fd, label)?;
    reject_memory_filesystem(fd, label)?;
    Ok(identity)
}

fn directory_identity(fd: BorrowedFd<'_>, label: &str) -> Result<FileIdentity> {
    let stat = fstat(fd).map_err(|error| rejected(&format!("cannot stat {label}: {error}")))?;
    if SFlag::from_bits_truncate(stat.st_mode) != SFlag::S_IFDIR {
        return Err(rejected(&format!("{label} is not a directory")));
    }
    Ok(FileIdentity {
        // `dev_t` is `u64` on Linux but `i32` on macOS/BSD. `as` is a valid
        // conversion for both source types (unlike `From`/`TryFrom`, which
        // would need a per-platform impl); device ids are always small
        // non-negative numbers in practice, so the reinterpretation is safe.
        device: stat.st_dev as u64,
        inode: stat.st_ino,
    })
}

fn reject_memory_filesystem(fd: BorrowedFd<'_>, label: &str) -> Result<()> {
    let mut stat: nix::libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is a live directory descriptor and `stat` is writable.
    if unsafe { nix::libc::fstatfs(fd.as_raw_fd(), &mut stat) } != 0 {
        return Err(rejected(&format!("cannot inspect filesystem for {label}")));
    }
    let filesystem_type = stat.f_type as i64;
    #[cfg(test)]
    let filesystem_type = tests::probed_filesystem_type(fd, filesystem_type);
    if filesystem_type == TMPFS_MAGIC || filesystem_type == RAMFS_MAGIC {
        return Err(rejected(&format!("{label} is on tmpfs/ramfs")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::custody::EffectKind;
    use rsi_common::identity::{MACOS_SESSION_TEMP_BASE, external_session_temp_root};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::fs::symlink;

    // #8750: `sockaddr_un.sun_path` including its terminator, and a 40-byte socket name with its `/`.
    const MACOS_SOCKET_PATH_CAPACITY: usize = 104;
    const SOCKET_NAME_BYTES: usize = 41;

    impl ManagerRootClaim {
        fn waiter(&self) -> ManagerRootWaiter {
            ManagerRootWaiter(Arc::downgrade(&self.slot))
        }
    }

    thread_local! {
        static MEMORY_BACKED: std::cell::RefCell<Vec<FileIdentity>> =
            const { std::cell::RefCell::new(Vec::new()) };
        static FOREIGN_OWNED: std::cell::RefCell<Vec<FileIdentity>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    pub(super) fn probed_filesystem_type(fd: BorrowedFd<'_>, actual: i64) -> i64 {
        let identity = directory_identity(fd, "probed directory").unwrap();
        if MEMORY_BACKED.with_borrow(|set| set.contains(&identity)) {
            TMPFS_MAGIC
        } else {
            actual
        }
    }

    fn report_memory_backed(path: &Path) {
        let fd = open_directory(path, None).unwrap();
        let identity = directory_identity(fd.as_fd(), "probed directory").unwrap();
        MEMORY_BACKED.with_borrow_mut(|set| set.push(identity));
    }

    pub(super) fn probed_foreign_owner(fd: BorrowedFd<'_>) -> bool {
        let identity = directory_identity(fd, "probed directory").unwrap();
        FOREIGN_OWNED.with_borrow(|set| set.contains(&identity))
    }

    fn report_foreign_owner(path: &Path) {
        let fd = open_directory(path, None).unwrap();
        let identity = directory_identity(fd.as_fd(), "probed directory").unwrap();
        FOREIGN_OWNED.with_borrow_mut(|set| set.push(identity));
    }

    fn forget_foreign_owners() {
        FOREIGN_OWNED.with_borrow_mut(Vec::clear);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn macos_session_temp_root_keeps_socket_headroom_for_the_longest_root_8750() {
        let roots = [
            Path::new("/Users/op/.rsi/sandboxes/00000000-0000-0000-0000-000000000000"),
            Path::new(
                "/Users/a-longer-account-name/.rsi/sandboxes/0f9c4a0e-8f7b-4d61-a4f2-1c6d2ee0dcb1",
            ),
            Path::new(
                "/Volumes/secondary/Users/an-unusually-long-account-name/.rsi/sandboxes/0f9c4a0e-8f7b-4d61-a4f2-1c6d2ee0dcb1",
            ),
        ];
        for root in roots {
            let temp = external_session_temp_root(Path::new(MACOS_SESSION_TEMP_BASE), root);
            let bytes = temp.as_os_str().len();
            assert!(
                MACOS_SOCKET_PATH_CAPACITY - bytes >= 40,
                "{} leaves {} bytes below the macOS socket limit",
                temp.display(),
                MACOS_SOCKET_PATH_CAPACITY - bytes
            );
            assert!(bytes + SOCKET_NAME_BYTES <= MACOS_SOCKET_PATH_CAPACITY - 1);
            assert_eq!(temp.parent(), Some(Path::new(MACOS_SESSION_TEMP_BASE)));
            assert!(
                temp.file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with("rsi-tmp-")
            );
        }
        assert_ne!(
            external_session_temp_root(Path::new(MACOS_SESSION_TEMP_BASE), &roots[0]),
            external_session_temp_root(Path::new(MACOS_SESSION_TEMP_BASE), &roots[1])
        );
        assert_eq!(
            external_session_temp_root(Path::new(MACOS_SESSION_TEMP_BASE), &roots[1]),
            external_session_temp_root(Path::new(MACOS_SESSION_TEMP_BASE), &roots[1])
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn the_session_temp_root_is_removed_with_its_sandbox_8750() {
        let fixture = disk_backed_fixture();
        let sandbox = fixture.path().join("sandbox");
        std::fs::create_dir(&sandbox).unwrap();
        let temp = session_temp_root(&sandbox);
        if temp != sandbox.join(SESSION_TEMP_DIR_NAME) {
            assert_eq!(temp.parent(), Some(Path::new(MACOS_SESSION_TEMP_BASE)));
            assert!(!temp.starts_with(&sandbox));
            drop(ensure_external_temp_directory(&temp).unwrap());
            assert_eq!(permission_bits(&temp), 0o700);
            assert!(reclaim_session_temp(&sandbox).unwrap());
            assert!(!temp.exists());
            assert!(!reclaim_session_temp(&sandbox).unwrap());
        } else {
            std::fs::create_dir(&temp).unwrap();
            std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert!(!reclaim_session_temp(&sandbox).unwrap());
            std::fs::remove_dir_all(&sandbox).unwrap();
            assert!(!temp.exists());
        }
    }

    #[cfg(unix)]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn a_forty_byte_socket_name_binds_under_the_session_temp_root_8750() {
        use std::os::unix::net::UnixListener;
        let sandbox = PathBuf::from(format!("/tmp/rsi-8750-{}", std::process::id()));
        std::fs::create_dir_all(&sandbox).unwrap();
        let name = "s".repeat(40);
        let temp_roots = if cfg!(target_os = "macos") {
            vec![session_temp_root(&sandbox)]
        } else {
            vec![
                external_session_temp_root(Path::new(MACOS_SESSION_TEMP_BASE), &sandbox),
                session_temp_root(&sandbox),
            ]
        };
        for temp in temp_roots {
            assert!(
                temp.as_os_str().len() + SOCKET_NAME_BYTES <= MACOS_SOCKET_PATH_CAPACITY - 1,
                "{} leaves no room for a 40-byte socket name",
                temp.display()
            );
            std::fs::create_dir_all(&temp).unwrap();
            std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o700)).unwrap();
            let socket = temp.join(&name);
            let listener = UnixListener::bind(&socket).unwrap();
            assert!(socket.as_os_str().len() <= MACOS_SOCKET_PATH_CAPACITY - 1);
            drop(listener);
            std::fs::remove_dir_all(&temp).unwrap();
        }
        std::fs::remove_dir_all(&sandbox).unwrap();
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn the_external_session_temp_directory_is_private_and_kept_from_strangers_8750() {
        let fixture = disk_backed_fixture();
        let base = fixture.path().join("tmp");
        std::fs::create_dir(&base).unwrap();
        let sandbox = fixture
            .path()
            .join("sandboxes")
            .join("00000000-0000-0000-0000-000000000000");
        std::fs::create_dir_all(&sandbox).unwrap();
        let temp = external_session_temp_root(&base, &sandbox);
        drop(ensure_external_temp_directory(&temp).unwrap());
        assert_eq!(permission_bits(&temp), 0o700);
        assert_eq!(
            nix::sys::stat::stat(&temp).unwrap().st_uid,
            nix::unistd::geteuid().as_raw()
        );

        let elsewhere = fixture.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let linked = base.join("rsi-tmp-linked");
        symlink(&elsewhere, &linked).unwrap();
        let refusal = ensure_external_temp_directory(&linked)
            .unwrap_err()
            .to_string();
        assert!(refusal.contains("cannot open directory"), "{refusal}");
        assert!(linked.is_symlink());

        report_foreign_owner(&temp);
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o755)).unwrap();
        let refusal = ensure_external_temp_directory(&temp)
            .unwrap_err()
            .to_string();
        assert!(refusal.contains("owned by another user"), "{refusal}");
        assert_eq!(permission_bits(&temp), 0o755);
        assert!(!reclaim_external_temp(&temp).unwrap());
        assert!(temp.is_dir());
        forget_foreign_owners();

        std::fs::remove_dir_all(&sandbox).unwrap();
        assert!(reclaim_external_temp(&temp).unwrap());
        assert!(!temp.exists());
        assert!(!reclaim_external_temp(&temp).unwrap());
        assert!(linked.is_symlink());
        assert!(elsewhere.is_dir());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn manager_scratch_allows_disk_scratch_mounted_below_a_memory_backed_base_9047() {
        let fixture = disk_backed_fixture();
        let base = fixture.path().join("base");
        std::fs::create_dir(&base).unwrap();
        report_memory_backed(&base);
        let id = uuid::Uuid::new_v4();

        let scratch = SandboxExecutionScratch::for_manager(&base, id, &base, "portfolio").unwrap();

        let root = base.join(SandboxExecutionScratch::MANAGER_DIR);
        let root = root.join(id.to_string());
        scratch.revalidate().unwrap();
        assert!(root.join("target").is_dir());
        assert!(scratch.temp().is_dir());

        report_memory_backed(&root.join("target"));
        let Err(error) = SandboxExecutionScratch::for_manager(&base, id, &base, "portfolio") else {
            panic!("memory-backed manager scratch must be refused");
        };
        assert!(
            error.to_string().contains("target is on tmpfs/ramfs"),
            "{error}"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn unset_volume_opens_target_from_the_pinned_root_after_path_replacement() {
        assert_eq!(rsid_core::build_volume::root(), None);
        let fixture = disk_backed_fixture();
        let root = fixture.path().join("sandbox");
        std::fs::create_dir_all(root.join("target")).unwrap();
        let root_fd = open_directory(&root, None).unwrap();
        let expected = open_directory(&root.join("target"), None).unwrap();
        let identity = inspect_directory(expected.as_fd(), "target").unwrap();
        std::fs::rename(&root, fixture.path().join("old-sandbox")).unwrap();
        std::fs::create_dir_all(root.join("target")).unwrap();
        let pinned = open_target(root_fd.as_fd(), &root.join("target"), false).unwrap();
        assert_eq!(
            inspect_directory(pinned.as_fd(), "target").unwrap(),
            identity
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn unset_volume_preserves_the_inherited_pool_root_and_marker_policy() {
        assert_eq!(rsid_core::build_volume::root(), None);
        let fixture = disk_backed_fixture();
        let runtime = RuntimeConfig::from_config(&crate::config::Config::default());
        let build = AgentBuildEnvironment::from_runtime(&runtime, true);
        let mut command = Command::new("sh");
        command
            .env("SEED_TARGET_POOL_ROOT", fixture.path())
            .envs(pool_environment());
        for (name, value) in build.env_values() {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        assert_eq!(
            command
                .as_std()
                .get_envs()
                .find(|(name, _)| *name == "SEED_TARGET_POOL_ROOT")
                .unwrap()
                .1,
            Some(fixture.path().as_os_str())
        );
        let target = fixture.path();
        std::fs::create_dir_all(target.join(".t")).unwrap();
        std::fs::write(target.join(".rsi-scratch-record"), "allocation").unwrap();
        assert_eq!(target_is_unseeded(&target), false);
        assert!(target_is_unseeded_for_placement(&target, true));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn external_target_keeps_separate_root_and_target_identity_pins() {
        let root_id = FileIdentity {
            device: 1,
            inode: 1,
        };
        let target_id = FileIdentity {
            device: 2,
            inode: 2,
        };
        let temp_id = FileIdentity {
            device: 1,
            inode: 3,
        };
        require_scratch_devices(root_id, target_id, temp_id, true).unwrap();
        assert!(require_scratch_devices(root_id, target_id, temp_id, false).is_err());
        assert_eq!(
            require_scratch_devices(root_id, target_id, target_id, true).is_err(),
            !SESSION_TEMP_IS_EXTERNAL
        );
        let root = disk_backed_fixture();
        let volume = disk_backed_fixture();
        let target = volume.path().join("registered-target");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
        let scratch =
            SandboxExecutionScratch::prepare_target(root.path(), target.clone(), None).unwrap();
        assert_eq!(scratch.target(), target);
        assert_eq!(scratch.external_target(), Some(target.as_path()));
        assert_eq!(scratch.temp(), session_temp_root(root.path()));
        scratch.revalidate().unwrap();
        std::fs::rename(&target, volume.path().join("old-target")).unwrap();
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(scratch.revalidate().is_err());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn build_stamp_is_excluded_from_a_new_linked_worktree_3759() {
        fn git(dir: &Path, args: &[&str]) -> String {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .expect("git");
            assert!(out.status.success(), "{args:?}");
            String::from_utf8_lossy(&out.stdout).into_owned()
        }
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.email", "t@example.test"]);
        git(&repo, &["config", "user.name", "T"]);
        std::fs::write(repo.join("a"), "a\n").unwrap();
        git(&repo, &["add", "a"]);
        git(&repo, &["commit", "-qm", "base"]);
        let tree = temp.path().join("tree");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "side",
                tree.to_str().unwrap(),
            ],
        );

        exclude_build_env_record(&tree).unwrap();
        exclude_build_env_record(&tree).unwrap();
        std::fs::write(tree.join(BUILD_ENV_RECORD), "{}").unwrap();
        std::fs::create_dir(tree.join(".rsi-tmp")).unwrap();
        std::fs::write(tree.join(".rsi-tmp/output"), "scratch").unwrap();
        std::fs::create_dir(tree.join("sub")).unwrap();
        std::fs::write(tree.join("sub").join(BUILD_ENV_RECORD), "x").unwrap();
        assert_eq!(
            git(&tree, &["status", "--porcelain", "--untracked-files=all"]),
            "?? sub/.rsi-build-env.json\n"
        );
        let exclude = std::fs::read_to_string(repo.join(".git/info/exclude")).unwrap();
        assert_eq!(
            exclude
                .lines()
                .filter(|l| *l == "/.rsi-build-env.json")
                .count(),
            1
        );
    }
    /// Per-process open-descriptor directory (`/proc` is Linux-only).
    #[cfg(target_os = "linux")]
    const OPEN_DESCRIPTOR_DIR: &str = "/proc/self/fd";
    #[cfg(not(target_os = "linux"))]
    const OPEN_DESCRIPTOR_DIR: &str = "/dev/fd";

    /// Permission bits as `mode_t` (`u32` on Linux, `u16` on macOS).
    fn permission_bits(path: &Path) -> nix::libc::mode_t {
        nix::sys::stat::stat(path).unwrap().st_mode & 0o7777
    }

    fn disk_backed_fixture() -> tempfile::TempDir {
        let base = rsi_common::identity::env_var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap().join("target"))
            .join("slice8-execution-scratch-fixtures");
        std::fs::create_dir_all(&base).unwrap();
        tempfile::Builder::new()
            .prefix("scratch-")
            .tempdir_in(base)
            .unwrap()
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn sandbox_build_env_distinguishes_worker_and_lead() {
        use crate::config::Config;
        let fixture = disk_backed_fixture();
        let runtime = RuntimeConfig::from_config(&Config::default());
        let env_value = |cmd: &Command, name: &str| {
            cmd.as_std().get_envs().find_map(|(key, value)| {
                (key == name)
                    .then(|| value.map(|v| v.to_string_lossy().into_owned()))
                    .flatten()
            })
        };

        // #1883: sccache is off by default; a worker still gets the wrapper
        // and the other build settings, but no cache client or cache paths.
        let default_worker = SandboxExecutionScratch::prepare(fixture.path())
            .unwrap()
            .with_build_env(&runtime, true);
        let mut default_cmd = Command::new("true");
        default_worker.stamp_build_env(&mut default_cmd);
        assert_eq!(env_value(&default_cmd, "SEED_BUILD_SCCACHE"), None);
        assert_eq!(env_value(&default_cmd, "SCCACHE_DIR"), None);
        assert_eq!(env_value(&default_cmd, "SCCACHE_CACHE_SIZE"), None);
        assert_eq!(
            env_value(&default_cmd, "RUSTC_WRAPPER").is_some(),
            installed_build_wrapper().is_some()
        );

        // The operator setting still turns the cache on for new workers.
        runtime
            .update_field("agent_build_sccache_enabled", &serde_json::json!(true))
            .unwrap();
        let worker = SandboxExecutionScratch::prepare(fixture.path())
            .unwrap()
            .with_build_env(&runtime, true);
        let mut worker_cmd = Command::new("true");
        worker.stamp_build_env(&mut worker_cmd);
        assert_eq!(
            env_value(&worker_cmd, "CARGO_BUILD_JOBS").as_deref(),
            Some("4")
        );
        assert_eq!(
            env_value(&worker_cmd, "CARGO_PROFILE_DEV_DEBUG").as_deref(),
            Some("line-tables-only")
        );
        assert_eq!(
            env_value(&worker_cmd, "CARGO_INCREMENTAL").as_deref(),
            Some("0")
        );
        assert_eq!(
            env_value(&worker_cmd, "RUSTC_WRAPPER").is_some(),
            executable_on_path("sccache").is_some() || installed_build_wrapper().is_some()
        );
        if executable_on_path("sccache").is_some() {
            assert_eq!(
                env_value(&worker_cmd, "SCCACHE_CACHE_SIZE").as_deref(),
                Some("10G")
            );
            assert_eq!(
                env_value(&worker_cmd, "SCCACHE_CLIENT_SIDE").as_deref(),
                Some("1")
            );
        }

        // #1741: the same values are recorded for the session's job units,
        // and only names the job launcher honours are written.
        let record: serde_json::Value =
            serde_json::from_slice(&std::fs::read(fixture.path().join(BUILD_ENV_RECORD)).unwrap())
                .unwrap();
        let recorded = record["env"].as_object().unwrap();
        assert_eq!(recorded["CARGO_INCREMENTAL"], "0");
        assert_eq!(recorded["CARGO_PROFILE_DEV_DEBUG"], "line-tables-only");
        assert_eq!(
            recorded
                .get("CARGO_PROFILE_TEST_DEBUG")
                .and_then(|v| v.as_str()),
            cfg!(target_os = "linux").then_some("0"),
        );
        for (name, value) in recorded {
            assert!(RECORDED_BUILD_ENV.contains(&name.as_str()), "{name}");
            assert_eq!(env_value(&worker_cmd, name).as_deref(), value.as_str());
        }
        let stamped_unset = worker_cmd
            .as_std()
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(key, _)| key.to_string_lossy().into_owned());
        for name in stamped_unset {
            assert!(
                !recorded.contains_key(&name),
                "{name} is removed, not recorded"
            );
        }

        let lead = SandboxExecutionScratch::prepare(fixture.path())
            .unwrap()
            .with_build_env(&runtime, false);
        let mut lead_cmd = Command::new("true");
        lead.stamp_build_env(&mut lead_cmd);
        assert_eq!(
            env_value(&lead_cmd, "CARGO_BUILD_JOBS").as_deref(),
            Some("4")
        );
        assert_eq!(
            env_value(&lead_cmd, "CARGO_INCREMENTAL"),
            executable_on_path("sccache").map(|_| "0".to_string())
        );
        assert_eq!(
            env_value(&lead_cmd, "RUSTC_WRAPPER").is_some(),
            installed_build_wrapper().is_some() || executable_on_path("sccache").is_some()
        );
    }

    /// #1296: `CARGO_PROFILE_TEST_DEBUG=0` is a Linux-only worker override
    /// (macOS test builds need full debug info), so the sandbox stamp must
    /// set and record it exactly on Linux and nowhere else.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn worker_test_debug_profile_is_stamped_linux_only() {
        use crate::config::Config;
        let fixture = disk_backed_fixture();
        let runtime = RuntimeConfig::from_config(&Config::default());
        let scratch = SandboxExecutionScratch::prepare(fixture.path())
            .unwrap()
            .with_build_env(&runtime, true);
        let mut cmd = Command::new("true");
        scratch.stamp_build_env(&mut cmd);
        let env_value = |cmd: &Command, name: &str| {
            cmd.as_std().get_envs().find_map(|(key, value)| {
                (key == name)
                    .then(|| value.map(|v| v.to_string_lossy().into_owned()))
                    .flatten()
            })
        };
        assert_eq!(
            env_value(&cmd, "CARGO_PROFILE_TEST_DEBUG"),
            cfg!(target_os = "linux").then(|| "0".to_string()),
        );
        let record: serde_json::Value =
            serde_json::from_slice(&std::fs::read(fixture.path().join(BUILD_ENV_RECORD)).unwrap())
                .unwrap();
        assert_eq!(
            record["env"]["CARGO_PROFILE_TEST_DEBUG"]
                .as_str()
                .map(str::to_owned),
            cfg!(target_os = "linux").then(|| "0".to_string()),
        );
    }

    /// #2745: the cache server socket sits inside the cache directory, the one
    /// directory a Codex `workspace-write` launch grants, so a cold start can
    /// create both.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn sccache_socket_is_inside_the_cache_directory() {
        let build = AgentBuildEnvironment {
            fenced: false,
            jobs: 4,
            line_tables_only: true,
            worker: true,
            wrapper: Some(PathBuf::from("/w/seed-build-rustc")),
            slots: 16,
            sccache: Some(PathBuf::from("/usr/bin/sccache")),
            cache_gib: 10,
            pool_keep: 1,
        };
        let dir = PathBuf::from("/srv/build/agent-sccache");
        let cache_paths = rsid_core::build_volume::WorkerCachePaths {
            socket: dir.join("server.sock"),
            dir: dir.clone(),
        };
        let values =
            build.env_values_with_cache(Some(Path::new("/home/worker")), Some(&cache_paths));
        let get = |name: &str| {
            values
                .iter()
                .find_map(|(key, value)| (*key == name).then(|| value.clone()).flatten())
        };
        let cache = PathBuf::from(get("SCCACHE_DIR").expect("cache dir stamped"));
        let socket = PathBuf::from(get("SCCACHE_SERVER_UDS").expect("socket stamped"));
        assert_eq!(cache, dir);
        assert_eq!(socket.parent(), Some(cache.as_path()));
        // #5502: one fixed socket whatever the cap, so one server owns the cache.
        assert_eq!(socket.file_name().unwrap(), "server.sock");
    }

    /// #2716: the pool a reclaim-triggered refresh builds must carry the build key the
    /// worker seeds look for. The key hashes `CARGO_INCREMENTAL` and `CARGO_PROFILE_*`,
    /// so a daemon environment without the worker overrides yields a different one.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn target_pool_refresh_and_worker_seed_commands_yield_the_same_build_key() {
        use crate::config::Config;
        use std::collections::BTreeMap;

        let fixture = disk_backed_fixture();
        let runtime = RuntimeConfig::from_config(&Config::default());
        *runtime.worker_fs_isolation.write() =
            rsi_common::worker_fs_isolation::WorkerFsIsolationMode::Off;
        let worker = SandboxExecutionScratch::prepare(fixture.path())
            .unwrap()
            .with_build_env(&runtime, true);
        let build = worker.build_env.clone().unwrap();
        let script = Path::new("target-pool");
        let seed = worker.target_pool_seed_command(script, &build);
        let refresh = target_pool_refresh_command(script, &runtime, 3);

        // A daemon environment that lacks the worker overrides and carries others.
        let mut daemon: BTreeMap<String, String> = std::env::vars()
            .filter(|(name, _)| name != "CARGO_INCREMENTAL" && !name.starts_with("CARGO_PROFILE_"))
            .collect();
        daemon.insert("CARGO_INCREMENTAL".into(), "1".into());

        let effective = |overrides: Vec<(String, Option<String>)>| {
            let mut env = daemon.clone();
            for (name, value) in overrides {
                match value {
                    Some(value) => env.insert(name, value),
                    None => env.remove(&name),
                };
            }
            env
        };
        let overrides_of = |envs: std::process::CommandEnvs<'_>| {
            envs.map(|(name, value)| {
                (
                    name.to_string_lossy().into_owned(),
                    value.map(|value| value.to_string_lossy().into_owned()),
                )
            })
            .collect::<Vec<_>>()
        };
        // What the pool tool's key depends on in the environment (#453): the key hashes the
        // toolchain, the recipe and exactly these variables, so two environments yield one key
        // iff this material is equal. The list mirrors `KEY_ENV_EXACT` / `KEY_ENV_PREFIX` in
        // `rsi-repo-guards` `target_pool.rs`; a test there pins the two together. (The tool is
        // not linked into this crate: its `serde_json` feature set would change the topology
        // starters' canonical digests in this crate's test build.)
        let key_under = |env: BTreeMap<String, String>| {
            const EXACT: [&str; 8] = [
                "CARGO_INCREMENTAL",
                "RUSTFLAGS",
                "CARGO_ENCODED_RUSTFLAGS",
                "CARGO_BUILD_RUSTFLAGS",
                "RUSTDOCFLAGS",
                "CARGO_BUILD_TARGET",
                "CARGO_TARGET_APPLIES_TO_HOST",
                "RUSTUP_TOOLCHAIN",
            ];
            env.into_iter()
                .filter(|(name, _)| {
                    EXACT.contains(&name.as_str()) || name.starts_with("CARGO_PROFILE_")
                })
                .map(|(name, value)| format!("{name}={value}"))
                .collect::<Vec<_>>()
                .join("\n")
        };

        let seed_key = key_under(effective(overrides_of(seed.as_std().get_envs())));
        let refresh_key = key_under(effective(overrides_of(refresh.get_envs())));
        assert_eq!(refresh_key, seed_key);
        let mut old_profile = effective(overrides_of(seed.as_std().get_envs()));
        // #1296: the worker override is Linux-only, so the profile it pins —
        // and the key difference removing it makes — exist exactly there.
        if old_profile.remove("CARGO_PROFILE_TEST_DEBUG").is_some() {
            assert_ne!(key_under(old_profile), seed_key);
        }
        assert_ne!(
            key_under(daemon.clone()),
            seed_key,
            "the daemon environment alone must not already match, or the test proves nothing"
        );
        let refresh_env: BTreeMap<_, _> = overrides_of(refresh.get_envs()).into_iter().collect();
        assert_eq!(
            refresh_env
                .get("CARGO_PROFILE_TEST_DEBUG")
                .cloned()
                .flatten(),
            cfg!(target_os = "linux").then(|| "0".to_string())
        );
        assert_eq!(
            refresh_env.get("SEED_TARGET_POOL_KEEP"),
            Some(&Some("3".to_string()))
        );
        assert_eq!(
            refresh_env.get("CARGO_INCREMENTAL"),
            Some(&Some("0".to_string()))
        );
        // #2773: the pool build is told the floor the workers' cargo-slot holds.
        assert_eq!(
            refresh_env.get("SEED_TARGET_POOL_WORKER_FLOOR_GIB"),
            Some(&Some(
                runtime.governor_policy().min_free_disk_gb.to_string()
            ))
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn only_a_target_holding_daemon_scratch_is_seeded_from_the_pool() {
        // #1741: the warm target pool fills a fresh worker target only; a
        // target with any build output is the session's own and stays.
        let fixture = disk_backed_fixture();
        let scratch = SandboxExecutionScratch::prepare(fixture.path()).unwrap();
        std::fs::write(scratch.target().join(BUILD_ENV_RECORD), b"{}").unwrap();
        assert!(target_is_unseeded(scratch.target()));
        assert!(target_is_unseeded(&fixture.path().join("absent")));
        std::fs::create_dir(scratch.target().join("debug")).unwrap();
        assert!(!target_is_unseeded(scratch.target()));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[tokio::test]
    async fn lead_sessions_and_non_cargo_roots_are_never_seeded() {
        use crate::config::Config;
        let fixture = disk_backed_fixture();
        let runtime = RuntimeConfig::from_config(&Config::default());
        let lead = SandboxExecutionScratch::prepare(fixture.path())
            .unwrap()
            .with_build_env(&runtime, false);
        assert_eq!(lead.seed_target_from_pool(None).await, None);
        // No Cargo.toml at the root: nothing to seed, no pool build requested.
        let worker = SandboxExecutionScratch::prepare(fixture.path())
            .unwrap()
            .with_build_env(&runtime, true);
        assert_eq!(worker.seed_target_from_pool(None).await, None);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[tokio::test]
    async fn first_build_seeds_once_with_recorded_env_and_respects_job_locks_4077() {
        use crate::config::Config;
        use std::os::unix::fs::PermissionsExt;
        let fixture = disk_backed_fixture();
        let root = fixture.path();
        std::fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
        let runtime = RuntimeConfig::from_config(&Config::default());
        *runtime.worker_fs_isolation.write() =
            rsi_common::worker_fs_isolation::WorkerFsIsolationMode::Off;
        let scratch = SandboxExecutionScratch::prepare(root)
            .unwrap()
            .with_build_env(&runtime, true);
        let script = root.join("seed-fixture");
        std::fs::write(&script, "#!/bin/sh\nset -eu\ntest \"$CARGO_BUILD_JOBS\" = 3\ntest \"${CARGO_INCREMENTAL-unset}\" = unset\ntest -z \"${SEED_SESSION_TOKEN-unset}\" || test \"${SEED_SESSION_TOKEN-unset}\" = unset\nprintf 'seeded\\n' >> \"$5/seed-count\"\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        install_target_pool_script_for_test(root.to_path_buf(), script);
        let recorded = vec![("CARGO_BUILD_JOBS".into(), "3".into())];
        for name in [".seed-job-admission.lock", ".rsid-test-shards.lock"] {
            let lock = std::fs::File::create(scratch.target().join(name)).unwrap();
            lock.try_lock().unwrap();
            assert_eq!(scratch.seed_target_from_pool(Some(&recorded)).await, None);
        }
        assert!(
            scratch
                .seed_target_from_pool(Some(&recorded))
                .await
                .is_some()
        );
        assert_eq!(scratch.seed_target_from_pool(Some(&recorded)).await, None);
        assert_eq!(
            std::fs::read_to_string(scratch.target().join("seed-count")).unwrap(),
            "seeded\n"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn execution_scratch_prepares_fixed_private_layout() {
        let fixture = disk_backed_fixture();
        let scratch = SandboxExecutionScratch::prepare(fixture.path()).unwrap();
        assert_eq!(scratch.target(), fixture.path().join("target"));
        assert_eq!(scratch.temp(), session_temp_root(fixture.path()));
        assert_eq!(permission_bits(scratch.target()), PRIVATE_DIRECTORY_MODE);
        assert_eq!(permission_bits(scratch.temp()), PRIVATE_DIRECTORY_MODE);
        scratch.revalidate().unwrap();
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn execution_temp_survives_external_target_reclaim_without_recreating_target_6091() {
        let root = disk_backed_fixture();
        let volume = disk_backed_fixture();
        let target = volume.path().join("registered-target");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
        let scratch =
            SandboxExecutionScratch::prepare_target(root.path(), target.clone(), None).unwrap();
        // Simulate the target's complete removal after a turn was launched.
        // The shell's inherited TMPDIR must still work, even before resume.
        std::fs::remove_dir_all(&target).unwrap();
        let probe = tempfile::Builder::new()
            .tempfile_in(scratch.temp())
            .unwrap();
        std::fs::write(probe.path(), "writable after reclaim").unwrap();
        assert_eq!(
            std::fs::read_to_string(probe.path()).unwrap(),
            "writable after reclaim"
        );
        assert!(
            !target.exists(),
            "scratch clients must not recreate an unrecorded target"
        );
        assert!(
            scratch.revalidate().is_err(),
            "a stale build descriptor still fails closed"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    fn settle_manager_root(root: &Path) {
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(946_684_800);
        for path in [
            root.to_path_buf(),
            root.join(SandboxExecutionScratch::MANAGER_OWNER),
        ] {
            std::fs::File::open(path)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(old))
                .unwrap();
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn a_retired_manager_root_is_reclaimed_and_a_planted_entry_is_refused_9035() {
        let base = disk_backed_fixture();
        let id = uuid::Uuid::new_v4();
        let scratch =
            SandboxExecutionScratch::for_manager(base.path(), id, base.path(), "portfolio")
                .unwrap();
        let root = scratch.root().to_path_buf();
        std::fs::write(scratch.temp().join("turn"), "turn").unwrap();
        std::fs::write(scratch.target().join("artifact"), "artifact").unwrap();
        assert_eq!(SandboxExecutionScratch::manager_root(base.path(), id), root);
        assert_eq!(
            std::fs::read_to_string(root.join(SandboxExecutionScratch::MANAGER_OWNER))
                .unwrap()
                .trim(),
            id.to_string(),
            "the root records its durable starting owner"
        );
        assert!(
            !SandboxExecutionScratch::reclaim_manager(base.path(), id).unwrap(),
            "a root inside the settle window is never reclaimed under a launch"
        );
        settle_manager_root(&root);
        assert!(SandboxExecutionScratch::reclaim_manager(base.path(), id).unwrap());
        assert!(
            !root.exists(),
            "the whole private root goes with the session"
        );
        assert!(!SandboxExecutionScratch::reclaim_manager(base.path(), id).unwrap());
        let other = uuid::Uuid::new_v4();
        let foreign =
            SandboxExecutionScratch::for_manager(base.path(), other, base.path(), "portfolio")
                .unwrap();
        let foreign_root = foreign.root().to_path_buf();
        std::fs::write(
            foreign_root.join(SandboxExecutionScratch::MANAGER_OWNER),
            format!("{id}\n"),
        )
        .unwrap();
        settle_manager_root(&foreign_root);
        assert!(
            SandboxExecutionScratch::reclaim_manager(base.path(), other).is_err(),
            "a root whose owner marker names another session is refused"
        );
        assert!(foreign_root.exists());
        let outside = disk_backed_fixture();
        std::fs::write(outside.path().join("keep"), "keep").unwrap();
        std::fs::create_dir_all(base.path().join(SandboxExecutionScratch::MANAGER_DIR)).unwrap();
        std::os::unix::fs::symlink(
            outside.path(),
            SandboxExecutionScratch::manager_root(base.path(), id),
        )
        .unwrap();
        assert!(SandboxExecutionScratch::reclaim_manager(base.path(), id).is_err());
        assert!(
            outside.path().join("keep").exists(),
            "a planted link is never followed"
        );
    }

    // #9047: watch the single-threaded Tokio runtime from outside it so a blocking claim regression fails promptly and releases the held claim instead of hanging until the outer test runner kills it.
    fn run_current_thread_with_claim_watchdog<F, Fut>(timeout: std::time::Duration, body: F)
    where
        F: FnOnce(Arc<StdMutex<Option<ManagerRootClaim>>>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()>,
    {
        struct SignalOnDrop(Option<std::sync::mpsc::Sender<()>>);
        impl Drop for SignalOnDrop {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }

        let active_claim: Arc<StdMutex<Option<ManagerRootClaim>>> = Arc::new(StdMutex::new(None));
        let claim_for_worker = Arc::clone(&active_claim);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _done = SignalOnDrop(Some(done_tx));
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(body(claim_for_worker));
        });

        match done_rx.recv_timeout(timeout) {
            Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                if let Err(payload) = worker.join() {
                    std::panic::resume_unwind(payload);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                active_claim
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                let _ = done_rx.recv_timeout(std::time::Duration::from_secs(1));
                panic!(
                    "current_thread runtime stalled for {timeout:?} while a manager root claim was held; claim likely blocked the Tokio worker thread"
                );
            }
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn async_manager_root_claim_never_blocks_tokio_worker_and_canonicalizes_key_9042() {
        run_current_thread_with_claim_watchdog(
            std::time::Duration::from_secs(10),
            |active_claim| async move {
                let dir = disk_backed_fixture();
                let real_parent = dir.path().join("real");
                let real_base = real_parent.join("base");
                std::fs::create_dir_all(&real_base).unwrap();
                let alias_parent = dir.path().join("alias");
                std::os::unix::fs::symlink(&real_parent, &alias_parent).unwrap();
                let alias_base = alias_parent.join("base");
                let dot_base = real_base.join(".").join("../base");
                let id = uuid::Uuid::new_v4();

                let real_key = canonical_manager_root_key(&real_base, id).unwrap();
                assert_eq!(
                    canonical_manager_root_key(&alias_base, id).unwrap(),
                    real_key
                );
                assert_eq!(canonical_manager_root_key(&dot_base, id).unwrap(), real_key);

                let held = claim_manager_root(&real_key);
                let waiter = held.waiter();
                *active_claim
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(held);
                let launch_base = alias_base.clone();
                let launch = tokio::spawn(async move {
                    SandboxExecutionScratch::for_manager_async(
                        &launch_base,
                        id,
                        &launch_base,
                        "portfolio",
                    )
                    .await
                });

                tokio::time::timeout(std::time::Duration::from_secs(5), waiter.wait_for_waiter())
                    .await
                    .expect("launch must reach the contended manager root fence before release");

                let (tx, rx) = tokio::sync::oneshot::channel();
                tokio::spawn(async move {
                    let _ = tx.send(());
                });
                tokio::time::timeout(std::time::Duration::from_secs(5), rx)
                    .await
                    .expect(
                        "the current_thread tokio worker must stay responsive while a claim waits",
                    )
                    .unwrap();
                tokio::task::yield_now().await;
                assert!(
                    !launch.is_finished(),
                    "a non-canonical base must still wait on the canonical fence"
                );

                active_claim
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                let scratch = tokio::time::timeout(std::time::Duration::from_secs(5), launch)
                    .await
                    .expect("launch completes once the fence releases")
                    .unwrap()
                    .unwrap();
                let root = SandboxExecutionScratch::manager_root(&real_base, id);
                assert!(root.join(SandboxExecutionScratch::MANAGER_OWNER).is_file());
                assert_eq!(
                    scratch.root(),
                    SandboxExecutionScratch::manager_root(&alias_base, id)
                );
                settle_manager_root(&root);

                let alias_key = canonical_manager_root_key(&alias_base, id).unwrap();
                let async_held = claim_manager_root_async(&alias_key).await;
                let reclaim_waiter = async_held.waiter();
                *active_claim
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(async_held);
                let reclaim_base = real_base.clone();
                let reclaim = std::thread::spawn(move || {
                    SandboxExecutionScratch::reclaim_manager(&reclaim_base, id)
                });
                tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    reclaim_waiter.wait_for_waiter(),
                )
                .await
                .expect("reclaim must contend on the canonical fence held through an alias");
                assert!(
                    root.exists(),
                    "reclaim through the canonical base must not delete a root claimed through an alias"
                );
                active_claim
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                assert!(reclaim.join().unwrap().unwrap());
                assert!(!root.exists());
            },
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn retargeted_ancestor_symlink_during_manager_claim_is_refused_9047() {
        run_current_thread_with_claim_watchdog(
            std::time::Duration::from_secs(10),
            |active_claim| async move {
                let dir = disk_backed_fixture();
                let real_a = dir.path().join("real-a");
                let base_a = real_a.join("base");
                let real_b = dir.path().join("real-b");
                let base_b = real_b.join("base");
                std::fs::create_dir_all(&base_a).unwrap();
                std::fs::create_dir_all(&base_b).unwrap();
                let alias = dir.path().join("alias");
                symlink(&real_a, &alias).unwrap();
                let alias_base = alias.join("base");
                let id = uuid::Uuid::new_v4();

                let key_a = canonical_manager_root_key(&base_a, id).unwrap();
                let held = claim_manager_root(&key_a);
                let waiter = held.waiter();
                *active_claim
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(held);
                let launch_base = alias_base.clone();
                let launch = tokio::spawn(async move {
                    SandboxExecutionScratch::for_manager_async(
                        &launch_base,
                        id,
                        &launch_base,
                        "portfolio",
                    )
                    .await
                });

                tokio::time::timeout(std::time::Duration::from_secs(5), waiter.wait_for_waiter())
                    .await
                    .expect("launch must contend on the initial canonical key");

                let swap = dir.path().join("alias-next");
                symlink(&real_b, &swap).unwrap();
                std::fs::rename(&swap, &alias).unwrap();
                active_claim
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();

                let err = tokio::time::timeout(std::time::Duration::from_secs(5), launch)
                    .await
                    .expect("launch finishes after claim release")
                    .unwrap()
                    .unwrap_err();
                assert!(
                    matches!(&err, DaemonError::ExecutionScratchUnavailable(message) if message.contains("changed while waiting for claim")),
                    "{err}"
                );
                assert!(
                    !SandboxExecutionScratch::manager_root(&base_a, id).exists(),
                    "claimed root must not be created after ancestor retarget"
                );
                assert!(
                    !SandboxExecutionScratch::manager_root(&base_b, id).exists(),
                    "retargeted root must not be created without holding its claim"
                );

                let moved_id = uuid::Uuid::new_v4();
                let moved_src = dir.path().join("moved-src");
                let moved_dst = dir.path().join("moved-dst");
                let moved_base = moved_src.join("base");
                std::fs::create_dir_all(&moved_base).unwrap();
                let move_alias = dir.path().join("move-alias");
                symlink(&moved_src, &move_alias).unwrap();
                let move_alias_base = move_alias.join("base");
                let moved_key = canonical_manager_root_key(&moved_base, moved_id).unwrap();
                let held_moved = claim_manager_root(&moved_key);
                let moved_waiter = held_moved.waiter();
                *active_claim
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(held_moved);
                let launch_moved_base = move_alias_base.clone();
                let launch_moved = tokio::spawn(async move {
                    SandboxExecutionScratch::for_manager_async(
                        &launch_moved_base,
                        moved_id,
                        &launch_moved_base,
                        "portfolio",
                    )
                    .await
                });
                tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    moved_waiter.wait_for_waiter(),
                )
                .await
                .expect("second launch must contend on the initial canonical key");

                std::fs::rename(&moved_src, &moved_dst).unwrap();
                let move_swap = dir.path().join("move-alias-next");
                symlink(&moved_dst, &move_swap).unwrap();
                std::fs::rename(&move_swap, &move_alias).unwrap();
                active_claim
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();

                let moved_err =
                    tokio::time::timeout(std::time::Duration::from_secs(5), launch_moved)
                        .await
                        .expect("second launch finishes after claim release")
                        .unwrap()
                        .unwrap_err();
                assert!(
                    matches!(&moved_err, DaemonError::ExecutionScratchUnavailable(message) if message.contains("canonical path changed while waiting for claim")),
                    "{moved_err}"
                );
                assert!(
                    !SandboxExecutionScratch::manager_root(&moved_dst.join("base"), moved_id)
                        .exists(),
                    "renamed base must not create a root under a stale canonical claim"
                );

                let post_id = uuid::Uuid::new_v4();
                let post_a = dir.path().join("post-a");
                let post_base_a = post_a.join("base");
                let post_b = dir.path().join("post-b");
                let post_base_b = post_b.join("base");
                std::fs::create_dir_all(&post_base_a).unwrap();
                std::fs::create_dir_all(&post_base_b).unwrap();
                let post_alias = dir.path().join("post-alias");
                symlink(&post_a, &post_alias).unwrap();
                let post_alias_base = post_alias.join("base");
                let scratch = SandboxExecutionScratch::for_manager_async(
                    &post_alias_base,
                    post_id,
                    &post_alias_base,
                    "portfolio",
                )
                .await
                .unwrap();
                scratch.revalidate().unwrap();
                let _decoy = SandboxExecutionScratch::for_manager(
                    &post_base_b,
                    post_id,
                    &post_base_b,
                    "portfolio",
                )
                .unwrap();
                let post_swap = dir.path().join("post-alias-next");
                symlink(&post_b, &post_swap).unwrap();
                std::fs::rename(&post_swap, &post_alias).unwrap();
                let drift_err = scratch.revalidate().unwrap_err();
                assert!(
                    matches!(&drift_err, DaemonError::ExecutionScratchUnavailable(message) if message.contains("identity drifted")),
                    "{drift_err}"
                );
            },
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn execution_scratch_accepts_only_context_read_permits_and_preserves_ordinary_none() {
        let fixture = disk_backed_fixture();
        let target = fixture.path().join("target");
        let context = CustodyEffectPermit::for_execution_scratch_test(
            fixture.path().to_path_buf(),
            Some(target),
            EffectKind::ContextRead,
        );
        assert!(
            SandboxExecutionScratch::from_context_permit(&context)
                .unwrap()
                .is_some()
        );

        for kind in [
            EffectKind::ProviderLaunch,
            EffectKind::ProviderTurn,
            EffectKind::ToolExecution,
            EffectKind::BuildCacheReclaim,
        ] {
            let permit = CustodyEffectPermit::for_execution_scratch_test(
                fixture.path().to_path_buf(),
                Some(fixture.path().join("target")),
                kind,
            );
            assert!(matches!(
                SandboxExecutionScratch::from_context_permit(&permit),
                Err(DaemonError::ExecutionScratchUnavailable(_))
            ));
        }

        let ordinary = CustodyEffectPermit::for_execution_scratch_test(
            fixture.path().to_path_buf(),
            None,
            EffectKind::ContextRead,
        );
        assert_eq!(
            SandboxExecutionScratch::from_context_permit(&ordinary).unwrap(),
            None
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn execution_scratch_rejects_target_and_temp_symlinks_and_replacement() {
        let fixture = disk_backed_fixture();
        let target = fixture.path().join("target");
        symlink(fixture.path(), &target).unwrap();
        assert!(SandboxExecutionScratch::prepare(fixture.path()).is_err());
        std::fs::remove_file(&target).unwrap();
        let scratch = SandboxExecutionScratch::prepare(fixture.path()).unwrap();
        std::fs::remove_dir_all(scratch.target()).unwrap();
        std::fs::create_dir(scratch.target()).unwrap();
        std::fs::set_permissions(scratch.target(), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(scratch.revalidate().is_err());

        let temp_fixture = disk_backed_fixture();
        let scratch = SandboxExecutionScratch::prepare(temp_fixture.path()).unwrap();
        std::fs::remove_dir(scratch.temp()).unwrap();
        symlink(temp_fixture.path(), scratch.temp()).unwrap();
        assert!(scratch.revalidate().is_err());

        std::fs::remove_file(scratch.temp()).unwrap();
        std::fs::create_dir(scratch.temp()).unwrap();
        std::fs::set_permissions(scratch.temp(), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(scratch.revalidate().is_err());
        SandboxExecutionScratch::prepare(temp_fixture.path())
            .unwrap()
            .revalidate()
            .unwrap();
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn repin_adopts_target_and_temp_recreated_by_a_job_of_the_same_sandbox_6154() {
        let fixture = disk_backed_fixture();
        let scratch = SandboxExecutionScratch::prepare(fixture.path()).unwrap();
        assert_eq!(scratch.revalidate_or_repin().unwrap(), None);

        // A child job rebuilds both directories with its own umask.
        std::fs::remove_dir_all(scratch.target()).unwrap();
        std::fs::remove_dir_all(scratch.temp()).unwrap();
        std::fs::create_dir(scratch.target()).unwrap();
        std::fs::create_dir(scratch.temp()).unwrap();
        std::fs::set_permissions(scratch.target(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(scratch.revalidate().is_err());

        let repinned = scratch.revalidate_or_repin().unwrap().expect("re-pinned");
        repinned.revalidate().unwrap();
        assert_eq!(repinned.target(), scratch.target());
        assert_eq!(repinned.temp(), scratch.temp());
        let mode = std::fs::metadata(scratch.target())
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(mode, 0o700);
        // The original descriptor keeps re-adopting the same directories.
        assert!(scratch.revalidate_or_repin().unwrap().is_some());

        // Reclaim removed `.rsi-tmp` without recreating it: the shell recreates it.
        std::fs::remove_dir_all(scratch.temp()).unwrap();
        scratch
            .revalidate_or_repin()
            .unwrap()
            .unwrap()
            .revalidate()
            .unwrap();
        assert!(scratch.temp().is_dir());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn repin_still_refuses_symlinks_and_a_replaced_root_naming_path_and_recovery_6154() {
        let fixture = disk_backed_fixture();
        let elsewhere = disk_backed_fixture();
        let scratch = SandboxExecutionScratch::prepare(fixture.path()).unwrap();
        std::fs::remove_dir_all(scratch.temp()).unwrap();
        symlink(elsewhere.path(), scratch.temp()).unwrap();
        let refusal = scratch.revalidate_or_repin().unwrap_err().to_string();
        assert!(
            refusal.contains(&scratch.temp().display().to_string()),
            "{refusal}"
        );
        assert!(refusal.contains("recovery: remove that path"), "{refusal}");
        std::fs::remove_file(scratch.temp()).unwrap();

        std::fs::remove_dir_all(scratch.target()).unwrap();
        symlink(elsewhere.path(), scratch.target()).unwrap();
        let refusal = scratch.revalidate_or_repin().unwrap_err().to_string();
        assert!(
            refusal.contains(&scratch.target().display().to_string()),
            "{refusal}"
        );
        std::fs::remove_file(scratch.target()).unwrap();
        // Restored as real directories, the same descriptor re-pins them.
        scratch
            .revalidate_or_repin()
            .unwrap()
            .unwrap()
            .revalidate()
            .unwrap();

        // A pinned directory whose mode drifted is still refused.
        let fresh = SandboxExecutionScratch::prepare(fixture.path()).unwrap();
        std::fs::set_permissions(scratch.target(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let refusal = fresh.revalidate_or_repin().unwrap_err().to_string();
        assert!(refusal.contains("target mode is not 0700"), "{refusal}");

        // A replaced sandbox root is never re-pinned.
        let root = fixture.path().join("sandbox");
        std::fs::create_dir(&root).unwrap();
        let rooted = SandboxExecutionScratch::prepare(&root).unwrap();
        std::fs::rename(&root, fixture.path().join("moved")).unwrap();
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(root.join("target")).unwrap();
        std::fs::create_dir(root.join(".rsi-tmp")).unwrap();
        let refusal = rooted.revalidate_or_repin().unwrap_err().to_string();
        assert!(
            refusal.contains("sandbox root was replaced after preparation"),
            "{refusal}"
        );
        assert!(refusal.contains("ask the manager to relaunch"), "{refusal}");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn execution_scratch_clone_rejects_recreated_root_after_original_is_dropped_6091() {
        let fixture = disk_backed_fixture();
        let root = fixture.path().join("sandbox");
        std::fs::create_dir(&root).unwrap();
        let scratch = SandboxExecutionScratch::prepare(&root).unwrap();
        let cloned = scratch.clone();
        drop(scratch);
        // All three directories may be removed despite the retained pins.
        std::fs::remove_dir_all(&root).unwrap();
        assert!(cloned.revalidate().is_err());
        std::fs::create_dir(&root).unwrap();
        let fresh = SandboxExecutionScratch::prepare(&root).unwrap();
        assert!(cloned.revalidate().is_err());
        fresh.revalidate().unwrap();
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn execution_scratch_revalidation_rejects_mode_drift() {
        let fixture = disk_backed_fixture();
        let scratch = SandboxExecutionScratch::prepare(fixture.path()).unwrap();
        std::fs::set_permissions(scratch.target(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(scratch.revalidate().is_err());

        std::fs::set_permissions(scratch.target(), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(scratch.temp(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(scratch.revalidate().is_err());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn repeated_execution_scratch_refusal_keeps_file_descriptors_bounded() {
        let fixture = disk_backed_fixture();
        let scratch = SandboxExecutionScratch::prepare(fixture.path()).unwrap();
        std::fs::set_permissions(scratch.temp(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let descriptor_count = || std::fs::read_dir(OPEN_DESCRIPTOR_DIR).unwrap().count();
        let before = descriptor_count();
        for _ in 0..512 {
            assert!(matches!(
                scratch.revalidate(),
                Err(DaemonError::ExecutionScratchUnavailable(_))
            ));
        }
        let after = descriptor_count();
        assert!(
            // The lib-test process runs unrelated descriptor-using tests in
            // parallel. A fixed allowance absorbs that ambient churn while a
            // per-refusal leak (512 target/temp descriptors) remains decisive.
            after <= before + 64,
            "repeated refusal leaked descriptors: before={before}, after={after}"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn repeated_prepare_refusal_after_target_open_keeps_file_descriptors_bounded() {
        let fixture = disk_backed_fixture();
        let target = fixture.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let temp = session_temp_root(fixture.path());
        symlink(fixture.path(), &temp).unwrap();
        let expected_reason = if SESSION_TEMP_IS_EXTERNAL {
            format!("cannot open directory {}", temp.display())
        } else {
            "cannot open directory .rsi-tmp".to_string()
        };

        let descriptor_count = || std::fs::read_dir(OPEN_DESCRIPTOR_DIR).unwrap().count();
        let before = descriptor_count();
        let attempts = 512;
        let mut refusals = 0;
        for _ in 0..attempts {
            let error = SandboxExecutionScratch::prepare(fixture.path())
                .expect_err("symlinked .rsi-tmp must fail after target opens");
            assert!(
                error.to_string().contains(&expected_reason),
                "refusal must occur after target_fd opens: {error}"
            );
            refusals += 1;
        }
        let after = descriptor_count();
        if SESSION_TEMP_IS_EXTERNAL {
            let _ = std::fs::remove_file(&temp);
        }
        assert_eq!(refusals, attempts, "prepare refusal loop must be nonzero");
        assert!(
            // The lib-test process may run unrelated descriptor-using tests in
            // parallel. A fixed allowance still makes the original leak of
            // one target descriptor per refusal decisive.
            after <= before + 64,
            "repeated prepare refusal leaked descriptors: refusals={refusals}, before={before}, after={after}"
        );
    }

    // #1642: a recreated 0755 external temp dir owned by this user with no group/world write bits is tightened to 0700 and repinned.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn external_temp_repin_adopts_recreated_0755_dir_1642() {
        let fixture = disk_backed_fixture();
        let scratch = SandboxExecutionScratch::prepare(fixture.path()).unwrap();
        let temp = scratch.temp().to_path_buf();
        let original = scratch.temp_identity.identity;
        std::fs::remove_dir_all(&temp).unwrap();
        std::fs::create_dir(&temp).unwrap();
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(scratch.revalidate().is_err());

        let repinned = scratch.revalidate_or_repin().unwrap().expect("repinned");
        assert_ne!(repinned.temp_identity.identity, original);
        assert_eq!(permission_bits(&temp), 0o700);
        repinned.revalidate().unwrap();

        if SESSION_TEMP_IS_EXTERNAL {
            let _ = std::fs::remove_dir_all(&temp);
        } else {
            let ext = fixture.path().join("ext-tmp");
            let _held = ensure_external_temp_directory(&ext).unwrap();
            let pinned = directory_identity(_held.as_fd(), "ext-tmp").unwrap();
            std::fs::remove_dir_all(&ext).unwrap();
            std::fs::create_dir(&ext).unwrap();
            std::fs::set_permissions(&ext, std::fs::Permissions::from_mode(0o755)).unwrap();
            let (_fd, new_id) = repin_external_temp(&ext, pinned).unwrap();
            assert_ne!(new_id, pinned);
            assert_eq!(permission_bits(&ext), 0o700);
        }
    }

    // #1642: in-place 0755 mode drift on the original pinned external temp inode is refused fail-closed without tightening.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn external_temp_repin_refuses_in_place_0755_drift_1642() {
        let fixture = disk_backed_fixture();
        let scratch = SandboxExecutionScratch::prepare(fixture.path()).unwrap();
        let temp = scratch.temp().to_path_buf();
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o755)).unwrap();

        let refusal = scratch.revalidate_or_repin().unwrap_err().to_string();
        assert!(refusal.contains(&temp.display().to_string()), "{refusal}");
        assert!(refusal.contains("mode is not 0700"), "{refusal}");
        assert!(refusal.contains("recovery:"), "{refusal}");
        assert_eq!(permission_bits(&temp), 0o755);

        if SESSION_TEMP_IS_EXTERNAL {
            let _ = std::fs::remove_dir_all(&temp);
        } else {
            let ext = fixture.path().join("ext-tmp");
            let _held = ensure_external_temp_directory(&ext).unwrap();
            let pinned = directory_identity(_held.as_fd(), "ext-tmp").unwrap();
            std::fs::set_permissions(&ext, std::fs::Permissions::from_mode(0o755)).unwrap();
            let refusal = repin_external_temp(&ext, pinned).unwrap_err().to_string();
            assert!(refusal.contains(&ext.display().to_string()), "{refusal}");
            assert!(refusal.contains("mode is not 0700"), "{refusal}");
            assert!(refusal.contains("recovery:"), "{refusal}");
            assert_eq!(permission_bits(&ext), 0o755);
        }
    }

    // #1642: recreated group/world-writable dirs, symlinks, non-directories, and foreign-owned dirs are refused fail-closed with recovery guidance.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn external_temp_repin_refuses_writable_symlink_file_and_foreign_uid_1642() {
        struct ForeignOwnerReset;
        impl Drop for ForeignOwnerReset {
            fn drop(&mut self) {
                forget_foreign_owners();
            }
        }
        let _reset = ForeignOwnerReset;
        let fixture = disk_backed_fixture();
        let scratch = SandboxExecutionScratch::prepare(fixture.path()).unwrap();
        let ext = fixture.path().join("ext-tmp");
        let ext_pin = (!SESSION_TEMP_IS_EXTERNAL).then(|| {
            let fd = ensure_external_temp_directory(&ext).unwrap();
            let id = directory_identity(fd.as_fd(), "ext-tmp").unwrap();
            (fd, id)
        });
        let temp = if SESSION_TEMP_IS_EXTERNAL {
            scratch.temp().to_path_buf()
        } else {
            ext.clone()
        };
        let repin_err = || {
            let err = if SESSION_TEMP_IS_EXTERNAL {
                scratch.revalidate_or_repin().unwrap_err()
            } else {
                repin_external_temp(&temp, ext_pin.as_ref().unwrap().1).unwrap_err()
            };
            let msg = err.to_string();
            assert!(msg.contains(&temp.display().to_string()), "{msg}");
            assert!(msg.contains("recovery:"), "{msg}");
            msg
        };

        const WRITABLE_MODES: [nix::libc::mode_t; 3] = [0o777, 0o775, 0o757];
        for mode in WRITABLE_MODES {
            let _ = std::fs::remove_dir_all(&temp);
            std::fs::create_dir(&temp).unwrap();
            std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(u32::from(mode)))
                .unwrap();
            let msg = repin_err();
            assert!(msg.contains("group- or world-writable"), "{msg}");
            assert_eq!(permission_bits(&temp), mode);
        }

        let elsewhere = fixture.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_dir_all(&temp).unwrap();
        symlink(&elsewhere, &temp).unwrap();
        let msg = repin_err();
        assert!(msg.contains("symlink or non-directory"), "{msg}");
        assert!(temp.is_symlink());
        assert_eq!(permission_bits(&elsewhere), 0o755);

        std::fs::remove_file(&temp).unwrap();
        std::fs::write(&temp, "not a directory").unwrap();
        let msg = repin_err();
        assert!(msg.contains("symlink or non-directory"), "{msg}");
        assert!(temp.is_file());

        std::fs::remove_file(&temp).unwrap();
        std::fs::create_dir(&temp).unwrap();
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o755)).unwrap();
        report_foreign_owner(&temp);
        let msg = repin_err();
        assert!(msg.contains("owned by another user"), "{msg}");
        assert_eq!(permission_bits(&temp), 0o755);

        if SESSION_TEMP_IS_EXTERNAL {
            let _ = std::fs::remove_dir_all(&temp);
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn execution_scratch_rejects_cross_device_identity() {
        let root = FileIdentity {
            device: 1,
            inode: 10,
        };
        let child = FileIdentity {
            device: 2,
            inode: 11,
        };
        assert!(require_same_device(root, child, "target").is_err());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn execution_scratch_rejects_tmpfs_root_when_available() {
        let tmpfs = Path::new("/dev/shm");
        if tmpfs.is_dir() {
            assert!(SandboxExecutionScratch::prepare(tmpfs).is_err());
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn the_exclude_append_follows_no_planted_link_8881() {
        let fixture = disk_backed_fixture();
        let host = fixture.path().join("host");
        std::fs::create_dir_all(&host).unwrap();
        std::fs::write(host.join("exclude"), "kept\n").unwrap();
        let fresh = |name: &str| {
            let root = fixture.path().join(name);
            std::fs::create_dir_all(root.join(".git")).unwrap();
            root
        };
        let refused = |root: &Path| {
            let error = exclude_build_env_record(root).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidData, "{error}");
            assert_eq!(
                std::fs::read_to_string(host.join("exclude")).unwrap(),
                "kept\n"
            );
            assert_eq!(std::fs::read_dir(&host).unwrap().count(), 1);
        };

        let root = fresh("linked-info");
        symlink(&host, root.join(".git/info")).unwrap();
        refused(&root);

        let root = fresh("linked-exclude");
        std::fs::create_dir(root.join(".git/info")).unwrap();
        symlink(host.join("exclude"), root.join(".git/info/exclude")).unwrap();
        refused(&root);

        let root = fresh("fifo-exclude");
        std::fs::create_dir(root.join(".git/info")).unwrap();
        nix::unistd::mkfifo(&root.join(".git/info/exclude"), Mode::S_IRWXU).unwrap();
        refused(&root);

        let root = fresh("oversized-exclude");
        std::fs::create_dir(root.join(".git/info")).unwrap();
        std::fs::File::create(root.join(".git/info/exclude"))
            .unwrap()
            .set_len(1 << 40)
            .unwrap();
        refused(&root);

        let root = fixture.path().join("linked-git");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(host.join("info")).unwrap();
        symlink(&host, root.join(".git")).unwrap();
        assert!(exclude_build_env_record(&root).is_err());
        assert_eq!(std::fs::read_dir(host.join("info")).unwrap().count(), 0);
        std::fs::remove_dir(host.join("info")).unwrap();

        let root = fixture.path().join("forged-pointer");
        let admin = root.join("admin");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(root.join(".git"), "gitdir: admin\n").unwrap();
        std::fs::write(admin.join("commondir"), format!("{}\n", host.display())).unwrap();
        std::fs::write(
            admin.join("gitdir"),
            format!("{}\n", root.join(".git").display()),
        )
        .unwrap();
        refused(&root);

        let plant_worktree = |root: &Path, common: &Path, pointer: &Path| {
            let admin = common.join("worktrees/w");
            std::fs::create_dir_all(&admin).unwrap();
            std::fs::write(
                admin.join("gitdir"),
                format!("{}\n", root.join(".git").display()),
            )
            .unwrap();
            std::fs::write(
                root.join(".git"),
                format!("gitdir: {}\n", pointer.display()),
            )
            .unwrap();
        };

        let root = fixture.path().join("nested-forged");
        std::fs::create_dir(&root).unwrap();
        let common = root.join("a/b");
        plant_worktree(&root, &common, &common.join("worktrees/w"));
        refused(&root);
        assert!(!common.join("info").exists());

        let root = fixture.path().join("symlinked-intermediate");
        std::fs::create_dir(&root).unwrap();
        let outside = fixture.path().join("outside");
        let common = outside.join("b");
        plant_worktree(&root, &common, &root.join("a/b/worktrees/w"));
        symlink(&outside, root.join("a")).unwrap();
        refused(&root);
        assert!(!common.join("info").exists());

        let root = fixture.path().join("reenters-root");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(fixture.path().join("detour")).unwrap();
        let outside = fixture.path().join("reentry-outside");
        let common = outside.join("b");
        let pointer = fixture
            .path()
            .join("detour/../reenters-root/a/b/worktrees/w");
        plant_worktree(&root, &common, &pointer);
        symlink(&outside, root.join("a")).unwrap();
        refused(&root);
        assert!(!common.join("info").exists());

        let root = fixture.path().join("swapped-grant");
        std::fs::create_dir(&root).unwrap();
        let grant = fixture.path().join("grant");
        let real = fixture.path().join("grant-real");
        let common = real.join("b");
        std::fs::create_dir_all(&grant).unwrap();
        plant_worktree(&root, &common, &grant.join("a/b/worktrees/w"));
        symlink(&real, grant.join("a")).unwrap();
        let own = fixture.path().join("own-common");
        std::fs::create_dir(&own).unwrap();
        let error = exclude_build_env_record_against(&root, Some(&own)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData, "{error}");
        assert!(!common.join("info").exists());
        assert!(open_directory_nofollow(&grant.join("a/b")).is_err());
        assert!(open_directory_nofollow(&common).is_ok());
        exclude_build_env_record_against(&root, Some(&common)).unwrap();
        assert!(common.join("info/exclude").is_file());

        let root = fresh("own-git-dir");
        exclude_build_env_record(&root).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join(".git/info/exclude")).unwrap(),
            "/.rsi-build-env.json\n/.rsi-tmp/\n"
        );

        let root = fresh("hard-linked");
        std::fs::create_dir(root.join(".git/info")).unwrap();
        std::fs::hard_link(host.join("exclude"), root.join(".git/info/exclude")).unwrap();
        exclude_build_env_record(&root).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join(".git/info/exclude")).unwrap(),
            "kept\n/.rsi-build-env.json\n/.rsi-tmp/\n"
        );
        assert_eq!(
            std::fs::read_to_string(host.join("exclude")).unwrap(),
            "kept\n"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn prepare_refuses_a_forged_worktree_before_writing_its_exclude_8939() {
        let fixture = disk_backed_fixture();
        let root = fixture.path().join("sandbox");
        let own = fixture.path().join("own-common");
        let forged = fixture.path().join("grant/forged");
        for directory in [&root, &own] {
            std::fs::create_dir(directory).unwrap();
        }
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let admin = forged.join("worktrees/w");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(
            admin.join("gitdir"),
            format!("{}\n", root.join(".git").display()),
        )
        .unwrap();
        std::fs::write(root.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();

        let scratch = SandboxExecutionScratch::prepare_recorded(&root, Some(&own)).unwrap();
        assert!(!forged.join("info").exists());
        assert_eq!(scratch.git_common_dir(), Some(own.as_path()));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn the_target_stamp_refuses_a_target_replaced_by_a_link_8881() {
        let fixture = disk_backed_fixture();
        let root = fixture.path().join("sandbox");
        let external = fixture.path().join("external-target");
        let host = fixture.path().join("host");
        for directory in [&root, &external, &host] {
            std::fs::create_dir(directory).unwrap();
            std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let scratch =
            SandboxExecutionScratch::prepare_target(&root, external.clone(), None).unwrap();
        std::fs::remove_dir(&external).unwrap();
        symlink(&host, &external).unwrap();
        let error = scratch
            .record_build_env(&[("CARGO_BUILD_JOBS", Some("2".into()))])
            .unwrap_err();
        assert!(
            error.to_string().contains("cannot open directory"),
            "{error}"
        );
        assert_eq!(std::fs::read_dir(&host).unwrap().count(), 0);
    }

    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[tokio::test]
    async fn an_enforced_seed_runs_nothing_the_worker_planted_8881() {
        use crate::config::Config;
        let git_in = |directory: &Path, args: &[&str]| {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(directory)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "{args:?}");
        };
        for enforce in [false, true] {
            let fixture = disk_backed_fixture();
            let root = fixture.path().join("sandbox");
            std::fs::create_dir(&root).unwrap();
            git_in(&root, &["init", "-q"]);
            std::fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
            let evil = root.join("evil");
            let ran = fixture.path().join("ran");
            std::fs::write(&evil, format!("#!/bin/sh\n: > '{}'\n", ran.display())).unwrap();
            std::fs::set_permissions(&evil, std::fs::Permissions::from_mode(0o700)).unwrap();
            git_in(&root, &["config", "core.fsmonitor", evil.to_str().unwrap()]);
            let seen = fixture.path().join("seen");
            let script = fixture.path().join("seed");
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$*\" \"${{RUSTC_WRAPPER-unset}}\" \"${{SEED_BUILD_SCCACHE-unset}}\" \"$CARGO_BUILD_JOBS\" \"${{SEED_TARGET_POOL_FENCED-unset}}\" > '{}'\n{}",
                    seen.display(),
                    if enforce { "git -C \"$3\" status >/dev/null\n" } else { "" },
                ),
            )
            .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
            let runtime = RuntimeConfig::from_config(&Config::default());
            *runtime.worker_fs_isolation.write() = if enforce {
                WorkerFsIsolationMode::Enforce
            } else {
                WorkerFsIsolationMode::Off
            };
            let scratch = SandboxExecutionScratch::prepare_for_test(&root)
                .unwrap()
                .with_build_env(&runtime, true);
            install_target_pool_script_for_test(root.clone(), script);
            let planted = evil.display().to_string();
            let recorded = [
                ("RUSTC_WRAPPER".to_string(), planted.clone()),
                ("SEED_BUILD_SCCACHE".to_string(), planted.clone()),
                ("CARGO_BUILD_JOBS".to_string(), "3".to_string()),
            ];
            scratch
                .seed_target_from_pool(Some(&recorded))
                .await
                .unwrap();
            let seen = std::fs::read_to_string(seen).unwrap();
            let lines: Vec<_> = seen.lines().collect();
            assert_eq!(lines[0].contains("--build-missing"), !enforce, "{seen}");
            assert_ne!(lines[1], planted, "{seen}");
            assert_ne!(lines[2], planted, "{seen}");
            assert_eq!(lines[3], "3", "{seen}");
            assert_eq!(lines[4], if enforce { "1" } else { "unset" }, "{seen}");
            assert!(!ran.exists(), "the planted program ran on the host");
        }
    }
}
