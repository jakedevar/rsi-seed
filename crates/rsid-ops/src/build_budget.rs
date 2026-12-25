//! #2119: the daemon side of the hub-wide build/test CPU budget.
//!
//! `rsid_core::build_slice` owns the policy (the operator's
//! `hub_build_cpu_percent`, the `seed-build.slice` properties and each unit's
//! ceiling). This module applies it from async code and puts the merge-queue
//! lander, which runs as a child of the daemon rather than as a job unit, in
//! the same slice.

use rsi_common::systemd_run_compat::SystemdRunCompat;
use rsid_core::build_slice::{self, SliceReport};
use tokio::process::Command;
use uuid::Uuid;

/// Where `systemd-run` lives; never resolved through `PATH`.
const SYSTEMD_RUN: &str = "/usr/bin/systemd-run";
/// The unit-name prefix of a lander scope.
pub(crate) const LANDER_SCOPE_PREFIX: &str = rsi_common::identity::LANDER_UNIT_PREFIX;

/// #2282: the daemon start. Publishes the setting the store just loaded (the
/// default when the operator never set one) and whether this is the user's own
/// hub daemon, so no write ever carries a value the store did not give, and a
/// throwaway daemon (a TUI end-to-end fixture) leaves the user's shared
/// slices alone. Then applies the budget like any other `apply`.
pub async fn apply_at_start(data_dir: &std::path::Path, hub_build_cpu_percent: u32) -> SliceReport {
    build_slice::set_percent(hub_build_cpu_percent);
    let owns = build_slice::owns_user_slices(data_dir);
    build_slice::bind_owner(owns);
    if !owns {
        tracing::warn!(
            data_dir = %data_dir.display(),
            "not the user's hub daemon: the shared seed.slice and seed-build.slice stay as they are"
        );
    }
    apply("start").await
}

/// Configure `seed-build.slice` for the live setting off the async threads and
/// log the outcome. `reason` names the caller (`start`, `setting`, `lander`).
/// Never fails: an unavailable slice is in the report.
pub async fn apply(reason: &'static str) -> SliceReport {
    #[cfg(any(test, feature = "test-seam"))]
    APPLY_REASONS.lock().unwrap().push(reason);
    let report = tokio::task::spawn_blocking(build_slice::ensure_applied)
        .await
        .unwrap_or_else(|error| SliceReport::failed(format!("slice task failed: {error}")));
    log_report(reason, &report);
    report
}

/// Test seam: the reasons `apply` was called with (never writes real slices).
#[cfg(any(test, feature = "test-seam"))]
pub static APPLY_REASONS: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());

/// How often the memory budget is re-sampled (#3999).
#[cfg(target_os = "linux")]
const MEMORY_WATCH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// #3999: re-apply the build slice on a timer so its MemoryHigh follows the
/// memory the operator's own work holds outside the slice (games, local
/// models), live and without a setting change. Linux only; elsewhere there is
/// no slice and nothing to follow. A process that may not write the user's
/// slices (a throwaway daemon, a test) never starts it, and the watch ends if
/// the slice becomes unavailable (no systemd user manager).
pub fn spawn_memory_watch() {
    #[cfg(target_os = "linux")]
    {
        if build_slice::write_refusal().is_some() {
            return;
        }
        tokio::spawn(async {
            let mut ticker = tokio::time::interval(MEMORY_WATCH_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                if apply("memory").await.is_unavailable() {
                    tracing::warn!("build slice unavailable; the memory budget watch stops");
                    return;
                }
            }
        });
    }
}

/// #2166: the post-save hook shared by every path that changes a daemon
/// setting (operator `UpdateDaemonConfig`, manager `ProposeDaemonSetting`), so
/// they cannot diverge. Returns the slice report when `field` has one.
/// #5502: a new `agent_build_sccache_cache_gib` is published and the shared
/// sccache server is handed over to one with that cap (in the background).
pub async fn after_setting_saved(
    field: &str,
    reason: &'static str,
    runtime: &crate::config::RuntimeConfig,
) -> Option<SliceReport> {
    if field == "agent_build_sccache_cache_gib" {
        sccache_cap_saved(runtime, reason);
        return None;
    }
    if field != "hub_build_cpu_percent" {
        return None;
    }
    Some(apply(reason).await)
}

/// #5533: the post-save hook for a batch save. Every saved field's effect
/// runs (a batch can carry both the CPU budget and the sccache cap, in either
/// order); the first slice report is returned.
pub async fn after_settings_saved(
    fields: &[&str],
    reason: &'static str,
    runtime: &crate::config::RuntimeConfig,
) -> Option<SliceReport> {
    let mut first = None;
    for field in fields {
        if let Some(report) = after_setting_saved(field, reason, runtime).await {
            first.get_or_insert(report);
        }
    }
    first
}

/// #5502: publish the live sccache cap and hand the shared cache over when the
/// published value changed. Called at daemon start (after [`apply_at_start`],
/// which binds whether this is the user's hub daemon) and on every save.
pub fn sccache_cap_saved(runtime: &crate::config::RuntimeConfig, reason: &'static str) {
    #[cfg(any(test, feature = "test-seam"))]
    SCCACHE_CAP_SAVES.lock().unwrap().push((
        reason,
        runtime
            .agent_build_sccache_cache_gib
            .load(std::sync::atomic::Ordering::Relaxed),
    ));
    crate::sccache_cap::publish_and_transfer(
        runtime
            .agent_build_sccache_cache_gib
            .load(std::sync::atomic::Ordering::Relaxed),
        reason,
    );
}

/// Test seam: the (reason, cap) of every sccache cap effect run.
#[cfg(any(test, feature = "test-seam"))]
pub static SCCACHE_CAP_SAVES: std::sync::Mutex<Vec<(&'static str, u32)>> =
    std::sync::Mutex::new(Vec::new());

fn log_report(reason: &str, report: &SliceReport) {
    // #2126: the parent slice's CPUWeight (the desktop wins contention).
    if report.parent_state == build_slice::SliceState::Unavailable && !report.is_unavailable() {
        tracing::warn!(
            reason,
            slice = build_slice::PARENT_SLICE,
            detail = ?report.detail,
            "the parent slice's CPUWeight and CPUQuota could not be configured"
        );
    }
    if report.parent_state == build_slice::SliceState::Applied {
        tracing::info!(
            reason,
            slice = build_slice::PARENT_SLICE,
            cpu_weight = build_slice::PARENT_CPU_WEIGHT,
            cpu_quota_percent = report.cpu_quota_percent,
            "parent slice CPUWeight below the desktop's and the hub CPUQuota configured"
        );
    }
    if report.is_unavailable() {
        tracing::warn!(
            reason,
            slice = %report.slice,
            detail = ?report.detail,
            "no build CPU budget slice is available; cargo units run without a shared budget"
        );
    } else if report.state == build_slice::SliceState::Applied {
        tracing::info!(
            reason,
            slice = %report.slice,
            hub_build_cpu_percent = report.hub_build_cpu_percent,
            cpu_quota_percent = report.cpu_quota_percent,
            budget_cores = report.budget_cores,
            memory_high_bytes = report.memory.map(|memory| memory.high_bytes),
            memory_max_bytes = report.memory.map(|memory| memory.max_bytes),
            "build CPU and memory budget slice configured"
        );
    } else {
        tracing::debug!(reason, slice = %report.slice, "build CPU budget slice already configured");
    }
}

/// `inner` (the lander) as a transient scope in `seed-build.slice`:
/// `systemd-run --user --scope` registers the process with systemd and then
/// execs the program in place, so the pid, process group and pipes stay the
/// lander's own. `PartOf=seedd.service` stops the scope with the daemon, as the
/// service's control-group kill used to; an unmanaged daemon has no such unit
/// and the property is inert. Program, arguments, directory and environment
/// edits carry over; stdio and process-group settings are the caller's.
///
/// Returns the command and its unit name.
pub fn lander_scope_command(inner: &Command) -> (Command, String) {
    let (scoped, unit) = scope_std_command_with(inner.as_std(), &[PART_OF_DAEMON]);
    (Command::from(scoped), unit)
}

/// [`lander_scope_command`] for a run that must outlive the daemon (#3435): no
/// `PartOf=seedd.service`, so stopping or restarting the daemon leaves the
/// scope, and the gate inside it, running for the next daemon to adopt.
pub fn detached_lander_scope_command(inner: &Command) -> (Command, String) {
    let (scoped, unit) = scope_std_command_with(inner.as_std(), &[]);
    (Command::from(scoped), unit)
}

pub const IDLE_CPU_PROPERTY: &str = "--property=CPUWeight=idle";

// #8521: a detached scope that gets CPU only when no other scope of the slice wants it.
pub fn idle_lander_scope_command(inner: &Command) -> (Command, String) {
    let (scoped, unit) = scope_std_command_with(inner.as_std(), &[IDLE_CPU_PROPERTY]);
    (Command::from(scoped), unit)
}

pub const IDLE_SCOPE_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

// #8521: whether this host's user manager accepts an idle-weight scope in the build slice; an answer is kept, and a probe that outlasts `timeout` reads as no and is asked again.
#[cfg(target_os = "linux")]
pub async fn idle_scope_supported(timeout: std::time::Duration) -> bool {
    static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if let Some(known) = SUPPORTED.get() {
        return *known;
    }
    let answer = idle_scope_probe(std::path::Path::new(SYSTEMD_RUN), timeout).await;
    answer.is_some_and(|supported| *SUPPORTED.get_or_init(|| supported))
}

#[cfg(not(target_os = "linux"))]
pub async fn idle_scope_supported(_timeout: std::time::Duration) -> bool {
    false
}

#[cfg(target_os = "linux")]
async fn idle_scope_probe(
    systemd_run: &std::path::Path,
    timeout: std::time::Duration,
) -> Option<bool> {
    use rsid_core::process_control::{
        CaptureLimits, OverflowBehavior, ProcessContainment, capture_bounded,
    };
    let mut command = Command::new(systemd_run);
    command
        .args(["--user", "--scope", "--collect", "--quiet"])
        .arg(format!("--slice={}", build_slice::SLICE))
        .arg(IDLE_CPU_PROPERTY)
        .args(["--", "/bin/sh", "-c", "exit 0"])
        .env_remove("SEED_SESSION_TOKEN");
    let limits = CaptureLimits::new(
        4096,
        4096,
        timeout,
        OverflowBehavior::Error,
        ProcessContainment::Group,
    );
    let captured = capture_bounded(command, limits, &tokio_util::sync::CancellationToken::new())
        .await
        .ok()?;
    (!captured.timed_out).then(|| captured.status.success())
}

/// [`lander_scope_command`] for a blocking `std` command (the merge queue's
/// compile probe, #3394). The caller's `env_clear` is not carried over (`std`
/// does not expose it): give the command only variables it should add.
pub fn scope_std_command(source: &std::process::Command) -> (std::process::Command, String) {
    scope_std_command_with(source, &[PART_OF_DAEMON])
}

// #9517: the seed daemon's own unit (`rsi_common::identity::DAEMON_UNIT`); a test pins the two together.
const PART_OF_DAEMON: &str = "--property=PartOf=seedd.service";

fn scope_std_command_with(
    source: &std::process::Command,
    properties: &[&str],
) -> (std::process::Command, String) {
    scope_std_command_compat(source, properties, SystemdRunCompat::detect(SYSTEMD_RUN))
}

fn scope_std_command_compat(
    source: &std::process::Command,
    properties: &[&str],
    compat: SystemdRunCompat,
) -> (std::process::Command, String) {
    let unit = format!("{LANDER_SCOPE_PREFIX}{}.scope", Uuid::new_v4());
    let mut scoped = std::process::Command::new(SYSTEMD_RUN);
    scoped
        .arg("--user")
        .arg("--scope")
        .arg("--collect")
        .arg("--quiet");
    if let Some(flag) = compat.expand_environment_arg() {
        scoped.arg(flag);
    }
    scoped
        .arg(format!("--slice={}", build_slice::SLICE))
        .arg(format!("--unit={unit}"));
    scoped.args(properties);
    scoped
        .arg("--")
        .arg(source.get_program())
        .args(source.get_args());
    if let Some(dir) = source.get_current_dir() {
        scoped.current_dir(dir);
    }
    // #3391: `systemd-run` hands its environment to the scoped lander, so the
    // allowlist applies here too (it keeps the user-bus variables
    // `systemd-run --user` needs); then the lander's own variables on top.
    crate::lander_env_policy::apply(&mut scoped);
    copy_envs(source, &mut scoped);
    (scoped, unit)
}

fn copy_envs(source: &std::process::Command, target: &mut std::process::Command) {
    for (key, value) in source.get_envs() {
        match value {
            Some(value) => {
                target.env(key, value);
            }
            None => {
                target.env_remove(key);
            }
        }
    }
}

/// `inner` run through `/bin/sh` so its exit status survives the daemon that
/// started it (#3435): the shell records the status in `exit_file` (written
/// aside and renamed, so a reader never sees half of it) when `inner` ends,
/// whoever is still watching. Directory and environment edits carry over;
/// stdio and process-group settings are the caller's.
pub fn exit_recording_command(inner: &Command, exit_file: &std::path::Path) -> Command {
    recording_command(EXIT_RECORDING_SCRIPT, inner, exit_file)
}

pub const STARTED_SUFFIX: &str = ".started";

// #8521: the exit-recording wrapper that first leaves `<exit_file>.started`, so a scope that never ran the wrapper is told from a run that died.
pub fn start_recording_command(inner: &Command, exit_file: &std::path::Path) -> Command {
    recording_command(START_RECORDING_SCRIPT, inner, exit_file)
}

fn recording_command(script: &str, inner: &Command, exit_file: &std::path::Path) -> Command {
    let source = inner.as_std();
    let mut wrapped = Command::new("/bin/sh");
    wrapped
        .arg("-c")
        .arg(script)
        .arg(exit_file)
        .arg(source.get_program())
        .args(source.get_args());
    if let Some(dir) = source.get_current_dir() {
        wrapped.current_dir(dir);
    }
    crate::lander_env_policy::apply_tokio(&mut wrapped);
    copy_envs(source, wrapped.as_std_mut());
    wrapped
}

// #8622: Format: `<shell> -c <recording script> <exit file> <lander>...`, the argv `recording_command` spawns.
pub fn is_recording_wrapper(argv: &[&[u8]], exit_file: &std::path::Path) -> bool {
    let [shell, flag, script, exit, ..] = argv else {
        return false;
    };
    let name = shell
        .rsplit(|byte| *byte == b'/')
        .next()
        .unwrap_or_default();
    matches!(name, b"sh" | b"bash" | b"dash")
        && *flag == b"-c"
        && [EXIT_RECORDING_SCRIPT, START_RECORDING_SCRIPT]
            .iter()
            .any(|known| *script == known.as_bytes())
        && *exit == exit_file.as_os_str().as_encoded_bytes()
}

/// `$0` is the exit file, `"$@"` the lander command line.
const EXIT_RECORDING_SCRIPT: &str =
    r#""$@"; code=$?; printf '%s' "$code" > "$0.tmp" && mv -f "$0.tmp" "$0"; exit "$code""#;

const START_RECORDING_SCRIPT: &str = r#": > "$0.started"; "$@"; code=$?; printf '%s' "$code" > "$0.tmp" && mv -f "$0.tmp" "$0"; exit "$code""#;

/// Whether the transient scope `unit` is still running. A scope that systemd
/// already collected reads as not running.
pub async fn scope_active(unit: String) -> bool {
    tokio::task::spawn_blocking(move || {
        std::process::Command::new(build_slice::SYSTEMCTL)
            .args(["--user", "is-active", "--quiet"])
            .arg(&unit)
            .env_remove("SEED_SESSION_TOKEN")
            .status()
            .is_ok_and(|status| status.success())
    })
    .await
    .unwrap_or(false)
}

pub const SCOPE_STATE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

pub async fn scope_active_state(unit: String) -> Option<String> {
    let mut command = Command::new(build_slice::SYSTEMCTL);
    command
        .args(["--user", "show", "--property=ActiveState", "--value"])
        .arg(unit)
        .env_remove("SEED_SESSION_TOKEN");
    stdout_within(command, SCOPE_STATE_TIMEOUT).await
}

pub async fn signal_scope_within(
    systemctl: &std::path::Path,
    unit: &str,
    signal: &str,
    timeout: std::time::Duration,
) -> bool {
    let mut command = Command::new(systemctl);
    command
        .args(["--user", "kill", "--kill-whom=all"])
        .arg(format!("--signal={signal}"))
        .arg(unit)
        .env_remove("SEED_SESSION_TOKEN");
    stdout_within(command, timeout).await.is_some()
}

async fn stdout_within(command: Command, timeout: std::time::Duration) -> Option<String> {
    use rsid_core::process_control::{
        CaptureLimits, OverflowBehavior, ProcessContainment, capture_bounded,
    };
    let limits = CaptureLimits::new(
        4096,
        4096,
        timeout,
        OverflowBehavior::Error,
        ProcessContainment::Group,
    );
    let captured = capture_bounded(command, limits, &tokio_util::sync::CancellationToken::new())
        .await
        .ok()?;
    (captured.status.success() && !captured.timed_out)
        .then(|| String::from_utf8_lossy(&captured.stdout).trim().to_owned())
}

/// Stop a lander scope: SIGTERM to everything in it, a short grace, then
/// SIGKILL (the order a timed-out attached run gets, #1251).
pub async fn stop_scope(unit: String) {
    let term = unit.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let _ = std::process::Command::new(build_slice::SYSTEMCTL)
            .args(["--user", "kill", "--kill-whom=all", "--signal=SIGTERM"])
            .arg(&term)
            .env_remove("SEED_SESSION_TOKEN")
            .output();
    })
    .await;
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    kill_scope(unit).await;
}

/// Kill whatever is left in a lander scope (a descendant that left the
/// lander's process group). Best effort: a scope that already ended is fine.
pub async fn kill_scope(unit: String) {
    let _ = tokio::task::spawn_blocking(move || kill_scope_blocking(&unit)).await;
}

/// [`kill_scope`] for blocking code.
pub fn kill_scope_blocking(unit: &str) {
    #[cfg(target_os = "linux")]
    if !rsid_core::process_control::run_bounded_scope_command(
        std::process::Command::new(build_slice::SYSTEMCTL)
            .args(["--user", "kill", "--kill-whom=all", "--signal=SIGKILL"])
            .arg(unit)
            .env_remove("SEED_SESSION_TOKEN"),
        std::time::Duration::from_secs(2),
    ) {
        tracing::warn!(unit, "build scope cleanup did not finish");
    }
    #[cfg(not(target_os = "linux"))]
    let _ = unit;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[tokio::test]
    async fn a_scope_state_query_that_hangs_reads_as_unknown_within_its_bound_7942() {
        let started = std::time::Instant::now();
        let mut hung = Command::new("sleep");
        hung.arg("30");
        assert_eq!(
            stdout_within(hung, std::time::Duration::from_millis(300)).await,
            None
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        let mut answered = Command::new("echo");
        answered.arg("inactive");
        assert_eq!(
            stdout_within(answered, SCOPE_STATE_TIMEOUT)
                .await
                .as_deref(),
            Some("inactive")
        );
        assert_eq!(SCOPE_STATE_TIMEOUT, std::time::Duration::from_secs(5));
    }

    #[test]
    fn the_shadow_lander_scope_is_detached_and_idle_in_the_build_slice_8521() {
        let mut lander = Command::new("/opt/rsi/rsi-rolling-land");
        lander.args(["--repo", "/q/repo", "--gate-only-on", "abc"]);
        let (scoped, unit) = idle_lander_scope_command(&lander);
        let args: Vec<String> = scoped
            .as_std()
            .get_args()
            .take_while(|arg| *arg != "--")
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        for expected in [
            "--scope",
            "--slice=seed-build.slice",
            IDLE_CPU_PROPERTY,
            &format!("--unit={unit}"),
        ] {
            assert!(
                args.iter().any(|arg| arg == expected),
                "{expected}: {args:?}"
            );
        }
        assert!(
            !args.iter().any(|arg| arg == PART_OF_DAEMON),
            "it outlives the daemon so the next daemon can stop it: {args:?}"
        );
        let (real, _) = detached_lander_scope_command(&lander);
        assert!(
            !real.as_std().get_args().any(|arg| arg == IDLE_CPU_PROPERTY),
            "the real gate keeps its ordinary CPU weight"
        );
    }

    #[cfg(target_os = "linux")]
    fn fake_systemd_run(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(rsid_core::process_control::wait_for_no_writers(
            &path,
            rsid_core::process_control::SETTLE_BOUND,
        ));
        path
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_idle_scope_probe_that_hangs_is_unanswered_within_its_bound_8521() {
        let dir = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();
        let hangs = fake_systemd_run(dir.path(), "hangs", "exec sleep 30");
        assert_eq!(
            idle_scope_probe(&hangs, std::time::Duration::from_millis(300)).await,
            None,
            "no answer is never a yes, and is not kept as a no"
        );
        assert!(started.elapsed() < IDLE_SCOPE_PROBE_TIMEOUT);
        let accepts = fake_systemd_run(dir.path(), "accepts", "exit 0");
        assert_eq!(
            idle_scope_probe(&accepts, IDLE_SCOPE_PROBE_TIMEOUT).await,
            Some(true)
        );
        let refuses = fake_systemd_run(dir.path(), "refuses", "exit 1");
        assert_eq!(
            idle_scope_probe(&refuses, IDLE_SCOPE_PROBE_TIMEOUT).await,
            Some(false)
        );
    }

    #[tokio::test]
    async fn the_start_recording_wrapper_leaves_its_marker_before_the_lander_runs_8521() {
        let dir = tempfile::tempdir().unwrap();
        let exit_file = dir.path().join("exit");
        let started = dir.path().join(format!("exit{STARTED_SUFFIX}"));
        let mut lander = Command::new("/bin/sh");
        lander
            .args(["-c", r#"test -e "$1" && exit 3"#, "lander"])
            .arg(&started);
        let status = start_recording_command(&lander, &exit_file)
            .status()
            .await
            .unwrap();
        assert_eq!(
            status.code(),
            Some(3),
            "the marker was there when the lander ran"
        );
        assert_eq!(std::fs::read_to_string(&exit_file).unwrap(), "3");
        assert_eq!(
            START_RECORDING_SCRIPT.strip_suffix(EXIT_RECORDING_SCRIPT),
            Some(r#": > "$0.started"; "#),
            "the marker is all it adds to the real gate's wrapper"
        );
    }

    /// Tests (and the real-daemon fixtures they start) share the user's systemd
    /// manager with the running daemon: they must never write the operator's
    /// real `seed-build.slice`, which an earlier version did from a quota-limited
    /// test unit, throttling the very run that wrote it.
    #[test]
    fn tests_never_write_the_real_build_slice() {
        let report = build_slice::ensure_applied();
        assert!(report.is_unavailable(), "{report:?}");
        assert!(
            report
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("test seam")),
            "{report:?}"
        );
    }

    #[test]
    fn the_lander_runs_in_a_scope_of_the_build_slice_with_its_own_arguments() {
        let mut lander = Command::new("/opt/rsi/rsi-rolling-land");
        lander
            .current_dir("/q/repo")
            .args(["--repo", "/q/repo", "--accepted", "${abc}"])
            .env("CARGO_TARGET_DIR", "/q/target")
            .env_remove("SEED_SESSION_TOKEN");
        let (scoped, unit) = lander_scope_command(&lander);
        let std = scoped.as_std();
        assert_eq!(std.get_program(), "/usr/bin/systemd-run");
        let args: Vec<&OsStr> = std.get_args().collect();
        let before: Vec<String> = args
            .iter()
            .take_while(|arg| **arg != "--")
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        for expected in [
            "--user",
            "--scope",
            "--collect",
            "--slice=seed-build.slice",
            "--property=PartOf=seedd.service",
        ] {
            assert!(
                before.contains(&expected.to_string()),
                "{expected}: {before:?}"
            );
        }
        assert!(unit.starts_with("seed-lander-") && unit.ends_with(".scope"));
        assert!(before.contains(&format!("--unit={unit}")));
        assert_eq!(
            before.iter().any(|arg| arg == "--expand-environment=no"),
            SystemdRunCompat::detect(SYSTEMD_RUN)
                .expand_environment_arg()
                .is_some()
        );
        let after: Vec<&OsStr> = args
            .iter()
            .skip_while(|arg| **arg != "--")
            .skip(1)
            .copied()
            .collect();
        assert_eq!(
            after,
            [
                "/opt/rsi/rsi-rolling-land",
                "--repo",
                "/q/repo",
                "--accepted",
                "${abc}"
            ]
        );
        assert_eq!(std.get_current_dir(), Some(std::path::Path::new("/q/repo")));
        let envs: Vec<(&OsStr, Option<&OsStr>)> = std.get_envs().collect();
        assert!(envs.contains(&(
            OsStr::new("CARGO_TARGET_DIR"),
            Some(OsStr::new("/q/target"))
        )));
        // #3391: the scope starts from the allowlisted environment, so the
        // session token is cleared (not merely removed) and never set.
        assert!(
            envs.iter()
                .all(|(name, value)| *name != "SEED_SESSION_TOKEN" || value.is_none()),
            "{envs:?}"
        );
        assert!(
            envs.iter()
                .all(|(name, value)| crate::lander_env_policy::is_allowed(name) || value.is_none()),
            "{envs:?}"
        );
    }

    #[test]
    fn a_legacy_systemd_scope_carries_no_expand_flag_and_the_argv_stays_whole() {
        let mut lander = std::process::Command::new("/opt/rsi/rsi-rolling-land");
        lander.args(["--accepted", "${abc}", "$$"]);
        let (scoped, _) = scope_std_command_compat(&lander, &[], SystemdRunCompat::LEGACY);
        let args: Vec<String> = scoped
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(
            !args
                .iter()
                .any(|arg| arg.starts_with("--expand-environment"))
        );
        let tail: Vec<&str> = args
            .iter()
            .rev()
            .take(3)
            .rev()
            .map(String::as_str)
            .collect();
        assert_eq!(tail, ["--accepted", "${abc}", "$$"]);
    }

    // #9517: a lander or compile-probe scope is part of the seed daemon's unit
    // and carries the seed's unit name; the old harness owns neither.
    #[test]
    fn a_scope_is_part_of_the_seed_daemon_and_named_as_the_seed_names_units() {
        use rsi_common::identity::{self, old_harness};
        assert_eq!(
            PART_OF_DAEMON,
            format!("--property=PartOf={}", identity::DAEMON_UNIT)
        );
        assert!(!old_harness::owns_unit(identity::DAEMON_UNIT));
        assert!(old_harness::owns_unit(old_harness::DAEMON_UNIT));
        let (command, unit) = scope_std_command(&std::process::Command::new("true"));
        assert!(unit.starts_with(identity::LANDER_UNIT_PREFIX), "{unit}");
        assert!(!old_harness::owns_unit(&unit), "{unit}");
        for arg in command.get_args().filter_map(|arg| arg.to_str()) {
            let value = arg.rsplit('=').next().unwrap_or(arg);
            assert!(!old_harness::owns_unit(value), "{arg}");
        }
    }
}
