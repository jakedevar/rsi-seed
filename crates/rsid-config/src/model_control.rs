//! The store-free halves of `model_control` (#6129, #1021 E19): the
//! invocation `registry` (purposes, execution boundaries and non-invocation
//! contracts) and the source `validator` that joins every production sink to
//! it. `rsid-store` re-exports both at `rsid_store::model_control::{registry,
//! validator}`, so call sites keep their paths.

pub mod admission_allowance;
pub mod cost;
pub mod registry;
pub mod transient_heal;
pub mod validator;
pub mod variable_price;
