//! The harness value types the adapter uses: `rsid_harness::types` plus the
//! provider-compatibility quirks owned by the store. `rsid`'s
//! `session::harness::types` is the public facade of the same items.

pub(crate) use rsid_harness::types::*;
pub(crate) use rsid_store::store_support::compatible_table::ProviderQuirks;
