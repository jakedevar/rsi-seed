//! The live key-vault settings the runtime `config` holds (#7189). Moved out of
//! `rsid-store`'s `vault` with `config`; `rsid_store::vault::VaultSettings`
//! re-exports it at its old path. Not a secret: only toggles and the Bedrock region.

use rsi_common::provider_credentials::DEFAULT_CHECK_TTL_SECS;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Live vault settings, shared with `RuntimeConfig` so `UpdateDaemonConfig`
/// takes effect on the next resolution.
#[derive(Debug)]
pub struct VaultSettings {
    pub env_compat: AtomicBool,
    pub check_ttl_secs: AtomicU64,
    /// Issue #1407: the operator's AWS region for Bedrock (daemon setting
    /// `bedrock_region`; empty = environment / `aws configure` fallback).
    /// Not a secret; kept here because every Bedrock call resolves the region
    /// next to the vault credential.
    pub bedrock_region: parking_lot::RwLock<String>,
}

impl Default for VaultSettings {
    fn default() -> Self {
        Self {
            env_compat: AtomicBool::new(true),
            check_ttl_secs: AtomicU64::new(DEFAULT_CHECK_TTL_SECS),
            bedrock_region: parking_lot::RwLock::new(String::new()),
        }
    }
}

impl VaultSettings {
    #[must_use]
    pub fn env_compat(&self) -> bool {
        self.env_compat.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn check_ttl_secs(&self) -> u64 {
        self.check_ttl_secs.load(Ordering::Acquire)
    }

    /// The operator-set Bedrock region, or `None` when unset.
    #[must_use]
    pub fn bedrock_region(&self) -> Option<String> {
        let region = self.bedrock_region.read();
        (!region.is_empty()).then(|| region.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_keep_env_compat_and_the_check_ttl_and_an_empty_region_is_unset() {
        let settings = VaultSettings::default();
        assert!(settings.env_compat());
        assert_eq!(settings.check_ttl_secs(), DEFAULT_CHECK_TTL_SECS);
        assert_eq!(settings.bedrock_region(), None);
        *settings.bedrock_region.write() = "eu-central-1".to_string();
        assert_eq!(settings.bedrock_region().as_deref(), Some("eu-central-1"));
        settings.env_compat.store(false, Ordering::Release);
        assert!(!settings.env_compat());
    }
}
