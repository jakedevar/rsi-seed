//! Every-open compatibility repair for schemas newer than V73.
//!
//! Retains the immutable V73 repair, excluding only sessions with recorded
//! operator legacy attestations from its historical backfill and binding. Startup
//! still authenticates the exact fingerprint; this filter grants no recovery
//! exemption. V73 and older sources still run the released callback.

use super::{
    Result, Store, add_column_if_not_exists_tx, sqlite_table_exists_tx, v73_session_exprs,
};
use rusqlite::params;

#[cfg(all(
    test,
    any(not(feature = "test-shard-mode"), feature = "test-shard-store-01")
))]
mod bounded_lookup_tests;

// A recorded legacy confirmation preserves evidence even after later edits make
// its fingerprint stale. The recovery layer alone decides whether that evidence
// still settles a hold. Ordinary audits and malformed records retain deployed
// backfill behavior. The v4/v1 shape matches recovery_attestation::legacy:
// exactly its three settlement fields and a complete lowercase SHA-256 digest.
// Validate the recorded shape, never compare it with the current fingerprint.
// Copy V199's partial predicate exactly so SQLite can seek its session key. The
// unary + drops sessions.id's TEXT affinity: a TEXT comparison cannot drive the
// affinity-free expression column, and SQLite would scan the whole index. The
// strict text-typed session_id check below keeps the verdict identical.
// Read only the covering projection, never the body: SQLite renders an extracted
// object minified (JSON5 numbers as decimal), so a settlement that passes the
// strict checks below renders in under 1 KiB even fully \u-escaped and never
// hits V199's over-4096-byte NULL sentinel. A NULL projection keeps the backfill.
const UNATTESTED_LEGACY_SESSION: &str = "NOT EXISTS (
    SELECT 1 FROM (
        SELECT CASE WHEN length(CAST(json_extract(value,'$.legacy_settlement') AS BLOB))<=4096
            THEN json_extract(value,'$.legacy_settlement') END AS evidence
        FROM daemon_settings INDEXED BY recovery_legacy_session_evidence
        WHERE key GLOB 'recovery_absence_attestation:*'
        AND CASE WHEN json_valid(value) THEN json_extract(value,'$.version')=4
        AND json_extract(value,'$.settlement')='operator_attested_absence'
        AND json_extract(value,'$.actor')='offline_operator'
        AND json_extract(value,'$.attestation_scope')='baseline_and_all_process_churn_through_commit'
        AND json_array_length(value,'$.sessions')=1
        AND json_extract(value,'$.sessions[0]')=json_extract(value,'$.legacy_settlement.session_id')
        ELSE 0 END
        AND json_extract(value,'$.legacy_settlement.session_id')=+sessions.id
    )
    WHERE json_type(evidence)='object'
        AND (SELECT count(*) FROM json_each(evidence))=3
        AND json_type(evidence,'$.version')='integer' AND json_extract(evidence,'$.version')=1
        AND json_type(evidence,'$.session_id')='text' AND json_extract(evidence,'$.session_id')=sessions.id
        AND json_type(evidence,'$.state_digest')='text'
        AND length(json_extract(evidence,'$.state_digest'))=71
        AND octet_length(json_extract(evidence,'$.state_digest'))=71
        AND json_extract(evidence,'$.state_digest') GLOB 'sha256:*'
        AND substr(json_extract(evidence,'$.state_digest'),8) NOT GLOB '*[^0-9a-f]*'
)";

// V199's covering index, byte for byte from its released migration (whitespace
// included) plus IF NOT EXISTS, which SQLite drops from the stored text, so a
// rebuilt index has V199's exact `sqlite_master.sql`. The index is derived data
// that UNATTESTED_LEGACY_SESSION and rsid-ops' legacy reader name with INDEXED
// BY; a V199+ database that lost it (a manual DROP INDEX, a restore or repair
// tool, a later rebuild of daemon_settings) would otherwise refuse the repair and
// fail Store::open (#6124). Rebuilding restores declared schema; it is not a
// schema change. A migration that replaces or renames this index must update
// this copy and both readers in the same change.
const LEGACY_EVIDENCE_INDEX_DDL: &str = "CREATE INDEX IF NOT EXISTS recovery_legacy_session_evidence ON daemon_settings(
                    json_extract(value,'$.legacy_settlement.session_id'), key,
                    CASE WHEN length(CAST(json_extract(value,'$.legacy_settlement') AS BLOB))<=4096
                    THEN json_extract(value,'$.legacy_settlement') END
                 ) WHERE key GLOB 'recovery_absence_attestation:*'
                 AND CASE WHEN json_valid(value) THEN json_extract(value,'$.version')=4
                 AND json_extract(value,'$.settlement')='operator_attested_absence'
                 AND json_extract(value,'$.actor')='offline_operator'
                 AND json_extract(value,'$.attestation_scope')='baseline_and_all_process_churn_through_commit'
                 AND json_array_length(value,'$.sessions')=1
                 AND json_extract(value,'$.sessions[0]')=json_extract(value,'$.legacy_settlement.session_id')
                 ELSE 0 END";

// V200's six derived membership objects (#874), statement for statement from its
// released migration (whitespace included) plus IF NOT EXISTS, which SQLite drops
// from the stored text, so a rebuilt object has V200's exact `sqlite_master.sql`.
// A V200+ database that lost the table or the view fails every daemon_settings
// write ("no such table"), so Store::open; a lost trigger leaves the members
// stale (#6132). A migration that replaces any of them must update this copy.
pub(super) const ATTESTATION_MEMBER_DDL: &str = "CREATE TABLE IF NOT EXISTS recovery_attestation_session_members(session_id TEXT NOT NULL, audit_key TEXT NOT NULL, PRIMARY KEY(session_id,audit_key)) WITHOUT ROWID;
                 CREATE INDEX IF NOT EXISTS recovery_attestation_session_members_audit ON recovery_attestation_session_members(audit_key);
                 CREATE VIEW IF NOT EXISTS recovery_attestation_session_member_source(session_id,audit_key) AS SELECT s.value, d.key FROM daemon_settings d,
                    json_each(CASE WHEN json_valid(d.value) THEN d.value ELSE '{}' END,'$.sessions') s
                    WHERE d.key GLOB 'recovery_absence_attestation:*'
                    AND json_extract(CASE WHEN json_valid(d.value) THEN d.value ELSE '{}' END,'$.settlement')='operator_attested_absence'
                    AND typeof(s.value)='text';
                 CREATE TRIGGER IF NOT EXISTS recovery_attestation_members_insert AFTER INSERT ON daemon_settings WHEN NEW.key GLOB 'recovery_absence_attestation:*' BEGIN
                    DELETE FROM recovery_attestation_session_members WHERE audit_key=NEW.key;
                    INSERT OR IGNORE INTO recovery_attestation_session_members SELECT DISTINCT session_id,audit_key FROM recovery_attestation_session_member_source WHERE audit_key=NEW.key; END;
                 CREATE TRIGGER IF NOT EXISTS recovery_attestation_members_update AFTER UPDATE ON daemon_settings WHEN OLD.key GLOB 'recovery_absence_attestation:*' OR NEW.key GLOB 'recovery_absence_attestation:*' BEGIN
                    DELETE FROM recovery_attestation_session_members WHERE audit_key IN (OLD.key,NEW.key);
                    INSERT OR IGNORE INTO recovery_attestation_session_members SELECT DISTINCT session_id,audit_key FROM recovery_attestation_session_member_source WHERE audit_key=NEW.key; END;
                 CREATE TRIGGER IF NOT EXISTS recovery_attestation_members_delete AFTER DELETE ON daemon_settings WHEN OLD.key GLOB 'recovery_absence_attestation:*' BEGIN
                    DELETE FROM recovery_attestation_session_members WHERE audit_key=OLD.key; END;";
// (present objects, present of the table and the three triggers).
const ATTESTATION_MEMBER_OBJECTS_SQL: &str = "SELECT count(*), coalesce(sum(type IN ('table','trigger')),0)
    FROM sqlite_master WHERE (type,name) IN (VALUES ('table','recovery_attestation_session_members'),
    ('index','recovery_attestation_session_members_audit'),('view','recovery_attestation_session_member_source'),
    ('trigger','recovery_attestation_members_insert'),('trigger','recovery_attestation_members_update'),
    ('trigger','recovery_attestation_members_delete'))";

impl Store {
    /// Run on a V200+ open before the first daemon_settings write (V73's repair).
    /// Read-only while all six objects exist, so a healthy database is untouched.
    pub(super) fn repair_recovery_attestation_members(&self) -> Result<()> {
        let present = |conn: &rusqlite::Connection| {
            conn.query_row(ATTESTATION_MEMBER_OBJECTS_SQL, [], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
            })
        };
        if present(&self.conn)?.0 == 6 {
            return Ok(());
        }
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let (_, writers) = present(&*tx)?;
        tx.execute_batch(ATTESTATION_MEMBER_DDL)?;
        // A lost table or trigger may have dropped or kept stale members: recompute
        // from the audits, one scan of their history as at the V200 transition.
        if writers < 4 {
            tx.execute_batch(
                "DELETE FROM recovery_attestation_session_members;
                 INSERT OR IGNORE INTO recovery_attestation_session_members SELECT session_id,audit_key FROM recovery_attestation_session_member_source;",
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(super) fn repair_model_control_schema(&self) -> Result<()> {
        // IMMEDIATE, not DEFERRED. This repair runs unconditionally on every
        // `Store::open()` (outside every `if version < N` gate), and its first
        // statement is a read (`pragma_table_info` via
        // `add_column_if_not_exists_tx`) followed by DDL writes. A DEFERRED
        // transaction therefore takes a WAL read snapshot and then tries to
        // upgrade read -> write, which SQLite reports as SQLITE_BUSY_SNAPSHOT
        // (extended code 517) — and it deliberately does NOT invoke the busy
        // handler for that upgrade, because sleeping while holding a read
        // snapshot could deadlock. That made `PRAGMA busy_timeout` inert and
        // let two concurrent opens of the same database fail instantly.
        // BEGIN IMMEDIATE takes the write lock up front, which DOES honor
        // busy_timeout, so concurrent openers serialize instead of racing.
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        add_column_if_not_exists_tx(&tx, "sessions", "model_invocation_id", "TEXT")?;
        tx.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS daemon_settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS model_invocations (
                id TEXT PRIMARY KEY,
                purpose TEXT NOT NULL,
                invocation_kind TEXT NOT NULL,
                foreground TEXT NOT NULL,
                paid_risk TEXT NOT NULL,
                admission_status TEXT NOT NULL,
                status TEXT NOT NULL,
                provider TEXT,
                model TEXT,
                backend TEXT,
                model_tier TEXT,
                effort TEXT,
                trigger_source TEXT NOT NULL,
                session_id TEXT,
                project_id TEXT,
                workflow_id TEXT,
                scheduled_job_id TEXT,
                issue_tracker_id TEXT,
                issue_identifier TEXT,
                topology_node_id TEXT,
                recursive_graph_id TEXT,
                recursive_task_id TEXT,
                recursive_attempt_id TEXT,
                operator TEXT,
                parent_invocation_id TEXT,
                retry_of_invocation_id TEXT,
                dedup_key TEXT,
                request_fingerprint TEXT,
                policy_snapshot_json TEXT NOT NULL DEFAULT '{}',
                error_class TEXT,
                reserved_input_tokens INTEGER NOT NULL DEFAULT 0,
                reserved_output_tokens INTEGER NOT NULL DEFAULT 0,
                reserved_cache_creation_tokens INTEGER NOT NULL DEFAULT 0,
                reserved_cache_read_tokens INTEGER NOT NULL DEFAULT 0,
                reserved_reasoning_tokens INTEGER NOT NULL DEFAULT 0,
                reserved_embedding_input_count INTEGER NOT NULL DEFAULT 0,
                reserved_wall_time_ms INTEGER NOT NULL DEFAULT 0,
                input_tokens INTEGER,
                output_tokens INTEGER,
                cache_creation_tokens INTEGER,
                cache_read_tokens INTEGER,
                reasoning_tokens INTEGER,
                embedding_input_count INTEGER,
                wall_time_ms INTEGER,
                estimated_cost_usd REAL,
                usage_confidence TEXT NOT NULL DEFAULT 'unavailable',
                baseline_input_tokens INTEGER NOT NULL DEFAULT 0,
                baseline_output_tokens INTEGER NOT NULL DEFAULT 0,
                baseline_cache_creation_tokens INTEGER NOT NULL DEFAULT 0,
                baseline_cache_read_tokens INTEGER NOT NULL DEFAULT 0,
                baseline_reasoning_tokens INTEGER NOT NULL DEFAULT 0,
                baseline_embedding_input_count INTEGER NOT NULL DEFAULT 0,
                baseline_wall_time_ms INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                started_at TEXT,
                completed_at TEXT
            );
            CREATE UNIQUE INDEX IF NOT EXISTS idx_model_invocations_dedup
                ON model_invocations(dedup_key) WHERE dedup_key IS NOT NULL;
            CREATE INDEX IF NOT EXISTS idx_model_invocations_session_id
                ON model_invocations(session_id);
            CREATE INDEX IF NOT EXISTS idx_model_invocations_purpose
                ON model_invocations(purpose);

            CREATE TABLE IF NOT EXISTS model_budget_policies (
                policy_key TEXT PRIMARY KEY,
                scope_kind TEXT NOT NULL,
                scope_id TEXT NOT NULL,
                purpose TEXT,
                model_tier TEXT,
                effort TEXT,
                ceiling_model_tier TEXT,
                ceiling_effort TEXT,
                max_calls INTEGER,
                max_total_tokens INTEGER,
                max_input_tokens INTEGER,
                max_output_tokens INTEGER,
                max_cache_creation_tokens INTEGER,
                max_cache_read_tokens INTEGER,
                max_reasoning_tokens INTEGER,
                max_embedding_inputs INTEGER,
                max_wall_time_ms INTEGER,
                max_concurrency INTEGER,
                max_retries INTEGER,
                max_calls_per_window INTEGER,
                rate_window_seconds INTEGER,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS model_budget_counters (
                counter_key TEXT PRIMARY KEY,
                scope_kind TEXT NOT NULL,
                scope_id TEXT NOT NULL,
                purpose TEXT NOT NULL,
                model_tier TEXT NOT NULL,
                effort TEXT,
                call_count INTEGER NOT NULL DEFAULT 0,
                active_count INTEGER NOT NULL DEFAULT 0,
                input_tokens INTEGER NOT NULL DEFAULT 0,
                output_tokens INTEGER NOT NULL DEFAULT 0,
                cache_creation_tokens INTEGER NOT NULL DEFAULT 0,
                cache_read_tokens INTEGER NOT NULL DEFAULT 0,
                reasoning_tokens INTEGER NOT NULL DEFAULT 0,
                embedding_inputs INTEGER NOT NULL DEFAULT 0,
                wall_time_ms INTEGER NOT NULL DEFAULT 0,
                rate_window_started_at TEXT,
                rate_window_call_count INTEGER NOT NULL DEFAULT 0,
                updated_at TEXT NOT NULL
            );
            ",
        )?;
        for (column, col_type) in [
            ("reserved_input_tokens", "INTEGER NOT NULL DEFAULT 0"),
            ("reserved_output_tokens", "INTEGER NOT NULL DEFAULT 0"),
            (
                "reserved_cache_creation_tokens",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            ("reserved_cache_read_tokens", "INTEGER NOT NULL DEFAULT 0"),
            ("reserved_reasoning_tokens", "INTEGER NOT NULL DEFAULT 0"),
            (
                "reserved_embedding_input_count",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            ("reserved_wall_time_ms", "INTEGER NOT NULL DEFAULT 0"),
            ("baseline_input_tokens", "INTEGER NOT NULL DEFAULT 0"),
            ("baseline_output_tokens", "INTEGER NOT NULL DEFAULT 0"),
            (
                "baseline_cache_creation_tokens",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            ("baseline_cache_read_tokens", "INTEGER NOT NULL DEFAULT 0"),
            ("baseline_reasoning_tokens", "INTEGER NOT NULL DEFAULT 0"),
            (
                "baseline_embedding_input_count",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            ("baseline_wall_time_ms", "INTEGER NOT NULL DEFAULT 0"),
        ] {
            add_column_if_not_exists_tx(&tx, "model_invocations", column, col_type)?;
        }
        for (column, col_type) in [
            ("ceiling_model_tier", "TEXT"),
            ("ceiling_effort", "TEXT"),
            ("max_cache_creation_tokens", "INTEGER"),
            ("max_cache_read_tokens", "INTEGER"),
            ("max_reasoning_tokens", "INTEGER"),
            ("max_calls_per_window", "INTEGER"),
            ("rate_window_seconds", "INTEGER"),
        ] {
            add_column_if_not_exists_tx(&tx, "model_budget_policies", column, col_type)?;
        }
        for (column, col_type) in [
            ("cache_creation_tokens", "INTEGER NOT NULL DEFAULT 0"),
            ("cache_read_tokens", "INTEGER NOT NULL DEFAULT 0"),
            ("reasoning_tokens", "INTEGER NOT NULL DEFAULT 0"),
            ("rate_window_started_at", "TEXT"),
            ("rate_window_call_count", "INTEGER NOT NULL DEFAULT 0"),
        ] {
            add_column_if_not_exists_tx(&tx, "model_budget_counters", column, col_type)?;
        }
        tx.execute(
            "INSERT INTO daemon_settings (key, value, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO NOTHING",
            params![
                crate::store::model_control::KEY_MODEL_CONTROL_MODE,
                "normal",
                chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Run after forward migrations install V199, including upgrades from V74+.
    pub(super) fn repair_unattested_legacy_sessions(&self) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        // A no-op while V199's index exists; otherwise SQLite rebuilds it here,
        // a one-time scan of the audit history as at the V199 transition. Never
        // fall back to the unfiltered backfill: it binds attested sessions.
        tx.execute_batch(LEGACY_EVIDENCE_INDEX_DDL)?;
        if sqlite_table_exists_tx(&tx, "sessions")? {
            let exprs = v73_session_exprs(&tx)?;
            let backfill_sql = format!(
                "
                INSERT INTO model_invocations (
                    id, purpose, invocation_kind, foreground, paid_risk, admission_status, status,
                    provider, model, backend, model_tier, effort, trigger_source,
                    session_id, project_id, workflow_id, scheduled_job_id,
                    issue_tracker_id, issue_identifier, policy_snapshot_json,
                    input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens,
                    wall_time_ms, estimated_cost_usd, usage_confidence, dedup_key, created_at, started_at, completed_at
                )
                SELECT
                    lower(substr(hex(randomblob(16)),1,8) || '-' ||
                          substr(hex(randomblob(16)),1,4) || '-' ||
                          substr(hex(randomblob(16)),1,4) || '-' ||
                          substr(hex(randomblob(16)),1,4) || '-' ||
                          substr(hex(randomblob(16)),1,12)),
                    'session.launch.fresh',
                    'session_lifecycle',
                    'foreground',
                    'paid_capable',
                    'admitted',
                    CASE
                        WHEN {status_expr} = 'Failed' THEN 'failed'
                        WHEN {status_expr} IN ('Completed', 'Archived', 'Interrupted') THEN 'completed'
                        ELSE 'completed'
                    END,
                    {provider_expr},
                    {model_expr},
                    {backend_expr},
                    {model_tier_expr},
                    {effort_expr},
                    'legacy_backfill',
                    id,
                    {project_id_expr},
                    {workflow_id_expr},
                    {scheduled_job_id_expr},
                    {issue_tracker_id_expr},
                    {issue_identifier_expr},
                    json('{{\"source\":\"v73_backfill\",\"confidence\":\"stale\"}}'),
                    {total_input_tokens_expr},
                    {total_output_tokens_expr},
                    {total_cache_creation_tokens_expr},
                    {total_cache_read_tokens_expr},
                    {work_time_ms_expr},
                    {cost_usd_expr},
                    CASE
                        WHEN {total_input_tokens_expr} IS NOT NULL
                          OR {total_output_tokens_expr} IS NOT NULL
                          OR {total_cache_creation_tokens_expr} IS NOT NULL
                          OR {total_cache_read_tokens_expr} IS NOT NULL
                        THEN 'stale'
                        ELSE 'unavailable'
                    END,
                    'legacy-session:' || id,
                    {created_at_expr},
                    {created_at_expr},
                    {updated_at_expr}
                FROM sessions
                WHERE {session_kind_filter}
                  AND {unattested_session_filter}
                  AND model_invocation_id IS NULL
                  AND NOT EXISTS (
                      SELECT 1
                      FROM model_invocations
                      WHERE dedup_key = 'legacy-session:' || sessions.id
                  );

                UPDATE sessions
                SET model_invocation_id = (
                    SELECT id FROM model_invocations
                    WHERE model_invocations.session_id = sessions.id
                      AND model_invocations.dedup_key = 'legacy-session:' || sessions.id
                    LIMIT 1
                )
                WHERE model_invocation_id IS NULL
                  AND {session_kind_filter}
                  AND {unattested_session_filter};
                ",
                status_expr = exprs.status_expr,
                provider_expr = exprs.provider_expr,
                model_expr = exprs.model_expr,
                backend_expr = exprs.backend_expr,
                model_tier_expr = exprs.model_tier_expr,
                effort_expr = exprs.effort_expr,
                project_id_expr = exprs.project_id_expr,
                workflow_id_expr = exprs.workflow_id_expr,
                scheduled_job_id_expr = exprs.scheduled_job_id_expr,
                issue_tracker_id_expr = exprs.issue_tracker_id_expr,
                issue_identifier_expr = exprs.issue_identifier_expr,
                total_input_tokens_expr = exprs.total_input_tokens_expr,
                total_output_tokens_expr = exprs.total_output_tokens_expr,
                total_cache_creation_tokens_expr = exprs.total_cache_creation_tokens_expr,
                total_cache_read_tokens_expr = exprs.total_cache_read_tokens_expr,
                work_time_ms_expr = exprs.work_time_ms_expr,
                cost_usd_expr = exprs.cost_usd_expr,
                created_at_expr = exprs.created_at_expr,
                updated_at_expr = exprs.updated_at_expr,
                session_kind_filter = exprs.session_kind_filter,
                unattested_session_filter = UNATTESTED_LEGACY_SESSION,
            );
            tx.execute_batch(&backfill_sql)?;
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(all(
    test,
    any(not(feature = "test-shard-mode"), feature = "test-shard-store-01")
))]
mod tests {
    use super::Store;
    use crate::test_support::make_test_session;
    use rsi_common::types::SessionStatus;
    use uuid::Uuid;

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    fn assert_malformed_legacy_audit_backfills_and_binds(digest: &str, extra_field: bool) {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("malformed-attestation.db");
        let store = Store::open(&database).unwrap();
        let mut historical = make_test_session();
        historical.status = SessionStatus::Completed;
        store.insert_session(&historical).unwrap();
        drop(store);
        let store = Store::open(&database).unwrap();
        let historical_invocation = store.session_model_invocation_id(historical.id).unwrap();
        assert!(historical_invocation.is_some());
        store
            .set_session_model_invocation(historical.id, None)
            .unwrap();
        let mut unbackfilled = make_test_session();
        unbackfilled.status = SessionStatus::Completed;
        store.insert_session(&unbackfilled).unwrap();
        for session in [&historical, &unbackfilled] {
            let mut audit = serde_json::json!({
                "version": 4, "settlement": "operator_attested_absence",
                "actor": "offline_operator",
                "attestation_scope": "baseline_and_all_process_churn_through_commit",
                "sessions": [session.id.to_string()],
                "legacy_settlement": {
                    "version": 1, "session_id": session.id.to_string(), "state_digest": digest
                }
            });
            if extra_field {
                audit["legacy_settlement"]["unexpected"] = true.into();
            }
            store
                .set_daemon_setting(
                    &format!("recovery_absence_attestation:{}", session.id),
                    &audit.to_string(),
                )
                .unwrap();
        }
        drop(store);
        for _ in 0..2 {
            let store = Store::open(&database).unwrap();
            for session in [&historical, &unbackfilled] {
                let invocation: String = store
                    .conn
                    .query_row(
                        "SELECT id FROM model_invocations WHERE dedup_key='legacy-session:' || ?1",
                        [session.id.to_string()],
                        |row| row.get(0),
                    )
                    .expect("malformed audit permits historical backfill");
                assert_eq!(
                    store.session_model_invocation_id(session.id).unwrap(),
                    Some(Uuid::parse_str(&invocation).unwrap()),
                    "malformed audit permits binding the historical invocation"
                );
                let count: i64 = store
                    .conn
                    .query_row(
                        "SELECT count(*) FROM model_invocations WHERE session_id=?1",
                        [session.id.to_string()],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(
                    count, 1,
                    "repeated repair retains one historical invocation"
                );
            }
            assert_eq!(
                store.session_model_invocation_id(historical.id).unwrap(),
                historical_invocation
            );
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn reopen_backfills_legacy_audit_with_empty_digest() {
        assert_malformed_legacy_audit_backfills_and_binds("sha256:", false);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn reopen_backfills_legacy_audit_with_short_digest() {
        assert_malformed_legacy_audit_backfills_and_binds("sha256:abc", false);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn reopen_backfills_legacy_audit_with_non_hex_digest() {
        assert_malformed_legacy_audit_backfills_and_binds(
            &format!("sha256:{}g", "0".repeat(63)),
            false,
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn reopen_backfills_legacy_audit_with_uppercase_digest() {
        assert_malformed_legacy_audit_backfills_and_binds(
            &format!("sha256:{}A", "0".repeat(63)),
            false,
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn reopen_backfills_legacy_audit_with_long_digest() {
        assert_malformed_legacy_audit_backfills_and_binds(
            &format!("sha256:{}", "0".repeat(65)),
            false,
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn reopen_backfills_legacy_audit_with_unexpected_settlement_field() {
        assert_malformed_legacy_audit_backfills_and_binds(
            &format!("sha256:{}", "0".repeat(64)),
            true,
        );
    }
}
