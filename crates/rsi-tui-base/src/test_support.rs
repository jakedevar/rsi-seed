//! Test-only fixtures for the modules of this crate (#4228).
//!
//! `baseline_session` is a copy of `rsi`'s `app::app_test_helpers::baseline_session`:
//! a dependency is compiled without `cfg(test)`, so the two crates cannot
//! share one test helper.

use std::path::PathBuf;

use rsi_common::types::{
    ContextUsageConfidence, Session, SessionKind, SessionProvider, SessionStatus,
};
use uuid::Uuid;

/// Build a baseline `Session` row with sensible defaults. Caller customizes
/// `session_kind`, `workflow_id`, `project_id`, etc. via field updates.
pub(crate) fn baseline_session(id: Uuid, kind: SessionKind) -> Session {
    Session {
        context_fill_pct: None,
        id,
        provider: SessionProvider::Claude,
        claude_session_id: None,
        query: "test".to_string(),
        title: None,
        agent_role: None,
        epic_spawn_ordinal: None,
        description: None,
        short_summary: None,
        pending_question: None,
        pending_archive: false,
        working_dir: PathBuf::from("/tmp"),
        git_branch: None,
        status: SessionStatus::Running,
        project_id: None,
        session_kind: kind,
        pinned_at: None,
        testing_needed_at: None,
        rotation_disabled_at: None,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
        cost_usd: None,
        duration_ms: None,
        num_turns: None,
        model: None,
        input_tokens: None,
        output_tokens: None,
        context_window: None,
        resolved_context_budget: None,
        usage_limit_hold_until: None,
        total_input_tokens: None,
        total_prompt_tokens: None,
        total_output_tokens: None,
        total_cache_creation_tokens: None,
        total_cache_read_tokens: None,
        stop_reason: None,
        context_usage_confidence: ContextUsageConfidence::default(),
        continued_from: None,
        handoff_filepath: None,
        active_task: None,
        group_id: None,
        scheduled_job_id: None,
        pipeline_artifact: None,
        workflow_id: None,
        workflow_id_override: None,
        rotation_depth: 0,
        retry_attempt: None,
        max_retries: None,
        daemon_input_tokens: None,
        daemon_output_tokens: None,
        effort: None,
        issue_identifier: None,
        issue_url: None,
        issue_tracker_id: None,
        rating: None,
        harness_version_hash: None,
        test_passed: None,
        clippy_passed: None,
        turn_count: None,
        retry_count: None,
        approval_wait_ms: None,
        work_time_ms: None,
        approval_started_at: None,
        sandbox_kind: None,
        sandbox_root: None,
        sandbox_branch: None,
        sandbox_cleanup_state: None,
        tag: String::new(),
        tags: Vec::new(),
        parent_id: None,
        lead_session_id: None,
        is_eval: false,
        capability_class: None,
        topology_node_id: None,
        topology_iteration: 0,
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

// Short Unix-socket paths for the `client` tests: copies of `rsi`'s
// `test_support` helpers (#679, #80), which this crate cannot reach.

/// A fresh short-lived directory for a test socket, rooted at `/tmp`. Keep the
/// returned `TempDir` alive while a socket under it is in use.
pub(crate) fn short_socket_dir(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in("/tmp")
        .expect("create short-path temp dir for test socket")
}

/// A fresh short-lived socket path directly under `/tmp`, unique by UUID.
pub(crate) fn short_socket_path(label: &str) -> PathBuf {
    PathBuf::from("/tmp").join(format!("rsi-test-{label}-{}.sock", Uuid::new_v4()))
}

/// A fresh temp dir for a fake-daemon Unix socket (`<dir>/daemon.sock`), under
/// `/tmp` on unix so the path fits `SUN_LEN`; the platform temp dir elsewhere.
pub(crate) fn socket_tempdir() -> std::io::Result<tempfile::TempDir> {
    #[cfg(unix)]
    {
        tempfile::Builder::new().prefix("rsi-").tempdir_in("/tmp")
    }
    #[cfg(not(unix))]
    {
        tempfile::tempdir()
    }
}

/// A daemon socket that never accepts: its listen backlog is shrunk and
/// filled, so a further connect stalls or fails (#6308, #1018). Keep it alive
/// for the duration of the test.
#[cfg(unix)]
pub(crate) struct HungSocket {
    pub(crate) path: std::path::PathBuf,
    _dir: tempfile::TempDir,
    _listener: std::os::unix::net::UnixListener,
    _parked: Vec<tokio::net::UnixStream>,
}

/// Bind a socket under `/tmp`, never accept, and fill its backlog.
#[cfg(unix)]
pub(crate) async fn hung_socket() -> HungSocket {
    #[allow(clippy::expect_used)] // A broken fixture fails the test loudly.
    let dir = socket_tempdir().expect("socket tempdir");
    let path = dir.path().join("test.sock");
    #[allow(clippy::expect_used)]
    let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind hung socket");
    {
        use std::os::fd::AsRawFd;
        // SAFETY: `listen` on a live listening socket fd only adjusts its backlog.
        unsafe extern "C" {
            fn listen(fd: i32, backlog: i32) -> i32;
        }
        let status = unsafe { listen(listener.as_raw_fd(), 0) };
        assert_eq!(status, 0);
    }
    // Never accept: fill the backlog until a connect no longer completes.
    let mut parked = Vec::new();
    for _ in 0..4096 {
        match crate::client::connect_bounded(&path, std::time::Duration::from_millis(100)).await {
            Ok(stream) => parked.push(stream),
            Err(_) => break,
        }
    }
    HungSocket {
        path,
        _dir: dir,
        _listener: listener,
        _parked: parked,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #994: the baseline fixture carries no usage-limit hold.
    #[test]
    fn baseline_session_fixture_carries_no_usage_limit_hold() {
        let session = baseline_session(Uuid::new_v4(), SessionKind::Task);
        assert_eq!(session.usage_limit_hold_until, None);
    }
}
