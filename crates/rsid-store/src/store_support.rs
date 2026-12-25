//! Leaf definitions that sit below `store`: types, limits and pure helpers the
//! store and config need, moved out of higher modules so `store` has no edge
//! into them (issue #1021 S3). Each higher module re-exports what it gave up,
//! so call sites keep their old paths. Nothing here may depend on a module
//! above `store`.
//!
//! #4548 (E19 T2): the store-free modules live in `rsid_config::store_support`
//! and are re-exported here at their old paths; the three that still reach the
//! store or `bedrock` stay in this crate.

pub use rsid_config::store_support::{
    app_server_approval, authority_fence, compatible_table, config_types, event_types,
    manager_succession, model_admission, provider_settings, restart_record, satellite,
    satellite_registry, spawn_single_flight, topology_usage, topology_validation, tree_quarantine,
    wake_target, watch_limits,
};
pub mod manager_gates;
pub mod provider_defaults;
pub mod schedule_wake_job;

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn watch_delivery_refusal_retains_the_operator_recovery_message() {
    let tip = uuid::Uuid::from_u128(1);
    let watched = uuid::Uuid::from_u128(2);
    let delivery = watch_limits::UnconsumedDelivery {
        tip,
        watched,
        minutes: 30,
        last_refusal: Some(("operator_paused".to_string(), 4)),
    };

    assert_eq!(
        delivery.reason(),
        format!(
            "delivery to {tip} was refused: continuation_refused:operator_paused \
             (4 refusals) over 30 min of re-delivery attempts for watched child {watched}. \
             The notification is being dropped; resume {tip} manually to pick the work back up"
        )
    );
}
