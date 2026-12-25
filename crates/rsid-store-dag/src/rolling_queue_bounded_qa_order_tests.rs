//! #9139: `qa_green` and a red run's standing order QA receipts by when their landings were published, never by enqueue sequence or by the order the runs finished.

use crate::Store;
use crate::prelude::BoundedQaStore;
use chrono::{DateTime, Duration, Utc};
use rsi_common::rolling_queue::{RollingQueueBinding, RollingQueueEntryState, RollingQueueOutcome};
use rsi_common::types::{NewIssue, Project};
use rsid_store::store::rolling_queue::{BoundedQaLanding, BoundedQaRun, NewQueueEntry};
use uuid::Uuid;

const DETAIL: &str = "gate_timing=selection=bounded selected=400 reached=7613";

fn base() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-14T09:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn minute(offset: i64) -> DateTime<Utc> {
    base() + Duration::minutes(offset)
}

fn sha(tag: char) -> String {
    tag.to_string().repeat(40)
}

fn stamp(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

// #9139: enqueues `count` landings in index order and publishes them in `publish_order` (landing indexes), the k-th at minute k+1; returns the landings in enqueue order.
fn landings(owner: Uuid, count: usize, publish_order: &[usize]) -> (Store, Vec<BoundedQaLanding>) {
    let store = Store::open_in_memory().unwrap();
    let project = Uuid::new_v4();
    store
        .insert_project(&Project {
            id: project,
            name: "qa-order".into(),
            path: None,
            description: None,
            color: Project::DEFAULT_COLOR.into(),
            context_files: None,
            created_at: base(),
            updated_at: base(),
        })
        .unwrap();
    for index in 0..count {
        store
            .enqueue_rolling_queue_source(
                &NewQueueEntry {
                    project_id: Some(project),
                    repo_path: "/tmp/qa-order".into(),
                    source_commit: format!("{:040x}", index + 1),
                    source_session_id: owner,
                    owner_epic_id: None,
                    binding: RollingQueueBinding::Unbound,
                    work_key: None,
                    migration_version: None,
                    hot_files: vec![],
                    test_filters: vec![],
                    fixes_tests: Vec::new(),
                    idempotency_key: format!("source-{index}"),
                },
                base(),
            )
            .unwrap();
    }
    let mut claimed = store
        .claim_rolling_queue_batch(base(), count)
        .unwrap()
        .unwrap()
        .entries;
    assert_eq!(claimed.len(), count);
    claimed.sort_by_key(|entry| entry.sequence);
    for (position, index) in publish_order.iter().enumerate() {
        store
            .settle_rolling_queue_entries(
                &[(
                    claimed[*index].id,
                    RollingQueueEntryState::Published,
                    RollingQueueOutcome {
                        landed_sha: Some(sha('d')),
                        detail: Some(DETAIL.into()),
                        ..Default::default()
                    },
                )],
                minute(i64::try_from(position).unwrap() + 1),
            )
            .unwrap();
    }
    let mut work = store.bounded_qa_landings().unwrap();
    work.sort_by_key(|landing| landing.entry.sequence);
    assert_eq!(work.len(), count);
    (store, work)
}

fn pass(store: &Store, work: &[BoundedQaLanding], tip: &str, job: Uuid, at: DateTime<Utc>) {
    store
        .finish_bounded_qa(work, job, tip, true, &BoundedQaRun::default(), None, at)
        .unwrap();
}

fn red(store: &Store, work: &[BoundedQaLanding], tip: &str, job: Uuid) -> Option<i64> {
    let run = BoundedQaRun {
        exit_code: Some(100),
        failing_tests: vec!["suite::slow".into()],
        ..Default::default()
    };
    let make = |named: &[String]| {
        Some(NewIssue {
            project_id: work[0].project_id?,
            title: format!("QA red: {}", named.join(", ")),
            body: format!("Ran on the hub.\nFailing tests: {}", named.join(", ")),
            priority: Some(1),
            labels: vec!["qa".into(), "bug".into()],
            created_by_session_id: None,
            assignee: None,
            idea_id: None,
            source_event_id: None,
            source_finding_ref: None,
        })
    };
    store
        .finish_bounded_qa_with(
            work,
            job,
            tip,
            false,
            &run,
            Some(&make as &dyn Fn(&[String]) -> Option<NewIssue>),
            minute(500),
        )
        .unwrap()
}

fn red_without_issue(store: &Store, work: &[BoundedQaLanding], tip: &str) -> Option<i64> {
    let run = BoundedQaRun {
        exit_code: Some(100),
        failing_tests: vec!["suite::slow".into()],
        ..Default::default()
    };
    store
        .finish_bounded_qa(work, Uuid::new_v4(), tip, false, &run, None, minute(500))
        .unwrap()
}

fn green_of(store: &Store, caller: Uuid, project: Uuid) -> (String, String, Option<Uuid>) {
    let agent = store
        .rolling_qa_green_for_agent(caller, None)
        .unwrap()
        .unwrap();
    let health = store
        .rolling_qa_green_for_project(project)
        .unwrap()
        .unwrap();
    assert_eq!(
        (&agent.sha, &agent.passed_at, agent.job_id),
        (&health.sha, &health.passed_at, health.job_id),
        "both readers agree"
    );
    (agent.sha, agent.passed_at, agent.job_id)
}

#[test]
fn a_slower_pass_of_an_older_commit_never_moves_qa_green_back_9139() {
    let caller = Uuid::new_v4();
    let (store, work) = landings(caller, 3, &[0, 1, 2]);
    let project = work[0].project_id.unwrap();
    let (older_job, newer_job, newest_job) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    pass(&store, &work[1..2], &sha('2'), newer_job, minute(100));
    pass(&store, &work[..1], &sha('1'), older_job, minute(105));
    assert_eq!(
        green_of(&store, caller, project),
        (sha('2'), stamp(minute(100)), Some(newer_job)),
        "the ancestor's later pass keeps the newer commit, its own passed_at and job"
    );
    pass(&store, &work[2..], &sha('3'), newest_job, minute(110));
    assert_eq!(
        green_of(&store, caller, project),
        (sha('3'), stamp(minute(110)), Some(newest_job)),
        "a pass on a descendant still advances the green"
    );
}

#[test]
fn qa_green_follows_publication_order_when_it_differs_from_enqueue_order_9139() {
    let caller = Uuid::new_v4();
    // #9139: landing 1 (higher sequence) publishes first, landing 0 (lower sequence) second.
    let (store, work) = landings(caller, 2, &[1, 0]);
    let project = work[0].project_id.unwrap();
    let (first_job, second_job) = (Uuid::new_v4(), Uuid::new_v4());
    pass(&store, &work[1..], &sha('1'), first_job, minute(100));
    assert_eq!(green_of(&store, caller, project).2, Some(first_job));
    pass(&store, &work[..1], &sha('2'), second_job, minute(110));
    assert_eq!(
        green_of(&store, caller, project),
        (sha('2'), stamp(minute(110)), Some(second_job)),
        "the commit published second is the more advanced one"
    );
}

#[test]
fn a_slow_run_covering_many_landings_cannot_push_the_newer_green_out_of_the_window_9139() {
    let caller = Uuid::new_v4();
    let count = 70;
    let order: Vec<usize> = (0..count).collect();
    let (store, work) = landings(caller, count, &order);
    let project = work[0].project_id.unwrap();
    let (newer_job, slow_job) = (Uuid::new_v4(), Uuid::new_v4());
    pass(
        &store,
        &work[count - 1..],
        &sha('2'),
        newer_job,
        minute(300),
    );
    pass(&store, &work[..count - 1], &sha('1'), slow_job, minute(310));
    assert_eq!(
        green_of(&store, caller, project),
        (sha('2'), stamp(minute(300)), Some(newer_job))
    );
}

#[test]
fn a_cloud_green_orders_by_everything_it_contains_not_by_its_anchor_9139() {
    let caller = Uuid::new_v4();
    let (store, work) = landings(caller, 3, &[0, 1, 2]);
    let project = work[0].project_id.unwrap();
    let (cloud_job, hub_job) = (Uuid::new_v4(), Uuid::new_v4());
    let through = stamp(minute(3));
    assert!(
        store
            .record_cloud_qa_green_through(
                &work[0],
                cloud_job,
                &sha('c'),
                "cloud.log",
                minute(200),
                Some(&through),
            )
            .unwrap()
    );
    pass(&store, &work[..2], &sha('1'), hub_job, minute(210));
    assert_eq!(
        green_of(&store, caller, project),
        (sha('c'), stamp(minute(200)), Some(cloud_job)),
        "the cloud sweep contains the landing published last"
    );
}

#[test]
fn a_red_run_of_a_commit_a_later_pass_contains_files_nothing_and_raises_no_condition_9139() {
    let (store, work) = landings(Uuid::new_v4(), 3, &[0, 1, 2]);
    let project = work[0].project_id;
    let pass_job = Uuid::new_v4();
    pass(&store, &work[1..2], &sha('f'), pass_job, minute(100));
    let red_job = Uuid::new_v4();
    assert_eq!(red(&store, &work[..1], &sha('e'), red_job), None);
    assert_eq!(store.untracked_red_bounded_qa(project).unwrap(), None);
    let recorded: Option<String> = store
        .conn
        .query_row(
            "SELECT json_extract(detail_json,'$.superseded_by.job_id')
             FROM rolling_queue_events
             WHERE kind='bounded_qa_finished' AND json_extract(detail_json,'$.job_id')=?1",
            [red_job.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(recorded, Some(pass_job.to_string()));
    assert!(
        red(&store, &work[2..], &sha('d'), Uuid::new_v4()).is_some(),
        "a red newer than every pass still files"
    );
}

#[test]
fn a_red_run_published_after_a_higher_sequence_pass_is_still_red_9139() {
    // #9139: landing 1 (higher sequence) publishes and passes first; landing 0 publishes later and is red.
    let (store, work) = landings(Uuid::new_v4(), 2, &[1, 0]);
    let project = work[0].project_id;
    pass(&store, &work[1..], &sha('1'), Uuid::new_v4(), minute(100));
    let filed = red(&store, &work[..1], &sha('2'), Uuid::new_v4());
    assert!(
        filed.is_some(),
        "a pass of an earlier publication proves nothing"
    );
    assert_eq!(
        store.untracked_red_bounded_qa(project).unwrap(),
        None,
        "the filed Issue tracks the red while it is open"
    );
    let issues = store
        .list_issues(&rsi_common::types::IssueFilter {
            project_id: project,
            ..Default::default()
        })
        .unwrap();
    store
        .update_issue_status(issues[0].id, rsi_common::types::IssueStatus::Closed)
        .unwrap();
    assert_eq!(
        store.untracked_red_bounded_qa(project).unwrap(),
        None,
        "#9191: the receipt's own Issue tracks the red once closed"
    );
}

#[test]
fn a_pass_of_an_earlier_publication_does_not_prove_a_red_with_no_issue_9139() {
    let (store, work) = landings(Uuid::new_v4(), 2, &[1, 0]);
    let project = work[0].project_id;
    pass(&store, &work[1..], &sha('1'), Uuid::new_v4(), minute(100));
    assert_eq!(red_without_issue(&store, &work[..1], &sha('2')), None);
    assert!(
        store.untracked_red_bounded_qa(project).unwrap().is_some(),
        "the earlier publication's pass does not prove it and no Issue tracks it"
    );
}

#[test]
fn a_per_sha_cloud_pass_of_the_same_commit_proves_a_red_run_9139() {
    let (store, work) = landings(Uuid::new_v4(), 2, &[0, 1]);
    let project = work[0].project_id;
    store
        .conn
        .execute(
            "INSERT INTO rolling_queue_events(batch_id,kind,entry_id,detail_json,at)
             VALUES (?1,'qa_sha_passed',?2,?3,?4)",
            rusqlite::params![
                work[1].batch_id.to_string(),
                work[1].entry.id.to_string(),
                serde_json::json!({"job_id": Uuid::new_v4(), "sha": sha('9'), "passed": true})
                    .to_string(),
                stamp(minute(100)),
            ],
        )
        .unwrap();
    assert_eq!(red(&store, &work[..1], &sha('9'), Uuid::new_v4()), None);
    assert_eq!(store.untracked_red_bounded_qa(project).unwrap(), None);
}

#[test]
fn a_red_run_nothing_proves_still_raises_the_condition_9139() {
    let (store, work) = landings(Uuid::new_v4(), 2, &[0, 1]);
    let project = work[0].project_id;
    assert_eq!(red_without_issue(&store, &work[..1], &sha('2')), None);
    assert!(
        store.untracked_red_bounded_qa(project).unwrap().is_some(),
        "no Issue explains it and no pass proves it"
    );
}
