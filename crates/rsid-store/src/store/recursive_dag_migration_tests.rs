//! Released recursive DAG migration replays (V55, V58, V59).
//!
//! The recursive DAG store domain moved to `rsid-store-dag` (#6387), but these
//! tests rewind and replay released migrations, which needs this crate's private
//! `store::tests` rewind machinery. They stay here and seed and read the recursive
//! rows with SQL instead of the moved `RecursiveDagStore` methods, which this crate
//! cannot call. The moved methods' own behaviour is tested in `rsid-store-dag`.

use super::tests::{
    h1_restore_v90_fixture, open_before_retired_systems_drop, rewind_store_to_schema_version,
};
use rusqlite::{Connection, params};

const GRAPH_ID: &str = "55000000-0000-0000-0000-000000000090";
const TASK_ID: &str = "55000000-0000-0000-0000-000000000091";
const RUN_ID: &str = "55000000-0000-0000-0000-000000000092";
const ATTEMPT_ID: &str = "55000000-0000-0000-0000-000000000093";
const LIVE_ATTEMPT_ID: &str = "55000000-0000-0000-0000-000000000094";
const AT: &str = "2026-08-24T00:00:00.000000000Z";

/// One live-session graph with its root task, a running scheduler run and a
/// running attempt, FK-valid at the schema head.
#[allow(clippy::expect_used)]
fn seed_running_graph(connection: &Connection) {
    connection
        .execute(
            "INSERT INTO recursive_task_graphs (
                id, root_task_id, title, objective, status, execution_mode,
                max_depth, max_fanout, max_descendants, step_limit, created_at, updated_at
             ) VALUES (?1, ?2, 'migration graph', 'preserve recursive rows', 'active',
                'live_session', 1, 1, 16, 8, ?3, ?3)",
            params![GRAPH_ID, TASK_ID, AT],
        )
        .expect("seed recursive graph");
    connection
        .execute(
            "INSERT INTO recursive_task_nodes (
                id, graph_id, title, objective, scope, acceptance_criteria_json,
                depth, scope_units, max_retries, status, created_at, updated_at
             ) VALUES (?1, ?2, 'migration task', 'preserve recursive rows',
                'migration fixture', '[\"preserved\"]', 0, 1, 0, 'running', ?3, ?3)",
            params![TASK_ID, GRAPH_ID, AT],
        )
        .expect("seed recursive root task");
    connection
        .execute(
            "INSERT INTO recursive_scheduler_runs (
                id, graph_id, status, source, operator, started_at, step_count, max_steps,
                executor_mode
             ) VALUES (?1, ?2, 'running', 'test_harness', 'migration fixture', ?3, 0, 8,
                'live_session')",
            params![RUN_ID, GRAPH_ID, AT],
        )
        .expect("seed recursive scheduler run");
    connection
        .execute(
            "INSERT INTO recursive_task_attempts (
                id, graph_id, task_id, phase, attempt_no, retry_count, status, started_at,
                dependency_snapshot_json, executor_kind
             ) VALUES (?1, ?2, ?3, 'execute', 1, 0, 'running', ?4, ?5, 'live_session')",
            params![
                ATTEMPT_ID,
                GRAPH_ID,
                TASK_ID,
                AT,
                format!("{{\"task_id\":\"{TASK_ID}\",\"dependencies\":[]}}")
            ],
        )
        .expect("seed recursive attempt");
}

/// A live attempt that has never heartbeated: `heartbeat_at` and
/// `lease_expires_at` are NULL.
#[allow(clippy::expect_used)]
fn seed_live_attempt_without_heartbeat(connection: &Connection) {
    seed_running_graph(connection);
    connection
        .execute(
            "INSERT INTO recursive_live_attempts (
                id, graph_id, task_id, scheduler_run_id, attempt_id, phase, attempt_no,
                provider, model, sandbox_kind, sandbox_root, sandbox_branch,
                sandbox_worktree_id, execution_mode, status, recovery_status,
                max_wall_time_ms, created_at, started_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'execute', 1, 'Codex', 'gpt-5', 'GitWorktree',
                '/tmp/recursive-migration-live-attempt', 'recursive-migration',
                'recursive-migration-worktree', 'live_session', 'created', 'none', 60000,
                ?6, ?6, ?6)",
            params![LIVE_ATTEMPT_ID, GRAPH_ID, TASK_ID, RUN_ID, ATTEMPT_ID, AT],
        )
        .expect("seed recursive live attempt");
}

fn count(connection: &Connection, sql: &str, id: &str) -> i64 {
    connection
        .query_row(sql, [id], |row| row.get(0))
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
}

/// The base columns a live attempt carried before V58, so a replay that adds
/// later columns with their defaults still compares equal.
fn live_attempt_base_row(connection: &Connection) -> (String, Option<String>, Option<String>) {
    connection
        .query_row(
            "SELECT status, heartbeat_at, lease_expires_at
             FROM recursive_live_attempts WHERE id = ?1",
            [LIVE_ATTEMPT_ID],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap_or_else(|error| panic!("live attempt row: {error}"))
}

fn heartbeat_index_sql(connection: &Connection) -> Option<String> {
    connection
        .query_row(
            "SELECT sql FROM sqlite_master
             WHERE type = 'index' AND name = 'idx_recursive_live_attempts_heartbeat_expiry'",
            [],
            |row| row.get(0),
        )
        .ok()
}

fn assert_running_graph_preserved(connection: &Connection) {
    for (sql, id) in [
        (
            "SELECT COUNT(*) FROM recursive_task_graphs WHERE id = ?1",
            GRAPH_ID,
        ),
        (
            "SELECT COUNT(*) FROM recursive_task_nodes WHERE id = ?1",
            TASK_ID,
        ),
        (
            "SELECT COUNT(*) FROM recursive_scheduler_runs WHERE id = ?1",
            RUN_ID,
        ),
        (
            "SELECT COUNT(*) FROM recursive_task_attempts WHERE id = ?1",
            ATTEMPT_ID,
        ),
    ] {
        assert_eq!(count(connection, sql, id), 1, "{sql} for {id}");
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
#[allow(clippy::expect_used)]
fn recursive_dag_live_migration_reopens_existing_recursive_rows_idempotently() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("test.db");
    {
        let store = open_before_retired_systems_drop(&db_path).expect("open store");
        seed_running_graph(&store.conn);
        // Preserve V91's exact-predecessor guarantee: cross its guarded
        // V90 boundary before constructing the intentionally older schema.
        h1_restore_v90_fixture(&store.conn);
        store
            .conn
            .execute("DROP TABLE recursive_live_attempts", [])
            .expect("drop V55 table");
        // Rewind version AND schema together (issue #26).
        rewind_store_to_schema_version(&store.conn, 54);
    }

    {
        let migrated = open_before_retired_systems_drop(&db_path).expect("migrate to latest");
        assert_running_graph_preserved(&migrated.conn);
        assert_eq!(
            count(
                &migrated.conn,
                "SELECT COUNT(*) FROM recursive_live_attempts WHERE graph_id = ?1",
                GRAPH_ID
            ),
            0
        );
    }

    let reopened = open_before_retired_systems_drop(&db_path).expect("reopen migrated store");
    assert_running_graph_preserved(&reopened.conn);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
#[allow(clippy::expect_used)]
fn recursive_dag_live_v58_migration_preserves_existing_null_heartbeat_fields() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("test.db");
    let before = {
        let store = open_before_retired_systems_drop(&db_path).expect("open store");
        seed_live_attempt_without_heartbeat(&store.conn);
        let before = live_attempt_base_row(&store.conn);
        assert_eq!((before.1.as_deref(), before.2.as_deref()), (None, None));
        h1_restore_v90_fixture(&store.conn);
        store
            .conn
            .execute(
                "DROP INDEX IF EXISTS idx_recursive_live_attempts_heartbeat_expiry",
                [],
            )
            .expect("drop V58 heartbeat index");
        // Rewind version AND schema together (issue #26).
        rewind_store_to_schema_version(&store.conn, 57);
        before
    };

    let migrated = open_before_retired_systems_drop(&db_path).expect("migrate store");
    assert!(heartbeat_index_sql(&migrated.conn).is_some());
    assert_eq!(live_attempt_base_row(&migrated.conn), before);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
#[allow(clippy::expect_used)]
fn recursive_dag_live_v59_migration_tightens_existing_v58_heartbeat_index() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("test.db");
    let before = {
        let store = open_before_retired_systems_drop(&db_path).expect("open store");
        seed_live_attempt_without_heartbeat(&store.conn);
        let before = live_attempt_base_row(&store.conn);
        h1_restore_v90_fixture(&store.conn);
        store
            .conn
            .execute(
                "DROP INDEX IF EXISTS idx_recursive_live_attempts_heartbeat_expiry",
                [],
            )
            .expect("drop current heartbeat index");
        store
            .conn
            .execute(
                "CREATE INDEX idx_recursive_live_attempts_heartbeat_expiry
                 ON recursive_live_attempts(status, lease_expires_at, heartbeat_at, id)
                 WHERE lease_token IS NOT NULL AND lease_expires_at IS NOT NULL",
                [],
            )
            .expect("create V58 heartbeat index shape");
        // Rewind version AND schema together (issue #26).
        rewind_store_to_schema_version(&store.conn, 58);
        before
    };

    let migrated = open_before_retired_systems_drop(&db_path).expect("migrate V58 store");
    let index_sql = heartbeat_index_sql(&migrated.conn).expect("heartbeat index sql");
    assert!(index_sql.contains("heartbeat_at IS NOT NULL"));
    assert_eq!(live_attempt_base_row(&migrated.conn), before);
}
