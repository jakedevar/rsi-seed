//! Read-only git state of one sandbox worktree (#6615).
//!
//! At most six bounded git calls, each through [`command`]: the store's
//! advisory builder (no replace objects or grafts; the commit-graph stays on,
//! #7380, since this is polled for every live sandbox every 10 s) with
//! `GIT_OPTIONAL_LOCKS=0`
//! and `core.fsmonitor=false` on the status call, so a probe never writes to
//! the repository or starts a monitor. No network: "pushed" reads the local
//! remote-tracking ref of the sandbox branch, "landed" reads the local
//! `origin/rolling` tracking ref. The probe takes no repository lock; it is a
//! display value, never an input to cleanup or settlement decisions.

use super::{advisory_git_command, capture_bounded, without_daemon_untracked_stamp};
use crate::error::{DaemonError, Result};
use rsi_common::session_git_state::{SANDBOX_GIT_STATE_PATH_CAP, SandboxGitStateV1};
use std::path::Path;
use std::process::Command;

const TARGET_TRACKING_REF: &str = "refs/remotes/origin/rolling";

/// Observe `root`, a sandbox worktree on `branch` (e.g. `rsi/<uuid>`).
///
/// # Errors
/// `root` is missing or not a git worktree, `origin/rolling` has never been
/// fetched, or a git call fails or overruns its bounds.
pub fn observe_sandbox_git_state(root: &Path, branch: Option<&str>) -> Result<SandboxGitStateV1> {
    if !root.is_dir() {
        return Err(DaemonError::Process("sandbox root is missing".into()));
    }
    let head = run_git_text(
        root,
        &["rev-parse", "--verify", "-q", "HEAD^{commit}"],
        "resolve sandbox head",
    )?
    .trim()
    .to_ascii_lowercase();
    let target = format!("{TARGET_TRACKING_REF}^{{commit}}");
    if !ref_resolves(root, &target)? {
        return Err(DaemonError::Process(
            "origin/rolling has not been fetched".into(),
        ));
    }
    let counts = run_git_text(
        root,
        &[
            "rev-list",
            "--left-right",
            "--count",
            &format!("{TARGET_TRACKING_REF}...HEAD"),
        ],
        "count sandbox commits against origin/rolling",
    )?;
    let (behind, ahead) = parse_left_right_counts(&counts)?;
    let landed = ahead == 0;

    let unpushed_commits = if landed {
        0
    } else {
        let remote = branch
            .filter(|name| !name.is_empty() && !name.starts_with('-'))
            .map(|name| format!("refs/remotes/origin/{name}"));
        match remote {
            Some(remote) if ref_resolves(root, &format!("{remote}^{{commit}}"))? => {
                let count = run_git_text(
                    root,
                    &["rev-list", "--count", &format!("{remote}..HEAD")],
                    "count unpushed sandbox commits",
                )?;
                parse_count(&count)?
            }
            _ => ahead,
        }
    };

    let status = run_git_raw(
        root,
        &[
            "-c",
            "core.fsmonitor=false",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=normal",
            "--ignore-submodules=dirty",
        ],
        "inspect sandbox uncommitted paths",
    )?;
    if !status.status.success() {
        return Err(DaemonError::Process(
            "Git inspect sandbox status failed".into(),
        ));
    }
    let status = without_daemon_untracked_stamp(root, status.stdout);
    Ok(SandboxGitStateV1 {
        head,
        ahead,
        behind,
        uncommitted_paths: count_status_paths(&status),
        unpushed_commits,
        landed,
    })
}

/// The one builder of every call here: a display value, so the advisory
/// builder, never the ancestry-proof one (#7380).
fn command() -> Command {
    let mut command = advisory_git_command();
    command.env("GIT_OPTIONAL_LOCKS", "0");
    command
}

fn run_git_raw(cwd: &Path, args: &[&str], label: &str) -> Result<std::process::Output> {
    let mut command = command();
    command.args(args).current_dir(cwd);
    capture_bounded(command, label)
}

fn run_git_text(cwd: &Path, args: &[&str], label: &str) -> Result<String> {
    let output = run_git_raw(cwd, args, label)?;
    if !output.status.success() {
        return Err(DaemonError::Process(format!("Git {label} failed")));
    }
    rsid_config::sandbox_source::decode_git_text(&output.stdout, label)
}

fn ref_resolves(root: &Path, name: &str) -> Result<bool> {
    let output = run_git_raw(
        root,
        &["rev-parse", "--verify", "-q", name],
        "resolve sandbox tracking ref",
    )?;
    Ok(output.status.success())
}

fn parse_count(text: &str) -> Result<u32> {
    text.trim()
        .parse::<u32>()
        .map_err(|_| DaemonError::Process("Git returned a malformed commit count".into()))
}

fn parse_left_right_counts(text: &str) -> Result<(u32, u32)> {
    let mut fields = text.split_whitespace();
    match (fields.next(), fields.next(), fields.next()) {
        (Some(left), Some(right), None) => Ok((parse_count(left)?, parse_count(right)?)),
        _ => Err(DaemonError::Process(
            "Git returned a malformed left-right count".into(),
        )),
    }
}

/// Paths in `git status --porcelain=v1 -z` output. A rename or copy record
/// (`R`/`C` in either status column) is followed by its source path, which is
/// not a second changed path.
fn count_status_paths(status: &[u8]) -> u32 {
    let mut records = status.split(|byte| *byte == 0).filter(|r| !r.is_empty());
    let mut count: u32 = 0;
    while let Some(record) = records.next() {
        count = count.saturating_add(1);
        let renamed = matches!(record.first(), Some(b'R' | b'C'))
            || matches!(record.get(1), Some(b'R' | b'C'));
        if renamed {
            records.next();
        }
        if count >= SANDBOX_GIT_STATE_PATH_CAP {
            return SANDBOX_GIT_STATE_PATH_CAP;
        }
    }
    count
}

#[cfg(test)]
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// A repo with a local `origin/rolling` tracking ref at its first commit
    /// and a worktree on `rsi/test` at that commit.
    fn fixture() -> (tempfile::TempDir, std::path::PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "rolling"]);
        std::fs::write(repo.join("a.txt"), "a").unwrap();
        git(&repo, &["add", "a.txt"]);
        git(&repo, &["commit", "-q", "-m", "base"]);
        git(&repo, &["update-ref", TARGET_TRACKING_REF, "HEAD"]);
        let root = temp.path().join("sandbox");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "seed/test",
                root.to_str().unwrap(),
                "HEAD",
            ],
        );
        (temp, root)
    }

    /// The git-state badge is a display value polled every 10 s: it uses the
    /// advisory builder (commit-graph on), while the store's decision builder
    /// stays ancestry-hardened (#7380).
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn git_state_uses_the_advisory_builder_and_proofs_stay_hardened_7380() {
        use rsid_core::sandbox_git::is_ancestry_hardened;
        let advisory = command();
        assert!(!is_ancestry_hardened(&advisory));
        assert!(advisory.get_envs().any(|(key, value)| {
            key == "GIT_NO_REPLACE_OBJECTS" && value == Some(std::ffi::OsStr::new("1"))
        }));
        assert!(is_ancestry_hardened(&super::super::git_command()));
        assert!(is_ancestry_hardened(&crate::sandbox::custody::git_command(
            Path::new("/")
        )));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn fresh_checkout_is_landed_and_clean() {
        let (_temp, root) = fixture();
        let state = observe_sandbox_git_state(&root, Some("seed/test")).unwrap();
        assert_eq!(
            (
                state.ahead,
                state.behind,
                state.uncommitted_paths,
                state.unpushed_commits,
                state.landed
            ),
            (0, 0, 0, 0, true)
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn commit_and_dirty_file_show_ahead_unpushed_and_uncommitted() {
        let (_temp, root) = fixture();
        std::fs::write(root.join("b.txt"), "b").unwrap();
        git(&root, &["add", "b.txt"]);
        git(&root, &["commit", "-q", "-m", "work"]);
        std::fs::write(root.join("a.txt"), "changed").unwrap();
        std::fs::write(root.join("c.txt"), "untracked").unwrap();
        let state = observe_sandbox_git_state(&root, Some("seed/test")).unwrap();
        assert_eq!(
            (
                state.ahead,
                state.uncommitted_paths,
                state.unpushed_commits,
                state.landed
            ),
            (1, 2, 1, false)
        );
        assert!(state.at_risk());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn pushed_branch_ref_clears_unpushed_and_landing_clears_ahead() {
        let (_temp, root) = fixture();
        std::fs::write(root.join("b.txt"), "b").unwrap();
        git(&root, &["add", "b.txt"]);
        git(&root, &["commit", "-q", "-m", "work"]);
        let tracking = format!(
            "refs/remotes/origin/{}/test",
            rsi_common::identity::BRANCH_PREFIX
        );
        git(&root, &["update-ref", &tracking, "HEAD"]);
        let pushed = observe_sandbox_git_state(&root, Some("seed/test")).unwrap();
        assert_eq!(
            (pushed.ahead, pushed.unpushed_commits, pushed.landed),
            (1, 0, false)
        );
        assert!(!pushed.at_risk());
        git(&root, &["update-ref", TARGET_TRACKING_REF, "HEAD"]);
        let landed = observe_sandbox_git_state(&root, Some("seed/test")).unwrap();
        assert_eq!((landed.ahead, landed.landed), (0, true));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn rolling_ahead_of_the_sandbox_counts_behind() {
        let (_temp, root) = fixture();
        let repo = root.parent().unwrap().join("repo");
        std::fs::write(repo.join("z.txt"), "z").unwrap();
        git(&repo, &["add", "z.txt"]);
        git(&repo, &["commit", "-q", "-m", "next"]);
        git(&repo, &["update-ref", TARGET_TRACKING_REF, "HEAD"]);
        let state = observe_sandbox_git_state(&root, Some("seed/test")).unwrap();
        assert_eq!((state.behind, state.ahead, state.landed), (1, 0, true));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn missing_root_and_unfetched_target_are_typed_errors() {
        let (temp, root) = fixture();
        assert!(observe_sandbox_git_state(&temp.path().join("gone"), None).is_err());
        git(&root, &["update-ref", "-d", TARGET_TRACKING_REF]);
        let error = observe_sandbox_git_state(&root, None)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("origin/rolling has not been fetched"),
            "{error}"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn status_counting_treats_a_rename_as_one_path() {
        assert_eq!(count_status_paths(b"R  new\0old\0?? x\0 M y\0"), 3);
        assert_eq!(count_status_paths(b""), 0);
    }
}
