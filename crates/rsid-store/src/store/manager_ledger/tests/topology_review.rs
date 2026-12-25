//! #1641 S1b: a topology review node's requests on the project manager's
//! ledger.
#![allow(clippy::unwrap_used, clippy::too_many_lines)]

use super::issue_541_tests::{
    enable_review_policy, enable_review_policy_launches, fail_review, submit_review,
};
use super::*;
use crate::store::manager_reviews::{
    REVIEW_NO_MANAGER_LEDGER, TOPOLOGY_ONCALL_ACCEPTANCE, TopologyExtraRound,
    TopologyExtraRoundQuery, TopologyOncallAcceptance, TopologyReviewOutcome,
    TopologyReviewRequest, TopologyReviewWorkSettled, topology_review_work_key,
};
use crate::store::sandbox_custody::{CustodyCause, NewCustodyRoot, SessionCustodyBinding};
use rsi_common::types::{ReviewIndependence, SandboxCleanupState, SandboxKind, SessionProvider};

const NODE: &str = "Review";

fn author_is_openai(f: &Fixture) {
    f.store
        .conn
        .execute(
            "UPDATE sessions SET model='gpt-6-sol' WHERE id=?1",
            [f.lead.to_string()],
        )
        .unwrap();
}

fn reviewer(provider: SessionProvider, model: &str) -> ManagerLaunchChoiceV2 {
    ManagerLaunchChoiceV2 {
        provider,
        model: model.into(),
        effort: None,
    }
}

fn topology_request(
    f: &Fixture,
    execution_id: Uuid,
    commit: &str,
    reviewer: ManagerLaunchChoiceV2,
) -> TopologyReviewRequest {
    TopologyReviewRequest {
        execution_id,
        attempt_id: Uuid::new_v4(),
        node_id: NODE.into(),
        execution_name: "slice".into(),
        project_id: f.project,
        epic_id: f.epic,
        author_session_id: f.lead,
        source_commit: commit.into(),
        reviewer,
        query: "Review the change against its task".into(),
        previous_assignment: None,
        extra_contributors: Vec::new(),
        independence: ReviewIndependence::VendorFamily,
        closing: false,
    }
}

fn claude() -> ManagerLaunchChoiceV2 {
    reviewer(SessionProvider::Claude, "claude-sonnet-5")
}

fn assignment_row(f: &Fixture, assignment: Uuid) -> (String, String, String, Value) {
    f.store
        .conn
        .query_row(
            "SELECT state,author_session_id,source_sha,request_json
               FROM manager_review_assignments WHERE assignment_id=?1",
            [assignment.to_string()],
            |row| {
                let json: String = row.get(3)?;
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    serde_json::from_str(&json).unwrap(),
                ))
            },
        )
        .unwrap()
}

fn events(f: &Fixture, kind: &str, key: &str) -> Vec<Value> {
    let mut statement = f
        .store
        .conn
        .prepare(
            "SELECT payload_json FROM harness_manager_v2_events
              WHERE kind=?1 AND record_key=?2 ORDER BY sequence",
        )
        .unwrap();
    statement
        .query_map(params![kind, key], |row| {
            let json: String = row.get(0)?;
            Ok(serde_json::from_str(&json).unwrap())
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn topology_review_reserve_creates_work_and_assignment_with_executor_actor() {
    let f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let execution = Uuid::new_v4();
    let sha = "a".repeat(40);
    let request = topology_request(&f, execution, &sha, claude());
    let assignment = f
        .store
        .manager_review_reserve_for_topology(&request)
        .unwrap();

    // The Work is the review node's, owned by the Epic, bound to the author
    // and the pinned commit.
    let config = f.store.get_harness_manager(f.project).unwrap().unwrap();
    let key = topology_review_work_key(execution, NODE);
    assert_eq!(key, format!("topology:{execution}:{NODE}"));
    let (_, work) = f.store.manager_v2_work(&config, &key).unwrap();
    assert_eq!(work.epic_id, f.epic);
    assert_eq!(work.source_session_id, Some(f.lead));
    assert_eq!(work.source_commit.as_deref(), Some(sha.as_str()));
    assert_eq!(work.risk_tier, ManagerWorkRiskTierV2::Tier1);

    // The assignment is a normal reserved DB-native review of that commit,
    // tagged with the topology attempt that asked for it.
    let (state, author, source, stored) = assignment_row(&f, assignment);
    assert_eq!(state, "reserved");
    assert_eq!(author, f.lead.to_string());
    assert_eq!(source, sha);
    assert_eq!(stored["topology_attempt_id"], json!(request.attempt_id));
    assert_eq!(stored["requester_session_id"], json!(f.manager));
    assert_eq!(stored["launch"]["model"], "claude-sonnet-5");

    // The ledger events name the executor as the actor.
    let reserved = events(&f, "review_assignment", &assignment.to_string());
    assert_eq!(reserved.len(), 1);
    assert_eq!(reserved[0]["actor"]["kind"], "topology_executor");
    assert_eq!(reserved[0]["actor"]["execution_id"], json!(execution));
    assert_eq!(
        reserved[0]["actor"]["attempt_id"],
        json!(request.attempt_id)
    );
    let created = events(&f, "topology_review_work", &key);
    assert_eq!(created.len(), 1);
    assert_eq!(created[0]["actor"]["kind"], "topology_executor");

    // Asking again for the same attempt (a crash before the attempt recorded
    // the id) returns the same assignment instead of opening a second one.
    assert_eq!(
        f.store
            .manager_review_reserve_for_topology(&request)
            .unwrap(),
        assignment
    );
    let count: i64 = f
        .store
        .conn
        .query_row(
            "SELECT count(*) FROM manager_review_assignments WHERE work_key=?1",
            [&key],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);

    // The reviewer launches on the manager's own allocation path.
    assert!(
        f.store
            .allocate_manager_review_assignment(assignment)
            .unwrap()
    );
    assert_eq!(assignment_row(&f, assignment).0, "allocating");
    // Both reviewed pipeline starters allocate through this path. The fork
    // must name the accepted source, even while rolling is at another head.
    let context: String = f.store.conn.query_row(
        "SELECT c.payload_json FROM manager_review_assignments a JOIN harness_manager_v2_records c ON c.kind='lifecycle_context' AND c.record_key=a.action_operation_id WHERE a.assignment_id=?1",
        [assignment.to_string()], |row| row.get(0),
    ).unwrap();
    let context: Value = serde_json::from_str(&context).unwrap();
    assert_eq!(context["source"]["commit"], json!(sha));
    assert_eq!(context["source"]["historical_commit"], json!(true));
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn topology_review_refuses_same_family_reviewer() {
    let f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let execution = Uuid::new_v4();
    let request = topology_request(
        &f,
        execution,
        &"a".repeat(40),
        reviewer(SessionProvider::Codex, "gpt-6-sol"),
    );
    let error = f
        .store
        .manager_review_reserve_for_topology(&request)
        .unwrap_err()
        .to_string();
    assert!(error.contains("manager_review_family_conflict"), "{error}");
    // The refusal leaves nothing behind: no Work and no assignment.
    let config = f.store.get_harness_manager(f.project).unwrap().unwrap();
    let key = topology_review_work_key(execution, NODE);
    assert!(
        f.store
            .manager_v2_record(&config, "work", &key)
            .unwrap()
            .is_none()
    );
    let count: i64 = f
        .store
        .conn
        .query_row(
            "SELECT count(*) FROM manager_review_assignments",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 0);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn topology_review_without_a_manager_ledger_is_refused_with_its_typed_code() {
    let store = Store::open_in_memory().unwrap();
    let request = TopologyReviewRequest {
        execution_id: Uuid::new_v4(),
        attempt_id: Uuid::new_v4(),
        node_id: NODE.into(),
        execution_name: "slice".into(),
        project_id: Uuid::new_v4(),
        epic_id: Uuid::new_v4(),
        author_session_id: Uuid::new_v4(),
        source_commit: "a".repeat(40),
        reviewer: claude(),
        query: "Review".into(),
        previous_assignment: None,
        extra_contributors: Vec::new(),
        independence: ReviewIndependence::VendorFamily,
        closing: false,
    };
    let error = store
        .manager_review_reserve_for_topology(&request)
        .unwrap_err()
        .to_string();
    assert!(error.contains(REVIEW_NO_MANAGER_LEDGER), "{error}");
}

fn run_request(f: &Fixture, issue: bool, sha: &str) -> TopologyReviewRequest {
    let input = if issue {
        let issue = f
            .store
            .create_issue(&rsi_common::types::NewIssue {
                project_id: f.project,
                title: "run issue".into(),
                body: String::new(),
                priority: None,
                labels: Vec::new(),
                created_by_session_id: None,
                assignee: None,
                idea_id: None,
                source_event_id: None,
                source_finding_ref: None,
            })
            .unwrap();
        json!({"issue": {"project_id": f.project, "display_number": issue.display_number}})
    } else {
        json!({})
    };
    review_run(f, &input.to_string(), sha)
}

fn review_run(f: &Fixture, input: &str, sha: &str) -> TopologyReviewRequest {
    let execution = Uuid::new_v4();
    f.store
        .conn
        .execute(
            "INSERT INTO topology_executions (id,topology_name_snapshot,workflow_id,definition_json,definition_digest,project_id,requested_by_kind,repo_root,base_commit,custody_plan_json,status,input_json,created_at,updated_at)
             VALUES (?1,'slice','wf','{}','d',?2,'manager','/tmp/repo',?3,'{}','running',?4,?5,?5)",
            params![execution.to_string(), f.project.to_string(), sha, input, chrono::Utc::now().to_rfc3339()],
        )
        .unwrap();
    let request = topology_request(f, execution, sha, claude());
    insert_review_attempt(f, &request, 0);
    request
}

fn insert_review_attempt(f: &Fixture, request: &TopologyReviewRequest, iteration: i64) {
    f.store
        .conn
        .execute(
            "INSERT INTO topology_node_attempts (id,execution_id,node_id,iteration,attempt_no,node_kind,status,dedup_key,input_json,created_at,updated_at)
             VALUES (?1,?2,?3,?4,1,'review','running',?1,'{}',?5,?5)",
            params![request.attempt_id.to_string(), request.execution_id.to_string(), request.node_id, iteration, chrono::Utc::now().to_rfc3339()],
        )
        .unwrap();
}

fn regrant(f: &Fixture, paused: bool, mode: ManagerOperatingModeV2) {
    let current = f
        .store
        .get_harness_manager_policy(f.project)
        .unwrap()
        .unwrap();
    let mut policy = current.policy.clone();
    policy.paused = paused;
    policy.mode = mode;
    f.store
        .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
            project_id: f.project,
            expected_scope_version: current.scope_version,
            expected_policy_version: current.row_version,
            idempotency_key: format!("regrant-{paused}-{mode:?}"),
            policy,
        })
        .unwrap();
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn a_paused_or_non_execute_grant_reserves_no_topology_review_8525() {
    let f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let sha = "a".repeat(40);
    for (paused, mode) in [
        (true, ManagerOperatingModeV2::Execute),
        (false, ManagerOperatingModeV2::Monitor),
    ] {
        regrant(&f, paused, mode);
        let error = f
            .store
            .manager_review_reserve_for_topology(&run_request(&f, true, &sha))
            .unwrap_err()
            .to_string();
        assert!(error.contains("manager_v2_policy_paused"), "{error}");
    }
    regrant(&f, false, ManagerOperatingModeV2::Execute);
    f.store
        .manager_review_reserve_for_topology(&run_request(&f, true, &sha))
        .unwrap();
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn a_non_issue_run_allocates_its_reviewer_only_through_the_live_seat_8525() {
    let f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let sha = "a".repeat(40);
    let assignment = f
        .store
        .manager_review_reserve_for_topology(&run_request(&f, false, &sha))
        .unwrap();
    f.store
        .update_session_status(f.manager, SessionStatus::Archived)
        .unwrap();
    let error = f
        .store
        .allocate_manager_review_assignment(assignment)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("manager_review_manager_unavailable"),
        "{error}"
    );
    assert_eq!(assignment_row(&f, assignment).0, "reserved");
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn a_run_naming_another_projects_issue_allocates_no_project_reviewer_8525() {
    allocates_no_project_reviewer_once_the_input_reads(&format!(
        "json_set(input_json,'$.issue.project_id','{}')",
        Uuid::new_v4()
    ));
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn a_run_naming_its_issue_by_a_string_number_allocates_no_project_reviewer_8525() {
    allocates_no_project_reviewer_once_the_input_reads(
        "json_set(input_json,'$.issue.display_number',CAST(json_extract(input_json,'$.issue.display_number') AS TEXT))",
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
fn allocates_no_project_reviewer_once_the_input_reads(input: &str) {
    let f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let sha = "a".repeat(40);
    let request = run_request(&f, true, &sha);
    f.store
        .conn
        .execute(
            &format!("UPDATE topology_executions SET input_json={input} WHERE id=?1"),
            [request.execution_id.to_string()],
        )
        .unwrap();
    let assignment = f
        .store
        .manager_review_reserve_for_topology(&request)
        .unwrap();
    f.store
        .update_session_status(f.manager, SessionStatus::Archived)
        .unwrap();
    let allocated = f.store.allocate_manager_review_assignment(assignment);
    assert!(
        matches!(&allocated, Err(error) if error.to_string().contains("manager_review_manager_unavailable")),
        "{allocated:?}"
    );
    assert_eq!(assignment_row(&f, assignment).0, "reserved");
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn a_topology_review_launches_its_reviewer_under_the_grant_with_no_seat_alive_8525() {
    let f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    f.store
        .update_session_status(f.manager, SessionStatus::Archived)
        .unwrap();
    let config = f.store.get_harness_manager(f.project).unwrap().unwrap();
    assert_eq!(config.current_session_id, None);
    let sha = "a".repeat(40);
    let assignment = f
        .store
        .manager_review_reserve_for_topology(&run_request(&f, true, &sha))
        .unwrap();
    assert_eq!(
        assignment_row(&f, assignment).3["requester_session_id"],
        json!(config.manager_session_id)
    );
    assert!(
        f.store
            .allocate_manager_review_assignment(assignment)
            .unwrap()
    );
    assert_eq!(assignment_row(&f, assignment).0, "allocating");
    let (origin, actor): (String, Option<String>) = f
        .store
        .conn
        .query_row(
            "SELECT json_extract(o.payload_json,'$.origin.origin'),o.actor_session_id
               FROM manager_review_assignments a
               JOIN harness_manager_v2_operations o ON o.id=a.action_operation_id
              WHERE a.assignment_id=?1",
            [assignment.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((origin.as_str(), actor), ("project", None));
    let claim = f
        .store
        .claim_manager_action(Uuid::new_v4())
        .unwrap()
        .unwrap();
    assert_eq!(claim.operation.project_id, f.project);
    assert!(claim.operation.receipt.target_session_id.is_some());
}

fn reserve_same_sha_replacement(f: &Fixture, sha: &str, producer: bool) -> (Uuid, Uuid) {
    let first_request = run_request(f, true, sha);
    if producer {
        f.store
            .conn
            .execute(
                "INSERT INTO topology_node_attempts (id,execution_id,node_id,iteration,attempt_no,node_kind,status,dedup_key,input_json,result_commit,created_at,updated_at)
                 VALUES (?1,?2,'Implement',0,1,'session','succeeded',?1,'{}',?3,?4,?4)",
                params![
                    Uuid::new_v4().to_string(),
                    first_request.execution_id.to_string(),
                    sha,
                    chrono::Utc::now().to_rfc3339()
                ],
            )
            .unwrap();
    }
    let first = f
        .store
        .manager_review_reserve_for_topology(&first_request)
        .unwrap();
    assert!(f.store.allocate_manager_review_assignment(first).unwrap());
    let mut second_request = first_request.clone();
    second_request.attempt_id = Uuid::new_v4();
    f.store
        .conn
        .execute(
            "INSERT INTO topology_node_attempts (id,execution_id,node_id,iteration,attempt_no,node_kind,status,dedup_key,input_json,created_at,updated_at)
             VALUES (?1,?2,?3,0,2,'review','running',?1,'{}',?4,?4)",
            params![
                second_request.attempt_id.to_string(),
                second_request.execution_id.to_string(),
                second_request.node_id,
                chrono::Utc::now().to_rfc3339()
            ],
        )
        .unwrap();
    let second = f
        .store
        .manager_review_reserve_for_topology(&second_request)
        .unwrap();
    let (state, retry_of): (String, Option<String>) = f
        .store
        .conn
        .query_row(
            "SELECT state,json_extract(request_json,'$.infra_retry_of')
               FROM manager_review_assignments WHERE assignment_id=?1",
            [second.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(state, "reserved");
    assert_eq!(retry_of, None);
    assert_eq!(assignment_row(f, first).0, "superseded");
    (first, second)
}

/// #9264: a fresh-attempt replacement of the same commit proves its source again and refuses without a proof.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn a_same_sha_topology_replacement_proves_its_source_again_9264() {
    let f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let sha = "a".repeat(40);
    let (_, second) = reserve_same_sha_replacement(&f, &sha, true);

    let error = f
        .store
        .allocate_manager_review_assignment(second)
        .unwrap_err()
        .to_string();
    assert!(error.contains("manager_review_source_changed"), "{error}");
    assert_eq!(assignment_row(&f, second).0, "reserved");
}

/// #9316: a commit no session node of the execution produced keeps the historical-source launch.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn a_same_sha_replacement_without_a_producing_node_launches_from_the_historical_source_9316() {
    let f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let sha = "a".repeat(40);
    let (_, second) = reserve_same_sha_replacement(&f, &sha, false);

    assert!(f.store.allocate_manager_review_assignment(second).unwrap());
    assert_eq!(assignment_row(&f, second).0, "allocating");
}

/// #9316: a superseded row of another execution with the same commit does not make this review a replacement.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn a_superseded_row_of_another_execution_is_not_a_same_commit_replacement_9316() {
    let f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let sha = "a".repeat(40);
    let (first, second) = reserve_same_sha_replacement(&f, &sha, true);
    let other = review_run(&f, "{}", &sha);
    f.store
        .conn
        .execute_batch(
            "DROP TRIGGER manager_review_assignments_v121_identity_immutable;
             DROP TRIGGER manager_review_assignments_v121_forward;",
        )
        .unwrap();
    f.store
        .conn
        .execute(
            "UPDATE manager_review_assignments
                SET request_json=json_set(request_json,'$.topology_attempt_id',?2)
              WHERE assignment_id=?1",
            params![first.to_string(), other.attempt_id.to_string()],
        )
        .unwrap();

    assert!(f.store.allocate_manager_review_assignment(second).unwrap());
    assert_eq!(assignment_row(&f, second).0, "allocating");
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn topology_review_delta_round_carries_revised_source() {
    let f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let execution = Uuid::new_v4();
    let first_sha = "a".repeat(40);
    let first = f
        .store
        .manager_review_reserve_for_topology(&topology_request(&f, execution, &first_sha, claude()))
        .unwrap();
    // Round one asks for changes with one blocking finding.
    submit_review(&f, first);
    let receipt: String = f
        .store
        .conn
        .query_row(
            "SELECT receipt_id FROM manager_review_receipts WHERE assignment_id=?1",
            [first.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    f.store
        .conn
        .execute(
            "INSERT INTO manager_review_findings
               (receipt_id,finding_key,severity,summary,location,blocking)
             VALUES(?1,'missing-test','error','No test asserts the intent','src/lib.rs:7',1)",
            [receipt],
        )
        .unwrap();
    let outcome = f.store.topology_review_outcome(first).unwrap();
    let TopologyReviewOutcome::ChangesRequested { findings } = outcome else {
        panic!("expected changes requested, got {outcome:?}");
    };
    assert_eq!(findings.len(), 1);
    assert!(findings[0].contains("missing-test"), "{findings:?}");
    assert!(
        findings[0].contains("No test asserts the intent"),
        "{findings:?}"
    );

    // Round two reviews the fix node's commit: a different session authored
    // it, and the previous round's finding is the delta to resolve.
    let mut fixer = f.store.get_session(f.lead).unwrap().unwrap();
    fixer.id = Uuid::new_v4();
    f.store.insert_session(&fixer).unwrap();
    let revised_sha = "b".repeat(40);
    let mut second = topology_request(&f, execution, &revised_sha, claude());
    second.previous_assignment = Some(first);
    second.extra_contributors = vec![fixer.id];
    let second_id = f
        .store
        .manager_review_reserve_for_topology(&second)
        .unwrap();

    let config = f.store.get_harness_manager(f.project).unwrap().unwrap();
    let key = topology_review_work_key(execution, NODE);
    let (_, work) = f.store.manager_v2_work(&config, &key).unwrap();
    assert_eq!(
        work.source_commit.as_deref(),
        Some(revised_sha.as_str()),
        "the Work follows the fix node's commit"
    );
    assert_eq!(work.source_session_id, Some(f.lead));
    let (state, _, source, stored) = assignment_row(&f, second_id);
    assert_eq!(state, "reserved");
    assert_eq!(source, revised_sha);
    assert_eq!(stored["delta_of"], json!(first));
    assert_eq!(stored["finding_keys"], json!(["missing-test"]));
    assert!(
        stored["contributor_session_ids"]
            .as_array()
            .unwrap()
            .contains(&json!(fixer.id)),
        "the fix session's family bars the reviewer too: {stored}"
    );
    let reserved = events(&f, "review_assignment", &second_id.to_string());
    assert_eq!(reserved[0]["previous_source_commit"], json!(first_sha));
    assert_eq!(reserved[0]["actor"]["kind"], "topology_executor");
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn topology_review_outcome_is_rederived_from_rows_every_time() {
    let f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let execution = Uuid::new_v4();
    let sha = "a".repeat(40);
    let assignment = f
        .store
        .manager_review_reserve_for_topology(&topology_request(&f, execution, &sha, claude()))
        .unwrap();
    assert_eq!(
        f.store.topology_review_outcome(assignment).unwrap(),
        TopologyReviewOutcome::Pending
    );
    // A reviewer that ended without a receipt is a typed, unusable verdict.
    fail_review(&f, assignment);
    assert_eq!(
        f.store.topology_review_outcome(assignment).unwrap(),
        TopologyReviewOutcome::Unsettled("manager_review_receipt_missing_final".into())
    );
    // The replacement assignment (a new topology attempt, same commit)
    // supersedes it; the old id now reads the replacement's state.
    let replacement = f
        .store
        .manager_review_reserve_for_topology(&topology_request(&f, execution, &sha, claude()))
        .unwrap();
    assert_ne!(replacement, assignment);
    assert_eq!(
        f.store.topology_review_outcome(assignment).unwrap(),
        TopologyReviewOutcome::Pending
    );
    submit_review(&f, replacement);
    assert!(matches!(
        f.store.topology_review_outcome(assignment).unwrap(),
        TopologyReviewOutcome::ChangesRequested { .. }
    ));
}

/// Drive `assignment` to an accepted, fully admitted receipt the way the
/// ordinary DB review does: allocation, the reviewer session with its own
/// custody, an invocation, the receipt, then completion.
fn accept_review(f: &mut Fixture, assignment: Uuid, sha: &str, complete: bool) {
    submit_accepted_receipt(f, assignment, sha, complete, Vec::new()).unwrap();
}

fn submit_accepted_receipt(
    f: &mut Fixture,
    assignment: Uuid,
    sha: &str,
    complete: bool,
    findings: Vec<ManagerReviewFindingV1>,
) -> crate::error::Result<()> {
    submit_receipt(
        f,
        assignment,
        sha,
        complete,
        ManagerReviewVerdictV1::Accepted,
        findings,
    )
}

fn submit_receipt(
    f: &mut Fixture,
    assignment: Uuid,
    sha: &str,
    complete: bool,
    verdict: ManagerReviewVerdictV1,
    findings: Vec<ManagerReviewFindingV1>,
) -> crate::error::Result<()> {
    assert!(
        f.store
            .allocate_synthetic_review_assignment(assignment)
            .unwrap()
    );
    let claim = f
        .store
        .claim_manager_action(Uuid::new_v4())
        .unwrap()
        .unwrap();
    let reviewer_id = claim.operation.receipt.target_session_id.unwrap();
    let custody_id = Uuid::new_v4();
    let invocation_id = Uuid::new_v4();
    let root = PathBuf::from(format!("/var/tmp/topology-review-{reviewer_id}"));
    let mut reviewer = test_session(reviewer_id, PathBuf::from("/var/tmp/ham-v2-fd23a414"));
    reviewer.project_id = Some(f.project);
    reviewer.parent_id = Some(f.epic);
    reviewer.session_kind = SessionKind::Research;
    reviewer.status = SessionStatus::Starting;
    reviewer.sandbox_kind = Some(SandboxKind::GitWorktree);
    reviewer.sandbox_root = Some(root.clone());
    reviewer.sandbox_branch = Some(format!("seed/{reviewer_id}"));
    reviewer.sandbox_cleanup_state = Some(SandboxCleanupState::Live);
    f.store
        .insert_session_with_custody(
            &reviewer,
            SessionCustodyBinding::New(NewCustodyRoot {
                custody_id,
                canonical_repo_dir: reviewer.working_dir.to_string_lossy().into_owned(),
                sandbox_root: root.to_string_lossy().into_owned(),
                sandbox_branch: reviewer.sandbox_branch.clone().unwrap(),
                repository_identity: "topology-review-fixture".into(),
                source_commit: sha.into(),
                cause: CustodyCause::FreshLaunch,
            }),
        )
        .unwrap();
    f.store
        .conn
        .execute(
            "INSERT INTO model_invocations
            (id,purpose,invocation_kind,foreground,paid_risk,admission_status,status,
             trigger_source,session_id,project_id,dedup_key,created_at)
         VALUES(?1,'session_continue','session_lifecycle','foreground','paid_capable',
                'admitted','running','manager-review-test',?2,?3,?4,?5)",
            params![
                invocation_id.to_string(),
                reviewer_id.to_string(),
                f.project.to_string(),
                format!("manager.action:{}", claim.id()),
                now()
            ],
        )
        .unwrap();
    f.store
        .set_session_model_invocation(reviewer_id, Some(invocation_id))
        .unwrap();
    f.store.commit_manager_created_session(&claim).unwrap();
    assert!(
        f.store
            .refresh_manager_review_assignment(assignment)
            .unwrap()
    );
    f.store
        .conn
        .execute(
            "UPDATE sessions SET model='claude-sonnet-5' WHERE id=?1",
            [reviewer_id.to_string()],
        )
        .unwrap();
    let submission = AgentSubmitReviewReceiptRequestV1 {
        assignment_id: assignment,
        verdict,
        findings,
        idempotency_key: format!("topology-receipt-{assignment}"),
    };
    let observed = f
        .store
        .prepare_manager_review_submission(reviewer_id, &submission)?;
    f.store
        .commit_manager_review_submission(reviewer_id, &submission, &observed)?;
    if complete {
        f.store
            .conn
            .execute(
                "UPDATE sessions SET status='Completed',updated_at=?2 WHERE id=?1",
                params![reviewer_id.to_string(), now()],
            )
            .unwrap();
        f.store
            .conn
            .execute(
                "UPDATE model_invocations SET status='completed',completed_at=?2 WHERE id=?1",
                params![invocation_id.to_string(), now()],
            )
            .unwrap();
    }
    Ok(())
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn topology_review_accepts_only_an_admitted_receipt_for_the_exact_commit() {
    let mut f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let sha = "a".repeat(40);
    let assignment = f
        .store
        .manager_review_reserve_for_topology(&topology_request(&f, Uuid::new_v4(), &sha, claude()))
        .unwrap();
    // The receipt is in, but the reviewer's invocation has not completed:
    // the verdict is not admissible yet, so the node keeps waiting.
    accept_review(&mut f, assignment, &sha, false);
    assert_eq!(
        f.store.topology_review_outcome(assignment).unwrap(),
        TopologyReviewOutcome::Pending
    );
    // Once the reviewer completes, the same rows yield the acceptance.
    let reviewer: String = f
        .store
        .conn
        .query_row(
            "SELECT reviewer_session_id FROM manager_review_assignments WHERE assignment_id=?1",
            [assignment.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    f.store
        .conn
        .execute(
            "UPDATE sessions SET status='Completed',updated_at=?2 WHERE id=?1",
            params![reviewer, now()],
        )
        .unwrap();
    f.store
        .conn
        .execute(
            "UPDATE model_invocations SET status='completed',completed_at=?2
              WHERE session_id=?1",
            params![reviewer, now()],
        )
        .unwrap();
    assert_eq!(
        f.store.topology_review_outcome(assignment).unwrap(),
        TopologyReviewOutcome::Accepted {
            reviewed_commit: sha,
            findings: Vec::new()
        }
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn topology_land_admission_needs_an_admitted_acceptance_of_the_exact_commit() {
    let mut f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let sha = "a".repeat(40);
    let assignment = f
        .store
        .manager_review_reserve_for_topology(&topology_request(&f, Uuid::new_v4(), &sha, claude()))
        .unwrap();
    // No verdict yet, then a receipt whose invocation has not completed: not
    // admitted, so nothing may be landed.
    assert!(!f.store.topology_land_admitted(assignment, &sha).unwrap());
    accept_review(&mut f, assignment, &sha, false);
    assert!(!f.store.topology_land_admitted(assignment, &sha).unwrap());
    f.store
        .conn
        .execute(
            "UPDATE sessions SET status='Completed',updated_at=?1
              WHERE id=(SELECT reviewer_session_id FROM manager_review_assignments
                         WHERE assignment_id=?2)",
            params![now(), assignment.to_string()],
        )
        .unwrap();
    f.store
        .conn
        .execute(
            "UPDATE model_invocations SET status='completed',completed_at=?1
              WHERE session_id=(SELECT reviewer_session_id FROM manager_review_assignments
                                 WHERE assignment_id=?2)",
            params![now(), assignment.to_string()],
        )
        .unwrap();
    assert!(f.store.topology_land_admitted(assignment, &sha).unwrap());
    // Any other commit is not what was accepted.
    assert!(
        !f.store
            .topology_land_admitted(assignment, &"b".repeat(40))
            .unwrap()
    );
    // The manager's scope moving after the acceptance withdraws admission
    // (the acceptance is tied to the scope version it was given under).
    f.store
        .conn
        .execute(
            "UPDATE harness_manager_scopes SET row_version=row_version+1 WHERE project_id=?1",
            [f.project.to_string()],
        )
        .unwrap();
    assert!(!f.store.topology_land_admitted(assignment, &sha).unwrap());
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn an_approved_independent_review_of_the_exact_commit_releases_the_hold_9144() {
    let mut f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let execution = Uuid::new_v4();
    let sha = "a".repeat(40);
    let assignment = f
        .store
        .manager_review_reserve_for_topology(&topology_request(&f, execution, &sha, claude()))
        .unwrap();
    assert!(
        !f.store
            .topology_review_releases_hold(execution, NODE, assignment, &sha)
            .unwrap()
    );
    accept_review(&mut f, assignment, &sha, true);
    assert!(
        f.store
            .topology_review_releases_hold(execution, NODE, assignment, &sha)
            .unwrap()
    );
    assert!(
        !f.store
            .topology_review_releases_hold(execution, NODE, assignment, &"b".repeat(40))
            .unwrap()
    );
    assert!(
        !f.store
            .topology_review_releases_hold(Uuid::new_v4(), NODE, assignment, &sha)
            .unwrap()
    );
    assert!(
        !f.store
            .topology_review_releases_hold(execution, "other_node", assignment, &sha)
            .unwrap()
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn a_review_that_asked_for_changes_releases_no_hold_9144() {
    let mut f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let execution = Uuid::new_v4();
    let sha = "a".repeat(40);
    let assignment = f
        .store
        .manager_review_reserve_for_topology(&topology_request(&f, execution, &sha, claude()))
        .unwrap();
    submit_receipt(
        &mut f,
        assignment,
        &sha,
        true,
        ManagerReviewVerdictV1::ChangesRequested,
        vec![blocking_finding("missing-test")],
    )
    .unwrap();
    assert!(
        !f.store
            .topology_review_releases_hold(execution, NODE, assignment, &sha)
            .unwrap()
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn a_reviewer_sharing_a_family_with_a_contributor_releases_no_hold_9144() {
    let mut f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let execution = Uuid::new_v4();
    let sha = "a".repeat(40);
    let assignment = f
        .store
        .manager_review_reserve_for_topology(&topology_request(&f, execution, &sha, claude()))
        .unwrap();
    accept_review(&mut f, assignment, &sha, true);
    assert!(
        f.store
            .topology_review_releases_hold(execution, NODE, assignment, &sha)
            .unwrap()
    );
    let fixer = session_with_model(&f, "claude-sonnet-5");
    f.store
        .conn
        .execute_batch(
            "DROP TRIGGER manager_review_assignments_v121_identity_immutable;
             DROP TRIGGER manager_review_assignments_v121_forward;",
        )
        .unwrap();
    f.store
        .conn
        .execute(
            "UPDATE manager_review_assignments
                SET request_json=json_set(request_json,'$.contributor_session_ids',json(?2))
              WHERE assignment_id=?1",
            params![assignment.to_string(), json!([fixer]).to_string()],
        )
        .unwrap();
    assert!(
        !f.store
            .topology_review_releases_hold(execution, NODE, assignment, &sha)
            .unwrap()
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn manager_family_override_and_oncall_acceptances_release_no_hold_9252() {
    let mut f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let execution = Uuid::new_v4();
    let sha = "a".repeat(40);
    let fixer = session_with_model(&f, "claude-sonnet-5");
    let work_key = topology_review_work_key(execution, NODE);
    let override_key = "review-family-override:1:anthropic";
    let stamp = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
    let payload = json!({
        "key": override_key,
        "epic_id": f.epic,
        "question": "Override family",
        "request_id": null,
        "work_key": work_key,
        "target_digest": "test",
        "target_row_version": null,
        "request_row_version": null,
        "status": "pending",
        "answer": null,
        "delivery": null
    });
    f.store
        .conn
        .execute(
            "INSERT INTO harness_manager_v2_records(project_id,manager_session_id,scope_version,
             kind,record_key,epic_id,row_version,payload_json,created_at,updated_at)
             VALUES(?1,?2,1,'decision',?3,?4,1,?5,?6,?6)",
            params![
                f.project.to_string(),
                f.manager.to_string(),
                override_key,
                f.epic.to_string(),
                payload.to_string(),
                stamp
            ],
        )
        .unwrap();
    f.store
        .conn
        .execute(
            "INSERT INTO harness_manager_v2_events(project_id,manager_session_id,scope_version,
             actor_session_id,kind,record_key,row_version,payload_json,created_at)
             VALUES(?1,?2,1,?3,'decision',?4,1,?5,?6)",
            params![
                f.project.to_string(),
                f.manager.to_string(),
                f.manager.to_string(),
                override_key,
                payload.to_string(),
                stamp
            ],
        )
        .unwrap();
    let mut overridden = topology_request(&f, execution, &sha, claude());
    overridden.extra_contributors = vec![fixer];
    let assignment = f
        .store
        .manager_review_reserve_for_topology(&overridden)
        .unwrap();
    let stored_override: Option<String> = f
        .store
        .conn
        .query_row(
            "SELECT json_extract(request_json,'$.family_override_key') FROM manager_review_assignments WHERE assignment_id=?1",
            [assignment.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored_override.as_deref(), Some(override_key));
    accept_review(&mut f, assignment, &sha, true);
    assert!(f.store.topology_land_admitted(assignment, &sha).unwrap());
    assert!(
        !f.store
            .topology_review_releases_hold(execution, NODE, assignment, &sha)
            .unwrap()
    );

    for (verdict, finding_key) in [
        (ManagerReviewVerdictV1::ChangesRequested, "missing-test"),
        (ManagerReviewVerdictV1::Accepted, "blocking-finding"),
        (ManagerReviewVerdictV1::Blocked, "missing-access"),
    ] {
        let mut f = fixture();
        author_is_openai(&f);
        enable_review_policy(&f);
        let execution = Uuid::new_v4();
        let req = topology_request(&f, execution, &sha, claude());
        let assignment = f.store.manager_review_reserve_for_topology(&req).unwrap();
        submit_receipt(
            &mut f,
            assignment,
            &sha,
            true,
            verdict,
            vec![blocking_finding(finding_key)],
        )
        .unwrap();
        let ruling = TopologyOncallAcceptance {
            execution_id: execution,
            attempt_id: req.attempt_id,
            node_id: NODE.into(),
            decision_key: "topology:oncall".into(),
        };
        f.store
            .topology_record_oncall_acceptance(assignment, &sha, &ruling)
            .unwrap();
        assert!(
            f.store.topology_land_admitted(assignment, &sha).unwrap(),
            "{verdict:?}"
        );
        assert!(
            !f.store
                .topology_review_releases_hold(execution, NODE, assignment, &sha)
                .unwrap(),
            "{verdict:?}"
        );
    }
}

/// #3218: an accepted receipt is bound to its own completed invocation. A later
/// same-session turn (the worker-no-result nudge resumes the reviewer under a
/// new invocation) that submits no receipt must not revoke the acceptance, and
/// the reviewer holding its receipt is not a candidate for that nudge.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn a_later_reviewer_turn_does_not_revoke_an_accepted_receipt() {
    let mut f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let sha = "a".repeat(40);
    let assignment = f
        .store
        .manager_review_reserve_for_topology(&topology_request(&f, Uuid::new_v4(), &sha, claude()))
        .unwrap();
    accept_review(&mut f, assignment, &sha, true);
    assert!(f.store.topology_land_admitted(assignment, &sha).unwrap());
    let reviewer: Uuid = f
        .store
        .conn
        .query_row(
            "SELECT reviewer_session_id FROM manager_review_assignments WHERE assignment_id=?1",
            [assignment.to_string()],
            |row| row.get::<_, String>(0),
        )
        .unwrap()
        .parse()
        .unwrap();
    assert!(f.store.worker_submitted_review_receipt(reviewer).unwrap());
    assert!(
        !f.store
            .worker_submitted_review_receipt(Uuid::new_v4())
            .unwrap()
    );
    // The nudge resumes the same session under a new invocation.
    let later = Uuid::new_v4();
    f.store
        .conn
        .execute(
            "INSERT INTO model_invocations
            (id,purpose,invocation_kind,foreground,paid_risk,admission_status,status,
             trigger_source,session_id,project_id,dedup_key,created_at)
         VALUES(?1,'session_continue','session_lifecycle','foreground','paid_capable',
                'admitted','running','worker-no-result',?2,?3,?4,?5)",
            params![
                later.to_string(),
                reviewer.to_string(),
                f.project.to_string(),
                format!("later:{later}"),
                now()
            ],
        )
        .unwrap();
    f.store
        .set_session_model_invocation(reviewer, Some(later))
        .unwrap();
    f.store
        .conn
        .execute(
            "UPDATE sessions SET status='Running' WHERE id=?1",
            [reviewer.to_string()],
        )
        .unwrap();
    assert!(f.store.topology_land_admitted(assignment, &sha).unwrap());
    f.store
        .conn
        .execute(
            "UPDATE sessions SET status='Completed' WHERE id=?1",
            [reviewer.to_string()],
        )
        .unwrap();
    assert!(f.store.topology_land_admitted(assignment, &sha).unwrap());
    // A reviewer that is gone still withdraws the acceptance.
    f.store
        .conn
        .execute(
            "UPDATE sessions SET status='Failed' WHERE id=?1",
            [reviewer.to_string()],
        )
        .unwrap();
    assert!(!f.store.topology_land_admitted(assignment, &sha).unwrap());
}

/// #1740: an on-call `accept` ruling on an exhausted review is recorded as a
/// review-ledger event that admits exactly that assignment's commit, under the
/// scope it was reserved in. Without the record (a reject ruling) or for any
/// other commit the land stays refused.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn topology_oncall_acceptance_admits_only_the_exhausted_assignments_commit() {
    let mut f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let execution = Uuid::new_v4();
    let sha = "a".repeat(40);
    let request = topology_request(&f, execution, &sha, claude());
    let assignment = f
        .store
        .manager_review_reserve_for_topology(&request)
        .unwrap();
    let ruling = TopologyOncallAcceptance {
        execution_id: execution,
        attempt_id: request.attempt_id,
        node_id: NODE.into(),
        decision_key: "topology:decision".into(),
    };
    // No verdict yet: there is nothing exhausted to accept.
    let error = f
        .store
        .topology_record_oncall_acceptance(assignment, &sha, &ruling)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("topology_oncall_acceptance_not_exhausted"),
        "{error}"
    );

    submit_accepted_receipt(
        &mut f,
        assignment,
        &sha,
        true,
        vec![blocking_finding("late")],
    )
    .unwrap();
    assert!(matches!(
        f.store.topology_review_outcome(assignment).unwrap(),
        TopologyReviewOutcome::ChangesRequested { .. }
    ));
    // A reject ruling records nothing: the review still asks for changes.
    assert!(!f.store.topology_land_admitted(assignment, &sha).unwrap());

    // Another commit, or another node's work, cannot be recorded.
    let error = f
        .store
        .topology_record_oncall_acceptance(assignment, &"b".repeat(40), &ruling)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("topology_oncall_acceptance_commit_mismatch"),
        "{error}"
    );
    let other_node = TopologyOncallAcceptance {
        node_id: "Elsewhere".into(),
        ..ruling.clone()
    };
    let error = f
        .store
        .topology_record_oncall_acceptance(assignment, &sha, &other_node)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("topology_oncall_acceptance_work_mismatch"),
        "{error}"
    );
    assert!(!f.store.topology_land_admitted(assignment, &sha).unwrap());

    f.store
        .topology_record_oncall_acceptance(assignment, &sha, &ruling)
        .unwrap();
    // Idempotent: a retried settle records one fact.
    f.store
        .topology_record_oncall_acceptance(assignment, &sha, &ruling)
        .unwrap();
    let key = assignment.to_string();
    let recorded = events(&f, TOPOLOGY_ONCALL_ACCEPTANCE, &key);
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    assert_eq!(recorded[0]["source_commit"], json!(sha));
    assert_eq!(recorded[0]["assignment_id"], json!(assignment));
    assert_eq!(recorded[0]["spec_revision"], 1);
    assert_eq!(
        recorded[0]["actor"]["attempt_id"],
        json!(request.attempt_id)
    );
    assert_eq!(recorded[0]["actor"]["kind"], "topology_executor");
    assert!(f.store.topology_land_admitted(assignment, &sha).unwrap());
    assert!(
        !f.store
            .topology_land_admitted(assignment, &"b".repeat(40))
            .unwrap(),
        "only the exact commit is admitted"
    );
    // The manager's scope moving withdraws the acceptance like any other.
    f.store
        .conn
        .execute(
            "UPDATE harness_manager_scopes SET row_version=row_version+1 WHERE project_id=?1",
            [f.project.to_string()],
        )
        .unwrap();
    assert!(!f.store.topology_land_admitted(assignment, &sha).unwrap());
}

/// #2280: a reviewer that submitted `blocked` (its required checks never ran)
/// leaves the review unsettled; the owning manager's ruling admits exactly that
/// assignment's commit, and nothing else changes without it.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn topology_oncall_acceptance_admits_a_blocked_review_for_its_commit() {
    let mut f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let execution = Uuid::new_v4();
    let sha = "a".repeat(40);
    let request = topology_request(&f, execution, &sha, claude());
    let assignment = f
        .store
        .manager_review_reserve_for_topology(&request)
        .unwrap();
    submit_receipt(
        &mut f,
        assignment,
        &sha,
        true,
        ManagerReviewVerdictV1::Blocked,
        vec![blocking_finding("tests-not-run")],
    )
    .unwrap();
    assert_eq!(
        f.store.topology_review_outcome(assignment).unwrap(),
        TopologyReviewOutcome::Unsettled("manager_review_blocked".into())
    );
    assert!(!f.store.topology_land_admitted(assignment, &sha).unwrap());

    let ruling = TopologyOncallAcceptance {
        execution_id: execution,
        attempt_id: request.attempt_id,
        node_id: NODE.into(),
        decision_key: "resolve:ruling-1".into(),
    };
    let error = f
        .store
        .topology_record_oncall_acceptance(assignment, &"b".repeat(40), &ruling)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("topology_oncall_acceptance_commit_mismatch"),
        "{error}"
    );
    assert!(!f.store.topology_land_admitted(assignment, &sha).unwrap());

    f.store
        .topology_record_oncall_acceptance(assignment, &sha, &ruling)
        .unwrap();
    f.store
        .topology_record_oncall_acceptance(assignment, &sha, &ruling)
        .unwrap();
    assert_eq!(
        events(&f, TOPOLOGY_ONCALL_ACCEPTANCE, &assignment.to_string()).len(),
        1
    );
    assert!(matches!(
        f.store.topology_review_outcome(assignment).unwrap(),
        TopologyReviewOutcome::Accepted { reviewed_commit, .. } if reviewed_commit == sha
    ));
    assert!(f.store.topology_land_admitted(assignment, &sha).unwrap());
    assert!(
        !f.store
            .topology_land_admitted(assignment, &"b".repeat(40))
            .unwrap(),
        "only the exact commit is admitted"
    );
}

/// #1766: multiple infra replacements retain the request and attempt, so the
/// original assignment's on-call ruling admits the exhausted head.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn topology_oncall_acceptance_follows_same_request_infra_retries() {
    let mut f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let sha = "a".repeat(40);
    let request = topology_request(&f, Uuid::new_v4(), &sha, claude());
    let original = f
        .store
        .manager_review_reserve_for_topology(&request)
        .unwrap();
    let first = f
        .store
        .manager_review_infra_retry_for_test(original)
        .unwrap();
    let head = f.store.manager_review_infra_retry_for_test(first).unwrap();
    submit_accepted_receipt(&mut f, head, &sha, true, vec![blocking_finding("head")]).unwrap();
    let ruling = TopologyOncallAcceptance {
        execution_id: request.execution_id,
        attempt_id: request.attempt_id,
        node_id: NODE.into(),
        decision_key: "topology:exhausted-infra-retry".into(),
    };
    for id in [original, first, head] {
        f.store
            .topology_record_oncall_acceptance(id, &sha, &ruling)
            .unwrap();
        assert!(f.store.topology_land_admitted(id, &sha).unwrap());
        assert!(!f.store.topology_land_admitted(id, &"b".repeat(40)).unwrap());
    }
    let recorded = events(&f, TOPOLOGY_ONCALL_ACCEPTANCE, &head.to_string());
    assert_eq!(recorded.len(), 1, "the ruling admits the retry head once");
    assert_eq!(recorded[0]["assignment_id"], json!(head));
    assert_eq!(
        recorded[0]["actor"]["attempt_id"],
        json!(request.attempt_id)
    );
}

/// #1752 / #1766: a manager re-review changes the request and cannot inherit
/// an old ruling, including one whose assignment had an infra replacement.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn topology_oncall_acceptance_refuses_a_superseded_exhausted_assignment() {
    let mut f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let sha = "a".repeat(40);
    let request_a = topology_request(&f, Uuid::new_v4(), &sha, claude());
    let a = f
        .store
        .manager_review_reserve_for_topology(&request_a)
        .unwrap();
    let retry = f.store.manager_review_infra_retry_for_test(a).unwrap();
    submit_accepted_receipt(&mut f, retry, &sha, true, vec![blocking_finding("a")]).unwrap();
    let ruling_a = TopologyOncallAcceptance {
        execution_id: request_a.execution_id,
        attempt_id: request_a.attempt_id,
        node_id: NODE.into(),
        decision_key: "topology:exhausted-a".into(),
    };
    let config = f.store.get_harness_manager(f.project).unwrap().unwrap();
    let (row, work) = f
        .store
        .manager_v2_work(
            &config,
            &topology_review_work_key(request_a.execution_id, NODE),
        )
        .unwrap();
    let mut request_b = request(
        ManagerUpdateV2::RequestReview {
            key: work.key,
            expected_row_version: row.row_version,
            source_commit: sha.clone(),
            query: "Review the same commit again".into(),
            launch: claude(),
            delta_of: None,
            finding_keys: vec![],
        },
        "review-b",
    );
    request_b.fence.policy_version = 2;
    let b = f
        .store
        .manager_v2_commit_update(
            f.manager,
            &request_b,
            &LedgerObservation {
                source_commit: Some(sha.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    let b = Uuid::parse_str(&b.key).unwrap();
    assert_ne!(a, b);
    submit_accepted_receipt(&mut f, b, &sha, true, vec![blocking_finding("b")]).unwrap();
    let error = f
        .store
        .topology_record_oncall_acceptance(a, &sha, &ruling_a)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("topology_oncall_acceptance_superseded"),
        "{error}"
    );
    for assignment in [a, retry, b] {
        assert!(events(&f, TOPOLOGY_ONCALL_ACCEPTANCE, &assignment.to_string()).is_empty());
        assert!(!f.store.topology_land_admitted(assignment, &sha).unwrap());
    }
    // Even passing B explicitly cannot rebind A's ruling to another attempt.
    let error = f
        .store
        .topology_record_oncall_acceptance(b, &sha, &ruling_a)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("topology_oncall_acceptance_attempt_mismatch"),
        "{error}"
    );
}

/// #1752 P2: use the real Work mutation, which increments the revision but
/// retains the source commit. Its old on-call acceptance remains visible in
/// audit, while admission and a replay of the old ruling both refuse.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn topology_work_revision_withdraws_oncall_acceptance() {
    let mut f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let sha = "a".repeat(40);
    let review = topology_request(&f, Uuid::new_v4(), &sha, claude());
    let assignment = f
        .store
        .manager_review_reserve_for_topology(&review)
        .unwrap();
    submit_accepted_receipt(
        &mut f,
        assignment,
        &sha,
        true,
        vec![blocking_finding("revise")],
    )
    .unwrap();
    let ruling = TopologyOncallAcceptance {
        execution_id: review.execution_id,
        attempt_id: review.attempt_id,
        node_id: NODE.into(),
        decision_key: "topology:exhausted-revision".into(),
    };
    f.store
        .topology_record_oncall_acceptance(assignment, &sha, &ruling)
        .unwrap();
    assert!(f.store.topology_land_admitted(assignment, &sha).unwrap());
    let config = f.store.get_harness_manager(f.project).unwrap().unwrap();
    let (row, work) = f
        .store
        .manager_v2_work(
            &config,
            &topology_review_work_key(review.execution_id, NODE),
        )
        .unwrap();

    // A moved Work source alone also withdraws admission, before any revision.
    let mut moved = work.clone();
    moved.source_commit = Some("b".repeat(40));
    let moved_row = f
        .store
        .manager_v2_put_record(
            &config,
            "work",
            &work.key,
            Some(f.epic),
            row.row_version,
            &json!(moved),
        )
        .unwrap();
    assert!(!f.store.topology_land_admitted(assignment, &sha).unwrap());
    let restored_row = f
        .store
        .manager_v2_put_record(
            &config,
            "work",
            &work.key,
            Some(f.epic),
            moved_row.row_version,
            &json!(work),
        )
        .unwrap();
    assert!(f.store.topology_land_admitted(assignment, &sha).unwrap());

    let mut revision = request(
        ManagerUpdateV2::Work {
            key: work.key.clone(),
            expected_row_version: restored_row.row_version,
            epic_id: f.epic,
            title: work.title,
            kind: work.kind,
            priority: work.priority,
            weight: work.weight,
            required_gates: work.required_gates,
            risk_tier: work.risk_tier,
        },
        "revise-topology-work",
    );
    revision.fence.policy_version = 2;
    f.store
        .manager_v2_commit_update(f.manager, &revision, &LedgerObservation::default())
        .unwrap();
    let (_, revised) = f.store.manager_v2_work(&config, &work.key).unwrap();
    assert_eq!(revised.spec_revision, work.spec_revision + 1);
    assert_eq!(revised.source_commit.as_deref(), Some(sha.as_str()));
    assert_eq!(
        events(&f, TOPOLOGY_ONCALL_ACCEPTANCE, &assignment.to_string()).len(),
        1
    );
    assert!(!f.store.topology_land_admitted(assignment, &sha).unwrap());
    let error = f
        .store
        .topology_record_oncall_acceptance(assignment, &sha, &ruling)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("topology_oncall_acceptance_work_changed"),
        "{error}"
    );
}

fn blocking_finding(key: &str) -> ManagerReviewFindingV1 {
    ManagerReviewFindingV1 {
        key: key.into(),
        severity: ManagerReviewFindingSeverityV1::Error,
        summary: "Blocks acceptance".into(),
        location: None,
        blocking: true,
    }
}

fn session_with_model(f: &Fixture, model: &str) -> Uuid {
    let mut session = f.store.get_session(f.lead).unwrap().unwrap();
    session.id = Uuid::new_v4();
    session.model = Some(model.into());
    f.store.insert_session(&session).unwrap();
    session.id
}

/// #1669: an accepted receipt that carries a blocking finding is a request
/// for changes everywhere: the immutable receipt stays `accepted`, the fix
/// round's delta is eligible, and the re-review completes.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn topology_accepted_with_blocking_finding_reaches_a_delta_re_review() {
    let mut f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let execution = Uuid::new_v4();
    let first_sha = "a".repeat(40);
    let first = f
        .store
        .manager_review_reserve_for_topology(&topology_request(&f, execution, &first_sha, claude()))
        .unwrap();
    submit_accepted_receipt(
        &mut f,
        first,
        &first_sha,
        true,
        vec![blocking_finding("missing-test")],
    )
    .unwrap();
    let verdict: String = f
        .store
        .conn
        .query_row(
            "SELECT verdict FROM manager_review_receipts WHERE assignment_id=?1",
            [first.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(verdict, "accepted", "the stored receipt is immutable");
    assert!(matches!(
        f.store.topology_review_outcome(first).unwrap(),
        TopologyReviewOutcome::ChangesRequested { .. }
    ));

    let fixer = session_with_model(&f, "gpt-6-sol");
    let revised_sha = "b".repeat(40);
    let mut second = topology_request(&f, execution, &revised_sha, claude());
    second.previous_assignment = Some(first);
    second.extra_contributors = vec![fixer];
    let second_id = f
        .store
        .manager_review_reserve_for_topology(&second)
        .unwrap();
    let (_, _, _, stored) = assignment_row(&f, second_id);
    assert_eq!(stored["delta_of"], json!(first));
    assert_eq!(stored["finding_keys"], json!(["missing-test"]));

    submit_accepted_receipt(&mut f, second_id, &revised_sha, true, Vec::new()).unwrap();
    assert_eq!(
        f.store.topology_review_outcome(second_id).unwrap(),
        TopologyReviewOutcome::Accepted {
            reviewed_commit: revised_sha,
            findings: Vec::new()
        }
    );
}

/// #1669: the delta exemption removes only the previous reviewer's own
/// provenance. A fix author of the reviewer's family still bars the reviewer.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn topology_fix_author_family_bars_the_delta_reviewer_at_reservation() {
    let f = fixture();
    f.store
        .conn
        .execute(
            "UPDATE sessions SET model='claude-sonnet-5' WHERE id=?1",
            [f.lead.to_string()],
        )
        .unwrap();
    f.store
        .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
            project_id: f.project,
            expected_scope_version: 1,
            expected_policy_version: 1,
            idempotency_key: "review-policy-both".into(),
            policy: ManagerPolicyV2 {
                mode: ManagerOperatingModeV2::Execute,
                capabilities: vec![
                    ManagerCapabilityV2::WorkPlan,
                    ManagerCapabilityV2::SessionCreate,
                ],
                max_created_sessions: 2,
                allowed_launches: vec![
                    reviewer(SessionProvider::Claude, "claude-sonnet-5"),
                    reviewer(SessionProvider::Codex, "gpt-6-sol"),
                ],
                ..Default::default()
            },
        })
        .unwrap();
    let openai = || reviewer(SessionProvider::Codex, "gpt-6-sol");
    let execution = Uuid::new_v4();
    let first = f
        .store
        .manager_review_reserve_for_topology(&topology_request(
            &f,
            execution,
            &"a".repeat(40),
            openai(),
        ))
        .unwrap();
    submit_review(&f, first);
    let receipt: String = f
        .store
        .conn
        .query_row(
            "SELECT receipt_id FROM manager_review_receipts WHERE assignment_id=?1",
            [first.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    f.store
        .conn
        .execute(
            "INSERT INTO manager_review_findings
               (receipt_id,finding_key,severity,summary,location,blocking)
             VALUES(?1,'missing-test','error','No test asserts the intent',NULL,1)",
            [receipt],
        )
        .unwrap();

    // The fix node is an OpenAI session: its family bars an OpenAI reviewer.
    let fixer = session_with_model(&f, "gpt-6-sol");
    let mut second = topology_request(&f, execution, &"b".repeat(40), openai());
    second.previous_assignment = Some(first);
    second.extra_contributors = vec![fixer];
    let error = f
        .store
        .manager_review_reserve_for_topology(&second)
        .unwrap_err()
        .to_string();
    // Both allowed families are now barred: Anthropic by the author, OpenAI by
    // the fix author.
    assert!(error.contains("manager_review_family_exhausted"), "{error}");
    assert!(error.contains(&format!("openai:{fixer}")), "{error}");

    // Without that fix author the previous reviewer's family is reusable.
    second.extra_contributors = Vec::new();
    f.store
        .manager_review_reserve_for_topology(&second)
        .unwrap();
}

/// #1669: receipt admission recomputes the same bans, so a fix author of the
/// receipt submitter's family refuses the receipt too.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn topology_fix_author_family_bars_the_delta_reviewer_at_receipt_admission() {
    let mut f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let execution = Uuid::new_v4();
    let first = f
        .store
        .manager_review_reserve_for_topology(&topology_request(
            &f,
            execution,
            &"a".repeat(40),
            claude(),
        ))
        .unwrap();
    submit_review(&f, first);
    let receipt: String = f
        .store
        .conn
        .query_row(
            "SELECT receipt_id FROM manager_review_receipts WHERE assignment_id=?1",
            [first.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    f.store
        .conn
        .execute(
            "INSERT INTO manager_review_findings
               (receipt_id,finding_key,severity,summary,location,blocking)
             VALUES(?1,'missing-test','error','No test asserts the intent',NULL,1)",
            [receipt],
        )
        .unwrap();
    let revised_sha = "b".repeat(40);
    let mut second = topology_request(&f, execution, &revised_sha, claude());
    second.previous_assignment = Some(first);
    let second_id = f
        .store
        .manager_review_reserve_for_topology(&second)
        .unwrap();
    // A fix author of the reviewer's (Anthropic) family joins the stored
    // contributors, as the reservation records them.
    let fixer = session_with_model(&f, "claude-sonnet-5");
    // The identity and forward-only triggers forbid rewriting a reserved row;
    // the fixture drops them to stand in for the contributors a reservation would record.
    f.store
        .conn
        .execute_batch(
            "DROP TRIGGER manager_review_assignments_v121_identity_immutable;
             DROP TRIGGER manager_review_assignments_v121_forward;",
        )
        .unwrap();
    f.store
        .conn
        .execute(
            "UPDATE manager_review_assignments
                SET request_json=json_set(request_json,'$.contributor_session_ids',json(?2))
              WHERE assignment_id=?1",
            params![second_id.to_string(), json!([fixer]).to_string()],
        )
        .unwrap();
    let error = submit_accepted_receipt(&mut f, second_id, &revised_sha, true, Vec::new())
        .unwrap_err()
        .to_string();
    // The only allowed family is now barred by the fix author.
    assert!(error.contains("manager_review_family_exhausted"), "{error}");
    assert!(error.contains(&format!("anthropic:{fixer}")), "{error}");
}

/// `submit_review` plus one blocking finding, so the next round is a delta
/// review that may carry a revised commit.
fn submit_review_with_finding(f: &Fixture, assignment: Uuid) {
    submit_review(f, assignment);
    let receipt: String = f
        .store
        .conn
        .query_row(
            "SELECT receipt_id FROM manager_review_receipts WHERE assignment_id=?1",
            [assignment.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    f.store
        .conn
        .execute(
            "INSERT INTO manager_review_findings
               (receipt_id,finding_key,severity,summary,location,blocking)
             VALUES(?1,'missing-test','error','No test asserts the intent','src/lib.rs:7',1)",
            [receipt],
        )
        .unwrap();
}

/// Two submitted rounds of `execution` at one commit each, the way a normal
/// two-round review node leaves them.
fn two_rounds(f: &Fixture, execution: Uuid) -> (String, Uuid) {
    let first_sha = "a".repeat(40);
    let first = f
        .store
        .manager_review_reserve_for_topology(&topology_request(f, execution, &first_sha, claude()))
        .unwrap();
    submit_review_with_finding(f, first);
    let revised = "b".repeat(40);
    let mut second = topology_request(f, execution, &revised, claude());
    second.previous_assignment = Some(first);
    let second = f
        .store
        .manager_review_reserve_for_topology(&second)
        .unwrap();
    submit_review(f, second);
    (revised, second)
}

fn extra_round(
    f: &Fixture,
    execution: Uuid,
    commit: &str,
    reviewer: &ManagerLaunchChoiceV2,
) -> TopologyExtraRound {
    round_query(
        f,
        execution,
        commit,
        reviewer,
        ReviewIndependence::VendorFamily,
        false,
    )
}

fn round_query(
    f: &Fixture,
    execution: Uuid,
    commit: &str,
    reviewer: &ManagerLaunchChoiceV2,
    independence: ReviewIndependence,
    closing: bool,
) -> TopologyExtraRound {
    f.store
        .topology_review_extra_round(&TopologyExtraRoundQuery {
            execution_id: execution,
            node_id: NODE,
            project_id: f.project,
            source_commit: commit,
            reviewer,
            author_session_id: f.lead,
            extra_contributors: &[],
            independence,
            closing,
        })
        .unwrap()
}

/// #1715 finding 4: after two submitted reviews the store requires a different
/// reviewer model for the third, and a fourth never opens. The extra round the
/// executor offers must be one the store then accepts.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn topology_extra_round_follows_the_stores_closure_and_budget_rules() {
    let f = fixture();
    author_is_openai(&f);
    let opus = reviewer(SessionProvider::Claude, "claude-opus-5-5");
    enable_review_policy_launches(&f, vec![claude(), opus.clone()]);
    let execution = Uuid::new_v4();

    // One round in: the node's own reviewer can run another.
    let first_sha = "a".repeat(40);
    let first = f
        .store
        .manager_review_reserve_for_topology(&topology_request(&f, execution, &first_sha, claude()))
        .unwrap();
    submit_review_with_finding(&f, first);
    assert_eq!(
        extra_round(&f, execution, &first_sha, &claude()),
        TopologyExtraRound::SameReviewer
    );

    // Two rounds in: the store would refuse the same model, so the offered
    // round names the policy-allowed closure reviewer instead.
    let revised = "b".repeat(40);
    let mut second = topology_request(&f, execution, &revised, claude());
    second.previous_assignment = Some(first);
    let second = f
        .store
        .manager_review_reserve_for_topology(&second)
        .unwrap();
    submit_review(&f, second);
    assert_eq!(
        extra_round(&f, execution, &revised, &claude()),
        TopologyExtraRound::Closure(opus.clone())
    );
    let refused_same = f
        .store
        .manager_review_reserve_for_topology(&topology_request(&f, execution, &revised, claude()))
        .unwrap_err()
        .to_string();
    assert!(
        refused_same.contains("manager_review_closure_specialist_required"),
        "{refused_same}"
    );
    let third = f
        .store
        .manager_review_reserve_for_topology(&topology_request(&f, execution, &revised, opus))
        .unwrap();

    // Three rounds in: no further round exists.
    submit_review(&f, third);
    assert_eq!(
        extra_round(&f, execution, &revised, &claude()),
        TopologyExtraRound::Unavailable("manager_review_round_budget".into())
    );
}

/// #1715 finding 4: when the policy names no other reviewer model, the extra
/// round is reported unavailable instead of being offered and then refused.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn topology_extra_round_is_unavailable_without_a_closure_reviewer() {
    let f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let execution = Uuid::new_v4();
    let (revised, _) = two_rounds(&f, execution);
    assert_eq!(
        extra_round(&f, execution, &revised, &claude()),
        TopologyExtraRound::Unavailable("manager_review_closure_specialist_required".into())
    );
}

fn author_is(f: &Fixture, model: &str) {
    f.store
        .conn
        .execute(
            "UPDATE sessions SET model=?2 WHERE id=?1",
            params![f.lead.to_string(), model],
        )
        .unwrap();
}

fn two_rounds_by(
    f: &Fixture,
    execution: Uuid,
    launch: &ManagerLaunchChoiceV2,
    independence: ReviewIndependence,
) -> String {
    let first_sha = "a".repeat(40);
    let mut first = topology_request(f, execution, &first_sha, launch.clone());
    first.independence = independence;
    let first = f.store.manager_review_reserve_for_topology(&first).unwrap();
    submit_review_with_finding(f, first);
    let revised = "b".repeat(40);
    let mut second = topology_request(f, execution, &revised, launch.clone());
    second.previous_assignment = Some(first);
    second.independence = independence;
    let second = f
        .store
        .manager_review_reserve_for_topology(&second)
        .unwrap();
    submit_review(f, second);
    revised
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn a_6090_class_round_takes_another_family_from_the_grant_8623() {
    use ReviewIndependence::{Model, VendorFamily};
    let f = fixture();
    author_is(&f, "claude-sonnet-5-5");
    let opus = reviewer(SessionProvider::Claude, "claude-opus-5-5");
    let terra = reviewer(SessionProvider::Codex, "gpt-6.1-terra");
    enable_review_policy_launches(&f, vec![opus.clone(), terra.clone()]);
    let execution = Uuid::new_v4();
    let sha = "a".repeat(40);
    assert_eq!(
        round_query(&f, execution, &sha, &opus, Model, false),
        TopologyExtraRound::SameReviewer
    );
    assert_eq!(
        round_query(&f, execution, &sha, &opus, VendorFamily, false),
        TopologyExtraRound::Closure(terra.clone())
    );
    let mut same_family = topology_request(&f, execution, &sha, opus);
    same_family.independence = VendorFamily;
    let refused = f
        .store
        .manager_review_reserve_for_topology(&same_family)
        .unwrap_err()
        .to_string();
    assert!(
        refused.contains("manager_review_family_conflict"),
        "{refused}"
    );
    f.store
        .manager_review_reserve_for_topology(&topology_request(&f, execution, &sha, terra))
        .unwrap();
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn replacement_run_allocates_round_two_after_a_stop_ruling_9051() {
    use crate::store::manager_decisions::TopologyDecisionRequest;

    let f = fixture();
    author_is_openai(&f);
    let mut original = claude();
    original.effort = Some("high".into());
    enable_review_policy_launches(&f, vec![original.clone()]);
    let first_sha = "a".repeat(40);
    let mut prior = run_request(&f, true, &first_sha);
    prior.reviewer = original.clone();
    let prior_first = f.store.manager_review_reserve_for_topology(&prior).unwrap();
    submit_review_with_finding(&f, prior_first);
    let config = f.store.get_harness_manager(f.project).unwrap().unwrap();
    let grant = f
        .store
        .get_harness_manager_policy(f.project)
        .unwrap()
        .unwrap();
    let key = format!("topology:{}:{NODE}:1:2", prior.execution_id);
    let decision = f
        .store
        .manager_v2_put_topology_decision(
            &config,
            &TopologyDecisionRequest {
                key: key.clone(),
                epic: f.epic,
                question: "Accept the review as is, open another round, or stop?".into(),
                context: None,
                gate: None,
                source_digest: first_sha.clone(),
                actor: json!({"kind": "topology_executor", "execution_id": prior.execution_id}),
            },
        )
        .unwrap();
    f.store
        .manager_v2_commit_update(
            f.manager,
            &AgentManagerUpdateRequestV2 {
                project_id: None,
                fence: ManagerFenceV2 {
                    scope_version: config.row_version,
                    policy_version: grant.row_version,
                },
                idempotency_key: "stop-old-review".into(),
                change: ManagerUpdateV2::DecisionRuling {
                    key: key.clone(),
                    expected_row_version: decision.row_version,
                    target_digest: decision.payload["target_digest"].as_str().unwrap().into(),
                    answer: "stop".into(),
                    owner_manager_session_id: None,
                },
            },
            &LedgerObservation::default(),
        )
        .unwrap();
    let input: String = f
        .store
        .conn
        .query_row(
            "SELECT input_json FROM topology_executions WHERE id=?1",
            [prior.execution_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    f.store
        .conn
        .execute(
            "UPDATE topology_executions SET status='cancelling' WHERE id=?1",
            [prior.execution_id.to_string()],
        )
        .unwrap();
    let mut replacement = review_run(&f, &input, &first_sha);
    replacement.reviewer = original.clone();
    let first = f
        .store
        .manager_review_reserve_for_topology(&replacement)
        .unwrap();
    submit_review_with_finding(&f, first);

    let mut permitted = original.clone();
    permitted.effort = Some("medium".into());
    let mut policy = grant.policy.clone();
    policy.allowed_launches = vec![permitted.clone()];
    f.store
        .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
            project_id: f.project,
            expected_scope_version: config.row_version,
            expected_policy_version: grant.row_version,
            idempotency_key: "narrow-review-effort".into(),
            policy,
        })
        .unwrap();
    let revised = "b".repeat(40);
    let round = extra_round(&f, replacement.execution_id, &revised, &original);
    assert_eq!(round, TopologyExtraRound::Closure(permitted.clone()));
    let second = TopologyReviewRequest {
        attempt_id: Uuid::new_v4(),
        source_commit: revised,
        reviewer: permitted,
        previous_assignment: Some(first),
        ..replacement
    };
    insert_review_attempt(&f, &second, 1);
    let second = f
        .store
        .manager_review_reserve_for_topology(&second)
        .unwrap();
    assert!(f.store.allocate_manager_review_assignment(second).unwrap());
    assert_eq!(assignment_row(&f, second).0, "allocating");
    assert_eq!(
        f.store
            .manager_v2_record(&config, "decision", &key)
            .unwrap()
            .unwrap()
            .payload["answer"],
        "stop"
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn round_selection_skips_a_candidate_that_cannot_inherit_the_effort_9051() {
    let f = fixture();
    author_is(&f, "claude-opus-5-5");
    let mut configured = claude();
    configured.effort = Some("high".into());
    let terra = reviewer(SessionProvider::Codex, "gpt-6.1-terra");
    let mut permitted = terra.clone();
    permitted.effort = Some("medium".into());
    enable_review_policy_launches(&f, vec![configured.clone(), terra, permitted.clone()]);
    f.store
        .set_daemon_setting("orchestration_max_child_effort", "medium")
        .unwrap();

    assert_eq!(
        extra_round(&f, Uuid::new_v4(), &"a".repeat(40), &configured),
        TopologyExtraRound::Closure(permitted)
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn topology_allocation_failure_names_the_invalidating_grant_9051() {
    let f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let request = run_request(&f, true, &"a".repeat(40));
    let assignment = f
        .store
        .manager_review_reserve_for_topology(&request)
        .unwrap();
    f.store
        .set_daemon_setting("provider_launch.claude", "false")
        .unwrap();

    assert_eq!(
        f.store.reconcile_reserved_manager_reviews_once().unwrap().0,
        1
    );
    let stored: (String, String) = f
        .store
        .conn
        .query_row(
            "SELECT state,failure_code FROM manager_review_assignments WHERE assignment_id=?1",
            [assignment.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(stored.0, "failed");
    assert_eq!(
        stored.1,
        "manager_review_allocation_invalidated: manager_v2_launch_not_granted; provider_switched_off"
    );
    f.store
        .set_daemon_setting("provider_launch.claude", "true")
        .unwrap();
    let TopologyReviewOutcome::Unsettled(evidence) =
        f.store.topology_review_outcome(assignment).unwrap()
    else {
        panic!("review allocation should be terminal");
    };
    assert!(
        evidence
            .starts_with("manager_review_allocation_invalidated: manager_v2_launch_not_granted; "),
        "{evidence}"
    );
    let grant = f
        .store
        .get_harness_manager_policy(f.project)
        .unwrap()
        .unwrap();
    assert!(
        evidence.contains(&format!(
            "project {} manager grant (owner {}, scope {}, policy {})",
            f.project, f.manager, grant.scope_version, grant.row_version
        )),
        "{evidence}"
    );
    assert!(
        evidence.contains("provider_launch.claude=false"),
        "{evidence}"
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn an_extra_round_ranks_premium_first_and_skips_a_switched_off_provider_8701() {
    use ReviewIndependence::{Model, VendorFamily};
    let f = fixture();
    author_is(&f, "claude-sonnet-5-5");
    let opus = reviewer(SessionProvider::Claude, "claude-opus-5-5");
    let terra = reviewer(SessionProvider::Codex, "gpt-6.1-terra");
    let flash = reviewer(SessionProvider::OpenRouter, "deepseek/deepseek-v4.1-flash");
    let gemini = reviewer(SessionProvider::OpenRouter, "google/gemini-4-carbon");
    enable_review_policy_launches(&f, vec![opus.clone(), flash, terra.clone(), gemini.clone()]);
    let execution = Uuid::new_v4();
    let sha = "a".repeat(40);
    let round = |reviewer: &ManagerLaunchChoiceV2, independence| {
        round_query(&f, execution, &sha, reviewer, independence, false)
    };
    assert_eq!(
        round(&opus, VendorFamily),
        TopologyExtraRound::Closure(terra.clone()),
        "every provider on: the Premium Codex reviewer, never the Standard flash listed first"
    );
    assert_eq!(round(&terra, Model), TopologyExtraRound::SameReviewer);

    f.store
        .set_daemon_setting("provider_launch.codex", "false")
        .unwrap();
    assert_eq!(
        round(&opus, VendorFamily),
        TopologyExtraRound::Closure(gemini.clone())
    );
    assert_eq!(
        round(&terra, VendorFamily),
        TopologyExtraRound::Closure(gemini.clone()),
        "a switched-off reviewer is not offered again"
    );
    assert_eq!(round(&terra, Model), TopologyExtraRound::Closure(opus));
    f.store
        .manager_review_reserve_for_topology(&topology_request(&f, execution, &sha, gemini))
        .unwrap();
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn a_grant_with_no_other_family_fails_closed_with_a_named_code_8623() {
    let f = fixture();
    author_is(&f, "claude-sonnet-5-5");
    let opus = reviewer(SessionProvider::Claude, "claude-opus-5-5");
    enable_review_policy_launches(
        &f,
        vec![
            opus.clone(),
            reviewer(SessionProvider::Claude, "claude-sonnet-5-5"),
        ],
    );
    let execution = Uuid::new_v4();
    let sha = "a".repeat(40);
    assert_eq!(
        round_query(
            &f,
            execution,
            &sha,
            &opus,
            ReviewIndependence::VendorFamily,
            false
        ),
        TopologyExtraRound::Unavailable(
            crate::store::manager_reviews::REVIEW_CROSS_FAMILY_REVIEWER_UNAVAILABLE.into()
        )
    );
    assert_eq!(
        round_query(&f, execution, &sha, &opus, ReviewIndependence::Model, true),
        TopologyExtraRound::Unavailable("manager_review_closure_specialist_required".into())
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn the_closing_round_takes_another_family_and_an_unused_model_8623() {
    use ReviewIndependence::{Model, VendorFamily};
    let opus = reviewer(SessionProvider::Claude, "claude-opus-5-5");
    let terra = reviewer(SessionProvider::Codex, "gpt-6.1-terra");
    let astra = reviewer(SessionProvider::Codex, "gpt-6-astra");

    let f = fixture();
    author_is(&f, "claude-sonnet-5-5");
    enable_review_policy_launches(&f, vec![opus.clone(), terra.clone(), astra.clone()]);
    let execution = Uuid::new_v4();
    let revised = two_rounds_by(&f, execution, &opus, Model);
    assert_eq!(
        round_query(&f, execution, &revised, &opus, Model, true),
        TopologyExtraRound::Closure(terra.clone())
    );
    f.store
        .manager_review_reserve_for_topology(&topology_request(
            &f,
            execution,
            &revised,
            terra.clone(),
        ))
        .unwrap();

    let f = fixture();
    author_is(&f, "claude-sonnet-5-5");
    enable_review_policy_launches(&f, vec![opus.clone(), terra.clone(), astra.clone()]);
    let execution = Uuid::new_v4();
    let revised = two_rounds_by(&f, execution, &terra, VendorFamily);
    assert_eq!(
        round_query(&f, execution, &revised, &opus, VendorFamily, true),
        TopologyExtraRound::Closure(astra),
        "never the model rounds 1 and 2 used"
    );

    let f = fixture();
    author_is(&f, "claude-sonnet-5-5");
    enable_review_policy_launches(&f, vec![opus.clone(), terra.clone()]);
    let execution = Uuid::new_v4();
    let revised = two_rounds_by(&f, execution, &terra, VendorFamily);
    assert_eq!(
        round_query(&f, execution, &revised, &opus, VendorFamily, true),
        TopologyExtraRound::Unavailable("manager_review_closure_specialist_required".into())
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn the_closing_round_never_reruns_a_model_under_another_spelling_8623() {
    let opus = reviewer(SessionProvider::Claude, "claude-opus-5-5");
    let opus_1m = reviewer(SessionProvider::Claude, "claude-opus-5-5[1m]");
    let sonnet = reviewer(SessionProvider::Claude, "claude-sonnet-5-5");
    let f = fixture();
    author_is_openai(&f);
    enable_review_policy_launches(&f, vec![opus_1m.clone(), sonnet.clone()]);
    let execution = Uuid::new_v4();
    let revised = two_rounds_by(&f, execution, &opus, ReviewIndependence::VendorFamily);
    assert_eq!(
        round_query(
            &f,
            execution,
            &revised,
            &opus_1m,
            ReviewIndependence::VendorFamily,
            true
        ),
        TopologyExtraRound::Closure(sonnet)
    );
    let refused = f
        .store
        .manager_review_reserve_for_topology(&topology_request(
            &f,
            execution,
            &revised,
            opus_1m.clone(),
        ))
        .unwrap_err()
        .to_string();
    assert!(
        refused.contains("manager_review_closure_specialist_required"),
        "{refused}"
    );

    let f = fixture();
    author_is_openai(&f);
    enable_review_policy_launches(&f, vec![opus.clone(), opus_1m.clone()]);
    let execution = Uuid::new_v4();
    let revised = two_rounds_by(&f, execution, &opus, ReviewIndependence::VendorFamily);
    assert_eq!(
        round_query(
            &f,
            execution,
            &revised,
            &opus,
            ReviewIndependence::VendorFamily,
            true
        ),
        TopologyExtraRound::Unavailable("manager_review_closure_specialist_required".into())
    );
}

fn refuse_claude_model(f: &Fixture, model: &str) {
    f.store
        .conn
        .execute(
            "INSERT INTO sessions (id, provider, model, query, working_dir, status,
                                   created_at, updated_at, stop_reason, session_kind,
                                   duration_ms)
             VALUES (?1,'Claude',?2,'q','/tmp','Failed',?3,?3,?4,'Task',2000)",
            params![
                Uuid::new_v4().to_string(),
                model,
                now(),
                format!("provider_error:model_unavailable:{model}")
            ],
        )
        .unwrap();
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn a_closing_round_substitute_or_relaunch_never_reruns_an_earlier_rounds_model_8623() {
    let opus = reviewer(SessionProvider::Claude, "claude-opus-5-5");
    let opus_1m = reviewer(SessionProvider::Claude, "claude-opus-5-5[1m]");
    let sonnet = reviewer(SessionProvider::Claude, "claude-sonnet-5-5");
    let haiku = reviewer(SessionProvider::Claude, "claude-haiku-5-5");
    let f = fixture();
    author_is_openai(&f);
    enable_review_policy_launches(&f, vec![opus_1m, sonnet.clone(), haiku]);
    let execution = Uuid::new_v4();
    let sha = "a".repeat(40);
    let first = f
        .store
        .manager_review_reserve_for_topology(&topology_request(&f, execution, &sha, opus))
        .unwrap();
    submit_review_with_finding(&f, first);
    refuse_claude_model(&f, "claude-sonnet-5-5");
    let mut closing = topology_request(&f, execution, &sha, sonnet);
    closing.closing = true;
    let assignment = f
        .store
        .manager_review_reserve_for_topology(&closing)
        .unwrap();
    let (model, closing_round): (String, bool) = f
        .store
        .conn
        .query_row(
            "SELECT json_extract(request_json,'$.launch.model'),
                    COALESCE(json_extract(request_json,'$.closing_round'),0)
               FROM manager_review_assignments WHERE assignment_id=?1",
            [assignment.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        model, "claude-haiku-5-5",
        "the [1m] Opus is the earlier round's model"
    );
    assert!(closing_round);
    refuse_claude_model(&f, "claude-haiku-5-5");
    let relaunch = f
        .store
        .manager_review_infra_retry_for_test(assignment)
        .unwrap_err()
        .to_string();
    assert!(
        relaunch.contains("manager_review_closure_specialist_required"),
        "{relaunch}"
    );
}

/// Submit a `blocked` receipt with `findings` on a fresh topology review and
/// return what the executor reads back.
fn outcome_of_blocked_receipt(findings: Vec<ManagerReviewFindingV1>) -> TopologyReviewOutcome {
    let mut f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let sha = "a".repeat(40);
    let assignment = f
        .store
        .manager_review_reserve_for_topology(&topology_request(&f, Uuid::new_v4(), &sha, claude()))
        .unwrap();
    submit_receipt(
        &mut f,
        assignment,
        &sha,
        true,
        ManagerReviewVerdictV1::Blocked,
        findings,
    )
    .unwrap();
    f.store.topology_review_outcome(assignment).unwrap()
}

/// #2570: a receipt whose only blocking finding says a test run was unavailable
/// is an infrastructure outcome, not a verdict on the code, so the executor
/// retries instead of blocking the run. Any real blocking finding keeps it a
/// plain blocked review.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn topology_review_receipt_with_only_unavailable_tests_is_an_infrastructure_outcome() {
    let infrastructure = TopologyReviewOutcome::Unsettled(
        rsi_common::harness_manager_v2::REVIEW_INFRASTRUCTURE_REASON.into(),
    );
    for key in [
        "infra_tests_unavailable",
        "focused_tests_unavailable",
        "required_tests_unrun",
    ] {
        assert_eq!(
            outcome_of_blocked_receipt(vec![blocking_finding(key)]),
            infrastructure,
            "{key}"
        );
    }
    assert_eq!(
        outcome_of_blocked_receipt(vec![
            blocking_finding("infra_tests_unavailable"),
            blocking_finding("missing-test"),
        ]),
        TopologyReviewOutcome::Unsettled("manager_review_blocked".into()),
        "a real blocking finding keeps the review blocked"
    );
    assert_eq!(
        outcome_of_blocked_receipt(vec![blocking_finding("tests-not-run")]),
        TopologyReviewOutcome::Unsettled("manager_review_blocked".into()),
        "an untyped finding is a code finding"
    );
}

/// #2570: the review ledger does not count a receipt that only reported an
/// unavailable check as a spent round, so the retry may use the node's own
/// reviewer; the same round with a code finding does spend it.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn topology_infrastructure_receipt_spends_no_review_round() {
    for (key, expected) in [
        ("infra_tests_unavailable", TopologyExtraRound::SameReviewer),
        (
            "missing-test",
            TopologyExtraRound::Unavailable("manager_review_closure_specialist_required".into()),
        ),
    ] {
        let f = fixture();
        author_is_openai(&f);
        enable_review_policy(&f);
        let execution = Uuid::new_v4();
        let first_sha = "a".repeat(40);
        let first = f
            .store
            .manager_review_reserve_for_topology(&topology_request(
                &f,
                execution,
                &first_sha,
                claude(),
            ))
            .unwrap();
        submit_review_with_finding(&f, first);
        let revised = "b".repeat(40);
        let mut second = topology_request(&f, execution, &revised, claude());
        second.previous_assignment = Some(first);
        let second = f
            .store
            .manager_review_reserve_for_topology(&second)
            .unwrap();
        submit_review(&f, second);
        let receipt: String = f
            .store
            .conn
            .query_row(
                "SELECT receipt_id FROM manager_review_receipts WHERE assignment_id=?1",
                [second.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        f.store
            .conn
            .execute(
                "INSERT INTO manager_review_findings
                   (receipt_id,finding_key,severity,summary,location,blocking)
                 VALUES(?1,?2,'error','finding',NULL,1)",
                params![receipt, key],
            )
            .unwrap();
        assert_eq!(
            extra_round(&f, execution, &revised, &claude()),
            expected,
            "{key}"
        );
    }
}

/// Record a deploy that cut `reviewer` off mid-turn (`interrupt_workers`).
fn deploy_interrupts(f: &Fixture, reviewer: Uuid) {
    let deploy = f
        .store
        .insert_agent_deploy(
            &crate::store::agent_deploys::NewDeploy {
                id: Uuid::new_v4(),
                owner_session_id: f.lead,
                idempotency_key: "k2809",
                sha: &"c".repeat(40),
                fingerprint: "f".repeat(64),
                manifest: &[],
                max_wait_secs: 60,
                interrupt_workers: true,
            },
            chrono::Utc::now(),
        )
        .unwrap();
    f.store
        .conn
        .execute(
            "UPDATE agent_deploys SET interrupted_sessions=?2 WHERE id=?1",
            params![
                deploy.id.to_string(),
                serde_json::to_string(&[reviewer.to_string()]).unwrap()
            ],
        )
        .unwrap();
}

fn reviewer_of(f: &Fixture, assignment: Uuid) -> Uuid {
    let reviewer: String = f
        .store
        .conn
        .query_row(
            "SELECT reviewer_session_id FROM manager_review_assignments WHERE assignment_id=?1",
            [assignment.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    Uuid::parse_str(&reviewer).unwrap()
}

/// #2809: a `blocked` receipt from a reviewer a deploy interrupted is no
/// verdict on the code. The outcome names the interruption (the executor
/// retries it as an infrastructure loss) and the review ledger does not count
/// the round, so the retry is not refused `review_round_unavailable`
/// (`manager_review_closure_specialist_required`); the same receipt from a
/// reviewer no deploy cut off keeps the round and the review blocked.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn topology_review_interrupted_by_a_deploy_spends_no_review_round() {
    for interrupted in [false, true] {
        let mut f = fixture();
        author_is_openai(&f);
        enable_review_policy(&f);
        let execution = Uuid::new_v4();
        let first_sha = "a".repeat(40);
        let first = f
            .store
            .manager_review_reserve_for_topology(&topology_request(
                &f,
                execution,
                &first_sha,
                claude(),
            ))
            .unwrap();
        submit_review_with_finding(&f, first);
        let revised = "b".repeat(40);
        let mut second = topology_request(&f, execution, &revised, claude());
        second.previous_assignment = Some(first);
        let second = f
            .store
            .manager_review_reserve_for_topology(&second)
            .unwrap();
        submit_receipt(
            &mut f,
            second,
            &revised,
            true,
            ManagerReviewVerdictV1::Blocked,
            vec![blocking_finding("missing-test")],
        )
        .unwrap();
        if interrupted {
            deploy_interrupts(&f, reviewer_of(&f, second));
        }
        let (outcome, round) = (
            f.store.topology_review_outcome(second).unwrap(),
            extra_round(&f, execution, &revised, &claude()),
        );
        if interrupted {
            assert_eq!(
                outcome,
                TopologyReviewOutcome::Unsettled(
                    rsi_common::harness_manager_v2::REVIEW_INTERRUPTED_REASON.into()
                )
            );
            assert_eq!(round, TopologyExtraRound::SameReviewer);
        } else {
            assert_eq!(
                outcome,
                TopologyReviewOutcome::Unsettled("manager_review_blocked".into())
            );
            assert_eq!(
                round,
                TopologyExtraRound::Unavailable(
                    "manager_review_closure_specialist_required".into()
                )
            );
        }
    }
}

fn work_row(f: &Fixture, key: &str) -> Value {
    let config = f.store.get_harness_manager(f.project).unwrap().unwrap();
    f.store
        .manager_v2_work_rows(&config, None)
        .unwrap()
        .into_iter()
        .find(|row| row["key"] == key)
        .unwrap_or_else(|| panic!("work row {key} is listed"))
}

fn complete_reviewer(f: &Fixture, assignment: Uuid) {
    let reviewer: String = f
        .store
        .conn
        .query_row(
            "SELECT reviewer_session_id FROM manager_review_assignments WHERE assignment_id=?1",
            [assignment.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    f.store
        .conn
        .execute(
            "UPDATE sessions SET status='Completed',updated_at=?2 WHERE id=?1",
            params![reviewer, now()],
        )
        .unwrap();
    f.store
        .conn
        .execute(
            "UPDATE model_invocations SET status='completed',completed_at=?2
              WHERE session_id=?1",
            params![reviewer, now()],
        )
        .unwrap();
}

/// #2607: the land node's publication records integration on the review row
/// whose accepted source it landed, through the ledger's Integration record.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn topology_review_work_integrates_when_its_accepted_source_landed() {
    let mut f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let execution = Uuid::new_v4();
    let sha = "a".repeat(40);
    let tip = "c".repeat(40);
    let assignment = f
        .store
        .manager_review_reserve_for_topology(&topology_request(&f, execution, &sha, claude()))
        .unwrap();
    accept_review(&mut f, assignment, &sha, true);
    complete_reviewer(&f, assignment);
    let key = topology_review_work_key(execution, NODE);
    let row = work_row(&f, &key);
    assert_eq!(row["source_accepted"], true);
    assert_eq!(row["integrated"], false);

    let open = f.store.topology_open_review_work(execution).unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].work_key, key);
    // The execution is still running and nothing landed: the row stays open.
    assert_eq!(
        f.store
            .topology_settle_review_work(execution, &open[0], None, false)
            .unwrap(),
        TopologyReviewWorkSettled::Open
    );
    // The land node published the accepted source.
    assert_eq!(
        f.store
            .topology_settle_review_work(execution, &open[0], Some(&tip), false)
            .unwrap(),
        TopologyReviewWorkSettled::Integrated
    );
    let row = work_row(&f, &key);
    assert_eq!(row["integrated"], true);
    let config = f.store.get_harness_manager(f.project).unwrap().unwrap();
    let (_, work) = f.store.manager_v2_work(&config, &key).unwrap();
    let integration = work.integration.unwrap();
    assert_eq!(integration.source_commit, sha);
    assert_eq!(integration.target_commit, tip);
    assert_eq!(events(&f, "topology_review_work_integrated", &key).len(), 1);
    // Idempotent: a second pass finds nothing to settle.
    assert!(
        f.store
            .topology_open_review_work(execution)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        f.store
            .topology_settle_review_work(execution, &open[0], Some(&tip), true)
            .unwrap(),
        TopologyReviewWorkSettled::Open
    );
}

/// #2607: a row whose execution ended without landing an accepted source is
/// retired, so it is no longer unfinished work.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn topology_review_work_of_an_unlanded_settled_execution_is_retired() {
    let f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let execution = Uuid::new_v4();
    let sha = "a".repeat(40);
    f.store
        .manager_review_reserve_for_topology(&topology_request(&f, execution, &sha, claude()))
        .unwrap();
    let key = topology_review_work_key(execution, NODE);
    let open = f.store.topology_open_review_work(execution).unwrap();
    assert_eq!(open.len(), 1);
    // A different execution's pass never touches this row.
    assert!(
        f.store
            .topology_settle_review_work(Uuid::new_v4(), &open[0], None, true)
            .is_err()
    );
    // Even a landed source is retired when no accepted review admitted it.
    assert_eq!(
        f.store
            .topology_settle_review_work(execution, &open[0], Some(&"c".repeat(40)), true)
            .unwrap(),
        TopologyReviewWorkSettled::Retired
    );
    let config = f.store.get_harness_manager(f.project).unwrap().unwrap();
    assert!(
        f.store
            .manager_v2_record(&config, "work", &key)
            .unwrap()
            .unwrap()
            .archived
    );
    assert_eq!(work_row(&f, &key)["integrated"], false);
    assert!(
        f.store
            .topology_open_review_work(execution)
            .unwrap()
            .is_empty()
    );
    assert_eq!(events(&f, "topology_review_work_retired", &key).len(), 1);
}

/// #2607: an Epic whose only unfinished rows are topology-owned has no
/// unfinished work, so operating-intent recovery never relaunches its lead.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn topology_owned_review_work_never_triggers_operating_intent_recovery() {
    let f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let sha = "a".repeat(40);
    for _ in 0..3 {
        f.store
            .manager_review_reserve_for_topology(&topology_request(
                &f,
                Uuid::new_v4(),
                &sha,
                claude(),
            ))
            .unwrap();
    }
    let result = f.store.reconcile_manager_intent(f.project, true).unwrap();
    assert_eq!(result.unfinished, 0, "topology rows are not lead work");
    assert_eq!(result.queued, 0, "no lifecycle action is admitted");
    assert_eq!(result.blocked, 0);
    let config = f.store.get_harness_manager(f.project).unwrap().unwrap();
    let intent = f
        .store
        .manager_v2_record(&config, "intent", &f.epic.to_string())
        .unwrap()
        .unwrap();
    assert_eq!(intent.payload["state"], "complete");
    assert_eq!(intent.payload["unfinished_count"], 0);
    assert_eq!(intent.payload["work_count"], 3);
    let actions: i64 = f
        .store
        .conn
        .query_row(
            "SELECT count(*) FROM harness_manager_v2_records WHERE kind='lifecycle_context'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(actions, 0);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn a_topology_reviewer_launches_on_an_epic_whose_lead_is_paused_8592() {
    for issue_run in [true, false] {
        let f = fixture();
        author_is_openai(&f);
        enable_review_policy(&f);
        let config = f.store.get_harness_manager(f.project).unwrap().unwrap();
        f.store
            .manager_v2_set_lead_pause(
                &config,
                f.epic,
                Uuid::new_v4(),
                Some(f.manager),
                Some(f.lead),
                "capacity throttle",
            )
            .unwrap();
        let sha = "a".repeat(40);
        let assignment = f
            .store
            .manager_review_reserve_for_topology(&run_request(&f, issue_run, &sha))
            .unwrap();
        assert!(
            f.store
                .allocate_manager_review_assignment(assignment)
                .unwrap()
        );
        let claim = f
            .store
            .claim_manager_action(Uuid::new_v4())
            .unwrap()
            .unwrap();
        f.store.manager_action_runtime_gate(&claim, false).unwrap();
        assert!(f.store.manager_v2_lead_pause(&config, f.epic).unwrap().1);
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn a_reviewer_with_its_receipt_passes_no_baton_and_keeps_no_mail_watch_8844() {
    use crate::store::worker_baton::WorkerBatonOutcome;
    let mut f = fixture();
    author_is_openai(&f);
    enable_review_policy(&f);
    let sha = "a".repeat(40);
    let assignment = f
        .store
        .manager_review_reserve_for_topology(&topology_request(&f, Uuid::new_v4(), &sha, claude()))
        .unwrap();
    accept_review(&mut f, assignment, &sha, true);
    let reviewer: Uuid = f
        .store
        .conn
        .query_row(
            "SELECT reviewer_session_id FROM manager_review_assignments WHERE assignment_id=?1",
            [assignment.to_string()],
            |row| row.get::<_, String>(0),
        )
        .unwrap()
        .parse()
        .unwrap();
    let set_status = |status: &str| {
        f.store
            .conn
            .execute(
                "UPDATE sessions SET status=?2 WHERE id=?1",
                params![reviewer.to_string(), status],
            )
            .unwrap();
    };

    set_status("Running");
    assert_eq!(
        f.store
            .record_worker_context_cap(reviewer, 650_000, 600_000, chrono::Utc::now())
            .unwrap(),
        WorkerBatonOutcome::WorkerFinished
    );
    assert!(f.store.worker_baton(reviewer).unwrap().is_none());

    let tx = rusqlite::Transaction::new_unchecked(
        &f.store.conn,
        rusqlite::TransactionBehavior::Immediate,
    )
    .unwrap();
    assert!(
        crate::store::agent_coordination::arm_agent_message_watch_in_tx(
            &tx,
            reviewer,
            f.lead,
            chrono::Utc::now(),
        )
        .unwrap()
    );
    tx.commit().unwrap();
    let enabled = || -> i64 {
        f.store
            .conn
            .query_row(
                "SELECT count(*) FROM scheduled_jobs WHERE wake_session_id=?1 AND enabled=1",
                [reviewer.to_string()],
                |row| row.get(0),
            )
            .unwrap()
    };
    assert_eq!(
        f.store
            .retire_finished_reviewer_mail_watches(chrono::Utc::now())
            .unwrap(),
        0
    );
    set_status("Completed");
    assert_eq!(
        f.store
            .retire_finished_reviewer_mail_watches(chrono::Utc::now())
            .unwrap(),
        1
    );
    assert_eq!(enabled(), 0);
}
