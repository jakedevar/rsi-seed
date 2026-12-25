//! Leaf definitions that sit below `store`: types, limits and pure helpers the
//! store and config need, moved out of higher modules so `store` has no edge
//! into them (issue #1021 S3). Each higher module re-exports what it gave up,
//! so call sites keep their old paths. Nothing here may depend on a module
//! above `store`. `rsid_store::store_support` re-exports every module here
//! (#4548) next to the ones that still need the store.

pub mod app_server_approval;
pub mod authority_fence;
pub mod compatible_table;
pub mod config_types;
pub mod error_disposition;
pub mod event_types;
pub mod issue_review_policy;
pub mod issue_rows;
pub mod manager_succession;
pub mod model_admission;
pub mod provider_defaults;
pub mod provider_settings;
pub mod restart_record;
pub mod satellite;
pub mod satellite_issue_tag;
pub mod satellite_registry;
pub mod satellite_report_outbox;
pub mod spawn_single_flight;
pub mod topology_usage;
pub mod topology_validation;
pub mod tree_quarantine;
pub mod wake_target;
pub mod watch_limits;

#[cfg(test)]
mod tests {
    use super::event_types::ReconciliationReason;

    #[test]
    fn persisted_reconciliation_reason_round_trips_through_store_support() {
        let stored = r#""StallRemediation""#;
        let reason: ReconciliationReason = serde_json::from_str(stored).unwrap();
        assert_eq!(reason, ReconciliationReason::StallRemediation);
        assert_eq!(serde_json::to_string(&reason).unwrap(), stored);
    }
}
