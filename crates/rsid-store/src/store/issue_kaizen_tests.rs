use super::*;
use crate::test_support::test_session;
use std::path::PathBuf;

// #8230: with no launch, only `bound`'s own text can grant `target`.
fn assert_text_grant(store: &Store, caller: Uuid, bound: &Issue, target: &Issue, expected: bool) {
    for launch_worker in [Some(caller), None] {
        let reads = Store::bound_issue_reads_on(
            &store.conn,
            launch_worker,
            bound.project_id,
            bound.id,
            &[target.id],
        )
        .unwrap();
        assert_eq!(reads.contains(&target.id), expected, "{launch_worker:?}");
    }
}

fn setup() -> (Store, Uuid) {
    let store = Store::open_in_memory().unwrap();
    let caller = Uuid::new_v4();
    store
        .insert_session(&test_session(caller, PathBuf::from("/tmp/kaizen")))
        .unwrap();
    (store, caller)
}

fn report(caller: Uuid, title: &str) -> NewIssue {
    NewIssue {
        project_id: crate::store::d04_test_project_id(),
        title: title.into(),
        body: "[observed] complete report text\nsecond line of evidence".into(),
        labels: vec!["kaizen".into()],
        priority: Some(3),
        created_by_session_id: Some(caller),
        assignee: None,
        idea_id: None,
        source_event_id: None,
        source_finding_ref: None,
    }
}

fn file(
    store: &Store,
    caller: Uuid,
    new: &NewIssue,
    key: &str,
    distinct: &[u32],
) -> IdempotentIssueCreate {
    store
        .create_agent_issue_with_kaizen_intake(
            caller,
            Uuid::new_v5(&caller, key.as_bytes()),
            new,
            key,
            false,
            distinct,
            None,
        )
        .unwrap()
}

fn fill(store: &Store, caller: Uuid) -> Vec<Issue> {
    (0..5)
        .map(|n| {
            let title = format!("Distinct failure {n}");
            let result = file(store, caller, &report(caller, &title), &title, &[]);
            assert!(!result.deduplicated);
            assert_eq!(
                (result.evidence_added_to, result.recorded_in_overflow),
                (None, None)
            );
            result.issue
        })
        .collect()
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn evidence_is_attributed_lossless_and_projection_free_and_replays_original_receipt() {
    let (store, caller) = setup();
    let original = file(
        &store,
        caller,
        &report(caller, "kaizen: Drain loses tail"),
        "first",
        &[],
    );
    let duplicate = report(caller, "DRAIN   loses tail");
    let result = file(&store, caller, &duplicate, "evidence", &[]);
    assert_eq!(
        result.evidence_added_to,
        Some(original.issue.display_number)
    );
    assert_eq!(result.recorded_in_overflow, None);
    assert_eq!(
        store.get_issue(original.issue.id).unwrap().unwrap(),
        original.issue
    );
    let (notes, count) = Store::issue_handoffs_page_tx(&store.conn, original.issue.id, 64).unwrap();
    assert_eq!(count, 1);
    assert_eq!(notes[0].author_session_id, caller);
    assert!(notes[0].body.contains(&duplicate.body));
    assert!(notes[0].body.contains(&duplicate.title));
    assert_eq!(
        store
            .conn
            .query_row("SELECT COUNT(*) FROM scheduled_jobs", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
    store
        .update_issue(
            original.issue.id,
            &IssueUpdate {
                title: Some("Edited projection".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let replay = file(&store, caller, &duplicate, "evidence", &[]);
    assert_eq!(replay.issue, result.issue);
    assert_eq!(replay.evidence_added_to, result.evidence_added_to);
    assert_eq!(
        Store::issue_handoffs_page_tx(&store.conn, original.issue.id, 64)
            .unwrap()
            .1,
        1
    );
    let mut changed = duplicate.clone();
    changed.body.push_str("changed payload");
    assert!(!file(&store, caller, &changed, "evidence", &[]).create_fields_match);
    assert_eq!(
        Store::issue_handoffs_page_tx(&store.conn, original.issue.id, 64)
            .unwrap()
            .1,
        1
    );
    let first_replay = file(
        &store,
        caller,
        &report(caller, "kaizen: Drain loses tail"),
        "first",
        &[],
    );
    assert_eq!(first_replay.issue, original.issue);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn sixth_and_later_reports_share_durable_overflow_and_priority_one_still_matches() {
    let (store, caller) = setup();
    let created = fill(&store, caller);
    let overflow_report = report(caller, "Sixth distinct cause");
    let sixth = file(&store, caller, &overflow_report, "sixth", &[]);
    assert_eq!(sixth.recorded_in_overflow, Some(sixth.issue.display_number));
    assert_eq!(sixth.evidence_added_to, None);
    assert_eq!(sixth.issue.labels, ["standing", "kaizen-overflow"]);
    let seventh = file(
        &store,
        caller,
        &report(caller, "Seventh distinct cause"),
        "seventh",
        &[],
    );
    assert_eq!(sixth.issue.id, seventh.issue.id);
    let (notes, total) = Store::issue_handoffs_page_tx(&store.conn, sixth.issue.id, 64).unwrap();
    assert_eq!(total, 2);
    assert!(notes[0].body.contains(&overflow_report.body));
    let replay = file(&store, caller, &overflow_report, "sixth", &[]);
    assert_eq!(replay.issue, sixth.issue);
    assert_eq!(replay.recorded_in_overflow, sixth.recorded_in_overflow);
    assert_eq!(
        Store::issue_handoffs_page_tx(&store.conn, sixth.issue.id, 64)
            .unwrap()
            .1,
        2
    );
    let mut p1 = report(caller, "Emergency distinct cause");
    p1.priority = Some(1);
    let emergency = file(&store, caller, &p1, "p1", &[]);
    assert!(!emergency.deduplicated);
    let p1_again = file(&store, caller, &p1, "p1-again", &[]);
    assert_eq!(
        p1_again.evidence_added_to,
        Some(emergency.issue.display_number)
    );
    p1.title = created[0].title.clone();
    assert_eq!(
        file(&store, caller, &p1, "p1-matches-normal", &[]).evidence_added_to,
        Some(created[0].display_number)
    );
    // Priority and labels may change, but original slot consumption cannot.
    store
        .update_issue(
            created[0].id,
            &IssueUpdate {
                priority: Some(Some(1)),
                labels: Some(vec!["other".into()]),
                ..Default::default()
            },
        )
        .unwrap();
    store
        .update_issue_status(created[0].id, IssueStatus::Closed)
        .unwrap();
    let tx = store.conn.unchecked_transaction().unwrap();
    assert_eq!(
        Store::kaizen_count_on_day(&tx, overflow_report.project_id, Utc::now()).unwrap(),
        5
    );
    assert_eq!(
        Store::kaizen_count_on_day(
            &tx,
            overflow_report.project_id,
            Utc::now() + chrono::Duration::days(1)
        )
        .unwrap(),
        0
    );
    assert!(
        Store::kaizen_intake_tx(
            &tx,
            caller,
            Uuid::new_v4(),
            &report(caller, "Next UTC day cause"),
            "tomorrow",
            &[],
            None, // test-host-dependencies: allow the next day is relative to rows this test just wrote
            Utc::now() + chrono::Duration::days(1)
        )
        .unwrap()
        .is_none()
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_closed_match_receives_the_recurred_report_and_stays_closed_8526() {
    let (store, caller) = setup();
    let created = fill(&store, caller);
    let closed = store
        .update_issue_status(created[2].id, IssueStatus::Closed)
        .unwrap();
    let new = report(caller, "kaizen: Distinct failure 2");
    let result = file(&store, caller, &new, "recurred", &[]);
    assert_eq!(result.evidence_added_to, Some(closed.display_number));
    assert_eq!(result.recorded_in_overflow, None);
    assert_eq!(result.issue, closed);
    assert_eq!(store.get_issue(closed.id).unwrap().unwrap(), closed);
    assert_eq!(store.list_issues(&Default::default()).unwrap().len(), 5);
    let (notes, count) = Store::issue_handoffs_page_tx(&store.conn, closed.id, 64).unwrap();
    assert_eq!(count, 1);
    assert!(notes[0].body.contains(&new.body));
    let replay = file(&store, caller, &new, "recurred", &[]);
    assert_eq!(replay.issue, closed);
    assert_eq!(replay.evidence_added_to, result.evidence_added_to);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn an_active_match_wins_then_the_most_recently_closed_8526() {
    let (store, caller) = setup();
    let new = report(caller, "Same recurring cause");
    let first = file(&store, caller, &new, "first", &[]).issue;
    let number = |issue: &Issue| issue.display_number as u32;
    let second = file(&store, caller, &new, "second", &[number(&first)]).issue;
    let active = file(
        &store,
        caller,
        &new,
        "active",
        &[number(&first), number(&second)],
    )
    .issue;
    store
        .update_issue_status(first.id, IssueStatus::Closed)
        .unwrap();
    store
        .update_issue_status(second.id, IssueStatus::Closed)
        .unwrap();
    assert_eq!(
        file(&store, caller, &new, "to-active", &[]).evidence_added_to,
        Some(active.display_number)
    );
    assert_eq!(
        file(&store, caller, &new, "to-latest", &[number(&active)]).evidence_added_to,
        Some(second.display_number)
    );
    assert_eq!(
        file(
            &store,
            caller,
            &new,
            "to-earlier",
            &[number(&active), number(&second)]
        )
        .evidence_added_to,
        Some(first.display_number)
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn cancelled_issues_and_the_overflow_issue_never_receive_a_match_8526() {
    let (store, caller) = setup();
    let created = fill(&store, caller);
    store
        .update_issue_status(created[0].id, IssueStatus::Cancelled)
        .unwrap();
    let sixth = file(
        &store,
        caller,
        &report(caller, &created[0].title),
        "after-cancel",
        &[],
    );
    assert_eq!(sixth.evidence_added_to, None);
    assert_eq!(sixth.recorded_in_overflow, Some(sixth.issue.display_number));
    store
        .update_issue(
            sixth.issue.id,
            &IssueUpdate {
                labels: Some(vec!["kaizen".into(), "kaizen-overflow".into()]),
                ..Default::default()
            },
        )
        .unwrap();
    store
        .update_issue_status(sixth.issue.id, IssueStatus::Closed)
        .unwrap();
    let mut named_like_overflow = report(caller, &sixth.issue.title);
    named_like_overflow.priority = Some(1);
    let filed = file(&store, caller, &named_like_overflow, "overflow-title", &[]);
    assert!(!filed.deduplicated);
    assert_eq!(filed.issue.title, sixth.issue.title);
    assert_ne!(filed.issue.id, sixth.issue.id);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn override_skips_matches_but_not_budget_and_nonkaizen_and_andon_keep_their_paths() {
    let (store, caller) = setup();
    let new = report(caller, "Same generic title");
    let first = file(&store, caller, &new, "one", &[]);
    let second = file(
        &store,
        caller,
        &new,
        "two",
        &[first.issue.display_number as u32],
    );
    assert!(!second.deduplicated);
    assert_ne!(first.issue.id, second.issue.id);
    for n in 0..3 {
        file(
            &store,
            caller,
            &report(caller, &format!("Other cause {n}")),
            &format!("other-{n}"),
            &[],
        );
    }
    let overflow = file(
        &store,
        caller,
        &new,
        "three",
        &[
            first.issue.display_number as u32,
            second.issue.display_number as u32,
        ],
    );
    assert_eq!(
        overflow.recorded_in_overflow,
        Some(overflow.issue.display_number)
    );
    let mut ordinary = report(caller, "Ordinary report");
    ordinary.labels = vec!["bug".into()];
    assert!(!file(&store, caller, &ordinary, "ordinary", &[]).deduplicated);
    ordinary.labels = vec!["kaizen".into(), "andon".into()];
    assert!(!file(&store, caller, &ordinary, "andon", &[]).deduplicated);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn failed_append_rolls_back_report_and_receipt_together() {
    let (store, caller) = setup();
    let created = fill(&store, caller);
    let new = report(caller, "Failure during overflow insertion");
    fail_next_issue_write(IssueWriteFault::BeforeCommit);
    assert!(
        store
            .create_agent_issue_with_kaizen_intake(
                caller,
                Uuid::new_v5(&caller, b"retry"),
                &new,
                "retry",
                false,
                &[],
                None,
            )
            .is_err()
    );
    assert_eq!(store.list_issues(&Default::default()).unwrap().len(), 5);
    let retried = file(&store, caller, &new, "retry", &[]);
    assert_eq!(
        retried.recorded_in_overflow,
        Some(retried.issue.display_number)
    );
    let evidence = report(caller, &created[0].title);
    fail_next_issue_write(IssueWriteFault::BeforeCommit);
    assert!(
        store
            .create_agent_issue_with_kaizen_intake(
                caller,
                Uuid::new_v5(&caller, b"retry-evidence"),
                &evidence,
                "retry-evidence",
                false,
                &[],
                None,
            )
            .is_err()
    );
    assert_eq!(
        Store::issue_handoffs_page_tx(&store.conn, created[0].id, 64)
            .unwrap()
            .1,
        0
    );
    assert_eq!(
        file(&store, caller, &evidence, "retry-evidence", &[]).evidence_added_to,
        Some(created[0].display_number)
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn matcher_preserves_distinct_paths_flags_and_concrete_corpus_causes() {
    assert!(strong_match(
        "kaizen: Drain loses tail",
        "DRAIN  loses tail"
    ));
    for (left, right) in [
        ("failure at /tmp/a-b", "failure at /tmp/a/b"),
        ("test --exact fails", "test exact fails"),
        ("", "kaizen:"),
        (
            "shared sccache client leases do not serialize fixed-socket server startup",
            "sccache handover does not drain compiles already running under the pre-5502 wrapper",
        ),
        (
            "daemon restart loses a draining sccache server's ownership after its listener closes",
            "sccache stop command can hang before the handover's exit timeout starts",
        ),
    ] {
        assert!(
            !strong_match(left, right),
            "distinct causes: {left:?}, {right:?}"
        );
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn full_size_utf8_report_round_trips_without_becoming_a_result_or_read_grant() {
    let (store, caller) = setup();
    let roots = fill(&store, caller);
    let mut large = report(caller, &roots[0].title);
    large.body = "é".repeat(32_768);
    let result = file(&store, caller, &large, "full-size", &[]);
    assert_eq!(result.evidence_added_to, Some(roots[0].display_number));
    let (parts, count) = Store::issue_handoffs_page_tx(&store.conn, roots[0].id, 64).unwrap();
    assert_eq!(count, 2);
    let reconstructed = parts
        .iter()
        .map(|part| {
            assert!(part.body.len() <= 65_536);
            part.body.split_once("\n\n").unwrap().1
        })
        .collect::<String>();
    assert!(reconstructed.ends_with(&large.body));
    assert!(!store.latest_turn_reported(caller).unwrap());
    assert!(!store.latest_turn_reported_in_declared_form(caller).unwrap());
    let mut cites = report(caller, &roots[0].title);
    cites.body = format!(
        "PIPELINE HANDOFF — IMPLEMENTATION:\nRESULT deadbeefcafe status=green\nContext #{}",
        roots[1].display_number
    );
    file(&store, caller, &cites, "embedded-marker", &[]);
    assert_text_grant(&store, caller, &roots[0], &roots[1], false);
    assert!(!store.latest_turn_reported(caller).unwrap());
    assert_eq!(
        file(&store, caller, &large, "full-size", &[]).evidence_added_to,
        result.evidence_added_to
    );
    assert_eq!(
        Store::issue_handoffs_page_tx(&store.conn, roots[0].id, 64)
            .unwrap()
            .1,
        3
    );
    // A real final result remains the control handoff after later evidence.
    store.conn.execute(
        "INSERT INTO issue_handoffs (issue_id,sequence,project_id,author_session_id,idempotency_key,body,created_at)
         VALUES (?1,4,?2,?3,'real-final','PIPELINE HANDOFF — IMPLEMENTATION:\nRESULT deadbeefcafe status=green',?4)",
        params![roots[0].id.to_string(), cites.project_id.to_string(), caller.to_string(), canonical_timestamp(Utc::now())],
    ).unwrap();
    file(&store, caller, &cites, "after-final", &[]);
    assert!(store.latest_turn_reported(caller).unwrap());
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn expanded_full_size_report_with_distinct_override_is_recorded() {
    let (store, caller) = setup();
    let root = file(&store, caller, &report(caller, "Root"), "root", &[]);
    let number = root.issue.display_number as u32;
    let mut large = report(caller, "Root");
    large.body = format!(
        "{}\n\nKaizen causes judged distinct by reporter: #{number}.",
        "x".repeat(65_536)
    );
    let result = file(&store, caller, &large, "expanded", &[number]);
    assert_eq!(
        result.recorded_in_overflow,
        Some(result.issue.display_number)
    );
    let replay = file(&store, caller, &large, "expanded", &[number]);
    assert_eq!(replay.recorded_in_overflow, result.recorded_in_overflow);
    assert!(replay.create_fields_match);
    let (parts, count) = Store::issue_handoffs_page_tx(&store.conn, result.issue.id, 64).unwrap();
    assert_eq!(count, 2);
    let body = parts
        .iter()
        .map(|part| part.body.split_once("\n\n").unwrap().1)
        .collect::<String>();
    assert!(body.ends_with(&large.body));
    let mut changed = large.clone();
    changed.body.push('!');
    assert!(!file(&store, caller, &changed, "expanded", &[number]).create_fields_match);

    let evidence = file(&store, caller, &large, "evidence-expanded", &[]);
    assert_eq!(evidence.evidence_added_to, Some(root.issue.display_number));
    assert_eq!(
        file(&store, caller, &large, "evidence-expanded", &[]).evidence_added_to,
        evidence.evidence_added_to
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn bound_worker_can_file_evidence_but_cannot_edit_another_issue() {
    use rsi_common::harness_manager::HarnessManagerConfigV1;
    use rsi_common::harness_manager_v2::{
        ManagerActionStateV2, ManagerActionV2, ManagerLaunchChoiceV2,
    };
    use rsi_common::types::{SessionKind, SessionProvider, SessionStatus};
    let (store, caller) = setup();
    store
        .update_session_status(caller, SessionStatus::Running)
        .unwrap();
    let pm = Uuid::new_v4();
    store
        .insert_session(&test_session(pm, PathBuf::from("/tmp/kaizen-pm")))
        .unwrap();
    let mut own_report = report(caller, "Bound work");
    own_report.labels = vec!["bug".into()];
    let own = file(&store, caller, &own_report, "own", &[]).issue;
    let config = HarnessManagerConfigV1 {
        project_id: own.project_id,
        manager_session_id: pm,
        current_session_id: Some(pm),
        epic_ids: vec![],
        scope_mode: Default::default(),
        selected_epic_ids: None,
        group_ids: vec![],
        row_version: 1,
        updated_at: Utc::now(),
    };
    let operation = store
        .seed_manager_action_with_context_for_test(
            &config,
            ManagerActionV2::CreateSession {
                required_mcp_connectors: None,
                build_free: false,
                evidence_only: None,
                issue: None,
                parent_id: pm,
                kind: SessionKind::Task,
                query: "bound work".into(),
                sandbox_source: None,
                launch: ManagerLaunchChoiceV2 {
                    provider: SessionProvider::Codex,
                    model: "fixture".into(),
                    effort: None,
                },
            },
            ManagerActionStateV2::Succeeded,
            Some(caller),
            pm,
        )
        .unwrap();
    store.conn.execute(
        "UPDATE harness_manager_v2_operations SET payload_json=json_set(payload_json,'$.issue_binding',json(?2)) WHERE id=?1",
        params![operation.to_string(), serde_json::json!({"issue_id": own.id}).to_string()],
    ).unwrap();
    let new = report(caller, "Separate kaizen root cause");
    let root = file(&store, caller, &new, "root", &[]).issue;
    let in_progress = store
        .update_issue_status(root.id, IssueStatus::InProgress)
        .unwrap();
    assert_eq!(
        file(&store, caller, &new, "bound-evidence", &[]).evidence_added_to,
        Some(root.display_number)
    );
    assert_eq!(store.get_issue(root.id).unwrap().unwrap(), in_progress);
    let request = serde_json::from_value(serde_json::json!({
        "display_number": root.display_number, "handoff": "arbitrary cross-Issue write",
        "idempotency_key": "forbidden-edit", "expected_row_version": 1,
    }))
    .unwrap();
    assert!(
        store
            .agent_append_issue_handoff(caller, &request)
            .unwrap_err()
            .to_string()
            .contains("bound_issue_wrong_issue")
    );
    assert_eq!(
        Store::issue_handoffs_page_tx(&store.conn, root.id, 64)
            .unwrap()
            .1,
        1
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn concurrent_connections_serialize_the_last_budget_slot_and_reopen_receipts() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("kaizen.sqlite");
    let store = Store::open_test_fixture(&path).unwrap();
    crate::store::seed_d04_test_project(&store, &canonical_timestamp(Utc::now())).unwrap();
    let caller = Uuid::new_v4();
    store
        .insert_session(&test_session(caller, PathBuf::from("/tmp/kaizen")))
        .unwrap();
    for n in 0..4 {
        file(
            &store,
            caller,
            &report(caller, &format!("Initial cause {n}")),
            &format!("initial-{n}"),
            &[],
        );
    }
    let other = Store::open(&path).unwrap();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let handles = [store, other]
        .into_iter()
        .enumerate()
        .map(|(n, store)| {
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                let key = format!("racing-{n}");
                let new = report(caller, &key);
                file(&store, caller, &new, &key, &[])
            })
        })
        .collect::<Vec<_>>();
    let results = handles
        .into_iter()
        .map(|h| h.join().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        results
            .iter()
            .filter(|r| r.recorded_in_overflow.is_some())
            .count(),
        1
    );
    assert_eq!(results.iter().filter(|r| !r.deduplicated).count(), 1);
    let reopened = Store::open(&path).unwrap();
    for (n, original) in results.iter().enumerate() {
        let key = format!("racing-{n}");
        let replay = file(&reopened, caller, &report(caller, &key), &key, &[]);
        assert_eq!(replay.issue, original.issue);
        assert_eq!(replay.recorded_in_overflow, original.recorded_in_overflow);
    }
}

// #8215: a decision attachment, under its pre-#8016 key or the current one, is evidence and never authority.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn decision_attachments_are_visible_evidence_that_grant_no_read_and_infer_no_result_8215() {
    let (store, caller) = setup();
    let roots = fill(&store, caller);
    let project = roots[0].project_id;
    let append = |key: String, body: String| {
        store
            .conn
            .execute(
                "INSERT INTO issue_handoffs (issue_id,sequence,project_id,author_session_id,idempotency_key,body,created_at)
                 SELECT ?1,COALESCE(MAX(sequence),0)+1,?2,?3,?4,?5,?6 FROM issue_handoffs WHERE issue_id=?1",
                params![roots[0].id.to_string(), project.to_string(), caller.to_string(), key, body, canonical_timestamp(Utc::now())],
            )
            .unwrap();
    };
    let marker = |cited: i64| {
        format!(
            "PIPELINE HANDOFF — IMPLEMENTATION:\nRESULT deadbeefcafe status=green\nContext #{cited}"
        )
    };
    for prefix in ["decision-attach:v1:", "kaizen-intake:v1:decision-attach:"] {
        append(
            format!("{prefix}{}:1", Uuid::new_v4()),
            marker(roots[1].display_number),
        );
    }
    let (visible, total) = Store::issue_handoffs_page_tx(&store.conn, roots[0].id, 64).unwrap();
    assert_eq!(total, 2);
    assert!(
        visible
            .iter()
            .all(|handoff| handoff.body == marker(roots[1].display_number))
    );
    assert_text_grant(&store, caller, &roots[0], &roots[1], false);
    assert!(!store.latest_turn_reported(caller).unwrap());
    assert!(!store.latest_turn_reported_in_declared_form(caller).unwrap());

    append("ordinary-final".into(), marker(roots[2].display_number));
    assert_text_grant(&store, caller, &roots[0], &roots[2], true);
    assert!(store.latest_turn_reported(caller).unwrap());
    assert!(store.latest_turn_reported_in_declared_form(caller).unwrap());
}
