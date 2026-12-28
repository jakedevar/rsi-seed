//! The worker filesystem isolation seam of every CLI provider launch (hub
//! #6613 slice 1).
//!
//! Each provider launch computes a [`FencePlan`] before it builds its
//! transport ([`plan`]) and calls [`FencePlan::apply`] once, directly after
//! `ScopedWorkerCommand::wrap_unspawned` (the five sites: Claude direct, the
//! detached-turn spool, Codex direct, Antigravity direct and the Codex
//! app-server). The fence goes on the wrapped command, so `systemd-run
//! --scope` itself is confined and forks the provider inside the domain (F13).
//!
//! Modes (`worker_fs_isolation`, read at each launch from the runtime config
//! the daemon installs at start):
//!
//! - `off` (default): [`FencePlan::apply`] returns at once; argv, env, cwd and
//!   the `Command` are byte-identical to a build without this module.
//! - `probe`: never confines, never refuses; a launch schedules the D8 canary
//!   in the background (coalesced, at most once per [`PROBE_MIN_INTERVAL`]).
//! - `enforce`: confines Claude CLI launches (direct and detached) and refuses
//!   every launch it cannot fence with a typed reason
//!   (`worker_fs_isolation_unsupported`, `worker_fs_isolation_probe_failed`)
//!   that reaches the launch result, the status read and the
//!   `worker_fs_isolation_degraded` health condition (decision D1). Each
//!   enforced Claude launch runs on its own per-sandbox `CLAUDE_CONFIG_DIR`
//!   (`claude_config`, hub #6679): the shared `~/.claude` is never granted,
//!   and a refused sandbox, target, TMPDIR or config-dir grant refuses the
//!   launch instead of running it half-granted. The dir holds an access-only
//!   copy of the operator's login (no refresh token), refused with
//!   `worker_fs_isolation_login_expiring` when the operator's token is about
//!   to expire, kept current and removed by `login_copy` (hub #6921, #6933);
//! #7697: under `enforce` the daemon refreshes that login (`login_refresh`, #6928) and confines the host tools of the in-process routes (`host_tools`).
//! #7697: `enforce` also confines Codex CLI and CodexAppServer launches on a per-sandbox `CODEX_HOME` (`codex_home`).
//! #8895: `enforce` also confines Antigravity launches on a per-sandbox `HOME` (`agy_home`).
//!
//! The claim is narrow (`rsi_common::worker_fs_isolation::CLAIM`): in-tree
//! reads and writes, and on Landlock ABI 9 or newer no Unix connect outside the
//! policy's sockets, which closes the same-UID user manager (`systemd-run
//! --user`, hub #6636); below ABI 9 that stays residual `user_bus_reachable`.
//! A scope-wrapped launch is confined by an exec helper inside the scope
//! (`apply`, `exec_helper_main`): `systemd-run` must reach the user manager
//! to create the scope, so it runs unfenced and the helper installs the
//! ruleset before the provider starts.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use rsi_common::worker_fs_isolation::{
    ExtraPath, HostAnchors, LaunchRefusal, ProbeReport, REASON_LOGIN_EXPIRING, REASON_PROBE_FAILED,
    REASON_UNSUPPORTED, SessionFsPolicy, WorkerFsIsolationMode, WorkerIsolationStatus,
};
use rsid_leaf::toolchain::{self, Reach, ToolchainResolver};
use rsid_leaf::worker_fs_isolation::{canary, host, landlock, state};
use rsid_store::sandbox::target_unshare::privatize_target;
use tokio::process::Command;

mod agy_home;
pub mod claude_config;
pub(crate) mod codex_home;
mod codex_login_refresh;
pub(crate) mod host_tools;
mod login_copy;
mod login_refresh;
mod manager;
pub mod scoped_env;

pub use agy_home::AgyLoginSweep;
pub use claude_config::claude_master_config_dir;
pub use codex_home::CodexLoginSweep;
pub use host_tools::{run_confined_tool, unconfinable};
pub(crate) use manager::recorded_manager_root;
pub use manager::{
    MANAGER_SCRATCH_RECLAIM_PER_PASS, MANAGER_SCRATCH_SCAN_PER_PASS, ManagerScratchReclaim,
    ScratchPlan, manager_roots, manager_scratch_root, manager_seat_root, prepare_manager_scratch,
    prepare_manager_scratch_in, reclaim_roots, retired_roots,
};
pub use rsid_leaf::worker_fs_isolation::host_tool::{HostToolFence, ScopedChildren, ScopedProgram};

#[must_use]
pub fn fenced_codex_home(sandbox_root: &Path) -> PathBuf {
    sandbox_root
        .join(claude_config::SCRATCH_NAME)
        .join(codex_home::DIR_NAME)
}

/// Open and unlink the tool server's refusal record through the same directory
/// descriptor. A session can replace its temporary directory before settlement.
#[cfg(unix)]
pub fn take_tool_server_refusal(root: &Path) -> Option<std::fs::File> {
    use claude_config::fs::open_existing;
    use rsi_common::identity;

    let dir = if identity::SESSION_TEMP_IS_EXTERNAL {
        open_existing(&identity::session_temp_root(root), &[])
    } else {
        open_existing(root, &[identity::SESSION_TEMP_DIR_NAME])
    }
    .ok()??;
    let record = dir.open_regular(identity::REFUSAL_RECORD_FILENAME);
    let _ = dir.remove(identity::REFUSAL_RECORD_FILENAME);
    let (file, _) = record.ok()??;
    Some(file)
}

pub use login_copy::{
    LoginCopySweep, SWEEP_INTERVAL, WITHDRAW_AFTER_FAILED_PASSES, run_login_copy_loop,
    sweep_login_copies,
};
pub use login_refresh::{
    LoginRefreshFailure, LoginRefreshOutcome, LoginRefreshRunner, LoginRefresher, RefreshRun,
    RefreshedLogin,
};

use crate::claude::LaunchConfig;
use crate::config::RuntimeConfig;
use crate::error::{DaemonError, Result};

/// A background probe after a launch runs at most this often.
pub const PROBE_MIN_INTERVAL: Duration = Duration::from_secs(30);
/// `enforce` re-runs the canary before a launch when the last green one is
/// older than this.
pub const ENFORCE_PROBE_MAX_AGE: Duration = Duration::from_secs(600);

static RUNTIME: OnceLock<Arc<RuntimeConfig>> = OnceLock::new();

/// Install the daemon's runtime config (once, at start). Without it every
/// launch is `off`.
pub fn install_runtime(runtime: Arc<RuntimeConfig>) {
    let _ = RUNTIME.set(runtime);
}

fn runtime() -> Option<&'static Arc<RuntimeConfig>> {
    RUNTIME.get()
}

/// The configured mode (`off` without an installed runtime config).
#[must_use]
pub fn mode() -> WorkerFsIsolationMode {
    runtime().map_or(WorkerFsIsolationMode::Off, |runtime| {
        runtime.worker_fs_isolation()
    })
}

fn extra_paths() -> Arc<Vec<ExtraPath>> {
    runtime().map_or_else(Arc::default, |runtime| {
        runtime.worker_fs_isolation_extra_paths()
    })
}

/// Which provider transport is launching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FenceProvider {
    ClaudeCli,
    CodexCli,
    AgyCli,
    CodexAppServer,
    InProcess(InProcessRoute),
}

impl FenceProvider {
    fn label(self) -> &'static str {
        match self {
            Self::ClaudeCli => "Claude",
            Self::CodexCli => "Codex",
            Self::AgyCli => "Antigravity",
            Self::CodexAppServer => "CodexAppServer",
            Self::InProcess(route) => route.label(),
        }
    }
}

/// A provider route whose agent loop runs inside the daemon process and whose
/// model-driven tools (Harness `shell`/`exec_command`/`git`/file tools/MCP
/// stdio, Local `bash`/`read_file`/`write_file`) run on the host as the
/// daemon's UID, outside any provider command the fence can wrap (#6677).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InProcessRoute {
    /// `SessionProvider::Harness`.
    Harness,
    /// `SessionProvider::OpenRouter` on the Harness route.
    OpenRouterHarness,
    /// `SessionProvider::Bedrock` on the Harness route.
    BedrockHarness,
    /// `SessionProvider::Local` (the in-process OpenAI-compatible loop).
    Local,
}

impl InProcessRoute {
    fn label(self) -> &'static str {
        match self {
            Self::Harness => "Harness",
            Self::OpenRouterHarness => "OpenRouter",
            Self::BedrockHarness => "Bedrock",
            Self::Local => "Local",
        }
    }
}

/// One exemption: a Harness-loop launch bound to a container (`exec_target`,
/// #3176) registers only the container-side tools, whose commands run inside
/// the pinned task container through `docker exec`, never on the host; every
/// host-touching tool stays unregistered. It is allowed and is not counted as
/// confined. Local never runs a container target.
pub fn in_process_gate(
    mode: WorkerFsIsolationMode,
    route: InProcessRoute,
    config: &LaunchConfig,
) -> Result<()> {
    host_tools::fence_for(mode, route, config).map(drop)
}

// #7697: the launch-time decision the loop's host tools keep for its whole life; a mode change applies at the next launch.
pub fn host_tool_fence(
    mode: WorkerFsIsolationMode,
    route: InProcessRoute,
    config: &LaunchConfig,
) -> Result<Option<HostToolFence>> {
    let fence = host_tools::fence_for(mode, route, config)?;
    if fence.is_some() {
        state::record_confined(config.rsi_session_id);
    }
    Ok(fence)
}

#[cfg(any(test, feature = "test-seam"))]
pub fn host_tool_fence_with(
    route: InProcessRoute,
    socket: Option<&Path>,
    anchors: &HostAnchors,
    sandbox: &host::SandboxFsFacts,
    extra: &[ExtraPath],
    scoped: ScopedChildren,
) -> Result<HostToolFence> {
    host_tools::enforce_in_process(route, None, socket, anchors, sandbox, extra, scoped)
}

impl InProcessRoute {
    #[must_use]
    pub fn for_harness_provider(provider: Option<rsi_common::SessionProvider>) -> Self {
        match provider {
            Some(rsi_common::SessionProvider::OpenRouter) => Self::OpenRouterHarness,
            Some(rsi_common::SessionProvider::Bedrock) => Self::BedrockHarness,
            _ => Self::Harness,
        }
    }
}

/// The decision for one launch.
pub(crate) struct FencePlan(Plan);

enum Plan {
    Off,
    Probe,
    Enforce(Box<EnforceInputs>),
}

struct EnforceInputs {
    provider: FenceProvider,
    anchors: HostAnchors,
    host: host::HostFsFacts,
    sandbox: host::SandboxFsFacts,
    env: Vec<(String, Option<OsString>)>,
    extra: Arc<Vec<ExtraPath>>,
    session: Option<uuid::Uuid>,
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

/// A typed refusal: recorded for the status read and the health condition,
/// returned as a structured error whose message and `data.code` lead with
/// the stable code. Raised before any provider process is spawned.
fn refuse(provider: FenceProvider, code: &'static str, detail: String) -> DaemonError {
    refuse_named(provider.label(), code, detail)
}

fn refuse_named(provider: &str, code: &'static str, detail: String) -> DaemonError {
    let refusal = LaunchRefusal {
        at: now_rfc3339(),
        provider: provider.to_string(),
        code: code.to_string(),
        detail: detail.clone(),
    };
    tracing::warn!(provider = refusal.provider, code, %detail, "worker_fs_isolation refused a launch");
    state::record_refusal(refusal);
    let next_action = if code == REASON_LOGIN_EXPIRING
        && matches!(provider, "Codex" | "CodexAppServer")
    {
        "refresh the operator's Codex login on the host (run codex there), then relaunch"
    } else if code == REASON_LOGIN_EXPIRING && provider == "Antigravity" {
        "refresh the operator's Antigravity login on the host (run agy there), then relaunch"
    } else if code == REASON_LOGIN_EXPIRING {
        "refresh the operator's Claude login on the host (run claude there), then relaunch"
    } else {
        "set worker_fs_isolation to probe (or off) for this fleet, or fix what GetWorkerIsolationStatus reports, then relaunch"
    };
    DaemonError::StructuredRpc {
        rpc_code: -32602,
        message: format!("{code}: {detail}"),
        data: serde_json::json!({
            "code": code,
            "provider": provider,
            "detail": detail,
            "next_action": next_action,
        }),
    }
}

fn refuse_launch(
    config: &LaunchConfig,
    provider: FenceProvider,
    code: &'static str,
    detail: String,
) -> DaemonError {
    let seat = config
        .execution_scratch
        .as_ref()
        .and_then(|scratch| scratch.manager_seat());
    let detail = match (config.rsi_session_id, seat) {
        (Some(id), Some(seat)) => format!("session {id} seat {seat}: {detail}"),
        (Some(id), None) if config.execution_scratch.is_none() => {
            format!("session {id} seat unknown: {detail}")
        }
        _ => detail,
    };
    refuse(provider, code, detail)
}

fn probe_refusal(provider: FenceProvider, probe: &ProbeReport) -> DaemonError {
    refuse(
        provider,
        REASON_PROBE_FAILED,
        probe.error.clone().unwrap_or_else(|| {
            let red: Vec<_> = probe
                .cases
                .iter()
                .filter(|case| !case.ok)
                .map(|case| case.name.as_str())
                .collect();
            format!("canary red: {}", red.join(", "))
        }),
    )
}

/// The provider's view of an environment variable: the command's explicit
/// value (or removal) over the daemon's own environment.
fn env_snapshot(cmd: &Command) -> Vec<(String, Option<OsString>)> {
    cmd.as_std()
        .get_envs()
        .filter_map(|(key, value)| {
            key.to_str()
                .map(|key| (key.to_string(), value.map(ToOwned::to_owned)))
        })
        .collect()
}

fn lookup(snapshot: &[(String, Option<OsString>)], name: &str) -> Option<OsString> {
    match snapshot.iter().find(|(key, _)| key == name) {
        Some((_, value)) => value.clone(),
        None => rsi_common::identity::env_var_os(name),
    }
}

/// True when a Claude launch with this environment (the command's own
/// variables over the daemon's) authenticates with the operator's account
/// login: none of [`claude_config::NON_ACCOUNT_ROUTE_ENV`] is set (hub
/// #7017).
fn account_route(snapshot: &[(String, Option<OsString>)]) -> bool {
    !claude_config::NON_ACCOUNT_ROUTE_ENV
        .iter()
        .any(|name| lookup(snapshot, name).is_some_and(|value| !value.is_empty()))
}

// #1624: macOS /tmp is a root-owned symlink to /private/tmp, which O_NOFOLLOW walks in seed_for_launch otherwise refuse.
#[cfg(target_os = "macos")]
fn canonical_scratch_temp(path: &Path) -> PathBuf {
    match path.strip_prefix(rsi_common::identity::MACOS_SESSION_TEMP_BASE) {
        Ok(rest) => Path::new("/private/tmp").join(rest),
        Err(_) => path.to_path_buf(),
    }
}

#[cfg(not(target_os = "macos"))]
fn canonical_scratch_temp(path: &Path) -> PathBuf {
    path.to_path_buf()
}

// #1630: macOS keeps TMPDIR outside the sandbox for SUN_LEN (#8750), so place provider config dirs inside <sandbox>/.rsi-tmp for SessionFsPolicy::for_launch.
#[cfg(target_os = "macos")]
fn provider_config_dir(sandbox: &host::SandboxFsFacts, dir_name: &str) -> Option<PathBuf> {
    sandbox.tmpdir.as_ref()?;
    Some(
        sandbox
            .working_dir
            .join(claude_config::SCRATCH_NAME)
            .join(dir_name),
    )
}

#[cfg(not(target_os = "macos"))]
fn provider_config_dir(sandbox: &host::SandboxFsFacts, dir_name: &str) -> Option<PathBuf> {
    sandbox
        .tmpdir
        .as_deref()
        .map(|tmpdir| tmpdir.join(dir_name))
}

fn sandbox_facts(config: &LaunchConfig) -> Option<host::SandboxFsFacts> {
    let working_dir = config.working_dir.clone()?;
    let scratch = config.execution_scratch.as_ref();
    Some(host::SandboxFsFacts {
        working_dir,
        cargo_target_dir: scratch
            .map(|scratch| scratch.target().to_path_buf())
            .or_else(|| config.cargo_target_dir.clone()),
        tmpdir: scratch.map(|scratch| canonical_scratch_temp(scratch.temp())),
        git_common_dir: scratch
            .and_then(|scratch| scratch.git_common_dir())
            .map(Path::to_path_buf),
        daemon_rw_dirs: Vec::new(),
    })
}

/// Decide this launch's fence. `binary` is the provider executable and `cmd`
/// the unwrapped provider command (its explicit environment is the
/// provider's). `off` and `probe` touch nothing and allocate nothing; an
/// `enforce` Claude launch gets its per-sandbox `CLAUDE_CONFIG_DIR` set on
/// `cmd` (hub #6679, `claude_config`).
pub(crate) fn plan(
    provider: FenceProvider,
    config: &LaunchConfig,
    binary: &Path,
    cmd: &mut Command,
) -> Result<FencePlan> {
    let plan = plan_with(mode(), provider, config, binary, cmd)?;
    plan.prefer_pinned_toolchain(&toolchain::installed(), config, cmd);
    Ok(plan)
}

/// `PATH` for a command of the session whose project `project` is, when that
/// pins a toolchain. `policy` is the fence the command runs in.
pub(crate) fn pinned_path(
    project: &Path,
    base: Option<&std::ffi::OsStr>,
    policy: Option<&SessionFsPolicy>,
) -> Option<OsString> {
    let pin = toolchain::project_pin(project)?;
    let reach = Reach {
        anchors: &anchors()?,
        extra: &extra_paths(),
        working_dir: project,
        policy,
    };
    pin.session_path(&toolchain::installed(), base, &reach)
}

// #1624: capture OS and Seatbelt/Landlock availability separately so plan_with decision logic is testable without applying a profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EnforceBackend {
    os: &'static str,
    landlock_available: bool,
    seatbelt_already_confined: bool,
    seatbelt_available: bool,
}

impl EnforceBackend {
    fn current() -> Self {
        #[cfg(target_os = "linux")]
        {
            Self {
                os: "linux",
                landlock_available: landlock::available(),
                seatbelt_already_confined: false,
                seatbelt_available: false,
            }
        }
        #[cfg(target_os = "macos")]
        {
            let already_confined = rsid_leaf::worker_fs_isolation::seatbelt::already_confined();
            let available = !already_confined
                && rsid_leaf::worker_fs_isolation::seatbelt::available()
                && Path::new("/usr/bin/sandbox-exec").is_file();
            Self {
                os: "macos",
                landlock_available: false,
                seatbelt_already_confined: already_confined,
                seatbelt_available: available,
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            Self {
                os: std::env::consts::OS,
                landlock_available: false,
                seatbelt_already_confined: false,
                seatbelt_available: false,
            }
        }
    }

    fn check(self) -> std::result::Result<(), String> {
        match self.os {
            "linux" => {
                if self.landlock_available {
                    Ok(())
                } else {
                    Err("the kernel has no Landlock ABI 3 or newer".into())
                }
            }
            "macos" => {
                if self.seatbelt_already_confined {
                    Err(
                        "macOS Seatbelt cannot enforce: this process already runs under a Seatbelt profile (nested Seatbelt profiles are refused by the kernel)"
                            .into(),
                    )
                } else if !self.seatbelt_available {
                    Err("macOS Seatbelt is unavailable on this host".into())
                } else {
                    Ok(())
                }
            }
            other => Err(format!("no worker filesystem fence on {other} yet")),
        }
    }
}

pub(crate) fn plan_with(
    mode: WorkerFsIsolationMode,
    provider: FenceProvider,
    config: &LaunchConfig,
    binary: &Path,
    cmd: &mut Command,
) -> Result<FencePlan> {
    plan_with_backend(
        mode,
        provider,
        config,
        binary,
        cmd,
        EnforceBackend::current(),
        anchors,
        ensure_recent_probe,
    )
}

#[allow(clippy::too_many_arguments)]
fn plan_with_backend(
    mode: WorkerFsIsolationMode,
    provider: FenceProvider,
    config: &LaunchConfig,
    binary: &Path,
    cmd: &mut Command,
    backend: EnforceBackend,
    resolve_anchors: impl FnOnce() -> Option<HostAnchors>,
    run_probe: impl FnOnce() -> ProbeReport,
) -> Result<FencePlan> {
    if mode == WorkerFsIsolationMode::Off {
        return Ok(FencePlan(Plan::Off));
    }
    state::set_mode(mode);
    if mode == WorkerFsIsolationMode::Probe {
        schedule_probe("launch");
        return Ok(FencePlan(Plan::Probe));
    }
    if matches!(provider, FenceProvider::InProcess(_)) {
        return Err(unfenceable_command(provider));
    }
    if let Err(detail) = backend.check() {
        return Err(refuse_launch(config, provider, REASON_UNSUPPORTED, detail));
    }
    let Some(sandbox) = sandbox_facts(config) else {
        return Err(refuse_launch(
            config,
            provider,
            REASON_UNSUPPORTED,
            "the launch has no working directory to confine to".into(),
        ));
    };
    let Some(anchors) = resolve_anchors() else {
        return Err(refuse_launch(
            config,
            provider,
            REASON_UNSUPPORTED,
            "no home directory to anchor the never-grantable list".into(),
        ));
    };
    let probe = run_probe();
    if !probe.ok {
        return Err(probe_refusal(provider, &probe));
    }
    enforce_command(
        provider,
        config,
        binary,
        cmd,
        anchors,
        sandbox,
        extra_paths(),
    )
}

fn unfenceable_command(provider: FenceProvider) -> DaemonError {
    refuse(
        provider,
        REASON_UNSUPPORTED,
        format!(
            "the worker filesystem fence covers Claude, Codex, CodexAppServer and Antigravity launches; a {} launch cannot be fenced under enforce",
            provider.label()
        ),
    )
}

// #1646: prepend a trusted macOS developer git directory ahead of PATH without duplicating a leading entry.
#[cfg(target_os = "macos")]
fn prepend_path_dir(base: Option<&std::ffi::OsStr>, dir: &Path) -> OsString {
    let base = base
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| std::ffi::OsStr::new("/usr/bin:/bin"));
    if std::env::split_paths(base).next().as_deref() == Some(dir) {
        return base.to_os_string();
    }
    let mut path = OsString::from(dir.as_os_str());
    path.push(":");
    path.push(base);
    path
}

fn enforce_command(
    provider: FenceProvider,
    config: &LaunchConfig,
    binary: &Path,
    cmd: &mut Command,
    anchors: HostAnchors,
    sandbox: host::SandboxFsFacts,
    extra: Arc<Vec<ExtraPath>>,
) -> Result<FencePlan> {
    // #1646: prepend the trusted macOS developer git dir to PATH before host::gather_host so fenced workers bypass /usr/bin/git xcrun.
    #[cfg(target_os = "macos")]
    if matches!(
        provider,
        FenceProvider::ClaudeCli
            | FenceProvider::CodexCli
            | FenceProvider::CodexAppServer
            | FenceProvider::AgyCli
    ) && let Some(dev_bin) = canary::macos_trusted_developer_git_dir()
    {
        let base = lookup(&env_snapshot(cmd), "PATH");
        cmd.env("PATH", prepend_path_dir(base.as_deref(), &dev_bin));
    }
    match provider {
        FenceProvider::ClaudeCli => {
            enforce_claude(provider, config, binary, cmd, anchors, sandbox, extra)
        }
        FenceProvider::CodexCli | FenceProvider::CodexAppServer => {
            enforce_codex(provider, config, binary, cmd, anchors, sandbox, extra)
        }
        FenceProvider::AgyCli => {
            enforce_agy(provider, config, binary, cmd, anchors, sandbox, extra)
        }
        FenceProvider::InProcess(_) => Err(unfenceable_command(provider)),
    }
}

// #8898: a target seeded outside enforce still holds hard links to pool files.
fn private_cargo_target(provider: FenceProvider, sandbox: &host::SandboxFsFacts) -> Result<()> {
    let Some(target) = sandbox.cargo_target_dir.as_deref() else {
        return Ok(());
    };
    privatize_target(target).map(drop).map_err(|error| {
        refuse(
            provider,
            REASON_UNSUPPORTED,
            format!(
                "the cargo target {} could not be given private copies of its shared files: {error}",
                target.display()
            ),
        )
    })
}

// #9658: Effective UID for unified Seed helper trust validation (parameterized in unit tests).
#[cfg(unix)]
pub(crate) fn current_effective_uid() -> u32 {
    nix::unistd::Uid::effective().as_raw()
}

// #9658: Non-Unix fallback for effective UID helper.
#[cfg(not(unix))]
pub(crate) fn current_effective_uid() -> u32 {
    0
}

// #9658: Pure Unix UID/mode check for a Seed helper executable, testable deterministically
// #9658: even when tests run as root (`uid == 0`).
// #1661: gate to unix-or-test so pure assertions run unconditionally on every platform without non-Unix dead_code.
#[cfg(any(unix, test))]
pub(crate) fn is_trusted_seed_helper_uid_mode(file_uid: u32, file_mode: u32, euid: u32) -> bool {
    if file_uid != euid && file_uid != 0 {
        return false;
    }
    if (file_mode & 0o022) != 0 || (file_mode & 0o6000) != 0 || (file_mode & 0o111) == 0 {
        return false;
    }
    if file_uid == euid && (file_mode & 0o100) == 0 {
        return false;
    }
    true
}

// #9658: Pure Unix UID/mode check for the immediate parent directory of Seed helpers:
// #9658: must be owned by `euid` or root (`0`) and never group/world-writable (even sticky `/tmp`).
#[cfg(unix)]
pub(crate) fn is_trusted_immediate_dir_uid_mode(dir_uid: u32, dir_mode: u32, euid: u32) -> bool {
    (dir_uid == euid || dir_uid == 0) && (dir_mode & 0o022) == 0
}

// #9658: True when `/proc/self/uid_map` maps host root UID `0` into this user namespace.
#[cfg(any(target_os = "linux", all(unix, test)))]
fn uid_map_maps_host_root(map: &str) -> bool {
    map.lines().any(|line| {
        let mut fields = line.split_whitespace();
        let (Some(_inside), Some(outside), Some(len)) =
            (fields.next(), fields.next(), fields.next())
        else {
            return false;
        };
        let (Ok(outside), Ok(len)) = (outside.parse::<u64>(), len.parse::<u64>()) else {
            return false;
        };
        outside == 0 && len > 0
    })
}

// #9658: System root UID visible on `/` for proper-ancestor checks. On a normal host where host
// #9658: UID 0 is mapped this is strictly `0`; only inside a Linux rootless user namespace where
// #9658: host UID 0 is unmapped and `/` reports `overflowuid` does it return `overflowuid` so
// #9658: system ancestors (`/`, `/var`, `/var/tmp`) remain recognizable while immediate helper
// #9658: dirs and binaries still strictly require `euid` or `0`.
#[cfg(unix)]
fn trusted_ancestor_root_uid() -> u32 {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt as _;
        let host_root_mapped = std::fs::read_to_string("/proc/self/uid_map")
            .ok()
            .as_deref()
            .is_none_or(uid_map_maps_host_root);
        if !host_root_mapped
            && let Ok(overflow) = std::fs::read_to_string("/proc/sys/kernel/overflowuid")
            && let Ok(overflow_uid) = overflow.trim().parse::<u32>()
            && std::fs::symlink_metadata("/").is_ok_and(|meta| meta.uid() == overflow_uid)
        {
            return overflow_uid;
        }
    }
    0
}

// #9658: Pure Unix UID/mode check for every proper ancestor above the immediate helper dir:
// #9658: must be owned by `euid`, root (`0`), or `anc_root_uid` (strictly `0` outside unmapped
// #9658: rootless Linux userns) and either non-group/world-writable (`0o022`) or sticky (`0o1000`).
#[cfg(unix)]
pub(crate) fn is_trusted_ancestor_dir_uid_mode(
    anc_uid: u32,
    anc_mode: u32,
    euid: u32,
    anc_root_uid: u32,
) -> bool {
    (anc_uid == euid || anc_uid == 0 || anc_uid == anc_root_uid)
        && ((anc_mode & 0o022) == 0 || (anc_mode & 0o1000) != 0)
}

// #9658: Validate that `meta` (from `symlink_metadata`) describes a trusted regular non-symlink
// #9658: executable owned by `euid` or root (`0`), not group/world-writable (`0o022`), and not
// #9658: setuid/setgid (`0o6000`).
pub(crate) fn is_trusted_seed_helper_file_meta(meta: &std::fs::Metadata, euid: u32) -> bool {
    if !meta.file_type().is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if !is_trusted_seed_helper_uid_mode(meta.uid(), meta.mode(), euid) {
            return false;
        }
    }
    #[cfg(not(unix))]
    let _ = euid;
    true
}

// #9658: Validate that `dir` is an absolute, non-root, canonical, non-symlink directory owned by
// #9658: `euid` or root (`0`), strictly non-group/world-writable (`0o022`), free of
// #9658: `daemon.operator-key`, and that every proper ancestor above `dir` is a non-symlink dir
// #9658: owned by `euid` or root (`0`) that is either non-writable or sticky (`0o1000`).
pub(crate) fn validate_trusted_seed_helper_parent_dir(dir: &Path, euid: u32) -> Option<PathBuf> {
    if !dir.is_absolute() || dir.parent().is_none() {
        return None;
    }
    let dir_meta = std::fs::symlink_metadata(dir).ok()?;
    if !dir_meta.is_dir() || dir_meta.file_type().is_symlink() {
        return None;
    }
    let real_dir = std::fs::canonicalize(dir).ok()?;
    if real_dir != dir {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if !is_trusted_immediate_dir_uid_mode(dir_meta.uid(), dir_meta.mode(), euid) {
            return None;
        }
    }
    #[cfg(not(unix))]
    let _ = euid;
    if !matches!(
        std::fs::symlink_metadata(real_dir.join(rsi_common::identity::OPERATOR_KEY_FILENAME)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound
    ) {
        return None;
    }
    // #9658: Walk every proper ancestor above `real_dir` with POSIX sticky-bit ownership checks.
    #[cfg(unix)]
    let anc_root_uid = trusted_ancestor_root_uid();
    for anc in real_dir.ancestors().skip(1) {
        let anc_meta = std::fs::symlink_metadata(anc).ok()?;
        if !anc_meta.is_dir() || anc_meta.file_type().is_symlink() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            if !is_trusted_ancestor_dir_uid_mode(
                anc_meta.uid(),
                anc_meta.mode(),
                euid,
                anc_root_uid,
            ) {
                return None;
            }
        }
        if anc.parent().is_some()
            && std::fs::symlink_metadata(anc.join(rsi_common::identity::OPERATOR_KEY_FILENAME))
                .is_ok()
        {
            return None;
        }
    }
    Some(real_dir)
}

// #9658: Resolve host user homes from passwd + `$HOME` without adding new crate dependencies.
fn host_user_homes_for_seed_helper() -> Vec<PathBuf> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut homes = rsi_common::identity::old_harness::user_homes();
    #[cfg(unix)]
    if let Ok(Some(user)) = nix::unistd::User::from_uid(nix::unistd::Uid::current())
        && !user.dir.as_os_str().is_empty()
        && !homes.contains(&user.dir)
    {
        homes.push(user.dir);
    }
    homes
}

// #9658: Resolve explicit sandbox base override from `SEED_SANDBOX_DIR` or `SEED_SANDBOX_BASE`.
fn host_sandbox_base_override() -> Option<PathBuf> {
    rsi_common::identity::env_nonempty("SEED_SANDBOX_DIR")
        .or_else(|_| rsi_common::identity::env_nonempty("SEED_SANDBOX_BASE"))
        .ok()
        .map(PathBuf::from)
}

// #9658: Check whether `real_dir` overlaps `root` (or its canonicalized reading) in either direction.
fn dir_overlaps_path(real_dir: &Path, root: &Path) -> bool {
    if real_dir.starts_with(root) || root.starts_with(real_dir) {
        return true;
    }
    if let Ok(canonical) = std::fs::canonicalize(root)
        && (real_dir.starts_with(&canonical) || canonical.starts_with(real_dir))
    {
        return true;
    }
    false
}

// #9658: Unified protected-path rejection shared by Seed hook executable resolution AND
// #9658: `worker_isolation` sibling helper directory grants so both reject the exact same
// #9658: protected anchors (`$HOME`, default `~/.rsi-seed`, active `$SEED_HOME`/`data_dir`,
// #9658: `sandbox_base`/`SEED_SANDBOX_DIR`, old-harness roots, and `never_grant` rules).
fn is_protected_seed_helper_dir(
    real_dir: &Path,
    homes: &[PathBuf],
    seed_home: Option<&Path>,
    sandbox_base: Option<&Path>,
    anchors: Option<&HostAnchors>,
    old_harness: &rsi_common::identity::old_harness::Property,
) -> bool {
    let mut all_homes = homes.to_vec();
    if let Some(a) = anchors
        && !all_homes.contains(&a.home)
    {
        all_homes.push(a.home.clone());
    }
    for home in &all_homes {
        let mut variants = vec![home.clone()];
        if let Ok(canonical) = std::fs::canonicalize(home)
            && !variants.contains(&canonical)
        {
            variants.push(canonical);
        }
        for home_variant in &variants {
            if real_dir == *home_variant || home_variant.starts_with(real_dir) {
                return true;
            }
            let default_seed_home = home_variant.join(rsi_common::identity::HOME_DIR_NAME);
            if dir_overlaps_path(real_dir, &default_seed_home) {
                return true;
            }
        }
    }
    if let Some(seed_home) = seed_home
        && dir_overlaps_path(real_dir, seed_home)
    {
        return true;
    }
    if let Some(sandbox_base) = sandbox_base
        && dir_overlaps_path(real_dir, sandbox_base)
    {
        return true;
    }
    if old_harness.overlaps(real_dir).is_some() {
        return true;
    }
    if rsi_common::identity::old_harness::Property::for_user_homes(&all_homes)
        .overlaps(real_dir)
        .is_some()
    {
        return true;
    }
    if let Some(anchors) = anchors {
        if dir_overlaps_path(real_dir, &anchors.data_dir)
            || dir_overlaps_path(real_dir, &anchors.sandbox_base)
        {
            return true;
        }
        if rsi_common::worker_fs_isolation::old_harness_conflict(real_dir, anchors).is_some() {
            return true;
        }
        let rules = rsi_common::worker_fs_isolation::never_grant(anchors);
        if rsi_common::worker_fs_isolation::never_grant_conflict(real_dir, &rules).is_some() {
            return true;
        }
    }
    false
}

// #9658: Validate a Seed helper executable (`seed-rpc`) against the unified parent/ancestor dir,
// #9658: uid, mode, `$HOME`, `~/.rsi-seed`, `$SEED_HOME`, `sandbox_base`, `never_grant`, and
// #9658: old-harness trust standard.
pub(crate) fn trusted_seed_helper_executable_with_euid(
    path: &Path,
    euid: u32,
    homes: &[PathBuf],
    seed_home: Option<&Path>,
    sandbox_base: Option<&Path>,
    anchors: Option<&HostAnchors>,
    old_harness: &rsi_common::identity::old_harness::Property,
) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let parent = path.parent()?;
    let real_dir = validate_trusted_seed_helper_parent_dir(parent, euid)?;
    let file_name = path.file_name()?;
    let real_path = real_dir.join(file_name);
    if real_path != path {
        return None;
    }
    let file_meta = std::fs::symlink_metadata(&real_path).ok()?;
    if !is_trusted_seed_helper_file_meta(&file_meta, euid) {
        return None;
    }
    if is_protected_seed_helper_dir(
        &real_dir,
        homes,
        seed_home,
        sandbox_base,
        anchors,
        old_harness,
    ) {
        return None;
    }
    Some(real_path)
}

// #9658: Validate a Seed helper executable against the live host effective UID, homes, `SEED_HOME`,
// #9658: `SEED_SANDBOX_DIR`/`SEED_SANDBOX_BASE`, `HostAnchors`/`never_grant`, and `old_harness_property()`.
pub(crate) fn trusted_seed_helper_executable(path: &Path) -> Option<PathBuf> {
    let homes = host_user_homes_for_seed_helper();
    let seed_home = rsi_common::identity::env_nonempty(rsi_common::identity::ENV_HOME)
        .ok()
        .map(PathBuf::from);
    let sandbox_base = host_sandbox_base_override();
    let host_anchors = anchors();
    trusted_seed_helper_executable_with_euid(
        path,
        current_effective_uid(),
        &homes,
        seed_home.as_deref(),
        sandbox_base.as_deref(),
        host_anchors.as_ref(),
        rsi_common::identity::old_harness_property(),
    )
}

// #9658: (#9635) Verify a candidate sibling helper binary directory without following symlinks and
// #9658: (#9635) reject `$HOME`, `$SEED_HOME`, `daemon.operator-key`, sandbox roots, old-harness
// #9658: (#9635) property, or any never-grantable path.
fn trusted_seed_helper_dir_from(dir: &Path, anchors: &HostAnchors) -> Option<PathBuf> {
    trusted_seed_helper_dir_from_with_euid(dir, anchors, current_effective_uid())
}

// #9658: Parameterized `euid` implementation of `trusted_seed_helper_dir_from` enforcing unified
// #9658: dir/ancestor/helper uid, mode, fail-closed sibling error handling, and protected anchors.
fn trusted_seed_helper_dir_from_with_euid(
    dir: &Path,
    anchors: &HostAnchors,
    euid: u32,
) -> Option<PathBuf> {
    let real_dir = validate_trusted_seed_helper_parent_dir(dir, euid)?;
    // #9658: Fail closed if either sibling helper (`seed-agent-mcp` or `seed-rpc`) exists in any
    // #9658: untrusted state (symlink, non-regular, wrong uid, writable, setuid/setgid, or non-exec)
    // #9658: or returns any non-`NotFound` metadata error; require at least one trusted helper.
    let mut has_trusted_helper = false;
    for helper in [
        rsi_common::identity::HELPER_AGENT_MCP,
        rsi_common::identity::HELPER_RPC,
    ] {
        match std::fs::symlink_metadata(real_dir.join(helper)) {
            Ok(helper_meta) => {
                if !is_trusted_seed_helper_file_meta(&helper_meta, euid) {
                    return None;
                }
                has_trusted_helper = true;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    if !has_trusted_helper {
        return None;
    }
    let homes = host_user_homes_for_seed_helper();
    let seed_home = rsi_common::identity::env_nonempty(rsi_common::identity::ENV_HOME)
        .ok()
        .map(PathBuf::from);
    let sandbox_base = host_sandbox_base_override();
    if is_protected_seed_helper_dir(
        &real_dir,
        &homes,
        seed_home.as_deref(),
        sandbox_base.as_deref(),
        Some(anchors),
        rsi_common::identity::old_harness_property(),
    ) {
        return None;
    }
    Some(real_dir)
}

// #9635: Push a verified sibling helper binary dir into `host.provider_binary_dirs` when
// #9658: `seed_agent_tools`, `rsi_session_id`, and `rsi_session_token` are all set (preserving `missing=0`).
fn maybe_grant_seed_helper_dir_from(
    config: &LaunchConfig,
    anchors: &HostAnchors,
    host: &mut host::HostFsFacts,
    candidate_dir: Option<&Path>,
) {
    if !(config.seed_agent_tools
        && config.rsi_session_id.is_some()
        && config.rsi_session_token.is_some())
    {
        return;
    }
    let Some(parent) = candidate_dir else {
        return;
    };
    if let Some(dir) = trusted_seed_helper_dir_from(parent, anchors)
        && !host.provider_binary_dirs.contains(&dir)
    {
        host.provider_binary_dirs.push(dir);
    }
}

// #9635: Resolve and conditionally grant this daemon's own sibling helper directory.
fn maybe_grant_seed_helper_dir(
    config: &LaunchConfig,
    anchors: &HostAnchors,
    host: &mut host::HostFsFacts,
) {
    let exe = std::env::current_exe().ok();
    let parent = exe.as_deref().and_then(Path::parent);
    maybe_grant_seed_helper_dir_from(config, anchors, host, parent);
}

/// The `enforce` plan of a Claude launch once the mode, OS, kernel and canary
/// checks passed: seed and set the per-sandbox config dir, then gather the
/// host facts the fence is built from. Split out so the launch smoke test can
/// drive it with a test home.
pub(crate) fn enforce_claude(
    provider: FenceProvider,
    config: &LaunchConfig,
    binary: &Path,
    cmd: &mut Command,
    anchors: HostAnchors,
    sandbox: host::SandboxFsFacts,
    extra: Arc<Vec<ExtraPath>>,
) -> Result<FencePlan> {
    refresh_sandbox_rolling(config);
    private_cargo_target(provider, &sandbox)?;
    // hub #6679: the shared `~/.claude` and `~/.claude.json` are code the
    // operator's unfenced CLI runs, so they are never granted. The launch
    // gets its own config dir inside the sandbox's private scratch, seeded by
    // the daemon from the operator's config before the fence goes up.
    let Some(config_dir) = provider_config_dir(&sandbox, claude_config::DIR_NAME) else {
        return Err(refuse_launch(config,
            provider,
            REASON_UNSUPPORTED,
            "the launch has no sandbox scratch (TMPDIR) to hold its own Claude config dir, and the shared ~/.claude is never granted".into(),
        ));
    };
    let launch_env = env_snapshot(cmd);
    let master = claude_config::Master::resolve(
        &anchors.home,
        lookup(&launch_env, "CLAUDE_CONFIG_DIR").map(PathBuf::from),
    );
    match claude_config::seed_for_launch(
        &master,
        &config_dir,
        config
            .execution_scratch
            .as_ref()
            .and_then(|scratch| scratch.manager_project_dir())
            .or(config.working_dir.as_deref()),
        config.resume_session_id.as_deref(),
        claude_config::now_ms(),
        account_route(&launch_env),
    ) {
        Ok(()) => {}
        // hub #6921: the sandbox gets no refresh token, so a login too close
        // to expiry is refused by name rather than lost part-way through.
        Err(claude_config::SeedError::Login(detail)) => {
            return Err(refuse_launch(
                config,
                provider,
                REASON_LOGIN_EXPIRING,
                detail,
            ));
        }
        Err(claude_config::SeedError::Refused(detail)) => {
            return Err(refuse_launch(config, provider, REASON_UNSUPPORTED, detail));
        }
        Err(claude_config::SeedError::Prepare(detail)) => {
            return Err(refuse_launch(
                config,
                provider,
                REASON_UNSUPPORTED,
                format!(
                    "cannot prepare the per-sandbox Claude config dir {}: {detail}",
                    config_dir.display()
                ),
            ));
        }
    }
    cmd.env("CLAUDE_CONFIG_DIR", &config_dir);
    // #9736: inside the granted session TMPDIR, so the fence needs no new grant.
    // Opened without following a link: an earlier turn can write there.
    if let Some(session_tmp) = sandbox.tmpdir.as_deref() {
        let cli_tmp = session_tmp.join(claude_config::CLI_TMPDIR_NAME);
        claude_config::fs::open_chain(session_tmp, &[], Some(claude_config::CLI_TMPDIR_NAME))
            .map_err(|detail| {
                refuse_launch(
                    config,
                    provider,
                    REASON_UNSUPPORTED,
                    format!(
                        "cannot prepare the Claude CLI temp dir {}: {detail}",
                        cli_tmp.display()
                    ),
                )
            })?;
        cmd.env(claude_config::CLI_TMPDIR_ENV, &cli_tmp);
    }
    let env = env_snapshot(cmd);
    let mut host = host::gather_host(&anchors, &|name| lookup(&env, name), Some(binary));
    // #9635: Grant the verified daemon sibling helper directory for Seed MCP under enforce.
    maybe_grant_seed_helper_dir(config, &anchors, &mut host);
    Ok(FencePlan(Plan::Enforce(Box::new(EnforceInputs {
        provider,
        anchors,
        host,
        sandbox,
        env,
        extra,
        session: config.rsi_session_id,
    }))))
}

fn codex_account_route(config: &LaunchConfig) -> bool {
    matches!(
        config.provider,
        None | Some(
            rsi_common::SessionProvider::Codex | rsi_common::SessionProvider::CodexAppServer
        )
    )
}

pub(crate) fn enforce_codex(
    provider: FenceProvider,
    config: &LaunchConfig,
    binary: &Path,
    cmd: &mut Command,
    anchors: HostAnchors,
    mut sandbox: host::SandboxFsFacts,
    extra: Arc<Vec<ExtraPath>>,
) -> Result<FencePlan> {
    refresh_sandbox_rolling(config);
    private_cargo_target(provider, &sandbox)?;
    let Some(codex_dir) = provider_config_dir(&sandbox, codex_home::DIR_NAME) else {
        return Err(refuse_launch(config,
            provider,
            REASON_UNSUPPORTED,
            "the launch has no sandbox scratch (TMPDIR) to hold its own CODEX_HOME, and the shared ~/.codex is never granted".into(),
        ));
    };
    let launch_env = env_snapshot(cmd);
    let master = codex_home::operator_home(
        &anchors.home,
        lookup(&launch_env, "CODEX_HOME").map(PathBuf::from),
    );
    // #9505: the home Codex executes helpers from and reads configuration and environment from is the daemon's; a launch with no place for it outside the shell sandbox's write roots is refused before anything is seeded.
    let args: Vec<std::ffi::OsString> = cmd.as_std().get_args().map(Into::into).collect();
    let args: Vec<&std::ffi::OsStr> = args.iter().map(AsRef::as_ref).collect();
    let session_tmpdir = lookup(&launch_env, "TMPDIR").map(PathBuf::from);
    let turns = codex_home::shell_write_roots(
        &args,
        &sandbox.working_dir,
        &[sandbox.tmpdir.as_deref(), session_tmpdir.as_deref()],
    )
    .and_then(|roots| {
        let candidates = [
            anchors.daemon_state_dir.as_deref(),
            Some(anchors.data_dir.as_path()),
        ]
        .map(|dir| dir.map(|dir| dir.join("turns")));
        codex_home::protected_turns(&candidates, &roots)
    })
    .map_err(|detail| refuse_launch(config, provider, REASON_UNSUPPORTED, detail))?;
    let now = chrono::Utc::now();
    let seeded = codex_home::seed_for_launch(&codex_home::Seed {
        master_home: &master,
        dir: &codex_dir,
        now_ms: now.timestamp_millis(),
        now_rfc3339: &now.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
        account_route: codex_account_route(config),
    });
    match seeded {
        Ok(()) => {}
        Err(claude_config::SeedError::Login(detail)) => {
            return Err(refuse_launch(
                config,
                provider,
                REASON_LOGIN_EXPIRING,
                detail,
            ));
        }
        Err(claude_config::SeedError::Refused(detail)) => {
            return Err(refuse_launch(config, provider, REASON_UNSUPPORTED, detail));
        }
        Err(claude_config::SeedError::Prepare(detail)) => {
            return Err(refuse_launch(
                config,
                provider,
                REASON_UNSUPPORTED,
                format!(
                    "cannot prepare the per-sandbox Codex home {}: {detail}",
                    codex_dir.display()
                ),
            ));
        }
    }
    let launch_home = codex_home::prepare_launch_home(&codex_home::LaunchHome {
        turns: &turns,
        state_home: &codex_dir,
        sandbox_root: &sandbox.working_dir,
        master_home: &master,
        args: &args,
    })
    .map_err(|detail| {
        refuse_launch(
            config,
            provider,
            REASON_UNSUPPORTED,
            format!(
                "cannot prepare the Codex launch home under {}: {detail}",
                turns.display()
            ),
        )
    })?;
    cmd.env("CODEX_HOME", &launch_home);
    sandbox.daemon_rw_dirs.push(launch_home);
    let env = env_snapshot(cmd);
    let mut host = host::gather_host(&anchors, &|name| lookup(&env, name), Some(binary));
    // #9635: Grant the verified daemon sibling helper directory for Seed MCP under enforce.
    maybe_grant_seed_helper_dir(config, &anchors, &mut host);
    host.provider_config_dir = Some(codex_dir);
    host.provider_config_dir_shared = false;
    Ok(FencePlan(Plan::Enforce(Box::new(EnforceInputs {
        provider,
        anchors,
        host,
        sandbox,
        env,
        extra,
        session: config.rsi_session_id,
    }))))
}

pub(crate) fn enforce_agy(
    provider: FenceProvider,
    config: &LaunchConfig,
    binary: &Path,
    cmd: &mut Command,
    anchors: HostAnchors,
    sandbox: host::SandboxFsFacts,
    extra: Arc<Vec<ExtraPath>>,
) -> Result<FencePlan> {
    refresh_sandbox_rolling(config);
    private_cargo_target(provider, &sandbox)?;
    let Some(agy_dir) = provider_config_dir(&sandbox, agy_home::DIR_NAME) else {
        return Err(refuse_launch(config,
            provider,
            REASON_UNSUPPORTED,
            "the launch has no sandbox scratch (TMPDIR) to hold its own Antigravity home, and the shared ~/.gemini is never granted".into(),
        ));
    };
    let operator_cli = agy_home::operator_cli_dir(&anchors.home);
    let agent_mcp = config
        .rsi_session_id
        .and(config.rsi_session_token.as_ref())
        .and_then(|_| {
            std::env::current_exe()
                .ok()?
                .parent()
                .map(|dir| dir.join(rsi_common::identity::HELPER_AGENT_MCP))
        })
        .filter(|path| path.is_absolute() && path.is_file());
    let seeded = agy_home::seed_for_launch(&agy_home::Seed {
        operator_cli: &operator_cli,
        dir: &agy_dir,
        now_ms: claude_config::now_ms(),
        working_dir: &sandbox.working_dir,
        resume: config.resume_session_id.as_deref(),
        agent_mcp: agent_mcp.as_deref(),
        seed_agent_tools: config.seed_agent_tools,
        server_args: &crate::claude::seed_agent_mcp_args(config),
        operator_home: &anchors.home,
    });
    match seeded {
        Ok(()) => {}
        Err(claude_config::SeedError::Login(detail)) => {
            return Err(refuse_launch(
                config,
                provider,
                REASON_LOGIN_EXPIRING,
                detail,
            ));
        }
        Err(claude_config::SeedError::Refused(detail)) => {
            return Err(refuse_launch(config, provider, REASON_UNSUPPORTED, detail));
        }
        Err(claude_config::SeedError::Prepare(detail)) => {
            return Err(refuse_launch(
                config,
                provider,
                REASON_UNSUPPORTED,
                format!(
                    "cannot prepare the per-sandbox Antigravity home {}: {detail}",
                    agy_dir.display()
                ),
            ));
        }
    }
    // #8895: grants follow the operator's environment, gathered before `HOME` moves into the sandbox.
    let env = env_snapshot(cmd);
    let mut host = host::gather_host(&anchors, &|name| lookup(&env, name), Some(binary));
    // #9635: Grant the verified daemon sibling helper directory for Seed MCP under enforce.
    maybe_grant_seed_helper_dir(config, &anchors, &mut host);
    host.provider_config_dir = Some(agy_dir.clone());
    host.provider_config_dir_shared = false;
    agy_home::redirect_home(cmd, &anchors.home, &anchors.data_dir, &agy_dir, &|name| {
        lookup(&env, name)
    });
    Ok(FencePlan(Plan::Enforce(Box::new(EnforceInputs {
        provider,
        anchors,
        host,
        sandbox,
        env,
        extra,
        session: config.rsi_session_id,
    }))))
}

fn refresh_sandbox_rolling(config: &LaunchConfig) {
    if config
        .execution_scratch
        .as_ref()
        .is_some_and(|scratch| scratch.manager_project_dir().is_some())
    {
        return;
    }
    // Hub #7188 F8: an enforced worker cannot `git fetch origin` (no key, no
    // agent), so the daemon moves its `origin/rolling` forward from the hub's own
    // tracking ref before the fence goes up, while no process of it runs. A
    // failure never blocks the launch: the ref only goes stale.
    if let Some(root) = &config.working_dir {
        match rsid_store::sandbox::git_worktree::private_layout::refresh_origin_rolling(root) {
            Ok(Some(tip)) => {
                tracing::info!(root = %root.display(), %tip, "refreshed a sandbox origin/rolling");
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(root = %root.display(), %error, "could not refresh a sandbox origin/rolling");
            }
        }
    }
}

impl FencePlan {
    /// Put a pinned project's toolchain proxies first on the launch's `PATH`.
    /// The grants were gathered from the `PATH` before this, so a pin, which an
    /// agent writes, adds none.
    fn prefer_pinned_toolchain(
        &self,
        resolver: &ToolchainResolver,
        config: &LaunchConfig,
        cmd: &mut Command,
    ) {
        let Some(project) = config.working_dir.as_deref() else {
            return;
        };
        let Some(pin) = toolchain::project_pin(project) else {
            return;
        };
        let (anchors, extra, policy) = match &self.0 {
            Plan::Enforce(inputs) => (
                Some(inputs.anchors.clone()),
                Arc::clone(&inputs.extra),
                Some(launch_policy(inputs, None)),
            ),
            Plan::Off | Plan::Probe => (anchors(), extra_paths(), None),
        };
        let Some(anchors) = anchors else {
            return;
        };
        let reach = Reach {
            anchors: &anchors,
            extra: &extra,
            working_dir: project,
            policy: policy.as_ref(),
        };
        let base = lookup(&env_snapshot(cmd), "PATH");
        if let Some(path) = pin.session_path(resolver, base.as_deref(), &reach) {
            cmd.env("PATH", path).env_remove("RUSTUP_TOOLCHAIN");
        }
    }

    pub(crate) fn grant_codex_history(&mut self, home: PathBuf) {
        if let Plan::Enforce(inputs) = &mut self.0 {
            inputs.sandbox.daemon_rw_dirs.push(home);
        }
    }

    pub(crate) fn codex_rollout_scope(&self) -> crate::codex::CodexRolloutScope {
        match &self.0 {
            Plan::Enforce(inputs)
                if matches!(
                    inputs.provider,
                    FenceProvider::CodexCli | FenceProvider::CodexAppServer
                ) =>
            {
                inputs
                    .host
                    .provider_config_dir
                    .clone()
                    .map(crate::codex::CodexRolloutScope::fenced)
                    .unwrap_or_default()
            }
            _ => crate::codex::CodexRolloutScope::default(),
        }
    }

    // #8895: true when the prompt went into a fenced Antigravity home; the caller writes it nowhere else.
    pub(crate) fn place_agy_system_prompt(&self, cmd: &mut Command, prompt: &str) -> Result<bool> {
        let Plan::Enforce(inputs) = &self.0 else {
            return Ok(false);
        };
        let Some(dir) = inputs
            .host
            .provider_config_dir
            .as_deref()
            .filter(|_| inputs.provider == FenceProvider::AgyCli)
        else {
            return Ok(false);
        };
        let path = agy_home::write_system_prompt(dir, prompt)
            .map_err(|detail| refuse(inputs.provider, REASON_UNSUPPORTED, detail))?;
        cmd.env("GEMINI_SYSTEM_MD", path);
        Ok(true)
    }

    /// True when this plan confines the launch.
    #[must_use]
    pub(crate) fn confines(&self) -> bool {
        matches!(self.0, Plan::Enforce(_))
    }

    /// The one seam call, directly after `wrap_unspawned`. `spool` is the
    /// detached-turn spool directory the shim writes (granted rw). `off` and
    /// `probe` change nothing.
    pub(crate) fn apply(&self, cmd: &mut Command, spool: Option<&Path>) -> Result<()> {
        self.apply_with_env_cleared(cmd, spool, false)
    }

    // #1620: carry an explicit env_cleared flag because Command::get_envs omits whether env_clear() was called.
    pub(crate) fn apply_with_env_cleared(
        &self,
        cmd: &mut Command,
        spool: Option<&Path>,
        env_cleared: bool,
    ) -> Result<()> {
        let Plan::Enforce(inputs) = &self.0 else {
            return Ok(());
        };
        let started = Instant::now();
        let policy = launch_policy(inputs, spool);
        // hub #6679: a grant the launch cannot run without was refused (a
        // planted symlink, a dir in another sandbox, a shared config dir):
        // refuse the launch rather than run it half-granted.
        if let Some(refused) = policy.required_refusal() {
            return Err(refuse(
                inputs.provider,
                REASON_UNSUPPORTED,
                format!(
                    "the {} grant {} was refused: {}",
                    refused.source,
                    refused.path.display(),
                    refused.reason
                ),
            ));
        }
        let mut fence = landlock::LandlockFence::from_policy(&policy)
            .map_err(|error| refuse(inputs.provider, REASON_UNSUPPORTED, error.to_string()))?;
        // #9025: only agy opens its PTY slave by path; a host that refuses keeps the fence without it.
        if inputs.provider == FenceProvider::AgyCli
            && let Err(error) = fence.isolate_devpts()
        {
            tracing::warn!(session = ?inputs.session, %error, "agy run_command has no PTY");
        }
        if rsid_core::process_control::worker_scope_of_command(cmd.as_std()).is_some() {
            // hub #6636: `systemd-run --scope` must reach the user manager, so
            // the ruleset is installed by the exec helper inside the scope,
            // not on `systemd-run` itself.
            let rebuilt = fence
                .confine_scoped(cmd.as_std(), &helper_program())
                .map_err(|error| refuse(inputs.provider, REASON_UNSUPPORTED, error.to_string()))?;
            *cmd = Command::from(rebuilt);
            rsid_core::process_control::configure_tokio_process_group(
                cmd,
                rsid_core::process_control::ProcessContainment::Group,
            )
            .map_err(|error| refuse(inputs.provider, REASON_UNSUPPORTED, error.to_string()))?;
        } else {
            #[cfg(not(target_os = "macos"))]
            {
                let _ = env_cleared;
                fence.confine_tokio(cmd);
            }
            #[cfg(target_os = "macos")]
            {
                let source = cmd.as_std();
                let mut child = fence.tokio_command(source.get_program());
                replay_seatbelt_command(source, &mut child, env_cleared).map_err(|error| {
                    refuse(inputs.provider, REASON_UNSUPPORTED, error.to_string())
                })?;
                *cmd = child;
            }
        }
        state::record_confined(inputs.session);
        state::record_fence_build(u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX));
        tracing::info!(
            session = ?inputs.session,
            grants = policy.grants.len(),
            missing = fence.missing().len(),
            "worker_fs_isolation confined a provider launch"
        );
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn replay_seatbelt_command(
    source: &std::process::Command,
    child: &mut Command,
    env_cleared: bool,
) -> Result<()> {
    // #1620: honor explicit env_clear() while keeping inherited parent env and explicit sets/removals otherwise.
    child.args(source.get_args());
    if env_cleared {
        child.env_clear();
    }
    for (key, value) in source.get_envs() {
        match value {
            Some(value) => {
                child.env(key, value);
            }
            None => {
                child.env_remove(key);
            }
        }
    }
    if let Some(dir) = source.get_current_dir() {
        child.current_dir(dir);
    }
    rsid_core::process_control::configure_tokio_process_group(
        child,
        rsid_core::process_control::ProcessContainment::Group,
    )
}

/// The exec helper's program (hub #6636): this daemon's own binary, reached
/// through its `/proc` link so a binary replaced by a deploy still runs until
/// the daemon restarts. `rsid --worker-fence-exec` is the helper's mode.
fn helper_program() -> PathBuf {
    PathBuf::from(format!("/proc/{}/exe", std::process::id()))
}

/// The `--worker-fence-exec` mode of the daemon binary (hub #6636): `args` is
/// `<fd> -- <program> <args>...`. Installs the ruleset passed on `<fd>` and
/// execs the program; returns the exit code only when it could not (the
/// program never runs unfenced).
// Usage: `<fd> --private-devpts <rights> -- <program> <args>...`
#[must_use]
pub fn exec_helper_main(args: &[OsString]) -> i32 {
    let parsed = match args {
        [fd, flag, rights, dash, program, rest @ ..]
            if flag == landlock::HELPER_DEVPTS_FLAG && dash == "--" =>
        {
            rights
                .to_str()
                .and_then(|rights| rights.parse::<u64>().ok())
                .map(|rights| (fd, Some(rights), program, rest))
        }
        [fd, dash, program, rest @ ..] if dash == "--" => Some((fd, None, program, rest)),
        _ => None,
    }
    .filter(|(fd, ..)| {
        fd.to_str().and_then(|fd| fd.parse::<i32>().ok()) == Some(landlock::HELPER_RULESET_FD)
    });
    let Some((_, devpts, program, rest)) = parsed else {
        eprintln!(
            "rsid: usage: --worker-fence-exec {} [--private-devpts <rights>] -- <program> [args]",
            landlock::HELPER_RULESET_FD
        );
        return 2;
    };
    let error = landlock::exec_confined(landlock::HELPER_RULESET_FD, devpts, program, rest);
    eprintln!(
        "rsid: worker fence exec of {} failed: {error}",
        program.to_string_lossy()
    );
    126
}

fn launch_policy(inputs: &EnforceInputs, spool: Option<&Path>) -> SessionFsPolicy {
    let mut sandbox = inputs.sandbox.clone();
    sandbox.daemon_rw_dirs.extend(spool.map(Path::to_path_buf));
    let launch = host::launch_inputs(
        &inputs.host,
        &sandbox,
        &|name| lookup(&inputs.env, name),
        &inputs.extra,
    );
    SessionFsPolicy::for_launch(&launch, &inputs.anchors)
}

fn anchors() -> Option<HostAnchors> {
    HostAnchors::for_this_host(crate::config::sandbox_base_from_env())
}

fn probe_age(probe: &ProbeReport) -> Option<Duration> {
    let at = chrono::DateTime::parse_from_rfc3339(&probe.at).ok()?;
    (chrono::Utc::now() - at.with_timezone(&chrono::Utc))
        .to_std()
        .ok()
}

/// The last probe when green and fresh, else a new synchronous one (the
/// launch path is synchronous; the canary takes tens of milliseconds).
fn ensure_recent_probe() -> ProbeReport {
    if let Some(probe) = state::last_probe()
        && probe.ok
        && probe_age(&probe).is_some_and(|age| age < ENFORCE_PROBE_MAX_AGE)
    {
        return probe;
    }
    let run = || run_probe("enforce_preflight");
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(run)
        }
        _ => run(),
    }
}

// #9084: a new install enforces only where Landlock ABI 3 and a green canary hold.
#[must_use]
pub fn host_can_fence() -> bool {
    #[cfg(target_os = "linux")]
    {
        landlock::kernel_abi().is_some_and(|abi| abi >= 3) && ensure_recent_probe().ok
    }
    #[cfg(target_os = "macos")]
    {
        EnforceBackend::current().check().is_ok() && ensure_recent_probe().ok
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        false
    }
}

/// Run the canary in the background unless one is running or ran within
/// [`PROBE_MIN_INTERVAL`].
fn schedule_probe(trigger: &'static str) {
    if state::last_probe()
        .as_ref()
        .and_then(probe_age)
        .is_some_and(|age| age < PROBE_MIN_INTERVAL)
    {
        return;
    }
    if !state::try_begin_probe() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("rsi-wfi-probe".into())
        .spawn(move || {
            run_probe_inner(trigger);
        });
    if spawned.is_err() {
        state::abandon_probe();
    }
}

/// Run the D8 canary now under the host policy and publish the report.
pub fn run_probe(trigger: &str) -> ProbeReport {
    let _ = state::try_begin_probe();
    run_probe_inner(trigger)
}

// #1626: tests must never default to sweeping or creating canary scratch under the real ~/.rsi-seed when SEED_HOME or an explicit home root is absent.
fn in_test_process() -> bool {
    cfg!(test)
        || rsi_common::identity::env_names()
            .iter()
            .any(|k| k == "CARGO_MANIFEST_DIR" || k == "NEXTEST")
}

fn real_default_seed_homes() -> Vec<PathBuf> {
    let mut homes = Vec::new();
    let mut push_home = |home: &Path| {
        let default_dir = rsi_common::worker_fs_isolation::canonical_prefix(
            &rsi_common::identity::default_home_of(home),
        );
        if !homes.contains(&default_dir) {
            homes.push(default_dir);
        }
    };
    if let Some(home) = rsi_common::identity::env_var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
    {
        push_home(&home);
    }
    #[cfg(unix)]
    if let Ok(Some(user)) = nix::unistd::User::from_uid(nix::unistd::Uid::current())
        && !user.dir.as_os_str().is_empty()
    {
        push_home(&user.dir);
    }
    homes
}

fn path_is_under_any(path: &Path, roots: &[PathBuf]) -> bool {
    let candidate = rsi_common::worker_fs_isolation::canonical_prefix(path);
    roots
        .iter()
        .any(|root| candidate == *root || candidate.starts_with(root))
}

fn is_plain_absolute(path: &Path) -> bool {
    path.is_absolute()
        && !path
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
}

fn probe_scratch_dir(
    anchors: &HostAnchors,
    in_test: bool,
    explicit_home: Option<&Path>,
    seed_home_env: Option<&Path>,
    blocked_defaults: &[PathBuf],
) -> std::result::Result<(PathBuf, PathBuf), String> {
    let data_dir = if let Some(explicit) = explicit_home {
        if !is_plain_absolute(explicit) {
            return Err(format!(
                "{REASON_UNSUPPORTED}: explicit canary home root {} must be an absolute path without `..`",
                explicit.display()
            ));
        }
        rsi_common::worker_fs_isolation::canonical_prefix(explicit)
    } else if in_test {
        let Some(env_home) = seed_home_env else {
            return Err(format!(
                "{REASON_UNSUPPORTED}: refusing to use a default home for worker isolation canary scratch during tests without {} or an explicit home root",
                rsi_common::identity::ENV_HOME
            ));
        };
        if !is_plain_absolute(env_home) {
            return Err(format!(
                "{REASON_UNSUPPORTED}: {} ({}) must be an absolute path without `..`",
                rsi_common::identity::ENV_HOME,
                env_home.display()
            ));
        }
        rsi_common::worker_fs_isolation::canonical_prefix(env_home)
    } else {
        rsi_common::worker_fs_isolation::canonical_prefix(&anchors.data_dir)
    };
    if in_test && path_is_under_any(&data_dir, blocked_defaults) {
        return Err(format!(
            "{REASON_UNSUPPORTED}: refusing to use default {} ({}) for worker isolation canary scratch during tests",
            rsi_common::identity::HOME_DIR_NAME,
            data_dir.display()
        ));
    }
    let scratch = data_dir.join("worker-isolation-canary");
    Ok((data_dir, scratch))
}

fn failed_probe_report(trigger: &str, error: String) -> ProbeReport {
    let report = ProbeReport {
        at: now_rfc3339(),
        trigger: trigger.to_string(),
        ok: false,
        wall_ms: 0,
        cases: Vec::new(),
        missing_grants: Vec::new(),
        error: Some(error),
    };
    state::finish_probe(report.clone(), None);
    report
}

fn run_probe_inner(trigger: &str) -> ProbeReport {
    let seed_home_env = rsi_common::identity::env_nonempty(rsi_common::identity::ENV_HOME)
        .ok()
        .map(PathBuf::from);
    run_probe_inner_with(
        trigger,
        in_test_process(),
        None,
        seed_home_env.as_deref(),
        &real_default_seed_homes(),
    )
}

fn run_probe_inner_with(
    trigger: &str,
    in_test: bool,
    explicit_home: Option<&Path>,
    seed_home_env: Option<&Path>,
    blocked_defaults: &[PathBuf],
) -> ProbeReport {
    let Some(mut anchors) = anchors() else {
        return failed_probe_report(
            trigger,
            format!("{REASON_UNSUPPORTED}: no home directory to anchor the never-grantable list"),
        );
    };
    let (data_dir, scratch) = match probe_scratch_dir(
        &anchors,
        in_test,
        explicit_home,
        seed_home_env,
        blocked_defaults,
    ) {
        Ok(resolved) => resolved,
        Err(error) => return failed_probe_report(trigger, error),
    };
    anchors.data_dir = data_dir;
    sweep_stale_canaries_guarded(&scratch, in_test, blocked_defaults);
    let binary = crate::provider_cli::resolve("claude");
    let env = |name: &str| rsi_common::identity::env_var_os(name);
    let host_facts = host::gather_host(&anchors, &env, binary.as_deref());
    let extra = extra_paths();
    #[cfg(target_os = "macos")]
    let helper_ref: Option<&Path> = None;
    #[cfg(not(target_os = "macos"))]
    let helper = helper_program();
    #[cfg(not(target_os = "macos"))]
    let helper_ref: Option<&Path> = Some(&helper);
    // #1624: macOS Seatbelt confines the canary payload directly without a Linux systemd scope wrapper.
    #[cfg(target_os = "macos")]
    let wrap = Ok;
    #[cfg(not(target_os = "macos"))]
    let wrap = scoped;
    let (report, policy) = canary::run(
        &canary::CanaryRun {
            trigger,
            scratch_parent: &scratch,
            daemon_pid: std::process::id(),
            home: &anchors.home,
            helper: helper_ref,
            allocate_private: &allocate_canary_private,
        },
        |layout| {
            let mut facts = host_facts.clone();
            facts.messaging_socket_dir = Some(layout.socks.clone());
            // hub #6679: the canary stands in for an enforced Claude launch,
            // which runs on its per-sandbox config dir, never `~/.claude`.
            let config_dir = layout.tmpdir.join(claude_config::DIR_NAME);
            let _ = std::fs::create_dir_all(&config_dir);
            facts.provider_config_dir = Some(config_dir);
            facts.provider_config_dir_shared = false;
            let launch = host::launch_inputs(
                &facts,
                &host::SandboxFsFacts {
                    working_dir: layout.sandbox.clone(),
                    cargo_target_dir: Some(layout.target.clone()),
                    tmpdir: Some(layout.tmpdir.clone()),
                    git_common_dir: Some(layout.common.clone()),
                    daemon_rw_dirs: Vec::new(),
                },
                &env,
                &extra,
            );
            SessionFsPolicy::for_launch(&launch, &anchors)
        },
        wrap,
    );
    tracing::info!(
        trigger,
        ok = report.ok,
        wall_ms = report.wall_ms,
        error = ?report.error,
        "worker_fs_isolation canary finished"
    );
    state::finish_probe(report.clone(), policy);
    report
}

fn allocate_canary_private(
    hub: &Path,
    root: &Path,
    branch: &str,
    commit: &str,
) -> std::result::Result<(), String> {
    use rsid_store::sandbox::git_worktree::private_layout;
    private_layout::allocate_private_locked(
        hub,
        root,
        branch,
        commit,
        private_layout::SandboxTreeScope::Full,
    )
    .map_err(|error| error.to_string())
}

/// Remove canary directories a crashed run left behind (older than ten
/// minutes, so a concurrent run keeps its own).
fn sweep_stale_canaries_guarded(scratch: &Path, in_test: bool, blocked_defaults: &[PathBuf]) {
    if in_test && path_is_under_any(scratch, blocked_defaults) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(scratch) else {
        return;
    };
    for entry in entries.flatten() {
        let stale = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > Duration::from_secs(600));
        if stale {
            // #9517: through the check; the scratch lies under the seed home, and this makes it so.
            let _ = rsi_common::identity::remove_dir_all_owned(&entry.path());
        }
    }
}

/// Wrap the canary payload exactly as a provider launch is wrapped
/// (`systemd-run --user --scope` on Linux), so the scope path is proven.
#[cfg(not(target_os = "macos"))]
fn scoped(payload: std::process::Command) -> std::result::Result<std::process::Command, String> {
    let inner = Command::from(payload);
    let wrapped =
        rsid_ops::process_scope::ScopedWorkerCommand::wrap_unspawned(&inner, uuid::Uuid::new_v4())
            .map_err(|error| format!("worker scope wrapper: {error}"))?;
    let source = wrapped.as_std();
    let mut rebuilt = std::process::Command::new(source.get_program());
    rebuilt.args(source.get_args());
    if let Some(dir) = source.get_current_dir() {
        rebuilt.current_dir(dir);
    }
    for (key, value) in source.get_envs() {
        match value {
            Some(value) => {
                rebuilt.env(key, value);
            }
            None => {
                rebuilt.env_remove(key);
            }
        }
    }
    rebuilt.stdin(std::process::Stdio::null());
    Ok(rebuilt)
}

/// The `GetWorkerIsolationStatus` report.
#[must_use]
pub fn status() -> WorkerIsolationStatus {
    state::status(mode(), landlock::kernel_abi())
}

/// Start the supervisor: install the runtime config and run the canary at
/// start and whenever the mode changes to `probe` or `enforce`.
pub fn spawn_supervisor(runtime: Arc<RuntimeConfig>) {
    install_runtime(Arc::clone(&runtime));
    tokio::spawn(async move {
        let mut last = WorkerFsIsolationMode::Off;
        let mut first = true;
        loop {
            let mode = runtime.worker_fs_isolation();
            state::set_mode(mode);
            if mode != WorkerFsIsolationMode::Off && (first || mode != last) {
                let trigger = if first { "startup" } else { "mode_change" };
                let _ = tokio::task::spawn_blocking(move || run_probe(trigger)).await;
            }
            first = false;
            last = mode;
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    });
}

/// Snapshot of what a launch passes to the kernel: program, argv, explicit
/// environment and cwd (the off-mode byte-identity tests compare these).
#[cfg(any(test, feature = "test-seam"))]
pub(crate) fn command_snapshot(
    cmd: &Command,
) -> (
    OsString,
    Vec<OsString>,
    Vec<(OsString, Option<OsString>)>,
    Option<PathBuf>,
) {
    let std = cmd.as_std();
    (
        std.get_program().to_owned(),
        std.get_args().map(ToOwned::to_owned).collect(),
        std.get_envs()
            .map(|(k, v)| (k.to_owned(), v.map(ToOwned::to_owned)))
            .collect(),
        std.get_current_dir().map(Path::to_path_buf),
    )
}

#[cfg(all(test, target_os = "linux"))]
mod codex_launch_home_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn every_fenced_launch_kind_privatizes_a_seeded_target_8916() {
        use std::os::unix::fs::MetadataExt;
        // #8916: the exhaustive match makes a new provider or route join this walk.
        fn after(provider: FenceProvider) -> Option<FenceProvider> {
            use super::{FenceProvider as P, InProcessRoute as R};
            match provider {
                P::ClaudeCli => Some(P::CodexCli),
                P::CodexCli => Some(P::AgyCli),
                P::AgyCli => Some(P::CodexAppServer),
                P::CodexAppServer => Some(P::InProcess(R::Harness)),
                P::InProcess(R::Harness) => Some(P::InProcess(R::OpenRouterHarness)),
                P::InProcess(R::OpenRouterHarness) => Some(P::InProcess(R::BedrockHarness)),
                P::InProcess(R::BedrockHarness) => Some(P::InProcess(R::Local)),
                P::InProcess(R::Local) => None,
            }
        }
        if landlock::kernel_abi().unwrap_or(0) < 3 {
            return;
        }
        for provider in std::iter::successors(Some(FenceProvider::ClaudeCli), |p| after(*p)) {
            let dir = rsid_store::test_support::disk_backed_tempdir("rsi-8916");
            let root = std::fs::canonicalize(dir.path()).unwrap();
            let (home, sandbox) = (root.join("home"), root.join("sandbox"));
            let target = sandbox.join("target");
            for path in [
                home.join(".claude"),
                home.join(".codex"),
                home.join(".gemini/antigravity-cli"),
                sandbox.join(".rsi-tmp"),
                target.join("debug"),
            ] {
                std::fs::create_dir_all(path).unwrap();
            }
            std::fs::write(
                home.join(".claude/.credentials.json"),
                r#"{"claudeAiOauth":{"accessToken":"t","refreshToken":"synthetic-r","expiresAt":32503680000000}}"#,
            )
            .unwrap();
            std::fs::write(home.join(".claude.json"), "{}").unwrap();
            std::fs::write(
                home.join(".codex/auth.json"),
                r#"{"OPENAI_API_KEY":null,"tokens":{"id_token":"synthetic-id","access_token":"h.eyJleHAiOjMyNTAzNjgwMDAwfQ.s","refresh_token":"synthetic-r","account_id":"acct"},"last_refresh":"2026-11-01T00:00:00Z"}"#,
            )
            .unwrap();
            std::fs::write(
                home.join(".gemini/antigravity-cli/antigravity-oauth-token"),
                r#"{"token":{"access_token":"t","refresh_token":"synthetic-r","expiry":"2999-01-01T00:00:00Z"},"auth_method":"consumer"}"#,
            )
            .unwrap();
            let pool = root.join("pool.rlib");
            std::fs::write(&pool, "pool library").unwrap();
            let seeded = target.join("debug/libfoo.rlib");
            std::fs::hard_link(&pool, &seeded).unwrap();
            let anchors = HostAnchors {
                home: home.clone(),
                data_dir: home.join(".rsi-seed"),
                sandbox_base: home.join(".rsi-seed/sandboxes"),
                xdg_runtime_dir: None,
                build_volume: None,
                target_pool_root: None,
                claude_config_dir: None,
                codex_home: None,
                daemon_state_dir: None,
            };
            let facts = host::SandboxFsFacts {
                working_dir: sandbox.clone(),
                tmpdir: Some(sandbox.join(".rsi-tmp")),
                cargo_target_dir: Some(target),
                ..host::SandboxFsFacts::default()
            };

            if let FenceProvider::InProcess(route) = provider {
                host_tools::enforce_in_process(
                    route,
                    None,
                    None,
                    &anchors,
                    &facts,
                    &[],
                    ScopedChildren::PreExec,
                )
                .unwrap();
            } else {
                let mut config = crate::launch_config_fixture::launch_config_for_provider_test("q");
                config.working_dir = Some(sandbox.clone());
                let mut cmd = Command::new("/bin/sh");
                cmd.env("HOME", &home)
                    .env("CODEX_HOME", home.join(".codex"))
                    .env_remove("CLAUDE_CONFIG_DIR");
                for name in claude_config::NON_ACCOUNT_ROUTE_ENV {
                    cmd.env_remove(name);
                }
                let plan = enforce_command(
                    provider,
                    &config,
                    Path::new("/bin/sh"),
                    &mut cmd,
                    anchors,
                    facts,
                    Arc::default(),
                )
                .unwrap();
                assert!(plan.confines(), "{provider:?}");
            }

            assert_ne!(
                std::fs::metadata(&seeded).unwrap().ino(),
                std::fs::metadata(&pool).unwrap().ino(),
                "{provider:?}"
            );
            assert_eq!(std::fs::read_to_string(&seeded).unwrap(), "pool library");
        }
    }

    /// `off` and `probe` plans leave program, argv, env and cwd untouched;
    /// only `enforce` confines.
    #[test]
    fn off_and_probe_plans_change_nothing() {
        assert_eq!(mode(), WorkerFsIsolationMode::Off);
        for plan in [FencePlan(Plan::Off), FencePlan(Plan::Probe)] {
            let mut cmd = Command::new("/usr/bin/claude");
            cmd.args(["-p", "--", "${HOME} literal"])
                .env("A", "1")
                .env_remove("B")
                .current_dir("/tmp");
            let before = command_snapshot(&cmd);
            assert!(!plan.confines());
            plan.apply(&mut cmd, None).unwrap();
            plan.apply(&mut cmd, Some(Path::new("/tmp/spool"))).unwrap();
            assert_eq!(command_snapshot(&cmd), before);
        }
    }

    #[test]
    fn refusals_are_typed_and_recorded() {
        let error = refuse(
            FenceProvider::CodexCli,
            REASON_UNSUPPORTED,
            "slice 1 fences Claude CLI launches only".into(),
        );
        match error {
            DaemonError::StructuredRpc { message, data, .. } => {
                assert!(message.starts_with("worker_fs_isolation_unsupported: "));
                assert_eq!(data["code"], REASON_UNSUPPORTED);
                assert_eq!(data["provider"], "Codex");
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(state::status(WorkerFsIsolationMode::Enforce, Some(6)).refused_launches >= 1);
    }

    #[test]
    fn env_lookup_prefers_the_command_then_the_daemon() {
        let mut cmd = Command::new("x");
        cmd.env("CLAUDE_CONFIG_DIR", "/cfg").env_remove("HOME");
        let snapshot = env_snapshot(&cmd);
        assert_eq!(lookup(&snapshot, "CLAUDE_CONFIG_DIR"), Some("/cfg".into()));
        assert_eq!(lookup(&snapshot, "HOME"), None);
        assert_eq!(
            lookup(&snapshot, "PATH"),
            rsi_common::identity::env_var_os("PATH")
        );
    }

    #[cfg(target_os = "linux")]
    fn rollout_of(thread: &str, cwd: &Path) -> String {
        format!(
            "{}\n",
            serde_json::json!({"type": "session_meta", "payload": {"id": thread, "cwd": cwd}})
        )
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_fenced_session_takes_no_foreign_rollout_and_keeps_its_own_across_a_failed_fresh_launch() {
        use crate::codex::{history_home, validate_codex_resume_tool_history_in as validate};
        use crate::error::DaemonError;
        use rsid_store::sandbox::execution_scratch::SandboxExecutionScratch;

        let temp = rsid_store::test_support::disk_backed_tempdir("codex-provenance-9030");
        let root = temp.path().canonicalize().unwrap();
        let sandbox = root.join("sandbox");
        let state = root.join("state");
        let operator_home = root.join("home");
        let shared = operator_home.join(".codex");
        for path in [&sandbox, &state, &shared] {
            std::fs::create_dir_all(path).unwrap();
        }
        let anchors = HostAnchors {
            home: operator_home,
            data_dir: state.clone(),
            sandbox_base: root.join("sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: Some(shared.clone()),
            daemon_state_dir: Some(state.clone()),
        };
        let scratch = SandboxExecutionScratch::prepare_for_test(&sandbox).unwrap();
        let prepare = |id: uuid::Uuid, fenced: bool, thread: Option<&str>| {
            let config = LaunchConfig {
                rsi_socket: Some(state.join("daemon.sock")),
                rsi_session_id: Some(id),
                resume_session_id: thread.map(str::to_owned),
                execution_scratch: Some(scratch.clone()),
                provider: Some(rsi_common::SessionProvider::OpenRouter),
                ..crate::launch_config_fixture::launch_config_for_provider_test("resume fixture")
            };
            let mut cmd = Command::new("/bin/sh");
            cmd.env("CODEX_HOME", &shared);
            let mut fence = if fenced {
                enforce_codex(
                    FenceProvider::CodexCli,
                    &config,
                    Path::new("/bin/sh"),
                    &mut cmd,
                    anchors.clone(),
                    host::SandboxFsFacts {
                        working_dir: sandbox.clone(),
                        tmpdir: Some(scratch.temp().to_path_buf()),
                        ..Default::default()
                    },
                    Arc::default(),
                )
                .unwrap()
            } else {
                FencePlan(Plan::Probe)
            };
            history_home::prepare_rollout_home(
                &config,
                Some(&state),
                Ok(shared.clone()),
                &mut cmd,
                &mut fence,
                validate,
            )
        };
        let resume = |id: uuid::Uuid, thread: &str| {
            let current = crate::codex::CodexRolloutScope::for_enforced_root(&sandbox, true);
            history_home::resume_scope(&state, id, Some(&sandbox), thread, current).unwrap()
        };
        let write = |sessions: std::path::PathBuf, thread: &str, cwd: &Path| {
            std::fs::create_dir_all(&sessions).unwrap();
            let path = sessions.join(format!("rollout-{thread}.jsonl"));
            std::fs::write(path, rollout_of(thread, cwd)).unwrap();
        };
        let private = |id: uuid::Uuid, thread: &str| {
            state
                .join("turns")
                .join(format!("codex-{id}"))
                .join("sessions")
                .join(format!("rollout-{thread}.jsonl"))
        };
        let refused = |result: crate::error::Result<_>| {
            matches!(result, Err(DaemonError::CodexResumeToolHistory(_)))
        };

        let sealed = uuid::Uuid::new_v4();
        prepare(sealed, true, None).unwrap();
        let foreign = uuid::Uuid::new_v4().to_string();
        write(shared.join("sessions"), &foreign, &sandbox);
        assert!(validate(&resume(sealed, &foreign), &foreign).is_err());
        for fenced in [true, false] {
            assert!(refused(prepare(sealed, fenced, Some(&foreign))));
        }
        assert!(!private(sealed, &foreign).exists());

        let unrecorded = uuid::Uuid::new_v4();
        let other = uuid::Uuid::new_v4().to_string();
        write(shared.join("sessions"), &other, &root.join("elsewhere"));
        let suffix = foreign.rsplit('-').next().unwrap();
        for thread in [other.as_str(), suffix] {
            assert!(refused(prepare(unrecorded, true, Some(thread))));
            assert!(!private(unrecorded, &foreign).exists());
            assert!(!private(unrecorded, thread).exists());
        }

        let legacy = uuid::Uuid::new_v4();
        let old = uuid::Uuid::new_v4().to_string();
        let sandbox_sessions = fenced_codex_home(&sandbox).join("sessions");
        std::fs::remove_file(&sandbox_sessions).unwrap();
        write(sandbox_sessions.clone(), &old, &sandbox);
        prepare(legacy, true, None).unwrap();
        std::fs::remove_dir_all(fenced_codex_home(&sandbox)).unwrap();
        validate(&resume(legacy, &old), &old).unwrap();
        prepare(legacy, true, Some(&old)).unwrap();

        let probed = uuid::Uuid::new_v4();
        let kept = uuid::Uuid::new_v4().to_string();
        write(shared.join("sessions"), &kept, &sandbox);
        let held = crate::codex::CodexRolloutScope::shared(shared.clone());
        history_home::retain_resume_home(&state, probed, &held, &kept).unwrap();
        prepare(probed, true, None).unwrap();
        validate(&resume(probed, &kept), &kept).unwrap();
        prepare(probed, true, Some(&kept)).unwrap();
        assert!(private(probed, &kept).is_file());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn codex_history_is_found_after_an_interrupted_resume_and_a_recovery_thread() {
        use crate::codex::{
            CodexRolloutScope, history_home, validate_codex_resume_tool_history_in as validate,
        };
        use rsid_store::sandbox::execution_scratch::SandboxExecutionScratch;

        let temp = rsid_store::test_support::disk_backed_tempdir("codex-interrupted-9030");
        let root = temp.path().canonicalize().unwrap();
        let sandbox = root.join("sandbox");
        let state = root.join("state");
        let operator_home = root.join("home");
        let shared = operator_home.join(".codex");
        for path in [&sandbox, &state, &shared] {
            std::fs::create_dir_all(path).unwrap();
        }
        let anchors = HostAnchors {
            home: operator_home,
            data_dir: state.clone(),
            sandbox_base: root.join("sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: Some(shared.clone()),
            daemon_state_dir: Some(state.clone()),
        };
        let id = uuid::Uuid::new_v4();
        let thread = uuid::Uuid::new_v4().to_string();
        let record = state.join("turns").join(format!("codex-{id}.json"));
        let mut config = LaunchConfig {
            rsi_socket: Some(state.join("daemon.sock")),
            rsi_session_id: Some(id),
            resume_session_id: Some(thread.clone()),
            execution_scratch: Some(SandboxExecutionScratch::prepare_for_test(&sandbox).unwrap()),
            provider: Some(rsi_common::SessionProvider::OpenRouter),
            ..crate::launch_config_fixture::launch_config_for_provider_test("resume fixture")
        };
        let prepare = |fenced: bool, config: &LaunchConfig| {
            let mut cmd = Command::new("/bin/sh");
            cmd.env("CODEX_HOME", &shared);
            let mut fence = if fenced {
                enforce_codex(
                    FenceProvider::CodexCli,
                    config,
                    Path::new("/bin/sh"),
                    &mut cmd,
                    anchors.clone(),
                    host::SandboxFsFacts {
                        working_dir: sandbox.clone(),
                        tmpdir: config
                            .execution_scratch
                            .as_ref()
                            .map(|s| s.temp().to_path_buf()),
                        ..Default::default()
                    },
                    Arc::default(),
                )
                .unwrap()
            } else {
                FencePlan(Plan::Probe)
            };
            history_home::prepare_rollout_home(
                config,
                Some(&state),
                Ok(shared.clone()),
                &mut cmd,
                &mut fence,
                validate,
            )
        };
        let resume = |thread: &str| {
            let current = CodexRolloutScope::for_enforced_root(&sandbox, true);
            let scope =
                history_home::resume_scope(&state, id, Some(&sandbox), thread, current).unwrap();
            validate(&scope, thread).unwrap();
            scope
        };
        let write = |sessions: std::path::PathBuf, thread: &str| {
            std::fs::create_dir_all(&sessions).unwrap();
            std::fs::write(
                sessions.join(format!("rollout-{thread}.jsonl")),
                rollout_of(thread, &sandbox),
            )
            .unwrap();
        };
        let scratch_sessions = fenced_codex_home(&sandbox).join("sessions");

        write(shared.join("sessions"), &thread);
        std::fs::create_dir_all(fenced_codex_home(&sandbox)).unwrap();
        std::fs::write(&scratch_sessions, "not a directory").unwrap();
        assert!(matches!(
            prepare(true, &config),
            Err(crate::error::DaemonError::CodexResumeHistoryIo(_))
        ));
        assert!(record.is_file());
        std::fs::remove_file(&scratch_sessions).unwrap();
        std::fs::remove_file(
            shared
                .join("sessions")
                .join(format!("rollout-{thread}.jsonl")),
        )
        .unwrap();
        resume(&thread);

        std::fs::remove_dir_all(state.join("turns")).unwrap();
        write(scratch_sessions.clone(), &thread);
        prepare(true, &config).unwrap();
        std::fs::remove_file(&record).unwrap();
        resume(&thread);

        config.resume_session_id = None;
        prepare(false, &config).unwrap();
        resume(&thread);

        let replacement = uuid::Uuid::new_v4().to_string();
        write(shared.join("sessions"), &replacement);
        config.resume_session_id = Some(replacement.clone());
        for fenced in [true, false] {
            let launch = prepare(fenced, &config).unwrap();
            assert_eq!(resume(&replacement), launch);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn codex_history_survives_both_isolation_transitions_and_scratch_reclaim() {
        use crate::codex::{history_home, validate_codex_resume_tool_history_in as validate};
        use rsid_store::sandbox::execution_scratch::SandboxExecutionScratch;

        for start_fenced in [true, false] {
            let temp = rsid_store::test_support::disk_backed_tempdir("codex-history-9030");
            let root = temp.path().canonicalize().unwrap();
            let sandbox = root.join("sandbox");
            let state = root.join("state");
            let operator_home = root.join("home");
            let shared = operator_home.join(".codex");
            let alternate = operator_home.join("alternate");
            for path in [&sandbox, &state, &shared, &alternate] {
                std::fs::create_dir_all(path).unwrap();
            }
            let anchors = HostAnchors {
                home: operator_home,
                data_dir: state.clone(),
                sandbox_base: root.join("sandboxes"),
                xdg_runtime_dir: None,
                build_volume: None,
                target_pool_root: None,
                claude_config_dir: None,
                codex_home: Some(shared.clone()),
                daemon_state_dir: Some(state.clone()),
            };
            let socket = state.join("daemon.sock");
            let id = uuid::Uuid::new_v4();
            let thread = uuid::Uuid::new_v4().to_string();
            let name = format!("rollout-{thread}.jsonl");
            let private = state.join("turns").join(format!("codex-{id}"));
            let fenced_home = codex_home::launch_home_path(
                &state.join("turns"),
                &fenced_codex_home(&sandbox),
                false,
            );
            let mut config = LaunchConfig {
                rsi_socket: Some(socket.clone()),
                rsi_session_id: Some(id),
                execution_scratch: Some(
                    SandboxExecutionScratch::prepare_for_test(&sandbox).unwrap(),
                ),
                provider: Some(rsi_common::SessionProvider::OpenRouter),
                ..crate::launch_config_fixture::launch_config_for_provider_test("resume fixture")
            };
            let plan = |fenced: bool, config: &LaunchConfig, cmd: &mut Command| {
                if fenced {
                    enforce_codex(
                        FenceProvider::CodexCli,
                        config,
                        Path::new("/bin/sh"),
                        cmd,
                        anchors.clone(),
                        host::SandboxFsFacts {
                            working_dir: sandbox.clone(),
                            tmpdir: config
                                .execution_scratch
                                .as_ref()
                                .map(|s| s.temp().to_path_buf()),
                            ..Default::default()
                        },
                        Arc::default(),
                    )
                    .unwrap()
                } else {
                    FencePlan(Plan::Probe)
                }
            };
            let mut cmd = Command::new("/bin/sh");
            cmd.env("CODEX_HOME", &shared);
            let mut fence = plan(start_fenced, &config, &mut cmd);
            let launch = history_home::prepare_rollout_home(
                &config,
                Some(&state),
                Ok(shared.clone()),
                &mut cmd,
                &mut fence,
                validate,
            )
            .unwrap();
            let launch_home = if start_fenced {
                fenced_home.clone()
            } else {
                shared.clone()
            };
            assert_eq!(
                lookup(&env_snapshot(&cmd), "CODEX_HOME"),
                Some(launch_home.clone().into_os_string())
            );
            let launch_sessions = launch_home.join("sessions");
            std::fs::create_dir_all(&launch_sessions).unwrap();
            let meta = rollout_of(&thread, &sandbox);
            let grown = format!("{meta}{{}}\n");
            std::fs::write(launch_sessions.join(&name), &meta).unwrap();
            validate(&launch, &thread).unwrap();

            let scratch = config.execution_scratch.take().unwrap();
            std::fs::remove_dir_all(scratch.temp()).unwrap();
            let old = history_home::resume_scope(
                &state,
                id,
                Some(&sandbox),
                &thread,
                crate::codex::CodexRolloutScope::default(),
            )
            .unwrap();
            assert_eq!(old, launch);
            validate(&old, &thread).unwrap();

            config.resume_session_id = Some(thread.clone());
            config.execution_scratch =
                Some(SandboxExecutionScratch::prepare_for_test(&sandbox).unwrap());
            let mut cmd = Command::new("/bin/sh");
            cmd.env("CODEX_HOME", &alternate);
            let mut fence = plan(!start_fenced, &config, &mut cmd);
            let resumed = history_home::prepare_rollout_home(
                &config,
                Some(&state),
                Ok(alternate.clone()),
                &mut cmd,
                &mut fence,
                validate,
            )
            .unwrap();
            let destination = if start_fenced {
                alternate
            } else {
                fenced_home.clone()
            };
            assert_eq!(
                lookup(&env_snapshot(&cmd), "CODEX_HOME"),
                Some(destination.clone().into_os_string())
            );
            assert_eq!(
                std::fs::read(destination.join("sessions").join(&name)).unwrap(),
                meta.as_bytes()
            );
            validate(&old, &thread).unwrap();
            assert_eq!(
                history_home::resume_scope(
                    &state,
                    id,
                    Some(&sandbox),
                    &thread,
                    crate::codex::CodexRolloutScope::default(),
                )
                .unwrap(),
                resumed
            );
            if let Plan::Enforce(inputs) = &fence.0 {
                let policy = launch_policy(inputs, None);
                assert!(policy.required_refusal().is_none(), "{:?}", policy.refused);
                let actual: Vec<_> = policy
                    .grants
                    .iter()
                    .filter(|grant| grant.path.starts_with(state.join("turns")))
                    .map(|grant| grant.path.as_path())
                    .collect();
                assert_eq!(actual, vec![private.as_path(), fenced_home.as_path()]);
            }

            std::fs::write(destination.join("sessions").join(&name), &grown).unwrap();
            let mut cmd = Command::new("/bin/sh");
            cmd.env("CODEX_HOME", &shared);
            let mut fence = plan(start_fenced, &config, &mut cmd);
            let round_trip = history_home::prepare_rollout_home(
                &config,
                Some(&state),
                Ok(shared),
                &mut cmd,
                &mut fence,
                validate,
            )
            .unwrap();
            assert_eq!(launch, round_trip);
            assert_eq!(
                std::fs::read(launch_sessions.join(name)).unwrap(),
                grown.as_bytes()
            );
        }
    }

    /// Hub #7017: a Claude launch is on the operator's account login unless
    /// its environment names another route; the command's own value wins
    /// over the daemon's (every name is set on the command here, so the test
    /// process's environment is not read).
    #[test]
    fn a_launch_is_on_the_account_login_unless_it_names_another_route() {
        let scrubbed = || {
            let mut cmd = Command::new("x");
            for name in claude_config::NON_ACCOUNT_ROUTE_ENV {
                cmd.env_remove(name);
            }
            cmd
        };
        assert!(account_route(&env_snapshot(&scrubbed())));
        let mut empty = scrubbed();
        empty.env("ANTHROPIC_API_KEY", "");
        assert!(account_route(&env_snapshot(&empty)));
        for name in claude_config::NON_ACCOUNT_ROUTE_ENV {
            let mut cmd = scrubbed();
            cmd.env(name, "1");
            assert!(!account_route(&env_snapshot(&cmd)), "{name}");
        }
    }

    /// An `enforce` plan confines the wrapped command: the child reads and
    /// writes its sandbox and the detached-turn spool, and cannot read a file
    /// outside the grants. The confined launch is counted.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_enforce_plan_confines_the_wrapped_command() {
        if landlock::kernel_abi().unwrap_or(0) < 3 {
            return;
        }
        let dir = tempfile::Builder::new()
            .prefix("rsi-wfi")
            .tempdir_in("/tmp")
            .or_else(|_| tempfile::tempdir())
            .unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (home, sandbox, outside, spool) = (
            root.join("home"),
            root.join("sandbox"),
            root.join("outside"),
            root.join("home/.rsi-seed/turns/inv"),
        );
        for path in [&home, &sandbox, &outside, &spool] {
            std::fs::create_dir_all(path).unwrap();
        }
        std::fs::write(outside.join("secret"), "secret\n").unwrap();
        let anchors = HostAnchors {
            home: home.clone(),
            data_dir: home.join(".rsi-seed"),
            sandbox_base: home.join(".rsi-seed/sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        let env: Vec<(String, Option<OsString>)> =
            vec![("PATH".into(), Some("/usr/bin:/bin".into()))];
        let host = host::gather_host(
            &anchors,
            &|name| lookup(&env, name),
            Some(Path::new("/bin/sh")),
        );
        let session = uuid::Uuid::new_v4();
        let before = state::status(WorkerFsIsolationMode::Enforce, Some(6)).confined_launches;
        let plan = FencePlan(Plan::Enforce(Box::new(EnforceInputs {
            provider: FenceProvider::ClaudeCli,
            anchors,
            host,
            sandbox: host::SandboxFsFacts {
                working_dir: sandbox.clone(),
                ..host::SandboxFsFacts::default()
            },
            env,
            extra: Arc::default(),
            session: Some(session),
        })));
        assert!(plan.confines());
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(r#"echo in > "$1/made" && echo spool > "$2/out" && ! cat "$3/secret" 2>/dev/null"#)
            .arg("probe")
            .arg(&sandbox)
            .arg(&spool)
            .arg(&outside);
        plan.apply(&mut cmd, Some(&spool)).unwrap();
        let output = cmd.output().await.unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            std::fs::read_to_string(sandbox.join("made")).unwrap(),
            "in\n"
        );
        assert_eq!(
            std::fs::read_to_string(spool.join("out")).unwrap(),
            "spool\n"
        );
        let after = state::status(WorkerFsIsolationMode::Enforce, Some(6));
        assert!(after.confined_launches > before);
        assert!(after.last_fence_build_us.is_some());
    }

    /// A launch of a session in a project, from its stamped environment to its
    /// fence. `tools` holds the toolchain resolver.
    #[cfg(target_os = "linux")]
    fn toolchain_launch(
        anchors: &HostAnchors,
        sandbox: &Path,
        tools: &Path,
        extra: &[ExtraPath],
    ) -> (FencePlan, Command, SessionFsPolicy) {
        let mut config = crate::launch_config_fixture::launch_config_for_provider_test("q");
        config.working_dir = Some(sandbox.to_path_buf());
        let mut cmd = Command::new("/bin/sh");
        cmd.env("PATH", "/usr/bin:/bin")
            .env("RUSTUP_TOOLCHAIN", "stale")
            .env_remove("CARGO_HOME")
            .env_remove("RUSTUP_HOME")
            .env_remove("CLAUDE_CONFIG_DIR");
        crate::claude::stamp_execution_environment(&mut cmd, &config, uuid::Uuid::nil()).unwrap();
        let env = env_snapshot(&cmd);
        let host = host::gather_host(
            anchors,
            &|name| lookup(&env, name),
            Some(Path::new("/bin/sh")),
        );
        let plan = FencePlan(Plan::Enforce(Box::new(EnforceInputs {
            provider: FenceProvider::ClaudeCli,
            anchors: anchors.clone(),
            host,
            sandbox: host::SandboxFsFacts {
                working_dir: sandbox.to_path_buf(),
                ..host::SandboxFsFacts::default()
            },
            env,
            extra: Arc::new(extra.to_vec()),
            session: None,
        })));
        let resolver = ToolchainResolver::Program(tools.join("rustup"));
        plan.prefer_pinned_toolchain(&resolver, &config, &mut cmd);
        let Plan::Enforce(inputs) = &plan.0 else {
            unreachable!("built above");
        };
        let policy = launch_policy(inputs, None);
        (plan, cmd, policy)
    }

    /// A pin puts the proxies on `PATH` when the fence shows them already, and
    /// never changes the fence: an agent writes the pin.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_pinned_session_gets_the_proxies_and_the_grants_of_an_unpinned_one() {
        use std::os::unix::fs::PermissionsExt;
        if landlock::kernel_abi().unwrap_or(0) < 3 {
            return;
        }
        let dir = tempfile::Builder::new()
            .prefix("rsi-pin")
            .tempdir_in("/tmp")
            .or_else(|_| tempfile::tempdir())
            .unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (home, sandbox) = (root.join("home"), root.join("sandbox"));
        // The fence shows a launch `~/.cargo/bin`; nothing shows it `~/.local/bin`.
        let (shown, hidden) = (home.join(".cargo/bin"), home.join(".local/bin"));
        std::fs::create_dir_all(sandbox.join(".git")).unwrap();
        for tools in [&shown, &hidden] {
            std::fs::create_dir_all(tools).unwrap();
            std::fs::write(tools.join("private"), "private\n").unwrap();
            let rustup = tools.join("rustup");
            std::fs::write(&rustup, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&rustup, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::os::unix::fs::symlink("rustup", tools.join("cargo")).unwrap();
        }
        let anchors = HostAnchors {
            home: home.clone(),
            data_dir: home.join(".rsi-seed"),
            sandbox_base: home.join(".rsi-seed/sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        let seen = async |tools: &Path, extra: &[ExtraPath]| {
            let (plan, mut cmd, policy) = toolchain_launch(&anchors, &sandbox, tools, extra);
            cmd.arg("-c").arg(
                r#"echo "${PATH%%:*} ${RUSTUP_TOOLCHAIN-unset} $(cat "$1" 2>/dev/null || echo denied)""#,
            );
            cmd.arg("probe").arg(hidden.join("private"));
            plan.apply(&mut cmd, None).unwrap();
            let output = cmd.output().await.unwrap();
            assert!(output.status.success(), "{output:?}");
            (String::from_utf8(output.stdout).unwrap(), policy.grants)
        };
        let unchanged = "/usr/bin stale denied\n".to_owned();

        let unpinned = seen(&shown, &[]).await;
        assert_eq!(unpinned.0, unchanged);
        std::fs::write(sandbox.join("rust-toolchain"), "stable\n").unwrap();
        let first = format!("{} unset denied\n", shown.display());
        assert_eq!(seen(&shown, &[]).await, (first, unpinned.1.clone()));
        assert_eq!(seen(&hidden, &[]).await, (unchanged.clone(), unpinned.1));

        // One the session could replace is never put first.
        let writable = ExtraPath {
            path: shown.display().to_string(),
            access: rsi_common::worker_fs_isolation::FsAccess::Rw,
        };
        assert_eq!(seen(&shown, &[writable]).await.0, unchanged);
    }

    /// hub #6636: a `systemd-run --scope` launch is rebuilt so the exec helper
    /// (the daemon's own binary, `--worker-fence-exec`) sits between the scope
    /// and the program: `systemd-run` stays unfenced and creates the scope,
    /// then the helper installs the ruleset and execs the provider. Program,
    /// options, argv and env are otherwise unchanged, and the helper line is
    /// the one the daemon binary parses.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_scope_wrapped_launch_gets_the_exec_helper_inside_the_scope() {
        if landlock::kernel_abi().unwrap_or(0) < 3 {
            return;
        }
        let dir = tempfile::Builder::new()
            .prefix("rsi-wfi")
            .tempdir_in("/tmp")
            .or_else(|_| tempfile::tempdir())
            .unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (home, sandbox) = (root.join("home"), root.join("sandbox"));
        for path in [&home, &sandbox] {
            std::fs::create_dir_all(path).unwrap();
        }
        let anchors = HostAnchors {
            home: home.clone(),
            data_dir: home.join(".rsi-seed"),
            sandbox_base: home.join(".rsi-seed/sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        let env: Vec<(String, Option<OsString>)> =
            vec![("PATH".into(), Some("/usr/bin:/bin".into()))];
        let host = host::gather_host(
            &anchors,
            &|name| lookup(&env, name),
            Some(Path::new("/bin/sh")),
        );
        let plan = FencePlan(Plan::Enforce(Box::new(EnforceInputs {
            provider: FenceProvider::ClaudeCli,
            anchors,
            host,
            sandbox: host::SandboxFsFacts {
                working_dir: sandbox.clone(),
                ..host::SandboxFsFacts::default()
            },
            env,
            extra: Arc::default(),
            session: None,
        })));
        let mut cmd = Command::new("/usr/bin/systemd-run");
        cmd.args([
            "--user",
            "--scope",
            "--unit=seed-worker-a-b.scope",
            "--",
            "/bin/claude",
            "-p",
            "--",
            "${HOME} literal",
        ])
        .env("A", "1")
        .current_dir(&sandbox);
        plan.apply(&mut cmd, None).unwrap();
        let std_cmd = cmd.as_std();
        assert_eq!(std_cmd.get_program(), "/usr/bin/systemd-run");
        let args: Vec<String> = std_cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let helper = helper_program().to_string_lossy().into_owned();
        assert_eq!(
            args,
            [
                "--user",
                "--scope",
                "--unit=seed-worker-a-b.scope",
                "--",
                helper.as_str(),
                "--worker-fence-exec",
                "200",
                "--",
                "/bin/claude",
                "-p",
                "--",
                "${HOME} literal",
            ]
        );
        assert_eq!(std_cmd.get_current_dir(), Some(sandbox.as_path()));
        assert!(std_cmd.get_envs().any(|(key, _)| key == "A"));
        // The launch is still recognised as the worker's scope.
        assert_eq!(
            rsid_core::process_control::worker_scope_of_command(std_cmd).as_deref(),
            Some("seed-worker-a-b.scope")
        );
    }

    /// The canary wrapper produces the scope launcher with the payload after
    /// `--`, argv byte-for-byte.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_canary_payload_is_wrapped_like_a_provider() {
        let mut payload = std::process::Command::new("timeout");
        payload.args(["5", "/bin/sh", "-c", "echo ${HOME}"]);
        let Ok(wrapped) = scoped(payload) else {
            // No launcher snapshot in this test environment: the probe would
            // report red, which the canary tests cover.
            return;
        };
        let args: Vec<_> = wrapped.get_args().map(ToOwned::to_owned).collect();
        let dash = args
            .iter()
            .position(|arg| arg == "--")
            .expect("-- separator");
        assert_eq!(
            &args[dash + 1..],
            &["timeout", "5", "/bin/sh", "-c", "echo ${HOME}"].map(OsString::from)
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn macos_fence_plan_replays_inherited_removed_and_set_env_1620() {
        let dir = tempfile::Builder::new()
            .prefix("rsi-wfi")
            .tempdir_in("/tmp")
            .or_else(|_| tempfile::tempdir())
            .unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (home, sandbox) = (root.join("home"), root.join("sandbox"));
        for path in [&home, &sandbox] {
            std::fs::create_dir_all(path).unwrap();
        }
        let kept_value = std::env::var_os("PATH").expect("parent PATH must be set");
        let removed = std::env::vars_os()
            .find(|(key, val)| key == "HOME" && !val.to_string_lossy().contains('\n'))
            .or_else(|| {
                std::env::vars_os().find(|(key, val)| {
                    key != "PATH"
                        && key != "RSI_WFI_ENV_REPLAY_1620"
                        && !val.to_string_lossy().contains('\n')
                })
            })
            .map(|(key, _)| key)
            .expect("parent environment must have a removable variable");
        let check_env = |output: std::process::Output| {
            assert!(
                output.status.success(),
                "env child exited {:?}",
                output.status.code()
            );
            let stdout = std::str::from_utf8(&output.stdout)
                .map_err(|_| "non-utf8 stdout")
                .unwrap();
            let entries: Vec<(&str, &str)> = stdout
                .lines()
                .filter_map(|line| line.split_once('='))
                .collect();
            assert!(
                entries
                    .iter()
                    .any(|(key, val)| *key == "PATH" && std::ffi::OsStr::new(val) == kept_value),
                "inherited PATH missing from child environment"
            );
            assert!(
                !entries
                    .iter()
                    .any(|(key, _)| std::ffi::OsStr::new(key) == removed.as_os_str()),
                "removed var {removed:?} survived in child environment"
            );
            assert!(
                entries
                    .iter()
                    .any(|(key, val)| *key == "RSI_WFI_ENV_REPLAY_1620" && *val == "present-1620"),
                "explicitly set var missing from child environment"
            );
        };

        let mut source = Command::new("/usr/bin/env");
        source
            .env_remove(&removed)
            .env("RSI_WFI_ENV_REPLAY_1620", "present-1620")
            .current_dir(&sandbox);
        let mut replayed = Command::new(source.as_std().get_program());
        replay_seatbelt_command(source.as_std(), &mut replayed, false).unwrap();
        assert_eq!(replayed.as_std().get_current_dir(), Some(sandbox.as_path()));
        check_env(replayed.output().await.unwrap());

        let anchors = HostAnchors {
            home: home.clone(),
            data_dir: home.join(".rsi-seed"),
            sandbox_base: home.join(".rsi-seed/sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        let env: Vec<(String, Option<OsString>)> =
            vec![("PATH".into(), Some("/usr/bin:/bin".into()))];
        let host = host::gather_host(
            &anchors,
            &|name| lookup(&env, name),
            Some(Path::new("/usr/bin/env")),
        );
        let plan = FencePlan(Plan::Enforce(Box::new(EnforceInputs {
            provider: FenceProvider::ClaudeCli,
            anchors,
            host,
            sandbox: host::SandboxFsFacts {
                working_dir: sandbox.clone(),
                ..host::SandboxFsFacts::default()
            },
            env,
            extra: Arc::default(),
            session: None,
        })));
        let mut cmd = Command::new("/usr/bin/env");
        cmd.env_remove(&removed)
            .env("RSI_WFI_ENV_REPLAY_1620", "present-1620")
            .current_dir(&sandbox);
        let applied = plan.apply(&mut cmd, None);
        if !landlock::available() {
            match applied {
                Err(DaemonError::StructuredRpc { message, data, .. }) => {
                    assert_eq!(data["code"], REASON_UNSUPPORTED);
                    assert!(message.contains("Seatbelt"), "{message}");
                }
                other => panic!("expected fail-closed refusal inside confined job: {other:?}"),
            }
            return;
        }
        applied.unwrap();
        assert_eq!(cmd.as_std().get_program(), "/usr/bin/sandbox-exec");
        check_env(cmd.output().await.unwrap());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn macos_fence_plan_preserves_env_clear_1620() {
        let dir = tempfile::Builder::new()
            .prefix("rsi-wfi")
            .tempdir_in("/tmp")
            .or_else(|_| tempfile::tempdir())
            .unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (home, sandbox) = (root.join("home"), root.join("sandbox"));
        for path in [&home, &sandbox] {
            std::fs::create_dir_all(path).unwrap();
        }
        let sentinel = std::ffi::OsString::from("PATH");
        assert!(
            std::env::var_os(&sentinel).is_some(),
            "parent PATH sentinel must be set"
        );
        let extra_sentinel = std::env::vars_os()
            .find(|(key, val)| key == "HOME" && !val.to_string_lossy().contains('\n'))
            .or_else(|| {
                std::env::vars_os().find(|(key, val)| {
                    key != "PATH"
                        && key != "RSI_WFI_ENV_CLEARED_KEEP_1620"
                        && key != "RSI_WFI_ENV_CLEARED_DROP_1620"
                        && !val.to_string_lossy().contains('\n')
                })
            })
            .map(|(key, _)| key);
        let check_cleared = |output: std::process::Output| {
            assert!(
                output.status.success(),
                "cleared env child exited {:?}",
                output.status.code()
            );
            let stdout = std::str::from_utf8(&output.stdout)
                .map_err(|_| "non-utf8 stdout")
                .unwrap();
            let entries: Vec<(&str, &str)> = stdout
                .lines()
                .filter_map(|line| line.split_once('='))
                .collect();
            assert!(
                !entries
                    .iter()
                    .any(|(key, _)| std::ffi::OsStr::new(key) == sentinel.as_os_str()),
                "cleared child inherited sentinel parent var {sentinel:?}"
            );
            if let Some(extra) = extra_sentinel.as_deref() {
                assert!(
                    !entries
                        .iter()
                        .any(|(key, _)| std::ffi::OsStr::new(key) == extra),
                    "cleared child inherited parent var {extra:?}"
                );
            }
            assert!(
                !entries
                    .iter()
                    .any(|(key, _)| *key == "RSI_WFI_ENV_CLEARED_DROP_1620"),
                "removed var survived in cleared child"
            );
            assert!(
                entries.iter().any(|(key, val)| {
                    *key == "RSI_WFI_ENV_CLEARED_KEEP_1620" && *val == "kept-1620"
                }),
                "explicitly set var missing from cleared child"
            );
        };

        let mut source = Command::new("/usr/bin/env");
        source
            .env_clear()
            .env("RSI_WFI_ENV_CLEARED_KEEP_1620", "kept-1620")
            .env("RSI_WFI_ENV_CLEARED_DROP_1620", "dropped-1620")
            .env_remove("RSI_WFI_ENV_CLEARED_DROP_1620")
            .current_dir(&sandbox);
        let mut cleared_replay = Command::new(source.as_std().get_program());
        replay_seatbelt_command(source.as_std(), &mut cleared_replay, true).unwrap();
        assert_eq!(
            cleared_replay.as_std().get_current_dir(),
            Some(sandbox.as_path())
        );
        check_cleared(cleared_replay.output().await.unwrap());

        let mut inherited_replay = Command::new(source.as_std().get_program());
        replay_seatbelt_command(source.as_std(), &mut inherited_replay, false).unwrap();
        let inherited_out = inherited_replay.output().await.unwrap();
        assert!(
            inherited_out.status.success(),
            "non-cleared env child exited {:?}",
            inherited_out.status.code()
        );
        let inherited_stdout = std::str::from_utf8(&inherited_out.stdout)
            .map_err(|_| "non-utf8 stdout")
            .unwrap();
        assert!(
            inherited_stdout
                .lines()
                .filter_map(|line| line.split_once('='))
                .any(|(key, _)| std::ffi::OsStr::new(key) == sentinel.as_os_str()),
            "non-cleared child lost sentinel parent var {sentinel:?}"
        );

        let anchors = HostAnchors {
            home: home.clone(),
            data_dir: home.join(".rsi-seed"),
            sandbox_base: home.join(".rsi-seed/sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        let env: Vec<(String, Option<OsString>)> =
            vec![("PATH".into(), Some("/usr/bin:/bin".into()))];
        let host = host::gather_host(
            &anchors,
            &|name| lookup(&env, name),
            Some(Path::new("/usr/bin/env")),
        );
        let plan = FencePlan(Plan::Enforce(Box::new(EnforceInputs {
            provider: FenceProvider::ClaudeCli,
            anchors,
            host,
            sandbox: host::SandboxFsFacts {
                working_dir: sandbox.clone(),
                ..host::SandboxFsFacts::default()
            },
            env,
            extra: Arc::default(),
            session: None,
        })));
        let mut cmd = Command::new("/usr/bin/env");
        cmd.env_clear()
            .env("RSI_WFI_ENV_CLEARED_KEEP_1620", "kept-1620")
            .env("RSI_WFI_ENV_CLEARED_DROP_1620", "dropped-1620")
            .env_remove("RSI_WFI_ENV_CLEARED_DROP_1620")
            .current_dir(&sandbox);
        let applied = plan.apply_with_env_cleared(&mut cmd, None, true);
        if !landlock::available() {
            match applied {
                Err(DaemonError::StructuredRpc { message, data, .. }) => {
                    assert_eq!(data["code"], REASON_UNSUPPORTED);
                    assert!(message.contains("Seatbelt"), "{message}");
                }
                other => panic!("expected fail-closed refusal inside confined job: {other:?}"),
            }
            return;
        }
        applied.unwrap();
        assert_eq!(cmd.as_std().get_program(), "/usr/bin/sandbox-exec");
        check_cleared(cmd.output().await.unwrap());
    }

    // #1624: unit-test macOS plan_with decision logic without applying a Seatbelt profile.
    #[test]
    fn macos_plan_with_recognizes_unconfined_seatbelt_and_fails_closed_otherwise_1624() {
        let dir = rsid_store::test_support::disk_backed_tempdir("rsi-1624-plan-with");
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (home, sandbox) = (root.join("home"), root.join("sandbox"));
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::create_dir_all(&sandbox).unwrap();
        std::fs::write(
            home.join(".claude/.credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"t","refreshToken":"synthetic-r","expiresAt":32503680000000}}"#,
        )
        .unwrap();
        std::fs::write(home.join(".claude.json"), "{}").unwrap();
        let scratch =
            rsid_store::sandbox::execution_scratch::SandboxExecutionScratch::prepare_for_test(
                &sandbox,
            )
            .unwrap();
        let scratch_temp = canonical_scratch_temp(scratch.temp());
        let mut config = crate::launch_config_fixture::launch_config_for_provider_test("q");
        config.working_dir = Some(sandbox.clone());
        config.execution_scratch = Some(scratch);

        let anchors_value = HostAnchors {
            home: home.clone(),
            data_dir: home.join(".rsi-seed"),
            sandbox_base: home.join(".rsi-seed/sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        let green_probe = || ProbeReport {
            at: now_rfc3339(),
            trigger: "test".into(),
            ok: true,
            wall_ms: 1,
            cases: Vec::new(),
            missing_grants: Vec::new(),
            error: None,
        };
        let red_probe = || ProbeReport {
            at: now_rfc3339(),
            trigger: "test".into(),
            ok: false,
            wall_ms: 1,
            cases: Vec::new(),
            missing_grants: Vec::new(),
            error: Some("canary red for test".into()),
        };
        let make_cmd = || {
            let mut cmd = Command::new("/bin/sh");
            cmd.env("HOME", &home).env_remove("CLAUDE_CONFIG_DIR");
            for name in claude_config::NON_ACCOUNT_ROUTE_ENV {
                cmd.env_remove(name);
            }
            cmd
        };

        let unconfined = EnforceBackend {
            os: "macos",
            landlock_available: false,
            seatbelt_already_confined: false,
            seatbelt_available: true,
        };
        let already_confined = EnforceBackend {
            os: "macos",
            landlock_available: false,
            seatbelt_already_confined: true,
            seatbelt_available: false,
        };
        let unavailable = EnforceBackend {
            os: "macos",
            landlock_available: false,
            seatbelt_already_confined: false,
            seatbelt_available: false,
        };
        let contradictory_confined = EnforceBackend {
            os: "macos",
            landlock_available: false,
            seatbelt_already_confined: true,
            seatbelt_available: true,
        };

        let mut cmd = make_cmd();
        let off = plan_with_backend(
            WorkerFsIsolationMode::Off,
            FenceProvider::ClaudeCli,
            &config,
            Path::new("/bin/sh"),
            &mut cmd,
            already_confined,
            || Some(anchors_value.clone()),
            green_probe,
        )
        .unwrap();
        assert!(!off.confines());

        let mut cmd = make_cmd();
        let enforced = plan_with_backend(
            WorkerFsIsolationMode::Enforce,
            FenceProvider::ClaudeCli,
            &config,
            Path::new("/bin/sh"),
            &mut cmd,
            unconfined,
            || Some(anchors_value.clone()),
            green_probe,
        )
        .unwrap();
        assert!(enforced.confines());

        for (label, backend, expected_needle) in [
            (
                "already_confined",
                already_confined,
                "already runs under a Seatbelt profile",
            ),
            (
                "contradictory_confined",
                contradictory_confined,
                "already runs under a Seatbelt profile",
            ),
            ("unavailable", unavailable, "Seatbelt is unavailable"),
            (
                "linux_no_landlock",
                EnforceBackend {
                    os: "linux",
                    landlock_available: false,
                    seatbelt_already_confined: false,
                    seatbelt_available: false,
                },
                "Landlock ABI 3",
            ),
            (
                "other_os",
                EnforceBackend {
                    os: "freebsd",
                    landlock_available: false,
                    seatbelt_already_confined: false,
                    seatbelt_available: false,
                },
                "freebsd",
            ),
        ] {
            let mut cmd = make_cmd();
            let err = match plan_with_backend(
                WorkerFsIsolationMode::Enforce,
                FenceProvider::ClaudeCli,
                &config,
                Path::new("/bin/sh"),
                &mut cmd,
                backend,
                || Some(anchors_value.clone()),
                || panic!("canary must not run when backend refuses ({label})"),
            ) {
                Ok(_) => panic!("expected fail-closed refusal for {label}"),
                Err(error) => error,
            };
            match err {
                DaemonError::StructuredRpc { message, data, .. } => {
                    assert_eq!(data["code"], REASON_UNSUPPORTED, "{label}: {message}");
                    assert!(
                        message.contains(expected_needle),
                        "{label}: expected `{expected_needle}` in `{message}`"
                    );
                }
                other => panic!("{label}: unexpected {other:?}"),
            }
        }

        let mut cmd = make_cmd();
        let red_err = match plan_with_backend(
            WorkerFsIsolationMode::Enforce,
            FenceProvider::ClaudeCli,
            &config,
            Path::new("/bin/sh"),
            &mut cmd,
            unconfined,
            || Some(anchors_value.clone()),
            red_probe,
        ) {
            Ok(_) => panic!("red canary must refuse"),
            Err(error) => error,
        };
        match red_err {
            DaemonError::StructuredRpc { data, .. } => {
                assert_eq!(data["code"], REASON_PROBE_FAILED);
            }
            other => panic!("unexpected {other:?}"),
        }

        #[cfg(target_os = "macos")]
        if rsid_leaf::worker_fs_isolation::seatbelt::already_confined() {
            let mut cmd = make_cmd();
            let live_err = match plan_with(
                WorkerFsIsolationMode::Enforce,
                FenceProvider::ClaudeCli,
                &config,
                Path::new("/bin/sh"),
                &mut cmd,
            ) {
                Ok(_) => panic!("live plan_with inside confined macOS job must fail closed"),
                Err(error) => error,
            };
            match live_err {
                DaemonError::StructuredRpc { message, data, .. } => {
                    assert_eq!(data["code"], REASON_UNSUPPORTED, "{message}");
                    assert!(message.contains("Seatbelt"), "{message}");
                    assert!(
                        message.contains("already runs under a Seatbelt profile"),
                        "{message}"
                    );
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        let _ = std::fs::remove_dir_all(&scratch_temp);
    }

    #[test]
    fn probe_scratch_dir_fails_closed_without_explicit_home_in_tests_1626() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let fake_user_home = root.join("user-home");
        let default_seed_home = rsi_common::identity::default_home_of(&fake_user_home);
        let explicit_home = root.join("explicit-seed-home");
        let anchors_value = HostAnchors {
            home: fake_user_home,
            data_dir: default_seed_home.clone(),
            sandbox_base: default_seed_home.join("sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        let blocked = [default_seed_home.clone()];

        let missing = probe_scratch_dir(&anchors_value, true, None, None, &blocked).unwrap_err();
        assert!(missing.starts_with(REASON_UNSUPPORTED), "{missing}");
        assert!(
            missing.contains(rsi_common::identity::ENV_HOME),
            "{missing}"
        );

        for (label, explicit, env_home) in [
            ("env_default_home", None, Some(default_seed_home.as_path())),
            (
                "explicit_default_home",
                Some(default_seed_home.as_path()),
                None,
            ),
            (
                "explicit_under_default_home",
                Some(default_seed_home.join("nested").as_path()),
                None,
            ),
            ("relative_env_home", None, Some(Path::new("relative-home"))),
            (
                "parent_dir_explicit_home",
                Some(explicit_home.join("../escape").as_path()),
                None,
            ),
        ] {
            let err =
                probe_scratch_dir(&anchors_value, true, explicit, env_home, &blocked).unwrap_err();
            assert!(err.starts_with(REASON_UNSUPPORTED), "{label}: {err}");
        }

        let (resolved_dir, scratch) =
            probe_scratch_dir(&anchors_value, true, Some(&explicit_home), None, &blocked).unwrap();
        assert_eq!(resolved_dir, explicit_home);
        assert_eq!(scratch, explicit_home.join("worker-isolation-canary"));

        let (resolved_env_dir, env_scratch) =
            probe_scratch_dir(&anchors_value, true, None, Some(&explicit_home), &blocked).unwrap();
        assert_eq!(resolved_env_dir, explicit_home);
        assert_eq!(env_scratch, explicit_home.join("worker-isolation-canary"));

        let (prod_dir, prod_scratch) =
            probe_scratch_dir(&anchors_value, false, None, None, &blocked).unwrap();
        assert_eq!(prod_dir, default_seed_home);
        assert_eq!(
            prod_scratch,
            default_seed_home.join("worker-isolation-canary")
        );
    }

    #[test]
    fn run_probe_inner_fails_closed_without_seed_home_in_unit_tests_1626() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let blocked_default = root.join(rsi_common::identity::HOME_DIR_NAME);
        let report = run_probe_inner_with(
            "unit_test_missing_home",
            true,
            None,
            None,
            std::slice::from_ref(&blocked_default),
        );
        assert!(!report.ok, "{report:?}");
        let err = report.error.as_deref().unwrap_or_default();
        assert!(err.starts_with(REASON_UNSUPPORTED), "{err}");
        assert!(err.contains(rsi_common::identity::ENV_HOME), "{err}");
        assert!(
            !blocked_default.exists(),
            "failing closed must never create the default seed home"
        );

        let report_default = run_probe_inner_with(
            "unit_test_default_home",
            true,
            None,
            Some(&blocked_default),
            std::slice::from_ref(&blocked_default),
        );
        assert!(!report_default.ok, "{report_default:?}");
        let err_default = report_default.error.as_deref().unwrap_or_default();
        assert!(err_default.starts_with(REASON_UNSUPPORTED), "{err_default}");
        assert!(!blocked_default.exists());
    }

    #[test]
    fn sweep_stale_canaries_refuses_default_seed_home_in_tests_1626() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let default_seed_home = root.join(rsi_common::identity::HOME_DIR_NAME);
        let scratch = default_seed_home.join("worker-isolation-canary");
        let canary_entry = scratch.join("stale-entry");
        std::fs::create_dir_all(&canary_entry).unwrap();
        let old = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        std::fs::File::open(&canary_entry)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();

        sweep_stale_canaries_guarded(&scratch, true, std::slice::from_ref(&default_seed_home));
        assert!(
            canary_entry.exists(),
            "tests must never sweep scratch inside the default ~/.rsi-seed home"
        );

        let isolated_home = root.join("isolated-seed-home");
        let isolated_scratch = isolated_home.join("worker-isolation-canary");
        let isolated_entry = isolated_scratch.join("stale-entry");
        std::fs::create_dir_all(&isolated_entry).unwrap();
        std::fs::File::open(&isolated_entry)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();
        sweep_stale_canaries_guarded(
            &isolated_scratch,
            true,
            std::slice::from_ref(&default_seed_home),
        );
        assert!(
            !isolated_entry.exists(),
            "explicit isolated scratch outside the default seed home is still swept"
        );
    }

    #[test]
    fn provider_config_dir_helper_matches_platform_layout_1630() {
        let sandbox = PathBuf::from("/private/var/tmp/seed-test/sandboxes/aaaa");
        let external_tmp = PathBuf::from("/private/tmp/rsi-tmp-0123456789abcdef01234567");
        let without_tmp = host::SandboxFsFacts {
            working_dir: sandbox.clone(),
            tmpdir: None,
            ..host::SandboxFsFacts::default()
        };
        assert_eq!(
            provider_config_dir(&without_tmp, claude_config::DIR_NAME),
            None
        );
        let with_tmp = host::SandboxFsFacts {
            working_dir: sandbox.clone(),
            tmpdir: Some(external_tmp.clone()),
            ..host::SandboxFsFacts::default()
        };
        let expected = if cfg!(target_os = "macos") {
            sandbox
                .join(claude_config::SCRATCH_NAME)
                .join(claude_config::DIR_NAME)
        } else {
            external_tmp.join(claude_config::DIR_NAME)
        };
        assert_eq!(
            provider_config_dir(&with_tmp, claude_config::DIR_NAME),
            Some(expected)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_enforced_provider_config_dirs_live_in_sandbox_and_pass_for_launch_1630() {
        use base64::Engine as _;
        use rsi_common::worker_fs_isolation::{
            FsAccess, RESIDUAL_CONFIG_DIR_SHARED, SOURCE_PROVIDER_CONFIG_DIR,
        };
        use rsid_store::sandbox::execution_scratch::SandboxExecutionScratch;
        use std::os::unix::fs::PermissionsExt;

        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let dir = rsid_store::test_support::disk_backed_tempdir("rsi-1630");
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let home = root.join("home");
        let data_dir = home.join(rsi_common::identity::HOME_DIR_NAME);
        let sandbox_base = data_dir.join("sandboxes");
        let sandbox = sandbox_base.join("aaaa");
        for path in [
            home.join(".claude"),
            home.join(".codex"),
            home.join(".gemini/antigravity-cli"),
            sandbox.clone(),
        ] {
            std::fs::create_dir_all(path).unwrap();
        }
        std::fs::write(
            home.join(".claude/.credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"t","refreshToken":"synthetic-r","expiresAt":32503680000000}}"#,
        )
        .unwrap();
        std::fs::write(home.join(".claude.json"), r#"{"userID":"u"}"#).unwrap();
        let claims =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"exp":32503680000}"#);
        std::fs::write(
            home.join(".codex/auth.json"),
            serde_json::json!({
                "OPENAI_API_KEY": null,
                "tokens": {
                    "id_token": "synthetic-id",
                    "access_token": format!("h.{claims}.s"),
                    "refresh_token": "synthetic-r",
                    "account_id": "acct",
                },
                "last_refresh": "2026-11-01T00:00:00Z",
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            home.join(".gemini/antigravity-cli/antigravity-oauth-token"),
            r#"{"token":{"access_token":"t","refresh_token":"synthetic-r","expiry":"2999-01-01T00:00:00Z"},"auth_method":"consumer"}"#,
        )
        .unwrap();

        let scratch = SandboxExecutionScratch::prepare_for_test(&sandbox).unwrap();
        let external_tmp = canonical_scratch_temp(scratch.temp());
        let _external_guard = TempDirGuard(external_tmp.clone());
        assert!(
            !external_tmp.starts_with(&sandbox),
            "macOS scratch TMPDIR must lie outside the sandbox: {}",
            external_tmp.display()
        );
        assert!(
            !sandbox.join(claude_config::SCRATCH_NAME).exists(),
            "in-sandbox .rsi-tmp should start absent on macOS before enforce seeds it"
        );

        let anchors = HostAnchors {
            home: home.clone(),
            data_dir: data_dir.clone(),
            sandbox_base,
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: Some(data_dir.clone()),
        };
        let mut config = crate::launch_config_fixture::launch_config_for_provider_test("q");
        config.working_dir = Some(sandbox.clone());
        config.execution_scratch = Some(scratch);
        let facts = sandbox_facts(&config).unwrap();
        assert_eq!(facts.tmpdir.as_deref(), Some(external_tmp.as_path()));

        let mode = |path: &Path| {
            std::fs::symlink_metadata(path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };

        for (provider, dir_name) in [
            (FenceProvider::ClaudeCli, claude_config::DIR_NAME),
            (FenceProvider::CodexCli, codex_home::DIR_NAME),
            (FenceProvider::CodexAppServer, codex_home::DIR_NAME),
            (FenceProvider::AgyCli, agy_home::DIR_NAME),
        ] {
            let mut cmd = Command::new("/bin/sh");
            cmd.current_dir(&sandbox)
                .env("HOME", &home)
                .env("CODEX_HOME", home.join(".codex"))
                .env("PATH", "/usr/bin:/bin")
                .env_remove("CLAUDE_CONFIG_DIR");
            for name in claude_config::NON_ACCOUNT_ROUTE_ENV {
                cmd.env_remove(name);
            }
            let plan = enforce_command(
                provider,
                &config,
                Path::new("/bin/sh"),
                &mut cmd,
                anchors.clone(),
                facts.clone(),
                Arc::default(),
            )
            .unwrap();
            let expected_dir = sandbox.join(claude_config::SCRATCH_NAME).join(dir_name);
            let Plan::Enforce(inputs) = &plan.0 else {
                panic!("expected Enforce plan for {provider:?}");
            };
            assert_eq!(
                inputs.host.provider_config_dir.as_deref(),
                Some(expected_dir.as_path()),
                "{provider:?}"
            );
            assert!(
                expected_dir.starts_with(&sandbox) && expected_dir != sandbox,
                "{provider:?}"
            );
            assert!(!expected_dir.starts_with(&external_tmp), "{provider:?}");
            assert!(
                !external_tmp.join(dir_name).exists(),
                "external TMPDIR must not hold {dir_name} for {provider:?}"
            );
            assert_eq!(mode(&sandbox.join(claude_config::SCRATCH_NAME)), 0o700);
            assert_eq!(mode(&expected_dir), 0o700);

            match provider {
                FenceProvider::ClaudeCli => {
                    assert_eq!(
                        lookup(&env_snapshot(&cmd), "CLAUDE_CONFIG_DIR"),
                        Some(expected_dir.clone().into_os_string())
                    );
                }
                FenceProvider::CodexCli | FenceProvider::CodexAppServer => {
                    let expected_launch_home =
                        codex_home::launch_home_path(&data_dir.join("turns"), &expected_dir, false);
                    assert_eq!(
                        lookup(&env_snapshot(&cmd), "CODEX_HOME"),
                        Some(expected_launch_home.into_os_string())
                    );
                    assert_eq!(expected_dir, fenced_codex_home(&sandbox));
                }
                FenceProvider::AgyCli => {
                    assert_eq!(
                        lookup(&env_snapshot(&cmd), "HOME"),
                        Some(expected_dir.clone().into_os_string())
                    );
                    assert!(plan.place_agy_system_prompt(&mut cmd, "prompt").unwrap());
                    assert_eq!(
                        std::fs::read_to_string(expected_dir.join("system.md")).unwrap(),
                        "prompt"
                    );
                }
                FenceProvider::InProcess(_) => unreachable!(),
            }

            let policy = launch_policy(inputs, None);
            assert!(
                policy.required_refusal().is_none(),
                "{provider:?} refused: {:?}",
                policy.refused
            );
            assert!(
                !policy
                    .refused
                    .iter()
                    .any(|refused| refused.source == SOURCE_PROVIDER_CONFIG_DIR),
                "{provider:?}: {:?}",
                policy.refused
            );
            assert!(
                !policy
                    .residuals
                    .iter()
                    .any(|residual| residual == RESIDUAL_CONFIG_DIR_SHARED),
                "{provider:?}: {:?}",
                policy.residuals
            );
            assert!(
                policy.allows(&expected_dir, FsAccess::Rw),
                "{provider:?} policy must allow {}",
                expected_dir.display()
            );
            assert!(
                policy.allows(&external_tmp, FsAccess::Rw),
                "{provider:?} policy must still allow external TMPDIR {}",
                external_tmp.display()
            );

            // #1630: confirm SessionFsPolicy::for_launch itself still refuses a provider_config_dir placed under external TMPDIR.
            let mut outside_host = inputs.host.clone();
            outside_host.provider_config_dir = Some(external_tmp.join(dir_name));
            let outside_launch = host::launch_inputs(
                &outside_host,
                &inputs.sandbox,
                &|name| lookup(&inputs.env, name),
                &inputs.extra,
            );
            let outside_policy = SessionFsPolicy::for_launch(&outside_launch, &anchors);
            let refused = outside_policy
                .required_refusal()
                .expect("for_launch must still refuse an external provider_config_dir");
            assert_eq!(refused.source, SOURCE_PROVIDER_CONFIG_DIR);
        }

        // #1630: a symlink planted at <sandbox>/.rsi-tmp must still be refused across all three CLI providers without touching its target.
        let scratch_dir = sandbox.join(claude_config::SCRATCH_NAME);
        std::fs::remove_dir_all(&scratch_dir).unwrap();
        let target_dir = root.join("symlink-target");
        std::fs::create_dir_all(&target_dir).unwrap();
        std::os::unix::fs::symlink(&target_dir, &scratch_dir).unwrap();
        for provider in [
            FenceProvider::ClaudeCli,
            FenceProvider::CodexCli,
            FenceProvider::AgyCli,
        ] {
            let mut cmd = Command::new("/bin/sh");
            cmd.current_dir(&sandbox)
                .env("HOME", &home)
                .env("CODEX_HOME", home.join(".codex"))
                .env("PATH", "/usr/bin:/bin")
                .env_remove("CLAUDE_CONFIG_DIR");
            for name in claude_config::NON_ACCOUNT_ROUTE_ENV {
                cmd.env_remove(name);
            }
            let err = match enforce_command(
                provider,
                &config,
                Path::new("/bin/sh"),
                &mut cmd,
                anchors.clone(),
                facts.clone(),
                Arc::default(),
            ) {
                Ok(_) => panic!("planted .rsi-tmp symlink must fail for {provider:?}"),
                Err(error) => error,
            };
            match err {
                DaemonError::StructuredRpc { message, data, .. } => {
                    assert_eq!(data["code"], REASON_UNSUPPORTED, "{provider:?}: {message}");
                    assert!(
                        message.contains("not a directory"),
                        "{provider:?}: {message}"
                    );
                }
                other => panic!("{provider:?}: unexpected {other:?}"),
            }
        }
        assert_eq!(std::fs::read_dir(&target_dir).unwrap().count(), 0);
    }

    // #1646: verify prepend_path_dir prepends a macOS developer git dir, avoids duplicating a leading entry, and falls back when base PATH is absent.
    #[cfg(target_os = "macos")]
    #[test]
    fn prepend_path_dir_prepends_dedupes_and_falls_back_1646() {
        let dev_bin = Path::new("/Applications/Xcode.app/Contents/Developer/usr/bin");

        assert_eq!(
            prepend_path_dir(Some(std::ffi::OsStr::new("/usr/bin:/bin")), dev_bin),
            OsString::from("/Applications/Xcode.app/Contents/Developer/usr/bin:/usr/bin:/bin")
        );
        assert_eq!(
            prepend_path_dir(
                Some(std::ffi::OsStr::new(
                    "/usr/bin:/Applications/Xcode.app/Contents/Developer/usr/bin:/bin"
                )),
                dev_bin
            ),
            OsString::from(
                "/Applications/Xcode.app/Contents/Developer/usr/bin:/usr/bin:/Applications/Xcode.app/Contents/Developer/usr/bin:/bin"
            )
        );
        assert_eq!(
            prepend_path_dir(
                Some(std::ffi::OsStr::new(
                    "/Applications/Xcode.app/Contents/Developer/usr/bin:/usr/bin:/bin"
                )),
                dev_bin
            ),
            OsString::from("/Applications/Xcode.app/Contents/Developer/usr/bin:/usr/bin:/bin")
        );
        assert_eq!(
            prepend_path_dir(
                Some(std::ffi::OsStr::new(
                    "/Applications/Xcode.app/Contents/Developer/usr/bin"
                )),
                dev_bin
            ),
            OsString::from("/Applications/Xcode.app/Contents/Developer/usr/bin")
        );
        assert_eq!(
            prepend_path_dir(None, dev_bin),
            OsString::from("/Applications/Xcode.app/Contents/Developer/usr/bin:/usr/bin:/bin")
        );
        assert_eq!(
            prepend_path_dir(Some(std::ffi::OsStr::new("")), dev_bin),
            OsString::from("/Applications/Xcode.app/Contents/Developer/usr/bin:/usr/bin:/bin")
        );

        let mut cmd = Command::new("/bin/sh");
        cmd.env("PATH", "/usr/local/bin:/usr/bin");
        let explicit = lookup(&env_snapshot(&cmd), "PATH");
        assert_eq!(
            prepend_path_dir(explicit.as_deref(), dev_bin),
            OsString::from(
                "/Applications/Xcode.app/Contents/Developer/usr/bin:/usr/local/bin:/usr/bin"
            )
        );
        cmd.env_remove("PATH");
        let removed = lookup(&env_snapshot(&cmd), "PATH");
        assert_eq!(
            prepend_path_dir(removed.as_deref(), dev_bin),
            OsString::from("/Applications/Xcode.app/Contents/Developer/usr/bin:/usr/bin:/bin")
        );
    }

    #[cfg(target_os = "linux")]
    fn assert_helper_fence_complete(mut policy: SessionFsPolicy) {
        let resolver = tempfile::tempdir().unwrap();
        let system_resolver = Path::new("/run/systemd/resolve");
        let read = policy
            .grants
            .iter_mut()
            .find(|grant| grant.source == "system" && grant.path == system_resolver)
            .expect("system resolver directory grant");
        let connect = policy
            .unix_sockets
            .iter_mut()
            .find(|grant| grant.source == "system" && grant.path == system_resolver)
            .expect("system resolver socket grant");
        read.path = resolver.path().to_path_buf();
        connect.path = read.path.clone();
        let fence = landlock::LandlockFence::from_policy(&policy).unwrap();
        assert!(
            fence.missing().is_empty(),
            "expected missing=0, got {:?}",
            fence.missing()
        );
    }

    // #9635: Verify trusted sibling helper dir is granted under worker_fs_isolation with missing=0
    // #9635: while symlinks, $HOME, $SEED_HOME, operator-key dirs, and old-harness dirs are refused.
    #[test]
    fn seed_helper_dir_is_granted_only_when_verified_and_safe() {
        let dir = tempfile::Builder::new()
            .prefix("seed-helper-grant")
            .tempdir_in("/tmp")
            .or_else(|_| tempfile::tempdir())
            .unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let home = root.join("home");
        let data_dir = home.join(rsi_common::identity::HOME_DIR_NAME);
        let sandbox = root.join("sandbox");
        let bin_seed = root.join("bin-seed");
        let bin_empty = root.join("bin-empty");
        let bin_with_key = root.join("bin-with-key");
        let data_sub = data_dir.join("sub");
        let old_home_bin = home
            .join(rsi_common::identity::old_harness::HOME_DIR_NAME)
            .join("bin");
        for path in [
            &home,
            &data_dir,
            &sandbox,
            &bin_seed,
            &bin_empty,
            &bin_with_key,
            &data_sub,
            &old_home_bin,
        ] {
            std::fs::create_dir_all(path).unwrap();
        }
        for target in [
            &bin_seed,
            &bin_with_key,
            &home,
            &data_dir,
            &data_sub,
            &old_home_bin,
        ] {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(target, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            let helper = target.join(rsi_common::identity::HELPER_AGENT_MCP);
            std::fs::write(&helper, "#!/bin/sh\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        std::fs::write(
            bin_with_key.join(rsi_common::identity::OPERATOR_KEY_FILENAME),
            "secret-key",
        )
        .unwrap();
        let bin_symlink = root.join("bin-symlink");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&bin_seed, &bin_symlink).unwrap();
        // #9635: A real directory whose `seed-agent-mcp` entry is a symlink must also be refused.
        let bin_symlink_helper = root.join("bin-symlink-helper");
        std::fs::create_dir_all(&bin_symlink_helper).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            bin_seed.join(rsi_common::identity::HELPER_AGENT_MCP),
            bin_symlink_helper.join(rsi_common::identity::HELPER_AGENT_MCP),
        )
        .unwrap();

        let anchors = HostAnchors {
            home: home.clone(),
            data_dir: data_dir.clone(),
            sandbox_base: root.join("sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };

        assert_eq!(
            trusted_seed_helper_dir_from(&bin_seed, &anchors),
            Some(bin_seed.clone())
        );
        for rejected in [
            bin_empty.as_path(),
            bin_symlink.as_path(),
            bin_symlink_helper.as_path(),
            home.as_path(),
            data_dir.as_path(),
            data_sub.as_path(),
            bin_with_key.as_path(),
            old_home_bin.as_path(),
            Path::new("/"),
        ] {
            assert_eq!(
                trusted_seed_helper_dir_from(rejected, &anchors),
                None,
                "directory {} must NOT be granted",
                rejected.display()
            );
        }

        // #9658: Only active when `seed_agent_tools`, `rsi_session_id`, and `rsi_session_token` are set.
        let mut host = host::HostFsFacts::default();
        let mut cfg = LaunchConfig::for_query("seed helper test");
        maybe_grant_seed_helper_dir_from(&cfg, &anchors, &mut host, Some(&bin_seed));
        assert!(host.provider_binary_dirs.is_empty());

        cfg.seed_agent_tools = true;
        maybe_grant_seed_helper_dir_from(&cfg, &anchors, &mut host, Some(&bin_seed));
        assert!(host.provider_binary_dirs.is_empty());

        cfg.rsi_session_token =
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into());
        // #9658: Missing `rsi_session_id` must NOT grant the helper directory.
        maybe_grant_seed_helper_dir_from(&cfg, &anchors, &mut host, Some(&bin_seed));
        assert!(host.provider_binary_dirs.is_empty());

        cfg.rsi_session_id = Some(uuid::Uuid::new_v4());
        maybe_grant_seed_helper_dir_from(&cfg, &anchors, &mut host, Some(&bin_seed));
        maybe_grant_seed_helper_dir_from(&cfg, &anchors, &mut host, Some(&bin_seed));
        assert_eq!(host.provider_binary_dirs, vec![bin_seed.clone()]);

        // #9635: Policy includes `bin_seed` cleanly with zero refusals and (on Linux Landlock) missing=0.
        let env: Vec<(String, Option<OsString>)> =
            vec![("PATH".into(), Some("/usr/bin:/bin".into()))];
        let mut gathered = host::gather_host(
            &anchors,
            &|name| lookup(&env, name),
            Some(Path::new("/bin/sh")),
        );
        maybe_grant_seed_helper_dir_from(&cfg, &anchors, &mut gathered, Some(&bin_seed));
        assert!(gathered.provider_binary_dirs.contains(&bin_seed));
        let inputs = EnforceInputs {
            provider: FenceProvider::ClaudeCli,
            anchors,
            host: gathered,
            sandbox: host::SandboxFsFacts {
                working_dir: sandbox,
                ..host::SandboxFsFacts::default()
            },
            env,
            extra: Arc::default(),
            session: None,
        };
        let policy = launch_policy(&inputs, None);
        assert!(policy.refused.is_empty(), "{:?}", policy.refused);
        assert!(policy.allows(
            &bin_seed.join(rsi_common::identity::HELPER_AGENT_MCP),
            rsi_common::worker_fs_isolation::FsAccess::Ro
        ));
        #[cfg(target_os = "linux")]
        if landlock::kernel_abi().unwrap_or(0) >= 3 {
            assert_helper_fence_complete(policy);
        }
    }

    // #9658: Verify unified helper trust enforcement across `trusted_seed_helper_dir_from` and
    // #9658: `trusted_seed_helper_executable_with_euid`: regular executable `seed-rpc`/`seed-agent-mcp`,
    // #9658: symlink/directory/writable/setuid/setgid/non-exec/wrong-uid/symlink-ancestor rejection,
    // #9658: fail-closed sibling error handling, and clean single Landlock grant (`missing=0`).
    #[test]
    fn trusted_seed_helper_dir_enforces_seed_rpc_and_symlink_parity_9658() {
        let write_exec = |path: &Path, mode: u32| {
            std::fs::write(path, "#!/bin/sh\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
            }
            #[cfg(not(unix))]
            let _ = mode;
        };
        let make_dir = |path: &Path, mode: u32| {
            std::fs::create_dir_all(path).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
            }
            #[cfg(not(unix))]
            let _ = mode;
        };

        let tmp = tempfile::Builder::new()
            .prefix("seed-helper-rpc-parity")
            .tempdir_in("/tmp")
            .or_else(|_| tempfile::tempdir())
            .unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let home = root.join("home");
        let data_dir = root.join("seed-home");
        let sandbox = root.join("sandboxes").join("s1");
        let bin_both = root.join("bin-both");
        let bin_rpc_only = root.join("bin-rpc-only");
        let bin_rpc_dir_only = root.join("bin-rpc-dir-only");
        let bin_mcp_ok_rpc_dir = root.join("bin-mcp-ok-rpc-dir");
        for path in [
            &home,
            &data_dir,
            &sandbox,
            &bin_both,
            &bin_rpc_only,
            &bin_rpc_dir_only,
            &bin_mcp_ok_rpc_dir,
        ] {
            make_dir(path, 0o700);
        }
        write_exec(
            &bin_both.join(rsi_common::identity::HELPER_AGENT_MCP),
            0o755,
        );
        write_exec(&bin_both.join(rsi_common::identity::HELPER_RPC), 0o755);
        write_exec(&bin_rpc_only.join(rsi_common::identity::HELPER_RPC), 0o700);
        make_dir(
            &bin_rpc_dir_only.join(rsi_common::identity::HELPER_RPC),
            0o700,
        );
        write_exec(
            &bin_mcp_ok_rpc_dir.join(rsi_common::identity::HELPER_AGENT_MCP),
            0o755,
        );
        make_dir(
            &bin_mcp_ok_rpc_dir.join(rsi_common::identity::HELPER_RPC),
            0o700,
        );

        let anchors = HostAnchors {
            home: home.clone(),
            data_dir: data_dir.clone(),
            sandbox_base: root.join("sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };

        assert_eq!(
            trusted_seed_helper_dir_from(&bin_both, &anchors),
            Some(bin_both.clone())
        );
        assert_eq!(
            trusted_seed_helper_dir_from(&bin_rpc_only, &anchors),
            Some(bin_rpc_only.clone())
        );
        assert_eq!(
            trusted_seed_helper_dir_from(&bin_rpc_dir_only, &anchors),
            None
        );
        // #9658: A non-file `seed-rpc` directory alongside a valid `seed-agent-mcp` must fail closed.
        assert_eq!(
            trusted_seed_helper_dir_from(&bin_mcp_ok_rpc_dir, &anchors),
            None
        );

        // #1661: run pure helper UID/mode predicate assertions unconditionally outside cfg(unix).
        assert!(is_trusted_seed_helper_uid_mode(1000, 0o100755, 1000));
        assert!(is_trusted_seed_helper_uid_mode(0, 0o100755, 1000));
        assert!(!is_trusted_seed_helper_uid_mode(2000, 0o100755, 1000));
        assert!(!is_trusted_seed_helper_uid_mode(1000, 0o100644, 1000));
        assert!(!is_trusted_seed_helper_uid_mode(1000, 0o0644, 1000));
        assert!(!is_trusted_seed_helper_uid_mode(1000, 0o100775, 1000));
        assert!(!is_trusted_seed_helper_uid_mode(1000, 0o0777, 1000));
        assert!(!is_trusted_seed_helper_uid_mode(1000, 0o104755, 1000));
        assert!(!is_trusted_seed_helper_uid_mode(1000, 0o102755, 1000));
        assert!(!is_trusted_seed_helper_uid_mode(1000, 0o4755, 1000));
        assert!(!is_trusted_seed_helper_uid_mode(1000, 0o2755, 1000));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            // #9658: Pure UID/mode checks hold deterministically regardless of runner UID (even root).
            assert!(is_trusted_immediate_dir_uid_mode(1000, 0o040700, 1000));
            assert!(is_trusted_immediate_dir_uid_mode(0, 0o040755, 1000));
            assert!(!is_trusted_immediate_dir_uid_mode(0, 0o041777, 1000));
            assert!(!is_trusted_immediate_dir_uid_mode(2000, 0o040700, 1000));

            assert!(is_trusted_ancestor_dir_uid_mode(0, 0o041777, 1000, 0));
            assert!(is_trusted_ancestor_dir_uid_mode(1000, 0o040700, 1000, 0));
            assert!(!is_trusted_ancestor_dir_uid_mode(2000, 0o041777, 1000, 0));
            assert!(!is_trusted_ancestor_dir_uid_mode(65534, 0o041777, 1000, 0));
            assert!(is_trusted_ancestor_dir_uid_mode(
                65534, 0o041777, 1000, 65534
            ));
            assert!(!is_trusted_ancestor_dir_uid_mode(1000, 0o040777, 1000, 0));
            assert!(!is_trusted_ancestor_dir_uid_mode(1000, 0o040775, 1000, 0));
            assert!(uid_map_maps_host_root("         0          0 4294967295\n"));
            assert!(!uid_map_maps_host_root("1000 1000 1\n"));
            assert!(!uid_map_maps_host_root("0 1000 1\n"));
            assert!(!uid_map_maps_host_root(""));

            // #9658: Filesystem wrong-UID refusal when not running as root (`uid 0` is trusted).
            if current_effective_uid() != 0 {
                let foreign_euid = current_effective_uid().wrapping_add(1).max(1);
                assert_eq!(
                    trusted_seed_helper_dir_from_with_euid(&bin_both, &anchors, foreign_euid),
                    None
                );
                assert_eq!(
                    trusted_seed_helper_executable_with_euid(
                        &bin_both.join(rsi_common::identity::HELPER_RPC),
                        foreign_euid,
                        std::slice::from_ref(&home),
                        Some(&data_dir),
                        Some(&anchors.sandbox_base),
                        Some(&anchors),
                        &rsi_common::identity::old_harness::Property::none(),
                    ),
                    None
                );
            }

            // #9658: Non-sticky writable intermediate ancestors (`0o777` and `0o775`) above a `0o700`
            // #9658: helper dir are rejected by BOTH executable validation and directory grants,
            // #9658: while a `0o700` dir under sticky `/tmp` (`1777`) succeeds.
            for (label, anc_mode) in [("shared-0777", 0o777), ("shared-0775", 0o775)] {
                let anc = root.join(label);
                let inner_bin = anc.join("bin-0700");
                make_dir(&anc, anc_mode);
                make_dir(&inner_bin, 0o700);
                let inner_rpc = inner_bin.join(rsi_common::identity::HELPER_RPC);
                write_exec(&inner_rpc, 0o755);
                assert_eq!(
                    trusted_seed_helper_dir_from(&inner_bin, &anchors),
                    None,
                    "non-sticky writable ancestor {label} must fail dir grant"
                );
                assert_eq!(
                    trusted_seed_helper_executable(&inner_rpc),
                    None,
                    "non-sticky writable ancestor {label} must fail executable trust"
                );
            }
            let owned_anc = root.join("owned-0700");
            let owned_inner = owned_anc.join("bin-0700");
            make_dir(&owned_anc, 0o700);
            make_dir(&owned_inner, 0o700);
            let owned_rpc = owned_inner.join(rsi_common::identity::HELPER_RPC);
            write_exec(&owned_rpc, 0o755);
            assert_eq!(
                trusted_seed_helper_dir_from(&owned_inner, &anchors),
                Some(owned_inner.clone())
            );
            assert_eq!(trusted_seed_helper_executable(&owned_rpc), Some(owned_rpc));

            // #9658: Default `~/.rsi-seed/custom-bin` under `anchors.home` is rejected even when
            // #9658: `anchors.data_dir` points to a completely separate directory.
            let default_seed_custom_bin = home
                .join(rsi_common::identity::HOME_DIR_NAME)
                .join("custom-bin");
            make_dir(&default_seed_custom_bin, 0o700);
            let default_seed_rpc = default_seed_custom_bin.join(rsi_common::identity::HELPER_RPC);
            write_exec(&default_seed_rpc, 0o755);
            assert_eq!(
                trusted_seed_helper_dir_from(&default_seed_custom_bin, &anchors),
                None,
                "default ~/.rsi-seed/custom-bin must be refused even when data_dir points elsewhere"
            );
            assert_eq!(
                trusted_seed_helper_executable_with_euid(
                    &default_seed_rpc,
                    current_effective_uid(),
                    std::slice::from_ref(&home),
                    Some(&data_dir),
                    Some(&anchors.sandbox_base),
                    Some(&anchors),
                    &rsi_common::identity::old_harness::Property::none(),
                ),
                None
            );

            // #9658: Ancestor holding `daemon.operator-key` is also refused.
            let anc_with_key = root.join("anc-with-key");
            let anc_key_bin = anc_with_key.join("bin");
            make_dir(&anc_with_key, 0o700);
            make_dir(&anc_key_bin, 0o700);
            std::fs::write(
                anc_with_key.join(rsi_common::identity::OPERATOR_KEY_FILENAME),
                "secret",
            )
            .unwrap();
            let anc_key_rpc = anc_key_bin.join(rsi_common::identity::HELPER_RPC);
            write_exec(&anc_key_rpc, 0o755);
            assert_eq!(trusted_seed_helper_dir_from(&anc_key_bin, &anchors), None);
            assert_eq!(trusted_seed_helper_executable(&anc_key_rpc), None);

            // #9658: Group-writable (`0o775`) and world-writable (`0o777`) parent dirs are refused.
            let bin_dir_group_w = root.join("bin-dir-0775");
            let bin_dir_world_w = root.join("bin-dir-0777");
            make_dir(&bin_dir_group_w, 0o775);
            make_dir(&bin_dir_world_w, 0o777);
            write_exec(
                &bin_dir_group_w.join(rsi_common::identity::HELPER_RPC),
                0o755,
            );
            write_exec(
                &bin_dir_world_w.join(rsi_common::identity::HELPER_RPC),
                0o755,
            );

            // #9658: Untrusted helper modes (non-exec, group/world-writable, setuid, setgid) fail
            // #9658: closed even when the sibling helper is a valid executable.
            let mut bad_mode_dirs = Vec::new();
            for (label, mode) in [
                ("nonexec-0644", 0o644),
                ("nonexec-0600", 0o600),
                ("group-write-0775", 0o775),
                ("world-write-0777", 0o777),
                ("setuid-4755", 0o4755),
                ("setgid-2755", 0o2755),
            ] {
                let d = root.join(format!("bin-bad-rpc-{label}"));
                make_dir(&d, 0o700);
                write_exec(&d.join(rsi_common::identity::HELPER_AGENT_MCP), 0o755);
                let rpc = d.join(rsi_common::identity::HELPER_RPC);
                let special = mode & 0o6000;
                if special != 0 {
                    // #1661: give setgid fixtures the caller's effective group so the bit can stick unconfined on macOS.
                    std::fs::write(&rpc, "#!/bin/sh\n").unwrap();
                    if (special & 0o2000) != 0 {
                        let _ = std::os::unix::fs::chown(
                            &rpc,
                            None,
                            Some(nix::unistd::Gid::effective().as_raw()),
                        );
                    }
                    if let Err(err) =
                        std::fs::set_permissions(&rpc, std::fs::Permissions::from_mode(mode))
                    {
                        assert_eq!(
                            err.kind(),
                            std::io::ErrorKind::PermissionDenied,
                            "set_permissions({label}) failed unexpectedly: {err}"
                        );
                    }
                    let actual_special = std::fs::symlink_metadata(&rpc)
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o6000;
                    if (actual_special & special) != special {
                        // #1661: skip on-disk assertion when macOS or Seatbelt strips the requested setuid/setgid bit.
                        eprintln!(
                            "seatbelt-skip: trusted_seed_helper_dir_enforces_seed_rpc_and_symlink_parity_9658 {label} special bit stripped on disk"
                        );
                        continue;
                    }
                } else {
                    write_exec(&rpc, mode);
                }
                bad_mode_dirs.push(d);
            }

            // #9658: Symlinked ancestor directory is rejected by `canonicalize(dir) == dir`.
            let ancestor_link = root.join("ancestor-link");
            let real_parent = root.join("real-parent");
            let nested_bin = real_parent.join("bin");
            make_dir(&nested_bin, 0o700);
            write_exec(&nested_bin.join(rsi_common::identity::HELPER_RPC), 0o755);
            std::os::unix::fs::symlink(&real_parent, &ancestor_link).unwrap();
            let via_symlink_ancestor = ancestor_link.join("bin");

            let bin_rpc_symlink_only = root.join("bin-rpc-symlink-only");
            let bin_mcp_ok_rpc_symlink = root.join("bin-mcp-ok-rpc-symlink");
            let bin_mcp_symlink_rpc_ok = root.join("bin-mcp-symlink-rpc-ok");
            let bin_mcp_ok_rpc_dangling = root.join("bin-mcp-ok-rpc-dangling");
            for path in [
                &bin_rpc_symlink_only,
                &bin_mcp_ok_rpc_symlink,
                &bin_mcp_symlink_rpc_ok,
                &bin_mcp_ok_rpc_dangling,
            ] {
                make_dir(path, 0o700);
            }
            std::os::unix::fs::symlink(
                bin_both.join(rsi_common::identity::HELPER_RPC),
                bin_rpc_symlink_only.join(rsi_common::identity::HELPER_RPC),
            )
            .unwrap();
            write_exec(
                &bin_mcp_ok_rpc_symlink.join(rsi_common::identity::HELPER_AGENT_MCP),
                0o755,
            );
            std::os::unix::fs::symlink(
                bin_both.join(rsi_common::identity::HELPER_RPC),
                bin_mcp_ok_rpc_symlink.join(rsi_common::identity::HELPER_RPC),
            )
            .unwrap();
            std::os::unix::fs::symlink(
                bin_both.join(rsi_common::identity::HELPER_AGENT_MCP),
                bin_mcp_symlink_rpc_ok.join(rsi_common::identity::HELPER_AGENT_MCP),
            )
            .unwrap();
            write_exec(
                &bin_mcp_symlink_rpc_ok.join(rsi_common::identity::HELPER_RPC),
                0o755,
            );
            write_exec(
                &bin_mcp_ok_rpc_dangling.join(rsi_common::identity::HELPER_AGENT_MCP),
                0o755,
            );
            std::os::unix::fs::symlink(
                root.join("nonexistent-target"),
                bin_mcp_ok_rpc_dangling.join(rsi_common::identity::HELPER_RPC),
            )
            .unwrap();

            for rejected in [
                bin_dir_group_w.as_path(),
                bin_dir_world_w.as_path(),
                via_symlink_ancestor.as_path(),
                bin_rpc_symlink_only.as_path(),
                bin_mcp_ok_rpc_symlink.as_path(),
                bin_mcp_symlink_rpc_ok.as_path(),
                bin_mcp_ok_rpc_dangling.as_path(),
            ]
            .into_iter()
            .chain(bad_mode_dirs.iter().map(PathBuf::as_path))
            {
                assert_eq!(
                    trusted_seed_helper_dir_from(rejected, &anchors),
                    None,
                    "untrusted directory must be refused: {}",
                    rejected.display()
                );
            }

            // #9658: Non-`NotFound` metadata error (EACCES on `0o000` dir for non-root) fails closed.
            if current_effective_uid() != 0 {
                let unreadable = root.join("bin-unreadable");
                make_dir(&unreadable, 0o700);
                write_exec(&unreadable.join(rsi_common::identity::HELPER_RPC), 0o755);
                std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000))
                    .unwrap();
                let res = trusted_seed_helper_dir_from(&unreadable, &anchors);
                std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o700))
                    .unwrap();
                assert_eq!(res, None, "non-NotFound metadata error must fail closed");
            }
        }

        // #9658: Both `bin_both` and `bin_rpc_only` produce one clean RO directory grant with missing=0
        // #9658: only when `seed_agent_tools`, `rsi_session_id`, and `rsi_session_token` are all set.
        let mut cfg = LaunchConfig::for_query("seed helper rpc parity");
        cfg.seed_agent_tools = true;
        cfg.rsi_session_id = Some(uuid::Uuid::new_v4());
        cfg.rsi_session_token =
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into());
        for (dir, check_mcp) in [(&bin_both, true), (&bin_rpc_only, false)] {
            let env: Vec<(String, Option<OsString>)> =
                vec![("PATH".into(), Some("/usr/bin:/bin".into()))];
            let mut gathered = host::gather_host(
                &anchors,
                &|name| lookup(&env, name),
                Some(Path::new("/bin/sh")),
            );
            maybe_grant_seed_helper_dir_from(&cfg, &anchors, &mut gathered, Some(dir));
            maybe_grant_seed_helper_dir_from(&cfg, &anchors, &mut gathered, Some(dir));
            assert_eq!(
                gathered
                    .provider_binary_dirs
                    .iter()
                    .filter(|d| *d == dir)
                    .count(),
                1,
                "single directory grant must not duplicate: {:?}",
                gathered.provider_binary_dirs
            );
            let inputs = EnforceInputs {
                provider: FenceProvider::ClaudeCli,
                anchors: anchors.clone(),
                host: gathered,
                sandbox: host::SandboxFsFacts {
                    working_dir: sandbox.clone(),
                    ..host::SandboxFsFacts::default()
                },
                env,
                extra: Arc::default(),
                session: None,
            };
            let policy = launch_policy(&inputs, None);
            assert!(policy.refused.is_empty(), "{:?}", policy.refused);
            assert!(policy.allows(
                &dir.join(rsi_common::identity::HELPER_RPC),
                rsi_common::worker_fs_isolation::FsAccess::Ro
            ));
            if check_mcp {
                assert!(policy.allows(
                    &dir.join(rsi_common::identity::HELPER_AGENT_MCP),
                    rsi_common::worker_fs_isolation::FsAccess::Ro
                ));
            }
            #[cfg(target_os = "linux")]
            if landlock::kernel_abi().unwrap_or(0) >= 3 {
                assert_helper_fence_complete(policy);
            }
        }
    }
}
