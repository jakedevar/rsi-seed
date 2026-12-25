use std::collections::HashSet;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use uuid::Uuid;

use crate::error::{DaemonError, Result};
use crate::sandbox::git_worktree::QuarantineTreeProof;
use crate::store::{Store, provider_turn_custody::ProviderTurnCustody};

pub const QUARANTINE_HOLDER_LOCKED_REPROOF_BUDGET: Duration = Duration::from_secs(3);

pub struct QuarantineHolderProof(Infallible);

impl QuarantineHolderProof {
    pub const fn fixed_point_passes(&self) -> u32 {
        match self.0 {}
    }

    pub const fn trusted_platform_exemptions(&self) -> u32 {
        match self.0 {}
    }

    pub fn trusted_platform_exemptions_digest(&self) -> &str {
        match self.0 {}
    }

    pub fn evidence_digest(&self) -> &str {
        match self.0 {}
    }

    pub fn legacy_evidence_digest(&self) -> &str {
        match self.0 {}
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnprovenProcess {
    pub pid: u32,
    pub start_time_micros: u64,
    pub executable: Option<std::path::PathBuf>,
    pub working_directory: Option<std::path::PathBuf>,
}

#[derive(Debug, Default)]
pub struct SettlementOrphanReap {
    pub reaped: usize,
    pub unproven: Vec<UnprovenProcess>,
}

pub struct SharedQuarantineHolderInventory;

impl SharedQuarantineHolderInventory {
    pub fn capture(_trees: Vec<QuarantineTreeProof>) -> Self {
        Self
    }

    pub fn capture_supervised(
        _repositories: Vec<PathBuf>,
        _trees: Vec<QuarantineTreeProof>,
        _original_roots: Vec<PathBuf>,
        _budget: Duration,
    ) -> Self {
        Self
    }

    pub fn check(&self, tree: &QuarantineTreeProof) -> Result<QuarantineHolderProof> {
        prove_quarantine_has_no_untrusted_same_uid_holders(tree)
    }
}

pub fn with_shared_quarantine_holder_inventory<T>(
    _inventory: Arc<SharedQuarantineHolderInventory>,
    work: impl FnOnce() -> T,
) -> T {
    work()
}

pub fn attest_recovery_absent(
    _receipt: &Path,
    _confirm: Option<&str>,
    _attest_churn: bool,
    _legacy_session: Option<Uuid>,
) -> Result<()> {
    Err(DaemonError::Process("unsupported_on_platform".into()))
}

fn unsupported_recovery() -> DaemonError {
    DaemonError::Process(
        "provider_cohort_recovery_held: process inventory unsupported on this platform".into(),
    )
}

pub fn reap_session_custody_checked(
    store: &rsid_core::store_lock::Mutex<Store>,
    session_id: Uuid,
) -> Result<usize> {
    let store = store.blocking_lock();
    if !crate::process_recovery::needs_cohort_proof(&store, Some(session_id))? {
        return Ok(0);
    }
    crate::process_recovery::cohort_scope(&store, Some(session_id))?;
    store.list_active_provider_turn_custody()?;
    Err(unsupported_recovery())
}

pub fn reap_orphans_for_session(
    _session_id: Uuid,
    _turns: Vec<ProviderTurnCustody>,
) -> Result<usize> {
    Err(unsupported_recovery())
}

pub fn reap_capacity_orphans_checked(session_id: Uuid) -> Result<usize> {
    reap_orphans_for_session(session_id, Vec::new())
}

pub fn reap_startup_process_ownership_checked(store: &Store) -> Result<usize> {
    let reap = (|| {
        if !crate::process_recovery::needs_cohort_proof(store, None)? {
            return Ok(0);
        }
        crate::process_recovery::cohort_scope(store, None)?;
        Err(unsupported_recovery())
    })();
    reap.map_err(|error| match error {
        error @ DaemonError::StartupProviderInventory(_) => error,
        error => DaemonError::StartupProviderInventory(error.to_string()),
    })
}

pub fn reap_startup_settlement_orphans_checked(candidate_ids: &[Uuid]) -> Result<usize> {
    reap_startup_settlement_orphans_reporting(candidate_ids).map(|reap| reap.reaped)
}

pub fn reap_startup_settlement_orphans_reporting(
    _candidate_ids: &[Uuid],
) -> Result<SettlementOrphanReap> {
    Err(DaemonError::Process(
        "startup provider orphan inventory is unsupported on this platform".into(),
    ))
}

pub fn prove_startup_settlement_orphan_scan_readable(candidate_ids: &[Uuid]) -> Result<()> {
    if candidate_ids.is_empty() {
        return Ok(());
    }
    Err(DaemonError::Process(
        "startup provider orphan inventory is unsupported on this platform".into(),
    ))
}

pub fn prove_archive_cleanup_has_no_provider_processes(_candidate_ids: &[Uuid]) -> Result<()> {
    Ok(())
}

pub fn find_archive_cleanup_live_provider_sessions(
    _candidate_ids: &[Uuid],
) -> Result<HashSet<Uuid>> {
    Ok(HashSet::new())
}

pub fn prove_preliminary_quarantine_holders(
    tree: &QuarantineTreeProof,
) -> Result<QuarantineHolderProof> {
    prove_quarantine_has_no_untrusted_same_uid_holders(tree)
}

pub fn prove_quarantine_has_no_untrusted_same_uid_holders(
    _tree: &QuarantineTreeProof,
) -> Result<QuarantineHolderProof> {
    Err(DaemonError::Process(
        "quarantine holder inventory is unsupported on this platform".into(),
    ))
}

pub fn reprove_quarantine_has_no_untrusted_same_uid_holders_within(
    _repository: &Path,
    tree: &QuarantineTreeProof,
    _budget: Duration,
) -> Result<QuarantineHolderProof> {
    prove_quarantine_has_no_untrusted_same_uid_holders(tree)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_platform_settlement_reapers_refuse_without_an_inventory() {
        let session_id = Uuid::new_v4();
        for error in [
            prove_startup_settlement_orphan_scan_readable(&[session_id]).map(|()| 0),
            reap_startup_settlement_orphans_checked(&[session_id]),
        ] {
            let error = error.expect_err("no inventory, no settlement authority");
            assert!(
                error.to_string().contains("unsupported on this platform"),
                "{error}"
            );
        }
    }
}
