//! Bounded operator-owned review artifact. The CLI digest authenticates these
//! exact bytes semantically (canonical serde encoding), including the baseline.
use super::{Withheld, refused};
use rsid_core::error::Result;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub(super) const SCOPE: &str = "baseline_and_all_process_churn_through_commit";
#[cfg(target_os = "macos")]
pub(super) const ATTESTATION: &str = "I attest that the saved baseline processes, all subsequent additions and identity/path changes, and processes born or changed between the final scan and commit do not belong to the held cohort. The lease does not prove ancestry or foreignness. Stop uncertain processes; do not confirm if this scope cannot be attested.";
const MAX_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Snapshot {
    pub version: u32,
    pub database: PathBuf,
    pub attestation_scope: String,
    pub boot_uuid: uuid::Uuid,
    pub rows: Vec<Value>,
    pub sessions: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_session: Option<uuid::Uuid>,
    pub roots: BTreeSet<PathBuf>,
    // Historical name; v2 includes all observed same-user identities, not
    // merely processes whose environments were withheld.
    pub withheld: Vec<Withheld>,
    pub state_digest: String,
    #[serde(skip)]
    pub digest: String,
}

impl Snapshot {
    pub fn checksum(&self) -> Result<String> {
        let mut hash = Sha256::new();
        hash.update(b"rsi-offline-recovery-review/v2\0");
        hash.update(serde_json::to_vec(self)?);
        Ok(format!("sha256:{}", hex::encode(hash.finalize())))
    }
}

pub(super) fn write_receipt(path: &Path, snapshot: &Snapshot) -> Result<()> {
    let bytes = serde_json::to_vec(snapshot)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(refused("receipt byte bound"));
    }
    // create_new refuses an existing file/symlink; private permissions, no
    // truncate, no FIFO blocking, and no fallback to a different location.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| refused(format!("receipt create: {e}")))?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    Ok(())
}

pub(super) fn read_receipt(path: &Path, digest: &str) -> Result<Snapshot> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| refused(format!("receipt open: {e}")))?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != nix::unistd::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() != 1
        || metadata.len() > MAX_BYTES
    {
        return Err(refused(
            "receipt must be a bounded private operator-owned regular file with one link",
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(refused("receipt byte bound"));
    }
    let mut snapshot: Snapshot =
        serde_json::from_slice(&bytes).map_err(|_| refused("corrupt receipt"))?;
    if !matches!(
        (snapshot.version, snapshot.legacy_session),
        (2, None) | (4, Some(_))
    ) || snapshot.attestation_scope != SCOPE
    {
        return Err(refused("unsupported receipt version or attestation scope"));
    }
    snapshot.digest = snapshot.checksum()?;
    if snapshot.digest != digest {
        return Err(refused("receipt digest mismatch; repeat dry run"));
    }
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::{SCOPE, Snapshot, read_receipt, write_receipt};

    #[test]
    fn a_written_receipt_reads_back_only_under_its_hex_checksum_7829() {
        let snapshot = Snapshot {
            version: 2,
            database: "/tmp/seed.db".into(),
            attestation_scope: SCOPE.to_owned(),
            boot_uuid: uuid::Uuid::nil(),
            rows: Vec::new(),
            sessions: Default::default(),
            legacy_session: None,
            roots: Default::default(),
            withheld: Vec::new(),
            state_digest: String::new(),
            digest: String::new(),
        };
        let checksum = snapshot.checksum().unwrap();
        let hex = checksum.strip_prefix("sha256:").unwrap();
        assert_eq!(hex.len(), 64);
        assert!(
            hex.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("receipt.json");
        write_receipt(&path, &snapshot).unwrap();
        assert_eq!(read_receipt(&path, &checksum).unwrap().digest, checksum);
        assert!(read_receipt(&path, &checksum.to_uppercase()).is_err());
    }
}
