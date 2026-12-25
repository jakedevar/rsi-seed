//! Store tests for delegation at every portfolio level (#1239, hierarchy S5,
//! M3): appoint, replace and revoke a child PM or child portfolio node.

use super::tests::{code, create, edit_of, launch, project, refusal, root, session};
use super::*;
use crate::store::harness_manager_v2::ManagerCallerV1;
use crate::store::portfolio_nodes::delegation::{ChildAppointment, ChildTargetRef};
use crate::test_support::test_session;
use rsi_common::global_manager::{
    GLOBAL_LAUNCH_NOT_ALLOWED, GLOBAL_MANAGER_NOT_SEAT, MANAGER_PROJECT_NOT_IN_SCOPE,
};
use rsi_common::harness_manager::ConfigureHarnessManagerRequestV1;
use rsi_common::harness_manager_v2::{
    ManagerCapabilityV2, ManagerFenceV2, ManagerLaunchChoiceV2, ManagerOperatingModeV2,
};
use rsi_common::portfolio_delegation::{
    AgentManagerAppointChildRequestV1, AgentManagerRevokeChildRequestV1, AppointChildTargetV1,
    MANAGER_APPOINTMENT_EPOCH_STALE, MANAGER_CHILD_OPERATOR_GRANTED, MANAGER_DIRECT_REPORT_CAP,
    MANAGER_NODE_NOT_IN_SCOPE, MANAGER_SCOPE_NOT_NARROWED,
};
use rsi_common::portfolio_nodes::{
    MANAGER_ALLOWANCE_EXCEEDED, MANAGER_CAPABILITY_WIDENED, PORTFOLIO_IDEMPOTENCY_CONFLICT,
};
use rsi_common::types::{Session, SessionKind, SessionProvider, SessionStatus};
use std::path::PathBuf;

// #6581: the gate walks the scoped spend only under a spend cap.
#[path = "spend_gate_tests_6581.rs"]
mod spend_gate_6581;

// #7301: succession and resume meet the grant that admitted the launch.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[path = "admitting_grant_tests_7301.rs"]
mod admitting_grant_7301;

// #7250: the store reads that name the grant layer a launch is missing from.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[path = "grant_layer_tests_7250.rs"]
mod grant_layer_7250;

/// #7250: the refusal clause naming the global grant of `node` as the layer
/// that lacks `launch`.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
fn missing_from_global(node: &PortfolioNodeV1, launch: &ManagerLaunchChoiceV2) -> String {
    rsi_common::grant_layers::MissingLaunchLayerV1::NodeGrant {
        node: node.node_id.to_string(),
        tier: "global".into(),
    }
    .message(launch)
}

// #7605: an empty launch list on a satellite seat inherits its host's providers.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[path = "satellite_inherit_tests_7605.rs"]
mod satellite_inherit_7605;

// #5939: an ancestor's Bedrock cap counts a Harness Bedrock GPT route.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[path = "bedrock_gpt_ancestor_tests_5939.rs"]
mod bedrock_gpt_ancestor_5939;

// #8701: the provider switch and the extra-round selector read the live effective grant.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[path = "review_selector_tests_8701.rs"]
mod review_selector_8701;

/// The PM verb set at every level; each finite allowance lower per level (the
/// narrowing rule keeps capabilities equal), with sibling sums below the parent.
fn tier_policy(level: u16) -> ManagerPolicyV2 {
    // (containers, created, active) per level: five siblings at level 1
    // and two at levels 2 and 3 still sum below their parent (#1302), inside
    // the policy bounds (64, 1024, 1..=100).
    let (containers, created, active) =
        [(60, 1000, 96), (11, 190, 18), (5, 60, 6), (2, 20, 2)][usize::from(level)];
    ManagerPolicyV2 {
        mode: ManagerOperatingModeV2::Execute,
        capabilities: vec![
            ManagerCapabilityV2::IssueCoordinate,
            ManagerCapabilityV2::SessionCreate,
            ManagerCapabilityV2::SessionControl,
        ],
        max_created_containers: containers,
        max_created_sessions: created,
        max_active_sessions: active,
        ..ManagerPolicyV2::default()
    }
}

/// An operator-granted node at `level` (a root when `parent` is `None`).
pub(super) fn operator_node(
    store: &Store,
    label: &str,
    projects: &[Uuid],
    parent: Option<&PortfolioNodeV1>,
    level: u16,
) -> (PortfolioNodeV1, Uuid) {
    // This policy fixture exercises metered budgets.
    store
        .set_daemon_setting("claude_billing_mode", "metered_api")
        .unwrap();
    store
        .set_daemon_setting("codex_billing_mode", "metered_api")
        .unwrap();
    let seat = session(store, None);
    let mut request = root(label, seat, projects, &format!("op-{label}-{seat}"));
    request.parent_node_id = parent.map(|parent| parent.node_id);
    request.policy = tier_policy(level);
    (create(store, &request).unwrap(), seat)
}

pub(super) fn appoint_request(
    target: AppointChildTargetV1,
    key: &str,
) -> AgentManagerAppointChildRequestV1 {
    AgentManagerAppointChildRequestV1 {
        target,
        launch: launch(),
        query: "You manage your coverage. Call AgentGetAuthorityCatalog {} first.".into(),
        idempotency_key: key.into(),
        sandbox: Some(false),
        handoff: None,
    }
}

fn child_target(label: &str, projects: &[Uuid], level: u16) -> AppointChildTargetV1 {
    AppointChildTargetV1::Portfolio {
        node_id: None,
        tier_label: Some(label.into()),
        project_ids: projects.to_vec(),
        allowed_launches: Vec::new(),
        policy: Some(tier_policy(level)),
        child_policy: None,
        max_direct_reports: None,
        launch_project_id: None,
        expected_grant_version: None,
    }
}

fn seat_target(node: Uuid) -> AppointChildTargetV1 {
    AppointChildTargetV1::Portfolio {
        node_id: Some(node),
        tier_label: None,
        project_ids: Vec::new(),
        allowed_launches: Vec::new(),
        policy: None,
        child_policy: None,
        max_direct_reports: None,
        launch_project_id: None,
        expected_grant_version: None,
    }
}

/// The launch a real appointment makes: the reserved id, persisted at the
/// effort admission returned. `launch_session` stores the dispatched
/// `config.effort` on the seat row, and #4563's completion fence checks that
/// effort (`appointment_seat_launch`), so a seat row without it would be a
/// seat launched at the provider default.
fn launched(store: &Store, appointment: &ChildAppointment, project: Uuid) {
    let mut row = test_session(appointment.session_id, PathBuf::from("/tmp/portfolio"));
    row.project_id = Some(project);
    row.session_kind = SessionKind::Standard;
    row.status = SessionStatus::Running;
    row.effort = appointment
        .launch
        .as_ref()
        .expect("admission returns the launch it dispatches")
        .effort
        .clone();
    store.insert_session(&row).unwrap();
}

/// Admission, the launch and the appointment, as the daemon runs them.
fn appoint(
    store: &Store,
    caller: Uuid,
    request: &AgentManagerAppointChildRequestV1,
) -> Result<(ChildAppointment, (i64, i64))> {
    let appointment = store.begin_child_appointment(caller, request)?;
    if store.get_session(appointment.session_id)?.is_none() {
        launched(store, &appointment, appointment.launch_project_id);
    }
    let versions = match appointment.target {
        ChildTargetRef::Project(_) => {
            store.finish_project_appointment(caller, request, &appointment)?
        }
        ChildTargetRef::Portfolio(_) => {
            store.finish_portfolio_appointment(caller, request, &appointment)?
        }
    };
    Ok((appointment, versions))
}

fn appoint_child(
    store: &Store,
    caller: Uuid,
    label: &str,
    projects: &[Uuid],
    level: u16,
) -> (PortfolioNodeV1, Uuid) {
    // This policy fixture exercises metered budgets.
    store
        .set_daemon_setting("claude_billing_mode", "metered_api")
        .unwrap();
    store
        .set_daemon_setting("codex_billing_mode", "metered_api")
        .unwrap();
    let request = appoint_request(
        child_target(label, projects, level),
        &format!("child-{label}"),
    );
    let (appointment, _) = appoint(store, caller, &request).unwrap();
    let ChildTargetRef::Portfolio(node) = appointment.target else {
        panic!("a child node target");
    };
    (
        store.get_portfolio_node(node).unwrap().unwrap(),
        appointment.session_id,
    )
}

fn count(store: &Store, table: &str) -> i64 {
    // sql-dynamic-ok: test helper over static table names.
    store
        .conn
        .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
            row.get(0)
        }) // sql-dynamic-ok
        .unwrap()
}

fn chain(store: &Store, project: Uuid) -> Vec<(u16, Uuid)> {
    store
        .portfolio_chain_for_project(project)
        .unwrap()
        .into_iter()
        .map(|row| (row.depth, row.node_id))
        .collect()
}

fn revoke(node: &PortfolioNodeV1, key: &str) -> AgentManagerRevokeChildRequestV1 {
    AgentManagerRevokeChildRequestV1 {
        node_id: node.node_id,
        expected_grant_version: node.grant.grant_version,
        idempotency_key: key.into(),
    }
}

fn principal(store: &Store, seat: Uuid, project: Uuid) -> Result<(Uuid, i64)> {
    match store.resolve_manager_caller(seat, Some(project))? {
        ManagerCallerV1::Global(authority) => Ok((
            authority.config.manager_session_id,
            authority.config.row_version,
        )),
        other => panic!("expected the portfolio arm, got {other:?}"),
    }
}

/// Issue AC1: a global over [A, B, C] creates a child node over [B, C]. The
/// child holds the PM set in B and is refused in A; a second child over [C]
/// overlaps, and children over all of A, B, C or outside the coverage are
/// refused, each before any appointment row or session exists.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_global_creates_a_narrower_child_and_siblings_stay_disjoint() {
    let store = Store::open_in_memory().unwrap();
    let (a, b, c, d) = (
        project(&store, "A"),
        project(&store, "B"),
        project(&store, "C"),
        project(&store, "D"),
    );
    let (global, global_seat) = operator_node(&store, "global", &[a, b, c], None, 0);
    let (child, child_seat) = appoint_child(&store, global_seat, "area-lead", &[b, c], 1);
    assert_eq!(child.parent_node_id, Some(global.node_id));
    assert_eq!(child.grantor, format!("node:{}", global.node_id));
    assert_eq!(child.grant.seat_session_id, child_seat);
    assert_eq!(child.grant.allowed_launches, vec![launch()]);
    assert_eq!(chain(&store, b), [(0, global.node_id), (1, child.node_id)]);
    assert_eq!(chain(&store, a), [(0, global.node_id)]);
    // The child can act (and launch workers) in B, and is refused in A.
    let fence = ManagerFenceV2 {
        scope_version: child.authority_epoch,
        policy_version: child.grant.grant_version,
    };
    store
        .manager_v2_authorize_in(
            child_seat,
            Some(b),
            &fence,
            Some(ManagerCapabilityV2::SessionCreate),
        )
        .unwrap();
    assert_eq!(
        principal(&store, child_seat, b).unwrap(),
        (child_seat, child.authority_epoch)
    );
    assert_eq!(
        refusal(store.resolve_manager_caller(child_seat, Some(a))),
        MANAGER_PROJECT_NOT_IN_SCOPE
    );
    let (sessions, rows) = (
        count(&store, "sessions"),
        count(&store, "manager_portfolio_appointments"),
    );
    for (target, expected) in [
        (child_target("second", &[c], 1), MANAGER_SCOPE_OVERLAP),
        (
            child_target("whole", &[a, b, c], 1),
            MANAGER_SCOPE_NOT_NARROWED,
        ),
        (
            child_target("outside", &[d], 1),
            MANAGER_PROJECT_NOT_IN_SCOPE,
        ),
        (
            AppointChildTargetV1::Project { project_id: d },
            MANAGER_PROJECT_NOT_IN_SCOPE,
        ),
    ] {
        let request = appoint_request(target, &format!("refused-{expected}"));
        assert_eq!(
            refusal(store.begin_child_appointment(global_seat, &request)),
            expected
        );
    }
    assert_eq!(
        count(&store, "sessions"),
        sessions,
        "no session was created"
    );
    assert_eq!(
        count(&store, "manager_portfolio_appointments"),
        rows,
        "no appointment was recorded"
    );
    // A non-seat, and the child's own token for a target outside its
    // coverage, are refused too.
    let stranger = session(&store, None);
    assert_eq!(
        refusal(store.begin_child_appointment(
            stranger,
            &appoint_request(child_target("x", &[b], 1), "stranger")
        )),
        GLOBAL_MANAGER_NOT_SEAT
    );
    assert_eq!(
        refusal(store.begin_child_appointment(
            child_seat,
            &appoint_request(child_target("x", &[a], 2), "child-a")
        )),
        MANAGER_PROJECT_NOT_IN_SCOPE
    );
}

/// Issue AC3: a disallowed launch, a widened capability, launch or
/// allowance, and a sixth direct report are refused before any session or
/// appointment row exists. Live PMs of the projects a node covers deepest
/// count as direct reports.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn refusals_happen_before_any_session_and_the_cap_counts_pms() {
    let store = Store::open_in_memory().unwrap();
    let projects: Vec<Uuid> = (0..7).map(|n| project(&store, &format!("P{n}"))).collect();
    let (_, seat) = operator_node(&store, "global", &projects, None, 0);
    let before = (
        count(&store, "sessions"),
        count(&store, "manager_portfolio_appointments"),
    );
    let mut disallowed = appoint_request(child_target("c", &projects[..1], 1), "launch");
    disallowed.launch = ManagerLaunchChoiceV2 {
        provider: SessionProvider::Codex,
        model: "gpt-6-astra".into(),
        effort: None,
    };
    let mut capability = child_target("c", &projects[..1], 1);
    if let AppointChildTargetV1::Portfolio { policy, .. } = &mut capability {
        policy
            .as_mut()
            .unwrap()
            .capabilities
            .push(ManagerCapabilityV2::Deploy);
    }
    let mut launches = child_target("c", &projects[..1], 1);
    if let AppointChildTargetV1::Portfolio {
        allowed_launches, ..
    } = &mut launches
    {
        allowed_launches.push(ManagerLaunchChoiceV2 {
            provider: SessionProvider::Codex,
            model: "gpt-6-astra".into(),
            effort: None,
        });
    }
    for (request, expected) in [
        (disallowed, GLOBAL_LAUNCH_NOT_ALLOWED),
        (
            appoint_request(capability, "capability"),
            MANAGER_CAPABILITY_WIDENED,
        ),
        (
            appoint_request(launches, "launches"),
            MANAGER_CAPABILITY_WIDENED,
        ),
        (
            // Equal allowances: a child must hold strictly less.
            appoint_request(child_target("c", &projects[..1], 0), "allowance"),
            MANAGER_ALLOWANCE_EXCEEDED,
        ),
    ] {
        assert_eq!(
            refusal(store.begin_child_appointment(seat, &request)),
            expected
        );
    }
    assert_eq!(
        (
            count(&store, "sessions"),
            count(&store, "manager_portfolio_appointments")
        ),
        before
    );
    // Four children and one PM fill the default cap of five.
    for (index, project) in projects[..4].iter().enumerate() {
        appoint_child(&store, seat, &format!("child{index}"), &[*project], 1);
    }
    appoint(
        &store,
        seat,
        &appoint_request(
            AppointChildTargetV1::Project {
                project_id: projects[4],
            },
            "pm-4",
        ),
    )
    .unwrap();
    let before = (
        count(&store, "sessions"),
        count(&store, "manager_portfolio_appointments"),
    );
    for (target, key) in [
        (child_target("sixth", &projects[5..6], 1), "sixth-node"),
        (
            AppointChildTargetV1::Project {
                project_id: projects[6],
            },
            "sixth-pm",
        ),
    ] {
        assert_eq!(
            refusal(store.begin_child_appointment(seat, &appoint_request(target, key))),
            MANAGER_DIRECT_REPORT_CAP
        );
    }
    assert_eq!(
        (
            count(&store, "sessions"),
            count(&store, "manager_portfolio_appointments")
        ),
        before
    );
    // Replacing an existing PM adds no report and is admitted.
    appoint(
        &store,
        seat,
        &appoint_request(
            AppointChildTargetV1::Project {
                project_id: projects[4],
            },
            "pm-4-replace",
        ),
    )
    .unwrap();
}

/// Issue AC2: replacing the PM of A through AppointChild leaves the node's
/// child policy saved and live, as in v0; a replay returns the same session
/// and a different request under the key is refused.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn replacing_a_pm_saves_the_child_policy_and_replays() {
    let store = Store::open_in_memory().unwrap();
    let (a, b) = (project(&store, "A"), project(&store, "B"));
    let seat = session(&store, None);
    let mut request = root("global", seat, &[a, b], "g");
    request.policy = tier_policy(0);
    let child_policy = ManagerPolicyV2 {
        mode: ManagerOperatingModeV2::Execute,
        capabilities: vec![ManagerCapabilityV2::IssueCoordinate],
        ..ManagerPolicyV2::default()
    };
    request.child_policy = Some(child_policy.clone());
    create(&store, &request).unwrap();
    // The operator's PM of A.
    let old_pm = session(&store, Some(a));
    store
        .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
            project_id: a,
            session_id: old_pm,
            epic_ids: None,
            group_ids: vec![],
            expected_row_version: 0,
        })
        .unwrap();
    let request = appoint_request(AppointChildTargetV1::Project { project_id: a }, "pm-a");
    let (appointment, versions) = appoint(&store, seat, &request).unwrap();
    let config = store.get_harness_manager(a).unwrap().unwrap();
    assert_eq!(config.current_session_id, Some(appointment.session_id));
    let policy = store.get_harness_manager_policy(a).unwrap().unwrap();
    assert!(!policy.revoked);
    // #1412: the handed policy is the child policy as configured; an empty
    // launch list stays "inherit" and is resolved against the node live.
    assert_eq!(policy.policy, child_policy);
    assert_eq!(versions, (policy.scope_version, policy.row_version));
    let replay = store.begin_child_appointment(seat, &request).unwrap();
    assert_eq!(replay.session_id, appointment.session_id);
    assert_eq!(replay.appointed, Some(versions));
    assert!(replay.replayed);
    let mut changed = request.clone();
    changed.query = "Another prompt.".into();
    assert_eq!(
        refusal(store.begin_child_appointment(seat, &changed)),
        PORTFOLIO_IDEMPOTENCY_CONFLICT
    );
    assert_eq!(count(&store, "manager_portfolio_appointments"), 1);
    assert_eq!(
        store
            .project_manager_grantor(a, appointment.session_id)
            .unwrap(),
        format!("node:{}", store.portfolio_seat_node(seat).unwrap().unwrap())
    );
    assert_eq!(
        store.project_manager_grantor(b, Uuid::new_v4()).unwrap(),
        "operator"
    );
}

/// Issue AC4 at depth 3: a node revokes a child it granted with that
/// child's node-granted subtree, operator-granted descendants re-parent, and
/// an operator-granted child, a sibling, an ancestor and another node's
/// grant are refused.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn revoke_child_is_grantor_scoped_at_depth_three() {
    let store = Store::open_in_memory().unwrap();
    let (a, b, c, d) = (
        project(&store, "A"),
        project(&store, "B"),
        project(&store, "C"),
        project(&store, "D"),
    );
    let (pinnacle, pinnacle_seat) = operator_node(&store, "pinnacle", &[a, b, c, d], None, 0);
    let (global, global_seat) = operator_node(&store, "global", &[a, b, c], Some(&pinnacle), 1);
    let (sibling, _) = operator_node(&store, "global", &[d], Some(&pinnacle), 1);
    let (x, x_seat) = appoint_child(&store, global_seat, "area-x", &[b, c], 2);
    let (x2, _) = appoint_child(&store, global_seat, "area-x2", &[a], 2);
    let (y, y_seat) = appoint_child(&store, x_seat, "team-y", &[c], 3);
    let (z, z_seat) = operator_node(&store, "team-z", &[b], Some(&x), 3);
    assert_eq!(
        chain(&store, c),
        [
            (0, pinnacle.node_id),
            (1, global.node_id),
            (2, x.node_id),
            (3, y.node_id)
        ]
    );
    for (caller, target, expected) in [
        (y_seat, &x, MANAGER_NODE_NOT_IN_SCOPE),
        (x_seat, &x2, MANAGER_NODE_NOT_IN_SCOPE),
        (global_seat, &sibling, MANAGER_NODE_NOT_IN_SCOPE),
        (global_seat, &pinnacle, MANAGER_NODE_NOT_IN_SCOPE),
        (global_seat, &global, MANAGER_NODE_NOT_IN_SCOPE),
        (global_seat, &y, MANAGER_NODE_NOT_IN_SCOPE),
        (global_seat, &z, MANAGER_CHILD_OPERATOR_GRANTED),
        (x_seat, &z, MANAGER_CHILD_OPERATOR_GRANTED),
        (pinnacle_seat, &global, MANAGER_CHILD_OPERATOR_GRANTED),
    ] {
        assert_eq!(
            refusal(store.revoke_child_portfolio_node(caller, &revoke(target, "r"))),
            expected,
            "{} on {}",
            caller,
            target.tier_label
        );
    }
    let mut stale = revoke(&x, "stale");
    stale.expected_grant_version += 100;
    assert_eq!(
        refusal(store.revoke_child_portfolio_node(global_seat, &stale)),
        MANAGER_NODE_STALE
    );
    let (view, outcome, deduplicated) = store
        .revoke_child_portfolio_node(global_seat, &revoke(&x, "revoke-x"))
        .unwrap();
    assert_eq!(view.state, "revoked");
    assert!(!deduplicated);
    assert_eq!(outcome.revoked, vec![x.node_id, y.node_id]);
    assert_eq!(outcome.reparented, vec![z.node_id]);
    let moved = store.get_portfolio_node(z.node_id).unwrap().unwrap();
    assert_eq!(moved.state, "active");
    assert_eq!(moved.parent_node_id, Some(global.node_id));
    assert_eq!(moved.authority_epoch, z.authority_epoch);
    assert_eq!(moved.grant.seat_session_id, z_seat);
    assert_eq!(
        chain(&store, b),
        [(0, pinnacle.node_id), (1, global.node_id), (2, z.node_id)]
    );
    assert_eq!(
        chain(&store, c),
        [(0, pinnacle.node_id), (1, global.node_id)]
    );
    for dead in [x_seat, y_seat] {
        assert_eq!(
            code(store.global_seat_grant(dead).unwrap_err()),
            GLOBAL_MANAGER_NOT_SEAT
        );
    }
    let (replayed, _, deduplicated) = store
        .revoke_child_portfolio_node(global_seat, &revoke(&x, "revoke-x"))
        .unwrap();
    assert!(deduplicated);
    assert_eq!(replayed.grant.grant_version, view.grant.grant_version);
    // The sibling and the pinnacle are untouched.
    assert_eq!(
        store
            .get_portfolio_node(sibling.node_id)
            .unwrap()
            .unwrap()
            .state,
        "active"
    );
    assert_eq!(
        store.get_portfolio_node(x2.node_id).unwrap().unwrap().state,
        "active"
    );
}

/// Issue AC5: a node replaces its child's seat. The predecessor's token is
/// refused at once; the successor acts under the child's unchanged ledger
/// principal, so the workers the predecessor launched stay with the node.
/// An operator-granted child's seat and a grandchild's are refused.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_replaced_child_seat_loses_authority_and_the_node_keeps_its_ledger() {
    let store = Store::open_in_memory().unwrap();
    let (a, b, c) = (
        project(&store, "A"),
        project(&store, "B"),
        project(&store, "C"),
    );
    let (global, global_seat) = operator_node(&store, "global", &[a, b, c], None, 0);
    let (child, old_seat) = appoint_child(&store, global_seat, "area", &[b, c], 1);
    let (grandchild, _) = appoint_child(&store, old_seat, "team", &[c], 2);
    let (operator_child, _) = operator_node(&store, "ops", &[a], Some(&global), 1);
    let before = principal(&store, old_seat, b).unwrap();
    let mut request = appoint_request(seat_target(child.node_id), "replace-area");
    if let AppointChildTargetV1::Portfolio {
        expected_grant_version,
        ..
    } = &mut request.target
    {
        *expected_grant_version = Some(child.grant.grant_version);
    }
    let (appointment, versions) = appoint(&store, global_seat, &request).unwrap();
    let new_seat = appointment.session_id;
    let replaced = store.get_portfolio_node(child.node_id).unwrap().unwrap();
    assert_eq!(replaced.grant.seat_session_id, new_seat);
    assert_eq!(replaced.authority_epoch, child.authority_epoch);
    assert_eq!(
        versions,
        (replaced.authority_epoch, replaced.grant.grant_version)
    );
    assert_eq!(principal(&store, new_seat, b).unwrap(), before);
    assert_eq!(
        refusal(store.resolve_manager_caller(old_seat, Some(b))),
        "manager_node_custody_changed"
    );
    assert_eq!(
        refusal(store.begin_child_appointment(
            old_seat,
            &appoint_request(child_target("late", &[b], 2), "late")
        )),
        GLOBAL_MANAGER_NOT_SEAT
    );
    // The grandchild the old seat appointed stays: its grantor is the node.
    assert_eq!(
        store
            .get_portfolio_node(grandchild.node_id)
            .unwrap()
            .unwrap()
            .state,
        "active"
    );
    for (target, expected) in [
        (operator_child.node_id, MANAGER_CHILD_OPERATOR_GRANTED),
        (grandchild.node_id, MANAGER_NODE_NOT_IN_SCOPE),
    ] {
        assert_eq!(
            refusal(store.begin_child_appointment(
                global_seat,
                &appoint_request(seat_target(target), &format!("seat-{target}"))
            )),
            expected
        );
    }
    let mut stale = appoint_request(seat_target(child.node_id), "stale-seat");
    if let AppointChildTargetV1::Portfolio {
        expected_grant_version,
        ..
    } = &mut stale.target
    {
        *expected_grant_version = Some(child.grant.grant_version);
    }
    assert_eq!(
        refusal(store.begin_child_appointment(global_seat, &stale)),
        MANAGER_NODE_STALE
    );
}

fn self_handoff(
    node: &PortfolioNodeV1,
    key: &str,
    handoff: &str,
) -> AgentManagerAppointChildRequestV1 {
    let mut request = appoint_request(seat_target(node.node_id), key);
    if let AppointChildTargetV1::Portfolio {
        expected_grant_version,
        ..
    } = &mut request.target
    {
        *expected_grant_version = Some(node.grant.grant_version);
    }
    request.handoff = Some(handoff.into());
    request
}

/// #2021: a node's own seat hands the seat to the session it launches. The
/// node keeps its grant content, epoch and ledger principal; the old seat is
/// refused at once; the handoff (old seat, new seat, path) is recorded and
/// shown on the node's workspace. Operator-granted and node-granted nodes
/// alike.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_portfolio_seat_hands_its_own_seat_on() {
    let store = Store::open_in_memory().unwrap();
    let (a, b, c) = (
        project(&store, "A"),
        project(&store, "B"),
        project(&store, "C"),
    );
    let (global, old_seat) = operator_node(&store, "global", &[a, b, c], None, 0);
    let (child, child_seat) = appoint_child(&store, old_seat, "area", &[b, c], 1);
    let before = principal(&store, old_seat, a).unwrap();
    assert!(
        store
            .last_seat_handoff_of(global.node_id)
            .unwrap()
            .is_none()
    );

    let request = self_handoff(
        &global,
        "hand-global",
        "thoughts/shared/handoffs/general/g.md",
    );
    let (appointment, versions) = appoint(&store, old_seat, &request).unwrap();
    let new_seat = appointment.session_id;
    let handed = store.get_portfolio_node(global.node_id).unwrap().unwrap();
    assert_eq!(handed.grant.seat_session_id, new_seat);
    assert_eq!(handed.authority_epoch, global.authority_epoch);
    assert_eq!(handed.grant.project_ids, global.grant.project_ids);
    assert_eq!(handed.grant.allowed_launches, global.grant.allowed_launches);
    assert_eq!(handed.grant.project_policy, global.grant.project_policy);
    assert_eq!(handed.grantor, "operator");
    assert_eq!(
        versions,
        (handed.authority_epoch, handed.grant.grant_version)
    );
    assert!(handed.grant.grant_version > global.grant.grant_version);
    assert_eq!(principal(&store, new_seat, a).unwrap(), before);
    assert_eq!(
        refusal(store.resolve_manager_caller(old_seat, Some(a))),
        "manager_node_custody_changed"
    );
    assert_eq!(
        refusal(store.begin_child_appointment(
            old_seat,
            &appoint_request(child_target("late", &[a], 1), "late")
        )),
        GLOBAL_MANAGER_NOT_SEAT
    );
    // The completion the launch published is returned to the old seat's call,
    // not refused as a lost seat.
    assert_eq!(
        store
            .finish_portfolio_appointment(old_seat, &request, &appointment)
            .unwrap(),
        versions
    );
    // The child the old seat appointed stays, under the same grantor node.
    assert_eq!(
        store
            .get_portfolio_node(child.node_id)
            .unwrap()
            .unwrap()
            .grant
            .seat_session_id,
        child_seat
    );
    let shown = store.last_seat_handoff_of(global.node_id).unwrap().unwrap();
    assert_eq!(shown.old_seat, old_seat);
    assert_eq!(shown.new_seat, new_seat);
    assert_eq!(
        shown.handoff.as_deref(),
        Some("thoughts/shared/handoffs/general/g.md")
    );
    // The new seat can hand on again, and the child (granted by the node)
    // hands its own seat on too.
    let again = self_handoff(&handed, "hand-again", "abc1234");
    let (second, _) = appoint(&store, new_seat, &again).unwrap();
    assert_eq!(
        store
            .last_seat_handoff_of(global.node_id)
            .unwrap()
            .unwrap()
            .new_seat,
        second.session_id
    );
    let request = self_handoff(&child, "hand-area", "h.md");
    let (third, _) = appoint(&store, child_seat, &request).unwrap();
    let area = store.get_portfolio_node(child.node_id).unwrap().unwrap();
    assert_eq!(area.grant.seat_session_id, third.session_id);
    assert_eq!(area.grantor, child.grantor);
    assert_eq!(area.parent_node_id, child.parent_node_id);
}

/// #2021: a self-handoff stays inside the node's own allowance and fences on
/// the grant. A launch outside `allowed_launches`, a stale grant version and a
/// handoff reference on any other target are refused before any session or
/// appointment row exists; an operator re-seat between admission and the
/// handoff wins.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_self_handoff_is_fenced_and_stays_inside_the_node() {
    let store = Store::open_in_memory().unwrap();
    let (a, b) = (project(&store, "A"), project(&store, "B"));
    let (global, seat) = operator_node(&store, "global", &[a, b], None, 0);
    let before = (
        count(&store, "sessions"),
        count(&store, "manager_portfolio_appointments"),
    );
    let mut disallowed = self_handoff(&global, "launch", "h.md");
    disallowed.launch = ManagerLaunchChoiceV2 {
        provider: SessionProvider::Codex,
        model: "gpt-6-astra".into(),
        effort: None,
    };
    let mut stale = self_handoff(&global, "stale", "h.md");
    if let AppointChildTargetV1::Portfolio {
        expected_grant_version,
        ..
    } = &mut stale.target
    {
        *expected_grant_version = Some(global.grant.grant_version + 1);
    }
    let mut outside = self_handoff(&global, "outside", "h.md");
    if let AppointChildTargetV1::Portfolio {
        launch_project_id, ..
    } = &mut outside.target
    {
        *launch_project_id = Some(Uuid::new_v4());
    }
    let mut on_a_pm = appoint_request(AppointChildTargetV1::Project { project_id: a }, "pm");
    on_a_pm.handoff = Some("h.md".into());
    for (request, expected) in [
        (disallowed, GLOBAL_LAUNCH_NOT_ALLOWED),
        (stale, MANAGER_NODE_STALE),
        (outside, MANAGER_PROJECT_NOT_IN_SCOPE),
    ] {
        assert_eq!(
            refusal(store.begin_child_appointment(seat, &request)),
            expected
        );
    }
    let pm_handoff = refusal(store.begin_child_appointment(seat, &on_a_pm));
    assert!(
        pm_handoff.starts_with("portfolio_invalid_request:"),
        "{pm_handoff}"
    );
    assert!(pm_handoff.contains("handoff"), "{pm_handoff}");
    assert!(pm_handoff.contains("node_id"), "{pm_handoff}");
    assert_eq!(
        before,
        (
            count(&store, "sessions"),
            count(&store, "manager_portfolio_appointments")
        )
    );
    // A seat that is not the node's seat has no node to hand on.
    assert_eq!(
        refusal(store.begin_child_appointment(
            session(&store, None),
            &self_handoff(&global, "stranger", "h.md")
        )),
        GLOBAL_MANAGER_NOT_SEAT
    );
    // An operator re-seat between admission and the handoff wins: the
    // handoff is refused and the node stays with the operator's seat.
    let request = self_handoff(&global, "race", "h.md");
    let appointment = store.begin_child_appointment(seat, &request).unwrap();
    launched(&store, &appointment, appointment.launch_project_id);
    let operator_seat = session(&store, None);
    let mut regrant = edit_of(&global, "operator-reseat");
    regrant.seat_session_id = operator_seat;
    let reseated = create(&store, &regrant).unwrap();
    assert_eq!(
        refusal(store.finish_portfolio_appointment(seat, &request, &appointment)),
        GLOBAL_MANAGER_NOT_SEAT
    );
    let node = store.get_portfolio_node(global.node_id).unwrap().unwrap();
    assert_eq!(node.grant.seat_session_id, operator_seat);
    assert_eq!(node.grant.grant_version, reseated.grant.grant_version);
    assert!(
        store
            .last_seat_handoff_of(global.node_id)
            .unwrap()
            .is_none()
    );
}

/// An operator re-grant of the grantor between admission and appointment
/// refuses the appointment; a context-cap successor of the same epoch
/// finishes it.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn the_appointment_is_fenced_on_the_grantor_epoch() {
    let store = Store::open_in_memory().unwrap();
    let (a, b) = (project(&store, "A"), project(&store, "B"));
    let (global, seat) = operator_node(&store, "global", &[a, b], None, 0);
    let request = appoint_request(child_target("area", &[b], 1), "area");
    let appointment = store.begin_child_appointment(seat, &request).unwrap();
    launched(&store, &appointment, b);
    let successor = super::tests::successor_of(&store, seat);
    assert!(store.transfer_global_seat(seat, successor).unwrap());
    let (epoch, _) = store
        .finish_portfolio_appointment(successor, &request, &appointment)
        .unwrap();
    assert!(epoch > 0);
    // A second appointment, then an operator edit of the grantor.
    let request = appoint_request(AppointChildTargetV1::Project { project_id: a }, "pm-a");
    let appointment = store.begin_child_appointment(successor, &request).unwrap();
    launched(&store, &appointment, a);
    let current = store.get_portfolio_node(global.node_id).unwrap().unwrap();
    create(&store, &super::tests::edit_of(&current, "regrant")).unwrap();
    let stale_epoch = refusal(store.finish_project_appointment(successor, &request, &appointment));
    assert!(
        stale_epoch.starts_with(MANAGER_APPOINTMENT_EPOCH_STALE),
        "{stale_epoch}"
    );
    assert!(stale_epoch.contains("refresh"), "{stale_epoch}");
    assert!(stale_epoch.contains("idempotency_key"), "{stale_epoch}");
    assert!(store.get_harness_manager(a).unwrap().is_none());
}

/// Plan §2.4 session control over child seats at depth 3: a seat reads any
/// descendant seat and covered PM seat, halts or continues only a direct
/// child seat, and never reaches an ancestor's or a sibling's seat.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn seats_reach_descendants_read_only_and_direct_children_for_control() {
    let store = Store::open_in_memory().unwrap();
    let (a, b, c, d) = (
        project(&store, "A"),
        project(&store, "B"),
        project(&store, "C"),
        project(&store, "D"),
    );
    let (pinnacle, p_seat) = operator_node(&store, "pinnacle", &[a, b, c, d], None, 0);
    let (global, g_seat) = operator_node(&store, "global", &[a, b, c], Some(&pinnacle), 1);
    let (_, s_seat) = operator_node(&store, "global", &[d], Some(&pinnacle), 1);
    let (_, x_seat) = appoint_child(&store, g_seat, "area", &[b, c], 2);
    let (_, pm_a) = appoint(
        &store,
        g_seat,
        &appoint_request(AppointChildTargetV1::Project { project_id: a }, "pm-a"),
    )
    .map(|(appointment, _)| ((), appointment.session_id))
    .unwrap();
    let _ = global;
    let reach = |caller, target, mutation| {
        store
            .portfolio_seat_reach(caller, target, mutation)
            .unwrap()
    };
    // Reads: every descendant seat and covered PM seat.
    for target in [g_seat, x_seat, pm_a, s_seat] {
        assert!(reach(p_seat, target, false), "pinnacle reads {target}");
    }
    assert!(reach(g_seat, x_seat, false));
    assert!(reach(g_seat, pm_a, false));
    // Control: direct children only.
    assert!(reach(p_seat, g_seat, true));
    assert!(reach(g_seat, x_seat, true));
    assert!(reach(g_seat, pm_a, true));
    assert!(!reach(p_seat, x_seat, true), "a grandchild is not direct");
    assert!(!reach(p_seat, pm_a, true), "a grandchild PM is not direct");
    // Never up or sideways.
    for (caller, target) in [
        (g_seat, p_seat),
        (x_seat, g_seat),
        (x_seat, p_seat),
        (g_seat, s_seat),
        (s_seat, g_seat),
        (s_seat, x_seat),
        (pm_a, g_seat),
    ] {
        for mutation in [false, true] {
            assert!(
                !reach(caller, target, mutation),
                "{caller} -> {target} mutation={mutation}"
            );
        }
    }
    for target in [x_seat, pm_a] {
        let view = store
            .agent_get_progress_snapshot(p_seat, &[target])
            .unwrap();
        assert_eq!(view.rows.len(), 1);
        assert_eq!(view.rows[0].cursor.session_id, target);
    }
    for (caller, target) in [(g_seat, s_seat), (pm_a, g_seat)] {
        let denied = refusal(store.agent_get_progress_snapshot(caller, &[target]));
        assert!(denied.starts_with("agent_verb_scope_denied"), "{denied}");
    }
    let unnamed = store.agent_get_progress_snapshot(p_seat, &[]).unwrap();
    assert!(unnamed.rows.is_empty(), "{:?}", unnamed.rows);
}

/// Issue AC6 (plan §4 I10): appointment rows are retained, their identity is
/// immutable and an appointed row is final; the catalog rewinds and replays.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn appointment_rows_are_retained_immutable_and_final() {
    let store = Store::open_in_memory().unwrap();
    for (kind, name) in crate::store::portfolio_nodes::delegation::CATALOG_OBJECTS {
        let present: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type=?1 AND name=?2",
                params![kind, name],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(present, 1, "{kind} {name}");
    }
    let (a, b) = (project(&store, "A"), project(&store, "B"));
    let (_, seat) = operator_node(&store, "global", &[a, b], None, 0);
    let (appointment, _) = appoint(
        &store,
        seat,
        &appoint_request(AppointChildTargetV1::Project { project_id: a }, "pm-a"),
    )
    .unwrap();
    let id = appointment.id.to_string();
    let other = Uuid::new_v4().to_string();
    let attempts = [
        "DELETE FROM manager_portfolio_appointments WHERE id=?1 AND ?2<>''",
        "UPDATE manager_portfolio_appointments SET session_id=?2 WHERE id=?1",
        "UPDATE manager_portfolio_appointments SET grantor_node_id=?2 WHERE id=?1",
        "UPDATE manager_portfolio_appointments SET target_ref='project:'||?2 WHERE id=?1",
        "UPDATE manager_portfolio_appointments SET idempotency_key=?2 WHERE id=?1",
        "UPDATE manager_portfolio_appointments SET state='launched',scope_version=NULL,policy_version=NULL WHERE id=?1 AND ?2<>''",
        "UPDATE manager_portfolio_appointments SET scope_version=scope_version+1 WHERE id=?1 AND ?2<>''",
    ];
    for sql in attempts {
        assert!(
            store.conn.execute(sql, params![id, other]).is_err(),
            "{sql} was allowed"
        );
    }
    assert_eq!(count(&store, "manager_portfolio_appointments"), 1);
    // A wrong target shape is refused by the CHECK.
    let bad = store.conn.execute(
        "INSERT INTO manager_portfolio_appointments(id,grantor_node_id,grantor_authority_epoch,target_ref,launch_project_id,caller_session_id,idempotency_key,request_digest,session_id,state,created_at,updated_at,reserved_at)
         SELECT ?1,grantor_node_id,grantor_authority_epoch,'area:'||launch_project_id,launch_project_id,caller_session_id,'k2',request_digest,?2,'launched',created_at,updated_at,reserved_at
         FROM manager_portfolio_appointments WHERE id=?3",
        params![Uuid::new_v4().to_string(), Uuid::new_v4().to_string(), id],
    );
    assert!(bad.is_err());
    // Rewind below V156 and replay: the catalog comes back.
    // The step below V156 (V155 once S4's M2 is present).
    let previous = super::super::MIGRATION_STEPS
        .iter()
        .map(|&(step, _)| step)
        .filter(|&step| {
            step < crate::store::portfolio_nodes::delegation::PORTFOLIO_APPOINTMENT_SCHEMA_VERSION
        })
        .max()
        .unwrap();
    super::super::tests::rewind_post_v121_tail_to(&store.conn, previous);
    let gone: i64 = store
        .conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name='manager_portfolio_appointments'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(gone, 0);
    let version: i32 = store
        .conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    store.migrate_v156(version).unwrap();
    let back: i32 = store
        .conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        back,
        crate::store::portfolio_nodes::delegation::PORTFOLIO_APPOINTMENT_SCHEMA_VERSION
    );
}

/// I1: a node-granted configure can never create a root or adopt.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_node_grantor_never_creates_a_root_or_adopts() {
    let store = Store::open_in_memory().unwrap();
    let a = project(&store, "A");
    let (global, _) = operator_node(&store, "global", &[a], None, 0);
    let seat = session(&store, None);
    let rooted = root("rogue", seat, &[a], "rogue");
    assert_eq!(
        refusal(store.configure_portfolio_node(
            &rooted,
            PortfolioGrantor::Node(global.node_id),
            "agent:test"
        )),
        rsi_common::portfolio_nodes::MANAGER_NODE_ROOT_OPERATOR_ONLY
    );
    let mut adopting = root("rogue", seat, &[a], "rogue-adopt");
    adopting.parent_node_id = Some(global.node_id);
    adopting.adopt_node_ids = vec![Uuid::new_v4()];
    assert_eq!(
        refusal(store.configure_portfolio_node(
            &adopting,
            PortfolioGrantor::Node(global.node_id),
            "agent:test"
        )),
        rsi_common::portfolio_nodes::MANAGER_NODE_ROOT_OPERATOR_ONLY
    );
}

/// #1287: a Claude-only node never hands a child node or a PM wider
/// launches or allowances: the operator's configure, a node-created child
/// and the PM policy are all held to the node's own policy.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_claude_only_node_never_hands_down_wider_launches() {
    let store = Store::open_in_memory().unwrap();
    let (a, b) = (project(&store, "A"), project(&store, "B"));
    let codex = ManagerLaunchChoiceV2 {
        provider: SessionProvider::Codex,
        model: "gpt-6-astra".into(),
        effort: None,
    };
    let wide = ManagerPolicyV2 {
        allowed_launches: vec![codex.clone()],
        ..tier_policy(1)
    };
    // The operator cannot configure a widening child policy.
    let seat = session(&store, None);
    let mut request = root("global", seat, &[a, b], "wide-child-policy");
    request.policy = tier_policy(0);
    request.child_policy = Some(wide.clone());
    assert_eq!(
        refusal(create(&store, &request)),
        MANAGER_CAPABILITY_WIDENED
    );
    let mut equal = request.clone();
    equal.idempotency_key = "equal-child-policy".into();
    equal.child_policy = Some(tier_policy(0));
    assert_eq!(refusal(create(&store, &equal)), MANAGER_ALLOWANCE_EXCEEDED);
    // A Claude-only node with no child policy.
    let (_, seat) = operator_node(&store, "global", &[a, b], None, 0);
    let before = (
        count(&store, "sessions"),
        count(&store, "manager_portfolio_appointments"),
    );
    let mut target = child_target("area", &[b], 1);
    if let AppointChildTargetV1::Portfolio { child_policy, .. } = &mut target {
        *child_policy = Some(ManagerPolicyV2 {
            allowed_launches: vec![codex],
            ..tier_policy(2)
        });
    }
    assert_eq!(
        refusal(store.begin_child_appointment(seat, &appoint_request(target, "wide-node"))),
        MANAGER_CAPABILITY_WIDENED
    );
    assert_eq!(
        (
            count(&store, "sessions"),
            count(&store, "manager_portfolio_appointments")
        ),
        before,
        "refused before any session"
    );
    // #1412: the PM it appoints inherits the node's launches live (its own
    // list stays empty), and the gate holds it to the node's Claude launch,
    // never "any".
    appoint(
        &store,
        seat,
        &appoint_request(AppointChildTargetV1::Project { project_id: a }, "pm-a"),
    )
    .unwrap();
    let saved = store.get_harness_manager_policy(a).unwrap().unwrap();
    assert!(saved.policy.allowed_launches.is_empty());
    let pm = store.get_harness_manager(a).unwrap().unwrap();
    store
        .manager_ancestor_launch_gate(&pm, None, &launch())
        .unwrap();
    assert_eq!(
        refusal(store.manager_ancestor_launch_gate(
            &pm,
            None,
            &ManagerLaunchChoiceV2 {
                provider: SessionProvider::Codex,
                model: "gpt-6-astra".into(),
                effort: None,
            }
        )),
        "manager_v2_launch_not_granted"
    );
}

/// #4058: a `succession_launch` in a policy or child_policy an agent hands
/// down is held to the appointing node's launches, like any launch.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_handed_succession_launch_must_be_within_the_node_launches() {
    let store = Store::open_in_memory().unwrap();
    let (a, b) = (project(&store, "A"), project(&store, "B"));
    let (_, seat) = operator_node(&store, "global", &[a, b], None, 0);
    let codex = ManagerLaunchChoiceV2 {
        provider: SessionProvider::Codex,
        model: "gpt-6-astra".into(),
        effort: None,
    };
    let before = (
        count(&store, "sessions"),
        count(&store, "manager_portfolio_appointments"),
    );
    let named = |text: String| {
        assert!(
            text.starts_with(MANAGER_CAPABILITY_WIDENED) && text.contains("succession_launch"),
            "{text}"
        );
    };
    // The node's own `policy` field.
    let mut target = child_target("area", &[b], 1);
    if let AppointChildTargetV1::Portfolio { policy, .. } = &mut target {
        policy.as_mut().unwrap().succession_launch = Some(codex.clone());
    }
    named(refusal(store.begin_child_appointment(
        seat,
        &appoint_request(target, "wide-policy"),
    )));
    // The `child_policy` it hands the PMs it appoints.
    let mut target = child_target("area2", &[b], 1);
    if let AppointChildTargetV1::Portfolio { child_policy, .. } = &mut target {
        *child_policy = Some(ManagerPolicyV2 {
            succession_launch: Some(codex),
            ..tier_policy(2)
        });
    }
    named(refusal(store.begin_child_appointment(
        seat,
        &appoint_request(target, "wide-child-policy"),
    )));
    assert_eq!(
        (
            count(&store, "sessions"),
            count(&store, "manager_portfolio_appointments")
        ),
        before,
        "refused before any session"
    );
    // #4059: the full launch-choice check runs when a node policy is saved.
    let mut target = child_target("area4", &[b], 1);
    if let AppointChildTargetV1::Portfolio { policy, .. } = &mut target {
        policy.as_mut().unwrap().succession_launch = Some(ManagerLaunchChoiceV2 {
            provider: SessionProvider::Claude,
            model: "claude-opus-5-5".into(),
            effort: Some("ultra".into()),
        });
    }
    assert_eq!(
        refusal(store.begin_child_appointment(seat, &appoint_request(target, "bad-effort"))),
        "manager_succession_launch_invalid"
    );
    // A launch inside the node's launches is a legitimate throttle.
    let mut target = child_target("area3", &[b], 1);
    if let AppointChildTargetV1::Portfolio { policy, .. } = &mut target {
        policy.as_mut().unwrap().succession_launch = Some(launch());
    }
    appoint(&store, seat, &appoint_request(target, "narrow-policy")).unwrap();
}

/// #1412: a PM appointed under a node resolves its launches live against the
/// node's grant. Widening the grant after the appointment reaches the PM at
/// its next launch; narrowing it takes the launch away again.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_pms_launches_follow_the_grant_after_the_appointment() {
    let store = Store::open_in_memory().unwrap();
    let (a, b) = (project(&store, "A"), project(&store, "B"));
    let (node, seat) = operator_node(&store, "global", &[a, b], None, 0);
    appoint(
        &store,
        seat,
        &appoint_request(AppointChildTargetV1::Project { project_id: a }, "pm-a"),
    )
    .unwrap();
    let pm = store.get_harness_manager(a).unwrap().unwrap();
    let sonnet = ManagerLaunchChoiceV2 {
        provider: SessionProvider::Claude,
        model: "claude-sonnet-5-5".into(),
        effort: Some("high".into()),
    };
    assert_eq!(
        refusal(store.manager_ancestor_launch_gate(&pm, None, &sonnet)),
        "manager_v2_launch_not_granted",
        "a grant holding only the manager model refuses a worker launch"
    );
    let inspected_launches = |store: &Store| {
        use rsi_common::harness_manager_v2::{
            AgentManagerInspectRequestV2, ManagerInspectSectionV2,
        };
        let inspected = store
            .manager_v2_inspect(
                pm.manager_session_id,
                &AgentManagerInspectRequestV2 {
                    section: ManagerInspectSectionV2::Resources,
                    ..Default::default()
                },
            )
            .unwrap();
        inspected.policy.unwrap().policy.allowed_launches
    };
    assert_eq!(inspected_launches(&store), vec![launch()]);
    assert_eq!(
        refusal(store.manager_launch_policy_gate(&pm, &[], None, &sonnet)),
        format!(
            "manager_v2_launch_not_granted: allowed_launches={}; {}",
            serde_json::to_string(&vec![launch()]).unwrap(),
            missing_from_global(&node, &sonnet)
        )
    );
    // #1047: a saved list the node's grant narrows names that node and the
    // counts; the code prefix and the resolved list stay as they were.
    // #7250: then the layer that lacks the launch (the global grant).
    assert_eq!(
        refusal(store.manager_launch_policy_gate(&pm, &[launch(), sonnet.clone()], None, &sonnet)),
        format!(
            "manager_v2_launch_not_granted: allowed_launches={}; saved 2, effective 1, narrowed by ancestor node {}: {}; {}",
            serde_json::to_string(&vec![launch()]).unwrap(),
            node.node_id,
            rsi_common::grant_narrowing::PortfolioLaunchRuleV1::GrantList { grant: 1 }.message(),
            missing_from_global(&node, &sonnet)
        )
    );
    let mut widen = edit_of(&node, "widen-launches");
    widen.allowed_launches = vec![launch(), sonnet.clone()];
    let widened = create(&store, &widen).unwrap();
    assert_eq!(inspected_launches(&store), vec![launch(), sonnet.clone()]);
    store
        .manager_launch_policy_gate(&pm, &[], None, &sonnet)
        .unwrap();
    // An explicit local list still narrows the inherited ceiling.
    assert!(
        store
            .manager_launch_policy_gate(&pm, &[launch()], None, &sonnet)
            .is_err()
    );
    // The PM was appointed before the widening; its policy was not rewritten.
    let pm = store.get_harness_manager(a).unwrap().unwrap();
    store
        .manager_ancestor_launch_gate(&pm, None, &sonnet)
        .unwrap();
    assert_eq!(
        store.manager_effective_launches(&pm, &[]).unwrap(),
        vec![launch(), sonnet.clone()]
    );
    store
        .manager_ancestor_launch_gate(&pm, None, &launch())
        .unwrap();
    let mut narrow = edit_of(&widened, "narrow-launches");
    narrow.allowed_launches = vec![launch()];
    create(&store, &narrow).unwrap();
    assert_eq!(inspected_launches(&store), vec![launch()]);
    assert!(
        store
            .manager_launch_policy_gate(&pm, &[], None, &sonnet)
            .is_err()
    );
    let pm = store.get_harness_manager(a).unwrap().unwrap();
    assert_eq!(
        store
            .manager_effective_launches(&pm, &[launch(), sonnet.clone()])
            .unwrap(),
        vec![launch()],
        "an existing copied PM list is clamped by the live grant"
    );
    assert_eq!(
        refusal(store.manager_ancestor_launch_gate(&pm, None, &sonnet)),
        "manager_v2_launch_not_granted"
    );
}

/// #7302: an empty ancestor `project_policy.allowed_launches` is no further
/// narrowing for every PM: a saved list is bounded by the ancestor grant's
/// own `allowed_launches` (never zero by itself, never wider than the grant),
/// an empty saved list inherits that list, and a non-empty project policy
/// list still narrows both. A refusal names the counts, the node and the rule.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn an_empty_ancestor_project_policy_list_bounds_a_saved_list_by_the_grant_7302() {
    use rsi_common::grant_narrowing::PortfolioLaunchRuleV1;
    let store = Store::open_in_memory().unwrap();
    let a = project(&store, "A");
    let (node, seat) = operator_node(&store, "global", &[a], None, 0);
    let claude = |model: &str| ManagerLaunchChoiceV2 {
        provider: SessionProvider::Claude,
        model: model.into(),
        effort: Some("high".into()),
    };
    let (opus, sonnet, sonnet46, haiku) = (
        launch(),
        claude("claude-sonnet-5-5"),
        claude("claude-sonnet-4-6"),
        claude("claude-haiku-4-5"),
    );
    let outside = ManagerLaunchChoiceV2 {
        provider: SessionProvider::Codex,
        model: "gpt-5.5".into(),
        effort: Some("high".into()),
    };
    let granted = vec![
        opus.clone(),
        sonnet.clone(),
        sonnet46.clone(),
        haiku.clone(),
    ];
    let mut grant = edit_of(&node, "grant-four");
    grant.allowed_launches = granted.clone();
    let node = create(&store, &grant).unwrap();
    assert_eq!(node.grant.project_policy.allowed_launches, vec![]);
    appoint(
        &store,
        seat,
        &appoint_request(AppointChildTargetV1::Project { project_id: a }, "pm-a"),
    )
    .unwrap();
    let pm = store.get_harness_manager(a).unwrap().unwrap();

    // An empty saved list inherits the grant's own list (unchanged).
    assert_eq!(store.manager_effective_launches(&pm, &[]).unwrap(), granted);
    // A saved list is intersected with that same grant list: not zero, and
    // the entry the operator never granted stays out.
    let saved = vec![opus.clone(), sonnet.clone(), outside.clone()];
    assert_eq!(
        store.manager_effective_launches(&pm, &saved).unwrap(),
        vec![opus.clone(), sonnet.clone()]
    );
    store
        .manager_launch_policy_gate(&pm, &saved, None, &sonnet)
        .unwrap();
    // Never wider than the grant: the saved entry outside it is refused, and
    // the refusal says the empty project policy list did not narrow.
    assert_eq!(
        refusal(store.manager_launch_policy_gate(&pm, &saved, None, &outside)),
        format!(
            "manager_v2_launch_not_granted: allowed_launches={}; saved 3, effective 2, narrowed by ancestor node {}: {}; {}",
            serde_json::to_string(&vec![opus.clone(), sonnet.clone()]).unwrap(),
            node.node_id,
            PortfolioLaunchRuleV1::GrantList { grant: 4 }.message(),
            missing_from_global(&node, &outside)
        )
    );
    // A saved list wholly outside the grant empties, and the refusal names
    // the rule and the remedy rather than reading as a deny-all policy.
    let emptied = refusal(store.manager_launch_policy_gate(
        &pm,
        std::slice::from_ref(&outside),
        None,
        &outside,
    ));
    assert!(
        emptied.starts_with(&format!(
            "manager_v2_launch_not_granted: allowed_launches=[]; saved 1, effective 0, narrowed by ancestor node {}: its project_policy.allowed_launches is empty (no further narrowing), so the bound is its grant's own allowed_launches (4 entries); no saved entry is within that bound",
            node.node_id
        )),
        "{emptied}"
    );

    // A non-empty ancestor project policy list still narrows both PMs.
    let mut narrow = edit_of(&node, "narrow-policy-7302");
    narrow.policy.allowed_launches = vec![opus.clone(), sonnet46.clone()];
    let node = create(&store, &narrow).unwrap();
    let pm = store.get_harness_manager(a).unwrap().unwrap();
    assert_eq!(
        store.manager_effective_launches(&pm, &[]).unwrap(),
        vec![opus.clone(), sonnet46.clone()]
    );
    assert_eq!(
        store.manager_effective_launches(&pm, &saved).unwrap(),
        vec![opus.clone()]
    );
    assert_eq!(
        refusal(store.manager_launch_policy_gate(&pm, &saved, None, &sonnet)),
        format!(
            "manager_v2_launch_not_granted: allowed_launches={}; saved 3, effective 1, narrowed by ancestor node {}: {}; {}",
            serde_json::to_string(&vec![opus.clone()]).unwrap(),
            node.node_id,
            PortfolioLaunchRuleV1::PolicyNarrows {
                grant: 4,
                policy: 2,
                bound: 2
            }
            .message(),
            rsi_common::grant_layers::MissingLaunchLayerV1::NodeProjectPolicy {
                node: node.node_id.to_string(),
                tier: "global".into(),
                policy: 2,
            }
            .message(&sonnet)
        )
    );
}

/// #1303, #7605: the policy editor words an empty saved "Allowed models" list
/// from the same constants this test pins against the gate: an empty list is
/// no restriction of its own (it inherits), and with nothing to inherit, as
/// for this seat on a host that is no satellite, the launch is refused, so
/// the row says both.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn editor_empty_allowed_models_text_agrees_with_the_launch_gate() {
    use rsi_common::satellite_manager_policy::{
        EMPTY_ALLOWED_MODELS_HELP, EMPTY_ALLOWED_MODELS_ROW, EMPTY_ALLOWED_MODELS_SUMMARY,
    };
    let store = Store::open_in_memory().unwrap();
    let a = project(&store, "A");
    let seat = session(&store, Some(a));
    let independent = store
        .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
            project_id: a,
            session_id: seat,
            group_ids: vec![],
            epic_ids: None,
            expected_row_version: 0,
        })
        .unwrap();
    assert!(
        refusal(store.manager_launch_policy_gate(&independent, &[], None, &launch()))
            .starts_with("manager_v2_launch_not_granted")
    );
    assert!(EMPTY_ALLOWED_MODELS_ROW.contains("launches nothing"));
    assert!(EMPTY_ALLOWED_MODELS_ROW.contains("no restriction (inherits)"));
    assert!(EMPTY_ALLOWED_MODELS_SUMMARY.contains("no restriction (inherits"));
    assert!(EMPTY_ALLOWED_MODELS_HELP.contains("manager_v2_launch_not_granted"));
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn an_inherited_pm_without_ancestors_fails_closed() {
    use rsi_common::portfolio_nodes::RevokePortfolioNodeRequestV1;
    let store = Store::open_in_memory().unwrap();
    let a = project(&store, "A");
    let root_seat = session(&store, Some(a));
    let independent = store
        .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
            project_id: a,
            session_id: root_seat,
            group_ids: vec![],
            epic_ids: None,
            expected_row_version: 0,
        })
        .unwrap();
    store
        .manager_ancestor_launch_gate(&independent, None, &launch())
        .unwrap();
    assert_eq!(
        store.manager_effective_launches(&independent, &[]).unwrap(),
        vec![]
    );
    assert_eq!(
        refusal(store.manager_launch_policy_gate(&independent, &[], None, &launch())),
        format!(
            "manager_v2_launch_not_granted: allowed_launches=[]; {}",
            rsi_common::satellite_manager_policy::NO_LAUNCH_CHOICES_HINT
        )
    );
    store
        .manager_launch_policy_gate(&independent, &[launch()], None, &launch())
        .unwrap();

    let (node, seat) = operator_node(&store, "global", &[a], None, 0);
    appoint(
        &store,
        seat,
        &appoint_request(AppointChildTargetV1::Project { project_id: a }, "inherit"),
    )
    .unwrap();
    let pm = store.get_harness_manager(a).unwrap().unwrap();
    store
        .manager_ancestor_launch_gate(&pm, None, &launch())
        .unwrap();
    store
        .revoke_portfolio_node(&RevokePortfolioNodeRequestV1 {
            node_id: node.node_id,
            expected_grant_version: node.grant.grant_version,
            expected_authority_epoch: node.authority_epoch,
            idempotency_key: "remove-last-ancestor".into(),
        })
        .unwrap();
    assert_eq!(store.manager_effective_launches(&pm, &[]).unwrap(), vec![]);
    assert_eq!(
        refusal(store.manager_launch_policy_gate(&pm, &[], None, &launch())),
        format!(
            "manager_v2_launch_not_granted: allowed_launches=[]; {}",
            rsi_common::satellite_manager_policy::NO_LAUNCH_CHOICES_HINT
        )
    );
    assert_eq!(
        store
            .satellite_manager_launches()
            .unwrap()
            .into_iter()
            .find(|row| row.project_id == a)
            .map(|row| row.launches),
        Some(0)
    );
    assert_eq!(
        refusal(store.manager_ancestor_launch_gate(&pm, None, &launch())),
        "manager_v2_launch_not_granted"
    );
}

/// #1288: an unfinished appointment is authorized again before its replay
/// may launch: after an operator re-grant of the grantor it is refused.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn an_unfinished_replay_is_authorized_again() {
    let store = Store::open_in_memory().unwrap();
    let (a, b) = (project(&store, "A"), project(&store, "B"));
    let (global, seat) = operator_node(&store, "global", &[a, b], None, 0);
    let request = appoint_request(AppointChildTargetV1::Project { project_id: a }, "pm-a");
    let first = store.begin_child_appointment(seat, &request).unwrap();
    // A replay of the same unfinished appointment is admitted again.
    let replay = store.begin_child_appointment(seat, &request).unwrap();
    assert_eq!(replay.session_id, first.session_id);
    assert!(replay.appointed.is_none());
    let current = store.get_portfolio_node(global.node_id).unwrap().unwrap();
    let mut narrowed = super::tests::edit_of(&current, "narrow");
    narrowed.project_ids = vec![b];
    create(&store, &narrowed).unwrap();
    let stale_replay = refusal(store.begin_child_appointment(seat, &request));
    assert!(
        stale_replay.starts_with(MANAGER_APPOINTMENT_EPOCH_STALE),
        "{stale_replay}"
    );
    assert!(stale_replay.contains("refresh"), "{stale_replay}");
    assert!(stale_replay.contains("idempotency_key"), "{stale_replay}");
    let fresh = appoint_request(AppointChildTargetV1::Project { project_id: b }, "pm-b-new");
    let admitted = store.begin_child_appointment(seat, &fresh).unwrap();
    assert!(admitted.appointed.is_none());
    let stranger = session(&store, None);
    assert_eq!(
        refusal(store.begin_child_appointment(stranger, &request)),
        GLOBAL_MANAGER_NOT_SEAT
    );
}

/// #1289: a handed policy that does not fit the target project is refused
/// before any launch, and a policy save that fails at the appointment rolls
/// back the seat change: the previous PM stays.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn the_pm_seat_and_its_policy_change_together_or_not_at_all() {
    let store = Store::open_in_memory().unwrap();
    let (a, b) = (project(&store, "A"), project(&store, "B"));
    let group_a = super::tests::hosted(&store, a, None, SessionKind::Group);
    let seat = session(&store, None);
    let mut request = root("global", seat, &[a, b], "grouped");
    request.policy = tier_policy(0);
    request.child_policy = Some(ManagerPolicyV2 {
        group_ids: vec![group_a],
        ..tier_policy(1)
    });
    create(&store, &request).unwrap();
    let before = (
        count(&store, "sessions"),
        count(&store, "manager_portfolio_appointments"),
    );
    assert_eq!(
        refusal(store.begin_child_appointment(
            seat,
            &appoint_request(AppointChildTargetV1::Project { project_id: b }, "pm-b")
        )),
        "manager_v2_group_out_of_scope"
    );
    assert_eq!(
        (
            count(&store, "sessions"),
            count(&store, "manager_portfolio_appointments")
        ),
        before
    );
    // Project A fits; the operator's PM is in place.
    let old_pm = session(&store, Some(a));
    store
        .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
            project_id: a,
            session_id: old_pm,
            epic_ids: None,
            group_ids: vec![],
            expected_row_version: 0,
        })
        .unwrap();
    let request = appoint_request(AppointChildTargetV1::Project { project_id: a }, "pm-a");
    let appointment = store.begin_child_appointment(seat, &request).unwrap();
    launched(&store, &appointment, a);
    store
        .conn
        .execute_batch(
            "CREATE TRIGGER test_policy_save_fails BEFORE INSERT ON harness_manager_v2_policies
             BEGIN SELECT RAISE(ABORT,'injected policy failure'); END;",
        )
        .unwrap();
    let error = store
        .finish_project_appointment(seat, &request, &appointment)
        .unwrap_err();
    assert!(
        error.to_string().contains("injected policy failure"),
        "{error}"
    );
    let config = store.get_harness_manager(a).unwrap().unwrap();
    assert_eq!(
        config.current_session_id,
        Some(old_pm),
        "the seat change rolled back"
    );
    store
        .conn
        .execute_batch("DROP TRIGGER test_policy_save_fails;")
        .unwrap();
    let versions = store
        .finish_project_appointment(seat, &request, &appointment)
        .unwrap();
    let config = store.get_harness_manager(a).unwrap().unwrap();
    assert_eq!(config.current_session_id, Some(appointment.session_id));
    let policy = store.get_harness_manager_policy(a).unwrap().unwrap();
    assert!(!policy.revoked);
    assert_eq!(versions, (policy.scope_version, policy.row_version));
}

/// #1290: launched-but-unappointed appointments reserve their reports, so
/// concurrent appointments cannot pass `max_direct_reports`; a failed launch
/// releases its reservation.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn in_flight_appointments_reserve_direct_reports() {
    let store = Store::open_in_memory().unwrap();
    let projects: Vec<Uuid> = (0..4).map(|n| project(&store, &format!("P{n}"))).collect();
    let seat = session(&store, None);
    let mut request = root("global", seat, &projects, "capped");
    request.policy = tier_policy(0);
    request.max_direct_reports = 2;
    create(&store, &request).unwrap();
    let first = appoint_request(child_target("one", &projects[..1], 1), "one");
    let second = appoint_request(
        AppointChildTargetV1::Project {
            project_id: projects[1],
        },
        "two",
    );
    let one = store.begin_child_appointment(seat, &first).unwrap();
    let two = store.begin_child_appointment(seat, &second).unwrap();
    let third = appoint_request(child_target("three", &projects[2..3], 1), "three");
    assert_eq!(
        refusal(store.begin_child_appointment(seat, &third)),
        MANAGER_DIRECT_REPORT_CAP
    );
    // Both reserved appointments still finish (each excludes itself).
    launched(&store, &one, projects[0]);
    store
        .finish_portfolio_appointment(seat, &first, &one)
        .unwrap();
    launched(&store, &two, projects[1]);
    store
        .update_session_status(two.session_id, SessionStatus::Failed)
        .unwrap();
    // A failed launch releases its reservation.
    store.begin_child_appointment(seat, &third).unwrap();
}

/// #1291: an appointed row must carry both versions.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn an_appointed_row_needs_both_versions() {
    let store = Store::open_in_memory().unwrap();
    let (a, b) = (project(&store, "A"), project(&store, "B"));
    let (_, seat) = operator_node(&store, "global", &[a, b], None, 0);
    let appointment = store
        .begin_child_appointment(
            seat,
            &appoint_request(AppointChildTargetV1::Project { project_id: a }, "pm-a"),
        )
        .unwrap();
    for sql in [
        "UPDATE manager_portfolio_appointments SET state='appointed' WHERE id=?1",
        "UPDATE manager_portfolio_appointments SET state='appointed',scope_version=3 WHERE id=?1",
        "UPDATE manager_portfolio_appointments SET state='appointed',policy_version=3 WHERE id=?1",
    ] {
        assert!(
            store
                .conn
                .execute(sql, [appointment.id.to_string()])
                .is_err(),
            "{sql} was allowed"
        );
    }
}

/// An active area delegate under `project`'s legacy root (raw rows: the
/// delegate-free refusal reads only these).
fn area_delegate(store: &Store, project: Uuid) {
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
    let (root, child) = (Uuid::new_v4(), Uuid::new_v4());
    for (id, parent, legacy) in [(root, None, Some(project)), (child, Some(root), None)] {
        store
            .conn
            .execute(
                "INSERT INTO manager_nodes(id,parent_node_id,legacy_project_id,seat_root_session_id,state,grant_version,policy_version,authority_epoch,created_at,updated_at)
                 VALUES(?1,?2,?3,?4,'active',1,0,1,?5,?5)",
                params![
                    id.to_string(),
                    parent.map(|p: Uuid| p.to_string()),
                    legacy.map(|p: Uuid| p.to_string()),
                    session(store, Some(project)).to_string(),
                    now
                ],
            )
            .unwrap();
    }
}

/// #1297: a replay runs the full pre-launch preflight again: an area
/// delegate added before the retry refuses it, so it never launches.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_replay_runs_the_area_delegate_preflight() {
    let store = Store::open_in_memory().unwrap();
    let (a, b) = (project(&store, "A"), project(&store, "B"));
    let (_, seat) = operator_node(&store, "global", &[a, b], None, 0);
    let request = appoint_request(AppointChildTargetV1::Project { project_id: a }, "pm-a");
    let admitted = store.begin_child_appointment(seat, &request).unwrap();
    area_delegate(&store, a);
    let error = store.begin_child_appointment(seat, &request).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("manager_node_root_has_active_delegates"),
        "{error}"
    );
    assert!(store.get_session(admitted.session_id).unwrap().is_none());
}

/// #1298: at the manager-scope limit a fresh PM request for a scope-less
/// project is refused before any launch, and in-flight appointments count.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn the_manager_scope_limit_is_checked_before_launch() {
    let store = Store::open_in_memory().unwrap();
    let (a, b) = (project(&store, "A"), project(&store, "B"));
    let (_, seat) = operator_node(&store, "global", &[a, b], None, 0);
    // 63 scopes elsewhere leave one slot.
    for n in 0..63 {
        let other = project(&store, &format!("other{n}"));
        let pm = session(&store, Some(other));
        store
            .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
                project_id: other,
                session_id: pm,
                epic_ids: None,
                group_ids: vec![],
                expected_row_version: 0,
            })
            .unwrap();
    }
    let first = appoint_request(AppointChildTargetV1::Project { project_id: a }, "pm-a");
    store.begin_child_appointment(seat, &first).unwrap();
    let before = (
        count(&store, "sessions"),
        count(&store, "manager_portfolio_appointments"),
    );
    // A's in-flight appointment holds the last slot.
    assert_eq!(
        refusal(store.begin_child_appointment(
            seat,
            &appoint_request(AppointChildTargetV1::Project { project_id: b }, "pm-b")
        )),
        "manager_project_limit_reached"
    );
    assert_eq!(
        (
            count(&store, "sessions"),
            count(&store, "manager_portfolio_appointments")
        ),
        before
    );
    // The holder itself still replays (it excludes its own reservation).
    store.begin_child_appointment(seat, &first).unwrap();
}

/// #1299: a replay renews its reservation under the lock with the cap
/// rechecked. Under a one-report cap, an expired retry and a fresh request
/// never both get through.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn an_expired_retry_and_a_fresh_request_never_both_launch() {
    let store = Store::open_in_memory().unwrap();
    let projects: Vec<Uuid> = (0..4).map(|n| project(&store, &format!("P{n}"))).collect();
    let seat = session(&store, None);
    let mut request = root("global", seat, &projects, "cap-one");
    request.policy = tier_policy(0);
    request.max_direct_reports = 1;
    create(&store, &request).unwrap();
    let expire = |id: Uuid| {
        let old = (chrono::Utc::now() - chrono::Duration::hours(1))
            .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        store
            .conn
            .execute(
                "UPDATE manager_portfolio_appointments SET reserved_at=?2 WHERE id=?1",
                params![id.to_string(), old],
            )
            .unwrap();
    };
    let retry = appoint_request(child_target("a", &projects[..1], 1), "retry");
    let a = store.begin_child_appointment(seat, &retry).unwrap();
    expire(a.id);
    // The lapsed reservation frees the slot for a fresh request ...
    let fresh = appoint_request(child_target("b", &projects[1..2], 1), "fresh");
    let b = store.begin_child_appointment(seat, &fresh).unwrap();
    // ... and the expired retry may then not launch as well.
    assert_eq!(
        refusal(store.begin_child_appointment(seat, &retry)),
        MANAGER_DIRECT_REPORT_CAP
    );
    // The other order: B's launch failed and its slot lapsed; A's retry
    // renews its reservation, and a new fresh request is refused.
    launched(&store, &b, projects[1]);
    store
        .update_session_status(b.session_id, SessionStatus::Failed)
        .unwrap();
    let renewed = store.begin_child_appointment(seat, &retry).unwrap();
    assert_eq!(renewed.session_id, a.session_id);
    let reserved_at: String = store
        .conn
        .query_row(
            "SELECT reserved_at FROM manager_portfolio_appointments WHERE id=?1",
            [a.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        (chrono::Utc::now() - crate::store::parse_timestamp(&reserved_at).unwrap()).num_seconds()
            < 60,
        "the replay renewed its reservation"
    );
    assert_eq!(
        refusal(store.begin_child_appointment(
            seat,
            &appoint_request(child_target("c", &projects[2..3], 1), "fresh-2")
        )),
        MANAGER_DIRECT_REPORT_CAP
    );
}

// ---- #1314: an appointment passes its grantor's manager resource gates ----

/// An operator-granted node at `level` with `edit` applied to its policy.
fn node_with(
    store: &Store,
    label: &str,
    projects: &[Uuid],
    parent: Option<&PortfolioNodeV1>,
    level: u16,
    edit: impl FnOnce(&mut ManagerPolicyV2),
) -> (PortfolioNodeV1, Uuid) {
    // This policy fixture exercises metered budgets.
    store
        .set_daemon_setting("claude_billing_mode", "metered_api")
        .unwrap();
    store
        .set_daemon_setting("codex_billing_mode", "metered_api")
        .unwrap();
    let seat = session(store, None);
    let mut request = root(label, seat, projects, &format!("op-{label}-{seat}"));
    request.parent_node_id = parent.map(|parent| parent.node_id);
    request.policy = tier_policy(level);
    edit(&mut request.policy);
    (create(store, &request).unwrap(), seat)
}

/// The operator pauses `node` (an edit: a new grant and epoch for it only).
fn pause(store: &Store, node: &PortfolioNodeV1) {
    let mut edit = super::tests::edit_of(node, &format!("pause-{}", node.node_id));
    edit.policy.paused = true;
    create(store, &edit).unwrap();
}

/// One running worker inside a live Epic of `project`: an active session in
/// every portfolio cohort covering the project.
fn busy_worker(store: &Store, project: Uuid) {
    let mut parent = None;
    for (kind, status) in [
        (SessionKind::Group, SessionStatus::Completed),
        (SessionKind::Epic, SessionStatus::Completed),
        (SessionKind::Task, SessionStatus::Running),
    ] {
        let mut row = test_session(Uuid::new_v4(), PathBuf::from("/tmp/portfolio"));
        row.project_id = Some(project);
        row.parent_id = parent;
        row.session_kind = kind;
        row.status = status;
        store.insert_session(&row).unwrap();
        parent = Some(row.id);
    }
}

/// The Model Control admission of an appointment seat's launch, as the
/// daemon's launch funnel makes it immediately before the provider runs.
fn admit_seat(
    store: &Store,
    appointment: &ChildAppointment,
) -> Result<crate::store::StoreAdmissionOutcome> {
    use rsi_common::model_control::{InvocationOwner, ModelInvocationPurpose, ModelTier};
    let request = crate::model_control::ModelAdmissionRequest {
        explicit_endpoint: false,
        purpose: ModelInvocationPurpose::SessionLaunchFresh,
        provider: Some("Claude".into()),
        model: Some(launch().model),
        backend: Some("Claude".into()),
        effort: launch().effort,
        trigger: "delegated appointment".into(),
        owner: InvocationOwner {
            session_id: Some(appointment.session_id),
            project_id: Some(appointment.launch_project_id),
            ..Default::default()
        },
        dedup_key: Some(format!("global.appoint:{}", appointment.session_id)),
        request_fingerprint: Some("sha256:appointment-test".into()),
        parent_invocation_id: None,
        retry_of_invocation_id: None,
        expected_usage: None,
        baseline_input_tokens: 0,
        baseline_output_tokens: 0,
        baseline_cache_creation_tokens: 0,
        baseline_cache_read_tokens: 0,
        baseline_reasoning_tokens: 0,
        baseline_embedding_input_count: 0,
        baseline_wall_time_ms: 0,
    };
    let origin = store.manager_v2_appointment_origin(
        appointment.session_id,
        Some(appointment.launch_project_id),
    )?;
    store.admit_model_invocation_with_launch_origin(
        Uuid::new_v4(),
        *crate::model_control::registry::entry(request.purpose),
        ModelTier::Standard,
        &request,
        Some(&origin),
    )
}

fn assert_denied(outcome: crate::store::StoreAdmissionOutcome, code: &str) {
    assert!(
        matches!(&outcome, crate::store::StoreAdmissionOutcome::Denied { reason, .. } if reason.contains(code)),
        "{outcome:?}; expected {code}"
    );
}

/// Refused at admission: nothing recorded, nothing launched.
fn assert_refused_before_any_effect(
    store: &Store,
    caller: Uuid,
    request: &AgentManagerAppointChildRequestV1,
    expected: &str,
) {
    let before = (
        count(store, "sessions"),
        count(store, "manager_portfolio_appointments"),
    );
    let actual = refusal(store.begin_child_appointment(caller, request));
    assert!(
        actual == expected || actual.starts_with(&format!("{expected}:")),
        "expected refusal prefix {expected}, got {actual}"
    );
    assert_eq!(
        (
            count(store, "sessions"),
            count(store, "manager_portfolio_appointments")
        ),
        before,
        "a resource refusal records and launches nothing"
    );
}

/// A new-child target at `level` launching in `launch_project`, with `edit`
/// applied to its policy (it must still narrow the grantor's).
fn child_with(
    key: &str,
    projects: &[Uuid],
    level: u16,
    launch_project: Uuid,
    edit: impl FnOnce(&mut ManagerPolicyV2),
) -> AgentManagerAppointChildRequestV1 {
    let mut request = appoint_request(child_target(key, projects, level), key);
    if let AppointChildTargetV1::Portfolio {
        policy: Some(policy),
        launch_project_id,
        ..
    } = &mut request.target
    {
        edit(policy);
        *launch_project_id = Some(launch_project);
    }
    request
}

fn pm(project_id: Uuid, key: &str) -> AgentManagerAppointChildRequestV1 {
    appoint_request(AppointChildTargetV1::Project { project_id }, key)
}

/// The grantor's own policy: paused, at its concurrency cap, or out of
/// lifetime creation allowance refuses a project and a portfolio target
/// before any effect, as its own `create_session` would be.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn an_appointment_obeys_the_grantors_own_pause_concurrency_and_allowance() {
    let store = Store::open_in_memory().unwrap();
    let ps: Vec<Uuid> = (0..9).map(|n| project(&store, &format!("P{n}"))).collect();

    let (_, paused) = node_with(&store, "paused", &ps[0..3], None, 0, |p| p.paused = true);
    for request in [
        pm(ps[0], "paused-pm"),
        child_with("paused-child", &ps[2..3], 1, ps[2], |_| {}),
    ] {
        assert_refused_before_any_effect(&store, paused, &request, "manager_v2_policy_paused");
    }

    let (_, full) = node_with(&store, "full", &ps[3..6], None, 0, |p| {
        p.max_active_sessions = 2;
    });
    busy_worker(&store, ps[3]);
    busy_worker(&store, ps[3]);
    for request in [
        pm(ps[3], "full-pm"),
        child_with("full-child", &ps[3..4], 1, ps[3], |p| {
            p.max_active_sessions = 1;
        }),
    ] {
        assert_refused_before_any_effect(&store, full, &request, "manager_v2_concurrency_capacity");
    }
    // Another project's cohort is not full.
    appoint(&store, full, &pm(ps[4], "full-pm-e")).unwrap();

    let (_, spent) = node_with(&store, "spent", &ps[6..9], None, 0, |p| {
        p.max_created_sessions = 1;
    });
    // The first seat is charged to its grantor (#1301) ...
    appoint(&store, spent, &pm(ps[6], "spent-pm-g")).unwrap();
    // ... so neither a second PM there nor a child seat launching there fits
    // its allowance; another project's allowance is untouched.
    assert_refused_before_any_effect(
        &store,
        spent,
        &pm(ps[6], "spent-pm-again"),
        "manager_v2_creation_limit",
    );
    let narrow = |p: &mut ManagerPolicyV2| p.max_created_sessions = 0;
    assert_refused_before_any_effect(
        &store,
        spent,
        &child_with("spent-child", &ps[6..7], 1, ps[6], narrow),
        "manager_v2_creation_limit",
    );
    appoint(&store, spent, &pm(ps[7], "spent-pm-h")).unwrap();
}

/// Every ancestor's caps apply too: a paused ancestor, and an ancestor
/// whose allowance in the project its own seats used up, refuse a
/// descendant's appointment of a project or portfolio seat.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn an_appointment_obeys_every_ancestors_pause_and_allowance() {
    let store = Store::open_in_memory().unwrap();
    let ps: Vec<Uuid> = (0..4).map(|n| project(&store, &format!("P{n}"))).collect();
    let (paused_root, _) = node_with(&store, "root", &ps, None, 0, |p| p.paused = true);
    let (_, mid) = node_with(&store, "mid", &ps[1..], Some(&paused_root), 1, |_| {});
    for request in [
        pm(ps[1], "under-paused-pm"),
        child_with("leaf", &ps[2..3], 2, ps[2], |_| {}),
    ] {
        assert_refused_before_any_effect(&store, mid, &request, "manager_v2_policy_paused");
    }

    let qs: Vec<Uuid> = (0..4).map(|n| project(&store, &format!("Q{n}"))).collect();
    let (top, top_seat) = node_with(&store, "top", &qs, None, 0, |p| {
        p.max_created_sessions = 2;
    });
    let (_, low) = node_with(&store, "low", &qs[2..], Some(&top), 1, |p| {
        p.max_created_sessions = 1;
    });
    // The ancestor's own seats (a PM, then its replacement) use up its
    // allowance in Q2 ...
    appoint(&store, top_seat, &pm(qs[2], "top-pm")).unwrap();
    appoint(&store, top_seat, &pm(qs[2], "top-pm-replacement")).unwrap();
    // ... so the descendant, inside its own allowance, is refused there.
    let narrow = |p: &mut ManagerPolicyV2| p.max_created_sessions = 0;
    for request in [
        pm(qs[2], "low-pm"),
        child_with("low-child", &qs[2..3], 2, qs[2], narrow),
    ] {
        assert_refused_before_any_effect(
            &store,
            low,
            &request,
            rsi_common::global_manager::MANAGER_ANCESTOR_ALLOWANCE_EXCEEDED,
        );
    }
    // Q3 holds none of the ancestor's charges: the child seat fits there.
    appoint(
        &store,
        low,
        &child_with("low-child-q3", &qs[3..], 2, qs[3], narrow),
    )
    .unwrap();
}

/// Admission passed, then a cap changed before the provider ran: the
/// launch's Model Control admission (the effect) refuses it. Project target:
/// an ancestor paused mid-launch. Portfolio target: the grantor's own
/// cohort filled mid-launch. An undrifted launch is admitted and reserves
/// its slot in the grantor's ledger.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_cap_that_changes_between_admission_and_effect_refuses_the_launch() {
    let store = Store::open_in_memory().unwrap();
    let ps: Vec<Uuid> = (0..4).map(|n| project(&store, &format!("P{n}"))).collect();
    let (top, _) = node_with(&store, "top", &ps, None, 0, |_| {});
    let (_, mid) = node_with(&store, "mid", &ps[1..], Some(&top), 1, |p| {
        p.max_active_sessions = 2;
    });

    // Project target, ancestor drift.
    let appointment = store
        .begin_child_appointment(mid, &pm(ps[1], "drift-pm"))
        .unwrap();
    pause(&store, &top);
    assert_denied(
        admit_seat(&store, &appointment).unwrap(),
        "manager_v2_policy_paused",
    );
    assert!(store.get_session(appointment.session_id).unwrap().is_none());
    // The replay is refused at admission now, before any launch.
    assert_eq!(
        refusal(store.begin_child_appointment(mid, &pm(ps[1], "drift-pm"))),
        "manager_v2_policy_paused"
    );

    // Portfolio target, own drift (the paused ancestor covers only P0..P3;
    // a fresh chain keeps the cases apart).
    let qs: Vec<Uuid> = (0..3).map(|n| project(&store, &format!("Q{n}"))).collect();
    let (_, grantor) = node_with(&store, "grantor", &qs, None, 0, |p| {
        p.max_active_sessions = 2;
    });
    let child = child_with("drift-child", &qs[..1], 1, qs[0], |p| {
        p.max_active_sessions = 1;
    });
    let appointment = store.begin_child_appointment(grantor, &child).unwrap();
    busy_worker(&store, qs[0]);
    busy_worker(&store, qs[0]);
    assert_denied(
        admit_seat(&store, &appointment).unwrap(),
        "manager_v2_concurrency_capacity",
    );

    // No drift: admitted, and the in-flight seat holds one of the grantor's
    // slots before its session exists.
    let appointment = store
        .begin_child_appointment(grantor, &pm(qs[1], "steady-pm"))
        .unwrap();
    assert!(matches!(
        admit_seat(&store, &appointment).unwrap(),
        crate::store::StoreAdmissionOutcome::Admitted(_)
    ));
    let head = store
        .portfolio_chain_heads(qs[1])
        .unwrap()
        .into_iter()
        .find(|head| head.seat_root == grantor)
        .unwrap();
    let config = crate::store::manager_resources::portfolio_coverage_config(
        qs[1],
        &head,
        &store.global_project_epics(qs[1]).unwrap(),
    );
    assert_eq!(
        store.manager_v2_resource_snapshot(&config).unwrap()["active_sessions"],
        1
    );
}

/// The launch funnel always passes the appointment origin: an appointment
/// launch key admitted without one is refused.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn an_appointment_launch_needs_its_origin() {
    use rsi_common::model_control::{InvocationOwner, ModelInvocationPurpose, ModelTier};
    let store = Store::open_in_memory().unwrap();
    let session_id = Uuid::new_v4();
    let request = crate::model_control::ModelAdmissionRequest {
        explicit_endpoint: false,
        purpose: ModelInvocationPurpose::SessionLaunchFresh,
        provider: Some("Claude".into()),
        model: Some(launch().model),
        backend: Some("Claude".into()),
        effort: None,
        trigger: "delegated appointment".into(),
        owner: InvocationOwner {
            session_id: Some(session_id),
            ..Default::default()
        },
        dedup_key: Some(format!("global.appoint:{session_id}")),
        request_fingerprint: Some("sha256:appointment-test".into()),
        parent_invocation_id: None,
        retry_of_invocation_id: None,
        expected_usage: None,
        baseline_input_tokens: 0,
        baseline_output_tokens: 0,
        baseline_cache_creation_tokens: 0,
        baseline_cache_read_tokens: 0,
        baseline_reasoning_tokens: 0,
        baseline_embedding_input_count: 0,
        baseline_wall_time_ms: 0,
    };
    let error = store
        .admit_model_invocation_with_launch_origin(
            Uuid::new_v4(),
            *crate::model_control::registry::entry(request.purpose),
            ModelTier::Standard,
            &request,
            None,
        )
        .unwrap_err();
    assert_eq!(code(error), "manager_appointment_origin_required");
    // Nor can an origin be minted for a seat no appointment reserved.
    assert_eq!(
        refusal(
            store
                .manager_v2_appointment_origin(session_id, None)
                .map(|_| ())
        ),
        "manager_appointment_launch_changed"
    );
}

/// One running Codex worker inside a live Epic of `project` with spend
/// `cost`, created by the ledger of the node `seat` seats (a journaled
/// `create_session` naming it as its target), or by no node.
fn node_worker(store: &Store, project: Uuid, seat: Option<Uuid>, cost: f64) -> Uuid {
    // These budget fixtures model a metered Codex login.
    store
        .set_daemon_setting("codex_billing_mode", "metered_api")
        .unwrap();
    let mut parent = None;
    for (kind, status) in [
        (SessionKind::Group, SessionStatus::Completed),
        (SessionKind::Epic, SessionStatus::Completed),
        (SessionKind::Task, SessionStatus::Running),
    ] {
        let mut row = test_session(Uuid::new_v4(), PathBuf::from("/tmp/portfolio"));
        row.project_id = Some(project);
        row.parent_id = parent;
        row.session_kind = kind;
        row.status = status;
        row.provider = SessionProvider::Codex;
        row.cost_usd = Some(if kind == SessionKind::Task { cost } else { 0.0 });
        store.insert_session(&row).unwrap();
        parent = Some(row.id);
    }
    let worker = parent.unwrap();
    if let Some(seat) = seat {
        let config = node_authority(store, seat, project).config;
        store
            .seed_manager_action_for_test(
                &config,
                rsi_common::harness_manager_v2::ManagerActionV2::CreateSession {
                    required_mcp_connectors: None,
                    build_free: false,
                    evidence_only: None,
                    issue: None,
                    parent_id: store
                        .get_session(worker)
                        .unwrap()
                        .unwrap()
                        .parent_id
                        .unwrap(),
                    kind: SessionKind::Task,
                    query: "worker".into(),
                    launch: launch(),
                    sandbox_source: None,
                },
                rsi_common::harness_manager_v2::ManagerActionStateV2::Succeeded,
                Some(worker),
            )
            .unwrap();
    }
    worker
}

fn node_authority(
    store: &Store,
    seat: Uuid,
    project: Uuid,
) -> crate::store::harness_manager_v2::ManagerAuthorityV2 {
    let principal = store
        .global_project_principal(seat, project)
        .unwrap()
        .unwrap();
    store
        .global_manager_authority_for(&principal, seat)
        .unwrap()
}

/// The gate of a new Codex `create_session` by the node `seat` seats: its
/// own caps and every ancestor's.
fn node_gate(store: &Store, seat: Uuid, project: Uuid) -> Result<()> {
    let authority = node_authority(store, seat, project);
    store.manager_v2_resource_gate_with(
        &authority.config,
        Some(&authority.grant.policy),
        None,
        SessionProvider::Codex,
        None,
        None,
        true,
        &[],
    )
}

/// #1309, plan §2.3(d): a live session counts only against the node that
/// originated it and that node's ancestors. An ancestor's workers never fill
/// a descendant's concurrency cap (nor does the descendant's full cap refuse
/// the ancestor's work), and a descendant's workers still fill the
/// ancestor's.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn live_sessions_charge_their_origin_and_its_ancestors_never_a_descendant() {
    let store = Store::open_in_memory().unwrap();
    let p = project(&store, "P");
    let (top, top_seat) = node_with(&store, "top", &[p], None, 0, |p| {
        p.max_active_sessions = 4;
    });
    let (_, low_seat) = node_with(&store, "low", &[p], Some(&top), 1, |p| {
        p.max_active_sessions = 1;
    });
    let top_worker = node_worker(&store, p, Some(top_seat), 0.0);
    node_worker(&store, p, Some(top_seat), 0.0);
    // The ancestor's two workers leave the descendant's one slot free.
    node_gate(&store, low_seat, p).unwrap();
    // The descendant's worker fills its own cap ...
    let low_worker = node_worker(&store, p, Some(low_seat), 0.0);
    assert!(
        refusal(node_gate(&store, low_seat, p)).starts_with("manager_v2_concurrency_capacity:")
    );
    // ... and is the ancestor's third of four.
    node_gate(&store, top_seat, p).unwrap();
    // The full descendant does not refuse the ancestor's own work; its own
    // continuation still replaces its slot.
    store
        .manager_v2_resource_gate_for_session(top_worker, SessionProvider::Codex)
        .unwrap();
    store
        .manager_v2_resource_gate_for_session(low_worker, SessionProvider::Codex)
        .unwrap();
    // Work no node originated is every node's: it fills the ancestor.
    node_worker(&store, p, None, 0.0);
    assert!(
        refusal(node_gate(&store, top_seat, p)).starts_with("manager_v2_concurrency_capacity:")
    );
}

/// #1309: spend and provider caps follow the same rule as concurrency.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn spend_and_provider_caps_charge_the_origin_and_its_ancestors() {
    use rsi_common::harness_manager_v2::ManagerProviderLimitV2;
    let store = Store::open_in_memory().unwrap();
    let (p, q) = (project(&store, "P"), project(&store, "Q"));
    let codex = |max_active| ManagerProviderLimitV2 {
        provider: SessionProvider::Codex,
        max_active,
    };
    let (top, top_seat) = node_with(&store, "top", &[p, q], None, 0, |p| {
        p.max_spend_usd = Some(10.0);
    });
    let (_, low_seat) = node_with(&store, "low", &[p, q], Some(&top), 1, |p| {
        p.max_spend_usd = Some(1.0);
    });

    // Spend, in P: the ancestor's $5 is not the descendant's.
    node_worker(&store, p, Some(top_seat), 5.0);
    node_gate(&store, low_seat, p).unwrap();
    node_worker(&store, q, Some(low_seat), 2.0);
    assert_eq!(
        refusal(node_gate(&store, low_seat, q)),
        "manager_v2_spend_exhausted"
    );
    node_gate(&store, top_seat, q).unwrap();
    node_worker(&store, q, Some(low_seat), 8.0);
    assert_eq!(
        refusal(node_gate(&store, top_seat, q)),
        "manager_v2_spend_exhausted"
    );

    // Provider, in a fresh project under a fresh chain.
    let r = project(&store, "R");
    let (top, top_seat) = node_with(&store, "top-r", &[r], None, 0, |p| {
        p.provider_limits = vec![codex(3)];
    });
    let (_, low_seat) = node_with(&store, "low-r", &[r], Some(&top), 1, |p| {
        p.provider_limits = vec![codex(1)];
    });
    node_worker(&store, r, Some(top_seat), 0.0);
    node_worker(&store, r, Some(top_seat), 0.0);
    node_gate(&store, low_seat, r).unwrap();
    node_worker(&store, r, Some(low_seat), 0.0);
    assert_eq!(
        refusal(node_gate(&store, low_seat, r)),
        "manager_v2_provider_capacity"
    );
    assert_eq!(
        refusal(node_gate(&store, top_seat, r)),
        "manager_v2_provider_capacity"
    );
}

/// #1309, #1314: a seat node N appoints is charged to N and N's ancestors,
/// never to a node below N.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn an_appointed_seat_is_charged_to_its_grantor_and_its_ancestors() {
    let store = Store::open_in_memory().unwrap();
    let p = project(&store, "P");
    let (top, top_seat) = node_with(&store, "top", &[p], None, 0, |p| {
        p.max_active_sessions = 5;
    });
    let (mid, mid_seat) = node_with(&store, "mid", &[p], Some(&top), 1, |p| {
        p.max_active_sessions = 3;
    });
    let (_, leaf_seat) = node_with(&store, "leaf", &[p], Some(&mid), 2, |p| {
        p.max_active_sessions = 1;
    });
    node_worker(&store, p, Some(top_seat), 0.0);
    node_worker(&store, p, Some(top_seat), 0.0);
    node_worker(&store, p, Some(mid_seat), 0.0);
    // The mid node appoints a PM for P; its launch holds a slot.
    let appointment = store
        .begin_child_appointment(mid_seat, &pm(p, "mid-pm"))
        .unwrap();
    assert!(matches!(
        admit_seat(&store, &appointment).unwrap(),
        crate::store::StoreAdmissionOutcome::Admitted(_)
    ));
    // The node below the grantor pays for neither the seat nor the work
    // above it: its one slot is free (mid holds 2 of 3, top 4 of 5).
    node_gate(&store, leaf_seat, p).unwrap();
    // One more mid worker: the grantor's worker, worker and seat fill its
    // three slots, and the ancestor's two workers, the mid's two and the
    // seat fill its five.
    node_worker(&store, p, Some(mid_seat), 0.0);
    assert!(
        refusal(node_gate(&store, mid_seat, p)).starts_with("manager_v2_concurrency_capacity:")
    );
    assert!(
        refusal(node_gate(&store, top_seat, p)).starts_with("manager_v2_concurrency_capacity:")
    );
}

/// #1330: a seat a descendant appoints counts against every ancestor's
/// concurrency cap and spend, through the same Model Control admission the
/// launch funnel makes. Root covers [A, B] with two slots; its child covers
/// [A] with one. The child's PM holds the child's slot and one of the root's,
/// so the root's second PM in A is admitted and its third is refused.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_descendants_appointed_seat_fills_its_ancestors_caps() {
    let store = Store::open_in_memory().unwrap();
    let (a, b) = (project(&store, "A"), project(&store, "B"));
    let (root_node, root_seat) = node_with(&store, "root", &[a, b], None, 0, |p| {
        p.max_active_sessions = 2;
    });
    let (_, child_seat) = node_with(&store, "child", &[a], Some(&root_node), 1, |p| {
        p.max_active_sessions = 1;
    });
    let child_pm = store
        .begin_child_appointment(child_seat, &pm(a, "child-pm"))
        .unwrap();
    assert!(matches!(
        admit_seat(&store, &child_pm).unwrap(),
        crate::store::StoreAdmissionOutcome::Admitted(_)
    ));
    let first = store
        .begin_child_appointment(root_seat, &pm(a, "root-pm-1"))
        .unwrap();
    assert!(matches!(
        admit_seat(&store, &first).unwrap(),
        crate::store::StoreAdmissionOutcome::Admitted(_)
    ));
    // The third seat in A does not fit the root's two slots, whether it is
    // refused at the appointment or at the launch's admission.
    match store.begin_child_appointment(root_seat, &pm(a, "root-pm-2")) {
        Ok(second) => assert_denied(
            admit_seat(&store, &second).unwrap(),
            "manager_v2_concurrency_capacity",
        ),
        Err(error) => assert!(code(error).starts_with("manager_v2_concurrency_capacity:")),
    }
    let live: i64 = store
        .conn
        .query_row(
            "SELECT COUNT(*) FROM model_invocations WHERE project_id=?1
               AND admission_status='admitted'",
            [a.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(live, 2, "only the two seats that fit the root's cap launch");
}

/// #1330: the spend of a seat a descendant appointed is the ancestor's
/// historical spend too, so it exhausts the ancestor's budget.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_descendants_appointed_seat_spends_its_ancestors_budget() {
    let store = Store::open_in_memory().unwrap();
    let (a, b) = (project(&store, "A"), project(&store, "B"));
    let (root_node, root_seat) = node_with(&store, "root", &[a, b], None, 0, |p| {
        p.max_spend_usd = Some(4.0);
    });
    let (_, child_seat) = node_with(&store, "child", &[a], Some(&root_node), 1, |p| {
        p.max_spend_usd = Some(4.0);
    });
    // Before the seat launches, the root may create work in A.
    node_gate(&store, root_seat, a).unwrap();
    let child_pm = store
        .begin_child_appointment(child_seat, &pm(a, "child-pm"))
        .unwrap();
    assert!(matches!(
        admit_seat(&store, &child_pm).unwrap(),
        crate::store::StoreAdmissionOutcome::Admitted(_)
    ));
    let spend = |cost: f64| {
        store
            .conn
            .execute(
                "UPDATE model_invocations SET estimated_cost_usd=?2 WHERE session_id=?1",
                rusqlite::params![child_pm.session_id.to_string(), cost],
            )
            .unwrap();
    };
    // The admitted launch has no price yet: the root sees that unknown spend.
    assert_eq!(
        refusal(node_gate(&store, root_seat, a)),
        format!(
            "manager_v2_spend_unknown: node=portfolio:{} unknown_observations=1",
            root_node.node_id
        )
    );
    // Priced inside the budget, the root still has room ...
    spend(3.0);
    node_gate(&store, root_seat, a).unwrap();
    // ... and over it, the child's seat exhausts the child and the root.
    spend(5.0);
    for seat in [child_seat, root_seat] {
        assert_eq!(
            refusal(node_gate(&store, seat, a)),
            "manager_v2_spend_exhausted"
        );
    }
}

/// #1336: the resource snapshot reports what the gate charges. After #1309
/// a node's gate counts its own ledger plus the chain ledgers below it (a
/// descendant's appointed seat); the snapshot counted one ledger, so readers
/// saw fewer live sessions and less spend than the gate enforced.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn the_resource_snapshot_reports_the_gates_charged_usage() {
    let store = Store::open_in_memory().unwrap();
    let (a, b) = (project(&store, "A"), project(&store, "B"));
    let (root_node, root_seat) = node_with(&store, "root", &[a, b], None, 0, |p| {
        p.max_active_sessions = 4;
    });
    let (_, child_seat) = node_with(&store, "child", &[a], Some(&root_node), 1, |p| {
        p.max_active_sessions = 2;
    });
    for (seat, key) in [(child_seat, "child-pm"), (root_seat, "root-pm")] {
        let appointment = store.begin_child_appointment(seat, &pm(a, key)).unwrap();
        assert!(matches!(
            admit_seat(&store, &appointment).unwrap(),
            crate::store::StoreAdmissionOutcome::Admitted(_)
        ));
    }
    let agrees = |seat: Uuid, active: u64| {
        let config = node_authority(&store, seat, a).config;
        let snapshot = store.manager_v2_resource_snapshot(&config).unwrap();
        let (gate_active, gate_claude, gate_known, gate_unknown) = store
            .manager_v2_own_charged_usage_for_test(&config, SessionProvider::Claude)
            .unwrap();
        assert_eq!(gate_active, active, "{snapshot}");
        assert_eq!(snapshot["active_sessions"].as_u64(), Some(gate_active));
        assert_eq!(
            snapshot["active_by_provider"]["Claude"]
                .as_u64()
                .unwrap_or(0),
            gate_claude
        );
        assert_eq!(snapshot["known_spend_usd"].as_f64(), gate_known);
        assert_eq!(
            snapshot["unknown_spend_observations"].as_u64(),
            Some(gate_unknown)
        );
        assert_eq!(snapshot["accounting"], "charged");
        (gate_known, gate_unknown)
    };
    // The root is charged for its own PM and the child's appointed PM; the
    // child only for its own.
    let (_, unknown) = agrees(root_seat, 2);
    assert!(unknown > 0, "the unpriced launches are unknown spend");
    agrees(child_seat, 1);

    store
        .conn
        .execute(
            "UPDATE model_invocations SET estimated_cost_usd=2.5 WHERE project_id=?1",
            [a.to_string()],
        )
        .unwrap();
    assert_eq!(agrees(root_seat, 2), (Some(5.0), 0));
    assert_eq!(agrees(child_seat, 1), (Some(2.5), 0));
}

/// #1905: a wildcard effort reaches PM admission, inspection and live ancestry.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_no_effort_grant_admits_every_pm_effort_and_intersects_exact_choices() {
    let store = Store::open_in_memory().unwrap();
    let project_id = project(&store, "P");
    let (node, seat) = operator_node(&store, "global", &[project_id], None, 0);
    let mut edit = edit_of(&node, "any-effort");
    edit.allowed_launches[0].effort = None;
    let any = edit.allowed_launches[0].clone();
    let node = create(&store, &edit).unwrap();
    appoint(
        &store,
        seat,
        &appoint_request(
            AppointChildTargetV1::Project { project_id },
            "pm-any-effort",
        ),
    )
    .unwrap();
    let pm = store.get_harness_manager(project_id).unwrap().unwrap();
    for effort in rsi_common::model_utils::effort_ladder(&any.model) {
        let exact = ManagerLaunchChoiceV2 {
            effort: Some((*effort).into()),
            ..any.clone()
        };
        Store::global_launch_allowed(&node.grant, &exact).unwrap();
        store
            .manager_launch_policy_gate(&pm, &[], None, &exact)
            .unwrap();
        store
            .manager_ancestor_launch_gate(&pm, None, &exact)
            .unwrap();
        assert_eq!(
            store
                .manager_effective_launches(&pm, &[exact.clone()])
                .unwrap(),
            vec![exact]
        );
    }
    let other = ManagerLaunchChoiceV2 {
        model: "another-model".into(),
        ..any.clone()
    };
    assert!(Store::global_launch_allowed(&node.grant, &other).is_err());
    assert!(
        store
            .manager_launch_policy_gate(&pm, &[], None, &other)
            .is_err()
    );
    assert!(
        store
            .manager_ancestor_launch_gate(&pm, None, &other)
            .is_err()
    );
    let inspection = store
        .manager_v2_inspect(
            pm.manager_session_id,
            &rsi_common::harness_manager_v2::AgentManagerInspectRequestV2::default(),
        )
        .unwrap();
    assert_eq!(
        serde_json::to_value(&inspection).unwrap()["launches_display"][0],
        any.display()
    );
    assert_eq!(
        inspection.policy.unwrap().policy.allowed_launches,
        vec![any.clone()]
    );
    let mut exact_edit = edit_of(&node, "exact-effort");
    exact_edit.allowed_launches[0].effort = Some("high".into());
    create(&store, &exact_edit).unwrap();
    let high = exact_edit.allowed_launches[0].clone();
    assert_eq!(
        store
            .manager_effective_launches(&pm, &[any.clone()])
            .unwrap(),
        vec![high.clone()]
    );
    store
        .manager_launch_policy_gate(&pm, &[any.clone()], None, &high)
        .unwrap();
    let low = ManagerLaunchChoiceV2 {
        effort: Some("low".into()),
        ..any
    };
    assert!(
        store
            .manager_launch_policy_gate(&pm, &[], None, &low)
            .is_err()
    );
    assert!(store.manager_ancestor_launch_gate(&pm, None, &low).is_err());
}

/// #4353: a model-only entry admits its model at any effort at or below the
/// ceiling: the live `orchestration_max_child_effort` setting by default (a
/// Settings change applies with no re-appointment), else the grant's "Max
/// effort" override. Above it the launch is refused, naming the ceiling and
/// its source. A legacy entry that pins an effort still admits that effort.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_model_only_grant_bounds_effort_by_the_live_setting_or_the_grant_override() {
    use rsi_common::harness_manager_v2::MANAGER_LAUNCH_EFFORT_ABOVE_CEILING;
    let store = Store::open_in_memory().unwrap();
    let project_id = project(&store, "P");
    let (node, seat) = operator_node(&store, "global", &[project_id], None, 0);
    let mut edit = edit_of(&node, "model-only");
    edit.allowed_launches[0].effort = None;
    let listed = edit.allowed_launches[0].clone();
    let node = create(&store, &edit).unwrap();
    appoint(
        &store,
        seat,
        &appoint_request(AppointChildTargetV1::Project { project_id }, "pm-ceiling"),
    )
    .unwrap();
    let pm = store.get_harness_manager(project_id).unwrap().unwrap();
    let at = |effort: &str| ManagerLaunchChoiceV2 {
        effort: Some(effort.into()),
        ..listed.clone()
    };
    let own = [listed.clone()];

    // Unset setting, no override: no ceiling.
    store
        .manager_launch_policy_gate(&pm, &own, None, &at("max"))
        .unwrap();
    store
        .global_launch_ceiling_gate(&node.grant, node.parent_node_id, &at("max"))
        .unwrap();

    // The setting is the ceiling of every inheriting grant, read live.
    store
        .set_daemon_setting("orchestration_max_child_effort", "high")
        .unwrap();
    store
        .manager_launch_policy_gate(&pm, &own, None, &at("high"))
        .unwrap();
    store
        .manager_launch_policy_gate(&pm, &own, None, &at("low"))
        .unwrap();
    let refused = refusal(store.manager_launch_policy_gate(&pm, &own, None, &at("xhigh")));
    assert!(
        refused.starts_with(MANAGER_LAUNCH_EFFORT_ABOVE_CEILING),
        "{refused}"
    );
    assert!(refused.contains("ceiling high"), "{refused}");
    assert!(
        refused.contains("setting orchestration_max_child_effort"),
        "{refused}"
    );
    let refused = code(
        store
            .global_launch_ceiling_gate(&node.grant, node.parent_node_id, &at("xhigh"))
            .unwrap_err(),
    );
    assert!(
        refused.contains("setting orchestration_max_child_effort"),
        "{refused}"
    );
    store
        .set_daemon_setting("orchestration_max_child_effort", "xhigh")
        .unwrap();
    store
        .manager_launch_policy_gate(&pm, &own, None, &at("xhigh"))
        .unwrap();

    // The PM's own override replaces the setting; refusals name the grant.
    store
        .manager_launch_policy_gate(&pm, &own, Some("max"), &at("max"))
        .unwrap();
    let refused = refusal(store.manager_launch_policy_gate(&pm, &own, Some("medium"), &at("high")));
    assert!(refused.contains("ceiling medium"), "{refused}");
    assert!(refused.contains("grant Max effort override"), "{refused}");

    // An ancestor grant's override bounds the PM below it too.
    let mut capped = edit_of(&node, "capped");
    capped.policy.max_effort = Some("medium".into());
    let node = create(&store, &capped).unwrap();
    let refused = refusal(store.manager_launch_policy_gate(&pm, &own, None, &at("high")));
    assert!(refused.contains("ceiling medium"), "{refused}");
    store
        .manager_launch_policy_gate(&pm, &own, None, &at("medium"))
        .unwrap();
    assert!(
        store
            .global_launch_ceiling_gate(&node.grant, node.parent_node_id, &at("high"))
            .is_err()
    );
    store
        .global_launch_ceiling_gate(&node.grant, node.parent_node_id, &at("medium"))
        .unwrap();

    // A legacy entry pinning an effort still admits exactly that effort.
    let mut legacy = edit_of(&node, "legacy");
    legacy.allowed_launches[0].effort = Some("max".into());
    legacy.policy.max_effort = None;
    store
        .set_daemon_setting("orchestration_max_child_effort", "low")
        .unwrap();
    let node = create(&store, &legacy).unwrap();
    store
        .global_launch_ceiling_gate(&node.grant, node.parent_node_id, &at("max"))
        .unwrap();
    store
        .manager_launch_policy_gate(&pm, &[at("max")], None, &at("max"))
        .unwrap();
}

/// #4509: under a ceiling below the top, a launch that names no effort is
/// pinned before its gate to an effort no higher than the ceiling, never left
/// to the model's catalog default (xhigh for Opus 5.5) or to whatever the
/// provider or the operator's configuration picks; the gate refuses an
/// omission no path pinned. The appointment path pins under the seat's own
/// chain. A provider RSI cannot pin an effort on is refused with its own
/// typed reason.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn an_omitted_effort_is_pinned_under_the_ceiling_and_never_admitted_unpinned() {
    use rsi_common::harness_manager_v2::{
        MANAGER_LAUNCH_EFFORT_ABOVE_CEILING, MANAGER_LAUNCH_EFFORT_UNPINNABLE,
    };
    let store = Store::open_in_memory().unwrap();
    let project_id = project(&store, "P");
    let (node, seat) = operator_node(&store, "global", &[project_id], None, 0);
    let mut edit = edit_of(&node, "model-only");
    edit.allowed_launches[0].effort = None;
    let listed = edit.allowed_launches[0].clone();
    create(&store, &edit).unwrap();
    appoint(
        &store,
        seat,
        &appoint_request(AppointChildTargetV1::Project { project_id }, "pm-pin"),
    )
    .unwrap();
    let pm = store.get_harness_manager(project_id).unwrap().unwrap();
    let own = [listed.clone()];

    // No ceiling: nothing is pinned and the omission passes as before.
    assert_eq!(
        store.manager_pinned_launch(&pm, None, &listed).unwrap(),
        listed
    );
    store
        .manager_launch_policy_gate(&pm, &own, None, &listed)
        .unwrap();

    store
        .set_daemon_setting("orchestration_max_child_effort", "high")
        .unwrap();
    let refused = refusal(store.manager_launch_policy_gate(&pm, &own, None, &listed));
    assert!(
        refused.starts_with(MANAGER_LAUNCH_EFFORT_ABOVE_CEILING),
        "{refused}"
    );
    assert!(refused.contains("default (not pinned"), "{refused}");
    assert!(refused.contains("relaunch it"), "{refused}");
    let pinned = store.manager_pinned_launch(&pm, None, &listed).unwrap();
    assert_eq!(pinned.effort.as_deref(), Some("high"));
    store
        .manager_launch_policy_gate(&pm, &own, None, &pinned)
        .unwrap();
    // The seat's own override pins lower; a named effort is never rewritten.
    assert_eq!(
        store
            .manager_pinned_launch(&pm, Some("low"), &listed)
            .unwrap()
            .effort
            .as_deref(),
        Some("low")
    );
    let named = ManagerLaunchChoiceV2 {
        effort: Some("medium".into()),
        ..listed.clone()
    };
    assert_eq!(
        store.manager_pinned_launch(&pm, None, &named).unwrap(),
        named
    );

    // RSI cannot pin an effort on a Local model: refused, named or not.
    let ceiling = store
        .manager_launch_effort_ceiling(&pm, &own, None)
        .unwrap();
    for effort in [None, Some("low")] {
        let local = ManagerLaunchChoiceV2 {
            provider: SessionProvider::Local,
            model: "qwen3:32b".into(),
            effort: effort.map(str::to_owned),
        };
        assert_eq!(ceiling.pin(&local), local);
        assert!(!local.model_only().admits(&local, ceiling.effort.as_deref()));
        let refused = ceiling.refusal(&local);
        assert!(
            refused.starts_with(MANAGER_LAUNCH_EFFORT_UNPINNABLE),
            "{refused}"
        );
        assert!(refused.contains("raise the ceiling to ultra"), "{refused}");
    }

    // The top ceiling bounds nothing: nothing is pinned.
    store
        .set_daemon_setting("orchestration_max_child_effort", "ultra")
        .unwrap();
    assert_eq!(
        store.manager_pinned_launch(&pm, None, &listed).unwrap(),
        listed
    );
    store
        .manager_launch_policy_gate(&pm, &own, None, &listed)
        .unwrap();
}

/// #4458: a portfolio seat appoints its children under the strictest ceiling
/// of its whole live chain. A parent node's "Max effort" override bounds a
/// child node whose own grant inherits, when the parent tightens after the
/// child seat's appointment, at admission and again at the appointment.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_child_seat_appoints_under_the_strictest_live_ancestor_ceiling() {
    use rsi_common::harness_manager_v2::MANAGER_LAUNCH_EFFORT_ABOVE_CEILING;
    let store = Store::open_in_memory().unwrap();
    let (a, b) = (project(&store, "A"), project(&store, "B"));
    let (root, root_seat) = operator_node(&store, "global", &[a, b], None, 0);
    let mut model_only = edit_of(&root, "model-only");
    model_only.allowed_launches[0].effort = None;
    let root = create(&store, &model_only).unwrap();
    // The child node is appointed while the root inherits the unset setting.
    let (area, area_seat) = appoint_child(&store, root_seat, "area", &[a], 1);
    assert_eq!(area.grant.project_policy.max_effort, None);
    let at = |effort: &str| ManagerLaunchChoiceV2 {
        effort: Some(effort.into()),
        ..launch()
    };
    store
        .global_launch_ceiling_gate(&area.grant, area.parent_node_id, &at("max"))
        .unwrap();
    let mut early = appoint_request(AppointChildTargetV1::Project { project_id: a }, "pm-early");
    early.launch = at("high");
    let admitted = store.begin_child_appointment(area_seat, &early).unwrap();
    launched(&store, &admitted, admitted.launch_project_id);

    // The parent tightens after the child seat's appointment.
    let mut tight = edit_of(&root, "tight");
    tight.policy.max_effort = Some("medium".into());
    create(&store, &tight).unwrap();
    let area = store.get_portfolio_node(area.node_id).unwrap().unwrap();
    assert_eq!(area.grant.project_policy.max_effort, None);
    let refused =
        refusal(store.global_launch_ceiling_gate(&area.grant, area.parent_node_id, &at("high")));
    assert!(
        refused.starts_with(MANAGER_LAUNCH_EFFORT_ABOVE_CEILING),
        "{refused}"
    );
    assert!(refused.contains("ceiling medium"), "{refused}");
    assert!(refused.contains("grant Max effort override"), "{refused}");
    // The appointment admitted before the tightening rechecks and refuses.
    let refused = refusal(store.finish_project_appointment(area_seat, &early, &admitted));
    assert!(
        refused.starts_with(MANAGER_LAUNCH_EFFORT_ABOVE_CEILING),
        "{refused}"
    );
    // A new appointment above the parent's ceiling is refused at admission.
    let mut high = appoint_request(AppointChildTargetV1::Project { project_id: a }, "pm-high");
    high.launch = at("high");
    let refused = refusal(store.begin_child_appointment(area_seat, &high));
    assert!(
        refused.starts_with(MANAGER_LAUNCH_EFFORT_ABOVE_CEILING),
        "{refused}"
    );
    // A child's own higher override does not lift the parent's.
    let root = store.get_portfolio_node(root.node_id).unwrap().unwrap();
    let (sibling, _) = operator_node(&store, "area-b", &[b], Some(&root), 1);
    let mut own = edit_of(&sibling, "area-b-own-max");
    own.allowed_launches[0].effort = None;
    own.policy.max_effort = Some("max".into());
    let sibling = create(&store, &own).unwrap();
    let refused = refusal(store.global_launch_ceiling_gate(
        &sibling.grant,
        sibling.parent_node_id,
        &at("high"),
    ));
    assert!(refused.contains("ceiling medium"), "{refused}");
    store
        .global_launch_ceiling_gate(&sibling.grant, sibling.parent_node_id, &at("medium"))
        .unwrap();
    // At the ceiling the appointment goes through.
    let mut medium = appoint_request(AppointChildTargetV1::Project { project_id: a }, "pm-medium");
    medium.launch = at("medium");
    appoint(&store, area_seat, &medium).unwrap();
}

/// #4510: intersection must retain the model-only ancestor's authority even
/// when a descendant explicitly pins the effort. Tightening is live for PM,
/// portfolio, automatic recovery and appointment admission.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_descendant_pin_cannot_escape_a_model_only_ancestor_ceiling() {
    use rsi_common::daemon_handoff::CoordinatorSeatV1;
    use rsi_common::harness_manager_v2::MANAGER_LAUNCH_EFFORT_ABOVE_CEILING;
    let store = Store::open_in_memory().unwrap();
    let project_id = project(&store, "P");
    let (root, _) = operator_node(&store, "root", &[project_id], None, 0);
    let mut edit = edit_of(&root, "model-only-high");
    edit.allowed_launches[0].effort = None;
    edit.policy.max_effort = Some("high".into());
    let root = create(&store, &edit).unwrap();
    let (child, seat) = operator_node(&store, "child", &[project_id], Some(&root), 1);
    let high = launch();
    assert_eq!(high.effort.as_deref(), Some("high"));
    let request = appoint_request(AppointChildTargetV1::Project { project_id }, "pm");
    appoint(&store, seat, &request).unwrap();
    let pm = store.get_harness_manager(project_id).unwrap().unwrap();
    store
        .manager_launch_policy_gate(&pm, &[high.clone()], None, &high)
        .unwrap();

    let mut tight = edit_of(&root, "model-only-low");
    tight.policy.max_effort = Some("low".into());
    let root = create(&store, &tight).unwrap();
    // The displayed intersection still contains the exact pin. Its ceiling
    // carries the original ancestor list rather than trusting that pin.
    let allowed = store
        .manager_effective_launches(&pm, &[high.clone()])
        .unwrap();
    assert_eq!(allowed, vec![high.clone()]);
    let ceiling = store
        .manager_launch_effort_ceiling(&pm, &[high.clone()], None)
        .unwrap();
    assert_eq!(ceiling.effort.as_deref(), Some("low"));
    assert!(!ceiling.admitted_by(&allowed, &high));
    assert!(
        store
            .manager_ancestor_launch_gate(&pm, None, &high)
            .is_err()
    );
    let denied = refusal(store.manager_launch_policy_gate(&pm, &[high.clone()], None, &high));
    assert!(
        denied.starts_with(MANAGER_LAUNCH_EFFORT_ABOVE_CEILING),
        "{denied}"
    );
    let denied =
        refusal(store.global_launch_ceiling_gate(&child.grant, child.parent_node_id, &high));
    assert!(
        denied.starts_with(MANAGER_LAUNCH_EFFORT_ABOVE_CEILING),
        "{denied}"
    );
    for (predecessor, kind) in [
        (seat, CoordinatorSeatV1::GlobalManager),
        (pm.manager_session_id, CoordinatorSeatV1::ProjectManager),
    ] {
        let denied = refusal(store.check_manager_succession_launch(
            Some(project_id),
            predecessor,
            &kind,
            &high,
        ));
        assert!(
            denied.starts_with(MANAGER_LAUNCH_EFFORT_ABOVE_CEILING),
            "{denied}"
        );
    }
    let mut after = request.clone();
    after.idempotency_key = "pm-after-tightening".into();
    let denied = refusal(store.begin_child_appointment(seat, &after));
    assert!(
        denied.starts_with(MANAGER_LAUNCH_EFFORT_ABOVE_CEILING),
        "{denied}"
    );

    let mut policy_pin = edit_of(&root, "project-policy-pin");
    policy_pin.policy.allowed_launches = vec![high.clone()];
    let root = create(&store, &policy_pin).unwrap();
    let denied = refusal(store.manager_launch_policy_gate(&pm, &[high.clone()], None, &high));
    assert!(
        denied.starts_with(MANAGER_LAUNCH_EFFORT_ABOVE_CEILING),
        "{denied}"
    );

    // An actual exact ancestor grant remains grandfathered, including under
    // a broad project policy. A model-only PM still obeys its own low cap.
    let mut legacy = edit_of(&root, "explicit-ancestor-pin");
    legacy.allowed_launches = vec![high.clone()];
    legacy.policy.allowed_launches = vec![high.model_only()];
    create(&store, &legacy).unwrap();
    store
        .manager_launch_policy_gate(&pm, &[high.clone()], None, &high)
        .unwrap();
    store
        .global_launch_ceiling_gate(&child.grant, child.parent_node_id, &high)
        .unwrap();
    let denied =
        refusal(store.manager_launch_policy_gate(&pm, &[high.model_only()], Some("low"), &high));
    assert!(
        denied.starts_with(MANAGER_LAUNCH_EFFORT_ABOVE_CEILING),
        "{denied}"
    );
}

/// #4531: a session row a launch persisted at `tuple`.
pub(super) fn launched_at(
    store: &Store,
    id: Uuid,
    project: Uuid,
    tuple: &ManagerLaunchChoiceV2,
) -> Session {
    let mut row = test_session(id, PathBuf::from("/tmp/portfolio"));
    row.project_id = Some(project);
    row.session_kind = SessionKind::Standard;
    row.status = SessionStatus::Completed;
    row.provider = tuple.provider;
    row.model = Some(tuple.model.clone());
    row.effort.clone_from(&tuple.effort);
    store.insert_session(&row).unwrap();
    row
}

/// #4531: an admission of `session`'s stored tuple for `purpose`.
fn relaunch(
    store: &Store,
    session: &Session,
    purpose: rsi_common::model_control::ModelInvocationPurpose,
    parent_invocation_id: Option<Uuid>,
) -> crate::store::StoreAdmissionOutcome {
    let mut request = crate::store::manager_resources::tests::admission_request(session);
    request.purpose = purpose;
    request.provider = Some(format!("{:?}", session.provider));
    request.backend.clone_from(&request.provider);
    request.model.clone_from(&session.model);
    request.effort.clone_from(&session.effort);
    request.parent_invocation_id = parent_invocation_id;
    store
        .admit_model_invocation(
            Uuid::new_v4(),
            *crate::model_control::registry::entry(purpose),
            rsi_common::model_control::ModelTier::Standard,
            &request,
        )
        .unwrap()
}

/// #4531: a manager launches workers at high (Claude, Codex, Harness) and a
/// portfolio node appoints a PM at high, all under a model-only ancestor
/// whose ceiling then tightens to low. No continuation (manual, scheduled
/// and automatic recovery share one admission), automatic retry, rotation
/// or seat recovery may start another provider invocation at high: each is
/// refused with the typed ceiling code, through any rotation lineage. An
/// exact ancestor pin stays grandfathered.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_resumed_or_rotated_descendant_meets_the_live_ancestor_ceiling_4531() {
    use crate::store::StoreAdmissionOutcome;
    use crate::store::manager_resources::tests::attribute;
    use rsi_common::harness_manager_v2::MANAGER_LAUNCH_EFFORT_ABOVE_CEILING;
    use rsi_common::model_control::ModelInvocationPurpose as Purpose;
    let store = Store::open_in_memory().unwrap();
    let project_id = project(&store, "P");
    let at = |provider, model: &str, effort: &str| ManagerLaunchChoiceV2 {
        provider,
        model: model.into(),
        effort: Some(effort.into()),
    };
    let tuples = [
        launch(),
        at(SessionProvider::Codex, "gpt-6-astra", "high"),
        at(SessionProvider::Harness, "claude-opus-5-5", "high"),
    ];
    let model_only: Vec<_> = tuples
        .iter()
        .map(ManagerLaunchChoiceV2::model_only)
        .collect();
    let (root, _) = operator_node(&store, "root", &[project_id], None, 0);
    let mut edit = edit_of(&root, "model-only-high");
    edit.allowed_launches.clone_from(&model_only);
    edit.policy.max_effort = Some("high".into());
    let root = create(&store, &edit).unwrap();
    let (child, seat) = operator_node(&store, "child", &[project_id], Some(&root), 1);
    let mut child_edit = edit_of(&child, "child-model-only");
    child_edit.allowed_launches.clone_from(&model_only);
    let child = create(&store, &child_edit).unwrap();

    // The delegated PM seat runs the appointed tuple; recovery is enabled.
    let request = appoint_request(AppointChildTargetV1::Project { project_id }, "pm");
    let appointment = store.begin_child_appointment(seat, &request).unwrap();
    let pm_seat = launched_at(&store, appointment.session_id, project_id, &request.launch);
    store
        .finish_project_appointment(seat, &request, &appointment)
        .unwrap();
    let pm = store.get_harness_manager(project_id).unwrap().unwrap();
    let mut grant = store
        .get_harness_manager_policy(project_id)
        .unwrap()
        .unwrap();
    grant.policy.mode = ManagerOperatingModeV2::Execute;
    grant.policy.max_recovery_attempts = 3;
    store
        .configure_harness_manager_policy(
            &rsi_common::harness_manager_v2::ConfigureHarnessManagerPolicyRequestV2 {
                project_id,
                expected_scope_version: pm.row_version,
                expected_policy_version: grant.row_version,
                idempotency_key: "pm-recovery".into(),
                policy: grant.policy,
            },
        )
        .unwrap();

    // Workers the PM launched, and a rotation successor of the first.
    let workers: Vec<Session> = tuples
        .iter()
        .map(|tuple| {
            let worker = launched_at(&store, Uuid::new_v4(), project_id, tuple);
            attribute(&store, &pm, &worker);
            worker
        })
        .collect();
    let mut successor = workers[0].clone();
    successor.id = Uuid::new_v4();
    successor.continued_from = Some(workers[0].id);
    successor.rotation_depth += 1;
    store.insert_session(&successor).unwrap();

    // While the ancestor admits high, every relaunch is admitted.
    for (worker, tuple) in workers.iter().zip(&tuples) {
        store.manager_resume_launch_gate(worker.id, tuple).unwrap();
    }
    store
        .manager_resume_launch_gate(successor.id, &tuples[0])
        .unwrap();
    store
        .manager_resume_launch_gate(pm_seat.id, &request.launch)
        .unwrap();
    let StoreAdmissionOutcome::Admitted(parent) =
        relaunch(&store, &workers[0], Purpose::SessionContinueResume, None)
    else {
        panic!("a continuation within the live ceiling is admitted");
    };
    crate::store::manager_resources::tests::complete(&store, parent, 0.0);

    let mut tight = edit_of(&root, "model-only-low");
    tight.policy.max_effort = Some("low".into());
    let root = create(&store, &tight).unwrap();
    let above = |result: Result<()>| {
        let denied = refusal(result);
        assert!(
            denied.starts_with(MANAGER_LAUNCH_EFFORT_ABOVE_CEILING),
            "{denied}"
        );
        assert!(denied.contains("ceiling low"), "{denied}");
    };
    // Every provider's worker, a rotation successor and the delegated seat.
    for (worker, tuple) in workers.iter().zip(&tuples) {
        above(store.manager_resume_launch_gate(worker.id, tuple));
        let low = ManagerLaunchChoiceV2 {
            effort: Some("low".into()),
            ..tuple.clone()
        };
        store.manager_resume_launch_gate(worker.id, &low).unwrap();
    }
    above(store.manager_resume_launch_gate(successor.id, &tuples[0]));
    above(store.manager_resume_launch_gate(pm_seat.id, &request.launch));
    // The admission itself refuses continuation, retry and rotation; the
    // ledger records the typed denial.
    for (session, purpose, parent) in [
        (&workers[0], Purpose::SessionContinueResume, None),
        (&workers[1], Purpose::SessionRetryAuto, None),
        (&workers[2], Purpose::SessionContinueResume, None),
        (&pm_seat, Purpose::SessionContinueResume, None),
        (&successor, Purpose::SessionRotateChild, Some(parent)),
    ] {
        match relaunch(&store, session, purpose, parent) {
            StoreAdmissionOutcome::Denied { reason, .. } => assert!(
                reason.contains(MANAGER_LAUNCH_EFFORT_ABOVE_CEILING),
                "{purpose:?}: {reason}"
            ),
            other => panic!("{purpose:?} must be refused, got {other:?}"),
        }
    }
    // Automatic seat recovery reports the ceiling and claims no attempt.
    store
        .conn
        .execute(
            "UPDATE sessions SET status='Failed' WHERE id=?1",
            [pm_seat.id.to_string()],
        )
        .unwrap();
    let pass = store
        .reconcile_manager_seat(
            project_id,
            |_| false,
            true,
            Uuid::new_v4(),
            chrono::Utc::now(),
        )
        .unwrap();
    assert_eq!(pass.claim, None);
    let state = store.manager_seat_state(&pm).unwrap().unwrap();
    assert!(
        state
            .reason
            .starts_with(MANAGER_LAUNCH_EFFORT_ABOVE_CEILING),
        "{}",
        state.reason
    );

    // Exact pins actually granted by every ancestor stay grandfathered for
    // the worker and the seat.
    let mut legacy_child = edit_of(&child, "explicit-child-pin");
    legacy_child.allowed_launches = tuples.to_vec();
    create(&store, &legacy_child).unwrap();
    let mut legacy = edit_of(&root, "explicit-ancestor-pin");
    legacy.allowed_launches = tuples.to_vec();
    create(&store, &legacy).unwrap();
    for (worker, tuple) in workers.iter().zip(&tuples) {
        store.manager_resume_launch_gate(worker.id, tuple).unwrap();
    }
    store
        .manager_resume_launch_gate(pm_seat.id, &request.launch)
        .unwrap();
}

/// #2494: VM instructions `work` runs on `store`'s connection.
fn vm_ops(store: &mut Store, work: impl FnOnce(&Store)) -> u64 {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    let counter = Arc::new(AtomicU64::new(0));
    let handle = Arc::clone(&counter);
    store
        .conn
        .progress_handler(
            1,
            Some(move || {
                handle.fetch_add(1, Ordering::Relaxed);
                false
            }),
        )
        .unwrap();
    work(store);
    store
        .conn
        .progress_handler(1, None::<fn() -> bool>)
        .unwrap();
    counter.load(Ordering::Relaxed)
}

/// A project manager with a portfolio node above it and `members` running
/// workers (each with ten admitted invocations, half of them created by the
/// node) under its Epic: the shape of an idle hub whose launches are charged
/// to a node at its cap.
fn busy_project_2494(
    store: &Store,
    members: usize,
) -> (
    rsi_common::harness_manager::HarnessManagerConfigV1,
    rsi_common::types::Session,
) {
    let (config, lead) = crate::store::manager_coordinator::tests::fixture(
        store,
        ManagerPolicyV2 {
            mode: ManagerOperatingModeV2::Execute,
            max_active_sessions: 100,
            max_created_sessions: 1000,
            max_created_containers: 60,
            ..ManagerPolicyV2::default()
        },
    );
    let (_node, seat) = node_with(store, "root", &[config.project_id], None, 0, |p| {
        p.max_active_sessions = 100;
    });
    let node_config = node_authority(store, seat, config.project_id).config;
    for n in 0..members {
        let mut child = lead.clone();
        child.id = Uuid::new_v4();
        child.session_kind = SessionKind::Task;
        child.status = SessionStatus::Running;
        child.cost_usd = Some(0.25);
        child.lead_session_id = None;
        store.insert_session(&child).unwrap();
        for _ in 0..10 {
            crate::store::manager_resources::tests::admitted(store, &child);
        }
        if n % 2 == 0 {
            store
                .seed_manager_action_for_test(
                    &node_config,
                    rsi_common::harness_manager_v2::ManagerActionV2::CreateSession {
                        required_mcp_connectors: None,
                        build_free: false,
                        evidence_only: None,
                        issue: None,
                        parent_id: lead.parent_id.unwrap(),
                        kind: SessionKind::Task,
                        query: "worker".into(),
                        launch: launch(),
                        sandbox_source: None,
                    },
                    rsi_common::harness_manager_v2::ManagerActionStateV2::Succeeded,
                    Some(child.id),
                )
                .unwrap();
        }
    }
    (config, lead)
}

/// #2494: what one coordinator pass reads per managed project grows with the
/// members it manages at a bounded rate. Counted in SQLite VM instructions
/// (deterministic), as the extra instructions per added member. Before the
/// pass shared one cohort read and skipped members with nothing to refresh, a
/// reconcile cost about 4,400 per member, the question refresh alone 2,200.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_manager_pass_costs_a_bounded_number_of_instructions_per_member_2494() {
    const MEMBERS: u64 = 40;
    let mut cost = Vec::new();
    for members in [0, MEMBERS as usize] {
        let mut store = Store::open_in_memory().unwrap();
        let (config, _) = busy_project_2494(&store, members);
        let project = config.project_id;
        let snapshot = vm_ops(&mut store, |store| {
            store.manager_v2_resource_snapshot(&config).unwrap();
        });
        let questions = vm_ops(&mut store, |store| {
            store
                .manager_v2_refresh_question_decisions(&config)
                .unwrap();
        });
        let gate = vm_ops(&mut store, |store| {
            store
                .manager_v2_own_charged_usage_for_test(&config, SessionProvider::Codex)
                .unwrap();
        });
        // The first pass writes the projections; the second still reads
        // everything (the idle memo needs a quiet third).
        store.reconcile_manager_intent(project, true).unwrap();
        let reconcile = vm_ops(&mut store, |store| {
            store.reconcile_manager_intent(project, true).unwrap();
        });
        cost.push((snapshot, questions, gate, reconcile));
    }
    let per_member = |pick: fn(&(u64, u64, u64, u64)) -> u64| {
        pick(&cost[1]).saturating_sub(pick(&cost[0])) / MEMBERS
    };
    let (snapshot, questions, gate, reconcile) = (
        per_member(|c| c.0),
        per_member(|c| c.1),
        per_member(|c| c.2),
        per_member(|c| c.3),
    );
    eprintln!(
        "issue2494_cost per member: snapshot={snapshot} question_refresh={questions} charged_usage={gate} reconcile_pass={reconcile}; base: {:?}",
        cost[0]
    );
    assert!(snapshot <= 2_000, "snapshot {snapshot}/member");
    assert!(questions <= 800, "question refresh {questions}/member");
    assert!(gate <= 2_000, "charged usage {gate}/member");
    assert!(reconcile <= 2_400, "reconcile pass {reconcile}/member");
}

/// #2494: skipping members with nothing to refresh must not skip a member that
/// has something: a pending question still gets its decision, and the
/// projection of one that is gone still resolves.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_pass_still_projects_the_one_member_holding_a_question_2494() {
    let store = Store::open_in_memory().unwrap();
    let (config, lead) = busy_project_2494(&store, 12);
    crate::store::manager_coordinator::tests::raise_question(&store, lead.id, 1);
    assert_eq!(
        store
            .manager_v2_refresh_question_decisions(&config)
            .unwrap(),
        1
    );
    let key = format!("question:{}", lead.id);
    let record = store
        .manager_v2_record(&config, "decision", &key)
        .unwrap()
        .unwrap();
    assert_eq!(record.payload["status"], "pending");
    // Only the questioned member has a question projection.
    let projected: i64 = store
        .conn
        .query_row(
            "SELECT COUNT(*) FROM harness_manager_v2_records
             WHERE project_id=?1 AND record_key LIKE 'question:%' AND kind IN ('decision','intent')",
            [config.project_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(projected, 1);
    // The question goes away: its projection resolves although no member holds it.
    store
        .update_session_pending_question_json(lead.id, None)
        .unwrap();
    store
        .manager_v2_refresh_question_decisions(&config)
        .unwrap();
    let record = store
        .manager_v2_record(&config, "decision", &key)
        .unwrap()
        .unwrap();
    assert_eq!(record.payload["status"], "resolved_externally");
}

/// #2494: the tag and summary hydration behind every session list prepares
/// one statement for any batch size and still returns each session's tags.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn session_list_hydration_uses_one_cached_statement_for_any_batch_2494() {
    let mut store = Store::open_in_memory().unwrap();
    let mut ids = Vec::new();
    for _ in 0..300 {
        let row = test_session(Uuid::new_v4(), PathBuf::from("/tmp/portfolio"));
        store.insert_session(&row).unwrap();
        ids.push(row.id);
    }
    for (n, tag) in [(3usize, "beta"), (3, "alpha"), (250, "gamma")] {
        store
            .conn
            .execute(
                "INSERT INTO session_tags(session_id,tag) VALUES(?1,?2)",
                params![ids[n].to_string(), tag],
            )
            .unwrap();
    }
    let sessions = store.load_sessions().unwrap();
    assert_eq!(sessions.len(), 300);
    let tags = |id: Uuid| sessions.iter().find(|s| s.id == id).unwrap().tags.clone();
    assert_eq!(tags(ids[3]), vec!["alpha".to_string(), "beta".to_string()]);
    assert_eq!(tags(ids[250]), vec!["gamma".to_string()]);
    assert!(tags(ids[0]).is_empty());
    assert_eq!(
        sessions.iter().find(|s| s.id == ids[3]).unwrap().tag,
        "alpha"
    );
    // A second load reuses the prepared statements: the parse of a 300-way
    // placeholder list is gone, so it costs a bounded number of instructions
    // per session (about 190 measured at the time of the change).
    let ops = vm_ops(&mut store, |store| {
        store.load_sessions().unwrap();
    });
    eprintln!("issue2494_cost load_sessions 300 sessions VM ops={ops}");
    assert!(ops <= 300 * 400, "load_sessions {ops} ops");
}

/// #7173: archived sessions load with their tags.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn load_archived_sessions_hydrates_tags_7173() {
    let store = Store::open_in_memory().unwrap();
    let mut row = test_session(Uuid::new_v4(), PathBuf::from("/tmp/archived"));
    row.status = rsi_common::types::SessionStatus::Archived;
    row.updated_at = chrono::Utc::now();
    store.insert_session(&row).unwrap();
    for tag in ["beta", "alpha"] {
        store
            .conn
            .execute(
                "INSERT INTO session_tags(session_id,tag) VALUES(?1,?2)",
                params![row.id.to_string(), tag],
            )
            .unwrap();
    }
    let archived = store.load_archived_sessions(None).unwrap();
    assert_eq!(archived.len(), 1);
    assert_eq!(
        archived[0].tags,
        vec!["alpha".to_string(), "beta".to_string()]
    );
    assert_eq!(archived[0].tag, "alpha");
}

/// #2494: seed `held` queued creates under the project manager.
fn queue_creates_2494(
    store: &Store,
    config: &rsi_common::harness_manager::HarnessManagerConfigV1,
    parent: Uuid,
    held: usize,
) {
    for n in 0..held {
        store
            .seed_manager_action_with_context_for_test(
                config,
                rsi_common::harness_manager_v2::ManagerActionV2::CreateSession {
                    required_mcp_connectors: None,
                    build_free: false,
                    evidence_only: None,
                    issue: None,
                    parent_id: parent,
                    kind: SessionKind::Task,
                    query: format!("held {n}"),
                    launch: launch(),
                    sandbox_source: None,
                },
                rsi_common::harness_manager_v2::ManagerActionStateV2::Queued,
                None,
                config.manager_session_id,
            )
            .unwrap();
    }
}

/// #2494: a backlog of creates the host-admission gate holds is looked at on
/// every tick of the manager action loop. The first tick scans the queue (about
/// 1,600 VM instructions per held create); while nothing is written, every
/// later tick only asks the gate about the oldest create again, whatever the
/// backlog, and the gate is still asked once per tick.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_held_create_backlog_costs_a_constant_number_of_instructions_per_tick_2494() {
    const HELD: u64 = 64;
    const TICKS: u64 = 10;
    let mut cost = Vec::new();
    for held in [1, HELD as usize] {
        let mut store = Store::open_in_memory().unwrap();
        let (config, lead) = busy_project_2494(&store, 0);
        queue_creates_2494(&store, &config, lead.parent_id.unwrap(), held);
        let boot = Uuid::new_v4();
        let changes = store.conn.total_changes();
        let asked = std::cell::Cell::new(0u64);
        let tick = |store: &Store| {
            let claim = store
                .claim_manager_action_with_create_admission(boot, false, &|_, _, _, _| {
                    asked.set(asked.get() + 1);
                    false
                })
                .unwrap();
            assert!(claim.is_none(), "a held create must stay queued");
        };
        let first = vm_ops(&mut store, tick);
        let reuses = store.manager_intent_idle.borrow().held_claim_reuses;
        let later = vm_ops(&mut store, |store| {
            for _ in 0..TICKS {
                tick(store);
            }
        });
        assert_eq!(
            store.manager_intent_idle.borrow().held_claim_reuses - reuses,
            TICKS,
            "every quiet tick reuses the held claim"
        );
        assert_eq!(store.conn.total_changes(), changes, "a held tick writes");
        // The gate is asked about the oldest create on every tick.
        assert_eq!(asked.get(), TICKS + 1);
        eprintln!(
            "issue2494_cost held creates={held}: first tick={first} ops, quiet tick={} ops",
            later / TICKS
        );
        cost.push((first, later / TICKS));
    }
    assert!(cost[1].0 <= 3_000 * HELD, "scan {} ops", cost[1].0);
    assert!(cost[1].1 <= 400, "a quiet tick costs {} ops", cost[1].1);
    assert!(
        cost[1].1 <= cost[0].1 + 50,
        "quiet tick grows with the backlog: {} -> {}",
        cost[0].1,
        cost[1].1
    );
}

/// #9216: an older heat-held build never fences a younger create that builds nothing.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_heat_held_build_does_not_fence_a_younger_build_free_create_9216() {
    let store = Store::open_in_memory().unwrap();
    let (config, lead) = busy_project_2494(&store, 0);
    let parent = lead.parent_id.unwrap();
    queue_creates_2494(&store, &config, parent, 1);
    let free = store
        .seed_manager_action_with_context_for_test(
            &config,
            rsi_common::harness_manager_v2::ManagerActionV2::CreateSession {
                required_mcp_connectors: None,
                build_free: true,
                evidence_only: None,
                issue: None,
                parent_id: parent,
                kind: SessionKind::Task,
                query: "build free".into(),
                launch: launch(),
                sandbox_source: None,
            },
            rsi_common::harness_manager_v2::ManagerActionStateV2::Queued,
            None,
            config.manager_session_id,
        )
        .unwrap();
    let boot = Uuid::new_v4();
    let refuse_all = |_: Uuid,
                      _: chrono::DateTime<chrono::Utc>,
                      _: Option<Uuid>,
                      _: rsid_core::launch_build::LaunchBuild| false;
    assert!(
        store
            .claim_manager_action_with_create_admission(boot, false, &refuse_all)
            .unwrap()
            .is_none()
    );
    let heat = |_: Uuid,
                _: chrono::DateTime<chrono::Utc>,
                _: Option<Uuid>,
                build: rsid_core::launch_build::LaunchBuild| !build.builds;
    let claim = store
        .claim_manager_action_with_create_admission(boot, false, &heat)
        .unwrap()
        .expect("the build-free create passes the held build");
    assert_eq!(claim.operation.receipt.operation_id, free);
}

/// #9247: a mixed-case ordinary key reads as a review to `LIKE` but not to `launch_build`, so it once blocked a real review.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_mixed_case_ordinary_key_never_stands_in_front_of_a_review_9247() {
    use rsi_common::harness_manager_v2::{ManagerActionStateV2, ManagerActionV2};
    use rsid_core::launch_build::LaunchBuild;
    let store = Store::open_in_memory().unwrap();
    let (config, lead) = busy_project_2494(&store, 0);
    let parent = lead.parent_id.unwrap();
    let create = |query: &str| ManagerActionV2::CreateSession {
        required_mcp_connectors: None,
        build_free: false,
        evidence_only: None,
        issue: None,
        parent_id: parent,
        kind: SessionKind::Task,
        query: query.into(),
        launch: launch(),
        sandbox_source: None,
    };
    let ordinary = store
        .seed_manager_action_with_key_for_test(
            &config,
            create("an ordinary build"),
            ManagerActionStateV2::Queued,
            None,
            config.manager_session_id,
            "Manager-review-allocation:ordinary",
        )
        .unwrap();
    let review = store
        .seed_manager_action_with_key_for_test(
            &config,
            create("a genuine review"),
            ManagerActionStateV2::Queued,
            None,
            config.manager_session_id,
            &format!(
                "{}{}",
                crate::store::manager_actions::REVIEW_ALLOCATION_KEY_PREFIX,
                Uuid::new_v4()
            ),
        )
        .unwrap();
    // #9247: the mixed-case ordinary build is the oldest queued create.
    store
        .conn
        .execute(
            "UPDATE harness_manager_v2_operations SET not_before='2000-01-01T00:00:00.000000000Z' WHERE id=?1",
            rusqlite::params![ordinary.to_string()],
        )
        .unwrap();
    let boot = Uuid::new_v4();
    let refuse_all =
        |_: Uuid, _: chrono::DateTime<chrono::Utc>, _: Option<Uuid>, _: LaunchBuild| false;
    assert!(
        store
            .claim_manager_action_with_create_admission(boot, false, &refuse_all)
            .unwrap()
            .is_none()
    );
    let asked = std::cell::RefCell::new(Vec::new());
    let heat = |id: Uuid, _: chrono::DateTime<chrono::Utc>, _: Option<Uuid>, build: LaunchBuild| {
        asked.borrow_mut().push(id);
        !build.builds
    };
    let claim = store
        .claim_manager_action_with_create_admission(boot, false, &heat)
        .unwrap()
        .expect("the review passes the held build");
    assert_eq!(claim.operation.receipt.operation_id, review);
    assert_eq!(
        asked.borrow().iter().filter(|id| **id == review).count(),
        1,
        "the admitting tick asks the gate about the review once"
    );
}

/// #9247: a mixed backlog held by load is otherwise rescanned every tick; remembering both candidates keeps the cost flat.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_mixed_held_backlog_costs_a_constant_number_of_instructions_per_tick_9247() {
    const TICKS: u64 = 10;
    let mut quiet = Vec::new();
    for builds in [1usize, 16] {
        let mut store = Store::open_in_memory().unwrap();
        let (config, lead) = busy_project_2494(&store, 0);
        let parent = lead.parent_id.unwrap();
        queue_creates_2494(&store, &config, parent, builds);
        store
            .seed_manager_action_with_context_for_test(
                &config,
                rsi_common::harness_manager_v2::ManagerActionV2::CreateSession {
                    required_mcp_connectors: None,
                    build_free: true,
                    evidence_only: None,
                    issue: None,
                    parent_id: parent,
                    kind: SessionKind::Task,
                    query: "build free".into(),
                    launch: launch(),
                    sandbox_source: None,
                },
                rsi_common::harness_manager_v2::ManagerActionStateV2::Queued,
                None,
                config.manager_session_id,
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE harness_manager_v2_operations SET not_before='2000-01-01T00:00:00.000000000Z'
                  WHERE state='queued'
                    AND json_extract(payload_json,'$.request.operation.build_free')=0",
                [],
            )
            .unwrap();
        let boot = Uuid::new_v4();
        let asked = std::cell::Cell::new(0u64);
        let tick = |store: &Store| {
            let claim = store
                .claim_manager_action_with_create_admission(boot, false, &|_, _, _, _| {
                    asked.set(asked.get() + 1);
                    false
                })
                .unwrap();
            assert!(claim.is_none(), "a held create must stay queued");
        };
        let first = vm_ops(&mut store, tick);
        let reuses = store.manager_intent_idle.borrow().held_claim_reuses;
        let later = vm_ops(&mut store, |store| {
            for _ in 0..TICKS {
                tick(store);
            }
        });
        assert_eq!(
            store.manager_intent_idle.borrow().held_claim_reuses - reuses,
            TICKS,
            "every quiet tick reuses the held candidates"
        );
        assert_eq!(
            asked.get(),
            2 * (TICKS + 1),
            "each tick asks the gate about the held build and the exempt launch"
        );
        eprintln!(
            "issue9247_cost held builds={builds}: first tick={first} ops, quiet tick={} ops",
            later / TICKS
        );
        quiet.push(later / TICKS);
    }
    assert!(quiet[1] <= 400, "a quiet tick costs {} ops", quiet[1]);
    assert!(
        quiet[1] <= quiet[0] + 50,
        "quiet tick grows with the backlog: {} -> {}",
        quiet[0],
        quiet[1]
    );
}

/// #2494: the memo never outlives what it observed: a write, an admission that
/// lets the create go, or a claim of the create itself ends it, and the gate is
/// asked exactly once for a create it admits.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_held_claim_is_reconsidered_after_a_write_or_an_admission_2494() {
    let store = Store::open_in_memory().unwrap();
    let (config, lead) = busy_project_2494(&store, 0);
    queue_creates_2494(&store, &config, lead.parent_id.unwrap(), 3);
    let boot = Uuid::new_v4();
    let asked = std::cell::Cell::new(0u64);
    let hold = |_: Uuid,
                _: chrono::DateTime<chrono::Utc>,
                _: Option<Uuid>,
                _: rsid_core::launch_build::LaunchBuild| {
        asked.set(asked.get() + 1);
        false
    };
    for _ in 0..3 {
        assert!(
            store
                .claim_manager_action_with_create_admission(boot, false, &hold)
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(store.manager_intent_idle.borrow().held_claim_reuses, 2);
    // A later write (here: another queued create) is rescanned, not reused.
    queue_creates_2494(&store, &config, lead.parent_id.unwrap(), 1);
    assert!(
        store
            .claim_manager_action_with_create_admission(boot, false, &hold)
            .unwrap()
            .is_none()
    );
    assert_eq!(store.manager_intent_idle.borrow().held_claim_reuses, 2);
    // The gate lets the oldest create go: it is claimed after one question.
    let before = asked.get();
    let admit_once = |_: Uuid,
                      _: chrono::DateTime<chrono::Utc>,
                      _: Option<Uuid>,
                      _: rsid_core::launch_build::LaunchBuild| {
        asked.set(asked.get() + 1);
        true
    };
    let claim = store
        .claim_manager_action_with_create_admission(boot, false, &admit_once)
        .unwrap()
        .expect("an admitted create is claimed");
    assert_eq!(asked.get() - before, 1, "the gate is asked once, not twice");
    assert!(claim.operation.is_new_worker_create());
    // The claimed create leaves nothing to reuse.
    assert!(
        store
            .manager_intent_idle
            .borrow()
            .held_claims(
                store.manager_intent_observation_version().unwrap().unwrap(),
                false,
                chrono::Utc::now()
            )
            .is_none()
    );
}

/// #4288: a global (or satellite) manager re-appointing a project's PM with
/// no child policy hands an empty own launch list. A seat with launches keeps
/// them and their caps, narrowed (#4299) to the launches the node may hand:
/// the global grant holds only the manager model, so one of three survives.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_global_reappointment_keeps_the_pms_launch_list_4288() {
    use rsi_common::harness_manager_v2::{
        ConfigureHarnessManagerPolicyRequestV2, ManagerProviderLimitV2,
    };
    let store = Store::open_in_memory().unwrap();
    let a = project(&store, "A");
    let (_node, seat) = operator_node(&store, "global", &[a], None, 0);
    // The PM the hub pushed three launches to.
    let old_pm = session(&store, Some(a));
    let scope = store
        .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
            project_id: a,
            session_id: old_pm,
            epic_ids: None,
            group_ids: vec![],
            expected_row_version: 0,
        })
        .unwrap();
    let choice = |model: &str| ManagerLaunchChoiceV2 {
        model: model.into(),
        ..launch()
    };
    let pushed = ManagerPolicyV2 {
        allowed_launches: vec![
            launch(),
            choice("claude-sonnet-5-5"),
            choice("claude-haiku-4-5"),
        ],
        max_created_sessions: 128,
        max_active_sessions: 6,
        provider_limits: vec![ManagerProviderLimitV2 {
            provider: SessionProvider::Claude,
            max_active: 2,
        }],
        ..tier_policy(1)
    };
    let before = store
        .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
            project_id: a,
            expected_scope_version: scope.row_version,
            expected_policy_version: 0,
            idempotency_key: "hub-push".into(),
            policy: pushed.clone(),
        })
        .unwrap();

    let (appointment, versions) = appoint(
        &store,
        seat,
        &appoint_request(AppointChildTargetV1::Project { project_id: a }, "reseat-pm"),
    )
    .unwrap();
    let saved = store.get_harness_manager_policy(a).unwrap().unwrap();
    assert!(!saved.revoked);
    assert_eq!(saved.manager_session_id, appointment.session_id);
    assert_eq!(versions, (saved.scope_version, saved.row_version));
    assert_eq!(saved.policy.allowed_launches, vec![launch()]);
    assert_eq!(saved.policy.max_created_sessions, 128);
    assert_eq!(saved.policy.max_active_sessions, 6);
    assert_eq!(saved.policy.provider_limits, pushed.provider_limits);
    let receipt = store.seat_launches_receipt(Some(&saved)).unwrap();
    assert_eq!(receipt.allowed_launches, 1);
    assert_eq!(
        receipt.carried_from_policy_version,
        Some(before.row_version)
    );
    assert_eq!(receipt.warning, None);
    // The global grant holds only the manager model: it still bounds the PM.
    let pm = store.get_harness_manager(a).unwrap().unwrap();
    assert_eq!(
        store
            .manager_effective_launches(&pm, &saved.policy.allowed_launches)
            .unwrap(),
        vec![launch()]
    );
}

/// #4299: a node whose `child_policy` hands tighter caps (and an empty,
/// inheriting launch list) re-appoints a PM whose predecessor held a wider
/// pushed policy. The carry intersects, never replaces: launches stay within
/// the node grant, and every cap is the tighter of the two (created
/// sessions, active sessions, the longer rolling window, per-provider
/// limits, a provider limited only by the predecessor keeping its limit).
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_reappointment_carry_keeps_the_tighter_child_policy_caps_4299() {
    use rsi_common::harness_manager_v2::{
        ConfigureHarnessManagerPolicyRequestV2, ManagerProviderLimitV2,
    };
    let limit = |provider: SessionProvider, max_active: u16| ManagerProviderLimitV2 {
        provider,
        max_active,
    };
    let store = Store::open_in_memory().unwrap();
    let a = project(&store, "A");
    let seat = session(&store, None);
    let mut request = root("global", seat, &[a], "g-4299");
    request.policy = tier_policy(0);
    let child_policy = ManagerPolicyV2 {
        created_sessions_window_hours: 48,
        provider_limits: vec![limit(SessionProvider::Claude, 1)],
        ..tier_policy(3)
    };
    assert!(child_policy.allowed_launches.is_empty());
    request.child_policy = Some(child_policy);
    create(&store, &request).unwrap();
    let old_pm = session(&store, Some(a));
    let scope = store
        .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
            project_id: a,
            session_id: old_pm,
            epic_ids: None,
            group_ids: vec![],
            expected_row_version: 0,
        })
        .unwrap();
    let pushed = ManagerPolicyV2 {
        allowed_launches: vec![
            launch(),
            ManagerLaunchChoiceV2 {
                model: "claude-sonnet-5-5".into(),
                ..launch()
            },
        ],
        max_created_sessions: 128,
        created_sessions_window_hours: 12,
        max_active_sessions: 6,
        provider_limits: vec![
            limit(SessionProvider::Claude, 2),
            limit(SessionProvider::Codex, 3),
        ],
        ..tier_policy(1)
    };
    store
        .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
            project_id: a,
            expected_scope_version: scope.row_version,
            expected_policy_version: 0,
            idempotency_key: "hub-push-4299".into(),
            policy: pushed,
        })
        .unwrap();

    appoint(
        &store,
        seat,
        &appoint_request(AppointChildTargetV1::Project { project_id: a }, "pm-4299"),
    )
    .unwrap();
    let saved = store.get_harness_manager_policy(a).unwrap().unwrap();
    assert!(!saved.revoked);
    assert_eq!(saved.policy.allowed_launches, vec![launch()]);
    assert_eq!(saved.policy.max_created_sessions, 20);
    assert_eq!(saved.policy.max_active_sessions, 2);
    assert_eq!(saved.policy.created_sessions_window_hours, 48);
    assert_eq!(
        saved.policy.provider_limits,
        vec![
            limit(SessionProvider::Claude, 1),
            limit(SessionProvider::Codex, 3)
        ]
    );
    let receipt = store.seat_launches_receipt(Some(&saved)).unwrap();
    assert_eq!(receipt.allowed_launches, 1);
    assert!(receipt.carried_from_policy_version.is_some());
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
fn pm_holding(store: &Store, project: Uuid, capabilities: &[ManagerCapabilityV2]) {
    let scope = store
        .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
            project_id: project,
            session_id: session(store, Some(project)),
            epic_ids: None,
            group_ids: vec![],
            expected_row_version: store
                .get_harness_manager(project)
                .unwrap()
                .map_or(0, |config| config.row_version),
        })
        .unwrap();
    save_capabilities(store, project, scope.row_version, capabilities);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
fn save_capabilities(
    store: &Store,
    project: Uuid,
    scope_version: i64,
    capabilities: &[ManagerCapabilityV2],
) {
    use rsi_common::harness_manager_v2::ConfigureHarnessManagerPolicyRequestV2;
    let version = store
        .get_harness_manager_policy(project)
        .unwrap()
        .map_or(0, |saved| saved.row_version);
    store
        .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
            project_id: project,
            expected_scope_version: scope_version,
            expected_policy_version: version,
            idempotency_key: format!("caps-{}", Uuid::new_v4()),
            policy: ManagerPolicyV2 {
                capabilities: capabilities.to_vec(),
                ..tier_policy(3)
            },
        })
        .unwrap();
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
fn reappoint(
    store: &Store,
    seat: Uuid,
    project: Uuid,
    key: &str,
) -> (
    Uuid,
    Vec<ManagerCapabilityV2>,
    Option<Vec<ManagerCapabilityV2>>,
) {
    let (appointment, _) = appoint(
        store,
        seat,
        &appoint_request(
            AppointChildTargetV1::Project {
                project_id: project,
            },
            key,
        ),
    )
    .unwrap();
    let saved = store.get_harness_manager_policy(project).unwrap().unwrap();
    assert_eq!(saved.manager_session_id, appointment.session_id);
    (
        appointment.id,
        saved.policy.capabilities,
        store
            .seat_dropped_capabilities(project, appointment.id)
            .unwrap(),
    )
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_reappointment_names_the_capabilities_the_child_policy_drops_8733() {
    use ManagerCapabilityV2::{IssueCoordinate, SessionCreate};
    let store = Store::open_in_memory().unwrap();
    let [a, b, c, d] = ["A", "B", "C", "D"].map(|name| project(&store, name));
    let seat = session(&store, None);
    let mut request = root("global", seat, &[a, b, c, d], "g-8733");
    request.policy = tier_policy(0);
    request.child_policy = Some(ManagerPolicyV2 {
        capabilities: vec![IssueCoordinate],
        ..tier_policy(3)
    });
    create(&store, &request).unwrap();

    pm_holding(&store, a, &[IssueCoordinate, SessionCreate]);
    let (appointment, saved, dropped) = reappoint(&store, seat, a, "drops");
    assert_eq!(saved, vec![IssueCoordinate]);
    assert_eq!(dropped, Some(vec![SessionCreate]));
    assert!(
        store
            .seat_policy_changes(a, appointment)
            .unwrap()
            .unwrap()
            .contains(&"capabilities".to_string())
    );
    let scope = store.get_harness_manager(a).unwrap().unwrap().row_version;
    save_capabilities(&store, a, scope, &[IssueCoordinate, SessionCreate]);
    assert_eq!(
        store.seat_dropped_capabilities(a, appointment).unwrap(),
        Some(vec![SessionCreate])
    );

    pm_holding(&store, b, &[IssueCoordinate]);
    let (_, saved, dropped) = reappoint(&store, seat, b, "unchanged");
    assert_eq!(saved, vec![IssueCoordinate]);
    assert_eq!(dropped, Some(vec![]));

    let (_, saved, dropped) = reappoint(&store, seat, c, "first");
    assert_eq!(saved, vec![IssueCoordinate]);
    assert_eq!(dropped, None);

    pm_holding(&store, d, &[IssueCoordinate, SessionCreate]);
    let scope = store.get_harness_manager(d).unwrap().unwrap();
    store
        .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
            project_id: d,
            session_id: session(&store, Some(d)),
            epic_ids: None,
            group_ids: vec![],
            expected_row_version: scope.row_version,
        })
        .unwrap();
    assert!(
        store
            .get_harness_manager_policy(d)
            .unwrap()
            .unwrap()
            .revoked
    );
    let (_, saved, dropped) = reappoint(&store, seat, d, "revoked");
    assert_eq!(saved, vec![IssueCoordinate]);
    assert_eq!(dropped, Some(vec![SessionCreate]));
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_reappointment_names_the_capabilities_outside_the_node_grant_8733() {
    use ManagerCapabilityV2::{IssueCoordinate, WorkPlan};
    let store = Store::open_in_memory().unwrap();
    let a = project(&store, "A");
    let (_node, seat) = operator_node(&store, "global", &[a], None, 0);
    pm_holding(&store, a, &[WorkPlan, IssueCoordinate]);
    let (_, saved, dropped) = reappoint(&store, seat, a, "outside-grant");
    assert_eq!(saved, vec![IssueCoordinate]);
    assert_eq!(dropped, Some(vec![WorkPlan]));
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn portfolio_reappointment_preserves_saved_pause_and_restricted_authority_9071() {
    use rsi_common::harness_manager_v2::{
        ConfigureHarnessManagerPolicyRequestV2, ManagerProviderLimitV2,
    };
    use rsi_common::manager_daemon_settings::ManagerDaemonSettingBoundV2;
    use rsi_common::model_control::ModelTier;
    use rsi_common::provider_grant::ManagerProviderGrantV2;
    let store = Store::open_in_memory().unwrap();
    let project_id = project(&store, "paused-project");
    let (_node, seat) = operator_node(&store, "global", &[project_id], None, 0);
    let mut group = test_session(Uuid::new_v4(), PathBuf::from("/tmp/portfolio"));
    group.project_id = Some(project_id);
    group.session_kind = SessionKind::Group;
    store.insert_session(&group).unwrap();
    let mut epic = test_session(Uuid::new_v4(), PathBuf::from("/tmp/portfolio"));
    epic.project_id = Some(project_id);
    epic.parent_id = Some(group.id);
    epic.session_kind = SessionKind::Epic;
    store.insert_session(&epic).unwrap();
    let scope = store
        .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
            project_id,
            session_id: session(&store, Some(project_id)),
            epic_ids: None,
            group_ids: vec![],
            expected_row_version: 0,
        })
        .unwrap();
    let old = ManagerPolicyV2 {
        paused: true,
        paused_epic_ids: vec![epic.id],
        capabilities: vec![ManagerCapabilityV2::IssueCoordinate],
        mode: ManagerOperatingModeV2::Monitor,
        max_effort: Some("low".into()),
        minimum_tier2_reviewer_tier: ModelTier::Premium,
        succession_launch: Some(launch()),
        max_spend_usd: Some(10.0),
        provider_limits: vec![ManagerProviderLimitV2 {
            provider: SessionProvider::Claude,
            max_active: 1,
        }],
        provider_grants: vec![ManagerProviderGrantV2 {
            provider: SessionProvider::Claude,
            budget_usd: 10.0,
            expires_at: None,
            efforts: vec!["low".into()],
            enable_bench: false,
            granted_at: None,
        }],
        daemon_setting_bounds: vec![ManagerDaemonSettingBoundV2::disabled(
            "rolling_queue_batch_size",
        )],
        ..tier_policy(3)
    };
    store
        .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
            project_id,
            expected_scope_version: scope.row_version,
            expected_policy_version: 0,
            idempotency_key: "paused-policy-9071".into(),
            policy: old.clone(),
        })
        .unwrap();
    let (appointment, _) = appoint(
        &store,
        seat,
        &appoint_request(
            AppointChildTargetV1::Project { project_id },
            "paused-reappointment-9071",
        ),
    )
    .unwrap();
    let saved = store
        .get_harness_manager_policy(project_id)
        .unwrap()
        .unwrap();
    assert_eq!(saved.manager_session_id, appointment.session_id);
    assert!(saved.policy.paused);
    assert_eq!(saved.policy.paused_epic_ids, vec![epic.id]);
    assert_eq!(saved.policy.mode, old.mode);
    assert_eq!(saved.policy.capabilities, old.capabilities);
    assert_eq!(saved.policy.max_effort, old.max_effort);
    assert_eq!(
        saved.policy.minimum_tier2_reviewer_tier,
        old.minimum_tier2_reviewer_tier
    );
    assert_eq!(saved.policy.max_spend_usd, old.max_spend_usd);
    assert_eq!(saved.policy.provider_limits, old.provider_limits);
    assert_eq!(
        saved.policy.daemon_setting_bounds,
        old.daemon_setting_bounds
    );
    assert_eq!(saved.policy.succession_launch, None);
    assert!(saved.policy.provider_grants.is_empty());
    assert_eq!(
        saved.policy.max_created_containers,
        old.max_created_containers
    );
    let fields = store
        .seat_policy_changes(project_id, appointment.id)
        .unwrap()
        .unwrap();
    assert!(fields.contains(&"provider_grants".to_string()));
    assert!(fields.contains(&"succession_launch".to_string()));
    assert!(fields.contains(&"capabilities".to_string()));

    let scope = store.get_harness_manager(project_id).unwrap().unwrap();
    store
        .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
            project_id,
            session_id: session(&store, Some(project_id)),
            epic_ids: None,
            group_ids: vec![],
            expected_row_version: scope.row_version,
        })
        .unwrap();
    assert!(
        store
            .get_harness_manager_policy(project_id)
            .unwrap()
            .unwrap()
            .revoked
    );
    let (appointment, _) = appoint(
        &store,
        seat,
        &appoint_request(
            AppointChildTargetV1::Project { project_id },
            "revoked-paused-reappointment-9071",
        ),
    )
    .unwrap();
    let restored = store
        .get_harness_manager_policy(project_id)
        .unwrap()
        .unwrap();
    assert_eq!(restored.manager_session_id, appointment.session_id);
    assert!(restored.policy.paused);
    assert_eq!(restored.policy.paused_epic_ids, vec![epic.id]);
    assert_eq!(restored.policy.capabilities, old.capabilities);
    assert_eq!(
        restored.policy.daemon_setting_bounds,
        old.daemon_setting_bounds
    );
    assert!(
        store
            .seat_policy_changes(project_id, appointment.id)
            .unwrap()
            .unwrap()
            .contains(&"capabilities".to_string())
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn project_reappointment_keeps_disjoint_launches_9106() {
    use rsi_common::harness_manager_v2::ConfigureHarnessManagerPolicyRequestV2;
    let store = Store::open_in_memory().unwrap();
    let project_id = project(&store, "disjoint-project");
    let (_, seat) = operator_node(&store, "global", &[project_id], None, 0);
    let scope = store
        .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
            project_id,
            session_id: session(&store, Some(project_id)),
            epic_ids: None,
            group_ids: vec![],
            expected_row_version: 0,
        })
        .unwrap();
    store
        .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
            project_id,
            expected_scope_version: scope.row_version,
            expected_policy_version: 0,
            idempotency_key: "disjoint-policy-9071".into(),
            policy: ManagerPolicyV2 {
                allowed_launches: vec![ManagerLaunchChoiceV2 {
                    provider: SessionProvider::Codex,
                    model: "gpt-6-astra".into(),
                    effort: None,
                }],
                ..tier_policy(3)
            },
        })
        .unwrap();
    let request = appoint_request(
        AppointChildTargetV1::Project { project_id },
        "disjoint-reappointment-9106",
    );
    let (appointment, _) = appoint(&store, seat, &request).unwrap();
    let policy = store
        .get_harness_manager_policy(project_id)
        .unwrap()
        .unwrap()
        .policy;
    assert_eq!(policy.allowed_launches[0].model, "gpt-6-astra");
    let pm = store.get_harness_manager(project_id).unwrap().unwrap();
    assert!(
        store
            .manager_ancestor_launch_gate(&pm, None, &policy.allowed_launches[0])
            .is_err()
    );
    assert!(
        store
            .seat_policy_changes(project_id, appointment.id)
            .unwrap()
            .unwrap()
            .contains(&"allowed_launches".to_string())
    );
}

/// #4566: one launch path of the effort-ceiling invariant table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EffortPath {
    /// A manager action's fresh worker (`create_session`): pin, then gate.
    FreshWorker,
    /// A continuation of a stored tuple (manual, scheduled, capacity,
    /// restart): the Model Control hook, which never re-pins.
    Continuation,
    /// An automatic retry: the same hook, retry purpose.
    Retry,
    /// A rotation successor: gated through its `continued_from` lineage.
    Rotation,
    /// A delegated PM appointment (`AgentManagerAppointChild`).
    Appointment,
    /// A cap-rotation manager successor seat.
    ManagerSuccessor,
    /// A topology node launch (`rsid-topology` `launch_gate_at`): the
    /// node's own tuple, never pinned.
    TopologyNode,
}

const EFFORT_PATHS: [EffortPath; 7] = [
    EffortPath::FreshWorker,
    EffortPath::Continuation,
    EffortPath::Retry,
    EffortPath::Rotation,
    EffortPath::Appointment,
    EffortPath::ManagerSuccessor,
    EffortPath::TopologyNode,
];

/// #4566: one provider row's store: a root node granting the row's
/// model-only entry and its exact `low` pin, a PM appointed under it, then
/// the grant's ceiling tightened to `low`.
struct EffortFixture {
    store: Store,
    seat: Uuid,
    main: Uuid,
    appointees: Vec<Uuid>,
}

impl EffortFixture {
    fn new(model_only: &ManagerLaunchChoiceV2, exact: &ManagerLaunchChoiceV2) -> Self {
        let store = Store::open_in_memory().unwrap();
        for key in ["claude_billing_mode", "codex_billing_mode"] {
            store.set_daemon_setting(key, "metered_api").unwrap();
        }
        let main = project(&store, "main");
        let appointees: Vec<Uuid> = (0..3).map(|n| project(&store, &format!("A{n}"))).collect();
        let mut projects = vec![main];
        projects.extend(&appointees);
        let seat = session(&store, None);
        let mut request = root("root", seat, &projects, &format!("op-effort-{seat}"));
        request.policy = tier_policy(0);
        request.allowed_launches = vec![launch(), model_only.clone(), exact.clone()];
        let root = create(&store, &request).unwrap();
        // The PM seat is appointed (fixture tuple) before the ceiling bounds.
        let pm = appoint_request(AppointChildTargetV1::Project { project_id: main }, "pm");
        let appointment = store.begin_child_appointment(seat, &pm).unwrap();
        launched_at(&store, appointment.session_id, main, &pm.launch);
        store
            .finish_project_appointment(seat, &pm, &appointment)
            .unwrap();
        let mut tight = edit_of(&root, "ceiling-low");
        tight.policy.max_effort = Some("low".into());
        create(&store, &tight).unwrap();
        Self {
            store,
            seat,
            main,
            appointees,
        }
    }

    /// A worker the PM launched at `stored`.
    fn worker(&self, stored: &ManagerLaunchChoiceV2) -> Session {
        let pm = self.store.get_harness_manager(self.main).unwrap().unwrap();
        let worker = launched_at(&self.store, Uuid::new_v4(), self.main, stored);
        crate::store::manager_resources::tests::attribute(&self.store, &pm, &worker);
        worker
    }

    /// Run `path`'s real pin and gate for `launch`: the tuple the path hands
    /// its provider, or the refusal text (a typed code first).
    fn admit(
        &self,
        path: EffortPath,
        launch: &ManagerLaunchChoiceV2,
        appointee: Uuid,
    ) -> std::result::Result<ManagerLaunchChoiceV2, String> {
        use rsi_common::daemon_handoff::CoordinatorSeatV1;
        use rsi_common::model_control::ModelInvocationPurpose as Purpose;
        let refusal = |error: DaemonError| match error {
            DaemonError::InvalidParam(code) => code,
            other => format!("untyped refusal: {other:?}"),
        };
        let store = &self.store;
        let pm = store.get_harness_manager(self.main).unwrap().unwrap();
        let policy = store
            .get_harness_manager_policy(self.main)
            .unwrap()
            .unwrap()
            .policy;
        let max_effort = policy.max_effort.as_deref();
        match path {
            EffortPath::FreshWorker => {
                let pinned = store
                    .manager_pinned_launch(&pm, max_effort, launch)
                    .map_err(refusal)?;
                store
                    .manager_launch_policy_gate(&pm, &policy.allowed_launches, max_effort, &pinned)
                    .map_err(refusal)?;
                Ok(pinned)
            }
            EffortPath::Continuation | EffortPath::Retry => {
                let worker = self.worker(launch);
                let mut request =
                    crate::store::manager_resources::tests::admission_request(&worker);
                request.purpose = if path == EffortPath::Retry {
                    Purpose::SessionRetryAuto
                } else {
                    Purpose::SessionContinueResume
                };
                request.model.clone_from(&worker.model);
                request.effort.clone_from(&worker.effort);
                store
                    .manager_resume_admission_gate(&request, launch.provider)
                    .map_err(refusal)?;
                Ok(launch.clone())
            }
            EffortPath::Rotation => {
                let worker = self.worker(launch);
                let mut successor = worker.clone();
                successor.id = Uuid::new_v4();
                successor.continued_from = Some(worker.id);
                successor.rotation_depth += 1;
                store.insert_session(&successor).unwrap();
                store
                    .manager_resume_launch_gate(successor.id, launch)
                    .map_err(refusal)?;
                Ok(launch.clone())
            }
            EffortPath::Appointment => {
                let mut request = appoint_request(
                    AppointChildTargetV1::Project {
                        project_id: appointee,
                    },
                    &format!("appoint-{appointee}"),
                );
                request.launch = launch.clone();
                let appointment = store
                    .begin_child_appointment(self.seat, &request)
                    .map_err(refusal)?;
                Ok(appointment
                    .launch
                    .expect("admission returns the dispatched launch"))
            }
            EffortPath::ManagerSuccessor => {
                let seat = CoordinatorSeatV1::ProjectManager;
                let predecessor = pm.current_session_id.expect("the appointed PM seat");
                let pinned = store
                    .pinned_manager_succession_launch(Some(self.main), predecessor, &seat, launch)
                    .map_err(refusal)?;
                store
                    .check_manager_succession_launch(Some(self.main), predecessor, &seat, &pinned)
                    .map_err(refusal)?;
                Ok(pinned)
            }
            EffortPath::TopologyNode => {
                let allowed = store
                    .manager_effective_launches(&pm, &policy.allowed_launches)
                    .unwrap();
                if !allowed.iter().any(|choice| choice.allows(launch)) {
                    return Err("launch_not_granted".into());
                }
                let ceiling = store
                    .manager_launch_effort_ceiling(&pm, &policy.allowed_launches, max_effort)
                    .unwrap();
                if !ceiling.admitted_by(&allowed, launch) {
                    return Err(ceiling.refusal(launch));
                }
                Ok(launch.clone())
            }
        }
    }
}

/// #4566: the effort each route of `launch`'s provider actually hands it,
/// from the decision each adapter calls (`rsi_common::model_control`):
/// `claude_launch_effort` and `codex_launch_effort` build `--effort` and
/// `-c model_reasoning_effort` (the Claude CLI, the Codex CLI and
/// `codex app-server`); Local's request names none; the Harness rows follow
/// `rsid-harness`'s request builders (Anthropic `output_config.effort` or
/// thinking budget, OpenRouter `reasoning.effort`, a chat route's own
/// `reasoning_effort` vocabulary, none on the default route), which
/// `rsid-providers` pins to the real builders
/// (`harness_wire_matches_the_store_effort_contract_4566`). OpenRouter runs
/// on either of two routes; both must agree.
fn effort_sent_by_routes(launch: &ManagerLaunchChoiceV2) -> Vec<(&'static str, Option<String>)> {
    use crate::store_support::compatible_table::ReasoningEffortWire;
    use rsi_common::model_control as wire;
    let model = launch.model.as_str();
    let effort = launch.effort.as_deref();
    let cli = |result: std::result::Result<Option<String>, String>| result.ok().flatten();
    match launch.provider {
        SessionProvider::Claude => vec![(
            "claude --effort",
            cli(wire::claude_launch_effort(effort, Some(model), None)),
        )],
        SessionProvider::Codex => vec![(
            "codex -c model_reasoning_effort",
            cli(wire::codex_launch_effort(effort, Some(model), None)),
        )],
        SessionProvider::CodexAppServer => vec![(
            "codex app-server -c model_reasoning_effort",
            cli(wire::codex_launch_effort(effort, Some(model), None)),
        )],
        SessionProvider::Local => vec![("local chat request", wire::local_launch_effort(effort))],
        SessionProvider::Harness if model.starts_with("claude-") => vec![(
            "harness anthropic messages",
            wire::harness_anthropic_launch_effort(
                crate::store_support::provider_defaults::uses_adaptive_thinking(model),
                effort,
            ),
        )],
        SessionProvider::Harness => vec![(
            "harness chat completions",
            effort
                .and_then(|effort| ReasoningEffortWire::None.wire_value(effort))
                .map(str::to_string),
        )],
        SessionProvider::OpenRouter => vec![
            (
                "openrouter harness reasoning.effort",
                wire::openrouter_harness_launch_effort(effort),
            ),
            (
                "openrouter codex_cli route",
                cli(wire::codex_launch_effort(effort, Some(model), None)),
            ),
        ],
        other => panic!("no route table for {other:?}"),
    }
}

/// #4566: the effort-ceiling invariant as one table. Every launch path
/// (fresh worker, continuation, retry, rotation, appointment, manager
/// successor, topology node) times every provider adapter (Claude, Codex,
/// Codex App Server, Local, Harness on Claude and on an OpenAI-compatible
/// route, OpenRouter), under a model-only grant plus an exact `low` pin, a
/// `low` ceiling and a provider default above it, for an omitted, a `low`
/// and a `high` effort: either the path admits a tuple whose effort is at or
/// below the ceiling and every route of the provider is handed exactly that
/// effort, or the launch is refused with a typed code before any provider
/// effect. The expectations below keep the table from passing vacuously:
/// a pinnable provider is admitted at `low` (pinned for an omitted effort on
/// the paths that pin), and Local or a non-Claude Harness route is refused
/// on every path, its exact `low` grant included (#4564).
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn every_launch_path_hands_the_provider_the_admitted_effort_or_refuses_4566() {
    use rsi_common::harness_manager_v2::{
        MANAGER_LAUNCH_EFFORT_ABOVE_CEILING, MANAGER_LAUNCH_EFFORT_UNPINNABLE,
    };
    use rsi_common::model_control::effort_ceiling_rank;
    const CEILING: &str = "low";
    let rows: [(SessionProvider, &str, bool); 7] = [
        (SessionProvider::Claude, "claude-sonnet-4-6", true),
        (SessionProvider::Codex, "gpt-6-astra", true),
        (SessionProvider::CodexAppServer, "gpt-6-astra", true),
        (SessionProvider::Local, "qwen3:14b", false),
        (SessionProvider::Harness, "claude-opus-5-5", true),
        (SessionProvider::Harness, "gpt-oss-120b", false),
        (SessionProvider::OpenRouter, "openai/gpt-5.2", true),
    ];
    let mut cells = 0;
    for (provider, model, pinnable) in rows {
        let model_only = ManagerLaunchChoiceV2 {
            provider,
            model: model.into(),
            effort: None,
        };
        let exact = ManagerLaunchChoiceV2 {
            effort: Some(CEILING.into()),
            ..model_only.clone()
        };
        let fixture = EffortFixture::new(&model_only, &exact);
        for (variant, requested) in [None, Some("low"), Some("high")].into_iter().enumerate() {
            let launch = ManagerLaunchChoiceV2 {
                effort: requested.map(str::to_string),
                ..model_only.clone()
            };
            for path in EFFORT_PATHS {
                cells += 1;
                let cell = format!("{path:?} x {provider:?} {model} requesting {requested:?}");
                let outcome = fixture.admit(path, &launch, fixture.appointees[variant]);
                match &outcome {
                    Ok(admitted) => {
                        let effort = admitted.effort.as_deref().unwrap_or_else(|| {
                            panic!("{cell}: admitted with no effort, so the provider default runs")
                        });
                        assert!(
                            effort_ceiling_rank(effort)
                                .zip(effort_ceiling_rank(CEILING))
                                .is_some_and(|(rank, limit)| rank <= limit),
                            "{cell}: admitted {effort} above the ceiling {CEILING}"
                        );
                        for (route, sent) in effort_sent_by_routes(admitted) {
                            assert_eq!(
                                sent.as_deref(),
                                Some(effort),
                                "{cell}: {route} is handed {sent:?}, admitted {effort}"
                            );
                        }
                    }
                    Err(reason) => {
                        let code = reason.split(':').next().unwrap_or_default();
                        assert!(
                            !code.is_empty()
                                && code.bytes().all(|byte| byte.is_ascii_lowercase()
                                    || byte.is_ascii_digit()
                                    || byte == b'_'),
                            "{cell}: refusal without a typed code: {reason}"
                        );
                    }
                }
                let pins = matches!(
                    path,
                    EffortPath::FreshWorker
                        | EffortPath::Appointment
                        | EffortPath::ManagerSuccessor
                );
                let admitted = pinnable
                    && match requested {
                        Some("high") => false,
                        Some(_) => true,
                        None => pins,
                    };
                if admitted {
                    assert_eq!(
                        outcome.as_ref().map(|launch| launch.effort.as_deref()),
                        Ok(Some(CEILING)),
                        "{cell}"
                    );
                } else {
                    let reason = outcome.expect_err(&cell);
                    if !pinnable {
                        // A successor tuple naming an effort Local or the
                        // Harness chat route would ignore is refused by its
                        // own validation first.
                        assert!(
                            reason.starts_with(MANAGER_LAUNCH_EFFORT_UNPINNABLE)
                                || (path == EffortPath::ManagerSuccessor
                                    && requested.is_some()
                                    && reason.starts_with("manager_succession_launch_invalid")),
                            "{cell}: {reason}"
                        );
                    } else {
                        assert!(
                            reason.starts_with(MANAGER_LAUNCH_EFFORT_ABOVE_CEILING),
                            "{cell}: {reason}"
                        );
                    }
                }
            }
        }
    }
    assert_eq!(cells, 7 * 3 * EFFORT_PATHS.len());
}

/// #4563: an appointment's journal identity is the caller's request as
/// sent, not the launch admission pinned from it. A model-only grant pins an
/// omitted effort under the live `orchestration_max_child_effort` ceiling
/// (the grant names none), which then tightens from high to low; an edit of
/// the grantor's own grant would instead fence every unfinished replay by
/// its authority epoch. Retrying the identical request replays it: a completed appointment
/// returns its recorded receipt at the effort its seat runs; an unfinished
/// one whose seat was dispatched is checked again at that frozen effort and
/// refused by the tighter ceiling (not as an idempotency conflict); one
/// whose seat never ran is re-pinned under the live ceiling. A journal row
/// the #4509 verb wrote with the pinned request's digest still replays, and
/// a genuinely different request under a used key still conflicts.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn an_appointment_replays_by_its_callers_request_across_a_changed_ceiling_4563() {
    use rsi_common::harness_manager_v2::MANAGER_LAUNCH_EFFORT_ABOVE_CEILING;
    let store = Store::open_in_memory().unwrap();
    for key in ["claude_billing_mode", "codex_billing_mode"] {
        store.set_daemon_setting(key, "metered_api").unwrap();
    }
    let projects: Vec<Uuid> = (0..4).map(|n| project(&store, &format!("P{n}"))).collect();
    let seat = session(&store, None);
    // A model with no compiled default: the pin is the highest level at or
    // below the ceiling, so it moves when the ceiling does.
    let model_only = ManagerLaunchChoiceV2 {
        provider: SessionProvider::Codex,
        model: "gpt-9-sol-4563".into(),
        effort: None,
    };
    let ceiling = |effort: &str| {
        store
            .set_daemon_setting(
                crate::store::model_control::KEY_ORCHESTRATION_MAX_CHILD_EFFORT,
                effort,
            )
            .unwrap();
    };
    ceiling("high");
    let mut request = root("root", seat, &projects, &format!("op-4563-{seat}"));
    request.policy = tier_policy(0);
    request.allowed_launches = vec![launch(), model_only.clone()];
    create(&store, &request).unwrap();
    let appoint = |project_id: Uuid, key: &str| {
        let mut request = appoint_request(AppointChildTargetV1::Project { project_id }, key);
        request.launch = model_only.clone();
        request
    };
    let effort_of = |appointment: &ChildAppointment| {
        appointment
            .launch
            .as_ref()
            .and_then(|launch| launch.effort.clone())
    };

    // Under the high ceiling: a completed appointment, an unfinished one
    // whose seat was dispatched, and one whose seat never ran.
    let completed = appoint(projects[0], "completed");
    let first = store.begin_child_appointment(seat, &completed).unwrap();
    let high = effort_of(&first).expect("an omitted effort is pinned");
    assert_ne!(high, "low");
    launched_at(
        &store,
        first.session_id,
        projects[0],
        first.launch.as_ref().unwrap(),
    );
    store
        .finish_project_appointment(seat, &first.launch_request(&completed), &first)
        .unwrap();
    let dispatched = appoint(projects[1], "dispatched");
    let second = store.begin_child_appointment(seat, &dispatched).unwrap();
    launched_at(
        &store,
        second.session_id,
        projects[1],
        second.launch.as_ref().unwrap(),
    );
    let pending = appoint(projects[2], "pending");
    let third = store.begin_child_appointment(seat, &pending).unwrap();
    // The #4509 verb pinned before admission, so its row holds the pinned
    // request's digest.
    let legacy = appoint(projects[3], "legacy");
    let legacy_pinned = first.launch_request(&legacy);
    let fourth = store.begin_child_appointment(seat, &legacy_pinned).unwrap();
    assert_eq!(fourth.launch.as_ref(), first.launch.as_ref());

    ceiling("low");

    // Completed: the recorded receipt, at the effort the seat runs.
    let replay = store.begin_child_appointment(seat, &completed).unwrap();
    assert_eq!(replay.id, first.id);
    assert_eq!(replay.session_id, first.session_id);
    assert!(replay.appointed.is_some());
    assert_eq!(effort_of(&replay).as_deref(), Some(high.as_str()));
    // Unfinished and dispatched: rechecked at its frozen effort, refused by
    // the live ceiling.
    let denied = refusal(store.begin_child_appointment(seat, &dispatched));
    assert!(
        denied.starts_with(MANAGER_LAUNCH_EFFORT_ABOVE_CEILING),
        "{denied}"
    );
    // Unfinished and never run: re-pinned under the live ceiling.
    let repinned = store.begin_child_appointment(seat, &pending).unwrap();
    assert_eq!(repinned.id, third.id);
    assert_eq!(repinned.session_id, third.session_id);
    assert_eq!(effort_of(&repinned).as_deref(), Some("low"));
    // A pre-#4563 row replays from the caller's request while the pin it
    // recorded is still the live one; under the changed pin it cannot be
    // told apart from a different request.
    assert_eq!(
        refusal(store.begin_child_appointment(seat, &legacy)),
        PORTFOLIO_IDEMPOTENCY_CONFLICT
    );
    ceiling("high");
    let legacy_replay = store.begin_child_appointment(seat, &legacy).unwrap();
    assert_eq!(legacy_replay.id, fourth.id);

    // A genuinely different request under a used key still conflicts.
    let mut other_query = completed.clone();
    other_query.query = "A different seat brief.".into();
    assert_eq!(
        refusal(store.begin_child_appointment(seat, &other_query)),
        PORTFOLIO_IDEMPOTENCY_CONFLICT
    );
    let mut other_effort = pending.clone();
    other_effort.launch.effort = Some("low".into());
    assert_eq!(
        refusal(store.begin_child_appointment(seat, &other_effort)),
        PORTFOLIO_IDEMPOTENCY_CONFLICT
    );
}

/// The launches of the #4828/#4829 regressions, all admitted while a
/// model-only ancestor admits high: a continuation and a rotation of a
/// manager-launched worker, the first launch of a portfolio seat whose
/// appointment was already published, and an ungoverned launch. (An automatic
/// retry takes the continuation branch, `relaunches_stored_tuple`; its own
/// admission is refused earlier here by the default paid-background mode.)
struct DispatchFixture {
    store: Store,
    root: PortfolioNodeV1,
    high: ManagerLaunchChoiceV2,
    low: ManagerLaunchChoiceV2,
    /// Continued, rotated, portfolio seat.
    governed: [Uuid; 3],
    plain: Uuid,
    /// The published portfolio seat.
    seat: Session,
    worker: Session,
}

impl DispatchFixture {
    fn new() -> Self {
        use crate::store::StoreAdmissionOutcome;
        use crate::store::manager_resources::tests::{attribute, complete};
        use rsi_common::model_control::ModelInvocationPurpose as Purpose;
        let store = Store::open_in_memory().unwrap();
        let project_id = project(&store, "P");
        let high = launch();
        let low = ManagerLaunchChoiceV2 {
            effort: Some("low".into()),
            ..high.clone()
        };
        let (root, _) = operator_node(&store, "root", &[project_id], None, 0);
        let mut edit = edit_of(&root, "model-only-high");
        edit.allowed_launches = vec![high.model_only()];
        edit.policy.max_effort = Some("high".into());
        let root = create(&store, &edit).unwrap();
        let (child, seat) = operator_node(&store, "child", &[project_id], Some(&root), 1);
        let mut child_edit = edit_of(&child, "child-model-only");
        child_edit.allowed_launches = vec![high.model_only()];
        let child = create(&store, &child_edit).unwrap();

        // A PM the child appointed, and a worker it launched.
        let request = appoint_request(AppointChildTargetV1::Project { project_id }, "pm");
        appoint(&store, seat, &request).unwrap();
        let pm = store.get_harness_manager(project_id).unwrap().unwrap();
        let worker = launched_at(&store, Uuid::new_v4(), project_id, &high);
        attribute(&store, &pm, &worker);
        let mut successor = worker.clone();
        successor.id = Uuid::new_v4();
        successor.continued_from = Some(worker.id);
        successor.rotation_depth += 1;
        store.insert_session(&successor).unwrap();
        // A portfolio seat handed on by the child node: its appointment
        // publishes before the seat's launch reaches context work.
        let handoff = appoint_request(seat_target(child.node_id), "handoff");
        let (appointment, _) = appoint(&store, seat, &handoff).unwrap();
        let portfolio_seat = store.get_session(appointment.session_id).unwrap().unwrap();
        let ungoverned = launched_at(&store, Uuid::new_v4(), project_id, &high);

        let admitted =
            |session: &Session, purpose, parent| match relaunch(&store, session, purpose, parent) {
                StoreAdmissionOutcome::Admitted(invocation) => {
                    complete(&store, invocation, 0.0);
                    invocation
                }
                other => panic!("{purpose:?} within the live ceiling is admitted, got {other:?}"),
            };
        let continued = admitted(&worker, Purpose::SessionContinueResume, None);
        let rotated = admitted(&successor, Purpose::SessionRotateChild, Some(continued));
        let seat_launch = admitted(&portfolio_seat, Purpose::SessionLaunchFresh, None);
        let plain = admitted(&ungoverned, Purpose::SessionLaunchFresh, None);
        Self {
            store,
            root,
            high,
            low,
            governed: [continued, rotated, seat_launch],
            plain,
            seat: portfolio_seat,
            worker,
        }
    }

    /// The model-only ancestor tightens from high to low.
    fn tighten(&self) {
        let mut tight = edit_of(&self.root, "model-only-low");
        tight.policy.max_effort = Some("low".into());
        create(&self.store, &tight).unwrap();
    }
}

/// #4828, #4829, #4923, #4925: check, act, recheck. Each launch is admitted
/// at high, and its dispatch check passes. The ancestor then tightens to low
/// after the check: every recheck reruns the live gate and revokes each
/// governed dispatch with the typed code. An in-process provider's model
/// request rechecks the stamp its launch permit carries; a governed permit
/// with no checked dispatch fails closed; a permit with no ledger row names no
/// governor. A fresh check now refuses high and admits low; an ungoverned
/// launch is not governed; an invocation missing from the ledger fails closed.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_tightening_between_dispatch_check_and_effect_revokes_the_dispatch_4828_4829() {
    use crate::model_control::AdmissionPermit;
    use crate::store::manager_resources::DISPATCH_STAMP_MISSING;
    use rsi_common::harness_manager_v2::{
        LAUNCH_DISPATCH_AUTHORITY_REFUSED, LAUNCH_DISPATCH_AUTHORITY_REVOKED,
        MANAGER_LAUNCH_EFFORT_ABOVE_CEILING,
    };
    let fixture = DispatchFixture::new();
    let store = &fixture.store;
    let stamps = fixture.governed.map(|invocation| {
        store
            .check_dispatch_authority(invocation, &fixture.high, None)
            .unwrap()
    });
    let plain = store
        .check_dispatch_authority(fixture.plain, &fixture.high, None)
        .unwrap();
    for stamp in stamps.iter().chain([&plain]) {
        store.revalidate_dispatch_authority(stamp).unwrap();
    }
    let [_, _, seat_launch] = fixture.governed;
    let carried = AdmissionPermit::for_invocation_test(seat_launch);
    carried.record_dispatch(stamps[2].clone(), None);
    store.revalidate_model_request_dispatch(&carried).unwrap();

    fixture.tighten();
    for stamp in &stamps {
        let revoked = refusal(store.revalidate_dispatch_authority(stamp));
        assert!(
            revoked.starts_with(&format!(
                "{LAUNCH_DISPATCH_AUTHORITY_REVOKED}: {MANAGER_LAUNCH_EFFORT_ABOVE_CEILING}"
            )),
            "{revoked}"
        );
    }
    store.revalidate_dispatch_authority(&plain).unwrap();
    // The in-process path: every model request rechecks the permit's stamp.
    for _ in 0..2 {
        let revoked = refusal(store.revalidate_model_request_dispatch(&carried));
        assert!(
            revoked.starts_with(&format!(
                "{LAUNCH_DISPATCH_AUTHORITY_REVOKED}: {MANAGER_LAUNCH_EFFORT_ABOVE_CEILING}"
            )),
            "{revoked}"
        );
    }
    let missing = refusal(
        store.revalidate_model_request_dispatch(&AdmissionPermit::for_invocation_test(seat_launch)),
    );
    assert!(
        missing.starts_with(&format!(
            "{LAUNCH_DISPATCH_AUTHORITY_REVOKED}: {DISPATCH_STAMP_MISSING}"
        )),
        "{missing}"
    );
    store
        .revalidate_model_request_dispatch(&AdmissionPermit::for_invocation_test(fixture.plain))
        .unwrap();
    store
        .revalidate_model_request_dispatch(&AdmissionPermit::for_route_dispatch_test())
        .unwrap();

    for invocation in fixture.governed {
        let refused = refusal(
            store
                .check_dispatch_authority(invocation, &fixture.high, None)
                .map(|_| ()),
        );
        assert!(
            refused.starts_with(&format!(
                "{LAUNCH_DISPATCH_AUTHORITY_REFUSED}: {MANAGER_LAUNCH_EFFORT_ABOVE_CEILING}"
            )),
            "{refused}"
        );
        let at_low = store
            .check_dispatch_authority(invocation, &fixture.low, None)
            .unwrap();
        store.revalidate_dispatch_authority(&at_low).unwrap();
    }
    store
        .check_dispatch_authority(fixture.plain, &fixture.high, None)
        .unwrap();
    let missing = refusal(
        store
            .check_dispatch_authority(Uuid::new_v4(), &fixture.low, None)
            .map(|_| ()),
    );
    assert!(
        missing.starts_with(&format!(
            "{LAUNCH_DISPATCH_AUTHORITY_REFUSED}: dispatch_invocation_missing"
        )),
        "{missing}"
    );
}

/// #4920, #4892: an in-process provider's first model request goes through
/// Model Control's `admit`, which rechecks the dispatch its launch permit
/// carries. A tightening after the post-spawn recheck and before that first
/// request refuses it: no request is admitted (so none is sent), and the
/// launch invocation settles as `launch_dispatch_authority_revoked`. A
/// governed launch whose permit carries no checked dispatch fails closed
/// the same way.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[tokio::test]
async fn an_in_process_first_request_rechecks_its_launch_dispatch_4920() {
    use crate::bus::EventBus;
    use crate::model_control::AdmissionPermit;
    use crate::model_control::call_control::{
        ModelCallControl, ModelCallKind, ModelCallSettlementWorker, StoreBackedModelCallControl,
    };
    use crate::model_control::registry::RuntimeExecutionRoute;
    use rsi_common::harness_manager_v2::LAUNCH_DISPATCH_AUTHORITY_REVOKED;
    use rsi_common::model_control::{InvocationOwner, ModelInvocationPurpose as Purpose};
    use std::sync::Arc;
    let fixture = DispatchFixture::new();
    let admitted =
        |store: &Store| match relaunch(store, &fixture.seat, Purpose::SessionLaunchFresh, None) {
            crate::store::StoreAdmissionOutcome::Admitted(invocation) => invocation,
            other => panic!("the seat's launch is admitted, got {other:?}"),
        };
    let (checked, unchecked) = (admitted(&fixture.store), admitted(&fixture.store));
    let stamp = fixture
        .store
        .check_dispatch_authority(checked, &fixture.high, None)
        .unwrap();
    let mut tight = edit_of(&fixture.root, "model-only-low");
    tight.policy.max_effort = Some("low".into());
    let seat = fixture.seat.id;
    let store = Arc::new(rsid_core::store_lock::Mutex::new(fixture.store));
    let event_bus = Arc::new(EventBus::new(8));
    let worker =
        ModelCallSettlementWorker::new(Arc::clone(&store), Arc::clone(&event_bus)).unwrap();
    let control = |permit: AdmissionPermit| {
        StoreBackedModelCallControl::new(
            Arc::clone(&store),
            Arc::clone(&event_bus),
            worker.handle().unwrap(),
            InvocationOwner {
                session_id: Some(seat),
                ..Default::default()
            },
            "Local",
            Some(fixture.high.model.clone()),
            "openai_compatible_api",
            fixture.high.effort.clone(),
            "session_openai_compatible",
            permit,
            Purpose::SessionOpenAiCompatibleTurn,
            None,
            RuntimeExecutionRoute::LocalOpenAiCompatibleHttp,
        )
    };
    let carried = AdmissionPermit::for_invocation_test(checked);
    carried.record_dispatch(stamp, None);
    let checked_control = control(carried);
    let unchecked_control = control(AdmissionPermit::for_invocation_test(unchecked));
    create(&*store.lock().await, &tight).unwrap();

    for (control, invocation) in [(&checked_control, checked), (&unchecked_control, unchecked)] {
        let refused = control
            .admit(ModelCallKind::Primary, "turn:0", "request", None)
            .await
            .err()
            .expect("the first request is refused before it is admitted")
            .to_string();
        assert!(
            refused.contains(LAUNCH_DISPATCH_AUTHORITY_REVOKED),
            "{refused}"
        );
        let (status, class): (String, Option<String>) = store
            .lock()
            .await
            .conn
            .query_row(
                "SELECT status, error_class FROM model_invocations WHERE id = ?1",
                [invocation.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "failed");
        assert_eq!(class.as_deref(), Some(LAUNCH_DISPATCH_AUTHORITY_REVOKED));
    }
    drop((checked_control, unchecked_control));
    worker.shutdown().await.unwrap();
}

/// #4830: an appointment's replay keeps the caller's explicit effort as its
/// identity. An appointment requested at explicit high and dispatched at
/// high stores the digest of high; a retry under the same key at explicit
/// low is a different request and conflicts, whether the appointment
/// completed or is unfinished, instead of having its low replaced by the
/// seat's stored high. An omitted effort matches the stored request only
/// while the live pin is the tuple the seat runs.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn an_appointment_replay_never_trades_a_changed_explicit_effort_for_the_seats_4830() {
    let store = Store::open_in_memory().unwrap();
    for key in ["claude_billing_mode", "codex_billing_mode"] {
        store.set_daemon_setting(key, "metered_api").unwrap();
    }
    let projects: Vec<Uuid> = (0..2).map(|n| project(&store, &format!("P{n}"))).collect();
    let seat = session(&store, None);
    // A model with no compiled default: the pin moves with the ceiling.
    let model_only = ManagerLaunchChoiceV2 {
        provider: SessionProvider::Codex,
        model: "gpt-9-sol-4830".into(),
        effort: None,
    };
    let ceiling = |effort: &str| {
        store
            .set_daemon_setting(
                crate::store::model_control::KEY_ORCHESTRATION_MAX_CHILD_EFFORT,
                effort,
            )
            .unwrap();
    };
    ceiling("high");
    let mut request = root("root", seat, &projects, &format!("op-4830-{seat}"));
    request.policy = tier_policy(0);
    request.allowed_launches = vec![launch(), model_only.clone()];
    create(&store, &request).unwrap();
    let at = |project_id: Uuid, key: &str, effort: Option<&str>| {
        let mut request = appoint_request(AppointChildTargetV1::Project { project_id }, key);
        request.launch = ManagerLaunchChoiceV2 {
            effort: effort.map(Into::into),
            ..model_only.clone()
        };
        request
    };

    // Completed at explicit high.
    let completed = at(projects[0], "completed", Some("high"));
    let first = store.begin_child_appointment(seat, &completed).unwrap();
    launched_at(
        &store,
        first.session_id,
        projects[0],
        first.launch.as_ref().unwrap(),
    );
    store
        .finish_project_appointment(seat, &completed, &first)
        .unwrap();
    // Unfinished, its seat dispatched at explicit high.
    let dispatched = at(projects[1], "dispatched", Some("high"));
    let second = store.begin_child_appointment(seat, &dispatched).unwrap();
    launched_at(
        &store,
        second.session_id,
        projects[1],
        second.launch.as_ref().unwrap(),
    );

    // The same request replays, completed or not.
    assert_eq!(
        store.begin_child_appointment(seat, &completed).unwrap().id,
        first.id
    );
    assert_eq!(
        store.begin_child_appointment(seat, &dispatched).unwrap().id,
        second.id
    );
    // A changed explicit effort under the same key conflicts.
    for changed in [
        at(projects[0], "completed", Some("low")),
        at(projects[1], "dispatched", Some("low")),
    ] {
        assert_eq!(
            refusal(store.begin_child_appointment(seat, &changed)),
            PORTFOLIO_IDEMPOTENCY_CONFLICT
        );
    }
    // An omitted effort whose live pin differs from the seat's conflicts.
    ceiling("low");
    for omitted in [
        at(projects[0], "completed", None),
        at(projects[1], "dispatched", None),
    ] {
        assert_eq!(
            refusal(store.begin_child_appointment(seat, &omitted)),
            PORTFOLIO_IDEMPOTENCY_CONFLICT
        );
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn bedrock_aliases_obey_ancestor_provider_capacity_5913() {
    use rsi_common::harness_manager_v2::ManagerProviderLimitV2;
    let store = Store::open_in_memory().unwrap();
    let project = project(&store, "Bedrock ancestor capacity");
    let exact = ManagerLaunchChoiceV2 {
        provider: SessionProvider::Bedrock,
        model: "us.anthropic.claude-opus-5-5".into(),
        effort: Some("xhigh".into()),
    };
    let native = ManagerLaunchChoiceV2 {
        provider: SessionProvider::Harness,
        model: "claude-opus-5-5".into(),
        effort: Some("xhigh".into()),
    };
    let top_seat = session(&store, None);
    let mut top = root("top-bedrock", top_seat, &[project], "top-bedrock");
    top.allowed_launches = vec![exact.clone(), native.clone()];
    top.policy = tier_policy(0);
    top.policy.provider_limits = vec![ManagerProviderLimitV2 {
        provider: SessionProvider::Bedrock,
        max_active: 2,
    }];
    top.policy.provider_limits.push(ManagerProviderLimitV2 {
        provider: SessionProvider::Harness,
        max_active: 2,
    });
    let top = create(&store, &top).unwrap();
    let low_seat = session(&store, None);
    let mut low = root("low-bedrock", low_seat, &[project], "low-bedrock");
    low.parent_node_id = Some(top.node_id);
    low.allowed_launches = vec![exact.clone(), native.clone()];
    low.policy = tier_policy(1);
    low.policy.provider_limits = vec![ManagerProviderLimitV2 {
        provider: SessionProvider::Bedrock,
        max_active: 1,
    }];
    low.policy.provider_limits.push(ManagerProviderLimitV2 {
        provider: SessionProvider::Harness,
        max_active: 1,
    });
    create(&store, &low).unwrap();
    let authority = node_authority(&store, low_seat, project);
    for (active_provider, frozen) in [
        (SessionProvider::Claude, true),
        (SessionProvider::Harness, true),
        (SessionProvider::Claude, false),
        (SessionProvider::Harness, false),
    ] {
        // Only the ancestor's ledger owns this worker; the child's own cap is empty.
        let workers = [
            node_worker(&store, project, Some(top_seat), 0.0),
            node_worker(&store, project, Some(top_seat), 0.0),
        ];
        for worker in workers {
            store
                .conn
                .execute(
                    "UPDATE sessions SET provider=?2,model=?3,effort='xhigh' WHERE id=?1",
                    params![
                        worker.to_string(),
                        format!("{active_provider:?}"),
                        exact.model
                    ],
                )
                .unwrap();
            if frozen {
                store
                    .freeze_session_resource_provider(
                        worker,
                        active_provider,
                        Some(&exact.model),
                        None,
                    )
                    .unwrap();
            }
            // An init report changes display metadata, not the ancestor's bill.
            store
                .conn
                .execute(
                    "UPDATE sessions SET model='claude-opus-5-5' WHERE id=?1",
                    [worker.to_string()],
                )
                .unwrap();
        }
        for runtime in [
            SessionProvider::Claude,
            SessionProvider::Harness,
            SessionProvider::Bedrock,
        ] {
            let launch = ManagerLaunchChoiceV2 {
                provider: runtime,
                ..exact.clone()
            };
            assert_eq!(
                refusal(store.manager_action_resources(&authority, &launch, None)),
                "manager_v2_provider_capacity"
            );
        }
        for worker in workers {
            store
                .update_session_status(worker, SessionStatus::Completed)
                .unwrap();
        }
    }
    store
        .manager_action_resources(
            &authority,
            &ManagerLaunchChoiceV2 {
                provider: SessionProvider::Harness,
                ..exact.clone()
            },
            None,
        )
        .unwrap();
    for _ in 0..2 {
        let worker = node_worker(&store, project, Some(top_seat), 0.0);
        store
            .conn
            .execute(
                "UPDATE sessions SET provider='Harness',model=?2 WHERE id=?1",
                params![worker.to_string(), exact.model],
            )
            .unwrap();
        store
            .freeze_session_resource_provider(
                worker,
                SessionProvider::Harness,
                Some(&exact.model),
                Some("https://endpoint.example.test"),
            )
            .unwrap();
    }
    assert_eq!(
        refusal(store.manager_action_resources(&authority, &native, None)),
        "manager_v2_provider_capacity"
    );
    // The same custom workers leave the ancestor's Bedrock allowance available.
    store
        .manager_action_resources(&authority, &exact, None)
        .unwrap();
}

/// #6543: with a portfolio node covering the project, the project manager's
/// own policy is charged (the node's origins are foreign to it), and the
/// session gate still charges the cohort it already read; only the node's
/// own coverage check reads a cohort, its own ledger's.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn the_charged_session_gate_reads_the_project_cohort_once_6543() {
    let store = Store::open_in_memory().unwrap();
    let (config, lead) = crate::store::manager_coordinator::tests::fixture(
        &store,
        ManagerPolicyV2 {
            max_active_sessions: 4,
            ..Default::default()
        },
    );
    node_with(&store, "top", &[config.project_id], None, 0, |p| {
        p.max_active_sessions = 4;
    });
    assert_eq!(
        store
            .portfolio_chain_heads(config.project_id)
            .unwrap()
            .len(),
        1
    );
    let before = store.manager_intent_idle.borrow().cohort_reads;
    store
        .manager_v2_resource_gate_for_session(lead.id, lead.provider)
        .unwrap();
    assert_eq!(store.manager_intent_idle.borrow().cohort_reads - before, 2);
}

// #8824: refused at send when unwakeable; queued mail that fails reaches its sender.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn mail_to_an_unwakeable_seat_is_refused_and_a_failed_one_tells_its_sender_8824() {
    use crate::store::manager_tier_routing::TierMailSettlement;
    use rsi_common::manager_tier_routing::{AgentSendDownRequestV1, ManagerNodeRefV1};
    let store = Store::open_in_memory().unwrap();
    let project_id = project(&store, "P");
    let (node, seat) = operator_node(&store, "global", &[project_id], None, 0);
    let request = appoint_request(AppointChildTargetV1::Project { project_id }, "pm");
    let appointment = store.begin_child_appointment(seat, &request).unwrap();
    let pm = launched_at(&store, appointment.session_id, project_id, &request.launch);
    store
        .finish_project_appointment(seat, &request, &appointment)
        .unwrap();
    let target = ManagerNodeRefV1::Project { project_id };
    let send = |key: &str| {
        store.tier_send_down(
            seat,
            &AgentSendDownRequestV1 {
                target,
                message: format!("Operator work {key}."),
                idempotency_key: key.into(),
            },
        )
    };
    let queued = send("before").unwrap().message_id;
    store.claim_tier_message(queued).unwrap();

    let mut narrowed = edit_of(&node, "codex-only");
    narrowed.allowed_launches = vec![ManagerLaunchChoiceV2 {
        provider: SessionProvider::Codex,
        model: "gpt-6-astra".into(),
        effort: Some("high".into()),
    }];
    create(&store, &narrowed).unwrap();

    let refused = code(send("after").unwrap_err());
    assert!(
        refused.starts_with("target_unwakeable:global_launch_not_allowed"),
        "{refused}"
    );

    let reason = GLOBAL_LAUNCH_NOT_ALLOWED;
    assert_eq!(
        store
            .settle_tier_messages(&[queued], TierMailSettlement::Failed, Some(reason))
            .unwrap(),
        1
    );
    let shown = store.undelivered_tier_mail_for_session(seat).unwrap();
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].message_id, queued);
    assert_eq!(shown[0].role, "sender");
    assert_eq!(shown[0].target_ref, target.as_ref_text());
    assert_eq!(shown[0].settle_reason, reason);
    assert!(shown[0].needs_attention);

    let notice = |id: Uuid| -> (Uuid, String, String) {
        let (notice, to, body): (String, String, String) = store
            .conn
            .query_row(
                "SELECT id,target_session_id,body FROM manager_tier_messages
                 WHERE source_session_id IS NULL AND idempotency_key=?1",
                [format!("delivery_failed:{id}")],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        (Uuid::parse_str(&notice).unwrap(), to, body)
    };
    let (notice_id, to, body) = notice(queued);
    assert_eq!(to, seat.to_string());
    assert!(body.starts_with("needs_attention:"), "{body}");
    assert!(body.contains(&queued.to_string()), "{body}");
    assert!(body.contains(&target.as_ref_text()), "{body}");
    assert!(body.contains(reason), "{body}");
    assert!(store.global_message_deliverable(notice_id).unwrap());
    assert!(
        store
            .get_scheduled_job(&notice_id)
            .unwrap()
            .unwrap()
            .enabled
    );

    let count = || store.tier_undelivered_to_node(target).unwrap();
    assert_eq!(count(), 1);

    store
        .update_session_status(pm.id, SessionStatus::Running)
        .unwrap();
    let live = send("running").unwrap().message_id;
    store.claim_tier_message(live).unwrap();
    store
        .settle_tier_messages(&[live], TierMailSettlement::Delivered, None)
        .unwrap();
    assert_eq!(count(), 0);
}

// #8824: the send check judges the queued switch the next wake applies, and admission agrees.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn the_send_check_and_the_wake_agree_on_a_queued_model_switch_8824() {
    use crate::store::StoreAdmissionOutcome;
    use rsi_common::manager_tier_routing::{AgentSendDownRequestV1, ManagerNodeRefV1};
    use rsi_common::model_control::ModelInvocationPurpose as Purpose;
    let mut store = Store::open_in_memory().unwrap();
    let project_id = project(&store, "P");
    let (_, seat) = operator_node(&store, "global", &[project_id], None, 0);
    let request = appoint_request(AppointChildTargetV1::Project { project_id }, "pm");
    let appointment = store.begin_child_appointment(seat, &request).unwrap();
    let pm = launched_at(&store, appointment.session_id, project_id, &request.launch);
    store
        .finish_project_appointment(seat, &request, &appointment)
        .unwrap();
    let invocation = Uuid::new_v4();
    store
        .set_session_model_invocation(pm.id, Some(invocation))
        .unwrap();
    let send = |store: &Store, key: &str| {
        store.tier_send_down(
            seat,
            &AgentSendDownRequestV1 {
                target: ManagerNodeRefV1::Project { project_id },
                message: format!("Operator work {key}."),
                idempotency_key: key.into(),
            },
        )
    };
    let wake = |store: &mut Store| {
        crate::store::session_model_updates::SessionModelUpdates { conn: &store.conn }
            .apply_pending_session_model_update(pm.id, invocation, 1)
            .unwrap()
            .unwrap();
        let seat_row = store.get_session(pm.id).unwrap().unwrap();
        relaunch(store, &seat_row, Purpose::SessionContinueResume, None)
    };

    crate::store::session_model_updates::SessionModelUpdates { conn: &store.conn }
        .queue_session_model_update(
            pm.id,
            invocation,
            "claude-sonnet-4-6",
            Some("high"),
            "refused",
        )
        .unwrap();
    let refused = code(send(&store, "refused").unwrap_err());
    assert!(
        refused.starts_with("target_unwakeable:global_launch_not_allowed;"),
        "{refused}"
    );
    assert_denied(wake(&mut store), GLOBAL_LAUNCH_NOT_ALLOWED);

    crate::store::session_model_updates::SessionModelUpdates { conn: &store.conn }
        .queue_session_model_update(
            pm.id,
            invocation,
            &request.launch.model,
            request.launch.effort.as_deref(),
            "allowed",
        )
        .unwrap();
    assert_eq!(
        send(&store, "allowed").unwrap().target_session_id,
        Some(pm.id)
    );
    let admitted = wake(&mut store);
    assert!(
        matches!(admitted, StoreAdmissionOutcome::Admitted(_)),
        "{admitted:?}"
    );
}

// #8824: upward, the refusal and the failure notice carry the gate's code and the fix only.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn upward_mail_to_an_unwakeable_ancestor_names_only_the_cause_8824() {
    use crate::store::manager_tier_routing::TierMailSettlement;
    use rsi_common::manager_tier_routing::AgentReportUpRequestV1;
    let store = Store::open_in_memory().unwrap();
    let (project_id, other) = (project(&store, "P"), project(&store, "Q"));
    let (root, root_seat) = operator_node(&store, "global", &[project_id, other], None, 0);
    let area = appoint_request(child_target("area", &[project_id], 1), "area");
    let appointment = store.begin_child_appointment(root_seat, &area).unwrap();
    let area_seat = launched_at(
        &store,
        appointment.session_id,
        appointment.launch_project_id,
        &area.launch,
    )
    .id;
    store
        .update_session_status(area_seat, SessionStatus::Running)
        .unwrap();
    store
        .finish_portfolio_appointment(root_seat, &area, &appointment)
        .unwrap();
    let request = appoint_request(AppointChildTargetV1::Project { project_id }, "pm");
    let (appointment, _) = appoint(&store, area_seat, &request).unwrap();
    let pm = appointment.session_id;
    store
        .update_session_status(area_seat, SessionStatus::Completed)
        .unwrap();
    let report = |key: &str| {
        store.tier_report_up(
            pm,
            &AgentReportUpRequestV1 {
                message: format!("Slice {key} is blocked.\nOperator: none"),
                idempotency_key: key.into(),
            },
        )
    };
    let queued = report("before").unwrap();
    store.claim_tier_message(queued.message_id).unwrap();

    let root = store.get_portfolio_node(root.node_id).unwrap().unwrap();
    let mut tight = edit_of(&root, "model-only-low");
    tight.allowed_launches = vec![launch().model_only()];
    tight.policy.max_effort = Some("low".into());
    create(&store, &tight).unwrap();

    assert_eq!(
        code(report("after").unwrap_err()),
        "target_unwakeable:manager_v2_launch_effort_above_ceiling; the idle seat above you cannot be woken: wait for the operator or a higher tier to re-seat or re-grant it, then send again"
    );

    let raw = "Invalid parameter: manager_v2_launch_effort_above_ceiling: Claude claude-opus-5-5 at effort high is above the ceiling low";
    store
        .settle_tier_messages(&[queued.message_id], TierMailSettlement::Failed, Some(raw))
        .unwrap();
    let body: String = store
        .conn
        .query_row(
            "SELECT body FROM manager_tier_messages WHERE idempotency_key=?1",
            [format!("delivery_failed:{}", queued.message_id)],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        body,
        format!(
            "needs_attention: your message {} to {} was not delivered and is never replayed. Reason: manager_v2_launch_effort_above_ceiling\nFor a refused launch, wait for the operator or a higher tier to re-seat or re-grant the target, then send it again under a new idempotency_key.",
            queued.message_id, queued.target_ref
        )
    );

    let sender = store.manager_inbox(pm, &Default::default()).unwrap();
    let recipient = store.undelivered_tier_mail_for_session(area_seat).unwrap();
    let operator = store.list_operator_escalations(false).unwrap();
    for (rows, expected_reason) in [
        (
            sender.undelivered_tier_mail,
            "manager_v2_launch_effort_above_ceiling",
        ),
        (recipient, raw),
        (operator.undelivered, raw),
    ] {
        let row = rows
            .iter()
            .find(|row| row.message_id == queued.message_id)
            .expect("the reader sees the failed upward report");
        assert_eq!(row.settle_reason, expected_reason);
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn project_policy_intersects_bounds_and_keeps_inherited_effort_9106() {
    use rsi_common::manager_daemon_settings::ManagerDaemonSettingBoundV2 as Bound;
    let bound = |key: &str, min, max| Bound {
        key: key.into(),
        min,
        max,
    };
    let saved = ManagerPolicyV2 {
        max_effort: None,
        daemon_setting_bounds: vec![
            bound("rolling_queue_batch_size", 2, 8),
            bound("sandbox_max_source_roots", 1, 5),
        ],
        ..tier_policy(3)
    };
    let mut handed = ManagerPolicyV2 {
        max_effort: Some("xhigh".into()),
        daemon_setting_bounds: vec![
            bound("rolling_queue_batch_size", 4, 6),
            bound("sandbox_max_source_roots", 10, 20),
        ],
        ..tier_policy(3)
    };
    super::delegation::preserve_project_policy(&mut handed, &saved, &[], Some("high")).unwrap();
    assert_eq!(handed.max_effort.as_deref(), Some("high"));
    assert!(
        handed
            .daemon_setting_bounds
            .contains(&bound("rolling_queue_batch_size", 4, 6))
    );
    assert!(
        handed
            .daemon_setting_bounds
            .contains(&bound("sandbox_max_source_roots", 1, 5))
    );
    let mut disabled = saved.clone();
    disabled.daemon_setting_bounds = vec![Bound::disabled("rolling_queue_batch_size")];
    let mut template = saved.clone();
    super::delegation::preserve_project_policy(&mut template, &disabled, &[], Some("high"))
        .unwrap();
    assert!(
        template
            .daemon_setting_bounds
            .contains(&Bound::disabled("rolling_queue_batch_size"))
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn reappointment_preserves_silent_bounds_and_kill_switch_9106() {
    use rsi_common::manager_daemon_settings::{
        ManagerDaemonSettingBoundV2 as Bound, check_daemon_setting_proposal,
    };
    let bound = |key: &str, min, max| Bound {
        key: key.into(),
        min,
        max,
    };
    let key = "issue_worker_auto_enqueue_enabled";
    let saved = ManagerPolicyV2 {
        daemon_setting_bounds: vec![bound(key, 0, 1), bound("sandbox_max_source_roots", 1, 5)],
        ..tier_policy(3)
    };
    let mut silent = tier_policy(3);
    super::delegation::preserve_project_policy(&mut silent, &saved, &[], Some("high")).unwrap();
    assert_eq!(
        check_daemon_setting_proposal(&silent.daemon_setting_bounds, key, 0),
        Ok(())
    );
    assert_eq!(
        check_daemon_setting_proposal(&silent.daemon_setting_bounds, key, 1),
        Ok(())
    );
    assert!(
        silent
            .daemon_setting_bounds
            .contains(&bound("sandbox_max_source_roots", 1, 5))
    );
    let mut template = saved.clone();
    super::delegation::preserve_project_policy(&mut template, &tier_policy(3), &[], Some("high"))
        .unwrap();
    assert_eq!(
        check_daemon_setting_proposal(&template.daemon_setting_bounds, key, 0),
        Ok(())
    );
    assert!(check_daemon_setting_proposal(&template.daemon_setting_bounds, key, 1).is_err());
    assert!(
        check_daemon_setting_proposal(
            &template.daemon_setting_bounds,
            "sandbox_max_source_roots",
            2
        )
        .is_err()
    );
    let mut low = ManagerPolicyV2 {
        max_effort: Some("low".into()),
        ..tier_policy(3)
    };
    super::delegation::preserve_project_policy(&mut low, &tier_policy(3), &[], Some("high"))
        .unwrap();
    assert_eq!(low.max_effort.as_deref(), Some("low"));
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn disjoint_child_policy_cannot_admit_saved_launch_9106() {
    use rsi_common::harness_manager_v2::ConfigureHarnessManagerPolicyRequestV2;
    let store = Store::open_in_memory().unwrap();
    let project_id = project(&store, "disjoint-child");
    let seat = session(&store, None);
    let old = ManagerLaunchChoiceV2 {
        model: "claude-sonnet-5-5".into(),
        ..launch()
    };
    let mut node = root("global", seat, &[project_id], "disjoint-child-node");
    node.policy = tier_policy(0);
    node.allowed_launches.push(old.clone());
    node.child_policy = Some(ManagerPolicyV2 {
        allowed_launches: vec![launch()],
        ..tier_policy(3)
    });
    create(&store, &node).unwrap();
    let scope = store
        .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
            project_id,
            session_id: session(&store, Some(project_id)),
            epic_ids: None,
            group_ids: vec![],
            expected_row_version: 0,
        })
        .unwrap();
    store
        .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
            project_id,
            expected_scope_version: scope.row_version,
            expected_policy_version: 0,
            idempotency_key: "disjoint-child-policy".into(),
            policy: ManagerPolicyV2 {
                allowed_launches: vec![old],
                ..tier_policy(3)
            },
        })
        .unwrap();
    let request = appoint_request(
        AppointChildTargetV1::Project { project_id },
        "disjoint-child-appointment",
    );
    assert_eq!(
        refusal(store.begin_child_appointment(seat, &request)),
        "manager_project_policy_launches_disjoint"
    );
}

/// #8738: a fresh agent-child relaunch meets the live launch grant at admission and dispatch.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_fresh_agent_child_relaunch_meets_the_live_launch_grant_8738() {
    use crate::store::StoreAdmissionOutcome;
    use crate::store::manager_resources::tests::complete;
    use rsi_common::harness_manager_v2::{
        LAUNCH_DISPATCH_AUTHORITY_REFUSED, MANAGER_LAUNCH_EFFORT_ABOVE_CEILING,
    };
    use rsi_common::model_control::{
        AGENT_CHILD_RELAUNCH_TRIGGER, ModelInvocationPurpose as Purpose,
    };
    let fixture = DispatchFixture::new();
    let store = &fixture.store;
    let fresh = |effort: &str, trigger: &str| {
        let mut request =
            crate::store::manager_resources::tests::admission_request(&fixture.worker);
        request.purpose = Purpose::SessionLaunchFresh;
        request.trigger = trigger.into();
        request.provider = Some(format!("{:?}", fixture.worker.provider));
        request.backend.clone_from(&request.provider);
        request.model.clone_from(&fixture.worker.model);
        request.effort = Some(effort.into());
        store
            .admit_model_invocation(
                Uuid::new_v4(),
                *crate::model_control::registry::entry(request.purpose),
                rsi_common::model_control::ModelTier::Standard,
                &request,
            )
            .unwrap()
    };
    let StoreAdmissionOutcome::Admitted(before) = fresh("high", AGENT_CHILD_RELAUNCH_TRIGGER)
    else {
        panic!("a relaunch within the live ceiling is admitted");
    };
    complete(store, before, 0.0);
    store
        .check_dispatch_authority(before, &fixture.high, None)
        .unwrap();

    fixture.tighten();
    match fresh("high", AGENT_CHILD_RELAUNCH_TRIGGER) {
        StoreAdmissionOutcome::Denied { reason, .. } => {
            assert!(
                reason.contains(MANAGER_LAUNCH_EFFORT_ABOVE_CEILING),
                "{reason}"
            );
        }
        other => panic!("a relaunch above the live ceiling must be refused, got {other:?}"),
    }
    let StoreAdmissionOutcome::Admitted(lowered) = fresh("low", AGENT_CHILD_RELAUNCH_TRIGGER)
    else {
        panic!("a relaunch at an effort the grant covers is admitted");
    };
    complete(store, lowered, 0.0);
    store
        .check_dispatch_authority(lowered, &fixture.low, None)
        .unwrap();
    let refused = refusal(
        store
            .check_dispatch_authority(before, &fixture.high, None)
            .map(|_| ()),
    );
    assert!(
        refused.starts_with(&format!(
            "{LAUNCH_DISPATCH_AUTHORITY_REFUSED}: {MANAGER_LAUNCH_EFFORT_ABOVE_CEILING}"
        )),
        "{refused}"
    );
    assert!(matches!(
        fresh("high", "manager resource regression"),
        StoreAdmissionOutcome::Admitted(_)
    ));
}
