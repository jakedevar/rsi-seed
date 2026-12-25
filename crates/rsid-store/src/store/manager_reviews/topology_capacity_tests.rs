//! #1074 (hub #7239): a reviewer launch the manager policy refused for a slot
//! never uses up a topology review node's 64 assignments, and a held review can
//! read that gate without reserving anything.
//!
//! A topology review node re-asks for a reviewer after a capacity refusal. Each
//! ask reserves an assignment; a re-ask of the same commit supersedes the
//! refused row and clears its `failure_code`, so the refusal survives only in
//! the launch action's recorded outcome.
#![allow(clippy::unwrap_used)]

use super::independence_tests::{NODE, OPUS, launch, sonnet_author};
use super::*;
use crate::store::manager_ledger::tests::Fixture;
use rsi_common::types::{ReviewIndependence, SessionKind, SessionProvider};

const CAPACITY: &str = "manager_v2_concurrency_capacity";
const PROVIDER: &str = "manager_v2_provider_capacity";
const COMMIT: &str = "8888888888888888888888888888888888888888";

fn reserve(f: &Fixture, execution: Uuid, commit: &str) -> Result<Uuid> {
    f.store
        .manager_review_reserve_for_topology(&TopologyReviewRequest {
            execution_id: execution,
            attempt_id: Uuid::new_v4(),
            node_id: NODE.into(),
            execution_name: "issue-pipeline".into(),
            project_id: f.project,
            epic_id: f.epic,
            author_session_id: f.lead,
            source_commit: commit.into(),
            reviewer: launch(OPUS),
            query: "Review the change against its Issue".into(),
            previous_assignment: None,
            extra_contributors: Vec::new(),
            independence: ReviewIndependence::Model,
            closing: false,
        })
}

/// A launch action that ended `blocked` with `outcome` and `detail`, as the
/// manager policy gate settles a reviewer's launch.
fn blocked_launch(f: &Fixture, outcome: &str, detail: &str) -> Uuid {
    let config = f.store.get_harness_manager(f.project).unwrap().unwrap();
    let operation = f
        .store
        .seed_manager_action_with_context_for_test(
            &config,
            ManagerActionV2::CreateSession {
                required_mcp_connectors: None,
                build_free: false,
                evidence_only: None,
                issue: None,
                parent_id: f.epic,
                kind: SessionKind::Task,
                query: "review".into(),
                sandbox_source: None,
                launch: launch(OPUS),
            },
            ManagerActionStateV2::Blocked,
            None,
            config.manager_session_id,
        )
        .unwrap();
    f.store
        .conn
        .execute(
            "UPDATE harness_manager_v2_operations
                SET outcome_json=json_set(outcome_json,'$.outcome',?2,'$.outcome_detail',?3)
              WHERE id=?1",
            params![operation.to_string(), outcome, detail],
        )
        .unwrap();
    operation
}

/// End `assignment` as the reconciler does when its launch action was blocked:
/// `failed` with the action's outcome as the code, never a model invocation.
fn fail_launch(f: &Fixture, assignment: Uuid, code: &str, detail: &str) {
    let operation = blocked_launch(f, code, detail);
    f.store
        .conn
        .execute(
            "UPDATE manager_review_assignments
                SET state='failed',failure_code=?2,action_operation_id=?3,
                    row_version=row_version+1,updated_at=?4,terminal_at=?4
              WHERE assignment_id=?1 AND state='reserved'",
            params![assignment.to_string(), code, operation.to_string(), now()],
        )
        .unwrap();
}

fn assignment_count(f: &Fixture) -> i64 {
    f.store
        .conn
        .query_row(
            "SELECT count(*) FROM manager_review_assignments",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

/// The rows the round policy reads for the node.
fn window(f: &Fixture, execution: Uuid) -> usize {
    f.store
        .review_attempt_rows(
            f.project,
            f.epic,
            &topology_review_work_key(execution, NODE),
            1,
        )
        .unwrap()
        .len()
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn capacity_refused_never_launched_assignments_do_not_use_up_the_limit_7239() {
    let f = sonnet_author();
    let execution = Uuid::new_v4();
    // Past the 64: each re-ask of the same commit supersedes the refused row.
    for round in 0..70 {
        let assignment = reserve(&f, execution, COMMIT)
            .unwrap_or_else(|error| panic!("re-ask {round} refused: {error}"));
        let (code, detail) = if round % 2 == 0 {
            (
                "manager_v2_lifecycle_unconfirmed",
                format!(
                    "Policy denied: Invalid parameter: {CAPACITY}: active_sessions=2 max_active_sessions=2 counted=[]"
                ),
            )
        } else {
            (
                "manager_v2_lifecycle_unconfirmed",
                format!("Policy denied: Invalid parameter: {PROVIDER}"),
            )
        };
        fail_launch(&f, assignment, code, &detail);
    }
    assert_eq!(assignment_count(&f), 70, "the rows are kept for audit");
    assert_eq!(
        window(&f, execution),
        70,
        "the round policy still reads every row, so no neighbour changes how it counts"
    );
    // The node still gets its reviewer once a slot frees.
    let assignment = reserve(&f, execution, COMMIT).unwrap();
    assert_eq!(assignment_count(&f), 71);
    assert_eq!(window(&f, execution), 71);
    let state: String = f
        .store
        .conn
        .query_row(
            "SELECT state FROM manager_review_assignments WHERE assignment_id=?1",
            [assignment.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "reserved");
}

/// A row that failed with the capacity code itself (an action `blocked` with
/// the bare code) is exempt while it is still `failed`.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn a_failed_row_with_the_bare_capacity_code_is_exempt_7239() {
    let f = sonnet_author();
    let execution = Uuid::new_v4();
    let template = reserve(&f, execution, COMMIT).unwrap();
    fail_launch(&f, template, CAPACITY, "");
    // Sixty-five more rows of other commits, all `failed` with the bare code.
    for round in 1..66 {
        f.store
            .conn
            .execute(
                "INSERT INTO manager_review_assignments(assignment_id,project_id,epic_id,
                     manager_session_id,scope_version,work_key,spec_revision,author_session_id,
                     source_sha,state,row_version,request_json,request_fingerprint,created_at,
                     updated_at,terminal_at,failure_code)
                 SELECT ?2,project_id,epic_id,manager_session_id,scope_version,work_key,
                     spec_revision,author_session_id,?3,state,row_version,request_json,
                     request_fingerprint,created_at,updated_at,terminal_at,failure_code
                   FROM manager_review_assignments WHERE assignment_id=?1",
                params![
                    template.to_string(),
                    Uuid::new_v4().to_string(),
                    format!("{round:040x}")
                ],
            )
            .unwrap();
    }
    assert_eq!(assignment_count(&f), 66);
    assert!(reserve(&f, execution, COMMIT).is_ok());
}

/// Nothing else is exempt: sixty-four assignments that ended any other way
/// still end the node's asks, whether the row is `failed` or was superseded.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn every_other_failed_assignment_still_counts_toward_the_limit_7239() {
    let f = sonnet_author();
    let execution = Uuid::new_v4();
    for round in 0..64 {
        let assignment = reserve(&f, execution, COMMIT)
            .unwrap_or_else(|error| panic!("ask {round} refused: {error}"));
        fail_launch(
            &f,
            assignment,
            "manager_review_reviewer_unavailable_launch_failed",
            "Policy denied: Invalid parameter: manager_v2_launch_not_granted",
        );
    }
    assert_eq!(assignment_count(&f), 64);
    assert_eq!(window(&f, execution), 64);
    let error = reserve(&f, execution, COMMIT).unwrap_err().to_string();
    assert!(error.contains("manager_review_assignment_limit"), "{error}");
    assert_eq!(assignment_count(&f), 64);
}

/// The limit is one number over both kinds: exempt rows do not add to it and
/// the rest still reach it.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn capacity_rows_neither_add_to_nor_hide_the_counted_rows_7239() {
    let f = sonnet_author();
    let execution = Uuid::new_v4();
    for round in 0..63 {
        let assignment = reserve(&f, execution, COMMIT).unwrap();
        let code = if round % 3 == 0 {
            "manager_review_reviewer_unavailable_launch_failed"
        } else {
            "manager_v2_lifecycle_unconfirmed"
        };
        let detail = if round % 3 == 0 {
            "no session".to_owned()
        } else {
            format!("Policy denied: Invalid parameter: {CAPACITY}")
        };
        fail_launch(&f, assignment, code, &detail);
    }
    // 21 rows count, 42 are exempt: 63 rows, yet below the limit of 64.
    assert_eq!(assignment_count(&f), 63);
    assert_eq!(window(&f, execution), 63);
    assert!(reserve(&f, execution, COMMIT).is_ok());
}

/// Fill the cap `policy` sets: the author is the one counted worker.
fn at_cap(policy: ManagerPolicyV2) -> Fixture {
    let f = sonnet_author();
    f.store
        .update_session_status(f.lead, SessionStatus::Running)
        .unwrap();
    f.store
        .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
            project_id: f.project,
            expected_scope_version: 1,
            expected_policy_version: 2,
            idempotency_key: "cap".into(),
            policy: ManagerPolicyV2 {
                mode: ManagerOperatingModeV2::Execute,
                capabilities: vec![
                    ManagerCapabilityV2::WorkPlan,
                    ManagerCapabilityV2::SessionCreate,
                ],
                allowed_launches: vec![launch(OPUS)],
                ..policy
            },
        })
        .unwrap();
    f
}

/// The probe is the policy gate's own answer to a reviewer's launch, and a
/// read: it reports the cap that is full and writes no row.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn the_launch_gate_probe_names_a_full_cap_and_writes_nothing_7239() {
    let f = at_cap(ManagerPolicyV2 {
        max_active_sessions: 1,
        ..Default::default()
    });
    let before = f.store.conn.total_changes();
    let refusal = f
        .store
        .topology_review_launch_gate(f.project, &launch(OPUS))
        .unwrap_err()
        .to_string();
    assert!(refusal.contains(CAPACITY), "{refusal}");
    assert_eq!(
        f.store.conn.total_changes(),
        before,
        "a probe writes nothing"
    );
    assert_eq!(assignment_count(&f), 0);

    // The author's slot frees: the same probe passes, still without a write.
    f.store
        .update_session_status(f.lead, SessionStatus::Completed)
        .unwrap();
    let before = f.store.conn.total_changes();
    f.store
        .topology_review_launch_gate(f.project, &launch(OPUS))
        .unwrap();
    assert_eq!(f.store.conn.total_changes(), before);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn the_launch_gate_probe_names_a_full_provider_cap_7239() {
    // The fixture's author is a running Codex session: it fills the one Codex
    // slot, while the project's total cap of four is far from full.
    let codex = ManagerLaunchChoiceV2 {
        provider: SessionProvider::Codex,
        model: "fixture".into(),
        effort: None,
    };
    let f = at_cap(ManagerPolicyV2 {
        max_active_sessions: 4,
        provider_limits: vec![ManagerProviderLimitV2 {
            provider: SessionProvider::Codex,
            max_active: 1,
        }],
        ..Default::default()
    });
    let refusal = f
        .store
        .topology_review_launch_gate(f.project, &codex)
        .unwrap_err()
        .to_string();
    assert!(refusal.contains(PROVIDER), "{refusal}");
    assert!(!refusal.contains(CAPACITY), "{refusal}");
    // Another provider's reviewer is not held by the Codex cap.
    f.store
        .topology_review_launch_gate(
            f.project,
            &ManagerLaunchChoiceV2 {
                provider: SessionProvider::OpenRouter,
                model: "z-ai/glm-5.3-flashx".into(),
                effort: None,
            },
        )
        .unwrap();
}

/// A project with no manager ledger has no cap to refuse by.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn the_launch_gate_probe_passes_a_project_without_a_manager_7239() {
    let f = sonnet_author();
    f.store
        .topology_review_launch_gate(Uuid::new_v4(), &launch(OPUS))
        .unwrap();
}

fn set_claude_circuit(
    f: &Fixture,
    state: &str,
    source: &str,
    probe_after_secs: i64,
    lease_age: Option<i64>,
) {
    use rsi_common::model_control::{BudgetScopeKind, ModelCircuitStatus};
    let at = |secs: i64| {
        (chrono::Utc::now() + chrono::Duration::seconds(secs)) // test-host-dependencies: allow the circuit cooldown and probe lease read the live clock
            .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true) // test-host-dependencies: allow the circuit cooldown and probe lease read the live clock
    };
    let circuit = ModelCircuitStatus {
        scope_kind: BudgetScopeKind::Provider,
        scope_id: Some("claude".into()),
        state: state.into(),
        reason: "quota".into(),
        error_class: Some("quota".into()),
        source: source.into(),
        opened_at: Some(at(-600)),
        updated_at: at(-600),
        reset_at: None,
        cooldown_secs: Some(300),
        probe_after: Some(at(probe_after_secs)),
        trip_count: 1,
        transient_failure_count: 0,
        transient_window_started_at: None,
        probe_invocation_id: lease_age.map(|_| Uuid::new_v4()),
        probe_lease_started_at: lease_age.map(|age| at(-age)),
    };
    f.store
        .set_daemon_setting(
            crate::store::model_control::KEY_MODEL_CONTROL_CIRCUITS,
            &serde_json::to_string(&[circuit]).unwrap(),
        )
        .unwrap();
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn a_held_review_ticks_through_an_open_provider_circuit_without_a_launch_9227() {
    let f = sonnet_author();
    set_claude_circuit(&f, "open", "automatic_trip", 300, None);
    let before = f.store.conn.total_changes();
    for _ in 0..5 {
        let refusal = f
            .store
            .topology_review_launch_gate(f.project, &launch(OPUS))
            .unwrap_err()
            .to_string();
        assert!(refusal.contains("provider circuit is open"), "{refusal}");
    }
    assert_eq!(
        f.store.conn.total_changes(),
        before,
        "a held tick writes nothing"
    );
    assert_eq!(assignment_count(&f), 0, "no held tick allocates a reviewer");
    let circuits = f.store.list_model_circuits().unwrap();
    assert_eq!(circuits[0].state, "open");
    assert!(
        circuits[0].probe_invocation_id.is_none(),
        "the probe is never claimed by a read"
    );

    set_claude_circuit(&f, "open", "operator", -10, None);
    assert!(
        f.store
            .topology_review_launch_gate(f.project, &launch(OPUS))
            .is_err(),
        "an operator-opened circuit holds past its probe time"
    );
    set_claude_circuit(&f, "half_open", "automatic_trip", -10, Some(5));
    assert!(
        f.store
            .topology_review_launch_gate(f.project, &launch(OPUS))
            .is_err(),
        "a live probe lease holds the review"
    );

    set_claude_circuit(&f, "open", "automatic_trip", -10, None);
    f.store
        .topology_review_launch_gate(f.project, &launch(OPUS))
        .unwrap();
    assert_eq!(
        f.store.list_model_circuits().unwrap()[0].state,
        "open",
        "the readiness read leaves the probe for the launch"
    );
    reserve(&f, Uuid::new_v4(), COMMIT).unwrap();
    assert_eq!(assignment_count(&f), 1);
}
