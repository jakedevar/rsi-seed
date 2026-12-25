//! #7242: which helper model roles have a primary pick that admission denies
//! by policy, so the operator hears about it once instead of through hundreds
//! of silent `model_invocation_denied` events.
//!
//! The ledger is process memory, never persisted: it records the role, the
//! picked model and the denial reason, and says whether this is the first
//! notice of the UTC day (the caller then writes one log line). The Settings
//! ▸ Model Roles row reads [`RoleDenialLedger::warnings`] from the daemon
//! config read. A later admitted call on the primary clears the role.

use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::sync::OnceLock;

/// Stable role keys shared by the daemon and the TUI row lookup.
pub const ROLE_TITLE: &str = "title";
pub const ROLE_SESSION_SUMMARY: &str = "session_summary";

#[derive(Debug, Clone, PartialEq, Eq)]
struct RoleDenial {
    model: String,
    reason: String,
    day: String,
    fallback: Option<String>,
}

/// Per-role record of a policy-denied primary pick.
#[derive(Debug, Default)]
pub struct RoleDenialLedger {
    roles: Mutex<BTreeMap<String, RoleDenial>>,
}

/// UTC calendar day used to dedupe the daily notice.
#[must_use]
pub fn utc_day_now() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

impl RoleDenialLedger {
    /// Record a denied primary. `fallback` names the model that served the
    /// call instead, `None` when it was denied too. Returns true when this
    /// is the first notice for `role` on `day`, the moment to log once.
    pub fn record(
        &self,
        role: &str,
        model: &str,
        reason: &str,
        fallback: Option<&str>,
        day: &str,
    ) -> bool {
        let mut roles = self.roles.lock();
        let first_today = roles.get(role).is_none_or(|prev| prev.day != day);
        roles.insert(
            role.to_string(),
            RoleDenial {
                model: model.to_string(),
                reason: reason.to_string(),
                day: day.to_string(),
                fallback: fallback.map(str::to_string),
            },
        );
        first_today
    }

    /// The role's primary was admitted: its warning is gone.
    pub fn clear(&self, role: &str) {
        self.roles.lock().remove(role);
    }

    /// One warning line per role, for the Model Roles rows.
    #[must_use]
    pub fn warnings(&self) -> BTreeMap<String, String> {
        self.roles
            .lock()
            .iter()
            .map(|(role, denial)| {
                let tail = match &denial.fallback {
                    Some(model) => format!("; using fallback {model}"),
                    None => "; fallback denied too, nothing generated".to_string(),
                };
                (
                    role.clone(),
                    format!("{} denied: {}{tail}", denial.model, denial.reason),
                )
            })
            .collect()
    }
}

/// The daemon's ledger.
#[must_use]
pub fn global() -> &'static RoleDenialLedger {
    static LEDGER: OnceLock<RoleDenialLedger> = OnceLock::new();
    LEDGER.get_or_init(RoleDenialLedger::default)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_notice_is_once_per_role_per_day() {
        let ledger = RoleDenialLedger::default();
        assert!(ledger.record("title", "gpt-6-luna", "paid", None, "2026-11-17"));
        assert!(!ledger.record("title", "gpt-6-luna", "paid", None, "2026-11-17"));
        assert!(ledger.record("session_summary", "m", "paid", None, "2026-11-17"));
        assert!(ledger.record("title", "gpt-6-luna", "paid", None, "2026-11-18"));
    }

    #[test]
    fn warning_names_model_reason_and_fallback_then_clears() {
        let ledger = RoleDenialLedger::default();
        ledger.record(
            "title",
            "gpt-6-luna",
            "provider not allowed",
            Some("haiku"),
            "d",
        );
        assert_eq!(
            ledger.warnings().get("title").map(String::as_str),
            Some("gpt-6-luna denied: provider not allowed; using fallback haiku")
        );
        ledger.record("title", "gpt-6-luna", "provider not allowed", None, "d");
        assert!(ledger.warnings()["title"].contains("fallback denied too"));
        ledger.clear("title");
        assert!(ledger.warnings().is_empty());
    }
}
