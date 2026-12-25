//! Row structs, enum converters, and timestamp parsing for store persistence.

use crate::error::{DaemonError, Result};
use rsi_common::provider_capabilities::{
    CapabilityConfidence, CapabilityEvidence, CapabilitySource, ContextCapacity,
    ResolvedContextBudget,
};
use rsi_common::types::{
    ApprovalStatus, CapabilityClass, ContextUsageConfidence, EspGame, EventType, ModelSegment,
    PendingQuestion, Project, ProviderModelMismatch, Role, SandboxCleanupState, SandboxKind,
    Session, SessionKind, SessionProvider, SessionStatus, TurnMetric, Workflow, WorkflowStage,
};
use uuid::Uuid;

use crate::store_support::issue_rows::parse_timestamp;

pub fn map_session_row(row: &rusqlite::Row) -> rusqlite::Result<SessionRow> {
    Ok(SessionRow {
        id_str: row.get(0)?,
        claude_session_id: row.get(1)?,
        query: row.get(2)?,
        working_dir_str: row.get(3)?,
        status_str: row.get(4)?,
        project_id_str: row.get(5)?,
        pinned_at_str: row.get(6)?,
        created_at_str: row.get(7)?,
        updated_at_str: row.get(8)?,
        cost_usd: row.get(9)?,
        duration_ms: row.get(10)?,
        num_turns: row.get(11)?,
        model: row.get(12)?,
        input_tokens: row.get(13)?,
        output_tokens: row.get(14)?,
        context_window: row.get(15)?,
        total_input_tokens: row.get(16)?,
        total_output_tokens: row.get(17)?,
        total_cache_creation_tokens: row.get(18)?,
        total_cache_read_tokens: row.get(19)?,
        total_prompt_tokens: row.get(20)?,
        stop_reason: row.get(21)?,
        session_kind_str: row.get(22)?,
        continued_from_str: row.get(23)?,
        provider_str: row.get(24)?,
        handoff_filepath: row.get(25)?,
        rotation_depth: row.get(26)?,
        daemon_input_tokens: row.get(27)?,
        daemon_output_tokens: row.get(28)?,
        title: row.get(29)?,
        description: row.get(30)?,
        pipeline_artifact: row.get(31)?,
        workflow_id_str: row.get(32)?,
        git_branch: row.get(33)?,
        active_task: row.get(34)?,
        group_id_str: row.get(35)?,
        pending_archive: row.get(36)?,
        testing_needed_at_str: row.get(37)?,
        rotation_disabled_at_str: row.get(38)?,
        effort: row.get(39)?,
        retry_attempt: row.get(40)?,
        max_retries: row.get(41)?,
        issue_identifier: row.get(42)?,
        issue_url: row.get(43)?,
        issue_tracker_id: row.get(44)?,
        scheduled_job_id_str: row.get(45)?,
        rating: row.get(46)?,
        harness_version_hash: row.get(47)?,
        test_passed: row.get(48)?,
        clippy_passed: row.get(49)?,
        turn_count: row.get(50)?,
        retry_count: row.get(51)?,
        sandbox_kind_str: row.get(52)?,
        sandbox_root_str: row.get(53)?,
        sandbox_branch: row.get(54)?,
        sandbox_cleanup_state_str: row.get(55)?,
        parent_id_str: row.get(56)?,
        approval_wait_ms: row.get(57)?,
        lead_session_id_str: row.get(58)?,
        is_eval: row.get(59)?,
        capability_class_str: row.get(60)?,
        topology_node_id: row.get(61)?,
        topology_iteration: row.get(62)?,
        pending_question_json: row.get(63)?,
        work_time_ms: row.get(64)?,
        provider_cli_version: row.get(65)?,
        provider_capabilities_json: row.get(66)?,
        thinking_tokens: row.get(67)?,
        service_tier: row.get(68)?,
        cache_creation_1h_tokens: row.get(69)?,
        cache_creation_5m_tokens: row.get(70)?,
        permission_denial_count: row.get(71)?,
        subagent_stats_json: row.get(72)?,
        queued_turn_count: row.get(73)?,
        terminal_reason: row.get(74)?,
        context_window_source: row.get(75)?,
        context_window_source_version: row.get(76)?,
        context_window_source_digest: row.get(77)?,
        context_window_observed_at: row.get(78)?,
        context_window_configured_tokens: row.get(79)?,
        agent_role: row.get(80)?,
        epic_spawn_ordinal: row.get(81)?,
        provider_model_mismatch_json: row.get(82)?,
    })
}

/// Intermediate row for reading sessions from the database.
/// Separates rusqlite row extraction (infallible) from domain parsing (fallible).
pub struct SessionRow {
    pub id_str: String,
    pub claude_session_id: Option<String>,
    pub query: String,
    pub working_dir_str: String,
    pub status_str: String,
    pub project_id_str: Option<String>,
    pub pinned_at_str: Option<String>,
    pub created_at_str: String,
    pub updated_at_str: String,
    pub cost_usd: Option<f64>,
    pub duration_ms: Option<i64>,
    pub num_turns: Option<i32>,
    pub model: Option<String>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub context_window: Option<i64>,
    pub total_input_tokens: Option<i64>,
    pub total_output_tokens: Option<i64>,
    pub total_cache_creation_tokens: Option<i64>,
    pub total_cache_read_tokens: Option<i64>,
    pub total_prompt_tokens: Option<i64>,
    pub stop_reason: Option<String>,
    pub session_kind_str: Option<String>,
    pub continued_from_str: Option<String>,
    pub provider_str: Option<String>,
    pub handoff_filepath: Option<String>,
    pub rotation_depth: i64,
    pub daemon_input_tokens: Option<i64>,
    pub daemon_output_tokens: Option<i64>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub pipeline_artifact: Option<String>,
    pub workflow_id_str: Option<String>,
    pub git_branch: Option<String>,
    pub active_task: Option<String>,
    pub group_id_str: Option<String>,
    pub pending_archive: i64,
    pub testing_needed_at_str: Option<String>,
    pub rotation_disabled_at_str: Option<String>,
    pub effort: Option<String>,
    pub retry_attempt: Option<i64>,
    pub max_retries: Option<i64>,
    pub issue_identifier: Option<String>,
    pub issue_url: Option<String>,
    pub issue_tracker_id: Option<String>,
    pub scheduled_job_id_str: Option<String>,
    pub rating: Option<i64>,
    pub harness_version_hash: Option<String>,
    pub test_passed: Option<i64>,
    pub clippy_passed: Option<i64>,
    pub turn_count: Option<i64>,
    pub retry_count: Option<i64>,
    pub sandbox_kind_str: Option<String>,
    pub sandbox_root_str: Option<String>,
    pub sandbox_branch: Option<String>,
    pub sandbox_cleanup_state_str: Option<String>,
    pub parent_id_str: Option<String>,
    pub approval_wait_ms: Option<i64>,
    pub lead_session_id_str: Option<String>,
    /// Eval-replay marker. Encoded as INTEGER in SQLite (0 or 1). See V44 / RSI-006.
    pub is_eval: i64,
    pub capability_class_str: Option<String>,
    pub topology_node_id: Option<String>,
    /// Stored as INTEGER in SQLite; converted to u32 in into_session().
    pub topology_iteration: i64,
    pub pending_question_json: Option<String>,
    /// TD1: accumulated active-work milliseconds. NULL = unmeasured (pre-V70
    /// row, or a container that never entered the monitor loop).
    pub work_time_ms: Option<i64>,
    // === V99 provider handshake (P1-A) ===
    pub provider_cli_version: Option<String>,
    /// `capabilities` from `system/init`, stored as a JSON array string.
    pub provider_capabilities_json: Option<String>,
    // === V99 richer usage capture (P1-C) ===
    pub thinking_tokens: Option<i64>,
    pub service_tier: Option<String>,
    pub cache_creation_1h_tokens: Option<i64>,
    pub cache_creation_5m_tokens: Option<i64>,
    pub permission_denial_count: Option<i64>,
    pub subagent_stats_json: Option<String>,
    pub queued_turn_count: Option<i64>,
    pub terminal_reason: Option<String>,
    pub context_window_source: Option<String>,
    pub context_window_source_version: Option<String>,
    pub context_window_source_digest: Option<String>,
    pub context_window_observed_at: Option<String>,
    pub context_window_configured_tokens: Option<i64>,
    // === V102 durable Operator Views identity convergence ===
    pub agent_role: Option<String>,
    pub epic_spawn_ordinal: Option<i64>,
    pub provider_model_mismatch_json: Option<String>,
}

impl SessionRow {
    pub fn into_session(self) -> Result<Session> {
        let id = Uuid::parse_str(&self.id_str)
            .map_err(|e| DaemonError::Store(format!("Invalid UUID: {}", e)))?;
        let status = str_to_session_status(&self.status_str)?;
        let project_id = self
            .project_id_str
            .as_deref()
            .map(Uuid::parse_str)
            .transpose()
            .map_err(|e| DaemonError::Store(format!("Invalid project UUID: {}", e)))?;
        let created_at = parse_timestamp(&self.created_at_str).map_err(DaemonError::Store)?;
        let updated_at = parse_timestamp(&self.updated_at_str).map_err(DaemonError::Store)?;

        let pinned_at = self
            .pinned_at_str
            .as_deref()
            .map(|s| parse_timestamp(s).map_err(DaemonError::Store))
            .transpose()?;

        let testing_needed_at = self
            .testing_needed_at_str
            .as_deref()
            .map(|s| parse_timestamp(s).map_err(DaemonError::Store))
            .transpose()?;

        let rotation_disabled_at = self
            .rotation_disabled_at_str
            .as_deref()
            .map(|s| parse_timestamp(s).map_err(DaemonError::Store))
            .transpose()?;

        let session_kind = self
            .session_kind_str
            .as_deref()
            .map(str_to_session_kind)
            .transpose()?
            .unwrap_or(SessionKind::Standard);
        let provider = self
            .provider_str
            .as_deref()
            .map(str_to_session_provider)
            .transpose()?
            .unwrap_or(rsi_common::types::SessionProvider::Claude);

        let continued_from = self
            .continued_from_str
            .as_deref()
            .map(Uuid::parse_str)
            .transpose()
            .map_err(|e| DaemonError::Store(format!("Invalid continued_from UUID: {}", e)))?;

        let workflow_id = self
            .workflow_id_str
            .as_deref()
            .map(Uuid::parse_str)
            .transpose()
            .map_err(|e| DaemonError::Store(format!("Invalid workflow_id UUID: {}", e)))?;

        let group_id = self
            .group_id_str
            .as_deref()
            .map(Uuid::parse_str)
            .transpose()
            .map_err(|e| DaemonError::Store(format!("Invalid group_id UUID: {}", e)))?;

        let scheduled_job_id = self
            .scheduled_job_id_str
            .as_deref()
            .map(Uuid::parse_str)
            .transpose()
            .map_err(|e| DaemonError::Store(format!("Invalid scheduled_job_id UUID: {}", e)))?;

        let parent_id = self
            .parent_id_str
            .as_deref()
            .map(Uuid::parse_str)
            .transpose()
            .map_err(|e| DaemonError::Store(format!("Invalid parent_id UUID: {}", e)))?;

        let lead_session_id = self
            .lead_session_id_str
            .as_deref()
            .map(Uuid::parse_str)
            .transpose()
            .map_err(|e| DaemonError::Store(format!("Invalid lead_session_id UUID: {}", e)))?;

        let sandbox_kind = self
            .sandbox_kind_str
            .as_deref()
            .map(str_to_sandbox_kind)
            .transpose()?;
        let sandbox_cleanup_state = self
            .sandbox_cleanup_state_str
            .as_deref()
            .map(str_to_sandbox_cleanup_state)
            .transpose()?;
        let sandbox_root = self.sandbox_root_str.map(std::path::PathBuf::from);
        let capability_class = self
            .capability_class_str
            .as_deref()
            .map(str_to_capability_class)
            .transpose()?;
        let pending_question = self.pending_question_json.as_deref().and_then(|json| {
            match serde_json::from_str::<PendingQuestion>(json) {
                Ok(question) => Some(question),
                Err(e) => {
                    tracing::warn!(
                        session_id = %id,
                        error = %e,
                        "Ignoring malformed pending_question_json"
                    );
                    None
                }
            }
        });
        let epic_spawn_ordinal = self
            .epic_spawn_ordinal
            .map(|value| {
                u32::try_from(value)
                    .map_err(|_| DaemonError::Store(format!("Invalid Epic spawn ordinal: {value}")))
            })
            .transpose()?;
        let context_window = self
            .context_window
            .map(|value| {
                u64::try_from(value).map_err(|_| {
                    DaemonError::Store("persisted context window must not be negative".to_string())
                })
            })
            .transpose()?;
        let configured_tokens = self
            .context_window_configured_tokens
            .map(|value| {
                let value = u64::try_from(value).map_err(|_| {
                    DaemonError::Store(
                        "persisted configured context window must be positive".to_string(),
                    )
                })?;
                if value == 0 {
                    return Err(DaemonError::Store(
                        "persisted configured context window must be positive".to_string(),
                    ));
                }
                Ok(value)
            })
            .transpose()?;
        let resolved_context_budget = match (
            context_window,
            self.context_window_source.as_deref(),
            self.context_window_source_version,
            self.context_window_source_digest,
            self.context_window_observed_at,
            configured_tokens,
        ) {
            (None, None, None, None, None, None) => None,
            // V99 deliberately preserved scalar values from historical rows. A
            // legacy zero cannot construct the positive-token capability DTO,
            // but keeping the scalar readable lets the resolver replace it with
            // a safe provider-derived budget on the next incarnation.
            (Some(0), Some("legacy_unverified"), None, None, None, None) => None,
            (Some(0), _, _, _, _, _) => {
                return Err(DaemonError::Store(
                    "zero persisted context window requires scalar-only legacy provenance"
                        .to_string(),
                ));
            }
            (
                Some(active_tokens),
                Some(source),
                source_version,
                source_digest,
                observed_at,
                configured_tokens,
            ) => {
                let source = CapabilitySource::parse(source).map_err(DaemonError::Store)?;
                let observed_at = observed_at
                    .as_deref()
                    .map(|value| parse_timestamp(value).map_err(DaemonError::Store))
                    .transpose()?;
                let confidence =
                    match source {
                        CapabilitySource::RuntimeTelemetry | CapabilitySource::Configured => {
                            CapabilityConfidence::Authoritative
                        }
                        CapabilitySource::OfficialDocumentation
                        | CapabilitySource::ProviderCatalog => CapabilityConfidence::Verified,
                        CapabilitySource::RepositoryFallback
                        | CapabilitySource::LegacyUnverified => CapabilityConfidence::Degraded,
                    };
                // Raw configured intent is independent of the evidence that
                // selected the current active denominator. Discovery-only
                // provider incarnations therefore reopen with the raw value
                // intact and degraded active provenance.
                let mut capacity = ContextCapacity::default();
                capacity.configured_tokens = configured_tokens;
                Some(ResolvedContextBudget {
                    active_tokens,
                    capacity,
                    evidence: CapabilityEvidence {
                        source,
                        source_version,
                        source_digest,
                        observed_at,
                        confidence,
                    },
                })
            }
            _ => {
                return Err(DaemonError::Store(
                    "incoherent persisted context-window provenance tuple".to_string(),
                ));
            }
        };

        // NULL and a malformed blob both mean "this CLI has not told us it
        // supports anything", which is what an empty set says. A capability
        // list is used for feature gating, so degrading to "assume nothing" is
        // the safe direction; failing the whole row load would not be.
        let provider_capabilities = self
            .provider_capabilities_json
            .as_deref()
            .and_then(|json| match serde_json::from_str::<Vec<String>>(json) {
                Ok(capabilities) => Some(capabilities),
                Err(e) => {
                    tracing::warn!(
                        session_id = %id,
                        error = %e,
                        "Ignoring malformed provider_capabilities JSON"
                    );
                    None
                }
            })
            .unwrap_or_default();

        let provider_model_mismatch = self.provider_model_mismatch_json.as_deref().and_then(
            |json| match serde_json::from_str::<ProviderModelMismatch>(json) {
                Ok(mismatch) => Some(mismatch),
                Err(e) => {
                    tracing::warn!(
                        session_id = %id,
                        error = %e,
                        "Ignoring malformed provider_model_mismatch JSON"
                    );
                    None
                }
            },
        );

        Ok(Session {
            context_fill_pct: None,
            usage_limit_hold_until: None,
            id,
            provider,
            claude_session_id: self.claude_session_id,
            query: self.query,
            working_dir: std::path::PathBuf::from(self.working_dir_str),
            status,
            project_id,
            pinned_at,
            testing_needed_at,
            rotation_disabled_at,
            session_kind,
            created_at,
            updated_at,
            cost_usd: self.cost_usd,
            duration_ms: self.duration_ms.map(|v| v as u64),
            num_turns: self.num_turns.map(|v| v as u32),
            model: self.model,
            input_tokens: self.input_tokens.map(|v| v as u64),
            output_tokens: self.output_tokens.map(|v| v as u64),
            context_window,
            resolved_context_budget,
            total_input_tokens: self.total_input_tokens.map(|v| v as u64),
            total_output_tokens: self.total_output_tokens.map(|v| v as u64),
            total_cache_creation_tokens: self.total_cache_creation_tokens.map(|v| v as u64),
            total_cache_read_tokens: self.total_cache_read_tokens.map(|v| v as u64),
            total_prompt_tokens: self.total_prompt_tokens.map(|v| v as u64),
            stop_reason: self.stop_reason,
            continued_from,
            context_usage_confidence: ContextUsageConfidence::Missing,
            daemon_input_tokens: self.daemon_input_tokens.map(|v| v as u64),
            daemon_output_tokens: self.daemon_output_tokens.map(|v| v as u64),
            handoff_filepath: self.handoff_filepath,
            active_task: self.active_task,
            rotation_depth: self.rotation_depth as u32,
            title: self.title,
            agent_role: self.agent_role,
            epic_spawn_ordinal,
            description: self.description,
            short_summary: None,
            pipeline_artifact: self.pipeline_artifact,
            workflow_id,
            // P1.2: workflow_id_override is runtime-only — no DB column yet
            // (deferred to a future migration). Restored rows default to None.
            workflow_id_override: None,
            git_branch: self.git_branch,
            group_id,
            // Hydrated post-load by store/sessions.rs after the session_tags join query.
            tag: String::new(),
            tags: Vec::new(),
            pending_question,
            pending_archive: self.pending_archive != 0,
            retry_attempt: self.retry_attempt.map(|v| v as u8),
            max_retries: self.max_retries.map(|v| v as u8),
            effort: self.effort,
            issue_identifier: self.issue_identifier,
            issue_url: self.issue_url,
            issue_tracker_id: self.issue_tracker_id,
            scheduled_job_id,
            rating: self.rating.map(|v| v as i16),
            harness_version_hash: self.harness_version_hash,
            test_passed: self.test_passed.map(|v| v != 0),
            clippy_passed: self.clippy_passed.map(|v| v != 0),
            turn_count: self.turn_count.map(|v| v as u32),
            retry_count: self.retry_count.map(|v| v as u32),
            approval_wait_ms: self.approval_wait_ms.map(|v| v as u64),
            // Not persisted to SQLite — projected at runtime from
            // TrackedSession.approval_wait_start in queries.rs. Restored sessions
            // start at None and are filled by the next list_sessions projection.
            approval_started_at: None,
            work_time_ms: self.work_time_ms.map(|v| v as u64),
            sandbox_kind,
            sandbox_root,
            sandbox_branch: self.sandbox_branch,
            sandbox_cleanup_state,
            parent_id,
            lead_session_id,
            is_eval: self.is_eval != 0,
            capability_class,
            topology_node_id: self.topology_node_id,
            topology_iteration: self.topology_iteration as u32,
            provider_cli_version: self.provider_cli_version,
            provider_capabilities,
            thinking_tokens: self.thinking_tokens.map(|v| v as u64),
            service_tier: self.service_tier,
            cache_creation_1h_tokens: self.cache_creation_1h_tokens.map(|v| v as u64),
            cache_creation_5m_tokens: self.cache_creation_5m_tokens.map(|v| v as u64),
            permission_denial_count: self.permission_denial_count.map(|v| v as u64),
            subagent_stats_json: self.subagent_stats_json,
            queued_turn_count: self.queued_turn_count.map(|v| v as u64),
            terminal_reason: self.terminal_reason,
            provider_model_mismatch,
        })
    }
}

/// Intermediate row for reading turn_metrics from the database.
pub struct TurnMetricRow {
    pub id: i64,
    pub session_id_str: String,
    pub turn_number: i32,
    pub input_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cache_read_tokens: i64,
    pub output_tokens: i64,
    pub stop_reason: Option<String>,
    pub tools_used_json: Option<String>,
    pub tool_count: i32,
    pub created_at_str: String,
    pub model: Option<String>,
    // === V99 richer usage capture (P1-C) ===
    pub thinking_tokens: i64,
    pub cache_creation_1h_tokens: i64,
    pub cache_creation_5m_tokens: i64,
    pub service_tier: Option<String>,
}

impl TurnMetricRow {
    pub fn into_turn_metric(self) -> Result<TurnMetric> {
        let session_id = Uuid::parse_str(&self.session_id_str)
            .map_err(|e| DaemonError::Store(format!("Invalid UUID: {}", e)))?;
        let created_at = parse_timestamp(&self.created_at_str).map_err(DaemonError::Store)?;
        let tools_used: Option<Vec<String>> = self
            .tools_used_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|e| DaemonError::Store(format!("Invalid tools_used JSON: {}", e)))?;

        Ok(TurnMetric {
            id: self.id,
            session_id,
            turn_number: self.turn_number,
            input_tokens: self.input_tokens as u64,
            cache_creation_tokens: self.cache_creation_tokens as u64,
            cache_read_tokens: self.cache_read_tokens as u64,
            output_tokens: self.output_tokens as u64,
            stop_reason: self.stop_reason,
            tools_used,
            tool_count: self.tool_count as u32,
            created_at,
            model: self.model,
            thinking_tokens: self.thinking_tokens as u64,
            cache_creation_1h_tokens: self.cache_creation_1h_tokens as u64,
            cache_creation_5m_tokens: self.cache_creation_5m_tokens as u64,
            service_tier: self.service_tier,
        })
    }
}

/// Intermediate row for reading model_segments from the database.
pub struct ModelSegmentRow {
    pub id: i64,
    pub session_id_str: String,
    pub model_id: String,
    pub from_sequence: i32,
    pub to_sequence: Option<i32>,
    pub created_at_str: String,
}

impl ModelSegmentRow {
    pub fn into_model_segment(self) -> Result<ModelSegment> {
        let session_id = Uuid::parse_str(&self.session_id_str)
            .map_err(|e| DaemonError::Store(format!("Invalid UUID: {}", e)))?;
        let created_at = parse_timestamp(&self.created_at_str).map_err(DaemonError::Store)?;

        Ok(ModelSegment {
            id: self.id,
            session_id,
            model_id: self.model_id,
            from_sequence: self.from_sequence,
            to_sequence: self.to_sequence,
            created_at,
        })
    }
}

/// Intermediate row for reading projects from the database.
pub struct ProjectRow {
    pub id_str: String,
    pub name: String,
    pub path_str: Option<String>,
    pub description: Option<String>,
    pub color: String,
    pub context_files_json: Option<String>,
    pub created_at_str: String,
    pub updated_at_str: String,
}

impl ProjectRow {
    pub fn into_project(self) -> Result<Project> {
        let id = Uuid::parse_str(&self.id_str)
            .map_err(|e| DaemonError::Store(format!("Invalid UUID: {}", e)))?;
        let created_at = parse_timestamp(&self.created_at_str).map_err(DaemonError::Store)?;
        let updated_at = parse_timestamp(&self.updated_at_str).map_err(DaemonError::Store)?;

        let context_files: Option<Vec<std::path::PathBuf>> = self
            .context_files_json
            .as_deref()
            .and_then(|json| serde_json::from_str(json).ok());

        Ok(Project {
            id,
            name: self.name,
            path: self.path_str.map(std::path::PathBuf::from),
            description: self.description,
            color: self.color,
            context_files,
            created_at,
            updated_at,
        })
    }
}

// -- Enum serialization helpers --

pub fn session_status_to_str(s: SessionStatus) -> &'static str {
    match s {
        SessionStatus::Starting => "Starting",
        SessionStatus::Running => "Running",
        SessionStatus::WaitingApproval => "WaitingApproval",
        SessionStatus::Completed => "Completed",
        SessionStatus::Failed => "Failed",
        SessionStatus::Interrupted => "Interrupted",
        SessionStatus::Archived => "Archived",
        SessionStatus::Deleted => "Deleted",
        _ => "Failed",
    }
}

pub fn session_kind_to_str(k: SessionKind) -> &'static str {
    match k {
        SessionKind::Standard => "Standard",
        SessionKind::TaskRabbit => "TaskRabbit",
        SessionKind::Bug => "Bug",
        SessionKind::Group => "Group",
        SessionKind::Epic => "Epic",
        SessionKind::Story => "Story",
        SessionKind::Task => "Task",
        SessionKind::Feature => "Feature",
        SessionKind::Refactor => "Refactor",
        SessionKind::Research => "Research",
        _ => "Standard",
    }
}

pub fn session_provider_to_str(p: SessionProvider) -> &'static str {
    match p {
        SessionProvider::Claude => "Claude",
        SessionProvider::Codex => "Codex",
        SessionProvider::Pioneer => "Pioneer",
        SessionProvider::OpenRouter => "OpenRouter",
        SessionProvider::Bedrock => "Bedrock",
        SessionProvider::Local => "Local",
        SessionProvider::Antigravity => "Antigravity",
        SessionProvider::CodexAppServer => "CodexAppServer",
        SessionProvider::Harness => "Harness",
        _ => "Claude",
    }
}

pub fn str_to_session_kind(s: &str) -> Result<SessionKind> {
    match s {
        "Standard" => Ok(SessionKind::Standard),
        "TaskRabbit" => Ok(SessionKind::TaskRabbit),
        "Bug" => Ok(SessionKind::Bug),
        "Group" => Ok(SessionKind::Group),
        "Epic" => Ok(SessionKind::Epic),
        "Story" => Ok(SessionKind::Story),
        "Task" => Ok(SessionKind::Task),
        "Feature" => Ok(SessionKind::Feature),
        "Refactor" => Ok(SessionKind::Refactor),
        "Research" => Ok(SessionKind::Research),
        other => Err(DaemonError::Store(format!(
            "Unknown session kind: {}",
            other
        ))),
    }
}

/// Provider identity the manager resource gates charge an admission to.
///
/// Background helper paths record the label `Remote` for an OpenAI-compatible
/// endpoint that is not loopback (memory LLM and embedding targets). That is
/// not a session provider, so parsing it alone would skip the manager pause,
/// spend-cap and usage-limit gates for a paid helper (#1080). A remote
/// OpenAI-compatible endpoint is a direct API call, so it is gated as
/// `Harness`, the direct-API provider.
pub fn admission_gate_provider(label: &str) -> Option<SessionProvider> {
    if label == "Remote" {
        return Some(SessionProvider::Harness);
    }
    str_to_session_provider(label).ok()
}

/// Provider labels a `model_invocations.provider` column may hold: the exact
/// `SessionProvider` variant (= serde) strings plus the two helper labels
/// background paths record for OpenAI-compatible endpoints.
pub const CANONICAL_INVOCATION_PROVIDER_LABELS: [&str; 11] = [
    "Claude",
    "Codex",
    "Pioneer",
    "OpenRouter",
    "Bedrock",
    "Local",
    "Antigravity",
    "CodexAppServer",
    "Harness",
    "Remote",
    "OpenAICompatible",
];

/// The exact stored spelling of a provider label that differs from a known
/// label only by case (`codex` -> `Codex`); `None` when it is already exact or
/// is not a known label (those pass through untouched).
pub fn canonical_invocation_provider(label: &str) -> Option<&'static str> {
    CANONICAL_INVOCATION_PROVIDER_LABELS
        .iter()
        .copied()
        .find(|known| known.eq_ignore_ascii_case(label) && *known != label)
}

pub fn str_to_session_provider(s: &str) -> Result<SessionProvider> {
    match s {
        "Claude" => Ok(SessionProvider::Claude),
        "Codex" => Ok(SessionProvider::Codex),
        "Pioneer" => Ok(SessionProvider::Pioneer),
        "OpenRouter" => Ok(SessionProvider::OpenRouter),
        "Bedrock" => Ok(SessionProvider::Bedrock),
        "Local" => Ok(SessionProvider::Local),
        // Backwards compat: old sessions stored as "OpenAi" map to Local
        "OpenAi" => Ok(SessionProvider::Local),
        "Antigravity" => Ok(SessionProvider::Antigravity),
        "Gemini" => Ok(SessionProvider::Antigravity),
        "CodexAppServer" => Ok(SessionProvider::CodexAppServer),
        "Harness" => Ok(SessionProvider::Harness),
        // Backwards compat: removed providers fall back to Claude so old sessions load cleanly
        "Nullclaw" | "OpenCode" => Ok(SessionProvider::Claude),
        other => Err(DaemonError::Store(format!(
            "Unknown session provider: {}",
            other
        ))),
    }
}

pub fn str_to_session_status(s: &str) -> Result<SessionStatus> {
    match s {
        "Starting" => Ok(SessionStatus::Starting),
        "Running" => Ok(SessionStatus::Running),
        "WaitingApproval" => Ok(SessionStatus::WaitingApproval),
        "Completed" => Ok(SessionStatus::Completed),
        "Failed" => Ok(SessionStatus::Failed),
        "Interrupted" => Ok(SessionStatus::Interrupted),
        "Archived" => Ok(SessionStatus::Archived),
        "Rotated" => Ok(SessionStatus::Archived),
        "Deleted" => Ok(SessionStatus::Deleted),
        other => Err(DaemonError::Store(format!(
            "Unknown session status: {}",
            other
        ))),
    }
}

pub fn event_type_to_str(e: EventType) -> &'static str {
    match e {
        EventType::Message => "Message",
        EventType::ToolUse => "ToolUse",
        EventType::ToolResult => "ToolResult",
        EventType::System => "System",
        EventType::Thinking => "Thinking",
        EventType::Compressed => "Compressed",
        EventType::Plan => "Plan",
        EventType::CanvasPublished => "CanvasPublished",
        _ => "System",
    }
}

pub fn str_to_event_type(s: &str) -> Result<EventType> {
    match s.to_ascii_lowercase().as_str() {
        "message" => Ok(EventType::Message),
        "tooluse" => Ok(EventType::ToolUse),
        "toolresult" => Ok(EventType::ToolResult),
        "system" => Ok(EventType::System),
        "thinking" => Ok(EventType::Thinking),
        "compressed" => Ok(EventType::Compressed),
        "plan" => Ok(EventType::Plan),
        "canvaspublished" => Ok(EventType::CanvasPublished),
        _ => Err(DaemonError::Store(format!("Unknown event type: {}", s))),
    }
}

pub fn role_to_str(r: Role) -> &'static str {
    match r {
        Role::User => "User",
        Role::Assistant => "Assistant",
        _ => "User",
    }
}

pub fn str_to_role(s: &str) -> Result<Role> {
    match s.to_ascii_lowercase().as_str() {
        "user" => Ok(Role::User),
        "assistant" => Ok(Role::Assistant),
        _ => Err(DaemonError::Store(format!("Unknown role: {}", s))),
    }
}

pub fn approval_status_to_str(s: ApprovalStatus) -> &'static str {
    match s {
        ApprovalStatus::Pending => "Pending",
        ApprovalStatus::Approved => "Approved",
        ApprovalStatus::Denied => "Denied",
        _ => "Pending",
    }
}

pub fn str_to_approval_status(s: &str) -> Result<ApprovalStatus> {
    match s {
        "Pending" => Ok(ApprovalStatus::Pending),
        "Approved" => Ok(ApprovalStatus::Approved),
        "Denied" => Ok(ApprovalStatus::Denied),
        other => Err(DaemonError::Store(format!(
            "Unknown approval status: {}",
            other
        ))),
    }
}

pub fn sandbox_kind_to_str(k: SandboxKind) -> &'static str {
    match k {
        SandboxKind::None => "None",
        SandboxKind::GitWorktree => "GitWorktree",
        _ => "None",
    }
}

pub fn str_to_sandbox_kind(s: &str) -> Result<SandboxKind> {
    match s {
        "None" => Ok(SandboxKind::None),
        "GitWorktree" => Ok(SandboxKind::GitWorktree),
        other => Err(DaemonError::Store(format!(
            "Unknown sandbox kind: {}",
            other
        ))),
    }
}

pub fn sandbox_cleanup_state_to_str(s: SandboxCleanupState) -> &'static str {
    match s {
        SandboxCleanupState::Live => "Live",
        SandboxCleanupState::Purged => "Purged",
        SandboxCleanupState::Failed => "Failed",
        _ => "Live",
    }
}

pub fn str_to_sandbox_cleanup_state(s: &str) -> Result<SandboxCleanupState> {
    match s {
        "Live" => Ok(SandboxCleanupState::Live),
        "Purged" => Ok(SandboxCleanupState::Purged),
        "Failed" => Ok(SandboxCleanupState::Failed),
        other => Err(DaemonError::Store(format!(
            "Unknown sandbox cleanup state: {}",
            other
        ))),
    }
}

pub fn capability_class_to_str(c: CapabilityClass) -> &'static str {
    match c {
        CapabilityClass::Architect => "architect",
        CapabilityClass::Implementer => "implementer",
        CapabilityClass::LookupFast => "lookup_fast",
    }
}

pub fn str_to_capability_class(s: &str) -> Result<CapabilityClass> {
    match s {
        "architect" => Ok(CapabilityClass::Architect),
        "implementer" => Ok(CapabilityClass::Implementer),
        "lookup_fast" => Ok(CapabilityClass::LookupFast),
        other => Err(DaemonError::Store(format!(
            "Unknown capability class: {}",
            other
        ))),
    }
}

/// Intermediate row for reading workflows from the database.
pub struct WorkflowRow {
    pub id_str: String,
    pub title: String,
    pub stage_str: String,
    pub artifact_path: Option<String>,
    pub project_id_str: Option<String>,
    pub created_at_str: String,
    pub updated_at_str: String,
}

impl WorkflowRow {
    pub fn into_workflow(self) -> Result<Workflow> {
        let id = Uuid::parse_str(&self.id_str)
            .map_err(|e| DaemonError::Store(format!("Invalid workflow UUID: {}", e)))?;
        let stage = str_to_workflow_stage(&self.stage_str)?;
        let project_id = self
            .project_id_str
            .as_deref()
            .map(Uuid::parse_str)
            .transpose()
            .map_err(|e| DaemonError::Store(format!("Invalid workflow project UUID: {}", e)))?;
        let created_at = parse_timestamp(&self.created_at_str).map_err(DaemonError::Store)?;
        let updated_at = parse_timestamp(&self.updated_at_str).map_err(DaemonError::Store)?;

        Ok(Workflow {
            id,
            title: self.title,
            stage,
            artifact_path: self.artifact_path,
            project_id,
            created_at,
            updated_at,
        })
    }
}

pub fn map_workflow_row(row: &rusqlite::Row) -> rusqlite::Result<WorkflowRow> {
    Ok(WorkflowRow {
        id_str: row.get(0)?,
        title: row.get(1)?,
        stage_str: row.get(2)?,
        artifact_path: row.get(3)?,
        project_id_str: row.get(4)?,
        created_at_str: row.get(5)?,
        updated_at_str: row.get(6)?,
    })
}

pub fn workflow_stage_to_str(s: WorkflowStage) -> &'static str {
    match s {
        WorkflowStage::Research => "Research",
        WorkflowStage::ResearchComplete => "ResearchComplete",
        WorkflowStage::Planning => "Planning",
        WorkflowStage::PlanComplete => "PlanComplete",
        WorkflowStage::Implementing => "Implementing",
        WorkflowStage::ImplementComplete => "ImplementComplete",
        WorkflowStage::Complete => "Complete",
        _ => "Research",
    }
}

pub fn str_to_workflow_stage(s: &str) -> Result<WorkflowStage> {
    match s {
        "Research" => Ok(WorkflowStage::Research),
        "ResearchComplete" => Ok(WorkflowStage::ResearchComplete),
        "Planning" => Ok(WorkflowStage::Planning),
        "PlanComplete" => Ok(WorkflowStage::PlanComplete),
        "Implementing" => Ok(WorkflowStage::Implementing),
        "ImplementComplete" => Ok(WorkflowStage::ImplementComplete),
        "Complete" => Ok(WorkflowStage::Complete),
        other => Err(DaemonError::Store(format!(
            "Unknown workflow stage: {}",
            other
        ))),
    }
}

// ── ESP Games ──

pub struct EspGameRow {
    pub id: String,
    pub played_at: String,
    pub score: i64,
    pub rounds_played: i64,
    pub total_rounds: i64,
    pub p_value: f64,
    pub round_details: String,
}

pub fn map_esp_game_row(row: &rusqlite::Row) -> rusqlite::Result<EspGameRow> {
    Ok(EspGameRow {
        id: row.get(0)?,
        played_at: row.get(1)?,
        score: row.get(2)?,
        rounds_played: row.get(3)?,
        total_rounds: row.get(4)?,
        p_value: row.get(5)?,
        round_details: row.get(6)?,
    })
}

impl EspGameRow {
    pub fn into_esp_game(self) -> anyhow::Result<EspGame> {
        Ok(EspGame {
            id: Uuid::parse_str(&self.id)?,
            played_at: parse_timestamp(&self.played_at)
                .map_err(|e| anyhow::anyhow!("Invalid ESP game timestamp: {}", e))?,
            score: self.score as u8,
            rounds_played: self.rounds_played as u8,
            total_rounds: self.total_rounds as u8,
            p_value: self.p_value,
            round_details: self.round_details,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{session_provider_to_str, str_to_session_provider};
    use rsi_common::types::SessionProvider;

    #[test]
    fn test_session_provider_bedrock_string_roundtrip() {
        assert_eq!(session_provider_to_str(SessionProvider::Bedrock), "Bedrock");
        assert_eq!(
            str_to_session_provider("Bedrock").unwrap(),
            SessionProvider::Bedrock
        );
    }

    #[test]
    fn test_session_provider_pioneer_string_roundtrip() {
        assert_eq!(session_provider_to_str(SessionProvider::Pioneer), "Pioneer");
        assert_eq!(
            str_to_session_provider("Pioneer").unwrap(),
            SessionProvider::Pioneer
        );
    }
}
