//! Pre-publication admissions have no committed custody generation to adopt.
//! Preserve the exact obligation until runtime proves its process cohort gone.

use rsi_common::model_control::ModelInvocationRecord;

pub const UNPUBLISHED_SUCCESSOR_CLEANUP: &str = "agent_successor_unpublished_not_restorable";
pub const UNPUBLISHED_SUCCESSOR_ADMISSION_DENIED: &str = "agent_successor_admission_denied";

#[derive(Debug)]
pub enum UnpublishedSuccessorCleanupClaim {
    Missing,
    SettledDenied,
    Admitted(ModelInvocationRecord),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn unpublished_cleanup_classes_keep_their_stored_names() {
        assert_eq!(
            UNPUBLISHED_SUCCESSOR_CLEANUP,
            "agent_successor_unpublished_not_restorable"
        );
        assert_eq!(
            UNPUBLISHED_SUCCESSOR_ADMISSION_DENIED,
            "agent_successor_admission_denied"
        );
    }
}
