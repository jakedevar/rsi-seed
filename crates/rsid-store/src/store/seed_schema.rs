//! #9591: Seed-owned SQLite schema baseline and fail-closed `Store::open_seed`
//! lifecycle, retiring the 238 legacy startup migrations and catalog validators
//! from `seedd` startup while transparently upgrading existing `L10`-`L12`
//! `seed.db` homes.

use super::{LATEST_SCHEMA_VERSION, Store, page_cache, update_hooks};
use crate::error::{DaemonError, Result};
use chrono::{SecondsFormat, Utc};
use rusqlite::config::DbConfig;
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Current Seed-owned SQLite baseline schema version stamped into both
/// `PRAGMA user_version` (on fresh `seed.db`) and `daemon_settings`.
pub const SEED_SCHEMA_BASELINE_VERSION: i32 = 1;

/// Key stored in `daemon_settings` identifying the Seed-owned baseline schema
/// version for fail-closed probation checks.
pub const SEED_SCHEMA_BASELINE_VERSION_KEY: &str = "seed_schema_baseline_version";

// #9591: exact list of tables owned by the Seed baseline schema. Every table
// here is actively read or written by `seedd` and its Seed-reachable `Store`
// methods; zero `topology_*`, `rolling_queue_*`, `satellite_*`,
// `scheduled_jobs*`, `harness_manager_*`, or `cold_archive*` tables appear.
pub(crate) const REQUIRED_SEED_TABLES: &[&str] = &[
    "daemon_settings",
    "projects",
    "manager_authority_epochs",
    "session_groups",
    "sessions",
    "session_tags",
    "conversation_events",
    "conversation_event_provenance",
    "pending_question_publications",
    "turn_metrics",
    "model_segments",
    "context_snapshots",
    "model_invocations",
    "model_budget_policies",
    "model_budget_counters",
    "model_budget_alert_events",
    "operator_messages",
    "operator_message_rebinds",
    "sandbox_custody_roots",
    "sandbox_custody_events",
    "session_execution_projections",
    "sandbox_published_tips",
    "sandbox_target_reclaim_intents",
    "sandbox_target_reclaim_intent_events",
    "provider_rate_limit_windows",
    "provider_accounts",
    "session_account_bindings",
    "provider_account_pins",
    "provider_turn_custody",
    "issues",
    "issue_deps",
    "issue_events",
    "issue_handoffs",
    "issue_board_positions",
    "initiatives",
    "initiative_issues",
    "operator_todos",
    "operator_todo_receipts",
];

// #9598: Seed-owned additive `D2` memory tables (`D3c` probation invariant:
// created via `CREATE TABLE IF NOT EXISTS` while keeping
// `SEED_SCHEMA_BASELINE_VERSION = 1` so older L13 binaries can still open
// `seed.db` without `SchemaTooNew`).
pub(crate) const SEED_ADDITIVE_D2_TABLES: &[&str] =
    &["seed_session_launch_provenance", "seed_memory_items"];

// #9598: exact set of additive D2 SQLite schema objects expected after
// `Store::open_seed` finishes initialization or additive upgrade.
pub(crate) const SEED_ADDITIVE_D2_OBJECTS: &[(&str, &str)] = &[
    ("table", "seed_session_launch_provenance"),
    ("index", "idx_seed_session_launch_provenance_project"),
    ("trigger", "seed_session_launch_provenance_no_update"),
    ("trigger", "seed_session_launch_provenance_no_delete"),
    ("table", "seed_memory_items"),
    ("index", "idx_seed_memory_items_scope_state_created"),
    ("index", "idx_seed_memory_items_state_expires"),
    ("index", "idx_seed_memory_items_source_session"),
    ("trigger", "seed_memory_items_no_delete"),
    ("trigger", "seed_memory_items_identity_immutable"),
    ("trigger", "seed_memory_items_state_transitions"),
];

// #9668: Additive nullable validated pin columns on `seed_session_launch_provenance`
// keeping `SEED_SCHEMA_BASELINE_VERSION = 1`, `user_version = 1`, and 40 tables unchanged.
pub(crate) const LAUNCH_PROVENANCE_MODEL_PIN_COLUMN: &str = "model_pinned_by_operator";
pub(crate) const LAUNCH_PROVENANCE_EFFORT_PIN_COLUMN: &str = "effort_pinned_by_operator";

const ALTER_ADD_MODEL_PIN_COLUMN_SQL: &str = "ALTER TABLE seed_session_launch_provenance \
    ADD COLUMN model_pinned_by_operator INTEGER \
    CHECK(model_pinned_by_operator IS NULL OR (typeof(model_pinned_by_operator) = 'integer' AND model_pinned_by_operator IN (0, 1)));";

const ALTER_ADD_EFFORT_PIN_COLUMN_SQL: &str = "ALTER TABLE seed_session_launch_provenance \
    ADD COLUMN effort_pinned_by_operator INTEGER \
    CHECK(effort_pinned_by_operator IS NULL OR (typeof(effort_pinned_by_operator) = 'integer' AND effort_pinned_by_operator IN (0, 1)));";

// #9598: backward-compatible additive DDL creating `seed_session_launch_provenance`
// and `seed_memory_items` on both fresh `Store::open_seed` databases and existing
// `seed_schema_baseline_version == "1"` / `L10`–`L13` databases without bumping
// `SEED_SCHEMA_BASELINE_VERSION`.
const SEED_ADDITIVE_D2_MEMORY_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS seed_session_launch_provenance (
    session_id TEXT PRIMARY KEY NOT NULL CHECK(rsi_uuid_is_canonical(session_id))
        REFERENCES sessions(id) ON DELETE RESTRICT,
    launch_working_dir TEXT NOT NULL
        CHECK(length(CAST(launch_working_dir AS BLOB)) BETWEEN 1 AND 4096
              AND instr(launch_working_dir, char(0)) = 0),
    launch_project_id TEXT
        CHECK(launch_project_id IS NULL OR rsi_uuid_is_canonical(launch_project_id)),
    recorded_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(recorded_at)),
    model_pinned_by_operator INTEGER
        CHECK(model_pinned_by_operator IS NULL OR (typeof(model_pinned_by_operator) = 'integer' AND model_pinned_by_operator IN (0, 1))),
    effort_pinned_by_operator INTEGER
        CHECK(effort_pinned_by_operator IS NULL OR (typeof(effort_pinned_by_operator) = 'integer' AND effort_pinned_by_operator IN (0, 1)))
);
CREATE INDEX IF NOT EXISTS idx_seed_session_launch_provenance_project
    ON seed_session_launch_provenance(launch_project_id, session_id);
CREATE TRIGGER IF NOT EXISTS seed_session_launch_provenance_no_update
    BEFORE UPDATE ON seed_session_launch_provenance
    BEGIN SELECT RAISE(ABORT, 'seed session launch provenance is immutable'); END;
CREATE TRIGGER IF NOT EXISTS seed_session_launch_provenance_no_delete
    BEFORE DELETE ON seed_session_launch_provenance
    BEGIN SELECT RAISE(ABORT, 'seed session launch provenance is retained'); END;

CREATE TABLE IF NOT EXISTS seed_memory_items (
    id TEXT PRIMARY KEY NOT NULL CHECK(rsi_uuid_is_canonical(id)),
    scope_kind TEXT NOT NULL CHECK(scope_kind IN ('personal', 'project')),
    scope_project_id TEXT
        CHECK(scope_project_id IS NULL OR rsi_uuid_is_canonical(scope_project_id)),
    kind TEXT NOT NULL CHECK(kind IN ('fact', 'decision', 'obligation')),
    text TEXT NOT NULL
        CHECK(length(CAST(text AS BLOB)) <= 4096 AND instr(text, char(0)) = 0),
    author_kind TEXT NOT NULL CHECK(author_kind IN ('operator', 'agent')),
    author_session_id TEXT
        CHECK(author_session_id IS NULL OR rsi_uuid_is_canonical(author_session_id)),
    author_model TEXT
        CHECK(author_model IS NULL OR (length(CAST(author_model AS BLOB)) BETWEEN 1 AND 256
              AND instr(author_model, char(0)) = 0)),
    source_session_id TEXT
        CHECK(source_session_id IS NULL OR rsi_uuid_is_canonical(source_session_id)),
    source_event_sequence INTEGER
        CHECK(source_event_sequence IS NULL OR source_event_sequence >= 0),
    source_byte_start INTEGER
        CHECK(source_byte_start IS NULL OR source_byte_start >= 0),
    source_byte_end INTEGER
        CHECK(source_byte_end IS NULL OR source_byte_end >= 0),
    state TEXT NOT NULL CHECK(state IN ('unverified', 'verified', 'superseded', 'deleted_stub')),
    verified_by TEXT
        CHECK(verified_by IS NULL OR (length(CAST(verified_by AS BLOB)) BETWEEN 1 AND 128
              AND instr(verified_by, char(0)) = 0)),
    verified_how TEXT
        CHECK(verified_how IS NULL OR (length(CAST(verified_how AS BLOB)) BETWEEN 1 AND 256
              AND instr(verified_how, char(0)) = 0)),
    verified_at TEXT
        CHECK(verified_at IS NULL OR rsi_rfc3339_nanos_is_canonical(verified_at)),
    created_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(created_at)),
    expires_at TEXT
        CHECK(expires_at IS NULL OR rsi_rfc3339_nanos_is_canonical(expires_at)),
    superseded_by_id TEXT
        CHECK(superseded_by_id IS NULL OR (rsi_uuid_is_canonical(superseded_by_id) AND superseded_by_id != id))
        REFERENCES seed_memory_items(id) ON DELETE RESTRICT,
    deleted_at TEXT
        CHECK(deleted_at IS NULL OR rsi_rfc3339_nanos_is_canonical(deleted_at)),
    CHECK((scope_kind = 'personal' AND scope_project_id IS NULL)
       OR (scope_kind = 'project' AND scope_project_id IS NOT NULL)),
    CHECK((state = 'deleted_stub' AND text = '' AND verified_how IS NULL AND deleted_at IS NOT NULL)
       OR (state <> 'deleted_stub' AND length(trim(text)) > 0 AND deleted_at IS NULL)),
    CHECK((state = 'unverified' AND expires_at IS NOT NULL)
       OR (state = 'verified' AND expires_at IS NULL)
       OR state IN ('superseded', 'deleted_stub')),
    CHECK((state = 'superseded' AND superseded_by_id IS NOT NULL)
       OR (state <> 'superseded' AND (state = 'deleted_stub' OR superseded_by_id IS NULL)))
);
CREATE INDEX IF NOT EXISTS idx_seed_memory_items_scope_state_created
    ON seed_memory_items(scope_kind, scope_project_id, state, created_at DESC, id ASC);
CREATE INDEX IF NOT EXISTS idx_seed_memory_items_state_expires
    ON seed_memory_items(state, expires_at);
CREATE INDEX IF NOT EXISTS idx_seed_memory_items_source_session
    ON seed_memory_items(source_session_id) WHERE source_session_id IS NOT NULL;
CREATE TRIGGER IF NOT EXISTS seed_memory_items_no_delete
    BEFORE DELETE ON seed_memory_items
    BEGIN SELECT RAISE(ABORT, 'seed memory items are retained as deleted_stub'); END;
CREATE TRIGGER IF NOT EXISTS seed_memory_items_identity_immutable
    BEFORE UPDATE ON seed_memory_items
    WHEN NEW.id != OLD.id
      OR NEW.scope_kind != OLD.scope_kind
      OR NEW.scope_project_id IS NOT OLD.scope_project_id
      OR NEW.created_at != OLD.created_at
      OR NEW.author_kind != OLD.author_kind
      OR NEW.author_session_id IS NOT OLD.author_session_id
      OR NEW.author_model IS NOT OLD.author_model
      OR NEW.source_session_id IS NOT OLD.source_session_id
      OR NEW.source_event_sequence IS NOT OLD.source_event_sequence
      OR NEW.source_byte_start IS NOT OLD.source_byte_start
      OR NEW.source_byte_end IS NOT OLD.source_byte_end
    BEGIN SELECT RAISE(ABORT, 'seed memory item identity is immutable'); END;
CREATE TRIGGER IF NOT EXISTS seed_memory_items_state_transitions
    BEFORE UPDATE ON seed_memory_items
    WHEN OLD.state = 'deleted_stub'
      OR (OLD.state = 'superseded' AND NEW.state != 'deleted_stub')
    BEGIN SELECT RAISE(ABORT, 'invalid seed memory item state transition'); END;
"#;

// #9591: single atomic baseline DDL creating the Seed-owned tables, indexes,
// and triggers in one IMMEDIATE transaction on a fresh `seed.db`.
// Note: `provider_turn_custody` is appended via `provider_turn_custody_ddl()`
// so its `worker_scope` CHECK constraint uses `STORED_WORKER_SCOPE_PREFIX`.
const SEED_BASELINE_DDL_STATIC: &str = r#"
CREATE TABLE daemon_settings (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE projects (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    path TEXT,
    description TEXT,
    color TEXT DEFAULT '#89b4fa',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    context_files TEXT
);
CREATE INDEX idx_projects_path ON projects(path);

CREATE TABLE manager_authority_epochs (
    project_id TEXT PRIMARY KEY REFERENCES projects(id),
    epoch INTEGER NOT NULL CHECK(typeof(epoch)='integer' AND epoch>0)
);
CREATE TRIGGER manager_epoch_project AFTER INSERT ON projects BEGIN
    INSERT INTO manager_authority_epochs VALUES(NEW.id,1);
END;

CREATE TABLE session_groups (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    description TEXT,
    project_id TEXT,
    color TEXT NOT NULL DEFAULT '#cba6f7',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX idx_session_groups_project ON session_groups(project_id);

CREATE TABLE sessions (
    id TEXT PRIMARY KEY,
    claude_session_id TEXT,
    provider TEXT NOT NULL DEFAULT 'Claude',
    query TEXT NOT NULL,
    working_dir TEXT NOT NULL,
    status TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    cost_usd REAL,
    duration_ms INTEGER,
    num_turns INTEGER,
    model TEXT,
    input_tokens INTEGER,
    output_tokens INTEGER,
    context_window INTEGER,
    total_input_tokens INTEGER,
    total_output_tokens INTEGER,
    total_cache_creation_tokens INTEGER,
    total_cache_read_tokens INTEGER,
    stop_reason TEXT,
    project_id TEXT,
    pinned_at TEXT,
    session_kind TEXT NOT NULL DEFAULT 'Standard',
    continued_from TEXT,
    handoff_filepath TEXT,
    rotation_depth INTEGER NOT NULL DEFAULT 0,
    daemon_input_tokens INTEGER,
    daemon_output_tokens INTEGER,
    title TEXT,
    pipeline_artifact TEXT,
    workflow_id TEXT,
    description TEXT,
    git_branch TEXT,
    active_task TEXT,
    group_id TEXT,
    pending_archive INTEGER NOT NULL DEFAULT 0,
    testing_needed_at TEXT,
    rotation_disabled_at TEXT,
    effort TEXT,
    retry_attempt INTEGER,
    max_retries INTEGER,
    issue_identifier TEXT,
    issue_url TEXT,
    issue_tracker_id TEXT,
    scheduled_job_id TEXT,
    rating INTEGER,
    harness_version_hash TEXT,
    test_passed INTEGER,
    clippy_passed INTEGER,
    turn_count INTEGER,
    retry_count INTEGER,
    sandbox_kind TEXT,
    sandbox_root TEXT,
    sandbox_branch TEXT,
    sandbox_cleanup_state TEXT,
    parent_id TEXT,
    approval_wait_ms INTEGER,
    lead_session_id TEXT,
    tag TEXT NOT NULL DEFAULT '',
    is_eval INTEGER NOT NULL DEFAULT 0,
    capability_class TEXT,
    topology_node_id TEXT,
    topology_iteration INTEGER NOT NULL DEFAULT 0,
    pending_question_json TEXT,
    work_time_ms INTEGER,
    model_invocation_id TEXT,
    sandbox_custody_id TEXT REFERENCES sandbox_custody_roots(custody_id) ON DELETE RESTRICT DEFERRABLE INITIALLY DEFERRED,
    execution_origin_claim_id TEXT,
    execution_origin_write_seq INTEGER NOT NULL DEFAULT 0 CHECK(execution_origin_write_seq >= 0),
    provider_cli_version TEXT,
    provider_capabilities TEXT,
    thinking_tokens INTEGER,
    service_tier TEXT,
    cache_creation_1h_tokens INTEGER,
    cache_creation_5m_tokens INTEGER,
    permission_denial_count INTEGER,
    subagent_stats_json TEXT,
    queued_turn_count INTEGER,
    terminal_reason TEXT,
    context_window_source TEXT
        CHECK (context_window_source IS NULL OR context_window_source IN (
            'official_documentation', 'provider_catalog', 'configured',
            'runtime_telemetry', 'repository_fallback', 'legacy_unverified'
        )),
    context_window_source_version TEXT,
    context_window_source_digest TEXT,
    context_window_observed_at TEXT,
    context_window_configured_tokens INTEGER
        CHECK (context_window_configured_tokens IS NULL OR
               context_window_configured_tokens > 0),
    agent_role TEXT,
    epic_spawn_ordinal INTEGER,
    total_prompt_tokens INTEGER,
    provider_model_mismatch_json TEXT
);
CREATE INDEX idx_sessions_project_id ON sessions(project_id);
CREATE INDEX idx_sessions_continued_from ON sessions(continued_from);
CREATE INDEX idx_sessions_workflow ON sessions(workflow_id);
CREATE INDEX idx_sessions_group_id ON sessions(group_id);
CREATE INDEX idx_sessions_parent_id ON sessions(parent_id);
CREATE INDEX idx_sessions_lead_session_id ON sessions(lead_session_id);
CREATE INDEX idx_sessions_tag ON sessions(tag);
CREATE INDEX idx_sessions_is_eval ON sessions(is_eval);
CREATE INDEX idx_sessions_sandbox_custody_id_id ON sessions(sandbox_custody_id, id);
CREATE INDEX idx_sessions_sandbox_root_id ON sessions(sandbox_root, id);
CREATE INDEX idx_sessions_startup_unlinked_root
    ON sessions(sandbox_root)
    WHERE sandbox_root IS NOT NULL AND sandbox_custody_id IS NULL;
CREATE INDEX idx_sessions_startup_unlinked_rootless
    ON sessions(id)
    WHERE sandbox_root IS NULL AND sandbox_custody_id IS NULL;
CREATE INDEX manager_project_scope_candidates ON sessions(project_id, session_kind, id);
CREATE INDEX idx_sessions_parent_epic_ordinal ON sessions(parent_id, epic_spawn_ordinal);
CREATE INDEX idx_fleet_active_sessions ON sessions(updated_at DESC, id)
    WHERE status IN ('Starting', 'Running', 'WaitingApproval');
CREATE INDEX sessions_created_at ON sessions(created_at);
CREATE INDEX sessions_usage_limit_stop_reason ON sessions(stop_reason, updated_at)
    WHERE stop_reason IN ('provider_usage_limit', 'provider_error:codex_usage_limit');
CREATE INDEX idx_sessions_terminal_reclaim_page_v119 ON sessions(updated_at, id)
    WHERE status IN ('Completed','Failed','Interrupted','Archived','Deleted');

CREATE TRIGGER manager_epoch_restore AFTER UPDATE OF status ON sessions
WHEN OLD.status='Archived' AND NEW.status<>'Archived' BEGIN
    UPDATE manager_authority_epochs SET epoch=epoch+1 WHERE project_id=NEW.project_id;
END;
CREATE TRIGGER sessions_v100_identity_validate_insert BEFORE INSERT ON sessions
WHEN NOT (
    (NEW.agent_role IS NULL OR (
        length(CAST(NEW.agent_role AS BLOB)) BETWEEN 1 AND 64
        AND NEW.agent_role=trim(NEW.agent_role)
        AND instr(NEW.agent_role,'  ')=0
        AND instr(NEW.agent_role,char(0))=0
        AND instr(NEW.agent_role,char(9))=0
        AND instr(NEW.agent_role,char(10))=0
        AND instr(NEW.agent_role,char(13))=0
    ))
    AND (NEW.epic_spawn_ordinal IS NULL OR
         NEW.epic_spawn_ordinal BETWEEN 1 AND 4294967295)
) BEGIN SELECT RAISE(ABORT,'V100 invalid session display identity'); END;
CREATE TRIGGER sessions_v100_identity_validate_update BEFORE UPDATE ON sessions
WHEN NOT (
    (NEW.agent_role IS NULL OR (
        length(CAST(NEW.agent_role AS BLOB)) BETWEEN 1 AND 64
        AND NEW.agent_role=trim(NEW.agent_role)
        AND instr(NEW.agent_role,'  ')=0
        AND instr(NEW.agent_role,char(0))=0
        AND instr(NEW.agent_role,char(9))=0
        AND instr(NEW.agent_role,char(10))=0
        AND instr(NEW.agent_role,char(13))=0
    ))
    AND (NEW.epic_spawn_ordinal IS NULL OR
         NEW.epic_spawn_ordinal BETWEEN 1 AND 4294967295)
) BEGIN SELECT RAISE(ABORT,'V100 invalid session display identity'); END;
CREATE TRIGGER sessions_v100_identity_immutable
BEFORE UPDATE OF agent_role,epic_spawn_ordinal ON sessions
WHEN NEW.agent_role IS NOT OLD.agent_role
  OR NEW.epic_spawn_ordinal IS NOT OLD.epic_spawn_ordinal
BEGIN SELECT RAISE(ABORT,'V100 session display identity is immutable'); END;

CREATE TABLE session_tags (
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    tag TEXT NOT NULL,
    PRIMARY KEY (session_id, tag)
);
CREATE INDEX idx_session_tags_tag ON session_tags(tag);

CREATE TABLE conversation_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL REFERENCES sessions(id),
    sequence INTEGER NOT NULL,
    event_type TEXT NOT NULL,
    role TEXT,
    content TEXT NOT NULL DEFAULT '',
    tool_name TEXT,
    tool_input TEXT,
    created_at TEXT NOT NULL,
    tool_use_id TEXT,
    metadata TEXT
);
CREATE INDEX idx_events_session_id ON conversation_events(session_id);
CREATE INDEX idx_events_session_sequence ON conversation_events(session_id, sequence);
CREATE INDEX idx_events_tool_use_id ON conversation_events(tool_use_id);

CREATE TABLE model_invocations (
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
    completed_at TEXT,
    cancellation_requested_at TEXT,
    cancellation_reason TEXT,
    cancellation_mechanism TEXT,
    tool_count INTEGER,
    tool_spec_bytes INTEGER,
    front_fingerprint TEXT,
    front_change TEXT,
    front_tool_names_json TEXT,
    called_tools_json TEXT,
    cache_creation_5m_tokens INTEGER,
    cache_creation_1h_tokens INTEGER,
    baseline_cache_creation_5m_tokens INTEGER,
    baseline_cache_creation_1h_tokens INTEGER
);
CREATE UNIQUE INDEX idx_model_invocations_dedup
    ON model_invocations(dedup_key) WHERE dedup_key IS NOT NULL;
CREATE INDEX idx_model_invocations_session_id ON model_invocations(session_id);
CREATE INDEX idx_model_invocations_purpose ON model_invocations(purpose);
CREATE INDEX idx_fleet_invocations_created ON model_invocations(created_at DESC, id);
CREATE INDEX idx_fleet_session_invocations ON model_invocations(session_id, status, created_at DESC);
CREATE INDEX model_invocations_completed_lifecycle
    ON model_invocations(completed_at)
    WHERE invocation_kind='session_lifecycle' AND status='completed'
      AND error_class IS NULL AND session_id IS NOT NULL;
CREATE INDEX model_invocations_completed_at ON model_invocations(completed_at);
CREATE INDEX model_invocations_session_cost
    ON model_invocations(
        session_id, admission_status, status, purpose,
        created_at, id, estimated_cost_usd, provider, model
    );
CREATE INDEX idx_model_invocations_live_admitted
    ON model_invocations(created_at)
    WHERE admission_status='admitted' AND status IN ('running', 'cancellation_requested');

CREATE TABLE conversation_event_provenance (
    conversation_event_id INTEGER PRIMARY KEY REFERENCES conversation_events(id) ON DELETE RESTRICT,
    producer_kind TEXT NOT NULL CHECK(producer_kind IN ('provider_assistant_output','daemon_provider_diagnostic','provider_other')),
    model_invocation_id TEXT NOT NULL CHECK(length(model_invocation_id)=36 AND model_invocation_id=lower(model_invocation_id) AND substr(model_invocation_id,9,1)='-' AND substr(model_invocation_id,14,1)='-' AND substr(model_invocation_id,19,1)='-' AND substr(model_invocation_id,24,1)='-' AND length(replace(model_invocation_id,'-',''))=32 AND replace(model_invocation_id,'-','') NOT GLOB '*[^0-9a-f]*') REFERENCES model_invocations(id) ON DELETE RESTRICT,
    provider_event_type TEXT NOT NULL CHECK(length(provider_event_type) BETWEEN 1 AND 128),
    created_at TEXT NOT NULL
);
CREATE INDEX idx_conversation_event_provenance_invocation
    ON conversation_event_provenance(model_invocation_id, producer_kind, conversation_event_id);
CREATE TRIGGER conversation_event_provenance_identity_guard BEFORE INSERT ON conversation_event_provenance
WHEN NOT EXISTS (
    SELECT 1 FROM conversation_events e
    JOIN model_invocations mi ON mi.id=NEW.model_invocation_id
    WHERE e.id=NEW.conversation_event_id AND mi.session_id=e.session_id
      AND (NEW.producer_kind='provider_other'
           OR (e.event_type='Message' AND e.role='Assistant'))
)
BEGIN SELECT RAISE(ABORT,'conversation event provenance must match event/invocation identity'); END;
CREATE TRIGGER conversation_event_provenance_no_update BEFORE UPDATE ON conversation_event_provenance
BEGIN SELECT RAISE(ABORT,'conversation event provenance is immutable'); END;
CREATE TRIGGER conversation_event_provenance_no_delete BEFORE DELETE ON conversation_event_provenance
BEGIN SELECT RAISE(ABORT,'conversation event provenance is retained'); END;

CREATE TABLE pending_question_publications (
    session_id TEXT PRIMARY KEY NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    publication_id TEXT NOT NULL UNIQUE,
    epoch INTEGER NOT NULL CHECK(epoch>0),
    state TEXT NOT NULL CHECK(state IN ('unresolved','published','cleared')),
    question_json TEXT,
    conversation_event_id INTEGER REFERENCES conversation_events(id) ON DELETE CASCADE,
    event_sequence INTEGER,
    tool_use_id TEXT,
    model_invocation_id TEXT REFERENCES model_invocations(id) ON DELETE CASCADE,
    updated_at TEXT NOT NULL,
    CHECK(state<>'published' OR
        (question_json IS NOT NULL AND json_valid(question_json)
         AND conversation_event_id IS NOT NULL AND event_sequence IS NOT NULL
         AND tool_use_id IS NOT NULL AND length(tool_use_id)>0))
);

CREATE TABLE turn_metrics (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL REFERENCES sessions(id),
    turn_number INTEGER NOT NULL,
    input_tokens INTEGER NOT NULL DEFAULT 0,
    cache_creation_tokens INTEGER NOT NULL DEFAULT 0,
    cache_read_tokens INTEGER NOT NULL DEFAULT 0,
    output_tokens INTEGER NOT NULL DEFAULT 0,
    stop_reason TEXT,
    tools_used TEXT,
    tool_count INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    model TEXT,
    thinking_tokens INTEGER NOT NULL DEFAULT 0,
    cache_creation_1h_tokens INTEGER NOT NULL DEFAULT 0,
    cache_creation_5m_tokens INTEGER NOT NULL DEFAULT 0,
    service_tier TEXT
);
CREATE INDEX idx_turn_metrics_session ON turn_metrics(session_id);
CREATE INDEX idx_turn_metrics_session_turn ON turn_metrics(session_id, turn_number);

CREATE TABLE model_segments (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL,
    model_id TEXT NOT NULL,
    from_sequence INTEGER NOT NULL,
    to_sequence INTEGER,
    created_at TEXT NOT NULL,
    FOREIGN KEY (session_id) REFERENCES sessions(id) ON DELETE CASCADE
);
CREATE INDEX idx_model_segments_session ON model_segments(session_id, from_sequence);

CREATE TABLE context_snapshots (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    tokens_used INTEGER NOT NULL,
    created_at TEXT NOT NULL
);
CREATE INDEX idx_context_snapshots_session_latest
    ON context_snapshots(session_id, created_at DESC);

CREATE TABLE model_budget_policies (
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
    updated_at TEXT NOT NULL,
    alert_threshold_ratio REAL
);

CREATE TABLE model_budget_counters (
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

CREATE TABLE model_budget_alert_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    invocation_id TEXT NOT NULL,
    scope_kind TEXT NOT NULL,
    scope_id TEXT NOT NULL,
    purpose TEXT NOT NULL,
    metric TEXT NOT NULL,
    remaining INTEGER NOT NULL,
    limit_value INTEGER NOT NULL,
    threshold INTEGER NOT NULL,
    emitted_at TEXT NOT NULL,
    UNIQUE(invocation_id, scope_kind, scope_id, purpose, metric, threshold)
);
CREATE INDEX idx_model_budget_alert_events_emitted_at
    ON model_budget_alert_events(emitted_at DESC, id DESC);

CREATE TABLE operator_messages (
    id TEXT PRIMARY KEY CHECK(rsi_uuid_is_canonical(id)),
    session_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(session_id)) REFERENCES sessions(id),
    idempotency_key TEXT NOT NULL CHECK(length(idempotency_key) BETWEEN 1 AND 128),
    content TEXT NOT NULL CHECK(length(content) BETWEEN 1 AND 65536),
    original_content TEXT NOT NULL CHECK(length(original_content) BETWEEN 1 AND 65536),
    state TEXT NOT NULL CHECK(state IN ('queued','dispatching','effect_possible','delivered','withdrawn','uncertain','undeliverable')),
    created_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(created_at)),
    updated_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(updated_at)),
    delivered_at TEXT CHECK(delivered_at IS NULL OR rsi_rfc3339_nanos_is_canonical(delivered_at)),
    undeliverable_reason TEXT CHECK(undeliverable_reason IS NULL OR length(undeliverable_reason) BETWEEN 1 AND 256),
    original_session_id TEXT CHECK(original_session_id IS NULL OR rsi_uuid_is_canonical(original_session_id)),
    hold_reason TEXT CHECK(hold_reason IS NULL OR length(hold_reason) BETWEEN 1 AND 256),
    hold_since TEXT CHECK(hold_since IS NULL OR rsi_rfc3339_nanos_is_canonical(hold_since)),
    CHECK((state = 'undeliverable') = (undeliverable_reason IS NOT NULL)),
    UNIQUE(session_id, idempotency_key)
);
CREATE INDEX operator_messages_fifo ON operator_messages(session_id, state, created_at, id);
CREATE UNIQUE INDEX operator_messages_one_dispatching
    ON operator_messages(session_id) WHERE state IN ('dispatching', 'effect_possible');

CREATE TABLE operator_message_rebinds (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    message_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(message_id)),
    from_session_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(from_session_id)),
    to_session_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(to_session_id)),
    reason TEXT NOT NULL CHECK(length(reason) BETWEEN 1 AND 256),
    at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(at))
);
CREATE INDEX operator_message_rebinds_message ON operator_message_rebinds(message_id, id);

CREATE TABLE sandbox_custody_roots (
    custody_id TEXT PRIMARY KEY,
    canonical_repo_dir TEXT NOT NULL,
    sandbox_root TEXT NOT NULL UNIQUE,
    sandbox_branch TEXT NOT NULL,
    repository_identity TEXT NOT NULL,
    source_commit TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('live','purged','failed','quarantined')),
    owner_session_id TEXT UNIQUE REFERENCES sessions(id) ON DELETE RESTRICT DEFERRABLE INITIALLY DEFERRED,
    generation INTEGER NOT NULL CHECK (generation > 0),
    event_sequence INTEGER NOT NULL CHECK (event_sequence > 0),
    validation_state TEXT NOT NULL CHECK (validation_state IN ('verified','unverified','invalid')),
    validated_generation INTEGER,
    validated_at TEXT,
    validation_error_code TEXT,
    effect_boot_id TEXT,
    reserved_effects INTEGER NOT NULL DEFAULT 0 CHECK (reserved_effects >= 0),
    active_effects INTEGER NOT NULL DEFAULT 0 CHECK (active_effects >= 0),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    tombstoned_at TEXT,
    allocation_id TEXT,
    UNIQUE (custody_id, generation),
    CHECK ((state='live' AND owner_session_id IS NOT NULL AND tombstoned_at IS NULL)
        OR (state IN ('purged','failed','quarantined') AND owner_session_id IS NULL)),
    CHECK ((validation_state='verified' AND validated_generation=generation AND validated_at IS NOT NULL AND validation_error_code IS NULL)
        OR (validation_state='unverified' AND validated_generation IS NULL AND validated_at IS NULL AND validation_error_code IS NULL)
        OR (validation_state='invalid' AND validated_generation=generation AND validated_at IS NOT NULL AND validation_error_code IS NOT NULL)),
    CHECK ((reserved_effects=0 AND active_effects=0 AND effect_boot_id IS NULL)
        OR ((reserved_effects>0 OR active_effects>0) AND effect_boot_id IS NOT NULL)),
    CHECK (state='live' OR (reserved_effects=0 AND active_effects=0))
);
CREATE INDEX idx_sandbox_custody_roots_owner ON sandbox_custody_roots(owner_session_id);
CREATE INDEX idx_sandbox_custody_roots_state ON sandbox_custody_roots(state, validation_state);
CREATE UNIQUE INDEX idx_sandbox_custody_roots_allocation_id
    ON sandbox_custody_roots(allocation_id);
CREATE INDEX idx_sandbox_custody_roots_reclaim_owner_v119
    ON sandbox_custody_roots(owner_session_id, generation, custody_id)
    WHERE state='live' AND validation_state='verified' AND reserved_effects=0 AND active_effects=0;
CREATE INDEX idx_sandbox_custody_roots_repository_state_v119
    ON sandbox_custody_roots(repository_identity, state, custody_id, generation);

CREATE TABLE sandbox_custody_events (
    event_id TEXT PRIMARY KEY,
    custody_id TEXT NOT NULL REFERENCES sandbox_custody_roots(custody_id) ON DELETE RESTRICT,
    sequence INTEGER NOT NULL CHECK (sequence > 0),
    event_kind TEXT NOT NULL CHECK (event_kind IN ('allocated','transferred','validation_failed','tombstoned','failed','quarantined')),
    cause TEXT NOT NULL CHECK (cause IN ('fresh_launch','agent_spawn_child','rotation','retry','agent_fresh','codex_app_server_replacement','recursive_live','startup_reconciliation','purge','cleanup_failure','effect_revalidation')),
    from_generation INTEGER,
    to_generation INTEGER NOT NULL CHECK (to_generation > 0),
    from_owner_session_id TEXT REFERENCES sessions(id) ON DELETE RESTRICT,
    to_owner_session_id TEXT REFERENCES sessions(id) ON DELETE RESTRICT,
    origin_session_id TEXT REFERENCES sessions(id) ON DELETE RESTRICT,
    scheduled_job_id TEXT,
    prior_state TEXT,
    next_state TEXT NOT NULL CHECK (next_state IN ('live','purged','failed','quarantined')),
    error_code TEXT,
    occurred_at TEXT NOT NULL,
    UNIQUE (custody_id, sequence),
    CHECK (prior_state IS NULL OR prior_state IN ('live','purged','failed','quarantined')),
    CHECK ((event_kind='allocated' AND from_generation IS NULL AND to_generation=1)
        OR (event_kind='validation_failed' AND from_generation=to_generation)
        OR (event_kind NOT IN ('allocated','validation_failed') AND from_generation IS NOT NULL AND to_generation=from_generation+1)),
    CHECK ((event_kind='allocated' AND from_owner_session_id IS NULL AND to_owner_session_id IS NOT NULL AND next_state='live')
        OR (event_kind='transferred' AND from_owner_session_id IS NOT NULL AND to_owner_session_id IS NOT NULL AND from_owner_session_id!=to_owner_session_id AND next_state='live')
        OR (event_kind='validation_failed' AND from_owner_session_id IS NOT NULL AND to_owner_session_id=from_owner_session_id AND from_generation=to_generation AND error_code IS NOT NULL)
        OR (event_kind IN ('tombstoned','failed','quarantined') AND to_owner_session_id IS NULL AND next_state!='live')),
    CHECK (cause!='agent_fresh' OR (origin_session_id IS NOT NULL AND scheduled_job_id IS NOT NULL))
);
CREATE INDEX idx_sandbox_custody_events_order ON sandbox_custody_events(custody_id, sequence);
CREATE INDEX idx_sandbox_custody_events_to_owner ON sandbox_custody_events(custody_id, to_owner_session_id);

CREATE TABLE session_execution_projections (
    session_id TEXT PRIMARY KEY,
    schema_version INTEGER NOT NULL CHECK (schema_version=1),
    projection_version INTEGER NOT NULL CHECK (projection_version=1),
    execution_state TEXT NOT NULL CHECK (execution_state IN ('ordinary_unsandboxed','live_sandboxed','historical_purged','historical_transferred','historical_cleanup_failed','quarantined','invalid')),
    freshness TEXT NOT NULL CHECK (freshness IN ('verified','unverified','invalid')),
    canonical_repo_dir TEXT NOT NULL,
    effective_cwd TEXT,
    custody_id TEXT REFERENCES sandbox_custody_roots(custody_id) ON DELETE RESTRICT,
    custody_generation INTEGER,
    validated_at TEXT,
    error_code TEXT,
    updated_at TEXT NOT NULL,
    CHECK ((effective_cwd IS NOT NULL AND freshness='verified' AND execution_state IN ('ordinary_unsandboxed','live_sandboxed'))
        OR (effective_cwd IS NULL AND NOT (freshness='verified' AND execution_state IN ('ordinary_unsandboxed','live_sandboxed')))),
    CHECK ((freshness='verified' AND validated_at IS NOT NULL AND error_code IS NULL)
        OR (freshness='unverified' AND validated_at IS NULL AND error_code IS NULL AND effective_cwd IS NULL)
        OR (freshness='invalid' AND validated_at IS NOT NULL AND error_code IS NOT NULL AND effective_cwd IS NULL))
);
CREATE INDEX idx_session_execution_projections_custody
    ON session_execution_projections(custody_id, session_id);

CREATE TRIGGER sandbox_custody_roots_no_delete BEFORE DELETE ON sandbox_custody_roots
BEGIN SELECT RAISE(ABORT, 'sandbox custody roots are immutable history'); END;
CREATE TRIGGER sandbox_custody_events_no_delete BEFORE DELETE ON sandbox_custody_events
BEGIN SELECT RAISE(ABORT, 'sandbox custody events are immutable history'); END;
CREATE TRIGGER session_execution_projections_no_delete BEFORE DELETE ON session_execution_projections
BEGIN SELECT RAISE(ABORT, 'sandbox custody projections are retained history'); END;
CREATE TRIGGER sandbox_custody_events_immutable BEFORE UPDATE ON sandbox_custody_events
BEGIN SELECT RAISE(ABORT, 'sandbox custody events are immutable'); END;
CREATE TRIGGER sandbox_custody_roots_identity_immutable BEFORE UPDATE ON sandbox_custody_roots
WHEN NEW.custody_id != OLD.custody_id OR NEW.canonical_repo_dir != OLD.canonical_repo_dir OR NEW.sandbox_root != OLD.sandbox_root OR NEW.sandbox_branch != OLD.sandbox_branch OR NEW.repository_identity != OLD.repository_identity OR NEW.source_commit != OLD.source_commit OR NEW.created_at != OLD.created_at
BEGIN SELECT RAISE(ABORT, 'sandbox custody root identity is immutable'); END;
CREATE TRIGGER sandbox_custody_roots_monotonic BEFORE UPDATE ON sandbox_custody_roots
WHEN NEW.generation < OLD.generation OR NEW.event_sequence < OLD.event_sequence
BEGIN SELECT RAISE(ABORT, 'sandbox custody generation and event sequence are forward only'); END;
CREATE TRIGGER sandbox_custody_roots_transition_event BEFORE UPDATE ON sandbox_custody_roots
WHEN (NEW.owner_session_id IS NOT OLD.owner_session_id OR NEW.state != OLD.state) AND (NEW.generation != OLD.generation + 1 OR NEW.event_sequence != OLD.event_sequence + 1 OR NOT EXISTS (SELECT 1 FROM sandbox_custody_events e WHERE e.custody_id=OLD.custody_id AND e.sequence=NEW.event_sequence AND e.to_generation=NEW.generation))
BEGIN SELECT RAISE(ABORT, 'sandbox custody transition requires next immutable event'); END;
CREATE TRIGGER sessions_execution_projection_after_insert AFTER INSERT ON sessions BEGIN
    INSERT INTO session_execution_projections (session_id,schema_version,projection_version,execution_state,freshness,canonical_repo_dir,effective_cwd,custody_id,custody_generation,validated_at,error_code,updated_at)
    VALUES (NEW.id,1,1,CASE WHEN NEW.sandbox_kind IS NULL AND NEW.sandbox_root IS NULL AND NEW.sandbox_branch IS NULL AND NEW.sandbox_cleanup_state IS NULL THEN 'ordinary_unsandboxed' WHEN NEW.sandbox_cleanup_state='Purged' THEN 'historical_purged' WHEN NEW.sandbox_cleanup_state='Failed' THEN 'historical_cleanup_failed' WHEN NEW.sandbox_kind IS NOT NULL AND NEW.sandbox_root IS NOT NULL AND NEW.sandbox_branch IS NOT NULL AND NEW.sandbox_cleanup_state='Live' THEN 'live_sandboxed' ELSE 'invalid' END,'unverified',NEW.working_dir,NULL,NULL,NULL,NULL,NULL,NEW.updated_at);
END;
CREATE TRIGGER sessions_execution_projection_purge_guard BEFORE DELETE ON sessions
WHEN NOT EXISTS (
    SELECT 1 FROM session_execution_projections
    WHERE session_id=OLD.id
      AND execution_state IN ('historical_purged','historical_transferred')
      AND freshness='verified'
      AND effective_cwd IS NULL
      AND validated_at IS NOT NULL
      AND error_code IS NULL
)
BEGIN SELECT RAISE(ABORT, 'session purge requires retained terminal execution projection'); END;

CREATE TABLE sandbox_published_tips (
    custody_id TEXT NOT NULL REFERENCES sandbox_custody_roots(custody_id) ON DELETE RESTRICT,
    sequence INTEGER NOT NULL CHECK (sequence > 0),
    owner_session_id TEXT NOT NULL,
    commit_id TEXT NOT NULL CHECK (length(commit_id) = 40 AND commit_id NOT GLOB '*[^0-9a-f]*'),
    source_commit TEXT NOT NULL,
    recorded_at TEXT NOT NULL,
    PRIMARY KEY (custody_id, sequence),
    UNIQUE (custody_id, commit_id)
);

CREATE TABLE sandbox_target_reclaim_intents (
    schedule_id INTEGER PRIMARY KEY AUTOINCREMENT,
    custody_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(custody_id)),
    generation INTEGER NOT NULL CHECK(generation>0),
    allocation_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(allocation_id)),
    bucket INTEGER NOT NULL CHECK(bucket BETWEEN 0 AND 255),
    slot_name TEXT NOT NULL
        CHECK(slot_name='v3_' || custody_id || '_' || CAST(generation AS TEXT)),
    payload_name TEXT NOT NULL CHECK(payload_name='payload'),
    expected_device INTEGER NOT NULL CHECK(expected_device>=0),
    expected_inode INTEGER NOT NULL CHECK(expected_inode>0),
    state TEXT NOT NULL CHECK(state IN ('Prepared','Staged','Deleting')),
    row_version INTEGER NOT NULL CHECK(row_version>0),
    prepared_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(prepared_at)),
    staged_at TEXT CHECK(staged_at IS NULL OR rsi_rfc3339_nanos_is_canonical(staged_at)),
    deleting_at TEXT
        CHECK(deleting_at IS NULL OR rsi_rfc3339_nanos_is_canonical(deleting_at)),
    updated_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(updated_at)),
    UNIQUE(custody_id, generation),
    UNIQUE(bucket, slot_name),
    FOREIGN KEY(custody_id)
        REFERENCES sandbox_custody_roots(custody_id)
        ON UPDATE RESTRICT ON DELETE RESTRICT DEFERRABLE INITIALLY DEFERRED,
    CHECK((state='Prepared' AND row_version=1 AND staged_at IS NULL AND deleting_at IS NULL)
       OR (state='Staged' AND row_version>=2 AND staged_at IS NOT NULL AND deleting_at IS NULL)
       OR (state='Deleting' AND row_version>=3 AND staged_at IS NOT NULL
           AND deleting_at IS NOT NULL)),
    CHECK(updated_at>=prepared_at
      AND (staged_at IS NULL OR staged_at>=prepared_at)
      AND (deleting_at IS NULL OR deleting_at>=staged_at))
);
CREATE INDEX idx_sandbox_target_reclaim_intents_state_v119
    ON sandbox_target_reclaim_intents(state, schedule_id);
CREATE TRIGGER sandbox_target_reclaim_intents_v119_identity_immutable
BEFORE UPDATE ON sandbox_target_reclaim_intents
WHEN NEW.schedule_id!=OLD.schedule_id
  OR NEW.custody_id!=OLD.custody_id OR NEW.generation!=OLD.generation
  OR NEW.allocation_id!=OLD.allocation_id OR NEW.bucket!=OLD.bucket
  OR NEW.slot_name!=OLD.slot_name OR NEW.payload_name!=OLD.payload_name
  OR NEW.expected_device!=OLD.expected_device OR NEW.expected_inode!=OLD.expected_inode
  OR NEW.prepared_at!=OLD.prepared_at
BEGIN SELECT RAISE(ABORT,'V119 target reclaim intent identity is immutable'); END;
CREATE TRIGGER sandbox_target_reclaim_intents_v119_forward_update
BEFORE UPDATE ON sandbox_target_reclaim_intents
WHEN NEW.row_version!=OLD.row_version+1 OR NEW.updated_at<OLD.updated_at
  OR NOT ((OLD.state='Prepared' AND NEW.state='Staged'
           AND OLD.staged_at IS NULL AND NEW.staged_at IS NOT NULL
           AND NEW.deleting_at IS NULL)
      OR (OLD.state='Staged' AND NEW.state='Deleting'
           AND NEW.staged_at=OLD.staged_at AND OLD.deleting_at IS NULL
           AND NEW.deleting_at IS NOT NULL))
BEGIN SELECT RAISE(ABORT,'V119 target reclaim intent transition is not forward'); END;
CREATE TRIGGER sandbox_target_reclaim_intents_v119_terminal_delete
BEFORE DELETE ON sandbox_target_reclaim_intents
WHEN NOT EXISTS (
    SELECT 1 FROM sandbox_target_reclaim_intent_events e
    WHERE e.schedule_id=OLD.schedule_id
      AND e.custody_id=OLD.custody_id AND e.generation=OLD.generation
      AND e.final_row_version=OLD.row_version
      AND ((OLD.state='Deleting' AND e.terminal_state='Completed')
           OR (OLD.state='Prepared' AND e.terminal_state='Abandoned'))
)
BEGIN SELECT RAISE(ABORT,'V119 target reclaim intent requires terminal evidence'); END;

CREATE TABLE sandbox_target_reclaim_intent_events (
    event_id INTEGER PRIMARY KEY AUTOINCREMENT,
    schedule_id INTEGER NOT NULL CHECK(schedule_id>0),
    custody_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(custody_id)),
    generation INTEGER NOT NULL CHECK(generation>0),
    allocation_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(allocation_id)),
    bucket INTEGER NOT NULL CHECK(bucket BETWEEN 0 AND 255),
    slot_name TEXT NOT NULL
        CHECK(slot_name='v3_' || custody_id || '_' || CAST(generation AS TEXT)),
    payload_name TEXT NOT NULL CHECK(payload_name='payload'),
    expected_device INTEGER NOT NULL CHECK(expected_device>=0),
    expected_inode INTEGER NOT NULL CHECK(expected_inode>0),
    terminal_state TEXT NOT NULL CHECK(terminal_state IN ('Completed','Abandoned')),
    reason TEXT NOT NULL CHECK(length(reason) BETWEEN 1 AND 96),
    final_row_version INTEGER NOT NULL CHECK(final_row_version>0),
    recorded_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(recorded_at)),
    UNIQUE(schedule_id),
    UNIQUE(custody_id,generation)
);
CREATE INDEX idx_sandbox_target_reclaim_intent_events_identity_v119
    ON sandbox_target_reclaim_intent_events(custody_id,generation,event_id);
CREATE TRIGGER sandbox_target_reclaim_intent_events_v119_exact_insert
BEFORE INSERT ON sandbox_target_reclaim_intent_events
WHEN NOT EXISTS (
    SELECT 1 FROM sandbox_target_reclaim_intents i
    WHERE i.schedule_id=NEW.schedule_id AND i.custody_id=NEW.custody_id
      AND i.generation=NEW.generation AND i.allocation_id=NEW.allocation_id
      AND i.bucket=NEW.bucket AND i.slot_name=NEW.slot_name
      AND i.payload_name=NEW.payload_name
      AND i.expected_device=NEW.expected_device
      AND i.expected_inode=NEW.expected_inode
      AND i.row_version=NEW.final_row_version
      AND ((i.state='Deleting' AND NEW.terminal_state='Completed')
           OR (i.state='Prepared' AND NEW.terminal_state='Abandoned'))
)
BEGIN SELECT RAISE(ABORT,'V119 target reclaim terminal evidence identity mismatch'); END;
CREATE TRIGGER sandbox_target_reclaim_intent_events_v119_no_update
BEFORE UPDATE ON sandbox_target_reclaim_intent_events
BEGIN SELECT RAISE(ABORT,'V119 target reclaim terminal evidence is immutable'); END;
CREATE TRIGGER sandbox_target_reclaim_intent_events_v119_no_delete
BEFORE DELETE ON sandbox_target_reclaim_intent_events
BEGIN SELECT RAISE(ABORT,'V119 target reclaim terminal evidence is retained'); END;

CREATE TABLE provider_accounts (
    id TEXT PRIMARY KEY NOT NULL CHECK(rsi_uuid_is_canonical(id)),
    provider TEXT NOT NULL CHECK(provider IN ('claude', 'codex')),
    label TEXT NOT NULL COLLATE NOCASE
        CHECK(length(label) BETWEEN 1 AND 40 AND label NOT GLOB '*[^a-zA-Z0-9_-]*'),
    ordinal INTEGER NOT NULL CHECK(ordinal BETWEEN 0 AND 2147483647),
    home_dir BLOB NOT NULL CHECK(typeof(home_dir) = 'blob'),
    fingerprint TEXT,
    enabled INTEGER NOT NULL CHECK(enabled IN (0, 1)),
    is_default INTEGER NOT NULL CHECK(is_default IN (0, 1)),
    state TEXT NOT NULL DEFAULT 'unknown'
        CHECK(state IN ('logged_in', 'logged_out', 'revoked', 'mismatch', 'unknown')),
    created_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(created_at)),
    updated_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(updated_at)),
    tombstoned_at TEXT CHECK(rsi_rfc3339_nanos_is_canonical(tombstoned_at)),
    CHECK(is_default = 0 OR (enabled = 1 AND tombstoned_at IS NULL)),
    CHECK(is_default = 1 OR label <> 'default')
);
CREATE UNIQUE INDEX provider_accounts_default
    ON provider_accounts(provider) WHERE is_default = 1;
CREATE UNIQUE INDEX provider_accounts_active_label
    ON provider_accounts(provider, label) WHERE tombstoned_at IS NULL;
CREATE UNIQUE INDEX provider_accounts_active_ordinal
    ON provider_accounts(provider, ordinal) WHERE tombstoned_at IS NULL;

CREATE TABLE session_account_bindings (
    session_id TEXT NOT NULL REFERENCES sessions(id),
    account_id TEXT NOT NULL REFERENCES provider_accounts(id),
    bound_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(bound_at)),
    reason TEXT NOT NULL CHECK(reason IN ('launch', 'pinned', 'rotation', 'operator_move')),
    PRIMARY KEY(session_id, bound_at)
);
CREATE INDEX session_account_bindings_account ON session_account_bindings(account_id);

CREATE TABLE provider_account_pins (
    scope_kind TEXT NOT NULL CHECK(scope_kind IN ('seat', 'project', 'session')),
    scope_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(scope_id)),
    provider TEXT NOT NULL CHECK(provider IN ('claude', 'codex')),
    account_id TEXT NOT NULL REFERENCES provider_accounts(id),
    PRIMARY KEY(scope_kind, scope_id, provider)
);
CREATE INDEX provider_account_pins_account ON provider_account_pins(account_id);

CREATE TABLE provider_rate_limit_windows (
    provider TEXT NOT NULL,
    account_id TEXT NOT NULL CHECK(account_id = 'default' OR rsi_uuid_is_canonical(account_id)),
    window_key TEXT NOT NULL,
    utilization REAL NOT NULL,
    resets_at_epoch INTEGER,
    status TEXT,
    rate_limit_type TEXT,
    overage_status TEXT,
    is_using_overage INTEGER NOT NULL DEFAULT 0,
    observed_at TEXT NOT NULL,
    observed_session_id TEXT REFERENCES sessions(id),
    PRIMARY KEY (provider, account_id, window_key)
);

CREATE TABLE issues (
    id TEXT PRIMARY KEY CHECK(length(id) = 36 AND id = lower(id)),
    project_id TEXT NOT NULL CHECK(length(project_id) = 36 AND project_id = lower(project_id)),
    display_number INTEGER NOT NULL UNIQUE,
    title TEXT NOT NULL,
    body TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'Open'
        CHECK(status IN ('Open','InProgress','Closed','Cancelled')),
    priority INTEGER CHECK(priority IS NULL OR priority BETWEEN 1 AND 4),
    labels TEXT NOT NULL DEFAULT '[]' CHECK(json_valid(labels)),
    created_by_session_id TEXT,
    assignee TEXT,
    idea_id TEXT CHECK(idea_id IS NULL OR (length(idea_id) = 36 AND idea_id = lower(idea_id))),
    source_event_id TEXT CHECK(source_event_id IS NULL OR (length(source_event_id) = 36 AND source_event_id = lower(source_event_id))),
    source_finding_ref TEXT CHECK(source_finding_ref IS NULL OR (
        length(CAST(source_finding_ref AS BLOB)) BETWEEN 84 AND 211
        AND substr(source_finding_ref, 1, 18) = 'finding:v1:sha256:'
        AND length(substr(source_finding_ref, 19, 64)) = 64
        AND substr(source_finding_ref, 19, 64) NOT GLOB '*[^0-9a-f]*'
        AND substr(source_finding_ref, 83, 1) = ':'
        AND length(substr(source_finding_ref, 84)) BETWEEN 1 AND 128
        AND substr(source_finding_ref, 84) NOT GLOB '*[^A-Za-z0-9._-]*'
    )),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    closed_at TEXT,
    row_version INTEGER NOT NULL DEFAULT 1 CHECK(row_version >= 1),
    archived_at TEXT CHECK(archived_at IS NULL OR (length(archived_at)=30 AND archived_at GLOB '[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]T[0-9][0-9]:[0-9][0-9]:[0-9][0-9].[0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9]Z')),
    UNIQUE(id, project_id),
    CHECK(source_event_id IS NULL OR idea_id IS NOT NULL),
    CHECK(source_finding_ref IS NULL OR idea_id IS NOT NULL),
    FOREIGN KEY(project_id) REFERENCES projects(id) ON DELETE RESTRICT
);
CREATE INDEX idx_issues_status ON issues(status, display_number);
CREATE INDEX idx_issues_created_by ON issues(created_by_session_id, display_number);
CREATE INDEX idx_issues_project_display ON issues(project_id, display_number);
CREATE INDEX idx_issues_project_ready ON issues(project_id, status, archived_at, (priority IS NULL), priority, created_at, id);
CREATE INDEX idx_issues_project_creator ON issues(project_id, created_by_session_id, display_number);
CREATE INDEX idx_issues_project_idea ON issues(project_id, idea_id, display_number) WHERE idea_id IS NOT NULL;
CREATE INDEX idx_issues_source_event ON issues(project_id, idea_id, source_event_id) WHERE source_event_id IS NOT NULL;
CREATE INDEX idx_issues_source_finding ON issues(project_id, source_finding_ref) WHERE source_finding_ref IS NOT NULL;
CREATE INDEX issue_board_closed_window ON issues(project_id, status, archived_at, closed_at);
CREATE INDEX issues_remote_updated_seek ON issues(project_id, updated_at DESC, display_number, id);
CREATE INDEX issues_remote_priority_seek ON issues(project_id, (priority IS NULL), COALESCE(priority, 0), display_number, id);
CREATE INDEX issues_open_unarchived_project ON issues(project_id) WHERE status='Open' AND archived_at IS NULL;
CREATE INDEX issues_open_auto_dispatch_label ON issues(project_id, status, updated_at, id)
    WHERE status IN ('Open','InProgress') AND archived_at IS NULL AND instr(lower(labels),'dispatch:auto')>0;
CREATE TRIGGER issues_no_delete BEFORE DELETE ON issues
BEGIN SELECT RAISE(ABORT,'issues_are_append_only'); END;

CREATE TABLE issue_deps (
    project_id TEXT NOT NULL CHECK(length(project_id) = 36 AND project_id = lower(project_id)),
    issue_id TEXT NOT NULL,
    depends_on_id TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY(project_id, issue_id, depends_on_id),
    CHECK(issue_id <> depends_on_id),
    FOREIGN KEY(issue_id, project_id) REFERENCES issues(id, project_id) ON DELETE CASCADE,
    FOREIGN KEY(depends_on_id, project_id) REFERENCES issues(id, project_id) ON DELETE CASCADE
);
CREATE INDEX idx_issue_deps_blocker ON issue_deps(project_id, depends_on_id, issue_id);

CREATE TABLE issue_events (
    id TEXT PRIMARY KEY CHECK(length(id)=36 AND id=lower(id)),
    project_id TEXT NOT NULL CHECK(length(project_id)=36 AND project_id=lower(project_id)),
    issue_id TEXT NOT NULL CHECK(length(issue_id)=36 AND issue_id=lower(issue_id)),
    sequence INTEGER NOT NULL CHECK(sequence>=1),
    operation TEXT NOT NULL CHECK(operation IN ('baseline_imported','created','content_updated','status_updated','archived','restored','idea_linked','legacy_create_adopted')),
    actor_kind TEXT NOT NULL CHECK(actor_kind IN ('operator','session','system','manager')),
    actor_session_id TEXT CHECK(actor_session_id IS NULL OR (length(actor_session_id)=36 AND actor_session_id=lower(actor_session_id))),
    owning_epic_id TEXT CHECK(owning_epic_id IS NULL OR (length(owning_epic_id)=36 AND owning_epic_id=lower(owning_epic_id))),
    actor_label TEXT CHECK(actor_label IS NULL OR (length(CAST(actor_label AS BLOB)) BETWEEN 1 AND 256 AND instr(actor_label,char(0))=0)),
    expected_row_version INTEGER NOT NULL CHECK(expected_row_version>=0),
    resulting_row_version INTEGER NOT NULL CHECK(resulting_row_version>=1),
    idempotency_key TEXT CHECK(idempotency_key IS NULL OR (length(CAST(idempotency_key AS BLOB)) BETWEEN 1 AND 128 AND instr(idempotency_key,char(0))=0)),
    request_fingerprint TEXT NOT NULL CHECK(length(request_fingerprint)=71 AND substr(request_fingerprint,1,7)='sha256:' AND substr(request_fingerprint,8) NOT GLOB '*[^0-9a-f]*'),
    request_json TEXT NOT NULL CHECK(json_valid(request_json) AND json_extract(request_json,'$.domain')='rsi.issue.request/v1'),
    result_json TEXT NOT NULL CHECK(json_valid(result_json) AND json_extract(result_json,'$.id')=issue_id AND json_extract(result_json,'$.project_id')=project_id AND json_extract(result_json,'$.row_version')=resulting_row_version),
    occurred_at TEXT NOT NULL CHECK(length(occurred_at)=30 AND occurred_at GLOB '[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]T[0-9][0-9]:[0-9][0-9]:[0-9][0-9].[0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9]Z'),
    UNIQUE(issue_id, sequence),
    FOREIGN KEY(issue_id, project_id) REFERENCES issues(id, project_id) ON DELETE RESTRICT,
    CHECK(
        (actor_kind='session' AND actor_session_id IS NOT NULL AND actor_label IS NULL AND idempotency_key IS NOT NULL)
        OR (actor_kind IN ('operator','system') AND actor_session_id IS NULL AND owning_epic_id IS NULL AND actor_label IS NOT NULL AND idempotency_key IS NULL)
        OR (actor_kind='manager' AND actor_session_id IS NOT NULL AND actor_label IS NULL AND idempotency_key IS NOT NULL AND owning_epic_id IS NULL)
    ),
    CHECK(owning_epic_id IS NULL OR actor_kind='session'),
    CHECK(
        actor_kind!='session'
        OR operation IN ('created','legacy_create_adopted')
        OR owning_epic_id IS NOT NULL
    ),
    CHECK(
        actor_kind!='session'
        OR operation NOT IN ('created','legacy_create_adopted')
        OR owning_epic_id IS NULL
    ),
    CHECK(
        (operation IN ('baseline_imported','created') AND expected_row_version=0 AND resulting_row_version=1)
        OR (operation='legacy_create_adopted' AND expected_row_version=1 AND resulting_row_version=2)
        OR (operation NOT IN ('baseline_imported','created','legacy_create_adopted') AND resulting_row_version=expected_row_version+1)
    ),
    CHECK(sequence=resulting_row_version),
    CHECK(
        json_extract(request_json,'$.operation')=operation
        OR (operation='legacy_create_adopted' AND json_extract(request_json,'$.operation')='created')
    )
);
CREATE UNIQUE INDEX idx_issue_events_actor_key
    ON issue_events(actor_session_id, idempotency_key)
    WHERE actor_session_id IS NOT NULL AND idempotency_key IS NOT NULL;
CREATE INDEX idx_issue_events_project_time ON issue_events(project_id, occurred_at, id);
CREATE INDEX idx_issue_events_issue_sequence ON issue_events(issue_id, sequence);
CREATE TRIGGER issue_events_no_update BEFORE UPDATE ON issue_events
BEGIN SELECT RAISE(ABORT,'issue_events_are_immutable'); END;
CREATE TRIGGER issue_events_no_delete BEFORE DELETE ON issue_events
BEGIN SELECT RAISE(ABORT,'issue_events_are_immutable'); END;

CREATE TABLE issue_handoffs (
    issue_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(issue_id)) REFERENCES issues(id) ON DELETE RESTRICT,
    sequence INTEGER NOT NULL CHECK(sequence>=1),
    project_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(project_id)),
    author_session_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(author_session_id)),
    idempotency_key TEXT NOT NULL CHECK(length(CAST(idempotency_key AS BLOB)) BETWEEN 1 AND 128 AND instr(idempotency_key,char(0))=0),
    body TEXT NOT NULL CHECK(length(CAST(body AS BLOB)) BETWEEN 1 AND 65536 AND instr(body,char(0))=0),
    created_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(created_at)),
    PRIMARY KEY(issue_id, sequence),
    UNIQUE(author_session_id, idempotency_key)
);
CREATE INDEX issue_handoffs_auto_dispatch_retry ON issue_handoffs(issue_id, idempotency_key)
    WHERE idempotency_key GLOB 'kaizen-intake:v1:auto-dispatch-retry:*';
CREATE TRIGGER issue_handoffs_no_update BEFORE UPDATE ON issue_handoffs
BEGIN SELECT RAISE(ABORT,'issue handoffs are append-only'); END;
CREATE TRIGGER issue_handoffs_no_delete BEFORE DELETE ON issue_handoffs
BEGIN SELECT RAISE(ABORT,'issue handoffs are append-only'); END;
CREATE TRIGGER issue_handoffs_no_replace BEFORE INSERT ON issue_handoffs
WHEN EXISTS(SELECT 1 FROM issue_handoffs
    WHERE (issue_id=NEW.issue_id AND sequence=NEW.sequence)
       OR (author_session_id=NEW.author_session_id
           AND idempotency_key=NEW.idempotency_key))
BEGIN SELECT RAISE(ABORT,'issue handoffs are never replaced'); END;

CREATE TABLE issue_board_positions (
    issue_id TEXT PRIMARY KEY CHECK(rsi_uuid_is_canonical(issue_id)),
    project_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(project_id)),
    rank TEXT CHECK(rank IS NULL OR (length(rank) BETWEEN 1 AND 255
        AND rank NOT GLOB '*[^0-9a-z]*' AND substr(rank,-1)<>'0')),
    stage TEXT CHECK(stage IS NULL OR stage IN ('backlog','ready')),
    updated_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(updated_at)),
    CHECK(rank IS NOT NULL OR stage IS NOT NULL),
    FOREIGN KEY(issue_id, project_id) REFERENCES issues(id, project_id) ON DELETE RESTRICT
);

CREATE TABLE initiatives (
    id TEXT PRIMARY KEY CHECK(length(id)=36 AND id=lower(id)),
    project_id TEXT NOT NULL CHECK(length(project_id)=36 AND project_id=lower(project_id))
        REFERENCES projects(id) ON DELETE RESTRICT,
    parent_id TEXT CHECK(parent_id IS NULL OR (length(parent_id)=36 AND parent_id=lower(parent_id) AND parent_id!=id)),
    title TEXT NOT NULL CHECK(length(trim(title))>0 AND length(CAST(title AS BLOB))<=512),
    strategy TEXT NOT NULL CHECK(length(CAST(strategy AS BLOB))<=65536),
    owner TEXT NOT NULL CHECK(owner IN ('operator','project_manager')),
    target_date TEXT CHECK(target_date IS NULL OR (length(target_date)=10 AND date(target_date)=target_date)),
    status TEXT NOT NULL CHECK(status IN ('Planned','Active','Completed','Cancelled')),
    update_cadence_days INTEGER NOT NULL CHECK(update_cadence_days BETWEEN 1 AND 90),
    idempotency_key TEXT NOT NULL CHECK(length(idempotency_key) BETWEEN 1 AND 128),
    creation_fingerprint TEXT NOT NULL
        CHECK(length(creation_fingerprint)=64 AND creation_fingerprint=lower(creation_fingerprint)),
    row_version INTEGER NOT NULL CHECK(row_version>=1),
    created_at TEXT NOT NULL CHECK(length(created_at)=30),
    updated_at TEXT NOT NULL CHECK(length(updated_at)=30),
    UNIQUE(id, project_id),
    UNIQUE(project_id, idempotency_key),
    FOREIGN KEY(parent_id, project_id) REFERENCES initiatives(id, project_id) ON DELETE RESTRICT
);
CREATE INDEX idx_initiatives_project_created ON initiatives(project_id, created_at, id);
CREATE INDEX idx_initiatives_parent ON initiatives(parent_id, created_at, id) WHERE parent_id IS NOT NULL;
CREATE TRIGGER initiatives_no_delete BEFORE DELETE ON initiatives
BEGIN SELECT RAISE(ABORT,'initiatives cannot be deleted'); END;
CREATE TRIGGER initiatives_identity_immutable BEFORE UPDATE ON initiatives
WHEN NEW.id!=OLD.id OR NEW.project_id!=OLD.project_id
  OR NEW.idempotency_key!=OLD.idempotency_key OR NEW.created_at!=OLD.created_at
  OR NEW.creation_fingerprint!=OLD.creation_fingerprint
BEGIN SELECT RAISE(ABORT,'initiative identity is immutable'); END;

CREATE TABLE initiative_issues (
    id TEXT PRIMARY KEY CHECK(length(id)=36 AND id=lower(id)),
    project_id TEXT NOT NULL CHECK(length(project_id)=36 AND project_id=lower(project_id)),
    initiative_id TEXT NOT NULL,
    issue_id TEXT NOT NULL,
    linked_by_session_id TEXT CHECK(linked_by_session_id IS NULL OR (length(linked_by_session_id)=36 AND linked_by_session_id=lower(linked_by_session_id))),
    linked_at TEXT NOT NULL CHECK(length(linked_at)=30),
    unlinked_by_session_id TEXT CHECK(unlinked_by_session_id IS NULL OR (length(unlinked_by_session_id)=36 AND unlinked_by_session_id=lower(unlinked_by_session_id))),
    unlinked_at TEXT CHECK(unlinked_at IS NULL OR length(unlinked_at)=30),
    CHECK(unlinked_at IS NOT NULL OR unlinked_by_session_id IS NULL),
    FOREIGN KEY(initiative_id, project_id) REFERENCES initiatives(id, project_id) ON DELETE RESTRICT,
    FOREIGN KEY(issue_id, project_id) REFERENCES issues(id, project_id) ON DELETE RESTRICT
);
CREATE UNIQUE INDEX uidx_initiative_issues_live ON initiative_issues(issue_id) WHERE unlinked_at IS NULL;
CREATE INDEX idx_initiative_issues_initiative ON initiative_issues(initiative_id, linked_at, id) WHERE unlinked_at IS NULL;
CREATE TRIGGER initiative_issues_no_delete BEFORE DELETE ON initiative_issues
BEGIN SELECT RAISE(ABORT,'initiative Issue links cannot be deleted'); END;
CREATE TRIGGER initiative_issues_unlink_only BEFORE UPDATE ON initiative_issues
WHEN OLD.unlinked_at IS NOT NULL OR NEW.unlinked_at IS NULL
  OR NEW.id!=OLD.id OR NEW.project_id!=OLD.project_id
  OR NEW.initiative_id!=OLD.initiative_id OR NEW.issue_id!=OLD.issue_id
  OR NEW.linked_by_session_id IS NOT OLD.linked_by_session_id OR NEW.linked_at!=OLD.linked_at
BEGIN SELECT RAISE(ABORT,'an initiative Issue link is only ever unlinked once'); END;

CREATE TABLE operator_todos (
    id TEXT PRIMARY KEY NOT NULL CHECK(rsi_uuid_is_canonical(id)),
    scope TEXT NOT NULL CHECK(length(scope) BETWEEN 1 AND 80 AND instr(scope,char(0))=0),
    project_id TEXT CHECK(project_id IS NULL OR rsi_uuid_is_canonical(project_id)),
    todo_key TEXT NOT NULL CHECK(length(CAST(todo_key AS BLOB)) BETWEEN 1 AND 128 AND instr(todo_key,char(0))=0),
    title TEXT NOT NULL CHECK(length(CAST(title AS BLOB)) BETWEEN 1 AND 512 AND instr(title,char(0))=0),
    how TEXT NOT NULL CHECK(length(CAST(how AS BLOB)) BETWEEN 1 AND 2048 AND instr(how,char(0))=0),
    link TEXT CHECK(link IS NULL OR (length(CAST(link AS BLOB)) BETWEEN 1 AND 512 AND instr(link,char(0))=0)),
    priority INTEGER NOT NULL DEFAULT 3 CHECK(priority BETWEEN 1 AND 4),
    added_by TEXT NOT NULL CHECK(length(added_by) BETWEEN 1 AND 80),
    status TEXT NOT NULL CHECK(status IN ('open','done','dismissed')),
    evidence TEXT CHECK(evidence IS NULL OR (length(CAST(evidence AS BLOB)) BETWEEN 1 AND 2048 AND instr(evidence,char(0))=0)),
    evidence_observed INTEGER NOT NULL DEFAULT 0 CHECK(evidence_observed IN (0,1)),
    closed_by TEXT CHECK(closed_by IS NULL OR length(closed_by) BETWEEN 1 AND 80),
    created_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(created_at)),
    updated_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(updated_at)),
    closed_at TEXT CHECK(closed_at IS NULL OR rsi_rfc3339_nanos_is_canonical(closed_at)),
    commands_json TEXT CHECK(commands_json IS NULL OR (json_valid(commands_json) AND json_type(commands_json)='array')),
    UNIQUE(scope, todo_key),
    CHECK((status='open' AND closed_at IS NULL AND closed_by IS NULL)
        OR (status<>'open' AND closed_at IS NOT NULL AND closed_by IS NOT NULL)),
    CHECK(status='open' OR closed_by NOT LIKE 'session:%' OR evidence IS NOT NULL),
    CHECK(status<>'done' OR closed_by NOT LIKE 'session:%' OR evidence_observed=1)
);
CREATE INDEX operator_todos_open ON operator_todos(priority, created_at DESC) WHERE status='open';
CREATE INDEX operator_todos_closed ON operator_todos(closed_at) WHERE status<>'open';
CREATE INDEX operator_todos_open_seek ON operator_todos(priority, created_at DESC, id) WHERE status='open';
CREATE INDEX operator_todos_closed_seek ON operator_todos(closed_at DESC, id) WHERE status<>'open';
CREATE TRIGGER operator_todos_immutable BEFORE UPDATE ON operator_todos
WHEN NEW.id IS NOT OLD.id
    OR NEW.scope IS NOT OLD.scope
    OR NEW.todo_key IS NOT OLD.todo_key
    OR NEW.added_by IS NOT OLD.added_by
    OR NEW.created_at IS NOT OLD.created_at
BEGIN SELECT RAISE(ABORT,'operator todo identity is immutable'); END;
CREATE TRIGGER operator_todos_closed_terminal BEFORE UPDATE ON operator_todos
WHEN OLD.status<>'open'
BEGIN SELECT RAISE(ABORT,'operator todo is closed'); END;

CREATE TABLE operator_todo_receipts (
    principal TEXT NOT NULL CHECK(length(principal) BETWEEN 1 AND 80),
    idempotency_key TEXT NOT NULL CHECK(length(CAST(idempotency_key AS BLOB)) BETWEEN 1 AND 128 AND instr(idempotency_key,char(0))=0),
    request_fingerprint TEXT NOT NULL,
    todo_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(todo_id)) REFERENCES operator_todos(id) ON DELETE RESTRICT,
    created_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(created_at)),
    PRIMARY KEY(principal,idempotency_key)
);
"#;

// #9591: build `provider_turn_custody` DDL using `STORED_WORKER_SCOPE_PREFIX` so
// the stored CHECK matches V169 without hardcoding any legacy unit literal here.
fn provider_turn_custody_ddl() -> String {
    let scope_glob = format!(
        "{}*.scope",
        rsi_common::identity::STORED_WORKER_SCOPE_PREFIX
    );
    format!(
        "CREATE TABLE provider_turn_custody (
            invocation_id TEXT PRIMARY KEY NOT NULL CHECK(rsi_uuid_is_canonical(invocation_id)) REFERENCES model_invocations(id) ON DELETE RESTRICT,
            session_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(session_id)) REFERENCES sessions(id) ON DELETE RESTRICT,
            spool_dir TEXT NOT NULL UNIQUE CHECK(length(spool_dir)>0),
            pid INTEGER NOT NULL CHECK(typeof(pid)='integer' AND pid>0 AND pid<=2147483647),
            start_time INTEGER CHECK(start_time IS NULL OR (typeof(start_time)='integer' AND start_time>=0)),
            boot_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(boot_id)),
            stdout_offset INTEGER NOT NULL DEFAULT 0 CHECK(typeof(stdout_offset)='integer' AND stdout_offset>=0),
            state TEXT NOT NULL CHECK(state IN ('live','adopted','finished','abandoned')),
            created_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(created_at)),
            updated_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(updated_at)),
            worker_scope TEXT CHECK(worker_scope IS NULL OR (
                worker_scope GLOB '{scope_glob}'
                AND length(worker_scope)<=255
                AND worker_scope NOT GLOB '*[^a-zA-Z0-9_.-]*'))
        );
        CREATE UNIQUE INDEX provider_turn_custody_active_session
            ON provider_turn_custody(session_id) WHERE state IN ('live','adopted');
        CREATE TRIGGER provider_turn_custody_invocation_session
            BEFORE INSERT ON provider_turn_custody
            WHEN NOT EXISTS(SELECT 1 FROM model_invocations
                WHERE id=NEW.invocation_id AND session_id=NEW.session_id)
            BEGIN SELECT RAISE(ABORT,'turn custody invocation belongs to another session'); END;
        CREATE TRIGGER provider_turn_custody_identity_immutable
            BEFORE UPDATE ON provider_turn_custody
            WHEN NEW.invocation_id IS NOT OLD.invocation_id
                OR NEW.session_id IS NOT OLD.session_id
                OR NEW.spool_dir IS NOT OLD.spool_dir
                OR NEW.pid IS NOT OLD.pid
                OR NEW.start_time IS NOT OLD.start_time
                OR NEW.created_at IS NOT OLD.created_at
            BEGIN SELECT RAISE(ABORT,'turn custody identity is immutable'); END;
        CREATE TRIGGER provider_turn_custody_forward
            BEFORE UPDATE ON provider_turn_custody
            WHEN OLD.state IN ('finished','abandoned')
                OR NEW.stdout_offset<OLD.stdout_offset
                OR (OLD.state='adopted' AND NEW.state='live')
                OR (NEW.boot_id!=OLD.boot_id AND NEW.state!='adopted')
            BEGIN SELECT RAISE(ABORT,'turn custody transition is not forward'); END;
        CREATE TRIGGER provider_turn_custody_scope_immutable
            BEFORE UPDATE OF worker_scope ON provider_turn_custody
            WHEN NEW.worker_scope IS NOT OLD.worker_scope
            BEGIN SELECT RAISE(ABORT,'turn custody scope is immutable'); END;
        CREATE TRIGGER provider_turn_custody_no_delete
            BEFORE DELETE ON provider_turn_custody
            BEGIN SELECT RAISE(ABORT,'turn custody is append only'); END;
        CREATE TRIGGER provider_turn_custody_no_replace
            BEFORE INSERT ON provider_turn_custody
            WHEN EXISTS(SELECT 1 FROM provider_turn_custody
                WHERE invocation_id=NEW.invocation_id
                   OR rowid=NEW.rowid
                   OR spool_dir=NEW.spool_dir
                   OR (session_id=NEW.session_id
                       AND state IN ('live','adopted')
                       AND NEW.state IN ('live','adopted')))
            BEGIN SELECT RAISE(ABORT,'turn custody cannot be replaced'); END;
        CREATE TRIGGER provider_turn_custody_rowid_immutable
            BEFORE UPDATE ON provider_turn_custody
            WHEN NEW.rowid IS NOT OLD.rowid
            BEGIN SELECT RAISE(ABORT,'turn custody rowid is immutable'); END;"
    )
}

// #9591: read-only, connection-local `TEMP` shims installed ONLY when the
// corresponding retired table does not exist in `main.sqlite_master`. They are
// never written to `seed.db` (`sqlite_master` stays 100% free of retired
// legacy tables) and let shared `Store` / `rsid-store-dag` read queries
// (`GetIssueBoard`, `MoveIssue`, `DeleteProject`, `QueueOperatorMessage`,
// `GetEfficiencyMetrics`, `ContinueSession`, startup recovery) execute cleanly.
const RETIRED_TEMP_READ_SHIMS: &[(&str, &str)] = &[
    (
        "harness_manager_scopes",
        "CREATE TEMP VIEW IF NOT EXISTS harness_manager_scopes AS
         SELECT CAST(NULL AS TEXT) AS project_id,
                CAST(NULL AS TEXT) AS manager_session_id,
                CAST(NULL AS TEXT) AS epic_ids_json,
                CAST(NULL AS INTEGER) AS row_version,
                CAST(NULL AS TEXT) AS updated_at,
                CAST(NULL AS TEXT) AS scope_mode,
                CAST(NULL AS TEXT) AS group_ids_json
         WHERE 0;",
    ),
    (
        "harness_manager_rotation_edges",
        "CREATE TEMP VIEW IF NOT EXISTS harness_manager_rotation_edges AS
         SELECT CAST(NULL AS TEXT) AS predecessor_session_id,
                CAST(NULL AS TEXT) AS successor_session_id,
                CAST(NULL AS TEXT) AS retired_at
         WHERE 0;",
    ),
    (
        "harness_manager_v2_entities",
        "CREATE TEMP VIEW IF NOT EXISTS harness_manager_v2_entities AS
         SELECT CAST(NULL AS TEXT) AS project_id,
                CAST(NULL AS TEXT) AS manager_session_id,
                CAST(NULL AS INTEGER) AS scope_version,
                CAST(NULL AS TEXT) AS session_id,
                CAST(NULL AS TEXT) AS kind
         WHERE 0;",
    ),
    (
        "satellite_inbound_attempts",
        "CREATE TEMP VIEW IF NOT EXISTS satellite_inbound_attempts AS
         SELECT CAST(NULL AS TEXT) AS message_id,
                CAST(NULL AS TEXT) AS sender_session_id,
                CAST(NULL AS TEXT) AS hub_installation_id,
                CAST(NULL AS TEXT) AS target_session_id,
                CAST(NULL AS TEXT) AS state
         WHERE 0;",
    ),
    (
        "rolling_queue_entries",
        "CREATE TEMP VIEW IF NOT EXISTS rolling_queue_entries AS
         SELECT CAST(NULL AS TEXT) AS id,
                CAST(NULL AS TEXT) AS state,
                CAST(NULL AS INTEGER) AS sequence,
                CAST(NULL AS TEXT) AS project_id,
                CAST(NULL AS INTEGER) AS issue,
                CAST(NULL AS TEXT) AS source_session_id
         WHERE 0;",
    ),
    (
        "agent_jobs",
        "CREATE TEMP VIEW IF NOT EXISTS agent_jobs AS
         SELECT CAST(NULL AS TEXT) AS id,
                CAST(NULL AS TEXT) AS kind,
                CAST(NULL AS TEXT) AS state,
                CAST(NULL AS INTEGER) AS sequence,
                CAST(NULL AS TEXT) AS owner_session_id,
                CAST(NULL AS TEXT) AS params_json,
                CAST(NULL AS TEXT) AS result_json,
                CAST(NULL AS TEXT) AS created_at,
                CAST(NULL AS TEXT) AS finished_at
         WHERE 0;",
    ),
    (
        "agent_spawn_requests",
        "CREATE TEMP VIEW IF NOT EXISTS agent_spawn_requests AS
         SELECT CAST(NULL AS TEXT) AS child_session_id,
                CAST(NULL AS TEXT) AS state
         WHERE 0;",
    ),
    (
        "agent_successor_reservations",
        "CREATE TEMP VIEW IF NOT EXISTS agent_successor_reservations AS
         SELECT CAST(NULL AS TEXT) AS candidate_session_id,
                CAST(NULL AS TEXT) AS state
         WHERE 0;",
    ),
    (
        "manager_portfolio_appointments",
        "CREATE TEMP VIEW IF NOT EXISTS manager_portfolio_appointments AS
         SELECT CAST(NULL AS TEXT) AS grantor_node_id,
                CAST(NULL AS TEXT) AS session_id,
                CAST(NULL AS TEXT) AS state,
                CAST(NULL AS TEXT) AS updated_at
         WHERE 0;",
    ),
    (
        "manager_portfolio_coverage",
        "CREATE TEMP VIEW IF NOT EXISTS manager_portfolio_coverage AS
         SELECT CAST(NULL AS TEXT) AS project_id,
                CAST(NULL AS INTEGER) AS depth,
                CAST(NULL AS TEXT) AS node_id,
                CAST(NULL AS INTEGER) AS grant_version
         WHERE 0;",
    ),
    (
        "manager_portfolio_nodes",
        "CREATE TEMP VIEW IF NOT EXISTS manager_portfolio_nodes AS
         SELECT CAST(NULL AS TEXT) AS id,
                CAST(NULL AS TEXT) AS parent_node_id,
                CAST(NULL AS TEXT) AS tier_label,
                CAST(NULL AS TEXT) AS state,
                CAST(NULL AS INTEGER) AS authority_epoch,
                CAST(NULL AS TEXT) AS created_at,
                CAST(NULL AS TEXT) AS updated_at
         WHERE 0;",
    ),
    (
        "global_manager_grants",
        "CREATE TEMP VIEW IF NOT EXISTS global_manager_grants AS
         SELECT CAST(NULL AS TEXT) AS id,
                CAST(NULL AS INTEGER) AS grant_version,
                CAST(NULL AS TEXT) AS seat_session_id,
                CAST(NULL AS TEXT) AS state,
                CAST(NULL AS TEXT) AS project_ids_json,
                CAST(NULL AS TEXT) AS allowed_launches_json,
                CAST(NULL AS TEXT) AS project_policy_json,
                CAST(NULL AS INTEGER) AS operator_origin,
                CAST(NULL AS TEXT) AS idempotency_key,
                CAST(NULL AS TEXT) AS created_at,
                CAST(NULL AS TEXT) AS updated_at,
                CAST(NULL AS TEXT) AS node_id,
                CAST(NULL AS TEXT) AS parent_node_id,
                CAST(NULL AS TEXT) AS grantor,
                CAST(NULL AS TEXT) AS child_policy_json,
                CAST(NULL AS INTEGER) AS max_direct_reports
         WHERE 0;",
    ),
    (
        "manager_root_successions",
        "CREATE TEMP VIEW IF NOT EXISTS manager_root_successions AS
         SELECT CAST(NULL AS TEXT) AS model_invocation_id,
                CAST(NULL AS TEXT) AS candidate_session_id,
                CAST(NULL AS INTEGER) AS effect_claimed,
                CAST(NULL AS TEXT) AS state,
                CAST(NULL AS TEXT) AS predecessor_session_id
         WHERE 0;",
    ),
    (
        "manager_review_assignments",
        "CREATE TEMP VIEW IF NOT EXISTS manager_review_assignments AS
         SELECT CAST(NULL AS TEXT) AS epic_id,
                CAST(NULL AS TEXT) AS state,
                CAST(NULL AS TEXT) AS terminal_at,
                CAST(NULL AS TEXT) AS reviewer_session_id,
                CAST(NULL AS TEXT) AS author_session_id
         WHERE 0;",
    ),
    (
        "scheduled_jobs",
        "CREATE TEMP VIEW IF NOT EXISTS scheduled_jobs AS
         SELECT CAST(NULL AS TEXT) AS id,
                CAST(NULL AS INTEGER) AS enabled,
                CAST(NULL AS TEXT) AS wake_mode,
                CAST(NULL AS TEXT) AS wake_session_id,
                CAST(NULL AS TEXT) AS schedule_json,
                CAST(NULL AS TEXT) AS last_fired_at,
                CAST(NULL AS TEXT) AS next_fire_at,
                CAST(NULL AS TEXT) AS updated_at
         WHERE 0;",
    ),
    (
        "harness_manager_v2_policies",
        "CREATE TEMP VIEW IF NOT EXISTS harness_manager_v2_policies AS
         SELECT CAST(NULL AS TEXT) AS project_id,
                CAST(NULL AS TEXT) AS manager_session_id,
                CAST(NULL AS INTEGER) AS scope_version,
                CAST(NULL AS INTEGER) AS row_version,
                CAST(NULL AS TEXT) AS policy_json,
                CAST(NULL AS TEXT) AS updated_at
         WHERE 0;",
    ),
    (
        "daemon_restart_intents",
        "CREATE TEMP VIEW IF NOT EXISTS daemon_restart_intents AS
         SELECT CAST(NULL AS TEXT) AS session_id,
                CAST(NULL AS TEXT) AS invocation_id,
                CAST(NULL AS TEXT) AS state
         WHERE 0;",
    ),
    (
        "rotation_events",
        "CREATE TEMP VIEW IF NOT EXISTS rotation_events AS
         SELECT CAST(NULL AS INTEGER) AS id,
                CAST(NULL AS TEXT) AS session_id,
                CAST(NULL AS TEXT) AS rotation_id,
                CAST(NULL AS TEXT) AS phase,
                CAST(NULL AS TEXT) AS event_type,
                CAST(NULL AS TEXT) AS metadata,
                CAST(NULL AS TEXT) AS created_at
         WHERE 0;",
    ),
    (
        "source_worktree_settlement_items",
        "CREATE TEMP VIEW IF NOT EXISTS source_worktree_settlement_items AS
         SELECT CAST(NULL AS TEXT) AS run_id,
                CAST(NULL AS INTEGER) AS sequence,
                CAST(NULL AS TEXT) AS session_id,
                CAST(NULL AS TEXT) AS custody_id,
                CAST(NULL AS INTEGER) AS custody_generation,
                CAST(NULL AS TEXT) AS sandbox_root,
                CAST(NULL AS TEXT) AS source_ref,
                CAST(NULL AS TEXT) AS source_oid,
                CAST(NULL AS TEXT) AS phase
         WHERE 0;",
    ),
    (
        "cold_archive_sessions",
        "CREATE TEMP VIEW IF NOT EXISTS cold_archive_sessions AS
         SELECT CAST(NULL AS TEXT) AS session_id,
                CAST(NULL AS TEXT) AS state,
                CAST(NULL AS INTEGER) AS generation,
                CAST(NULL AS INTEGER) AS file_id,
                CAST(NULL AS INTEGER) AS events_chunk_id,
                CAST(NULL AS INTEGER) AS provenance_chunk_id,
                CAST(NULL AS INTEGER) AS pre_event_count,
                CAST(NULL AS INTEGER) AS pre_provenance_count,
                CAST(NULL AS INTEGER) AS archived_event_count,
                CAST(NULL AS INTEGER) AS archived_provenance_count,
                CAST(NULL AS INTEGER) AS archived_content_len,
                CAST(NULL AS INTEGER) AS archived_min_sequence,
                CAST(NULL AS INTEGER) AS archived_max_sequence,
                CAST(NULL AS TEXT) AS events_sha256,
                CAST(NULL AS TEXT) AS provenance_sha256,
                CAST(NULL AS INTEGER) AS raw_bytes,
                CAST(NULL AS INTEGER) AS compressed_bytes,
                CAST(NULL AS TEXT) AS staged_at,
                CAST(NULL AS TEXT) AS archived_at,
                CAST(NULL AS TEXT) AS restored_at,
                CAST(NULL AS TEXT) AS updated_at,
                CAST(NULL AS TEXT) AS last_error_code,
                CAST(NULL AS TEXT) AS verified_at
         WHERE 0;",
    ),
    (
        "cold_archive_files",
        "CREATE TEMP VIEW IF NOT EXISTS cold_archive_files AS
         SELECT CAST(NULL AS INTEGER) AS file_id,
                CAST(NULL AS TEXT) AS path,
                CAST(NULL AS TEXT) AS month,
                CAST(NULL AS INTEGER) AS format_version,
                CAST(NULL AS TEXT) AS created_at,
                CAST(NULL AS TEXT) AS updated_at
         WHERE 0;",
    ),
    (
        "cold_archive_runs",
        "CREATE TEMP VIEW IF NOT EXISTS cold_archive_runs AS
         SELECT CAST(NULL AS TEXT) AS run_id,
                CAST(NULL AS TEXT) AS trigger,
                CAST(NULL AS TEXT) AS mode,
                CAST(NULL AS TEXT) AS started_at,
                CAST(NULL AS TEXT) AS outcome,
                CAST(NULL AS TEXT) AS error_code,
                CAST(NULL AS INTEGER) AS live_bytes_before
         WHERE 0;",
    ),
    (
        "agent_message_delivery_attempts",
        "CREATE TEMP VIEW IF NOT EXISTS agent_message_delivery_attempts AS
         SELECT CAST(NULL AS TEXT) AS message_id,
                CAST(NULL AS INTEGER) AS attempt_number,
                CAST(NULL AS TEXT) AS claim_token,
                CAST(NULL AS TEXT) AS delivery_session_id,
                CAST(NULL AS TEXT) AS delivery_boot_id,
                CAST(NULL AS INTEGER) AS delivery_session_generation,
                CAST(NULL AS TEXT) AS delivery_model_invocation_id,
                CAST(NULL AS TEXT) AS attempt_state,
                CAST(NULL AS TEXT) AS effect_possible_at
         WHERE 0;",
    ),
    (
        "agent_messages",
        "CREATE TEMP VIEW IF NOT EXISTS agent_messages AS
         SELECT CAST(NULL AS TEXT) AS id,
                CAST(NULL AS TEXT) AS state,
                CAST(NULL AS INTEGER) AS current_attempt_number,
                CAST(NULL AS TEXT) AS created_at
         WHERE 0;",
    ),
    (
        "session_wake_origins",
        "CREATE TEMP VIEW IF NOT EXISTS session_wake_origins AS
         SELECT CAST(NULL AS TEXT) AS session_id,
                CAST(NULL AS TEXT) AS origin_session_id
         WHERE 0;",
    ),
    (
        "remote_answer_deliveries",
        "CREATE TEMP VIEW IF NOT EXISTS remote_answer_deliveries AS
         SELECT CAST(NULL AS TEXT) AS session_id
         WHERE 0;",
    ),
    // #9591: empty read-only TEMP tables (with BEFORE INSERT abort triggers)
    // satisfy shared Store statements that may run `.rowid`, 0-row `UPDATE`, or
    // 0-row `DELETE` without persisting any retired table in `main.sqlite_master`.
    (
        "master_no_idle_capacity_incidents",
        "CREATE TEMP TABLE IF NOT EXISTS master_no_idle_capacity_incidents (
            incident_id TEXT,
            program_guard_job_id TEXT,
            controller_session_id TEXT,
            capacity_class TEXT,
            outage_epoch INTEGER,
            state TEXT,
            backoff_bucket INTEGER,
            wake_job_id TEXT,
            issue_id TEXT,
            project_id TEXT,
            provider TEXT,
            model TEXT,
            working_dir TEXT,
            last_capacity_model_invocation_id TEXT,
            last_terminal_sequence INTEGER,
            next_due_slot TEXT,
            opened_at TEXT,
            updated_at TEXT,
            closed_at TEXT,
            close_reason TEXT
         );
         CREATE TEMP TRIGGER IF NOT EXISTS seed_shim_ro_master_no_idle_capacity_incidents
            BEFORE INSERT ON temp.master_no_idle_capacity_incidents
            BEGIN SELECT RAISE(ABORT, 'retired master_no_idle_capacity_incidents is read-only in seed schema'); END;",
    ),
    (
        "master_no_idle_capacity_attempts",
        "CREATE TEMP TABLE IF NOT EXISTS master_no_idle_capacity_attempts (
            incident_id TEXT,
            model_invocation_id TEXT,
            state TEXT,
            resume_target_session_id TEXT,
            delivery_wake_job_id TEXT,
            delivery_due_slot TEXT,
            delivery_admitted_at TEXT,
            delivery_launch_confirmed_at TEXT,
            terminal_sequence INTEGER,
            terminal_recorded_at TEXT,
            created_at TEXT,
            updated_at TEXT
         );
         CREATE TEMP TRIGGER IF NOT EXISTS seed_shim_ro_master_no_idle_capacity_attempts
            BEFORE INSERT ON temp.master_no_idle_capacity_attempts
            BEGIN SELECT RAISE(ABORT, 'retired master_no_idle_capacity_attempts is read-only in seed schema'); END;",
    ),
    (
        "sandbox_reclaim_items",
        "CREATE TEMP TABLE IF NOT EXISTS sandbox_reclaim_items (
            run_id TEXT,
            custody_id TEXT,
            generation INTEGER,
            class TEXT,
            reason_code TEXT
         );
         CREATE TEMP TRIGGER IF NOT EXISTS seed_shim_ro_sandbox_reclaim_items
            BEFORE INSERT ON temp.sandbox_reclaim_items
            BEGIN SELECT RAISE(ABORT, 'retired sandbox_reclaim_items is read-only in seed schema'); END;",
    ),
    (
        "approvals",
        "CREATE TEMP TABLE IF NOT EXISTS approvals (
            session_id TEXT
         );
         CREATE TEMP TRIGGER IF NOT EXISTS seed_shim_ro_approvals
            BEFORE INSERT ON temp.approvals
            BEGIN SELECT RAISE(ABORT, 'retired approvals is read-only in seed schema'); END;",
    ),
    (
        "offloaded_content",
        "CREATE TEMP TABLE IF NOT EXISTS offloaded_content (
            session_id TEXT
         );
         CREATE TEMP TRIGGER IF NOT EXISTS seed_shim_ro_offloaded_content
            BEFORE INSERT ON temp.offloaded_content
            BEGIN SELECT RAISE(ABORT, 'retired offloaded_content is read-only in seed schema'); END;",
    ),
    // #9591: `issue_board.rs` uses `INDEXED BY` and `.rowid` on these three
    // retired tables; SQLite requires real TEMP tables + TEMP indexes rather
    // than views. Guard triggers keep them strictly read-only and empty.
    (
        "topology_executions",
        "CREATE TEMP TABLE IF NOT EXISTS topology_executions (
            id TEXT,
            project_id TEXT,
            status TEXT,
            input_json TEXT,
            created_at TEXT
         );
         CREATE INDEX IF NOT EXISTS temp.idx_topology_executions_active
            ON topology_executions(status, created_at)
            WHERE status IN ('accepted','running','cancelling');
         CREATE TEMP TRIGGER IF NOT EXISTS seed_shim_ro_topology_executions
            BEFORE INSERT ON temp.topology_executions
            BEGIN SELECT RAISE(ABORT, 'retired topology_executions is read-only in seed schema'); END;",
    ),
    (
        "topology_node_attempts",
        "CREATE TEMP TABLE IF NOT EXISTS topology_node_attempts (
            execution_id TEXT,
            node_id TEXT,
            status TEXT,
            session_id TEXT
         );
         CREATE TEMP TRIGGER IF NOT EXISTS seed_shim_ro_topology_node_attempts
            BEFORE INSERT ON temp.topology_node_attempts
            BEGIN SELECT RAISE(ABORT, 'retired topology_node_attempts is read-only in seed schema'); END;",
    ),
    (
        "harness_manager_v2_operations",
        "CREATE TEMP TABLE IF NOT EXISTS harness_manager_v2_operations (
            kind TEXT,
            project_id TEXT,
            payload_json TEXT,
            state TEXT,
            target_session_id TEXT
         );
         CREATE INDEX IF NOT EXISTS temp.issue_board_operation_binding
            ON harness_manager_v2_operations(json_extract(payload_json,'$.issue_binding.issue_id'))
            WHERE kind='lifecycle_action'
              AND json_extract(payload_json,'$.issue_binding.issue_id') IS NOT NULL;
         CREATE TEMP TRIGGER IF NOT EXISTS seed_shim_ro_harness_manager_v2_operations
            BEFORE INSERT ON temp.harness_manager_v2_operations
            BEGIN SELECT RAISE(ABORT, 'retired harness_manager_v2_operations is read-only in seed schema'); END;",
    ),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SeedOpenPlan {
    InitFresh,
    UpgradeLegacyLatest,
    EnsureAdditiveObjects,
    Ready,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LaunchProvenancePinColumns {
    Absent,
    Present,
}

// #9668: Inspect `seed_session_launch_provenance` pin columns via `PRAGMA main.table_info`
// so existing 4-column databases upgrade additively without rewriting rows, read-only
// connections still read 4-column databases cleanly, and partial 1-column or incompatible
// column metadata fails closed before any write or read.
pub(crate) fn inspect_launch_provenance_pin_columns(
    conn: &Connection,
) -> Result<LaunchProvenancePinColumns> {
    let mut stmt = conn.prepare("PRAGMA main.table_info(seed_session_launch_provenance)")?;
    let mut has_model = false;
    let mut has_effort = false;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name != LAUNCH_PROVENANCE_MODEL_PIN_COLUMN && name != LAUNCH_PROVENANCE_EFFORT_PIN_COLUMN
        {
            continue;
        }
        let col_type: String = row.get(2)?;
        let notnull: i64 = row.get(3)?;
        let dflt_value: Option<String> = row.get(4)?;
        let pk: i64 = row.get(5)?;
        let valid_type = col_type.trim().eq_ignore_ascii_case("INTEGER");
        let valid_default = dflt_value
            .as_deref()
            .is_none_or(|v| v.trim().eq_ignore_ascii_case("NULL"));
        if !valid_type || notnull != 0 || pk != 0 || !valid_default {
            return Err(DaemonError::Store(format!(
                "seed_session_launch_provenance.{name} has incompatible schema metadata (type={col_type:?}, notnull={notnull}, dflt={dflt_value:?}, pk={pk}); refusing to open without modifying database"
            )));
        }
        if name == LAUNCH_PROVENANCE_MODEL_PIN_COLUMN {
            has_model = true;
        } else {
            has_effort = true;
        }
    }
    match (has_model, has_effort) {
        (false, false) => Ok(LaunchProvenancePinColumns::Absent),
        (true, true) => Ok(LaunchProvenancePinColumns::Present),
        _ => Err(DaemonError::Store(format!(
            "seed_session_launch_provenance has partial pin-column schema ({LAUNCH_PROVENANCE_MODEL_PIN_COLUMN}={has_model}, {LAUNCH_PROVENANCE_EFFORT_PIN_COLUMN}={has_effort}); refusing to open without modifying database"
        ))),
    }
}

fn has_all_additive_seed_d2_objects(conn: &Connection) -> Result<bool> {
    let mut stmt = conn.prepare(
        "SELECT type, name FROM main.sqlite_master
         WHERE type IN ('table', 'index', 'trigger') AND name NOT GLOB 'sqlite_*'",
    )?;
    let objects: HashSet<(String, String)> = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    Ok(SEED_ADDITIVE_D2_OBJECTS
        .iter()
        .all(|&(kind, name)| objects.contains(&(kind.to_string(), name.to_string()))))
}

fn main_user_tables(conn: &Connection) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare(
        "SELECT name FROM main.sqlite_master WHERE type = 'table' AND name NOT GLOB 'sqlite_*'",
    )?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    Ok(rows)
}

fn main_user_object_count(conn: &Connection) -> Result<i64> {
    let count: i64 = conn.query_row(
        "SELECT count(*) FROM main.sqlite_master
         WHERE type IN ('table', 'view', 'index', 'trigger')
           AND name NOT GLOB 'sqlite_*'",
        [],
        |row| row.get(0),
    )?;
    Ok(count)
}

fn verify_required_seed_tables(tables: &HashSet<String>) -> Result<()> {
    let missing: Vec<&str> = REQUIRED_SEED_TABLES
        .iter()
        .copied()
        .filter(|table| !tables.contains(*table))
        .collect();
    if !missing.is_empty() {
        return Err(DaemonError::Store(format!(
            "seed database is missing required baseline table(s): {}; refusing to open without modifying database",
            missing.join(", ")
        )));
    }
    Ok(())
}

// #9591: strict ASCII base-10 positive integer parser for
// `seed_schema_baseline_version`. Any version > SEED_SCHEMA_BASELINE_VERSION
// fails closed as `SchemaTooNew`; malformed/non-numeric/zero values fail closed
// with a clear Store error before any database write.
pub(crate) fn parse_baseline_version(raw: &str) -> Result<i32> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(DaemonError::Store(format!(
            "malformed {SEED_SCHEMA_BASELINE_VERSION_KEY} value {raw:?}; refusing to open without modifying database"
        )));
    }
    let parsed = match raw.parse::<i32>() {
        Ok(version) => version,
        Err(_) => {
            return Err(DaemonError::SchemaTooNew {
                database_version: i32::MAX,
                supported_version: SEED_SCHEMA_BASELINE_VERSION,
            });
        }
    };
    if parsed <= 0 {
        return Err(DaemonError::Store(format!(
            "invalid {SEED_SCHEMA_BASELINE_VERSION_KEY} value {raw:?}; refusing to open without modifying database"
        )));
    }
    if parsed > SEED_SCHEMA_BASELINE_VERSION {
        return Err(DaemonError::SchemaTooNew {
            database_version: parsed,
            supported_version: SEED_SCHEMA_BASELINE_VERSION,
        });
    }
    Ok(parsed)
}

// #9591: read-only classification & fail-closed version fence executed BEFORE
// any PRAGMA write (`auto_vacuum`, `journal_mode`) or DDL/DML statement.
fn classify_seed_database(conn: &Connection) -> Result<SeedOpenPlan> {
    let user_version: i32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    let tables = main_user_tables(conn)?;
    let user_objects = main_user_object_count(conn)?;
    let has_daemon_settings = tables.contains("daemon_settings");
    let has_sessions = tables.contains("sessions");

    let baseline_raw: Option<String> = if has_daemon_settings {
        conn.query_row(
            "SELECT value FROM daemon_settings WHERE key = ?1",
            params![SEED_SCHEMA_BASELINE_VERSION_KEY],
            |row| row.get(0),
        )
        .optional()?
    } else {
        None
    };

    if let Some(raw) = baseline_raw {
        let baseline = parse_baseline_version(&raw)?;
        if user_version > LATEST_SCHEMA_VERSION {
            return Err(DaemonError::SchemaTooNew {
                database_version: user_version,
                supported_version: LATEST_SCHEMA_VERSION,
            });
        }
        if user_version != baseline && user_version != LATEST_SCHEMA_VERSION {
            if user_version > SEED_SCHEMA_BASELINE_VERSION {
                return Err(DaemonError::SchemaTooNew {
                    database_version: user_version,
                    supported_version: SEED_SCHEMA_BASELINE_VERSION,
                });
            }
            return Err(DaemonError::Store(format!(
                "seed database carries {SEED_SCHEMA_BASELINE_VERSION_KEY}={baseline} with unexpected user_version={user_version}; refusing to open without modifying database"
            )));
        }
        verify_required_seed_tables(&tables)?;
        let pin_columns = if tables.contains("seed_session_launch_provenance") {
            Some(inspect_launch_provenance_pin_columns(conn)?)
        } else {
            None
        };
        if has_all_additive_seed_d2_objects(conn)?
            && pin_columns == Some(LaunchProvenancePinColumns::Present)
        {
            return Ok(SeedOpenPlan::Ready);
        }
        return Ok(SeedOpenPlan::EnsureAdditiveObjects);
    }

    if user_version > LATEST_SCHEMA_VERSION {
        return Err(DaemonError::SchemaTooNew {
            database_version: user_version,
            supported_version: LATEST_SCHEMA_VERSION,
        });
    }
    if user_version == 0
        && user_objects == 0
        && tables.is_empty()
        && !has_sessions
        && !has_daemon_settings
    {
        return Ok(SeedOpenPlan::InitFresh);
    }
    if user_version == LATEST_SCHEMA_VERSION && has_sessions && has_daemon_settings {
        verify_required_seed_tables(&tables)?;
        if tables.contains("seed_session_launch_provenance") {
            let _ = inspect_launch_provenance_pin_columns(conn)?;
        }
        return Ok(SeedOpenPlan::UpgradeLegacyLatest);
    }
    Err(DaemonError::Store(format!(
        "unsupported database state for Store::open_seed (user_version={user_version}, tables={}, objects={user_objects}); refusing to run legacy migrations or modify database",
        tables.len()
    )))
}

// #9591: detect a native Seed-owned baseline database (or any database stamped
// with a newer `seed_schema_baseline_version`) so `Store::open` delegates to
// `open_seed_with_cache_kib` instead of replaying legacy migrations or ignoring
// a future Seed baseline stamp. Arbitrary pre-v238 legacy migration versions
// without a newer baseline stamp are never diverted.
pub(crate) fn is_native_seed_baseline_db(conn: &Connection) -> Result<bool> {
    let has_daemon_settings: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type = 'table' AND name = 'daemon_settings')",
        [],
        |row| row.get(0),
    )?;
    if !has_daemon_settings {
        return Ok(false);
    }
    let baseline_raw: Option<String> = conn
        .query_row(
            "SELECT value FROM daemon_settings WHERE key = ?1",
            params![SEED_SCHEMA_BASELINE_VERSION_KEY],
            |row| row.get(0),
        )
        .optional()?;
    let Some(raw) = baseline_raw else {
        return Ok(false);
    };
    if matches!(
        parse_baseline_version(&raw),
        Err(DaemonError::SchemaTooNew { .. })
    ) {
        return Ok(true);
    }
    let user_version: i32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    Ok(user_version > 0 && user_version <= SEED_SCHEMA_BASELINE_VERSION)
}

// #9591: validate an existing database opened via `Store::open_existing_recovery`
// (used by `turns.rs` poisoned-writer replacement and `open_read_only_observer`).
// Returns `Ok(true)` for a valid Seed baseline (native or upgraded L10-L12) so
// the caller installs retired TEMP read shims, or `Ok(false)` for an ordinary
// legacy database.
pub(crate) fn validate_existing_recovery(conn: &Connection, writable: bool) -> Result<bool> {
    let user_version: i32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    let tables = main_user_tables(conn)?;
    let baseline_raw: Option<String> = if tables.contains("daemon_settings") {
        conn.query_row(
            "SELECT value FROM daemon_settings WHERE key = ?1",
            params![SEED_SCHEMA_BASELINE_VERSION_KEY],
            |row| row.get(0),
        )
        .optional()?
    } else {
        None
    };

    if let Some(raw) = baseline_raw {
        let baseline = parse_baseline_version(&raw)?;
        if user_version > LATEST_SCHEMA_VERSION {
            return Err(DaemonError::SchemaTooNew {
                database_version: user_version,
                supported_version: LATEST_SCHEMA_VERSION,
            });
        }
        if user_version != baseline && user_version != LATEST_SCHEMA_VERSION {
            if user_version > SEED_SCHEMA_BASELINE_VERSION {
                return Err(DaemonError::SchemaTooNew {
                    database_version: user_version,
                    supported_version: SEED_SCHEMA_BASELINE_VERSION,
                });
            }
            return Err(DaemonError::Store(format!(
                "seed database carries {SEED_SCHEMA_BASELINE_VERSION_KEY}={baseline} with unexpected user_version={user_version}; refusing to open without modifying database"
            )));
        }
        verify_required_seed_tables(&tables)?;
        return Ok(true);
    }

    if writable && user_version != LATEST_SCHEMA_VERSION {
        return Err(DaemonError::Store(
            "offline recovery requires the current schema; no migration was run".into(),
        ));
    }
    Ok(false)
}

pub(crate) fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

// #9604: validate Unix paths as raw NUL-free bytes (`CString`) so read-only preflight never relies on lossy UTF-8 conversion.
#[cfg(unix)]
pub(crate) fn validate_unix_c_path(path: &Path) -> Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| DaemonError::Store("database path contains an interior NUL byte".into()))?;
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn validate_unix_c_path(_path: &Path) -> Result<()> {
    Ok(())
}

// #9604: build a SQLite `file:...?immutable=1` URI for valid UTF-8 paths without `-wal`/`-shm`; returns `None` for non-UTF-8 Unix paths.
pub(crate) fn sqlite_immutable_file_uri(path: &Path) -> Option<String> {
    let raw = path.to_str()?;
    let (prefix, rest) = if raw.starts_with('/') {
        ("file:/", raw.trim_start_matches('/'))
    } else {
        ("file:", raw)
    };
    let mut uri = String::with_capacity(prefix.len() + rest.len() + 16);
    uri.push_str(prefix);
    for ch in rest.chars() {
        match ch {
            '%' => uri.push_str("%25"),
            '?' => uri.push_str("%3F"),
            '#' => uri.push_str("%23"),
            other => uri.push(other),
        }
    }
    uri.push_str("?immutable=1");
    Some(uri)
}

// #9604: open `path` via raw `OsStr`/`CString` read-only flags with `NO_CKPT_ON_CLOSE=true` and `PRAGMA query_only=ON;`.
pub(crate) fn open_raw_read_only_connection(path: &Path) -> Result<Connection> {
    validate_unix_c_path(path)?;
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    conn.execute_batch("PRAGMA query_only=ON; PRAGMA busy_timeout=10000;")?;
    Store::register_sql_functions(&conn)?;
    Ok(conn)
}

// #9604: query-only WAL-recovery connection used strictly on private staged scratch copies with `NO_CKPT_ON_CLOSE=true` and `PRAGMA query_only=ON;`.
pub(crate) fn open_wal_recovery_read_only_connection(path: &Path) -> Result<Connection> {
    validate_unix_c_path(path)?;
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    conn.execute_batch("PRAGMA query_only=ON; PRAGMA busy_timeout=10000;")?;
    Store::register_sql_functions(&conn)?;
    Ok(conn)
}

pub(crate) const FORK_COPY_OK: u8 = 0;
pub(crate) const FORK_COPY_DB_OPEN_ERR: u8 = 1;
pub(crate) const FORK_COPY_DB_NOT_REGULAR: u8 = 2;
pub(crate) const FORK_COPY_WAL_OPEN_ERR: u8 = 3;
pub(crate) const FORK_COPY_WAL_NOT_REGULAR: u8 = 4;
pub(crate) const FORK_COPY_IO_ERR: u8 = 5;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
pub(crate) struct ForkFileStat {
    pub present: u8,
    pub stable: u8,
    pub _pad: [u8; 6],
    pub dev: u64,
    pub ino: u64,
    pub len: u64,
    pub mtime_secs: i64,
    pub mtime_nanos: i64,
    pub copied: u64,
}

#[derive(Debug, Clone, Copy, Default)]
#[repr(C)]
pub(crate) struct ForkCopyReport {
    pub err_kind: u8,
    pub _pad: [u8; 3],
    pub errno: i32,
    pub db: ForkFileStat,
    pub wal: ForkFileStat,
}

#[cfg(unix)]
unsafe fn child_write_all_fd(fd: nix::libc::c_int, bytes: &[u8]) -> std::result::Result<(), i32> {
    let mut written = 0usize;
    while written < bytes.len() {
        // SAFETY: `bytes` points to valid initialized stack memory for `bytes.len() - written` bytes and `fd` is open.
        let w = unsafe {
            nix::libc::write(
                fd,
                bytes.as_ptr().add(written).cast(),
                bytes.len() - written,
            )
        };
        if w < 0 {
            let err = nix::errno::Errno::last_raw();
            if err == nix::libc::EINTR {
                continue;
            }
            return Err(err);
        }
        written += w as usize;
    }
    Ok(())
}

#[cfg(unix)]
unsafe fn child_copy_regular_file(
    path_ptr: *const nix::libc::c_char,
    dst_fd: nix::libc::c_int,
    open_flags: nix::libc::c_int,
    optional: bool,
    open_err_kind: u8,
    not_reg_err_kind: u8,
    buf: &mut [u8],
) -> std::result::Result<ForkFileStat, (u8, i32)> {
    // SAFETY: `path_ptr` is a valid NUL-terminated `CString` allocated before `fork()`.
    let fd = unsafe { nix::libc::open(path_ptr, open_flags) };
    if fd < 0 {
        let err = nix::errno::Errno::last_raw();
        if optional && err == nix::libc::ENOENT {
            return Ok(ForkFileStat {
                present: 0,
                stable: 1,
                ..Default::default()
            });
        }
        return Err((open_err_kind, err));
    }
    // SAFETY: `libc::stat` is a plain C struct safely zero-initialized before `fstat`.
    let mut st_before: nix::libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is a valid open descriptor and `st_before` is writable.
    if unsafe { nix::libc::fstat(fd, &mut st_before) } != 0 {
        let err = nix::errno::Errno::last_raw();
        // SAFETY: `fd` is owned by this child and closed once.
        unsafe {
            nix::libc::close(fd);
        }
        return Err((FORK_COPY_IO_ERR, err));
    }
    if (st_before.st_mode & nix::libc::S_IFMT) != nix::libc::S_IFREG {
        // SAFETY: `fd` is owned by this child and closed once.
        unsafe {
            nix::libc::close(fd);
        }
        return Err((not_reg_err_kind, 0));
    }

    let mut copied: u64 = 0;
    loop {
        // SAFETY: `fd` is open and `buf` is writable for `buf.len()` bytes.
        let n = unsafe { nix::libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            let err = nix::errno::Errno::last_raw();
            if err == nix::libc::EINTR {
                continue;
            }
            // SAFETY: `fd` is owned by this child and closed once.
            unsafe {
                nix::libc::close(fd);
            }
            return Err((FORK_COPY_IO_ERR, err));
        }
        if n == 0 {
            break;
        }
        let n_usize = n as usize;
        // SAFETY: `dst_fd` is open and `&buf[..n_usize]` is initialized.
        if let Err(err) = unsafe { child_write_all_fd(dst_fd, &buf[..n_usize]) } {
            // SAFETY: `fd` is owned by this child and closed once.
            unsafe {
                nix::libc::close(fd);
            }
            return Err((FORK_COPY_IO_ERR, err));
        }
        copied = copied.saturating_add(n as u64);
    }

    // SAFETY: `libc::stat` is a plain C struct safely zero-initialized before `fstat`.
    let mut st_after: nix::libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is open and `st_after` is writable.
    if unsafe { nix::libc::fstat(fd, &mut st_after) } != 0 {
        let err = nix::errno::Errno::last_raw();
        // SAFETY: `fd` is owned by this child and closed once.
        unsafe {
            nix::libc::close(fd);
        }
        return Err((FORK_COPY_IO_ERR, err));
    }
    // SAFETY: `fd` is owned by this child and closed once.
    unsafe {
        nix::libc::close(fd);
    }

    let expected_len = if st_before.st_size >= 0 {
        st_before.st_size as u64
    } else {
        0
    };
    let stable = u8::from(
        st_after.st_dev == st_before.st_dev
            && st_after.st_ino == st_before.st_ino
            && st_after.st_size == st_before.st_size
            && st_after.st_mtime == st_before.st_mtime
            && st_after.st_mtime_nsec == st_before.st_mtime_nsec
            && st_before.st_size >= 0
            && copied == expected_len,
    );
    Ok(ForkFileStat {
        present: 1,
        stable,
        _pad: [0; 6],
        dev: st_before.st_dev as u64,
        ino: st_before.st_ino as u64,
        len: expected_len,
        mtime_secs: st_before.st_mtime,
        mtime_nanos: st_before.st_mtime_nsec,
        copied,
    })
}

// #9604: isolate `open`/`read`/`close` of `src_db` and `src_wal` inside a short-lived forked child using strictly async-signal-safe raw `libc` calls so same-process POSIX `fcntl` advisory locks held by SQLite in the parent are never released.
#[cfg(unix)]
pub(crate) fn forked_copy_db_and_wal(
    src_db: &Path,
    src_wal: &Path,
    dst_db: &std::fs::File,
    dst_wal: &std::fs::File,
    nofollow: bool,
) -> Result<ForkCopyReport> {
    use std::ffi::CString;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;

    let src_db_c = CString::new(src_db.as_os_str().as_bytes())
        .map_err(|_| DaemonError::Store("database path contains an interior NUL byte".into()))?;
    let src_wal_c = CString::new(src_wal.as_os_str().as_bytes())
        .map_err(|_| DaemonError::Store("WAL path contains an interior NUL byte".into()))?;
    let dst_db_fd = dst_db.as_raw_fd();
    let dst_wal_fd = dst_wal.as_raw_fd();

    let mut pipe_fds = [-1_i32; 2];
    // SAFETY: `pipe_fds` is a valid 2-element `c_int` array.
    if unsafe { nix::libc::pipe(pipe_fds.as_mut_ptr()) } != 0 {
        return Err(DaemonError::Store(format!(
            "cannot create status pipe for lock-preserving copy: {}",
            std::io::Error::last_os_error()
        )));
    }
    let read_fd = pipe_fds[0];
    let write_fd = pipe_fds[1];
    // SAFETY: setting `FD_CLOEXEC` on freshly created pipe descriptors has no side effects on other descriptors.
    unsafe {
        let _ = nix::libc::fcntl(read_fd, nix::libc::F_SETFD, nix::libc::FD_CLOEXEC);
        let _ = nix::libc::fcntl(write_fd, nix::libc::F_SETFD, nix::libc::FD_CLOEXEC);
    }

    let open_flags = nix::libc::O_RDONLY
        | nix::libc::O_CLOEXEC
        | nix::libc::O_NONBLOCK
        | if nofollow { nix::libc::O_NOFOLLOW } else { 0 };

    // SAFETY: after `fork()`, the child executes only async-signal-safe `libc` syscalls on stack data and pre-allocated pointers, then terminates via `libc::_exit(0)` without running any Rust destructors or allocator calls.
    let pid = unsafe { nix::libc::fork() };
    if pid < 0 {
        let err = std::io::Error::last_os_error();
        // SAFETY: closing pipe descriptors owned by parent on fork failure.
        unsafe {
            nix::libc::close(read_fd);
            nix::libc::close(write_fd);
        }
        return Err(DaemonError::Store(format!(
            "fork failed for lock-preserving database copy: {err}"
        )));
    }
    if pid == 0 {
        // SAFETY: child closes unused read end, copies strictly via raw `libc` syscalls into pre-opened staging fds, reports fixed-size POD struct on `write_fd`, and exits via `_exit(0)`.
        unsafe {
            nix::libc::close(read_fd);
            let mut buf = [0_u8; 32 * 1024];
            let mut report = ForkCopyReport::default();
            match child_copy_regular_file(
                src_db_c.as_ptr(),
                dst_db_fd,
                open_flags,
                false,
                FORK_COPY_DB_OPEN_ERR,
                FORK_COPY_DB_NOT_REGULAR,
                &mut buf,
            ) {
                Ok(db_stat) => {
                    report.db = db_stat;
                    match child_copy_regular_file(
                        src_wal_c.as_ptr(),
                        dst_wal_fd,
                        open_flags,
                        true,
                        FORK_COPY_WAL_OPEN_ERR,
                        FORK_COPY_WAL_NOT_REGULAR,
                        &mut buf,
                    ) {
                        Ok(mut wal_stat) => {
                            if wal_stat.present == 0 {
                                let mut st_check: nix::libc::stat = std::mem::zeroed();
                                if nix::libc::lstat(src_wal_c.as_ptr(), &mut st_check) == 0 {
                                    wal_stat.stable = 0;
                                }
                            }
                            report.wal = wal_stat;
                        }
                        Err((kind, errno)) => {
                            report.err_kind = kind;
                            report.errno = errno;
                        }
                    }
                }
                Err((kind, errno)) => {
                    report.err_kind = kind;
                    report.errno = errno;
                }
            }
            let report_bytes = std::slice::from_raw_parts(
                (&raw const report).cast::<u8>(),
                std::mem::size_of::<ForkCopyReport>(),
            );
            let _ = child_write_all_fd(write_fd, report_bytes);
            nix::libc::close(write_fd);
            nix::libc::_exit(0);
        }
    }

    // SAFETY: parent closes unused write end of status pipe.
    unsafe {
        nix::libc::close(write_fd);
    }
    let mut raw = [0_u8; std::mem::size_of::<ForkCopyReport>()];
    let mut read_total = 0usize;
    let mut read_err: Option<std::io::Error> = None;
    while read_total < raw.len() {
        // SAFETY: `read_fd` is open and `raw` is writable for `raw.len() - read_total` bytes.
        let n = unsafe {
            nix::libc::read(
                read_fd,
                raw.as_mut_ptr().add(read_total).cast(),
                raw.len() - read_total,
            )
        };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            read_err = Some(err);
            break;
        }
        if n == 0 {
            break;
        }
        read_total += n as usize;
    }
    // SAFETY: parent closes read end of status pipe.
    unsafe {
        nix::libc::close(read_fd);
    }

    let mut status: nix::libc::c_int = 0;
    loop {
        // SAFETY: reaping child `pid` created by `fork()` above.
        let waited = unsafe { nix::libc::waitpid(pid, &mut status, 0) };
        if waited < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        break;
    }

    if let Some(err) = read_err {
        return Err(DaemonError::Store(format!(
            "failed reading status from lock-preserving copy child: {err}"
        )));
    }
    if read_total != raw.len()
        || !nix::libc::WIFEXITED(status)
        || nix::libc::WEXITSTATUS(status) != 0
    {
        return Err(DaemonError::Store(format!(
            "lock-preserving copy child terminated abnormally (bytes={read_total}/{}, status={status})",
            raw.len()
        )));
    }

    let mut report = ForkCopyReport::default();
    // SAFETY: `ForkCopyReport` is `#[repr(C)]` POD of exact size `raw.len()`, populated by the same binary image.
    unsafe {
        std::ptr::copy_nonoverlapping(raw.as_ptr(), (&raw mut report).cast::<u8>(), raw.len());
    }
    Ok(report)
}

#[cfg(not(unix))]
pub(crate) fn forked_copy_db_and_wal(
    src_db: &Path,
    src_wal: &Path,
    dst_db: &std::fs::File,
    dst_wal: &std::fs::File,
    _nofollow: bool,
) -> Result<ForkCopyReport> {
    use std::io::Write;
    let mut in_db = std::fs::File::open(src_db).map_err(|error| {
        DaemonError::Store(format!(
            "cannot open {} read-only: {error}",
            src_db.display()
        ))
    })?;
    let db_len = in_db.metadata()?.len();
    let mut out_db = dst_db.try_clone()?;
    let db_copied = std::io::copy(&mut in_db, &mut out_db)?;
    out_db.flush()?;
    let mut report = ForkCopyReport {
        err_kind: FORK_COPY_OK,
        db: ForkFileStat {
            present: 1,
            stable: u8::from(db_copied == db_len),
            len: db_len,
            copied: db_copied,
            ..Default::default()
        },
        ..Default::default()
    };
    match std::fs::File::open(src_wal) {
        Ok(mut in_wal) => {
            let wal_len = in_wal.metadata()?.len();
            let mut out_wal = dst_wal.try_clone()?;
            let wal_copied = std::io::copy(&mut in_wal, &mut out_wal)?;
            out_wal.flush()?;
            report.wal = ForkFileStat {
                present: 1,
                stable: u8::from(wal_copied == wal_len),
                len: wal_len,
                copied: wal_copied,
                ..Default::default()
            };
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            report.wal.stable = 1;
        }
        Err(error) => {
            return Err(DaemonError::Store(format!(
                "cannot open WAL {} read-only: {error}",
                src_wal.display()
            )));
        }
    }
    Ok(report)
}

fn create_private_preflight_file(path: &Path) -> Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC);
    }
    options.open(path).map_err(|error| {
        DaemonError::Store(format!(
            "cannot create private preflight copy {}: {error}",
            path.display()
        ))
    })
}

fn stage_preflight_copy(canonical_target: &Path) -> Result<(tempfile::TempDir, PathBuf, bool)> {
    const MAX_STAGE_ATTEMPTS: usize = 3;
    let canonical_wal = sidecar_path(canonical_target, "-wal");
    for attempt in 1..=MAX_STAGE_ATTEMPTS {
        let mut builder = tempfile::Builder::new();
        builder.prefix(".seed-preflight-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let stage_dir = builder.tempdir().map_err(|error| {
            DaemonError::Store(format!(
                "cannot create private 0700 preflight staging directory: {error}"
            ))
        })?;
        let staged_db = stage_dir.path().join("preflight.db");
        let staged_wal = sidecar_path(&staged_db, "-wal");
        let out_db = create_private_preflight_file(&staged_db)?;
        let out_wal = create_private_preflight_file(&staged_wal)?;

        // #9604: copy strictly `<canonical_target>` and `<canonical_target>-wal` inside a forked child so parent SQLite `fcntl` advisory locks remain intact.
        let report =
            forked_copy_db_and_wal(canonical_target, &canonical_wal, &out_db, &out_wal, false)?;
        drop(out_db);
        drop(out_wal);

        match report.err_kind {
            FORK_COPY_OK => {}
            FORK_COPY_DB_OPEN_ERR => {
                return Err(DaemonError::Store(format!(
                    "cannot open {} read-only for preflight: {}",
                    canonical_target.display(),
                    std::io::Error::from_raw_os_error(report.errno)
                )));
            }
            FORK_COPY_DB_NOT_REGULAR => {
                return Err(DaemonError::Store(format!(
                    "database path {} is not a regular file",
                    canonical_target.display()
                )));
            }
            FORK_COPY_WAL_OPEN_ERR => {
                return Err(DaemonError::Store(format!(
                    "cannot open WAL sidecar {} read-only for preflight: {}",
                    canonical_wal.display(),
                    std::io::Error::from_raw_os_error(report.errno)
                )));
            }
            FORK_COPY_WAL_NOT_REGULAR => {
                return Err(DaemonError::Store(format!(
                    "WAL sidecar {} is not a regular file",
                    canonical_wal.display()
                )));
            }
            _ => {
                return Err(DaemonError::Store(format!(
                    "failed staging {} for preflight: {}",
                    canonical_target.display(),
                    std::io::Error::from_raw_os_error(report.errno)
                )));
            }
        }

        let wal_staged = report.wal.present != 0;
        if !wal_staged {
            let _ = std::fs::remove_file(&staged_wal);
        }
        if report.db.stable != 0 && report.wal.stable != 0 {
            return Ok((stage_dir, staged_db, wal_staged));
        }
        if attempt < MAX_STAGE_ATTEMPTS {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }
    Err(DaemonError::Store(format!(
        "database {} changed concurrently across {MAX_STAGE_ATTEMPTS} read-only preflight staging attempts",
        canonical_target.display()
    )))
}

// #9604: WAL-aware, canonical-sidecar-only, zero-sidecar read-only preflight helper shared by `open_seed`, `open_with_cache_kib`, `read_schema_version`, and `seed_probation`.
pub(crate) fn run_read_only_preflight<T>(
    path: &Path,
    mut inspect: impl FnMut(&Connection) -> Result<T>,
) -> Result<T> {
    validate_unix_c_path(path)?;
    let canonical_target = match std::fs::canonicalize(path) {
        Ok(resolved) => resolved,
        Err(_) => {
            // #9604: missing file or dangling symlink; preserve SQLite's normal read-only error without creating any files.
            let conn = open_raw_read_only_connection(path)?;
            return inspect(&conn);
        }
    };
    // #9604: match SQLite `unixFullPathname` semantics by checking `-wal`/`-shm` sidecars solely beside `canonical_target`, never beside an unresolved symlink alias.
    let wal_or_shm_present = || {
        std::fs::symlink_metadata(sidecar_path(&canonical_target, "-wal")).is_ok()
            || std::fs::symlink_metadata(sidecar_path(&canonical_target, "-shm")).is_ok()
    };

    if !wal_or_shm_present()
        && let Some(uri) = sqlite_immutable_file_uri(&canonical_target)
    {
        let conn = Connection::open_with_flags(
            &uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
        conn.execute_batch("PRAGMA query_only=ON; PRAGMA busy_timeout=10000;")?;
        Store::register_sql_functions(&conn)?;
        let result = inspect(&conn);
        drop(conn);
        // #9604: if a concurrent writer created `-wal`/`-shm` beside `canonical_target`, fall through to staged scratch preflight.
        if !wal_or_shm_present() {
            return result;
        }
    }

    // #9604: stage read-only byte copies into a private 0700 TempDir via forked copy so canonical WAL frames are read accurately, parent `fcntl` locks stay intact, and zero `-shm` sidecars are created beside source DB.
    let (_stage_dir, staged_db, wal_staged) = stage_preflight_copy(&canonical_target)?;
    let conn = if wal_staged {
        open_wal_recovery_read_only_connection(&staged_db)?
    } else if let Some(uri) = sqlite_immutable_file_uri(&staged_db) {
        let conn = Connection::open_with_flags(
            &uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
        conn.execute_batch("PRAGMA query_only=ON; PRAGMA busy_timeout=10000;")?;
        Store::register_sql_functions(&conn)?;
        conn
    } else {
        open_raw_read_only_connection(&staged_db)?
    };
    let result = inspect(&conn);
    drop(conn);
    result
}

// #9604: WAL-aware non-mutating preflight executed before opening an existing `seed.db` for writes.
fn preflight_existing_seed_database(path: &Path) -> Result<SeedOpenPlan> {
    run_read_only_preflight(path, classify_seed_database)
}

// #9604: read-only preflight for `Store::open_with_cache_kib` before opening read/write.
pub(crate) fn preflight_existing_store_open(path: &Path) -> Result<bool> {
    run_read_only_preflight(path, |conn| {
        Store::refuse_newer_schema(conn)?;
        is_native_seed_baseline_db(conn)
    })
}

// #9668: Ensure D2 additive objects and both nullable validated pin columns exist inside
// `init_or_verify_seed_schema`'s single `BEGIN IMMEDIATE` transaction without rewriting rows.
fn ensure_additive_d2_memory_objects(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(SEED_ADDITIVE_D2_MEMORY_DDL)?;
    if inspect_launch_provenance_pin_columns(tx)? == LaunchProvenancePinColumns::Absent {
        tx.execute_batch(ALTER_ADD_MODEL_PIN_COLUMN_SQL)?;
        tx.execute_batch(ALTER_ADD_EFFORT_PIN_COLUMN_SQL)?;
    }
    Ok(())
}

fn init_or_verify_seed_schema(conn: &Connection) -> Result<()> {
    // #9591: fast read-only check avoids taking a write lock on ordinary reopens.
    if classify_seed_database(conn)? == SeedOpenPlan::Ready {
        return Ok(());
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    // #9591: re-classify inside BEGIN IMMEDIATE so concurrent fresh openers serialize cleanly.
    match classify_seed_database(&tx)? {
        SeedOpenPlan::Ready => {}
        SeedOpenPlan::InitFresh => {
            let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
            tx.execute_batch(SEED_BASELINE_DDL_STATIC)?;
            tx.execute_batch(&provider_turn_custody_ddl())?;
            tx.execute_batch(SEED_ADDITIVE_D2_MEMORY_DDL)?;
            tx.execute(
                "INSERT INTO daemon_settings (key, value, updated_at) VALUES (?1, ?2, ?3)",
                params![
                    crate::store::model_control::KEY_MODEL_CONTROL_MODE,
                    "normal",
                    &now,
                ],
            )?;
            tx.execute(
                "INSERT INTO daemon_settings (key, value, updated_at) VALUES (?1, ?2, ?3)",
                params![
                    SEED_SCHEMA_BASELINE_VERSION_KEY,
                    SEED_SCHEMA_BASELINE_VERSION.to_string(),
                    &now,
                ],
            )?;
            tx.pragma_update(None, "user_version", SEED_SCHEMA_BASELINE_VERSION)?;
        }
        SeedOpenPlan::UpgradeLegacyLatest => {
            let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
            ensure_additive_d2_memory_objects(&tx)?;
            tx.execute(
                "INSERT INTO daemon_settings (key, value, updated_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO NOTHING",
                params![
                    crate::store::model_control::KEY_MODEL_CONTROL_MODE,
                    "normal",
                    &now,
                ],
            )?;
            tx.execute(
                "INSERT INTO daemon_settings (key, value, updated_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO NOTHING",
                params![
                    SEED_SCHEMA_BASELINE_VERSION_KEY,
                    SEED_SCHEMA_BASELINE_VERSION.to_string(),
                    &now,
                ],
            )?;
        }
        SeedOpenPlan::EnsureAdditiveObjects => {
            // #9598, #9668: transparently add D2 memory objects and additive pin columns on
            // existing `seed_schema_baseline_version == "1"` databases while keeping
            // `user_version`, `seed_schema_baseline_version`, and existing rows unchanged.
            ensure_additive_d2_memory_objects(&tx)?;
        }
    }
    tx.commit()?;
    Ok(())
}

pub(crate) fn install_retired_read_shims(conn: &Connection) -> Result<()> {
    let tables = main_user_tables(conn)?;
    for &(table_name, shim_ddl) in RETIRED_TEMP_READ_SHIMS {
        if !tables.contains(table_name) {
            conn.execute_batch(shim_ddl)?;
        }
    }
    Ok(())
}

impl Store {
    /// Open or create a Seed-owned database at `path` using the Seed baseline
    /// schema (`SEED_SCHEMA_BASELINE_VERSION = 1`) without running legacy
    /// startup migrations or legacy catalog validators.
    pub fn open_seed(path: &Path) -> Result<Self> {
        Self::open_seed_with_cache_kib(path, page_cache::MAIN_CACHE_KIB)
    }

    /// Like [`Store::open_seed`], with an explicit SQLite page-cache budget.
    pub fn open_seed_with_cache_kib(path: &Path, cache_kib: u32) -> Result<Self> {
        let on_disk = !path.as_os_str().is_empty() && path != Path::new(":memory:");
        let existed_on_disk = on_disk && std::fs::symlink_metadata(path).is_ok();
        let mut tightened = Vec::new();
        if existed_on_disk {
            // #9591: run WAL-aware non-mutating preflight before opening `path`
            // read/write so refused opens never create `-wal`/`-shm` sidecars or
            // checkpoint existing `-wal` frames into `seed.db`.
            let _plan = preflight_existing_seed_database(path)?;
        } else if on_disk {
            // #9591: create new database files 0600 before SQLite opens them so
            // `-wal`/`-shm` sidecars inherit owner-only permissions.
            let _ = rsid_core::private_state::create_private_file(path);
            tightened = rsid_core::private_state::tighten_database_files(path);
        }
        let mut conn = Connection::open(path)?;
        // #9591: keep checkpoint-on-close disabled until the main connection
        // also clears `classify_seed_database` (closing any TOCTOU window).
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
        // #9591: busy_timeout is connection-local (never writes to disk) so
        // concurrent openers wait cleanly during the read-only version fence.
        conn.execute_batch("PRAGMA busy_timeout=10000;")?;
        Self::register_sql_functions(&conn)?;
        // #9591: fail closed BEFORE any PRAGMA write (`auto_vacuum`, `journal_mode`),
        // file-permission rewrite on existing files, or DDL/DML statement.
        let _plan = classify_seed_database(&conn)?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false)?;
        if on_disk && existed_on_disk {
            tightened = rsid_core::private_state::tighten_database_files(path);
        }

        let page_count: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0))?;
        if page_count == 0 {
            conn.execute_batch("PRAGMA auto_vacuum=INCREMENTAL;")?;
        }
        conn.execute_batch("PRAGMA journal_mode=WAL;")?;
        conn.execute_batch("PRAGMA foreign_keys=ON;")?;
        page_cache::apply(&conn, cache_kib)?;

        init_or_verify_seed_schema(&conn)?;
        install_retired_read_shims(&conn)?;

        let store = Self {
            update_hooks: update_hooks::UpdateHookFanout::install(&mut conn)?,
            conn,
            daemon_boot_id: Cell::new(Uuid::new_v4()),
            delivery_boot_id: Cell::new(Uuid::new_v4()),
            hub_reports: RefCell::new(super::satellite_report_outbox::HubReportOutbox::default()),
            manager_intent_idle: RefCell::new(
                super::manager_intent::idle::IdleIntentCache::default(),
            ),
            session_activity: RefCell::new(None),
        };
        if on_disk {
            tightened.extend(rsid_core::private_state::tighten_database_files(path));
        }
        if !tightened.is_empty() {
            tracing::info!(
                count = tightened.len(),
                db = %path.display(),
                "tightened database file modes to owner-only"
            );
        }
        Ok(store)
    }

    /// Open an isolated in-memory Seed-owned SQLite store initialized directly
    /// with the Seed baseline schema (`SEED_SCHEMA_BASELINE_VERSION = 1`).
    pub fn open_seed_in_memory() -> Result<Self> {
        let mut conn = Connection::open_in_memory()?;
        Self::register_sql_functions(&conn)?;
        conn.execute_batch(
            "PRAGMA auto_vacuum=INCREMENTAL; PRAGMA foreign_keys=ON; PRAGMA busy_timeout=10000;",
        )?;
        page_cache::apply(&conn, page_cache::MAIN_CACHE_KIB)?;
        init_or_verify_seed_schema(&conn)?;
        install_retired_read_shims(&conn)?;
        Ok(Self {
            update_hooks: update_hooks::UpdateHookFanout::install(&mut conn)?,
            conn,
            daemon_boot_id: Cell::new(Uuid::new_v4()),
            delivery_boot_id: Cell::new(Uuid::new_v4()),
            hub_reports: RefCell::new(super::satellite_report_outbox::HubReportOutbox::default()),
            manager_intent_idle: RefCell::new(
                super::manager_intent::idle::IdleIntentCache::default(),
            ),
            session_activity: RefCell::new(None),
        })
    }
}
