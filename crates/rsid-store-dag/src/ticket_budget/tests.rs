use super::*;

mod scale;

fn assert_unsuccessful_attempts_remain_issue_budget_members(node_kind: &str) {
    let store = Store::open_in_memory().unwrap();
    let project = rsid_store::store::d04_test_project_id();
    let issue = Uuid::new_v4();
    let execution = Uuid::new_v4();
    let now = "2026-10-30T00:00:00.000000000Z";
    store.conn.execute(
        "INSERT INTO issues(id,project_id,display_number,title,created_at,updated_at) VALUES(?1,?2,98765,'statement Issue',?3,?3)",
        params![issue.to_string(), project.to_string(), now],
    ).unwrap();
    store.conn.execute(
        "INSERT INTO topology_executions(id,topology_name_snapshot,workflow_id,definition_json,definition_digest,project_id,requested_by_kind,repo_root,base_commit,custody_plan_json,status,input_json,created_at,updated_at) VALUES(?1,'pipeline','wf','{}','d',?2,'manager','/tmp/repo','0000000000000000000000000000000000000000','{}','running',json_object('issue',json_object('display_number',98765,'project_id',?2)),?3,?3)",
        params![execution.to_string(), project.to_string(), now],
    ).unwrap();
    let budget = TicketBudget {
        issue_id: issue,
        limit_micro_usd: 1_000_000,
    };
    for status in ["failed", "blocked", "cancelled", "interrupted", "lost"] {
        let session = rsid_store::test_support::make_test_session();
        store.insert_session(&session).unwrap();
        store.conn.execute(
            "INSERT INTO topology_node_attempts(id,execution_id,node_id,iteration,attempt_no,node_kind,status,dedup_key,session_id,input_json,created_at,updated_at) VALUES(?1,?2,?1,0,1,?3,?4,?1,?5,'{}',?6,?6)",
            params![Uuid::new_v4().to_string(), execution.to_string(), node_kind, status, session.id.to_string(), now],
        ).unwrap();
        assert!(
            store
                .ticket_budget_members(&budget)
                .unwrap()
                .contains(&session.id.to_string()),
            "{node_kind} attempt with status {status} must remain a member"
        );
    }
}

#[test]
fn unsuccessful_session_attempt_remains_an_issue_budget_member_8999() {
    assert_unsuccessful_attempts_remain_issue_budget_members("session");
}

#[test]
fn unsuccessful_review_attempt_remains_an_issue_budget_member_8999() {
    assert_unsuccessful_attempts_remain_issue_budget_members("review");
}

#[test]
fn succeeded_review_attempt_remains_an_issue_budget_member_9002() {
    let store = Store::open_in_memory().unwrap();
    let project = rsid_store::store::d04_test_project_id();
    let issue = Uuid::new_v4();
    let execution = Uuid::new_v4();
    let session = rsid_store::test_support::make_test_session();
    store.insert_session(&session).unwrap();
    let now = "2026-10-30T00:00:00.000000000Z";
    store.conn.execute(
        "INSERT INTO issues(id,project_id,display_number,title,created_at,updated_at) VALUES(?1,?2,98765,'statement Issue',?3,?3)",
        params![issue.to_string(), project.to_string(), now],
    ).unwrap();
    store.conn.execute(
        "INSERT INTO topology_executions(id,topology_name_snapshot,workflow_id,definition_json,definition_digest,project_id,requested_by_kind,repo_root,base_commit,custody_plan_json,status,input_json,created_at,updated_at) VALUES(?1,'pipeline','wf','{}','d',?2,'manager','/tmp/repo','0000000000000000000000000000000000000000','{}','running',json_object('issue',json_object('display_number',98765,'project_id',?2)),?3,?3)",
        params![execution.to_string(), project.to_string(), now],
    ).unwrap();
    store.conn.execute(
        "INSERT INTO topology_node_attempts(id,execution_id,node_id,iteration,attempt_no,node_kind,status,dedup_key,session_id,input_json,created_at,updated_at) VALUES(?1,?2,'review',0,1,'review','succeeded',?1,?3,'{}',?4,?4)",
        params![Uuid::new_v4().to_string(), execution.to_string(), session.id.to_string(), now],
    ).unwrap();
    let budget = TicketBudget {
        issue_id: issue,
        limit_micro_usd: 1_000_000,
    };
    assert!(
        store
            .ticket_budget_members(&budget)
            .unwrap()
            .contains(&session.id.to_string())
    );
}

#[test]
fn succeeded_session_attempt_remains_an_issue_budget_member_9001() {
    let store = Store::open_in_memory().unwrap();
    let project = rsid_store::store::d04_test_project_id();
    let issue = Uuid::new_v4();
    let execution = Uuid::new_v4();
    let session = rsid_store::test_support::make_test_session();
    store.insert_session(&session).unwrap();
    let now = "2026-10-30T00:00:00.000000000Z";
    store.conn.execute(
        "INSERT INTO issues(id,project_id,display_number,title,created_at,updated_at) VALUES(?1,?2,98765,'statement Issue',?3,?3)",
        params![issue.to_string(), project.to_string(), now],
    ).unwrap();
    store.conn.execute(
        "INSERT INTO topology_executions(id,topology_name_snapshot,workflow_id,definition_json,definition_digest,project_id,requested_by_kind,repo_root,base_commit,custody_plan_json,status,input_json,created_at,updated_at) VALUES(?1,'pipeline','wf','{}','d',?2,'manager','/tmp/repo','0000000000000000000000000000000000000000','{}','running',json_object('issue',json_object('display_number',98765,'project_id',?2)),?3,?3)",
        params![execution.to_string(), project.to_string(), now],
    ).unwrap();
    store.conn.execute(
        "INSERT INTO topology_node_attempts(id,execution_id,node_id,iteration,attempt_no,node_kind,status,dedup_key,session_id,input_json,created_at,updated_at) VALUES(?1,?2,'implement',0,1,'session','succeeded',?1,?3,'{}',?4,?4)",
        params![Uuid::new_v4().to_string(), execution.to_string(), session.id.to_string(), now],
    ).unwrap();
    let budget = TicketBudget {
        issue_id: issue,
        limit_micro_usd: 1_000_000,
    };
    assert!(
        store
            .ticket_budget_members(&budget)
            .unwrap()
            .contains(&session.id.to_string())
    );
}

#[test]
fn session_attempt_of_a_settled_execution_remains_an_issue_budget_member_8994() {
    let store = Store::open_in_memory().unwrap();
    let project = rsid_store::store::d04_test_project_id();
    let issue = Uuid::new_v4();
    let execution = Uuid::new_v4();
    let now = "2026-10-30T00:00:00.000000000Z";
    store.conn.execute(
        "INSERT INTO issues(id,project_id,display_number,title,created_at,updated_at) VALUES(?1,?2,98765,'statement Issue',?3,?3)",
        params![issue.to_string(), project.to_string(), now],
    ).unwrap();
    store.conn.execute(
        "INSERT INTO topology_executions(id,topology_name_snapshot,workflow_id,definition_json,definition_digest,project_id,requested_by_kind,repo_root,base_commit,custody_plan_json,status,input_json,created_at,updated_at) VALUES(?1,'pipeline','wf','{}','d',?2,'manager','/tmp/repo','0000000000000000000000000000000000000000','{}','running',json_object('issue',json_object('display_number',98765,'project_id',?2)),?3,?3)",
        params![execution.to_string(), project.to_string(), now],
    ).unwrap();
    let sessions = [
        "succeeded",
        "failed",
        "blocked",
        "cancelled",
        "interrupted",
        "lost",
    ]
    .map(|attempt_status| {
        let session = rsid_store::test_support::make_test_session();
        store.insert_session(&session).unwrap();
        store.conn.execute(
            "INSERT INTO topology_node_attempts(id,execution_id,node_id,iteration,attempt_no,node_kind,status,dedup_key,session_id,input_json,created_at,updated_at) VALUES(?1,?2,?1,0,1,'session',?3,?1,?4,'{}',?5,?5)",
            params![Uuid::new_v4().to_string(), execution.to_string(), attempt_status, session.id.to_string(), now],
        ).unwrap();
        session.id.to_string()
    });
    let budget = TicketBudget {
        issue_id: issue,
        limit_micro_usd: 1_000_000,
    };
    for execution_status in ["succeeded", "failed", "cancelled", "blocked"] {
        store
            .conn
            .execute(
                "UPDATE topology_executions SET status=?2 WHERE id=?1",
                params![execution.to_string(), execution_status],
            )
            .unwrap();
        let members = store.ticket_budget_members(&budget).unwrap();
        for session in &sessions {
            assert!(
                members.contains(session),
                "session {session} must remain a member of a {execution_status} execution"
            );
        }
    }
}

#[test]
fn only_the_exact_pending_call_is_exempt_from_the_unsettled_call_guard() {
    let store = Store::open_in_memory().unwrap();
    let session = rsid_store::test_support::make_test_session();
    store.insert_session(&session).unwrap();
    let pending = Uuid::new_v4();
    let other = Uuid::new_v4();
    for id in [pending, other] {
        store
            .conn
            .execute(
                "INSERT INTO model_invocations(id,purpose,invocation_kind,foreground,paid_risk,
             admission_status,status,trigger_source,session_id,created_at)
             VALUES(?1,'session.harness.turn','session_lifecycle','foreground','paid_capable',
              'admitted','running','budget_test',?2,'2026-10-30T00:00:00.000000000Z')",
                params![id.to_string(), session.id.to_string()],
            )
            .unwrap();
    }
    assert!(
        store
            .ticket_session_has_unsettled_call(session.id, pending)
            .unwrap()
    );
    store
        .conn
        .execute(
            "UPDATE model_invocations SET status='completed',estimated_cost_usd=0.01 WHERE id=?1",
            [other.to_string()],
        )
        .unwrap();
    assert!(
        !store
            .ticket_session_has_unsettled_call(session.id, pending)
            .unwrap()
    );
    assert!(
        store
            .ticket_session_has_unsettled_call(session.id, other)
            .unwrap()
    );
    store
        .record_ticket_budget_stop(session.id, COST_UNKNOWN)
        .unwrap();
    assert_eq!(
        store
            .get_session(session.id)
            .unwrap()
            .unwrap()
            .stop_reason
            .as_deref(),
        Some(COST_UNKNOWN)
    );
}

#[test]
fn session_ticket_budgets_drives_from_the_session_ancestry() {
    let store = Store::open_in_memory().unwrap();
    let mut stmt = store
        .conn
        .prepare(&format!("EXPLAIN QUERY PLAN {SESSION_TICKET_BUDGETS_SQL}"))
        .unwrap();
    let plan = stmt
        .query_map(params!["a", "b"], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<std::result::Result<Vec<_>, _>>()
        .unwrap();
    let ledger_searches = plan
        .iter()
        .filter(|step| {
            ["a", "x", "i", "o"]
                .iter()
                .any(|alias| step.starts_with(&format!("SEARCH {alias} ")))
        })
        .count();
    assert_eq!(ledger_searches, 9, "{plan:#?}");
    assert!(
        plan.iter()
            .any(|step| step.starts_with("SEARCH r USING INDEX manager_review_assignments_action")),
        "{plan:#?}"
    );
    assert!(
        plan.iter().any(|step| step
            == "SEARCH o USING INDEX harness_manager_v2_operation_lifecycle_target (target_session_id=?)"),
        "{plan:#?}"
    );
    assert!(
        plan.iter()
            .any(|step| step.contains("issue_board_operation_binding")),
        "{plan:#?}"
    );
}

/// A parent chain of `len` sessions, returning the leaf.
fn ancestry_chain(store: &Store, len: usize) -> Uuid {
    let mut leaf = None;
    for _ in 0..len {
        let mut session = rsid_store::test_support::make_test_session();
        session.id = Uuid::new_v4();
        session.parent_id = leaf;
        store.insert_session(&session).unwrap();
        leaf = Some(session.id);
    }
    leaf.unwrap()
}

/// A lifecycle operation in its own project, unreachable from any test chain.
fn journal_unrelated_operation(store: &Store, kind: &str, issue_binding: &str) {
    let now = chrono::Utc::now();
    let project = Uuid::new_v4();
    store
        .insert_project(&rsi_common::types::Project {
            id: project,
            name: project.to_string(),
            path: None,
            description: None,
            color: rsi_common::types::Project::DEFAULT_COLOR.into(),
            context_files: None,
            created_at: now,
            updated_at: now,
        })
        .unwrap();
    let manager = ancestry_chain(store, 1);
    store
        .conn
        .execute(
            "INSERT INTO harness_manager_v2_operations(id,project_id,manager_session_id,
             scope_version,policy_version,idempotency_key,fingerprint,kind,payload_json,state,
             not_before,created_at,updated_at)
             VALUES(?1,?2,?3,1,0,?1,'fingerprint',?4,json_object('issue_binding',json(?5)),
              'queued','2026-10-30T00:00:00.000000000Z','2026-10-30T00:00:00.000000000Z',
              '2026-10-30T00:00:00.000000000Z')",
            params![
                Uuid::new_v4().to_string(),
                project.to_string(),
                manager.to_string(),
                kind,
                issue_binding
            ],
        )
        .unwrap();
}

fn assert_cost_unknown(result: Result<Vec<TicketBudget>>) {
    match result {
        Err(DaemonError::PolicyDenied(code)) => assert_eq!(code, COST_UNKNOWN),
        other => panic!("expected {COST_UNKNOWN}, got {other:?}"),
    }
}

#[test]
fn over_the_ancestry_cap_with_no_budget_anywhere_is_unbudgeted() {
    let store = Store::open_in_memory().unwrap();
    let leaf = ancestry_chain(&store, 200);
    // A null budget and a budget on another operation kind are not lifecycle
    // policy: neither arm of the walk would ever return them.
    journal_unrelated_operation(
        &store,
        "lifecycle_action",
        r#"{"issue_id":"a","ticket_budget":null}"#,
    );
    journal_unrelated_operation(&store, "other", r#"{"ticket_budget":{"limit":1}}"#);
    assert_eq!(store.session_ticket_budgets(leaf, None).unwrap(), vec![]);
    // The launch-admission `parent` seeds the same walk.
    assert_eq!(
        store
            .session_ticket_budgets(Uuid::new_v4(), Some(leaf))
            .unwrap(),
        vec![]
    );
}

#[test]
fn over_the_ancestry_cap_any_budget_anywhere_refuses() {
    let store = Store::open_in_memory().unwrap();
    let leaf = ancestry_chain(&store, 200);
    let budget = TicketBudget {
        issue_id: Uuid::new_v4(),
        limit_micro_usd: 1_000_000,
    };
    // No target session and no Issue id: reachable by neither arm's join, so
    // only the ledger-wide check can see it.
    journal_unrelated_operation(
        &store,
        "lifecycle_action",
        &serde_json::json!({ "ticket_budget": budget }).to_string(),
    );
    assert_cost_unknown(store.session_ticket_budgets(leaf, None));
}

#[test]
fn over_the_ancestry_cap_a_malformed_budget_refuses() {
    for malformed in [r#""garbage""#, "7", "false", "{}", "[]"] {
        let store = Store::open_in_memory().unwrap();
        let leaf = ancestry_chain(&store, 200);
        journal_unrelated_operation(
            &store,
            "lifecycle_action",
            &format!(r#"{{"ticket_budget":{malformed}}}"#),
        );
        assert_cost_unknown(store.session_ticket_budgets(leaf, None));
    }
}

#[test]
fn at_the_ancestry_cap_an_unrelated_budget_does_not_apply() {
    let store = Store::open_in_memory().unwrap();
    // 128 sessions is a complete walk, so the ledger-wide check must not run:
    // this malformed row would refuse if it did.
    let complete = ancestry_chain(&store, 128);
    journal_unrelated_operation(&store, "lifecycle_action", r#"{"ticket_budget":"garbage"}"#);
    assert_eq!(
        store.session_ticket_budgets(complete, None).unwrap(),
        vec![]
    );
    // One session more truncates, and the same row now refuses.
    let truncated = ancestry_chain(&store, 129);
    assert_cost_unknown(store.session_ticket_budgets(truncated, None));
}

/// #5835: while the ancestry walk runs it is named as the active statement, so
/// a watchdog trip or slow-hold record mid-query says Q02, not just a Rust
/// site.
#[test]
fn the_ancestry_walk_is_named_as_the_active_statement_while_it_runs() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let mut store = Store::open_in_memory().unwrap();
    let named = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&named);
    store
        .conn
        .progress_handler(
            1,
            Some(move || {
                if rsid_core::store_query::active().map(|query| query.id)
                    == Some(QueryId::Q02TicketBudgetAncestry)
                {
                    seen.store(true, Ordering::Relaxed);
                }
                false
            }),
        )
        .unwrap();
    let budgets = store
        .session_ticket_budgets(Uuid::new_v4(), Some(Uuid::new_v4()))
        .unwrap();
    store
        .conn
        .progress_handler(0, None::<fn() -> bool>)
        .unwrap();
    assert!(budgets.is_empty());
    assert!(
        named.load(Ordering::Relaxed),
        "Q02 was not the active statement during the walk"
    );
}

#[test]
fn over_the_ancestry_cap_a_run_recorded_budget_refuses() {
    let store = Store::open_in_memory().unwrap();
    let leaf = ancestry_chain(&store, 200);
    let inputs = serde_json::json!({"ticket_budget": TicketBudget {
        issue_id: Uuid::new_v4(),
        limit_micro_usd: 1_000_000,
    }});
    store
        .conn
        .execute(
            "INSERT INTO topology_executions (id,topology_name_snapshot,workflow_id,definition_json,
             definition_digest,requested_by_kind,repo_root,base_commit,custody_plan_json,status,
             input_json,created_at,updated_at)
             VALUES (?1,'budget','wf','{}','d','manager','fixture',
              '0000000000000000000000000000000000000000','{}','succeeded',?2,
              '2026-10-30T00:00:00.000000000Z','2026-10-30T00:00:00.000000000Z')",
            params![Uuid::new_v4().to_string(), inputs.to_string()],
        )
        .unwrap();
    assert_cost_unknown(store.session_ticket_budgets(leaf, None));
}
