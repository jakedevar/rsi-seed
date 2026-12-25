//! Store-free watchdog import outcome and bounded diagnostic formatting.

use super::RestartRecord;
use std::path::PathBuf;
use uuid::Uuid;

/// What startup's watchdog sidecar import did (#4884).
#[derive(Debug, Default)]
pub struct WatchdogSidecarImport {
    /// Evidence committed (its sidecar unlinked unless in `cleanup_errors`).
    pub imported: Vec<RestartRecord>,
    /// Restart IDs that set the recovery obligation, imported or retained.
    pub applicable: Vec<Uuid>,
    /// Imported evidence older than the last restore or already decided:
    /// history only.
    pub history_only: Vec<Uuid>,
    /// Sidecars whose evidence was not committed; their decision was.
    pub retained: Vec<RetainedWatchdogSidecar>,
    /// Unlink or directory-sync failures after a commit.
    pub cleanup_errors: Vec<(PathBuf, String)>,
    /// The data directory could not be listed (#5035); a recovery decision
    /// with an unknown evidence time was kept instead, unless `unrecorded`.
    pub listing_error: Option<String>,
    /// Sidecars (or the unlistable directory) whose recovery decision could
    /// not be committed either (#5035). Restore must then journal the stopped
    /// daemon's turns from memory
    /// (`Store::consume_watchdog_recovery_at_restore_with`).
    pub unrecorded: Option<WatchdogRecoveryUnrecorded>,
}

/// Most paths [`WatchdogSidecarImport::degraded_detail`] names one by one.
const DEGRADED_DETAIL_MAX_LISTED: usize = 4;
/// Longest [`WatchdogSidecarImport::degraded_detail`] (a health wake line).
const DEGRADED_DETAIL_MAX_BYTES: usize = 1536;

impl WatchdogSidecarImport {
    /// Why this start is degraded, naming each path and its error, or `None`
    /// when every sidecar was read and its recovery decision committed
    /// (#5035). Committed evidence whose file cleanup failed is not degraded:
    /// the next start re-imports it idempotently.
    #[must_use]
    pub fn degraded_detail(&self) -> Option<String> {
        let mut parts: Vec<String> = self.listing_error.iter().cloned().collect();
        for retained in self.retained.iter().take(DEGRADED_DETAIL_MAX_LISTED) {
            parts.push(format!(
                "{}: {} (sidecar retained, recovery decision kept)",
                retained.path.display(),
                retained.import_error
            ));
        }
        if self.retained.len() > DEGRADED_DETAIL_MAX_LISTED {
            parts.push(format!(
                "{} more retained sidecar(s)",
                self.retained.len() - DEGRADED_DETAIL_MAX_LISTED
            ));
        }
        if let Some(unrecorded) = &self.unrecorded {
            parts.push(unrecorded.to_string());
        }
        if parts.is_empty() {
            return None;
        }
        let mut detail = parts.join("; ");
        if detail.len() > DEGRADED_DETAIL_MAX_BYTES {
            let mut end = DEGRADED_DETAIL_MAX_BYTES;
            while !detail.is_char_boundary(end) {
                end -= 1;
            }
            detail.truncate(end);
            detail.push_str(" ...");
        }
        Some(detail)
    }
}

/// A sidecar kept on disk because its evidence could not be committed; its
/// recovery decision (`applies`) was committed instead (#4884).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetainedWatchdogSidecar {
    pub path: PathBuf,
    pub id: Uuid,
    pub applies: bool,
    pub import_error: String,
}

/// Stable code of [`WatchdogRecoveryUnrecorded`].
pub const WATCHDOG_RECOVERY_UNRECORDED: &str = "watchdog_recovery_unrecorded";

/// Watchdog evidence may exist whose recovery decision could not be committed
/// (#4884). Startup continues degraded (#5035): restore journals the turns the
/// stopped daemon left running from memory instead of failing them as
/// crashed. The sidecars stay on disk and the next start retries them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchdogRecoveryUnrecorded {
    /// The sidecars (or the data directory) left undecided.
    pub sidecars: Vec<PathBuf>,
    pub detail: String,
}

impl std::fmt::Display for WatchdogRecoveryUnrecorded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{WATCHDOG_RECOVERY_UNRECORDED}: the recovery decision for {} watchdog restart \
             sidecar path(s) could not be committed ({}); this start resumes the turns the \
             stopped daemon left running instead of failing them as crashed. The sidecars are \
             retained and retried on the next start; repair the Store or the data directory",
            self.sidecars.len(),
            self.detail
        )
    }
}

impl std::error::Error for WatchdogRecoveryUnrecorded {}

#[cfg(test)]
mod tests {
    use super::*;

    fn retained(index: u128, applies: bool) -> RetainedWatchdogSidecar {
        RetainedWatchdogSidecar {
            path: PathBuf::from(format!("sidecar-{index}.json")),
            id: Uuid::from_u128(index),
            applies,
            import_error: "evidence commit failed".to_owned(),
        }
    }

    #[test]
    fn committed_decisions_and_cleanup_errors_do_not_degrade_startup() {
        assert_eq!(WatchdogSidecarImport::default().degraded_detail(), None);
        let outcome = WatchdogSidecarImport {
            applicable: vec![Uuid::from_u128(1)],
            history_only: vec![Uuid::from_u128(2)],
            cleanup_errors: vec![(PathBuf::from("committed.json"), "unlink failed".to_owned())],
            ..Default::default()
        };
        assert_eq!(outcome.degraded_detail(), None);
    }

    #[test]
    fn retained_evidence_degrades_even_when_its_committed_decision_is_history_only() {
        for applies in [false, true] {
            let outcome = WatchdogSidecarImport {
                retained: vec![retained(1, applies)],
                ..Default::default()
            };
            assert_eq!(
                outcome.degraded_detail().as_deref(),
                Some(
                    "sidecar-1.json: evidence commit failed (sidecar retained, recovery decision kept)"
                )
            );
        }
    }

    #[test]
    fn listing_and_unrecorded_errors_explain_the_recovery_fallback() {
        let unrecorded = WatchdogRecoveryUnrecorded {
            sidecars: vec![PathBuf::from("first.json"), PathBuf::from("second.json")],
            detail: "store write failed".to_owned(),
        };
        let expected = "watchdog_recovery_unrecorded: the recovery decision for 2 watchdog restart \
            sidecar path(s) could not be committed (store write failed); this start resumes the turns the \
            stopped daemon left running instead of failing them as crashed. The sidecars are \
            retained and retried on the next start; repair the Store or the data directory";
        let error: &dyn std::error::Error = &unrecorded;
        assert_eq!(error.to_string(), expected);
        let outcome = WatchdogSidecarImport {
            listing_error: Some("data directory unreadable".to_owned()),
            unrecorded: Some(unrecorded),
            ..Default::default()
        };
        assert_eq!(
            outcome.degraded_detail(),
            Some(format!("data directory unreadable; {expected}"))
        );
    }

    #[test]
    fn retained_path_list_is_bounded_and_reports_the_remaining_count() {
        let outcome = WatchdogSidecarImport {
            retained: (1..=6).map(|index| retained(index, true)).collect(),
            ..Default::default()
        };
        let detail = outcome.degraded_detail().unwrap();
        let mut expected: Vec<String> = (1..=4)
            .map(|index| format!("sidecar-{index}.json: evidence commit failed (sidecar retained, recovery decision kept)"))
            .collect();
        expected.push("2 more retained sidecar(s)".to_owned());
        assert_eq!(detail, expected.join("; "));
    }

    #[test]
    fn long_diagnostics_truncate_on_a_utf8_boundary() {
        // Each character has three bytes; the ASCII prefix puts the byte cap
        // inside a character, exercising the boundary adjustment.
        let outcome = WatchdogSidecarImport {
            listing_error: Some(format!("x{}", "界".repeat(600))),
            ..Default::default()
        };
        let detail = outcome.degraded_detail().unwrap();
        assert_eq!(detail, format!("x{} ...", "界".repeat(511)));
        assert!(detail.len() <= DEGRADED_DETAIL_MAX_BYTES + " ...".len());
    }
}
