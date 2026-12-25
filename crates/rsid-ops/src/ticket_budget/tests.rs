use super::*;
use rsi_common::harness_manager::{ConfigureHarnessManagerRequestV1, HarnessManagerConfigV1};
use rsi_common::harness_manager_v2::{
    ManagerActionStateV2, ManagerActionV2, ManagerLaunchChoiceV2,
};
use rsi_common::model_control::{InvocationOwner, ModelUsageConfidence};
use rsi_common::types::{IssueStatus, NewIssue, Project, SessionKind, SessionProvider};
use rsid_store::model_control::{
    AdmissionPermit,
    call_control::{ModelCallSettlementWorker, NoopModelCallControl, StoreBackedModelCallControl},
    registry::RuntimeExecutionRoute,
};
use rsid_store::store::manager_actions::ManagerIssueBindingV1;
use rusqlite::params;
use serde_json::json;

struct Fixture {
    store: Arc<Mutex<Store>>,
    config: HarnessManagerConfigV1,
    budget: TicketBudget,
    number: i64,
    worker: Uuid,
}

fn session(store: &Store, project: Uuid, parent: Option<Uuid>, prior: Option<Uuid>) -> Uuid {
    let mut session = rsid_store::test_support::make_test_session();
    session.id = Uuid::new_v4();
    session.project_id = Some(project);
    session.parent_id = parent;
    session.continued_from = prior;
    store.insert_session(&session).unwrap();
    session.id
}

fn journal(
    store: &Store,
    config: &HarnessManagerConfigV1,
    worker: Uuid,
    issue: Uuid,
    number: i64,
    budget: Option<&TicketBudget>,
) {
    // Real operation + context seed. Add the same typed binding that admission
    // journals, to BOTH provenance records (not an invented operation payload).
    let id = store
        .seed_manager_action_with_context_for_test(
            config,
            ManagerActionV2::CreateSession {
                required_mcp_connectors: None,
                parent_id: config.manager_session_id,
                kind: SessionKind::Task,
                query: "budget fixture".into(),
                sandbox_source: None,
                build_free: false,
                evidence_only: None,
                issue: None,
                launch: ManagerLaunchChoiceV2 {
                    provider: SessionProvider::Harness,
                    model: "claude-sonnet-5".into(),
                    effort: None,
                },
            },
            ManagerActionStateV2::Succeeded,
            Some(worker),
            config.manager_session_id,
        )
        .unwrap();
    let binding: ManagerIssueBindingV1 = serde_json::from_value(
        json!({"issue_id":issue,"display_number":number,"ticket_budget":budget}),
    )
    .unwrap();
    let mut op = store.manager_action_operation(id).unwrap().unwrap();
    op.context.issue_binding = Some(binding.clone());
    store
        .manager_v2_put_record(
            config,
            "lifecycle_context",
            &id.to_string(),
            None,
            1,
            &serde_json::to_value(op.context).unwrap(),
        )
        .unwrap();
    store.conn.execute("UPDATE harness_manager_v2_operations SET payload_json=json_set(payload_json,'$.issue_binding',json(?2)) WHERE id=?1",params![id.to_string(),serde_json::to_string(&binding).unwrap()]).unwrap();
}

fn fixture(limit: u64) -> Fixture {
    install();
    let store = Store::open_in_memory().unwrap();
    let project = Uuid::new_v4();
    let now = chrono::Utc::now();
    store
        .insert_project(&Project {
            id: project,
            name: "budget fixture".into(),
            path: None,
            description: None,
            color: Project::DEFAULT_COLOR.into(),
            context_files: None,
            created_at: now,
            updated_at: now,
        })
        .unwrap();
    let manager = session(&store, project, None, None);
    let config = store
        .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
            project_id: project,
            session_id: manager,
            epic_ids: None,
            group_ids: vec![],
            expected_row_version: 0,
        })
        .unwrap();
    let issue = store
        .create_issue(&NewIssue {
            project_id: project,
            title: "finite ticket".into(),
            body: String::new(),
            priority: Some(2),
            labels: vec![],
            created_by_session_id: None,
            assignee: None,
            idea_id: None,
            source_event_id: None,
            source_finding_ref: None,
        })
        .unwrap();
    let worker = session(&store, project, None, None);
    let budget = TicketBudget {
        issue_id: issue.id,
        limit_micro_usd: limit,
    };
    journal(
        &store,
        &config,
        worker,
        issue.id,
        issue.display_number,
        Some(&budget),
    );
    Fixture {
        store: Arc::new(Mutex::new(store)),
        config,
        budget,
        number: issue.display_number,
        worker,
    }
}

fn invocation(
    store: &Store,
    session: Uuid,
    purpose: &str,
    cost: Option<f64>,
    status: &str,
    ordinal: u32,
) -> Uuid {
    let id = Uuid::new_v4();
    store.conn.execute("INSERT INTO model_invocations(id,purpose,invocation_kind,foreground,paid_risk,admission_status,status,provider,model,trigger_source,session_id,estimated_cost_usd,created_at)
        VALUES(?1,?2,'session_lifecycle','foreground','paid_capable','admitted',?3,'Harness','claude-sonnet-5','budget_test',?4,?5,?6)",params![id.to_string(),purpose,status,session.to_string(),cost,format!("2026-10-30T00:00:{ordinal:02}.000000000Z")]).unwrap();
    id
}

async fn make_control(
    f: &Fixture,
    session: Uuid,
) -> (Arc<dyn ModelCallControl>, ModelCallSettlementWorker) {
    make_control_with_model(f, session, "claude-sonnet-5").await
}

async fn make_control_with_model(
    f: &Fixture,
    session: Uuid,
    model: &str,
) -> (Arc<dyn ModelCallControl>, ModelCallSettlementWorker) {
    make_control_with_endpoint(f, session, model, None).await
}

async fn make_control_with_endpoint(
    f: &Fixture,
    session: Uuid,
    model: &str,
    base_url: Option<&str>,
) -> (Arc<dyn ModelCallControl>, ModelCallSettlementWorker) {
    let pending = invocation(
        &*f.store.lock().await,
        session,
        "session.launch.fresh",
        None,
        "running",
        0,
    );
    f.store
        .lock()
        .await
        .conn
        .execute(
            "UPDATE model_invocations SET model=?2 WHERE id=?1",
            params![pending.to_string(), model],
        )
        .unwrap();
    let bus = Arc::new(rsid_store::bus::EventBus::new(32));
    let settlements =
        ModelCallSettlementWorker::new(Arc::clone(&f.store), Arc::clone(&bus)).unwrap();
    let inner: Arc<dyn ModelCallControl> = Arc::new(StoreBackedModelCallControl::new(
        Arc::clone(&f.store),
        bus,
        settlements.handle().unwrap(),
        InvocationOwner {
            session_id: Some(session),
            project_id: Some(f.config.project_id),
            ..Default::default()
        },
        "Harness",
        Some(model.into()),
        "anthropic",
        None,
        "budget_test",
        AdmissionPermit::for_invocation_test(pending),
        ModelInvocationPurpose::SessionHarnessTurn,
        Some(ModelInvocationPurpose::SessionHarnessCompaction),
        RuntimeExecutionRoute::SessionHarnessAnthropicHttp,
    ));
    let policy = rsi_common::harness_tool_policy::HarnessToolPolicy {
        web_access: Some(rsi_common::harness_tool_policy::WebAccessMode::Disabled),
        ..Default::default()
    };
    (
        guard_control(
            inner,
            Arc::clone(&f.store),
            Some(session),
            pending,
            (model, 1000, Some(1000), None, &policy, base_url),
        )
        .unwrap(),
        settlements,
    )
}

fn usage(cost: Option<f64>) -> ModelCallUsage {
    ModelCallUsage {
        estimated_cost_usd: cost,
        input_tokens: Some(100),
        output_tokens: Some(10),
        confidence: Some(ModelUsageConfidence::Measured),
        ..Default::default()
    }
}

#[tokio::test]
async fn exhausted_mid_session_stops_primary_compaction_and_retry_before_another_call() {
    let f = fixture(100_000);
    let (control, worker) = make_control(&f, f.worker).await;
    let call = control
        .admit(ModelCallKind::Primary, "first", "first", None)
        .await
        .unwrap();
    let (settlement, _) = call.into_parts();
    control
        .complete(settlement, usage(Some(0.10)))
        .await
        .unwrap();
    for kind in [ModelCallKind::Primary, ModelCallKind::Compaction] {
        let error = control
            .admit(kind, "next", "next", Some(Uuid::new_v4()))
            .await
            .err()
            .unwrap();
        assert!(matches!(error,DaemonError::PolicyDenied(ref code) if code==EXHAUSTED));
    }
    let store = f.store.lock().await;
    assert_eq!(
        store
            .get_session(f.worker)
            .unwrap()
            .unwrap()
            .stop_reason
            .as_deref(),
        Some(EXHAUSTED)
    );
    assert_eq!(
        store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM model_invocations WHERE session_id=?1",
                [f.worker.to_string()],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        1
    );
    drop(store);
    drop(control);
    worker.shutdown().await.unwrap();
}

#[tokio::test]
async fn unknown_failed_and_unsettled_calls_fail_closed() {
    let f = fixture(1_000_000);
    invocation(
        &*f.store.lock().await,
        f.worker,
        "session.harness.turn",
        None,
        "failed",
        1,
    );
    assert!(
        matches!(check_budget(&*f.store.lock().await,&f.budget),Err(DaemonError::PolicyDenied(code)) if code==COST_UNKNOWN)
    );
    let (control, worker) = make_control(&f, f.worker).await;
    assert!(
        matches!(control.admit(ModelCallKind::Primary,"a","a",None).await,Err(DaemonError::PolicyDenied(code)) if code==COST_UNKNOWN)
    );
    drop(control);
    worker.shutdown().await.unwrap();
    let f = fixture(1_000_000);
    invocation(
        &*f.store.lock().await,
        f.worker,
        "session.harness.turn",
        None,
        "running",
        1,
    );
    let (control, worker) = make_control(&f, f.worker).await;
    assert!(
        matches!(control.admit(ModelCallKind::Primary,"a","a",None).await,Err(DaemonError::PolicyDenied(code)) if code==COST_UNKNOWN)
    );
    drop(control);
    worker.shutdown().await.unwrap();
}

#[tokio::test]
async fn overshoot_is_bounded_by_one_in_flight_call_per_concurrent_session() {
    let f = fixture(10_000);
    let second = session(
        &*f.store.lock().await,
        f.config.project_id,
        Some(f.worker),
        None,
    );
    let (a, wa) = make_control(&f, f.worker).await;
    let (b, wb) = make_control(&f, second).await;
    let (ca, cb) = tokio::join!(
        a.admit(ModelCallKind::Primary, "a", "a", None),
        b.admit(ModelCallKind::Primary, "b", "b", None)
    );
    let (sa, _) = ca.unwrap().into_parts();
    let (sb, _) = cb.unwrap().into_parts();
    // One possible worst schedule: both calls start below the ticket limit.
    // Their costs are bounded by their enforced token ceilings and prices.
    let bound = call_upper_bound_usd(
        price_for_model("claude-sonnet-5").unwrap(),
        1_000_000,
        32768,
    );
    a.complete(sa, usage(Some(bound))).await.unwrap();
    b.complete(sb, usage(Some(bound))).await.unwrap();
    for c in [&a, &b] {
        assert!(
            matches!(c.admit(ModelCallKind::Primary,"next","next",None).await,Err(DaemonError::PolicyDenied(code)) if code==EXHAUSTED)
        );
    }
    let spend = f
        .store
        .lock()
        .await
        .ticket_spend(&f.budget)
        .unwrap()
        .known_usd;
    assert!(spend - f.budget.limit_usd() <= 2.0 * bound);
    assert_eq!(
        f.store
            .lock()
            .await
            .conn
            .query_row(
                "SELECT COUNT(*) FROM model_invocations WHERE session_id IN (?1,?2)",
                params![f.worker.to_string(), second.to_string()],
                |r| r.get::<_, u64>(0)
            )
            .unwrap(),
        2
    );
    drop(a);
    drop(b);
    wa.shutdown().await.unwrap();
    wb.shutdown().await.unwrap();
}

#[tokio::test]
async fn one_session_cannot_admit_a_second_call_while_the_first_is_in_flight() {
    let f = fixture(1_000_000);
    let (control, worker) = make_control(&f, f.worker).await;
    let first = control
        .admit(ModelCallKind::Primary, "first", "first", None)
        .await
        .unwrap();
    assert!(
        matches!(control.admit(ModelCallKind::Compaction,"other","other",None).await,Err(DaemonError::PolicyDenied(code)) if code==COST_UNKNOWN)
    );
    let (settlement, _) = first.into_parts();
    control
        .complete(settlement, usage(Some(0.01)))
        .await
        .unwrap();
    assert!(
        matches!(control.admit(ModelCallKind::Primary,"third","third",None).await,Err(DaemonError::PolicyDenied(code)) if code==COST_UNKNOWN)
    );
    drop(control);
    worker.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_stored_policy_reaches_review_and_continuation_and_ledger_uses_increments() {
    let f = fixture(1_000_000);
    let store = f.store.lock().await;
    let reviewer = session(&store, f.config.project_id, None, None);
    journal(
        &store,
        &f.config,
        reviewer,
        Uuid::new_v4(),
        f.number + 1,
        Some(&f.budget),
    );
    let continuation = session(&store, f.config.project_id, None, Some(f.worker));
    assert_eq!(
        store.session_ticket_budgets(continuation, None).unwrap(),
        vec![f.budget.clone()]
    );
    assert_eq!(
        store.session_ticket_budgets(reviewer, None).unwrap(),
        vec![f.budget.clone()]
    );
    invocation(
        &store,
        f.worker,
        "session.launch.fresh",
        Some(0.10),
        "completed",
        1,
    );
    invocation(
        &store,
        f.worker,
        "session.continue.resume",
        Some(0.15),
        "completed",
        2,
    );
    invocation(
        &store,
        reviewer,
        "session.harness.turn",
        Some(0.02),
        "completed",
        3,
    );
    invocation(
        &store,
        continuation,
        "session.launch.fresh",
        Some(0.03),
        "completed",
        4,
    );
    let spend = store.ticket_spend(&f.budget).unwrap();
    assert!((spend.known_usd - 0.20).abs() < 1e-12);
    assert_eq!(spend.unknown, 0);
    let members = store.ticket_budget_members(&f.budget).unwrap();
    assert_eq!(members.len(), 3);
}

#[tokio::test]
async fn bound_session_without_invocations_adds_nothing_to_ticket_spend_9110() {
    let f = fixture(1_000_000);
    let store = f.store.lock().await;
    let empty = f.worker;
    assert!(
        store
            .ticket_budget_members(&f.budget)
            .unwrap()
            .contains(&empty.to_string())
    );
    let spend = store.ticket_spend(&f.budget).unwrap();
    assert_eq!(spend.known_usd, 0.0);
    assert_eq!(spend.unknown, 0);

    let other = session(&store, f.config.project_id, Some(empty), None);
    assert!(
        store
            .ticket_budget_members(&f.budget)
            .unwrap()
            .contains(&other.to_string())
    );
    invocation(
        &store,
        other,
        "session.harness.turn",
        Some(0.10),
        "completed",
        1,
    );
    let spend = store.ticket_spend(&f.budget).unwrap();
    assert!((spend.known_usd - 0.10).abs() < 1e-12);
    assert_eq!(spend.unknown, 0);
}

#[tokio::test]
async fn unworked_ready_statement_issue_has_zero_ticket_spend_9111() {
    let f = fixture(1_000_000);
    let store = f.store.lock().await;
    let project = f.config.project_id;
    let pass = store.begin_statement_pass(project).unwrap();
    let unworked = pass
        .open(
            "F4b2a1b1c2",
            "Statement F4b2a1b1c2: A ready statement Issue no session has worked yet costs nothing.",
            "Check: none",
        )
        .unwrap();
    pass.commit(true).unwrap();

    assert_eq!(unworked.status, IssueStatus::Open);
    assert!(unworked.labels.contains(&"statement".to_owned()));
    assert!(unworked.labels.contains(&"dispatch:auto".to_owned()));
    assert_eq!(
        store.bound_statement(&unworked).unwrap().as_deref(),
        Some("F4b2a1b1c2")
    );

    let unworked_budget = TicketBudget {
        issue_id: unworked.id,
        limit_micro_usd: 1_000_000,
    };
    assert!(
        store
            .ticket_budget_members(&unworked_budget)
            .unwrap()
            .is_empty()
    );
    let spend = store.ticket_spend(&unworked_budget).unwrap();
    assert_eq!(spend.known_usd, 0.0);
    assert_eq!(spend.unknown, 0);

    let other_node = topology_node(&store, project, f.number);
    let unrelated = session(&store, project, None, None);
    invocation(
        &store,
        f.worker,
        "session.harness.turn",
        Some(0.10),
        "completed",
        1,
    );
    invocation(
        &store,
        other_node,
        "session.harness.turn",
        Some(0.20),
        "completed",
        2,
    );
    invocation(
        &store,
        unrelated,
        "session.harness.turn",
        Some(0.30),
        "completed",
        3,
    );
    invocation(&store, unrelated, "session.harness.turn", None, "failed", 4);

    let other_spend = store.ticket_spend(&f.budget).unwrap();
    assert!((other_spend.known_usd - 0.30).abs() < 1e-12);
    assert_eq!(other_spend.unknown, 0);

    assert!(
        store
            .ticket_budget_members(&unworked_budget)
            .unwrap()
            .is_empty()
    );
    let spend = store.ticket_spend(&unworked_budget).unwrap();
    assert_eq!(spend.known_usd, 0.0);
    assert_eq!(spend.unknown, 0);
}

#[tokio::test]
async fn ticket_spend_adds_recorded_invocation_costs_in_us_dollars_8967() {
    let f = fixture(1_000_000);
    let store = f.store.lock().await;
    invocation(
        &store,
        f.worker,
        "session.harness.turn",
        Some(0.10),
        "completed",
        1,
    );
    invocation(
        &store,
        f.worker,
        "session.harness.turn",
        Some(0.25),
        "completed",
        2,
    );
    let spend = store.ticket_spend(&f.budget).unwrap();
    assert!((spend.known_usd - 0.35).abs() < 1e-12, "{spend:?}");
    assert_eq!(spend.unknown, 0);
}

#[tokio::test]
async fn an_unpriced_invocation_adds_no_amount_in_another_unit_8967() {
    let f = fixture(1_000_000);
    let store = f.store.lock().await;
    invocation(
        &store,
        f.worker,
        "session.harness.turn",
        Some(0.10),
        "completed",
        1,
    );
    let unpriced = invocation(
        &store,
        f.worker,
        "session.harness.turn",
        None,
        "completed",
        2,
    );
    store
        .conn
        .execute(
            "UPDATE model_invocations SET input_tokens=1000,output_tokens=100 WHERE id=?1",
            [unpriced.to_string()],
        )
        .unwrap();
    let spend = store.ticket_spend(&f.budget).unwrap();
    assert!((spend.known_usd - 0.10).abs() < 1e-12, "{spend:?}");
    assert_eq!(spend.unknown, 1, "{spend:?}");
}

#[tokio::test]
async fn unrelated_session_invocations_do_not_add_to_ticket_spend_8969() {
    let f = fixture(1_000_000);
    let store = f.store.lock().await;
    let unrelated = session(&store, f.config.project_id, None, None);
    invocation(
        &store,
        f.worker,
        "session.harness.turn",
        Some(0.10),
        "completed",
        1,
    );
    invocation(
        &store,
        unrelated,
        "session.harness.turn",
        Some(0.40),
        "completed",
        2,
    );
    let spend = store.ticket_spend(&f.budget).unwrap();
    assert!((spend.known_usd - 0.10).abs() < 1e-12);
    assert_eq!(spend.unknown, 0);
}

#[tokio::test]
async fn unbudgeted_control_is_returned_unchanged_and_only_bounded_bedrock_models_are_admitted() {
    let f = fixture(1_000_000);
    let unbudgeted = session(&*f.store.lock().await, f.config.project_id, None, None);
    let inner: Arc<dyn ModelCallControl> = Arc::new(NoopModelCallControl);
    let control = guard_control(
        Arc::clone(&inner),
        Arc::clone(&f.store),
        Some(unbudgeted),
        Uuid::new_v4(),
        (
            "us.anthropic.claude-opus-5-5-v1:0",
            1000,
            None,
            None,
            &Default::default(),
            None,
        ),
    )
    .unwrap();
    assert!(Arc::ptr_eq(&inner, &control));
    for model in [
        "us.anthropic.claude-opus-5-5-v1:0",
        "global.anthropic.claude-sonnet-5-v1:0",
        "bedrock/us.anthropic.claude-haiku-4-5-20251001-v1:0",
    ] {
        check_route(true, false, Some(model)).unwrap();
    }
    for model in [
        "us.anthropic.claude-unlisted-1-v1:0",
        "global.openai.gpt-6.1-sol",
    ] {
        assert!(
            matches!(check_route(true,false,Some(model)),Err(DaemonError::PolicyDenied(code)) if code==COST_UNKNOWN),
            "{model}"
        );
    }
    assert!(
        matches!(check_route(false,false,Some("claude-sonnet-5")),Err(DaemonError::PolicyDenied(code)) if code==BOUNDARY_UNSUPPORTED)
    );
}

#[tokio::test]
async fn bedrock_calls_settle_at_the_regional_price_and_exhaust_a_finite_ticket() {
    let f = fixture(500);
    let model = "us.anthropic.claude-opus-5-5-v1:0";
    let unbudgeted = session(&*f.store.lock().await, f.config.project_id, None, None);
    let (control, worker) = make_control_with_model(&f, unbudgeted, model).await;
    let admitted = control
        .admit(ModelCallKind::Primary, "first", "first", None)
        .await
        .unwrap();
    let id = admitted.invocation_id().unwrap();
    let (settlement, _) = admitted.into_parts();
    control.complete(settlement, usage(None)).await.unwrap();
    let cost = f
        .store
        .lock()
        .await
        .conn
        .query_row(
            "SELECT estimated_cost_usd FROM model_invocations WHERE id=?1",
            [id.to_string()],
            |r| r.get::<_, Option<f64>>(0),
        )
        .unwrap();
    let cost = cost.expect("#7763: the Bedrock alias settles at the regional list price");
    assert!(
        (cost - (100.0 * 4.4 + 10.0 * 22.0) / 1e6).abs() < 1e-12,
        "{cost}"
    );
    drop(control);
    worker.shutdown().await.unwrap();
    let (control, worker) = make_control_with_model(&f, f.worker, model).await;
    let (settlement, _) = control
        .admit(ModelCallKind::Primary, "first", "first", None)
        .await
        .unwrap()
        .into_parts();
    control.complete(settlement, usage(None)).await.unwrap();
    assert!(
        matches!(control.admit(ModelCallKind::Primary,"next","next",None).await,Err(DaemonError::PolicyDenied(code)) if code==EXHAUSTED)
    );
    let spend = f.store.lock().await.ticket_spend(&f.budget).unwrap();
    assert!((spend.known_usd - cost).abs() < 1e-12, "{spend:?}");
    assert_eq!(spend.unknown, 0);
    drop(control);
    worker.shutdown().await.unwrap();
}

#[test]
fn maximum_call_cost_uses_provider_capacity_and_all_output_recovery_limits() {
    let bound = CallBound {
        model: "claude-sonnet-5".into(),
        output: 65_536,
        web_disabled: true,
        explicit_endpoint: false,
    };
    // The operator's 1k-token context estimate in make_control cannot shrink
    // this 1M-token provider maximum. Cache writes are the highest input rate.
    assert!((bound.usd().unwrap() - (2.5 + 0.65536)).abs() < 1e-12);
    let mut bound = bound;
    bound.web_disabled = false;
    assert_eq!(bound.usd(), None);
    bound.web_disabled = true;
    bound.explicit_endpoint = true;
    assert_eq!(bound.usd(), None);
    bound.explicit_endpoint = false;
    bound.model = "us.anthropic.claude-sonnet-5-v1:0".into();
    assert!((bound.usd().unwrap() - (2.5 + 0.65536) * 1.1).abs() < 1e-12);
    bound.model = "gpt-6.1-sol".into();
    assert_eq!(
        bound.usd(),
        None,
        "the price table alone supplies no verified maximum-cost tier"
    );
}

#[tokio::test]
async fn zero_budget_exhaustion_is_checked_before_the_first_backend_effect() {
    let f = fixture(0);
    let (control, worker) = make_control(&f, f.worker).await;
    assert!(
        matches!(control.admit(ModelCallKind::Primary,"first","first",None).await,Err(DaemonError::PolicyDenied(code)) if code==EXHAUSTED)
    );
    assert_eq!(
        f.store
            .lock()
            .await
            .get_session(f.worker)
            .unwrap()
            .unwrap()
            .stop_reason
            .as_deref(),
        Some(EXHAUSTED)
    );
    drop(control);
    worker.shutdown().await.unwrap();
}

fn topology_node(store: &Store, project: Uuid, number: i64) -> Uuid {
    let execution = Uuid::new_v4();
    let node = session(store, project, None, None);
    let stamp = "2026-10-30T00:00:00.000000000Z";
    store.conn.execute("INSERT INTO topology_executions (id,topology_name_snapshot,workflow_id,definition_json,definition_digest,project_id,requested_by_kind,repo_root,base_commit,custody_plan_json,status,input_json,created_at,updated_at)
        VALUES (?1,'budget-fixture','wf','{}','d',?2,'manager','fixture','0000000000000000000000000000000000000000','{}','running',?3,?4,?4)",params![execution.to_string(),project.to_string(),json!({"issue":{"project_id":project,"display_number":number}}).to_string(),stamp]).unwrap();
    store.conn.execute("INSERT INTO topology_node_attempts (id,execution_id,node_id,iteration,attempt_no,node_kind,status,dedup_key,session_id,input_json,created_at,updated_at)
        VALUES (?1,?2,'work',0,1,'session','running',?3,?4,'{}',?5,?5)",params![Uuid::new_v4().to_string(),execution.to_string(),Uuid::new_v4().to_string(),node.to_string(),stamp]).unwrap();
    node
}

#[tokio::test]
async fn topology_nodes_for_worker_and_review_issues_share_the_ticket_ledger() {
    let f = fixture(1_000_000);
    let store = f.store.lock().await;
    let root = topology_node(&store, f.config.project_id, f.number);
    let review = store
        .create_issue(&NewIssue {
            project_id: f.config.project_id,
            title: "ticket review".into(),
            body: String::new(),
            priority: Some(2),
            labels: vec![],
            created_by_session_id: None,
            assignee: None,
            idea_id: None,
            source_event_id: None,
            source_finding_ref: None,
        })
        .unwrap();
    let reviewer = session(&store, f.config.project_id, None, None);
    journal(
        &store,
        &f.config,
        reviewer,
        review.id,
        review.display_number,
        Some(&f.budget),
    );
    let review_node = topology_node(&store, f.config.project_id, review.display_number);
    let rotated = session(&store, f.config.project_id, None, Some(review_node));
    for member in [root, review_node, rotated] {
        assert_eq!(
            store.session_ticket_budgets(member, None).unwrap(),
            vec![f.budget.clone()]
        );
        invocation(
            &store,
            member,
            "session.harness.turn",
            Some(0.10),
            "completed",
            1,
        );
    }
    assert!((store.ticket_spend(&f.budget).unwrap().known_usd - 0.30).abs() < 1e-12);
    assert_eq!(store.ticket_budget_members(&f.budget).unwrap().len(), 5);
}

fn assigned_reviewer(store: &Store, f: &Fixture, author: Uuid) -> Uuid {
    let reviewer = session(store, f.config.project_id, None, None);
    let action = store
        .seed_manager_action_with_context_for_test(
            &f.config,
            ManagerActionV2::CreateSession {
                required_mcp_connectors: None,
                parent_id: f.config.manager_session_id,
                kind: SessionKind::Research,
                query: "review fixture".into(),
                sandbox_source: None,
                build_free: false,
                evidence_only: None,
                issue: None,
                launch: ManagerLaunchChoiceV2 {
                    provider: SessionProvider::Harness,
                    model: "claude-opus-5".into(),
                    effort: None,
                },
            },
            ManagerActionStateV2::Succeeded,
            Some(reviewer),
            f.config.manager_session_id,
        )
        .unwrap();
    let stamp = "2026-10-30T00:00:00.000000000Z";
    let attempt = Uuid::new_v4();
    store.conn.execute("INSERT INTO topology_node_attempts (id,execution_id,node_id,iteration,attempt_no,node_kind,status,dedup_key,input_json,created_at,updated_at)
        SELECT ?1,execution_id,'review',0,1,'review','running',?1,'{}',?2,?2 FROM topology_node_attempts WHERE session_id=?3",params![attempt.to_string(),stamp,author.to_string()]).unwrap();
    store.conn.execute("INSERT INTO manager_review_assignments (assignment_id,project_id,epic_id,manager_session_id,scope_version,work_key,spec_revision,author_session_id,source_sha,reviewer_session_id,action_operation_id,state,row_version,request_json,request_fingerprint,created_at,updated_at)
        VALUES (?1,?2,?3,?3,1,'topology-review',1,?4,?5,?6,?7,'allocating',1,?8,?9,?10,?10)",params![Uuid::new_v4().to_string(),f.config.project_id.to_string(),f.config.manager_session_id.to_string(),author.to_string(),"a".repeat(40),reviewer.to_string(),action.to_string(),json!({"topology_attempt_id":attempt}).to_string(),format!("sha256:{}","b".repeat(64)),stamp]).unwrap();
    reviewer
}

#[tokio::test]
async fn an_assigned_topology_reviewer_spends_against_its_issues_budget_8525() {
    let f = fixture(1_000_000);
    let store = f.store.lock().await;
    let author = topology_node(&store, f.config.project_id, f.number);
    let reviewer = assigned_reviewer(&store, &f, author);
    assert_eq!(
        store.session_ticket_budgets(reviewer, None).unwrap(),
        vec![f.budget.clone()]
    );
    invocation(
        &store,
        reviewer,
        "session.harness.turn",
        Some(0.25),
        "completed",
        1,
    );
    assert!(
        store
            .ticket_budget_members(&f.budget)
            .unwrap()
            .contains(&reviewer.to_string())
    );
    assert!((store.ticket_spend(&f.budget).unwrap().known_usd - 0.25).abs() < 1e-12);
}

#[tokio::test]
async fn an_assigned_reviewer_of_a_settled_execution_remains_a_budget_member_8994() {
    let f = fixture(1_000_000);
    let store = f.store.lock().await;
    let author = topology_node(&store, f.config.project_id, f.number);
    let reviewer = assigned_reviewer(&store, &f, author);
    for (execution_status, attempt_status) in [
        ("succeeded", "succeeded"),
        ("failed", "failed"),
        ("cancelled", "cancelled"),
        ("blocked", "blocked"),
    ] {
        store
            .conn
            .execute(
                "UPDATE topology_node_attempts SET status=?2
                  WHERE execution_id=(SELECT execution_id FROM topology_node_attempts WHERE session_id=?1)",
                params![author.to_string(), attempt_status],
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE topology_executions SET status=?2
                  WHERE id=(SELECT execution_id FROM topology_node_attempts WHERE session_id=?1)",
                params![author.to_string(), execution_status],
            )
            .unwrap();
        assert!(
            store
                .ticket_budget_members(&f.budget)
                .unwrap()
                .contains(&reviewer.to_string()),
            "the assigned reviewer must remain a member of a {execution_status} execution"
        );
    }
}

#[tokio::test]
async fn a_run_naming_another_projects_issue_spends_nothing_against_the_local_budget_8525() {
    let f = fixture(1_000_000);
    let store = f.store.lock().await;
    let local = store.ticket_budget_members(&f.budget).unwrap();
    let author = topology_node(&store, f.config.project_id, f.number);
    store
        .conn
        .execute(
            "UPDATE topology_executions SET input_json=json_set(input_json,'$.issue.project_id',?2)
              WHERE id=(SELECT execution_id FROM topology_node_attempts WHERE session_id=?1)",
            params![author.to_string(), Uuid::new_v4().to_string()],
        )
        .unwrap();
    let reviewer = assigned_reviewer(&store, &f, author);
    for member in [author, reviewer] {
        assert_eq!(store.session_ticket_budgets(member, None).unwrap(), vec![]);
        invocation(
            &store,
            member,
            "session.harness.turn",
            Some(0.25),
            "completed",
            1,
        );
    }
    assert_eq!(store.ticket_budget_members(&f.budget).unwrap(), local);
    assert!(store.ticket_spend(&f.budget).unwrap().known_usd.abs() < 1e-12);
}

fn assert_only_the_issues_own_runs_are_members(store: &Store, f: &Fixture, run: (Uuid, i64)) {
    let own = topology_node(store, f.config.project_id, f.number);
    let author = topology_node(store, run.0, run.1);
    assigned_reviewer(store, f, author);
    let mut members = store.ticket_budget_members(&f.budget).unwrap();
    members.sort();
    let mut expected = vec![f.worker.to_string(), own.to_string()];
    expected.sort();
    assert_eq!(members, expected);
}

#[tokio::test]
async fn an_execution_on_another_issue_adds_no_budget_member_8974() {
    let f = fixture(1_000_000);
    let store = f.store.lock().await;
    let project = f.config.project_id;
    let other = unlaunched_issue(&store, project).1;
    assert_only_the_issues_own_runs_are_members(&store, &f, (project, other));
}

#[tokio::test]
async fn an_execution_in_another_project_on_the_same_number_adds_no_budget_member_8974() {
    let f = fixture(1_000_000);
    let store = f.store.lock().await;
    let mut project = store.get_project(f.config.project_id).unwrap().unwrap();
    project.id = Uuid::new_v4();
    project.name = "elsewhere".into();
    store.insert_project(&project).unwrap();
    assert_only_the_issues_own_runs_are_members(&store, &f, (project.id, f.number));
}

#[tokio::test]
async fn budget_behind_a_topology_node_past_the_ancestry_cap_is_never_missed() {
    let f = fixture(1_000_000);
    let store = f.store.lock().await;
    let project = f.config.project_id;
    let root = topology_node(&store, project, f.number);
    let mut leaf = root;
    for _ in 0..50 {
        leaf = session(&store, project, Some(leaf), None);
    }
    // Inside the cap the walk reaches the node and the topology arm applies.
    assert_eq!(
        store.session_ticket_budgets(leaf, None).unwrap(),
        vec![f.budget.clone()]
    );
    for _ in 0..150 {
        leaf = session(&store, project, Some(leaf), None);
    }
    // Past the cap the walk stops short of the node, and it still refuses.
    assert!(
        matches!(store.session_ticket_budgets(leaf, None),Err(DaemonError::PolicyDenied(code)) if code==COST_UNKNOWN)
    );
}

#[tokio::test]
async fn restart_reads_durable_policy_and_stale_running_calls_are_unknown() {
    let f = fixture(1_000_000);
    let temp = tempfile::tempdir().unwrap(); // tmpfs-fixture-ok: journal replay, not crash durability
    let path = temp.path().join("budget.db");
    {
        let store = f.store.lock().await;
        let mut disk = Store::open(&path).unwrap();
        let backup = rusqlite::backup::Backup::new(&store.conn, &mut disk.conn).unwrap();
        backup
            .run_to_completion(1000, std::time::Duration::ZERO, None)
            .unwrap();
    }
    let reopened = Store::open(&path).unwrap();
    assert_eq!(
        reopened.session_ticket_budgets(f.worker, None).unwrap(),
        vec![f.budget.clone()]
    );
    invocation(
        &reopened,
        f.worker,
        "session.harness.turn",
        None,
        "running",
        1,
    );
    reopened
        .conn
        .execute(
            "UPDATE sessions SET status='Failed' WHERE id=?1",
            [f.worker.to_string()],
        )
        .unwrap();
    assert!(
        matches!(check_budget(&reopened,&f.budget),Err(DaemonError::PolicyDenied(code)) if code==COST_UNKNOWN)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn synchronous_launch_yields_the_runtime_during_store_contention() {
    let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
    let held = Arc::clone(&store).lock_owned().await;
    let released = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        drop(held);
    });
    let inner: Arc<dyn ModelCallControl> = Arc::new(NoopModelCallControl);
    let guarded = guard_control(
        Arc::clone(&inner),
        store,
        Some(Uuid::new_v4()),
        Uuid::new_v4(),
        ("unpriced", 1000, None, None, &Default::default(), None),
    )
    .unwrap();
    assert!(Arc::ptr_eq(&inner, &guarded));
    released.await.unwrap();
}

#[tokio::test]
async fn synchronous_current_thread_launch_fails_closed_instead_of_deadlocking() {
    let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
    let held = store.lock().await;
    assert!(
        matches!(guard_control(Arc::new(NoopModelCallControl),Arc::clone(&store),Some(Uuid::new_v4()),Uuid::new_v4(),("unpriced",1000,None,None,&Default::default(),None)),Err(DaemonError::PolicyDenied(code)) if code==COST_UNKNOWN)
    );
    drop(held);
}

fn unlaunched_issue(store: &Store, project: Uuid) -> (Uuid, i64) {
    let issue = store
        .create_issue(&NewIssue {
            project_id: project,
            title: "budgeted at its first run".into(),
            body: String::new(),
            priority: Some(2),
            labels: vec![],
            created_by_session_id: None,
            assignee: None,
            idea_id: None,
            source_event_id: None,
            source_finding_ref: None,
        })
        .unwrap();
    (issue.id, issue.display_number)
}

fn accept_inputs(
    store: &Store,
    project: Uuid,
    number: i64,
    limit: Option<u64>,
) -> Result<serde_json::Value> {
    let mut inputs = json!({"issue":{"project_id":project,"display_number":number}});
    if let Some(limit) = limit {
        inputs["ticket_budget_micro_usd"] = json!(limit);
    }
    store.record_run_ticket_budget(Some(project), &mut inputs)?;
    Ok(inputs)
}

#[tokio::test]
async fn a_budget_set_on_the_first_run_binds_its_nodes_reviewers_and_later_runs() {
    let f = fixture(1_000_000);
    let store = f.store.lock().await;
    let project = f.config.project_id;
    let (issue, number) = unlaunched_issue(&store, project);
    let budget = TicketBudget {
        issue_id: issue,
        limit_micro_usd: 250_000,
    };
    let first = accept_inputs(&store, project, number, Some(250_000)).unwrap();
    assert_eq!(
        first,
        json!({
            "issue":{"project_id":project,"display_number":number},
            "ticket_budget":{"issue_id":issue,"limit_micro_usd":250_000}
        })
    );
    let author = topology_node(&store, project, number);
    store
        .conn
        .execute(
            "UPDATE topology_executions SET input_json=?2
              WHERE id=(SELECT execution_id FROM topology_node_attempts WHERE session_id=?1)",
            params![author.to_string(), first.to_string()],
        )
        .unwrap();
    let reviewer = assigned_reviewer(&store, &f, author);
    let continuation = session(&store, project, None, Some(author));
    for member in [author, reviewer, continuation] {
        assert_eq!(
            store.session_ticket_budgets(member, None).unwrap(),
            vec![budget.clone()]
        );
    }
    invocation(
        &store,
        author,
        "session.harness.turn",
        Some(0.20),
        "completed",
        1,
    );
    invocation(
        &store,
        reviewer,
        "session.harness.turn",
        Some(0.05),
        "completed",
        2,
    );
    assert!(
        matches!(check_budget(&store,&budget),Err(DaemonError::PolicyDenied(code)) if code==EXHAUSTED)
    );
    let later = accept_inputs(&store, project, number, None).unwrap();
    assert_eq!(later, first);
    assert_eq!(
        accept_inputs(&store, project, number, Some(250_000)).unwrap(),
        first
    );
    assert!(
        matches!(accept_inputs(&store,project,number,Some(500_000)),Err(DaemonError::PolicyDenied(code)) if code==rsi_common::ticket_budget::POLICY_CONFLICT)
    );
}

#[tokio::test]
async fn a_budget_cannot_be_armed_late_or_written_by_the_caller() {
    let f = fixture(1_000_000);
    let store = f.store.lock().await;
    let project = f.config.project_id;
    let (_, number) = unlaunched_issue(&store, project);
    topology_node(&store, project, number);
    assert!(
        matches!(accept_inputs(&store,project,number,Some(1)),Err(DaemonError::PolicyDenied(code)) if code==rsi_common::ticket_budget::POLICY_CONFLICT)
    );
    assert_eq!(
        accept_inputs(&store, project, number, None).unwrap(),
        json!({"issue":{"project_id":project,"display_number":number}})
    );
    for mut inputs in [
        json!({"ticket_budget":{"limit_micro_usd":1}}),
        json!({"ticket_budget_micro_usd":1}),
        json!({"issue":{"project_id":project,"display_number":number},"ticket_budget_micro_usd":1.5}),
    ] {
        assert!(matches!(
            store.record_run_ticket_budget(Some(project), &mut inputs),
            Err(DaemonError::InvalidParam(_))
        ));
    }
}

fn launch_request(session: Uuid, model: &str, explicit_endpoint: bool) -> ModelAdmissionRequest {
    ModelAdmissionRequest {
        purpose: ModelInvocationPurpose::SessionLaunchFresh,
        provider: Some("Harness".into()),
        model: Some(model.into()),
        backend: Some("Harness".into()),
        explicit_endpoint,
        effort: None,
        trigger: "budget_test".into(),
        owner: InvocationOwner {
            session_id: Some(session),
            ..Default::default()
        },
        dedup_key: None,
        request_fingerprint: None,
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
    }
}

#[tokio::test]
async fn a_finite_budget_refuses_an_explicit_endpoint_at_launch_8586() {
    for model in ["claude-sonnet-5", "us.anthropic.claude-opus-5-5-v1:0"] {
        let f = fixture(1_000_000);
        let store = f.store.lock().await;
        admission(&store, &launch_request(f.worker, model, false), None).unwrap();
        let error = admission(&store, &launch_request(f.worker, model, true), None).unwrap_err();
        assert!(
            matches!(error,DaemonError::PolicyDenied(ref code) if code==COST_UNKNOWN),
            "{model}"
        );
        assert_eq!(
            store
                .get_session(f.worker)
                .unwrap()
                .unwrap()
                .stop_reason
                .as_deref(),
            Some(COST_UNKNOWN)
        );
        let unbudgeted = session(&store, f.config.project_id, None, None);
        admission(&store, &launch_request(unbudgeted, model, true), None).unwrap();
    }
}

#[tokio::test]
async fn a_finite_budget_stops_an_explicit_endpoint_call_before_dispatch_8586() {
    let url = Some("https://proxy.example/v1/messages");
    for model in ["claude-sonnet-5", "us.anthropic.claude-opus-5-5-v1:0"] {
        let f = fixture(10_000_000);
        let (control, worker) = make_control_with_endpoint(&f, f.worker, model, url).await;
        let error = control
            .admit(ModelCallKind::Primary, "first", "first", None)
            .await
            .err()
            .unwrap();
        assert!(
            matches!(error,DaemonError::PolicyDenied(ref code) if code==COST_UNKNOWN),
            "{model}"
        );
        assert_eq!(
            f.store
                .lock()
                .await
                .get_session(f.worker)
                .unwrap()
                .unwrap()
                .stop_reason
                .as_deref(),
            Some(COST_UNKNOWN)
        );
        drop(control);
        worker.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_finite_budget_admits_a_route_with_no_endpoint_override_8586() {
    let f = fixture(10_000_000);
    let (control, worker) =
        make_control_with_endpoint(&f, f.worker, "us.anthropic.claude-opus-5-5-v1:0", Some(""))
            .await;
    let call = control
        .admit(ModelCallKind::Primary, "first", "first", None)
        .await
        .unwrap();
    let (settlement, _) = call.into_parts();
    control
        .complete(settlement, usage(Some(0.01)))
        .await
        .unwrap();
    drop(control);
    worker.shutdown().await.unwrap();
}
