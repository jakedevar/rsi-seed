//! #6423: the scheduler's provider-window release pass runs under the Store
//! lock, so none of its reads may scan `harness_manager_v2_events` (~172k hub
//! rows) or `model_invocations`; each must seek a provider-window partial index.

use super::*;
use crate::store::rate_limits::UNMANAGED_HOLD_WAKES_SQL;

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

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
#[test]
fn provider_window_release_reads_seek_an_index_and_never_scan_the_event_tables() {
    let store = Store::open_in_memory().unwrap();
    let cases = [
        (
            "held wakes",
            HELD_WAKES_SQL,
            "harness_manager_v2_events_provider_window",
        ),
        (
            "last release",
            LAST_RELEASE_SQL,
            "harness_manager_v2_events_provider_window",
        ),
        (
            "unmanaged hold wakes",
            UNMANAGED_HOLD_WAKES_SQL,
            "harness_manager_v2_events_provider_window",
        ),
        (
            "provider turn completed",
            PROVIDER_TURN_COMPLETED_SQL,
            "model_invocations_completed_lifecycle",
        ),
    ];
    for (name, sql, index) in cases {
        let lines = plan(&store, sql);
        let joined = lines.join("\n");
        assert!(
            joined.contains(&format!("USING INDEX {index}")),
            "{name} must seek {index}:\n{joined}"
        );
        for table in ["harness_manager_v2_events", "model_invocations"] {
            assert!(
                !lines
                    .iter()
                    .any(|line| line.starts_with(&format!("SCAN {table}"))
                        || line.starts_with("SCAN e")
                        || line.starts_with("SCAN r")),
                "{name} scans {table}:\n{joined}"
            );
        }
        // The `scheduled_jobs` join is by its enabled/id index, not a scan.
        assert!(
            !lines
                .iter()
                .any(|line| line.starts_with("SCAN j")
                    && sql.contains("JOIN scheduled_jobs j ON j.id=")),
            "{name} scans scheduled_jobs:\n{joined}"
        );
    }
}

/// #6520: the snapshot's correlated resumed-wake `EXISTS` once planned on the
/// project-wide `harness_manager_v2_event_scope` index; both the outer read and
/// the subquery now seek the V202 provider-window partial index.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
#[test]
fn the_snapshot_resumed_wake_exists_seeks_the_provider_window_index_6520() {
    let store = Store::open_in_memory().unwrap();
    let lines = plan(&store, PROVIDER_WINDOW_SNAPSHOT_SQL);
    let joined = lines.join("\n");
    let seeks = lines
        .iter()
        .filter(|line| line.contains("USING INDEX harness_manager_v2_events_provider_window"))
        .count();
    assert_eq!(seeks, 2, "outer read and EXISTS must both seek:\n{joined}");
    assert!(
        !joined.contains("harness_manager_v2_event_scope")
            && !lines
                .iter()
                .any(|line| line.starts_with("SCAN e") || line.starts_with("SCAN r")),
        "no event-scope or scan plan:\n{joined}"
    );
}
