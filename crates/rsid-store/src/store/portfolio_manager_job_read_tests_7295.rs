//! #7295: a live portfolio seat reads a covered project's manager-seat job and gains nothing else.

use super::*;
use rsi_common::agent_jobs::{AgentJobResultV1, JobState};
use rsi_common::harness_manager::ConfigureHarnessManagerRequestV1;
use rsi_common::portfolio_nodes::RevokePortfolioNodeRequestV1;

/// #7295: a bare `configure_harness_manager` seat has no Epic above it, like the reported case.
fn pm_seat(store: &Store, project: Uuid) -> Uuid {
    let pm = session(store, Some(project));
    appoint_pm_seat(store, project, pm)
}

fn appoint_pm_seat(store: &Store, project: Uuid, pm: Uuid) -> Uuid {
    let version = store
        .get_harness_manager(project)
        .unwrap()
        .map_or(0, |config| config.row_version);
    store
        .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
            project_id: project,
            session_id: pm,
            epic_ids: None,
            group_ids: Vec::new(),
            expected_row_version: version,
        })
        .unwrap();
    pm
}

fn rotate_pm_seat(store: &Store, project: Uuid, predecessor: Uuid) -> Uuid {
    let successor = Uuid::new_v4();
    let mut row = test_session(successor, PathBuf::from("/tmp/portfolio"));
    row.project_id = Some(project);
    row.continued_from = Some(predecessor);
    row.rotation_depth = store
        .get_session(predecessor)
        .unwrap()
        .unwrap()
        .rotation_depth
        + 1;
    store.insert_session(&row).unwrap();
    store
        .conn
        .execute(
            "UPDATE sessions SET status='Archived' WHERE id=?1",
            [predecessor.to_string()],
        )
        .unwrap();
    assert!(
        store
            .record_harness_manager_rotation(predecessor, successor)
            .unwrap()
    );
    successor
}

fn project_job(store: &Store, owner: Uuid, project: Uuid) -> Uuid {
    let mut new = job(owner, None);
    new.project_id = Some(project);
    store.insert_agent_job(&new, chrono::Utc::now()).unwrap();
    new.id
}

fn reads(store: &Store, caller: Uuid, id: Uuid) -> bool {
    store
        .get_agent_job_for_reader(caller, id, false)
        .unwrap()
        .is_some()
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_portfolio_seat_reads_a_covered_projects_manager_seat_job_7295() {
    let store = Store::open_in_memory().unwrap();
    let (a, b, c) = (
        project(&store, "A"),
        project(&store, "B"),
        project(&store, "C"),
    );
    let seat = session(&store, None);
    let root = create(&store, &control_root(seat, a, "root-a")).unwrap();
    let mut widened = edit_of(&root, "root-ab");
    widened.project_ids = vec![a, b];
    create(&store, &widened).unwrap();
    let pm_a = pm_seat(&store, a);
    let pm_c = pm_seat(&store, c);
    let build = project_job(&store, pm_a, a);
    let foreign = project_job(&store, pm_c, c);

    // #7295: the reported failure, where the manager control scope answers nothing.
    assert!(
        store
            .manager_session_control_scope(seat, pm_a, false)
            .unwrap()
            .is_none()
    );
    assert!(reads(&store, seat, build));
    assert!(!reads(&store, pm_a, foreign), "a PM reads no other project");

    // #7295: read only, so the log window, the list and the watch reach stay closed.
    assert!(
        store
            .get_agent_job_for_log_reader(seat, build, false)
            .unwrap()
            .is_none()
    );
    let listed: Vec<Uuid> = store
        .list_agent_jobs_for_reader(seat, 100)
        .unwrap()
        .into_iter()
        .map(|row| row.job.id)
        .collect();
    assert!(!listed.contains(&build), "{listed:?}");
    assert!(!store.job_watchable_by(seat, build).unwrap());

    // #7295: coverage, not placement, decides, so B is in reach with no Epic above it.
    let pm_b = pm_seat(&store, b);
    let test_job = project_job(&store, pm_b, b);
    assert!(reads(&store, seat, test_job));

    // #7295: a published rotation predecessor of the seat stays in reach too.
    let settled = project_job(&store, pm_a, a);
    store
        .settle_agent_job(
            settled,
            JobState::Succeeded,
            &AgentJobResultV1::default(),
            false,
            chrono::Utc::now(),
        )
        .unwrap();
    let successor = rotate_pm_seat(&store, a, pm_a);
    assert!(reads(&store, seat, settled));
    assert!(reads(&store, seat, build), "a predecessor's row too");
    let current = project_job(&store, successor, a);
    assert!(reads(&store, seat, current));
    // #7295: a settled job of the live holder is still read only, never watchable.
    store
        .settle_agent_job(
            current,
            JobState::Succeeded,
            &AgentJobResultV1::default(),
            false,
            chrono::Utc::now(),
        )
        .unwrap();
    assert!(reads(&store, seat, current));
    assert!(
        !store.job_watchable_by(seat, current).unwrap(),
        "the read carries no watch"
    );

    // #7295: the kind allowlist holds, so a landing job of the same seat stays out of reach.
    let mut landing = job(successor, None);
    landing.project_id = Some(a);
    landing.params = serde_json::from_value(serde_json::json!({
        "kind": "landing",
        "accepted": "0123456789abcdef0123456789abcdef01234567"
    }))
    .unwrap();
    store
        .insert_agent_job(&landing, chrono::Utc::now())
        .unwrap();
    assert!(!reads(&store, seat, landing.id), "a landing job");

    // #1236: a sibling node's seat is out of reach even as a covered project's live PM.
    let d = project(&store, "D");
    let sibling = session(&store, Some(b));
    create(&store, &control_root(sibling, d, "root-d")).unwrap();
    assert_eq!(appoint_pm_seat(&store, b, sibling), sibling);
    let sibling_job = project_job(&store, sibling, b);
    assert!(reads(&store, sibling, sibling_job), "its own job");
    assert!(
        !reads(&store, seat, sibling_job),
        "a sibling node's seat stays out of reach"
    );

    // #7295: a superseded seat reads nothing and its successor reads.
    let other = create(&store, &control_root(session(&store, None), c, "root-c-2")).unwrap();
    let other_seat = other.grant.seat_session_id;
    assert!(reads(&store, other_seat, foreign));
    let promoted = successor_of(&store, other_seat);
    assert!(store.transfer_global_seat(other_seat, promoted).unwrap());
    assert!(!reads(&store, other_seat, foreign), "the superseded seat");
    assert!(reads(&store, promoted, foreign));

    // #7295: a revoked seat reads nothing.
    let e = project(&store, "E");
    let pm_e = pm_seat(&store, e);
    let e_job = project_job(&store, pm_e, e);
    let revoked = create(&store, &control_root(session(&store, None), e, "root-e")).unwrap();
    assert!(reads(&store, revoked.grant.seat_session_id, e_job));
    store
        .revoke_portfolio_node(&RevokePortfolioNodeRequestV1 {
            node_id: revoked.node_id,
            expected_grant_version: revoked.grant.grant_version,
            expected_authority_epoch: revoked.authority_epoch,
            idempotency_key: "revoke-e".into(),
        })
        .unwrap();
    assert!(
        !reads(&store, revoked.grant.seat_session_id, e_job),
        "the revoked seat"
    );
}

/// #7295: an archived appointment anchor with no published successor is nobody's predecessor.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn an_archived_manager_seat_without_a_successor_grants_nothing_7295() {
    let store = Store::open_in_memory().unwrap();
    let a = project(&store, "A");
    let seat = session(&store, None);
    create(&store, &control_root(seat, a, "root-a")).unwrap();
    let pm = pm_seat(&store, a);
    let verification = project_job(&store, pm, a);
    assert!(
        store
            .manager_session_control_scope(seat, pm, false)
            .unwrap()
            .is_none()
    );
    assert!(reads(&store, seat, verification), "the live holder");

    store
        .conn
        .execute(
            "UPDATE sessions SET status='Archived' WHERE id=?1",
            [pm.to_string()],
        )
        .unwrap();
    assert!(store.global_live_manager(a).unwrap().is_none());
    assert!(
        !reads(&store, seat, verification),
        "an archived seat with no successor is not a predecessor"
    );
}
