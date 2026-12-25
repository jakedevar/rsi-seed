//! #4288: every manager seat change leaves the successor with the
//! predecessor's launch list (a seat with N launches -> a successor with N).
//! The global/satellite manager re-appointment case is in
//! `portfolio_delegation_tests.rs`, beside its node fixtures.

use super::*;
use crate::store::tests::make_test_session;
use rsi_common::harness_manager::ConfigureHarnessManagerRequestV1;
use rsi_common::harness_manager_v2::{
    ConfigureHarnessManagerPolicyRequestV2, ConfigureHarnessManagerWithPolicyRequestV2,
    ManagerLaunchChoiceV2, ManagerProviderLimitV2, SeatLaunchInheritance,
};
use rsi_common::satellite::SatelliteUuidV1;
use rsi_common::satellite_dispatch::SatelliteInboundPolicyV1;
use rsi_common::types::{SessionProvider, SessionStatus};

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
struct Rig {
    store: Store,
    project: Uuid,
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
fn launch(model: &str) -> ManagerLaunchChoiceV2 {
    ManagerLaunchChoiceV2 {
        provider: SessionProvider::Claude,
        model: model.into(),
        effort: Some("high".into()),
    }
}

/// The policy a hub pushed to the seat: three launches and their caps.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
fn pushed_policy() -> ManagerPolicyV2 {
    ManagerPolicyV2 {
        allowed_launches: vec![
            launch("claude-opus-5-5"),
            launch("claude-sonnet-5-5"),
            launch("claude-haiku-4-5"),
        ],
        max_created_sessions: 256,
        created_sessions_window_hours: 12,
        max_active_sessions: 7,
        provider_limits: vec![ManagerProviderLimitV2 {
            provider: SessionProvider::Claude,
            max_active: 3,
        }],
        ..ManagerPolicyV2::default()
    }
}

/// A satellite store whose one project is declared as an inbound scope.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
fn rig() -> Rig {
    let store = Store::open_in_memory().expect("in-memory store");
    let project = crate::store::d04_test_project_id();
    store
        .put_satellite_inbound_policy(&SatelliteInboundPolicyV1 {
            allowed_hub_installations: vec![SatelliteUuidV1(Uuid::new_v4())],
            scope_projects: vec![SatelliteUuidV1(project)],
            ..Default::default()
        })
        .unwrap();
    Rig { store, project }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
impl Rig {
    fn session(&self, status: SessionStatus) -> Uuid {
        let mut session = make_test_session();
        session.status = status;
        self.store.insert_session(&session).unwrap();
        session.id
    }

    fn scope_version(&self) -> i64 {
        self.store
            .get_harness_manager(self.project)
            .unwrap()
            .map_or(0, |config| config.row_version)
    }

    fn policy_version(&self) -> i64 {
        self.store
            .get_harness_manager_policy(self.project)
            .unwrap()
            .map_or(0, |policy| policy.row_version)
    }

    /// The operator appoints `seat` and the hub's policy is granted to it.
    fn seat_with_launches(&self, seat: Uuid) {
        self.store
            .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
                project_id: self.project,
                session_id: seat,
                epic_ids: None,
                group_ids: Vec::new(),
                expected_row_version: self.scope_version(),
            })
            .unwrap();
        self.store
            .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
                project_id: self.project,
                expected_scope_version: self.scope_version(),
                expected_policy_version: self.policy_version(),
                idempotency_key: format!("grant-{seat}"),
                policy: pushed_policy(),
            })
            .unwrap();
    }

    fn appoint_with_policy(
        &self,
        seat: Uuid,
        policy: ManagerPolicyV2,
        inherit: SeatLaunchInheritance,
    ) -> Option<rsi_common::harness_manager_v2::SeatLaunchesV1> {
        self.store
            .configure_harness_manager_with_policy_receipt(
                &ConfigureHarnessManagerWithPolicyRequestV2 {
                    scope: ConfigureHarnessManagerRequestV1 {
                        project_id: self.project,
                        session_id: seat,
                        epic_ids: None,
                        group_ids: Vec::new(),
                        expected_row_version: self.scope_version(),
                    },
                    expected_policy_version: self.policy_version(),
                    idempotency_key: format!("appoint-{seat}"),
                    policy,
                    inherit,
                },
            )
            .unwrap()
            .3
    }

    /// The live successor policy and what the satellite reports to the hub
    /// for it (`AgentGetDaemonInfo satellites.manager_policies`).
    fn successor_policy(&self, successor: Uuid) -> ManagerPolicyV2 {
        let saved = self
            .store
            .get_harness_manager_policy(self.project)
            .unwrap()
            .expect("a saved policy");
        assert!(!saved.revoked, "the successor holds a live grant");
        let row = self
            .store
            .satellite_manager_policies()
            .unwrap()
            .into_iter()
            .find(|row| row.project_id == self.project)
            .expect("the declared project's row");
        assert_eq!(row.manager_session_id, Some(successor));
        let count = u32::try_from(saved.policy.allowed_launches.len()).unwrap();
        assert_eq!(row.allowed_launches, Some(count));
        assert_eq!(row.launches, count, "every launch is effective");
        saved.policy
    }
}

/// A request policy that names none of the seat-launch fields (`{}`).
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
fn omitted() -> SeatLaunchInheritance {
    SeatLaunchInheritance::omitted_in(&serde_json::json!({}))
}

/// The launch list and the caps that bound it, as one unit.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
fn assert_carried(policy: &ManagerPolicyV2) {
    let pushed = pushed_policy();
    assert_eq!(policy.allowed_launches, pushed.allowed_launches);
    assert_eq!(policy.max_created_sessions, pushed.max_created_sessions);
    assert_eq!(
        policy.created_sessions_window_hours,
        pushed.created_sessions_window_hours
    );
    assert_eq!(policy.max_active_sessions, pushed.max_active_sessions);
    assert_eq!(policy.provider_limits, pushed.provider_limits);
}

/// `ReseatHarnessManager` / `AgentReseatSatelliteManager`: the satellite's
/// reseat commit.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_reseat_successor_keeps_the_seat_launch_list_4288() {
    let rig = rig();
    let seat = rig.session(SessionStatus::Failed);
    rig.seat_with_launches(seat);
    let plan = rig.store.manager_reseat_plan(rig.project, false).unwrap();
    let mut successor = make_test_session();
    successor.status = SessionStatus::Running;
    successor.continued_from = Some(seat);
    rig.store.insert_session(&successor).unwrap();
    let commit = rig
        .store
        .commit_manager_reseat(&plan, successor.id, "provider down")
        .unwrap();
    assert_carried(&rig.successor_policy(successor.id));
    let receipt = rig
        .store
        .seat_launches_receipt(commit.policy.as_ref())
        .unwrap();
    assert_eq!(receipt.allowed_launches, 3);
    assert_eq!(receipt.warning, None);
}

/// Context-cap rotation and `succeed_manager`: the published successor keeps
/// the appointment anchor and scope version, so the grant stands.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_context_cap_rotation_successor_keeps_the_seat_launch_list_4288() {
    let rig = rig();
    let seat = rig.session(SessionStatus::Completed);
    rig.seat_with_launches(seat);
    let (scope, version) = (rig.scope_version(), rig.policy_version());
    rig.store
        .update_session_status(seat, SessionStatus::Archived)
        .unwrap();
    let mut successor = make_test_session();
    successor.status = SessionStatus::Running;
    successor.continued_from = Some(seat);
    successor.rotation_depth += 1;
    rig.store.insert_session(&successor).unwrap();
    assert!(
        rig.store
            .record_harness_manager_rotation(seat, successor.id)
            .unwrap()
    );
    assert_carried(&rig.successor_policy(successor.id));
    assert_eq!(
        (rig.scope_version(), rig.policy_version()),
        (scope, version)
    );
}

/// An operator (or satellite operator) re-appointment whose policy omits its
/// launch list and caps keeps the predecessor's and says so in its receipt.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_reappointment_without_launches_keeps_the_seat_launch_list_4288() {
    let rig = rig();
    let seat = rig.session(SessionStatus::Failed);
    rig.seat_with_launches(seat);
    let predecessor_version = rig.policy_version();
    let successor = rig.session(SessionStatus::Running);
    let receipt = rig
        .appoint_with_policy(successor, ManagerPolicyV2::default(), omitted())
        .expect("a seat change answers with its launches");
    assert_carried(&rig.successor_policy(successor));
    assert_eq!(receipt.allowed_launches, 3);
    assert_eq!(
        receipt.carried_from_policy_version,
        Some(predecessor_version)
    );
    assert_eq!(receipt.warning, None);
}

/// A launch list the appointing caller names is kept as named.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_reappointment_naming_launches_keeps_its_own_list_4288() {
    let rig = rig();
    let seat = rig.session(SessionStatus::Failed);
    rig.seat_with_launches(seat);
    let successor = rig.session(SessionStatus::Running);
    let own = ManagerPolicyV2 {
        allowed_launches: vec![launch("claude-sonnet-5-5")],
        ..ManagerPolicyV2::default()
    };
    let receipt = rig
        .appoint_with_policy(successor, own.clone(), SeatLaunchInheritance::default())
        .unwrap();
    let policy = rig.successor_policy(successor);
    assert_eq!(policy.allowed_launches, own.allowed_launches);
    assert_eq!(policy.max_active_sessions, own.max_active_sessions);
    assert_eq!(receipt.allowed_launches, 1);
    assert_eq!(receipt.carried_from_policy_version, None);
}

/// With no launch list anywhere the seat change still lands, and its receipt
/// warns that the successor launches nothing of its own.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_seat_change_left_without_launches_warns_in_its_receipt_4288() {
    let rig = rig();
    let first = rig.session(SessionStatus::Running);
    assert_eq!(
        rig.appoint_with_policy(first, ManagerPolicyV2::default(), omitted()),
        None,
        "a first appointment is not a seat change"
    );
    let successor = rig.session(SessionStatus::Running);
    let receipt = rig
        .appoint_with_policy(successor, ManagerPolicyV2::default(), omitted())
        .unwrap();
    assert_eq!(receipt.allowed_launches, 0);
    assert_eq!(
        receipt.warning.as_deref(),
        Some(rsi_common::harness_manager_v2::SEAT_CHANGE_NO_LAUNCHES)
    );
}

/// #4300: an operator appointment that names `allowed_launches: []` clears
/// the seat's launch permission atomically. The successor's own list and
/// its effective list (an independent PM has no ancestor) are empty, nothing
/// is carried and the receipt warns.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn an_explicitly_cleared_launch_list_stays_empty_on_reappointment_4300() {
    let rig = rig();
    let seat = rig.session(SessionStatus::Failed);
    rig.seat_with_launches(seat);
    let successor = rig.session(SessionStatus::Running);
    let request = ConfigureHarnessManagerWithPolicyRequestV2::decode(serde_json::json!({
        "scope": {
            "project_id": rig.project,
            "session_id": successor,
            "epic_ids": null,
            "group_ids": [],
            "expected_row_version": rig.scope_version(),
        },
        "expected_policy_version": rig.policy_version(),
        "idempotency_key": "clear-4300",
        "policy": {"allowed_launches": []},
    }))
    .unwrap();
    assert!(!request.inherit.allowed_launches);
    let receipt = rig
        .store
        .configure_harness_manager_with_policy_receipt(&request)
        .unwrap()
        .3
        .expect("a seat change answers with its launches");
    let saved = rig
        .store
        .get_harness_manager_policy(rig.project)
        .unwrap()
        .unwrap();
    assert_eq!(saved.policy.allowed_launches, Vec::new());
    let config = rig.store.get_harness_manager(rig.project).unwrap().unwrap();
    assert_eq!(config.current_session_id, Some(successor));
    assert_eq!(
        rig.store
            .manager_exact_effective_launches(&config, &saved.policy.allowed_launches)
            .unwrap(),
        Vec::new()
    );
    assert_eq!(receipt.allowed_launches, 0);
    // #996: the cleared list is the operator's explicit act; the caps it did
    // not name are still the predecessor's.
    assert_eq!(saved.policy.max_active_sessions, 7);
    assert_eq!(saved.policy.max_created_sessions, 256);
    assert!(receipt.carried_from_policy_version.is_some());
    assert_eq!(
        receipt.warning.as_deref(),
        Some(rsi_common::harness_manager_v2::SEAT_CHANGE_NO_LAUNCHES)
    );
}

/// #4299: an operator appointment that omits its launch list but supplies
/// tighter caps carries the predecessor's launches inside those caps; the
/// predecessor's looser caps never replace them.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn an_omitted_launch_list_carries_within_the_supplied_tighter_caps_4299() {
    let rig = rig();
    let seat = rig.session(SessionStatus::Failed);
    rig.seat_with_launches(seat);
    let successor = rig.session(SessionStatus::Running);
    let request = ConfigureHarnessManagerWithPolicyRequestV2::decode(serde_json::json!({
        "scope": {
            "project_id": rig.project,
            "session_id": successor,
            "epic_ids": null,
            "group_ids": [],
            "expected_row_version": rig.scope_version(),
        },
        "expected_policy_version": rig.policy_version(),
        "idempotency_key": "tighter-4299",
        "policy": {
            "max_created_sessions": 20,
            "created_sessions_window_hours": 48,
            "max_active_sessions": 2,
            "provider_limits": [{"provider": "Claude", "max_active": 1}],
        },
    }))
    .unwrap();
    assert!(request.inherit.allowed_launches);
    let receipt = rig
        .store
        .configure_harness_manager_with_policy_receipt(&request)
        .unwrap()
        .3
        .unwrap();
    let policy = rig.successor_policy(successor);
    assert_eq!(policy.allowed_launches, pushed_policy().allowed_launches);
    assert_eq!(policy.max_created_sessions, 20);
    assert_eq!(policy.created_sessions_window_hours, 48);
    assert_eq!(policy.max_active_sessions, 2);
    assert_eq!(
        policy.provider_limits,
        vec![ManagerProviderLimitV2 {
            provider: SessionProvider::Claude,
            max_active: 1,
        }]
    );
    assert_eq!(receipt.allowed_launches, 3);
    assert!(receipt.carried_from_policy_version.is_some());
}

/// #996: the operator's caps on the live row (here `max_active_sessions` 30,
/// 64 containers and a spend ceiling (#6927), with no launch list of its own).
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
fn operator_caps() -> ManagerPolicyV2 {
    ManagerPolicyV2 {
        max_active_sessions: 30,
        max_created_sessions: 96,
        created_sessions_window_hours: 6,
        max_created_containers: 64,
        max_spend_usd: Some(40.0),
        provider_limits: vec![ManagerProviderLimitV2 {
            provider: SessionProvider::Claude,
            max_active: 9,
        }],
        ..ManagerPolicyV2::default()
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
impl Rig {
    /// The operator appoints `seat` with `policy` as its live grant.
    fn seat_with_policy(&self, seat: Uuid, policy: ManagerPolicyV2) {
        self.store
            .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
                project_id: self.project,
                session_id: seat,
                epic_ids: None,
                group_ids: Vec::new(),
                expected_row_version: self.scope_version(),
            })
            .unwrap();
        self.store
            .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
                project_id: self.project,
                expected_scope_version: self.scope_version(),
                expected_policy_version: self.policy_version(),
                idempotency_key: format!("grant-{seat}"),
                policy,
            })
            .unwrap();
    }

    fn saved_policy(&self) -> ManagerPolicyV2 {
        self.store
            .get_harness_manager_policy(self.project)
            .unwrap()
            .expect("a saved policy")
            .policy
    }
}

/// #996: a re-appointment whose request names its own launch list but omits
/// the caps (a PM re-granting its successor) keeps the operator's caps, even
/// when the predecessor's row holds no launch list to carry.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_reappointment_naming_launches_keeps_the_operators_caps_996() {
    let rig = rig();
    let seat = rig.session(SessionStatus::Failed);
    rig.seat_with_policy(seat, operator_caps());
    let successor = rig.session(SessionStatus::Running);
    let request = ConfigureHarnessManagerWithPolicyRequestV2::decode(serde_json::json!({
        "scope": {
            "project_id": rig.project,
            "session_id": successor,
            "epic_ids": null,
            "group_ids": [],
            "expected_row_version": rig.scope_version(),
        },
        "expected_policy_version": rig.policy_version(),
        "idempotency_key": "keep-caps-996",
        "policy": {"allowed_launches": [serde_json::to_value(launch("claude-sonnet-5-5")).unwrap()]},
    }))
    .unwrap();
    assert!(!request.inherit.allowed_launches);
    assert!(request.inherit.max_active_sessions);
    rig.store
        .configure_harness_manager_with_policy_receipt(&request)
        .unwrap();
    let policy = rig.saved_policy();
    assert_eq!(policy.allowed_launches, vec![launch("claude-sonnet-5-5")]);
    assert_eq!(policy.max_active_sessions, 30);
    assert_eq!(policy.max_created_sessions, 96);
    assert_eq!(policy.created_sessions_window_hours, 6);
    assert_eq!(policy.provider_limits, operator_caps().provider_limits);
    // #6927: the container and spend caps carry too.
    assert_eq!(policy.max_created_containers, 64);
    assert_eq!(policy.max_spend_usd, Some(40.0));
}

/// #996: a cap a request does name stay what it named: only an omitted cap
/// is carried, and an explicit operator value resets one.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn an_explicit_cap_on_a_reappointment_replaces_the_carried_one_996() {
    let rig = rig();
    let seat = rig.session(SessionStatus::Failed);
    rig.seat_with_policy(seat, operator_caps());
    let successor = rig.session(SessionStatus::Running);
    let request = ConfigureHarnessManagerWithPolicyRequestV2::decode(serde_json::json!({
        "scope": {
            "project_id": rig.project,
            "session_id": successor,
            "epic_ids": null,
            "group_ids": [],
            "expected_row_version": rig.scope_version(),
        },
        "expected_policy_version": rig.policy_version(),
        "idempotency_key": "explicit-cap-996",
        "policy": {"max_active_sessions": 12},
    }))
    .unwrap();
    rig.store
        .configure_harness_manager_with_policy_receipt(&request)
        .unwrap();
    let policy = rig.saved_policy();
    assert_eq!(policy.max_active_sessions, 12);
    assert_eq!(policy.max_created_sessions, 96);
    assert_eq!(policy.max_created_containers, 64);
    assert_eq!(policy.max_spend_usd, Some(40.0));
}

/// #996: a reseat keeps the operator's caps on a row with no launch list.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_reseat_keeps_the_operators_caps_996() {
    let rig = rig();
    let seat = rig.session(SessionStatus::Failed);
    rig.seat_with_policy(seat, operator_caps());
    let plan = rig.store.manager_reseat_plan(rig.project, false).unwrap();
    let mut successor = make_test_session();
    successor.status = SessionStatus::Running;
    successor.continued_from = Some(seat);
    rig.store.insert_session(&successor).unwrap();
    rig.store
        .commit_manager_reseat(&plan, successor.id, "provider down")
        .unwrap();
    let policy = rig.saved_policy();
    assert_eq!(policy.max_active_sessions, 30);
    assert_eq!(policy.max_created_sessions, 96);
    assert_eq!(policy.max_created_containers, 64);
    assert_eq!(policy.max_spend_usd, Some(40.0));
    assert_eq!(policy.provider_limits, operator_caps().provider_limits);
}

/// #996: a first appointment with no prior row still gets the defaults.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_first_appointment_with_no_prior_row_gets_the_defaults_996() {
    let rig = rig();
    let first = rig.session(SessionStatus::Running);
    assert_eq!(
        rig.appoint_with_policy(first, ManagerPolicyV2::default(), omitted()),
        None
    );
    let policy = rig.saved_policy();
    let defaults = ManagerPolicyV2::default();
    assert_eq!(policy.max_active_sessions, defaults.max_active_sessions);
    assert_eq!(policy.max_created_sessions, defaults.max_created_sessions);
    assert_eq!(
        policy.max_created_containers,
        defaults.max_created_containers
    );
    assert_eq!(policy.max_spend_usd, defaults.max_spend_usd);
}
