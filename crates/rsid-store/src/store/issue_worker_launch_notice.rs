//! #4508: an Issue-bound launch that ends `blocked` or `failed` wakes the
//! project's current manager seat once, with a typed reason.
//!
//! The action's own `action_result` notice belongs to the scope the launch ran
//! under. This notice is project-wide (subject
//! `issue_worker_launch_ended:<operation>`), so a seat rotation carries it to
//! the successor like the other project-wide subjects, and it is actionable,
//! so a spent turn budget never holds it. It names the Issue, the reserved
//! worker id, the terminal state, the typed reason (`provider_circuit_open`,
//! `root_busy` or the action's outcome code) and the launcher watches the
//! daemon retired because the worker session never existed.
//!
//! Written inside the transaction that finishes the action, so the terminal
//! receipt and its notice commit together. Idempotent per operation.

use super::Store;
use super::manager_actions::ManagerActionOperationV2;
use crate::error::Result;
use rsi_common::harness_manager_v2::{ManagerActionReceiptV2, ManagerActionStateV2};
use rusqlite::{OptionalExtension, params};
use serde_json::json;
use uuid::Uuid;

/// Subject prefix of the notice: `issue_worker_launch_ended:<operation>`.
pub const ISSUE_WORKER_LAUNCH_ENDED_PREFIX: &str = "issue_worker_launch_ended:";
/// `record_kind` of the notice and the roster row's `state`.
pub const ISSUE_WORKER_LAUNCH_BLOCKED: &str = "launch_blocked";

/// The typed reason a launch ended without its worker: the provider circuit
/// and the custody stripe are named, anything else keeps the action outcome.
#[must_use]
pub fn launch_blocked_reason(outcome: &str, detail: Option<&str>) -> String {
    let detail = detail.unwrap_or_default();
    if detail.contains("provider circuit is open") {
        "provider_circuit_open".into()
    } else if detail.contains("root_busy") || outcome.contains("root_busy") {
        "root_busy".into()
    } else {
        outcome.into()
    }
}

impl Store {
    /// Record the notice for `receipt` (the finished receipt of `operation`)
    /// on the caller's open transaction. Returns whether a notice was written:
    /// nothing for a launch that is not Issue-bound, did not end `blocked` or
    /// `failed`, or whose project has no live manager seat.
    pub(super) fn record_issue_worker_launch_ended_notice_on(
        &self,
        operation: &ManagerActionOperationV2,
        receipt: &ManagerActionReceiptV2,
        retired_watches: &[Uuid],
    ) -> Result<bool> {
        let state = match receipt.state {
            ManagerActionStateV2::Blocked => "blocked",
            ManagerActionStateV2::Failed => "failed",
            _ => return Ok(false),
        };
        let Some(binding) = operation.context.issue_binding.as_ref() else {
            return Ok(false);
        };
        let Some(config) = self.get_harness_manager_notice_config(operation.project_id)? else {
            return Ok(false);
        };
        if config.current_session_id.is_none() || config.is_revoked() {
            return Ok(false);
        }
        let subject = format!("{ISSUE_WORKER_LAUNCH_ENDED_PREFIX}{}", receipt.operation_id);
        let version = receipt.row_version.to_string();
        let exists: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM harness_manager_notices
             WHERE project_id=?1 AND kind='ledger_change' AND subject_id=?2)",
            params![operation.project_id.to_string(), subject],
            |row| row.get(0),
        )?;
        if exists {
            return Ok(false);
        }
        let issue: Option<i64> = self
            .conn
            .query_row(
                "SELECT display_number FROM issues WHERE id=?1 AND project_id=?2",
                params![
                    binding.issue_id.to_string(),
                    operation.project_id.to_string()
                ],
                |row| row.get(0),
            )
            .optional()?;
        let worker = receipt
            .target_session_id
            .or(operation.context.target_session_id);
        let worker_exists = match worker {
            Some(id) => self.get_session(id)?.is_some(),
            None => false,
        };
        let outcome = receipt.outcome.as_deref().unwrap_or_default();
        let reason = launch_blocked_reason(outcome, receipt.outcome_detail.as_deref());
        let issue_text = issue.map_or_else(|| "its Issue".to_owned(), |n| format!("Issue #{n}"));
        let worker_text = worker.map_or_else(|| "no worker id".to_owned(), |id| id.to_string());
        let session_text = if worker_exists {
            "its session ended before it ran"
        } else {
            "no worker session exists"
        };
        let detail = format!(
            "[rsi daemon, #4508 launch_blocked] The worker launch {op} for {issue_text} ended \
             {state} ({reason}); worker {worker_text}: {session_text}. Nothing runs for the \
             Issue until you relaunch it. Live state: AgentManagerGetAction {op}.",
            op = receipt.operation_id,
        );
        let record = json!({
            "record_kind": ISSUE_WORKER_LAUNCH_BLOCKED,
            "operation_id": receipt.operation_id,
            "issue": issue,
            "worker_session_id": worker,
            "worker_session_exists": worker_exists,
            "action_state": state,
            "reason": reason,
            "outcome": outcome,
            "outcome_detail": receipt.outcome_detail,
            "retired_watch_ids": retired_watches,
            "detail": detail,
        });
        self.ensure_manager_action_watch(&config, &format!("{subject}:{version}"))?; // sql-dynamic-ok: watch signature, not SQL
        let (job_id, _, _) = self.manager_action_watch_identity(&config);
        self.insert_ledger_notice(
            &config,
            job_id,
            subject,
            version,
            &record,
            &super::harness_manager_v2::now(),
        )?;
        self.refresh_manager_notice_job(job_id)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::launch_blocked_reason;

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn launch_blocked_reason_names_the_circuit_and_the_custody_stripe() {
        assert_eq!(
            launch_blocked_reason(
                "manager_v2_lifecycle_unconfirmed",
                Some("Policy denied: provider circuit is open")
            ),
            "provider_circuit_open"
        );
        assert_eq!(
            launch_blocked_reason(
                "manager_v2_lifecycle_unconfirmed",
                Some("sandbox_custody:root_busy")
            ),
            "root_busy"
        );
        assert_eq!(
            launch_blocked_reason("manager_v2_launch_timeout_provider", None),
            "manager_v2_launch_timeout_provider"
        );
    }
}
