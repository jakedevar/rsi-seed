//! #6522: the per-minute `health_anomaly` wake pass reads under the Store lock
//! once per manager seat. Each read below touched thousands to ~96k pages
//! with a cold page cache (seconds on the live hub) until the #6522 migration
//! indexed it; pin every plan so none returns to a scan.

use super::super::health::QA_GREEN_FOR_PROJECT_SQL;
use super::*;
use crate::store::provider_status::{
    GENERIC_CONTEXT_MODELS_SQL, LAUNCHES_SQL, MODEL_UNAVAILABLE_SQL, PROVIDER_ERRORS_SQL,
};
use crate::store_support::topology_usage::CREATED_TIMES_SQL;

fn plan(store: &Store, sql: &str) -> Vec<String> {
    let explain = format!("EXPLAIN QUERY PLAN {sql}");
    let mut statement = store.conn.prepare(&explain).unwrap();
    let nulls = vec![rusqlite::types::Value::Null; statement.parameter_count()];
    statement
        .query_map(rusqlite::params_from_iter(nulls), |row| {
            row.get::<_, String>(3)
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
}

/// Whether a plan line reads through `index` (`... INDEX name` at the end of
/// the line or before its constraint list).
fn uses(lines: &[String], index: &str) -> bool {
    let needle = format!("INDEX {index}");
    lines.iter().any(|line| {
        line.find(&needle)
            .map(|at| &line[at + needle.len()..])
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
    })
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn health_pass_reads_seek_their_partial_indexes_and_never_scan_their_tables() {
    let store = Store::open_in_memory().unwrap();
    // (read, statement, indexes it must read through, bare full scans it must
    // never plan: a whole table or alias with no index).
    // The creation-cap hub-policy probe is pinned beside its statement
    // (`satellite_manager_policy::plan_tests`).
    let cases: [(&str, &str, &[&str], &[&str]); 8] = [
        (
            "creation-cap topology charge",
            CREATED_TIMES_SQL,
            &[
                "topology_executions_manager_scope",
                "sqlite_autoindex_topology_node_attempts_3",
            ],
            &[
                "SCAN a",
                "SCAN e",
                "SCAN topology_node_attempts",
                "SCAN topology_executions",
            ],
        ),
        (
            "hub provider launches",
            LAUNCHES_SQL,
            &["sessions_created_at"],
            &["SCAN sessions"],
        ),
        (
            "hub provider errors",
            PROVIDER_ERRORS_SQL,
            &["sessions_created_at"],
            &["SCAN sessions"],
        ),
        (
            "hub model refusals",
            MODEL_UNAVAILABLE_SQL,
            &["sessions_created_at"],
            &["SCAN sessions"],
        ),
        (
            "hub generic context windows",
            GENERIC_CONTEXT_MODELS_SQL,
            &["sessions_created_at"],
            &["SCAN sessions"],
        ),
        (
            "red QA receipt",
            NEWEST_QA_RECEIPT_IN_SQL,
            &["rolling_queue_events_qa_finished"],
            &["SCAN e", "SCAN q", "SCAN rolling_queue_events"],
        ),
        (
            "green QA receipt",
            QA_GREEN_FOR_PROJECT_SQL,
            &["rolling_queue_events_qa_passed"],
            &["SCAN e", "SCAN q", "SCAN rolling_queue_events"],
        ),
        (
            "QA-lag published entries",
            PUBLISHED_ENTRIES_SQL,
            &["rolling_queue_published_project_sequence"],
            &["SCAN rolling_queue_entries"],
        ),
    ];
    for (name, sql, indexes, scans) in cases {
        let lines = plan(&store, sql);
        let joined = lines.join("\n");
        for index in indexes {
            assert!(
                uses(&lines, index),
                "{name} must read through {index}:\n{joined}"
            );
        }
        for scan in scans {
            assert!(
                !lines.iter().any(|line| line == scan),
                "{name} must not plan `{scan}`:\n{joined}"
            );
        }
    }
    // The green read walks V203's passing-receipt partial index and never the
    // broader all-receipts one, and both receipt reads reach each event's
    // queue entry by a seek.
    let green = plan(&store, QA_GREEN_FOR_PROJECT_SQL);
    assert!(
        !uses(&green, "rolling_queue_events_qa_finished"),
        "green QA receipt must not fall back to the all-receipts index:\n{}",
        green.join("\n")
    );
    for (name, sql) in [
        ("red QA receipt", NEWEST_QA_RECEIPT_IN_SQL),
        ("green QA receipt", QA_GREEN_FOR_PROJECT_SQL),
    ] {
        let lines = plan(&store, sql);
        assert!(
            lines.iter().any(|line| line.starts_with("SEARCH q USING ")),
            "{name} must seek its queue entry:\n{}",
            lines.join("\n")
        );
    }
}

/// #6544: with data seeded, the green read returns the passing receipt through
/// V203's `rolling_queue_events_qa_passed` partial index: the passing receipt
/// is older than a failing one, and another project holds a newer passing one.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn green_qa_read_returns_the_passing_receipt_through_the_passed_index() {
    let store = Store::open_in_memory().unwrap();
    let (home, other) = (Uuid::new_v4(), Uuid::new_v4());
    let entry = |project: Uuid, n: u32| {
        let id = Uuid::new_v4();
        store
            .conn
            .execute(
                "INSERT INTO rolling_queue_entries(id,project_id,repo_path,source_commit,source_session_id,binding,hot_files_json,test_filters_json,state,idempotency_key,enqueued_at,finished_at,row_version)
                 VALUES (?1,?2,'/tmp/repo',?3,?4,'unbound','[]','[]','published',?5,'2026-01-01T00:00:00.000000000Z','2026-01-01T00:00:00.000000000Z',1)",
                params![
                    id.to_string(),
                    project.to_string(),
                    format!("{n:040x}"),
                    Uuid::new_v4().to_string(),
                    format!("key-{n}")
                ],
            )
            .unwrap();
        id
    };
    let batch = Uuid::new_v4();
    store
        .conn
        .execute(
            "INSERT INTO rolling_queue_batches(id,project_id,state,member_ids_json,member_count,created_at,row_version) \
             VALUES (?1,?2,'published','[]',1,'2026-01-01T00:00:00.000000000Z',1)",
            params![batch.to_string(), home.to_string()],
        )
        .unwrap();
    let receipt = |entry: Uuid, passed: bool, sha: &str, at: &str| {
        store
            .conn
            .execute(
                "INSERT INTO rolling_queue_events(batch_id,kind,entry_id,detail_json,at) \
                 VALUES (?1,'bounded_qa_finished',?2,?3,?4)",
                params![
                    batch.to_string(),
                    entry.to_string(),
                    serde_json::json!({"passed": passed, "sha": sha}).to_string(),
                    at
                ],
            )
            .unwrap();
    };
    let (home_entry, other_entry) = (entry(home, 1), entry(other, 2));
    let (passing_sha, failing_sha) = ("a".repeat(40), "b".repeat(40));
    receipt(
        home_entry,
        true,
        &passing_sha,
        "2026-01-02T00:00:00.000000000Z",
    );
    receipt(
        home_entry,
        false,
        &failing_sha,
        "2026-01-03T00:00:00.000000000Z",
    );
    receipt(
        other_entry,
        true,
        &"c".repeat(40),
        "2026-01-04T00:00:00.000000000Z",
    );

    let lines = plan(&store, QA_GREEN_FOR_PROJECT_SQL);
    assert!(
        uses(&lines, "rolling_queue_events_qa_passed")
            && !uses(&lines, "rolling_queue_events_qa_finished"),
        "green QA read must use only the passing-receipt index:\n{}",
        lines.join("\n")
    );
    let found = store.rolling_qa_green_for_project(home).unwrap().unwrap();
    assert_eq!(found.sha, passing_sha);
    assert_eq!(found.passed_at, "2026-01-02T00:00:00.000000000Z");
}

/// The const is the statement the shared column list builds, byte for byte.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn published_entries_sql_carries_the_shared_entry_columns() {
    let built = format!(
        "SELECT {ENTRY_COLUMNS} FROM rolling_queue_entries \
         WHERE project_id=?1 AND state='published' AND (?3 OR batch_id IS NOT NULL) \
           AND (?4 IS NULL OR finished_at IS NULL OR finished_at >= ?4) \
         ORDER BY sequence DESC LIMIT ?2"
    ); // sql-dynamic-ok: test-only copy of the pre-#6522 statement
    assert_eq!(PUBLISHED_ENTRIES_SQL, built);
}

/// #7002: the rolling health's retirement read is one statement (count and
/// newest together) that seeks each project entry's events by
/// `rolling_queue_events_by_entry` and never scans the events table.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn the_retirement_read_is_one_statement_that_seeks_events_by_entry_7002() {
    let store = Store::open_in_memory().unwrap();
    let lines = plan(&store, super::super::health::QA_RETIRED_SQL);
    let joined = lines.join("\n");
    assert!(uses(&lines, "rolling_queue_events_by_entry"), "{joined}");
    assert!(
        !lines
            .iter()
            .any(|line| line == "SCAN e" || line == "SCAN rolling_queue_events"),
        "the retirement read must not scan the events table:\n{joined}"
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn periodic_loop_store_reads_seek_their_indexes_and_never_scan_tables_9145() {
    use crate::store::agent_jobs::SETTLED_CLOUD_QA_SWEEPS_SQL;
    use crate::store::manager_actions::{
        BUILD_HEAVY_TOPOLOGY_SQL, BUILD_HEAVY_WORKERS_SQL, issue_worker::LIVE_ISSUE_WORKER_SQL,
    };
    use crate::store::manager_decision_rulings::PENDING_DECISIONS_SQL;
    use crate::store::manager_notices::{
        LEDGER_EVENT_AND_PRIOR_SQL, PARKED_INTENT_PRIOR_SQL, PREVIOUS_SESSION_NOTICE_SQL,
        SESSION_NOTICE_LATEST_SQL, STALE_LEAD_PRIOR_SQL, WORK_FACT_NOTICE_PAGE_SQL,
    };
    use crate::store::scheduled_jobs::PROVIDER_WINDOW_WARNING_SUBJECTS_SQL;
    use rsid_core::provider_exhaustion::persistence::USAGE_LIMIT_FAILURE_HOLD_SQL;

    let store = Store::open_in_memory().unwrap();
    let cases: [(&str, &str, &[&str], &[&str]); 13] = [
        (
            "settled cloud QA sweeps",
            SETTLED_CLOUD_QA_SWEEPS_SQL,
            &["agent_jobs_settled_cloud_qa"],
            &["SCAN agent_jobs"],
        ),
        (
            "usage-limit failure hold",
            USAGE_LIMIT_FAILURE_HOLD_SQL,
            &["sessions_usage_limit_stop_reason"],
            &["SCAN sessions", "SCAN s"],
        ),
        (
            "provider window warning subjects",
            PROVIDER_WINDOW_WARNING_SUBJECTS_SQL,
            &["scheduled_jobs_provider_window_warnings"],
            &["SCAN scheduled_jobs", "SCAN job"],
        ),
        (
            "pending manager decisions",
            PENDING_DECISIONS_SQL,
            &["harness_manager_v2_pending_decisions"],
            &["SCAN harness_manager_v2_records", "SCAN d"],
        ),
        (
            "ledger notice event and prior",
            LEDGER_EVENT_AND_PRIOR_SQL,
            &["harness_manager_v2_events_record_version"],
            &["SCAN harness_manager_v2_events", "SCAN event", "SCAN prior"],
        ),
        (
            "stale lead repeat prior event",
            STALE_LEAD_PRIOR_SQL,
            &["harness_manager_v2_events_record_version"],
            &["SCAN harness_manager_v2_events", "SCAN prior"],
        ),
        (
            "parked intent overdue prior event",
            PARKED_INTENT_PRIOR_SQL,
            &["harness_manager_v2_events_record_version"],
            &["SCAN harness_manager_v2_events", "SCAN prior"],
        ),
        (
            "work fact notice page",
            WORK_FACT_NOTICE_PAGE_SQL,
            &["harness_manager_v2_work_facts_notice_page"],
            &["SCAN harness_manager_v2_work_facts"],
        ),
        (
            "latest session semantic notice",
            SESSION_NOTICE_LATEST_SQL,
            &["harness_manager_notices_subject_lookup"],
            &["SCAN harness_manager_notices"],
        ),
        (
            "previous session semantic notice",
            PREVIOUS_SESSION_NOTICE_SQL,
            &["harness_manager_notices_subject_lookup"],
            &["SCAN harness_manager_notices"],
        ),
        (
            "live issue worker holder",
            LIVE_ISSUE_WORKER_SQL,
            &["issue_board_operation_binding"],
            &["SCAN harness_manager_v2_operations", "SCAN o"],
        ),
        (
            "build-heavy workers",
            BUILD_HEAVY_WORKERS_SQL,
            &["harness_manager_v2_operation_issue_workers"],
            &["SCAN harness_manager_v2_operations", "SCAN w"],
        ),
        (
            "build-heavy topology attempts",
            BUILD_HEAVY_TOPOLOGY_SQL,
            &["topology_node_attempts_live_session"],
            &[
                "SCAN topology_node_attempts",
                "SCAN t",
                "SCAN topology_executions",
                "SCAN x",
            ],
        ),
    ];
    let mut failures = Vec::new();
    for (name, sql, indexes, scans) in cases {
        let lines = plan(&store, sql);
        let joined = lines.join("\n");
        for index in indexes {
            if !uses(&lines, index) {
                failures.push(format!("{name} must read through {index}:\n{joined}"));
            }
        }
        for scan in scans {
            if lines.iter().any(|line| line == scan) {
                failures.push(format!("{name} must not plan `{scan}`:\n{joined}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n---\n"));
}
