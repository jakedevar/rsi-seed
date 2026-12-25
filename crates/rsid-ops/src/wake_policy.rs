//! Shared wake refusal and delivery values, independent of session runtime.

use crate::error::DaemonError;
use crate::store::manager_actions::{
    SCHEDULED_WAKE_RETIRED_OR_DISABLED, SCHEDULED_WAKE_TARGET_RETIRED,
};
use crate::store::worker_no_result::NO_RESULT_RETIRED;

/// Marker prefix of the retryable occupancy refusal.
pub const TREE_OCCUPIED_CODE: &str = "tree_occupied";

/// True for the retryable occupancy refusal raised by tree admission.
pub fn is_tree_occupied_error(error: &DaemonError) -> bool {
    matches!(error, DaemonError::PolicyDenied(message) if message.starts_with(TREE_OCCUPIED_CODE))
}

/// The retryable occupancy refusal tree admission raises for `detail`.
pub fn tree_occupied_error(detail: impl AsRef<str>) -> DaemonError {
    DaemonError::PolicyDenied(format!("{TREE_OCCUPIED_CODE}: {}", detail.as_ref()))
}

/// True for the refusal that retires a no-result continuation wake.
pub fn is_no_result_retired(error: &DaemonError) -> bool {
    matches!(error, DaemonError::InvalidParam(code) if code == NO_RESULT_RETIRED)
}

/// True for the typed dispatch-boundary refusals that mean the wake or its
/// target is permanently ineligible (the target was retired by manager
/// recovery, or the exact wake row was retired or disabled). Retrying cannot
/// help and nothing may start: the scheduler settles the wake (#6534).
pub fn is_permanent_wake_refusal(error: &DaemonError) -> bool {
    matches!(
        error,
        DaemonError::InvalidParam(code)
            if code == SCHEDULED_WAKE_TARGET_RETIRED
                || code == SCHEDULED_WAKE_RETIRED_OR_DISABLED
    )
}

/// Name prefix of the daemon-armed backstop; one row per seat session.
pub const IDLE_BACKSTOP_NAME_PREFIX: &str = "manager-idle-backstop-";

/// Delay before re-attempting a delivery that produced no provider output.
///
/// Only consumed when the master is idle AND the previous attempt produced
/// nothing — a healthy in-flight turn is held off by `resume_scheduled`'s
/// busy check instead, which maps to `NotReady`.
pub const WATCH_REDELIVERY_BACKOFF: chrono::Duration = chrono::Duration::minutes(2);

#[cfg(test)]
mod tests {
    use super::*;

    /// #6534: only the typed permanent refusals classify as permanent; a
    /// start failure that merely mentions the code, or any other typed
    /// refusal, stays retryable.
    #[test]
    fn permanent_wake_refusal_is_classified_by_typed_code_6534() {
        for code in [
            SCHEDULED_WAKE_TARGET_RETIRED,
            SCHEDULED_WAKE_RETIRED_OR_DISABLED,
        ] {
            assert!(is_permanent_wake_refusal(&DaemonError::InvalidParam(
                code.into()
            )));
        }
        assert!(!is_permanent_wake_refusal(&DaemonError::Process(
            SCHEDULED_WAKE_TARGET_RETIRED.into()
        )));
        assert!(!is_permanent_wake_refusal(&DaemonError::InvalidParam(
            "manager_v2_provider_capacity".into()
        )));
    }
}
