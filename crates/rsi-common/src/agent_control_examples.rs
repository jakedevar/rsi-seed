//! Per-verb minimal example requests and stable refusal codes for the closed
//! agent-control catalog.
//!
//! `AgentGetAuthorityCatalog {"verb": X}` serves both, so one call answers:
//! may I call this, what does a valid call look like, and what does each
//! refusal mean. Both are exhaustive `match`es over [`AgentControlVerbV1`], so
//! a new verb cannot compile without an example and a (possibly empty)
//! refusal list. The example is the schema fixture the tests validate with
//! `validate_params`. Refusals are advertisement only; the daemon stays the
//! authority boundary and a code missing here is still a valid refusal.

use crate::agent_authority_catalog::{
    AUTHORITY_CATALOG_INVALID_REQUEST, AUTHORITY_CATALOG_UNKNOWN_PLAYBOOK_TOPIC,
    AUTHORITY_CATALOG_UNKNOWN_VERB,
};
use crate::agent_control_schema::AgentControlVerbV1;
use crate::agent_coordination::{
    AgentArchiveErrorCodeV1, AgentContinueErrorCodeV1, AgentMessageErrorCodeV1,
};
use crate::agent_deploy::{
    DEPLOY_BINARIES_DIR_NOT_ABSOLUTE, DEPLOY_CAPABILITY_REQUIRED, DEPLOY_EXECUTE_REQUIRED,
    DEPLOY_HOTFIX_REASON_INVALID, DEPLOY_IN_PROGRESS, DEPLOY_KEY_CONFLICT, DEPLOY_NEEDS_SUPERVISOR,
    DEPLOY_NOT_AUTHORIZED, DEPLOY_SHA_INVALID, DEPLOY_SHA_MISMATCH, DEPLOY_SHA_NOT_QA_GREEN,
    DEPLOY_TARGET_MISMATCH,
};
use crate::agent_jobs::{
    BENCH_CONFIG_INVALID, BENCH_CONFIG_UNCOMMITTED, BENCH_DISABLED, BENCH_DOCKER_HOST_NOT_ALLOWED,
    BENCH_LAPTOP_HOST_MISMATCH, BENCH_MODEL_PRICE_UNKNOWN, BENCH_OVERLAY_INVALID,
    BENCH_OVERLAY_LEAK_AUDIT_FAILED, BENCH_PIN_CHECK_FAILED, BENCH_PREFLIGHT_FAILED,
    BENCH_SPEND_CAP_OFF, JOB_DIR_NOT_ALLOWED, JOB_INVALID_PARAMS, JOB_INVALID_REQUEST,
    JOB_KEY_CONFLICT, JOB_KEY_INVALID, JOB_KIND_NOT_AUTHORIZED, JOB_KIND_UNSUPPORTED,
    JOB_LAUNCH_FAILED, JOB_NAME_INVALID, JOB_NOT_FOUND, JOB_PLATFORM_UNSUPPORTED,
    JOB_PROJECT_ROOT_SANDBOXED, JOB_TOOLCHAIN_MISMATCH,
};
use crate::agent_landing_candidate::{
    CANDIDATE_ADMISSION_TIMEOUT, CANDIDATE_HEAD_MISMATCH, CANDIDATE_INVALID_REQUEST,
    CANDIDATE_JOB_ID_AMBIGUOUS, CANDIDATE_JOB_NOT_GREEN, CANDIDATE_JOB_NOT_TERMINAL,
    CANDIDATE_NEW_FAILURES, CANDIDATE_NO_VERIFICATION_JOB, CANDIDATE_NOT_AUTHORIZED,
    CANDIDATE_NOT_FOUND, CANDIDATE_RECEIPT_MISSING,
};
use crate::agent_projects::{
    PROJECT_ADMIN_UNAVAILABLE, PROJECT_HARNESS_PROTECTED, PROJECT_HAS_LIVE_SESSIONS,
    PROJECT_NAME_TAKEN, PROJECT_NOT_AUTHORIZED, PROJECT_NOT_IN_SCOPE, PROJECT_PATH_INVALID,
    PROJECT_PATH_TAKEN,
};
use crate::agent_provider_status::PROVIDER_STATUS_UNKNOWN_PROVIDER;
use crate::agent_session_events::AGENT_READ_EVENTS_SCOPE_DENIED;
use crate::global_manager::{
    GLOBAL_LAUNCH_NOT_ALLOWED, GLOBAL_MANAGER_IDEMPOTENCY_CONFLICT, GLOBAL_MANAGER_MAILBOX_FULL,
    GLOBAL_MANAGER_NOT_SEAT, GLOBAL_PROJECT_HAS_NO_MANAGER, GLOBAL_PROJECT_NOT_IN_GRANT,
    GLOBAL_REPORT_NOT_AUTHORIZED,
};
use crate::manager_tier_routing::{
    MANAGER_TARGET_NOT_DESCENDANT, MANAGER_TIER_IDEMPOTENCY_CONFLICT, MANAGER_TIER_MAILBOX_FULL,
    MANAGER_TIER_NOT_NODE_SEAT, MANAGER_TIER_TARGET_UNKNOWN, MANAGER_TIER_TARGET_VACANT,
};
use crate::operator_todos::{
    OPERATOR_TODO_CLOSED, OPERATOR_TODO_COMMAND_SECRET, OPERATOR_TODO_EVIDENCE_REQUIRED,
    OPERATOR_TODO_IDEMPOTENCY_CONFLICT, OPERATOR_TODO_INVALID_REQUEST, OPERATOR_TODO_LIMIT,
    OPERATOR_TODO_NOT_AUTHORIZED, OPERATOR_TODO_NOT_FOUND, OPERATOR_TODO_NOT_IN_SCOPE,
    OPERATOR_TODO_OPTIONS_REQUIRED, OPERATOR_TODO_SESSION_LINK_REQUIRED,
    OPERATOR_TODO_TITLE_TOO_LONG,
};
use crate::portfolio_delegation::{
    MANAGER_APPOINTMENT_EPOCH_STALE, MANAGER_CHILD_OPERATOR_GRANTED, MANAGER_DIRECT_REPORT_CAP,
    MANAGER_NODE_NOT_IN_SCOPE, MANAGER_SCOPE_NOT_NARROWED,
};
use crate::portfolio_nodes::{
    MANAGER_ALLOWANCE_EXCEEDED, MANAGER_CAPABILITY_WIDENED, MANAGER_NODE_ROOT_OPERATOR_ONLY,
    MANAGER_NODE_STALE, MANAGER_SCOPE_OVERLAP, PORTFOLIO_IDEMPOTENCY_CONFLICT,
    PORTFOLIO_INVALID_REQUEST,
};
use crate::rolling_queue::{
    QUEUE_DISABLED, QUEUE_DUPLICATE_SOURCE, QUEUE_ENTRY_IN_FLIGHT, QUEUE_ENTRY_NOT_FOUND,
    QUEUE_ENTRY_SETTLED, QUEUE_EXPEDITE_CAP_REACHED, QUEUE_EXPEDITE_NOT_AUTHORIZED,
    QUEUE_EXPEDITE_REASON_INVALID, QUEUE_FILTER_INVALID, QUEUE_FILTER_MATCHES_NO_TESTS,
    QUEUE_GATE_TIMEOUT, QUEUE_INVALID_REQUEST, QUEUE_KEY_INVALID, QUEUE_NOT_AUTHORIZED,
    QUEUE_PROBE_TIMEOUT, QUEUE_REASON_INVALID, QUEUE_REGATE_EXHAUSTED, QUEUE_REVIEW_REQUIRED,
    QUEUE_SOURCE_FETCH_FAILED, QUEUE_SOURCE_INVALID, QUEUE_SOURCE_MISSING,
    QUEUE_SOURCE_SESSION_OUT_OF_SCOPE, QUEUE_SUPERSEDES_NOT_DESCENDANT, QUEUE_TIP_READ_TIMEOUT,
};
use crate::rpc::AgentIssueErrorCodeV1;
use crate::satellite_dispatch::{
    SATELLITE_ENQUEUE_INVALID, SATELLITE_ISSUE_REF_INVALID, SATELLITE_ISSUE_REF_UNAVAILABLE,
    SATELLITE_ISSUE_REFS_TOO_LARGE, SATELLITE_MESSAGE_INVALID, SATELLITE_MESSAGE_KEY_CONFLICT,
    SATELLITE_MESSAGE_KEY_INVALID, SATELLITE_MESSAGE_QUEUE_FULL,
    SATELLITE_REPORT_BINARIES_DIR_NOT_ABSOLUTE, SATELLITE_REPORT_BINARIES_DIR_NOT_ALLOWED,
    SATELLITE_REPORT_BINARIES_DIR_REQUIRED, SATELLITE_REPORT_BINARIES_DIR_UNRESOLVABLE,
    SATELLITE_REPORT_INVALID, SATELLITE_REPORT_NOT_AUTHORIZED, SATELLITE_REPORT_QUEUE_FULL,
    SATELLITE_TARGET_NOT_AUTHORIZED,
};
use crate::standing_directives::{
    STANDING_DIRECTIVE_IDEMPOTENCY_CONFLICT, STANDING_DIRECTIVE_INVALID_REQUEST,
    STANDING_DIRECTIVE_LIMIT, STANDING_DIRECTIVE_NOT_AUTHORIZED, STANDING_DIRECTIVE_NOT_FOUND,
};
use crate::wake_predicate::{
    WAKE_SEAT_DISPLACED, WAKE_WHEN_CAP_REACHED, WAKE_WHEN_EXECUTION_NOT_FOUND,
    WAKE_WHEN_FIELD_MISPLACED, WAKE_WHEN_HEALTH_MANAGER_ONLY, WAKE_WHEN_HOST_NOT_FOUND,
    WAKE_WHEN_ISSUE_NOT_FOUND, WAKE_WHEN_JOB_NOT_FOUND, WAKE_WHEN_PREDICATE_INVALID,
    WAKE_WHEN_QA_GREEN_NOT_AUTHORIZED, WAKE_WHEN_TIMEOUT_INVALID, WAKE_WHEN_TIMING_UNSUPPORTED,
    WAKE_WHEN_TODO_NOT_FOUND,
};
use serde_json::Value;

/// One stable refusal a verb can return and what the caller should do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentControlRefusalV1 {
    pub code: &'static str,
    pub next_action: &'static str,
}

const fn refusal(code: &'static str, next_action: &'static str) -> AgentControlRefusalV1 {
    AgentControlRefusalV1 { code, next_action }
}

impl AgentControlVerbV1 {
    /// One minimal valid example request (the schema fixture): every required
    /// field, placeholder ids, no caller identity.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn example(self) -> Value {
        let verb = self;
        let issue = "5d73c05d-1040-49f7-92ab-0123456789ab";
        match verb {
            AgentControlVerbV1::SpawnChild => serde_json::json!({
                "kind": "Task", "provider": "Codex", "model": null,
                "agent_role": "Reviewer", "query": "inspect", "tags": ["schema"],
                "idempotency_key": "spawn-v1"
            }),
            AgentControlVerbV1::ReserveSuccessor => serde_json::json!({
                "kind": "Task", "query": "continue", "idempotency_key": "successor-v1"
            }),
            AgentControlVerbV1::GetProgress => serde_json::json!({"session_ids": []}),
            AgentControlVerbV1::SendMessage => serde_json::json!({
                "session_id": issue, "message": "done", "idempotency_key": "mail-v1"
            }),
            AgentControlVerbV1::GetStatus => serde_json::json!({}),
            AgentControlVerbV1::Halt => serde_json::json!({ "session_id": issue }),
            AgentControlVerbV1::ContinueChild => serde_json::json!({
                "session_id": issue, "query": "resume stage",
                "expected_tip_session_id": issue, "expected_event_sequence": 7
            }),
            AgentControlVerbV1::ArchiveChild => serde_json::json!({
                "session_id": issue,
                "expected_tip_session_id": issue, "expected_event_sequence": 7
            }),
            AgentControlVerbV1::ScheduleWake => serde_json::json!({
                "message": "continue", "in_seconds": 1, "mode": "resume"
            }),
            AgentControlVerbV1::CancelWake => serde_json::json!({"name": "safety-net"}),
            AgentControlVerbV1::ListWakes => {
                serde_json::json!({"include_disabled": true, "limit": 8})
            }
            AgentControlVerbV1::CreateIssue => serde_json::json!({
                "title": "Follow-up", "idempotency_key": "issue-v1"
            }),
            AgentControlVerbV1::ListIssues => serde_json::json!({"title_contains":"kaizen"}),
            AgentControlVerbV1::GetIssue => serde_json::json!({"issue_id": issue}),
            AgentControlVerbV1::GetConsultResult => serde_json::json!({"consult_id": issue}),
            AgentControlVerbV1::UpdateIssue => serde_json::json!({
                "issue_id": issue, "expected_row_version": 1,
                "idempotency_key": "update-v1", "title": "Revised"
            }),
            AgentControlVerbV1::UpdateIssueStatus => serde_json::json!({
                "issue_id": issue, "status": "Closed", "expected_row_version": 1,
                "idempotency_key": "status-v1",
                "note": "covered_by 0123456789abcdef"
            }),
            AgentControlVerbV1::ArchiveIssue => serde_json::json!({
                "issue_id": issue, "expected_row_version": 1,
                "idempotency_key": "archive-v1"
            }),
            AgentControlVerbV1::RestoreIssue => serde_json::json!({
                "issue_id": issue, "expected_row_version": 1,
                "idempotency_key": "restore-v1"
            }),
            AgentControlVerbV1::ListIssueEvents => serde_json::json!({
                "issue_id": issue, "after_sequence": 0, "limit": 64
            }),
            AgentControlVerbV1::SetIssueDependency => serde_json::json!({
                "display_number": 12, "blocked_by_display_number": 11,
                "action": "add", "idempotency_key": "dep-v1"
            }),
            AgentControlVerbV1::ManagerInspect => serde_json::json!({}),
            AgentControlVerbV1::ManagerUpdate => {
                serde_json::json!({"fence":{"scope_version":1,"policy_version":1},"idempotency_key":"update","change":{"update":"handoff","summary":"Ready","next_actions":[]}})
            }
            AgentControlVerbV1::ManagerLaunchIssueReview => serde_json::json!({
                "issue": 12,
                "kind": "pre_merge",
                "source_commit": "0123456789abcdef0123456789abcdef01234567",
                "launch": {"provider": "Codex", "model": "gpt-6-astra", "effort": "xhigh"},
                "idempotency_key": "review-12-pre-merge"
            }),
            AgentControlVerbV1::SubmitReviewReceipt => serde_json::json!({
                "assignment_id": issue,
                "verdict": "accepted",
                "findings": [],
                "idempotency_key": "review-receipt-v1"
            }),
            AgentControlVerbV1::ManagerControl => {
                serde_json::json!({"fence":{"scope_version":1,"policy_version":1},"idempotency_key":"control","operation":{"action":"create_session","parent_id":issue,"kind":"Task","query":"Build the change.","launch":{"provider":"Claude","model":"claude-sonnet-5-5","effort":"high"},"sandbox_source":{"path":"/home/you/.rsi-seed/sandboxes/your-session-id"}}})
            }
            AgentControlVerbV1::ManagerPrepareControl => {
                serde_json::json!({"operation":{"action":"resume_lead","epic_id":issue,"message":"continue"}})
            }
            AgentControlVerbV1::ManagerCommitPreparedControl => {
                serde_json::json!({"prepared_id":issue,"target_digest":format!("sha256:{}", "a".repeat(64)),"idempotency_key":"commit-prepared"})
            }
            AgentControlVerbV1::ManagerGetAction => {
                serde_json::json!({"operation_id":issue})
            }
            AgentControlVerbV1::ManagerProgress => serde_json::json!({}),
            AgentControlVerbV1::ManagerInbox => serde_json::json!({
                "after_sequence": 0, "limit": 32, "request_id": issue
            }),
            AgentControlVerbV1::ManagerSend => serde_json::json!({
                "epic_id": issue, "message": "Checks passed; no action needed", "idempotency_key": "manager-send-v1", "informational": true
            }),
            AgentControlVerbV1::ManagerReply => serde_json::json!({
                "request_id": issue, "message": "Tests passed", "idempotency_key": "manager-reply-v1", "still_running": true
            }),
            AgentControlVerbV1::ManagerNotify => serde_json::json!({
                "message": "Checks passed", "idempotency_key": "manager-notify-v1"
            }),
            AgentControlVerbV1::ManagerWorkView => serde_json::json!({
                "work_key": null, "after_work_key": "alpha", "limit": 8
            }),
            AgentControlVerbV1::ManagerDelegateNode => serde_json::json!({
                "node_id": null, "parent_node_id": issue,
                "seat_root_session_id": issue,
                "selector": {"mode":"selected","group_ids":[],"epic_ids":[issue]},
                "grant": {"capabilities":[],"allowed_launches":[],"allowance":{
                    "max_created_containers":0,"max_created_sessions":0,
                    "max_active_sessions":4,"max_build_slots":0,"max_disk_gib":0,
                    "provider_limits":[],"max_spend_usd":null},"max_direct_reports":1},
                "policy": crate::harness_manager_v2::ManagerPolicyV2::default(),
                "expected_parent_grant_version":1,"expected_parent_policy_version":1,
                "expected_parent_authority_epoch":1,"expected_node_grant_version":0,
                "idempotency_key":"delegate-v1"
            }),
            AgentControlVerbV1::ManagerEscalate => serde_json::json!({
                "subject_id":issue,"reason":"Sibling scope conflict",
                "route":{"kind":"parent"},
                "expected_source_authority_epoch":1,"expected_source_grant_version":1,
                "expected_target_authority_epoch":1,"expected_target_grant_version":1,
                "expected_target_session_id":issue,"idempotency_key":"escalate-v1"
            }),
            AgentControlVerbV1::ManagerListEscalations => serde_json::json!({}),
            AgentControlVerbV1::GetAuthorityCatalog => {
                serde_json::json!({"verb":"AgentSpawnChild"})
            }
            AgentControlVerbV1::ManagerResolveEscalation => serde_json::json!({
                "escalation_id":issue,"expected_version":1,
                "expected_target_authority_epoch":1,"expected_target_grant_version":1,
                "expected_target_session_id":issue,"ruling":"Proceed",
                "idempotency_key":"resolve-v1"
            }),
            AgentControlVerbV1::TopologyUpsert => serde_json::json!({
                "name": "review-loop", "scope": "epic", "epic_id": issue,
                "definition": {"nodes": [{"id": "a", "kind": "Task", "label": "A"}], "edges": []},
                "expected_revision": null, "validate_only": true, "idempotency_key": "upsert-v1"
            }),
            AgentControlVerbV1::TopologyList => serde_json::json!({
                "scope": "epic", "epic_id": issue, "include_executions": true,
                "cursor": null, "limit": 8
            }),
            AgentControlVerbV1::TopologyGet => serde_json::json!({
                "topology_id": null, "name": "review-loop"
            }),
            AgentControlVerbV1::TopologyExecute => serde_json::json!({
                "topology_id": issue, "expected_digest": format!("sha256:{}", "a".repeat(64)),
                "epic_id": issue, "inputs": {}, "base_commit": null, "idempotency_key": "run-v1"
            }),
            AgentControlVerbV1::TopologyGetExecution => serde_json::json!({
                "execution_id": issue, "after_sequence": 0, "limit": 64
            }),
            AgentControlVerbV1::TopologyInterrupt => serde_json::json!({
                "execution_id": issue, "expected_row_version": 2, "idempotency_key": "stop-v1"
            }),
            AgentControlVerbV1::SubmitJob => serde_json::json!({
                "kind": "build", "params": {"command": "check", "workspace": true},
                "name": "check", "idempotency_key": "job-v1"
            }),
            // Use an ID already in the caller's read scope; a citation alone
            // does not authorize it. Compact and full have the same scope.
            AgentControlVerbV1::GetJob => serde_json::json!({"job_id": issue, "fields": "compact"}),
            AgentControlVerbV1::ListJobs => serde_json::json!({"limit": 10}),
            AgentControlVerbV1::CancelJob => serde_json::json!({"job_id": issue}),
            AgentControlVerbV1::EnqueueLandingSource => serde_json::json!({
                "source_commit": "0123456789abcdef0123456789abcdef01234567",
                "derive_filters": true, "idempotency_key": "enqueue-v1", "supersedes": issue
            }),
            AgentControlVerbV1::ListRollingQueue => serde_json::json!({
                "state": "queued", "limit": 20
            }),
            AgentControlVerbV1::CancelRollingQueueEntry => serde_json::json!({
                "entry_id": issue, "reason": "superseded by a newer commit"
            }),
            AgentControlVerbV1::SetKnownRedPolicy => serde_json::json!({
                "action": "set_fails_safe", "owner_issue": 9198,
                "test_id": "busy_proc_churn_purges_free_root_and_refuses_cwd_fd_and_mmap_holders_9149",
                "reason": "incomplete holder inventory keeps every root; nothing is deleted"
            }),
            AgentControlVerbV1::CheckLandingCandidate => serde_json::json!({
                "job_id": "a7f23944",
                "source_commit": "0123456789abcdef0123456789abcdef01234567"
            }),
            AgentControlVerbV1::ReadSessionEvents => serde_json::json!({
                "session_id": issue, "after_sequence": 0, "limit": 20,
                "event_types": ["Message"], "max_bytes": 32768,
                "final_message_full": true
            }),
            AgentControlVerbV1::GetProviderStatus => serde_json::json!({"provider": "openrouter"}),
            AgentControlVerbV1::SendSatelliteMessage => serde_json::json!({
                "peer_id": issue, "remote_session_id": issue,
                "message": "status?", "idempotency_key": "sat-msg-v1"
            }),
            AgentControlVerbV1::ReportToHub => serde_json::json!({
                "kind": "result", "text": "RESULT abc123 issue=#1 status=green"
            }),
            AgentControlVerbV1::GetDaemonInfo => serde_json::json!({}),
            AgentControlVerbV1::QueryFailureSignatures => serde_json::json!({
                "test_id": "session::launch::tests::example_test"
            }),
            AgentControlVerbV1::WorkerRoster => serde_json::json!({
                "fields": "summary", "limit": 20
            }),
            AgentControlVerbV1::Codegraph(kind) => {
                use crate::codegraph::NativeCodegraphToolKind as K;
                match kind {
                    K::Status => serde_json::json!({}),
                    K::Search => {
                        serde_json::json!({"read":{"operation":"search","mode":"exact_name","query":"Store"}})
                    }
                    K::Explain => {
                        serde_json::json!({"read":{"operation":"explain","node_id":issue}})
                    }
                    K::Traverse => {
                        serde_json::json!({"read":{"operation":"neighbors","node_id":issue,"direction":"both"}})
                    }
                    K::Diff => serde_json::json!({"read":{"operation":"diff"}}),
                }
            }
            AgentControlVerbV1::GetScorecard => serde_json::json!({"days": 7}),
            AgentControlVerbV1::CreateInitiative => serde_json::json!({
                "title": "Ship the importer",
                "strategy": "Land the importer behind the existing Issue board.",
                "idempotency_key": "initiative-create-importer"
            }),
            AgentControlVerbV1::ListInitiatives => serde_json::json!({}),
            AgentControlVerbV1::DispatchScope => serde_json::json!({"action":"get"}),
            AgentControlVerbV1::DispatchPreview => serde_json::json!({}),
            AgentControlVerbV1::PreviewMcpConnectors => serde_json::json!({
                "provider": "Claude"
            }),
            AgentControlVerbV1::GetSeatMcp => serde_json::json!({}),
            AgentControlVerbV1::PostInitiativeUpdate => serde_json::json!({
                "initiative_id": "00000000-0000-4000-8000-000000000005",
                "health": "at_risk",
                "body": "Two of five Issues landed; the importer slipped a week.",
                "idempotency_key": "initiative-update-2026-w44"
            }),
            AgentControlVerbV1::LinkInitiativeIssue => serde_json::json!({
                "display_number": 42,
                "initiative_id": "00000000-0000-4000-8000-000000000005"
            }),
            AgentControlVerbV1::GlobalOverview => serde_json::json!({}),
            AgentControlVerbV1::ManagerOverview => serde_json::json!({}),
            AgentControlVerbV1::CreateProject => serde_json::json!({
                "name": "Demo", "path": "/home/operator/code/demo"
            }),
            AgentControlVerbV1::UpdateProject => serde_json::json!({
                "project_id": issue, "name": "Demo renamed"
            }),
            AgentControlVerbV1::ListSourceWorktreeCohorts => serde_json::json!({}),
            AgentControlVerbV1::AuditSourceWorktreeCohort => {
                serde_json::json!({"repository_identity": "repo:example", "fields": "summary"})
            }
            AgentControlVerbV1::ApplySourceWorktreeCohort => {
                let digest = format!("sha256:{}", "a".repeat(64));
                serde_json::json!({"repository_identity": "repo:example", "plan_digest": digest,
                    "authorization": format!("APPLY repo:example {digest}"), "idempotency_key": "settlement:example"})
            }
            AgentControlVerbV1::GetSourceWorktreeSettlementRun => {
                serde_json::json!({"run_id": "00000000-0000-4000-8000-000000000007", "limit": 50})
            }
            AgentControlVerbV1::OperatorTodoUpsert => serde_json::json!({
                "todo_key": "codex-login", "title": "Log in to Codex on the laptop",
                "how": "Owner: hub PM\nTrigger: the Codex login on the laptop expired\nWhy: Codex reviews cannot start\nOptions:\n- A (pick): log in now (codex login)\n- B: leave Codex paused\nBlocks: the Codex review lane\nThen:\n- A: reviews resume\n- B: reviews move to Claude",
                "commands": ["codex login"], "link": "issue:#1747", "priority": 2,
                "idempotency_key": "operator-todo-codex-login-1"
            }),
            AgentControlVerbV1::OperatorTodoClose => serde_json::json!({
                "todo_key": "codex-login", "status": "done", "observed": true,
                "evidence": "[observed] codex login status reports a signed-in account",
                "idempotency_key": "operator-todo-codex-login-close-1"
            }),
            AgentControlVerbV1::OperatorTodoList => serde_json::json!({}),
            AgentControlVerbV1::StandingDirective => serde_json::json!({
                "action": "set", "scope": format!("project:{issue}"),
                "text": "Overnight: keep the hub and the laptop busy; escalate only real gates; send ONE morning summary.",
                "provenance": "operator, 2026-10-15 07:35Z, relayed by the global manager",
                "expires_in_secs": 28800,
                "idempotency_key": "standing-directive-overnight-1"
            }),
            AgentControlVerbV1::TopologyVariant => serde_json::json!({
                "action": "propose", "name": "xp-implement-medium",
                "parent_starter": "issue-pipeline-reviewed",
                "patch": {"shape": "params", "nodes": [{"node": "implement", "effort": "medium"}]}
            }),
            AgentControlVerbV1::TopologyExperiment => serde_json::json!({
                "action": "create",
                "config": {
                    "name": "aa ordinary", "kind": "aa", "parent_starter": "issue-pipeline",
                    "issue_class": "ordinary",
                    "arms": [
                        {"arm": "control", "role": "control", "weight_bp": 5000},
                        {"arm": "twin", "role": "variant",
                         "digest": format!("sha256:{}", "a".repeat(64)), "weight_bp": 5000}
                    ],
                    "max_share_bp": 3000, "min_per_arm": 20, "max_per_arm": 20
                }
            }),
            AgentControlVerbV1::GlobalSend => serde_json::json!({
                "project_id": issue, "message": "Land #872 and report back.",
                "idempotency_key": "gm-rsi-route-1"
            }),
            AgentControlVerbV1::GlobalAppointManager => serde_json::json!({
                "project_id": issue,
                "launch": {"provider": "Claude", "model": "claude-opus-5-5", "effort": "high"},
                "query": "You are the project manager of this project. Call AgentGetAuthorityCatalog {} first.",
                "idempotency_key": "gm-rsi-appoint-1"
            }),
            AgentControlVerbV1::ReportToGlobal => serde_json::json!({
                "message": "Landed #872 on rolling.\nOperator: none\nNext:\n- start #873",
                "idempotency_key": "pm-report-1"
            }),
            AgentControlVerbV1::ReportUp => serde_json::json!({
                "message": "Landed #1238 on rolling.\nOperator: none\nChanged:\n- reports route up N levels\nNext:\n- start #1239\nDetail:\nqueue entry and gate log on #1238",
                "idempotency_key": "report-up-1"
            }),
            AgentControlVerbV1::SendDown => serde_json::json!({
                "target": {"kind": "project", "project_id": issue},
                "message": "Land #1238 and report back with AgentReportUp.",
                "idempotency_key": "send-down-1"
            }),
            AgentControlVerbV1::ManagerAppointChild => serde_json::json!({
                "target": {"kind": "project", "project_id": issue},
                "launch": {"provider": "Claude", "model": "claude-opus-5-5", "effort": "high"},
                "query": "You are the project manager of this project. Call AgentGetAuthorityCatalog {} first.",
                "idempotency_key": "node-appoint-pm-1"
            }),
            AgentControlVerbV1::ManagerRevokeChild => serde_json::json!({
                "node_id": issue, "expected_grant_version": 7,
                "idempotency_key": "node-revoke-child-1"
            }),
            AgentControlVerbV1::PushSatelliteManagerPolicy => serde_json::json!({
                "peer_id": issue, "remote_session_id": issue, "expected_scope_version": 1,
                "expected_policy_version": 1, "idempotency_key": "sat-policy-1",
                "policy": {"allowed_launches": [{"provider": "Claude", "model": "claude-sonnet-4-6"}],
                    "max_created_sessions": 4, "created_sessions_window_hours": 24, "max_active_sessions": 2, "provider_limits": []}
            }),
            AgentControlVerbV1::ReseatSatelliteManager => serde_json::json!({
                "peer_id": issue, "remote_session_id": issue, "provider": "Claude",
                "model": "claude-sonnet-5-5", "reason": "codex login expired (401)",
                "provider_unavailable": false
            }),
            AgentControlVerbV1::RequestDeploy => serde_json::json!({
                "sha": "0123456789abcdef0123456789abcdef01234567",
                "binaries_dir": "/tmp/bin", "idempotency_key": "deploy-v1"
            }),
            AgentControlVerbV1::PublishSource => serde_json::json!({}),
            AgentControlVerbV1::PromoteMain => serde_json::json!({
                "sha": "0123456789abcdef0123456789abcdef01234567",
                "reason": "rolling has been QA-green on both hosts for twelve hours",
                "idempotency_key": issue, "soak_hours": 12, "hosts": ["hub", "2f0a5c6e-7a41-4c1e-9d53-0123456789ab"]
            }),
            AgentControlVerbV1::PublishCanvas => serde_json::json!({
                "idempotency_key":"5d73c05d-1040-49f7-92ab-0123456789ab",
                "title":"Example Canvas", "kind":"html", "content":"<!doctype html><title>Example</title>"
            }),
            AgentControlVerbV1::SwitchHostPreset => {
                serde_json::json!({"action":"apply","name":"day/shared"})
            }
            AgentControlVerbV1::TopologyResolveAttempt => serde_json::json!({
                "execution_id": issue, "attempt_id": issue, "action": "discard",
                "expected_row_version": 3, "idempotency_key": "discard-v1",
                "confirm_preserved_commit": "0123456789abcdef0123456789abcdef01234567"
            }),
        }
    }
}

// Typed families shared by several verbs.

/// #1235: a `project_id` outside every manager arm of the caller.
const MANAGER_PROJECT_NOT_IN_SCOPE: AgentControlRefusalV1 = refusal(
    crate::global_manager::MANAGER_PROJECT_NOT_IN_SCOPE,
    "name a project in your global grant, or omit project_id for your own project",
);

// #8824: shared by every verb that queues tier mail to a seat.
const TARGET_UNWAKEABLE: AgentControlRefusalV1 = refusal(
    crate::manager_tier_routing::MANAGER_TARGET_UNWAKEABLE,
    "the code continues with the launch gate's reason (only its code for upward mail): re-seat or re-grant the idle target (from below, wait for the operator or a higher tier to), then send again",
);

/// #5435: the refusals every initiative verb shares, then its extras.
macro_rules! initiative_refusals {
    ($($extra:expr),* $(,)?) => {
        &[
        MANAGER_PROJECT_NOT_IN_SCOPE,
        refusal(
            crate::initiatives::INITIATIVE_INVALID_REQUEST,
            "correct the request fields (see the schema bounds) and retry",
        ),
        refusal(
            crate::initiatives::INITIATIVE_NOT_FOUND,
            "list the initiatives of your project with AgentListInitiatives and use one of their ids",
        ),
        refusal(
            AgentIssueErrorCodeV1::AuthorityDenied.as_str(),
            "only the owning-Epic lead or the appointed manager of the project (or a portfolio seat inside its grant) coordinates its initiatives",
        ),
        $($extra),*
        ]
    };
}

pub const ISSUE_AUTHORITY_DENIED_ACTION: &str = "Ask the owning Epic's lead for help. A pipeline node can read its input Issue and the same-project Issues cited by `#N` or `#A-#B` in its current body or eligible handoffs. Access ends when the attempt or execution settles. Uncited and foreign Issues are refused. A live pipeline node may send only a handoff on its input Issue. Cited Issues are read-only. With AgentGetIssue, launch-bound workers can also read their review Issues and Issues selected by the launch. A live launch binding also allows a body append on the bound Issue. For another Issue or a missing number, find it with AgentListIssues title_contains or name it in your handoff for your manager.";

/// The refusals every Issue verb shares, then any verb-specific extras.
macro_rules! issue_refusals {
    ($($extra:expr),* $(,)?) => {
        &[
        MANAGER_PROJECT_NOT_IN_SCOPE,
        refusal(
            AgentIssueErrorCodeV1::InvalidRequest.as_str(),
            "correct the request fields and retry",
        ),
        refusal(
            AgentIssueErrorCodeV1::AuthorityDenied.as_str(),
            ISSUE_AUTHORITY_DENIED_ACTION,
        ),
        refusal(
            AgentIssueErrorCodeV1::NotFoundInScope.as_str(),
            "verify the Issue id from the current owning Epic project",
        ),
        refusal(
            AgentIssueErrorCodeV1::IdempotencyConflict.as_str(),
            "retry the original semantic request or choose a new idempotency_key",
        ),
        refusal(
            AgentIssueErrorCodeV1::StaleVersion.as_str(),
            "refresh the Issue and retry with its row_version",
        ),
        refusal(
            AgentIssueErrorCodeV1::NoSemanticChange.as_str(),
            "make a semantic change before retrying",
        ),
        refusal(
            AgentIssueErrorCodeV1::InvalidTransition.as_str(),
            "AgentUpdateIssue edits only Open or InProgress Issues (a live bound worker's own handoff excepted): for a Closed or Cancelled Issue file a follow-up with AgentCreateIssue, or reopen it with AgentUpdateIssueStatus Open only when the work really resumes; AgentUpdateIssueStatus moves Open or InProgress to any other status and Closed or Cancelled only back to Open",
        ),
        refusal(
            AgentIssueErrorCodeV1::Archived.as_str(),
            "restore the Issue before updating it",
        ),
        refusal(
            AgentIssueErrorCodeV1::NotArchived.as_str(),
            "archive the terminal Issue before restoring it",
        ),
        refusal(
            AgentIssueErrorCodeV1::StorageFailure.as_str(),
            "retry later; the Issue mutation did not commit",
        ),
            $($extra),*
        ]
    };
}

const ISSUE_REFUSALS: &[AgentControlRefusalV1] = issue_refusals!();

const CREATE_ISSUE_REFUSALS: &[AgentControlRefusalV1] = issue_refusals!(refusal(
    crate::types::Project::HOME_ISSUE_REFUSED,
    "the home project holds no Issues; file one Issue in each affected granted project with AgentCreateIssue using project_id and tie them together with a shared label",
));

const DEPENDENCY_REFUSALS: &[AgentControlRefusalV1] = &[
    MANAGER_PROJECT_NOT_IN_SCOPE,
    refusal(
        AgentIssueErrorCodeV1::InvalidRequest.as_str(),
        "name the blocked Issue and a different blocker, each by exactly one of its id and display number",
    ),
    refusal(
        AgentIssueErrorCodeV1::AuthorityDenied.as_str(),
        "only the appointed manager with issue-coordinate authority, or a covering portfolio seat, changes dependency edges; report the needed edge to your manager",
    ),
    refusal(
        AgentIssueErrorCodeV1::NotFoundInScope.as_str(),
        "both Issues must belong to the one target project; verify them with AgentGetIssue",
    ),
    refusal(
        AgentIssueErrorCodeV1::IdempotencyConflict.as_str(),
        "retry the original semantic request or choose a new idempotency_key",
    ),
    refusal(
        AgentIssueErrorCodeV1::Archived.as_str(),
        "restore the blocked Issue before changing its edges",
    ),
    refusal(
        AgentIssueErrorCodeV1::DependencyCycle.as_str(),
        "the named blocker already depends on this Issue; read blocked_by and blocks with AgentGetIssue and remove the opposite edge first",
    ),
    refusal(
        AgentIssueErrorCodeV1::StorageFailure.as_str(),
        "retry later; the Issue mutation did not commit",
    ),
];

/// `AgentUpdateIssue` also serves an Issue-bound worker's handoff (#1750) or body append (#1284):
/// each way that arm can refuse is its own code (#1545).
const UPDATE_ISSUE_REFUSALS: &[AgentControlRefusalV1] = issue_refusals!(
    refusal(
        "invalid_input",
        "read detail.constraint; handoff cannot be combined with title, body, labels, priority, clear_priority, assignee, clear_assignee or replace_body (the daemon answers invalid_request with validation.class field_conflict): send handoff alone, and the other fields in a separate call with its own idempotency_key (#7951); auto_dispatch is likewise sent alone (#8828)",
    ),
    refusal(
        AgentIssueErrorCodeV1::BoundIssueBindingNotLive.as_str(),
        "your Issue binding ended or was superseded by a later launch of the Issue; report through your parent instead of updating the Issue",
    ),
    refusal(
        AgentIssueErrorCodeV1::BoundIssueWrongIssue.as_str(),
        "a bound worker may update only the Issue it was launched for; omit project_id or name that Issue",
    ),
    refusal(
        AgentIssueErrorCodeV1::BoundIssueFieldNotAllowed.as_str(),
        "send only body (or handoff), expected_row_version and idempotency_key; omit title, labels, priority and assignee",
    ),
    refusal(
        AgentIssueErrorCodeV1::BoundIssueNotAppendOnly.as_str(),
        "send {handoff} alone (no body copy) instead; to append to body, re-read the Issue with AgentGetIssue and send its current body byte for byte followed by your appended text (#1750)",
    ),
    refusal(
        AgentIssueErrorCodeV1::BodyWouldDropTail.as_str(),
        "the new body does not keep the end of the current body (a read cut short?); to add a note send {handoff} alone, or re-read the Issue with AgentGetIssue and resend the whole body, or set replace_body:true to replace it on purpose (#3052)",
    ),
    refusal(
        AgentIssueErrorCodeV1::InvalidFailureSignature.as_str(),
        "fix the rsi-failure-signature block named in diagnostic (JSON with schema_version 1, test_id, matcher, issue, class regression|flake|env|seed) and resend; unchanged blocks are not checked (#3595)",
    ),
);

const UPDATE_ISSUE_STATUS_REFUSALS: &[AgentControlRefusalV1] = issue_refusals!(refusal(
    AgentIssueErrorCodeV1::StatementCheckDecides.as_str(),
    "the Issue is the work on a statement about RSI: only the daemon closes, cancels or reopens it, from the statement's own check, which diagnostic names; make that check true on rolling instead",
),);

const MESSAGE_REFUSALS: &[AgentControlRefusalV1] = &[
    refusal(
        AgentMessageErrorCodeV1::TargetNotAuthorized.as_str(),
        "send only to your own reserved or direct child, or to a child of an Epic you lead",
    ),
    refusal(
        AgentMessageErrorCodeV1::IdempotencyConflict.as_str(),
        "retry with the original target, message, and expiry, or send under a new idempotency key",
    ),
    refusal(
        AgentMessageErrorCodeV1::TargetQueueFull.as_str(),
        "wait for the target to drain its pending mail before sending again",
    ),
    refusal(
        AgentMessageErrorCodeV1::OwnerQueueFull.as_str(),
        "wait for your outstanding mail to settle before sending again",
    ),
    refusal(
        AgentMessageErrorCodeV1::PayloadTooLarge.as_str(),
        "reduce the message to at most 16384 bytes and resend under the same idempotency key",
    ),
    refusal(
        AgentMessageErrorCodeV1::TargetUnknown.as_str(),
        "spawn the child first, then send to the returned child_session_id",
    ),
    refusal(
        AgentMessageErrorCodeV1::ProviderUnsupported.as_str(),
        "this target's provider cannot accept delivered mail; use a different child",
    ),
    refusal(
        AgentMessageErrorCodeV1::TargetTerminal.as_str(),
        "continue the child or target its current live successor before sending",
    ),
];

const CONTINUE_REFUSALS: &[AgentControlRefusalV1] = &[
    refusal(
        AgentContinueErrorCodeV1::InvalidRequest.as_str(),
        "correct the request fields using the AgentContinueChild schema before retrying",
    ),
    refusal(
        AgentContinueErrorCodeV1::TargetNotAuthorized.as_str(),
        "continue only your own direct child, or a child of an Epic you lead",
    ),
    refusal(
        AgentContinueErrorCodeV1::TargetUnknown.as_str(),
        "spawn the child first, then continue the returned child_session_id",
    ),
    refusal(
        AgentContinueErrorCodeV1::SelfContinuationDenied.as_str(),
        "target a child; use AgentScheduleWake with mode resume to continue yourself",
    ),
    refusal(
        AgentContinueErrorCodeV1::StaleContinuation.as_str(),
        "adopt the observed cursor, re-decide whether the continuation still applies, then retry",
    ),
    refusal(
        AgentContinueErrorCodeV1::ProviderUnsupported.as_str(),
        "this target's provider cannot continue under its own session id; spawn a successor instead",
    ),
    refusal(
        AgentContinueErrorCodeV1::ResumeUnavailableTaskUnresolved.as_str(),
        "restore a durable task prompt before retrying",
    ),
    refusal(
        AgentContinueErrorCodeV1::IdempotencyConflict.as_str(),
        "retry with the original request or use a new idempotency_key",
    ),
    refusal(
        AgentContinueErrorCodeV1::RelaunchAbandoned.as_str(),
        "retry with a new idempotency_key",
    ),
    refusal(
        AgentContinueErrorCodeV1::RelaunchInProgress.as_str(),
        "wait for the open relaunch request to settle before making a new decision",
    ),
    refusal(
        AgentContinueErrorCodeV1::DeployDraining.as_str(),
        "a deploy is waiting for its quiet point; retry the same request after it settles (see AgentGetDaemonInfo deploy_drain.release_by)",
    ),
    refusal(
        AgentContinueErrorCodeV1::ContinuationFailed.as_str(),
        "inspect the target with AgentGetProgress before retrying the continuation",
    ),
    refusal(
        "manager_v2_human_or_recovery_owner",
        "a human gate (pending question, pending approval, or an operator pause) holds the session; only the operator can clear an operator pause in the TUI by selecting the session and pressing <Space>hc twice (or running :pause clear twice; the second press confirms within 5s), or downgrade a HARD pause to SOFT with <Space>hs (or :pause soft) so a granted manager with SessionControl in Execute mode can restart it; wait or ask the operator instead of retrying",
    ),
];

const ARCHIVE_REFUSALS: &[AgentControlRefusalV1] = &[
    refusal(
        AgentArchiveErrorCodeV1::InvalidRequest.as_str(),
        "correct the request fields using the AgentArchiveChild schema before retrying",
    ),
    refusal(
        AgentArchiveErrorCodeV1::SelfArchiveDenied.as_str(),
        "target a child; a session cannot archive itself",
    ),
    refusal(
        AgentArchiveErrorCodeV1::TargetUnknown.as_str(),
        "read AgentGetProgress and archive a child_session_id it reports",
    ),
    refusal(
        AgentArchiveErrorCodeV1::TargetNotAuthorized.as_str(),
        "archive only a child of an Epic you currently lead; ask that lead otherwise",
    ),
    refusal(
        AgentArchiveErrorCodeV1::StaleArchive.as_str(),
        "adopt the observed cursor, re-decide whether the archive still applies, then retry",
    ),
    refusal(
        AgentArchiveErrorCodeV1::TargetNotTerminal.as_str(),
        "wait for the child to finish, or halt it, before archiving",
    ),
    refusal(
        AgentArchiveErrorCodeV1::TargetNotLeaf.as_str(),
        "archive a leaf child; containers are operator-managed",
    ),
    refusal(
        AgentArchiveErrorCodeV1::TargetIsLead.as_str(),
        "the target leads a container; lead replacement belongs to the manager",
    ),
    refusal(
        AgentArchiveErrorCodeV1::RecoveryOwnerHeld.as_str(),
        "a human, operator or recovery owner holds the child; leave it for that owner",
    ),
    refusal(
        AgentArchiveErrorCodeV1::LiveContinuation.as_str(),
        "a continuation of the child is live or pending; let it settle before archiving",
    ),
    refusal(
        AgentArchiveErrorCodeV1::ReviewSourceSealed.as_str(),
        "the child authors review work without a verdict; wait for the verdict before archiving",
    ),
    refusal(
        AgentArchiveErrorCodeV1::ArchiveFailed.as_str(),
        "inspect the child with AgentGetProgress before retrying the archive",
    ),
];

const MANAGER_INVALID_REQUEST: AgentControlRefusalV1 = refusal(
    "manager_invalid_request",
    "correct the request fields using the verb's schema; refresh the fence with AgentManagerInspect",
);
const MANAGER_IDEMPOTENCY_CONFLICT: AgentControlRefusalV1 = refusal(
    "manager_idempotency_conflict",
    "replay only identical content under a key; use a new key after a rescope or a changed request",
);
const MANAGER_CAPABILITY_DENIED: AgentControlRefusalV1 = refusal(
    "manager_v2_capability_denied",
    "the operator has not granted this capability; ask the operator, do not retry",
);
const MANAGER_PAUSED: AgentControlRefusalV1 = refusal(
    "manager_v2_paused",
    "the project, Epic or manager is paused; only the operator clears a pause",
);
const MANAGER_INVALID_TEXT: AgentControlRefusalV1 = refusal(
    "manager_v2_invalid_text",
    "a text field is empty/blank, contains a NUL byte, or exceeds its byte limit; the refusal names the field path, byte length sent and maximum: fix or shorten that field to within its maximum and retry",
);
const MANAGER_HUMAN_OR_RECOVERY_OWNER: AgentControlRefusalV1 = refusal(
    "manager_v2_human_or_recovery_owner",
    "a human, operator pause, recovery owner or your own enabled resume wake holds this; retire the wake or wait (for an operator pause, only the operator clears it in the TUI by selecting the session and pressing <Space>hc twice or running :pause clear twice, or downgrades HARD to SOFT with <Space>hs / :pause soft; succeed_manager cancels your own backstops itself and hands your durable obligations on, so only a human or daemon-owned owner holds it)",
);
const MANAGER_SUCCESSION_ROTATION_DISABLED: AgentControlRefusalV1 = refusal(
    "manager_succession_rotation_disabled",
    "the operator setting context_rotation_enabled is off, so succeed_manager refuses a new succession before any successor is queued or reserved and your seat, epoch and wakes stay as they are; an identical-key retry of a succession already queued still returns its stored receipt, and the Overview row keeps that unresolved_operation_id instead of the denial. Otherwise keep working and ask the operator to enable it; Overview shows the same denial (operator_enable_context_rotation); do not cancel wakes",
);
const MANAGER_SUCCESSION_FROZEN_TOO_LARGE: AgentControlRefusalV1 = refusal(
    "manager_succession_payload_too_large",
    "the encoded frozen launch metadata exceeds 65536 UTF-8 bytes; reduce inherited title, description, active_task, tags or other launch metadata and retry. Query/history and telemetry do not consume this budget. No successor, creation charge or action was persisted",
);
const MANAGER_SUCCESSION_HANDOFF_HEAD_CHANGED: AgentControlRefusalV1 = refusal(
    "manager_succession_handoff_head_changed",
    "HEAD must equal source_commit or descend from it with the same regular-file blob at relative_path when no private ref names source_commit. Any seat (with or without a sandbox) may anchor a new handoff at its own private ref without committing to its branch: in your working directory run `git hash-object -w <file>`, `printf '100644 blob <blob>\\t<name>\\n' | git mktree`, `git commit-tree -m handoff <tree>` and `git update-ref --no-deref refs/seed/manager-handoff/<your session id> <commit>`, then pass {source_commit:<commit>, relative_path:<name>, blob_oid:<blob>}. A sandboxed seat may also commit the handoff on its branch and pass that HEAD; a sandboxless seat never commits in the shared root. The successor starts on published `rolling` (falling back to your branch HEAD when anchored off-branch, or source_commit when on-branch) and receives the exact blob; after the queued receipt, commit nothing more and end the turn",
);
const MANAGER_SUCCESSION_MODEL_UNAVAILABLE: AgentControlRefusalV1 = refusal(
    "model_unavailable",
    "succeed_manager names a Codex model the fresh live catalog lacks, so it is refused before any successor is queued and your seat stays as it is; the message lists the available models: retry with one of them. An unreadable or stale catalog never refuses",
);
const HOME_PROJECT_SUCCESSION_REFUSED: AgentControlRefusalV1 = refusal(
    crate::types::Project::HOME_SUCCESSION_REFUSED,
    "you are a portfolio seat in the RSI home project: hand your seat on with AgentManagerAppointChild on your own node and a host-local handoff file; never commit in $HOME",
);

const SPAWN_REFUSALS: &[AgentControlRefusalV1] = &[
    refusal(
        "agent_spawn_rejected:NotLead",
        "only the current lead of the owning Epic may spawn; ask that lead or the manager",
    ),
    refusal(
        "agent_spawn_rejected:EmitterNotLeaf",
        "Group and Epic containers never spawn; spawn from a leaf session",
    ),
    refusal(
        "agent_spawn_rejected:DepthLimitExceeded",
        "the parent chain is too deep; do the work in an existing child or reserve a successor",
    ),
    refusal(
        "agent_spawn_rejected:RateLimited",
        "the Epic's spawn rate limit is hit; wait and retry the same idempotency_key",
    ),
    refusal(
        "agent_spawn_rejected:IllegalChildKind",
        "the kind is not a legal child of an Epic; pick a leaf kind",
    ),
    refusal(
        "agent_spawn_rejected:UnsupportedChildEffort",
        "use an effort inside the selected model's ladder, or omit effort",
    ),
    refusal(
        "agent_spawn_rejected:OrchestrationEscalationDenied",
        "the child's tier or effort exceeds the orchestration guardrail; request a lower tier or effort",
    ),
    refusal(
        "agent_spawn_rejected:ToolPolicyProviderUnsupported",
        "your Harness tool policy is inherited; pick a provider that can enforce it",
    ),
    refusal(
        "agent_spawn_rejected:ProviderProfileRefused",
        "the operator provider profile is aws_only; launch Claude on a Bedrock Claude model id ([<geo>.]anthropic.claude-*)",
    ),
];

const JOB_REFUSALS: &[AgentControlRefusalV1] = &[
    refusal(
        crate::agent_jobs::JOB_SANDBOX_SESSION_LIVE,
        "source_session_id must name a terminal session; wait for it to finish",
    ),
    refusal(
        JOB_INVALID_REQUEST,
        "correct the request fields using the AgentSubmitJob schema and retry",
    ),
    refusal(
        JOB_INVALID_PARAMS,
        "the refusal text is `job_invalid_params: <field>: <fix>`: it names the offending field (a params.* path, source_session_id or worktree) and one fix, so correct that field and retry; see the schema description for the kind; an over-size filter is named by field path (params.filters[i] or params.test_filters[i]), truncated text, byte length and limit",
    ),
    refusal(
        crate::agent_jobs::JOB_TIMEOUT_NOT_AUTHORIZED,
        "ordinary test raises need the manager/Epic lead; QA shard jobs need a live unsuperseded manager Issue-launch binding with explicit qa_lane:true delegation or manager/Epic lead",
    ),
    refusal(
        crate::agent_jobs::JOB_SUBMIT_CUSTODY_BUSY,
        "retryable: no job was created because the sandbox custody lease stayed busy past the daemon's bounded wait; wait retry_after_ms and resend the same request with the same idempotency_key (an accepted job is replayed, never duplicated)",
    ),
    refusal(
        crate::agent_jobs::JOB_QA_LANE_LIMIT,
        "wait for or cancel one of your two running QA shard jobs before submitting another",
    ),
    refusal(
        crate::agent_jobs::JOB_SCOPED_TEST_DAEMON_VERIFIED,
        "a topology node session's commit is verified by the daemon when its turn ends; commit and end your turn instead of submitting scoped_test",
    ),
    refusal(
        crate::agent_jobs::JOB_NODE_BUILD_FREE,
        "your topology node is declared build_free, so it submits no test or build job; finish the node's deliverable without one and name any needed verification in your handoff",
    ),
    refusal(
        crate::agent_jobs::JOB_QA_LANE_SHA_MISMATCH,
        "pin qa_lane.sha to the owner sandbox submission-time HEAD and retry; probe failure also refuses; dirtiness is not checked",
    ),
    refusal(
        crate::agent_jobs::JOB_SOURCE_SHA_MISMATCH,
        "build params.sha is not the job worktree HEAD at submit; pass the commit the worktree is on (git rev-parse HEAD) or omit sha and retry",
    ),
    refusal(
        crate::agent_jobs::JOB_SCOPED_TEST_TOOL_HELPER_MISSING,
        "the scoped-test or check-touched-shards copy that would run loads a scripts/ helper its tree lacks; the refusal names the file; commit it with the change that loads it and resubmit",
    ),
    refusal(
        crate::agent_jobs::JOB_SCOPED_TEST_ROLLING_TOOL_UNAVAILABLE,
        "the forced rolling tool copy cannot be resolved, materialized or matched to its Git blobs; fetch origin/rolling and rerun scoped_test with rolling_tool:true",
    ),
    refusal(
        crate::agent_jobs::JOB_SCOPED_TEST_REF_UNRESOLVED,
        "params.scoped_test.base or head does not resolve to a commit in the job worktree; the refusal names the field and ref; pass a full 40-hex SHA or a fetched ref and resubmit",
    ),
    refusal(
        crate::agent_jobs::JOB_SCOPED_TEST_HEAD_NOT_CHECKED_OUT,
        "params.scoped_test.head is not the job worktree HEAD, the only commit the runner tests; omit head, or verify an earlier commit of a stack from a worktree checked out there (at_commit package tests are early evidence only)",
    ),
    refusal(
        crate::agent_jobs::JOB_SOURCE_RECORD_FAILED,
        "the daemon could not write the build job source record beside the job log, so the build was refused rather than run unenforced; check the jobs directory is writable and has free space, then resubmit",
    ),
    refusal(
        crate::agent_jobs::JOB_SOURCE_MOVED,
        "a build job compiles one commit: the worktree HEAD moved or a clean tree became dirty after submit; the refusal names both SHAs; leave the job worktree alone while a build runs, then resubmit",
    ),
    refusal(
        crate::agent_jobs::JOB_RECIPE_NOT_ALLOWED,
        "declare this recipe in the worktree .rsi/jobs.toml before submitting it; the declared recipes include desktop-install (build desktop/src-tauri and run scripts/install-desktop.sh --required in a job-owned throwaway HOME, #3239)",
    ),
    refusal(
        crate::agent_jobs::JOB_RECIPE_INVALID,
        "fix .rsi/project.toml or .rsi/jobs.toml (or use scoped_test for non-make/just runners); read AgentGetAuthorityCatalog {\"playbook\": \"verification-profile\"} for complete examples and the runner table",
    ),
    refusal(
        crate::agent_jobs::PROJECT_VERIFICATION_PROFILE_INVALID,
        "fix .rsi/project.toml or .rsi/jobs.toml; read AgentGetAuthorityCatalog {\"playbook\": \"verification-profile\"} for complete examples and the runner table",
    ),
    refusal(
        crate::agent_jobs::JOB_RECIPE_USE_SCOPED_TEST,
        "scoped-test and scoped-test-tmpfs recipes are retired; submit a test job with params.scoped_test.base set to origin/rolling instead, without recipe or filters; this selects the rolling-tip tool and records its copy in the receipt",
    ),
    refusal(JOB_NAME_INVALID, "use a name of at most 80 bytes"),
    refusal(
        JOB_KEY_INVALID,
        "use an idempotency_key of at most 128 bytes without NUL",
    ),
    refusal(JOB_KIND_UNSUPPORTED, "use a kind the schema enumerates"),
    refusal(
        crate::agent_jobs::JOB_WORKER_TARGET_BUDGET_EXCEEDED,
        "the worker's own target cache reached worker_target_max_gib, as a wide scoped_test normally leaves it; let active builds finish, run the scripts/clean-target command the refusal names and resubmit, or wait about two minutes for the daemon to reclaim the settled job's idle target; no files are removed",
    ),
    refusal(
        crate::agent_jobs::JOB_WORKER_TARGET_BUDGET_UNAVAILABLE,
        "the worker target could not be safely measured within the bounded scan; inspect target permissions and symlinks, then retry; no files are removed",
    ),
    refusal(
        JOB_TOOLCHAIN_MISMATCH,
        "the daemon PATH resolves a rustc other than the version rust-toolchain.toml pins; the operator restarts the daemon with ~/.cargo/bin on PATH (scripts/rsid-start-satellite does)",
    ),
    refusal(
        JOB_PLATFORM_UNSUPPORTED,
        "macOS supports package test, build and recipe jobs; use Linux for shard, candidate-receipt, landing and cloud jobs; other operating systems have no durable backend",
    ),
    refusal(
        crate::agent_jobs::JOB_TEST_SOURCE_UNCONTAINED,
        "macOS test jobs require the system sandbox-exec lifecycle fence, including candidate, baseline and recipe execution; use a supported host when it is unavailable; there is no uncontained fallback",
    ),
    refusal(
        JOB_DIR_NOT_ALLOWED,
        "run the job from your own sandbox directory; a session with no sandbox may run only a declared .rsi/jobs.toml recipe job, and only when its working_dir is its own project's registered path; a manager worktree override must lie inside your own sandbox or a terminal predecessor seat's sandbox held by succession, or inside a worktree registered under that private sandbox's .git/worktrees (the text names reason=)",
    ),
    refusal(
        JOB_PROJECT_ROOT_SANDBOXED,
        "your project's registered path is a git repository whose agent sessions get sandboxes, so a recipe job never runs in that shared worktree; submit it from a sandboxed session of the project",
    ),
    refusal(
        JOB_KIND_NOT_AUTHORIZED,
        "landing, cloud_gate, cloud_sweep and bench jobs are for the appointed manager or an Epic lead; use build or test",
    ),
    refusal(
        BENCH_DISABLED,
        "the operator has not enabled benchmark jobs (setting bench.enabled); ask the operator",
    ),
    refusal(
        BENCH_CONFIG_INVALID,
        "params.config must be a committed eval/bench/tb2/runs/*.toml or eval/bench/tb2/candidates/<id>/run.toml that parses and names real tasks; the refusal carries the reason",
    ),
    refusal(
        BENCH_OVERLAY_INVALID,
        "fix the run overlay (eval/bench/tb2/candidates/<id>/overlay.toml): the refusal names the field and the limit; an overlay can only narrow the bench tools and cannot set web, egress or budgets",
    ),
    refusal(
        BENCH_OVERLAY_LEAK_AUDIT_FAILED,
        "remove the held-out or search-split task content the audit reported from the overlay and its files, commit, and resubmit",
    ),
    refusal(
        BENCH_CONFIG_UNCOMMITTED,
        "commit the run config and the files it reads, then resubmit from a clean checkout; the refusal names the paths",
    ),
    refusal(
        BENCH_DOCKER_HOST_NOT_ALLOWED,
        "the config's docker host is not in bench.docker_hosts; the operator adds it",
    ),
    refusal(
        BENCH_LAPTOP_HOST_MISMATCH,
        "the config's docker host must be ssh:// plus the operator's bench.laptop_host",
    ),
    refusal(
        BENCH_SPEND_CAP_OFF,
        "a model-driven run needs the OpenRouter spend cap armed; ask the operator to arm it (a run with no model may run with the cap off)",
    ),
    refusal(
        BENCH_MODEL_PRICE_UNKNOWN,
        "the model has no documented or discovered OpenRouter price, so no call can be bounded; ask the operator to add its documented price (PRICES) or fix the model id, then resubmit",
    ),
    refusal(
        BENCH_PIN_CHECK_FAILED,
        "the runner's pin check found drift from the pinned dataset (the hub checkout or the plan); fix or re-pin the dataset files, then resubmit",
    ),
    refusal(
        BENCH_PREFLIGHT_FAILED,
        "the runner is unavailable or its preflight failed (host, docker, platform, disk or memory); the refusal names the check",
    ),
    refusal(
        JOB_KEY_CONFLICT,
        "retry with the original request or use a new idempotency_key",
    ),
    refusal(
        JOB_LAUNCH_FAILED,
        "inspect with AgentGetJob and resubmit under a new idempotency_key",
    ),
];

/// #4191: the `scoped_test` refusals of the Rust verification tool. Listed
/// only while the daemon's runner switch selects Rust
/// ([`AgentControlVerbV1::refusals_for_runner`]); nothing emits them before.
const RUST_TOOL_JOB_REFUSALS: &[AgentControlRefusalV1] = &[
    refusal(
        crate::agent_jobs::SCOPED_TEST_HARNESS_TOOL_UNAVAILABLE,
        "restore the daemon's harness checkout and fetch its origin/rolling, or declare verification in .rsi/project.toml (legacy .rsi/jobs.toml is supported); the foreign job was not admitted",
    ),
    refusal(
        crate::agent_jobs::SCOPED_TEST_RUST_TOOL_NOT_SHIPPED,
        "the revision chosen to verify does not ship the Rust verification tool (crates/rsi-repo-guards); merge origin/rolling so the tool is present and resubmit",
    ),
    refusal(
        crate::agent_jobs::SCOPED_TEST_RUST_TOOL_MISSING,
        "no content-verified tool binary is admitted for the chosen revision yet; the daemon builds it before the job's own admission, so resubmit the same scoped_test (never a Python fallback)",
    ),
    refusal(
        crate::agent_jobs::SCOPED_TEST_RUST_TOOL_MISMATCH,
        "a cached tool binary no longer matches its admitted build or stamp; resubmit and the daemon rebuilds it; if it repeats, report the named path to the manager as a cache-integrity fault",
    ),
    refusal(
        crate::agent_jobs::SCOPED_TEST_RUST_TOOL_UNPROVABLE,
        "the tool's source stamp cannot be computed at the chosen revision (an unreadable input, a symlink or submodule among them); the refusal names the input; fix it in the commit and resubmit",
    ),
    refusal(
        crate::agent_jobs::SCOPED_TEST_RUST_TOOL_UNSUPPORTED_PLATFORM,
        "content-verified Rust tools run on the Linux and macOS job backends only; run the scoped_test on the hub",
    ),
    refusal(
        crate::agent_jobs::SCOPED_TEST_RUST_TOOL_BUILD_FAILED,
        "the daemon's pinned release build of the tool failed or left no exact-source receipt; the detail names the build job: read it with AgentGetJob, fix a compile error in crates/rsi-repo-guards if it is yours, then resubmit",
    ),
];

/// #4191: what a Rust filter derivation can settle a queued entry with.
const RUST_TOOL_QUEUE_REFUSALS: &[AgentControlRefusalV1] = &[
    refusal(
        crate::agent_jobs::SCOPED_TEST_RUST_TOOL_BUILD_FAILED,
        "the entry was refused because the daemon's pinned build of the candidate's Rust tool failed; the detail names the build job; fix crates/rsi-repo-guards at the source commit and enqueue the new commit",
    ),
    refusal(
        crate::agent_jobs::RUST_TOOL_PROBE_BOUND_EXCEEDED,
        "not a refusal: the Rust derivation ran past 45 s or 8 MiB and was killed, so the entry is kept with filters_state lander_selects and the lander selects its tests; nothing to do",
    ),
];

impl AgentControlVerbV1 {
    /// #4191: the refusals the Rust verification tool adds to this verb once
    /// the daemon's runner switch (`rsid::agent_jobs::SCOPED_TEST_RUNNER`)
    /// selects Rust; empty for every other verb.
    #[must_use]
    pub fn rust_tool_refusals(self) -> &'static [AgentControlRefusalV1] {
        match self {
            Self::SubmitJob => RUST_TOOL_JOB_REFUSALS,
            Self::EnqueueLandingSource => RUST_TOOL_QUEUE_REFUSALS,
            _ => &[],
        }
    }

    /// [`Self::refusals`], plus [`Self::rust_tool_refusals`] when `rust_tool`
    /// (the daemon's runner switch) is on. A code already listed is not
    /// repeated.
    #[must_use]
    pub fn refusals_for_runner(self, rust_tool: bool) -> Vec<AgentControlRefusalV1> {
        let mut refusals = self.refusals().to_vec();
        if rust_tool {
            for extra in self.rust_tool_refusals() {
                if !refusals.iter().any(|known| known.code == extra.code) {
                    refusals.push(*extra);
                }
            }
        }
        refusals
    }
}

impl AgentControlVerbV1 {
    /// Stable refusal codes this verb returns, each with the caller's next
    /// step. Empty means the verb has no closed typed refusal family yet: its
    /// refusals are still real, but surface as free-text `InvalidParam`
    /// messages that are not pinned.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn refusals(self) -> &'static [AgentControlRefusalV1] {
        match self {
            Self::Codegraph(_) => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        "codegraph_invalid_request",
                        "use the native query schema; caller scope fields are refused",
                    ),
                    refusal(
                        "codegraph_scope_denied",
                        "only the live caller’s own project primary graph is readable; refresh the authority catalog",
                    ),
                    refusal(
                        "codegraph_resource_limit",
                        "reduce the query or requested limits",
                    ),
                ];
                R
            }
            Self::GetAuthorityCatalog => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        AUTHORITY_CATALOG_INVALID_REQUEST,
                        "send {}, {\"verb\": \"<name>\"} or {\"playbook\": \"<topic>\"} (not verb with playbook)",
                    ),
                    refusal(
                        AUTHORITY_CATALOG_UNKNOWN_VERB,
                        "name an Agent* method, rsi_control_* tool or its mcp__rsi-agent__ spelling; call with {} for the list",
                    ),
                    refusal(
                        AUTHORITY_CATALOG_UNKNOWN_PLAYBOOK_TOPIC,
                        "call with {\"playbook\": \"index\"} and name one listed topic",
                    ),
                    refusal(
                        crate::rpc::STORE_BUSY,
                        "retryable: the daemon Store lock stayed held past the catalog's bounded wait (the refusal names the holder); nothing partial was returned; wait retry_after_ms and resend the same request",
                    ),
                ];
                R
            }
            Self::SpawnChild => SPAWN_REFUSALS,
            Self::SendMessage => MESSAGE_REFUSALS,
            Self::ContinueChild => CONTINUE_REFUSALS,
            Self::ArchiveChild => ARCHIVE_REFUSALS,
            Self::GetProgress => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        "agent_progress_invalid_request",
                        "send at most 256 non-nil session_ids, or none for the whole scope",
                    ),
                    refusal(
                        "cohort_too_large",
                        "subdivide the orchestration topology and request at most 256 child session_ids",
                    ),
                ];
                R
            }
            Self::ScheduleWake => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        WAKE_WHEN_PREDICATE_INVALID,
                        "set exactly one when predicate: jobs_terminal, sha_on_rolling, shas_on_rolling, issue_closed, todo_closed, topology_execution_settled, settlement_run_settled, sha_deployed (a full lowercase sha and host \"hub\" or a lowercase satellite peer_id), qa_green (a full lowercase sha) or health_anomaly; fire (all or each) only beside shas_on_rolling",
                    ),
                    refusal(
                        WAKE_WHEN_HEALTH_MANAGER_ONLY,
                        "only a project manager or portfolio seat arms health_anomaly; a worker reads its own job and leaves hub health to its manager",
                    ),
                    refusal(
                        WAKE_WHEN_ISSUE_NOT_FOUND,
                        "name an Issue display number that exists in your own project, or add project_id beside issue_closed for a project your portfolio grant covers",
                    ),
                    refusal(
                        WAKE_WHEN_TODO_NOT_FOUND,
                        "name an operator to-do item id in your own manager scope (the id AgentOperatorTodoUpsert returned)",
                    ),
                    refusal(
                        WAKE_WHEN_EXECUTION_NOT_FOUND,
                        "name a topology execution id you requested or can read through its Epic (the id AgentTopologyExecute returned)",
                    ),
                    refusal(
                        WAKE_WHEN_HOST_NOT_FOUND,
                        "name sha_deployed host \"hub\", or a satellites[].peer_id your seat reads in AgentGetDaemonInfo (only the appointed manager reads satellites)",
                    ),
                    refusal(
                        WAKE_WHEN_QA_GREEN_NOT_AUTHORIZED,
                        "only a seat that lists its project's rolling queue arms qa_green; a worker waits with sha_on_rolling",
                    ),
                    refusal(
                        WAKE_WHEN_JOB_NOT_FOUND,
                        "name job ids you own or may watch through proven manager succession or an explicit Issue-worker continuation; unrelated ids stay denied",
                    ),
                    refusal(
                        WAKE_WHEN_TIMEOUT_INVALID,
                        "use a timeout_seconds inside the schema bounds",
                    ),
                    refusal(
                        WAKE_WHEN_CAP_REACHED,
                        "at most 16 enabled when wakes per session (topology_execution_settled counted apart, 128): batch commits into one shas_on_rolling wake with fire each, cancel an enabled wake with AgentCancelWake or reuse a wake name",
                    ),
                    refusal(
                        WAKE_WHEN_FIELD_MISPLACED,
                        "when and timeout_seconds are valid only with mode when",
                    ),
                    refusal(
                        WAKE_WHEN_TIMING_UNSUPPORTED,
                        "a when wake is daemon-timed; drop in_seconds and at",
                    ),
                    refusal(
                        WAKE_SEAT_DISPLACED,
                        "the operator re-appointed your project's manager seat and the refusal names the session that holds it now; nothing was armed, so do not retry in another mode: hand anything outstanding to that seat and end your turn",
                    ),
                    refusal(
                        "wake_name_reserved",
                        "agent-child- and agent-message- name the daemon's automatic watches; choose another name",
                    ),
                ];
                R
            }
            Self::CreateIssue => CREATE_ISSUE_REFUSALS,
            Self::ListIssues
            | Self::GetIssue
            | Self::ArchiveIssue
            | Self::RestoreIssue
            | Self::ListIssueEvents => ISSUE_REFUSALS,
            Self::UpdateIssue => UPDATE_ISSUE_REFUSALS,
            Self::UpdateIssueStatus => UPDATE_ISSUE_STATUS_REFUSALS,
            Self::SetIssueDependency => DEPENDENCY_REFUSALS,
            Self::ManagerInspect | Self::ManagerProgress | Self::ManagerGetAction => {
                &[MANAGER_INVALID_REQUEST, MANAGER_PROJECT_NOT_IN_SCOPE]
            }
            Self::ManagerInbox | Self::ManagerReply => &[MANAGER_INVALID_REQUEST],
            Self::ManagerNotify => {
                const R: &[AgentControlRefusalV1] = &[
                    MANAGER_INVALID_REQUEST,
                    MANAGER_IDEMPOTENCY_CONFLICT,
                    refusal(
                        "manager_pending_notice_limit",
                        "at most 128 notices per Epic are unsettled; wait for the manager to read the inbox",
                    ),
                    TARGET_UNWAKEABLE,
                ];
                R
            }
            Self::ManagerWorkView => {
                const R: &[AgentControlRefusalV1] = &[
                    MANAGER_INVALID_REQUEST,
                    refusal(
                        "manager_work_view_work_not_live",
                        "the work_key is no longer live; read AgentManagerWorkView with {} for the live work",
                    ),
                ];
                R
            }
            Self::ManagerSend => {
                const R: &[AgentControlRefusalV1] = &[
                    MANAGER_INVALID_REQUEST,
                    MANAGER_IDEMPOTENCY_CONFLICT,
                    MANAGER_CAPABILITY_DENIED,
                ];
                R
            }
            Self::ManagerLaunchIssueReview => {
                const R: &[AgentControlRefusalV1] = &[
                    MANAGER_INVALID_REQUEST,
                    refusal(
                        "manager_v2_idempotency_conflict",
                        "replay only identical content under a key; use a new key for a changed request",
                    ),
                    MANAGER_CAPABILITY_DENIED,
                    refusal(
                        "issue_review_project_manager_required",
                        "only the current appointed project manager launches a typed Issue review",
                    ),
                    refusal(
                        "issue_review_issue_not_in_project",
                        "name the display number of an Issue in your own project",
                    ),
                    refusal(
                        "issue_review_issue_archived",
                        "restore the Issue before reviewing it",
                    ),
                    refusal(
                        "issue_review_author_evidence_missing",
                        "name the exact commit a worker of this Issue authored; after its sandbox is reclaimed the commit needs its scoped_test, queue entry or topology result row; for a laptop commit the detail names why its attestation is unusable (no record, another commit or Issue, or not accepted)",
                    ),
                    refusal(
                        "satellite_author_unknown",
                        "the accepted satellite attestation names no author, or one whose session, model or family is unknown (the detail names the field); an older satellite fails closed, so update it and re-enqueue",
                    ),
                    refusal(
                        "issue_review_remote_epic_ambiguous",
                        "a laptop commit is reviewed under the scope's one Epic; the scope names more than one, so review it from a scope with a single Epic",
                    ),
                    refusal(
                        "issue_review_remote_source_unavailable",
                        "the hub repository does not hold the laptop commit; fetch it into the project repository, then retry",
                    ),
                    refusal(
                        "issue_review_author_ambiguous",
                        "more than one Issue worker could have authored this commit; review a commit exactly one of them authored",
                    ),
                    refusal(
                        "issue_review_source_not_landed",
                        "use kind pre_merge, or retry post_land once the commit is on origin/rolling",
                    ),
                    refusal(
                        "issue_review_landing_target_unavailable",
                        "the repository has no refs/remotes/origin/rolling to prove the landing; use kind pre_merge",
                    ),
                    refusal(
                        "manager_review_family_conflict",
                        "choose a reviewer from a model family no contributor to this commit used",
                    ),
                ];
                R
            }
            Self::ManagerUpdate => {
                const R: &[AgentControlRefusalV1] = &[
                    MANAGER_INVALID_REQUEST,
                    MANAGER_INVALID_TEXT,
                    MANAGER_IDEMPOTENCY_CONFLICT,
                    MANAGER_CAPABILITY_DENIED,
                    MANAGER_PROJECT_NOT_IN_SCOPE,
                    refusal(
                        "manager_v2_job_evidence_job_unavailable",
                        "job_evidence accepts only a terminal scoped_test job (kind:\"test\" with params.scoped_test; not recipe, build or other job kinds) owned by the calling session itself in the target project (missing, worker/other-session and other-project jobs are all refused with this code); cite a worker session via `evidence` instead, or submit your own `scoped_test` job in the target project and cite its terminal job_id",
                    ),
                    refusal(
                        "manager_v2_job_evidence_kind_unsupported",
                        "job_evidence accepts only a terminal scoped_test job (kind:\"test\" with params.scoped_test; recipe, build and other job kinds are refused); submit your own `scoped_test` job in the target project and cite its terminal job_id, or cite a worker session via `evidence`",
                    ),
                    refusal(
                        "manager_v2_request_out_of_scope",
                        "request_withdraw requires the current manager of the request's sending slot lineage; another manager's Epic coverage is insufficient",
                    ),
                    refusal(
                        "manager_v2_request_settled",
                        "the request is already settled; an exact idempotent retry replays the receipt, otherwise inspect requests and choose a pending request",
                    ),
                    refusal(
                        "manager_review_work_version_changed",
                        "request_review expected_row_version is the work row's current row_version; the refusal names it (current_row_version=N), or read AgentManagerInspect with section work",
                    ),
                ];
                R
            }
            Self::ManagerPrepareControl | Self::ManagerCommitPreparedControl => {
                const R: &[AgentControlRefusalV1] = &[
                    MANAGER_INVALID_REQUEST,
                    MANAGER_IDEMPOTENCY_CONFLICT,
                    MANAGER_CAPABILITY_DENIED,
                    MANAGER_PROJECT_NOT_IN_SCOPE,
                ];
                R
            }
            Self::ManagerControl => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        "manager_v2_action_started_use_agent_halt",
                        "the create was claimed or started; use AgentHalt on its target_session_id",
                    ),
                    refusal(
                        "manager_v2_action_not_queued_create",
                        "withdraw_queued_create accepts only a still-queued create_session operation",
                    ),
                    refusal(
                        "manager_v2_action_changed",
                        "read AgentManagerGetAction and use its current row_version; a claimed create must be halted with AgentHalt",
                    ),
                    MANAGER_INVALID_REQUEST,
                    MANAGER_INVALID_TEXT,
                    MANAGER_IDEMPOTENCY_CONFLICT,
                    MANAGER_CAPABILITY_DENIED,
                    MANAGER_PAUSED,
                    MANAGER_HUMAN_OR_RECOVERY_OWNER,
                    refusal(
                        "manager_succession_authority_changed",
                        "succeed_manager's expected.authority_epoch or expected.custody_generation is stale; the message names each stale field with its current value. Copy both from the manager_control row's `expected` in AgentManagerInspect {\"section\":\"overview\"} (last page), then retry",
                    ),
                    MANAGER_SUCCESSION_ROTATION_DISABLED,
                    MANAGER_SUCCESSION_FROZEN_TOO_LARGE,
                    MANAGER_SUCCESSION_HANDOFF_HEAD_CHANGED,
                    MANAGER_SUCCESSION_MODEL_UNAVAILABLE,
                    HOME_PROJECT_SUCCESSION_REFUSED,
                    MANAGER_PROJECT_NOT_IN_SCOPE,
                    refusal(
                        crate::global_manager::MANAGER_TARGET_OWNED_BY_ANCESTOR,
                        "a global manager owns that session; ask it, do not retry",
                    ),
                    refusal(
                        crate::global_manager::MANAGER_ANCESTOR_ALLOWANCE_EXCEEDED,
                        "read node_kind, node_id, cap_field, limit, current_count and window_start in the refusal; ask that node's grantor to raise that cap",
                    ),
                    refusal(
                        "manager_v2_daemon_setting_not_allowlisted",
                        "ProposeDaemonSetting changes only the curated settings (its key is an enum in the schema: take it from there, never a guessed registry key); spend and credentials are never adjustable, so file an operator to-do for any other key",
                    ),
                    refusal(
                        crate::manager_daemon_settings::ENGINEERING_SETTING_HARNESS_PROJECT_ONLY,
                        "the engineering switches (duplicate-Issue and decision-step model, structured handoffs, worker fs fence, Claude fallback models, detached turns, provider hooks, memory, Dream and the project build-heavy caps) are owned by the harness (RSI) project's appointed manager and need no operator bound; another project's manager asks that manager",
                    ),
                    refusal(
                        crate::manager_daemon_settings::DAEMON_SETTING_OPERATOR_OWNED,
                        "the operator set worker_fs_isolation to enforce and only the operator may leave it; do not retry, ask the operator",
                    ),
                    refusal(
                        crate::manager_daemon_settings::DAEMON_SETTING_ENDPOINT_OPERATOR_ONLY,
                        "the duplicate-decision endpoint receives Issue text from every project, so only the operator sets it: a value that names `endpoint=` is refused, and one without it keeps the current endpoint",
                    ),
                    refusal(
                        crate::manager_daemon_settings::DAEMON_SETTING_ENDPOINT_UNSET,
                        "the operator has set no decision endpoint, so no Issue text may be sent: do not retry; ask the operator (an operator to-do) to set `endpoint=` on decision_duplicate_issue in Settings; only `off` without topology=on is accepted until then",
                    ),
                    refusal(
                        crate::manager_daemon_settings::DAEMON_SETTING_MODEL_NOT_GRANTED,
                        "the decision model= must be an OpenRouter model in your live allowed_launches (a Local entry counts only while the endpoint is loopback): propose a listed model, or file an operator to-do to grant it",
                    ),
                    refusal(
                        crate::manager_daemon_settings::DAEMON_SETTING_VALUE_TYPE,
                        "a numeric key and a build-heavy cap take an integer; other engineering switches take text (or 0/1 for an on/off switch)",
                    ),
                    refusal(
                        "manager_v2_daemon_setting_not_adjustable",
                        "the operator set no bound for this key in the manager policy; ask the operator",
                    ),
                    refusal(
                        "manager_v2_daemon_setting_out_of_bounds",
                        "propose a value inside the key's bounds: the operator's per-key min and max, else its built-in default bounds; an engineering switch takes only its own built-in values",
                    ),
                    refusal(
                        "manager_v2_retention_recent_activity",
                        "the session was active inside the 24 h retention window; the refusal names eligible_at (when it ends): skip the session until then, never retry it. ListSessions rows carry the same eligible_at, so a bulk archive pass lists first and skips rows that have one",
                    ),
                    refusal(
                        "manager_sandbox_source_invalid",
                        "sandbox_source is {\"rolling\":{}}, {\"commit\":\"<40 lowercase hex>\"} or {\"path\":\"<absolute path>\"}; nothing was changed",
                    ),
                    refusal(
                        "manager_sandbox_source_not_worktree",
                        "the path is not a registered worktree of the project repository (git worktree list); name your sandbox_root itself",
                    ),
                    refusal(
                        "manager_sandbox_source_commit_unknown",
                        "that commit is not in the project repository; commit and name an existing SHA",
                    ),
                    refusal(
                        "manager_sandbox_source_ref_unavailable",
                        "launch could not freshly fetch rolling or resolve and fetch origin's default branch; restore the ref and remote access or select an explicit commit",
                    ),
                ];
                R
            }
            Self::ReadSessionEvents => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        AGENT_READ_EVENTS_SCOPE_DENIED,
                        "use a session in your normal read scope or the full UUID of an earlier seat of your project manager slot or active portfolio node (current authority epoch). A live Issue binding also permits full UUID reads of a same-project non-manager session that created your bound Issue or is cited in its body, launch brief or newest 64 handoffs authored outside your continuation lineage. Issue-bound evidence access excludes current and former manager seats and their continuations",
                    ),
                    refusal(
                        "agent_read_events_invalid_limit",
                        "use a limit inside the schema bounds",
                    ),
                    refusal(
                        "agent_read_events_invalid_max_bytes",
                        "use a max_bytes inside the schema bounds",
                    ),
                ];
                R
            }
            Self::GetProviderStatus => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        "provider_status_not_authorized",
                        "only the appointed manager, the current lead of your Epic or a portfolio seat may read it",
                    ),
                    refusal(
                        GLOBAL_PROJECT_NOT_IN_GRANT,
                        "a portfolio seat named a project_id outside its grant; name a covered project or omit project_id",
                    ),
                    refusal(
                        PROVIDER_STATUS_UNKNOWN_PROVIDER,
                        "name a provider from the schema enum, or omit provider for all",
                    ),
                ];
                R
            }
            Self::GetConsultResult => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        "consult_result_unavailable",
                        "read a consult ID from your own execution or wake while the original Issue scope remains current",
                    ),
                    refusal(
                        "consult_invalid_request",
                        "provide one full non-nil consult_id UUID",
                    ),
                ];
                R
            }
            Self::SubmitJob => JOB_REFUSALS,
            Self::GetJob => {
                const R: &[AgentControlRefusalV1] = &[refusal(
                    JOB_NOT_FOUND,
                    "absent or inaccessible within your current read scope; this code does not distinguish them. Recover your own ids with AgentListJobs. The review_of exception covers eligible implementer scoped_test jobs (each owner's newest, or older full UUIDs cited in the reviewed Issue's body or newest 64 handoffs); recipe jobs and copied IDs alone do not qualify. A worker assigned to an Issue also reads a test or build job whose owner named it in its own filing body or handoff there (#7485), while that assignment is current and the Issue is active (#8163). Reading a receipt does not prove the reviewed SHA, or grant List, watch, cancel or ownership authority",
                )];
                R
            }
            Self::CancelJob => {
                const R: &[AgentControlRefusalV1] = &[refusal(
                    JOB_NOT_FOUND,
                    "cancel only job ids you submitted; list yours with AgentListJobs",
                )];
                R
            }
            Self::ReportToHub => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        SATELLITE_REPORT_NOT_AUTHORIZED,
                        "every authorization failure looks the same: only the appointed manager that is the operator-declared seat (or its rotation tip) may report, and the operator must allowlist a hub",
                    ),
                    refusal(
                        SATELLITE_REPORT_INVALID,
                        "send a short non-empty line within the size bound without control characters",
                    ),
                    refusal(
                        SATELLITE_ENQUEUE_INVALID,
                        "use ENQUEUE <40-hex> branch=<b> with at most one HUB Issue number, spelled hub=#N (also issue=hub#N, or the older issue=#N, which takes the same hub gate); omit it when the work has no hub Issue; send prose in a separate result report",
                    ),
                    refusal(
                        SATELLITE_REPORT_BINARIES_DIR_REQUIRED,
                        "send binaries_dir for deploy_ready; enqueue and result do not take binaries_dir",
                    ),
                    refusal(
                        SATELLITE_REPORT_BINARIES_DIR_NOT_ABSOLUTE,
                        "send an absolute satellite staging directory or ~/ for expansion on the satellite",
                    ),
                    refusal(
                        SATELLITE_REPORT_BINARIES_DIR_UNRESOLVABLE,
                        "stage into an existing directory and ensure the satellite daemon can resolve its home and staging root",
                    ),
                    refusal(
                        SATELLITE_REPORT_BINARIES_DIR_NOT_ALLOWED,
                        "use a directory under the satellite daemon's staging root; symlinks and parent components must stay within it",
                    ),
                    refusal(
                        SATELLITE_REPORT_QUEUE_FULL,
                        "wait for the hub to collect queued reports before sending more",
                    ),
                ];
                R
            }
            Self::SendSatelliteMessage => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        SATELLITE_TARGET_NOT_AUTHORIZED,
                        "data.reason names the failed hub check: peer_not_declared, peer_not_paired, peer_disabled, peer_read_disabled, peer_dispatch_disabled, scope_project_not_declared, project_scope_missing (name scope_project_id or send to the declared project id), address_not_declared, invalid_target_id or sender_execute_required; with no reason you hold no sending seat",
                    ),
                    refusal(
                        SATELLITE_MESSAGE_INVALID,
                        "send a non-empty message within the size bound",
                    ),
                    refusal(
                        SATELLITE_MESSAGE_KEY_INVALID,
                        "use an idempotency_key of at most 128 bytes without NUL",
                    ),
                    refusal(
                        SATELLITE_MESSAGE_QUEUE_FULL,
                        "wait for queued satellite messages to be delivered before sending more",
                    ),
                    refusal(
                        SATELLITE_MESSAGE_KEY_CONFLICT,
                        "retry with the original request or use a new idempotency_key",
                    ),
                    refusal(
                        SATELLITE_ISSUE_REF_INVALID,
                        "issue_refs takes at most 8 distinct display numbers of 1 or more",
                    ),
                    refusal(
                        SATELLITE_ISSUE_REF_UNAVAILABLE,
                        "an issue_refs number is not an Issue your own AgentGetIssue can read (missing, another project or no Issue authority; one code for all three); nothing was queued, and it is raised only after the peer and target were authorized",
                    ),
                    refusal(
                        SATELLITE_ISSUE_REFS_TOO_LARGE,
                        "the message plus the expanded Issues exceed 16384 bytes and are never truncated: send fewer Issues per message",
                    ),
                ];
                R
            }
            Self::EnqueueLandingSource => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        QUEUE_DISABLED,
                        "the rolling queue is disabled by an operator setting; keep the commit pushed and report queue_disabled with AgentReportUp, or send the result with AgentReportToHub on a satellite. The operator enables the queue or lands with rsi land or EnqueueRollingQueueSource; managers enqueue with AgentEnqueueLandingSource {derive_filters:true}. Agents never run the lander directly",
                    ),
                    refusal(
                        QUEUE_SOURCE_INVALID,
                        "enqueue a full 40-hex commit reachable from your sandbox",
                    ),
                    refusal(
                        QUEUE_SOURCE_MISSING,
                        "neither your sandbox nor the shared repository holds the commit (a satellite or other-host commit): call again with source_branch naming the origin branch that holds it",
                    ),
                    refusal(
                        QUEUE_SOURCE_FETCH_FAILED,
                        "the daemon's fetch of source_branch did not finish or origin is off its pin; no entry was recorded, so call again with the same idempotency_key and escalate if it recurs",
                    ),
                    refusal(
                        QUEUE_TIP_READ_TIMEOUT,
                        "the rolling-tip read behind derive_filters did not finish within the call's wall bound and was killed (a slow or stalled git); no entry was recorded, so call again with the same idempotency_key. A derivation that is merely still running is not refused: the entry is recorded queued with filters_state deriving, so one call is enough",
                    ),
                    refusal(
                        QUEUE_PROBE_TIMEOUT,
                        "a git read of the source probe did not finish within the call's wall bound and was killed (a slow or stalled git); no entry was recorded, so call again with the same idempotency_key",
                    ),
                    refusal(
                        QUEUE_FILTER_INVALID,
                        "use PACKAGE=FILTER test_filters within the schema bounds (at most 32 filters of 256 bytes each); the refusal names the field path (test_filters[i]), the offending filter (truncated) with its byte length and the 256-byte limit; derive_filters:true has no such limits",
                    ),
                    refusal(
                        QUEUE_FILTER_MATCHES_NO_TESTS,
                        "a test filter selects no test; the refusal names it: fix the filter (shard and test name) and enqueue again",
                    ),
                    refusal(
                        QUEUE_KEY_INVALID,
                        "use an idempotency_key of at most 128 bytes without NUL",
                    ),
                    refusal(
                        QUEUE_ENTRY_NOT_FOUND,
                        "supersedes must name an entry id in your cancellation scope and project (including a predecessor manager seat); list your queued entries; the refusal echoes the id it checked and names a visible entry whose id starts the same way, so a mistyped or truncated id is the usual cause: copy the full id from AgentListRollingQueue",
                    ),
                    refusal(
                        QUEUE_ENTRY_IN_FLIGHT,
                        "the supersedes entry is admitted or gating; enqueue normally without supersedes so the lander finishes it first",
                    ),
                    refusal(
                        QUEUE_ENTRY_SETTLED,
                        "the supersedes entry is terminal; enqueue normally without supersedes",
                    ),
                    refusal(
                        QUEUE_SUPERSEDES_NOT_DESCENDANT,
                        "the new source_commit must descend from the supersedes entry's commit in the source checkout; integrate its history or enqueue normally without supersedes",
                    ),
                    refusal(
                        QUEUE_DUPLICATE_SOURCE,
                        "this commit is already queued; wait for its outcome",
                    ),
                    refusal(
                        QUEUE_REVIEW_REQUIRED,
                        "the source is review-gated (pre-merge-class paths, a held Issue label, or a standing typed verdict): have its exact commit accepted with AgentManagerLaunchIssueReview kind pre_merge on the work Issue, then enqueue with issue and completes",
                    ),
                    refusal(
                        QUEUE_NOT_AUTHORIZED,
                        "only the appointed manager or an Epic lead may enqueue a landing source",
                    ),
                    refusal(
                        QUEUE_SOURCE_SESSION_OUT_OF_SCOPE,
                        "source_session_id is outside your manager or lead scope: omit source_session_id to land your own sandbox, or name a session in your scope (a global seat naming its own id is refused queue_not_authorized: name a session in a granted project)",
                    ),
                    refusal(
                        "queue_idempotency_conflict",
                        "retry with the original request or use a new idempotency_key",
                    ),
                    refusal(
                        QUEUE_REGATE_EXHAUSTED,
                        "an out-of-band push to rolling cost a second regate; merge the new tip and enqueue again",
                    ),
                    refusal(
                        QUEUE_EXPEDITE_NOT_AUTHORIZED,
                        "only the current appointed manager may expedite a landing; an Epic lead enqueues without expedite and the manager expedites it if it cannot wait",
                    ),
                    refusal(
                        QUEUE_EXPEDITE_REASON_INVALID,
                        "expedite.reason is 1 to 256 bytes with no control character",
                    ),
                    refusal(
                        QUEUE_EXPEDITE_CAP_REACHED,
                        "the project already holds 2 live expedited entries (the refusal lists them): enqueue without expedite, or cancel a queued expedited entry with AgentCancelRollingQueueEntry; a gating batch is never preempted",
                    ),
                    refusal(
                        QUEUE_GATE_TIMEOUT,
                        "the batch ran past the operator's gate wall-time budget (rolling_queue_gate_timeout_mins); nothing was published: enqueue again, with narrower test filters if you can",
                    ),
                ];
                R
            }
            Self::ListRollingQueue => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        QUEUE_NOT_AUTHORIZED,
                        "only the appointed manager, a portfolio seat or an Epic lead may read the queue; workers enqueue nothing and see nothing",
                    ),
                    refusal(
                        QUEUE_INVALID_REQUEST,
                        "send only state, project_id, limit (1..100) and before_sequence (at least 1)",
                    ),
                    MANAGER_PROJECT_NOT_IN_SCOPE,
                ];
                R
            }
            Self::CancelRollingQueueEntry => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        QUEUE_NOT_AUTHORIZED,
                        "only the appointed manager, a portfolio seat or an Epic lead may cancel a queue entry",
                    ),
                    refusal(
                        QUEUE_ENTRY_NOT_FOUND,
                        "the entry does not exist or is outside your scope (a project's current manager, a granted project, or an entry whose outcome wakes you): list yours with AgentListRollingQueue",
                    ),
                    refusal(
                        QUEUE_ENTRY_IN_FLIGHT,
                        "the entry is admitted or gating, so the lander owns it: wait for its outcome wake instead",
                    ),
                    refusal(
                        QUEUE_ENTRY_SETTLED,
                        "the entry already settled (published, refused, failed or superseded): nothing to cancel; re-enqueue the commit with a new idempotency_key if it is still wanted",
                    ),
                    refusal(
                        QUEUE_REASON_INVALID,
                        "send a non-empty reason of at most 256 bytes without control characters, or omit it",
                    ),
                    refusal(
                        QUEUE_INVALID_REQUEST,
                        "send only entry_id (a non-nil UUID) and an optional reason",
                    ),
                ];
                R
            }
            Self::SetKnownRedPolicy => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        crate::qa_known_red::KNOWN_RED_REQUEST_INVALID,
                        "send action, a positive owner_issue, a non-empty test_id and a non-empty reason without control characters",
                    ),
                    refusal(
                        "known_red_owner_issue_not_found",
                        "the project has no Issue with that display number: name the open P1 or P2 Issue that owns the known red",
                    ),
                    refusal(
                        crate::qa_known_red::KNOWN_RED_NOT_FOUND,
                        "renew needs an entry: mark it with set_fails_safe first",
                    ),
                    refusal(
                        crate::qa_known_red::KNOWN_RED_NOT_FAILS_SAFE,
                        "renew needs a fail-safe entry: mark it with set_fails_safe and a reason first",
                    ),
                    refusal(
                        QUEUE_NOT_AUTHORIZED,
                        "only the project's appointed manager may set or renew known-red policy, in its own project",
                    ),
                ];
                R
            }
            Self::CheckLandingCandidate => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        CANDIDATE_NOT_AUTHORIZED,
                        "only the worker's appointed manager, a portfolio seat or an Epic lead may check a candidate",
                    ),
                    refusal(
                        CANDIDATE_NOT_FOUND,
                        "the job or session does not exist or is outside your scope (the two look the same): send the full job id (AgentWorkerRoster latest_job.job_id) or its first 8+ hex characters unpadded, or omit job_id and name the source_session_id of a worker you manage or lead",
                    ),
                    refusal(
                        CANDIDATE_JOB_ID_AMBIGUOUS,
                        "the job-id prefix matches more than one job in your scope: send more characters or the full id",
                    ),
                    refusal(
                        CANDIDATE_INVALID_REQUEST,
                        "send source_commit (40 lowercase hex) and job_id (a full id or at least 8 hex characters) and/or a non-nil source_session_id",
                    ),
                    refusal(
                        CANDIDATE_NO_VERIFICATION_JOB,
                        "verdict (ok:false): the session owns no scoped_test job; have the worker submit one before you enqueue",
                    ),
                    refusal(
                        CANDIDATE_JOB_NOT_TERMINAL,
                        "verdict (ok:false): the job is still queued or running; wait for its wake and check again",
                    ),
                    refusal(
                        CANDIDATE_ADMISSION_TIMEOUT,
                        "verdict (ok:false): the job never got a build slot or start (job_refusal names which), so it verified nothing; resubmit scoped_test",
                    ),
                    refusal(
                        CANDIDATE_RECEIPT_MISSING,
                        "verdict (ok:false): the job is not a scoped_test run or left no receipt; have the worker submit scoped_test",
                    ),
                    refusal(
                        CANDIDATE_JOB_NOT_GREEN,
                        "verdict (ok:false): the run failed before the baseline comparison classified its failures (new_failures is null); read the job log and rerun",
                    ),
                    refusal(
                        CANDIDATE_NEW_FAILURES,
                        "verdict (ok:false): new_failures lists tests that fail on the candidate and pass on the base; baseline_reds alone never block",
                    ),
                    refusal(
                        CANDIDATE_HEAD_MISMATCH,
                        "verdict (ok:false): the receipt head is not source_commit; docs_only_delta true means only documentation changed since, so enqueuing is your call, otherwise have the worker rerun scoped_test at source_commit",
                    ),
                ];
                R
            }
            Self::PushSatelliteManagerPolicy => {
                use crate::satellite_manager_policy::*;
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        "target_not_authorized",
                        "check Deploy authority, Execute mode, pairing, dispatch, declared scope and satellite inbound allowlist",
                    ),
                    refusal(
                        POLICY_BOUNDS,
                        "every launch triple and session/provider cap must fit the hub's effective project grant",
                    ),
                    refusal(
                        POLICY_STALE,
                        "read the satellite's current scope and policy versions before sending a new push",
                    ),
                    refusal(
                        POLICY_KEY_CONFLICT,
                        "retry the original payload or use a new idempotency_key",
                    ),
                    refusal(
                        POLICY_INVALID,
                        "use explicit nonempty launch choices and valid caps, versions and key",
                    ),
                    refusal(
                        POLICY_UNREACHABLE,
                        "restore the paired link and retry the identical request",
                    ),
                    refusal(
                        POLICY_REFUSED,
                        "the satellite returned an unrecognized refusal; inspect it locally",
                    ),
                ];
                R
            }
            Self::ReseatSatelliteManager => {
                use crate::manager_reseat::*;
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        "target_not_authorized",
                        "check Deploy authority, Execute mode, pairing, dispatch, declared scope and the satellite inbound allowlist; the operator must correct a missing grant or pairing/scope on the relevant host, or run ReseatHarnessManager on the satellite for the appointed failed seat",
                    ),
                    refusal(
                        RESEAT_SEAT_LIVE,
                        "the seat is running, or already replaced by a healthy successor; nothing to reseat",
                    ),
                    refusal(
                        RESEAT_SEAT_NOT_FAILED,
                        "the seat is stopped but not Failed; send provider_unavailable: true if its provider is down",
                    ),
                    refusal(
                        SATELLITE_RESEAT_BOUNDS,
                        "supply an explicit model and a provider/model/effort tuple inside your project's effective launch grant, including ancestor ceilings; if no healthy tuple is allowed, the operator must authorize it in the hub grant (ConfigureHarnessManagerPolicy or ConfigurePortfolioNodeLaunches as applicable), or run ReseatHarnessManager on the satellite; do not widen your own authority",
                    ),
                    refusal(
                        SATELLITE_RESEAT_INVALID,
                        "name a provider and a non-empty reason of at most 512 bytes; model and effort must not be blank",
                    ),
                    refusal(
                        SATELLITE_RESEAT_UNREACHABLE,
                        "the request never reached the satellite: restore the paired link, then retry",
                    ),
                    refusal(
                        SATELLITE_RESEAT_UNCERTAIN,
                        "the request was sent but no usable reply came back (reason= names the timeout); the satellite may have reseated: read its seat (AgentGetDaemonInfo, or a read of the live seat's continued_from) and do NOT retry blindly (a retry after success is manager_seat_live)",
                    ),
                    refusal(
                        SATELLITE_RESEAT_REFUSED,
                        "the satellite refused with a code outside this list (no appointment, revoked scope or a non-root seat); inspect it locally",
                    ),
                ];
                R
            }
            Self::SwitchHostPreset => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        "host_tuning_manager_required",
                        "only the current Execute, unpaused manager seat may switch saved presets; refresh AgentGetAuthorityCatalog",
                    ),
                    refusal(
                        "host_tuning_preset_unknown",
                        "run action:tune, or ask the operator to save a named preset through :manager tune",
                    ),
                    refusal(
                        "host_tuning_manager_bound",
                        "the operator's manager bound refuses this value; use another saved preset or ask the operator to change its bounds",
                    ),
                    refusal(
                        "host_tuning_pending",
                        "undo or retry the interrupted switch before selecting another preset",
                    ),
                    refusal(
                        "host_tuning_profile_operator_owned",
                        "omit profile to tune with the saved use preference; only the operator changes it (:manager tune)",
                    ),
                    refusal(
                        crate::satellite_host_tuning::SATELLITE_HOST_TUNING_PEER_NOT_PAIRED,
                        "name an enabled, dispatch-enabled, paired satellite from AgentGetDaemonInfo satellites",
                    ),
                    refusal(
                        crate::satellite_host_tuning::SATELLITE_HOST_TUNING_NOT_GRANTED,
                        "the satellite's operator has not granted this hub host tuning in its inbound policy; ask them",
                    ),
                    refusal(
                        crate::satellite_host_tuning::SATELLITE_HOST_TUNING_PRESET_UNKNOWN,
                        "ask the satellite's operator to save that preset on the satellite",
                    ),
                    refusal(
                        crate::satellite_host_tuning::SATELLITE_HOST_TUNING_BOUND,
                        "the satellite's own operator bounds refuse these values; ask its operator",
                    ),
                    refusal(
                        crate::satellite_host_tuning::SATELLITE_HOST_TUNING_KEY_CONFLICT,
                        "that request_key was used for another action; use a new request_key",
                    ),
                    refusal(
                        crate::satellite_host_tuning::SATELLITE_HOST_TUNING_UNREACHABLE,
                        "the reply was lost or no link answered; retry with the same request_key",
                    ),
                    refusal(
                        crate::satellite_host_tuning::SATELLITE_HOST_TUNING_HELD,
                        "an earlier request with this key did not finish on the satellite; ask its operator to inspect host tuning",
                    ),
                ];
                R
            }
            Self::RequestDeploy => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        DEPLOY_NOT_AUTHORIZED,
                        "only the current appointed manager may request a deploy",
                    ),
                    refusal(
                        DEPLOY_CAPABILITY_REQUIRED,
                        "the operator must grant the Deploy capability first",
                    ),
                    refusal(
                        DEPLOY_EXECUTE_REQUIRED,
                        "deploy needs Execute mode and an unpaused seat",
                    ),
                    refusal(
                        DEPLOY_BINARIES_DIR_NOT_ABSOLUTE,
                        "with peer_id, copy the absolute satellite binaries_dir from its deploy_ready report; the hub never expands ~",
                    ),
                    refusal(
                        DEPLOY_SHA_INVALID,
                        "send the full 40-hex sha of the built commit",
                    ),
                    refusal(
                        DEPLOY_SHA_NOT_QA_GREEN,
                        "build and stage the SHA after qa_green= in the refusal (none: wait for a full-library QA pass); only a real P1 hotfix may send p1_hotfix_reason instead",
                    ),
                    refusal(
                        DEPLOY_HOTFIX_REASON_INVALID,
                        "send p1_hotfix_reason only without cancel: 1-512 bytes, no control characters",
                    ),
                    refusal(
                        DEPLOY_KEY_CONFLICT,
                        "retry with the original request or use a new idempotency_key",
                    ),
                    refusal(
                        DEPLOY_IN_PROGRESS,
                        "wait for the running deploy's wake before requesting another",
                    ),
                    refusal(
                        DEPLOY_SHA_MISMATCH,
                        "rebuild so the staged binaries embed the requested sha, then retry",
                    ),
                    refusal(
                        DEPLOY_NEEDS_SUPERVISOR,
                        "the daemon is not running under rsid-supervisor.sh; ask the operator",
                    ),
                    refusal(
                        DEPLOY_TARGET_MISMATCH,
                        "the supervisor runs a different rsid than a deploy installs; ask the operator to move it (make release-install NOW=1)",
                    ),
                    refusal(
                        "deploy_build_not_supported",
                        "peer deploys require a staged binaries_dir; build:true is local Linux hub only",
                    ),
                    refusal(
                        "deploy_build_platform_unsupported",
                        "request the build on the Linux hub; the Mac satellite cannot restart itself",
                    ),
                    refusal(
                        "deploy_build_failed",
                        "inspect the deploy outcome and its build job; correct the source/build failure and submit a new idempotency_key",
                    ),
                    refusal(
                        "deploy_schema_downgrade",
                        "the staged rsid has a schema below the live one; build from a newer commit",
                    ),
                    refusal(
                        "deploy_restart_budget",
                        "deploy restarts per hour are capped (operator setting deploy_restarts_per_hour, default 2); the refusal ends in retry_after=<RFC3339>, so arm one wake for that time",
                    ),
                    refusal(
                        "deploy_staged_copy_changed",
                        "a staged binary changed before the swap and the deploy rolled back; restage and retry",
                    ),
                    refusal(
                        SATELLITE_TARGET_NOT_AUTHORIZED,
                        "with peer_id every authorization failure looks the same: check pairing, dispatch and declared scope",
                    ),
                    refusal(
                        "satellite_deploy_owner_required",
                        "the satellite needs a live scope root as the deploy owner",
                    ),
                    refusal(
                        "satellite_deploy_unreachable",
                        "no link to the satellite verified; check its daemon and retry",
                    ),
                ];
                R
            }
            Self::TopologyUpsert => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        "topology_invalid_idempotency_key",
                        "use an idempotency_key of at most 128 bytes without NUL",
                    ),
                    refusal(
                        "idempotency_conflict",
                        "the key binds its first request; use a new key for a revised definition",
                    ),
                    refusal(
                        "stale_revision",
                        "re-list the topology and retry with its current expected_revision",
                    ),
                    refusal(
                        "name_conflict",
                        "topology names are unique per owner; choose another name",
                    ),
                ];
                R
            }
            Self::TopologyExecute => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        "idempotency_conflict",
                        "the key binds its first request; use a new key for a changed request",
                    ),
                    refusal(
                        "topology_not_visible",
                        "the topology is not shared or visible to you; list the topologies in your scope",
                    ),
                    refusal(
                        "topology_changed",
                        "the topology was revised; re-list it and execute with the new definition_digest",
                    ),
                ];
                R
            }
            Self::TopologyResolveAttempt => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        "discard_requires_manager",
                        "a lead may inspect, accept or retry in its own Epic; discard needs the manager",
                    ),
                    refusal(
                        "review_accept_requires_manager",
                        "a lead may retry a blocked review; ruling on it (accept) needs the manager",
                    ),
                    refusal(
                        "review_round_unavailable",
                        "no further review round is available; accept the blocked review with a ruling or interrupt",
                    ),
                ];
                R
            }
            Self::TopologyInterrupt => {
                const R: &[AgentControlRefusalV1] = &[refusal(
                    "topology_invalid_expected_row_version",
                    "refresh with AgentTopologyGetExecution and retry with its row_version",
                )];
                R
            }
            Self::TopologyList | Self::TopologyGet | Self::TopologyGetExecution => &[],
            Self::PublishCanvas => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        "invalid_content",
                        "submit the documented HTML string or strict version 1 graph3d object",
                    ),
                    refusal("unsupported_kind", "use html or graph3d"),
                    refusal(
                        "too_large",
                        "fit the 512 KiB decoded payload and 2 MiB request caps",
                    ),
                    refusal(
                        "out_of_scope",
                        "publish from your own live project session and use only an Issue you may read in that project",
                    ),
                    refusal(
                        "storage_full",
                        "the project or hub Canvas quota is full; the operator can explicitly delete items",
                    ),
                    refusal(
                        "idempotency_conflict",
                        "retry exactly or use a new UUID key for a changed request",
                    ),
                    refusal("canvas_busy", "retry with the same UUID key"),
                    refusal("storage_failure", "retry with the same UUID key"),
                ];
                R
            }
            Self::PublishSource => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        crate::agent_publish_source::PUBLISH_FOREIGN_SESSION,
                        "omit source_session_id or pass your own session id; you publish only your own sandbox",
                    ),
                    refusal(
                        crate::agent_publish_source::PUBLISH_NO_SANDBOX,
                        "only a session with a live git-worktree sandbox publishes; commit there first",
                    ),
                    refusal(
                        crate::agent_publish_source::PUBLISH_BUSY,
                        "an earlier publish of your sandbox is still running; wait for it to return, then publish again",
                    ),
                    refusal(
                        "publish_source_not_descendant",
                        "your HEAD no longer contains the allocated source; merge origin/rolling, never rebase the source stack",
                    ),
                    refusal(
                        "publish_source_non_fast_forward",
                        "origin's branch moved ahead of your HEAD; merge it into your branch and publish again (no force exists)",
                    ),
                    refusal(
                        "origin_url_untrusted",
                        "origin was rewritten off the daemon's pin; restore it, never rewrite a remote",
                    ),
                    refusal(
                        "publish_source_no_pin",
                        "the daemon holds no origin pin for this repository (it pins origin at the first sandbox allocation, never at a publish); report it to your manager, who restores the pin",
                    ),
                    refusal(
                        "objects_alternates_untrusted",
                        "the shared object store names another store in objects/info/alternates; remove nothing yourself and report it, the operator clears it",
                    ),
                    refusal(
                        "publish_source_commit_not_in_canonical",
                        "your HEAD is not readable where the daemon pushes from and could not be ingested from your sandbox; do not edit objects/info/alternates, report it to your manager with the paths the refusal names",
                    ),
                    refusal(
                        "publish_source_ingest_too_large",
                        "this publication would bring more new objects into the hub than one publication may carry (the refusal names the counts and limits); do not retry unchanged, drop the generated or vendored files from the commits and report it to your manager if they are needed",
                    ),
                    refusal(
                        "publish_source_ingest_malformed",
                        "git's fsck rejected an object in your commits (the refusal names it and the reason); recreate the commit without it, never with `hash-object --literally`",
                    ),
                    refusal(
                        crate::agent_publish_source::PUBLISH_NO_PREDECESSOR,
                        "continue_predecessor needs a continued_from ancestor of this repository whose publication the daemon recorded; publish your own branch instead",
                    ),
                    refusal(
                        crate::agent_publish_source::PUBLISH_PREDECESSOR_BRANCH_GONE,
                        "the predecessor's remote branch no longer exists (its pull request was merged or closed); publish your own branch instead of recreating it",
                    ),
                    refusal(
                        crate::agent_publish_source::PUBLISH_PREDECESSOR_TIP_MOVED,
                        "origin's predecessor branch is not at the tip the daemon recorded (someone else pushed it); publish once more, and if it refuses again publish your own branch and report the moved branch to your manager",
                    ),
                ];
                R
            }
            Self::PromoteMain => {
                use crate::agent_promote_main::*;
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        PROMOTE_MANAGER_REQUIRED,
                        "only the appointed project manager seat decides a promotion; a portfolio, area or global seat, an Epic lead and every worker are refused",
                    ),
                    refusal(
                        PROMOTE_CAPABILITY_REQUIRED,
                        "the operator grants main_promotion once on the project's manager policy; ask for it instead of promoting yourself",
                    ),
                    refusal(
                        PROMOTE_EXECUTE_REQUIRED,
                        "the granted seat must be in Execute mode and not paused; a paused or Status-mode seat decides nothing",
                    ),
                    refusal(
                        PROMOTE_NO_PROJECT,
                        "the caller's project has no repository to promote in; report it to the operator",
                    ),
                    refusal(
                        PROMOTE_SHA_NOT_ON_ROLLING,
                        "promote only a commit already on origin/rolling (send a full lowercase 40-hex SHA); land it through the merge queue first",
                    ),
                    refusal(
                        PROMOTE_NOT_FAST_FORWARD,
                        "origin/main is not an ancestor of the commit, so the push would rewrite main; promote a commit main already contains (main is never forced)",
                    ),
                    refusal(
                        PROMOTE_NOTHING_TO_PROMOTE,
                        "origin/main already holds this commit; there is nothing to promote",
                    ),
                    refusal(
                        PROMOTE_MAIN_ABSENT,
                        "origin advertises no main branch to advance; report it to the operator",
                    ),
                    refusal(
                        PROMOTE_NOT_QA_GREEN,
                        "no full-library QA pass covers this commit; run one on that exact commit (or promote the QA-passed SHA) and try again",
                    ),
                    refusal(
                        PROMOTE_SOAK_INVALID,
                        "state a soak between 12 and 168 hours",
                    ),
                    refusal(
                        PROMOTE_SOAK_NOT_MET,
                        "a host you named was not read running this commit (or a content-identical descendant) for the stated soak, or the QA pass is younger than it; name hosts the daemon can read (hub or a paired satellite id), wait it out or state the soak the evidence supports",
                    ),
                    refusal(
                        PROMOTE_NO_ORIGIN,
                        "the repository has no daemon-pinned origin to push to; report it to the operator",
                    ),
                    refusal(
                        PROMOTE_GRANT_SPENT,
                        "this idempotency key already spent its single-use grant before its push; repeat the exact request to reconcile a push that landed, else use a fresh key for a new attempt",
                    ),
                    refusal(
                        PROMOTE_PUSH_FAILED,
                        "the push failed and its grant stays spent (it is claimed before any transport); repeat the exact request to reconcile if main moved, else fix the cause and promote again with a fresh key",
                    ),
                    refusal(
                        PROMOTE_NOT_CONFIRMED,
                        "origin did not advertise the promoted commit after the push; read main and report it to the operator, the grant is spent",
                    ),
                    refusal(
                        PROMOTE_UNAVAILABLE,
                        "the daemon could not read the QA receipt, the repository, the remote or the operator notice queue; repeat the exact request, which recovers a push that landed",
                    ),
                    refusal(
                        PROMOTE_NO_REPOSITORY,
                        "the caller has no live git-worktree sandbox, so the daemon has no canonical repository to promote in; run the seat inside its sandbox",
                    ),
                ];
                R
            }
            Self::CancelWake => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        "wake_not_found",
                        "cancel only your own wakes; list them with AgentListWakes",
                    ),
                    refusal(
                        "wake_protected",
                        "program guards and manager watches are daemon-owned and cannot be cancelled; cancel an automatic child or message watch by job_id, not by name",
                    ),
                    refusal(
                        "wake_already_disabled",
                        "the matching wake is already disabled; list enabled wakes with AgentListWakes",
                    ),
                ];
                R
            }
            Self::Halt => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        "agent_verb_scope_denied",
                        "halt yourself, a direct child or a child of an Epic you lead; a manager cannot halt an Epic lead",
                    ),
                    refusal(
                        "agent_halt_target_required",
                        "send session_id for the session to halt, or self_halt: true to halt yourself; empty input halts nothing",
                    ),
                    refusal(
                        "agent_halt_target_conflict",
                        "send either session_id or self_halt: true; self_halt cannot name another session",
                    ),
                ];
                R
            }
            Self::QueryFailureSignatures => {
                const R: &[AgentControlRefusalV1] = &[refusal(
                    "failure_signature_query_invalid",
                    "send test_id, digest (64 lowercase hex) or both; at least one is required",
                )];
                R
            }
            Self::WorkerRoster => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        crate::agent_worker_roster::WORKER_ROSTER_INVALID_REQUEST,
                        "send fields summary|full, limit 1..=256, a non-nil project_id and each state at most once; omit project_id for your own scope",
                    ),
                    refusal(
                        crate::agent_worker_roster::WORKER_ROSTER_NOT_AUTHORIZED,
                        "project_id names a project you do not manage; omit it to list the workers you launched yourself",
                    ),
                    refusal(
                        crate::agent_worker_roster::WORKER_ROSTER_CALLER_UNAVAILABLE,
                        "only a live leaf session lists workers; refresh AgentGetAuthorityCatalog",
                    ),
                    MANAGER_PROJECT_NOT_IN_SCOPE,
                ];
                R
            }
            Self::GetScorecard => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        crate::scorecard::SCORECARD_INVALID_REQUEST,
                        "send days 1..=31, a non-nil project_id and an RFC3339 until, or omit them for the last 7 days of every project you can see",
                    ),
                    refusal(
                        crate::scorecard::SCORECARD_NOT_AUTHORIZED,
                        "project_id names a project outside your own and your portfolio grant; omit it to read every project you can see",
                    ),
                    refusal(
                        crate::scorecard::SCORECARD_CALLER_UNAVAILABLE,
                        "only a live session in a project (or a portfolio seat) reads the scorecard; refresh AgentGetAuthorityCatalog",
                    ),
                ];
                R
            }
            Self::CreateInitiative => {
                const R: &[AgentControlRefusalV1] = initiative_refusals!(
                    refusal(
                        crate::initiatives::INITIATIVE_CREATE_MANAGER_ONLY,
                        "only the current appointed project manager holding IssueCoordinate creates initiatives; an Epic lead or worker asks its manager",
                    ),
                    refusal(
                        crate::initiatives::INITIATIVE_CREATE_OWN_PROJECT_ONLY,
                        "omit project_id or name your own project",
                    ),
                    refusal(
                        crate::initiatives::INITIATIVE_DEPTH_EXCEEDED,
                        "initiatives nest at most five levels; choose a shallower parent",
                    ),
                    refusal(
                        crate::initiatives::INITIATIVE_IDEMPOTENCY_CONFLICT,
                        "this idempotency_key already created a different initiative; use a new key",
                    )
                );
                R
            }
            Self::ListInitiatives => {
                const R: &[AgentControlRefusalV1] = initiative_refusals!();
                R
            }
            Self::PostInitiativeUpdate => {
                const R: &[AgentControlRefusalV1] = initiative_refusals!(refusal(
                    crate::initiatives::INITIATIVE_IDEMPOTENCY_CONFLICT,
                    "this idempotency_key already posted a different update; use a new key",
                ));
                R
            }
            Self::DispatchScope => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        crate::satellite_placement::SATELLITE_PLACEMENT_MANAGER_ONLY,
                        "Only the appointed project manager may switch placement.",
                    ),
                    refusal(
                        crate::satellite_placement::SATELLITE_PLACEMENT_OWN_PROJECT_ONLY,
                        "Omit project_id or name your own project.",
                    ),
                    refusal(
                        crate::satellite_placement::SATELLITE_PLACEMENT_UNKNOWN_PEER,
                        "Use a peer_id that placement_get lists.",
                    ),
                    refusal(
                        crate::satellite_placement::SATELLITE_PLACEMENT_VETOED,
                        "The operator vetoed this peer; leave it off.",
                    ),
                    refusal(
                        "agent_issue_authority_denied",
                        "Use the appointed manager seat with IssueCoordinate.",
                    ),
                    refusal(
                        "dispatch_scope_own_project_only",
                        "Omit project_id or name your own project.",
                    ),
                    refusal(
                        "dispatch_scope_invalid_request",
                        "Use get, set with both UUID arrays, add or remove with issue_id, clear, placement_get, or placement_set with peer_id and enabled. Supply an idempotency_key for writes.",
                    ),
                    refusal(
                        "dispatch_scope_unknown_initiative",
                        "Choose initiatives from this project or clear the restriction.",
                    ),
                    refusal(
                        "dispatch_scope_unknown_issue",
                        "Use Issue IDs in this project.",
                    ),
                    refusal(
                        "dispatch_scope_not_restricted",
                        "Use set to establish a restricted scope before editing its explicit Issue list.",
                    ),
                    refusal(
                        "dispatch_scope_malformed",
                        "Replace or clear the invalid restriction.",
                    ),
                    refusal(
                        "dispatch_scope_unreadable",
                        "Repair the setting or clear it to restore project-wide dispatch.",
                    ),
                    refusal(
                        "dispatch_scope_idempotency_conflict",
                        "Use a new key for a different scope change.",
                    ),
                ];
                R
            }
            Self::DispatchPreview => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        "agent_issue_authority_denied",
                        "Use the appointed manager seat with IssueCoordinate.",
                    ),
                    refusal(
                        "dispatch_scope_own_project_only",
                        "Omit project_id or name your own project.",
                    ),
                    refusal(
                        "dispatch_scope_invalid_request",
                        "Omit proposed_scope or supply mode project, or mode restricted with both UUID arrays.",
                    ),
                    refusal(
                        "dispatch_scope_unknown_initiative",
                        "Use initiative IDs from this project.",
                    ),
                    refusal(
                        "dispatch_scope_unknown_issue",
                        "Use Issue IDs from this project.",
                    ),
                    refusal(
                        "dispatch_scope_malformed",
                        "Preview an explicit scope, or repair the stored restriction before previewing it.",
                    ),
                ];
                R
            }
            Self::PreviewMcpConnectors => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        "mcp_connector_preview_not_authorized",
                        "Only an Epic lead, project manager or covering portfolio seat may preview launch MCP connectors.",
                    ),
                    refusal(
                        "mcp_connector_preview_invalid_project_id",
                        "Omit project_id or pass a valid UUID within your scope.",
                    ),
                    refusal(
                        "required_mcp_connector_name_invalid",
                        "Pass non-empty ASCII connector names without whitespace.",
                    ),
                ];
                R
            }
            Self::GetSeatMcp => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        "agent_status_scope_denied",
                        "Omit session_id for yourself or name a session inside your lead, manager or portfolio scope.",
                    ),
                    refusal(
                        "seat_mcp_invalid_session_id",
                        "Pass a valid non-nil session UUID or omit session_id.",
                    ),
                ];
                R
            }
            Self::LinkInitiativeIssue => {
                const R: &[AgentControlRefusalV1] = initiative_refusals!(refusal(
                    crate::initiatives::INITIATIVE_ISSUE_NOT_FOUND,
                    "name an Issue number of the initiative's project",
                ));
                R
            }
            Self::CreateProject => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        PROJECT_NOT_AUTHORIZED,
                        "only a project manager or portfolio seat in Execute mode (not paused) may call it; re-check AgentGetAuthorityCatalog",
                    ),
                    refusal(
                        PROJECT_NAME_TAKEN,
                        "project names are unique; pick another name",
                    ),
                    refusal(
                        PROJECT_PATH_TAKEN,
                        "another project already registers this directory; ask the operator or use that project",
                    ),
                    refusal(
                        PROJECT_PATH_INVALID,
                        "give an absolute path to an existing directory inside a configured workspace root (with none configured: a strict descendant of the daemon user's home directory, not ~/.rsi-seed)",
                    ),
                    refusal(
                        PROJECT_HARNESS_PROTECTED,
                        "the harness root and its project are operator-only; pick a directory that does not overlap it",
                    ),
                    refusal(
                        PROJECT_ADMIN_UNAVAILABLE,
                        "this session handle cannot refresh project caches; call again after a fresh turn or via seed-rpc",
                    ),
                ];
                R
            }
            Self::UpdateProject => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        PROJECT_NOT_AUTHORIZED,
                        "only a project manager or portfolio seat in Execute mode (not paused) may call it; re-check AgentGetAuthorityCatalog",
                    ),
                    refusal(
                        PROJECT_NOT_IN_SCOPE,
                        "name your own project (project manager) or a project of your grant (portfolio seat)",
                    ),
                    refusal(
                        PROJECT_NAME_TAKEN,
                        "project names are unique; pick another name",
                    ),
                    refusal(
                        PROJECT_PATH_TAKEN,
                        "another project already registers this directory",
                    ),
                    refusal(
                        PROJECT_PATH_INVALID,
                        "give an absolute path to an existing directory inside a configured workspace root (with none configured: a strict descendant of the daemon user's home directory, not ~/.rsi-seed)",
                    ),
                    refusal(
                        PROJECT_HARNESS_PROTECTED,
                        "the harness project's path is operator-only, and no path may overlap the harness root",
                    ),
                    refusal(
                        PROJECT_HAS_LIVE_SESSIONS,
                        "wait until the project's sessions are idle or finished before changing its path",
                    ),
                    refusal(
                        PROJECT_ADMIN_UNAVAILABLE,
                        "this session handle cannot refresh project caches; call again after a fresh turn or via seed-rpc",
                    ),
                ];
                R
            }
            Self::ListSourceWorktreeCohorts
            | Self::AuditSourceWorktreeCohort
            | Self::ApplySourceWorktreeCohort
            | Self::GetSourceWorktreeSettlementRun => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        "storage_control_not_authorized",
                        "refresh your authority catalog; only a current Execute-mode, unpaused PM or portfolio seat granted storage_control may settle",
                    ),
                    refusal(
                        "storage_control_not_in_scope",
                        "choose a repository associated with your covered projects; inspect per-root foreign or unknown ownership dispositions",
                    ),
                    refusal(
                        "storage_control_invalid_request",
                        "match the closed request schema; use the digest and authorization phrase returned by the audit",
                    ),
                    refusal(
                        "storage_control_proof_refused",
                        "inspect reason and audit dispositions; re-audit on drift; retain dirty, non-ancestor or dependent work",
                    ),
                    refusal(
                        "source_settlement_busy",
                        "AgentAuditSourceWorktreeCohort only: a settlement run or another operation holds the repository (data.holder: kind, label, run_id, owner, held_since, repository_path); nothing was written and there is no plan; re-audit after data.retry_after_secs. This read has no idempotency_key: re-ask it as is",
                    ),
                    refusal(
                        "source_settlement_audit_pending",
                        "AgentAuditSourceWorktreeCohort only: the audit of a large cohort is still proving its roots and keeps running in the daemon (data.audit_id); nothing was written and there is no plan yet; re-send the same audit after data.retry_after_secs (arm one resume wake with in_seconds, do not poll) to receive it",
                    ),
                ];
                R
            }
            Self::OperatorTodoUpsert => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        OPERATOR_TODO_NOT_AUTHORIZED,
                        "only a manager node seat (project PM, area or portfolio) may write the operator to-do list; re-check AgentGetAuthorityCatalog",
                    ),
                    refusal(
                        OPERATOR_TODO_INVALID_REQUEST,
                        "send a non-blank todo_key, title and how within the size limits, a priority of 1 to 4, and an idempotency_key",
                    ),
                    refusal(
                        OPERATOR_TODO_TITLE_TOO_LONG,
                        "title is the Ask: one line of at most 60 characters; move the detail under Why: in how",
                    ),
                    refusal(
                        OPERATOR_TODO_OPTIONS_REQUIRED,
                        "write the card in how: a line 'Options:', one '- ' line per option, exactly one marked (pick)",
                    ),
                    refusal(
                        OPERATOR_TODO_SESSION_LINK_REQUIRED,
                        "title or how names a session the stored link would not open; set link to session:<uuid> of the one the operator acts on",
                    ),
                    refusal(
                        OPERATOR_TODO_CLOSED,
                        "the item with this todo_key was already done or dismissed; use a new todo_key for a new item",
                    ),
                    refusal(
                        OPERATOR_TODO_COMMAND_SECRET,
                        "a commands line looks like it carries a credential; remove the secret from the command (name where the operator keeps it instead)",
                    ),
                    refusal(
                        OPERATOR_TODO_LIMIT,
                        "your scope already holds 64 open items; close the ones you observe done or no longer needed",
                    ),
                    refusal(
                        OPERATOR_TODO_IDEMPOTENCY_CONFLICT,
                        "this idempotency_key already carries a different request; use a new key for a changed item",
                    ),
                ];
                R
            }
            Self::StandingDirective => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        STANDING_DIRECTIVE_NOT_AUTHORIZED,
                        "write only to a manager scope strictly below your own seat (a project PM writes to its areas, a portfolio seat to what it covers), and clear only a directive a manager relayed or ruled (a manager ruling only by the scope that wrote it); the operator clears its own",
                    ),
                    refusal(
                        STANDING_DIRECTIVE_INVALID_REQUEST,
                        "set needs scope (project:<uuid>, area:<uuid> or portfolio:<uuid>), non-blank text and provenance within the size limits and an idempotency_key; clear needs only directive_id; expires_in_secs is 1 to 7776000",
                    ),
                    refusal(
                        STANDING_DIRECTIVE_NOT_FOUND,
                        "no directive with this id exists in a scope below yours; read the ids from AgentManagerOverview",
                    ),
                    refusal(
                        STANDING_DIRECTIVE_LIMIT,
                        "the scope already holds 8 active directives; clear one that no longer applies",
                    ),
                    refusal(
                        STANDING_DIRECTIVE_IDEMPOTENCY_CONFLICT,
                        "this idempotency_key already carries a different directive; use a new key",
                    ),
                ];
                R
            }
            Self::OperatorTodoClose => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        OPERATOR_TODO_NOT_AUTHORIZED,
                        "only a manager node seat (project PM, area or portfolio) may close operator to-do items; re-check AgentGetAuthorityCatalog",
                    ),
                    refusal(
                        OPERATOR_TODO_INVALID_REQUEST,
                        "name exactly one of todo_id and todo_key, a status of done or dismissed, and an idempotency_key",
                    ),
                    refusal(
                        OPERATOR_TODO_EVIDENCE_REQUIRED,
                        "record what you observed in evidence; for done also send observed:true, and never mark an item done on the operator's behalf",
                    ),
                    refusal(
                        OPERATOR_TODO_NOT_FOUND,
                        "no item matches; check the todo_key in your own scope or the todo_id the upsert returned",
                    ),
                    refusal(
                        OPERATOR_TODO_NOT_IN_SCOPE,
                        "a project or area seat closes only items of its own scope; ask the owning manager or a portfolio seat",
                    ),
                    refusal(
                        OPERATOR_TODO_IDEMPOTENCY_CONFLICT,
                        "this idempotency_key already carries a different request; use a new key",
                    ),
                ];
                R
            }
            Self::OperatorTodoList => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        OPERATOR_TODO_NOT_AUTHORIZED,
                        "only a manager node seat (project PM, area or portfolio) may list operator to-do items; re-check AgentGetAuthorityCatalog",
                    ),
                    refusal(
                        OPERATOR_TODO_INVALID_REQUEST,
                        "send no parameters; the daemon derives your scope from your seat",
                    ),
                ];
                R
            }
            Self::TopologyVariant => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        "authority_denied",
                        "only a project manager holding the Automation capability may call it; re-check AgentGetAuthorityCatalog",
                    ),
                    refusal(
                        "invalid_params",
                        "propose needs name (xp-...), parent_starter and a typed patch; list takes only state and limit; decide needs variant_id, decision and expected_row_version",
                    ),
                    refusal(
                        "variant_patch_out_of_space",
                        "a variant changes node launch parameters only: shapes params and plan_first, session nodes only; never a review, land, gate or command node, a reviewer, independence, test_filters, close_issue or custody",
                    ),
                    refusal(
                        "variant_parent_not_policy_starter",
                        "name issue-pipeline, issue-pipeline-reviewed or issue-pipeline-post-review as the parent",
                    ),
                    refusal(
                        "variant_launch_not_granted",
                        "every launch the variant would run must be in your allowed_launches; choose a granted provider, model and effort",
                    ),
                    refusal(
                        "variant_name_taken",
                        "a variant of this project already has that name; choose another",
                    ),
                    refusal(
                        "capability_denied",
                        "decide needs the appointed manager seat holding both the Topology and the Automation capability",
                    ),
                    refusal(
                        "manager_not_execute",
                        "decide is a write: ask the operator to set the manager policy mode to execute, then retry",
                    ),
                    refusal(
                        "paused",
                        "the operator paused the manager or seat; wait for the resume, then retry",
                    ),
                    refusal(
                        "variant_not_in_project",
                        "decide only your own project's variants; list them with AgentTopologyVariant list",
                    ),
                    refusal(
                        "variant_stale_row_version",
                        "list the variants again and decide on the current row_version",
                    ),
                    refusal(
                        "variant_illegal_transition",
                        "only a proposed variant is approved or rejected, and only an approved one is revoked",
                    ),
                ];
                R
            }
            Self::TopologyExperiment => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        "authority_denied",
                        "only a project manager holding the Automation capability may call it; re-check AgentGetAuthorityCatalog",
                    ),
                    refusal(
                        "invalid_params",
                        "create needs config; start, pause, resume and stop need experiment_id; conclude needs experiment_id, outcome and note",
                    ),
                    refusal(
                        "experiment_variant_not_approved",
                        "every variant arm names an approved digest of this project and parent; approve one with AgentTopologyVariant decide and list them with state=approved",
                    ),
                    refusal(
                        "experiment_share_cap_exceeded",
                        "max_share_bp is at most 3000: experimental arms take at most 30% of dispatches",
                    ),
                    refusal(
                        "experiment_parent_not_dispatch_route",
                        "name issue-pipeline: it is the auto-dispatch route whose Issues can be enrolled",
                    ),
                    refusal(
                        "experiment_already_live",
                        "one experiment runs per project, parent and class; stop or conclude the live one first",
                    ),
                    refusal(
                        "experiment_illegal_transition",
                        "start a draft, pause a running, resume a paused, stop any draft, running or paused experiment, conclude a running, paused or stopped one",
                    ),
                    refusal(
                        "experiment_stale_row_version",
                        "list the experiments again and act on the current row",
                    ),
                ];
                R
            }
            Self::GlobalOverview => {
                const R: &[AgentControlRefusalV1] = &[refusal(
                    GLOBAL_MANAGER_NOT_SEAT,
                    "only the operator-appointed global seat may call it; re-check AgentGetAuthorityCatalog",
                )];
                R
            }
            Self::ManagerOverview => {
                const R: &[AgentControlRefusalV1] = &[refusal(
                    MANAGER_TIER_NOT_NODE_SEAT,
                    "only a manager seat (area, project or portfolio node) has a node to read; re-check AgentGetAuthorityCatalog",
                )];
                R
            }
            Self::GlobalSend => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        GLOBAL_MANAGER_NOT_SEAT,
                        "only the operator-appointed global seat may call it; re-check AgentGetAuthorityCatalog",
                    ),
                    refusal(
                        GLOBAL_PROJECT_NOT_IN_GRANT,
                        "name a project from AgentGlobalOverview; the operator owns the project list",
                    ),
                    refusal(
                        GLOBAL_PROJECT_HAS_NO_MANAGER,
                        "appoint a project manager with AgentGlobalAppointManager first",
                    ),
                    refusal(
                        GLOBAL_MANAGER_IDEMPOTENCY_CONFLICT,
                        "replay the original content or use a new idempotency_key",
                    ),
                    refusal(
                        GLOBAL_MANAGER_MAILBOX_FULL,
                        "wait for the recipient to take its queued messages",
                    ),
                    TARGET_UNWAKEABLE,
                ];
                R
            }
            Self::GlobalAppointManager => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        GLOBAL_MANAGER_NOT_SEAT,
                        "only the operator-appointed global seat may call it; re-check AgentGetAuthorityCatalog",
                    ),
                    refusal(
                        MANAGER_APPOINTMENT_EPOCH_STALE,
                        "this unfinished appointment was reserved under an older authority epoch after a grant edit; refresh your grant (AgentGlobalOverview) and retry with a new idempotency_key",
                    ),
                    refusal(
                        GLOBAL_PROJECT_NOT_IN_GRANT,
                        "name a project from AgentGlobalOverview; the operator owns the project list",
                    ),
                    refusal(
                        GLOBAL_LAUNCH_NOT_ALLOWED,
                        "pick a launch from your grant's allowed_launches",
                    ),
                    refusal(
                        GLOBAL_MANAGER_IDEMPOTENCY_CONFLICT,
                        "replay the original content or use a new idempotency_key",
                    ),
                    refusal(
                        "manager_node_root_has_active_delegates",
                        "the current project manager has active area delegates; ask it to revoke them first",
                    ),
                    refusal(
                        MANAGER_DIRECT_REPORT_CAP,
                        "you already have max_direct_reports children and project managers; revoke one or ask the operator",
                    ),
                ];
                R
            }
            Self::ManagerAppointChild => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        GLOBAL_MANAGER_NOT_SEAT,
                        "only an active portfolio node seat may call it; re-check AgentGetAuthorityCatalog",
                    ),
                    refusal(
                        MANAGER_APPOINTMENT_EPOCH_STALE,
                        "this unfinished appointment was reserved under an older authority epoch after a grant edit; refresh your grant (AgentManagerOverview) and retry with a new idempotency_key",
                    ),
                    refusal(
                        PORTFOLIO_INVALID_REQUEST,
                        "a parameter is invalid for this target; read the named field (handoff is accepted only for target:{kind:\"portfolio\", node_id:<uuid>} seat replacement, not target:{kind:\"project\"} or a new portfolio child)",
                    ),
                    refusal(
                        crate::global_manager::MANAGER_PROJECT_NOT_IN_SCOPE,
                        "name projects of your own coverage; a child's coverage is a strict subset of yours",
                    ),
                    refusal(
                        GLOBAL_LAUNCH_NOT_ALLOWED,
                        "pick a launch from your grant's allowed_launches",
                    ),
                    refusal(
                        MANAGER_SCOPE_NOT_NARROWED,
                        "a child covers a strict subset of your projects; act in the rest yourself",
                    ),
                    refusal(
                        MANAGER_SCOPE_OVERLAP,
                        "another child already covers one of these projects; narrow the set or revoke that child",
                    ),
                    refusal(
                        MANAGER_DIRECT_REPORT_CAP,
                        "you already have max_direct_reports children and project managers; revoke one or ask the operator",
                    ),
                    refusal(
                        MANAGER_CAPABILITY_WIDENED,
                        "give the child only capabilities and launches you hold",
                    ),
                    refusal(
                        MANAGER_ALLOWANCE_EXCEEDED,
                        "set every finite allowance strictly below yours and max_direct_reports at most yours",
                    ),
                    refusal(
                        MANAGER_CHILD_OPERATOR_GRANTED,
                        "the operator granted that child; only the operator re-seats it",
                    ),
                    refusal(
                        MANAGER_NODE_NOT_IN_SCOPE,
                        "name a child node your node granted",
                    ),
                    refusal(
                        MANAGER_NODE_ROOT_OPERATOR_ONLY,
                        "only the operator creates roots, adopts or re-parents",
                    ),
                    refusal(
                        MANAGER_NODE_STALE,
                        "re-read the child's grant version and retry",
                    ),
                    refusal(
                        PORTFOLIO_IDEMPOTENCY_CONFLICT,
                        "replay the original content or use a new idempotency_key",
                    ),
                    refusal(
                        "manager_node_root_has_active_delegates",
                        "the current project manager has active area delegates; ask it to revoke them first",
                    ),
                ];
                R
            }
            Self::ManagerRevokeChild => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        GLOBAL_MANAGER_NOT_SEAT,
                        "only an active portfolio node seat may call it; re-check AgentGetAuthorityCatalog",
                    ),
                    refusal(
                        MANAGER_CHILD_OPERATOR_GRANTED,
                        "the operator granted that child; ask the operator to revoke it",
                    ),
                    refusal(
                        MANAGER_NODE_NOT_IN_SCOPE,
                        "name a child node your node granted",
                    ),
                    refusal(
                        MANAGER_NODE_STALE,
                        "re-read the child's grant version and retry",
                    ),
                ];
                R
            }
            Self::ReportToGlobal => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        crate::manager_report::MANAGER_REPORT_OPENING_REQUIRED,
                        "line 1 the result, line 2 `Operator: none` or what the operator must do (160 characters each); send again under the same idempotency_key",
                    ),
                    refusal(
                        GLOBAL_REPORT_NOT_AUTHORIZED,
                        "only the current project manager of a project in the global grant may report up",
                    ),
                    refusal(
                        GLOBAL_MANAGER_IDEMPOTENCY_CONFLICT,
                        "replay the original content or use a new idempotency_key",
                    ),
                    refusal(
                        GLOBAL_MANAGER_MAILBOX_FULL,
                        "wait for the global manager to take its queued messages",
                    ),
                    TARGET_UNWAKEABLE,
                ];
                R
            }
            Self::ReportUp => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        crate::manager_report::MANAGER_REPORT_OPENING_REQUIRED,
                        "line 1 the result, line 2 `Operator: none` or what the operator must do (160 characters each); send again under the same idempotency_key",
                    ),
                    refusal(
                        MANAGER_TIER_NOT_NODE_SEAT,
                        "only a manager seat (area, project or portfolio node) reports up; re-check AgentGetAuthorityCatalog",
                    ),
                    refusal(
                        MANAGER_TIER_TARGET_VACANT,
                        "the manager above you has no live seat; ask the operator to appoint one",
                    ),
                    refusal(
                        MANAGER_TIER_IDEMPOTENCY_CONFLICT,
                        "replay the original content or use a new idempotency_key",
                    ),
                    refusal(
                        MANAGER_TIER_MAILBOX_FULL,
                        "wait for the recipient to take its queued messages",
                    ),
                    TARGET_UNWAKEABLE,
                ];
                R
            }
            Self::SendDown => {
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        MANAGER_TIER_NOT_NODE_SEAT,
                        "only a manager seat (area, project or portfolio node) sends down; re-check AgentGetAuthorityCatalog",
                    ),
                    refusal(
                        MANAGER_TARGET_NOT_DESCENDANT,
                        "mail goes down only: name a node below yours, never your own or an ancestor (report up with AgentReportUp)",
                    ),
                    MANAGER_PROJECT_NOT_IN_SCOPE,
                    refusal(
                        MANAGER_TIER_TARGET_UNKNOWN,
                        "name an existing node (AgentGlobalOverview lists your projects)",
                    ),
                    refusal(
                        MANAGER_TIER_TARGET_VACANT,
                        "that node has no live seat; appoint one first",
                    ),
                    refusal(
                        MANAGER_TIER_IDEMPOTENCY_CONFLICT,
                        "replay the original content or use a new idempotency_key",
                    ),
                    refusal(
                        MANAGER_TIER_MAILBOX_FULL,
                        "wait for the recipient to take its queued messages",
                    ),
                    TARGET_UNWAKEABLE,
                ];
                R
            }
            Self::GetDaemonInfo => {
                const R: &[AgentControlRefusalV1] = &[refusal(
                    "daemon_info_not_authorized",
                    "only the appointed manager, the current lead of your Epic or a portfolio seat may read it",
                )];
                R
            }
            Self::ReserveSuccessor => {
                use crate::agent_coordination::{
                    AGENT_SUCCESSOR_PORTFOLIO_FIELD_UNSUPPORTED,
                    AGENT_SUCCESSOR_PORTFOLIO_KIND_MISMATCH,
                    AGENT_SUCCESSOR_PORTFOLIO_ROTATION_DISABLED,
                    AGENT_SUCCESSOR_PORTFOLIO_ROTATION_FAILED,
                    AGENT_SUCCESSOR_PORTFOLIO_SEAT_MISMATCH,
                };
                const R: &[AgentControlRefusalV1] = &[
                    refusal(
                        "agent_successor_caller_is_not_current_epic_lead",
                        "only the current lead of your Epic, or a portfolio (global) seat, passes its own seat",
                    ),
                    refusal(
                        "agent_successor_predecessor_already_continued",
                        "your seat already has a successor; end your turn and let it take over",
                    ),
                    refusal(
                        "agent_successor_idempotency_conflict",
                        "replay the original request or use a new idempotency_key",
                    ),
                    refusal(
                        AGENT_SUCCESSOR_PORTFOLIO_ROTATION_DISABLED,
                        "the operator turned context rotation off; tell the operator (report up) instead",
                    ),
                    refusal(
                        AGENT_SUCCESSOR_PORTFOLIO_FIELD_UNSUPPORTED,
                        "a portfolio seat sends kind, query and idempotency_key only: the successor launch comes from the node grant",
                    ),
                    refusal(
                        AGENT_SUCCESSOR_PORTFOLIO_KIND_MISMATCH,
                        "send your own session kind, named in the refusal",
                    ),
                    refusal(
                        AGENT_SUCCESSOR_PORTFOLIO_ROTATION_FAILED,
                        "the seat's last rotation failed and the operator was told; wait for the operator's ruling",
                    ),
                    refusal(
                        AGENT_SUCCESSOR_PORTFOLIO_SEAT_MISMATCH,
                        "your effective coordinator seat takes precedence over your portfolio grant; use that seat's succession control",
                    ),
                ];
                R
            }
            Self::GetStatus
            | Self::ListWakes
            | Self::SubmitReviewReceipt
            | Self::ManagerDelegateNode
            | Self::ManagerEscalate
            | Self::ManagerListEscalations
            | Self::ManagerResolveEscalation
            | Self::ListJobs => &[],
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::agent_control_schema::{AgentControlVerbV1, agent_control_catalog_v1};
    use std::collections::BTreeSet;

    #[test]
    fn every_verb_has_an_example_that_validates_against_its_schema() {
        for descriptor in agent_control_catalog_v1() {
            let example = descriptor.verb.example();
            assert!(
                example.is_object(),
                "{} example must be a params object",
                descriptor.method
            );
            assert_eq!(
                descriptor.verb.validate_params(&example),
                Ok(()),
                "{} example must validate",
                descriptor.method
            );
            let schema = descriptor.parameters();
            let properties = schema["properties"].as_object().unwrap();
            for key in example.as_object().unwrap().keys() {
                assert!(
                    properties.contains_key(key),
                    "{} example field {key} is absent from its schema",
                    descriptor.method
                );
            }
            for required in schema["required"].as_array().into_iter().flatten() {
                assert!(
                    example.get(required.as_str().unwrap()).is_some(),
                    "{} example omits required field {required}",
                    descriptor.method
                );
            }
        }
    }

    #[test]
    fn topology_variant_lists_the_decision_mode_and_pause_refusals_8693() {
        let codes: Vec<&str> = AgentControlVerbV1::TopologyVariant
            .refusals()
            .iter()
            .map(|refusal| refusal.code)
            .collect();
        for code in ["manager_not_execute", "paused"] {
            assert!(codes.contains(&code), "{code} missing from {codes:?}");
        }
    }

    #[test]
    fn refusals_are_unique_stable_codes_with_a_next_action() {
        let mut without_refusals = BTreeSet::new();
        for descriptor in agent_control_catalog_v1() {
            let refusals = descriptor.verb.refusals();
            if refusals.is_empty() {
                without_refusals.insert(descriptor.method);
            }
            let mut seen = BTreeSet::new();
            for refusal in refusals {
                assert!(
                    !refusal.code.is_empty()
                        && refusal.code.bytes().all(|b| {
                            b.is_ascii_lowercase()
                                || b.is_ascii_digit()
                                || b == b'_'
                                || b == b':'
                                || b.is_ascii_uppercase()
                        }),
                    "{}: bad refusal code {:?}",
                    descriptor.method,
                    refusal.code
                );
                assert!(
                    refusal.next_action.len() > 8,
                    "{}: {} needs a next_action",
                    descriptor.method,
                    refusal.code
                );
                assert!(
                    seen.insert(refusal.code),
                    "{}: duplicate refusal {}",
                    descriptor.method,
                    refusal.code
                );
            }
        }
        // Verbs whose refusals are still free-text: pinned so a verb cannot
        // silently lose or skip its refusal list. Shrink this set, never grow it.
        assert_eq!(
            without_refusals,
            BTreeSet::from([
                "AgentGetStatus",
                "AgentListJobs",
                "AgentListWakes",
                "AgentManagerDelegateNode",
                "AgentManagerEscalate",
                "AgentManagerListEscalations",
                "AgentManagerResolveEscalation",
                "AgentSubmitReviewReceipt",
                "AgentTopologyGet",
                "AgentTopologyGetExecution",
                "AgentTopologyList",
            ])
        );
    }

    #[test]
    fn job_read_guidance_describes_bounded_review_scope_and_generic_unavailability() {
        let descriptor = agent_control_catalog_v1()
            .iter()
            .find(|descriptor| descriptor.verb == AgentControlVerbV1::GetJob)
            .unwrap();
        for guidance in [
            "newest four eligible implementer sessions",
            "newest 64 handoffs",
            "Recipe jobs and copied IDs alone do not qualify",
            "absent or inaccessible",
            "Reading a receipt does not prove it verifies the reviewed SHA",
            "no List, watch, cancel or ownership authority",
        ] {
            assert!(descriptor.description.contains(guidance), "{guidance}");
        }
        let schema = descriptor.parameters();
        assert!(
            schema["properties"]["job_id"]["description"]
                .as_str()
                .unwrap()
                .contains("current read scope")
        );
        let refusal = AgentControlVerbV1::GetJob
            .refusals()
            .iter()
            .find(|refusal| refusal.code == crate::agent_jobs::JOB_NOT_FOUND)
            .unwrap();
        assert!(refusal.next_action.contains("absent or inaccessible"));
        assert!(refusal.next_action.contains("does not distinguish them"));
        assert!(
            refusal
                .next_action
                .contains("eligible implementer scoped_test")
        );
        assert!(
            refusal
                .next_action
                .contains("Recover your own ids with AgentListJobs")
        );
        assert_eq!(descriptor.verb.example()["fields"], "compact");
    }

    #[test]
    fn publish_source_lists_every_predecessor_refusal_8812() {
        use crate::agent_publish_source::{
            PUBLISH_NO_PREDECESSOR, PUBLISH_PREDECESSOR_BRANCH_GONE, PUBLISH_PREDECESSOR_TIP_MOVED,
        };
        let codes: Vec<&str> = AgentControlVerbV1::PublishSource
            .refusals()
            .iter()
            .map(|refusal| refusal.code)
            .collect();
        for code in [
            PUBLISH_NO_PREDECESSOR,
            PUBLISH_PREDECESSOR_BRANCH_GONE,
            PUBLISH_PREDECESSOR_TIP_MOVED,
        ] {
            assert!(codes.contains(&code), "{code} missing from {codes:?}");
        }
    }

    #[test]
    fn schedule_wake_advertises_the_displaced_seat_refusal_6184() {
        let refusal = AgentControlVerbV1::ScheduleWake
            .refusals()
            .iter()
            .find(|r| r.code == crate::wake_predicate::WAKE_SEAT_DISPLACED)
            .expect("the displaced-seat wake refusal is advertised");
        assert!(refusal.next_action.contains("holds it now"));
        assert!(refusal.next_action.contains("end your turn"));
    }

    #[test]
    fn manager_control_says_where_to_read_the_succession_fence() {
        let refusal = AgentControlVerbV1::ManagerControl
            .refusals()
            .iter()
            .find(|r| r.code == "manager_succession_authority_changed")
            .expect("the stale succession fence refusal is advertised");
        for needle in [
            "authority_epoch",
            "custody_generation",
            "AgentManagerInspect {\"section\":\"overview\"}",
        ] {
            assert!(refusal.next_action.contains(needle), "{needle}");
        }
    }

    #[test]
    fn manager_control_advertises_the_disabled_rotation_refusal_without_destructive_advice() {
        let refusal = AgentControlVerbV1::ManagerControl
            .refusals()
            .iter()
            .find(|r| r.code == "manager_succession_rotation_disabled")
            .expect("succeed_manager's early rotation-policy refusal is advertised");
        assert!(refusal.next_action.contains("ask the operator"));
        assert!(refusal.next_action.contains("do not cancel wakes"));
    }

    #[test]
    fn queue_disabled_refusal_routes_to_the_operator_and_preserves_the_commit() {
        let refusal = AgentControlVerbV1::EnqueueLandingSource
            .refusals()
            .iter()
            .find(|r| r.code == crate::rolling_queue::QUEUE_DISABLED)
            .expect("queue_disabled is advertised");
        for guidance in [
            "operator setting",
            "keep the commit pushed",
            "AgentReportUp",
            "AgentReportToHub on a satellite",
            "rsi land or EnqueueRollingQueueSource",
            "AgentEnqueueLandingSource {derive_filters:true}",
            "Agents never run the lander directly",
        ] {
            assert!(refusal.next_action.contains(guidance), "{guidance}");
        }
    }

    #[test]
    fn satellite_reseat_policy_refusals_name_the_operator_recovery_path() {
        let refusals = AgentControlVerbV1::ReseatSatelliteManager.refusals();
        for code in [
            "target_not_authorized",
            crate::manager_reseat::SATELLITE_RESEAT_BOUNDS,
        ] {
            let action = refusals
                .iter()
                .find(|r| r.code == code)
                .unwrap()
                .next_action;
            assert!(action.contains("operator"), "{code}");
            assert!(
                action.contains("ReseatHarnessManager on the satellite"),
                "{code}"
            );
        }
        let bounds = refusals
            .iter()
            .find(|r| r.code == crate::manager_reseat::SATELLITE_RESEAT_BOUNDS)
            .unwrap()
            .next_action;
        for guidance in [
            "explicit model",
            "ancestor ceilings",
            "ConfigureHarnessManagerPolicy",
            "ConfigurePortfolioNodeLaunches",
        ] {
            assert!(bounds.contains(guidance), "{guidance}");
        }
    }

    #[test]
    fn typed_refusal_families_match_their_wire_codes() {
        let codes =
            |verb: AgentControlVerbV1| verb.refusals().iter().map(|r| r.code).collect::<Vec<_>>();
        assert!(codes(AgentControlVerbV1::ContinueChild).contains(&"agent_continue_stale_cursor"));
        assert!(codes(AgentControlVerbV1::ArchiveChild).contains(&"agent_archive_stale_cursor"));
        assert!(codes(AgentControlVerbV1::SendMessage).contains(&"agent_message_target_terminal"));
        assert!(codes(AgentControlVerbV1::UpdateIssue).contains(&"stale_version"));
        assert!(codes(AgentControlVerbV1::SubmitJob).contains(&"job_kind_not_authorized"));
        assert!(
            codes(AgentControlVerbV1::SubmitJob)
                .contains(&crate::agent_jobs::JOB_PLATFORM_UNSUPPORTED)
        );
    }

    /// #4191: the Rust tool's refusal codes are listed for the verbs that can
    /// emit them only when the runner switch is on; off, the list is the
    /// unchanged static one.
    #[test]
    fn rust_tool_refusals_follow_the_runner_switch() {
        use crate::agent_jobs::{
            RUST_TOOL_PROBE_BOUND_EXCEEDED, SCOPED_TEST_RUST_TOOL_BUILD_FAILED,
            SCOPED_TEST_RUST_TOOL_MISMATCH, SCOPED_TEST_RUST_TOOL_MISSING,
            SCOPED_TEST_RUST_TOOL_NOT_SHIPPED, SCOPED_TEST_RUST_TOOL_UNPROVABLE,
            SCOPED_TEST_RUST_TOOL_UNSUPPORTED_PLATFORM,
        };
        let codes = |verb: AgentControlVerbV1, rust: bool| {
            verb.refusals_for_runner(rust)
                .iter()
                .map(|r| r.code)
                .collect::<Vec<_>>()
        };
        for descriptor in agent_control_catalog_v1() {
            assert_eq!(
                descriptor.verb.refusals_for_runner(false),
                descriptor.verb.refusals().to_vec(),
                "{}",
                descriptor.method
            );
            let with = codes(descriptor.verb, true);
            let unique: BTreeSet<_> = with.iter().collect();
            assert_eq!(unique.len(), with.len(), "{}", descriptor.method);
            for refusal in descriptor.verb.rust_tool_refusals() {
                assert!(refusal.next_action.len() > 8, "{}", refusal.code);
            }
        }
        let job = codes(AgentControlVerbV1::SubmitJob, true);
        for code in [
            SCOPED_TEST_RUST_TOOL_NOT_SHIPPED,
            SCOPED_TEST_RUST_TOOL_MISSING,
            SCOPED_TEST_RUST_TOOL_MISMATCH,
            SCOPED_TEST_RUST_TOOL_UNPROVABLE,
            SCOPED_TEST_RUST_TOOL_UNSUPPORTED_PLATFORM,
            SCOPED_TEST_RUST_TOOL_BUILD_FAILED,
        ] {
            assert!(job.contains(&code), "AgentSubmitJob lists {code}");
        }
        let queue = codes(AgentControlVerbV1::EnqueueLandingSource, true);
        for code in [
            SCOPED_TEST_RUST_TOOL_BUILD_FAILED,
            RUST_TOOL_PROBE_BOUND_EXCEEDED,
        ] {
            assert!(
                queue.contains(&code),
                "AgentEnqueueLandingSource lists {code}"
            );
        }
    }

    #[test]
    fn create_issue_refusals_include_home_project_issue_refused_route_8726() {
        let code = crate::types::Project::HOME_ISSUE_REFUSED;
        let entry = AgentControlVerbV1::CreateIssue
            .refusals()
            .iter()
            .find(|refusal| refusal.code == code)
            .expect("AgentCreateIssue refusals must list home_project_issue_refused");
        assert!(
            entry.next_action.contains("AgentCreateIssue"),
            "{}",
            entry.next_action
        );
        assert!(
            entry.next_action.contains("project_id"),
            "{}",
            entry.next_action
        );
        assert!(
            entry.next_action.contains("shared label"),
            "{}",
            entry.next_action
        );
        assert!(
            !AgentControlVerbV1::ListIssues
                .refusals()
                .iter()
                .any(|refusal| refusal.code == code)
        );
    }

    #[test]
    fn submit_job_profile_refusals_name_verification_profile_topic_7296() {
        let topic = crate::agent_authority_catalog::VERIFICATION_PROFILE_PLAYBOOK_TOPIC;
        let refusals = AgentControlVerbV1::SubmitJob.refusals();
        for code in [
            crate::agent_jobs::JOB_RECIPE_INVALID,
            crate::agent_jobs::PROJECT_VERIFICATION_PROFILE_INVALID,
        ] {
            let entry = refusals
                .iter()
                .find(|entry| entry.code == code)
                .unwrap_or_else(|| panic!("AgentSubmitJob refusals missing {code}"));
            assert!(
                entry.next_action.contains(topic),
                "{code} next_action missing `{topic}`: {}",
                entry.next_action
            );
        }
    }
}
