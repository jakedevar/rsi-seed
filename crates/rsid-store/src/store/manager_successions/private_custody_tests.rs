//! #7301 part 2 (work-Mac rsi#244, rsi#266/#267): a manager-requested
//! `succeed_manager` binds a fresh candidate sandbox and checks that it lives in
//! the predecessor's repository. A production allocation is a private-layout
//! clone (#7172) whose recorded repository identity is its own `<root>/.git`,
//! proven to read the hub's object store by its alternates and the hub's
//! `refs/seed/sources/<id>` pin. Two such sandboxes of one hub are one
//! repository; comparing the raw identities refused every such succession
//! `manager_succession_distinct_custody_required`, which the candidate cleanup
//! then reported as `manager_succession_provider_not_started`.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
use super::*;
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
use crate::sandbox::repository_identity::custody_repository;
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
use crate::store::sandbox_custody::{CustodyCause, NewCustodyRoot, SessionCustodyBinding};
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
use rsi_common::harness_manager::ConfigureHarnessManagerRequestV1;
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
use rsi_common::types::{Project, SandboxCleanupState, SandboxKind};
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
use tempfile::TempDir;

/// How a fixture sandbox keeps its git state.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[derive(Clone, Copy)]
enum Layout {
    /// A hub worktree: the identity is the hub's own `.git`.
    Linked,
    /// A private clone of the named hub, pinned there by the daemon.
    Private(&'static str),
    /// A private clone whose alternates name the hub but which the hub never
    /// pinned (a worker-written alternates file proves nothing).
    Unpinned(&'static str),
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
struct World {
    dir: TempDir,
    store: Store,
    project: Uuid,
    owner: Uuid,
    handoff: ManagerCommittedHandoffV2,
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
impl World {
    fn new(predecessor: Layout) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open_test_fixture(&dir.path().join("store.db")).unwrap();
        let project = Uuid::new_v4();
        let now = chrono::Utc::now();
        store
            .insert_project(&Project {
                id: project,
                name: "private custody fixture".into(),
                path: Some(dir.path().join("repo")),
                description: None,
                color: Project::DEFAULT_COLOR.into(),
                context_files: None,
                created_at: now,
                updated_at: now,
            })
            .unwrap();
        let mut session = crate::store::tests::make_test_session();
        session.project_id = Some(project);
        session.working_dir = dir.path().join("repo");
        session.status = SessionStatus::Running;
        session.session_kind = SessionKind::Standard;
        session.parent_id = None;
        session.provider = SessionProvider::Codex;
        session.model = Some("gpt-6-astra".into());
        session.effort = Some("high".into());
        session.cost_usd = None;
        let binding = binding(&dir, &mut session, predecessor);
        store
            .insert_session_with_custody(&session, binding)
            .unwrap();
        store
            .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
                project_id: project,
                session_id: session.id,
                epic_ids: None,
                group_ids: vec![],
                expected_row_version: 0,
            })
            .unwrap();
        store
            .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
                project_id: project,
                expected_scope_version: 1,
                expected_policy_version: 0,
                idempotency_key: "grant".into(),
                policy: ManagerPolicyV2 {
                    mode: ManagerOperatingModeV2::Execute,
                    capabilities: vec![ManagerCapabilityV2::SelfSuccession],
                    max_created_sessions: 3,
                    max_created_containers: 3,
                    max_active_sessions: 1,
                    allowed_launches: vec![launch()],
                    ..Default::default()
                },
            })
            .unwrap();
        Self {
            dir,
            store,
            project,
            owner: session.id,
            handoff: ManagerCommittedHandoffV2 {
                source_commit: "a".repeat(40),
                relative_path: "handoff.md".into(),
                blob_oid: "b".repeat(40),
            },
        }
    }

    /// Enqueue, claim after a checked drain and admit one `succeed_manager`.
    fn admitted(&self) -> ManagerSuccessionClaim {
        let config = self
            .store
            .get_harness_manager(self.project)
            .unwrap()
            .unwrap();
        let grant = self
            .store
            .get_harness_manager_policy(self.project)
            .unwrap()
            .unwrap();
        let request = AgentManagerControlRequestV2::new(
            ManagerFenceV2 {
                scope_version: config.row_version,
                policy_version: grant.row_version,
            },
            "succeed".into(),
            ManagerActionV2::SucceedManager {
                expected: self
                    .store
                    .manager_succession_observation(self.owner)
                    .unwrap()
                    .expected,
                launch: launch(),
                handoff: self.handoff.clone(),
            },
        );
        let source = self.store.get_session(self.owner).unwrap().unwrap();
        let custody = self.store.live_custody_for_session(self.owner).unwrap();
        let proof = VerifiedManagerHandoff::from_authenticated_source(
            &source,
            &self.handoff,
            Some(&custody),
        )
        .unwrap();
        let receipt = self
            .store
            .enqueue_manager_succession(self.owner, &request, &proof)
            .unwrap();
        self.store
            .update_session_status(self.owner, SessionStatus::Completed)
            .unwrap();
        let action = self
            .store
            .claim_manager_action(Uuid::new_v4())
            .unwrap()
            .unwrap();
        assert_eq!(action.id(), receipt.operation_id);
        let claim = self.store.claim_manager_succession(&action).unwrap();
        let row = self.store.get_session(self.owner).unwrap().unwrap();
        let drained = ManagerPredecessorSettledWitness::after_checked_drain(
            &row,
            claim.reservation.frozen.predecessor_invocation_id,
            claim.action.boot_id,
        )
        .unwrap();
        let claim = self
            .store
            .record_manager_succession_predecessor_settled(&claim, &drained)
            .unwrap();
        let tx =
            Transaction::new_unchecked(&self.store.conn, TransactionBehavior::Immediate).unwrap();
        let r = &claim.reservation;
        tx.execute("INSERT INTO model_invocations(id,purpose,invocation_kind,foreground,paid_risk,admission_status,status,provider,model,effort,trigger_source,session_id,project_id,parent_invocation_id,dedup_key,request_fingerprint,created_at) VALUES(?1,'session.rotate.child','session_lifecycle','foreground','paid_capable','admitted','running','Codex',?2,?3,'manager_self_succession',?4,?5,?6,?7,?8,?9)",params![r.model_invocation_id.to_string(),r.frozen.launch.model,r.frozen.launch.effort,r.candidate_session_id.to_string(),r.project_id.to_string(),r.frozen.predecessor_invocation_id.map(|id|id.to_string()),r.invocation_dedup_key(),r.invocation_fingerprint().unwrap(),now()]).unwrap();
        let claim = self
            .store
            .record_manager_succession_admission_on(&claim)
            .unwrap();
        tx.commit().unwrap();
        claim
    }

    /// Insert the candidate in a fresh sandbox of `layout`, as the successor
    /// launch does, and record its custody on the succession.
    fn bind(
        &mut self,
        claim: &ManagerSuccessionClaim,
        layout: Layout,
    ) -> Result<ManagerSuccessionClaim> {
        let root = &claim.reservation;
        let mut candidate = self
            .store
            .get_session(root.predecessor_session_id)
            .unwrap()
            .unwrap();
        candidate.id = root.candidate_session_id;
        candidate.status = SessionStatus::Starting;
        candidate.continued_from = Some(root.predecessor_session_id);
        candidate.rotation_depth += 1;
        candidate.model = Some(root.frozen.launch.model.clone());
        candidate.effort = root.frozen.launch.effort.clone();
        let binding = binding(&self.dir, &mut candidate, layout);
        self.store
            .insert_direct_session_with_custody_and_invocation(
                &candidate,
                binding,
                root.model_invocation_id,
            )
            .unwrap();
        self.store.record_manager_succession_candidate_bound(claim)
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
fn launch() -> ManagerLaunchChoiceV2 {
    ManagerLaunchChoiceV2 {
        provider: SessionProvider::Codex,
        model: "gpt-6-astra".into(),
        effort: Some("medium".into()),
    }
}

/// The canonical `.git` of hub `name` under the fixture directory.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
fn hub_git(dir: &TempDir, name: &str) -> PathBuf {
    let git = dir.path().join(name).join(".git");
    std::fs::create_dir_all(git.join("objects")).unwrap();
    std::fs::canonicalize(git).unwrap()
}

/// A custody binding for `row` in a sandbox named by its id, with the
/// repository identity production records for `layout`.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
fn binding(dir: &TempDir, row: &mut Session, layout: Layout) -> SessionCustodyBinding {
    let root = dir.path().join(row.id.to_string());
    std::fs::create_dir_all(&root).unwrap();
    let identity = match layout {
        Layout::Linked => hub_git(dir, "repo"),
        Layout::Private(hub) | Layout::Unpinned(hub) => {
            let hub = hub_git(dir, hub);
            if matches!(layout, Layout::Private(_)) {
                let pin = hub.join(rsid_core::sandbox_git::source_pin_ref(row.id));
                std::fs::create_dir_all(pin.parent().unwrap()).unwrap();
                std::fs::write(&pin, format!("{}\n", "a".repeat(40))).unwrap();
            }
            let info = root.join(".git/objects/info");
            std::fs::create_dir_all(&info).unwrap();
            std::fs::write(
                info.join("alternates"),
                format!("{}\n", hub.join("objects").display()),
            )
            .unwrap();
            std::fs::canonicalize(root.join(".git")).unwrap()
        }
    };
    row.sandbox_root = Some(root.clone());
    row.sandbox_branch = Some(format!("seed/{}", row.id));
    row.sandbox_kind = Some(SandboxKind::GitWorktree);
    row.sandbox_cleanup_state = Some(SandboxCleanupState::Live);
    SessionCustodyBinding::New(NewCustodyRoot {
        custody_id: Uuid::new_v4(),
        canonical_repo_dir: dir.path().join("repo").to_string_lossy().into_owned(),
        sandbox_root: root.to_string_lossy().into_owned(),
        sandbox_branch: row.sandbox_branch.clone().unwrap(),
        repository_identity: identity.to_string_lossy().into_owned(),
        source_commit: "a".repeat(40),
        cause: CustodyCause::FreshLaunch,
    })
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
fn publication(claim: &ManagerSuccessionClaim) -> ManagerSuccessionPublicationWitness {
    let r = &claim.reservation;
    ManagerSuccessionPublicationWitness::after_provider_established(
        r.candidate_session_id,
        r.model_invocation_id,
        r.launch_attempt_id,
        claim.action.boot_id,
    )
    .unwrap()
}

/// The reported failure: a private-layout seat succeeds into a private sibling
/// of the same hub, through the provider effect claim and publication.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn a_private_layout_seat_succeeds_into_a_private_sibling_of_its_hub_7301() {
    let mut w = World::new(Layout::Private("repo"));
    let claim = w.admitted();
    let bound = w.bind(&claim, Layout::Private("repo")).unwrap();
    let candidate = bound.reservation.candidate_custody.clone().unwrap();
    assert_eq!(
        candidate.owner_session_id,
        bound.reservation.candidate_session_id
    );
    // The recorded identities are each sandbox's own `.git` (what the old
    // raw-equality check compared and refused); both belong to the one hub.
    let predecessor = bound
        .reservation
        .frozen
        .predecessor_custody
        .clone()
        .unwrap();
    assert_ne!(
        predecessor.repository_identity,
        candidate.repository_identity
    );
    assert_eq!(
        custody_repository(&predecessor.repository_identity),
        custody_repository(&candidate.repository_identity)
    );
    let claimed = w
        .store
        .claim_manager_succession_provider_effect(&bound)
        .unwrap();
    let published = w
        .store
        .commit_manager_succession(&claimed, &publication(&claimed))
        .unwrap();
    assert_eq!(published.state, ManagerActionStateV2::Succeeded);
    assert_eq!(
        w.store
            .get_harness_manager(w.project)
            .unwrap()
            .unwrap()
            .current_session_id,
        Some(bound.reservation.candidate_session_id)
    );
}

/// A seat still in a pre-#7172 hub worktree succeeds into a private clone of
/// that hub.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn a_linked_seat_succeeds_into_a_private_clone_of_its_hub_7301() {
    let mut w = World::new(Layout::Linked);
    let claim = w.admitted();
    let bound = w.bind(&claim, Layout::Private("repo")).unwrap();
    w.store
        .claim_manager_succession_provider_effect(&bound)
        .unwrap();
}

/// The repository check still holds: a private clone of another hub, or one the
/// hub never pinned, is refused before the provider boundary.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn a_candidate_outside_the_predecessor_hub_is_still_refused_7301() {
    for layout in [Layout::Private("other-repo"), Layout::Unpinned("repo")] {
        let mut w = World::new(Layout::Private("repo"));
        let claim = w.admitted();
        let error = w.bind(&claim, layout).unwrap_err().to_string();
        assert!(
            error.contains("manager_succession_distinct_custody_required"),
            "{error}"
        );
    }
}

/// #7335: a successor refused before the provider started settles
/// `manager_successor_provider_not_started`, and its receipt still names the
/// gate that refused (the outcome the settlement replaces).
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn a_provider_not_started_settlement_keeps_the_refusing_gate_7335() {
    let mut w = World::new(Layout::Private("repo"));
    let claim = w.admitted();
    w.bind(&claim, Layout::Private("other-repo")).unwrap_err();
    let refusal = "manager_succession_distinct_custody_required";
    let finished = w
        .store
        .finish_manager_action(&claim.action, ManagerActionStateV2::Uncertain, refusal)
        .unwrap();
    assert_eq!(finished.outcome.as_deref(), Some(refusal));
    let root = w
        .store
        .manager_succession(claim.reservation.operation_id)
        .unwrap()
        .unwrap();
    assert_eq!(root.state, ManagerRootState::CleanupRequired);
    w.store
        .complete_model_invocation(
            root.model_invocation_id,
            &crate::model_control::InvocationCompletion {
                error_class: Some("manager_succession_provider_not_started".into()),
                ..Default::default()
            },
        )
        .unwrap();
    w.store
        .set_session_terminal_status(
            root.candidate_session_id,
            SessionStatus::Failed,
            "manager_succession_provider_not_started",
        )
        .unwrap();
    let settled = w
        .store
        .settle_manager_succession(
            &root,
            &ManagerSuccessionCleanupWitness::after_provider_not_started(&root).unwrap(),
        )
        .unwrap();
    assert_eq!(settled.state, ManagerActionStateV2::Failed);
    assert_eq!(
        settled.outcome.as_deref(),
        Some("manager_successor_provider_not_started")
    );
    assert_eq!(settled.outcome_detail.as_deref(), Some(refusal));
}
