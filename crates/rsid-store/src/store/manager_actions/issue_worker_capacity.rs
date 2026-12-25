use super::ACTION_KIND;
use crate::error::Result;
use crate::store::Store;
use crate::store::transient_heal::CAPACITY_RESUME_MAX_ATTEMPTS;
use crate::store_support::provider_defaults::is_provider_capacity_stop_reason;
use chrono::{DateTime, Duration, Utc};
use rsi_common::harness_manager_v2::ManagerLaunchChoiceV2;
use rsi_common::types::{Session, SessionStatus};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Relaunches per Issue-bound launch chain before the manager is notified.
pub const CAPACITY_MAX_RETRIES: u8 = 4;

const HOLD_GRACE_SECS: i64 = 300;

/// The substitution (or same-launch retry) journalled on the relaunch's
/// Issue binding; visible on the action record and in the Issue note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapacityRetryV1 {
    /// The failed launch action this one replaces.
    pub predecessor_operation: Uuid,
    /// The failed worker (its manager watch is retired on admission).
    pub predecessor_worker: Uuid,
    /// 1-based relaunch number in the chain.
    pub attempt: u8,
    pub from: ManagerLaunchChoiceV2,
    pub to: ManagerLaunchChoiceV2,
    /// The relaunch continues the failed worker's committed work
    /// (`continue_from` = the failed worker) instead of restarting the brief.
    #[serde(default)]
    pub continued: bool,
}

/// `Provider/model[/effort]`, the form every capacity note names a launch in.
fn launch_name(launch: &ManagerLaunchChoiceV2) -> String {
    format!(
        "{:?}/{}{}",
        launch.provider,
        launch.model,
        launch
            .effort
            .as_deref()
            .map(|effort| format!("/{effort}"))
            .unwrap_or_default()
    )
}

/// #689: the notice subject is this prefix plus the launch operation id.
pub(crate) const CAPACITY_OVERRIDE_NOTICE_SUBJECT_PREFIX: &str = "capacity_override:";

impl Store {
    /// A session (bound or not) whose capacity failure has a same-session
    /// resume armed that has not yet had its grace window run out.
    pub fn capacity_recovery_holds_watch(&self, session: Uuid, now: DateTime<Utc>) -> Result<bool> {
        let Some(row) = self.get_session(session)? else {
            return Ok(false);
        };
        if row.status != SessionStatus::Failed
            || !row
                .stop_reason
                .as_deref()
                .is_some_and(is_provider_capacity_stop_reason)
        {
            return Ok(false);
        }
        Ok(self
            .capacity_resume_state(session)?
            .and_then(|state| state.pending_until)
            .is_some_and(|until| now <= until + Duration::seconds(HOLD_GRACE_SECS)))
    }

    /// The terminal-watch annotation for a session that met a provider
    /// capacity failure (#2109), so the manager reads what the daemon did
    /// instead of a bare `Failed`:
    /// - `capacity: relaunched as <id> on <model> (from <id>, attempt n/4)` on
    ///   the worker the daemon launched in place of a failed one;
    /// - `capacity: relaunched as <id> on <model>` / `capacity: resumed (n/3)` /
    ///   `capacity: recovery exhausted (...)` on a failed worker;
    /// - `capacity: resumed n/3` on a worker the heal resumed that went on.
    pub fn capacity_watch_note(&self, session: &Session) -> Result<Option<String>> {
        let short = |id: Uuid| id.to_string()[..8].to_string();
        let retry_meta: Option<String> = self
            .conn
            .query_row(
                "SELECT json_extract(payload_json,'$.issue_binding.capacity_retry')
                 FROM harness_manager_v2_operations
                 WHERE kind=?1 AND target_session_id=?2 AND state='succeeded'
                 ORDER BY rowid DESC LIMIT 1",
                params![ACTION_KIND, session.id.to_string()],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let mut notes = Vec::new();
        if let Some(meta) =
            retry_meta.and_then(|json| serde_json::from_str::<CapacityRetryV1>(&json).ok())
        {
            notes.push(format!(
                "capacity: relaunched as {} on {} (from {}, attempt {}/{})",
                short(session.id),
                launch_name(&meta.to),
                short(meta.predecessor_worker),
                meta.attempt,
                CAPACITY_MAX_RETRIES
            ));
        }
        let failed_on_capacity = session.status == SessionStatus::Failed
            && session
                .stop_reason
                .as_deref()
                .is_some_and(is_provider_capacity_stop_reason);
        let resume = self.capacity_resume_state(session.id)?;
        if failed_on_capacity {
            let successor = self.capacity_successor(session.id)?;
            match (&successor, &resume) {
                (Some((worker, to)), _) => notes.push(format!(
                    "capacity: relaunched as {} on {}",
                    short(*worker),
                    launch_name(to)
                )),
                (None, Some(state)) if state.pending_until.is_some() => notes.push(format!(
                    "capacity: resumed ({}/{})",
                    state.attempts, state.max_attempts
                )),
                (None, state) => notes.push(format!(
                    "capacity: recovery exhausted (resumed {}/{} on the same model, no relaunch admitted)",
                    state.as_ref().map_or(0, |state| state.attempts),
                    CAPACITY_RESUME_MAX_ATTEMPTS
                )),
            }
        } else if let Some(state) = resume.filter(|state| state.attempts > 0) {
            notes.push(format!(
                "capacity: resumed {}/{}",
                state.attempts, state.max_attempts
            ));
        }
        Ok((!notes.is_empty()).then(|| notes.join(", ")))
    }

    /// The worker the daemon launched in place of a failed one, and its launch.
    fn capacity_successor(&self, failed: Uuid) -> Result<Option<(Uuid, ManagerLaunchChoiceV2)>> {
        let found: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT n.target_session_id, json_extract(n.payload_json,'$.issue_binding.capacity_retry.to')
                 FROM harness_manager_v2_operations n
                 WHERE n.kind=?1
                   AND json_extract(n.payload_json,'$.issue_binding.capacity_retry.predecessor_worker')=?2
                 ORDER BY n.rowid DESC LIMIT 1",
                params![ACTION_KIND, failed.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        Ok(found.and_then(|(worker, to)| {
            Some((
                Uuid::parse_str(&worker).ok()?,
                serde_json::from_str(&to).ok()?,
            ))
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn only_transient_capacity_text_is_classified_as_capacity() {
        for transient in [
            "provider_error:codex:Selected model is at capacity. Please try a different model.",
            "provider_error:codex:Reconnecting... 5/5 (503)",
            "provider_error:codex:Service Unavailable",
            "provider_error:codex:model overloaded",
            "provider_error:request_persistently_failing:stream_server_error",
        ] {
            assert!(is_provider_capacity_stop_reason(transient), "{transient}");
        }
        for fatal in [
            "provider_error:codex_usage_limit",
            "provider_error:provider_auth_invalid",
            "provider_error:codex:invalid model",
            "provider_error:codex:unauthorized (401)",
            "provider_error:codex:exceeded your quota",
            "provider_error:unclassified",
            "daemon_restart_resume:at capacity",
        ] {
            assert!(!is_provider_capacity_stop_reason(fatal), "{fatal}");
        }
    }
}
