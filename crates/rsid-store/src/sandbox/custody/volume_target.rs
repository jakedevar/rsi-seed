// #7868: a build-volume worker target is released only under the in-root proofs plus project and integration.
use super::*;
use crate::store::target_reclaim_sweep::{
    TargetReclaimIntent, TargetReclaimIntentState as IntentState,
};

pub trait QuarantineGate: Send + Sync {
    fn stage(&self) -> bool;
    fn delete(&self) -> bool;
    fn complete(&self) -> bool;
}

pub trait VolumeTargetFence: QuarantineGate {
    fn authorize(&self, device: u64, inode: u64) -> Option<String>;
    fn recheck(&self) -> bool;
    fn abandon(&self);
}

// #7868: the durable intent of one quarantined build-volume target only moves forward: Staged, Deleting, Completed.
pub struct VolumeIntentGate {
    store: CustodyStore,
    pass: Arc<crate::sandbox::target_reclaim::ReclaimPassState>,
    intent: std::sync::Mutex<Option<TargetReclaimIntent>>,
}

impl VolumeIntentGate {
    pub fn recovered(
        store: Arc<rsid_core::store_lock::Mutex<Store>>,
        pass: Arc<crate::sandbox::target_reclaim::ReclaimPassState>,
        intent: TargetReclaimIntent,
    ) -> Self {
        Self {
            store,
            pass,
            intent: std::sync::Mutex::new(Some(intent)),
        }
    }

    fn held(&self) -> std::sync::MutexGuard<'_, Option<TargetReclaimIntent>> {
        self.intent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn with_store<T>(&self, action: impl FnOnce(&Store) -> T) -> Option<T> {
        PhasedReclaimStore {
            store: Arc::clone(&self.store),
            pass: Arc::clone(&self.pass),
        }
        .with_store(action)
    }

    fn advance(
        &self,
        from: IntentState,
        to: IntentState,
        step: impl FnOnce(&Store, &TargetReclaimIntent) -> Result<TargetReclaimIntent>,
    ) -> bool {
        let mut held = self.held();
        let Some(intent) = held.as_ref() else {
            return false;
        };
        if intent.state == to {
            return true;
        }
        if intent.state != from {
            return false;
        }
        match self.with_store(|store| step(store, intent)) {
            Some(Ok(next)) => {
                *held = Some(next);
                true
            }
            _ => false,
        }
    }
}

impl QuarantineGate for VolumeIntentGate {
    fn stage(&self) -> bool {
        let deleting = self
            .held()
            .as_ref()
            .is_some_and(|intent| intent.state == IntentState::Deleting);
        deleting
            || self.advance(
                IntentState::Prepared,
                IntentState::Staged,
                |store, intent| store.mark_target_reclaim_staged(intent),
            )
    }

    fn delete(&self) -> bool {
        self.advance(
            IntentState::Staged,
            IntentState::Deleting,
            |store, intent| store.mark_target_reclaim_deleting(intent),
        )
    }

    fn complete(&self) -> bool {
        let mut held = self.held();
        let Some(intent) = held
            .as_ref()
            .filter(|intent| intent.state == IntentState::Deleting)
        else {
            return false;
        };
        let completed = matches!(
            self.with_store(|store| store.complete_target_reclaim_intent(intent)),
            Some(Ok(()))
        );
        if completed {
            *held = None;
        }
        completed
    }
}

pub type ActiveOwnerProbe =
    Arc<dyn Fn() -> std::result::Result<bool, ReclaimSkipReason> + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeTargetProject {
    pub project_id: Uuid,
    pub repo: PathBuf,
}

#[derive(Debug)]
pub enum VolumeTargetAttempt {
    Released(VolumeTargetEffect),
    Refused(TerminalTargetAttempt),
    NoVolumeTarget,
}

pub struct VolumeTargetEffect {
    gate: VolumeIntentGate,
    active_owner: ActiveOwnerProbe,
    custody_id: Uuid,
    generation: u64,
    allocation_id: Uuid,
    sandbox_base: PathBuf,
    sandbox_root: PathBuf,
    volume_target: PathBuf,
    finished_worker: bool,
}

impl std::fmt::Debug for VolumeTargetEffect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VolumeTargetEffect")
            .field("custody_id", &self.custody_id)
            .field("generation", &self.generation)
            .field("sandbox_root", &self.sandbox_root)
            .field("volume_target", &self.volume_target)
            .finish_non_exhaustive()
    }
}

impl CustodyService {
    #[allow(clippy::too_many_arguments)]
    pub fn terminal_volume_target_attempt_phased(
        store: CustodyStore,
        pass: Arc<crate::sandbox::target_reclaim::ReclaimPassState>,
        active_owner: ActiveOwnerProbe,
        custody_id: Uuid,
        expected_generation: u64,
        sandbox_base: &Path,
        idle_gate: IdleGate,
        project: &VolumeTargetProject,
    ) -> Result<VolumeTargetAttempt> {
        use ReclaimSkipReason as Skip;
        let refuse = |reason: Skip, name: &'static str| {
            Ok(VolumeTargetAttempt::Refused(
                TerminalTargetAttempt::refused(reason, SandboxReclaimCheck::new(name)),
            ))
        };
        let mut access = PhasedReclaimStore {
            store: Arc::clone(&store),
            pass: Arc::clone(&pass),
        };
        let (target, pinned) = match Self::authenticated_terminal_root(
            &mut access,
            custody_id,
            expected_generation,
            sandbox_base,
            idle_gate,
        )? {
            Ok(authenticated) => authenticated,
            Err(refusal) => return Ok(VolumeTargetAttempt::Refused(refusal)),
        };
        let volume_target = rsid_core::build_volume::worker_target(&target.sandbox_root);
        if !rsid_core::build_volume::worker_target_has_output(&target.sandbox_root) {
            return Ok(VolumeTargetAttempt::NoVolumeTarget);
        }
        let session_project = match access.with_store(|store| store.get_session(target.session_id))
        {
            Some(Ok(session)) => session.and_then(|session| session.project_id),
            Some(Err(error)) => return Err(error),
            None => return refuse(Skip::DurationBudget, "duration_budget"),
        };
        if session_project != Some(project.project_id)
            || !same_repository(&target.canonical_repo_dir, &project.repo)
        {
            return refuse(
                Skip::GitOrRootIdentityRefusal,
                "volume_target_foreign_project",
            );
        }
        if let Some(check) =
            volume_target_integration_refusal(pinned.root_path(), &target.canonical_repo_dir)
        {
            return refuse(Skip::GitOrRootIdentityRefusal, check);
        }
        if let Err((reason, check)) = pinned.ensure_no_process_uses_root_or_target(&volume_target) {
            return Ok(VolumeTargetAttempt::Refused(
                TerminalTargetAttempt::refused(reason, check),
            ));
        }
        match active_owner() {
            Ok(false) => {}
            Ok(true) => return refuse(Skip::ActiveOwner, "in_memory_active_owner"),
            Err(reason) => return refuse(reason, reason.as_str()),
        }
        Ok(VolumeTargetAttempt::Released(VolumeTargetEffect {
            gate: VolumeIntentGate {
                store,
                pass,
                intent: std::sync::Mutex::new(None),
            },
            active_owner,
            custody_id,
            generation: expected_generation,
            allocation_id: target.allocation_id,
            sandbox_base: sandbox_base.to_path_buf(),
            sandbox_root: target.sandbox_root,
            volume_target,
            finished_worker: idle_gate == IdleGate::FinishedWorker,
        }))
    }
}

impl VolumeTargetEffect {
    pub fn sandbox_root(&self) -> &Path {
        &self.sandbox_root
    }

    fn custody_unchanged(&self, store: &Store) -> std::result::Result<(), ReclaimSkipReason> {
        if (self.active_owner)()? {
            return Err(ReclaimSkipReason::ActiveOwner);
        }
        let owned = store
            .reclaim_terminal_target_locked(self.custody_id, self.generation)
            .map_err(|_| ReclaimSkipReason::CustodyOrGenerationDrift)?
            .is_some_and(|target| {
                target.owner_session_id == target.session_id
                    && target.validated_generation == self.generation
                    && target.allocation_id == self.allocation_id
                    && target.sandbox_root == self.sandbox_root
            });
        if !owned {
            return Err(ReclaimSkipReason::CustodyOrGenerationDrift);
        }
        if self.finished_worker
            && !store
                .finished_worker_target_reclaimable(self.custody_id, self.generation)
                .map_err(|_| ReclaimSkipReason::CustodyOrGenerationDrift)?
        {
            return Err(ReclaimSkipReason::LiveConsumer);
        }
        Ok(())
    }

    fn no_detached_consumer(&self) -> bool {
        crate::sandbox::target_reclaim::with_reclaim_pass_state(&self.gate.pass, || {
            PinnedSandboxRoot::open(&self.sandbox_base, &self.sandbox_root, self.allocation_id)
                .is_ok_and(|pinned| {
                    pinned
                        .ensure_no_process_uses_root_or_target(&self.volume_target)
                        .is_ok()
                })
        })
    }
}

impl QuarantineGate for VolumeTargetEffect {
    fn stage(&self) -> bool {
        self.gate.stage()
    }

    fn delete(&self) -> bool {
        self.gate.delete()
    }

    fn complete(&self) -> bool {
        self.gate.complete()
    }
}

impl VolumeTargetFence for VolumeTargetEffect {
    // #7868: the durable Prepared gate refuses every custody transition and effect while the proofs run before the rename.
    fn authorize(&self, device: u64, inode: u64) -> Option<String> {
        let mut held = self.gate.held();
        if held.is_some() {
            return None;
        }
        let prepared = self.gate.with_store(|store| {
            let _root = crate::store::sandbox_custody::try_lock_custody_root(self.custody_id)
                .ok_or(ReclaimSkipReason::RootBusy)?;
            self.custody_unchanged(store)?;
            for epoch in 0..MAX_TARGET_EPOCH_PROBES {
                let store_device =
                    crate::store::target_reclaim_sweep::store_target_device(device, epoch)
                        .ok_or(ReclaimSkipReason::TargetIdentityChanged)?;
                let result = store
                    .prepare_target_reclaim_intent(
                        self.custody_id,
                        self.generation,
                        store_device,
                        inode,
                    )
                    .map_err(|_| ReclaimSkipReason::CustodyOrGenerationDrift)?;
                if let Some(gate) = prepared_gate(result) {
                    return gate;
                }
            }
            Err(ReclaimSkipReason::TargetIdentityChanged)
        });
        let Some(Ok(intent)) = prepared else {
            return None;
        };
        let slot = intent.slot_name.clone();
        *held = Some(intent);
        drop(held);
        if self.no_detached_consumer() {
            return Some(slot);
        }
        self.abandon();
        None
    }

    // #7868: the last proof before the rename: the gate is still this Prepared row and custody is unchanged.
    fn recheck(&self) -> bool {
        let Some(intent) = self.gate.held().clone() else {
            return false;
        };
        let fenced = self.gate.with_store(|store| {
            let _root = crate::store::sandbox_custody::try_lock_custody_root(self.custody_id)
                .ok_or(ReclaimSkipReason::RootBusy)?;
            let current = store
                .target_reclaim_intent(self.custody_id, self.generation)
                .map_err(|_| ReclaimSkipReason::CustodyOrGenerationDrift)?;
            if current.as_ref() != Some(&intent) || intent.state != IntentState::Prepared {
                return Err(ReclaimSkipReason::CustodyOrGenerationDrift);
            }
            self.custody_unchanged(store)
        });
        matches!(fenced, Some(Ok(()))) && self.no_detached_consumer()
    }

    // #7868: only a Prepared gate is abandoned, and only before any rename: it ends with no filesystem effect.
    fn abandon(&self) {
        let Some(intent) = self
            .gate
            .held()
            .take_if(|intent| intent.state == IntentState::Prepared)
        else {
            return;
        };
        let abandoned = self
            .gate
            .with_store(|store| store.abandon_target_reclaim_intent(&intent, "volume_target_kept"));
        if !matches!(abandoned, Some(Ok(()))) {
            tracing::warn!(
                custody_id = %self.custody_id,
                generation = self.generation,
                "Build-volume target reclaim gate left for intent recovery"
            );
        }
    }
}

fn is_prepared(intent: &TargetReclaimIntent) -> bool {
    intent.state == IntentState::Prepared
}

// #7868: only a Prepared row fences custody and new effects, so a gate in any later state authorizes nothing.
fn prepared_gate(
    result: PrepareTargetReclaimIntentResult,
) -> Option<
    std::result::Result<crate::store::target_reclaim_sweep::TargetReclaimIntent, ReclaimSkipReason>,
> {
    match result {
        PrepareTargetReclaimIntentResult::Active(intent) if is_prepared(&intent) => {
            Some(Ok(intent))
        }
        PrepareTargetReclaimIntentResult::Active(_) => Some(Err(ReclaimSkipReason::StageConflict)),
        PrepareTargetReclaimIntentResult::Terminal(_) => None,
        PrepareTargetReclaimIntentResult::SuccessorReservationPending => {
            Some(Err(ReclaimSkipReason::CustodyOrGenerationDrift))
        }
    }
}

fn same_repository(recorded: &Path, project: &Path) -> bool {
    matches!(
        (std::fs::canonicalize(recorded), std::fs::canonicalize(project)),
        (Ok(recorded), Ok(project)) if recorded == project
    )
}

// #7868: a private clone's own origin/rolling is stale and worker-writable; ancestry is read in the hub repository.
fn volume_target_integration_refusal(root: &Path, canonical_repo: &Path) -> Option<&'static str> {
    let Some(head) = git_output(root, ["rev-parse", "--verify", "HEAD^{commit}"])
        .filter(|head| !head.is_empty() && head.bytes().all(|byte| byte.is_ascii_hexdigit()))
    else {
        return Some("volume_target_head_unreadable");
    };
    let clean = git_output(
        root,
        [
            "--no-optional-locks",
            "status",
            "--porcelain",
            "--untracked-files=normal",
        ],
    )
    .is_some_and(|status| status.is_empty());
    if !clean {
        return Some("volume_target_worktree_dirty");
    }
    let landed = git_command(canonical_repo)
        .args([
            "merge-base",
            "--is-ancestor",
            head.as_str(),
            "refs/remotes/origin/rolling",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    (!landed).then_some("volume_target_head_not_on_rolling")
}

#[cfg(test)]
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
mod tests {
    use super::{prepared_gate, same_repository, volume_target_integration_refusal};
    use std::path::Path;

    fn git(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args([
                "-c",
                "user.email=v7868@example.invalid",
                "-c",
                "user.name=V7868",
            ])
            .args(args)
            .current_dir(dir)
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?} in {}", dir.display());
    }

    fn commit(dir: &Path, file: &str) {
        std::fs::write(dir.join(file), file).unwrap();
        git(dir, &["add", file]);
        git(dir, &["commit", "-q", "-m", file]);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn integration_is_read_in_the_hub_repository_on_a_clean_worktree_7868() {
        let temp = tempfile::tempdir().unwrap();
        let hub = temp.path().join("hub");
        std::fs::create_dir(&hub).unwrap();
        git(&hub, &["init", "-q", "-b", "main"]);
        commit(&hub, "base.txt");
        let worker = temp.path().join("worker");
        git(
            &hub,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "worker",
                worker.to_str().unwrap(),
            ],
        );

        assert_eq!(
            volume_target_integration_refusal(&worker, &hub),
            Some("volume_target_head_not_on_rolling"),
            "no rolling ref proves nothing"
        );
        git(&hub, &["update-ref", "refs/remotes/origin/rolling", "HEAD"]);
        assert_eq!(volume_target_integration_refusal(&worker, &hub), None);

        std::fs::write(worker.join("notes.txt"), "uncommitted\n").unwrap();
        assert_eq!(
            volume_target_integration_refusal(&worker, &hub),
            Some("volume_target_worktree_dirty")
        );
        std::fs::remove_file(worker.join("notes.txt")).unwrap();
        commit(&worker, "unlanded.txt");
        assert_eq!(
            volume_target_integration_refusal(&worker, &hub),
            Some("volume_target_head_not_on_rolling")
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn a_private_clones_own_rolling_ref_is_not_integration_7868() {
        let temp = tempfile::tempdir().unwrap();
        let hub = temp.path().join("hub");
        std::fs::create_dir(&hub).unwrap();
        git(&hub, &["init", "-q", "-b", "main"]);
        commit(&hub, "base.txt");
        git(&hub, &["update-ref", "refs/remotes/origin/rolling", "HEAD"]);
        let clone = temp.path().join("clone");
        git(
            temp.path(),
            &["clone", "-q", hub.to_str().unwrap(), "clone"],
        );
        commit(&clone, "local.txt");
        git(
            &clone,
            &["update-ref", "refs/remotes/origin/rolling", "HEAD"],
        );
        assert_eq!(
            volume_target_integration_refusal(&clone, &hub),
            Some("volume_target_head_not_on_rolling")
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn the_project_is_the_canonical_repository_path_7868() {
        let temp = tempfile::tempdir().unwrap();
        let rsi = temp.path().join("rsi");
        let other = temp.path().join("other");
        std::fs::create_dir(&rsi).unwrap();
        std::fs::create_dir(&other).unwrap();
        std::os::unix::fs::symlink(&rsi, temp.path().join("alias")).unwrap();
        assert!(same_repository(&temp.path().join("alias"), &rsi));
        assert!(!same_repository(&other, &rsi));
        assert!(!same_repository(&temp.path().join("missing"), &rsi));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn only_a_prepared_gate_authorizes_a_volume_target_7868() {
        use crate::store::target_reclaim_sweep::{
            PrepareTargetReclaimIntentResult as Result, TargetReclaimIntent,
            TargetReclaimIntentState as State,
        };
        use rsi_common::sandbox_storage::SandboxBuildCacheReclaimSkipReason as Skip;
        let prepared_at = chrono::Utc::now();
        let intent = |state| TargetReclaimIntent {
            schedule_id: 1,
            custody_id: uuid::Uuid::from_u128(7868),
            generation: 1,
            allocation_id: uuid::Uuid::from_u128(7869),
            bucket: 0,
            slot_name: "slot".to_owned(),
            expected_device: 1,
            expected_inode: 2,
            state,
            row_version: 1,
            prepared_at,
        };
        assert_eq!(
            prepared_gate(Result::Active(intent(State::Prepared))),
            Some(Ok(intent(State::Prepared)))
        );
        for state in [State::Staged, State::Deleting] {
            assert_eq!(
                prepared_gate(Result::Active(intent(state))),
                Some(Err(Skip::StageConflict)),
                "{state:?}"
            );
        }
        assert_eq!(
            prepared_gate(Result::SuccessorReservationPending),
            Some(Err(Skip::CustodyOrGenerationDrift))
        );
    }
}
