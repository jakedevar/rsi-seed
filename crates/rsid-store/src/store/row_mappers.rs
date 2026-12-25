pub use rsid_config::row_mappers::*;
pub use rsid_config::store_support::issue_rows::{
    IssueRow, dep_from_row, issue_event_from_row, map_issue_row, parse_timestamp,
};
pub(crate) const SESSION_COLUMNS: &str = "id, claude_session_id, query, working_dir, status, project_id, \
    pinned_at, created_at, updated_at, cost_usd, duration_ms, num_turns, model, input_tokens, \
    output_tokens, context_window, total_input_tokens, total_output_tokens, \
    total_cache_creation_tokens, total_cache_read_tokens, total_prompt_tokens, stop_reason, session_kind, \
    continued_from, provider, handoff_filepath, rotation_depth, daemon_input_tokens, \
    daemon_output_tokens, title, description, pipeline_artifact, workflow_id, git_branch, active_task, group_id, \
    pending_archive, testing_needed_at, rotation_disabled_at, effort, retry_attempt, max_retries, \
    issue_identifier, issue_url, issue_tracker_id, scheduled_job_id, \
    rating, harness_version_hash, test_passed, clippy_passed, turn_count, retry_count, \
    sandbox_kind, sandbox_root, sandbox_branch, sandbox_cleanup_state, parent_id, \
    approval_wait_ms, lead_session_id, is_eval, capability_class, \
    topology_node_id, topology_iteration, pending_question_json, work_time_ms, \
    provider_cli_version, provider_capabilities, thinking_tokens, service_tier, \
    cache_creation_1h_tokens, cache_creation_5m_tokens, permission_denial_count, \
    subagent_stats_json, queued_turn_count, terminal_reason, \
    context_window_source, context_window_source_version, context_window_source_digest, \
    context_window_observed_at, context_window_configured_tokens, agent_role, epic_spawn_ordinal, \
    provider_model_mismatch_json";

/// Number of columns `SESSION_COLUMNS` selects, and therefore the number
/// `map_session_row` consumes.
///
/// A query that appends its own columns after `SESSION_COLUMNS` must index them
/// from this constant, never from a hardcoded literal. V99 added ten session
/// columns and silently shifted every such trailing index by ten; the resulting
/// failure surfaced far away as `sandbox_custody:persistence_transition_failed`,
/// because a `String` read landed on a nullable INTEGER column. Deriving the
/// offset makes the next column addition a compile-time-stable change instead
/// of a latent one.
pub(crate) const SESSION_COLUMN_COUNT: usize = 83;

#[cfg(test)]
mod tests {
    use super::{session_provider_to_str, str_to_session_provider};
    use rsi_common::types::SessionProvider;

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn test_session_provider_antigravity_string_roundtrip_and_alias() {
        assert_eq!(
            session_provider_to_str(SessionProvider::Antigravity),
            "Antigravity"
        );
        assert_eq!(
            str_to_session_provider("Antigravity").unwrap(),
            SessionProvider::Antigravity
        );
        assert_eq!(
            str_to_session_provider("Gemini").unwrap(),
            SessionProvider::Antigravity
        );
    }
}
