//! The `Starting` row of a freshly launched session (#9512). Moved whole from
//! `rsid::session::launch`. It sits here, not beside `Session` in
//! `rsi-common`, because it reads the launch request (`rsid-ops`), a sandbox
//! allocation (`rsid-store`) and the capability registry of this crate.

use crate::claude::LaunchConfig;
use rsi_common::types::{
    ContextUsageConfidence, SandboxCleanupState, Session, SessionKind, SessionProvider,
    SessionStatus,
};
use rsid_store::sandbox::SandboxAllocation;
use uuid::Uuid;

pub fn build_starting_session(
    config: &LaunchConfig,
    session_id: Uuid,
    provider: SessionProvider,
    working_dir: &std::path::Path,
    resolved_project_id: Option<Uuid>,
    session_kind: SessionKind,
    configured_max_retries: Option<u8>,
    default_max_retries: u8,
    allocation: Option<&SandboxAllocation>,
    git_branch: Option<String>,
    harness_version_hash: Option<String>,
) -> Session {
    let resolved_context_budget = crate::provider_capabilities::resolve_fresh_context_budget(
        provider,
        config.model.as_deref().unwrap_or("unknown"),
        config.configured_context_window,
    );
    Session {
        context_fill_pct: None,
        usage_limit_hold_until: None,
        id: session_id,
        provider,
        claude_session_id: None,
        query: config.query.clone(),
        title: config.title.clone(),
        agent_role: config.agent_role.clone(),
        epic_spawn_ordinal: config.epic_spawn_ordinal,
        description: None,
        short_summary: None,
        working_dir: working_dir.to_path_buf(),
        git_branch,
        status: SessionStatus::Starting,
        project_id: resolved_project_id,
        pinned_at: None,
        testing_needed_at: None,
        rotation_disabled_at: config.loop_knobs.rotation_off.then(chrono::Utc::now),
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
        cost_usd: None,
        duration_ms: None,
        num_turns: None,
        model: config.model.clone(),
        input_tokens: None,
        output_tokens: None,
        context_window: Some(resolved_context_budget.active_tokens),
        resolved_context_budget: Some(resolved_context_budget),
        total_input_tokens: None,
        total_prompt_tokens: None,
        total_output_tokens: None,
        session_kind,
        total_cache_creation_tokens: None,
        total_cache_read_tokens: None,
        stop_reason: None,
        continued_from: config.continued_from,
        context_usage_confidence: ContextUsageConfidence::Missing,
        daemon_input_tokens: None,
        daemon_output_tokens: None,
        handoff_filepath: None,
        active_task: None,
        group_id: config.group_id,
        pipeline_artifact: None,
        workflow_id: config.workflow_id,
        workflow_id_override: config.workflow_id_override,
        pending_question: None,
        pending_archive: false,
        rotation_depth: 0,
        retry_attempt: if configured_max_retries.is_some() || default_max_retries > 0 {
            Some(0)
        } else {
            None
        },
        max_retries: configured_max_retries.or(if default_max_retries > 0 {
            Some(default_max_retries)
        } else {
            None
        }),
        effort: config.effort.clone(),
        issue_identifier: config.issue_identifier.clone(),
        issue_url: config.issue_url.clone(),
        issue_tracker_id: config.issue_tracker_id.clone(),
        scheduled_job_id: config.scheduled_job_id,
        rating: None,
        harness_version_hash,
        test_passed: None,
        clippy_passed: None,
        turn_count: None,
        retry_count: None,
        approval_wait_ms: Some(0),
        approval_started_at: None,
        work_time_ms: Some(0),
        sandbox_kind: allocation.map(|a| a.kind),
        sandbox_root: allocation.map(|a| a.root.clone()),
        sandbox_branch: allocation.and_then(|a| a.branch.clone()),
        sandbox_cleanup_state: allocation.map(|_| SandboxCleanupState::Live),
        tag: String::new(),
        tags: Vec::new(),
        parent_id: config.parent_id,
        lead_session_id: None,
        is_eval: config.is_eval,
        capability_class: config.capability_class,
        topology_node_id: config.topology_node_id.clone(),
        topology_iteration: config.topology_iteration,
        // V99: populated from the provider handshake / result event, not at
        // construction. A session that never reaches those has none of these facts.
        provider_cli_version: None,
        provider_capabilities: Vec::new(),
        thinking_tokens: None,
        service_tier: None,
        cache_creation_1h_tokens: None,
        cache_creation_5m_tokens: None,
        permission_denial_count: None,
        subagent_stats_json: None,
        queued_turn_count: None,
        terminal_reason: None,
        provider_model_mismatch: None,
    }
}
