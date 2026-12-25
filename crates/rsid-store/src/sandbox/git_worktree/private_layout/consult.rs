use super::super::{ProcessLimits, capture_bounded_with_limits, git_command};
use super::fenced_ingest;
use crate::error::{DaemonError, Result};
use crate::store::consult::ConsultScope;
use rsi_common::worker_fs_isolation::{FsAccess, FsGrant};
use rsi_worker_fence::landlock::{FenceError, LandlockFence};
use rsid_config::consult_source::{Checkout, ConsultGit, PinnedTree};
pub use rsid_config::consult_source::{TrackedText, literal_path};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn unavailable() -> DaemonError {
    DaemonError::PolicyDenied("consult_source_unavailable".into())
}

struct StoreGit {
    hub: PathBuf,
    objects: PathBuf,
    fence: Option<LandlockFence>,
    deadline: Instant,
}

impl ConsultGit for StoreGit {
    fn probe(canonical: &Path) -> Result<String> {
        let mut probe = git_command();
        probe
            .current_dir(canonical)
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_ALLOW_PROTOCOL", "")
            .args([
                "rev-parse",
                "--path-format=absolute",
                "--show-toplevel",
                "--git-common-dir",
                "HEAD",
            ]);
        let output = capture_bounded_with_limits(
            &mut probe,
            "consult repository",
            None,
            ProcessLimits {
                max_stdout_bytes: 16 * 1024,
                execution_timeout: Duration::from_secs(2),
                ..ProcessLimits::default()
            },
        )
        .map_err(|_| unavailable())?;
        if !output.status.success() {
            return Err(unavailable());
        }
        String::from_utf8(output.stdout).map_err(|_| unavailable())
    }

    fn open(hub: PathBuf, objects: PathBuf, hub_objects: &Path) -> Result<Self> {
        let mut policy = fenced_ingest::object_read_policy(
            &objects,
            hub_objects,
            &fenced_ingest::git_exec_roots(),
        );
        policy.grants.push(FsGrant {
            path: hub.clone(),
            access: FsAccess::Ro,
            source: "registered_git_dir".into(),
        });
        let fence = match LandlockFence::from_policy(&policy) {
            Ok(fence) => Some(fence),
            Err(FenceError::Unsupported(_)) if objects == hub_objects => None,
            Err(_) => return Err(unavailable()),
        };
        Ok(Self {
            hub,
            objects,
            fence,
            deadline: Instant::now() + Duration::from_secs(10),
        })
    }

    fn read(&self, args: &[&str], cap: usize) -> Result<String> {
        let remaining = self
            .deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(unavailable)?;
        #[cfg(target_os = "macos")]
        let mut command = fenced_ingest::store_command(self.fence.as_ref());
        #[cfg(not(target_os = "macos"))]
        let mut command = git_command();
        command
            .current_dir(&self.hub)
            .env("GIT_DIR", &self.hub)
            .env("GIT_COMMON_DIR", &self.hub)
            .env("GIT_OBJECT_DIRECTORY", &self.objects)
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .env_remove("GIT_WORK_TREE")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
            .env("GIT_ALLOW_PROTOCOL", "")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_LITERAL_PATHSPECS", "1")
            .args(["-c", "core.multiPackIndex=false"])
            .args(args);
        #[cfg(not(target_os = "macos"))]
        if let Some(fence) = &self.fence {
            fence.confine_std(&mut command);
        }
        let limits = ProcessLimits {
            execution_timeout: remaining,
            max_stdout_bytes: cap,
            max_stderr_bytes: 4096,
            ..ProcessLimits::default()
        };
        let output = capture_bounded_with_limits(&mut command, "consult source", None, limits)
            .map_err(|_| unavailable())?;
        if !output.status.success() {
            return Err(unavailable());
        }
        String::from_utf8(output.stdout).map_err(|_| unavailable())
    }
}

pub struct PinnedConsultTree(PinnedTree<StoreGit>);

impl PinnedConsultTree {
    pub fn open(scope: &ConsultScope, needs_diff: bool) -> Result<Self> {
        let custody = scope.custody.as_ref().map(|row| Checkout {
            canonical_repo_dir: &row.canonical_repo_dir,
            sandbox_root: &row.sandbox_root,
            allocation_id: row.allocation_id,
            sandbox_branch: &row.sandbox_branch,
            repository_identity: &row.repository_identity,
            source_commit: &row.source_commit,
        });
        PinnedTree::open(&scope.repository, custody, needs_diff).map(Self)
    }

    pub fn head(&self) -> &str {
        self.0.head()
    }
    pub fn diff_base(&self) -> Option<&str> {
        self.0.diff_base()
    }
    pub fn file(&self, path: &str) -> Result<String> {
        self.0.file(path)
    }
    pub fn changed_file(&self, path: &str) -> Result<(Option<TrackedText>, Option<TrackedText>)> {
        self.0.changed_file(path)
    }
}
