//! Guard runner: executes a caller-supplied verification spec on a candidate.
//!
//! The spec is data. Which commands constitute "green" is policy owned by a
//! later slice; this runner only guarantees ordered, bounded, fail-closed
//! execution with the whole process group reaped on timeout.

use rsid_core::process_control::{
    CaptureError, CaptureLimits, OverflowBehavior, ProcessContainment, capture_bounded,
};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

/// Bytes retained per stream before the report tail is cut from them.
const CAPTURE_BYTES: usize = 8 * 1024 * 1024;
/// Daemon authority and inherited repository overrides never reach a guard.
const SCRUBBED_ENV_PREFIX: &str = "SEED_";
const SCRUBBED_ENV: [&str; 5] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardCommand {
    pub program: String,
    /// Passed verbatim as argv; never interpreted by a shell.
    pub args: Vec<String>,
    pub timeout: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardSpec {
    /// Executed in order; the first failure stops the run.
    pub commands: Vec<GuardCommand>,
    pub env: BTreeMap<String, String>,
    /// Bytes of each stream's tail kept in the report.
    pub output_tail_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardStatus {
    Passed,
    /// Non-zero exit. `code` is `None` when a signal ended the process.
    Failed {
        code: Option<i32>,
    },
    TimedOut,
    /// The command could not be started or supervised.
    Unavailable {
        detail: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardCommandReport {
    pub program: String,
    pub args: Vec<String>,
    pub status: GuardStatus,
    pub stdout_tail: String,
    pub stderr_tail: String,
    /// True when either stream exceeded the capture bound before its tail.
    pub output_truncated: bool,
    pub duration: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardReport {
    /// True only when the spec is non-empty and every command passed.
    pub passed: bool,
    /// Reports for the commands that actually ran, in order.
    pub commands: Vec<GuardCommandReport>,
}

/// Run `spec` inside `worktree`. An empty spec fails: a guard that verifies
/// nothing must never read as green.
pub async fn run_guard(worktree: &Path, spec: &GuardSpec) -> GuardReport {
    run_guard_in(worktree, spec, None, None).await
}

/// [`run_guard`] over an explicit base environment instead of the process
/// environment (#192): each command starts from `base` alone, with the same
/// variables withheld ([`scrubbed`] and every credential name) and
/// `spec.env` on top. With `base` equal to the process environment the child
/// environment is the one [`run_guard`] gives.
pub async fn run_guard_with_env(
    worktree: &Path,
    spec: &GuardSpec,
    base: &BTreeMap<OsString, OsString>,
) -> GuardReport {
    run_guard_in(worktree, spec, Some(base), None).await
}

// #7707: a requested stop sends the guard TERM and kills its group only after `grace`.
#[derive(Clone, Debug)]
pub struct GuardStop {
    requested: CancellationToken,
    grace: Duration,
}

impl GuardStop {
    pub fn new(grace: Duration) -> Self {
        Self {
            requested: CancellationToken::new(),
            grace,
        }
    }

    pub fn request(&self) {
        self.requested.cancel();
    }
}

pub async fn run_guard_stoppable(
    worktree: &Path,
    spec: &GuardSpec,
    base: &BTreeMap<OsString, OsString>,
    stop: Option<&GuardStop>,
) -> GuardReport {
    run_guard_in(worktree, spec, Some(base), stop).await
}

async fn run_guard_in(
    worktree: &Path,
    spec: &GuardSpec,
    base: Option<&BTreeMap<OsString, OsString>>,
    stop: Option<&GuardStop>,
) -> GuardReport {
    let mut commands = Vec::with_capacity(spec.commands.len());
    for command in &spec.commands {
        let report = run_command(worktree, spec, command, base, stop).await;
        let passed = report.status == GuardStatus::Passed;
        commands.push(report);
        if !passed {
            break;
        }
    }
    let passed = !spec.commands.is_empty()
        && commands.len() == spec.commands.len()
        && commands
            .iter()
            .all(|report| report.status == GuardStatus::Passed);
    GuardReport { passed, commands }
}

async fn run_command(
    worktree: &Path,
    spec: &GuardSpec,
    guard: &GuardCommand,
    base: Option<&BTreeMap<OsString, OsString>>,
    stop: Option<&GuardStop>,
) -> GuardCommandReport {
    let mut command = Command::new(&guard.program);
    command.args(&guard.args).current_dir(worktree);
    if let Some(base) = base {
        // Credential names are left out here, not removed below: the scrub
        // keeps a value the command sets explicitly, and these are inherited.
        command.env_clear();
        for (key, value) in base {
            let withheld = key.to_str().is_some_and(|key| {
                scrubbed(key)
                    || crate::vault::slots::scrubbed_env_var_names().any(|name| name == key)
            });
            if !withheld {
                command.env(key, value);
            }
        }
    } else {
        for key in rsi_common::identity::env_names() {
            if key.to_str().is_some_and(scrubbed) {
                command.env_remove(&key);
            }
        }
    }
    // #694 K1: guarded suites run worktree-authored code; no provider key.
    crate::vault::scrub_credential_env(&mut command);
    command.envs(&spec.env);

    let mut limits = CaptureLimits::new(
        CAPTURE_BYTES,
        CAPTURE_BYTES,
        guard.timeout,
        OverflowBehavior::RetainTail,
        // The guarded suite manages process groups itself, so descendants must
        // stay free to call `setpgid`; the group kill still reaps the tree.
        ProcessContainment::Group,
    );
    limits.term_grace = stop.map(|stop| stop.grace);
    let cancel = stop.map_or_else(CancellationToken::new, |stop| stop.requested.clone());
    let started = Instant::now();
    let captured = capture_bounded(command, limits, &cancel).await;
    let duration = started.elapsed();

    let (status, stdout, stderr, output_truncated) = match captured {
        Ok(output) => {
            let status = if output.timed_out {
                GuardStatus::TimedOut
            } else if output.status.success() {
                GuardStatus::Passed
            } else {
                GuardStatus::Failed {
                    code: output.status.code(),
                }
            };
            let truncated = output.stdout_truncated || output.stderr_truncated;
            (status, output.stdout, output.stderr, truncated)
        }
        // Unreachable for RetainTail (timeout returns Ok), but retained for
        // safety if the overflow mode is ever changed.
        Err(CaptureError::ExecutionTimedOut) => {
            (GuardStatus::TimedOut, Vec::new(), Vec::new(), false)
        }
        Err(error) => (
            GuardStatus::Unavailable {
                detail: error.to_string(),
            },
            Vec::new(),
            Vec::new(),
            false,
        ),
    };
    GuardCommandReport {
        program: guard.program.clone(),
        args: guard.args.clone(),
        status,
        stdout_tail: tail(&stdout, spec.output_tail_bytes),
        stderr_tail: tail(&stderr, spec.output_tail_bytes),
        output_truncated,
        duration,
    }
}

/// Whether an inherited environment variable is withheld from guard commands:
/// the daemon's own, the old harness's (#9517) and the repository overrides.
pub fn scrubbed(key: &str) -> bool {
    key.starts_with(SCRUBBED_ENV_PREFIX)
        || rsi_common::identity::old_harness::is_env_name(std::ffi::OsStr::new(key))
        || SCRUBBED_ENV.contains(&key)
}

fn tail(bytes: &[u8], limit: usize) -> String {
    let start = bytes.len().saturating_sub(limit);
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn shell(script: &str) -> GuardSpec {
        GuardSpec {
            commands: vec![GuardCommand {
                program: "sh".into(),
                args: vec!["-c".into(), script.into()],
                timeout: Duration::from_secs(60),
            }],
            env: BTreeMap::new(),
            output_tail_bytes: 1024,
        }
    }

    #[tokio::test]
    async fn a_requested_stop_lets_the_guard_clean_up_before_it_ends_7707() {
        let dir = tempfile::tempdir().unwrap();
        let spec =
            shell("trap 'echo > stopped; exit 0' TERM; echo > ready; while :; do sleep 0.05; done");
        let base = rsi_common::identity::env_for_child().into_iter().collect();
        let stop = GuardStop::new(Duration::from_secs(30));
        let request = async {
            let waiting = Instant::now();
            while !dir.path().join("ready").exists() {
                assert!(waiting.elapsed() < Duration::from_secs(20), "never started");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            stop.request();
        };
        let (report, ()) = tokio::join!(
            run_guard_stoppable(dir.path(), &spec, &base, Some(&stop)),
            request
        );
        assert!(dir.path().join("stopped").exists());
        assert!(!report.passed);
        assert!(report.commands[0].duration < Duration::from_secs(20));
    }

    #[tokio::test]
    async fn an_unrequested_stop_leaves_the_guard_verdict_alone_7707() {
        let dir = tempfile::tempdir().unwrap();
        let base = rsi_common::identity::env_for_child().into_iter().collect();
        let stop = GuardStop::new(Duration::from_secs(30));
        let report =
            run_guard_stoppable(dir.path(), &shell("printf out"), &base, Some(&stop)).await;
        assert!(report.passed);
        assert_eq!(report.commands[0].stdout_tail, "out");
    }
}

#[cfg(test)]
mod old_harness_env_tests {
    // #9517: a guard child gets neither the seed's own variables nor the old harness's.
    #[test]
    fn a_variable_of_the_old_harness_is_scrubbed_like_the_seeds_own() {
        for prefix in rsi_common::identity::old_harness::ENV_PREFIXES {
            let name = format!("{prefix}SOCKET");
            assert!(super::scrubbed(&name), "{name}");
        }
        assert!(super::scrubbed("SEED_SESSION_TOKEN"));
        assert!(super::scrubbed("GIT_DIR"));
        assert!(!super::scrubbed("PATH"));
    }
}
