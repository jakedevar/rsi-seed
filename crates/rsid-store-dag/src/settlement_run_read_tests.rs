//! #8769: reading a past settlement run by id, its scoping, paging and pruned receipts.

use super::*;
use rsi_common::cohort_settlement::{
    AgentSettlementRootOutcomeV1 as Outcome, SourceWorktreeDispositionV1,
    SourceWorktreeRetainedRootV1, SourceWorktreeSettlementRefusalV1,
};
use rsi_common::harness_manager::ConfigureHarnessManagerRequestV1;
use rsi_common::harness_manager_v2::{
    ConfigureHarnessManagerPolicyRequestV2, ManagerCapabilityV2, ManagerOperatingModeV2,
    ManagerPolicyV2,
};
use rsi_common::types::{Project, SessionStatus};
use rsid_store::store::cohort_settlement::{NewSettlementItem, NewSettlementRun};
use rsid_store::store::sandbox_custody::{CustodyCause, NewCustodyRoot, SessionCustodyBinding};
use rsid_store::test_support::make_test_session;

const IDENTITY: &str = "repo:own";

fn project(store: &Store) -> Uuid {
    let id = Uuid::new_v4();
    let now = chrono::Utc::now();
    store
        .insert_project(&Project {
            id,
            name: id.to_string(),
            path: None,
            description: None,
            color: Project::DEFAULT_COLOR.into(),
            context_files: None,
            created_at: now,
            updated_at: now,
        })
        .unwrap();
    id
}

fn session(store: &Store, project: Uuid) -> Uuid {
    let mut session = make_test_session();
    session.project_id = Some(project);
    let id = session.id;
    store.insert_session(&session).unwrap();
    id
}

fn appoint(store: &Store, project: Uuid, pm: Uuid) {
    let config = store
        .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
            project_id: project,
            session_id: pm,
            epic_ids: None,
            group_ids: vec![],
            expected_row_version: 0,
        })
        .unwrap();
    store
        .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
            project_id: project,
            expected_scope_version: config.row_version,
            expected_policy_version: 0,
            idempotency_key: Uuid::new_v4().to_string(),
            policy: ManagerPolicyV2 {
                mode: ManagerOperatingModeV2::Execute,
                capabilities: vec![ManagerCapabilityV2::StorageControl],
                ..Default::default()
            },
        })
        .unwrap();
}

fn root(store: &mut Store, project: Uuid) -> Uuid {
    let mut session = make_test_session();
    session.project_id = Some(project);
    session.status = SessionStatus::Completed;
    session.working_dir = std::path::PathBuf::from("/tmp/agent-settlement/repo");
    session.sandbox_kind = Some(rsi_common::types::SandboxKind::GitWorktree);
    let sandbox_root = std::path::PathBuf::from(format!("/tmp/agent-settlement/{}", session.id));
    let branch = format!("rsi/{}", session.id);
    session.sandbox_root = Some(sandbox_root.clone());
    session.sandbox_branch = Some(branch.clone());
    session.sandbox_cleanup_state = Some(rsi_common::types::SandboxCleanupState::Live);
    let id = session.id;
    store
        .insert_session_with_custody(
            &session,
            SessionCustodyBinding::New(NewCustodyRoot {
                custody_id: Uuid::new_v4(),
                canonical_repo_dir: "/tmp/agent-settlement/repo".into(),
                sandbox_root: sandbox_root.to_str().unwrap().into(),
                sandbox_branch: branch,
                repository_identity: IDENTITY.into(),
                source_commit: "a".repeat(40),
                cause: CustodyCause::FreshLaunch,
            }),
        )
        .unwrap();
    id
}

fn custody_of(store: &Store, session: Uuid) -> Uuid {
    let id: String = store
        .conn
        .query_row(
            "SELECT sandbox_custody_id FROM sessions WHERE id=?1",
            [session.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    Uuid::parse_str(&id).unwrap()
}

fn item(store: &Store, session: Uuid) -> NewSettlementItem {
    NewSettlementItem {
        session_id: session,
        original_status: "Completed".into(),
        original_updated_at: "2026-01-01T00:00:00.000000000Z".into(),
        custody_id: custody_of(store, session),
        custody_generation: 1,
        canonical_repo_dir: "/tmp/agent-settlement/repo".into(),
        sandbox_root: format!("/tmp/agent-settlement/{session}"),
        sandbox_branch: format!("rsi/{session}"),
        repository_identity: IDENTITY.into(),
        source_ref: format!("refs/heads/rsi/{session}"),
        source_oid: "b".repeat(40),
        target_oid: "a".repeat(40),
        evidence_digest: format!("sha256:{}", "c".repeat(64)),
        clean_state_digest: format!("sha256:{}", "d".repeat(64)),
        reserved_effects: 0,
        active_effects: 0,
        participant_count: 1,
    }
}

fn retained(store: &Store, sequence: u32, session: Uuid) -> SourceWorktreeRetainedRootV1 {
    SourceWorktreeRetainedRootV1 {
        sequence,
        session_id: session,
        custody_id: custody_of(store, session),
        session_status: "Completed".into(),
        sandbox_root: format!("/tmp/agent-settlement/{session}"),
        source_ref: format!("refs/heads/rsi/{session}"),
        disposition: SourceWorktreeDispositionV1::DirtyWorktree,
        diagnostic: Some(format!("dirty {session}")),
    }
}

fn insert_run(store: &mut Store, items: &[Uuid], kept: &[Uuid]) -> Uuid {
    let run_id = Uuid::new_v4();
    let new_items: Vec<_> = items.iter().map(|id| item(store, *id)).collect();
    let retained: Vec<_> = kept
        .iter()
        .enumerate()
        .map(|(sequence, id)| retained(store, sequence as u32, *id))
        .collect();
    store
        .insert_source_worktree_settlement_run(&NewSettlementRun {
            run_id,
            repository_identity: IDENTITY.into(),
            canonical_repo_dir: "/tmp/agent-settlement/repo".into(),
            target_ref: "refs/heads/rolling".into(),
            target_oid: "a".repeat(40),
            plan_digest: format!("sha256:{}", "e".repeat(64)),
            idempotency_key: format!("run-{run_id}"),
            authorization_digest: format!("sha256:{}", "f".repeat(64)),
            request_fingerprint: format!("sha256:{}", "1".repeat(64)),
            observed_count: (items.len() + kept.len()) as u32,
            retained_count: kept.len() as u32,
            items: new_items,
            retained,
        })
        .unwrap();
    run_id
}

fn set_phase(store: &Store, run: Uuid, session: Uuid, phases: &[&str], refusal: Option<&str>) {
    for phase in phases {
        store
            .conn
            .execute(
                "UPDATE source_worktree_settlement_items SET phase=?1, refusal_code=?2,
                        after_observation=?3 WHERE run_id=?4 AND session_id=?5",
                rusqlite::params![
                    phase,
                    refusal.filter(|_| *phase == "refused"),
                    refusal.map(|code| format!("observed {code}")),
                    run.to_string(),
                    session.to_string()
                ],
            )
            .unwrap();
    }
}

fn drop_delete_guards(store: &Store, table: &str) {
    let names: Vec<String> = store
        .conn
        .prepare("SELECT name FROM sqlite_master WHERE type='trigger' AND tbl_name=?1 AND sql LIKE '%BEFORE DELETE%'")
        .unwrap()
        .query_map([table], |row| row.get(0))
        .unwrap()
        .collect::<std::result::Result<_, _>>()
        .unwrap();
    assert!(!names.is_empty());
    for name in names {
        store
            .conn
            .execute_batch(&format!("DROP TRIGGER \"{name}\""))
            .unwrap();
    }
}

struct Fixture {
    store: Store,
    pm: Uuid,
    run: Uuid,
    removed: Uuid,
    failed: Uuid,
    pending: Uuid,
    kept: Uuid,
    foreign: Uuid,
    foreign_pm: Uuid,
    outsider_pm: Uuid,
    worker: Uuid,
}

fn fixture() -> Fixture {
    let mut store = Store::open_in_memory().unwrap();
    let own = project(&store);
    let other = project(&store);
    let outsider = project(&store);
    let pm = session(&store, own);
    let foreign_pm = session(&store, other);
    let outsider_pm = session(&store, outsider);
    let worker = session(&store, own);
    appoint(&store, own, pm);
    appoint(&store, other, foreign_pm);
    appoint(&store, outsider, outsider_pm);
    let removed = root(&mut store, own);
    let failed = root(&mut store, own);
    let pending = root(&mut store, own);
    let kept = root(&mut store, own);
    let foreign = root(&mut store, other);
    let run = insert_run(&mut store, &[removed, failed, pending], &[kept, foreign]);
    set_phase(
        &store,
        run,
        removed,
        &["worktree_removed", "branch_removed", "settled"],
        None,
    );
    set_phase(
        &store,
        run,
        failed,
        &["refused"],
        Some("worktree_remove_failed"),
    );
    for session in [removed, kept, foreign] {
        let custody = custody_of(&store, session);
        store
            .tombstone_custody_root(custody, 1, CustodyCause::Purge)
            .unwrap();
    }
    Fixture {
        store,
        pm,
        run,
        removed,
        failed,
        pending,
        kept,
        foreign,
        foreign_pm,
        outsider_pm,
        worker,
    }
}

#[test]
fn a_covered_seat_pages_every_roots_outcome_of_a_past_run_by_id() {
    let f = fixture();
    let page = |after, limit| {
        f.store
            .agent_source_worktree_settlement_run_page(f.pm, f.run, after, limit)
            .unwrap()
    };
    let first = page(None, 2);
    assert_eq!(first.run_id, f.run);
    assert_eq!(first.repository_identity, IDENTITY);
    assert_eq!(first.counts.eligible, 3);
    assert!(!first.receipts_pruned);
    assert_eq!(first.next_after_position, Some(1));
    let [removed, failed] = first.roots.as_slice() else {
        panic!("two roots on the first page");
    };
    assert_eq!((removed.position, removed.session_id), (0, f.removed));
    assert_eq!(removed.outcome, Outcome::Removed);
    assert_eq!(
        removed.source_oid.as_ref().unwrap().as_str(),
        "b".repeat(40)
    );
    assert_eq!(removed.source_ref, format!("refs/heads/rsi/{}", f.removed));
    assert!(removed.recorded_at.ends_with('Z'));
    assert_eq!((failed.position, failed.session_id), (1, f.failed));
    assert_eq!(failed.outcome, Outcome::Failed);
    assert_eq!(
        failed.refusal_code,
        Some(SourceWorktreeSettlementRefusalV1::WorktreeRemoveFailed)
    );
    assert_eq!(
        failed.detail.as_deref(),
        Some("observed worktree_remove_failed")
    );

    let second = page(first.next_after_position, 2);
    let positions: Vec<_> = second.roots.iter().map(|root| root.position).collect();
    assert_eq!(positions, vec![2, 3]);
    assert_eq!(second.roots[0].session_id, f.pending);
    assert_eq!(second.roots[0].outcome, Outcome::InProgress);
    assert_eq!(second.roots[1].session_id, f.kept);
    assert_eq!(second.roots[1].outcome, Outcome::Retained);
    assert_eq!(
        second.roots[1].disposition,
        Some(SourceWorktreeDispositionV1::DirtyWorktree)
    );
    assert_eq!(
        second.roots[1].detail.as_deref(),
        Some(format!("dirty {}", f.kept).as_str())
    );
    assert_eq!(second.roots[1].source_oid, None);
    assert_eq!(
        second.next_after_position, None,
        "the one remaining root is the foreign owner's, so no further page is advertised"
    );
    let beyond = page(Some(3), 2);
    assert!(beyond.roots.is_empty() && beyond.next_after_position.is_none());
    let all = page(None, 100);
    assert_eq!(all.next_after_position, None);
    let seen: Vec<_> = all.roots.iter().map(|root| root.session_id).collect();
    assert_eq!(seen, vec![f.removed, f.failed, f.pending, f.kept]);
    assert!(!seen.contains(&f.foreign));
}

#[test]
fn an_unknown_run_and_an_uncovered_cohort_refuse_identically_and_a_seat_sees_only_its_roots() {
    let f = fixture();
    let refusal = |caller, run| {
        let error = f
            .store
            .agent_source_worktree_settlement_run_page(caller, run, None, 10)
            .unwrap_err();
        match error {
            DaemonError::StructuredRpc { data, message, .. } => (message, data),
            other => panic!("typed refusal required: {other}"),
        }
    };
    let unknown = refusal(f.pm, Uuid::new_v4());
    assert_eq!(unknown.0, "storage_control_not_in_scope");
    assert_eq!(refusal(f.outsider_pm, f.run), unknown);
    assert_eq!(refusal(f.outsider_pm, Uuid::new_v4()), unknown);
    for run in [f.run, Uuid::new_v4()] {
        let (message, _) = refusal(f.worker, run);
        assert_eq!(message, "storage_control_not_authorized");
    }
    let mixed = f
        .store
        .agent_source_worktree_settlement_run_page(f.foreign_pm, f.run, None, 100)
        .unwrap();
    let seen: Vec<_> = mixed.roots.iter().map(|root| root.session_id).collect();
    assert_eq!(seen, vec![f.foreign]);
}

#[test]
fn a_run_whose_receipts_were_pruned_says_so_and_is_not_shown_as_empty() {
    let mut store = Store::open_in_memory().unwrap();
    let own = project(&store);
    let pm = session(&store, own);
    appoint(&store, own, pm);
    let first = root(&mut store, own);
    let second = root(&mut store, own);
    let kept = root(&mut store, own);
    let run = insert_run(&mut store, &[first, second], &[kept]);
    let whole = store
        .agent_source_worktree_settlement_run_page(pm, run, None, 10)
        .unwrap();
    assert!(!whole.receipts_pruned);
    assert_eq!(whole.roots.len(), 3);

    drop_delete_guards(&store, "source_worktree_settlement_items");
    store
        .conn
        .execute(
            "DELETE FROM source_worktree_settlement_items WHERE run_id=?1 AND sequence=1",
            [run.to_string()],
        )
        .unwrap();
    let partial = store
        .agent_source_worktree_settlement_run_page(pm, run, None, 10)
        .unwrap();
    assert!(partial.receipts_pruned);
    assert_eq!(
        (
            partial.removal_receipts.expected,
            partial.removal_receipts.present
        ),
        (2, 1)
    );
    assert_eq!(partial.roots.len(), 2);

    drop_delete_guards(&store, "source_worktree_settlement_retained_roots");
    store
        .conn
        .execute(
            "DELETE FROM source_worktree_settlement_items WHERE run_id=?1",
            [run.to_string()],
        )
        .unwrap();
    store
        .conn
        .execute(
            "DELETE FROM source_worktree_settlement_retained_roots WHERE run_id=?1",
            [run.to_string()],
        )
        .unwrap();
    let gone = store
        .agent_source_worktree_settlement_run_page(pm, run, None, 10)
        .unwrap();
    assert!(gone.roots.is_empty());
    assert!(gone.receipts_pruned);
    assert_eq!(gone.counts.eligible, 2);
    assert_eq!(gone.counts.retained, 1);
    assert_eq!(
        (
            gone.removal_receipts.expected,
            gone.removal_receipts.present,
            gone.retained_receipts.expected,
            gone.retained_receipts.present
        ),
        (2, 0, 1, 0)
    );
}

#[test]
fn a_mixed_cohort_never_yields_an_empty_page_with_a_next_cursor() {
    let mut store = Store::open_in_memory().unwrap();
    let own = project(&store);
    let other = project(&store);
    let pm = session(&store, own);
    appoint(&store, own, pm);
    let mine = root(&mut store, own);
    let foreign_a = root(&mut store, other);
    let foreign_b = root(&mut store, other);
    let mine_late = root(&mut store, own);
    let run = insert_run(&mut store, &[mine, foreign_a, foreign_b, mine_late], &[]);
    let first = store
        .agent_source_worktree_settlement_run_page(pm, run, None, 1)
        .unwrap();
    let seen: Vec<_> = first.roots.iter().map(|root| root.session_id).collect();
    assert_eq!(seen, vec![mine]);
    assert_eq!(first.next_after_position, Some(0));
    let second = store
        .agent_source_worktree_settlement_run_page(pm, run, first.next_after_position, 1)
        .unwrap();
    let seen: Vec<_> = second.roots.iter().map(|root| root.session_id).collect();
    assert_eq!(seen, vec![mine_late]);
    assert_eq!(second.next_after_position, None);
}

#[test]
fn a_run_stays_readable_after_every_root_is_tombstoned_and_the_project_has_no_path() {
    let mut store = Store::open_in_memory().unwrap();
    let own = project(&store);
    let outsider = project(&store);
    let pm = session(&store, own);
    let outsider_pm = session(&store, outsider);
    appoint(&store, own, pm);
    appoint(&store, outsider, outsider_pm);
    let removed = root(&mut store, own);
    let kept = root(&mut store, own);
    let run = insert_run(&mut store, &[removed], &[kept]);
    for session in [removed, kept] {
        store
            .tombstone_custody_root(custody_of(&store, session), 1, CustodyCause::Purge)
            .unwrap();
    }
    let page = store
        .agent_source_worktree_settlement_run_page(pm, run, None, 10)
        .unwrap();
    let seen: Vec<_> = page.roots.iter().map(|root| root.session_id).collect();
    assert_eq!(seen, vec![removed, kept]);
    assert!(!page.receipts_pruned);
    let refused = store
        .agent_source_worktree_settlement_run_page(outsider_pm, run, None, 10)
        .unwrap_err();
    assert!(matches!(
        refused,
        DaemonError::StructuredRpc { message, .. } if message == "storage_control_not_in_scope"
    ));
}
