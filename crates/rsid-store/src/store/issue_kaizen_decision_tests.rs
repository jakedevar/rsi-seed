use super::*;
use crate::test_support::test_session;
use rsi_common::decision::DecisionAttach;
use rsi_common::types::{Issue, IssueStatus, NewIssue, SessionKind};
use std::path::PathBuf;

fn setup() -> (Store, Uuid) {
    let store = Store::open_in_memory().unwrap();
    let mut ids = Vec::new();
    for kind in [SessionKind::Group, SessionKind::Epic, SessionKind::Task] {
        let id = Uuid::new_v4();
        let mut session = test_session(id, PathBuf::from("/tmp/decision"));
        session.session_kind = kind;
        session.parent_id = ids.last().copied();
        store.insert_session(&session).unwrap();
        ids.push(id);
    }
    store.set_lead_session(ids[1], Some(ids[2])).unwrap();
    (store, ids[2])
}

fn filing(caller: Uuid, title: &str) -> NewIssue {
    NewIssue {
        project_id: crate::store::d04_test_project_id(),
        title: title.into(),
        body: "[observed] the report".into(),
        labels: vec!["bug".into()],
        priority: Some(3),
        created_by_session_id: Some(caller),
        assignee: None,
        idea_id: None,
        source_event_id: None,
        source_finding_ref: None,
    }
}

fn attach(
    store: &Store,
    caller: Uuid,
    new: &NewIssue,
    key: &str,
    distinct: &[u32],
    number: i64,
) -> (crate::store::IdempotentIssueCreate, bool) {
    let mut attach = DecisionAttach {
        number,
        applied: false,
    };
    let outcome = store
        .create_agent_issue_with_decision(
            caller,
            Uuid::new_v5(&caller, key.as_bytes()),
            new,
            key,
            false,
            distinct,
            &mut attach,
            None,
        )
        .unwrap();
    (outcome, attach.applied)
}

fn handoffs(store: &Store, issue: Uuid) -> Vec<String> {
    let mut statement = store
        .conn
        .prepare("SELECT body FROM issue_handoffs WHERE issue_id=?1 ORDER BY sequence")
        .unwrap();
    statement
        .query_map([issue.to_string()], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_chosen_issue_receives_the_whole_report_and_a_replay_adds_nothing() {
    let (store, caller) = setup();
    let target = store.create_issue(&filing(caller, "queue stalls")).unwrap();
    let report = filing(caller, "the merge queue never finishes");
    let (first, applied) = attach(&store, caller, &report, "k", &[], target.display_number);
    assert!(applied);
    assert_eq!(first.evidence_added_to, Some(target.display_number));
    assert!(first.deduplicated && first.create_fields_match);
    let notes = handoffs(&store, target.id);
    assert_eq!(notes.len(), 1);
    assert!(
        notes[0].starts_with("Duplicate-at-filing evidence "),
        "{}",
        notes[0]
    );
    assert!(notes[0].contains(&report.title) && notes[0].contains(&report.body));
    let (replay, _) = attach(&store, caller, &report, "k", &[], target.display_number);
    assert_eq!(replay.evidence_added_to, Some(target.display_number));
    assert_eq!(handoffs(&store, target.id).len(), 1);
    let issues: i64 = store
        .conn
        .query_row("SELECT COUNT(*) FROM issues", [], |row| row.get(0))
        .unwrap();
    assert_eq!(issues, 1, "no duplicate Issue was created");
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_model_choice_never_absorbs_a_protected_report_or_reaches_a_closed_issue() {
    let (store, caller) = setup();
    let target = store.create_issue(&filing(caller, "queue stalls")).unwrap();
    let closed = store.create_issue(&filing(caller, "old stall")).unwrap();
    store
        .update_issue_status(closed.id, IssueStatus::Closed)
        .unwrap();
    let mut p1 = filing(caller, "p1 stall");
    p1.priority = Some(1);
    let mut andon = filing(caller, "andon stall");
    andon.labels = vec!["andon".into()];
    let mut operator = filing(caller, "operator stall");
    operator.labels = vec!["operator-request".into()];
    let mut signature = filing(caller, "signature stall");
    signature.body = format!(
        "see ```{}``` below",
        rsi_common::failure_signature::FENCE_INFO
    );
    let excluded = [u32::try_from(target.display_number).unwrap()];
    let cases: [(&NewIssue, &[u32], i64); 6] = [
        (&p1, &[], target.display_number),
        (&andon, &[], target.display_number),
        (&operator, &[], target.display_number),
        (&signature, &[], target.display_number),
        (
            &filing(caller, "judged distinct"),
            &excluded,
            target.display_number,
        ),
        (&filing(caller, "closed target"), &[], closed.display_number),
    ];
    for (new, distinct, number) in cases {
        let (outcome, applied) = attach(&store, caller, new, &new.title, distinct, number);
        assert!(!applied, "{}", new.title);
        assert_eq!(outcome.evidence_added_to, None, "{}", new.title);
        assert_eq!(outcome.issue.title, new.title);
    }
    assert!(handoffs(&store, target.id).is_empty());
}

fn issue(store: &Store, caller: Uuid, title: &str, body: &str) -> Issue {
    let mut new = filing(caller, title);
    new.body = body.into();
    store.create_issue(&new).unwrap()
}

fn bound_worker(store: &Store, bound: &Issue, related: &[i64]) -> Uuid {
    let worker = Uuid::new_v4();
    store
        .insert_session(&test_session(worker, PathBuf::from("/tmp/decision-worker")))
        .unwrap();
    launch(
        store,
        worker,
        &serde_json::json!({"issue_id": bound.id, "related": related}),
    );
    worker
}

fn launch(store: &Store, target: Uuid, binding: &serde_json::Value) {
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
    store
        .conn
        .execute(
            "INSERT INTO harness_manager_v2_operations(id,project_id,manager_session_id,
                scope_version,policy_version,idempotency_key,fingerprint,kind,payload_json,
                state,target_session_id,outcome_json,not_before,created_at,updated_at)
             VALUES(?1,?2,?3,1,1,?1,'fixture','lifecycle_action',?4,'succeeded',?3,'{}',?5,?5,?5)",
            params![
                Uuid::new_v4().to_string(),
                crate::store::d04_test_project_id().to_string(),
                target.to_string(),
                serde_json::json!({"issue_binding": binding}).to_string(),
                now
            ],
        )
        .unwrap();
}

fn handoff(store: &Store, issue: Uuid, author: Uuid, key: &str, body: &str) {
    store
        .conn
        .execute(
            "INSERT INTO issue_handoffs (issue_id,sequence,project_id,author_session_id,idempotency_key,body,created_at)
             SELECT ?1,COALESCE(MAX(sequence),0)+1,?2,?3,?4,?5,?6 FROM issue_handoffs WHERE issue_id=?1",
            params![
                issue.to_string(),
                crate::store::d04_test_project_id().to_string(),
                author.to_string(),
                key,
                body,
                chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
            ],
        )
        .unwrap();
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn one_snapshot_admits_a_bound_worker_to_exactly_its_own_sources_8230() {
    let (store, lead) = setup();
    let all: Vec<Issue> = (0..14)
        .map(|n| issue(&store, lead, &format!("candidate {n}"), "report"))
        .collect();
    let number = |n: usize| all[n].display_number;
    let own = issue(&store, lead, "own", &format!("see #{}", number(0)));
    let worker = bound_worker(&store, &own, &[number(1)]);
    launch(
        &store,
        lead,
        &serde_json::json!({"issue_id": all[2].id, "review_of": own.display_number}),
    );
    let old = format!("see #{} and #{}-#{}", number(3), number(4), number(6));
    handoff(&store, own.id, worker, "oldest", &old);
    for n in 0..63 {
        handoff(
            &store,
            own.id,
            worker,
            &format!("filler-{n}"),
            "no selector",
        );
    }
    let recent = format!("see #{}-#{}", number(7), number(9));
    handoff(&store, own.id, worker, "newest", &recent);
    let evidence = format!("see #{}", number(10));
    handoff(
        &store,
        own.id,
        worker,
        "kaizen-intake:v1:report:1",
        &evidence,
    );

    let mut ids: Vec<Uuid> = all.iter().map(|issue| issue.id).collect();
    ids.push(own.id);
    // #8230: 5 sits in a range older than the newest 64 handoffs; 10 is cited only by intake evidence.
    let expected: std::collections::HashSet<Uuid> = [0, 1, 2, 3, 4, 6, 7, 8, 9]
        .iter()
        .map(|&n| all[n].id)
        .chain([own.id])
        .collect();
    let project = own.project_id;
    assert_eq!(
        store.agent_reads_issues(worker, project, &ids).unwrap(),
        expected
    );
    for id in &ids {
        let request = rsi_common::rpc::AgentGetIssueRequestV1 {
            issue_id: Some(*id),
            display_number: None,
            project_id: None,
            handoffs_before_sequence: None,
            review_assignment_id: None,
        };
        assert_eq!(
            store.agent_get_issue(worker, &request).is_ok(),
            expected.contains(id)
        );
    }
    assert_eq!(
        store.agent_reads_issues(lead, project, &ids).unwrap(),
        ids.iter().copied().collect()
    );
    assert!(
        store
            .agent_reads_issues(worker, Uuid::new_v4(), &ids)
            .unwrap()
            .is_empty()
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_bound_worker_scope_is_loaded_once_not_once_per_candidate_8230() {
    use crate::sandbox::startup_restore_tests::vm_ops_during;

    let (mut store, lead) = setup();
    let ids: Vec<Uuid> = (0..200)
        .map(|n| issue(&store, lead, &format!("candidate {n}"), "report").id)
        .collect();
    let own = issue(&store, lead, "own", "no citation");
    let worker = bound_worker(&store, &own, &[]);
    for n in 0..64 {
        handoff(&store, own.id, worker, &format!("note-{n}"), "no selector");
    }
    let project = own.project_id;
    let mut cost = |targets: &[Uuid]| {
        let (readable, ops) = vm_ops_during(&mut store, |store| {
            store.agent_reads_issues(worker, project, targets).unwrap()
        });
        assert!(readable.is_empty());
        ops
    };
    let (few, many) = (cost(&ids[..20]), cost(&ids));
    // #8230: a further candidate costs one keyed lookup, not another scope resolution.
    let per_candidate = (many - few) / 180;
    assert!(per_candidate < 40, "{per_candidate} VM ops per candidate");
}
