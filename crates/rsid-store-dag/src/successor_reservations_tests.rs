//! #9161: the master-successor reservation lifecycle, its V92 ledger and its commit fences.

use crate::Store;
use crate::error::DaemonError;
use crate::prelude::SuccessorReservationStore;
use crate::successor_reservations::{digest, now_string, successor_test_fail_next_commit};
use chrono::Utc;
use rsi_common::agent_coordination::{AgentReserveSuccessorRequestV1, AgentSuccessorStateV1};
use rsi_common::types::{
    SandboxCleanupState, SandboxKind, Session, SessionKind, SessionProvider, SessionStatus,
};
use rsid_store::store::sandbox_custody::{CustodyCause, NewCustodyRoot, SessionCustodyBinding};
use rsid_store::store::successor_reservations::{
    AgentSuccessorCommitFault, AgentSuccessorLaunchIds, AgentSuccessorReservation,
    AgentSuccessorReservationIds, ClaimAgentSuccessorOutcome, RESERVATION_SELECT,
    ReserveAgentSuccessorOutcome,
};
use rsid_store::test_support::make_test_session;
use rusqlite::{Transaction, TransactionBehavior, params};
use uuid::Uuid;

struct World {
    store: Store,
    epic_id: Uuid,
    predecessor_id: Uuid,
    reservation_ids: AgentSuccessorReservationIds,
    request: AgentReserveSuccessorRequestV1,
}

fn world_at(path: Option<&std::path::Path>) -> World {
    let store = path
        .map(Store::open)
        .unwrap_or_else(Store::open_in_memory)
        .unwrap();
    let mut epic = make_test_session();
    epic.id = Uuid::new_v4();
    epic.session_kind = SessionKind::Epic;
    epic.status = SessionStatus::Completed;
    epic.project_id = None;
    epic.parent_id = None;
    epic.lead_session_id = None;
    store.insert_session(&epic).unwrap();

    let mut predecessor = make_test_session();
    predecessor.id = Uuid::new_v4();
    predecessor.session_kind = SessionKind::Task;
    predecessor.provider = SessionProvider::Codex;
    predecessor.status = SessionStatus::Running;
    predecessor.project_id = None;
    predecessor.parent_id = Some(epic.id);
    predecessor.lead_session_id = None;
    predecessor.agent_role = Some("Reviewer".into());
    predecessor.epic_spawn_ordinal = Some(7);
    store.insert_session(&predecessor).unwrap();
    store
        .set_lead_session(epic.id, Some(predecessor.id))
        .unwrap();

    World {
        store,
        epic_id: epic.id,
        predecessor_id: predecessor.id,
        reservation_ids: AgentSuccessorReservationIds {
            reservation_id: Uuid::new_v4(),
            candidate_session_id: Uuid::new_v4(),
            transition_id: Uuid::new_v4(),
        },
        request: AgentReserveSuccessorRequestV1 {
            kind: SessionKind::Task,
            model: Some("gpt-6-astra".into()),
            effort: Some("high".into()),
            query: "continue the master program".into(),
            topology_node: Some("implement".into()),
            iteration: Some(2),
            tags: Some(vec!["successor".into()]),
            idempotency_key: "master-baton-1".into(),
        },
    }
}

fn reserve(world: &World) -> AgentSuccessorReservation {
    match world
        .store
        .reserve_agent_successor(world.predecessor_id, &world.request, world.reservation_ids)
        .unwrap()
    {
        ReserveAgentSuccessorOutcome::Reserved(record) => record,
        ReserveAgentSuccessorOutcome::Replayed(_) => panic!("first reservation replayed"),
    }
}

fn claim(world: &World) -> (AgentSuccessorReservation, AgentSuccessorLaunchIds) {
    let reserved = reserve(world);
    world
        .store
        .update_session_status(world.predecessor_id, SessionStatus::Completed)
        .unwrap();
    let ids = AgentSuccessorLaunchIds {
        launch_attempt_id: Uuid::new_v4(),
        model_invocation_id: Uuid::new_v4(),
        transition_id: Uuid::new_v4(),
    };
    let ClaimAgentSuccessorOutcome::Claimed(record) = world
        .store
        .claim_agent_successor_launch(reserved.reservation_id, reserved.state_version, ids)
        .unwrap()
    else {
        panic!("settled predecessor did not claim");
    };
    (record, ids)
}

fn candidate_custody_binding(candidate: &mut Session) -> SessionCustodyBinding {
    let sandbox_root = std::path::PathBuf::from(format!("/tmp/{}", candidate.id));
    let sandbox_branch = format!("seed/{}", candidate.id.simple());
    candidate.sandbox_kind = Some(SandboxKind::GitWorktree);
    candidate.sandbox_root = Some(sandbox_root.clone());
    candidate.sandbox_branch = Some(sandbox_branch.clone());
    candidate.sandbox_cleanup_state = Some(SandboxCleanupState::Live);
    SessionCustodyBinding::New(NewCustodyRoot {
        custody_id: Uuid::new_v4(),
        canonical_repo_dir: candidate.working_dir.to_string_lossy().to_string(),
        sandbox_root: sandbox_root.to_string_lossy().to_string(),
        sandbox_branch,
        repository_identity: format!("/tmp/test-git-common-{}", candidate.id),
        source_commit: "a".repeat(40),
        cause: CustodyCause::FreshLaunch,
    })
}

fn binding_custody_id(binding: &SessionCustodyBinding) -> Uuid {
    match binding {
        SessionCustodyBinding::New(root) => root.custody_id,
        _ => panic!("successor fixture requires a New binding"),
    }
}

fn assert_candidate_custody(world: &World, candidate_id: Uuid, custody_id: Uuid) {
    let custody = world
        .store
        .live_custody_for_session(candidate_id)
        .expect("candidate live custody");
    assert_eq!(custody.custody_id, custody_id);
    assert_eq!(custody.allocation_session_id, candidate_id);
    assert_eq!(custody.allocation_id, candidate_id);
    assert_eq!(custody.owner_session_id, candidate_id);
    assert_eq!(custody.generation, 1);

    let exact_witness: i64 = world
        .store
        .conn
        .query_row(
            "SELECT count(*)
             FROM sessions s
             JOIN sandbox_custody_roots r ON r.custody_id=s.sandbox_custody_id
             JOIN sandbox_custody_events e ON e.custody_id=r.custody_id AND e.sequence=1
             JOIN session_execution_projections p ON p.session_id=s.id
             WHERE s.id=?1 AND r.custody_id=?2
               AND s.working_dir=r.canonical_repo_dir
               AND s.sandbox_root=r.sandbox_root
               AND s.sandbox_branch=r.sandbox_branch
               AND r.state='live' AND r.owner_session_id=s.id AND r.generation=1
               AND r.validation_state='verified' AND r.validated_generation=1
               AND e.event_kind='allocated' AND e.cause='fresh_launch'
               AND e.from_generation IS NULL AND e.to_generation=1
               AND e.from_owner_session_id IS NULL AND e.to_owner_session_id=s.id
               AND p.execution_state='live_sandboxed' AND p.freshness='verified'
               AND p.effective_cwd=r.sandbox_root AND p.custody_id=r.custody_id
               AND p.custody_generation=1 AND p.error_code IS NULL",
            params![candidate_id.to_string(), custody_id.to_string()],
            |row| row.get(0),
        )
        .expect("load exact successor custody witness");
    assert_eq!(exact_witness, 1);
}

fn install_candidate(world: &mut World, record: &AgentSuccessorReservation) {
    let invocation_id = record.model_invocation_id.unwrap();
    let frozen = record.inherited_launch().unwrap();
    let mut candidate = make_test_session();
    candidate.id = record.candidate_session_id;
    candidate.session_kind = record.candidate_kind;
    candidate.status = SessionStatus::Running;
    candidate.project_id = None;
    candidate.parent_id = Some(record.epic_id);
    candidate.continued_from = Some(record.predecessor_session_id);
    candidate.provider = SessionProvider::Codex;
    candidate.agent_role = frozen.agent_role;
    candidate.epic_spawn_ordinal = frozen.epic_spawn_ordinal;
    let binding = candidate_custody_binding(&mut candidate);
    world
        .store
        .insert_session_with_custody(&candidate, binding)
        .unwrap();
    world
        .store
        .conn
        .execute(
            "INSERT INTO model_invocations
             (id,purpose,invocation_kind,foreground,paid_risk,admission_status,status,trigger_source,session_id,created_at)
             VALUES(?1,'agent.reserve_successor','orchestration','foreground','paid','admitted','running','agent_reserve_successor',?2,?3)",
            params![
                invocation_id.to_string(),
                candidate.id.to_string(),
                now_string(),
            ],
        )
        .unwrap();
    world
        .store
        .set_session_model_invocation(candidate.id, Some(invocation_id))
        .unwrap();
}

fn install_boundary_invocation(
    world: &World,
    record: &AgentSuccessorReservation,
) -> (Session, SessionCustodyBinding) {
    let invocation_id = record.model_invocation_id.unwrap();
    world
        .store
        .conn
        .execute(
            "INSERT INTO model_invocations
             (id,purpose,invocation_kind,foreground,paid_risk,admission_status,status,trigger_source,session_id,created_at)
             VALUES(?1,'agent.reserve_successor','orchestration','foreground','paid','admitted','running','agent_reserve_successor',?2,?3)",
            params![
                invocation_id.to_string(),
                record.candidate_session_id.to_string(),
                now_string(),
            ],
        )
        .unwrap();
    let frozen = record.inherited_launch().unwrap();
    let mut candidate = make_test_session();
    candidate.id = record.candidate_session_id;
    candidate.session_kind = record.candidate_kind;
    candidate.status = SessionStatus::Starting;
    candidate.project_id = frozen.project_id;
    candidate.parent_id = Some(record.epic_id);
    candidate.continued_from = Some(record.predecessor_session_id);
    candidate.provider = frozen.provider().unwrap();
    candidate.working_dir = std::path::PathBuf::from(frozen.working_dir);
    candidate.query = record.request.query.clone();
    candidate.model = record.request.model.clone().or(frozen.model);
    candidate.effort = record.request.effort.clone().or(frozen.effort);
    candidate.agent_role = frozen.agent_role;
    candidate.epic_spawn_ordinal = frozen.epic_spawn_ordinal;
    candidate.tags = record.request.tags.clone().unwrap_or(frozen.tags);
    candidate.tag = candidate.tags.first().cloned().unwrap_or_default();
    candidate.topology_node_id = record.request.topology_node.clone();
    candidate.topology_iteration = record.request.iteration.unwrap_or(0);
    let binding = candidate_custody_binding(&mut candidate);
    (candidate, binding)
}

/// A predecessor publishes exactly one continuation. A different
/// idempotency key is a second baton, not a retry, and is refused; the
/// exact key still replays its own receipt, and a `failed` reservation
/// releases the predecessor so ordinary rotation stays available.
#[test]
fn successor_reserve_admits_one_continuation_per_predecessor() {
    let world = world_at(None);
    let first = reserve(&world);

    let mut second_request = world.request.clone();
    second_request.idempotency_key = "master-baton-2".into();
    second_request.query = "continue the master program again".into();
    let refusal = world
        .store
        .reserve_agent_successor(
            world.predecessor_id,
            &second_request,
            AgentSuccessorReservationIds {
                reservation_id: Uuid::new_v4(),
                candidate_session_id: Uuid::new_v4(),
                transition_id: Uuid::new_v4(),
            },
        )
        .expect_err("a second baton under a new key must be refused");
    assert!(
        format!("{refusal}").contains(&format!(
            "agent_successor_predecessor_already_continued:{}:{}",
            world.predecessor_id, first.reservation_id
        )),
        "refusal must name the predecessor and its one reservation: {refusal}"
    );

    let replay = world
        .store
        .reserve_agent_successor(
            world.predecessor_id,
            &world.request,
            AgentSuccessorReservationIds {
                reservation_id: Uuid::new_v4(),
                candidate_session_id: Uuid::new_v4(),
                transition_id: Uuid::new_v4(),
            },
        )
        .expect("the exact key still replays");
    let ReserveAgentSuccessorOutcome::Replayed(replayed) = replay else {
        panic!("exact retry allocated a second reservation");
    };
    assert_eq!(replayed.reservation_id, first.reservation_id);

    assert_eq!(
        world
            .store
            .find_agent_successors_by_predecessor(world.predecessor_id)
            .unwrap()
            .into_iter()
            .map(|record| record.reservation_id)
            .collect::<Vec<_>>(),
        vec![first.reservation_id],
        "the predecessor keeps exactly one reservation"
    );

    // Settling that one reservation releases the predecessor: a failed
    // baton transferred no authority and must not disable rotation, or a
    // fresh retry, for the rest of the session's life.
    world
        .store
        .update_session_status(world.predecessor_id, SessionStatus::Completed)
        .unwrap();
    let launch_ids = AgentSuccessorLaunchIds {
        launch_attempt_id: Uuid::new_v4(),
        model_invocation_id: Uuid::new_v4(),
        transition_id: Uuid::new_v4(),
    };
    let ClaimAgentSuccessorOutcome::Claimed(launching) = world
        .store
        .claim_agent_successor_launch(first.reservation_id, first.state_version, launch_ids)
        .unwrap()
    else {
        panic!("claim did not launch");
    };
    world
        .store
        .settle_agent_successor_failed(
            launching.reservation_id,
            launching.state_version,
            launch_ids.launch_attempt_id,
            Uuid::new_v4(),
            "provider failed before establishment",
            "successor_failed",
        )
        .unwrap();
    let retry_ids = AgentSuccessorReservationIds {
        reservation_id: Uuid::new_v4(),
        candidate_session_id: Uuid::new_v4(),
        transition_id: Uuid::new_v4(),
    };
    let ReserveAgentSuccessorOutcome::Reserved(retry) = world
        .store
        .reserve_agent_successor(world.predecessor_id, &second_request, retry_ids)
        .expect("a settled reservation releases the predecessor")
    else {
        panic!("fresh post-failure reservation replayed");
    };
    assert_eq!(retry.reservation_id, retry_ids.reservation_id);
}

#[test]
fn successor_reserve_replay_conflict_and_no_auth_writes() {
    let world = world_at(None);
    let record = reserve(&world);
    assert_eq!(record.epic_id, world.epic_id);
    assert_eq!(record.expected_lead_generation, 2);
    assert_eq!(record.state_version, 1);
    assert_eq!(record.receipt(false).deduplicated, false);
    let inherited = record.inherited_launch().unwrap();
    assert_eq!(inherited.agent_role.as_deref(), Some("Reviewer"));
    assert_eq!(inherited.epic_spawn_ordinal, Some(7));

    let replay = world
        .store
        .reserve_agent_successor(
            world.predecessor_id,
            &world.request,
            AgentSuccessorReservationIds {
                reservation_id: Uuid::new_v4(),
                candidate_session_id: Uuid::new_v4(),
                transition_id: Uuid::new_v4(),
            },
        )
        .unwrap();
    let ReserveAgentSuccessorOutcome::Replayed(replayed) = replay else {
        panic!("exact retry allocated a second reservation");
    };
    assert_eq!(replayed.reservation_id, record.reservation_id);
    assert!(replayed.receipt(true).deduplicated);

    let mut changed = world.request.clone();
    changed.query.push_str(" changed");
    let error = world
        .store
        .reserve_agent_successor(
            world.predecessor_id,
            &changed,
            AgentSuccessorReservationIds {
                reservation_id: Uuid::new_v4(),
                candidate_session_id: Uuid::new_v4(),
                transition_id: Uuid::new_v4(),
            },
        )
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("agent_successor_idempotency_conflict")
    );

    let mut non_lead = make_test_session();
    non_lead.id = Uuid::new_v4();
    non_lead.session_kind = SessionKind::Task;
    non_lead.project_id = None;
    non_lead.parent_id = Some(world.epic_id);
    world.store.insert_session(&non_lead).unwrap();
    assert!(
        world
            .store
            .reserve_agent_successor(
                non_lead.id,
                &world.request,
                AgentSuccessorReservationIds {
                    reservation_id: Uuid::new_v4(),
                    candidate_session_id: Uuid::new_v4(),
                    transition_id: Uuid::new_v4(),
                },
            )
            .is_err()
    );
    let count: i64 = world
        .store
        .conn
        .query_row(
            "SELECT count(*) FROM agent_successor_reservations",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1, "authorization failure wrote a reservation");
}

#[test]
fn successor_v92_ledger_rejects_noncanonical_values_and_invalid_state_shapes() {
    let world = world_at(None);
    let digest = format!("sha256:{}", "a".repeat(64));
    let timestamp = "2026-08-23T12:34:56.123456789Z";
    let insert_reservation = |reservation_id: &str,
                              caller_digest: &str,
                              state: &str,
                              launch_attempt_id: Option<&str>,
                              model_invocation_id: Option<&str>,
                              evidence_json: Option<&str>,
                              evidence_digest: Option<&str>,
                              terminal_reason: Option<&str>,
                              safe_error_class: Option<&str>,
                              reserved_at: &str| {
        world.store.conn.execute(
            "INSERT INTO agent_successor_reservations
             (reservation_id,predecessor_session_id,epic_id,candidate_session_id,
              caller_key_digest,request_json,request_fingerprint,candidate_kind,
              inherited_launch_json,expected_lead_session_id,expected_lead_generation,
              state,state_version,launch_attempt_id,model_invocation_id,
              establishment_evidence_json,establishment_digest,terminal_reason,
              safe_error_class,reserved_at,updated_at)
             VALUES(?1,?2,?3,?4,?5,'{}',?6,'Task','{}',?2,2,?7,1,?8,?9,
                    ?10,?11,?12,?13,?14,?14)",
            params![
                reservation_id,
                world.predecessor_id.to_string(),
                world.epic_id.to_string(),
                Uuid::new_v4().to_string(),
                caller_digest,
                digest,
                state,
                launch_attempt_id,
                model_invocation_id,
                evidence_json,
                evidence_digest,
                terminal_reason,
                safe_error_class,
                reserved_at,
            ],
        )
    };

    for result in [
        insert_reservation(
            "00000000-0000-0000-0000-00000000000g",
            &digest,
            "reserved",
            None,
            None,
            None,
            None,
            None,
            None,
            timestamp,
        ),
        insert_reservation(
            &Uuid::new_v4().to_string(),
            &format!("sha256:{}", "g".repeat(64)),
            "reserved",
            None,
            None,
            None,
            None,
            None,
            None,
            timestamp,
        ),
        insert_reservation(
            &Uuid::new_v4().to_string(),
            &digest,
            "reserved",
            None,
            None,
            None,
            None,
            None,
            None,
            "2026-99-23T12:34:56.123456789Z",
        ),
        insert_reservation(
            &Uuid::new_v4().to_string(),
            &digest,
            "reserved",
            Some(&Uuid::new_v4().to_string()),
            Some(&Uuid::new_v4().to_string()),
            None,
            None,
            None,
            None,
            timestamp,
        ),
        insert_reservation(
            &Uuid::new_v4().to_string(),
            &digest,
            "committed",
            Some(&Uuid::new_v4().to_string()),
            Some(&Uuid::new_v4().to_string()),
            None,
            None,
            None,
            None,
            timestamp,
        ),
    ] {
        assert!(result.is_err(), "malformed V92 reservation was admitted");
    }

    let reserved = reserve(&world);
    let malformed_transition = world.store.conn.execute(
        "INSERT INTO agent_successor_transitions
         (transition_id,reservation_id,state_version,from_state,to_state,authority_digest,
          launch_attempt_id,model_invocation_id,reason,created_at)
         VALUES(?1,?2,2,'reserved','launching',?3,?4,?5,NULL,?6)",
        params![
            Uuid::new_v4().to_string(),
            reserved.reservation_id.to_string(),
            format!("sha256:{}", "g".repeat(64)),
            Uuid::new_v4().to_string(),
            Uuid::new_v4().to_string(),
            timestamp,
        ],
    );
    assert!(
        malformed_transition.is_err(),
        "malformed V92 transition digest was admitted"
    );
}

#[test]
fn successor_v92_ledger_rejects_disconnected_aggregate_and_transition_rows() {
    let timestamp = "2099-08-23T12:34:56.123456789Z";
    let authority_digest = format!("sha256:{}", "a".repeat(64));

    let world = world_at(None);
    let reserved = reserve(&world);
    let tx = Transaction::new_unchecked(&world.store.conn, TransactionBehavior::Immediate).unwrap();
    tx.execute(
        "INSERT INTO agent_successor_reservations
         SELECT ?1,predecessor_session_id,epic_id,?2,?3,request_json,
                request_fingerprint,candidate_kind,inherited_launch_json,
                expected_lead_session_id,expected_lead_generation,state,state_version,
                launch_attempt_id,model_invocation_id,establishment_evidence_json,
                establishment_digest,published_at,terminal_reason,safe_error_class,
                reserved_at,updated_at
         FROM agent_successor_reservations WHERE reservation_id=?4",
        params![
            Uuid::new_v4().to_string(),
            Uuid::new_v4().to_string(),
            format!("sha256:{}", "b".repeat(64)),
            reserved.reservation_id.to_string(),
        ],
    )
    .unwrap();
    assert!(
        tx.commit().is_err(),
        "reservation without its initial transition committed"
    );

    let world = world_at(None);
    let reserved = reserve(&world);
    let tx = Transaction::new_unchecked(&world.store.conn, TransactionBehavior::Immediate).unwrap();
    tx.execute(
        "UPDATE agent_successor_reservations
         SET state='failed',state_version=2,terminal_reason='hostile',
             safe_error_class='hostile',updated_at=?1
         WHERE reservation_id=?2",
        params![timestamp, reserved.reservation_id.to_string()],
    )
    .unwrap();
    assert!(
        tx.commit().is_err(),
        "aggregate without its current transition committed"
    );

    let reject_launch_transition =
        |state_version: i64, mismatch_attempt: bool, mismatch_invocation: bool| {
            let world = world_at(None);
            let reserved = reserve(&world);
            let aggregate_attempt = Uuid::new_v4();
            let aggregate_invocation = Uuid::new_v4();
            let tx = Transaction::new_unchecked(&world.store.conn, TransactionBehavior::Immediate)
                .unwrap();
            tx.execute(
                "UPDATE agent_successor_reservations
                 SET state='launching',state_version=2,launch_attempt_id=?1,
                     model_invocation_id=?2,updated_at=?3
                 WHERE reservation_id=?4",
                params![
                    aggregate_attempt.to_string(),
                    aggregate_invocation.to_string(),
                    timestamp,
                    reserved.reservation_id.to_string(),
                ],
            )
            .unwrap();
            let transition_attempt = mismatch_attempt
                .then(Uuid::new_v4)
                .unwrap_or(aggregate_attempt);
            let transition_invocation = mismatch_invocation
                .then(Uuid::new_v4)
                .unwrap_or(aggregate_invocation);
            let result = tx.execute(
                "INSERT INTO agent_successor_transitions
                 (transition_id,reservation_id,state_version,from_state,to_state,
                  authority_digest,launch_attempt_id,model_invocation_id,reason,created_at)
                 VALUES(?1,?2,?3,'reserved','launching',?4,?5,?6,NULL,?7)",
                params![
                    Uuid::new_v4().to_string(),
                    reserved.reservation_id.to_string(),
                    state_version,
                    authority_digest,
                    transition_attempt.to_string(),
                    transition_invocation.to_string(),
                    timestamp,
                ],
            );
            result
        };

    let result = reject_launch_transition(3, false, false);
    assert!(
        result.is_err(),
        "disconnected transition version was admitted"
    );
    let result = reject_launch_transition(2, true, false);
    assert!(result.is_err(), "mismatched launch attempt was admitted");
    let result = reject_launch_transition(2, false, true);
    assert!(result.is_err(), "mismatched model invocation was admitted");

    let world = world_at(None);
    let reserved = reserve(&world);
    let tx = Transaction::new_unchecked(&world.store.conn, TransactionBehavior::Immediate).unwrap();
    tx.execute(
        "UPDATE agent_successor_reservations
         SET state='failed',state_version=2,terminal_reason='hostile',
             safe_error_class='hostile',updated_at=?1
         WHERE reservation_id=?2",
        params![timestamp, reserved.reservation_id.to_string()],
    )
    .unwrap();
    let result = tx.execute(
        "INSERT INTO agent_successor_transitions
         (transition_id,reservation_id,state_version,from_state,to_state,
          authority_digest,launch_attempt_id,model_invocation_id,reason,created_at)
         VALUES(?1,?2,2,'launching','failed',?3,NULL,NULL,'hostile',?4)",
        params![
            Uuid::new_v4().to_string(),
            reserved.reservation_id.to_string(),
            authority_digest,
            timestamp,
        ],
    );
    assert!(result.is_err(), "disconnected from-state was admitted");

    let world = world_at(None);
    let reserved = reserve(&world);
    let attempt = Uuid::new_v4();
    let invocation = Uuid::new_v4();
    let tx = Transaction::new_unchecked(&world.store.conn, TransactionBehavior::Immediate).unwrap();
    tx.execute(
        "UPDATE agent_successor_reservations
         SET state='launching',state_version=2,launch_attempt_id=?1,
             model_invocation_id=?2,updated_at=?3
         WHERE reservation_id=?4",
        params![
            attempt.to_string(),
            invocation.to_string(),
            timestamp,
            reserved.reservation_id.to_string(),
        ],
    )
    .unwrap();
    let result = tx.execute(
        "INSERT INTO agent_successor_transitions
         (transition_id,reservation_id,state_version,from_state,to_state,
          authority_digest,launch_attempt_id,model_invocation_id,reason,created_at)
         VALUES(?1,?2,2,'reserved','failed',?3,?4,?5,'hostile',?6)",
        params![
            Uuid::new_v4().to_string(),
            reserved.reservation_id.to_string(),
            authority_digest,
            attempt.to_string(),
            invocation.to_string(),
            timestamp,
        ],
    );
    assert!(result.is_err(), "disconnected to-state was admitted");

    let world = world_at(None);
    let (launching, _) = claim(&world);
    assert!(
        world
            .store
            .conn
            .execute(
                "UPDATE agent_successor_reservations SET launch_attempt_id=?1
                 WHERE reservation_id=?2",
                params![
                    Uuid::new_v4().to_string(),
                    launching.reservation_id.to_string()
                ],
            )
            .is_err(),
        "current aggregate was detached from its transition"
    );
}

#[test]
fn successor_claim_waits_for_settlement_and_is_exactly_once() {
    let world = world_at(None);
    let reserved = reserve(&world);
    let ids = AgentSuccessorLaunchIds {
        launch_attempt_id: Uuid::new_v4(),
        model_invocation_id: Uuid::new_v4(),
        transition_id: Uuid::new_v4(),
    };
    assert!(matches!(
        world
            .store
            .claim_agent_successor_launch(reserved.reservation_id, 1, ids)
            .unwrap(),
        ClaimAgentSuccessorOutcome::NotReady(_)
    ));
    assert_eq!(
        world
            .store
            .get_agent_successor(reserved.reservation_id)
            .unwrap()
            .unwrap()
            .state_version,
        1
    );

    for status in [
        SessionStatus::Completed,
        SessionStatus::Failed,
        SessionStatus::Interrupted,
        SessionStatus::Archived,
        SessionStatus::Deleted,
    ] {
        let world = world_at(None);
        let reserved = reserve(&world);
        world
            .store
            .update_session_status(world.predecessor_id, status)
            .unwrap();
        let ids = AgentSuccessorLaunchIds {
            launch_attempt_id: Uuid::new_v4(),
            model_invocation_id: Uuid::new_v4(),
            transition_id: Uuid::new_v4(),
        };
        assert!(matches!(
            world
                .store
                .claim_agent_successor_launch(reserved.reservation_id, 1, ids)
                .unwrap(),
            ClaimAgentSuccessorOutcome::Claimed(_)
        ));
        assert!(matches!(
            world
                .store
                .claim_agent_successor_launch(reserved.reservation_id, 1, ids)
                .unwrap(),
            ClaimAgentSuccessorOutcome::Stale(_)
        ));
    }
}

#[test]
fn successor_reservation_preserves_rotation_override_before_provider_effect() {
    let world = world_at(None);
    let disabled_at = Utc::now();
    world
        .store
        .set_session_rotation_disabled_at(world.predecessor_id, Some(disabled_at))
        .unwrap();
    let (launching, ids) = claim(&world);
    assert_eq!(
        launching.inherited_launch().unwrap().rotation_disabled_at,
        Some(disabled_at),
        "reservation must freeze the predecessor's explicit override"
    );

    let (mut candidate, binding) = install_boundary_invocation(&world, &launching);
    assert!(
        world
            .store
            .insert_agent_successor_session_with_custody(
                &launching,
                &candidate,
                ids.model_invocation_id,
                binding.clone(),
            )
            .unwrap_err()
            .to_string()
            .contains("agent_successor_pre_effect_binding_mismatch")
    );
    candidate.rotation_disabled_at = Some(disabled_at);
    world
        .store
        .insert_agent_successor_session_with_custody(
            &launching,
            &candidate,
            ids.model_invocation_id,
            binding,
        )
        .unwrap();
    assert_eq!(
        world
            .store
            .get_session(candidate.id)
            .unwrap()
            .unwrap()
            .rotation_disabled_at,
        Some(disabled_at)
    );
    world
        .store
        .validate_agent_successor_provider_effect_fence(&launching, ids.model_invocation_id)
        .unwrap();
}

#[test]
fn successor_pre_effect_boundary_requires_exact_reservation_and_invocation() {
    let world = world_at(None);
    let (launching, ids) = claim(&world);
    let (candidate, binding) = install_boundary_invocation(&world, &launching);
    let custody_id = binding_custody_id(&binding);

    for non_new in [
        SessionCustodyBinding::Ordinary,
        SessionCustodyBinding::Reuse {
            custody_id: Uuid::new_v4(),
            generation: 1,
            cause: CustodyCause::FreshLaunch,
        },
        SessionCustodyBinding::Transfer {
            custody_id: Uuid::new_v4(),
            from_session_id: launching.predecessor_session_id,
            generation: 1,
            cause: CustodyCause::FreshLaunch,
            origin_session_id: None,
            scheduled_job_id: None,
        },
    ] {
        assert!(
            world
                .store
                .insert_agent_successor_session_with_custody(
                    &launching,
                    &candidate,
                    ids.model_invocation_id,
                    non_new,
                )
                .unwrap_err()
                .to_string()
                .contains("requires a new custody root")
        );
    }

    assert!(
        world
            .store
            .insert_agent_successor_session_with_custody(
                &launching,
                &candidate,
                Uuid::new_v4(),
                binding.clone(),
            )
            .unwrap_err()
            .to_string()
            .contains("agent_successor_pre_effect_binding_mismatch")
    );
    assert!(world.store.get_session(candidate.id).unwrap().is_none());

    let mut wrong_topology = candidate.clone();
    wrong_topology.parent_id = None;
    assert!(
        world
            .store
            .insert_agent_successor_session_with_custody(
                &launching,
                &wrong_topology,
                ids.model_invocation_id,
                binding.clone(),
            )
            .unwrap_err()
            .to_string()
            .contains("agent_successor_pre_effect_binding_mismatch")
    );
    assert!(world.store.get_session(candidate.id).unwrap().is_none());

    world
        .store
        .insert_agent_successor_session_with_custody(
            &launching,
            &candidate,
            ids.model_invocation_id,
            binding,
        )
        .unwrap();
    world
        .store
        .validate_agent_successor_provider_effect_fence(&launching, ids.model_invocation_id)
        .unwrap();
    assert_eq!(
        world
            .store
            .session_model_invocation_id(candidate.id)
            .unwrap(),
        Some(ids.model_invocation_id)
    );
    assert_candidate_custody(&world, candidate.id, custody_id);
    let durable_tags: Vec<String> = world
        .store
        .conn
        .prepare("SELECT tag FROM session_tags WHERE session_id=?1 ORDER BY tag")
        .unwrap()
        .query_map([candidate.id.to_string()], |row| row.get(0))
        .unwrap()
        .collect::<std::result::Result<_, _>>()
        .unwrap();
    assert_eq!(durable_tags, candidate.tags);
    assert!(
        world
            .store
            .update_session_parent(candidate.id, None)
            .unwrap_err()
            .to_string()
            .contains("agent_successor_candidate_topology_locked")
    );
    assert!(
        world
            .store
            .update_session_parent(world.predecessor_id, None)
            .unwrap_err()
            .to_string()
            .contains("agent_successor_candidate_topology_locked")
    );
    assert!(
        world
            .store
            .set_lead_session(world.epic_id, Some(candidate.id))
            .unwrap_err()
            .to_string()
            .contains("agent_successor_epic_lead_locked")
    );
    assert!(
        world
            .store
            .clear_lead_session_if_matches(world.predecessor_id)
            .unwrap_err()
            .to_string()
            .contains("agent_successor_epic_lead_locked")
    );
}

#[test]
fn successor_pre_effect_custody_failure_rolls_back_candidate_aggregate() {
    let world = world_at(None);
    let (launching, ids) = claim(&world);
    let (candidate, mut binding) = install_boundary_invocation(&world, &launching);
    let custody_id = binding_custody_id(&binding);
    let SessionCustodyBinding::New(root) = &mut binding else {
        unreachable!("fixture always returns a New binding")
    };
    root.sandbox_branch.push_str("-mismatch");

    let error = world
        .store
        .insert_agent_successor_session_with_custody(
            &launching,
            &candidate,
            ids.model_invocation_id,
            binding,
        )
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("sandbox custody binding session tuple does not match root")
    );

    let partial_rows: (bool, bool, bool, bool, bool) = world
        .store
        .conn
        .query_row(
            "SELECT
               EXISTS(SELECT 1 FROM sessions WHERE id=?1),
               EXISTS(SELECT 1 FROM session_tags WHERE session_id=?1),
               EXISTS(SELECT 1 FROM sandbox_custody_roots WHERE custody_id=?2),
               EXISTS(SELECT 1 FROM sandbox_custody_events WHERE custody_id=?2),
               EXISTS(SELECT 1 FROM session_execution_projections WHERE session_id=?1)",
            params![candidate.id.to_string(), custody_id.to_string()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(partial_rows, (false, false, false, false, false));
    let invocation_exists: bool = world
        .store
        .conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM model_invocations WHERE id=?1)",
            [ids.model_invocation_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(invocation_exists, "the outer saga owns the invocation");
    assert_eq!(
        world
            .store
            .get_agent_successor(launching.reservation_id)
            .unwrap()
            .unwrap()
            .state,
        AgentSuccessorStateV1::Launching
    );
}

#[test]
fn successor_provider_and_commit_fences_refuse_missing_custody() {
    let world = world_at(None);
    let (launching, ids) = claim(&world);
    let (candidate, _binding) = install_boundary_invocation(&world, &launching);
    world.store.insert_session(&candidate).unwrap();
    world
        .store
        .set_session_model_invocation(candidate.id, Some(ids.model_invocation_id))
        .unwrap();
    for tag in &candidate.tags {
        world
            .store
            .conn
            .execute(
                "INSERT INTO session_tags(session_id,tag) VALUES(?1,?2)",
                params![candidate.id.to_string(), tag],
            )
            .unwrap();
    }

    let effect_error = world
        .store
        .validate_agent_successor_provider_effect_fence(&launching, ids.model_invocation_id)
        .unwrap_err();
    assert!(
        effect_error
            .to_string()
            .contains("agent_successor_custody_mismatch")
    );
    let commit_error = world
        .store
        .commit_agent_successor_authority(
            launching.reservation_id,
            launching.state_version,
            ids.launch_attempt_id,
            Uuid::new_v4(),
            &serde_json::json!({"provider":"Codex","live":true}),
        )
        .unwrap_err();
    assert!(
        commit_error
            .to_string()
            .contains("agent_successor_custody_mismatch")
    );
    assert_eq!(
        world
            .store
            .get_session(world.epic_id)
            .unwrap()
            .unwrap()
            .lead_session_id,
        Some(world.predecessor_id)
    );
    assert_eq!(
        world
            .store
            .get_agent_successor(launching.reservation_id)
            .unwrap()
            .unwrap()
            .state,
        AgentSuccessorStateV1::Launching
    );
}

#[test]
fn successor_settlement_and_reconcilable_reads_are_fenced() {
    let world = world_at(None);
    let (launching, ids) = claim(&world);
    let uncertain = world
        .store
        .settle_agent_successor_uncertain(
            launching.reservation_id,
            launching.state_version,
            ids.launch_attempt_id,
            Uuid::new_v4(),
            "provider effect may have crossed the boundary",
            "provider_effect_uncertain",
        )
        .unwrap();
    assert_eq!(uncertain.state, AgentSuccessorStateV1::Uncertain);
    assert!(
        world
            .store
            .settle_agent_successor_failed(
                uncertain.reservation_id,
                uncertain.state_version,
                Uuid::new_v4(),
                Uuid::new_v4(),
                "wrong attempt",
                "wrong_attempt",
            )
            .is_err()
    );
    let failed = world
        .store
        .settle_agent_successor_failed(
            uncertain.reservation_id,
            uncertain.state_version,
            ids.launch_attempt_id,
            Uuid::new_v4(),
            "reconciliation proved absence",
            "provider_absent",
        )
        .unwrap();
    assert_eq!(failed.state, AgentSuccessorStateV1::Failed);
    assert!(
        world
            .store
            .list_reconcilable_agent_successors(None, 1)
            .unwrap()
            .reservations
            .is_empty()
    );
    assert_eq!(
        world
            .store
            .find_agent_successors_by_predecessor(world.predecessor_id)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn successor_authority_commit_is_atomic_and_generation_fenced() {
    let mut world = world_at(None);
    let (launching, ids) = claim(&world);
    install_candidate(&mut world, &launching);
    let committed = world
        .store
        .commit_agent_successor_authority(
            launching.reservation_id,
            launching.state_version,
            ids.launch_attempt_id,
            Uuid::new_v4(),
            &serde_json::json!({"provider":"Codex","live":true}),
        )
        .unwrap();
    assert_eq!(committed.state, AgentSuccessorStateV1::Committed);
    assert_eq!(
        world
            .store
            .get_session(world.epic_id)
            .unwrap()
            .unwrap()
            .lead_session_id,
        Some(committed.candidate_session_id)
    );
    let generation: i64 = world
        .store
        .conn
        .query_row(
            "SELECT generation FROM epic_lead_generations WHERE epic_id=?1",
            [world.epic_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(generation, 3);
    let transitions: i64 = world
        .store
        .conn
        .query_row(
            "SELECT count(*) FROM agent_successor_transitions WHERE reservation_id=?1",
            [committed.reservation_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(transitions, 3);
}

#[test]
fn successor_authority_commit_rejects_aba_and_settles_stale() {
    let mut world = world_at(None);
    let (launching, ids) = claim(&world);
    install_candidate(&mut world, &launching);
    let replacement = Uuid::new_v4();
    world
        .store
        .conn
        .execute(
            "UPDATE sessions SET lead_session_id=?1,updated_at=?2 WHERE id=?3",
            params![
                replacement.to_string(),
                now_string(),
                world.epic_id.to_string()
            ],
        )
        .unwrap();
    world
        .store
        .conn
        .execute(
            "UPDATE sessions SET lead_session_id=?1,updated_at=?2 WHERE id=?3",
            params![
                world.predecessor_id.to_string(),
                now_string(),
                world.epic_id.to_string()
            ],
        )
        .unwrap();
    let error = world
        .store
        .commit_agent_successor_authority(
            launching.reservation_id,
            launching.state_version,
            ids.launch_attempt_id,
            Uuid::new_v4(),
            &serde_json::json!({"provider":"Codex","live":true}),
        )
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("agent_successor_authority_stale")
    );
    assert_eq!(
        world
            .store
            .get_session(world.epic_id)
            .unwrap()
            .unwrap()
            .lead_session_id,
        Some(world.predecessor_id)
    );
    assert_eq!(
        world
            .store
            .get_agent_successor(launching.reservation_id)
            .unwrap()
            .unwrap()
            .state,
        AgentSuccessorStateV1::Failed
    );
}

#[test]
fn successor_authority_failpoints_roll_back_every_atomic_member() {
    for fault in [
        AgentSuccessorCommitFault::AfterAuditInsert,
        AgentSuccessorCommitFault::AfterCandidateValidation,
        AgentSuccessorCommitFault::AfterLeadCas,
        AgentSuccessorCommitFault::AfterAggregateCas,
        AgentSuccessorCommitFault::BeforeCommit,
    ] {
        let mut world = world_at(None);
        let (launching, ids) = claim(&world);
        install_candidate(&mut world, &launching);
        successor_test_fail_next_commit(fault);
        assert!(
            world
                .store
                .commit_agent_successor_authority(
                    launching.reservation_id,
                    launching.state_version,
                    ids.launch_attempt_id,
                    Uuid::new_v4(),
                    &serde_json::json!({"provider":"Codex","live":true}),
                )
                .is_err()
        );
        assert_eq!(
            world
                .store
                .get_session(world.epic_id)
                .unwrap()
                .unwrap()
                .lead_session_id,
            Some(world.predecessor_id),
            "lead changed at {fault:?}"
        );
        assert_eq!(
            world
                .store
                .get_agent_successor(launching.reservation_id)
                .unwrap()
                .unwrap()
                .state,
            AgentSuccessorStateV1::Launching,
            "aggregate changed at {fault:?}"
        );
        let transitions: i64 = world
            .store
            .conn
            .query_row(
                "SELECT count(*) FROM agent_successor_transitions WHERE reservation_id=?1",
                [launching.reservation_id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(transitions, 2, "audit changed at {fault:?}");
    }
}

#[test]
fn successor_identical_concurrent_reserves_converge() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("successor-concurrency.sqlite");
    let world = world_at(Some(&database));
    let predecessor = world.predecessor_id;
    let request = world.request.clone();
    drop(world.store);
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
    let stores = (0..8)
        .map(|_| Store::open(&database).unwrap())
        .collect::<Vec<_>>();
    let handles = stores
        .into_iter()
        .map(|store| {
            let request = request.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                store.reserve_agent_successor(
                    predecessor,
                    &request,
                    AgentSuccessorReservationIds {
                        reservation_id: Uuid::new_v4(),
                        candidate_session_id: Uuid::new_v4(),
                        transition_id: Uuid::new_v4(),
                    },
                )
            })
        })
        .collect::<Vec<_>>();
    let outcomes = handles
        .into_iter()
        .map(|handle| handle.join().unwrap().unwrap())
        .collect::<Vec<_>>();
    let ids = outcomes
        .iter()
        .map(|outcome| match outcome {
            ReserveAgentSuccessorOutcome::Reserved(record)
            | ReserveAgentSuccessorOutcome::Replayed(record) => record.reservation_id,
        })
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(ids.len(), 1);
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| matches!(outcome, ReserveAgentSuccessorOutcome::Reserved(_)))
            .count(),
        1
    );
}

#[test]
fn successor_changed_fingerprint_concurrent_reserves_converge_to_one_conflicts() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory
        .path()
        .join("successor-changed-concurrency.sqlite");
    let world = world_at(Some(&database));
    let predecessor = world.predecessor_id;
    let requests = (0..4)
        .map(|variant| {
            let mut request = world.request.clone();
            request.query = format!("continue the master program variant {variant}");
            request
        })
        .collect::<Vec<_>>();
    let fingerprints = requests
        .iter()
        .map(|request| {
            let request_json = serde_json::to_string(request).unwrap();
            digest(&["agent.successor.request.v1", &request_json])
        })
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(fingerprints.len(), requests.len());
    drop(world.store);

    let barrier = std::sync::Arc::new(std::sync::Barrier::new(requests.len()));
    let handles = requests
        .into_iter()
        .map(|request| {
            let store = Store::open(&database).unwrap();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let request_json = serde_json::to_string(&request).unwrap();
                let fingerprint = digest(&["agent.successor.request.v1", &request_json]);
                let ids = AgentSuccessorReservationIds {
                    reservation_id: Uuid::new_v4(),
                    candidate_session_id: Uuid::new_v4(),
                    transition_id: Uuid::new_v4(),
                };
                barrier.wait();
                let outcome = store.reserve_agent_successor(predecessor, &request, ids);
                (fingerprint, ids, outcome)
            })
        })
        .collect::<Vec<_>>();
    let outcomes = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .collect::<Vec<_>>();

    let winners = outcomes
        .iter()
        .filter_map(|(fingerprint, ids, outcome)| match outcome {
            Ok(ReserveAgentSuccessorOutcome::Reserved(record)) => Some((fingerprint, ids, record)),
            Ok(ReserveAgentSuccessorOutcome::Replayed(_)) | Err(_) => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(winners.len(), 1, "race allocated more than one identity");
    let (winner_fingerprint, winner_ids, winner) = winners[0];
    assert_eq!(winner.reservation_id, winner_ids.reservation_id);
    assert_eq!(winner.candidate_session_id, winner_ids.candidate_session_id);

    let mut conflict_fingerprints = std::collections::HashSet::new();
    for (fingerprint, _, outcome) in &outcomes {
        match outcome {
            Ok(ReserveAgentSuccessorOutcome::Reserved(record)) => {
                assert_eq!(record.reservation_id, winner.reservation_id);
            }
            Ok(ReserveAgentSuccessorOutcome::Replayed(_)) => {
                panic!("distinct request fingerprint replayed the winner")
            }
            Err(DaemonError::InvalidParam(message)) => {
                assert_ne!(fingerprint, winner_fingerprint);
                assert_eq!(
                    message,
                    &format!(
                        "agent_successor_idempotency_conflict:{}",
                        winner.reservation_id
                    )
                );
                conflict_fingerprints.insert(fingerprint);
            }
            Err(error) => panic!("losing fingerprint returned {error:?}"),
        }
    }
    assert_eq!(conflict_fingerprints.len(), outcomes.len() - 1);

    let snapshot = |store: &Store| {
        let aggregate_count: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM agent_successor_reservations",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let record = store
            .get_agent_successor(winner.reservation_id)
            .unwrap()
            .unwrap();
        let transitions = {
            let mut statement = store
                .conn
                .prepare(
                    "SELECT transition_id,reservation_id,state_version,from_state,to_state,
                            authority_digest,launch_attempt_id,model_invocation_id,reason,created_at
                     FROM agent_successor_transitions ORDER BY state_version",
                )
                .unwrap();
            statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, Option<String>>(7)?,
                        row.get::<_, Option<String>>(8)?,
                        row.get::<_, String>(9)?,
                    ))
                })
                .unwrap()
                .collect::<std::result::Result<Vec<_>, _>>()
                .unwrap()
        };
        (aggregate_count, record, transitions)
    };

    let store = Store::open(&database).unwrap();
    let before_reopen = snapshot(&store);
    assert_eq!(before_reopen.0, 1, "race wrote multiple aggregates");
    assert_eq!(before_reopen.1.reservation_id, winner.reservation_id);
    assert_eq!(
        before_reopen.1.candidate_session_id,
        winner.candidate_session_id
    );
    assert_eq!(before_reopen.1.request_fingerprint, *winner_fingerprint);
    assert_eq!(before_reopen.2.len(), 1, "race wrote extra transitions");
    assert_eq!(before_reopen.2[0].0, winner_ids.transition_id.to_string());
    assert_eq!(before_reopen.2[0].1, winner.reservation_id.to_string());
    assert_eq!(before_reopen.2[0].2, 1);
    assert_eq!(before_reopen.2[0].3, None);
    assert_eq!(before_reopen.2[0].4, "reserved");
    drop(store);

    let reopened = Store::open(&database).unwrap();
    let after_reopen = snapshot(&reopened);
    assert_eq!(after_reopen, before_reopen);
}

#[test]
fn reservation_select_copy_matches_rsid_store() {
    assert_eq!(
        crate::successor_reservations::RESERVATION_SELECT,
        RESERVATION_SELECT
    );
}
