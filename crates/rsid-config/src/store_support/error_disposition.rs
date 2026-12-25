use super::provider_defaults::{
    AGY_INVALID_MODEL_SELECTION_STOP_REASON, ProviderErrorKind, classify_stop_reason,
};
use crate::model_control::transient_heal::is_refusal_stop_reason;
use chrono::{DateTime, Utc};
use rsi_common::types::{Session, SessionStatus};
use uuid::Uuid;

pub const PAGE_SIZE: usize = 32;
/// #3800: days after which an errored session with no work to keep is archived as stale instead of paging a manager.
pub const STALE_ERROR_AGE_DAYS: i64 = 14;
/// #6973: provider error classes that say the provider failed the request, not that it refused the caller.
pub const TRANSIENT_PROVIDER_TERMINAL_REASONS: &[&str] =
    &["api_error", "overloaded_error", "rate_limit_error"];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkEvidence {
    pub dirty: bool,
    pub commits: bool,
    pub landed: bool,
    pub unknown: bool,
    pub preserved_ref: Option<String>,
    /// #6973: commits on the session's head that are not on `origin/rolling`, when Git could count them; stranded-Issue notice evidence only.
    pub unlanded_commits: Option<u64>,
    pub unlanded_head: Option<String>,
}

pub fn error_disposition_archived_key(id: Uuid) -> String {
    format!("error_disposition_archived:{id}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disposition {
    Hold,
    Delete,
    Resume,
    Archive,
    Superseded,
    Notice,
    CreditExhausted,
}

#[derive(Debug)]
pub struct ErrorFacts {
    pub session: Session,
    pub turns: u32,
    pub terminal_at: DateTime<Utc>,
    pub superseded: bool,
    pub protected: bool,
    /// #9218: this session held a manager seat that another session now holds; a resume would revive a manager with no seat.
    pub seat_displaced: bool,
    pub held: bool,
    pub settled: bool,
    pub node_attempt_settled: bool,
    pub transient: bool,
    pub heal_exhausted: bool,
    pub notified: bool,
    pub base: Option<String>,
    pub attempts: Vec<DateTime<Utc>>,
}

impl ErrorFacts {
    pub fn classify(&self, work: &WorkEvidence, budget: u32, now: DateTime<Utc>) -> Disposition {
        if self.held {
            return Disposition::Hold;
        }
        if self.superseded && !self.protected {
            return if work.unknown {
                Disposition::Notice
            } else {
                Disposition::Superseded
            };
        }
        if !self.notified && self.credit_exhausted_key_class().is_some() {
            return Disposition::CreditExhausted;
        }
        if work.unknown {
            return if self.cancelled_node() && !self.protected {
                Disposition::Archive
            } else {
                Disposition::Notice
            };
        }
        let s = &self.session;
        if !self.protected
            && self.turns == 0
            && s.claude_session_id.is_none()
            && !work.commits
            && !work.dirty
        {
            return Disposition::Delete;
        }
        if self.launch_revoked_before_work() && !self.protected && !work.dirty {
            return Disposition::Archive;
        }
        let infra = self.infra_cause();
        if !self.settled
            && !work.landed
            && (infra || self.transient)
            && !self.heal_exhausted
            && !self.seat_displaced
            && self.attempts.len() < budget as usize
        {
            return Disposition::Resume;
        }
        if self.protected {
            return Disposition::Notice;
        }
        let owner_stop = self.owner_stop(now);
        let final_failure = s.status == SessionStatus::Failed
            && (s.stop_reason.is_some() || s.terminal_reason.is_some());
        // #3800: an unprotected errored session idle past the age window with no work to keep is stale history no manager can act on.
        let stale = now - self.terminal_at >= chrono::Duration::days(STALE_ERROR_AGE_DAYS)
            && !work.dirty
            && (!work.commits || work.landed)
            && work.preserved_ref.is_none();
        if self.settled
            || work.landed
            || owner_stop
            || final_failure
            || stale
            || self.heal_exhausted
            || ((infra || self.transient) && self.attempts.len() >= budget as usize)
        {
            return Disposition::Archive;
        }
        Disposition::Notice
    }

    // #8193: the topology executor cancelled this node session on purpose and recorded its attempt outcome; the sandbox stays with its custody owner, so Archive loses nothing.
    #[must_use]
    pub fn cancelled_node(&self) -> bool {
        matches!(
            self.session.stop_reason.as_deref(),
            Some("interrupted:graph_cancel" | "graph_cancel")
        ) || (self.session.status == SessionStatus::Interrupted && self.node_attempt_settled)
    }

    #[must_use]
    pub fn launch_revoked_before_work(&self) -> bool {
        self.turns <= 1
            && matches!(
                self.session.stop_reason.as_deref(),
                Some(
                    "daemon_dispatch_failure:launch_dispatch_authority_revoked"
                        | "sandbox_custody:manager_action_launch_unconfirmed"
                        | AGY_INVALID_MODEL_SELECTION_STOP_REASON
                )
            )
    }

    // #8185: the key is out of credit; returns the detail code from `provider_error:[harness:]credit_exhausted[:detail]`.
    #[must_use]
    pub fn credit_exhausted_key_class(&self) -> Option<&str> {
        let reason = self.session.stop_reason.as_deref()?;
        if classify_stop_reason(reason) != Some(ProviderErrorKind::Credit) {
            return None;
        }
        let rest = reason.strip_prefix("provider_error:")?;
        let rest = rest.strip_prefix("harness:").unwrap_or(rest);
        let (class, detail) = match rest.split_once(':') {
            Some((class, detail)) => (class, Some(detail)),
            None => (rest, None),
        };
        if !matches!(class, "credit_exhausted" | "stream_credit_exhausted") {
            return None;
        }
        match detail {
            Some(code) if !code.is_empty() => Some(code),
            None => Some(class),
            _ => None,
        }
    }

    fn infra_cause(&self) -> bool {
        let s = &self.session;
        let cause = s.stop_reason.as_deref().unwrap_or("");
        cause.starts_with("daemon_restart_resume:")
            || cause.starts_with("interrupted:deploy")
            || cause == "deploy_interrupt"
            || (matches!(
                s.terminal_reason.as_deref(),
                Some("aborted_streaming" | "aborted_tools")
            ) && cause.contains("daemon"))
    }

    fn owner_stop(&self, now: DateTime<Utc>) -> bool {
        let cause = self.session.stop_reason.as_deref().unwrap_or("");
        matches!(
            cause,
            "interrupted:manager_halt"
                | "interrupted:graph_cancel"
                | "manager_halt"
                | "graph_cancel"
                | "terminal_handoff_superseded_by_tool"
        ) || (matches!(cause, "interrupted:operator" | "operator")
            && now - self.terminal_at >= chrono::Duration::hours(24))
    }

    /// #6973: the session ended on a transient provider or daemon error, not on a refusal and not by its owner.
    #[must_use]
    pub fn transient_provider_failure(&self, now: DateTime<Utc>) -> bool {
        if self.owner_stop(now) {
            return false;
        }
        if self.transient || self.infra_cause() {
            return true;
        }
        let s = &self.session;
        matches!(
            s.terminal_reason.as_deref(),
            Some(reason) if TRANSIENT_PROVIDER_TERMINAL_REASONS.contains(&reason)
        ) && !s.stop_reason.as_deref().is_some_and(is_refusal_stop_reason)
    }
}

pub fn recovery_job_id(worker: Uuid, created: DateTime<Utc>) -> Uuid {
    Uuid::new_v5(
        &Uuid::NAMESPACE_OID,
        format!(
            "error-disposition:{worker}:{}",
            created.timestamp_nanos_opt().unwrap_or_default()
        )
        .as_bytes(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archived_key_and_recovery_job_id_are_deterministic() {
        let worker = Uuid::from_u128(0x8763);
        let created = DateTime::parse_from_rfc3339("2025-01-03T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let later = DateTime::parse_from_rfc3339("2025-01-03T00:00:01Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            error_disposition_archived_key(worker),
            format!("error_disposition_archived:{worker}")
        );
        assert_eq!(
            recovery_job_id(worker, created),
            recovery_job_id(worker, created)
        );
        assert_ne!(
            recovery_job_id(worker, created),
            recovery_job_id(worker, later)
        );
    }
}
