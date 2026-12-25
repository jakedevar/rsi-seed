//! #8838: the bounded full-library QA reads and writes; the types stay in `rsid-store`.

use crate::Store;
use crate::error::{DaemonError, Result};
use crate::rolling_queue_sql::{ENTRY_COLUMNS, NEWEST_QA_RECEIPT_IN_SQL, PUBLISHED_ENTRIES_SQL};
use chrono::{DateTime, Utc};
use rsi_common::failure_signature::{
    Matcher, SCHEMA_VERSION, SignatureClass, SignatureRecord, digest, parse_issue_blocks,
};
use rsi_common::types::NewIssue;
use rsid_store::bus::BoardCommit;
use rsid_store::store::rolling_queue::{
    BoundedQaIntent, BoundedQaLanding, BoundedQaPlacement, BoundedQaRun, BoundedQaTerminal,
    CLOUD_SWEEP_SUBMITTED, map_entry, parse_uuid, record_event, stamp,
};
use rsid_store::store::{IssueWriteActor, QaIssueNotice, issue_write_before_commit};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use uuid::Uuid;

// #9167: the deferral code of a run without a verdict, repeated once on another host.
const NO_VERDICT_RETRY: &str = "no_verdict_retry";

// #9167: `hub`, `cloud` or `satellite:<peer>` from a receipt's placement fields.
fn host_key(detail: &serde_json::Value) -> Option<String> {
    match detail.get("ran_on")?.as_str()? {
        "satellite" => Some(format!("satellite:{}", detail.get("peer_id")?.as_str()?)),
        other => Some(other.to_owned()),
    }
}

/// Most failing test names one finished receipt stores (the Issue body names
/// them all).
const RECEIPT_MAX_FAILING_TESTS: usize = 50;

/// `base` (a JSON object) with the placement's `ran_on` fields merged in.
fn with_placement(
    mut base: serde_json::Value,
    placement: Option<&BoundedQaPlacement>,
) -> Result<serde_json::Value> {
    let Some(placement) = placement else {
        return Ok(base);
    };
    let serde_json::Value::Object(fields) = serde_json::to_value(placement)? else {
        return Ok(base);
    };
    if let Some(object) = base.as_object_mut() {
        object.extend(fields);
    }
    Ok(base)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::rolling_queue::{RollingQueueEntryState, RollingQueueOutcome};
    use rsi_common::types::Project;
    use rsid_store::store::rolling_queue::{BOUNDED_QA_NEVER_COVERABLE, NewQueueEntry};

    fn fixture() -> (Store, Vec<BoundedQaLanding>) {
        fixture_with(&[
            "gate_timing=selection=bounded selected=400 reached=7613",
            "gate_timing=selection=bounded selected=400 reached=7613",
            "gate_timing=selection=closure selected=1 reached=1",
        ])
    }

    /// One published landing per gate detail, in one batch.
    fn fixture_with(details: &[&str]) -> (Store, Vec<BoundedQaLanding>) {
        fixture_owned(details, None)
    }

    /// `fixture_with`, every entry enqueued by `owner` when given (else each
    /// by its own random session).
    fn fixture_owned(details: &[&str], owner: Option<Uuid>) -> (Store, Vec<BoundedQaLanding>) {
        let store = Store::open_in_memory().unwrap();
        let project = Uuid::new_v4();
        let now = Utc::now();
        store
            .insert_project(&Project {
                id: project,
                name: "bounded-qa-fixture".into(),
                path: None,
                description: None,
                color: Project::DEFAULT_COLOR.into(),
                context_files: None,
                created_at: now,
                updated_at: now,
            })
            .unwrap();
        let work = published_landings(&store, project, details, owner);
        (store, work)
    }

    /// One published landing per gate detail of `project`, in one batch.
    fn published_landings(
        store: &Store,
        project: Uuid,
        details: &[&str],
        owner: Option<Uuid>,
    ) -> Vec<BoundedQaLanding> {
        published_landings_with_owners(store, project, details, &vec![owner; details.len()])
    }

    fn published_landings_with_owners(
        store: &Store,
        project: Uuid,
        details: &[&str],
        owners: &[Option<Uuid>],
    ) -> Vec<BoundedQaLanding> {
        let now = Utc::now();
        for (index, source) in ['a', 'b', 'c'].into_iter().take(details.len()).enumerate() {
            store
                .enqueue_rolling_queue_source(
                    &NewQueueEntry {
                        project_id: Some(project),
                        repo_path: "/tmp/qa-repo".into(),
                        source_commit: source.to_string().repeat(40),
                        source_session_id: owners[index].unwrap_or_else(Uuid::new_v4),
                        owner_epic_id: None,
                        binding: rsi_common::rolling_queue::RollingQueueBinding::Unbound,
                        work_key: None,
                        migration_version: None,
                        hot_files: vec![],
                        test_filters: vec![],
                        fixes_tests: Vec::new(),
                        idempotency_key: format!("source-{index}"),
                    },
                    now,
                )
                .unwrap();
        }
        let batch = store
            .claim_rolling_queue_batch(now, details.len())
            .unwrap()
            .unwrap();
        let outcomes: Vec<_> = batch
            .entries
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                (
                    entry.id,
                    RollingQueueEntryState::Published,
                    RollingQueueOutcome {
                        landed_sha: Some("d".repeat(40)),
                        detail: Some(details[index].into()),
                        ..Default::default()
                    },
                )
            })
            .collect();
        store.settle_rolling_queue_entries(&outcomes, now).unwrap();
        store.bounded_qa_landings().unwrap()
    }

    /// #4053: the bounded-QA tick read touches `rolling_queue_events` in one
    /// pass, never once per published entry. The pass is one `SCAN` of the
    /// table or, with the `(entry_id, kind, id)` index of #4056, one covering
    /// index `SEARCH`. A correlated per-entry subquery would be one search (or,
    /// without the index, one full scan: 2.9 s of a held store lock every 5 s on
    /// the hub) per entry and kind, so it is refused. Any other access to the
    /// events table must be a rowid seek.
    #[test]
    fn bounded_qa_landings_scans_the_events_once_4053() {
        let (store, work) = fixture();
        assert_eq!(work.len(), 2, "the fixture's two bounded landings are read");
        let plan = store
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {}", bounded_qa_landings_sql()))
            .unwrap()
            .query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        let events: Vec<&String> = plan
            .iter()
            .filter(|detail| detail.contains("rolling_queue_events"))
            .collect();
        let is_scan = |detail: &&String| detail.starts_with("SCAN rolling_queue_events");
        // With the index, SQLite groups the events by walking it: a second
        // such line (or a plain SEARCH) would be a per-entry subquery.
        let is_covering_search = |detail: &&String| {
            detail.starts_with("SEARCH rolling_queue_events USING COVERING INDEX")
                && detail.contains("rolling_queue_events_by_entry")
        };
        let passes = events
            .iter()
            .filter(|d| is_scan(d) || is_covering_search(d))
            .count();
        assert_eq!(
            passes, 1,
            "exactly one SCAN or covering-index SEARCH over the events: {plan:?}"
        );
        assert!(
            events.iter().all(|detail| {
                is_scan(&detail)
                    || is_covering_search(&detail)
                    || detail.contains("USING INTEGER PRIMARY KEY")
            }),
            "every other events access is a rowid seek: {plan:?}"
        );
    }

    /// #2743: a red full-library run files its `qa` Issue and the current
    /// manager seat hears of it at once (Issue, failing tests, rolling SHA);
    /// a replayed settle adds no second notice. The project's rolling health
    /// then lists the open Issue and the green SHA with its age, and closing
    /// the Issue clears it.
    #[test]
    fn a_red_run_notifies_the_manager_and_shows_in_the_rolling_health() {
        use rsi_common::harness_manager_v2::{ManagerCapabilityV2, ManagerPolicyV2};
        use rsid_store::store::manager_coordinator::tests::fixture as manager_fixture;
        let store = Store::open_in_memory().unwrap();
        let (config, _lead) = manager_fixture(
            &store,
            ManagerPolicyV2 {
                capabilities: vec![ManagerCapabilityV2::WorkPlan],
                ..Default::default()
            },
        );
        let project = config.project_id;
        let work = published_landings(
            &store,
            project,
            &["gate_timing=selection=bounded selected=400 reached=7613"; 2],
            None,
        );
        let now = Utc::now();
        let (red_sha, green_sha) = ("e".repeat(40), "f".repeat(40));
        let health = store.rolling_health_for_project(project, now).unwrap();
        assert!(!health.is_red() && health.qa_green.is_none());

        let run = BoundedQaRun {
            exit_code: Some(100),
            failing_tests: vec!["store::tests::red".into(), "store::tests::red_too".into()],
            ..Default::default()
        };
        let red_job = Uuid::new_v4();
        let number = store
            .finish_bounded_qa(
                &work[..1],
                red_job,
                &red_sha,
                false,
                &run,
                Some(&issue(&work)),
                now,
            )
            .unwrap()
            .unwrap();
        // The same settle again is the restart replay: still one notice.
        let replayed = store
            .finish_bounded_qa(
                &work[..1],
                red_job,
                &red_sha,
                false,
                &run,
                Some(&issue(&work)),
                now,
            )
            .unwrap();
        assert_eq!(replayed, Some(number));
        let manager = config.current_session_id.unwrap();
        let (notices, _) = store
            .retrieve_manager_notices(&config, manager, true, 32, None)
            .unwrap();
        let subject = format!("qa_issue:{number}");
        let found: Vec<_> = notices.iter().filter(|n| n.subject_id == subject).collect();
        assert_eq!(found.len(), 1, "{notices:?}");
        let state = &found[0].state;
        assert_eq!(state["issue_number"], number);
        assert_eq!(state["rolling_sha"], red_sha);
        assert_eq!(state["outcome"], "test_red");
        assert_eq!(state["failing_tests"][0], "store::tests::red");
        assert_eq!(state["failing_tests_total"], 2);

        // A green run on a newer snapshot: qa_green moves, the red stays open.
        store
            .finish_bounded_qa(
                &work[1..2],
                Uuid::new_v4(),
                &green_sha,
                true,
                &BoundedQaRun::default(),
                None,
                now,
            )
            .unwrap();
        let later = now + chrono::Duration::hours(30);
        let health = store.rolling_health_for_project(project, later).unwrap();
        assert!(health.is_red());
        assert_eq!(
            health
                .open_qa_issues
                .iter()
                .map(|i| i.number)
                .collect::<Vec<_>>(),
            vec![number]
        );
        assert_eq!(health.qa_green.as_ref().unwrap().sha, green_sha);
        assert_eq!(health.qa_green_age_secs, Some(30 * 3600));
        let block = health.render_block();
        assert!(
            block.contains(&green_sha) && block.contains("30h00m"),
            "{block}"
        );
        assert!(block.contains(&format!("#{number}")), "{block}");
    }

    /// #2770/#2771: an overdue coverage-gap Issue reaches the live manager seat
    /// as a typed `qa_issue` notice (once, replay-safe), and the notice commits
    /// or rolls back with the Issue and its receipt, for the overdue report and
    /// for a red run alike: a failure before the commit loses neither.
    #[test]
    fn an_overdue_gap_notifies_the_manager_and_the_notice_commits_with_its_issue() {
        use rsi_common::harness_manager_v2::{ManagerCapabilityV2, ManagerPolicyV2};
        use rsid_store::store::manager_coordinator::tests::fixture as manager_fixture;
        use rsid_store::store::{IssueWriteFault, fail_next_issue_write};
        let store = Store::open_in_memory().unwrap();
        let (config, _lead) = manager_fixture(
            &store,
            ManagerPolicyV2 {
                capabilities: vec![ManagerCapabilityV2::WorkPlan],
                ..Default::default()
            },
        );
        let project = config.project_id;
        let manager = config.current_session_id.unwrap();
        let work = published_landings(
            &store,
            project,
            &["gate_timing=selection=bounded selected=400 reached=7613"; 2],
            None,
        );
        // Read the recorded notices directly: `retrieve_manager_notices` hands
        // each notice over once.
        let notices = |subject_prefix: &str| -> Vec<serde_json::Value> {
            let mut statement = store
                .conn
                .prepare(
                    "SELECT state_json FROM harness_manager_notices
                     WHERE project_id=?1 AND manager_session_id=?2 AND subject_id LIKE ?3
                     ORDER BY sequence",
                )
                .unwrap();
            statement
                .query_map(
                    rusqlite::params![
                        project.to_string(),
                        manager.to_string(),
                        format!("{subject_prefix}%")
                    ],
                    |row| row.get::<_, String>(0),
                )
                .unwrap()
                .map(|state| serde_json::from_str(&state.unwrap()).unwrap())
                .collect()
        };
        let issue_count = || -> i64 {
            store
                .conn
                .query_row("SELECT count(*) FROM issues", [], |r| r.get(0))
                .unwrap()
        };

        // A failure before the commit rolls the Issue, the receipt and the
        // notice back together; the retry then records all three.
        fail_next_issue_write(IssueWriteFault::BeforeCommit);
        assert!(
            store
                .report_bounded_qa_overdue(&work[0], &issue(&work), Utc::now())
                .is_err()
        );
        assert_eq!(issue_count(), 0);
        assert!(notices("qa_issue:").is_empty());
        for _ in 0..2 {
            store
                .report_bounded_qa_overdue(&work[0], &issue(&work), Utc::now())
                .unwrap();
        }
        assert_eq!(issue_count(), 1);
        let found = notices("qa_issue:");
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0]["record_kind"], "qa_issue");
        assert_eq!(found[0]["outcome"], "coverage_incomplete");
        assert_eq!(found[0]["rolling_sha"], work[0].entry.source_commit);
        assert_eq!(found[0]["title"], "QA red for landing");

        // A red run: a failure before the commit loses neither the Issue nor
        // its notice; the retry files both.
        let run = BoundedQaRun {
            exit_code: Some(100),
            failing_tests: vec!["store::tests::red".into()],
            ..Default::default()
        };
        let (job, sha) = (Uuid::new_v4(), "e".repeat(40));
        let red = NewIssue {
            title: "Full library QA test red".into(),
            ..issue(&work[1..])
        };
        fail_next_issue_write(IssueWriteFault::BeforeCommit);
        assert!(
            store
                .finish_bounded_qa(&work[1..2], job, &sha, false, &run, Some(&red), Utc::now())
                .is_err()
        );
        assert_eq!(issue_count(), 1);
        assert_eq!(notices("qa_issue:").len(), 1);
        let number = store
            .finish_bounded_qa(&work[1..2], job, &sha, false, &run, Some(&red), Utc::now())
            .unwrap()
            .unwrap();
        let red_notice = notices(&format!("qa_issue:{number}"));
        assert_eq!(red_notice.len(), 1, "{red_notice:?}");
        assert_eq!(red_notice[0]["outcome"], "test_red");
        assert_eq!(notices("qa_issue:").len(), 2);
    }

    fn hub() -> BoundedQaPlacement {
        BoundedQaPlacement::Hub {
            reason: "no_satellite_peer".into(),
        }
    }

    /// #2120: a satellite placement is read back from the request receipt
    /// (so a restart polls the satellite, not a local job), and the finished
    /// receipt records where it ran, the exit code, the failing tests, the
    /// log and every covered landing.
    #[test]
    fn a_satellite_run_is_bound_and_settled_with_its_receipt() {
        let (store, work) = fixture();
        let run = Uuid::new_v4();
        let peer = Uuid::new_v4();
        let remote = Uuid::new_v4();
        let placement = BoundedQaPlacement::Satellite {
            peer_id: peer,
            peer_label: "laptop".into(),
            remote_job_id: Some(remote),
        };
        let now = Utc::now();
        store
            .request_bounded_qa(&work, run, &"d".repeat(40), &placement, now)
            .unwrap();
        let pending = store.bounded_qa_landings().unwrap();
        assert!(pending.iter().all(|w| w.job_id == Some(run)
            && w.placement.as_ref() == Some(&placement)
            && w.requested_at == Some(now)));
        let outcome = BoundedQaRun {
            placement: Some(placement),
            exit_code: Some(100),
            failing_tests: vec!["store::tests::red".into()],
            log_path: Some("/laptop/jobs/x.log".into()),
            ..Default::default()
        };
        store
            .finish_bounded_qa(
                &pending,
                run,
                &"d".repeat(40),
                false,
                &outcome,
                Some(&issue(&work)),
                now,
            )
            .unwrap();
        assert!(store.bounded_qa_landings().unwrap().is_empty());
        let receipt: String = store
            .conn
            .query_row(
                "SELECT detail_json FROM rolling_queue_events
                 WHERE kind='bounded_qa_finished' ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let receipt: serde_json::Value = serde_json::from_str(&receipt).unwrap();
        assert_eq!(receipt["ran_on"], "satellite");
        assert_eq!(receipt["peer_id"], peer.to_string());
        assert_eq!(receipt["remote_job_id"], remote.to_string());
        assert_eq!(receipt["exit_code"], 100);
        assert_eq!(receipt["failing_tests"][0], "store::tests::red");
        assert_eq!(receipt["log_path"], "/laptop/jobs/x.log");
        for landing in &work {
            assert!(
                receipt["landings"]
                    .as_array()
                    .unwrap()
                    .contains(&serde_json::json!(landing.entry.id.to_string()))
            );
        }
    }

    /// #2120: the hub fallback records `ran_on: hub` and why.
    /// #180: an uncertain dispatch binds the peer and run with the satellite
    /// job still unknown, and reads back that way after a restart.
    #[test]
    fn an_unconfirmed_satellite_dispatch_keeps_its_peer_and_run() {
        let (store, work) = fixture();
        let run = Uuid::new_v4();
        let placement = BoundedQaPlacement::Satellite {
            peer_id: Uuid::new_v4(),
            peer_label: "laptop".into(),
            remote_job_id: None,
        };
        store
            .request_bounded_qa(&work, run, &"d".repeat(40), &placement, Utc::now())
            .unwrap();
        let pending = store.bounded_qa_landings().unwrap();
        assert_eq!(pending.len(), work.len());
        assert!(
            pending
                .iter()
                .all(|w| w.job_id == Some(run) && w.placement.as_ref() == Some(&placement))
        );
    }

    /// #2155: the peer, run id and commit of a satellite start are recorded
    /// before it is sent, so a hub that stops after the satellite accepted it
    /// finds the intent again. A refusal that proves a non-effect withdraws it
    /// (the next peer's intent then holds); the binding supersedes it, and a
    /// bound landing is never dispatched again.
    #[test]
    fn a_recorded_dispatch_intent_holds_until_it_is_withdrawn_or_bound() {
        let (store, work) = fixture();
        assert!(work.iter().all(|w| w.intent.is_none()));
        let (run, peer, other) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let sha = "d".repeat(40);
        let now = Utc::now();
        store
            .begin_bounded_qa_dispatch(&work, run, &sha, peer, "laptop", now)
            .unwrap();
        let expected = |peer_id: Uuid, label: &str| BoundedQaIntent {
            run_id: run,
            sha: sha.clone(),
            peer_id,
            peer_label: label.into(),
        };
        let held = store.bounded_qa_landings().unwrap();
        assert_eq!(held.len(), work.len());
        assert!(
            held.iter()
                .all(|w| w.job_id.is_none() && w.intent == Some(expected(peer, "laptop")))
        );
        store
            .withdraw_bounded_qa_dispatch(&work, run, peer, now)
            .unwrap();
        assert!(
            store
                .bounded_qa_landings()
                .unwrap()
                .iter()
                .all(|w| w.intent.is_none() && w.job_id.is_none())
        );
        store
            .begin_bounded_qa_dispatch(&work, run, &sha, other, "desktop", now)
            .unwrap();
        assert!(
            store
                .bounded_qa_landings()
                .unwrap()
                .iter()
                .all(|w| w.intent == Some(expected(other, "desktop")))
        );
        let placement = BoundedQaPlacement::Satellite {
            peer_id: other,
            peer_label: "desktop".into(),
            remote_job_id: None,
        };
        store
            .request_bounded_qa(&work, run, &sha, &placement, now)
            .unwrap();
        let bound = store.bounded_qa_landings().unwrap();
        assert!(
            bound
                .iter()
                .all(|w| w.job_id == Some(run) && w.intent.is_none())
        );
        assert!(
            store
                .begin_bounded_qa_dispatch(&work, Uuid::new_v4(), &sha, peer, "laptop", now)
                .is_err(),
            "a bound landing is never dispatched again"
        );
    }

    #[test]
    fn a_hub_run_records_its_fallback_reason() {
        let (store, work) = fixture();
        store
            .request_bounded_qa(&work, Uuid::new_v4(), &"d".repeat(40), &hub(), Utc::now())
            .unwrap();
        let pending = store.bounded_qa_landings().unwrap();
        assert_eq!(pending[0].placement, Some(hub()));
        let receipt: String = store
            .conn
            .query_row(
                "SELECT detail_json FROM rolling_queue_events
                 WHERE kind='bounded_qa_requested' ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let receipt: serde_json::Value = serde_json::from_str(&receipt).unwrap();
        assert_eq!(receipt["ran_on"], "hub");
        assert_eq!(receipt["reason"], "no_satellite_peer");
    }

    fn issue(work: &[BoundedQaLanding]) -> NewIssue {
        NewIssue {
            project_id: work[0].project_id.unwrap(),
            title: "QA red for landing".into(),
            body: format!("landing {}: test::red", work[0].entry.source_commit),
            priority: Some(1),
            labels: vec!["qa".into()],
            created_by_session_id: None,
            assignee: None,
            idea_id: None,
            source_event_id: None,
            source_finding_ref: None,
        }
    }

    /// The Issue a red run files for `tests`, in the qa format the filer writes.
    fn issue_naming(work: &[BoundedQaLanding], tests: &[String]) -> Option<NewIssue> {
        Some(NewIssue {
            project_id: work[0].project_id?,
            title: format!("QA red: {}", tests.join(", ")),
            body: format!(
                "Ran on the hub.\nFailing tests: {}\nRefusal: none",
                tests.join(", ")
            ),
            priority: Some(1),
            labels: vec!["qa".into(), "bug".into()],
            created_by_session_id: None,
            assignee: None,
            idea_id: None,
            source_event_id: None,
            source_finding_ref: None,
        })
    }

    /// One red settle of `tests` as job `job` on the landing `work[at]`.
    fn red_run(
        store: &Store,
        work: &[BoundedQaLanding],
        at: usize,
        job: Uuid,
        tests: &[&str],
    ) -> Option<i64> {
        let run = BoundedQaRun {
            exit_code: Some(100),
            failing_tests: tests.iter().map(|t| (*t).to_string()).collect(),
            ..Default::default()
        };
        let make = |named: &[String]| issue_naming(work, named);
        store
            .finish_bounded_qa_with(
                &work[at..=at],
                job,
                &"e".repeat(40),
                false,
                &run,
                Some(&make as &dyn Fn(&[String]) -> Option<NewIssue>),
                Utc::now(),
            )
            .unwrap()
    }

    /// #9191: a red settle of `tests` whose receipt names no Issue.
    fn red_run_unfiled(store: &Store, work: &[BoundedQaLanding], at: usize, tests: &[&str]) {
        let run = BoundedQaRun {
            exit_code: Some(100),
            failing_tests: tests.iter().map(|t| (*t).to_string()).collect(),
            ..Default::default()
        };
        let filed = store
            .finish_bounded_qa(
                &work[at..=at],
                Uuid::new_v4(),
                &"e".repeat(40),
                false,
                &run,
                None,
                Utc::now(),
            )
            .unwrap();
        assert_eq!(filed, None);
    }

    fn all_issues(store: &Store, work: &[BoundedQaLanding]) -> Vec<rsi_common::types::Issue> {
        store
            .list_issues(&rsi_common::types::IssueFilter {
                project_id: work[0].project_id,
                ..Default::default()
            })
            .unwrap()
    }

    #[test]
    fn auto_filed_qa_issue_is_found_by_signature_query_and_replay_keeps_one_record() {
        use rsi_common::agent_failure_signatures::{
            AgentQueryFailureSignaturesRequestV1, AgentQueryFailureSignaturesResultV1,
        };
        use rsi_common::failure_signature::{
            Classification, MatchedBy, build_snapshot, classify, panic_matcher_for,
        };

        use crate::failure_signatures::FailureSignatureStore;

        let (store, work) = fixture();
        let text = "thread 'a::red' (1) panicked at src/a.rs:1:1:\nassertion failed: manager inbox received the notification\nnote: run with `RUST_BACKTRACE=1`";
        let run = BoundedQaRun {
            failing_tests: vec!["a::red".into(), "b::timeout".into()],
            failure_matchers: [("a::red".into(), panic_matcher_for(text, "a::red").unwrap())]
                .into(),
            ..Default::default()
        };
        let job = Uuid::new_v4();
        let make = |tests: &[String]| issue_naming(&work, tests);
        for _ in 0..2 {
            store
                .finish_bounded_qa_with(
                    &work,
                    job,
                    &"d".repeat(40),
                    false,
                    &run,
                    Some(&make),
                    Utc::now(),
                )
                .unwrap();
        }
        let sources = store
            .open_failure_signature_issues(work[0].project_id.unwrap())
            .unwrap();
        let result = AgentQueryFailureSignaturesResultV1::from_issues(
            &sources,
            &AgentQueryFailureSignaturesRequestV1 {
                test_id: Some("a::red".into()),
                digest: None,
            },
        );
        assert!(result.malformed_issues.is_empty());
        assert_eq!(result.records.len(), 1);
        let owner = all_issues(&store, &work).pop().unwrap();
        assert_eq!(result.records[0].record.issue, owner.display_number as u64);
        assert_eq!(
            result.records[0].record.matcher.contains,
            ["assertion failed: manager inbox received the notification"]
        );
        let snapshot = build_snapshot(
            &[(owner.display_number as u64, "Open".into(), owner.body)],
            None,
        )
        .snapshot;
        // A changed location/count still matches the captured assertion line.
        assert_eq!(
            classify(
                &snapshot,
                "a::red",
                "observed: assertion failed: manager inbox received the notification",
                None
            ),
            Classification::Known {
                issue: owner.display_number as u64,
                class: SignatureClass::Regression,
                by: MatchedBy::Contains,
            }
        );
        assert_eq!(
            classify(&snapshot, "b::timeout", "a different failure cause", None),
            Classification::NameOnly {
                issues: vec![owner.display_number as u64]
            }
        );
    }

    #[test]
    fn a_load_suspected_issue_is_class_env_and_never_absorbs_a_later_regression_8624() {
        let (store, work) =
            fixture_with(&["gate_timing=selection=bounded selected=1 reached=1"; 2]);
        let settle = |at: usize, load_suspected: bool, label: &str| {
            let run = BoundedQaRun {
                exit_code: Some(100),
                failing_tests: vec!["a::slow".into()],
                load_suspected: load_suspected
                    .then(|| "a::slow".to_string())
                    .into_iter()
                    .collect(),
                ..Default::default()
            };
            let make = |named: &[String]| {
                issue_naming(&work, named).map(|issue| NewIssue {
                    labels: vec!["qa".into(), label.into()],
                    ..issue
                })
            };
            store
                .finish_bounded_qa_with(
                    &work[at..=at],
                    Uuid::new_v4(),
                    &"e".repeat(40),
                    false,
                    &run,
                    Some(&make as &dyn Fn(&[String]) -> Option<NewIssue>),
                    Utc::now(),
                )
                .unwrap()
                .unwrap()
        };
        let suspected = settle(0, true, "load-suspected");
        let regression = settle(1, false, "bug");
        assert_ne!(regression, suspected);
        let issues = all_issues(&store, &work);
        for (number, class) in [(suspected, "env"), (regression, "regression")] {
            let issue = issues.iter().find(|i| i.display_number == number).unwrap();
            assert!(
                issue.body.contains(&format!("\"class\": \"{class}\"")),
                "{}",
                issue.body
            );
        }
    }

    /// Hub #3054: a second red run of a test an open `qa` Issue already names
    /// files nothing and records the run on that Issue; a replay of the same
    /// job adds nothing more.
    #[test]
    fn a_second_red_run_of_a_tracked_test_files_nothing_and_records_the_run() {
        let (store, work) =
            fixture_with(&["gate_timing=selection=bounded selected=1 reached=1"; 2]);
        let first = red_run(
            &store,
            &work,
            0,
            Uuid::new_v4(),
            &["a::b::red", "a::b::red_2"],
        )
        .unwrap();
        let second_job = Uuid::new_v4();
        let second = red_run(&store, &work, 1, second_job, &["a::b::red"]).unwrap();
        assert_eq!(second, first, "the receipt names the tracking Issue");
        let issues = all_issues(&store, &work);
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(
            issues[0].body.contains(&second_job.to_string()),
            "{}",
            issues[0].body
        );
        assert!(issues[0].body.contains(&"e".repeat(40)));
        // The same job settled again appends nothing.
        let version = issues[0].row_version;
        red_run(&store, &work, 1, second_job, &["a::b::red"]);
        assert_eq!(all_issues(&store, &work)[0].row_version, version);
    }

    /// Hub #3054: one tracked and one new test files one Issue naming only the
    /// new test; the tracking Issue still records the run.
    #[test]
    fn a_run_with_one_tracked_and_one_new_test_files_only_the_new_one() {
        let (store, work) =
            fixture_with(&["gate_timing=selection=bounded selected=1 reached=1"; 2]);
        let first = red_run(&store, &work, 0, Uuid::new_v4(), &["a::tracked"]).unwrap();
        let job = Uuid::new_v4();
        let second = red_run(&store, &work, 1, job, &["a::new_one", "a::tracked"]).unwrap();
        assert_ne!(second, first);
        let issues = all_issues(&store, &work);
        assert_eq!(issues.len(), 2, "{issues:?}");
        let filed = issues.iter().find(|i| i.display_number == second).unwrap();
        let listed = rsi_common::rolling_queue::failing_tests_listed(&filed.body);
        assert_eq!(listed, vec!["a::new_one".to_string()], "{}", filed.body);
        let tracking = issues.iter().find(|i| i.display_number == first).unwrap();
        assert!(
            tracking.body.contains(&job.to_string()),
            "{}",
            tracking.body
        );
        red_run(&store, &work, 1, job, &["a::new_one", "a::tracked"]);
        let replayed = all_issues(&store, &work);
        let filed = replayed
            .iter()
            .find(|i| i.display_number == second)
            .unwrap();
        let signatures = parse_issue_blocks(&filed.body, second as u64).unwrap();
        assert_eq!(
            signatures
                .iter()
                .map(|r| r.test_id.as_str())
                .collect::<Vec<_>>(),
            ["a::new_one"]
        );
    }

    /// Hub #3054 (#3073): tests owned by two different open `qa` Issues, each
    /// naming only some of them, are together fully tracked: a run of their
    /// union files nothing and records the run on both Issues.
    #[test]
    fn a_run_of_tests_owned_by_two_open_issues_files_nothing_and_records_on_both() {
        let (store, work) =
            fixture_with(&["gate_timing=selection=bounded selected=1 reached=1"; 3]);
        let first = red_run(&store, &work, 0, Uuid::new_v4(), &["a::one", "a::two"]).unwrap();
        let second = red_run(&store, &work, 1, Uuid::new_v4(), &["b::three", "b::four"]).unwrap();
        assert_ne!(second, first);
        assert_eq!(all_issues(&store, &work).len(), 2);
        let job = Uuid::new_v4();
        let third = red_run(
            &store,
            &work,
            2,
            job,
            &["a::one", "b::three", "b::four", "a::two"],
        )
        .unwrap();
        let detail: String = store
            .conn
            .query_row(
                "SELECT detail_json FROM rolling_queue_events
                 WHERE entry_id=?1 AND kind='bounded_qa_finished'
                   AND json_extract(detail_json,'$.job_id')=?2",
                params![work[2].entry.id.to_string(), job.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        let receipt: serde_json::Value = serde_json::from_str(&detail).unwrap();
        assert_eq!(
            receipt["tracking_issues"],
            serde_json::json!([first.min(second), first.max(second)])
        );
        let issues = all_issues(&store, &work);
        assert_eq!(issues.len(), 2, "no duplicate Issue: {issues:?}");
        assert!([first, second].contains(&third));
        for issue in &issues {
            assert!(
                issue.body.contains(&job.to_string()),
                "run recorded on #{}: {}",
                issue.display_number,
                issue.body
            );
        }
    }

    /// Hub #3054: a name that only contains a tracked name is not tracked.
    #[test]
    fn a_substring_match_does_not_count_as_tracked() {
        let (store, work) =
            fixture_with(&["gate_timing=selection=bounded selected=1 reached=1"; 2]);
        let first = red_run(&store, &work, 0, Uuid::new_v4(), &["a::a_test_2"]).unwrap();
        let second = red_run(&store, &work, 1, Uuid::new_v4(), &["a::a_test"]).unwrap();
        assert_ne!(second, first);
        assert_eq!(all_issues(&store, &work).len(), 2);
        // And the longer name is not covered by the shorter one's Issue either.
        let third = red_run(
            &store,
            &work,
            1,
            Uuid::new_v4(),
            &["a::a_test_2", "a::a_test"],
        )
        .unwrap();
        assert_eq!(all_issues(&store, &work).len(), 2, "both are tracked now");
        assert_eq!(third, first);
    }

    /// Hub #3054: a Closed `qa` Issue does not suppress filing.
    #[test]
    fn a_closed_qa_issue_does_not_suppress_filing() {
        let (store, work) =
            fixture_with(&["gate_timing=selection=bounded selected=1 reached=1"; 2]);
        let first = red_run(&store, &work, 0, Uuid::new_v4(), &["a::red"]).unwrap();
        let issues = all_issues(&store, &work);
        store
            .update_issue_status(issues[0].id, rsi_common::types::IssueStatus::Closed)
            .unwrap();
        let second = red_run(&store, &work, 1, Uuid::new_v4(), &["a::red"]).unwrap();
        assert_ne!(second, first);
        assert_eq!(all_issues(&store, &work).len(), 2);
    }

    /// #2094: a gate that ran every reached library test but bounded its
    /// bin and integration targets owes the same async full run.
    #[test]
    fn bounded_targets_alone_create_a_full_qa_obligation() {
        let (_store, work) = fixture_with(&[
            "gate_timing=selection=closure selected=3 reached=3 targets=bounded selected=5 reached=40",
            "gate_timing=selection=closure selected=3 reached=3",
        ]);
        assert_eq!(work.len(), 1);
        assert_eq!(work[0].entry.source_commit, "a".repeat(40));
    }

    /// #2286: a gate that excluded the released-migration tier over rsid or
    /// rsid-store library code (`slow_tier=excluded` in its evidence) owes the
    /// full run whatever its selection was.
    #[test]
    fn an_excluded_slow_tier_gate_over_store_code_is_listed_as_an_obligation() {
        let (_store, work) = fixture_with(&[
            "gate_timing=selection=closure reason=explicit_filters slow_tier=excluded",
            "gate_timing=selection=closure selected=1 reached=1 slow_tier=excluded",
            "gate_timing=selection=closure selected=1 reached=1",
        ]);
        assert_eq!(
            work.iter()
                .map(|w| w.entry.source_commit.clone())
                .collect::<Vec<_>>(),
            ["a".repeat(40), "b".repeat(40)]
        );
    }

    /// #2112: the lander reports queue-derived filters as explicit, so the
    /// queue's own `bounded_qa_obliged` receipt is what obliges the full run;
    /// a closure publish without it (operator explicit filters) owes nothing.
    #[test]
    fn a_queue_obligation_makes_an_explicit_filter_closure_publish_owe_the_full_run() {
        let explicit = "gate_timing=selection=closure reason=explicit_filters";
        let (store, work) = fixture_with(&[explicit, explicit]);
        assert!(work.is_empty());
        let row = |source: char| -> (Uuid, Uuid) {
            let (id, batch): (String, String) = store
                .conn
                .query_row(
                    "SELECT id, batch_id FROM rolling_queue_entries WHERE source_commit=?1",
                    [source.to_string().repeat(40)],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            (
                Uuid::parse_str(&id).unwrap(),
                Uuid::parse_str(&batch).unwrap(),
            )
        };
        let ((derived, batch_id), (operator, _)) = (row('a'), row('b'));
        for _ in 0..2 {
            store
                .oblige_bounded_qa(batch_id, &[derived], "derived_filters", Utc::now())
                .unwrap();
        }
        let work = store.bounded_qa_landings().unwrap();
        assert_eq!(
            work.iter().map(|w| w.entry.id).collect::<Vec<_>>(),
            [derived]
        );
        assert_ne!(work[0].entry.id, operator);
        let receipts: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM rolling_queue_events WHERE kind='bounded_qa_obliged'
                 AND json_extract(detail_json,'$.reason')='derived_filters'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(receipts, 1);
        // The gate outcome itself is never rewritten.
        assert_eq!(
            store
                .get_rolling_queue_entry(derived)
                .unwrap()
                .unwrap()
                .outcome
                .unwrap()
                .detail
                .as_deref(),
            Some(explicit)
        );
    }

    /// #2112: the minimum start interval is measured from the project's newest
    /// dispatch receipt, which names every landing the run covers.
    #[test]
    fn the_last_dispatch_is_the_newest_request_of_the_landings_project() {
        let (store, work) = fixture();
        let project = work[0].project_id;
        assert_eq!(store.last_bounded_qa_dispatch(project).unwrap(), None);
        let first = Utc::now() - chrono::Duration::minutes(90);
        store
            .request_bounded_qa(&work[..1], Uuid::new_v4(), &"d".repeat(40), &hub(), first)
            .unwrap();
        let second = first + chrono::Duration::minutes(30);
        store
            .request_bounded_qa(&work, Uuid::new_v4(), &"d".repeat(40), &hub(), second)
            .unwrap();
        assert_eq!(
            store.last_bounded_qa_dispatch(project).unwrap(),
            Some(second)
        );
        assert_eq!(
            store
                .last_bounded_qa_dispatch(Some(Uuid::new_v4()))
                .unwrap(),
            None
        );
        let covered: String = store
            .conn
            .query_row(
                "SELECT json_extract(detail_json,'$.landings') FROM rolling_queue_events
                 WHERE kind='bounded_qa_requested' ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        for landing in &work {
            assert!(covered.contains(&landing.entry.id.to_string()), "{covered}");
        }
    }

    #[test]
    fn bounded_obligations_survive_dispatch_and_coalesce_without_rewriting_the_gate() {
        let (store, work) = fixture();
        assert_eq!(work.len(), 2);
        let job = Uuid::new_v4();
        for _ in 0..2 {
            store
                .request_bounded_qa(&work, job, &"d".repeat(40), &hub(), Utc::now())
                .unwrap();
        }
        // A fresh read has the persisted binding, so boot does not redispatch.
        let pending = store.bounded_qa_landings().unwrap();
        assert!(
            pending
                .iter()
                .all(|w| w.job_id == Some(job) && w.qa_sha.as_deref() == Some(&"d".repeat(40)))
        );
        let requests: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM rolling_queue_events WHERE kind='bounded_qa_requested'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(requests, 2);
        store
            .finish_bounded_qa(
                &pending,
                job,
                &"d".repeat(40),
                true,
                &BoundedQaRun::default(),
                None,
                Utc::now(),
            )
            .unwrap();
        assert!(store.bounded_qa_landings().unwrap().is_empty());
        let entry = store
            .get_rolling_queue_entry(work[0].entry.id)
            .unwrap()
            .unwrap();
        assert_eq!(entry.outcome, work[0].entry.outcome);
    }

    #[test]
    fn bounded_qa_red_files_one_issue_and_one_receipt_per_landing_on_replay() {
        let (store, work) = fixture();
        let job = Uuid::new_v4();
        let issue = issue(&work);
        let run = BoundedQaRun::default();
        let first = store
            .finish_bounded_qa(
                &work,
                job,
                &"d".repeat(40),
                false,
                &run,
                Some(&issue),
                Utc::now(),
            )
            .unwrap();
        let replay = store
            .finish_bounded_qa(
                &work,
                job,
                &"d".repeat(40),
                false,
                &run,
                Some(&issue),
                Utc::now(),
            )
            .unwrap();
        assert_eq!(first, replay);
        let count: i64 = store
            .conn
            .query_row("SELECT count(*) FROM issues", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
        let receipts: i64 = store.conn.query_row("SELECT count(*) FROM rolling_queue_events WHERE kind='bounded_qa_finished' AND json_extract(detail_json,'$.passed')=0 AND json_extract(detail_json,'$.issue') IS NOT NULL", [], |r| r.get(0)).unwrap();
        assert_eq!(receipts, 2);
    }

    #[test]
    fn bounded_qa_issue_and_receipts_roll_back_together() {
        let (store, work) = fixture();
        rsid_store::store::fail_next_issue_write(rsid_store::store::IssueWriteFault::BeforeCommit);
        assert!(
            store
                .finish_bounded_qa(
                    &work,
                    Uuid::new_v4(),
                    &"d".repeat(40),
                    false,
                    &BoundedQaRun::default(),
                    Some(&issue(&work)),
                    Utc::now()
                )
                .is_err()
        );
        let count: i64 = store
            .conn
            .query_row("SELECT count(*) FROM issues", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
        assert_eq!(store.bounded_qa_landings().unwrap().len(), 2);
    }

    #[test]
    fn bounded_qa_overdue_files_once_and_preserves_the_pending_obligation() {
        let (store, work) = fixture();
        for _ in 0..2 {
            store
                .report_bounded_qa_overdue(&work[0], &issue(&work), Utc::now())
                .unwrap();
        }
        let count: i64 = store
            .conn
            .query_row("SELECT count(*) FROM issues", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(store.bounded_qa_landings().unwrap().len(), 2);
    }

    /// #6993: retiring a landing whose coverage-incomplete overdue Issue is
    /// open appends a section naming the `bounded_qa_retired` receipt (its
    /// event id, reason, source, landed and rolling SHAs) and closes the
    /// Issue; the rolling health shows the retirement and no green. A
    /// landing retired with no overdue Issue files none.
    #[test]
    fn a_retirement_closes_the_overdue_issue_naming_its_receipt_6993() {
        let (store, work) = fixture();
        let project = work[0].project_id.unwrap();
        let now = Utc::now();
        store
            .report_bounded_qa_overdue(&work[0], &issue(&work), now)
            .unwrap();
        let overdue = Uuid::new_v5(&work[0].entry.id, b"bounded-library-qa-overdue");
        assert_eq!(
            store
                .rolling_health_for_project(project, now)
                .unwrap()
                .open_qa_issues_total,
            1
        );
        let (source, landed, rolling) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
        let evidence = serde_json::json!({
            "source_commit": source,
            "landed_sha": landed,
            "rolling_sha": rolling,
        });
        for written in [true, false] {
            assert_eq!(
                store
                    .retire_bounded_qa(&work[0], BOUNDED_QA_NEVER_COVERABLE, evidence.clone(), now)
                    .unwrap(),
                written
            );
        }
        let receipt: i64 = store
            .conn
            .query_row(
                "SELECT id FROM rolling_queue_events WHERE entry_id=?1 AND kind='bounded_qa_retired'",
                [work[0].entry.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        let closed = store.get_issue(overdue).unwrap().unwrap();
        assert_eq!(closed.status, rsi_common::types::IssueStatus::Closed);
        for expected in [
            "`bounded_qa_retired` receipt".to_owned(),
            format!("rolling_queue_events id {receipt}"),
            format!("reason `{BOUNDED_QA_NEVER_COVERABLE}`"),
            work[0].entry.id.to_string(),
            format!("Source commit {source}"),
            format!("landed SHA {landed}"),
            format!("rolling {rolling}"),
            "no SHA was marked green".to_owned(),
        ] {
            assert!(
                closed.body.contains(&expected),
                "{expected}: {}",
                closed.body
            );
        }
        assert_eq!(
            closed.body.matches("bounded_qa_retired").count(),
            1,
            "one section"
        );
        // Another landing retired with no overdue Issue files none.
        assert!(
            store
                .retire_bounded_qa(&work[1], BOUNDED_QA_NEVER_COVERABLE, evidence.clone(), now)
                .unwrap()
        );
        let issues: i64 = store
            .conn
            .query_row("SELECT count(*) FROM issues", [], |r| r.get(0))
            .unwrap();
        assert_eq!(issues, 1);
        let health = store.rolling_health_for_project(project, now).unwrap();
        assert_eq!(health.open_qa_issues_total, 0);
        assert_eq!(health.qa_green, None, "a retirement passes no run");
        assert_eq!(health.qa_retired_total, 2);
        let newest = health.qa_latest_retirement.clone().unwrap();
        assert_eq!(newest.entry_id, work[1].entry.id);
        assert_eq!(newest.reason, BOUNDED_QA_NEVER_COVERABLE);
        assert_eq!(
            (
                newest.source_commit.as_deref(),
                newest.landed_sha.as_deref(),
                newest.rolling_sha.as_deref()
            ),
            (
                Some(source.as_str()),
                Some(landed.as_str()),
                Some(rolling.as_str())
            )
        );
        let block = health.render_block();
        assert!(
            block.contains(
                "retired QA obligations (no run can cover them; nothing marked green): 2"
            ),
            "{block}"
        );
        assert!(block.contains(&work[1].entry.id.to_string()), "{block}");
    }

    /// #7002: the retirement receipt, the overdue Issue's body note and its
    /// close commit together. A failure before the commit leaves none of the
    /// three; the next call retires and closes. The credit path has the same
    /// shape.
    #[test]
    fn a_failed_retirement_or_credit_rolls_back_receipt_note_and_close_7002() {
        use rsid_store::store::{IssueWriteFault, fail_next_issue_write};
        let (store, work) = fixture();
        let now = Utc::now();
        for landing in &work[..2] {
            store
                .report_bounded_qa_overdue(landing, &issue(&work), now)
                .unwrap();
        }
        let receipts = |landing: &BoundedQaLanding, kind: &str| -> i64 {
            store
                .conn
                .query_row(
                    "SELECT count(*) FROM rolling_queue_events WHERE entry_id=?1 AND kind=?2",
                    rusqlite::params![landing.entry.id.to_string(), kind],
                    |row| row.get(0),
                )
                .unwrap()
        };
        let overdue = |landing: &BoundedQaLanding| {
            store
                .get_issue(Uuid::new_v5(
                    &landing.entry.id,
                    b"bounded-library-qa-overdue",
                ))
                .unwrap()
                .unwrap()
        };
        let before = overdue(&work[0]);
        let evidence = serde_json::json!({"source_commit": "a".repeat(40)});

        fail_next_issue_write(IssueWriteFault::BeforeCommit);
        assert!(
            store
                .retire_bounded_qa(&work[0], BOUNDED_QA_NEVER_COVERABLE, evidence.clone(), now)
                .is_err()
        );
        let after = overdue(&work[0]);
        assert_eq!(receipts(&work[0], "bounded_qa_retired"), 0);
        assert_eq!(after.status, before.status);
        assert_eq!(after.body, before.body, "no body note");
        assert_eq!(after.row_version, before.row_version);
        assert!(
            store
                .retire_bounded_qa(&work[0], BOUNDED_QA_NEVER_COVERABLE, evidence, now)
                .unwrap()
        );
        let closed = overdue(&work[0]);
        assert_eq!(receipts(&work[0], "bounded_qa_retired"), 1);
        assert_eq!(closed.status, rsi_common::types::IssueStatus::Closed);
        assert!(closed.body.contains("`bounded_qa_retired` receipt"));

        let green = rsi_common::rolling_queue::RollingQaGreenV1 {
            sha: "d".repeat(40),
            passed_at: now.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
            job_id: Some(Uuid::new_v4()),
        };
        let before = overdue(&work[1]);
        fail_next_issue_write(IssueWriteFault::BeforeCommit);
        assert!(
            store
                .credit_bounded_qa_green(&work[1], &green, now)
                .is_err()
        );
        assert_eq!(receipts(&work[1], "bounded_qa_finished"), 0);
        assert_eq!(overdue(&work[1]).status, before.status);
        assert!(
            store
                .credit_bounded_qa_green(&work[1], &green, now)
                .unwrap()
        );
        assert_eq!(receipts(&work[1], "bounded_qa_finished"), 1);
        assert_eq!(
            overdue(&work[1]).status,
            rsi_common::types::IssueStatus::Closed
        );
    }

    /// #7002: a retirement shows in the rolling health for a week and then
    /// ages out: a retirement older than the window is neither counted nor
    /// named, and the newest in the window is the one shown.
    #[test]
    fn a_retirement_ages_out_of_the_rolling_health_after_a_week_7002() {
        let (store, work) = fixture();
        let at = |stamp: &str| {
            DateTime::parse_from_rfc3339(stamp)
                .unwrap()
                .with_timezone(&Utc)
        };
        let project = work[0].project_id.unwrap();
        let retired = at("2026-03-01T00:00:00Z");
        let evidence = serde_json::json!({"source_commit": "a".repeat(40)});
        assert!(
            store
                .retire_bounded_qa(
                    &work[0],
                    BOUNDED_QA_NEVER_COVERABLE,
                    evidence.clone(),
                    retired
                )
                .unwrap()
        );
        let seen = |now: DateTime<Utc>| {
            let health = store.rolling_health_for_project(project, now).unwrap();
            (health.qa_retired_total, health.render_block())
        };
        let (total, block) = seen(at("2026-03-07T00:00:00Z"));
        assert_eq!(total, 1, "{block}");
        assert!(block.contains(&work[0].entry.id.to_string()), "{block}");
        let (total, block) = seen(at("2026-03-11T00:00:00Z"));
        assert_eq!(total, 0, "{block}");
        assert!(!block.contains("retired QA obligations"), "{block}");
        // A fresh retirement shows alone: the aged one is not counted.
        assert!(
            store
                .retire_bounded_qa(
                    &work[1],
                    BOUNDED_QA_NEVER_COVERABLE,
                    evidence,
                    at("2026-03-10T00:00:00Z")
                )
                .unwrap()
        );
        let health = store
            .rolling_health_for_project(project, at("2026-03-11T00:00:00Z"))
            .unwrap();
        assert_eq!(health.qa_retired_total, 1);
        assert_eq!(
            health.qa_latest_retirement.unwrap().entry_id,
            work[1].entry.id
        );
    }

    /// #2149: a run that ended on capacity records one audit receipt per
    /// landing and no Issue; the landings are pending and unbound again, a new
    /// run binds them, and finishing that run closes the obligation.
    #[test]
    fn a_capacity_deferral_unbinds_the_landings_files_no_issue_and_replays_once() {
        let (store, work) = fixture();
        let sha = "d".repeat(40);
        let job = Uuid::new_v4();
        store
            .request_bounded_qa(&work, job, &sha, &hub(), Utc::now())
            .unwrap();
        let bound = store.bounded_qa_landings().unwrap();
        assert!(bound.iter().all(|w| w.job_id == Some(job)));
        let run = BoundedQaRun {
            placement: Some(hub()),
            exit_code: Some(124),
            failing_tests: vec![],
            log_path: Some("/jobs/qa.log".into()),
            ..Default::default()
        };
        for _ in 0..2 {
            store
                .defer_bounded_qa(
                    &bound,
                    job,
                    &sha,
                    "job_admission_timed_out",
                    &run,
                    Utc::now(),
                )
                .unwrap();
        }
        let pending = store.bounded_qa_landings().unwrap();
        assert_eq!(pending.len(), 2);
        assert!(
            pending
                .iter()
                .all(|w| w.job_id.is_none() && w.qa_sha.is_none())
        );
        let count = |sql: &str| -> i64 { store.conn.query_row(sql, [], |r| r.get(0)).unwrap() };
        assert_eq!(count("SELECT count(*) FROM issues"), 0);
        assert_eq!(
            count("SELECT count(*) FROM rolling_queue_events WHERE kind='bounded_qa_finished'"),
            0
        );
        assert_eq!(
            count(
                "SELECT count(*) FROM rolling_queue_events WHERE kind='bounded_qa_capacity_deferred'"
            ),
            2,
            "one receipt per landing, however often it replays"
        );
        let receipt: String = store
            .conn
            .query_row(
                "SELECT detail_json FROM rolling_queue_events
                 WHERE kind='bounded_qa_capacity_deferred' ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let receipt: serde_json::Value = serde_json::from_str(&receipt).unwrap();
        assert_eq!(receipt["refusal"], "job_admission_timed_out");
        assert_eq!(receipt["job_id"], job.to_string());
        assert_eq!(receipt["ran_on"], "hub");
        assert_eq!(receipt["log_path"], "/jobs/qa.log");
        for landing in &work {
            assert!(
                receipt["landings"]
                    .as_array()
                    .unwrap()
                    .contains(&serde_json::json!(landing.entry.id.to_string()))
            );
            assert_eq!(
                store
                    .bounded_qa_capacity_deferrals(landing.entry.id)
                    .unwrap(),
                1
            );
        }
        // The next attempt binds the same landings to a new run.
        let next = Uuid::new_v4();
        store
            .request_bounded_qa(&pending, next, &sha, &hub(), Utc::now())
            .unwrap();
        let rebound = store.bounded_qa_landings().unwrap();
        assert!(rebound.iter().all(|w| w.job_id == Some(next)));
        // A stale replay of the first run's deferral does not unbind the new run.
        store
            .defer_bounded_qa(
                &bound,
                job,
                &sha,
                "job_admission_timed_out",
                &run,
                Utc::now(),
            )
            .unwrap();
        assert!(
            store
                .bounded_qa_landings()
                .unwrap()
                .iter()
                .all(|w| w.job_id == Some(next))
        );
        store
            .finish_bounded_qa(&rebound, next, &sha, true, &run, None, Utc::now())
            .unwrap();
        assert!(store.bounded_qa_landings().unwrap().is_empty());
    }

    /// #2149 with #2155: a capacity deferral retires the finished attempt's
    /// recorded dispatch intent as well as its binding, so it is never
    /// reconciled again, while the next attempt's intent (recorded after the
    /// deferral) is accepted and is the one that holds the landings.
    #[test]
    fn a_capacity_deferral_retires_the_old_dispatch_intent_and_admits_a_new_one() {
        let (store, work) = fixture();
        let (first, second, peer) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let sha = "d".repeat(40);
        let placement = BoundedQaPlacement::Satellite {
            peer_id: peer,
            peer_label: "laptop".into(),
            remote_job_id: None,
        };
        let now = Utc::now();
        store
            .begin_bounded_qa_dispatch(&work, first, &sha, peer, "laptop", now)
            .unwrap();
        store
            .request_bounded_qa(&work, first, &sha, &placement, now)
            .unwrap();
        let bound = store.bounded_qa_landings().unwrap();
        assert!(bound.iter().all(|w| w.job_id == Some(first)));
        store
            .defer_bounded_qa(
                &bound,
                first,
                &sha,
                "job_admission_timed_out",
                &BoundedQaRun::default(),
                now,
            )
            .unwrap();
        let pending = store.bounded_qa_landings().unwrap();
        assert!(
            pending
                .iter()
                .all(|w| w.job_id.is_none() && w.intent.is_none()),
            "the deferred attempt's intent is not resurrected"
        );
        // The landings are free to be dispatched again, and the new intent holds.
        store
            .begin_bounded_qa_dispatch(&pending, second, &sha, peer, "laptop", now)
            .unwrap();
        assert!(
            store
                .bounded_qa_landings()
                .unwrap()
                .iter()
                .all(|w| w.job_id.is_none()
                    && w.intent.as_ref().map(|intent| intent.run_id) == Some(second))
        );
        // Binding that attempt supersedes its intent; a bound landing is never
        // dispatched again.
        store
            .request_bounded_qa(&pending, second, &sha, &placement, now)
            .unwrap();
        assert!(
            store
                .bounded_qa_landings()
                .unwrap()
                .iter()
                .all(|w| w.job_id == Some(second) && w.intent.is_none())
        );
        assert!(
            store
                .begin_bounded_qa_dispatch(&pending, Uuid::new_v4(), &sha, peer, "laptop", now)
                .is_err()
        );
    }

    /// #2747: a red run is untracked only when its receipt names no Issue; #9191: any status tracks it.
    #[test]
    fn a_red_receipt_is_untracked_only_with_no_issue_of_its_own_2747_9191() {
        let (store, work) =
            fixture_with(&["gate_timing=selection=bounded selected=400 reached=7613"; 2]);
        let project = work[0].project_id;
        let now = Utc::now();
        assert_eq!(store.untracked_red_bounded_qa(project).unwrap(), None);
        let sha = "d".repeat(40);
        let run = BoundedQaRun::default();
        let number = store
            .finish_bounded_qa(
                &work[..1],
                Uuid::new_v4(),
                &sha,
                false,
                &run,
                Some(&issue(&work)),
                now,
            )
            .unwrap()
            .expect("the red run filed its Issue");
        assert_eq!(store.untracked_red_bounded_qa(project).unwrap(), None);
        close_issue(&store, &work, number);
        assert_eq!(
            store.untracked_red_bounded_qa(project).unwrap(),
            None,
            "a closed own Issue still tracks the red"
        );
        // A red run that filed no Issue at all is untracked.
        let (store, work) =
            fixture_with(&["gate_timing=selection=bounded selected=400 reached=7613"; 2]);
        let project = work[0].project_id;
        store
            .finish_bounded_qa(&work[..1], Uuid::new_v4(), &sha, false, &run, None, now)
            .unwrap();
        let (found_sha, found_at) = store
            .untracked_red_bounded_qa(project)
            .unwrap()
            .expect("a red with no Issue is untracked");
        assert_eq!(found_sha, sha);
        assert!((found_at - now).num_seconds().abs() < 5);
        // Another project's scope sees nothing.
        assert_eq!(
            store
                .untracked_red_bounded_qa(Some(Uuid::new_v4()))
                .unwrap(),
            None
        );
        // #2788: a set narrows the same way; only a set holding the receipt's
        // project (or no narrowing at all) sees it, and an empty set none.
        let covered = [Uuid::new_v4(), project.unwrap()];
        assert!(
            store
                .untracked_red_bounded_qa_in(Some(&covered))
                .unwrap()
                .is_some()
        );
        assert!(store.untracked_red_bounded_qa_in(None).unwrap().is_some());
        assert_eq!(
            store
                .untracked_red_bounded_qa_in(Some(&[Uuid::new_v4(), Uuid::new_v4()]))
                .unwrap(),
            None
        );
        assert_eq!(store.untracked_red_bounded_qa_in(Some(&[])).unwrap(), None);
        // A later green run supersedes it.
        store
            .finish_bounded_qa(&work[1..2], Uuid::new_v4(), &sha, true, &run, None, now)
            .unwrap();
        assert_eq!(store.untracked_red_bounded_qa(project).unwrap(), None);
    }

    /// #9191: a red whose own Issue is Cancelled, or archived, is tracked.
    #[test]
    fn a_red_receipt_whose_own_issue_is_cancelled_or_archived_is_tracked_9191() {
        let (store, work) =
            fixture_with(&["gate_timing=selection=bounded selected=400 reached=7613"; 2]);
        let project = work[0].project_id;
        let sha = "d".repeat(40);
        let number = store
            .finish_bounded_qa(
                &work[..1],
                Uuid::new_v4(),
                &sha,
                false,
                &BoundedQaRun::default(),
                Some(&issue(&work)),
                Utc::now(),
            )
            .unwrap()
            .expect("the red run filed its Issue");
        store
            .conn
            .execute(
                "UPDATE issues SET status='Cancelled' WHERE project_id=?1 AND display_number=?2",
                params![project.unwrap().to_string(), number],
            )
            .unwrap();
        assert_eq!(store.untracked_red_bounded_qa(project).unwrap(), None);
        store
            .conn
            .execute(
                "UPDATE issues SET archived_at='2026-11-16T00:00:00.000000000Z'
                 WHERE project_id=?1 AND display_number=?2",
                params![project.unwrap().to_string(), number],
            )
            .unwrap();
        assert_eq!(store.untracked_red_bounded_qa(project).unwrap(), None);
    }

    /// #9191: a newer red is judged on its own Issue, not an older closed one.
    #[test]
    fn a_newer_red_is_judged_on_its_own_issue_not_an_older_closed_one_9191() {
        let (store, work) =
            fixture_with(&["gate_timing=selection=bounded selected=400 reached=7613"; 2]);
        let project = work[0].project_id;
        let older = red_run(&store, &work, 0, Uuid::new_v4(), &["old::red"]).unwrap();
        close_issue(&store, &work, older);
        assert_eq!(store.untracked_red_bounded_qa(project).unwrap(), None);
        red_run_unfiled(&store, &work, 1, &["new::red"]);
        assert!(
            store.untracked_red_bounded_qa(project).unwrap().is_some(),
            "the newer red names no Issue and the older closed one does not cover it"
        );
    }

    fn close_issue(store: &Store, work: &[BoundedQaLanding], number: i64) {
        store
            .conn
            .execute(
                "UPDATE issues SET status='Closed' WHERE project_id=?1 AND display_number=?2",
                params![work[0].project_id.unwrap().to_string(), number],
            )
            .unwrap();
    }

    /// Hub #3083: a red covered by two open Issues stays tracked when the
    /// receipt's Issue (the lower number) is closed as a duplicate; it is
    /// untracked only once no open Issue lists one of the failing tests, and
    /// a newer passing run supersedes it.
    #[test]
    fn a_duplicate_closing_beside_its_open_twin_leaves_the_red_tracked_3083() {
        let (store, work) =
            fixture_with(&["gate_timing=selection=bounded selected=1 reached=1"; 3]);
        let project = work[0].project_id;
        let first = red_run(&store, &work, 0, Uuid::new_v4(), &["a::one", "b::two"]).unwrap();
        let twin = red_run(&store, &work, 1, Uuid::new_v4(), &["c::three"]).unwrap();
        assert_ne!(first, twin);
        // The twin also lists the first Issue's tests (it duplicates them).
        store
            .conn
            .execute(
                "UPDATE issues SET body=body||char(10)||'Failing tests: a::one, b::two'
                 WHERE project_id=?1 AND display_number=?2",
                params![project.unwrap().to_string(), twin],
            )
            .unwrap();
        // #9191: the newest red covers the union and names no Issue of its own.
        red_run_unfiled(&store, &work, 2, &["a::one", "b::two", "c::three"]);
        assert_eq!(store.untracked_red_bounded_qa(project).unwrap(), None);
        // #9191: the first Issue closes as a duplicate; the twin still owns all.
        close_issue(&store, &work, first);
        assert_eq!(store.untracked_red_bounded_qa(project).unwrap(), None);
        // A named test with no open owner is untracked.
        store
            .conn
            .execute(
                "UPDATE issues SET body='no tests here' WHERE project_id=?1 AND display_number=?2",
                params![project.unwrap().to_string(), twin],
            )
            .unwrap();
        assert!(store.untracked_red_bounded_qa(project).unwrap().is_some());
        // Another project's scope still sees nothing.
        assert_eq!(
            store
                .untracked_red_bounded_qa(Some(Uuid::new_v4()))
                .unwrap(),
            None
        );
    }

    /// Hub #3083: a closed owner whose tests a published entry claims fixed
    /// (after the run) beside a still-open owner of the rest leaves nothing
    /// untracked; a fix published before the run, or one that claims only some
    /// of the tests, does not.
    #[test]
    fn a_published_fix_beside_an_open_owner_leaves_the_red_tracked_3083() {
        let (store, work) =
            fixture_with(&["gate_timing=selection=bounded selected=1 reached=1"; 3]);
        let project = work[0].project_id;
        let starter = red_run(
            &store,
            &work,
            0,
            Uuid::new_v4(),
            &["s::one", "s::two", "s::three"],
        )
        .unwrap();
        let delegation = red_run(&store, &work, 1, Uuid::new_v4(), &["d::vm_cost"]).unwrap();
        assert_ne!(starter, delegation);
        red_run_unfiled(
            &store,
            &work,
            2,
            &["s::one", "s::two", "s::three", "d::vm_cost"],
        );
        // The starter Issue closes with no fix published: its tests are bare.
        close_issue(&store, &work, starter);
        assert!(store.untracked_red_bounded_qa(project).unwrap().is_some());
        let publish_fix = |key: &str, claims: &[&str], finished: DateTime<Utc>| {
            let entry = store
                .enqueue_rolling_queue_source(
                    &NewQueueEntry {
                        project_id: project,
                        repo_path: "/tmp/qa-repo".into(),
                        source_commit: format!("{:0<40}", key.len()),
                        source_session_id: Uuid::new_v4(),
                        owner_epic_id: None,
                        binding: rsi_common::rolling_queue::RollingQueueBinding::Unbound,
                        work_key: None,
                        migration_version: None,
                        hot_files: vec![],
                        test_filters: vec![],
                        fixes_tests: claims.iter().map(|c| (*c).to_string()).collect(),
                        idempotency_key: key.into(),
                    },
                    Utc::now(),
                )
                .unwrap();
            store
                .conn
                .execute(
                    "UPDATE rolling_queue_entries SET state='published', finished_at=?2 WHERE id=?1",
                    params![entry.0.id.to_string(), stamp(finished)],
                )
                .unwrap();
        };
        let (before, after) = (
            Utc::now() - chrono::Duration::hours(1),
            Utc::now() + chrono::Duration::minutes(5),
        );
        // A fix published before the run cannot be the answer to it.
        publish_fix("fix-old", &["s::one", "s::two", "s::three"], before);
        assert!(store.untracked_red_bounded_qa(project).unwrap().is_some());
        // A partial fix after the run leaves a test with no owner.
        publish_fix("fix-partial", &["s::one", "s::two"], after);
        assert!(store.untracked_red_bounded_qa(project).unwrap().is_some());
        // The rest of the claims arrive; the open delegation Issue owns its test.
        publish_fix("fix-rest", &["s::three"], after);
        assert_eq!(store.untracked_red_bounded_qa(project).unwrap(), None);
        // The delegation Issue closes with no fix: its test is uncovered.
        close_issue(&store, &work, delegation);
        assert!(store.untracked_red_bounded_qa(project).unwrap().is_some());
    }

    #[test]
    fn project_qa_green_matches_for_epic_lead_and_manager_9019() {
        use rsi_common::rolling_queue::{AgentListRollingQueueRequestV1, RollingQueueFieldsV1};
        use rsid_store::store::manager_coordinator::tests::fixture as manager_fixture;

        let store = Store::open_in_memory().unwrap();
        let (config, lead) = manager_fixture(&store, Default::default());
        let manager = config.current_session_id.unwrap();
        let project = config.project_id;
        let work = published_landings_with_owners(
            &store,
            project,
            &["gate_timing=selection=bounded selected=400 reached=7613"; 2],
            &[Some(lead.id), Some(manager)],
        );
        let now = Utc::now();
        let run = BoundedQaRun::default();
        let newer_job = Uuid::new_v4();
        let newer_sha = "f".repeat(40);
        store
            .finish_bounded_qa(
                &work[..1],
                Uuid::new_v4(),
                &"e".repeat(40),
                true,
                &run,
                None,
                now,
            )
            .unwrap();
        store
            .finish_bounded_qa(&work[1..], newer_job, &newer_sha, true, &run, None, now)
            .unwrap();

        for project_filter in [None, Some(project)] {
            let request = AgentListRollingQueueRequestV1 {
                project_id: project_filter,
                fields: Some(RollingQueueFieldsV1::Full),
                ..Default::default()
            };
            assert_eq!(
                store
                    .list_rolling_queue_for_agent(lead.id, &request)
                    .unwrap()
                    .0
                    .len(),
                1
            );
            assert_eq!(
                store
                    .list_rolling_queue_for_agent(manager, &request)
                    .unwrap()
                    .0
                    .len(),
                2
            );
            let lead_green = store
                .rolling_qa_green_for_agent(lead.id, project_filter)
                .unwrap()
                .unwrap();
            let manager_green = store
                .rolling_qa_green_for_agent(manager, project_filter)
                .unwrap()
                .unwrap();
            assert_eq!(lead_green, manager_green);
            assert_eq!(
                (lead_green.sha, lead_green.job_id),
                (newer_sha.clone(), Some(newer_job))
            );
        }
        let foreign = AgentListRollingQueueRequestV1 {
            project_id: Some(Uuid::new_v4()),
            ..Default::default()
        };
        assert!(
            store
                .list_rolling_queue_for_agent(lead.id, &foreign)
                .is_err()
        );
    }

    /// #2646: the latest full-library-green rolling SHA is one read away,
    /// from the queue's own passing receipts: a red run never moves it, the
    /// newest pass wins, and a caller outside the entries' scope sees none.
    #[test]
    fn the_latest_green_full_library_sha_reads_back_from_passing_receipts() {
        let caller = Uuid::new_v4();
        let (store, work) = fixture_owned(
            &["gate_timing=selection=bounded selected=400 reached=7613"; 2],
            Some(caller),
        );
        assert!(work.len() >= 2);
        let now = Utc::now();
        assert_eq!(
            store.rolling_qa_green_for_agent(caller, None).unwrap(),
            None
        );
        let (first, second) = ("e".repeat(40), "f".repeat(40));
        let (red_job, green_job, newer_job) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let run = BoundedQaRun::default();
        store
            .finish_bounded_qa(
                &work[..1],
                red_job,
                &first,
                false,
                &run,
                Some(&issue(&work)),
                now,
            )
            .unwrap();
        assert_eq!(
            store.rolling_qa_green_for_agent(caller, None).unwrap(),
            None,
            "a red run is not green"
        );
        store
            .finish_bounded_qa(&work[1..2], green_job, &first, true, &run, None, now)
            .unwrap();
        let green = store
            .rolling_qa_green_for_agent(caller, None)
            .unwrap()
            .unwrap();
        assert_eq!(
            (green.sha.as_str(), green.job_id),
            (first.as_str(), Some(green_job))
        );
        // A later passing run on a newer snapshot replaces it.
        let (store, work) = fixture_owned(
            &["gate_timing=selection=bounded selected=400 reached=7613"; 2],
            Some(caller),
        );
        store
            .finish_bounded_qa(&work[..1], green_job, &first, true, &run, None, now)
            .unwrap();
        store
            .finish_bounded_qa(&work[1..2], newer_job, &second, true, &run, None, now)
            .unwrap();
        let green = store
            .rolling_qa_green_for_agent(caller, None)
            .unwrap()
            .unwrap();
        assert_eq!(
            (green.sha.as_str(), green.job_id),
            (second.as_str(), Some(newer_job))
        );
        assert_eq!(
            store
                .rolling_qa_green_for_agent(Uuid::new_v4(), None)
                .unwrap(),
            None,
            "a session that owns none of the entries reads nothing"
        );
    }
}

#[rsid_store_ext::store_ext(BoundedQaStore)]
impl Store {
    /// #9191: the newest red full-library QA receipt is untracked only if no Issue of its own exists, no owner covers its tests and no pass proves it.
    pub fn untracked_red_bounded_qa(
        &self,
        project: Option<Uuid>,
    ) -> Result<Option<(String, DateTime<Utc>)>> {
        self.untracked_red_bounded_qa_in(project.as_ref().map(std::slice::from_ref))
    }

    /// [`Self::untracked_red_bounded_qa`] narrowed to a set of projects
    /// (#2788): `None` = every project, `Some(&[])` = none, so a receipt of a
    /// project outside the set is never the newest one considered.
    pub fn untracked_red_bounded_qa_in(
        &self,
        projects: Option<&[Uuid]>,
    ) -> Result<Option<(String, DateTime<Utc>)>> {
        let projects_json = projects
            .map(|set| serde_json::to_string(&set.iter().map(Uuid::to_string).collect::<Vec<_>>()))
            .transpose()?;
        let newest = self
            .conn
            .query_row(NEWEST_QA_RECEIPT_IN_SQL, params![projects_json], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<i64>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<String>>(8)?,
                ))
            })
            .optional()?;
        let Some((at, passed, sha, issue, entry_project, tests, total, job, published)) = newest
        else {
            return Ok(None);
        };
        let (Ok(finished_at), Some(sha)) = (DateTime::parse_from_rfc3339(&at), sha) else {
            return Ok(None);
        };
        if passed != 0 {
            return Ok(None);
        }
        let finished_at = finished_at.with_timezone(&Utc);
        let project = entry_project.and_then(|text| Uuid::parse_str(&text).ok());
        if let (Some(number), Some(project)) =
            (issue.and_then(|number| u32::try_from(number).ok()), project)
            && self.issue_status_by_number(project, number)?.is_some()
        {
            return Ok(None);
        }
        // #9191: the receipt names no Issue that exists. The red is still tracked
        // when each failing test has another owner (hub #3083).
        let failing: Vec<String> = tests
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default();
        let complete = !failing.is_empty()
            && total.is_none_or(|total| usize::try_from(total).is_ok_and(|n| n <= failing.len()));
        if let (true, Some(project)) = (complete, project)
            && self.every_failing_test_owned(project, &failing, job.as_deref(), finished_at)?
        {
            return Ok(None);
        }
        // #9139: a full pass on this commit or one that contains it proves it, whichever run finished first.
        if let Some(project) = project
            && Self::proving_pass(&self.conn, project, &sha, published.as_deref())?.is_some()
        {
            return Ok(None);
        }
        Ok(Some((sha, finished_at)))
    }

    /// Hub #3083: whether each of `failing` (a red QA receipt's tests, whole
    /// names) is owned in `project`: listed by an open (`Open`/`InProgress`,
    /// unarchived) Issue's `Failing tests:` or `Test:` line, the format
    /// `fixes_issue` and the #3054 union already read, or claimed in
    /// `fixes_test` by a published queue entry that finished at or after the
    /// run was dispatched (the gate refuses a claim that is still red, so a
    /// publication after dispatch is a fix the tested snapshot cannot carry).
    /// Free prose is never read.
    fn every_failing_test_owned(
        &self,
        project: Uuid,
        failing: &[String],
        job_id: Option<&str>,
        finished_at: DateTime<Utc>,
    ) -> Result<bool> {
        let project_text = project.to_string();
        let mut owned: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut bodies = self.conn.prepare(
            "SELECT body FROM issues
             WHERE project_id=?1 AND status IN ('Open','InProgress') AND archived_at IS NULL
               AND (instr(body,'Failing tests:')>0 OR instr(body,'Test:')>0)",
        )?;
        for body in bodies.query_map([&project_text], |row| row.get::<_, String>(0))? {
            owned.extend(rsi_common::rolling_queue::failing_tests_listed(&body?));
        }
        if failing.iter().all(|name| owned.contains(name)) {
            return Ok(true);
        }
        let dispatched: Option<String> = match job_id {
            Some(job) => self.conn.query_row(
                "SELECT MIN(at) FROM rolling_queue_events
                 WHERE kind='bounded_qa_requested' AND json_extract(detail_json,'$.job_id')=?1",
                [job],
                |row| row.get(0),
            )?,
            None => None,
        };
        let since = dispatched
            .and_then(|at| DateTime::parse_from_rfc3339(&at).ok())
            .map_or(finished_at, |at| at.with_timezone(&Utc));
        let mut entries = self.conn.prepare(
            "SELECT test_filters_json, finished_at FROM rolling_queue_entries
             WHERE project_id=?1 AND state='published' AND finished_at IS NOT NULL
               AND instr(test_filters_json, ?2)>0",
        )?;
        let rows = entries.query_map(
            params![
                project_text,
                rsi_common::rolling_queue::FIX_CLAIM_FILTER_PREFIX
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )?;
        for row in rows {
            let (filters, published) = row?;
            let after = DateTime::parse_from_rfc3339(&published)
                .is_ok_and(|at| at.with_timezone(&Utc) >= since);
            if after && let Ok(stored) = serde_json::from_str::<Vec<String>>(&filters) {
                owned.extend(rsi_common::rolling_queue::split_fix_claims(stored).1);
            }
        }
        Ok(failing.iter().all(|name| owned.contains(name)))
    }

    /// An overdue receipt reports a coverage gap without retiring it. Once
    /// admission recovers the same pending landing is still dispatched.
    pub fn report_bounded_qa_overdue(
        &self,
        landing: &BoundedQaLanding,
        new_issue: &NewIssue,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM rolling_queue_events WHERE entry_id=?1 AND kind='bounded_qa_overdue')",
            [landing.entry.id.to_string()], |row| row.get(0),
        )?;
        if !exists {
            let issue = Self::idempotent_issue_in_tx(
                &tx,
                Uuid::new_v5(&landing.entry.id, b"bounded-library-qa-overdue"),
                new_issue,
                IssueWriteActor::System {
                    label: "rsi:bounded-library-qa".into(),
                },
            )?
            .issue
            .display_number;
            record_event(
                &tx,
                landing.batch_id,
                "bounded_qa_overdue",
                Some(landing.entry.id),
                Some(serde_json::json!({"issue":issue})),
                now,
            )?;
            // #2770: the overdue coverage gap is a `qa` Issue too, so the live
            // manager seat hears of it like a red or incomplete run (the
            // receipt above makes this once per landing; the notice subject
            // is the Issue, so a replay adds nothing).
            if let Some(project) = landing.project_id {
                self.record_qa_issue_notice_in_tx(
                    project,
                    &QaIssueNotice {
                        issue_number: issue,
                        title: new_issue.title.clone(),
                        outcome: "coverage_incomplete",
                        rolling_sha: landing.entry.source_commit.clone(),
                        failing_tests: Vec::new(),
                    },
                )?;
            }
            issue_write_before_commit()?;
        }
        tx.commit()?;
        Ok(())
    }
    /// #3733: a pending, unbound `landing` that the project's latest passing
    /// full-library run (`green`) already covers is settled from that run
    /// instead of owing another one. The caller proves the ancestry (git); this
    /// writes one `bounded_qa_finished` receipt (`passed`, `credited`) that
    /// carries the green run's SHA, job and original pass time, so
    /// `qa_green` and its age do not move. A coverage-incomplete overdue Issue
    /// already filed for the landing is closed with that evidence. Idempotent:
    /// a landing that already has a finished receipt is left alone. Returns
    /// whether a receipt was written.
    pub fn credit_bounded_qa_green(
        &self,
        landing: &BoundedQaLanding,
        green: &rsi_common::rolling_queue::RollingQaGreenV1,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let at =
            DateTime::parse_from_rfc3339(&green.passed_at).map_or(now, |at| at.with_timezone(&Utc));
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let finished: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM rolling_queue_events
             WHERE entry_id=?1 AND kind='bounded_qa_finished')",
            [landing.entry.id.to_string()],
            |row| row.get(0),
        )?;
        if finished {
            return Ok(false);
        }
        record_event(
            &tx,
            landing.batch_id,
            "bounded_qa_finished",
            Some(landing.entry.id),
            Some(serde_json::json!({
                "job_id": green.job_id,
                "sha": green.sha,
                "passed": true,
                "credited": true,
                "issue": serde_json::Value::Null,
                "exit_code": 0,
                "failing_tests": Vec::<String>::new(),
                "failing_tests_total": 0,
                "landings": [landing.entry.id.to_string()],
            })),
            at,
        )?;
        // The overdue Issue (if one was filed before the green run covered
        // the landing) is stale: close it in the receipt's transaction
        // (#7002), so a failed close rolls the receipt back for the next pass.
        let closed_in = if let Some((project, issue)) = Self::open_overdue_issue_tx(&tx, landing)? {
            Self::close_overdue_issue_tx(&tx, project, issue.id)?;
            Some(project)
        } else {
            None
        };
        issue_write_before_commit()?;
        match closed_in {
            Some(project) => tx.commit_noting_issue_board(project)?,
            None => tx.commit()?,
        }
        Ok(true)
    }

    /// #6935: retire a pending, unbound `landing` that no run can cover
    /// (`reason`, e.g. [`BOUNDED_QA_NEVER_COVERABLE`], with the caller's git
    /// `evidence`). One `bounded_qa_retired` receipt; the landing leaves the
    /// pending set. It is not a `bounded_qa_finished` receipt: it passes no
    /// run, so `qa_green`, the per-SHA QA reads and the escape set never read
    /// it, and it files no Issue. Idempotent: a landing already retired or
    /// finished is left alone. Returns whether a receipt was written.
    ///
    /// #6993: a coverage-incomplete overdue Issue already filed for the
    /// landing names an obligation that no longer exists and that no run will
    /// ever settle. In the receipt's transaction its body gains one section
    /// naming the receipt (id, reason, source, landed and rolling SHAs); the
    /// Issue is then closed, as [`Self::credit_bounded_qa_green`] closes it
    /// for a credited landing.
    pub fn retire_bounded_qa(
        &self,
        landing: &BoundedQaLanding,
        reason: &str,
        evidence: serde_json::Value,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let settled: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM rolling_queue_events
             WHERE entry_id=?1 AND kind IN ('bounded_qa_finished','bounded_qa_retired'))",
            [landing.entry.id.to_string()],
            |row| row.get(0),
        )?;
        if settled {
            return Ok(false);
        }
        record_event(
            &tx,
            landing.batch_id,
            "bounded_qa_retired",
            Some(landing.entry.id),
            Some(serde_json::json!({
                "reason": reason,
                "evidence": evidence,
            })),
            now,
        )?;
        let receipt = tx.last_insert_rowid();
        // #7002: the body note and the close share the receipt's transaction,
        // so a failed close rolls the receipt back and the next pass retires
        // and closes again; no retired landing keeps an open overdue Issue.
        let closed_in = if let Some((project, issue)) = Self::open_overdue_issue_tx(&tx, landing)? {
            // A body with no room left is skipped: the receipt is the record.
            let section = retirement_section(landing, reason, receipt, &evidence, now);
            Self::append_issue_body_as_system_tx(&tx, &issue, &section, QA_ACTOR_LABEL)?;
            Self::close_overdue_issue_tx(&tx, project, issue.id)?;
            Some(project)
        } else {
            None
        };
        issue_write_before_commit()?;
        match closed_in {
            Some(project) => tx.commit_noting_issue_board(project)?,
            None => tx.commit()?,
        }
        Ok(true)
    }

    /// #7002: the landing's coverage-incomplete overdue Issue when it is still
    /// open (not archived, not terminal), with its project.
    fn open_overdue_issue_tx(
        tx: &Transaction<'_>,
        landing: &BoundedQaLanding,
    ) -> Result<Option<(Uuid, rsi_common::types::Issue)>> {
        let Some(project) = landing.project_id else {
            return Ok(None);
        };
        let overdue = Uuid::new_v5(&landing.entry.id, b"bounded-library-qa-overdue");
        Ok(Self::get_issue_in_project_tx(tx, project, overdue)?
            .filter(|issue| {
                issue.archived_at.is_none()
                    && matches!(
                        issue.status,
                        rsi_common::types::IssueStatus::Open
                            | rsi_common::types::IssueStatus::InProgress
                    )
            })
            .map(|issue| (project, issue)))
    }

    /// #7002: close the overdue Issue `id` inside the caller's transaction.
    fn close_overdue_issue_tx(tx: &Transaction<'_>, project: Uuid, id: Uuid) -> Result<()> {
        Self::update_issue_status_tx(
            tx,
            Some(project),
            id,
            rsi_common::types::IssueStatus::Closed,
            &IssueWriteActor::System {
                label: QA_ACTOR_LABEL.into(),
            },
        )?;
        Ok(())
    }

    /// #4231: the project's newest published queue entries (newest first, at
    /// most `limit`), in the shape the QA loop reads, for anchoring a cloud
    /// QA pass. QA fields (`job_id`, `qa_sha`, ...) are left empty.
    pub fn published_entries_for_project(
        &self,
        project: Uuid,
        limit: usize,
    ) -> Result<Vec<BoundedQaLanding>> {
        self.published_entries(project, limit, false, None)
    }

    /// Published entries since an optional timestamp, including legacy entries
    /// without a batch. A missing timestamp retains the full history.
    pub fn published_entries_since_for_project(
        &self,
        project: Uuid,
        since: Option<&str>,
    ) -> Result<Vec<BoundedQaLanding>> {
        self.published_entries(project, usize::MAX, true, since)
    }

    fn published_entries(
        &self,
        project: Uuid,
        limit: usize,
        include_unbatched: bool,
        since: Option<&str>,
    ) -> Result<Vec<BoundedQaLanding>> {
        let mut statement = self.conn.prepare(PUBLISHED_ENTRIES_SQL)?;
        let rows = statement.query_map(
            params![
                project.to_string(),
                i64::try_from(limit).unwrap_or(i64::MAX),
                include_unbatched,
                since
            ],
            |row| {
                let entry = map_entry(row)?;
                Ok(BoundedQaLanding {
                    entry: entry.entry,
                    batch_id: entry.batch_id.unwrap_or_else(Uuid::nil),
                    project_id: entry.project_id.as_deref().map(parse_uuid).transpose()?,
                    repo_path: entry.repo_path,
                    job_id: None,
                    qa_sha: None,
                    placement: None,
                    requested_at: None,
                    intent: None,
                })
            },
        )?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// #4231: record a GREEN `cloud_sweep` full-library verdict for `sha` as
    /// the project's QA pass, exactly like a hub run's: one passing
    /// `bounded_qa_finished` receipt (`ran_on: cloud`, the sweep's job id and
    /// `sha`, recorded at `passed_at`) on `anchor`, a published entry `sha`
    /// contains. `qa_green` reads it; the loop then credits every pending
    /// landing the SHA covers (#3733). The caller proves the ancestry (git).
    /// Idempotent per anchor and job: returns whether a receipt was written.
    pub fn record_cloud_qa_green(
        &self,
        anchor: &BoundedQaLanding,
        job_id: Uuid,
        sha: &str,
        log_path: &str,
        passed_at: DateTime<Utc>,
    ) -> Result<bool> {
        self.record_cloud_qa_green_through(anchor, job_id, sha, log_path, passed_at, None)
    }

    // #9139: a cloud sweep names the newest publication stamp of every published entry its sha contains (the anchor may be older than a landing a running QA is bound to); None uses the anchor's own.
    pub fn record_cloud_qa_green_through(
        &self,
        anchor: &BoundedQaLanding,
        job_id: Uuid,
        sha: &str,
        log_path: &str,
        passed_at: DateTime<Utc>,
        published_through: Option<&str>,
    ) -> Result<bool> {
        let published_through = published_through.or(anchor.entry.finished_at.as_deref());
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let recorded: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM rolling_queue_events
             WHERE entry_id=?1 AND kind='bounded_qa_finished'
               AND json_extract(detail_json,'$.job_id')=?2)",
            params![anchor.entry.id.to_string(), job_id.to_string()],
            |row| row.get(0),
        )?;
        if recorded {
            return Ok(false);
        }
        let placement = BoundedQaPlacement::Cloud {
            reason: CLOUD_SWEEP_SUBMITTED.into(),
        };
        record_event(
            &tx,
            anchor.batch_id,
            "bounded_qa_finished",
            Some(anchor.entry.id),
            Some(with_placement(
                serde_json::json!({
                    "job_id": job_id,
                    "sha": sha,
                    "passed": true,
                    "issue": serde_json::Value::Null,
                    "exit_code": 0,
                    "failing_tests": Vec::<String>::new(),
                    "failing_tests_total": 0,
                    "log_path": log_path,
                    "landings": [anchor.entry.id.to_string()],
                    "published_through": published_through,
                }),
                Some(&placement),
            )?),
            passed_at,
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// #2112: record that each published `entries` member owes the async
    /// full-library run (`reason` names why, e.g. `derived_filters`). The
    /// queue writes it before the members settle, so a crash in between keeps
    /// the obligation; a member that never publishes is never discovered.
    pub fn oblige_bounded_qa(
        &self,
        batch_id: Uuid,
        entries: &[Uuid],
        reason: &str,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        for entry in entries {
            let exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM rolling_queue_events
                 WHERE entry_id=?1 AND kind='bounded_qa_obliged')",
                [entry.to_string()],
                |row| row.get(0),
            )?;
            if !exists {
                record_event(
                    &tx,
                    batch_id,
                    "bounded_qa_obliged",
                    Some(*entry),
                    Some(serde_json::json!({ "reason": reason })),
                    now,
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// #2394: record why a pending, unbound landing is not being started
    /// (`reason` is a stable code: `deploy_drain`, `host_load`,
    /// `min_interval`). One `bounded_qa_held` receipt per change of reason
    /// since the landing's last receipt, so a stall is audited as a typed
    /// cause instead of looking like silence; a run dispatched or deferred in
    /// between starts a new record. Returns whether a receipt was written.
    pub fn note_bounded_qa_hold(
        &self,
        landing: &BoundedQaLanding,
        reason: &str,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let latest: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT kind, json_extract(detail_json,'$.reason') FROM rolling_queue_events
                 WHERE entry_id=?1 AND kind IN
                   ('bounded_qa_held','bounded_qa_requested','bounded_qa_capacity_deferred')
                 ORDER BY id DESC LIMIT 1",
                [landing.entry.id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let same = latest.is_some_and(|(kind, held)| {
            kind == "bounded_qa_held" && held.as_deref() == Some(reason)
        });
        if !same {
            record_event(
                &tx,
                landing.batch_id,
                "bounded_qa_held",
                Some(landing.entry.id),
                Some(serde_json::json!({"reason": reason})),
                now,
            )?;
        }
        tx.commit()?;
        Ok(!same)
    }

    /// #6611: since when `entry` has been held for `reason`: the time of its
    /// newest `bounded_qa_held` receipt when that receipt names `reason` and
    /// no run was dispatched or deferred after it (the same read
    /// [`Self::note_bounded_qa_hold`] dedupes on, so the time is when the
    /// hold began). A wait bounded from it survives a daemon restart.
    pub fn bounded_qa_held_since(
        &self,
        entry: Uuid,
        reason: &str,
    ) -> Result<Option<DateTime<Utc>>> {
        let latest: Option<(String, Option<String>, String)> = self
            .conn
            .query_row(
                "SELECT kind, json_extract(detail_json,'$.reason'), at FROM rolling_queue_events
                 WHERE entry_id=?1 AND kind IN
                   ('bounded_qa_held','bounded_qa_requested','bounded_qa_capacity_deferred')
                 ORDER BY id DESC LIMIT 1",
                [entry.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        latest
            .filter(|(kind, held, _)| kind == "bounded_qa_held" && held.as_deref() == Some(reason))
            .map(|(_, _, at)| {
                DateTime::parse_from_rfc3339(&at)
                    .map(|at| at.with_timezone(&Utc))
                    .map_err(|e| DaemonError::Store(format!("bounded QA hold time: {e}")))
            })
            .transpose()
    }

    /// #2112: when the newest full-library run for `project`'s landings was
    /// dispatched (its first `bounded_qa_requested` receipt), so the next
    /// start can wait out the operator's minimum interval. A run a deploy
    /// stopped (`deploy_preempted`, #2149) ran no tests and does not count
    /// (#2394): the next start does not wait out an interval for it. Nor does
    /// a cloud route attempt that ended without a verdict (`cloud_refused`,
    /// #4231): its hub fallback starts at once.
    pub fn last_bounded_qa_dispatch(&self, project: Option<Uuid>) -> Result<Option<DateTime<Utc>>> {
        let at: Option<String> = self
            .conn
            .query_row(
                "SELECT ev.at FROM rolling_queue_events ev
                 JOIN rolling_queue_entries e ON e.id=ev.entry_id
                 WHERE ev.kind='bounded_qa_requested' AND e.project_id IS ?1
                   AND NOT EXISTS (
                     SELECT 1 FROM rolling_queue_events d
                     WHERE d.entry_id=ev.entry_id AND d.kind='bounded_qa_capacity_deferred'
                       AND json_extract(d.detail_json,'$.job_id')=json_extract(ev.detail_json,'$.job_id')
                       AND json_extract(d.detail_json,'$.refusal') IN ('deploy_preempted','cloud_refused','no_verdict_retry'))
                 ORDER BY ev.id DESC LIMIT 1",
                [project.map(|id| id.to_string())],
                |row| row.get(0),
            )
            .optional()?;
        at.map(|text| {
            DateTime::parse_from_rfc3339(&text)
                .map(|at| at.with_timezone(&Utc))
                .map_err(|e| DaemonError::Store(format!("bounded QA dispatch time: {e}")))
        })
        .transpose()
    }

    /// Published bounded gates remain discoverable after a daemon restart,
    /// including the interval between publication and QA dispatch. Finished
    /// obligations have a separate receipt; nothing rewrites the gate outcome.
    pub fn bounded_qa_landings(&self) -> Result<Vec<BoundedQaLanding>> {
        let mut stmt = self.conn.prepare(&bounded_qa_landings_sql())?;
        let rows = stmt.query_map([], |row| {
            let entry = map_entry(row)?;
            // These columns follow ENTRY_COLUMNS; resolve their aliases so an
            // entry field cannot shift the QA request/dispatch decoders.
            let json_column = |name: &str| -> rusqlite::Result<Option<serde_json::Value>> {
                let column = row.as_ref().column_index(name)?;
                let text: Option<String> = row.get(column)?;
                text.map(|text| {
                    serde_json::from_str::<serde_json::Value>(&text).map_err(|e| {
                        rusqlite::Error::FromSqlConversionFailure(
                            column,
                            rusqlite::types::Type::Text,
                            Box::new(e),
                        )
                    })
                })
                .transpose()
            };
            let detail = json_column("qa_request_json")?;
            let dispatch = json_column("qa_dispatch_json")?;
            let dispatch_column = row.as_ref().column_index("qa_dispatch_json")?;
            let job = detail
                .as_ref()
                .and_then(|d| d.get("job_id"))
                .and_then(serde_json::Value::as_str);
            let sha = detail
                .as_ref()
                .and_then(|d| d.get("sha"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            // #2120: receipts written before placement existed carry no
            // `ran_on`; they are hub jobs and parse as `None`.
            let placement = detail
                .as_ref()
                .filter(|d| d.get("ran_on").is_some())
                .and_then(|d| serde_json::from_value::<BoundedQaPlacement>(d.clone()).ok());
            let requested_at = detail
                .as_ref()
                .and_then(|d| d.get("requested_at"))
                .and_then(serde_json::Value::as_str)
                .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
                .map(|at| at.with_timezone(&Utc));
            // #2155: the latest dispatch record names a pending intent only
            // while no binding exists and it was not withdrawn.
            let intent = match (&detail, &dispatch) {
                (None, Some(dispatch))
                    if dispatch.get("state").and_then(serde_json::Value::as_str)
                        == Some("dispatching") =>
                {
                    let text = |key: &str| {
                        dispatch
                            .get(key)
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned)
                    };
                    let invalid = |what: &str| {
                        rusqlite::Error::FromSqlConversionFailure(
                            dispatch_column,
                            rusqlite::types::Type::Text,
                            what.to_owned().into(),
                        )
                    };
                    Some(BoundedQaIntent {
                        run_id: parse_uuid(&text("run_id").ok_or_else(|| invalid("run_id"))?)?,
                        sha: text("sha").ok_or_else(|| invalid("sha"))?,
                        peer_id: parse_uuid(&text("peer_id").ok_or_else(|| invalid("peer_id"))?)?,
                        peer_label: text("peer_label").ok_or_else(|| invalid("peer_label"))?,
                    })
                }
                _ => None,
            };
            Ok(BoundedQaLanding {
                entry: entry.entry,
                batch_id: entry.batch_id.expect("query excludes NULL batch"),
                project_id: entry.project_id.as_deref().map(parse_uuid).transpose()?,
                repo_path: entry.repo_path,
                job_id: job.map(parse_uuid).transpose()?,
                qa_sha: sha,
                placement,
                requested_at,
                intent,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// #2155: durably record, before the hub sends a satellite start, which
    /// peer it is about to start `run_id` of `sha` on for these `landings`.
    /// The satellite may accept the start and the hub stop before it records
    /// the binding; the next pass finds this record and reconciles that exact
    /// peer and run id instead of placing the obligation again. Append-only:
    /// each attempt adds one record per landing.
    pub fn begin_bounded_qa_dispatch(
        &self,
        landings: &[BoundedQaLanding],
        run_id: Uuid,
        sha: &str,
        peer_id: Uuid,
        peer_label: &str,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let covered: Vec<String> = landings.iter().map(|l| l.entry.id.to_string()).collect();
        let detail = serde_json::json!({
            "state": "dispatching",
            "run_id": run_id,
            "sha": sha,
            "peer_id": peer_id,
            "peer_label": peer_label,
            "landings": covered,
        });
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        for landing in landings {
            // A capacity deferral (#2149) retires the earlier request and
            // intent: the landing may be dispatched anew.
            let settled: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM rolling_queue_events
                 WHERE entry_id=?1 AND (kind='bounded_qa_finished'
                   OR (kind='bounded_qa_requested'
                       AND id > COALESCE((SELECT MAX(id) FROM rolling_queue_events
                           WHERE entry_id=?1 AND kind='bounded_qa_capacity_deferred'), 0))))",
                [landing.entry.id.to_string()],
                |row| row.get(0),
            )?;
            if settled {
                return Err(DaemonError::Store(format!(
                    "bounded QA landing {} is already bound; it is not dispatched again",
                    landing.entry.id
                )));
            }
            record_event(
                &tx,
                landing.batch_id,
                "bounded_qa_dispatching",
                Some(landing.entry.id),
                Some(detail.clone()),
                now,
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// #2155: the satellite answered `run_id`'s start with a refusal that
    /// proves it started nothing, so the recorded intent no longer holds the
    /// obligation and it may be placed on the next peer or the hub.
    pub fn withdraw_bounded_qa_dispatch(
        &self,
        landings: &[BoundedQaLanding],
        run_id: Uuid,
        peer_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let detail = serde_json::json!({
            "state": "withdrawn",
            "run_id": run_id,
            "peer_id": peer_id,
        });
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        for landing in landings {
            record_event(
                &tx,
                landing.batch_id,
                "bounded_qa_dispatch_withdrawn",
                Some(landing.entry.id),
                Some(detail.clone()),
                now,
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Bind all verified ancestors to one full run atomically. Retrying after
    /// a crash between job submission and this write uses the same job key.
    /// Each receipt names every landing the run covers (#2112) and where the
    /// run executes (#2120: `ran_on` hub with its reason, or the satellite).
    pub fn request_bounded_qa(
        &self,
        landings: &[BoundedQaLanding],
        job_id: Uuid,
        sha: &str,
        placement: &BoundedQaPlacement,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let covered: Vec<String> = landings.iter().map(|l| l.entry.id.to_string()).collect();
        let detail = with_placement(
            serde_json::json!({
                "job_id": job_id,
                "sha": sha,
                "landings": covered,
                "requested_at": stamp(now),
            }),
            Some(placement),
        )?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        for landing in landings {
            // A capacity deferral (#2149) retires the earlier request: the
            // landing may bind a new run.
            let exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM rolling_queue_events
                 WHERE entry_id=?1 AND kind='bounded_qa_requested'
                   AND id > COALESCE((SELECT MAX(id) FROM rolling_queue_events
                       WHERE entry_id=?1 AND kind='bounded_qa_capacity_deferred'), 0))",
                [landing.entry.id.to_string()],
                |row| row.get(0),
            )?;
            if !exists {
                record_event(
                    &tx,
                    landing.batch_id,
                    "bounded_qa_requested",
                    Some(landing.entry.id),
                    Some(detail.clone()),
                    now,
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// #2232: whether `job_id` is the job some automatic full-library QA
    /// obligation was bound to (a `bounded_qa_requested` receipt names it).
    /// The binding is the daemon's own record, so no caller can claim or shed
    /// it through a job name or parameters: it marks the job as a daemon-owned
    /// obligation whatever session the job row is attributed to.
    pub fn bounded_qa_job_bound(&self, job_id: Uuid) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM rolling_queue_events
             WHERE kind='bounded_qa_requested' AND json_extract(detail_json,'$.job_id')=?1)",
            [job_id.to_string()],
            |row| row.get(0),
        )?)
    }

    /// #4231: the refusal code and job of `entry`'s newest
    /// `bounded_qa_capacity_deferred` receipt, if it has one. The QA route
    /// reads it to send the attempt after a refused cloud run to the hub.
    pub fn last_bounded_qa_deferral(&self, entry: Uuid) -> Result<Option<(String, Option<Uuid>)>> {
        self.last_bounded_qa_deferral_among(&[entry])
    }

    /// #6935: the refusal code and job of the newest
    /// `bounded_qa_capacity_deferred` receipt of any of `entries`. A deferral
    /// is written on the landings a run was bound to, and a start's anchor
    /// need not be one of them, so the QA route reads the anchor and its
    /// cohort together (as the attempt count does).
    pub fn last_bounded_qa_deferral_among(
        &self,
        entries: &[Uuid],
    ) -> Result<Option<(String, Option<Uuid>)>> {
        let ids = serde_json::to_string(&entries.iter().map(Uuid::to_string).collect::<Vec<_>>())?;
        let found: Option<(Option<String>, Option<String>)> = self
            .conn
            .query_row(
                "SELECT json_extract(detail_json,'$.refusal'), json_extract(detail_json,'$.job_id')
                 FROM rolling_queue_events
                 WHERE kind='bounded_qa_capacity_deferred'
                   AND entry_id IN (SELECT value FROM json_each(?1))
                 ORDER BY id DESC LIMIT 1",
                [ids],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        Ok(found.and_then(|(refusal, job)| {
            Some((refusal?, job.and_then(|job| Uuid::parse_str(&job).ok())))
        }))
    }

    /// #2149: how many runs for `entry` ended on capacity (a deferral receipt
    /// each). A new run for the same anchor needs a distinct job identity.
    pub fn bounded_qa_capacity_deferrals(&self, entry: Uuid) -> Result<u32> {
        let count: i64 = self.conn.query_row(
            "SELECT count(*) FROM rolling_queue_events
             WHERE entry_id=?1 AND kind='bounded_qa_capacity_deferred'",
            [entry.to_string()],
            |row| row.get(0),
        )?;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }

    // #9167: whether every named failure of the run is only suspected of load, so the run gave no verdict.
    fn load_only_run(run: &BoundedQaRun) -> bool {
        run.failing_tests_omitted == 0
            && !run.failing_tests.is_empty()
            && run
                .failing_tests
                .iter()
                .all(|test| run.load_suspected.contains(test))
    }

    // #9167: distinct full runs since `since`, newest first, at most `limit`: (host, minutes from dispatch to receipt, terminal or "none"; "no_verdict" for a run repeated elsewhere or red on load alone).
    pub fn bounded_qa_host_runs(
        &self,
        since: DateTime<Utc>,
        limit: u32,
    ) -> Result<Vec<(String, Option<i64>, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT f.detail_json, f.at,
                    (SELECT r.at FROM rolling_queue_events r
                      WHERE r.entry_id=f.entry_id AND r.kind='bounded_qa_requested'
                        AND json_extract(r.detail_json,'$.job_id')=json_extract(f.detail_json,'$.job_id')
                      ORDER BY r.id DESC LIMIT 1)
             FROM rolling_queue_events f
             WHERE f.id >= COALESCE((SELECT MIN(id) FROM rolling_queue_events
                                      WHERE at >= ?1
                                        AND (kind='bounded_qa_finished'
                                             OR (kind='bounded_qa_capacity_deferred'
                                                 AND json_extract(detail_json,'$.refusal')=?2))),
                                    (SELECT COALESCE(MAX(id),0) FROM rolling_queue_events) - 50000)
               AND f.at >= ?1
               AND (f.kind='bounded_qa_finished'
                    OR (f.kind='bounded_qa_capacity_deferred'
                        AND json_extract(f.detail_json,'$.refusal')=?2))
             ORDER BY f.id DESC",
        )?;
        let rows = stmt.query_map(params![stamp(since), NO_VERDICT_RETRY], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?;
        let parse = |text: &str| {
            DateTime::parse_from_rfc3339(text)
                .ok()
                .map(|at| at.with_timezone(&Utc))
        };
        let mut seen = std::collections::HashSet::new();
        let mut runs = Vec::new();
        for row in rows {
            if runs.len() >= limit as usize {
                break;
            }
            let (detail, at, requested) = row?;
            let Some(detail) =
                detail.and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            else {
                continue;
            };
            let Some(host) = host_key(&detail) else {
                continue;
            };
            let job = detail.get("job_id").and_then(serde_json::Value::as_str);
            if job.is_some_and(|job| !seen.insert(job.to_owned())) {
                continue;
            }
            let minutes = parse(&at)
                .zip(requested.as_deref().and_then(parse))
                .map(|(done, started)| done.signed_duration_since(started).num_minutes());
            let stored = detail
                .get("terminal")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("none");
            let repeated =
                detail.get("refusal").and_then(serde_json::Value::as_str) == Some(NO_VERDICT_RETRY);
            let load_only = detail
                .get("load_only")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let terminal = if stored == "finished" && (repeated || load_only) {
                "no_verdict"
            } else {
                stored
            };
            runs.push((host, minutes, terminal.to_owned()));
        }
        Ok(runs)
    }

    // #9167: the host of the run that gave no verdict for `sha` and was repeated elsewhere; `None` while the commit's one retry is unused.
    pub fn bounded_qa_no_verdict_retry(
        &self,
        entries: &[Uuid],
        sha: &str,
    ) -> Result<Option<String>> {
        Ok(self
            .newest_no_verdict(entries, Some(sha))?
            .map(|detail| host_key(&detail).unwrap_or_else(|| "unknown".to_owned())))
    }

    /// #2149: a run that ended on capacity (`refusal` is `job_admission_timed_out`
    /// or `job_start_timed_out`: it never ran tests) files no Issue and
    /// finishes nothing. Each covered landing gets one
    /// `bounded_qa_capacity_deferred` receipt naming every landing, and goes
    /// back to pending, unbound, to join the next coalesced attempt (which
    /// still waits out the operator's minimum interval). A replay for the same
    /// run adds nothing. The overdue rule keeps counting from publication.
    ///
    /// #6887: "the same run" is the same binding. A landing bound to `job_id`
    /// again after its deferral (an idempotent submit handed the finished job
    /// back) is deferred again: a deferral older than the newest
    /// `bounded_qa_requested` receipt naming that job no longer releases it,
    /// and skipping the write would leave it bound to that job, settled on
    /// every tick. A late deferral of a job the landing has since moved past
    /// still adds nothing.
    pub fn defer_bounded_qa(
        &self,
        landings: &[BoundedQaLanding],
        job_id: Uuid,
        sha: &str,
        refusal: &str,
        run: &BoundedQaRun,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let covered: Vec<String> = landings.iter().map(|l| l.entry.id.to_string()).collect();
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        for landing in landings {
            let exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM rolling_queue_events
                 WHERE entry_id=?1 AND kind='bounded_qa_capacity_deferred'
                   AND json_extract(detail_json,'$.job_id')=?2
                   AND id > COALESCE((SELECT MAX(id) FROM rolling_queue_events
                       WHERE entry_id=?1 AND kind='bounded_qa_requested'
                         AND json_extract(detail_json,'$.job_id')=?2), 0))",
                params![landing.entry.id.to_string(), job_id.to_string()],
                |row| row.get(0),
            )?;
            if !exists {
                record_event(
                    &tx,
                    landing.batch_id,
                    "bounded_qa_capacity_deferred",
                    Some(landing.entry.id),
                    Some(with_placement(
                        serde_json::json!({
                            "job_id": job_id,
                            "sha": sha,
                            "refusal": refusal,
                            "exit_code": run.exit_code,
                            "log_path": run.log_path,
                            "landings": covered,
                            "terminal": (refusal == NO_VERDICT_RETRY)
                                .then(|| run.terminal.map(BoundedQaTerminal::as_str)),
                            "load_only": Self::load_only_run(run),
                            "failing_tests": (refusal == NO_VERDICT_RETRY).then(|| {
                                run.failing_tests
                                    .iter()
                                    .take(RECEIPT_MAX_FAILING_TESTS)
                                    .collect::<Vec<_>>()
                            }),
                            "failing_tests_total": run.failing_tests.len()
                                + run.failing_tests_omitted as usize,
                            "load_suspected": (refusal == NO_VERDICT_RETRY).then(|| {
                                run.load_suspected
                                    .iter()
                                    .take(RECEIPT_MAX_FAILING_TESTS)
                                    .collect::<Vec<_>>()
                            }),
                        }),
                        run.placement.as_ref(),
                    )?),
                    now,
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    // #9167: the host of the newest run that gave one of `entries` no verdict, whatever commit it tested, so a host that just gave none is not offered the repeat only because rolling moved on.
    pub fn bounded_qa_no_verdict_host(&self, entries: &[Uuid]) -> Result<Option<String>> {
        Ok(self
            .newest_no_verdict(entries, None)?
            .map(|detail| host_key(&detail).unwrap_or_else(|| "unknown".to_owned())))
    }

    // #9167: the detail of the newest deferral of `entries` for a run without a verdict (of `sha`, or of any commit).
    fn newest_no_verdict(
        &self,
        entries: &[Uuid],
        sha: Option<&str>,
    ) -> Result<Option<serde_json::Value>> {
        let ids = serde_json::to_string(&entries.iter().map(Uuid::to_string).collect::<Vec<_>>())?;
        let found: Option<String> = self
            .conn
            .query_row(
                "SELECT detail_json FROM rolling_queue_events
                 WHERE kind='bounded_qa_capacity_deferred'
                   AND entry_id IN (SELECT value FROM json_each(?1))
                   AND json_extract(detail_json,'$.refusal')=?2
                   AND (?3 IS NULL OR json_extract(detail_json,'$.sha')=?3)
                 ORDER BY id DESC LIMIT 1",
                params![ids, NO_VERDICT_RETRY, sha],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.map(|text| serde_json::from_str(&text).unwrap_or(serde_json::Value::Null)))
    }

    // #9167: the newest run of `entries` that gave no verdict, as its job, commit, what it reported and the landings it covered; `None` when none was recorded.
    pub fn bounded_qa_open_no_verdict(
        &self,
        entries: &[Uuid],
    ) -> Result<Option<(Uuid, String, BoundedQaRun, Vec<Uuid>)>> {
        let Some(detail) = self.newest_no_verdict(entries, None)? else {
            return Ok(None);
        };
        let text = |key: &str| detail.get(key).and_then(serde_json::Value::as_str);
        let (Some(job), Some(sha)) = (
            text("job_id").and_then(|id| Uuid::parse_str(id).ok()),
            text("sha"),
        ) else {
            return Ok(None);
        };
        let names = |key: &str| -> Vec<String> {
            detail
                .get(key)
                .and_then(serde_json::Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(|value| value.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default()
        };
        let failing_tests = names("failing_tests");
        let total = detail
            .get("failing_tests_total")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(failing_tests.len() as u64);
        let terminal = match text("terminal") {
            Some("finished") => Some(BoundedQaTerminal::Finished),
            Some("timed_out") => Some(BoundedQaTerminal::TimedOut),
            Some("cancelled") => Some(BoundedQaTerminal::Cancelled),
            Some("interrupted") => Some(BoundedQaTerminal::Interrupted),
            _ => None,
        };
        let landings = names("landings")
            .iter()
            .filter_map(|id| Uuid::parse_str(id).ok())
            .collect();
        let run = BoundedQaRun {
            placement: serde_json::from_value(detail.clone()).ok(),
            exit_code: detail
                .get("exit_code")
                .and_then(serde_json::Value::as_i64)
                .and_then(|code| i32::try_from(code).ok()),
            log_path: text("log_path").map(str::to_owned),
            failing_tests_omitted: u32::try_from(total.saturating_sub(failing_tests.len() as u64))
                .unwrap_or(u32::MAX),
            terminal,
            load_suspected: names("load_suspected").into_iter().collect(),
            failing_tests,
            ..BoundedQaRun::default()
        };
        Ok(Some((job, sha.to_owned(), run, landings)))
    }

    /// A red/incomplete run files its attributed Issue in the same transaction
    /// as its receipt. Replay cannot lose the Issue or file a duplicate. The
    /// receipt carries `run`'s placement, exit code, failing tests (at most
    /// 50; the Issue names them all), log path and the covered landings.
    #[allow(clippy::too_many_arguments)]
    pub fn finish_bounded_qa(
        &self,
        landings: &[BoundedQaLanding],
        job_id: Uuid,
        sha: &str,
        passed: bool,
        run: &BoundedQaRun,
        new_issue: Option<&NewIssue>,
        now: DateTime<Utc>,
    ) -> Result<Option<i64>> {
        let fixed = |_: &[String]| new_issue.cloned();
        let make: Option<&dyn Fn(&[String]) -> Option<NewIssue>> = new_issue.map(|_| &fixed as _);
        self.finish_bounded_qa_with(landings, job_id, sha, passed, run, make, now)
    }

    /// [`Self::finish_bounded_qa`] where the Issue is built by `make_issue`
    /// from the tests it must name (hub #3054). A red run whose every failing
    /// test an open (`Open` or `InProgress`) `qa` Issue of the project already
    /// lists on a `Failing tests:` or `Test:` line (whole names, never
    /// substrings) files nothing and sends no notice: the run is appended to
    /// each such Issue and the receipt names the first. A run with some tracked
    /// tests files one Issue for the rest only, and appends to the tracking
    /// Issues too. Without an open `qa` Issue naming a test, or for a
    /// `coverage-incomplete` Issue, the full list is filed as before.
    #[allow(clippy::too_many_arguments)]
    pub fn finish_bounded_qa_with(
        &self,
        landings: &[BoundedQaLanding],
        job_id: Uuid,
        sha: &str,
        passed: bool,
        run: &BoundedQaRun,
        make_issue: Option<&dyn Fn(&[String]) -> Option<NewIssue>>,
        now: DateTime<Utc>,
    ) -> Result<Option<i64>> {
        let covered: Vec<String> = landings.iter().map(|l| l.entry.id.to_string()).collect();
        let failing: Vec<&String> = run
            .failing_tests
            .iter()
            .take(RECEIPT_MAX_FAILING_TESTS)
            .collect();
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        // #9139: a red whose commit a passing full run already proves is recorded, never filed.
        let published_through = landings
            .iter()
            .filter_map(|l| l.entry.finished_at.as_deref())
            .max()
            .map(str::to_string);
        let superseded = if passed {
            None
        } else {
            landings
                .first()
                .and_then(|landing| landing.project_id)
                .map(|project| Self::proving_pass(&tx, project, sha, published_through.as_deref()))
                .transpose()?
                .flatten()
        };
        let filing = match (&superseded, make_issue) {
            (None, Some(make)) => {
                Self::file_or_track_qa_red_in_tx(&tx, job_id, sha, run, make, now)?
            }
            _ => None,
        };
        let issue = filing.as_ref().map(|filing| filing.number);
        let flaky_issues = Self::file_or_track_flakes_in_tx(&tx, landings, job_id, sha, run, now)?;
        for landing in landings {
            let exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM rolling_queue_events
                 WHERE entry_id=?1 AND kind='bounded_qa_finished')",
                [landing.entry.id.to_string()],
                |row| row.get(0),
            )?;
            if !exists {
                record_event(
                    &tx,
                    landing.batch_id,
                    "bounded_qa_finished",
                    Some(landing.entry.id),
                    Some(with_placement(
                        serde_json::json!({
                            "job_id": job_id,
                            "sha": sha,
                            "passed": passed,
                            "issue": issue,
                            "tracking_issues": filing.as_ref().map(|filing| &filing.tracking_issues),
                            "exit_code": run.exit_code,
                            "failing_tests": failing,
                            "failing_tests_total": run.failing_tests.len()
                                + run.failing_tests_omitted as usize,
                            "failing_tests_omitted": run.failing_tests_omitted,
                            "terminal": run.terminal.map(BoundedQaTerminal::as_str),
                            "load_only": !passed && Self::load_only_run(run),
                            "isolated_retries": run
                                .isolated_retries
                                .iter()
                                .map(|retry| serde_json::to_value(retry).unwrap_or_default())
                                .collect::<Vec<_>>(),
                            "flaky_tests": run
                                .isolated_retries
                                .iter()
                                .filter(|retry| retry.passed_alone())
                                .map(|retry| retry.test.as_str())
                                .collect::<Vec<_>>(),
                            "flaky_issues": flaky_issues,
                            "log_path": run.log_path,
                            "landings": covered,
                            "superseded_by": superseded,
                            "published_through": published_through,
                        }),
                        run.placement.as_ref(),
                    )?),
                    now,
                )?;
            }
        }
        // #2743/#2771: tell the current manager seat in the same transaction as
        // the Issue and the receipt; a replay of the same settle finds the
        // notice recorded and adds nothing, and a failure loses neither.
        if let (
            Some(QaFiling {
                number,
                filed: Some(filed),
                ..
            }),
            Some(project),
        ) = (filing.as_ref(), landings.first().and_then(|l| l.project_id))
        {
            let new = &filed.issue;
            let notice = QaIssueNotice {
                issue_number: *number,
                title: new.title.clone(),
                outcome: if new
                    .labels
                    .iter()
                    .any(|label| label == "coverage-incomplete")
                {
                    "coverage_incomplete"
                } else if new.labels.iter().any(|label| label == "load-suspected") {
                    "load_suspected"
                } else {
                    "test_red"
                },
                rolling_sha: sha.to_string(),
                failing_tests: filed.tests.clone(),
            };
            self.record_qa_issue_notice_in_tx(project, &notice)?;
        }
        if let (
            Some(QaFiling {
                also: Some((number, filed)),
                ..
            }),
            Some(project),
        ) = (filing.as_ref(), landings.first().and_then(|l| l.project_id))
        {
            let notice = QaIssueNotice {
                issue_number: *number,
                title: filed.issue.title.clone(),
                outcome: "load_suspected",
                rolling_sha: sha.to_string(),
                failing_tests: filed.tests.clone(),
            };
            self.record_qa_issue_notice_in_tx(project, &notice)?;
        }
        issue_write_before_commit()?;
        tx.commit()?;
        Ok(issue)
    }

    // #9425: a failing test that passed when re-run alone is recorded, never dropped: it files (or adds a recurrence to) a P2 `flaky` Issue.
    fn file_or_track_flakes_in_tx(
        tx: &Transaction<'_>,
        landings: &[BoundedQaLanding],
        job_id: Uuid,
        sha: &str,
        run: &BoundedQaRun,
        now: DateTime<Utc>,
    ) -> Result<Vec<i64>> {
        let Some(project) = landings.first().and_then(|l| l.project_id) else {
            return Ok(Vec::new());
        };
        let open = Self::open_labelled_issues_tx(tx, project, "flaky")?;
        let sources = landings
            .iter()
            .map(|l| {
                format!(
                    "- source {} (queue entry {})",
                    l.entry.source_commit, l.entry.id
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let stamp = now.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        let mut numbers = Vec::new();
        for retry in run.isolated_retries.iter().filter(|r| r.passed_alone()) {
            let marker = format!("Flaky test: {} {}", retry.binary, retry.test);
            let panic = retry
                .panic
                .as_deref()
                .unwrap_or("unavailable (the run's log held no panic line for this test)");
            let log = run.log_path.as_deref().unwrap_or("unknown");
            let record = format!(
                "Rolling {sha}, job {job_id}, {stamp}. First run: {}. Re-run alone at the same commit: {}.\nOriginal panic:\n{panic}\nLog: {log}\n",
                retry.first, retry.alone,
            );
            let id = Uuid::new_v5(
                &job_id,
                format!("bounded-library-qa-flaky:{} {}", retry.binary, retry.test).as_bytes(),
            );
            if let Some(existing) = Self::get_issue_tx(tx, id)? {
                numbers.push(existing.display_number);
                continue;
            }
            if let Some(issue) = open
                .iter()
                .find(|issue| issue.body.lines().any(|line| line.trim() == marker))
            {
                if !issue.body.contains(&job_id.to_string()) {
                    let section = format!(
                        "\n\n---\nRecurrence (#9425): this test failed in a full-library run again and passed alone.\n{record}"
                    );
                    Self::append_issue_body_as_system_tx(tx, issue, &section, QA_ACTOR_LABEL)?;
                }
                numbers.push(issue.display_number);
                continue;
            }
            let new = NewIssue {
                project_id: project,
                title: format!("Flaky test in full library QA: {}", retry.test),
                body: format!(
                    "Automatic full-library QA flake record (#9425). The test failed in the full run and passed when re-run alone at the same commit, so it did not hold qa_green.\n\n{marker}\n{record}\nLandings covered by this run:\n{sources}\n\nFind what makes it depend on load or on other tests and fix that."
                ),
                priority: Some(2),
                labels: vec!["qa".into(), "flaky".into()],
                created_by_session_id: None,
                assignee: None,
                idea_id: None,
                source_event_id: None,
                source_finding_ref: None,
            };
            let created = Self::idempotent_issue_in_tx(
                tx,
                id,
                &new,
                IssueWriteActor::System {
                    label: QA_ACTOR_LABEL.into(),
                },
            )?;
            numbers.push(created.issue.display_number);
        }
        numbers.sort_unstable();
        numbers.dedup();
        Ok(numbers)
    }

    // #9139: the passing full run that proves a red run's commit, as {job_id, sha}: a pass on exactly this sha (either receipt kind, #6736), or a receipt covering entries published at or after the red run's newest stamp (publication order stands in for ancestry; the store has no git, and the enqueue sequence is not publication order). The `published_through` stamp is the receipt's own, else its entry's `finished_at`.
    fn proving_pass(
        conn: &rusqlite::Connection,
        project: Uuid,
        sha: &str,
        published_through: Option<&str>,
    ) -> Result<Option<serde_json::Value>> {
        let found = conn
            .query_row(
                "SELECT job_id, pass_sha FROM (
                   SELECT json_extract(p.detail_json,'$.job_id') AS job_id,
                          json_extract(p.detail_json,'$.sha') AS pass_sha
                     FROM rolling_queue_events p JOIN rolling_queue_entries pq ON pq.id=p.entry_id
                    WHERE p.kind='bounded_qa_finished' AND json_extract(p.detail_json,'$.passed')=1
                      AND pq.project_id=?1
                      AND (json_extract(p.detail_json,'$.sha')=?2
                           OR (?3 IS NOT NULL AND p.at >= ?3
                               AND COALESCE(json_extract(p.detail_json,'$.published_through'),
                                            pq.finished_at, '') >= ?3))
                   UNION ALL
                   SELECT json_extract(p.detail_json,'$.job_id'), json_extract(p.detail_json,'$.sha')
                     FROM rolling_queue_entries pq CROSS JOIN rolling_queue_events p ON p.entry_id=pq.id
                    WHERE pq.project_id=?1 AND p.kind='qa_sha_passed'
                      AND json_extract(p.detail_json,'$.passed')=1
                      AND json_extract(p.detail_json,'$.sha')=?2
                 ) LIMIT 1",
                params![project.to_string(), sha, published_through],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                    ))
                },
            )
            .optional()?;
        Ok(
            found
                .map(|(job_id, pass_sha)| serde_json::json!({ "job_id": job_id, "sha": pass_sha })),
        )
    }

    /// Settle a red run's Issue inside the receipt transaction (hub #3054):
    /// file it, or record the run on the open `qa` Issues that already name
    /// its tests. `None` when `make` has no project to file in.
    fn file_or_track_qa_red_in_tx(
        tx: &Transaction<'_>,
        job_id: Uuid,
        sha: &str,
        run: &BoundedQaRun,
        make: &dyn Fn(&[String]) -> Option<NewIssue>,
        now: DateTime<Utc>,
    ) -> Result<Option<QaFiling>> {
        let Some(full) = make(&run.failing_tests) else {
            return Ok(None);
        };
        let issue_id = Uuid::new_v5(&job_id, b"bounded-library-qa-red");
        let tracked = if run.failing_tests.is_empty()
            || full.labels.iter().any(|l| l == "coverage-incomplete")
            || Self::get_issue_tx(tx, issue_id)?.is_some()
        {
            // An incomplete run tracks no test, and a replay finds its own Issue.
            Vec::new()
        } else {
            Self::open_qa_issues_naming_tx(tx, full.project_id, run)?
        };
        let tracked_tests: std::collections::HashSet<&str> = tracked
            .iter()
            .flat_map(|(_, names)| names.iter().map(String::as_str))
            .collect();
        let untracked: Vec<String> = run
            .failing_tests
            .iter()
            .filter(|name| !tracked_tests.contains(name.as_str()))
            .cloned()
            .collect();
        let to_file = match (tracked.is_empty(), untracked.is_empty()) {
            (true, _) => Some(full),
            (false, true) => None,
            (false, false) => make(&untracked),
        };
        // #9167: real failures and load-suspected ones of one run are filed apart.
        let (suspected, real): (Vec<String>, Vec<String>) = untracked
            .iter()
            .cloned()
            .partition(|test| run.load_suspected.contains(test));
        let parts: Vec<(Uuid, Option<NewIssue>, Vec<String>)> =
            if to_file.is_some() && !suspected.is_empty() && !real.is_empty() {
                vec![
                    (issue_id, make(&real), real),
                    (
                        Uuid::new_v5(&job_id, b"bounded-library-qa-load-suspected"),
                        make(&suspected),
                        suspected,
                    ),
                ]
            } else {
                vec![(issue_id, to_file, untracked.clone())]
            };
        let mut filed_all: Vec<(i64, NewIssue, Vec<String>)> = Vec::new();
        for (part_id, new, tests) in parts {
            let Some(new) = new else {
                continue;
            };
            let created = Self::idempotent_issue_in_tx(
                tx,
                part_id,
                &new,
                IssueWriteActor::System {
                    label: QA_ACTOR_LABEL.into(),
                },
            )?;
            // On replay the stored Issue may name only the untracked
            // subset from the first settlement. Preserve that ownership.
            let listed = rsi_common::rolling_queue::failing_tests_listed(&created.issue.body);
            let named: Vec<String> = tests
                .iter()
                .filter(|test| listed.is_empty() || listed.contains(test))
                .cloned()
                .collect();
            Self::append_qa_signatures_in_tx(tx, &created.issue, &named, run)?;
            filed_all.push((created.issue.display_number, new, tests));
        }
        let mut filed_all = filed_all.into_iter();
        let filed = filed_all.next();
        let also = filed_all.next();
        let filed_number = filed.as_ref().map(|(number, _, _)| *number);
        let also_number = also.as_ref().map(|(number, _, _)| *number);
        for (issue, names) in &tracked {
            Self::append_qa_signatures_in_tx(tx, issue, names, run)?;
            // Appending signatures advances the Issue; use the current row
            // for the run appendix's event/CAS bookkeeping.
            let issue = Self::get_issue_tx(tx, issue.id)?
                .ok_or_else(|| DaemonError::Store("QA signature owner disappeared".into()))?;
            Self::append_qa_run_in_tx(tx, &issue, names, job_id, sha, filed_number, now)?;
        }
        let number = filed_number.or_else(|| tracked.first().map(|(i, _)| i.display_number));
        Ok(number.map(|number| QaFiling {
            number,
            tracking_issues: {
                let mut numbers: Vec<_> = tracked
                    .iter()
                    .map(|(issue, _)| issue.display_number)
                    .chain(filed_number)
                    .chain(also_number)
                    .collect();
                numbers.sort_unstable();
                numbers.dedup();
                numbers
            },
            filed: filed.map(|(_, issue, tests)| FiledQaIssue { tests, issue }),
            also: also.map(|(number, issue, tests)| (number, FiledQaIssue { tests, issue })),
        }))
    }

    /// Attach records after allocation of the owner number, inside the same
    /// transaction as the Issue and QA receipt. A replay adds no duplicate.
    fn append_qa_signatures_in_tx(
        tx: &Transaction<'_>,
        issue: &rsi_common::types::Issue,
        tests: &[String],
        run: &BoundedQaRun,
    ) -> Result<()> {
        let number = u64::try_from(issue.display_number)
            .map_err(|_| DaemonError::Store("negative QA Issue number".into()))?;
        // A malformed pre-existing signature is already reported by the query.
        // It must not prevent settlement of a later QA run.
        let Ok(existing) = parse_issue_blocks(&issue.body, number) else {
            return Ok(());
        };
        let mut section = String::new();
        for test in tests {
            if existing.iter().any(|record| {
                record.test_id == *test
                    && (!record.matcher.contains.is_empty()
                        || run
                            .failure_matchers
                            .get(test)
                            .is_none_or(|matcher| matcher.contains.is_empty()))
            }) {
                continue;
            }
            let matcher = run
                .failure_matchers
                .get(test)
                .cloned()
                .unwrap_or_else(|| Matcher {
                    digest: Some(digest(test)),
                    contains: Vec::new(),
                });
            let (class, note): (SignatureClass, Option<String>) = if run
                .load_suspected
                .contains(test)
            {
                let note = "Load suspected: a timeout or wall-clock red on an oversubscribed host.";
                (SignatureClass::Env, Some(note.into()))
            } else {
                let note = matcher.contains.is_empty().then(|| {
                    "Panic output unavailable; the digest covers the reported outcome or test identity only. Confirm the cause from the executing host's log.".into()
                });
                (SignatureClass::Regression, note)
            };
            let record = SignatureRecord {
                schema_version: SCHEMA_VERSION,
                test_id: test.clone(),
                matcher,
                issue: number,
                class,
                host_scope: None,
                note,
            };
            section.push('\n');
            section.push_str(
                &record
                    .issue_block()
                    .map_err(|error| DaemonError::Store(error.to_string()))?,
            );
        }
        if !section.is_empty() {
            Self::append_issue_body_as_system_tx(tx, issue, &section, QA_ACTOR_LABEL)?;
        }
        Ok(())
    }

    /// The open `qa` Issues of `project` that name at least one of `failing`
    /// on a `Failing tests:` or `Test:` line, each with the names of `failing`
    /// it carries (whole names: `a_test` is not `a_test_2`), lowest number
    /// first. A test already carried by an earlier Issue is credited to that
    /// one only.
    fn open_qa_issues_naming_tx(
        tx: &Transaction<'_>,
        project: Uuid,
        run: &BoundedQaRun,
    ) -> Result<Vec<(rsi_common::types::Issue, Vec<String>)>> {
        let mut claimed: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let mut named = Vec::new();
        for issue in Self::open_labelled_issues_tx(tx, project, "qa")? {
            let listed = rsi_common::rolling_queue::failing_tests_listed(&issue.body);
            // #8624: a load-suspected Issue never absorbs a red that load does not explain.
            let load_only = issue.labels.iter().any(|label| label == "load-suspected");
            let names: Vec<String> = run
                .failing_tests
                .iter()
                .filter(|name| !load_only || run.load_suspected.contains(*name))
                .filter(|name| listed.contains(name) && claimed.insert(name.as_str()))
                .cloned()
                .collect();
            if !names.is_empty() {
                named.push((issue, names));
            }
        }
        Ok(named)
    }

    /// Record this run on `issue`, one section per job (a replay finds the job
    /// id in the body and adds nothing). A body with no room left is skipped:
    /// the receipt still names the Issue.
    fn append_qa_run_in_tx(
        tx: &Transaction<'_>,
        issue: &rsi_common::types::Issue,
        names: &[String],
        job_id: Uuid,
        sha: &str,
        filed: Option<i64>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        if issue.body.contains(&job_id.to_string()) {
            return Ok(());
        }
        let others = filed
            .map(|number| format!(" The run's other failing tests are filed on #{number}."))
            .unwrap_or_default();
        let section = format!(
            "\n\n---\nAutomatic full-library QA run: rolling {sha}, job {job_id}, {}. Still red on {} test(s) this Issue names: {}. No new Issue was filed for them.{others}\n",
            now.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
            names.len(),
            names.join(", "),
        );
        Self::append_issue_body_as_system_tx(tx, issue, &section, QA_ACTOR_LABEL)?;
        Ok(())
    }
}

const QA_ACTOR_LABEL: &str = "rsi:bounded-library-qa";

/// #6993: the section a retired landing's overdue Issue gains, naming its
/// `bounded_qa_retired` receipt (event id `receipt`) and the git evidence.
fn retirement_section(
    landing: &BoundedQaLanding,
    reason: &str,
    receipt: i64,
    evidence: &serde_json::Value,
    now: DateTime<Utc>,
) -> String {
    let field = |key: &str| evidence[key].as_str().unwrap_or("unknown").to_owned();
    format!(
        "\n\n---\nBounded library QA obligation retired at {}: `bounded_qa_retired` receipt \
         (rolling_queue_events id {receipt}), reason `{reason}`, entry {}. Source commit {}, \
         landed SHA {}, rolling {}: the landed SHA is on rolling and neither contains the \
         source commit, so no run can cover this landing. Retiring it passes no run: no SHA \
         was marked green. This Issue is closed automatically.\n",
        now.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
        landing.entry.id,
        field("source_commit"),
        field("landed_sha"),
        field("rolling_sha"),
    )
}

/// The `bounded_qa_landings` read, polled on every bounded-QA tick (#4053).
///
/// Before the `(entry_id, kind, id)` index of #4056 the per-entry correlated
/// subqueries this replaced scanned the whole events table once per published
/// entry and kind: 2.9 s of a held store lock every 5 s tick on the hub (2,048
/// published entries, 15,822 events). With the index each would be a seek, but
/// the single grouped pass stays the cheaper shape. Here the events are
/// grouped by entry in ONE scan (`qa_events`) and each detail row is then read
/// by its `INTEGER PRIMARY KEY`, so the cost is one pass over the events plus
/// the published entries (about 20 ms on the same data, identical rows).
///
/// The `id > deferred` cut keeps the original meaning: the newest requested
/// (or dispatch) event counts only when it is newer than the newest
/// `bounded_qa_capacity_deferred` event of the same entry.
fn bounded_qa_landings_sql() -> String {
    format!(
        "WITH qa_events AS MATERIALIZED (
           SELECT entry_id AS qa_entry_id,
             MAX(CASE WHEN kind='bounded_qa_capacity_deferred' THEN id END) AS qa_deferred_id,
             MAX(CASE WHEN kind='bounded_qa_requested' THEN id END) AS qa_requested_id,
             MAX(CASE WHEN kind IN ('bounded_qa_dispatching','bounded_qa_dispatch_withdrawn')
                 THEN id END) AS qa_dispatch_id,
             MAX(kind='bounded_qa_obliged') AS qa_obliged,
             MAX(kind IN ('bounded_qa_finished','bounded_qa_retired')) AS qa_finished
           FROM rolling_queue_events
           WHERE entry_id IS NOT NULL
             AND kind IN ('bounded_qa_capacity_deferred','bounded_qa_requested',
                          'bounded_qa_dispatching','bounded_qa_dispatch_withdrawn',
                          'bounded_qa_obliged','bounded_qa_finished','bounded_qa_retired')
           GROUP BY entry_id)
         SELECT {ENTRY_COLUMNS},
           (SELECT detail_json FROM rolling_queue_events
            WHERE id = CASE WHEN qa_events.qa_requested_id > COALESCE(qa_events.qa_deferred_id, 0)
                       THEN qa_events.qa_requested_id END) AS qa_request_json,
           (SELECT detail_json FROM rolling_queue_events
            WHERE id = CASE WHEN qa_events.qa_dispatch_id > COALESCE(qa_events.qa_deferred_id, 0)
                       THEN qa_events.qa_dispatch_id END) AS qa_dispatch_json
         FROM rolling_queue_entries
         LEFT JOIN qa_events ON qa_events.qa_entry_id = rolling_queue_entries.id
         WHERE state='published' AND batch_id IS NOT NULL
           AND (instr(json_extract(outcome_json,'$.detail'),'selection=bounded ')>0
                OR instr(json_extract(outcome_json,'$.detail'),' targets=bounded ')>0
                OR instr(json_extract(outcome_json,'$.detail'),'selection=unknown ')>0
                OR instr(json_extract(outcome_json,'$.detail'),' slow_tier=excluded')>0
                OR COALESCE(qa_events.qa_obliged, 0)=1)
           AND COALESCE(qa_events.qa_finished, 0)=0
         ORDER BY finished_at, sequence"
    ) // sql-dynamic-ok: static column list; no input interpolated
}

/// What a red run's Issue step did: the Issue the receipt names, and the new
/// Issue it filed (`None` when open `qa` Issues already tracked every test).
pub(crate) struct QaFiling {
    number: i64,
    tracking_issues: Vec<i64>,
    filed: Option<FiledQaIssue>,
    // #9167: the load-suspected failures of the same run, filed apart from `filed`.
    also: Option<(i64, FiledQaIssue)>,
}

pub(crate) struct FiledQaIssue {
    issue: NewIssue,
    /// The tests the new Issue names.
    tests: Vec<String>,
}
