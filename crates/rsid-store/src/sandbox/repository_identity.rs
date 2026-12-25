//! Which repository a custody's recorded `repository_identity` belongs to
//! (#7301, #7387).
//!
//! A linked worktree records its hub's canonical `.git`. A private-layout
//! sandbox (#7172, what production allocates) records its own `<root>/.git`.
//! Test builds allocate linked by default (`rsid_core::sandbox_git::
//! default_layout`), so a raw `==` between two custodies' identities passes
//! every linked fixture and refuses every pair of production sandboxes. Code
//! that asks whether two *different* custodies live in one repository uses
//! [`same_custody_repository`]; a default-tier test refuses a new raw
//! field-to-field identity comparison (`repository_identity_tests.rs`).

use std::path::{Path, PathBuf};

/// The repository a custody's recorded identity belongs to. A private sandbox
/// whose alternates name a hub that holds the daemon's source pin for exactly
/// that sandbox belongs to that hub's `.git`; any other identity, including an
/// unproven private root, is its own repository and matches no other sandbox.
#[must_use]
pub fn custody_repository(identity: &str) -> PathBuf {
    let identity = Path::new(identity);
    rsid_core::sandbox_git::private_sandbox_hub_objects(identity)
        .and_then(|objects| objects.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| identity.to_path_buf())
}

/// Whether two custodies' recorded identities name one repository, in either
/// layout: two linked worktrees of a hub, a linked worktree and a pinned
/// private clone of it, or two pinned private clones of one hub.
#[must_use]
pub fn same_custody_repository(a: &str, b: &str) -> bool {
    a == b || custody_repository(a) == custody_repository(b)
}

#[cfg(all(
    test,
    any(not(feature = "test-shard-mode"), feature = "test-shard-other-01")
))]
#[path = "repository_identity_tests.rs"]
mod tests;
