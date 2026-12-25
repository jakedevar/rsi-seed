//! #885: the request-time launch gate (`require_review_launch_granted`)
//! validates the launch. The scenarios use the ledger fixture, so they run
//! from here, under the changed module.

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn request_review_refuses_a_malformed_allowlisted_launch_synchronously() {
    crate::store::manager_ledger::tests::issue_541_tests::request_review_refuses_a_malformed_allowlisted_launch_synchronously();
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn request_review_accepts_a_well_formed_allowlisted_launch_885() {
    crate::store::manager_ledger::tests::issue_541_tests::request_review_accepts_a_well_formed_allowlisted_launch_885();
}
