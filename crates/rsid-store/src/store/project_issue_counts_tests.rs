use crate::store::Store;
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rsi_common::global_manager::{GlobalIssueCountsV1, ReviewCountsV1};
use rsi_common::types::{IssueStatus, NewIssue, Project};
use rusqlite::params;
use uuid::Uuid;

fn project(store: &Store, name: &str) -> Uuid {
    let id = Uuid::new_v4();
    let now = Utc::now();
    store
        .insert_project(&Project {
            id,
            name: name.into(),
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

fn issue(store: &Store, project: Uuid, status: IssueStatus, labels: &[&str]) {
    let issue = store
        .create_issue(&NewIssue {
            project_id: project,
            title: format!("issue {}", labels.join(" ")),
            body: String::new(),
            priority: Some(2),
            labels: labels.iter().map(|label| (*label).to_string()).collect(),
            created_by_session_id: None,
            assignee: None,
            idea_id: None,
            source_event_id: None,
            source_finding_ref: None,
        })
        .unwrap();
    if status != IssueStatus::Open {
        store.update_issue_status(issue.id, status).unwrap();
    }
}

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

// #8349: the row shapes of V121 without the session and custody graph behind their foreign keys.
fn assignment(store: &Store, project: Uuid, state: &str, at: DateTime<Utc>) -> [String; 4] {
    let [id, reviewer, invocation, custody] = std::array::from_fn(|_| Uuid::new_v4().to_string());
    let reviewed = state == "active";
    store.conn.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
    store
        .conn
        .execute(
            "INSERT INTO manager_review_assignments(
                assignment_id,project_id,epic_id,manager_session_id,scope_version,work_key,
                spec_revision,author_session_id,source_sha,state,row_version,request_json,
                request_fingerprint,created_at,updated_at,reviewer_session_id,
                reviewer_invocation_id,reviewer_custody_id,reviewer_custody_generation,
                action_operation_id)
             VALUES(?1,?2,?3,?3,1,?1,1,?3,?4,?5,1,'{}',?6,?7,?7,?8,?9,?10,?11,?12)",
            params![
                id,
                project.to_string(),
                Uuid::new_v4().to_string(),
                "a".repeat(40),
                state,
                format!("sha256:{}", "0".repeat(64)),
                stamp(at),
                reviewed.then_some(&reviewer),
                reviewed.then_some(&invocation),
                reviewed.then_some(&custody),
                reviewed.then_some(1),
                reviewed.then(|| Uuid::new_v4().to_string()),
            ],
        )
        .unwrap();
    store.conn.execute_batch("PRAGMA foreign_keys=ON").unwrap();
    [id, reviewer, invocation, custody]
}

fn receipt(store: &Store, project: Uuid, verdict: &str, blocking: bool, at: DateTime<Utc>) {
    let assigned = at - Duration::minutes(5);
    receipt_for(store, project, verdict, blocking, assigned, at);
}

fn receipt_for(
    store: &Store,
    project: Uuid,
    verdict: &str,
    blocking: bool,
    assigned: DateTime<Utc>,
    at: DateTime<Utc>,
) {
    let [id, reviewer, invocation, custody] = assignment(store, project, "active", assigned);
    let receipt = Uuid::new_v4().to_string();
    store.conn.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
    store
        .conn
        .execute(
            "INSERT INTO manager_review_receipts(
                receipt_id,assignment_id,source_sha,reviewer_session_id,reviewer_invocation_id,
                reviewer_custody_id,reviewer_custody_generation,verdict,idempotency_key,
                request_fingerprint,created_at)
             VALUES(?1,?2,?3,?4,?5,?6,1,?7,?1,?8,?9)",
            params![
                receipt,
                id,
                "a".repeat(40),
                reviewer,
                invocation,
                custody,
                verdict,
                format!("sha256:{}", "0".repeat(64)),
                stamp(at)
            ],
        )
        .unwrap();
    store
        .conn
        .execute(
            "INSERT INTO manager_review_findings(
                receipt_id,finding_key,severity,summary,location,blocking)
             VALUES(?1,'one','warning','a finding',NULL,?2)",
            params![receipt, blocking],
        )
        .unwrap();
    store
        .conn
        .execute(
            "UPDATE manager_review_assignments
             SET state='submitted',row_version=2,updated_at=?2,terminal_at=?2
             WHERE assignment_id=?1",
            params![id, stamp(at)],
        )
        .unwrap();
    store.conn.execute_batch("PRAGMA foreign_keys=ON").unwrap();
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn review_issues_leave_the_work_counts_and_are_counted_as_reviews() {
    let store = Store::open_in_memory().unwrap();
    let home = project(&store, "home");
    issue(&store, home, IssueStatus::Open, &[]);
    issue(&store, home, IssueStatus::Open, &["review:required"]);
    issue(&store, home, IssueStatus::InProgress, &["review-finding"]);
    issue(
        &store,
        home,
        IssueStatus::Open,
        &["review", "operator-request"],
    );
    issue(
        &store,
        home,
        IssueStatus::Open,
        &["review", "review:pre-merge"],
    );
    issue(&store, home, IssueStatus::InProgress, &["review"]);
    issue(&store, home, IssueStatus::Closed, &["review"]);

    let (issues, reviews) = store
        .project_issue_and_review_counts(home, Utc::now())
        .unwrap();
    assert_eq!(
        issues,
        GlobalIssueCountsV1 {
            open: 3,
            in_progress: 1,
            open_operator_requests: 1,
        }
    );
    assert_eq!(
        reviews,
        ReviewCountsV1 {
            open_review_issues: 2,
            ..Default::default()
        }
    );
    let handoff = store.handoff_project_state(home).unwrap();
    assert_eq!((handoff.issues_open, handoff.issues_in_progress), (3, 1));
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn typed_assignments_give_in_flight_and_todays_verdicts_per_project() {
    let store = Store::open_in_memory().unwrap();
    let home = project(&store, "home");
    let other = project(&store, "other");
    let now: DateTime<Utc> = "2026-12-07T12:00:00Z".parse().unwrap();
    let today = now - Duration::hours(1);
    let yesterday = now - Duration::hours(13);

    assignment(&store, home, "reserved", today);
    assignment(&store, home, "active", yesterday);
    receipt(&store, home, "accepted", false, today);
    receipt(&store, home, "accepted", true, today);
    receipt(&store, home, "changes_requested", true, today);
    receipt(&store, home, "blocked", false, today);
    receipt(&store, home, "accepted", false, yesterday);
    receipt(&store, other, "accepted", false, today);

    let (issues, reviews) = store.project_issue_and_review_counts(home, now).unwrap();
    assert_eq!(issues, GlobalIssueCountsV1::default());
    assert_eq!(
        reviews,
        ReviewCountsV1 {
            in_flight: 2,
            accepted_today: 1,
            changes_requested_today: 2,
            open_review_issues: 0,
        }
    );
    assert_eq!(
        store
            .project_review_verdicts(home, now - Duration::days(7), now)
            .unwrap(),
        (2, 2)
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn verdicts_cover_assignments_created_at_most_seven_days_before_the_window() {
    let store = Store::open_in_memory().unwrap();
    let home = project(&store, "home");
    let from: DateTime<Utc> = "2026-12-07T00:00:00Z".parse().unwrap();
    let to = from + Duration::days(1);
    let answered = from + Duration::hours(1);
    let oldest_covered = from - Duration::days(7);

    receipt_for(&store, home, "accepted", false, oldest_covered, answered);
    receipt_for(
        &store,
        home,
        "changes_requested",
        true,
        oldest_covered - Duration::seconds(1),
        answered,
    );

    assert_eq!(
        store.project_review_verdicts(home, from, to).unwrap(),
        (1, 0)
    );
}
