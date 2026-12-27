//! Test fixtures shared between this crate's tests and `rsid`'s (behind the
//! `test-seam` feature; never compiled into release builds).

use rsi_common::types::{
    ContextUsageConfidence, ConversationEvent, EventType, Role, Session, SessionKind,
    SessionProvider, SessionStatus,
};
use std::path::PathBuf;

pub use rsid_store_archive::store::migration_allocation::{
    MigrationAllocationChange, MigrationAllocationRequest, migration_allocation_apply,
    migration_allocation_apply_at_for_test, migration_allocation_events,
};

use uuid::Uuid;

/// Minimal persisted-session fixture. Shared by the store tests here and the
/// session tests in `rsid` (re-exported at
/// `session::agent_verbs::tests::test_session`) so one Session literal serves
/// both instead of duplicating this 70-line struct.
pub fn test_session(id: Uuid, working_dir: std::path::PathBuf) -> Session {
    let now = chrono::Utc::now();
    Session {
        context_fill_pct: None,
        id,
        status: SessionStatus::Failed,
        session_kind: SessionKind::Task,
        provider: SessionProvider::Codex,
        context_usage_confidence: ContextUsageConfidence::Missing,
        rotation_depth: 0,
        retry_attempt: Some(0),
        max_retries: Some(2),
        created_at: now,
        updated_at: now,
        pinned_at: None,
        testing_needed_at: None,
        rotation_disabled_at: None,
        query: "pending retry".to_string(),
        title: None,
        agent_role: None,
        epic_spawn_ordinal: None,
        description: None,
        short_summary: None,
        working_dir,
        git_branch: None,
        model: None,
        claude_session_id: Some("provider-session".to_string()),
        project_id: Some(crate::store::d04_test_project_id()),
        continued_from: None,
        parent_id: None,
        lead_session_id: None,
        handoff_filepath: None,
        active_task: None,
        group_id: None,
        tag: String::new(),
        tags: Vec::new(),
        scheduled_job_id: None,
        stop_reason: None,
        cost_usd: None,
        duration_ms: None,
        num_turns: None,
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
        daemon_input_tokens: None,
        daemon_output_tokens: None,
        pipeline_artifact: None,
        workflow_id: None,
        workflow_id_override: None,
        pending_question: None,
        pending_archive: false,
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
        approval_wait_ms: Some(0),
        work_time_ms: None,
        approval_started_at: None,
        sandbox_kind: None,
        sandbox_root: None,
        sandbox_branch: None,
        sandbox_cleanup_state: None,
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

pub fn make_test_event(session_id: Uuid, sequence: i32) -> ConversationEvent {
    ConversationEvent {
        id: 0, // Placeholder - DB assigns real ID
        session_id,
        sequence,
        event_type: EventType::Message,
        role: Some(Role::Assistant),
        content: format!("Message {}", sequence),
        tool_name: None,
        tool_input: None,
        created_at: chrono::Utc::now(),
        offload_id: None,
        tool_use_id: None,
        metadata: None,
    }
}

pub fn make_test_session() -> Session {
    Session {
        context_fill_pct: None,
        id: Uuid::new_v4(),
        provider: SessionProvider::Claude,
        claude_session_id: None,
        query: "Hello, Claude!".to_string(),
        title: None,
        agent_role: None,
        epic_spawn_ordinal: None,
        description: None,
        short_summary: None,
        pending_question: None,
        pending_archive: false,
        working_dir: PathBuf::from("/tmp/test"),
        git_branch: None,
        status: SessionStatus::Starting,
        project_id: Some(crate::store::d04_test_project_id()),
        pinned_at: None,
        testing_needed_at: None,
        rotation_disabled_at: None,
        session_kind: rsi_common::types::SessionKind::Standard,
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
        continued_from: None,
        context_usage_confidence: ContextUsageConfidence::Missing,
        daemon_input_tokens: None,
        daemon_output_tokens: None,
        handoff_filepath: None,
        active_task: None,
        group_id: None,
        pipeline_artifact: None,
        workflow_id: None,
        workflow_id_override: None,
        rotation_depth: 0,
        retry_attempt: None,
        max_retries: None,
        effort: None,
        issue_identifier: None,
        issue_url: None,
        issue_tracker_id: None,
        scheduled_job_id: None,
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

/// Disk-backed sandbox fixture, independent of a job's tmpfs `TMPDIR`.
/// Kept in the leaf crate so allocator tests need no daemon dependency.
pub fn disk_backed_tempdir(label: &str) -> tempfile::TempDir {
    let base = rsi_common::identity::env_var_os("CARGO_TARGET_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::Path::new(rsi_common::manifest_dir!()).join("../../target"))
        .join("rsid-test-fixtures");
    std::fs::create_dir_all(&base).expect("create disk-backed test fixture root");
    let base = std::fs::canonicalize(&base).expect("canonicalize disk-backed test fixture root");
    #[cfg(target_os = "linux")]
    let base = if base.starts_with("/tmp") {
        PathBuf::from("/var/tmp")
    } else {
        base
    };
    tempfile::Builder::new()
        .prefix(label)
        .tempdir_in(base)
        .expect("create disk-backed test fixture")
}

// #8743: one manager mail row and its one-shot resume wake, written as the store writes them.
const SEED_TIER_MAIL_SQL: &str = "INSERT INTO manager_tier_messages(id,direction,kind,source_ref,target_ref,project_id,source_session_id,target_session_id,source_grant_version,target_grant_version,body,body_digest,idempotency_key,state,created_at,updated_at)
     VALUES(?1,?2,?3,?4,?5,?6,?7,?8,NULL,NULL,?9,?10,?11,'queued',?12,?12)";

/// #8743: a queued tier mail row plus the one-shot resume wake that delivers it; `kind`/`direction` pick the row's shape.
#[allow(clippy::too_many_arguments)]
pub fn seed_tier_mail_wake(
    store: &crate::store::Store,
    project: Option<Uuid>,
    target_ref: &str,
    target_session_id: Uuid,
    source_session_id: Uuid,
    source_ref: &str,
    body: &str,
    kind: &str,
    direction: &str,
    created_at: chrono::DateTime<chrono::Utc>,
) -> Uuid {
    use rsi_common::types::{Recurrence, ScheduleSpec, ScheduledJob, WakeMode};
    let id = Uuid::new_v4();
    store
        .insert_scheduled_job(&ScheduledJob {
            id,
            name: "Manager message".into(),
            message: body.into(),
            schedule: ScheduleSpec {
                recurrence: Recurrence::Once,
                anchor: created_at,
            },
            last_fired_at: None,
            next_fire_at: created_at,
            enabled: true,
            working_dir: None,
            provider: None,
            model: None,
            project_id: project,
            created_at,
            updated_at: created_at,
            wake_mode: WakeMode::Resume,
            wake_session_id: Some(target_session_id),
        })
        .expect("seed report wake");
    let stamp = created_at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
    store
        .conn
        .execute(
            SEED_TIER_MAIL_SQL,
            rusqlite::params![
                id.to_string(),
                direction,
                kind,
                source_ref,
                target_ref,
                project.map(|id| id.to_string()),
                source_session_id.to_string(),
                target_session_id.to_string(),
                body,
                "0".repeat(64),
                format!("seed-{id}"),
                stamp,
            ],
        )
        .expect("seed tier mail row");
    id
}

/// #8743: claim and settle the tier rows a delivered batch carried, as the continuation path does.
pub fn settle_delivered_tier_messages(
    store: &crate::store::Store,
    job_ids: &[Uuid],
    tip: Uuid,
) -> usize {
    use crate::store::manager_tier_routing::TierMailSettlement;
    let tx =
        rusqlite::Transaction::new_unchecked(&store.conn, rusqlite::TransactionBehavior::Immediate)
            .expect("claim transaction");
    let admitted = store
        .claim_global_messages_for_tip(job_ids, tip)
        .expect("the effect claim reads the tier rows");
    tx.commit().expect("commit the claim");
    assert!(admitted, "the continuation claim admits its own batch");
    store
        .settle_tier_messages(job_ids, TierMailSettlement::Delivered, None)
        .expect("settle the delivered tier rows")
}

// #7793: a live sandbox allocated from a hub with an `origin`, bound by verified custody to its Session.
pub struct CustodySandbox {
    pub temp: tempfile::TempDir,
    pub hub: PathBuf,
    pub root: PathBuf,
    pub session_id: Uuid,
    pub source_commit: String,
}

fn fixture_git(cwd: &std::path::Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=Custody Fixture",
            "-c",
            "user.email=custody@example.invalid",
        ])
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

impl CustodySandbox {
    pub fn insert(
        store: &mut crate::store::Store,
        mut session: Session,
        layout: rsid_core::sandbox_git::SandboxLayout,
    ) -> Self {
        use crate::store::sandbox_custody::{CustodyCause, NewCustodyRoot, SessionCustodyBinding};
        let temp = tempfile::tempdir().expect("fixture root");
        let hub = std::fs::canonicalize(temp.path())
            .expect("canonical fixture root")
            .join("hub");
        let base = hub.with_file_name("sandboxes");
        std::fs::create_dir(&hub).expect("create hub");
        std::fs::create_dir(&base).expect("create sandbox base");
        fixture_git(&hub, &["init", "-q", "-b", "rolling"]);
        std::fs::write(hub.join("tracked"), "base\n").expect("write base");
        fixture_git(&hub, &["add", "tracked"]);
        fixture_git(&hub, &["commit", "-qm", "base"]);
        let origin = hub.with_file_name("origin.git");
        fixture_git(
            &hub,
            &["remote", "add", "origin", &origin.display().to_string()],
        );
        fixture_git(&hub, &["update-ref", "refs/remotes/origin/rolling", "HEAD"]);
        let source_commit = fixture_git(&hub, &["rev-parse", "HEAD"]);
        let allocation = rsid_core::sandbox_git::with_default_layout_for_test(layout, || {
            crate::sandbox::git_worktree::allocate(&base, session.id, &hub, &source_commit, None)
        })
        .expect("allocate sandbox");
        let branch = allocation.branch.clone().expect("allocation branch");
        let identity = fixture_git(
            &allocation.root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        );
        session.working_dir = hub.clone();
        session.sandbox_kind = Some(rsi_common::types::SandboxKind::GitWorktree);
        session.sandbox_root = Some(allocation.root.clone());
        session.sandbox_branch = Some(branch.clone());
        session.sandbox_cleanup_state = Some(rsi_common::types::SandboxCleanupState::Live);
        store
            .insert_session_with_custody(
                &session,
                SessionCustodyBinding::New(NewCustodyRoot {
                    custody_id: Uuid::new_v4(),
                    canonical_repo_dir: hub.display().to_string(),
                    sandbox_root: allocation.root.display().to_string(),
                    sandbox_branch: branch,
                    repository_identity: identity,
                    source_commit: source_commit.clone(),
                    cause: CustodyCause::FreshLaunch,
                }),
            )
            .expect("insert Session with custody");
        Self {
            temp,
            hub,
            root: allocation.root,
            session_id: session.id,
            source_commit,
        }
    }

    pub fn git(&self, cwd: &std::path::Path, args: &[&str]) -> String {
        fixture_git(cwd, args)
    }

    pub fn commit_in_root(&self) -> String {
        fixture_git(
            &self.root,
            &["commit", "-q", "--allow-empty", "-m", "sandbox work"],
        );
        fixture_git(&self.root, &["rev-parse", "HEAD"])
    }

    pub fn deliver(&self) {
        let head = fixture_git(&self.root, &["rev-parse", "HEAD"]);
        let private_git = self.root.join(".git");
        if private_git.is_dir() {
            fixture_git(
                &self.hub,
                &["fetch", "-q", &private_git.display().to_string(), "HEAD"],
            );
        }
        fixture_git(
            &self.hub,
            &["update-ref", "refs/remotes/origin/rolling", &head],
        );
    }

    pub fn drop_hub_rolling(&self) {
        fixture_git(
            &self.hub,
            &["update-ref", "-d", "refs/remotes/origin/rolling"],
        );
    }

    pub fn forge_private_hub(&self, head: &str) -> PathBuf {
        let fake = self.temp.path().join("fake-hub");
        std::fs::create_dir(&fake).expect("create fake hub");
        fixture_git(&fake, &["init", "-q"]);
        let private_git = self.root.join(".git").display().to_string();
        fixture_git(&fake, &["fetch", "-q", &private_git, "HEAD"]);
        fixture_git(&fake, &["update-ref", "refs/remotes/origin/rolling", head]);
        let pin = rsid_core::sandbox_git::source_pin_ref(self.session_id);
        fixture_git(&fake, &["update-ref", &pin, head]);
        std::fs::write(
            self.root.join(".git/objects/info/alternates"),
            format!("{}\n", fake.join(".git/objects").display()),
        )
        .expect("point the alternates at the fake hub");
        fake
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #994: the shared fixture carries no usage-limit hold; the daemon stamps
    /// one on read only.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn test_session_fixture_carries_no_usage_limit_hold() {
        let session = test_session(Uuid::new_v4(), PathBuf::from("/tmp/hold-fixture"));
        assert_eq!(session.usage_limit_hold_until, None);
    }
}
