//! #7792, #7793, #7794: deletion-safety git reads of one sandbox root, bound to its custody hub; any error retains.

use super::{
    DirectRefObservation, WorktreeGit, WorktreeObservation, capture_command_bounded_for,
    decode_git_text, git_command, is_ancestor_locked, observe_direct_ref_locked,
    observe_worktree_inner_at, origin_pin, pinned_remote::PinnedRemote, prove_admin_identity,
    repository_identity_path, run_git_raw, valid_object_id,
};
use crate::error::{DaemonError, Result};
use rsid_core::sandbox_git::{self, SandboxLayout};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Mutex;
use std::time::Duration;

pub const QUEUE_TRACKING_REF: &str = "refs/remotes/origin/rolling";

pub const PUBLISHED_ROLLING_REF: &str = "refs/heads/rolling";

const ROLLING_WITNESS_TIMEOUT: Duration = Duration::from_secs(20);

const NO_CONFIG_FILE: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

const PINNED_GIT_TIMEOUT: Duration = Duration::from_secs(30);

const CLEARED_GIT_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
];

const PINNED_CONFIG_ARGS: &[&str] = &[
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.untrackedCache=false",
    "-c",
    "core.ignoreStat=false",
    "-c",
    "core.checkStat=default",
    "-c",
    "core.trustctime=true",
];

const UNFINISHED_OPERATION_MARKERS: &[&str] = &[
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "BISECT_LOG",
    "rebase-merge",
    "rebase-apply",
];

#[cfg(any(test, feature = "test-seam"))]
thread_local! {
    static TIMEOUT_FOR_TEST: std::cell::Cell<Option<Duration>> = const { std::cell::Cell::new(None) };
}

#[cfg(any(test, feature = "test-seam"))]
pub fn with_pinned_git_timeout_for_test<T>(timeout: Duration, f: impl FnOnce() -> T) -> T {
    let previous = TIMEOUT_FOR_TEST.with(|cell| cell.replace(Some(timeout)));
    let result = f();
    TIMEOUT_FOR_TEST.with(|cell| cell.set(previous));
    result
}

fn pinned_git_timeout() -> Duration {
    #[cfg(any(test, feature = "test-seam"))]
    if let Some(timeout) = TIMEOUT_FOR_TEST.with(std::cell::Cell::get) {
        return timeout;
    }
    PINNED_GIT_TIMEOUT
}

fn hub_is_a_sandbox(hub: &Path) -> bool {
    sandbox_git::root_id(hub).is_some() || sandbox_git::is_private_sandbox_common(&hub.join(".git"))
}

fn refused(why: &str) -> DaemonError {
    DaemonError::Process(format!("pinned sandbox read refused: {why}"))
}

#[derive(Debug, Clone)]
pub struct PinnedSandbox {
    root: PathBuf,
    git_dir: PathBuf,
    layout: SandboxLayout,
    timeout: Duration,
}

impl PinnedSandbox {
    /// # Errors
    /// The root is not provably the custody root of `hub`, read through an unredirected git directory.
    pub fn prove(hub: &Path, root: &Path) -> Result<Self> {
        if !root.is_absolute() || sandbox_git::root_id(root).is_none() {
            return Err(refused("the root is not an absolute UUID-named sandbox"));
        }
        if std::fs::symlink_metadata(root)
            .map_err(|error| refused(&format!("the root is unavailable: {error}")))?
            .file_type()
            .is_symlink()
        {
            return Err(refused("the root is a symlink"));
        }
        let given = root;
        let root = std::fs::canonicalize(given)
            .map_err(|error| refused(&format!("the root is unavailable: {error}")))?;
        if hub_is_a_sandbox(hub) {
            return Err(refused("the custody hub is itself a sandbox"));
        }
        let hub_common = repository_identity_path(hub)?;
        let (layout, git_dir) = match sandbox_git::layout_of(&root) {
            Some(SandboxLayout::Private) => {
                let git_dir = root.join(".git");
                if let Some(name) = sandbox_git::git_dir_redirect(&git_dir) {
                    return Err(refused(&format!(
                        "the private git directory holds `{name}`"
                    )));
                }
                if !sandbox_git::alternates_name_origin(&root, &hub_common.join("objects")) {
                    return Err(refused(
                        "the private sandbox does not read the custody hub's object store",
                    ));
                }
                (SandboxLayout::Private, git_dir)
            }
            Some(SandboxLayout::Linked) => {
                let identity = prove_admin_identity(hub, given, &[given, root.as_path()])?;
                (SandboxLayout::Linked, identity.admin_directory)
            }
            None => return Err(refused("the root's .git is neither a directory nor a file")),
        };
        let git_dir = std::fs::canonicalize(&git_dir)
            .map_err(|error| refused(&format!("the git directory is unavailable: {error}")))?;
        for name in ["HEAD", "index", "packed-refs", "refs", "config"] {
            if std::fs::symlink_metadata(git_dir.join(name))
                .is_ok_and(|meta| meta.file_type().is_symlink())
            {
                return Err(refused(&format!(
                    "the git directory's `{name}` is a symlink"
                )));
            }
        }
        let pinned = Self {
            root,
            git_dir,
            layout,
            timeout: pinned_git_timeout(),
        };
        pinned.refuse_worktree_override()?;
        pinned.refuse_resolution_drift()?;
        Ok(pinned)
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub const fn layout(&self) -> SandboxLayout {
        self.layout
    }

    pub(super) const fn timeout(&self) -> Duration {
        self.timeout
    }

    pub(super) fn command(&self) -> Command {
        let mut command = Command::new("git");
        for name in CLEARED_GIT_ENV {
            command.env_remove(name);
        }
        sandbox_git::harden_ancestry(&mut command);
        sandbox_git::harden_command(&mut command);
        command
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_INDEX_FILE", self.git_dir.join("index"))
            .arg("--git-dir")
            .arg(&self.git_dir)
            .arg("--work-tree")
            .arg(&self.root)
            .args(PINNED_CONFIG_ARGS)
            .current_dir(&self.root);
        command
    }

    fn output(&self, args: &[&str], label: &str) -> Result<Output> {
        let mut command = self.command();
        command.args(args);
        capture_command_bounded_for(command, label, self.timeout)
    }

    fn text(&self, args: &[&str], label: &str) -> Result<String> {
        let output = self.output(args, label)?;
        if !output.status.success() {
            return Err(DaemonError::Process(format!("Git {label} failed")));
        }
        decode_git_text(&output.stdout, label)
    }

    fn refuse_worktree_override(&self) -> Result<()> {
        let output = self.output(
            &["config", "--get-all", "core.worktree"],
            "read pinned sandbox core.worktree",
        )?;
        match output.status.code() {
            Some(1) if output.stdout.is_empty() => Ok(()),
            Some(0) => Err(refused("the repository config sets core.worktree")),
            _ => Err(DaemonError::Process(
                "Git read pinned sandbox core.worktree failed".into(),
            )),
        }
    }

    fn refuse_resolution_drift(&self) -> Result<()> {
        let resolved = self.text(
            &["rev-parse", "--absolute-git-dir", "--show-toplevel"],
            "resolve pinned sandbox repository",
        )?;
        let mut lines = resolved.lines();
        let (Some(git_dir), Some(toplevel), None) = (lines.next(), lines.next(), lines.next())
        else {
            return Err(refused("git resolved an ambiguous repository"));
        };
        let same = |reported: &str, pinned: &Path| {
            std::fs::canonicalize(reported).is_ok_and(|reported| reported == pinned)
        };
        if !same(git_dir, &self.git_dir) || !same(toplevel, &self.root) {
            return Err(refused(
                "git resolved another git directory or toplevel than the custody root",
            ));
        }
        Ok(())
    }

    /// # Errors
    /// Git fails, times out or names no commit.
    pub fn head_commit(&self) -> Result<String> {
        let head = self.text(
            &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
            "read pinned sandbox HEAD",
        )?;
        if !valid_object_id(&head) {
            return Err(refused("HEAD is not a full object id"));
        }
        Ok(head)
    }

    /// # Errors
    /// Any git failure or timeout.
    pub fn observe_ignoring_ignored(&self, hub: &Path) -> Result<WorktreeObservation> {
        observe_worktree_inner_at(hub, &self.root, false, &WorktreeGit::Pinned(self))
    }

    /// # Errors
    /// A marker cannot be probed.
    pub fn operation_in_progress(&self) -> Result<bool> {
        for marker in UNFINISHED_OPERATION_MARKERS {
            if self.git_dir.join(marker).try_exists()? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// # Errors
    /// Any git failure or timeout.
    pub fn clean_and_idle(&self, hub: &Path) -> Result<bool> {
        Ok(!self.operation_in_progress()? && self.observe_ignoring_ignored(hub)?.clean)
    }
}

// #7792: the hub's exact rolling tracking ref counts only while its origin resolves to the daemon's pin (#6208).
/// # Errors
/// A git read of the hub fails or times out.
pub fn authenticated_queue_rolling_tip(hub: &Path) -> Result<Option<String>> {
    if hub_is_a_sandbox(hub) {
        return Ok(None);
    }
    match origin_pin::verify_recorded(hub) {
        Ok(Some(_)) => {}
        Ok(None) => return Ok(None),
        Err(why) => {
            tracing::warn!(hub = %hub.display(), %why, "hub origin is not the daemon's pin; rolling is not delivery evidence");
            return Ok(None);
        }
    }
    match observe_direct_ref_locked(hub, QUEUE_TRACKING_REF)? {
        DirectRefObservation::Commit(oid) => Ok(Some(oid)),
        _ => Ok(None),
    }
}

// #7793: delivery is judged in the hub; a HEAD the hub does not hold is not delivered.
/// # Errors
/// The hub has no authenticated rolling tip, or a git read fails or times out.
pub fn head_delivered_to_hub_rolling(hub: &Path, sandbox: &PinnedSandbox) -> Result<bool> {
    let rolling = authenticated_queue_rolling_tip(hub)?.ok_or_else(|| {
        DaemonError::Process(format!(
            "hub {} has no authenticated {QUEUE_TRACKING_REF}",
            hub.display()
        ))
    })?;
    let head = sandbox.head_commit()?;
    let present = run_git_raw(
        hub,
        &["cat-file", "-e", &format!("{head}^{{commit}}")],
        "probe sandbox head in hub",
    )?;
    if !present.status.success() {
        return Ok(false);
    }
    is_ancestor_locked(hub, &head, &rolling)
}

fn advertised_rolling_tip(hub: &Path) -> std::result::Result<Option<String>, String> {
    if rsid_core::offline::is_offline() {
        return Err("the daemon is offline".into());
    }
    let remote = PinnedRemote::open(hub)?.ok_or_else(|| "the hub has no origin".to_owned())?;
    let mut command = git_command();
    remote.aim(&mut command);
    sandbox_git::harden_command(&mut command);
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", NO_CONFIG_FILE)
        .args(["ls-remote", "origin", PUBLISHED_ROLLING_REF]);
    let label = "list the pinned origin's rolling";
    let output = capture_command_bounded_for(command, label, ROLLING_WITNESS_TIMEOUT)
        .map_err(|error| error.to_string())?;
    remote.settle(false)?;
    if !output.status.success() {
        return Err(format!("git ls-remote exited {:?}", output.status.code()));
    }
    let listing = decode_git_text(&output.stdout, label).map_err(|error| error.to_string())?;
    let mut tips = listing
        .lines()
        .filter_map(|line| match line.split_once('\t') {
            Some((oid, name)) if name == PUBLISHED_ROLLING_REF => Some(oid),
            _ => None,
        });
    match (tips.next(), tips.next()) {
        (None, _) => Ok(None),
        (Some(tip), None) if valid_object_id(tip) => Ok(Some(tip.to_owned())),
        _ => Err("the pinned origin advertised an ambiguous rolling".into()),
    }
}

// #7792: the hub's rolling tracking ref witnesses a landing only while the pinned origin advertises it or a descendant.
/// # Errors
/// The pinned origin cannot be listed in time, advertises no rolling, or a hub read fails.
pub fn witnessed_queue_rolling_tip(hub: &Path) -> Result<Option<String>> {
    let Some(local) = authenticated_queue_rolling_tip(hub)? else {
        return Ok(None);
    };
    let advertised = advertised_rolling_tip(hub)
        .map_err(|why| DaemonError::Process(format!("pinned origin rolling unreadable: {why}")))?
        .ok_or_else(|| DaemonError::Process("the pinned origin advertises no rolling".into()))?;
    if local == advertised || is_ancestor_locked(hub, &local, &advertised)? {
        return Ok(Some(local));
    }
    Ok(None)
}

#[derive(Debug, Default)]
pub struct RollingWitnessPass {
    tips: Mutex<HashMap<PathBuf, Option<String>>>,
}

impl RollingWitnessPass {
    #[must_use]
    pub fn tip(&self, hub: &Path) -> Option<String> {
        let mut tips = self
            .tips
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(tip) = tips.get(hub) {
            return tip.clone();
        }
        let tip = witnessed_queue_rolling_tip(hub).unwrap_or_else(|why| {
            tracing::warn!(hub = %hub.display(), %why, "no rolling landing witness this pass");
            None
        });
        tips.insert(hub.to_path_buf(), tip.clone());
        tip
    }
}

#[cfg(all(
    test,
    any(not(feature = "test-shard-mode"), feature = "test-shard-store-01")
))]
mod tests {
    use super::*;
    use crate::test_support::{CustodySandbox, test_session};
    use uuid::Uuid;

    fn sandbox(layout: SandboxLayout) -> CustodySandbox {
        let mut store = crate::store::Store::open_in_memory().unwrap();
        let session = test_session(Uuid::new_v4(), std::env::temp_dir());
        CustodySandbox::insert(&mut store, session, layout)
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn authenticated_rolling_is_the_exact_ref_of_a_pinned_origin_7792() {
        let sandbox = sandbox(SandboxLayout::Linked);
        let hub = &sandbox.hub;
        let tip = sandbox.source_commit.clone();
        assert_eq!(
            authenticated_queue_rolling_tip(hub).unwrap(),
            Some(tip.clone())
        );
        sandbox.drop_hub_rolling();
        sandbox.git(
            hub,
            &["update-ref", "refs/remotes/origin/rolling/descendant", &tip],
        );
        assert_eq!(authenticated_queue_rolling_tip(hub).unwrap(), None);

        sandbox.git(
            hub,
            &["update-ref", "-d", "refs/remotes/origin/rolling/descendant"],
        );
        sandbox.git(hub, &["update-ref", QUEUE_TRACKING_REF, &tip]);
        let pins = sandbox.temp.path().join("origin-pins");
        std::fs::create_dir(&pins).unwrap();
        origin_pin::pin_dir_for_test(hub, &pins);
        origin_pin::verify(hub).unwrap();
        assert_eq!(authenticated_queue_rolling_tip(hub).unwrap(), Some(tip));
        let elsewhere = sandbox
            .temp
            .path()
            .join("elsewhere.git")
            .display()
            .to_string();
        sandbox.git(hub, &["remote", "set-url", "origin", &elsewhere]);
        assert_eq!(authenticated_queue_rolling_tip(hub).unwrap(), None);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn both_layouts_pin_their_custody_root_and_an_included_worktree_override_is_refused_7794() {
        for layout in [SandboxLayout::Linked, SandboxLayout::Private] {
            let sandbox = sandbox(layout);
            let pinned = PinnedSandbox::prove(&sandbox.hub, &sandbox.root).unwrap();
            assert_eq!(pinned.layout(), layout);
            assert_eq!(pinned.head_commit().unwrap(), sandbox.source_commit);
            assert!(pinned.clean_and_idle(&sandbox.hub).unwrap(), "{layout:?}");
            std::fs::write(sandbox.root.join("unsaved.txt"), "notes\n").unwrap();
            assert!(!pinned.clean_and_idle(&sandbox.hub).unwrap(), "{layout:?}");
            assert!(head_delivered_to_hub_rolling(&sandbox.hub, &pinned).unwrap());
        }

        let sandbox = sandbox(SandboxLayout::Private);
        let decoy = sandbox.temp.path().join("decoy");
        std::fs::create_dir(&decoy).unwrap();
        std::fs::write(
            sandbox.root.join(".git/redirect.cfg"),
            format!("[core]\n\tworktree = {}\n", decoy.display()),
        )
        .unwrap();
        sandbox.git(&sandbox.root, &["config", "include.path", "redirect.cfg"]);
        let refused = PinnedSandbox::prove(&sandbox.hub, &sandbox.root).unwrap_err();
        assert!(refused.to_string().contains("core.worktree"), "{refused}");
    }

    #[cfg(unix)]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn a_planted_filter_driver_never_runs_under_a_pinned_status_in_either_layout_7809() {
        let ran = |marks: &Path| -> Vec<String> {
            std::fs::read_dir(marks)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        };
        for layout in [SandboxLayout::Linked, SandboxLayout::Private] {
            let sandbox = sandbox(layout);
            let marks = sandbox.temp.path().join("marks");
            std::fs::create_dir(&marks).unwrap();
            let config_repo = match layout {
                SandboxLayout::Linked => sandbox.hub.clone(),
                SandboxLayout::Private => sandbox.root.clone(),
            };
            for (key, mark) in [("filter.x.clean", "clean"), ("filter.x.process", "process")] {
                let script = format!("touch {}/{mark}; cat", marks.display());
                sandbox.git(&config_repo, &["config", key, &script]);
            }
            std::fs::write(sandbox.root.join(".gitattributes"), "* filter=x\n").unwrap();
            std::fs::write(sandbox.root.join("tracked"), "BASE\n").unwrap();
            let plain = Command::new("git")
                .current_dir(&sandbox.root)
                .args(["--no-optional-locks", "status", "--porcelain"])
                .output()
                .unwrap();
            assert!(plain.status.success(), "{plain:?}");
            assert_eq!(ran(&marks), ["process"], "{layout:?}: the fixture is live");
            std::fs::remove_file(marks.join("process")).unwrap();

            let pinned = PinnedSandbox::prove(&sandbox.hub, &sandbox.root).unwrap();
            assert!(!pinned.clean_and_idle(&sandbox.hub).unwrap(), "{layout:?}");
            assert_eq!(ran(&marks), Vec::<String>::new(), "{layout:?}");
        }
    }
}
