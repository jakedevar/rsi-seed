//! #9521: a launch in its own sandbox, through the kept sandbox code.
//!
//! Nothing here makes a path of its own. In order, for a launch whose
//! directory is in a git repository:
//!
//! 1. `rsid_store::sandbox::SandboxAllocator::allocate_with_permit` makes the
//!    sandbox under `<seed home>/sandboxes/<session id>` on the branch
//!    `seed/<session id>` (`rsid_core::branch_prefix`). In a plain build the
//!    private layout is a snapshot with its own refs and new objects,
//!    borrowing history from a verified store under the seed home. The
//!    donor is read-only, including during allocation.
//! 2. `Store::insert_direct_session_with_custody_and_invocation_holding`
//!    writes the `Starting` row, its admitted invocation and the custody root
//!    in one transaction.
//! 3. `CustodyService::authorize_live_holding` proves the root on disk, and
//!    `CustodyService::begin_effect` gives the one `ContextRead` permit.
//! 4. `SandboxExecutionScratch::from_context_permit` makes the execution
//!    scratch (`<sandbox>/target`, `<sandbox>/.rsi-tmp`) from that permit, the
//!    only way a plain build can make one. The permit is dropped before the
//!    provider starts, as the old launch dropped it.
//!
//! The worker fence (`rsid_providers::worker_isolation`) then confines the
//! provider to the sandbox and that scratch; it needs both, which is why no
//! launch ran fenced before this step.
//!
//! #9517: the sandbox base, every allocated root and every scratch path pass
//! `identity::check_not_old_harness` here, whatever produced them.
//!
//! Nothing is cleaned up in this step: no reclaim, no purge, no reaper, no
//! start-up reconciliation of custody. A finished session keeps its sandbox,
//! its branch, its scratch and its live custody root.

pub(crate) mod fence_floor;
use fence_floor::{RuntimeSandboxStatus, fence_floor};

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::daemon_git::Domain;
use rsi_common::identity;
use rsi_common::rpc::INVALID_PARAMS;
use rsi_common::types::{SandboxCustodyTransitionV1, SandboxKind, Session, SessionStatus};
use rsi_common::worker_fs_isolation::WorkerFsIsolationMode;
use rsid_core::error::{DaemonError, Result};
use rsid_core::store_lock::Mutex;
use rsid_store::config::RuntimeConfig;
use rsid_store::sandbox::custody::{
    CustodyClassification, CustodyService, CustodySettlementService, CustodySettlementWorker,
    EffectKind,
};
use rsid_store::sandbox::execution_scratch::SandboxExecutionScratch;
use rsid_store::sandbox::git_worktree;
use rsid_store::sandbox::{
    AllocationPermit, SandboxAllocation, SandboxAllocator, effective_min_free_bytes,
};
use rsid_store::store::Store;
use rsid_store::store::custody_lock_order::{
    lock_store_then_binding_root, lock_store_then_session_root,
};
use rsid_store::store::sandbox_custody::{CustodyCause, NewCustodyRoot, SessionCustodyBinding};
use serde_json::json;
use uuid::Uuid;

#[cfg(target_os = "linux")]
fn is_memory_filesystem(path: &Path) -> bool {
    nix::sys::statfs::statfs(path).is_ok_and(|filesystem| {
        filesystem.filesystem_type() == nix::sys::statfs::TMPFS_MAGIC
            || filesystem.filesystem_type() == nix::sys::statfs::FsType(0x8584_58f6)
    })
}

// #1612: macOS names the filesystem type instead of a magic number.
#[cfg(not(target_os = "linux"))]
fn is_memory_filesystem(path: &Path) -> bool {
    nix::sys::statfs::statfs(path)
        .is_ok_and(|filesystem| matches!(filesystem.filesystem_type_name(), "tmpfs" | "mfs"))
}

/// A typed refusal of this module: `INVALID_PARAMS` whose message and
/// `data.code` lead with a stable code.
fn refusal(code: &'static str, detail: impl Into<String>) -> DaemonError {
    let detail = detail.into();
    DaemonError::StructuredRpc {
        rpc_code: INVALID_PARAMS,
        message: format!("{code}: {detail}"),
        data: json!({ "code": code, "detail": detail }),
    }
}

/// #9517: no sandbox path is used before the list has been asked.
fn not_old_harness(what: &str, path: &Path) -> Result<()> {
    identity::check_not_old_harness(path).map_err(|foreign| {
        refusal(
            "sandbox_path_is_old_harness_property",
            format!("{what}: {foreign}"),
        )
    })
}

/// A sandbox made for a launch, before its session row exists.
pub struct Allocated {
    /// The repository the sandbox was made from: the top of the working tree
    /// the launch named, canonical. The session row's `working_dir`.
    pub origin: PathBuf,
    pub allocation: SandboxAllocation,
    binding: SessionCustodyBinding,
}

/// Where a turn runs and what the fence may be given.
pub struct Workspace {
    /// The provider's working directory: the sandbox root, or the launch's
    /// own directory for a session without a sandbox.
    pub cwd: PathBuf,
    /// The execution scratch of a sandboxed session. `None` without a
    /// sandbox: under `enforce` the kept fence then refuses the launch.
    pub scratch: Option<SandboxExecutionScratch>,
}

/// How one launch of this daemon was started, for the health answer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fence {
    Confined,
    Unfenced,
}

/// The sandbox allocator, the custody settlement worker and the record of
/// which launches of this daemon run without the fence.
pub struct Sandboxes {
    allocator: SandboxAllocator,
    settlements: CustodySettlementService,
    worker: CustodySettlementWorker,
    /// This daemon process, as custody effects name it.
    boot_id: Uuid,
    /// One provider start at a time, so a launch can tell from the fence's
    /// own counter whether it was the one confined.
    spawn_gate: tokio::sync::Mutex<()>,
    launched: std::sync::Mutex<HashMap<Uuid, (Fence, std::time::Instant)>>,
}

/// What the health answer says about the fence and the sessions that run.
#[derive(Debug, Default, serde::Serialize)]
pub struct LiveFenceCount {
    /// Sessions this daemon started that are `Starting` or `Running` now and
    /// run inside the fence.
    pub fenced: u64,
    /// The same, started without the fence (`worker_fs_isolation` was `off`
    /// or `probe` when their provider started).
    pub unfenced: u64,
    /// `Starting` or `Running` rows this daemon did not start (an earlier
    /// daemon left them and their provider's scope still exists): this
    /// daemon cannot say how they were started.
    pub unknown: u64,
}

impl Sandboxes {
    /// At start-up, inside the runtime. The base is the kept resolver's
    /// (`SEED_SANDBOX_BASE`, else `<home>/sandboxes`); it must lie inside the
    /// seed home (all state under one root, as the socket) and outside the
    /// old harness's property.
    pub fn start(home: &Path, store: Arc<Mutex<Store>>) -> Result<Self> {
        let base = checked_sandbox_base(home, &rsid_store::config::sandbox_base_from_env())?;
        let stores = std::fs::canonicalize(home)?.join(crate::daemon_git::STORES);
        if base.starts_with(&stores) || stores.starts_with(&base) {
            return Err(DaemonError::Process(
                "sandbox base overlaps repository stores".into(),
            ));
        }
        // Only now is anything made: every component was seen to be a real
        // directory of the home, or absent.
        let allocator = SandboxAllocator::new(base.clone());
        allocator.ensure_base()?;
        let resolved = std::fs::canonicalize(&base)?;
        if resolved != base {
            return Err(DaemonError::Process(format!(
                "the sandbox base {} is not a plain directory (it resolves to {}); refusing to allocate under it",
                base.display(),
                resolved.display()
            )));
        }
        not_old_harness("the sandbox base", &resolved)?;
        crate::daemon_git::sandboxes_are_under(&resolved);
        let (settlements, worker) = CustodySettlementService::new(store)?;
        Ok(Self {
            allocator,
            settlements,
            worker,
            boot_id: Uuid::new_v4(),
            spawn_gate: tokio::sync::Mutex::new(()),
            launched: std::sync::Mutex::new(HashMap::new()),
        })
    }

    pub fn base(&self) -> &Path {
        self.allocator.base_dir()
    }

    /// #9528: share the read-only walk between registration and allocation.
    /// A project path needs a working tree with a committed HEAD to give
    /// the fence a sandbox. Registration never creates a root or source pin.
    pub(crate) async fn checked_origin(
        working_dir: &Path,
        project: bool,
    ) -> Result<Option<PathBuf>> {
        // Review 6d777bc2: the directory can be outside the old harness's
        // property while its repository is inside it. Everything the kept
        // allocator can be led to (the git and common directories, refs,
        // objects, alternates, the hooks path, a local origin, the top of
        // the tree) is resolved and asked of the list before the allocator
        // runs; see `crate::repository`.
        //
        // #9525: the walk is the early, readable refusal, not the barrier.
        // Its own git reads the repository inside a kernel domain that can
        // write nothing; where the kernel cannot confine git, a directory
        // in a repository is refused here, before any git runs (P6).
        let reading = match crate::daemon_git::require() {
            Ok(()) => Some(Domain::for_repository(working_dir).map_err(unconfined)?),
            Err(error) if crate::daemon_git::has_repository(working_dir) => {
                return Err(unconfined(error));
            }
            // No repository above the directory: the walk starts no git, and
            // a git built outside a scope cannot start anyway.
            Err(_) => None,
        };
        let dir = working_dir.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let check = || {
                let top = crate::repository::check(&dir)?;
                if project {
                    let Some(origin) = &top else {
                        return Err(refusal(
                            rsi_common::worker_fs_isolation::REASON_UNSUPPORTED,
                            format!(
                                "{} has no working tree for a project sandbox",
                                dir.display()
                            ),
                        ));
                    };
                    git_worktree::observe_head_bounded(origin).map_err(|error| {
                        refusal(
                            "sandbox_allocation_failed",
                            format!(
                                "no committed HEAD for a sandbox at {}: {error}",
                                origin.display()
                            ),
                        )
                    })?;
                    // #9624: check object-store identity early so missing/zero birth time fails at registration.
                    let common =
                        git_worktree::repository_identity_path(origin).map_err(|error| {
                            refusal(
                                "sandbox_allocation_failed",
                                format!(
                                    "cannot resolve repository common directory at {}: {error}",
                                    origin.display()
                                ),
                            )
                        })?;
                    git_worktree::private_layout::object_store::key(&common).map_err(|error| {
                        refusal(
                            "sandbox_allocation_failed",
                            format!(
                                "cannot derive repository object-store identity at {}: {error}",
                                origin.display()
                            ),
                        )
                    })?;
                }
                Ok(top)
            };
            match reading {
                Some(reading) => crate::daemon_git::sync_scope(reading, check),
                None => check(),
            }
        })
        .await
        .map_err(|error| DaemonError::Process(format!("sandbox pre-flight task: {error}")))?
    }

    async fn capacity_permit(&self, runtime: &RuntimeConfig) -> Result<AllocationPermit> {
        let permit = AllocationPermit::acquire(self.base()).await?;
        let capacity = permit.measure()?;
        let floor = effective_min_free_bytes(
            runtime
                .sandbox_min_free_gib
                .load(std::sync::atomic::Ordering::Relaxed),
            capacity.total_bytes,
        );
        if capacity.available_bytes < floor {
            return Err(refusal(
                "sandbox_capacity",
                format!(
                    "{} bytes are free under {} and a launch needs {floor} (sandbox_min_free_gib); {} sandboxes are kept there and this daemon removes none",
                    capacity.available_bytes,
                    self.base().display(),
                    capacity.source_roots
                ),
            ));
        }
        Ok(permit)
    }

    /// Outcome 1: the sandbox of a fresh launch in `working_dir`, or `None`
    /// when that directory is in no git repository (the launch then runs in
    /// the directory itself, which under `enforce` the fence refuses).
    ///
    /// The sandbox is made from the committed `HEAD` of the repository's
    /// working tree; uncommitted changes of the operator's checkout are not
    /// in it. A launch from a subdirectory gets the whole tree and runs at
    /// its top.
    pub async fn allocate(
        &self,
        runtime: &RuntimeConfig,
        session_id: Uuid,
        working_dir: &Path,
        project_path: Option<&Path>,
    ) -> Result<Option<Allocated>> {
        let top = Self::checked_origin(working_dir, project_path.is_some()).await?;
        if let Some(path) = project_path
            && path != working_dir
            && Self::checked_origin(path, true).await? != top
        {
            return Err(refusal(
                "project_repository_mismatch",
                format!(
                    "{} and the project's {} are in different working trees",
                    working_dir.display(),
                    path.display()
                ),
            ));
        }
        let Some(origin) = top else {
            return Ok(None);
        };

        // The kept execution scratch refuses a sandbox on a memory filesystem
        // (`reject_memory_filesystem`). Asked here, before anything is made,
        // so such a home leaves no sandbox it could never have used.
        // (`RAMFS_MAGIC` as the kept check spells it; `nix` names only tmpfs.)
        if is_memory_filesystem(self.base()) {
            return Err(refusal(
                "sandbox_scratch_unavailable",
                format!(
                    "the sandbox base {} is on a memory filesystem (tmpfs or ramfs), where no execution scratch is made; put the seed home on a disk",
                    self.base().display()
                ),
            ));
        }
        // Refuse low space before starting a potentially large import.
        // Recheck under the allocation permit after the import, without
        // holding up unrelated repositories during preparation.
        drop(self.capacity_permit(runtime).await?);
        // No session directory, row or mutation lock while a cold store
        // fills. A retry checks the current donor tips, even after a crash.
        let prepared = crate::daemon_git::prepare(&origin).await
            .map_err(|error| refusal("sandbox_allocation_failed", error.to_string()))?
            .ok_or_else(|| refusal("repository_store_preparing",
                "The project's repository object store is being prepared. Retry this launch shortly."))?;
        // Read before anything is made. An identity that cannot be read is
        // not the same as none: the worker would commit under the user's
        // global one.
        let checkout = origin.clone();
        let commit_identity = tokio::task::spawn_blocking(move || {
            crate::daemon_git::checkout_identity::read(&checkout)
        })
        .await
        .map_err(|error| DaemonError::Process(format!("sandbox identity task: {error}")))?
        .map_err(|why| {
            refusal(
                "sandbox_allocation_failed",
                format!(
                    "the commit identity of {} cannot be read: {why}",
                    origin.display()
                ),
            )
        })?;
        let permit = self.capacity_permit(runtime).await?;
        // #9525: the daemon makes the root itself, empty, so that the domain
        // of the allocation's git can name it and nothing beside it: a rule
        // needs a directory that exists, and the alternative would be the
        // right to make directories anywhere under the sandbox base. The
        // kept allocator accepts an empty root from a daemon that installed
        // its git hook. `create_dir` fails on anything already there.
        let root = self.base().join(session_id.to_string());
        not_old_harness("the sandbox root", &root)?;
        std::fs::create_dir(&root).map_err(|error| {
            refusal(
                "sandbox_allocation_failed",
                format!(
                    "the sandbox root {} cannot be made: {error}",
                    root.display()
                ),
            )
        })?;
        // An empty root this call made is taken away again when no sandbox
        // comes of it. `remove_dir` removes an empty directory and nothing
        // else. An incomplete nonempty snapshot stays for inspection.
        let unmade = |error: DaemonError| {
            let _ = std::fs::remove_dir(&root);
            error
        };
        let confined = domain(|| Domain::for_allocation(&origin, &root)).map_err(unmade)?;
        if confined.objects() != Some(prepared.as_path()) {
            return Err(unmade(refusal(
                "sandbox_allocation_failed",
                "repository changed during preparation",
            )));
        }
        tracing::debug!(%session_id, domain = crate::daemon_git::describe(&confined), "the allocation's git is confined");
        let allocator = self.allocator.clone();
        let source = origin.clone();
        let allocated = tokio::task::spawn_blocking(move || {
            crate::daemon_git::sync_scope(confined, || {
                let allocation = allocator.allocate_with_permit(
                    permit,
                    session_id,
                    &source,
                    SandboxKind::GitWorktree,
                    "HEAD",
                    None,
                )?;
                crate::daemon_git::checkout_identity::write(&allocation.root, &commit_identity)
                    .map_err(DaemonError::Process)?;
                // What the custody row records is read from the allocation
                // the allocator returned, never from the caller's path.
                let source_commit = git_worktree::observe_head_bounded(&allocation.root)?;
                let repository_identity = git_worktree::repository_identity_path(&allocation.root)?;
                Ok::<_, DaemonError>((allocation, source_commit, repository_identity))
            })
        })
        .await
        .map_err(|error| DaemonError::Process(format!("sandbox allocation task: {error}")))
        .map_err(unmade)?;
        let (allocation, source_commit, repository_identity) = allocated
            .map_err(|error| {
                refusal(
                    "sandbox_allocation_failed",
                    format!(
                        "no sandbox could be made from {}: {error}",
                        origin.display()
                    ),
                )
            })
            .map_err(unmade)?;
        not_old_harness("the sandbox root", &allocation.root)?;
        if !allocation.root.starts_with(self.base()) {
            return Err(refusal(
                "sandbox_allocation_failed",
                format!(
                    "the allocated root {} is outside the sandbox base {}",
                    allocation.root.display(),
                    self.base().display()
                ),
            ));
        }
        let Some(branch) = allocation.branch.clone() else {
            return Err(refusal(
                "sandbox_allocation_failed",
                "the allocation names no branch",
            ));
        };
        let binding = SessionCustodyBinding::New(NewCustodyRoot {
            custody_id: Uuid::new_v4(),
            canonical_repo_dir: origin.to_string_lossy().into_owned(),
            sandbox_root: allocation.root.to_string_lossy().into_owned(),
            sandbox_branch: branch,
            repository_identity: repository_identity.to_string_lossy().into_owned(),
            source_commit,
            cause: CustodyCause::FreshLaunch,
        });
        tracing::info!(
            %session_id,
            origin = %origin.display(),
            root = %allocation.root.display(),
            branch = ?allocation.branch,
            "sandbox allocated"
        );
        Ok(Some(Allocated {
            origin,
            allocation,
            binding,
        }))
    }

    /// The `Starting` row of a sandboxed launch, its admitted invocation and
    /// its custody root, visible together or not at all (the kept direct
    /// establishment). After it the sandbox is retained whatever happens.
    pub async fn insert_session(
        &self,
        store: &Arc<Mutex<Store>>,
        session: &Session,
        allocated: Allocated,
        invocation_id: Uuid,
    ) -> Result<()> {
        let (mut store, root) = lock_store_then_binding_root(store, &allocated.binding).await;
        store.insert_direct_session_with_custody_and_invocation_holding(
            session,
            allocated.binding,
            invocation_id,
            root,
        )
    }

    /// Where a turn of `session` runs. A session without a sandbox runs in
    /// its own directory and has no scratch. A sandboxed session is
    /// authenticated against its custody root, on disk and in the store, and
    /// gets its execution scratch from the one `ContextRead` permit.
    pub async fn open(
        &self,
        store: &Arc<Mutex<Store>>,
        session: &Session,
        transition: SandboxCustodyTransitionV1,
    ) -> Result<Workspace> {
        if CustodyService::classify(session)? == CustodyClassification::OrdinaryUnsandboxed {
            return Ok(Workspace {
                cwd: session.working_dir.clone(),
                scratch: None,
            });
        }
        // #9525: a fenced agent can shape the git internals and the
        // configuration of its own sandbox between turns, and the daemon
        // runs git there now. Every git of this turn's opening (the
        // re-check, custody's proofs, the hardening's probes) runs inside
        // the domain of this session: its sandbox root, and its launch
        // repository for reading. Both paths are the session row's, never
        // read from the sandbox. Without a domain the turn is refused.
        let Some(root) = session.sandbox_root.clone() else {
            return Err(refusal(
                "daemon_git_unconfined",
                "the session is sandboxed and its row names no sandbox root; no domain can be built for its git",
            ));
        };
        not_old_harness("the sandbox root", &root)?;
        let confined = domain(|| Domain::for_turn(&session.working_dir, &root))?;
        crate::daemon_git::turn_opened(&root, &session.working_dir);
        let workspace = crate::daemon_git::scope(
            confined.clone(),
            self.open_confined(store, session, transition, root, confined.clone()),
        )
        .await?;
        confined.bind_worker(&workspace.cwd)?;
        Ok(workspace)
    }

    /// The body of [`Self::open`] for a sandboxed session, inside its domain.
    async fn open_confined(
        &self,
        store: &Arc<Mutex<Store>>,
        session: &Session,
        transition: SandboxCustodyTransitionV1,
        root: PathBuf,
        confined: Arc<Domain>,
    ) -> Result<Workspace> {
        // Review 6d777bc2, the same shape on a later turn: the repository may
        // have changed since the sandbox was made, and the session could
        // write its own sandbox. Before custody runs git in either, the
        // repository is asked of the list again and the sandbox must still
        // keep its git state in a directory of its own. (The early, readable
        // refusal; the domain is the barrier.)
        let borrowing = confined.objects().is_some();
        let origin = session.working_dir.clone();
        tokio::task::spawn_blocking(move || {
            crate::daemon_git::sync_scope(confined, || {
                crate::repository::check_sandbox_root(&root)?;
                crate::repository::check(&origin).map(drop)
            })
        })
        .await
        .map_err(|error| DaemonError::Process(format!("sandbox re-check task: {error}")))??;
        // The provider's rolling refresh is forward-only and best effort.
        // Admit new tips using only the registered donor, never the worker's
        // current ref or config. A large import may still be in progress.
        if borrowing && transition != SandboxCustodyTransitionV1::FreshLaunch {
            match crate::daemon_git::prepare(&session.working_dir).await {
                Ok(Some(_)) => {}
                Ok(None) => tracing::info!("repository store preparing during tracking refresh"),
                Err(error) => tracing::warn!(%error, "could not prepare tracking refresh"),
            }
        }
        let handle = {
            let (mut store, root) = lock_store_then_session_root(store, session.id).await;
            CustodyService::authorize_live_holding(
                session,
                &mut store,
                self.base(),
                transition,
                root,
            )?
        };
        let permit = CustodyService::begin_effect(
            store,
            &self.settlements,
            &handle,
            session,
            self.base(),
            self.boot_id,
            EffectKind::ContextRead,
        )
        .await?;
        let cwd = permit.effective_cwd().to_path_buf();
        not_old_harness("the sandbox root", &cwd)?;
        let scratch = SandboxExecutionScratch::from_context_permit(&permit).map_err(|error| {
            refusal(
                "sandbox_scratch_unavailable",
                format!(
                    "the sandbox {} has no execution scratch: {error}",
                    cwd.display()
                ),
            )
        })?;
        // The permit covers the read of the context and the making of the
        // scratch, nothing else; its release is queued here, before the
        // provider starts, and settled by the custody worker.
        drop(permit);
        let Some(scratch) = scratch else {
            return Err(refusal(
                "sandbox_scratch_unavailable",
                format!(
                    "custody gave the sandbox {} no execution scratch",
                    cwd.display()
                ),
            ));
        };
        not_old_harness("the execution scratch", scratch.temp())?;
        not_old_harness("the build target", scratch.target())?;
        Ok(Workspace {
            cwd,
            scratch: Some(scratch),
        })
    }

    /// Hold this across one provider start; [`SpawnGate::started`] then
    /// records whether that start was confined. Refused when the fence this
    /// daemon is set to enforce cannot be the one it claims ([`fence_floor`]).
    /// The mode is read under the gate, and a change of the mode waits for
    /// the gate ([`Self::hold_spawns`]), so the provider that starts under
    /// it starts under the mode that was judged.
    pub async fn spawn_gate(&self) -> Result<SpawnGate<'_>> {
        let guard = self.spawn_gate.lock().await;
        let status = rsid_providers::worker_isolation::status();
        fence_floor(RuntimeSandboxStatus::from_worker_status(&status))?;
        Ok(SpawnGate {
            sandboxes: self,
            confined_before: status.confined_launches,
            _guard: guard,
        })
    }

    /// Review 6d777bc2 (`config_update_spawn_gate_toctou`): held by a change
    /// of the fence mode or of its extra paths from before it is stored
    /// until it is published. No provider starts meanwhile, so none starts
    /// unfenced after `enforce` was answered as stored.
    pub async fn hold_spawns(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.spawn_gate.lock().await
    }

    /// Outcome 5: how the sessions that run now were started. The record of
    /// a start is dropped once its row is neither `Starting` nor `Running`,
    /// but not before [`LAUNCH_RECORD_GRACE`]: a continued turn is recorded
    /// a moment before its row is marked running again, and a health call in
    /// between must not forget it (review 6d777bc2,
    /// `continue_live_fence_count_eviction_race`).
    pub fn live_fence_count(&self, sessions: &[Session]) -> LiveFenceCount {
        let mut launched = self
            .launched
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut count = LiveFenceCount::default();
        let mut live = std::collections::HashSet::new();
        for session in sessions {
            if !matches!(
                session.status,
                SessionStatus::Starting | SessionStatus::Running
            ) {
                continue;
            }
            live.insert(session.id);
            match launched.get(&session.id) {
                Some((Fence::Confined, _)) => count.fenced += 1,
                Some((Fence::Unfenced, _)) => count.unfenced += 1,
                None => count.unknown += 1,
            }
        }
        launched.retain(|id, (_, recorded)| {
            live.contains(id) || recorded.elapsed() < LAUNCH_RECORD_GRACE
        });
        count
    }

    /// The live sessions not recorded as started confined.
    pub fn unfenced_live(&self, sessions: &[Session]) -> Vec<Uuid> {
        let launched = self
            .launched
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sessions
            .iter()
            .filter(|session| {
                matches!(
                    session.status,
                    SessionStatus::Starting | SessionStatus::Running
                ) && !matches!(launched.get(&session.id), Some((Fence::Confined, _)))
            })
            .map(|session| session.id)
            .collect()
    }

    /// Clean stop: no new custody effect, and every release already queued
    /// reaches the database.
    pub async fn stop(&self) {
        if let Err(error) = self.worker.shutdown(&self.settlements).await {
            tracing::error!(%error, "custody effect releases may not have reached the database");
        }
    }
}

/// One provider start under the gate (see [`Sandboxes::spawn_gate`]).
pub struct SpawnGate<'a> {
    sandboxes: &'a Sandboxes,
    confined_before: u64,
    _guard: tokio::sync::MutexGuard<'a, ()>,
}

impl SpawnGate<'_> {
    /// The provider of `session_id` started. Whether it was confined is read
    /// from the fence's own count of confined launches, which the kept
    /// `FencePlan::apply` raises only when it has put the ruleset on the
    /// command; the configured mode alone would be a plan, not the fact.
    pub fn started(self, session_id: Uuid) -> bool {
        let status = rsid_providers::worker_isolation::status();
        let confined = status.confined_launches > self.confined_before;
        if !confined && status.mode == WorkerFsIsolationMode::Enforce {
            // The kept fence either confines or refuses under `enforce`.
            tracing::error!(%session_id, "a provider started under enforce and the fence did not count it as confined");
        }
        self.sandboxes
            .launched
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                session_id,
                (
                    if confined {
                        Fence::Confined
                    } else {
                        Fence::Unfenced
                    },
                    std::time::Instant::now(),
                ),
            );
        confined
    }
}

/// How long the record of a provider start is kept while its row is not
/// (yet, or no longer) `Starting` or `Running`.
const LAUNCH_RECORD_GRACE: std::time::Duration = std::time::Duration::from_secs(60);

/// The same finding, second half: the kept peer screen compares a peer with
/// the daemon's own placement, and a daemon that is itself inside the seed's
/// worker slice or a job unit takes every peer for the operator. Such a
/// daemon does not start.
pub fn refuse_own_worker_placement() -> Result<()> {
    use rsid_leaf::rpc_peer_scope::{PeerClass, PeerScope};
    let own = std::fs::read_to_string("/proc/self/cgroup").ok();
    // With no peer the screen answers `Worker`, unless the daemon's own
    // placement switches it off.
    if matches!(
        PeerClass::from_cgroups(None, own.as_deref()),
        PeerClass::Scope(PeerScope::Unrestricted)
    ) {
        return Err(DaemonError::Process(format!(
            "this process runs inside the seed's worker slice ({}) or a job unit ({}); there the socket's peer screen takes every peer for the operator, so the daemon does not start. Start it outside the worker slice",
            identity::SLICE_WORKERS,
            own.as_deref().unwrap_or_default().trim()
        )));
    }
    Ok(())
}

/// Review 6d777bc2 (`sandbox_base_escapes_seed_home`): the sandbox base as
/// the daemon will use it, judged before anything is made. It is strictly
/// inside the seed home, written without `..`, and every component of it
/// that exists is a real directory: a link, wherever it leads, is refused
/// before `ensure_base` could follow it and change its target's mode.
fn checked_sandbox_base(home: &Path, configured: &Path) -> Result<PathBuf> {
    let refuse = |why: String| {
        DaemonError::Process(format!(
            "the sandbox base {} is refused: {why}",
            configured.display()
        ))
    };
    not_old_harness("the sandbox base", configured)?;
    if !configured.is_absolute()
        || configured.components().any(|part| {
            matches!(
                part,
                std::path::Component::ParentDir | std::path::Component::CurDir
            )
        })
    {
        return Err(refuse(
            "it must be an absolute path without `.` or `..`".into(),
        ));
    }
    // The home as it was given, or as it resolves: the base is written under
    // one of the two.
    let given = home;
    let home = std::fs::canonicalize(given)?;
    let Ok(below) = configured
        .strip_prefix(given)
        .or_else(|_| configured.strip_prefix(&home))
    else {
        return Err(refuse(format!(
            "it is not inside the seed home {}; this daemon keeps its sandboxes inside its home",
            home.display()
        )));
    };
    if below.as_os_str().is_empty() {
        return Err(refuse("it is the seed home itself".into()));
    }
    let mut path = home;
    for part in below.components() {
        path.push(part);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => {
                return Err(refuse(format!(
                    "{} is a link or a file, not a directory of the seed home",
                    path.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(refuse(format!("{}: {error}", path.display()))),
        }
    }
    not_old_harness("the sandbox base", &path)?;
    Ok(path)
}

/// Review ed09d636 of #9521, item 2, and #9525: every git the kept sandbox
/// code starts for this daemon (the allocator, custody's proofs, the bounded
/// reads, the hardening's own probes) reads neither the user's nor the
/// system's configuration, takes no templates, and runs inside a kernel
/// domain; see [`crate::daemon_git`]. Installed once at start-up, before any
/// git runs.
pub fn isolate_daemon_git(home: &Path) -> Result<()> {
    crate::daemon_git::install(home).map_err(DaemonError::Process)
}

/// What the health answer says about the daemon's own git.
pub fn daemon_git_status() -> serde_json::Value {
    crate::daemon_git::status()
}

/// P6 of #9525: the typed refusal of a launch or a turn whose git the kernel
/// cannot be made to confine. No git has run for it.
fn unconfined(error: crate::daemon_git::Unconfinable) -> DaemonError {
    // P4: a repository or a sandbox that is the old harness's property keeps
    // the name that refusal has had since #9521, whoever finds it first.
    let code = if error.is_old_harness() {
        "working_dir_is_old_harness_property"
    } else {
        "daemon_git_unconfined"
    };
    refusal(code, error.to_string())
}

/// The domain of one phase, or the typed refusal.
fn domain(
    build: impl FnOnce() -> std::result::Result<Arc<Domain>, crate::daemon_git::Unconfinable>,
) -> Result<Arc<Domain>> {
    crate::daemon_git::require().map_err(unconfined)?;
    build().map_err(unconfined)
}
