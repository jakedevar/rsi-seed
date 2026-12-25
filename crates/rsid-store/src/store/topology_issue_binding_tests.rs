//! #6093: tests of the live topology node Issue binding.
#![allow(clippy::unwrap_used)]

use super::*;
use crate::test_support::make_test_session;
use rsi_common::agent_control_schema::AgentControlVerbV1 as Verb;
use rsi_common::rpc::{AgentGetIssueRequestV1, AgentUpdateIssueRequestV1};
use rsi_common::types::{IssueUpdate, NewIssue, SessionStatus};
use rusqlite::params;

const NOW: &str = "2026-11-05T01:25:06.363331228Z";

struct Fixture {
    store: Store,
    project: Uuid,
    bound: rsi_common::types::Issue,
    other: rsi_common::types::Issue,
    node: Uuid,
    bystander: Uuid,
    execution: Uuid,
}

fn issue(store: &Store, project: Uuid, title: &str) -> rsi_common::types::Issue {
    store
        .create_issue(&NewIssue {
            project_id: project,
            title: title.to_string(),
            body: format!("{title} body"),
            priority: None,
            labels: Vec::new(),
            created_by_session_id: None,
            assignee: None,
            idea_id: None,
            source_event_id: None,
            source_finding_ref: None,
        })
        .unwrap()
}

/// One running `issue-pipeline` execution whose `inputs.issue` names
/// `bound` (as `resolve_issue_input` writes it) and one running session
/// node attempt of it, bound to `node`.
fn fixture() -> Fixture {
    fixture_with(|store, project| issue(store, project, "bound Issue"))
}

fn fixture_with(bound: impl FnOnce(&Store, Uuid) -> rsi_common::types::Issue) -> Fixture {
    let store = Store::open_in_memory().unwrap();
    let project = crate::store::d04_test_project_id();
    let bound = bound(&store, project);
    let other = issue(&store, project, "other Issue");
    let mut ids = Vec::new();
    for _ in 0..2 {
        let mut session = make_test_session();
        session.status = SessionStatus::Running;
        session.project_id = Some(project);
        store.insert_session(&session).unwrap();
        ids.push(session.id);
    }
    let execution = Uuid::new_v4();
    let input = serde_json::json!({"issue": {
        "display_number": bound.display_number,
        "title": bound.title,
        "body": bound.body,
        "project_id": project,
    }});
    store
        .conn
        .execute(
            "INSERT INTO topology_executions (id,topology_name_snapshot,workflow_id,definition_json,definition_digest,project_id,requested_by_kind,repo_root,base_commit,custody_plan_json,status,input_json,created_at,updated_at)
             VALUES (?1,'issue-pipeline','wf','{}','d',?2,'manager','/tmp/repo','0000000000000000000000000000000000000000','{}','running',?3,?4,?4)",
            params![execution.to_string(), project.to_string(), input.to_string(), NOW],
        )
        .unwrap();
    store
        .conn
        .execute(
            "INSERT INTO topology_node_attempts (id,execution_id,node_id,iteration,attempt_no,node_kind,status,dedup_key,session_id,input_json,created_at,updated_at)
             VALUES (?1,?2,'implement',0,1,'session','running',?3,?4,'{}',?5,?5)",
            params![
                Uuid::new_v4().to_string(),
                execution.to_string(),
                format!("dedup-{execution}"),
                ids[0].to_string(),
                NOW
            ],
        )
        .unwrap();
    Fixture {
        store,
        project,
        bound,
        other,
        node: ids[0],
        bystander: ids[1],
        execution,
    }
}

fn get(store: &Store, caller: Uuid, number: i64) -> Result<rsi_common::types::Issue> {
    store
        .agent_get_issue(
            caller,
            &AgentGetIssueRequestV1 {
                project_id: None,
                issue_id: None,
                display_number: Some(number),
                handoffs_before_sequence: None,
                review_assignment_id: None,
            },
        )
        .map(|view| view.issue)
}

fn handoff(store: &Store, caller: Uuid, number: i64, key: &str) -> Result<i64> {
    store
        .agent_append_issue_handoff(
            caller,
            &AgentUpdateIssueRequestV1 {
                display_number: Some(number),
                handoff: Some(format!(
                    "PIPELINE HANDOFF — IMPLEMENTATION:\nRESULT abc issue=#{number} status=green"
                )),
                ..AgentUpdateIssueRequestV1::new(1, key.to_string())
            },
        )
        .map(|receipt| receipt.handoff_sequence)
}

fn set_body(f: &Fixture, issue: Uuid, body: String) {
    f.store
        .update_issue(
            issue,
            &IssueUpdate {
                body: Some(body),
                ..Default::default()
            },
        )
        .unwrap();
}

fn set_session_status(store: &Store, session: Uuid, status: &str) {
    store
        .conn
        .execute(
            "UPDATE sessions SET status=?2 WHERE id=?1",
            params![session.to_string(), status],
        )
        .unwrap();
}

fn verbs(store: &Store, caller: Uuid) -> Vec<Verb> {
    store.agent_authority_projection(caller).unwrap().verbs
}

fn assert_denied(error: &crate::error::DaemonError) {
    let text = error.to_string();
    assert!(text.contains("authority_denied"), "{text}");
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn a_live_topology_node_reads_and_hands_off_on_its_input_issue_6093() {
    let f = fixture();
    assert_eq!(
        Store::live_topology_issue_binding_on(&f.store.conn, f.node).unwrap(),
        Some((f.project, f.bound.id))
    );
    let listed = verbs(&f.store, f.node);
    assert!(listed.contains(&Verb::GetIssue), "{listed:?}");
    assert!(listed.contains(&Verb::UpdateIssue), "{listed:?}");

    assert_eq!(
        get(&f.store, f.node, f.bound.display_number).unwrap().id,
        f.bound.id
    );
    assert_eq!(
        handoff(&f.store, f.node, f.bound.display_number, "h-1").unwrap(),
        1
    );
    let (records, total) = Store::issue_handoffs_page_tx(&f.store.conn, f.bound.id, 3).unwrap();
    assert_eq!(total, 1);
    assert_eq!(records[0].author_session_id, f.node);

    assert_denied(&get(&f.store, f.node, f.other.display_number).unwrap_err());
    assert!(handoff(&f.store, f.node, f.other.display_number, "h-2").is_err());
    let (_, other_total) = Store::issue_handoffs_page_tx(&f.store.conn, f.other.id, 3).unwrap();
    assert_eq!(other_total, 0);

    // Only handoff records: a body, title or status change stays refused.
    let body = f.store.agent_update_issue(
        f.node,
        &AgentUpdateIssueRequestV1 {
            display_number: Some(f.bound.display_number),
            body: Some(format!("{}\nappended", f.bound.body)),
            ..AgentUpdateIssueRequestV1::new(f.bound.row_version, "b-1".into())
        },
    );
    assert!(body.is_err());

    // A session that is no node of the execution holds nothing.
    assert_denied(&get(&f.store, f.bystander, f.bound.display_number).unwrap_err());
    assert_denied(&handoff(&f.store, f.bystander, f.bound.display_number, "x-1").unwrap_err());
    assert!(!verbs(&f.store, f.bystander).contains(&Verb::UpdateIssue));
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn topology_body_citations_are_direct_same_project_reads_only_9016() {
    let f = fixture();
    let indirect = issue(&f.store, f.project, "indirect");
    let mut elsewhere = f.store.get_project(f.project).unwrap().unwrap();
    elsewhere.id = Uuid::new_v4();
    elsewhere.name = "elsewhere".into();
    f.store.insert_project(&elsewhere).unwrap();
    let foreign = issue(&f.store, elsewhere.id, "foreign");
    set_body(&f, f.other.id, format!("See #{}", indirect.display_number));
    set_body(
        &f,
        f.bound.id,
        format!(
            "See #{} and #{}",
            f.other.display_number, foreign.display_number
        ),
    );

    assert_eq!(
        get(&f.store, f.node, f.other.display_number).unwrap().id,
        f.other.id
    );
    assert_denied(&get(&f.store, f.node, indirect.display_number).unwrap_err());
    assert_denied(
        &f.store
            .agent_get_issue(
                f.node,
                &AgentGetIssueRequestV1 {
                    issue_id: Some(foreign.id),
                    ..Default::default()
                },
            )
            .unwrap_err(),
    );
    assert_denied(
        &f.store
            .agent_get_issue(
                f.node,
                &AgentGetIssueRequestV1 {
                    project_id: Some(elsewhere.id),
                    display_number: Some(f.other.display_number),
                    ..Default::default()
                },
            )
            .unwrap_err(),
    );

    let error = handoff(&f.store, f.node, f.other.display_number, "cited").unwrap_err();
    assert!(
        error.to_string().contains("bound_issue_wrong_issue"),
        "{error}"
    );
    assert_eq!(
        Store::issue_handoffs_page_tx(&f.store.conn, f.other.id, 3)
            .unwrap()
            .1,
        0
    );
    set_body(&f, f.bound.id, "References removed".into());
    assert_denied(&get(&f.store, f.node, f.other.display_number).unwrap_err());
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn topology_reads_the_interior_of_a_handoff_range_9016() {
    let f = fixture();
    let middle = issue(&f.store, f.project, "middle");
    let last = issue(&f.store, f.project, "last");
    f.store
        .agent_append_issue_handoff(
            f.node,
            &AgentUpdateIssueRequestV1 {
                display_number: Some(f.bound.display_number),
                handoff: Some(format!(
                    "See #{}-#{}",
                    f.other.display_number, last.display_number
                )),
                ..AgentUpdateIssueRequestV1::new(1, "range".into())
            },
        )
        .unwrap();
    for target in [&f.other, &middle, &last] {
        assert_eq!(
            get(&f.store, f.node, target.display_number).unwrap().id,
            target.id
        );
    }
}

/// #6093 (b): the node's turn ends (`Completed`, parked on its own
/// scoped_test wake) while its attempt stays running; the binding holds
/// while parked and on the resumed turn, and ends only when the attempt
/// or the execution settles.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn the_binding_survives_a_job_wake_resume_and_ends_with_the_attempt_6093() {
    let f = fixture();
    set_body(&f, f.bound.id, format!("See #{}", f.other.display_number));
    set_session_status(&f.store, f.node, "Completed");
    assert_eq!(
        Store::live_topology_issue_binding_on(&f.store.conn, f.node).unwrap(),
        Some((f.project, f.bound.id))
    );
    // The jobs_terminal wake resumes the same session.
    set_session_status(&f.store, f.node, "Running");
    assert!(verbs(&f.store, f.node).contains(&Verb::UpdateIssue));
    assert_eq!(
        get(&f.store, f.node, f.other.display_number).unwrap().id,
        f.other.id
    );
    assert_eq!(
        get(&f.store, f.node, f.bound.display_number).unwrap().id,
        f.bound.id
    );
    assert_eq!(
        handoff(&f.store, f.node, f.bound.display_number, "resume-1").unwrap(),
        1
    );

    // The attempt settles: the binding, the read and the handoff end.
    f.store
        .conn
        .execute(
            "UPDATE topology_node_attempts SET status='succeeded' WHERE session_id=?1",
            [f.node.to_string()],
        )
        .unwrap();
    assert_eq!(
        Store::live_topology_issue_binding_on(&f.store.conn, f.node).unwrap(),
        None
    );
    assert!(!verbs(&f.store, f.node).contains(&Verb::UpdateIssue));
    assert_denied(&get(&f.store, f.node, f.bound.display_number).unwrap_err());
    assert_denied(&get(&f.store, f.node, f.other.display_number).unwrap_err());
    assert_denied(&handoff(&f.store, f.node, f.bound.display_number, "late-1").unwrap_err());

    // A live attempt of a settled execution holds no binding either.
    f.store
        .conn
        .execute(
            "UPDATE topology_node_attempts SET status='running' WHERE session_id=?1",
            [f.node.to_string()],
        )
        .unwrap();
    f.store
        .conn
        .execute(
            "UPDATE topology_executions SET status='succeeded' WHERE id=?1",
            [f.execution.to_string()],
        )
        .unwrap();
    assert_denied(&get(&f.store, f.node, f.other.display_number).unwrap_err());
    assert_eq!(
        Store::live_topology_issue_binding_on(&f.store.conn, f.node).unwrap(),
        None
    );
}

/// The Issue comes only from the daemon-resolved snapshot in the
/// execution's own project: a bare number (no snapshot) or a snapshot
/// naming another project binds nothing.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn only_a_resolved_snapshot_in_the_executions_project_binds_6093() {
    let f = fixture();
    for input in [
        serde_json::json!({"issue": f.bound.display_number}),
        serde_json::json!({"issue": {
            "display_number": f.bound.display_number,
            "project_id": Uuid::new_v4(),
        }}),
        serde_json::json!({"issue": {
            "display_number": f.bound.display_number.to_string(),
            "project_id": f.project,
        }}),
    ] {
        f.store
            .conn
            .execute(
                "UPDATE topology_executions SET input_json=?2 WHERE id=?1",
                params![f.execution.to_string(), input.to_string()],
            )
            .unwrap();
        assert_eq!(
            Store::live_topology_issue_binding_on(&f.store.conn, f.node).unwrap(),
            None,
            "{input}"
        );
        assert_denied(&get(&f.store, f.node, f.bound.display_number).unwrap_err());
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn consult_note_and_context_follow_the_live_topology_input() {
    let f = fixture();
    let session = f.store.get_session(f.node).unwrap().unwrap();
    let mut project = f.store.get_project(f.project).unwrap().unwrap();
    project.path = Some(session.working_dir);
    f.store.update_project(&project).unwrap();
    let scope = |note, input, expected| {
        f.store
            .consult_issue_scope(f.node, Some(f.project), note, &[input], false, expected)
    };
    let (accepted, empty) = scope(f.bound.id, f.bound.id, None).unwrap();
    assert!(empty.is_empty());
    assert_eq!(
        scope(f.bound.id, f.bound.id, Some(&accepted)).unwrap().1,
        [f.bound.body]
    );
    assert_denied(&scope(f.bound.id, f.other.id, None).unwrap_err());
    assert!(scope(f.other.id, f.bound.id, None).is_err());
    f.store
        .conn
        .execute(
            "UPDATE topology_node_attempts SET status='succeeded' WHERE session_id=?1",
            [f.node.to_string()],
        )
        .unwrap();
    assert!(scope(f.bound.id, f.bound.id, Some(&accepted)).is_err());
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn a_live_topology_node_reads_the_job_its_owner_selected_on_the_input_issue_7485() {
    let f = fixture();
    let mut job = crate::store::manager_obligations::test_support::job(f.bystander);
    job.project_id = Some(f.project);
    f.store.insert_agent_job(&job, chrono::Utc::now()).unwrap();
    let readable = |reader: Uuid| {
        f.store
            .get_agent_job_for_reader(reader, job.id, false)
            .unwrap()
            .is_some()
    };
    assert!(!readable(f.node));
    assert!(!f.store.job_is_open_issue_evidence(job.id).unwrap());

    f.store
        .conn
        .execute(
            "INSERT INTO issue_handoffs
               (issue_id,sequence,project_id,author_session_id,idempotency_key,body,created_at)
             VALUES (?1,1,?2,?3,'owner-7485',?4,?5)",
            params![
                f.bound.id.to_string(),
                f.project.to_string(),
                f.bystander.to_string(),
                format!("failed job {}", job.id),
                NOW
            ],
        )
        .unwrap();
    assert!(readable(f.node));
    assert!(f.store.job_is_open_issue_evidence(job.id).unwrap());
    assert!(!f.store.job_watchable_by(f.node, job.id).unwrap());

    f.store
        .update_issue_status(f.bound.id, rsi_common::types::IssueStatus::Closed)
        .unwrap();
    assert!(!readable(f.node), "a closed Issue ends the grant");
    f.store
        .update_issue_status(f.bound.id, rsi_common::types::IssueStatus::Open)
        .unwrap();
    assert!(readable(f.node));

    f.store
        .conn
        .execute(
            "UPDATE topology_node_attempts SET status='succeeded' WHERE session_id=?1",
            [f.node.to_string()],
        )
        .unwrap();
    assert!(!readable(f.node), "the grant ends with the assignment");
    assert!(f.store.job_is_open_issue_evidence(job.id).unwrap());

    f.store
        .update_issue_status(f.bound.id, rsi_common::types::IssueStatus::Closed)
        .unwrap();
    assert!(!f.store.job_is_open_issue_evidence(job.id).unwrap());
}

// #9507: point 2, a statement's Issue takes hand edits and hand status changes like any other Issue.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn a_statement_issue_takes_hand_edits_and_status_changes_like_any_other_9507() {
    use rsi_common::types::IssueStatus;
    let f = fixture_with(|store, project| {
        let body = "Statement: s holds.\nCheck: none\n";
        let pass = store.begin_statement_pass(project).unwrap();
        let opened = pass.open("s", "Statement s: s holds.", body).unwrap();
        pass.commit(true).unwrap();
        opened
    });
    let number = f.bound.display_number;
    assert_eq!(
        f.store.bound_statement(&f.bound).unwrap().as_deref(),
        Some("s")
    );
    assert_eq!(handoff(&f.store, f.node, number, "h1").unwrap(), 1);
    let edit = rsi_common::types::IssueUpdate {
        labels: Some(vec!["dispatch:manual".into()]),
        title: Some("Retired statement s".into()),
        ..Default::default()
    };
    let edited = f.store.update_issue(f.bound.id, &edit).unwrap();
    assert_eq!(edited.labels, vec!["dispatch:manual".to_owned()]);
    assert_eq!(edited.title, "Retired statement s");
    assert_eq!(edited.body, f.bound.body);

    let cancelled = f
        .store
        .update_issue_status(f.bound.id, IssueStatus::Cancelled)
        .unwrap();
    assert_eq!(cancelled.status, IssueStatus::Cancelled);
    let reopened = f
        .store
        .update_issue_status(f.bound.id, IssueStatus::Open)
        .unwrap();
    assert_eq!(reopened.status, IssueStatus::Open);
    let closed = f
        .store
        .update_issue_status(f.bound.id, IssueStatus::Closed)
        .unwrap();
    assert_eq!(closed.status, IssueStatus::Closed);
}

fn add_attempt(f: &Fixture, session: Uuid, node_id: &str, node_kind: &str) {
    f.store
        .conn
        .execute(
            "INSERT INTO topology_node_attempts (id,execution_id,node_id,iteration,attempt_no,node_kind,status,dedup_key,session_id,input_json,created_at,updated_at)
             VALUES (?1,?2,?3,0,1,?4,'running',?5,?6,'{}',?7,?7)",
            params![
                Uuid::new_v4().to_string(),
                f.execution.to_string(),
                node_id,
                node_kind,
                format!("dedup-{node_id}-{session}"),
                session.to_string(),
                NOW
            ],
        )
        .unwrap();
}

// #8972: F4b2a1b1a1b, a fix or repair node's session is bound to the execution's Issue like the implement node's.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn a_fix_or_repair_node_session_is_bound_to_the_execution_issue_8972() {
    for node_id in ["fix", "repair"] {
        let f = fixture();
        add_attempt(&f, f.bystander, node_id, "session");
        assert_eq!(
            Store::live_topology_issue_binding_on(&f.store.conn, f.bystander).unwrap(),
            Some((f.project, f.bound.id)),
            "{node_id}"
        );
        assert_eq!(
            get(&f.store, f.bystander, f.bound.display_number)
                .unwrap()
                .id,
            f.bound.id,
            "{node_id}"
        );
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn a_review_node_session_is_bound_to_the_statement_issue_8984() {
    let f = fixture_with(|store, project| {
        let pass = store.begin_statement_pass(project).unwrap();
        let opened = pass
            .open("s", "Statement s: s holds.", "Check: none")
            .unwrap();
        pass.commit(true).unwrap();
        opened
    });
    add_attempt(&f, f.bystander, "review", "review");
    assert_eq!(
        Store::live_topology_issue_binding_on(&f.store.conn, f.bystander).unwrap(),
        Some((f.project, f.bound.id))
    );
    assert_eq!(
        get(&f.store, f.bystander, f.bound.display_number)
            .unwrap()
            .id,
        f.bound.id
    );
    assert_eq!(
        handoff(
            &f.store,
            f.bystander,
            f.bound.display_number,
            "review-handoff"
        )
        .unwrap(),
        1
    );
    f.store
        .conn
        .execute(
            "UPDATE topology_node_attempts SET status='succeeded' WHERE session_id=?1",
            [f.bystander.to_string()],
        )
        .unwrap();
    assert_eq!(
        Store::live_topology_issue_binding_on(&f.store.conn, f.bystander).unwrap(),
        None
    );
}

fn add_run(f: &Fixture, session: Uuid, project: Uuid, number: i64) {
    let execution = Uuid::new_v4();
    let input = serde_json::json!({"issue": {"display_number": number, "project_id": project}});
    f.store
        .conn
        .execute(
            "INSERT INTO topology_executions (id,topology_name_snapshot,workflow_id,definition_json,definition_digest,project_id,requested_by_kind,repo_root,base_commit,custody_plan_json,status,input_json,created_at,updated_at)
             VALUES (?1,'issue-pipeline','wf','{}','d',?2,'manager','/tmp/repo','0000000000000000000000000000000000000000','{}','running',?3,?4,?4)",
            params![execution.to_string(), project.to_string(), input.to_string(), NOW],
        )
        .unwrap();
    f.store
        .conn
        .execute(
            "INSERT INTO topology_node_attempts (id,execution_id,node_id,iteration,attempt_no,node_kind,status,dedup_key,session_id,input_json,created_at,updated_at)
             VALUES (?1,?2,'implement',0,1,'session','running',?3,?4,'{}',?5,?5)",
            params![
                Uuid::new_v4().to_string(),
                execution.to_string(),
                format!("dedup-{execution}"),
                session.to_string(),
                NOW
            ],
        )
        .unwrap();
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn an_execution_on_another_issue_binds_its_session_to_that_issue_only_8974() {
    let f = fixture();
    add_run(&f, f.bystander, f.project, f.other.display_number);
    assert_eq!(
        Store::live_topology_issue_binding_on(&f.store.conn, f.bystander).unwrap(),
        Some((f.project, f.other.id))
    );
    assert_denied(&get(&f.store, f.bystander, f.bound.display_number).unwrap_err());
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn an_execution_in_another_project_on_the_same_number_binds_nothing_8974() {
    let f = fixture();
    let mut elsewhere = f.store.get_project(f.project).unwrap().unwrap();
    elsewhere.id = Uuid::new_v4();
    elsewhere.name = "elsewhere".into();
    f.store.insert_project(&elsewhere).unwrap();
    add_run(&f, f.bystander, elsewhere.id, f.bound.display_number);
    assert_eq!(
        Store::live_topology_issue_binding_on(&f.store.conn, f.bystander).unwrap(),
        None
    );
    assert_denied(&get(&f.store, f.bystander, f.bound.display_number).unwrap_err());
}
