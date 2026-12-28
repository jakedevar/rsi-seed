//! Read raw Git objects through Seed's read-only Git domain. No worktree,
//! checkout filters, index, repository config or Git directory enter a job.
use super::{Daemon, DaemonError, GoalCheck, POLICY, Result, invalid_tree_refusal, refusal};
use crate::daemon_git::{self, Domain};
use crate::sandbox::fence_floor::{RuntimeSandboxStatus, fence_floor};
use rsi_common::goal_tree::{
    ERR_GOAL_TREE_NOT_FOUND, GoalTree, MachineCheck, MachineCheckResult, MachineCheckRun,
    parse_and_validate_goal_tree,
};
use rsi_common::session_token_redaction::redact_session_tokens_exhaustive;
use rsi_common::worker_fs_isolation::{REASON_UNSUPPORTED, WorkerFsIsolationMode};
use rsi_worker_fence::landlock::{LandlockFence, PathRule, WriteRights};
use rsid_core::process_control::{
    CaptureLimits, OverflowBehavior, ProcessContainment, capture_bounded_with_stdin,
};
use rsid_store::sandbox::git_worktree;
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};
use tempfile::TempDir;

fn invalid(detail: impl Into<String>) -> DaemonError {
    invalid_tree_refusal(vec![detail.into()])
}

async fn git(
    daemon: &Daemon,
    dir: &Path,
    args: &[&str],
    input: Option<Vec<u8>>,
    limit: usize,
) -> Result<Vec<u8>> {
    let domain = Domain::for_repository(dir).map_err(|e| DaemonError::Process(e.to_string()))?;
    let mut command = daemon_git::sync_scope(domain, git_worktree::git_command);
    command
        .current_dir(dir)
        .args([
            "--no-optional-locks",
            "--no-replace-objects",
            "-c",
            "core.fsmonitor=false",
        ])
        .args(args);
    let limits = CaptureLimits::new(
        limit,
        POLICY.tail_bytes,
        Duration::from_secs(POLICY.git_seconds),
        OverflowBehavior::Error,
        ProcessContainment::GroupNoEscape,
    );
    let output = capture_bounded_with_stdin(command.into(), limits, &daemon.shutdown, input)
        .await
        .map_err(|e| DaemonError::Process(format!("goal tree Git {}: {e}", args[0])))?;
    if !output.status.success() {
        return Err(DaemonError::Process(format!(
            "goal tree Git {} failed: {}",
            args[0], output.status
        )));
    }
    Ok(output.stdout)
}

pub(super) async fn head(daemon: &Daemon, dir: &Path) -> Result<String> {
    daemon_git::require().map_err(|e| DaemonError::Process(e.to_string()))?;
    let bytes = git(
        daemon,
        dir,
        &["rev-parse", "--verify", "HEAD^{commit}"],
        None,
        POLICY.tail_bytes,
    )
    .await?;
    let id = String::from_utf8_lossy(&bytes);
    let id = id.trim();
    if !object_id(id) {
        return Err(invalid("cannot resolve project HEAD"));
    }
    Ok(id.to_owned())
}

pub(super) fn object_id(id: &str) -> bool {
    matches!(id.len(), 40 | 64) && id.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(super) async fn read_tree(daemon: &Daemon, dir: &Path) -> Result<(String, GoalTree)> {
    let commit = head(daemon, dir).await?;
    let tree = read_tree_at(daemon, dir, &commit).await?;
    Ok((commit, tree))
}

pub(super) async fn read_tree_at(daemon: &Daemon, dir: &Path, commit: &str) -> Result<GoalTree> {
    let path = &POLICY.tree_path;
    let listing = git(
        daemon,
        dir,
        &["ls-tree", "-z", "--full-tree", commit, "--", path],
        None,
        POLICY.tail_bytes,
    )
    .await?;
    if listing.is_empty() {
        return Err(refusal(
            ERR_GOAL_TREE_NOT_FOUND,
            format!("{path} not found at {commit}"),
        ));
    }
    if !listing.starts_with(b"100644 blob ") && !listing.starts_with(b"100755 blob ") {
        return Err(invalid(format!("{path} must be a regular file")));
    }
    let bytes = git(
        daemon,
        dir,
        &["cat-file", "blob", &format!("{commit}:{path}")],
        None,
        POLICY.max_tree_bytes,
    )
    .await?;
    let raw = std::str::from_utf8(&bytes).map_err(|_| invalid(format!("{path} must be UTF-8")))?;
    let tree =
        parse_and_validate_goal_tree(raw).map_err(|err| invalid_tree_refusal(err.problems))?;
    Ok(tree)
}

fn private_dir() -> Result<TempDir> {
    let parent = fs::canonicalize(&POLICY.scratch_parent)?;
    Ok(tempfile::Builder::new()
        .prefix("seed-goal-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)?)
}

struct Entry {
    id: String,
    path: PathBuf,
    executable: bool,
}

pub(super) async fn snapshot(
    daemon: &Daemon,
    dir: &Path,
    commit: &str,
    tree: &GoalTree,
) -> Result<TempDir> {
    require_fence(daemon)?;
    let files = git(
        daemon,
        dir,
        &["ls-tree", "-rz", "--full-tree", commit],
        None,
        POLICY.max_source_bytes,
    )
    .await?;
    let mut entries = Vec::new();
    let mut input = Vec::new();
    let mut programs = HashMap::new();
    for leaf in tree.leaves() {
        for check in &leaf.checks {
            if let GoalCheck::Machine(machine) = check {
                let MachineCheckRun::Command { program, .. } = &machine.run;
                programs.insert(program.as_str(), &leaf.id);
            }
        }
    }
    for row in files.split(|b| *b == 0).filter(|row| !row.is_empty()) {
        let (meta, path) = std::str::from_utf8(row)
            .ok()
            .and_then(|s| s.split_once('\t'))
            .ok_or_else(|| invalid("expected UTF-8 repository paths"))?;
        let (mode, id) = meta
            .split_once(" blob ")
            .ok_or_else(|| invalid(format!("unsupported repository entry {path}")))?;
        let executable = mode == "100755";
        if let Some(label) = programs.remove(path)
            && !executable
        {
            return Err(invalid(format!(
                "{label}: {path} must be a regular executable"
            )));
        }
        let path = Path::new(path);
        if !matches!(mode, "100755" | "100644")
            || !object_id(id)
            || !path.components().all(|c| matches!(c, Component::Normal(_)))
        {
            return Err(invalid(format!(
                "unsupported repository entry {}",
                path.display()
            )));
        }
        if entries.len() >= POLICY.max_files {
            return Err(invalid("too many files for goal check snapshot"));
        }
        writeln!(&mut input, "{id}")?;
        entries.push(Entry {
            id: id.into(),
            path: path.into(),
            executable,
        });
    }
    if let Some((path, label)) = programs.into_iter().next() {
        return Err(invalid(format!(
            "{label}: missing committed executable {path}"
        )));
    }
    let blobs = git(
        daemon,
        dir,
        &["cat-file", "--batch"],
        Some(input),
        POLICY.max_source_bytes,
    )
    .await?;
    tokio::task::spawn_blocking(move || materialize(entries, &blobs))
        .await
        .map_err(|e| DaemonError::Process(e.to_string()))?
}

fn materialize(entries: Vec<Entry>, mut blobs: &[u8]) -> Result<TempDir> {
    let root = private_dir()?;
    let malformed = || invalid("incomplete goal check snapshot");
    for entry in entries {
        let newline = blobs
            .iter()
            .position(|b| *b == b'\n')
            .ok_or_else(malformed)?;
        let size: usize = std::str::from_utf8(&blobs[..newline])
            .ok()
            .and_then(|line| line.strip_prefix(&format!("{} blob ", entry.id)))
            .and_then(|n| n.parse().ok())
            .ok_or_else(malformed)?;
        let data = &blobs[newline + 1..];
        if data.get(size) != Some(&b'\n') {
            return Err(malformed());
        }
        let path = root.path().join(entry.path);
        fs::create_dir_all(path.parent().ok_or_else(malformed)?)?;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(if entry.executable { 0o500 } else { 0o400 })
            .open(path)?
            .write_all(&data[..size])?;
        blobs = &data[size + 1..];
    }
    if !blobs.is_empty() {
        return Err(malformed());
    }
    Ok(root)
}

fn require_fence(daemon: &Daemon) -> Result<()> {
    let status = rsid_providers::worker_isolation::status();
    if status.mode != WorkerFsIsolationMode::Enforce
        || daemon.runtime.worker_fs_isolation() != WorkerFsIsolationMode::Enforce
    {
        return Err(refusal(
            REASON_UNSUPPORTED,
            "goal checks require worker_fs_isolation=enforce",
        ));
    }
    fence_floor(RuntimeSandboxStatus::from_worker_status(&status))
}

fn job_fence(source: &Path, scratch: &Path) -> Result<LandlockFence> {
    let mut rules: Vec<_> = POLICY
        .system_dirs
        .iter()
        .map(|dir| PathRule {
            path: dir.clone(),
            read: true,
            execute: true,
            write: WriteRights::None,
            system: true,
        })
        .collect();
    rules.extend([
        PathRule {
            path: source.into(),
            read: true,
            execute: true,
            write: WriteRights::None,
            system: false,
        },
        PathRule {
            path: scratch.into(),
            read: true,
            execute: false,
            write: WriteRights::PlainFiles,
            system: false,
        },
        PathRule {
            path: "/dev/null".into(),
            read: true,
            execute: false,
            write: WriteRights::All,
            system: true,
        },
    ]);
    #[cfg(target_os = "macos")]
    let fence = LandlockFence::from_rules_forking(&rules);
    #[cfg(not(target_os = "macos"))]
    let fence = LandlockFence::from_rules(&rules);
    fence.map_err(|err| refusal(REASON_UNSUPPORTED, err.to_string()))
}

/// #9791: ends what the check started, however its run ends: exit, timeout,
/// daemon stop or a dropped request.
#[cfg(target_os = "macos")]
struct Reap<'a>(&'a Path);

#[cfg(target_os = "macos")]
impl Drop for Reap<'_> {
    fn drop(&mut self) {
        if !rsi_worker_fence::seatbelt::kill_confined_to(self.0) {
            tracing::error!("a goal check may have left processes running");
        }
    }
}

pub(super) async fn run(
    daemon: &Daemon,
    source: &Path,
    commit: &str,
    machine: &MachineCheck,
) -> Result<MachineCheckResult> {
    let MachineCheckRun::Command { program, args } = &machine.run;
    let scratch = private_dir()?;
    #[cfg(target_os = "macos")]
    let _reap = Reap(source);
    let path = source.join(program);
    let fence = job_fence(source, scratch.path())?;
    #[cfg(target_os = "macos")]
    let mut cmd = fence.tokio_command(&path);
    #[cfg(not(target_os = "macos"))]
    let mut cmd = {
        let mut cmd = tokio::process::Command::new(&path);
        fence.confine_tokio(&mut cmd);
        cmd
    };
    cmd.current_dir(source)
        .args(args)
        .env_clear()
        .env(
            "PATH",
            std::env::join_paths(&POLICY.system_dirs).map_err(|e| invalid(e.to_string()))?,
        )
        .env("HOME", scratch.path())
        .env("TMPDIR", scratch.path())
        .env("LANG", "C");
    let limits = CaptureLimits::new(
        POLICY.tail_bytes,
        POLICY.tail_bytes,
        Duration::from_secs(machine.effective_timeout_seconds()),
        OverflowBehavior::RetainTail,
        ProcessContainment::GroupNoEscape,
    );
    let started = Instant::now();
    let ran_at = chrono::Utc::now();
    let gate = daemon.sandboxes.hold_spawns().await;
    require_fence(daemon)?;
    let output = rsid_core::process_control::capture_bounded_with_spawn(
        cmd,
        limits,
        &daemon.shutdown,
        move |mut cmd| {
            let child = cmd.spawn();
            drop(gate);
            Ok(child?)
        },
    )
    .await;
    let (passed, timed_out, exit_code, tail) = match output {
        Ok(out) => {
            let bytes = [out.stdout, out.stderr].concat();
            let tail =
                String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(POLICY.tail_bytes)..]);
            (
                !out.timed_out && out.status.success(),
                out.timed_out,
                out.status.code(),
                redact_session_tokens_exhaustive(&tail).into_owned(),
            )
        }
        Err(rsid_core::process_control::CaptureError::Cancelled) => {
            return Err(DaemonError::Process("daemon stopping".into()));
        }
        Err(err) => (false, false, None, err.to_string()),
    };
    Ok(MachineCheckResult {
        name: machine.name.clone(),
        passed,
        timed_out,
        exit_code,
        ran_at,
        commit: commit.into(),
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        output_tail: tail,
    })
}
