use super::*;
use rsi_common::global_manager::{ConfigureGlobalManagerRequestV1, GlobalManagerGrantV1};
use rsi_common::harness_manager_v2::{
    ManagerCapabilityV2, ManagerLaunchChoiceV2, ManagerOperatingModeV2, ManagerPolicyV2,
};
use rsi_common::portfolio_delegation::{AgentManagerAppointChildRequestV1, AppointChildTargetV1};
use rsi_common::portfolio_nodes::{ConfigurePortfolioNodeRequestV1, PortfolioNodeV1};
use rsi_common::types::{Project, SessionKind, SessionProvider, SessionStatus};
use rsid_store::store::portfolio_nodes::PortfolioGrantor;
use rsid_store::test_support::test_session;
use std::path::PathBuf;

fn project(store: &Store, name: &str) -> Uuid {
    let id = Uuid::new_v4();
    let now = chrono::Utc::now();
    store
        .insert_project(&Project {
            id,
            name: format!("{name} {id}"),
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

fn session(store: &Store) -> Uuid {
    let id = Uuid::new_v4();
    let row = test_session(id, PathBuf::from("/tmp/portfolio"));
    store.insert_session(&row).unwrap();
    id
}

fn launch() -> ManagerLaunchChoiceV2 {
    ManagerLaunchChoiceV2 {
        provider: SessionProvider::Claude,
        model: "claude-opus-5-5".into(),
        effort: Some("high".into()),
    }
}

fn root(label: &str, seat: Uuid, projects: &[Uuid], key: &str) -> ConfigurePortfolioNodeRequestV1 {
    ConfigurePortfolioNodeRequestV1 {
        node_id: None,
        parent_node_id: None,
        adopt_node_ids: Vec::new(),
        expected_parent_grant_version: None,
        tier_label: label.into(),
        seat_session_id: seat,
        project_ids: projects.to_vec(),
        allowed_launches: vec![launch()],
        policy: ManagerPolicyV2::default(),
        child_policy: None,
        max_direct_reports: 5,
        expected_node_grant_version: 0,
        expected_authority_epoch: 0,
        idempotency_key: key.into(),
    }
}

fn create(store: &Store, request: &ConfigurePortfolioNodeRequestV1) -> PortfolioNodeV1 {
    store
        .configure_portfolio_node(request, PortfolioGrantor::Operator, "operator:test")
        .unwrap()
}

fn edit_of(node: &PortfolioNodeV1, key: &str) -> ConfigurePortfolioNodeRequestV1 {
    ConfigurePortfolioNodeRequestV1 {
        node_id: Some(node.node_id),
        parent_node_id: node.parent_node_id,
        adopt_node_ids: Vec::new(),
        expected_parent_grant_version: None,
        tier_label: node.tier_label.clone(),
        seat_session_id: node.grant.seat_session_id,
        project_ids: node.grant.project_ids.clone(),
        allowed_launches: node.grant.allowed_launches.clone(),
        policy: node.grant.project_policy.clone(),
        child_policy: node.child_policy.clone(),
        max_direct_reports: node.max_direct_reports,
        expected_node_grant_version: node.grant.grant_version,
        expected_authority_epoch: node.authority_epoch,
        idempotency_key: key.into(),
    }
}

fn configure_global(
    store: &Store,
    seat: Uuid,
    projects: &[Uuid],
    expected: i64,
    key: &str,
) -> GlobalManagerGrantV1 {
    store
        .configure_global_manager(
            &ConfigureGlobalManagerRequestV1 {
                session_id: seat,
                project_ids: projects.to_vec(),
                allowed_launches: vec![launch()],
                project_policy: ManagerPolicyV2::default(),
                expected_grant_version: expected,
                idempotency_key: key.into(),
            },
            "operator:test",
        )
        .unwrap()
}

#[test]
fn portfolio_nodes_show_as_portfolio_rows_with_label_and_depth() {
    let store = Store::open_in_memory().unwrap();
    let (a, b, c) = (
        project(&store, "A"),
        project(&store, "B"),
        project(&store, "C"),
    );
    let (seat, pinnacle_seat, second_seat) = (session(&store), session(&store), session(&store));
    let first = configure_global(&store, seat, &[a], 0, "g1");
    create(&store, &root("pinnacle", pinnacle_seat, &[b], "p"));
    configure_global(&store, seat, &[a, c], first.grant_version, "g2");
    let d = project(&store, "D");
    create(&store, &root("global", second_seat, &[d], "g-second"));

    let snapshot = store.manager_tree_snapshot().unwrap();
    let portfolio: Vec<_> = snapshot
        .rows
        .iter()
        .filter(|row| row.kind == ManagerTreeKindV1::Portfolio)
        .collect();
    assert_eq!(portfolio.len(), 3);
    assert!(portfolio.iter().all(|row| row.depth == 0));
    let pinnacle = portfolio
        .iter()
        .find(|row| row.tier_label.as_deref() == Some("pinnacle"))
        .expect("pinnacle row");
    assert_eq!(pinnacle.focus_session_id, Some(pinnacle_seat));
    let b_row = snapshot
        .rows
        .iter()
        .find(|row| row.project_id == Some(b) && row.kind == ManagerTreeKindV1::Project)
        .expect("project B row");
    assert_eq!(b_row.parent_key.as_deref(), Some(pinnacle.key.as_str()));
    assert_eq!(b_row.depth, 1);
    assert_eq!(snapshot.global_grant_version, None, "ambiguous shim");
}

#[test]
fn a_pm_row_shows_the_launches_the_node_grant_allows_now() {
    let store = Store::open_in_memory().unwrap();
    store
        .set_daemon_setting("claude_billing_mode", "metered_api")
        .unwrap();
    store
        .set_daemon_setting("codex_billing_mode", "metered_api")
        .unwrap();
    let a = project(&store, "A");
    let seat = session(&store);
    let mut request = root("global", seat, &[a], "op-global");
    request.policy = ManagerPolicyV2 {
        mode: ManagerOperatingModeV2::Execute,
        capabilities: vec![
            ManagerCapabilityV2::IssueCoordinate,
            ManagerCapabilityV2::SessionCreate,
            ManagerCapabilityV2::SessionControl,
        ],
        max_created_containers: 60,
        max_created_sessions: 1000,
        max_active_sessions: 96,
        ..ManagerPolicyV2::default()
    };
    let node = create(&store, &request);
    let appoint = AgentManagerAppointChildRequestV1 {
        target: AppointChildTargetV1::Project { project_id: a },
        launch: launch(),
        query: "You manage your coverage. Call AgentGetAuthorityCatalog {} first.".into(),
        idempotency_key: "pm-a".into(),
        sandbox: Some(false),
        handoff: None,
    };
    let appointment = store.begin_child_appointment(seat, &appoint).unwrap();
    let mut row = test_session(appointment.session_id, PathBuf::from("/tmp/portfolio"));
    row.project_id = Some(a);
    row.session_kind = SessionKind::Standard;
    row.status = SessionStatus::Running;
    row.effort.clone_from(&launch().effort);
    store.insert_session(&row).unwrap();
    store
        .finish_project_appointment(seat, &appoint, &appointment)
        .unwrap();

    let pm_row_launches = || {
        store
            .manager_tree_snapshot()
            .unwrap()
            .rows
            .into_iter()
            .find(|row| row.project_id == Some(a) && row.kind == ManagerTreeKindV1::Project)
            .expect("project A row")
            .launches
    };
    let sonnet = ManagerLaunchChoiceV2 {
        provider: SessionProvider::Claude,
        model: "claude-sonnet-5-5".into(),
        effort: Some("high".into()),
    };
    assert_eq!(pm_row_launches(), vec![launch()]);

    let mut widen = edit_of(&node, "widen-launches");
    widen.allowed_launches = vec![launch(), sonnet.clone()];
    let widened = create(&store, &widen);
    assert_eq!(
        pm_row_launches(),
        vec![launch(), sonnet],
        "the tree row shows the live effective set"
    );

    let mut narrow = edit_of(&widened, "narrow-launches");
    narrow.allowed_launches = vec![launch()];
    create(&store, &narrow);
    assert_eq!(pm_row_launches(), vec![launch()]);
}
