use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{SecondsFormat, Utc};
use rsi_common::harness_manager::HarnessManagerConfigV1;
use rsi_common::harness_manager_v2::{
    ConfigureHarnessManagerPolicyRequestV2, ManagerActionStateV2, ManagerActionV2,
    ManagerLaunchChoiceV2, ManagerPolicyV2,
};
use rsi_common::rpc::{ProviderRateLimitSnapshot, ProviderRateLimitWindow};
use rsi_common::types::{
    ConversationEvent, EventType, Project, Session, SessionKind, SessionProvider, SessionStatus,
};
use rusqlite::params;
use serde_json::Value;
use uuid::Uuid;

use crate::store::Store;
use crate::store::manager_coordinator::tests::fixture;
use crate::store::manager_intent::ManagerIntentObservation;
use crate::store::manager_resources::tests::{admitted, complete};

fn measure_vm_ops<R>(store: &mut Store, f: impl FnOnce(&Store) -> R) -> (R, u64, u128) {
    let ops = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&ops);
    store
        .conn
        .progress_handler(
            1,
            Some(move || {
                counter.fetch_add(1, Ordering::Relaxed);
                false
            }),
        )
        .unwrap();
    let started = std::time::Instant::now();
    let result = f(store);
    let elapsed = started.elapsed().as_micros();
    store
        .conn
        .progress_handler(1, None::<fn() -> bool>)
        .unwrap();
    (result, ops.load(Ordering::Relaxed), elapsed)
}

fn spawn_child(store: &Store, lead: &Session, status: SessionStatus, cost: Option<f64>) -> Session {
    let mut child = lead.clone();
    child.id = Uuid::new_v4();
    child.status = status;
    child.cost_usd = cost;
    store.insert_session(&child).unwrap();
    child
}

fn push_event(store: &Store, session: Uuid) {
    let sequence: i32 = store
        .conn
        .query_row(
            "SELECT COALESCE(MAX(sequence),0)+1 FROM conversation_events WHERE session_id=?1",
            [session.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    store
        .insert_event(&ConversationEvent {
            id: 0,
            session_id: session,
            sequence,
            event_type: EventType::Message,
            role: None,
            created_at: Utc::now(),
            content: "event".into(),
            tool_name: None,
            tool_input: None,
            offload_id: None,
            tool_use_id: None,
            metadata: None,
        })
        .unwrap();
}

fn normalize_resources(mut v: Value) -> Value {
    if let Some(created) = v.get_mut("created_sessions").and_then(Value::as_object_mut)
        && created.contains_key("next_free_at")
    {
        created.insert("next_free_at".into(), Value::Null);
        created.insert("summary".into(), Value::Null);
    }
    v
}

fn assert_observations_equal(
    label: &str,
    inc: &ManagerIntentObservation,
    cold: &ManagerIntentObservation,
) {
    assert_eq!(inc.project, cold.project, "{label}: project");
    assert_eq!(
        inc.manager_session_id, cold.manager_session_id,
        "{label}: manager_session_id"
    );
    assert_eq!(
        inc.scope_version, cold.scope_version,
        "{label}: scope_version"
    );
    let inc_cohort: Vec<_> = inc
        .cohort
        .iter()
        .map(|m| {
            (
                m.session.id,
                m.epic_id,
                m.session.status,
                m.session.cost_usd,
                m.session.tags.clone(),
            )
        })
        .collect();
    let cold_cohort: Vec<_> = cold
        .cohort
        .iter()
        .map(|m| {
            (
                m.session.id,
                m.epic_id,
                m.session.status,
                m.session.cost_usd,
                m.session.tags.clone(),
            )
        })
        .collect();
    assert_eq!(inc_cohort, cold_cohort, "{label}: cohort");
    assert_eq!(inc.requests, cold.requests, "{label}: requests");
    let strip_fence = |rows: &[Value]| -> Vec<Value> {
        rows.iter()
            .cloned()
            .map(|mut row| {
                if let Some(obj) = row.as_object_mut() {
                    obj.remove("lead_fence");
                }
                row
            })
            .collect()
    };
    assert_eq!(
        strip_fence(&inc.work),
        strip_fence(&cold.work),
        "{label}: work"
    );
    assert_eq!(
        normalize_resources(inc.resources.clone()),
        normalize_resources(cold.resources.clone()),
        "{label}: resources"
    );
}

fn seed_other_project(store: &Store) -> (HarnessManagerConfigV1, Session) {
    fixture(store, ManagerPolicyV2::default())
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn incremental_observer_matches_cold_observer_across_all_mutations_9471() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("incremental.db");
    let store = Store::open_test_fixture(&path).unwrap();
    let (config, lead) = fixture(&store, ManagerPolicyV2::default());
    let project = config.project_id;
    let epic = config.epic_ids[0];
    let observer = Store::open_read_only_observer(&path).unwrap();

    let check = |label: &str, expect_incremental: bool| {
        let pin = store.manager_intent_input_pin().unwrap().unwrap();
        let inc_before = observer
            .manager_intent_idle
            .borrow()
            .observer
            .incremental_passes;
        let rebuild_before = observer.manager_intent_idle.borrow().observer.full_rebuilds;
        let inc = observer
            .observe_manager_intent(project, pin.clone())
            .unwrap()
            .unwrap();
        let cold_observer = Store::open_read_only_observer(&path).unwrap();
        let cold = cold_observer
            .observe_manager_intent(project, pin)
            .unwrap()
            .unwrap();
        assert_observations_equal(label, &inc, &cold);
        if expect_incremental {
            assert_eq!(
                observer
                    .manager_intent_idle
                    .borrow()
                    .observer
                    .incremental_passes,
                inc_before + 1,
                "{label}: expected incremental pass"
            );
            assert_eq!(
                observer.manager_intent_idle.borrow().observer.full_rebuilds,
                rebuild_before,
                "{label}: unexpected full rebuild"
            );
        } else {
            assert_eq!(
                observer.manager_intent_idle.borrow().observer.full_rebuilds,
                rebuild_before + 1,
                "{label}: expected full rebuild"
            );
        }
    };

    check("cold_initial", false);

    store
        .conn
        .execute(
            "INSERT INTO scheduled_jobs(id,name,message,schedule_json,next_fire_at,enabled,project_id,created_at,updated_at)
             VALUES(?1,'wake-9471','ping','{}',?2,1,?3,?2,?2)",
            params![
                Uuid::new_v4().to_string(),
                Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
                project.to_string()
            ],
        )
        .unwrap();
    check("unrelated_scheduled_job", true);

    let (_other_cfg, other_lead) = seed_other_project(&store);
    let other_child = spawn_child(&store, &other_lead, SessionStatus::Running, Some(3.0));
    let other_inv = admitted(&store, &other_child);
    complete(&store, other_inv, 1.5);
    check("other_project_activity", true);

    let worker = spawn_child(&store, &lead, SessionStatus::Running, Some(0.5));
    check("new_running_child", true);

    store
        .conn
        .execute(
            "UPDATE sessions SET status='Completed', cost_usd=1.25 WHERE id=?1",
            [worker.id.to_string()],
        )
        .unwrap();
    check("child_completed_and_cost_updated", true);

    let starting = spawn_child(&store, &lead, SessionStatus::Starting, None);
    check("starting_zero_spend_child", true);

    push_event(&store, starting.id);
    check("starting_first_event_turns_unknown", true);

    let inv = admitted(&store, &worker);
    check("admitted_invocation_reactivates_cohort", true);

    complete(&store, inv, 2.5);
    check("completed_invocation_updates_spend", true);

    store.reconcile_manager_intent(project, true).unwrap();
    check("reconcile_writes_intent_and_resource_records", true);

    let op_id = store
        .seed_manager_action_for_test(
            &config,
            ManagerActionV2::CreateSession {
                build_free: false,
                evidence_only: None,
                issue: None,
                parent_id: epic,
                kind: SessionKind::Feature,
                query: "work".into(),
                launch: ManagerLaunchChoiceV2 {
                    provider: SessionProvider::Claude,
                    model: "claude-sonnet-4-5".into(),
                    effort: None,
                },
                sandbox_source: None,
                required_mcp_connectors: None,
            },
            ManagerActionStateV2::Queued,
            None,
        )
        .unwrap();
    check("queued_create_operation", true);

    store
        .conn
        .execute(
            "UPDATE harness_manager_v2_operations SET state='succeeded', target_session_id=?2 WHERE id=?1",
            params![op_id.to_string(), worker.id.to_string()],
        )
        .unwrap();
    check("succeeded_create_operation", true);

    let grant = store.get_harness_manager_policy(project).unwrap().unwrap();
    let mut policy = grant.policy;
    policy.max_spend_usd = Some(100.0);
    policy.max_created_sessions = 42;
    store
        .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
            project_id: project,
            expected_scope_version: config.row_version,
            expected_policy_version: grant.row_version,
            idempotency_key: "inc-policy-9471".into(),
            policy,
        })
        .unwrap();
    check("policy_updated", true);

    store.set_daemon_setting("bench.enabled", "true").unwrap();
    check("daemon_setting_bench_enabled", true);

    store
        .set_daemon_setting("claude_billing_mode", "subscription")
        .unwrap();
    check("daemon_setting_billing_mode_subscription", true);

    store
        .set_daemon_setting("claude_billing_mode", "metered_api")
        .unwrap();
    check("daemon_setting_billing_mode_metered", true);

    let now = Utc::now();
    store
        .upsert_provider_rate_limit_snapshot(
            &ProviderRateLimitSnapshot {
                provider: SessionProvider::Claude,
                status: Some("allowed".into()),
                rate_limit_type: None,
                overage_status: None,
                is_using_overage: false,
                observed_at: now,
                stale_reason: None,
                windows: vec![ProviderRateLimitWindow {
                    window_key: "five_hour".into(),
                    utilization: 0.25,
                    resets_at_epoch: Some(now.timestamp() + 3600),
                }],
            },
            Some(lead.id),
        )
        .unwrap();
    check("provider_rate_limit_window_upserted", true);

    store
        .conn
        .execute(
            "INSERT INTO session_tags(session_id, tag) VALUES(?1, 'inc-tag')",
            [starting.id.to_string()],
        )
        .unwrap();
    check("session_tag_added_on_live_cohort_member", true);

    let writer = rusqlite::Connection::open(&path).unwrap();
    Store::register_sql_functions(&writer).unwrap();
    writer
        .execute(
            "UPDATE sessions SET cost_usd=9.0 WHERE id=?1",
            [worker.id.to_string()],
        )
        .unwrap();
    check("external_connection_commit_rebuilds", false);

    store
        .conn
        .execute(
            "DELETE FROM harness_manager_v2_records WHERE project_id=?1 AND kind='resource'",
            [project.to_string()],
        )
        .unwrap();
    check("record_hard_delete_rebuilds", false);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn incremental_observer_scales_with_change_count_not_total_rows_9471() {
    struct BenchSample {
        cold_ops: u64,
        inc_1_ops: u64,
        inc_5_ops: u64,
        idle_proj_ops: u64,
        unrelated_ops: u64,
        cold_us: u128,
        inc_1_us: u128,
    }

    let run_scale = |history_count: usize| -> BenchSample {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("scale-{history_count}.db"));
        let store = Store::open_test_fixture(&path).unwrap();
        let mut policy = ManagerPolicyV2::default();
        policy.max_active_sessions = 16;
        let (config, lead) = fixture(&store, policy);
        let project = config.project_id;
        let epic = config.epic_ids[0];

        let (idle_config, _idle_lead) = fixture(&store, ManagerPolicyV2::default());
        let idle_project = idle_config.project_id;

        let mut active_workers = Vec::new();
        for _ in 0..5 {
            active_workers.push(spawn_child(
                &store,
                &lead,
                SessionStatus::Running,
                Some(0.5),
            ));
        }
        let now_str = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        let tx = store.conn.unchecked_transaction().unwrap();
        for i in 0..history_count {
            let sid = Uuid::new_v4().to_string();
            tx.execute(
                "INSERT INTO sessions(id, project_id, parent_id, session_kind, query, working_dir,
                                      status, provider, model, cost_usd, created_at, updated_at)
                 VALUES(?1, ?2, ?3, 'Feature', 'historical worker', '/tmp',
                        'Archived', 'Claude', 'claude-sonnet-4-5', 0.25, ?4, ?4)",
                params![sid, project.to_string(), epic.to_string(), now_str],
            )
            .unwrap();
            let inv_id = Uuid::new_v4().to_string();
            tx.execute(
                "INSERT INTO model_invocations(id, project_id, session_id, purpose, invocation_kind,
                                               foreground, paid_risk, admission_status, status,
                                               trigger_source, provider, model, estimated_cost_usd,
                                               created_at, completed_at)
                 VALUES(?1, ?2, ?3, 'session.launch.fresh', 'session_lifecycle',
                        'foreground', 'paid_capable', 'admitted', 'completed',
                        'test', 'Claude', 'claude-sonnet-4-5', 0.25, ?4, ?4)",
                params![inv_id, project.to_string(), sid, now_str],
            )
            .unwrap();
            let op_id = Uuid::new_v4().to_string();
            tx.execute(
                "INSERT INTO harness_manager_v2_operations(id, project_id, manager_session_id,
                                                           scope_version, policy_version,
                                                           idempotency_key, fingerprint, kind,
                                                           payload_json, state, target_session_id,
                                                           not_before, created_at, updated_at)
                 VALUES(?1, ?2, ?3, ?4, 1, ?5, 'fp', 'lifecycle_action',
                        '{\"request\":{\"operation\":{\"action\":\"create_session\"}}}',
                        'succeeded', ?6, ?7, ?7, ?7)",
                params![
                    op_id,
                    project.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version,
                    format!("hist-op-{i}"),
                    sid,
                    now_str
                ],
            )
            .unwrap();
        }
        tx.commit().unwrap();

        let mut observer = Store::open_read_only_observer(&path).unwrap();
        let pin = store.manager_intent_input_pin().unwrap().unwrap();
        let (cold_obs, cold_ops, cold_us) = measure_vm_ops(&mut observer, |obs| {
            obs.observe_manager_intent(project, pin.clone())
                .unwrap()
                .unwrap()
        });
        assert!(
            cold_obs.resources["known_spend_usd"].as_f64().unwrap()
                >= (history_count as f64) * 0.25
        );
        observer
            .observe_manager_intent(idle_project, pin)
            .unwrap()
            .unwrap();

        store
            .conn
            .execute(
                "UPDATE sessions SET cost_usd=1.0 WHERE id=?1",
                [active_workers[0].id.to_string()],
            )
            .unwrap();
        let inv = admitted(&store, &active_workers[0]);
        complete(&store, inv, 1.5);
        let pin = store.manager_intent_input_pin().unwrap().unwrap();
        let (inc_1_obs, inc_1_ops, inc_1_us) = measure_vm_ops(&mut observer, |obs| {
            obs.observe_manager_intent(project, pin.clone())
                .unwrap()
                .unwrap()
        });
        let (_, idle_proj_ops, _) = measure_vm_ops(&mut observer, |obs| {
            obs.observe_manager_intent(idle_project, pin.clone())
                .unwrap()
                .unwrap()
        });
        let cold_verify = Store::open_read_only_observer(&path).unwrap();
        let cold_1 = cold_verify
            .observe_manager_intent(project, pin)
            .unwrap()
            .unwrap();
        assert_observations_equal("scale_1_change", &inc_1_obs, &cold_1);

        for (idx, worker) in active_workers.iter().enumerate() {
            store
                .conn
                .execute(
                    "UPDATE sessions SET cost_usd=?2 WHERE id=?1",
                    params![worker.id.to_string(), 2.0 + idx as f64],
                )
                .unwrap();
            let inv = admitted(&store, worker);
            complete(&store, inv, 0.5);
        }
        let pin = store.manager_intent_input_pin().unwrap().unwrap();
        let (_, inc_5_ops, _) = measure_vm_ops(&mut observer, |obs| {
            obs.observe_manager_intent(project, pin).unwrap().unwrap()
        });

        store
            .conn
            .execute(
                "INSERT INTO scheduled_jobs(id,name,message,schedule_json,next_fire_at,enabled,project_id,created_at,updated_at)
                 VALUES(?1,'wake-scale','ping','{}',?2,1,?3,?2,?2)",
                params![Uuid::new_v4().to_string(), now_str, project.to_string()],
            )
            .unwrap();
        let pin = store.manager_intent_input_pin().unwrap().unwrap();
        let (_, unrelated_ops, _) = measure_vm_ops(&mut observer, |obs| {
            obs.observe_manager_intent(project, pin).unwrap().unwrap()
        });

        assert_eq!(
            observer.manager_intent_idle.borrow().observer.full_rebuilds,
            2
        );
        BenchSample {
            cold_ops,
            inc_1_ops,
            inc_5_ops,
            idle_proj_ops,
            unrelated_ops,
            cold_us,
            inc_1_us,
        }
    };

    let small = run_scale(64);
    let large = run_scale(1024);
    eprintln!(
        "#9471 N=64:   cold_ops={} ({}us), inc_1_ops={} ({}us), inc_5_ops={}, idle_proj_ops={}, unrelated_ops={}",
        small.cold_ops,
        small.cold_us,
        small.inc_1_ops,
        small.inc_1_us,
        small.inc_5_ops,
        small.idle_proj_ops,
        small.unrelated_ops
    );
    eprintln!(
        "#9471 N=1024: cold_ops={} ({}us), inc_1_ops={} ({}us), inc_5_ops={}, idle_proj_ops={}, unrelated_ops={}",
        large.cold_ops,
        large.cold_us,
        large.inc_1_ops,
        large.inc_1_us,
        large.inc_5_ops,
        large.idle_proj_ops,
        large.unrelated_ops
    );

    assert!(
        large.cold_ops > small.cold_ops * 8,
        "cold pass must scale with total rows: small={} large={}",
        small.cold_ops,
        large.cold_ops
    );
    assert!(
        large.inc_1_ops < small.inc_1_ops * 2,
        "1-change incremental pass must stay O(1) across 16x row growth: small={} large={}",
        small.inc_1_ops,
        large.inc_1_ops
    );
    assert!(
        large.inc_1_ops * 20 < large.cold_ops,
        "1-change incremental pass at N=1024 must be >20x cheaper than cold: inc={} cold={}",
        large.inc_1_ops,
        large.cold_ops
    );
    assert!(
        large.inc_5_ops > large.inc_1_ops && large.inc_5_ops * 5 < large.cold_ops,
        "5-change incremental pass must scale with change count: inc_1={} inc_5={} cold={}",
        large.inc_1_ops,
        large.inc_5_ops,
        large.cold_ops
    );
    assert!(
        large.idle_proj_ops < 500,
        "idle project pass must do O(changed) rowid checks only: ops={}",
        large.idle_proj_ops
    );
    assert!(
        large.unrelated_ops < 100,
        "unrelated table write must do near-zero work: ops={}",
        large.unrelated_ops
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn incremental_observer_handles_portfolio_charged_accounting_9471() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("charged.db");
    let store = Store::open_test_fixture(&path).unwrap();
    let (config, lead) = fixture(&store, ManagerPolicyV2::default());
    let project = config.project_id;

    let home_id = Project::HOME_ID;
    store
        .conn
        .execute(
            "INSERT OR IGNORE INTO projects(id, name, color, created_at, updated_at)
             VALUES(?1, 'Home', '#000000', ?2, ?2)",
            params![
                home_id.to_string(),
                Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true)
            ],
        )
        .unwrap();
    let mut global_seat = lead.clone();
    global_seat.id = Uuid::new_v4();
    global_seat.project_id = Some(home_id);
    global_seat.parent_id = None;
    store.insert_session(&global_seat).unwrap();
    let node_id = Uuid::new_v4();
    let now_str = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
    store
        .conn
        .execute(
            "INSERT INTO manager_portfolio_nodes(id, tier_label, state, authority_epoch, created_at, updated_at)
             VALUES(?1, 'global', 'active', 1, ?2, ?2)",
            params![node_id.to_string(), now_str],
        )
        .unwrap();
    store
        .conn
        .execute(
            "INSERT INTO global_manager_grants(id, grant_version, seat_session_id, state, project_ids_json, allowed_launches_json, project_policy_json, operator_origin, idempotency_key, created_at, updated_at, node_id, grantor)
             VALUES(?1, 1, ?2, 'active', ?3, ?7, ?4, 'operator:test', 'grant-9471', ?5, ?5, ?6, 'operator')",
            params![
                Uuid::new_v4().to_string(),
                global_seat.id.to_string(),
                serde_json::to_string(&[project]).unwrap(),
                serde_json::to_string(&ManagerPolicyV2::default()).unwrap(),
                now_str,
                node_id.to_string(),
                serde_json::to_string(&[ManagerLaunchChoiceV2 {
                    provider: SessionProvider::Claude,
                    model: "claude-sonnet-4-5".into(),
                    effort: None,
                }])
                .unwrap(),
            ],
        )
        .unwrap();
    store
        .conn
        .execute(
            "INSERT INTO manager_portfolio_coverage(project_id, depth, node_id, grant_version)
             VALUES(?1, 0, ?2, 1)",
            params![project.to_string(), node_id.to_string()],
        )
        .unwrap();

    let foreign_worker = spawn_child(&store, &lead, SessionStatus::Running, Some(5.0));
    store
        .conn
        .execute(
            "INSERT INTO harness_manager_v2_operations(id, project_id, manager_session_id,
                                                       scope_version, policy_version,
                                                       idempotency_key, fingerprint, kind,
                                                       payload_json, state, target_session_id,
                                                       not_before, created_at, updated_at)
             VALUES(?1, ?2, ?3, 1, 1, 'foreign-op', 'fp', 'lifecycle_action',
                    '{\"request\":{\"operation\":{\"action\":\"create_session\"}}}',
                    'succeeded', ?4, ?5, ?5, ?5)",
            params![
                Uuid::new_v4().to_string(),
                project.to_string(),
                global_seat.id.to_string(),
                foreign_worker.id.to_string(),
                now_str
            ],
        )
        .unwrap();

    let observer = Store::open_read_only_observer(&path).unwrap();
    let check = |label: &str, expect_incremental: bool| {
        let pin = store.manager_intent_input_pin().unwrap().unwrap();
        let rebuilds_before = observer.manager_intent_idle.borrow().observer.full_rebuilds;
        let inc = observer
            .observe_manager_intent(project, pin.clone())
            .unwrap()
            .unwrap();
        let cold_obs = Store::open_read_only_observer(&path).unwrap();
        let cold = cold_obs
            .observe_manager_intent(project, pin)
            .unwrap()
            .unwrap();
        assert_eq!(inc.resources["accounting"], "charged", "{label}");
        assert_observations_equal(label, &inc, &cold);
        if expect_incremental {
            assert_eq!(
                observer.manager_intent_idle.borrow().observer.full_rebuilds,
                rebuilds_before,
                "{label}: unexpected full rebuild"
            );
        }
    };

    check("charged_cold", false);

    let local_worker = spawn_child(&store, &lead, SessionStatus::Running, Some(2.0));
    check("charged_local_worker_added", true);

    store
        .conn
        .execute(
            "UPDATE sessions SET cost_usd=12.0 WHERE id=?1",
            [foreign_worker.id.to_string()],
        )
        .unwrap();
    check("charged_foreign_worker_cost_ignored", true);

    let inv = admitted(&store, &local_worker);
    complete(&store, inv, 3.5);
    check("charged_local_invocation_counted", true);
}
