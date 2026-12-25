//! #7552: the portfolio-seat path of `AgentReserveSuccessor`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::{cap_rotation_blocked, reserve_portfolio_seat_rotation};
use crate::config::{Config, RuntimeConfig};
use crate::store::Store;
use crate::store::context_settings::CapState;
use chrono::{DateTime, Utc};
use rsi_common::agent_coordination::{
    AgentPortfolioRotationStateV1, AgentReserveSuccessorRequestV1, AgentSuccessorSeatV1,
};
use rsi_common::daemon_handoff::CoordinatorSeatV1;
use rsi_common::global_manager::ConfigureGlobalManagerRequestV1;
use rsi_common::harness_manager_v2::{
    ManagerCapabilityV2, ManagerLaunchChoiceV2, ManagerOperatingModeV2, ManagerPolicyV2,
};
use rsi_common::types::{Project, Session, SessionKind, SessionProvider, SessionStatus};
use rsid_store::test_support::test_session;
use uuid::Uuid;

const WINDOW: u64 = 1_000_000;

fn at() -> DateTime<Utc> {
    "2026-11-21T20:40:00.000000000Z".parse().unwrap()
}

/// The seat's window and its persisted fill: 30%, below any cap.
fn window(_: &Session) -> (u64, Option<f64>) {
    (WINDOW, Some(30.0))
}

fn session(store: &Store, project: Option<Uuid>) -> Session {
    let mut row = test_session(Uuid::new_v4(), "/tmp/issue-7552".into());
    row.project_id = project;
    row.status = SessionStatus::Running;
    row.provider = SessionProvider::Claude;
    row.model = Some("claude-opus-5-5".into());
    store.insert_session(&row).unwrap();
    row
}

/// A global seat with a grant over one project.
fn global_seat(store: &Store) -> Session {
    let project = Uuid::new_v4();
    store
        .insert_project(&Project {
            id: project,
            name: "GM 7552".into(),
            path: None,
            description: None,
            color: Project::DEFAULT_COLOR.into(),
            context_files: None,
            created_at: at(),
            updated_at: at(),
        })
        .unwrap();
    let seat = session(store, Some(project));
    store
        .configure_global_manager(
            &ConfigureGlobalManagerRequestV1 {
                session_id: seat.id,
                project_ids: vec![project],
                allowed_launches: vec![ManagerLaunchChoiceV2 {
                    provider: SessionProvider::Claude,
                    model: "claude-opus-5-5".into(),
                    effort: Some("high".into()),
                }],
                project_policy: ManagerPolicyV2 {
                    mode: ManagerOperatingModeV2::Execute,
                    capabilities: vec![ManagerCapabilityV2::WorkPlan],
                    ..ManagerPolicyV2::default()
                },
                expected_grant_version: 0,
                idempotency_key: format!("grant-7552-{}", seat.id),
            },
            "operator:test",
        )
        .unwrap();
    seat
}

fn request(key: &str) -> AgentReserveSuccessorRequestV1 {
    AgentReserveSuccessorRequestV1 {
        kind: SessionKind::Task,
        model: None,
        effort: None,
        query: "Pass the global seat before the hub deploy".into(),
        topology_node: None,
        iteration: None,
        tags: None,
        idempotency_key: key.into(),
    }
}

fn config() -> std::sync::Arc<RuntimeConfig> {
    let config = RuntimeConfig::from_config(&Config::default());
    config
        .context_rotation_enabled
        .store(true, std::sync::atomic::Ordering::Relaxed);
    config
}

#[test]
fn a_session_without_a_portfolio_seat_takes_the_epic_path() {
    let store = Store::open_in_memory().unwrap();
    let worker = session(&store, None);
    let outcome = reserve_portfolio_seat_rotation(
        &store,
        worker.id,
        &request("k"),
        Some(&*config()),
        window,
        at(),
    )
    .unwrap();
    assert_eq!(outcome, None);
}

#[test]
fn a_global_seat_queues_one_voluntary_rotation_and_replays_it() {
    let store = Store::open_in_memory().unwrap();
    let seat = global_seat(&store);
    let config = config();
    let reserve = |req: AgentReserveSuccessorRequestV1| {
        reserve_portfolio_seat_rotation(&store, seat.id, &req, Some(&*config), window, at())
    };
    let first = reserve(request("a")).unwrap().expect("portfolio receipt");
    assert_eq!(first.seat, AgentSuccessorSeatV1::Portfolio);
    assert_eq!(first.state, AgentPortfolioRotationStateV1::Queued);
    assert_eq!(first.predecessor_session_id, seat.id);
    assert_eq!(
        first.node_id,
        store
            .portfolio_node_for_seat(seat.id)
            .unwrap()
            .map(|n| n.node_id)
    );
    assert!(!first.deduplicated);
    assert!(
        first.next_step.starts_with("Queued."),
        "{}",
        first.next_step
    );

    let record = store.get_context_cap_rotation(seat.id).unwrap().unwrap();
    assert_eq!(record.state, CapState::Due);
    assert_eq!(record.seat, CoordinatorSeatV1::GlobalManager);
    assert!(record.voluntary.is_some());
    // 30% of the window, below any cap the operator set.
    assert_eq!(record.measured_tokens, 300_000);
    assert!(record.measured_tokens < record.cap_tokens);

    let replay = reserve(request("a")).unwrap().unwrap();
    assert!(replay.deduplicated);
    assert_eq!(replay.state, AgentPortfolioRotationStateV1::Queued);
    // Another key while the rotation is pending returns it: one successor.
    let other = reserve(request("b")).unwrap().unwrap();
    assert!(other.deduplicated);
    let mut changed = request("a");
    changed.query = "a different reason".into();
    let conflict = reserve(changed).unwrap_err().to_string();
    assert!(
        conflict.contains("agent_successor_idempotency_conflict"),
        "{conflict}"
    );
    assert_eq!(
        store.get_context_cap_rotation(seat.id).unwrap().unwrap(),
        record
    );

    let mut record = record;
    record.rotation_id = Some("rotation-a".into());
    record.successor = Some(Uuid::from_u128(1));
    for (persisted, expected) in [
        (CapState::Rotating, AgentPortfolioRotationStateV1::Rotating),
        (CapState::Rotated, AgentPortfolioRotationStateV1::Rotated),
        (CapState::Cleared, AgentPortfolioRotationStateV1::Cleared),
    ] {
        record.state = persisted;
        record.reason = None;
        store.set_context_cap_rotation(seat.id, &record).unwrap();
        let replay = reserve(request("a")).unwrap().unwrap();
        assert_eq!(replay.state, expected);
        assert_eq!(replay.rotation_id, record.rotation_id);
        assert_eq!(replay.successor_session_id, record.successor);
        assert_eq!(replay.cleared_reason, None);
        assert!(replay.deduplicated);
    }
}

#[test]
fn a_global_seat_request_is_refused_with_typed_codes() {
    let store = Store::open_in_memory().unwrap();
    let seat = global_seat(&store);
    let enabled = config();
    let refuse = |req: AgentReserveSuccessorRequestV1, config: &RuntimeConfig| {
        reserve_portfolio_seat_rotation(&store, seat.id, &req, Some(config), window, at())
            .unwrap_err()
            .to_string()
    };
    let mut model = request("m");
    model.model = Some("gpt-6-astra".into());
    assert!(refuse(model, &enabled).contains("agent_successor_portfolio_field_unsupported:model"));
    let mut kind = request("k");
    kind.kind = SessionKind::Bug;
    assert!(refuse(kind, &enabled).contains("agent_successor_portfolio_kind_must_match_seat:Task"));
    let disabled = config();
    disabled
        .context_rotation_enabled
        .store(false, std::sync::atomic::Ordering::Relaxed);
    assert!(
        refuse(request("d"), &disabled).contains("agent_successor_portfolio_rotation_disabled")
    );

    // A failed rotation stays with the operator.
    reserve_portfolio_seat_rotation(
        &store,
        seat.id,
        &request("f"),
        Some(&*enabled),
        window,
        at(),
    )
    .unwrap();
    let mut record = store.get_context_cap_rotation(seat.id).unwrap().unwrap();
    record.state = CapState::Failed;
    record.reason = Some("request_failed".into());
    store.set_context_cap_rotation(seat.id, &record).unwrap();
    assert!(
        refuse(request("g"), &enabled)
            .contains("agent_successor_portfolio_rotation_failed:request_failed")
    );
}

#[test]
fn an_operator_disabled_rotation_names_the_hold() {
    let store = Store::open_in_memory().unwrap();
    let mut seat = global_seat(&store);
    assert_eq!(cap_rotation_blocked(&store, &seat).unwrap(), None);
    seat.rotation_disabled_at = Some(at());
    assert_eq!(
        cap_rotation_blocked(&store, &seat).unwrap(),
        Some("rotation_disabled")
    );
}

#[test]
fn a_due_record_for_a_seat_the_caller_no_longer_holds_is_replaced() {
    let store = Store::open_in_memory().unwrap();
    let seat = global_seat(&store);
    let config = config();
    reserve_portfolio_seat_rotation(
        &store,
        seat.id,
        &request("first"),
        Some(&*config),
        window,
        at(),
    )
    .unwrap();
    let mut stale = store.get_context_cap_rotation(seat.id).unwrap().unwrap();
    stale.seat = CoordinatorSeatV1::ProjectManager;
    stale.voluntary = None;
    stale.reason = None;
    store.set_context_cap_rotation(seat.id, &stale).unwrap();

    let receipt = reserve_portfolio_seat_rotation(
        &store,
        seat.id,
        &request("second"),
        Some(&*config),
        window,
        at(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(receipt.state, AgentPortfolioRotationStateV1::Queued);
    assert!(!receipt.deduplicated);
    let record = store.get_context_cap_rotation(seat.id).unwrap().unwrap();
    assert_eq!(record.state, CapState::Due);
    assert_eq!(record.seat, CoordinatorSeatV1::GlobalManager);
    assert!(record.voluntary.is_some());
    assert_eq!(
        super::capped_seat(&store, seat.id).unwrap(),
        Some(record.seat)
    );

    let mut rotating = record;
    rotating.state = CapState::Rotating;
    rotating.seat = CoordinatorSeatV1::ProjectManager;
    rotating.voluntary = None;
    store.set_context_cap_rotation(seat.id, &rotating).unwrap();
    let receipt = reserve_portfolio_seat_rotation(
        &store,
        seat.id,
        &request("third"),
        Some(&*config),
        window,
        at(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(receipt.state, AgentPortfolioRotationStateV1::Rotating);
    assert!(receipt.deduplicated);
}
