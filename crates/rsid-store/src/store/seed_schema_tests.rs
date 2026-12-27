//! #9591: Unit tests for the Seed-owned SQLite schema baseline, legacy L12
//! transparent upgrade, WAL-aware fail-closed version fences, Seed-aware
//! recovery replacement, and `Store::open` interop.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::Utc;
use rsi_common::issue_workspace::CreateIssueV2RequestV1;
use rsi_common::types::{
    ConversationEvent, EventType, PendingQuestion, Project, QuestionItem, QuestionOption, Role,
    SessionProvider, SessionStatus,
};
use rusqlite::config::DbConfig;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization, TransactionOperation};
use rusqlite::{Connection, params};
use uuid::Uuid;

use super::manager_actions::OperatorPause;
use super::seed_schema::{
    REQUIRED_SEED_TABLES, SEED_ADDITIVE_D2_TABLES, SEED_SCHEMA_BASELINE_VERSION,
    SEED_SCHEMA_BASELINE_VERSION_KEY, is_native_seed_baseline_db,
};
use super::turns::{ContinueAttempt, ContinueCommit};
use super::{LATEST_SCHEMA_VERSION, Store};
use crate::error::DaemonError;
use crate::test_support::make_test_session;

const FORBIDDEN_LEGACY_PREFIXES: &[&str] = &[
    "topology_",
    "rolling_queue_",
    "satellite_",
    "scheduled_jobs",
    "harness_manager_",
    "cold_archive",
];

type ColumnSpec = (i64, String, String, i64, Option<String>, i64);
type ForeignKeySpec = (String, String, String, String, String);

fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn table_columns(conn: &Connection, table: &str) -> Vec<ColumnSpec> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .expect("pragma table_info");
    stmt.query_map([], |row| {
        Ok((
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get(4)?,
            row.get(5)?,
        ))
    })
    .expect("query table_info")
    .collect::<rusqlite::Result<Vec<_>>>()
    .expect("collect table_info")
}

fn table_indexes(conn: &Connection, table: &str) -> BTreeMap<String, String> {
    let mut stmt = conn
        .prepare(
            "SELECT name, sql FROM main.sqlite_master
             WHERE type = 'index' AND tbl_name = ?1 AND sql IS NOT NULL
             ORDER BY name",
        )
        .expect("prepare index query");
    stmt.query_map([table], |row| {
        let name: String = row.get(0)?;
        let sql: String = row.get(1)?;
        Ok((name, normalize_sql(&sql)))
    })
    .expect("query indexes")
    .collect::<rusqlite::Result<BTreeMap<_, _>>>()
    .expect("collect indexes")
}

fn table_triggers(conn: &Connection, table: &str) -> BTreeMap<String, String> {
    let mut stmt = conn
        .prepare(
            "SELECT name, sql FROM main.sqlite_master
             WHERE type = 'trigger' AND tbl_name = ?1 AND sql IS NOT NULL
             ORDER BY name",
        )
        .expect("prepare trigger query");
    stmt.query_map([table], |row| {
        let name: String = row.get(0)?;
        let sql: String = row.get(1)?;
        Ok((name, normalize_sql(&sql)))
    })
    .expect("query triggers")
    .collect::<rusqlite::Result<BTreeMap<_, _>>>()
    .expect("collect triggers")
}

fn table_foreign_keys(conn: &Connection, table: &str) -> BTreeSet<ForeignKeySpec> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA foreign_key_list({table})"))
        .expect("pragma foreign_key_list");
    stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, String>(6)?,
        ))
    })
    .expect("query foreign_key_list")
    .collect::<rusqlite::Result<BTreeSet<_>>>()
    .expect("collect foreign_key_list")
}

fn normalize_sql(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut prev_space = false;
    for ch in sql.chars() {
        if ch.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_string()
}

fn assert_no_forbidden_legacy_objects(conn: &Connection) {
    let mut stmt = conn
        .prepare("SELECT type, name FROM main.sqlite_master WHERE name NOT GLOB 'sqlite_*'")
        .expect("query sqlite_master");
    let objects: Vec<(String, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("map sqlite_master")
        .collect::<rusqlite::Result<Vec<_>>>()
        .expect("collect sqlite_master");
    let offenders: Vec<String> = objects
        .into_iter()
        .filter(|(_, name)| {
            FORBIDDEN_LEGACY_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix))
        })
        .map(|(kind, name)| format!("{kind}:{name}"))
        .collect();
    assert!(
        offenders.is_empty(),
        "seed baseline database must contain zero retired legacy objects, found: {offenders:?}"
    );
}

fn assert_wal_header_format(path: &Path, label: &str) {
    let bytes = std::fs::read(path).expect("read sqlite header");
    assert!(
        bytes.len() >= 20 && bytes[18] == 2 && bytes[19] == 2,
        "{label}: expected WAL header format bytes [2, 2], got {:?}",
        bytes.get(18..20)
    );
}

fn deny_tx_ops(store: &mut Store, deny_commit: bool, deny_rollback: bool) {
    store.conn.flush_prepared_statement_cache();
    store
        .conn
        .authorizer(Some(move |ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Transaction {
                operation: TransactionOperation::Unknown,
            } if deny_commit => Authorization::Deny,
            AuthAction::Transaction {
                operation: TransactionOperation::Rollback,
            } if deny_rollback => Authorization::Deny,
            _ => Authorization::Allow,
        }))
        .expect("install authorizer");
}

#[test]
fn seed_baseline_matches_legacy_schema_columns_indexes_fks_and_triggers() {
    let legacy = Store::open_in_memory().expect("legacy open_in_memory");
    let seed = Store::open_seed_in_memory().expect("seed open_seed_in_memory");

    let integrity: String = seed
        .conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .expect("integrity_check");
    assert_eq!(integrity, "ok");
    let fk_violations: i64 = seed
        .conn
        .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
            row.get(0)
        })
        .expect("foreign_key_check");
    assert_eq!(fk_violations, 0);

    // #9591: only FKs targeting these three retired legacy tables
    // (ideas/idea_events/scheduled_jobs) are omitted on a fresh seed.db.
    let allowed_dropped_fk_targets: BTreeSet<&str> =
        BTreeSet::from(["scheduled_jobs", "ideas", "idea_events"]);

    // #9591: legacy indexes on kept tables that belong strictly to retired
    // subsystems (recovery attestation / legacy topology / old manager /
    // source-worktree cohort settlement / offloaded content) are permitted
    // to be omitted; every Seed-owned index must match byte-for-byte.
    let legacy_only_indexes: BTreeSet<&str> = BTreeSet::from([
        "recovery_attestation_session_evidence",
        "recovery_legacy_session_evidence",
        "idx_model_invocations_recursive",
        "idx_sessions_topology_node",
        "idx_sessions_scheduled_job_id",
        "idx_sessions_issue_tracker_identifier",
        "idx_conversation_events_offload_id",
        "harness_manager_notice_group_epic_page",
        "idx_swc_v120_custody_participants",
        "idx_swc_v120_sessions_sandbox_root",
        "idx_swc_v120_sessions_working_dir",
        "idx_swc_v120_roots_custody_generation",
        "idx_swc_v120_roots_repository_exact",
        "idx_swc_v120_roots_repository_page",
        "idx_swc_v120_roots_repository_ref",
        "idx_swc_v120_custody_events",
        "idx_swc_v120_execution_custody_health",
        "idx_swc_v120_execution_cwd",
    ]);

    // #9591: legacy triggers on kept tables that belong strictly to retired
    // subsystems (`recovery_attestation_session_members`, `epic_lead_generations`,
    // `harness_manager_rotation_edges`, `session_wake_origins`,
    // `cold_archive_sessions`, `manager_nodes`, `execution_origin_*`,
    // `source_worktree_session_dependency_health`) are omitted on fresh seed.db.
    let legacy_only_triggers: BTreeSet<&str> = BTreeSet::from([
        "recovery_attestation_members_insert",
        "recovery_attestation_members_update",
        "recovery_attestation_members_delete",
        "sessions_epic_lead_generation_insert",
        "sessions_epic_lead_generation_change",
        "harness_manager_rotation_retire_on_restore",
        "session_wake_origins_record",
        "sessions_cold_status_guard",
        "conversation_events_cold_insert_guard",
        "manager_node_epic_insert_overlap",
        "manager_node_epic_update_overlap",
        "sessions_execution_origin_delete_guard",
        "sessions_execution_origin_write_guard",
        "sessions_v120_session_health_after_delete",
        "sessions_v120_session_health_after_insert",
        "sessions_v120_session_health_after_update",
        "custody_roots_v120_session_health_after_delete",
        "custody_roots_v120_session_health_after_insert",
        "custody_roots_v120_session_health_after_update",
        "execution_projections_v120_session_health_after_delete",
        "execution_projections_v120_session_health_after_insert",
        "execution_projections_v120_session_health_after_update",
    ]);

    // #9591: V176 relaxed `conversation_event_provenance_no_delete` with a
    // `cold_archive_sessions` deletion exemption; Seed retains the strictly
    // stronger unconditional guard because `cold_archive_sessions` is retired.
    let allowed_stronger_seed_triggers: BTreeSet<&str> =
        BTreeSet::from(["conversation_event_provenance_no_delete"]);

    let mut mismatches = Vec::new();
    for &table in REQUIRED_SEED_TABLES {
        let legacy_cols = table_columns(&legacy.conn, table);
        let seed_cols = table_columns(&seed.conn, table);
        if legacy_cols.is_empty() {
            mismatches.push(format!("legacy schema missing required table `{table}`"));
            continue;
        }
        if seed_cols != legacy_cols {
            mismatches.push(format!(
                "column mismatch on `{table}`:\n  seed:   {seed_cols:?}\n  legacy: {legacy_cols:?}"
            ));
        }

        let legacy_fks = table_foreign_keys(&legacy.conn, table);
        let seed_fks = table_foreign_keys(&seed.conn, table);
        let expected_fks: BTreeSet<ForeignKeySpec> = legacy_fks
            .into_iter()
            .filter(|(ref_table, _, _, _, _)| {
                !allowed_dropped_fk_targets.contains(ref_table.as_str())
            })
            .collect();
        if seed_fks != expected_fks {
            mismatches.push(format!(
                "FK mismatch on `{table}`:\n  seed:   {seed_fks:?}\n  legacy: {expected_fks:?}"
            ));
        }

        let legacy_idx = table_indexes(&legacy.conn, table);
        let seed_idx = table_indexes(&seed.conn, table);
        for (idx_name, seed_sql) in &seed_idx {
            match legacy_idx.get(idx_name) {
                None => mismatches.push(format!(
                    "Seed index `{idx_name}` on `{table}` does not exist in legacy schema"
                )),
                Some(legacy_sql) if seed_sql.replace(' ', "") != legacy_sql.replace(' ', "") => {
                    mismatches.push(format!(
                        "index DDL mismatch for `{idx_name}` on `{table}`:\n  seed:   {seed_sql}\n  legacy: {legacy_sql}"
                    ));
                }
                Some(_) => {}
            }
        }
        for idx_name in legacy_idx.keys() {
            if !legacy_only_indexes.contains(idx_name.as_str()) && !seed_idx.contains_key(idx_name)
            {
                mismatches.push(format!(
                    "Seed baseline missing legacy index `{idx_name}` on `{table}`: {}",
                    legacy_idx[idx_name]
                ));
            }
        }

        let legacy_trgs = table_triggers(&legacy.conn, table);
        let seed_trgs = table_triggers(&seed.conn, table);
        for (trg_name, seed_sql) in &seed_trgs {
            match legacy_trgs.get(trg_name) {
                None => mismatches.push(format!(
                    "Seed trigger `{trg_name}` on `{table}` does not exist in legacy schema"
                )),
                Some(legacy_sql)
                    if !allowed_stronger_seed_triggers.contains(trg_name.as_str())
                        && seed_sql.replace(' ', "") != legacy_sql.replace(' ', "") =>
                {
                    mismatches.push(format!(
                        "trigger DDL mismatch for `{trg_name}` on `{table}`:\n  seed:   {seed_sql}\n  legacy: {legacy_sql}"
                    ));
                }
                Some(_) => {}
            }
        }
        for trg_name in legacy_trgs.keys() {
            if !legacy_only_triggers.contains(trg_name.as_str())
                && !seed_trgs.contains_key(trg_name)
            {
                mismatches.push(format!(
                    "Seed baseline missing legacy trigger `{trg_name}` on `{table}`: {}",
                    legacy_trgs[trg_name]
                ));
            }
        }
    }

    let reclaim_triggers = table_triggers(&seed.conn, "sandbox_target_reclaim_intents");
    for required in [
        "sandbox_target_reclaim_intents_v119_identity_immutable",
        "sandbox_target_reclaim_intents_v119_forward_update",
        "sandbox_target_reclaim_intents_v119_terminal_delete",
    ] {
        assert!(
            reclaim_triggers.contains_key(required),
            "missing required V119 guard trigger `{required}`"
        );
    }

    // #9598: fresh Seed baseline owns the 38 legacy-parity tables plus the 2
    // additive D2 memory tables (`seed_session_launch_provenance`,
    // `seed_memory_items`) = 40 tables total, while legacy `Store::open` stays
    // untouched.
    let mut seed_tables_stmt = seed
        .conn
        .prepare(
            "SELECT name FROM main.sqlite_master WHERE type = 'table' AND name NOT GLOB 'sqlite_*'",
        )
        .expect("query seed tables");
    let seed_tables: BTreeSet<String> = seed_tables_stmt
        .query_map([], |row| row.get::<_, String>(0))
        .expect("map seed tables")
        .collect::<rusqlite::Result<BTreeSet<_>>>()
        .expect("collect seed tables");
    let mut expected_seed_tables: BTreeSet<String> = REQUIRED_SEED_TABLES
        .iter()
        .map(|name| (*name).to_string())
        .collect();
    expected_seed_tables.extend(
        SEED_ADDITIVE_D2_TABLES
            .iter()
            .map(|name| (*name).to_string()),
    );
    assert_eq!(expected_seed_tables.len(), 40);
    assert_eq!(seed_tables, expected_seed_tables);

    // #9591: SQLite re-parses every trigger in `main.sqlite_master` during
    // `ALTER TABLE ... RENAME`, proving zero triggers reference omitted tables.
    seed.conn
        .execute_batch(
            "ALTER TABLE pending_question_publications RENAME TO pqp_schema_check;
             ALTER TABLE pqp_schema_check RENAME TO pending_question_publications;",
        )
        .expect(
            "ALTER TABLE RENAME must validate all Seed baseline triggers with zero dangling tables",
        );

    assert!(
        mismatches.is_empty(),
        "Seed baseline vs legacy L12 parity mismatches:\n{}",
        mismatches.join("\n")
    );
}

#[test]
fn fresh_seed_store_has_baseline_metadata_permissions_and_zero_retired_tables() {
    let mem = Store::open_seed_in_memory().expect("open_seed_in_memory");
    assert_eq!(
        mem.schema_user_version().expect("user_version"),
        i64::from(SEED_SCHEMA_BASELINE_VERSION)
    );
    assert_eq!(
        mem.get_daemon_setting(SEED_SCHEMA_BASELINE_VERSION_KEY)
            .expect("baseline setting")
            .as_deref(),
        Some("1")
    );
    assert_eq!(
        mem.get_daemon_setting(super::model_control::KEY_MODEL_CONTROL_MODE)
            .expect("model_control_mode")
            .as_deref(),
        Some("normal")
    );
    assert_no_forbidden_legacy_objects(&mem.conn);

    for table in [
        "topology_executions",
        "topology_node_attempts",
        "harness_manager_v2_operations",
    ] {
        let err = mem
            .conn
            .execute(&format!("INSERT INTO {table} DEFAULT VALUES"), [])
            .expect_err("retired TEMP table must be read-only");
        assert!(
            err.to_string().contains("read-only in seed schema"),
            "unexpected error inserting into {table}: {err}"
        );
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("seed.db");
    let store = Store::open_seed(&db_path).expect("open_seed fresh on disk");
    assert_eq!(
        store.schema_user_version().expect("user_version"),
        i64::from(SEED_SCHEMA_BASELINE_VERSION)
    );
    assert_eq!(
        store
            .get_daemon_setting(SEED_SCHEMA_BASELINE_VERSION_KEY)
            .expect("baseline setting")
            .as_deref(),
        Some("1")
    );
    let journal_mode: String = store
        .conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .expect("journal_mode");
    assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
    let auto_vacuum: i64 = store
        .conn
        .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
        .expect("auto_vacuum");
    assert_eq!(auto_vacuum, 2);
    let foreign_keys: i64 = store
        .conn
        .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
        .expect("foreign_keys");
    assert_eq!(foreign_keys, 1);
    let busy_timeout: i64 = store
        .conn
        .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
        .expect("busy_timeout");
    assert_eq!(busy_timeout, 10_000);
    let mode = std::fs::metadata(&db_path)
        .expect("seed.db metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "seed.db must be 0600, got {mode:#o}");
    assert_no_forbidden_legacy_objects(&store.conn);
    assert!(
        !dir.path().join("backups").exists(),
        "fresh open_seed must never create legacy migration backups"
    );
    drop(store);

    let raw = Connection::open(&db_path).expect("raw open");
    assert_no_forbidden_legacy_objects(&raw);
    drop(raw);

    let reopened = Store::open_seed(&db_path).expect("reopen open_seed");
    assert_eq!(
        reopened.schema_user_version().expect("reopen user_version"),
        i64::from(SEED_SCHEMA_BASELINE_VERSION)
    );
    assert_no_forbidden_legacy_objects(&reopened.conn);
    drop(reopened);

    // #9591: an existing 0-byte file on disk must also pass immutable preflight
    // and initialize cleanly as a fresh Seed baseline database.
    let zero_byte_path = dir.path().join("zero-byte.db");
    std::fs::File::create(&zero_byte_path).expect("create 0-byte file");
    let zero_store = Store::open_seed(&zero_byte_path).expect("open_seed on 0-byte file");
    assert_eq!(
        zero_store.schema_user_version().expect("user_version"),
        i64::from(SEED_SCHEMA_BASELINE_VERSION)
    );
    assert_no_forbidden_legacy_objects(&zero_store.conn);
}

#[test]
fn fresh_seed_store_exercises_seed_reachable_store_methods() {
    let mut store = Store::open_seed_in_memory().expect("open_seed_in_memory");

    let project = Project {
        id: Uuid::new_v4(),
        name: "seed-baseline-proj".to_string(),
        path: Some("/tmp/seed-baseline-proj".into()),
        description: Some("baseline test".to_string()),
        color: Project::DEFAULT_COLOR.to_string(),
        context_files: None,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    store.insert_project(&project).expect("insert_project");

    let empty_project = Project {
        id: Uuid::new_v4(),
        name: "seed-delete-proj".to_string(),
        path: None,
        description: None,
        color: Project::DEFAULT_COLOR.to_string(),
        context_files: None,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    store
        .insert_project(&empty_project)
        .expect("insert empty_project");
    store
        .delete_project(empty_project.id)
        .expect("delete_project exercises manager_authority_epochs and TEMP views");

    let mut session = make_test_session();
    session.provider = SessionProvider::Claude;
    session.claude_session_id = Some("seed-native-1".to_string());
    session.project_id = Some(project.id);
    session.status = SessionStatus::Running;
    store.insert_session(&session).expect("insert_session");

    let question = PendingQuestion {
        questions: vec![QuestionItem {
            question: "Proceed?".to_string(),
            header: "Confirm".to_string(),
            options: vec![QuestionOption {
                label: "Yes".to_string(),
                description: "Continue".to_string(),
            }],
            multi_select: false,
        }],
    };
    let event = ConversationEvent {
        id: 0,
        session_id: session.id,
        sequence: 1,
        event_type: EventType::ToolUse,
        role: Some(Role::Assistant),
        created_at: Utc::now(),
        content: "AskUserQuestion".to_string(),
        tool_name: Some("AskUserQuestion".to_string()),
        tool_input: Some(Box::new(
            serde_json::to_value(&question).expect("question json"),
        )),
        offload_id: None,
        tool_use_id: Some("toolu_seed_1".to_string()),
        metadata: None,
    };
    store
        .publish_pending_question_event(&event, None, &question)
        .expect("publish_pending_question_event");
    store
        .update_session_status(session.id, SessionStatus::WaitingApproval)
        .expect("update_session_status");

    let (msg, inserted) = store
        .queue_operator_message_with_resume(session.id, "queued follow-up", "k-seed-1", false)
        .expect("queue_operator_message_with_resume");
    assert!(inserted);
    assert_eq!(msg.content, "queued follow-up");
    assert_eq!(
        store
            .list_operator_messages(session.id)
            .expect("list_operator_messages")
            .len(),
        1
    );

    let (auth_sessions, auth_invocations) = store
        .authorize_startup_process_ids(&[session.id], &[], Instant::now() + Duration::from_secs(5))
        .expect("authorize_startup_process_ids");
    assert!(auth_sessions.contains(&session.id));
    assert!(auth_invocations.is_empty());

    assert_eq!(
        store
            .reconcile_running_model_invocations_preserving(&HashSet::new())
            .expect("reconcile_running_model_invocations_preserving"),
        0
    );
    assert!(
        store
            .list_active_provider_turn_custody()
            .expect("list_active_provider_turn_custody")
            .is_empty()
    );
    let mc_status = store
        .build_model_control_status(10)
        .expect("build_model_control_status");
    assert_eq!(mc_status.active_invocations.len(), 0);
    assert!(
        store
            .load_provider_rate_limit_snapshots()
            .expect("load_provider_rate_limit_snapshots")
            .is_empty()
    );

    let created_issue = store
        .create_issue_workspace(&CreateIssueV2RequestV1 {
            project_id: project.id,
            title: "Baseline issue".to_string(),
            body: "Created on fresh Seed baseline".to_string(),
            priority: Some(2),
            labels: vec!["seed".to_string()],
            assignee: None,
            idempotency_key: "issue-seed-baseline-1".to_string(),
        })
        .expect("create_issue_workspace");
    assert_eq!(created_issue.issue.display_number, 1);

    let fk_violations: i64 = store
        .conn
        .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
            row.get(0)
        })
        .expect("foreign_key_check");
    assert_eq!(fk_violations, 0);
}

#[test]
fn legacy_l12_store_upgrades_transparently_and_skips_legacy_validators() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("seed.db");

    let mut legacy = Store::open(&db_path).expect("create legacy L12 db");
    assert_eq!(
        legacy.schema_user_version().expect("legacy user_version"),
        i64::from(LATEST_SCHEMA_VERSION)
    );
    assert!(
        legacy
            .get_daemon_setting(SEED_SCHEMA_BASELINE_VERSION_KEY)
            .expect("baseline setting absent on legacy")
            .is_none()
    );

    let project = Project {
        id: Uuid::new_v4(),
        name: "legacy-l12-proj".to_string(),
        path: Some("/tmp/legacy-l12-proj".into()),
        description: None,
        color: Project::DEFAULT_COLOR.to_string(),
        context_files: None,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    legacy.insert_project(&project).expect("insert project");

    let mut session = make_test_session();
    session.provider = SessionProvider::Claude;
    session.claude_session_id = Some("legacy-native-1".to_string());
    session.project_id = Some(project.id);
    session.status = SessionStatus::Running;
    legacy.insert_session(&session).expect("insert session");

    let question = PendingQuestion {
        questions: vec![QuestionItem {
            question: "Keep legacy data?".to_string(),
            header: "Upgrade".to_string(),
            options: vec![QuestionOption {
                label: "Yes".to_string(),
                description: "Preserve all rows".to_string(),
            }],
            multi_select: false,
        }],
    };
    let event = ConversationEvent {
        id: 0,
        session_id: session.id,
        sequence: 1,
        event_type: EventType::ToolUse,
        role: Some(Role::Assistant),
        created_at: Utc::now(),
        content: "AskUserQuestion".to_string(),
        tool_name: Some("AskUserQuestion".to_string()),
        tool_input: Some(Box::new(
            serde_json::to_value(&question).expect("question json"),
        )),
        offload_id: None,
        tool_use_id: Some("toolu_legacy_1".to_string()),
        metadata: None,
    };
    legacy
        .publish_pending_question_event(&event, None, &question)
        .expect("publish pending question");
    legacy
        .update_session_status(session.id, SessionStatus::WaitingApproval)
        .expect("set WaitingApproval");
    let (queued, _) = legacy
        .queue_operator_message_with_resume(session.id, "legacy queued msg", "k-legacy-1", false)
        .expect("queue operator message");
    legacy
        .set_daemon_setting("worker_fs_isolation", "enforce")
        .expect("set worker_fs_isolation");

    // #9591: drop legacy V129 table `topology_events` to prove Store::open fails
    // its legacy catalog validator while Store::open_seed skips legacy validators.
    legacy
        .conn
        .execute_batch("DROP TABLE topology_events;")
        .expect("drop legacy topology_events table");
    drop(legacy);

    assert!(
        Store::open(&db_path).is_err(),
        "legacy Store::open must reject dropped topology_events via V129 validator"
    );

    // #9591: remove any backup directory created by the legacy Store::open probe
    // above so we verify Store::open_seed itself never triggers migration_backup.
    let backups_dir = dir.path().join("backups");
    if backups_dir.exists() {
        std::fs::remove_dir_all(&backups_dir).expect("clear legacy backups dir");
    }

    let upgraded = Store::open_seed(&db_path).expect("Store::open_seed upgrades L12");
    assert_eq!(
        upgraded.schema_user_version().expect("user_version"),
        i64::from(LATEST_SCHEMA_VERSION)
    );
    assert_eq!(
        upgraded
            .get_daemon_setting(SEED_SCHEMA_BASELINE_VERSION_KEY)
            .expect("baseline stamped")
            .as_deref(),
        Some("1")
    );
    assert_eq!(
        upgraded
            .get_daemon_setting("worker_fs_isolation")
            .expect("worker_fs_isolation preserved")
            .as_deref(),
        Some("enforce")
    );
    assert!(
        upgraded
            .get_project(project.id)
            .expect("get_project")
            .is_some()
    );
    let mut loaded_session = upgraded
        .get_session(session.id)
        .expect("get_session")
        .expect("session preserved");
    assert_eq!(loaded_session.status, SessionStatus::WaitingApproval);
    assert!(loaded_session.pending_question.is_some());
    assert!(
        upgraded
            .pending_question_publication_id_for_read(&mut loaded_session)
            .expect("pending_question_publication_id_for_read")
            .is_some()
    );
    let messages = upgraded
        .list_operator_messages(session.id)
        .expect("list_operator_messages");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].id, queued.id);
    assert_eq!(messages[0].content, "legacy queued msg");
    assert!(
        !dir.path().join("backups").exists(),
        "open_seed must never create legacy migration backups"
    );
    drop(upgraded);

    let reopened = Store::open_seed(&db_path).expect("reopen upgraded L12");
    assert_eq!(
        reopened
            .get_daemon_setting(SEED_SCHEMA_BASELINE_VERSION_KEY)
            .expect("baseline setting")
            .as_deref(),
        Some("1")
    );
    assert_eq!(
        reopened
            .get_session(session.id)
            .expect("get_session")
            .expect("session still intact")
            .status,
        SessionStatus::WaitingApproval
    );
}

#[test]
fn fail_closed_version_fences_refuse_before_any_mutation() {
    let dir = tempfile::tempdir().expect("tempdir");

    let assert_refused_unmodified_no_sidecars =
        |path: &Path, expect_too_new: bool, expect_wal: bool, label: &str| {
            let wal = sidecar_path(path, "-wal");
            let shm = sidecar_path(path, "-shm");
            if expect_wal {
                assert_wal_header_format(path, label);
            }
            assert!(
                !wal.exists() && !shm.exists(),
                "{label}: precondition expects checkpointed DB without sidecars"
            );
            let before = std::fs::read(path).expect("read bytes before");
            let err = match Store::open_seed(path) {
                Ok(_) => panic!("{label}: open_seed must fail closed"),
                Err(err) => err,
            };
            if expect_too_new {
                assert!(
                    matches!(err, DaemonError::SchemaTooNew { .. }),
                    "{label}: expected SchemaTooNew, got {err:?}"
                );
            } else {
                assert!(
                    matches!(err, DaemonError::Store(_)),
                    "{label}: expected Store error, got {err:?}"
                );
            }
            let after = std::fs::read(path).expect("read bytes after");
            assert_eq!(
                before, after,
                "{label}: database bytes were mutated despite refusal"
            );
            assert!(
                !wal.exists() && !shm.exists(),
                "{label}: refusal must not create WAL/SHM sidecars"
            );
        };

    // #9591: real checkpointed WAL-mode databases (no `-wal`/`-shm` sidecars)
    // must be inspected immutably so refusal leaves zero sidecars and zero byte diffs.
    let future_baseline = dir.path().join("future-baseline-wal.db");
    {
        let store = Store::open_seed(&future_baseline).expect("init fresh");
        store
            .set_daemon_setting(SEED_SCHEMA_BASELINE_VERSION_KEY, "999")
            .expect("stamp 999");
    }
    assert_refused_unmodified_no_sidecars(
        &future_baseline,
        true,
        true,
        "checkpointed WAL seed_schema_baseline_version=999",
    );

    let future_l12 = dir.path().join("future-l12-wal.db");
    {
        let store = Store::open(&future_l12).expect("init L12");
        store
            .set_daemon_setting(SEED_SCHEMA_BASELINE_VERSION_KEY, "999")
            .expect("stamp 999 on L12");
    }
    assert_refused_unmodified_no_sidecars(
        &future_l12,
        true,
        true,
        "checkpointed WAL L12 seed_schema_baseline_version=999",
    );

    let future_uv_wal = dir.path().join("future-uv-wal.db");
    {
        let store = Store::open_seed(&future_uv_wal).expect("init fresh");
        store
            .conn
            .pragma_update(None, "user_version", 999_999)
            .expect("set user_version=999999");
    }
    assert_refused_unmodified_no_sidecars(
        &future_uv_wal,
        true,
        true,
        "checkpointed WAL user_version=999999",
    );

    let future_uv_delete = dir.path().join("future-uv-delete.db");
    {
        let conn = Connection::open(&future_uv_delete).expect("raw create");
        conn.pragma_update(None, "user_version", 999_999)
            .expect("set user_version=999999");
    }
    assert_refused_unmodified_no_sidecars(
        &future_uv_delete,
        true,
        false,
        "DELETE user_version=999999",
    );

    let skewed_uv = dir.path().join("skewed-uv-wal.db");
    {
        let store = Store::open_seed(&skewed_uv).expect("init fresh");
        store
            .conn
            .pragma_update(None, "user_version", SEED_SCHEMA_BASELINE_VERSION + 1)
            .expect("bump user_version=2");
    }
    assert_refused_unmodified_no_sidecars(
        &skewed_uv,
        true,
        true,
        "checkpointed WAL baseline=1 with user_version=2",
    );

    for bad in ["abc", "", "0", "-1", "1 "] {
        let bad_path = dir.path().join(format!("bad-{}.db", bad.replace(' ', "_")));
        {
            let store = Store::open_seed(&bad_path).expect("init fresh");
            store
                .set_daemon_setting(SEED_SCHEMA_BASELINE_VERSION_KEY, bad)
                .expect("stamp bad");
        }
        assert_refused_unmodified_no_sidecars(
            &bad_path,
            false,
            true,
            &format!("checkpointed WAL malformed baseline {bad:?}"),
        );
    }

    let overflow_path = dir.path().join("overflow-wal.db");
    {
        let store = Store::open_seed(&overflow_path).expect("init fresh");
        store
            .set_daemon_setting(SEED_SCHEMA_BASELINE_VERSION_KEY, "99999999999999999999")
            .expect("stamp overflow");
    }
    assert_refused_unmodified_no_sidecars(
        &overflow_path,
        true,
        true,
        "checkpointed WAL overflow baseline",
    );

    let pre_latest = dir.path().join("pre-latest.db");
    {
        let conn = Connection::open(&pre_latest).expect("raw create");
        conn.execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY); PRAGMA user_version = 10;",
        )
        .expect("seed v10");
    }
    assert_refused_unmodified_no_sidecars(
        &pre_latest,
        false,
        false,
        "pre-latest legacy user_version=10",
    );

    let partial_l12 = dir.path().join("partial-l12-wal.db");
    {
        let store = Store::open(&partial_l12).expect("init L12");
        store
            .conn
            .execute_batch("DROP TABLE operator_message_rebinds;")
            .expect("drop required table");
    }
    assert_refused_unmodified_no_sidecars(
        &partial_l12,
        false,
        true,
        "checkpointed WAL L12 missing required table operator_message_rebinds",
    );

    let stray_zero = dir.path().join("stray-zero.db");
    {
        let conn = Connection::open(&stray_zero).expect("raw create");
        conn.execute_batch("CREATE TABLE stray_table (id TEXT PRIMARY KEY);")
            .expect("create stray_table");
    }
    assert_refused_unmodified_no_sidecars(
        &stray_zero,
        false,
        false,
        "non-empty table user_version=0",
    );

    // #9591: `user_version == 0` with only a user VIEW or a `sqliteX` table
    // must be rejected by `type IN ('table','view','index','trigger')` and
    // `name NOT GLOB 'sqlite_*'` (where `_` is literal, not a LIKE wildcard).
    let view_only_zero = dir.path().join("view-only-zero.db");
    {
        let conn = Connection::open(&view_only_zero).expect("raw create");
        conn.execute_batch("CREATE VIEW stray_view AS SELECT 1 AS ok;")
            .expect("create stray_view");
    }
    assert_refused_unmodified_no_sidecars(
        &view_only_zero,
        false,
        false,
        "view-only user_version=0",
    );

    let sqlitex_zero = dir.path().join("sqlitex-zero.db");
    {
        let conn = Connection::open(&sqlitex_zero).expect("raw create");
        conn.execute_batch("CREATE TABLE sqliteX (id TEXT PRIMARY KEY);")
            .expect("create sqliteX");
    }
    assert_refused_unmodified_no_sidecars(
        &sqlitex_zero,
        false,
        false,
        "sqliteX table user_version=0",
    );
}

#[test]
fn fail_closed_live_uncheckpointed_wal_refusal_never_checkpoints_or_mutates() {
    let dir = tempfile::tempdir().expect("tempdir");

    let run_live_wal_case = |filename: &str, hold_writer: bool, bump_sql: &str| {
        let db_path = dir.path().join(filename);
        let wal_path = sidecar_path(&db_path, "-wal");
        {
            let _store = Store::open_seed(&db_path).expect("init baseline db");
        }
        assert_wal_header_format(&db_path, filename);

        // #9591: write the newer schema marker into uncheckpointed WAL frames
        // with autocheckpoint and checkpoint-on-close disabled so `seed.db`
        // still carries the old v1 state while `-wal` holds the future state.
        let writer = Connection::open(&db_path).expect("open WAL writer");
        writer
            .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
            .expect("disable ckpt on close");
        writer
            .execute_batch("PRAGMA wal_autocheckpoint=0;")
            .expect("disable autocheckpoint");
        writer.execute_batch(bump_sql).expect("write newer marker");
        let _held = if hold_writer {
            Some(writer)
        } else {
            drop(writer);
            None
        };

        assert!(
            wal_path.exists() && std::fs::metadata(&wal_path).expect("wal meta").len() > 0,
            "{filename}: precondition expects non-empty uncheckpointed -wal file"
        );
        let db_before = std::fs::read(&db_path).expect("read db before");
        let wal_before = std::fs::read(&wal_path).expect("read wal before");

        let err = match Store::open_seed(&db_path) {
            Ok(_) => panic!("{filename}: open_seed must refuse uncheckpointed newer WAL frames"),
            Err(err) => err,
        };
        assert!(
            matches!(err, DaemonError::SchemaTooNew { .. }),
            "{filename}: expected SchemaTooNew, got {err:?}"
        );

        let db_after = std::fs::read(&db_path).expect("read db after");
        let wal_after = std::fs::read(&wal_path).expect("read wal after");
        assert_eq!(
            db_before, db_after,
            "{filename}: seed.db was checkpointed or mutated on refused open"
        );
        assert_eq!(
            wal_before, wal_after,
            "{filename}: seed.db-wal was mutated on refused open"
        );
    };

    run_live_wal_case(
        "live-wal-baseline-closed.db",
        false,
        "UPDATE daemon_settings SET value = '999' WHERE key = 'seed_schema_baseline_version';",
    );
    run_live_wal_case(
        "live-wal-baseline-open.db",
        true,
        "UPDATE daemon_settings SET value = '999' WHERE key = 'seed_schema_baseline_version';",
    );
    run_live_wal_case(
        "live-wal-user-version-closed.db",
        false,
        "PRAGMA user_version = 999999;",
    );
    run_live_wal_case(
        "live-wal-user-version-open.db",
        true,
        "PRAGMA user_version = 999999;",
    );
}

#[test]
fn open_existing_recovery_and_poisoned_writer_replacement_on_seed_db() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("seed-recovery.db");
    let mut store = Store::open_seed(&db_path).expect("open_seed");

    let project = Project {
        id: Uuid::new_v4(),
        name: "recovery-proj".to_string(),
        path: Some("/tmp/recovery-proj".into()),
        description: None,
        color: Project::DEFAULT_COLOR.to_string(),
        context_files: None,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    store.insert_project(&project).expect("insert_project");

    let (sid, prior_inv, next_inv) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let mut session = make_test_session();
    session.id = sid;
    session.project_id = Some(project.id);
    session.status = SessionStatus::Completed;
    store.insert_session(&session).expect("insert_session");
    store
        .set_session_model_invocation(sid, Some(prior_inv))
        .expect("set prior invocation");
    store
        .set_operator_pause(sid, OperatorPause::Hard)
        .expect("set hard pause");
    store
        .insert_event(&ConversationEvent {
            id: 0,
            session_id: sid,
            sequence: 1,
            event_type: EventType::Message,
            role: Some(Role::Assistant),
            created_at: Utc::now(),
            content: "event-1".to_string(),
            tool_name: None,
            tool_input: None,
            offload_id: None,
            tool_use_id: None,
            metadata: None,
        })
        .expect("insert initial event");

    // #9591: direct `open_existing_recovery` (both writable and read-only
    // observer) must accept native Seed DBs and install retired TEMP read shims.
    let observer = Store::open_read_only_observer(&db_path).expect("open_read_only_observer");
    let query_only: i64 = observer
        .conn
        .query_row("PRAGMA query_only", [], |row| row.get(0))
        .expect("query_only");
    assert_eq!(query_only, 1);
    let retired_count: i64 = observer
        .conn
        .query_row("SELECT count(*) FROM topology_executions", [], |row| {
            row.get(0)
        })
        .expect("observer TEMP shim query");
    assert_eq!(retired_count, 0);
    assert_eq!(
        observer
            .get_session(sid)
            .expect("observer get_session")
            .expect("session present")
            .status,
        SessionStatus::Completed
    );
    drop(observer);

    let recovered_rw =
        Store::open_existing_recovery(&db_path, true).expect("open_existing_recovery writable");
    let fk_on: i64 = recovered_rw
        .conn
        .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
        .expect("foreign_keys");
    assert_eq!(fk_on, 1);
    let retired_rw_count: i64 = recovered_rw
        .conn
        .query_row(
            "SELECT count(*) FROM harness_manager_v2_operations",
            [],
            |row| row.get(0),
        )
        .expect("writable recovery TEMP shim query");
    assert_eq!(retired_rw_count, 0);
    drop(recovered_rw);

    // #9591: exercise `turns.rs` poisoned-writer replacement on a native
    // `Store::open_seed` DB (`COMMIT` + `ROLLBACK` denied, then partial-T abort
    // + `ROLLBACK` denied), proving the replaced connection preserves update
    // hooks, SQL functions, foreign_keys, and retired TEMP shims.
    let (sess_tx, sess_rx) = std::sync::mpsc::channel();
    let (ev_tx, ev_rx) = std::sync::mpsc::channel();
    store.observe_session_rows(
        move |rowid| {
            let _ = sess_tx.send(rowid);
        },
        move |rowid| {
            let _ = ev_tx.send(rowid);
        },
    );
    let req = ContinueAttempt {
        ids: (sid, next_inv, Some(prior_inv)),
        expected: (None, None),
        target: (None, None),
        query: "seed-recovered-turn".into(),
        key: Some(("k-seed-rec".into(), "fp-seed-rec".into())),
        message_id: None,
        answer: None,
    };

    deny_tx_ops(&mut store, true, true);
    assert!(matches!(
        store.commit_continue_attempt(&req),
        ContinueCommit::RolledBack(_)
    ));
    assert!(
        store.conn.is_autocommit(),
        "poisoned native Seed writer must be replaced by a fresh autocommit connection"
    );
    assert_eq!(
        store
            .get_session(sid)
            .expect("get_session")
            .expect("row")
            .status,
        SessionStatus::Completed
    );
    assert_eq!(
        store
            .session_model_invocation_id(sid)
            .expect("invocation id"),
        Some(prior_inv)
    );

    store
        .conn
        .execute_batch(
            "CREATE TRIGGER abort_ev_seed_rec BEFORE INSERT ON conversation_events
             BEGIN SELECT RAISE(ABORT, 'partial_seed_abort'); END;",
        )
        .expect("create abort trigger");
    deny_tx_ops(&mut store, false, true);
    assert!(matches!(
        store.commit_continue_attempt(&req),
        ContinueCommit::RolledBack(_)
    ));
    assert!(store.conn.is_autocommit());

    while sess_rx.try_recv().is_ok() {}
    while ev_rx.try_recv().is_ok() {}
    store
        .conn
        .execute_batch("DROP TRIGGER abort_ev_seed_rec;")
        .expect("drop abort trigger");
    assert!(matches!(
        store.commit_continue_attempt(&req),
        ContinueCommit::Committed(Ok(2))
    ));
    let sess_rowids: Vec<i64> = std::iter::from_fn(|| sess_rx.try_recv().ok()).collect();
    let ev_rowids: Vec<i64> = std::iter::from_fn(|| ev_rx.try_recv().ok()).collect();
    assert!(
        !sess_rowids.is_empty(),
        "sessions update hook must fire after Seed writer replacement"
    );
    assert!(
        !ev_rowids.is_empty(),
        "conversation_events update hook must fire after Seed writer replacement"
    );
    assert_eq!(
        store
            .get_session(sid)
            .expect("get_session")
            .expect("row")
            .status,
        SessionStatus::Starting
    );
    assert_eq!(
        store.get_operator_pause(sid).expect("pause cleared"),
        OperatorPause::None
    );

    // #9591: verify subsequent writes requiring retired TEMP shims and custom
    // SQL functions succeed on the replaced Seed connection.
    let disposable = Project {
        id: Uuid::new_v4(),
        name: "recovery-disposable".to_string(),
        path: None,
        description: None,
        color: Project::DEFAULT_COLOR.to_string(),
        context_files: None,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    store
        .insert_project(&disposable)
        .expect("insert_project after replacement");
    store
        .delete_project(disposable.id)
        .expect("delete_project exercises retired TEMP shims after replacement");
    drop(store);

    // #9591: upgraded L12 Seed DBs must also open via `open_existing_recovery`,
    // and future baseline stamps must fail closed as `SchemaTooNew`.
    let l12_path = dir.path().join("upgraded-l12-recovery.db");
    {
        let _legacy = Store::open(&l12_path).expect("init L12");
    }
    {
        let _upgraded = Store::open_seed(&l12_path).expect("upgrade L12");
    }
    let l12_rec =
        Store::open_existing_recovery(&l12_path, true).expect("open_existing_recovery on L12");
    assert_eq!(
        l12_rec.schema_user_version().expect("user_version"),
        i64::from(LATEST_SCHEMA_VERSION)
    );
    drop(l12_rec);

    {
        let conn = Connection::open(&db_path).expect("raw open");
        conn.execute(
            "UPDATE daemon_settings SET value = '999' WHERE key = ?1",
            params![SEED_SCHEMA_BASELINE_VERSION_KEY],
        )
        .expect("bump baseline");
    }
    assert!(matches!(
        Store::open_existing_recovery(&db_path, true),
        Err(DaemonError::SchemaTooNew { .. })
    ));
    assert!(matches!(
        Store::open_read_only_observer(&db_path),
        Err(DaemonError::SchemaTooNew { .. })
    ));
}

#[test]
fn legacy_store_open_delegates_cleanly_on_native_seed_db() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("seed.db");

    let session_id = {
        let store = Store::open_seed(&db_path).expect("open_seed");
        let session = make_test_session();
        store.insert_session(&session).expect("insert_session");
        session.id
    };

    let store = Store::open(&db_path).expect("Store::open on native Seed DB");
    assert_eq!(
        store.schema_user_version().expect("user_version"),
        i64::from(SEED_SCHEMA_BASELINE_VERSION)
    );
    assert_no_forbidden_legacy_objects(&store.conn);
    assert!(
        store
            .get_session(session_id)
            .expect("get_session")
            .is_some()
    );
    drop(store);

    {
        let conn = Connection::open(&db_path).expect("raw open");
        conn.execute(
            "UPDATE daemon_settings SET value = '999' WHERE key = ?1",
            params![SEED_SCHEMA_BASELINE_VERSION_KEY],
        )
        .expect("bump baseline to 999");
    }
    let err = match Store::open(&db_path) {
        Ok(_) => panic!("Store::open must refuse future native Seed baseline"),
        Err(err) => err,
    };
    assert!(
        matches!(err, DaemonError::SchemaTooNew { .. }),
        "expected SchemaTooNew, got {err:?}"
    );

    // #9591: `is_native_seed_baseline_db` must never divert arbitrary pre-v238
    // legacy migration versions unless `seed_schema_baseline_version` is newer
    // than `SEED_SCHEMA_BASELINE_VERSION`.
    let pre_v238_with_key = Connection::open_in_memory().expect("in-memory");
    pre_v238_with_key
        .execute_batch(
            "CREATE TABLE daemon_settings (key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at TEXT NOT NULL);
             INSERT INTO daemon_settings VALUES ('seed_schema_baseline_version', '1', '2026-01-01T00:00:00Z');
             PRAGMA user_version = 100;",
        )
        .expect("seed pre-v238 with baseline=1");
    assert!(
        !is_native_seed_baseline_db(&pre_v238_with_key).expect("check pre-v238"),
        "pre-v238 legacy migration version must not divert to open_seed"
    );

    let legacy_v1_no_key = Connection::open_in_memory().expect("in-memory");
    legacy_v1_no_key
        .execute_batch(
            "CREATE TABLE daemon_settings (key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at TEXT NOT NULL);
             PRAGMA user_version = 1;",
        )
        .expect("seed legacy v1 without baseline key");
    assert!(
        !is_native_seed_baseline_db(&legacy_v1_no_key).expect("check legacy v1"),
        "legacy v1 DB without baseline key must not divert to open_seed"
    );

    let future_l12_conn = Connection::open_in_memory().expect("in-memory");
    future_l12_conn
        .execute_batch(&format!(
            "CREATE TABLE daemon_settings (key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at TEXT NOT NULL);
             INSERT INTO daemon_settings VALUES ('seed_schema_baseline_version', '999', '2026-01-01T00:00:00Z');
             PRAGMA user_version = {LATEST_SCHEMA_VERSION};"
        ))
        .expect("seed L12 with future baseline");
    assert!(
        is_native_seed_baseline_db(&future_l12_conn).expect("check future L12"),
        "future seed_schema_baseline_version must divert so Store::open fails closed"
    );
}

#[test]
fn l13_seed_database_upgrades_additively_to_d2_memory_keeping_baseline_v1() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("seed-l13.db");

    let session_id = {
        let store = Store::open_seed(&db_path).expect("open_seed");
        let session = make_test_session();
        store.insert_session(&session).expect("insert_session");
        // #9598: drop the 2 additive D2 tables to simulate an existing L13
        // `seed.db` stamped with `seed_schema_baseline_version = "1"` and 38 tables.
        store
            .conn
            .execute_batch(
                "DROP TABLE seed_memory_items;
                 DROP TABLE seed_session_launch_provenance;",
            )
            .expect("simulate L13 38-table seed.db");
        let table_count: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM main.sqlite_master
                 WHERE type = 'table' AND name NOT GLOB 'sqlite_*'",
                [],
                |row| row.get(0),
            )
            .expect("count tables");
        assert_eq!(table_count, 38);
        session.id
    };

    // Reopen via Step 9b `Store::open_seed`: creates the 2 D2 tables additively
    // while keeping `SEED_SCHEMA_BASELINE_VERSION = 1` and preserving all rows.
    let upgraded = Store::open_seed(&db_path).expect("additive L13 -> Step 9b upgrade");
    assert_eq!(
        upgraded.schema_user_version().expect("user_version"),
        i64::from(SEED_SCHEMA_BASELINE_VERSION)
    );
    assert_eq!(
        upgraded
            .get_daemon_setting(SEED_SCHEMA_BASELINE_VERSION_KEY)
            .expect("baseline setting")
            .as_deref(),
        Some("1")
    );
    let table_count: i64 = upgraded
        .conn
        .query_row(
            "SELECT count(*) FROM main.sqlite_master
             WHERE type = 'table' AND name NOT GLOB 'sqlite_*'",
            [],
            |row| row.get(0),
        )
        .expect("count upgraded tables");
    assert_eq!(table_count, 40);
    assert!(
        upgraded
            .get_session(session_id)
            .expect("get_session")
            .is_some()
    );
    let prov = upgraded
        .record_session_launch_provenance(session_id, "/var/tmp/l13-repo", None, false, false)
        .expect("record launch provenance on upgraded L13 DB");
    assert_eq!(prov.session_id, session_id);
    assert_eq!(
        upgraded
            .get_session_launch_provenance(session_id)
            .expect("load provenance"),
        Some(prov)
    );
    let integrity: String = upgraded
        .conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .expect("integrity_check");
    assert_eq!(integrity, "ok");

    // Legacy `Store::open` database (L10-L13) also receives both additive D2 tables on `Store::open_seed`.
    let legacy_path = dir.path().join("legacy-l13.db");
    {
        let legacy = Store::open(&legacy_path).expect("create legacy L13 db");
        let has_d2: bool = legacy
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type = 'table' AND name = 'seed_memory_items')",
                [],
                |row| row.get(0),
            )
            .expect("check legacy lacks seed_memory_items");
        assert!(!has_d2, "legacy Store::open must remain untouched");
    }
    let migrated = Store::open_seed(&legacy_path).expect("open_seed upgrades legacy L13 db");
    let has_both: i64 = migrated
        .conn
        .query_row(
            "SELECT count(*) FROM main.sqlite_master
             WHERE type = 'table'
               AND name IN ('seed_memory_items', 'seed_session_launch_provenance')",
            [],
            |row| row.get(0),
        )
        .expect("check additive tables on upgraded legacy db");
    assert_eq!(has_both, 2);
}

#[test]
fn store_open_with_cache_kib_no_ckpt_on_close_refuses_wal_without_mutation() {
    let dir = tempfile::tempdir().expect("tempdir");

    // #9604: checkpointed WAL DBs without sidecars must be refused with zero byte changes and zero sidecars.
    for (filename, bump_sql) in [
        ("open-ckpt-uv.db", "PRAGMA user_version = 999999;"),
        (
            "open-ckpt-baseline.db",
            "UPDATE daemon_settings SET value = '999' WHERE key = 'seed_schema_baseline_version';",
        ),
    ] {
        let db_path = dir.path().join(filename);
        let wal_path = sidecar_path(&db_path, "-wal");
        let shm_path = sidecar_path(&db_path, "-shm");
        {
            let store = Store::open_seed(&db_path).expect("init baseline db");
            store.conn.execute_batch(bump_sql).expect("bump version");
        }
        assert_wal_header_format(&db_path, filename);
        assert!(
            !wal_path.exists() && !shm_path.exists(),
            "{filename}: precondition expects checkpointed WAL DB without sidecars"
        );
        let before = std::fs::read(&db_path).expect("read db before");
        let err = match Store::open_with_cache_kib(&db_path, super::page_cache::MAIN_CACHE_KIB) {
            Ok(_) => panic!("{filename}: Store::open_with_cache_kib must fail closed"),
            Err(err) => err,
        };
        assert!(
            matches!(err, DaemonError::SchemaTooNew { .. }),
            "{filename}: expected SchemaTooNew, got {err:?}"
        );
        let after = std::fs::read(&db_path).expect("read db after");
        assert_eq!(before, after, "{filename}: db bytes mutated on refusal");
        assert!(
            !wal_path.exists() && !shm_path.exists(),
            "{filename}: refusal must not create WAL/SHM sidecars"
        );
    }

    // #9604: uncheckpointed WAL frames carrying a newer user_version or baseline must be refused without mutating db, -wal, or creating -shm.
    for (filename, hold_writer, bump_sql) in [
        (
            "open-wal-uv-closed.db",
            false,
            "PRAGMA user_version = 999999;",
        ),
        ("open-wal-uv-open.db", true, "PRAGMA user_version = 999999;"),
        (
            "open-wal-baseline-closed.db",
            false,
            "UPDATE daemon_settings SET value = '999' WHERE key = 'seed_schema_baseline_version';",
        ),
        (
            "open-wal-baseline-open.db",
            true,
            "UPDATE daemon_settings SET value = '999' WHERE key = 'seed_schema_baseline_version';",
        ),
    ] {
        let db_path = dir.path().join(filename);
        let wal_path = sidecar_path(&db_path, "-wal");
        let shm_path = sidecar_path(&db_path, "-shm");
        {
            let _store = Store::open_seed(&db_path).expect("init baseline db");
        }
        let writer = Connection::open(&db_path).expect("open WAL writer");
        writer
            .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
            .expect("arm NO_CKPT_ON_CLOSE");
        writer
            .execute_batch("PRAGMA wal_autocheckpoint=0;")
            .expect("disable autocheckpoint");
        writer
            .execute_batch(bump_sql)
            .expect("write newer WAL marker");
        let _held = if hold_writer {
            Some(writer)
        } else {
            drop(writer);
            if shm_path.exists() {
                std::fs::remove_file(&shm_path).expect("remove -shm for WAL-without-SHM check");
            }
            None
        };

        assert!(
            wal_path.exists() && std::fs::metadata(&wal_path).expect("wal meta").len() > 0,
            "{filename}: precondition expects non-empty uncheckpointed -wal"
        );
        let shm_before = shm_path.exists();
        let db_before = std::fs::read(&db_path).expect("read db before");
        let wal_before = std::fs::read(&wal_path).expect("read wal before");

        let observed_uv = Store::read_schema_version(&db_path).expect("read_schema_version");
        if bump_sql.contains("user_version") {
            assert_eq!(observed_uv, 999_999);
        }
        assert_eq!(
            db_before,
            std::fs::read(&db_path).expect("read db after read_schema_version"),
            "{filename}: read_schema_version must not checkpoint db"
        );
        assert_eq!(
            wal_before,
            std::fs::read(&wal_path).expect("read wal after read_schema_version"),
            "{filename}: read_schema_version must not mutate -wal"
        );
        assert_eq!(
            shm_path.exists(),
            shm_before,
            "{filename}: read_schema_version must not create or remove -shm"
        );

        let err = match Store::open_with_cache_kib(&db_path, super::page_cache::MAIN_CACHE_KIB) {
            Ok(_) => panic!("{filename}: Store::open_with_cache_kib must refuse newer WAL"),
            Err(err) => err,
        };
        assert!(
            matches!(err, DaemonError::SchemaTooNew { .. }),
            "{filename}: expected SchemaTooNew, got {err:?}"
        );
        assert_eq!(
            db_before,
            std::fs::read(&db_path).expect("read db after refusal"),
            "{filename}: seed.db was checkpointed or mutated on refused Store::open_with_cache_kib"
        );
        assert_eq!(
            wal_before,
            std::fs::read(&wal_path).expect("read wal after refusal"),
            "{filename}: seed.db-wal was mutated on refused Store::open_with_cache_kib"
        );
        assert_eq!(
            shm_path.exists(),
            shm_before,
            "{filename}: refused Store::open_with_cache_kib must not create or modify -shm"
        );
    }
}

#[cfg(unix)]
#[test]
fn symlinked_wal_database_preflight_reads_wal_version_without_creating_sidecars() {
    let dir = tempfile::tempdir().expect("tempdir");

    for (name, bump_sql, expected_uv) in [
        ("real-wal-uv.db", "PRAGMA user_version = 999999;", 999_999),
        (
            "real-wal-baseline.db",
            "UPDATE daemon_settings SET value = '999' WHERE key = 'seed_schema_baseline_version';",
            SEED_SCHEMA_BASELINE_VERSION,
        ),
    ] {
        let real_dir = dir.path().join(format!("{name}-real"));
        let link_dir = dir.path().join(format!("{name}-link"));
        std::fs::create_dir(&real_dir).expect("mkdir real");
        std::fs::create_dir(&link_dir).expect("mkdir link");
        let real_db = real_dir.join("seed.db");
        let real_wal = sidecar_path(&real_db, "-wal");
        let real_shm = sidecar_path(&real_db, "-shm");
        let link_db = link_dir.join("alias.db");
        let link_wal = sidecar_path(&link_db, "-wal");
        let link_shm = sidecar_path(&link_db, "-shm");

        {
            let _init = Store::open_seed(&real_db).expect("init real seed.db");
        }
        {
            let writer = Connection::open(&real_db).expect("open real WAL writer");
            writer
                .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
                .expect("arm NO_CKPT_ON_CLOSE");
            writer
                .execute_batch("PRAGMA wal_autocheckpoint=0;")
                .expect("disable autocheckpoint");
            writer
                .execute_batch(bump_sql)
                .expect("write WAL-committed version marker");
        }
        if real_shm.exists() {
            std::fs::remove_file(&real_shm).expect("remove real -shm");
        }
        std::os::unix::fs::symlink(&real_db, &link_db).expect("create symlink to real WAL db");

        assert!(real_wal.exists() && !real_shm.exists());
        assert!(!link_wal.exists() && !link_shm.exists());
        let db_before = std::fs::read(&real_db).expect("read real db before");
        let wal_before = std::fs::read(&real_wal).expect("read real wal before");

        // #9604: symlink preflight must read committed WAL frames from `real.db-wal` instead of stale `immutable=1` bytes.
        assert_eq!(
            Store::read_schema_version(&link_db).expect("read_schema_version via symlink"),
            expected_uv,
            "{name}: symlink must observe WAL-committed user_version"
        );
        assert!(
            matches!(
                Store::open_seed(&link_db),
                Err(DaemonError::SchemaTooNew { .. })
            ),
            "{name}: open_seed via symlink must refuse WAL-committed future version"
        );
        assert!(
            matches!(Store::open(&link_db), Err(DaemonError::SchemaTooNew { .. })),
            "{name}: Store::open via symlink must refuse WAL-committed future version"
        );

        // #9604: neither `-wal` nor `-shm` may be created or modified beside `real.db` or `link.db`.
        assert_eq!(
            std::fs::read(&real_db).expect("read real db after"),
            db_before,
            "{name}: real.db bytes changed on symlink refusal"
        );
        assert_eq!(
            std::fs::read(&real_wal).expect("read real wal after"),
            wal_before,
            "{name}: real.db-wal bytes changed on symlink refusal"
        );
        assert!(
            !real_shm.exists(),
            "{name}: real.db-shm must not be created on refusal"
        );
        assert!(
            !link_wal.exists() && !link_shm.exists(),
            "{name}: symlink directory must not gain -wal or -shm sidecars"
        );
    }

    // #9604: prove preflight matches SQLite `unixFullPathname` semantics by ignoring a stale alias-local `<symlink>-wal` when `<canonical_target>` has no WAL.
    let real_dir = dir.path().join("alias-wal-real");
    let link_dir = dir.path().join("alias-wal-link");
    let stale_donor_dir = dir.path().join("alias-wal-donor");
    std::fs::create_dir(&real_dir).expect("mkdir real");
    std::fs::create_dir(&link_dir).expect("mkdir link");
    std::fs::create_dir(&stale_donor_dir).expect("mkdir donor");

    let real_db = real_dir.join("seed.db");
    {
        let _init = Store::open_seed(&real_db).expect("init real v1 db");
    }
    assert!(!sidecar_path(&real_db, "-wal").exists());

    // #9604: create a matching-header WAL carrying `user_version = 999999` and place it beside the symlink alias only.
    let donor_db = stale_donor_dir.join("seed.db");
    std::fs::copy(&real_db, &donor_db).expect("copy real db to donor");
    {
        let writer = Connection::open(&donor_db).expect("open donor writer");
        writer
            .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
            .expect("arm NO_CKPT_ON_CLOSE");
        writer
            .execute_batch("PRAGMA wal_autocheckpoint=0; PRAGMA user_version = 999999;")
            .expect("write future user_version in donor WAL");
    }
    let link_db = link_dir.join("alias.db");
    let link_wal = sidecar_path(&link_db, "-wal");
    std::os::unix::fs::symlink(&real_db, &link_db).expect("symlink alias to real_db");
    std::fs::copy(sidecar_path(&donor_db, "-wal"), &link_wal)
        .expect("plant stale alias-local -wal beside symlink");
    let stale_wal_before = std::fs::read(&link_wal).expect("read stale alias wal");

    assert_eq!(
        Store::read_schema_version(&link_db).expect("read_schema_version ignores alias-local WAL"),
        SEED_SCHEMA_BASELINE_VERSION
    );
    let reopened = Store::open_seed(&link_db).expect("open_seed ignores stale alias-local WAL");
    assert_eq!(
        reopened.schema_user_version().expect("user_version"),
        i64::from(SEED_SCHEMA_BASELINE_VERSION)
    );
    drop(reopened);
    assert_eq!(
        std::fs::read(&link_wal).expect("read stale alias wal after"),
        stale_wal_before,
        "stale alias-local -wal must never be replayed or mutated"
    );
}

#[cfg(unix)]
#[test]
fn non_utf8_unix_paths_preflight_open_and_refuse_without_lossy_mistargeting() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let dir = tempfile::tempdir().expect("tempdir");
    let non_utf8_dir = dir.path().join(OsStr::from_bytes(b"dir-\xff-raw"));
    // #1643: APFS rejects invalid-UTF-8 directory names with EILSEQ; skip only this filesystem segment cleanly.
    if let Err(err) = std::fs::create_dir(&non_utf8_dir) {
        if err.raw_os_error() == Some(nix::libc::EILSEQ) {
            eprintln!(
                "skipping non_utf8_unix_paths_preflight_open_and_refuse_without_lossy_mistargeting: filesystem rejected non-UTF-8 fixture with EILSEQ ({err})"
            );
            return;
        }
        panic!("create non-utf8 dir: {err}");
    }

    // #9604: place a refused v999 database at the lossy UTF-8 twin path so any accidental `to_string_lossy()` URI formatting mistargets it.
    let lossy_twin = non_utf8_dir.join("seed-\u{FFFD}.db");
    {
        let store = Store::open_seed(&lossy_twin).expect("init lossy twin");
        store
            .set_daemon_setting(SEED_SCHEMA_BASELINE_VERSION_KEY, "999")
            .expect("poison lossy twin with v999");
    }

    let raw_valid = non_utf8_dir.join(OsStr::from_bytes(b"seed-\xff.db"));
    assert!(
        raw_valid.to_str().is_none(),
        "test precondition requires a non-UTF-8 Unix path"
    );
    {
        let store = Store::open_seed(&raw_valid).expect("create non-utf8 seed.db");
        store
            .set_daemon_setting("non_utf8_marker", "raw-ff-target")
            .expect("write marker");
    }

    let reopened_seed = Store::open_seed(&raw_valid).expect("reopen non-utf8 via open_seed");
    assert_eq!(
        reopened_seed
            .get_daemon_setting("non_utf8_marker")
            .expect("read marker")
            .as_deref(),
        Some("raw-ff-target")
    );
    drop(reopened_seed);

    let reopened_open = Store::open(&raw_valid).expect("reopen non-utf8 via Store::open");
    assert_eq!(
        reopened_open
            .get_daemon_setting("non_utf8_marker")
            .expect("read marker via Store::open")
            .as_deref(),
        Some("raw-ff-target")
    );
    drop(reopened_open);

    let observer =
        Store::open_read_only_observer(&raw_valid).expect("open_read_only_observer non-utf8");
    assert_eq!(
        observer
            .get_daemon_setting("non_utf8_marker")
            .expect("read marker via observer")
            .as_deref(),
        Some("raw-ff-target")
    );
    drop(observer);

    assert_eq!(
        Store::read_schema_version(&raw_valid).expect("read_schema_version non-utf8"),
        SEED_SCHEMA_BASELINE_VERSION
    );

    // #9604: reverse direction — valid DB at the lossy twin, uncheckpointed WAL v999 DB at raw non-UTF-8 path with zero `-shm` creation on refusal.
    let valid_lossy_twin = non_utf8_dir.join("refuse-\u{FFFD}.db");
    {
        let _valid = Store::open_seed(&valid_lossy_twin).expect("init valid lossy twin");
    }
    let raw_future = non_utf8_dir.join(OsStr::from_bytes(b"refuse-\xfe.db"));
    let raw_future_wal = sidecar_path(&raw_future, "-wal");
    let raw_future_shm = sidecar_path(&raw_future, "-shm");
    {
        let _init = Store::open_seed(&raw_future).expect("init raw future db");
    }
    {
        let writer = Connection::open(&raw_future).expect("open raw WAL writer");
        writer
            .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
            .expect("arm NO_CKPT_ON_CLOSE");
        writer
            .execute_batch(
                "PRAGMA wal_autocheckpoint=0;
                 UPDATE daemon_settings SET value = '999' WHERE key = 'seed_schema_baseline_version';",
            )
            .expect("write uncheckpointed future baseline");
    }
    if raw_future_shm.exists() {
        std::fs::remove_file(&raw_future_shm).expect("remove non-utf8 -shm");
    }
    assert!(raw_future_wal.exists() && !raw_future_shm.exists());
    let db_before = std::fs::read(&raw_future).expect("read raw db before");
    let wal_before = std::fs::read(&raw_future_wal).expect("read raw wal before");

    assert!(matches!(
        Store::open_seed(&raw_future),
        Err(DaemonError::SchemaTooNew { .. })
    ));
    assert!(matches!(
        Store::open(&raw_future),
        Err(DaemonError::SchemaTooNew { .. })
    ));
    assert_eq!(
        db_before,
        std::fs::read(&raw_future).expect("read raw db after"),
        "non-UTF-8 refused DB must not be checkpointed or mutated"
    );
    assert_eq!(
        wal_before,
        std::fs::read(&raw_future_wal).expect("read raw wal after"),
        "non-UTF-8 refused -wal must not be mutated"
    );
    assert!(
        !raw_future_shm.exists(),
        "non-UTF-8 refused DB must not create -shm sidecar"
    );
}

#[test]
fn four_column_launch_provenance_upgrades_additively_validates_checks_and_refuses_tampering() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("seed-l32-4col.db");

    let (session_id, extra_session_id, triggers_before) = {
        let store = Store::open_seed(&db_path).expect("open_seed");
        let s1 = make_test_session();
        let s2 = make_test_session();
        store.insert_session(&s1).expect("insert s1");
        store.insert_session(&s2).expect("insert s2");
        // #9668: Recreate the exact L32 4-column `seed_session_launch_provenance` schema.
        store
            .conn
            .execute_batch(
                "DROP TABLE seed_session_launch_provenance;
                 CREATE TABLE seed_session_launch_provenance (
                     session_id TEXT PRIMARY KEY NOT NULL CHECK(rsi_uuid_is_canonical(session_id))
                         REFERENCES sessions(id) ON DELETE RESTRICT,
                     launch_working_dir TEXT NOT NULL
                         CHECK(length(CAST(launch_working_dir AS BLOB)) BETWEEN 1 AND 4096
                               AND instr(launch_working_dir, char(0)) = 0),
                     launch_project_id TEXT
                         CHECK(launch_project_id IS NULL OR rsi_uuid_is_canonical(launch_project_id)),
                     recorded_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(recorded_at))
                 );
                 CREATE INDEX idx_seed_session_launch_provenance_project
                     ON seed_session_launch_provenance(launch_project_id, session_id);
                 CREATE TRIGGER seed_session_launch_provenance_no_update
                     BEFORE UPDATE ON seed_session_launch_provenance
                     BEGIN SELECT RAISE(ABORT, 'seed session launch provenance is immutable'); END;
                 CREATE TRIGGER seed_session_launch_provenance_no_delete
                     BEFORE DELETE ON seed_session_launch_provenance
                     BEGIN SELECT RAISE(ABORT, 'seed session launch provenance is retained'); END;",
            )
            .expect("recreate 4-column provenance table");
        store
            .conn
            .execute(
                "INSERT INTO seed_session_launch_provenance \
                 (session_id, launch_working_dir, launch_project_id, recorded_at) \
                 VALUES (?1, '/var/tmp/l32-repo', NULL, '2026-12-26T00:00:00.000000000Z')",
                [s1.id.to_string()],
            )
            .expect("insert L32 4-column row");
        let triggers = table_triggers(&store.conn, "seed_session_launch_provenance");
        (s1.id, s2.id, triggers)
    };

    // #9668: Read-only observer reads un-upgraded 4-column DB cleanly without modifying it.
    let bytes_before_ro = std::fs::read(&db_path).expect("read 4-col bytes");
    {
        let ro = Store::open_read_only_observer(&db_path).expect("ro open 4-column db");
        let prov = ro
            .get_session_launch_provenance(session_id)
            .expect("read 4-column provenance")
            .expect("row present");
        assert_eq!(prov.session_id, session_id);
        assert_eq!(prov.launch_working_dir, "/var/tmp/l32-repo");
        assert_eq!(prov.model_pinned_by_operator, None);
        assert_eq!(prov.effort_pinned_by_operator, None);
    }
    assert_eq!(
        bytes_before_ro,
        std::fs::read(&db_path).expect("read bytes after ro"),
        "read-only observer must not mutate un-upgraded 4-column DB"
    );

    // #9668: `Store::open_seed` upgrades 4 -> 6 columns keeping version=1, 40 tables,
    // #9668: exact trigger SQL, and `(NULL, NULL)` on pre-upgrade rows.
    let upgraded = Store::open_seed(&db_path).expect("upgrade 4-column -> 6-column");
    assert_eq!(
        upgraded.schema_user_version().expect("user_version"),
        i64::from(SEED_SCHEMA_BASELINE_VERSION)
    );
    assert_eq!(
        upgraded
            .get_daemon_setting(SEED_SCHEMA_BASELINE_VERSION_KEY)
            .expect("baseline setting")
            .as_deref(),
        Some("1")
    );
    let table_count: i64 = upgraded
        .conn
        .query_row(
            "SELECT count(*) FROM main.sqlite_master WHERE type = 'table' AND name NOT GLOB 'sqlite_*'",
            [],
            |row| row.get(0),
        )
        .expect("table count");
    assert_eq!(table_count, 40);
    assert_eq!(
        table_triggers(&upgraded.conn, "seed_session_launch_provenance"),
        triggers_before
    );
    let existing = upgraded
        .get_session_launch_provenance(session_id)
        .expect("load upgraded row")
        .expect("existing row");
    assert_eq!(existing.model_pinned_by_operator, None);
    assert_eq!(existing.effort_pinned_by_operator, None);

    // #9668: L32-style 4-column INSERT still succeeds on the upgraded 6-column DB.
    upgraded
        .conn
        .execute(
            "INSERT INTO seed_session_launch_provenance \
             (session_id, launch_working_dir, launch_project_id, recorded_at) \
             VALUES (?1, '/var/tmp/rollback-repo', NULL, '2026-12-26T00:00:01.000000000Z')",
            [extra_session_id.to_string()],
        )
        .expect("L32-style 4-column INSERT must succeed on 6-column DB");
    let rollback_row = upgraded
        .get_session_launch_provenance(extra_session_id)
        .expect("read rollback-window row")
        .expect("row present");
    assert_eq!(rollback_row.model_pinned_by_operator, None);
    assert_eq!(rollback_row.effort_pinned_by_operator, None);

    // #9668: CHECK rejects `2`, `-1`, and `'x'` on BOTH upgraded and fresh 6-column DBs.
    let fresh = Store::open_seed_in_memory().expect("fresh open_seed_in_memory");
    for (label, store) in [("upgraded", &upgraded), ("fresh", &fresh)] {
        let s = make_test_session();
        store.insert_session(&s).expect("insert check session");
        for (col_idx, bad_sql) in [
            (
                "model=2",
                "INSERT INTO seed_session_launch_provenance VALUES (?1, '/tmp/a', NULL, '2026-12-26T00:00:02.000000000Z', 2, 0)",
            ),
            (
                "model=-1",
                "INSERT INTO seed_session_launch_provenance VALUES (?1, '/tmp/a', NULL, '2026-12-26T00:00:02.000000000Z', -1, 0)",
            ),
            (
                "model='x'",
                "INSERT INTO seed_session_launch_provenance VALUES (?1, '/tmp/a', NULL, '2026-12-26T00:00:02.000000000Z', 'x', 0)",
            ),
            (
                "effort=2",
                "INSERT INTO seed_session_launch_provenance VALUES (?1, '/tmp/a', NULL, '2026-12-26T00:00:02.000000000Z', 0, 2)",
            ),
            (
                "effort=-1",
                "INSERT INTO seed_session_launch_provenance VALUES (?1, '/tmp/a', NULL, '2026-12-26T00:00:02.000000000Z', 0, -1)",
            ),
            (
                "effort='x'",
                "INSERT INTO seed_session_launch_provenance VALUES (?1, '/tmp/a', NULL, '2026-12-26T00:00:02.000000000Z', 0, 'x')",
            ),
        ] {
            assert!(
                store.conn.execute(bad_sql, [s.id.to_string()]).is_err(),
                "{label} DB CHECK must reject {col_idx}"
            );
        }
    }
    drop(upgraded);

    // #9668: Malformed partial 1-column schema and incompatible pin column metadata
    // #9668: are refused by `Store::open_seed` BEFORE any write or sidecar creation.
    for (filename, alter_sql) in [
        (
            "partial-1col.db",
            "ALTER TABLE seed_session_launch_provenance ADD COLUMN model_pinned_by_operator INTEGER;",
        ),
        (
            "wrong-type.db",
            "ALTER TABLE seed_session_launch_provenance ADD COLUMN model_pinned_by_operator TEXT;
             ALTER TABLE seed_session_launch_provenance ADD COLUMN effort_pinned_by_operator INTEGER;",
        ),
        (
            "wrong-notnull.db",
            "ALTER TABLE seed_session_launch_provenance ADD COLUMN model_pinned_by_operator INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE seed_session_launch_provenance ADD COLUMN effort_pinned_by_operator INTEGER;",
        ),
    ] {
        let bad_path = dir.path().join(filename);
        {
            let store = Store::open_seed(&bad_path).expect("init bad test db");
            store
                .conn
                .execute_batch(
                    "DROP TABLE seed_session_launch_provenance;
                     CREATE TABLE seed_session_launch_provenance (
                         session_id TEXT PRIMARY KEY NOT NULL CHECK(rsi_uuid_is_canonical(session_id))
                             REFERENCES sessions(id) ON DELETE RESTRICT,
                         launch_working_dir TEXT NOT NULL,
                         launch_project_id TEXT,
                         recorded_at TEXT NOT NULL
                     );
                     CREATE INDEX idx_seed_session_launch_provenance_project
                         ON seed_session_launch_provenance(launch_project_id, session_id);
                     CREATE TRIGGER seed_session_launch_provenance_no_update
                         BEFORE UPDATE ON seed_session_launch_provenance
                         BEGIN SELECT RAISE(ABORT, 'seed session launch provenance is immutable'); END;
                     CREATE TRIGGER seed_session_launch_provenance_no_delete
                         BEFORE DELETE ON seed_session_launch_provenance
                         BEGIN SELECT RAISE(ABORT, 'seed session launch provenance is retained'); END;",
                )
                .expect("build 4-column base");
            store.conn.execute_batch(alter_sql).expect("apply tamper");
        }
        let before = std::fs::read(&bad_path).expect("read tampered bytes");
        let err = match Store::open_seed(&bad_path) {
            Ok(_) => panic!("{filename}: tampered pin schema must fail closed"),
            Err(err) => err,
        };
        assert!(
            matches!(err, DaemonError::Store(_)),
            "{filename}: expected Store error, got {err:?}"
        );
        assert_eq!(
            before,
            std::fs::read(&bad_path).expect("read tampered bytes after"),
            "{filename}: refused open must not mutate database bytes"
        );
        assert!(
            !sidecar_path(&bad_path, "-wal").exists() && !sidecar_path(&bad_path, "-shm").exists(),
            "{filename}: refused open must not create WAL/SHM sidecars"
        );
    }

    // #9668: Upgraded legacy L12 DB with a pre-existing 4-column table also upgrades cleanly.
    let legacy_path = dir.path().join("legacy-l12-4col.db");
    {
        let legacy = Store::open(&legacy_path).expect("create legacy L12 db");
        legacy
            .conn
            .execute_batch(
                "CREATE TABLE seed_session_launch_provenance (
                     session_id TEXT PRIMARY KEY NOT NULL CHECK(rsi_uuid_is_canonical(session_id))
                         REFERENCES sessions(id) ON DELETE RESTRICT,
                     launch_working_dir TEXT NOT NULL,
                     launch_project_id TEXT,
                     recorded_at TEXT NOT NULL
                 );",
            )
            .expect("seed 4-column table on legacy L12 db");
    }
    let upgraded_legacy =
        Store::open_seed(&legacy_path).expect("open_seed upgrades legacy L12 with 4-col table");
    let legacy_cols: i64 = upgraded_legacy
        .conn
        .query_row(
            "SELECT count(*) FROM pragma_table_info('seed_session_launch_provenance')",
            [],
            |row| row.get(0),
        )
        .expect("count legacy upgraded cols");
    assert_eq!(legacy_cols, 6);
}
