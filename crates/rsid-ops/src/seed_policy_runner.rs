//! #9603: Constrained OS subprocess runner (`P4` / `D3c`) for local Seed turn policy.
//!
//! Policy assets live strictly inside `<seed_home>/grown/policy/`:
//! - `<seed_home>/grown/policy/` (`0700`, owned by current euid, traversed with `O_NOFOLLOW`)
//! - `<seed_home>/grown/policy/manifest.json` (`0600` regular file, strict UTF-8, `deny_unknown_fields`)
//! - `<seed_home>/grown/policy/bin/` (`0700`, owned by current euid, traversed with `O_NOFOLLOW`)
//! - `<seed_home>/grown/policy/bin/seed-policy` (regular `euid`-owned file opened `O_NOFOLLOW | O_NONBLOCK`,
//!   `1..=16 MiB`, `mode & 0o022 == 0`, `mode & 0o6000 == 0`, `mode & 0o100 != 0`)
//!
//! When `<seed_home>/grown/policy` or `manifest.json` is absent or `enabled == false`,
//! [`prepare_turn_policy`] returns `Ok(None)` immediately with zero staging, zero
//! subprocess spawn, and zero extra overhead.
//!
//! When enabled, [`prepare_turn_policy`] stages a single-link (`st_nlink == 1`),
//! read-only (`0500`) immutable copy inside `<seed_home>/grown/.policy-runtime/.run-<uuid>/`
//! (`0500` dir after staging), computes SHA-256 on the exact bytes written to the new
//! private inode, closes all write descriptors before spawn, and executes that private
//! staged image under OS filesystem/socket confinement (`LandlockFence` + Linux
//! seccomp-BPF socket-deny filter on `x86_64`/`aarch64` or Landlock ABI `>= 9`,
//! Seatbelt on macOS, zero Unix socket grants), fail-closed `FD_CLOEXEC` closure on all
//! descriptors `>= 3`, stripped environment (`LANG=C.UTF-8`, `TZ=UTC`), isolated `0700`
//! cwd cleaned on drop, own process group (`process_group(0)` + `killpg(SIGKILL)`), and
//! single-threaded non-blocking `poll()` pipe I/O strictly bounded by `64 KiB` and timeout.

#[cfg(unix)]
use std::fs::File;
#[cfg(unix)]
use std::io::{ErrorKind, Read, Write};
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::process::{ChildStdin, Command, ExitStatus, Stdio};
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

#[cfg(unix)]
use rsi_common::asset_fs::AssetDir;
use rsi_common::seed_policy::{
    ERR_POLICY_EXECUTION_FAILED, ERR_POLICY_INTEGRITY_REFUSED, ERR_POLICY_OUTPUT_TOO_LARGE,
    ERR_POLICY_PLAN_INVALID, ERR_POLICY_TIMEOUT, SEED_POLICY_QUERY_PREVIEW_MAX_BYTES,
    SEED_POLICY_RECALL_MAX_LIMIT, SEED_POLICY_SCHEMA_VERSION, SeedPolicyError, SeedPolicyPlanV1,
    SeedPolicySnapshotV1, ValidatedSeedPolicyPlan, validate_policy_plan,
};
#[cfg(unix)]
use rsi_common::worker_fs_isolation::{
    FsAccess, FsGrant, SYSTEM_RO, SYSTEM_RW_FILES, SessionFsPolicy,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// #9603: Parent directory under `<seed_home>` holding grown local state.
pub const POLICY_GROWN_DIR_NAME: &str = "grown";
/// #9603: Subdirectory under `<seed_home>/grown` holding local turn policy.
pub const POLICY_DIR_NAME: &str = "policy";
/// #9603: Private per-invocation runtime staging directory under `<seed_home>/grown`.
pub const POLICY_RUNTIME_DIR_NAME: &str = ".policy-runtime";
/// #9603: Policy manifest filename under `<seed_home>/grown/policy`.
pub const POLICY_MANIFEST_FILENAME: &str = "manifest.json";
/// #9603: Executable subdirectory under `<seed_home>/grown/policy`.
pub const POLICY_BIN_DIR_NAME: &str = "bin";
/// #9603: Constrained policy executable name under `<seed_home>/grown/policy/bin`.
pub const POLICY_EXECUTABLE_NAME: &str = "seed-policy";

/// #9603: Default timeout in milliseconds when `manifest.timeout_ms` is omitted.
pub const POLICY_DEFAULT_TIMEOUT_MS: u64 = 2000;
/// #9603: Lower clamp bound for `manifest.timeout_ms`.
pub const POLICY_MIN_TIMEOUT_MS: u64 = 100;
/// #9603: Upper clamp bound for `manifest.timeout_ms`.
pub const POLICY_MAX_TIMEOUT_MS: u64 = 5000;

/// #9603: Maximum bytes transferred over `stdin`, `stdout`, or `stderr` (`64 KiB`).
pub const POLICY_MAX_STDIO_BYTES: usize = 64 * 1024;
/// #9603: Maximum bytes read from `manifest.json` (`64 KiB`).
pub const POLICY_MAX_MANIFEST_BYTES: u64 = 64 * 1024;
/// #9603: Maximum size of `bin/seed-policy` staged into the immutable copy (`16 MiB`).
pub const POLICY_MAX_EXECUTABLE_BYTES: u64 = 16 * 1024 * 1024;

/// #9603: On-disk manifest schema at `<seed_home>/grown/policy/manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeedPolicyManifestV1 {
    pub schema_version: u32,
    pub enabled: bool,
    pub executable_sha256: String,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

impl SeedPolicyManifestV1 {
    /// #9603: Effective execution timeout clamped to `100..=5000` ms (default `2000` ms).
    #[must_use]
    pub fn effective_timeout(&self) -> Duration {
        let clamped = self
            .timeout_ms
            .unwrap_or(POLICY_DEFAULT_TIMEOUT_MS)
            .clamp(POLICY_MIN_TIMEOUT_MS, POLICY_MAX_TIMEOUT_MS);
        Duration::from_millis(clamped)
    }
}

/// #9603: Typed fail-closed error returned by [`prepare_turn_policy`] and [`evaluate_turn_policy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeedPolicyRunError {
    IntegrityRefused(String),
    TimedOut(String),
    OutputTooLarge(String),
    ExecutionFailed(String),
    PlanDecodeFailed(String),
    PlanValidation(SeedPolicyError),
}

impl SeedPolicyRunError {
    /// #9603: Stable refusal code for structured daemon RPC errors.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::IntegrityRefused(_) => ERR_POLICY_INTEGRITY_REFUSED,
            Self::TimedOut(_) => ERR_POLICY_TIMEOUT,
            Self::OutputTooLarge(_) => ERR_POLICY_OUTPUT_TOO_LARGE,
            Self::ExecutionFailed(_) => ERR_POLICY_EXECUTION_FAILED,
            Self::PlanDecodeFailed(_) => ERR_POLICY_PLAN_INVALID,
            Self::PlanValidation(err) => err.code(),
        }
    }

    // #9621: Return the unprefixed human detail so StructuredRpc formats "{code}: {detail}" once.
    #[must_use]
    pub fn detail(&self) -> String {
        match self {
            Self::IntegrityRefused(detail)
            | Self::TimedOut(detail)
            | Self::OutputTooLarge(detail)
            | Self::ExecutionFailed(detail)
            | Self::PlanDecodeFailed(detail) => detail.clone(),
            Self::PlanValidation(err) => err.to_string(),
        }
    }

    /// #9679: [`Self::detail`] for the session event and the daemon log, without
    /// the two numbers a plan chose itself.
    #[must_use]
    pub fn recorded_cause(&self) -> String {
        match self {
            Self::PlanValidation(SeedPolicyError::UnsupportedSchemaVersion(_)) => format!(
                "unsupported policy plan schema_version; expected {SEED_POLICY_SCHEMA_VERSION}"
            ),
            Self::PlanValidation(SeedPolicyError::InvalidRecallLimit(_)) => {
                format!("policy plan `recall_limit` must be in 1..={SEED_POLICY_RECALL_MAX_LIMIT}")
            }
            _ => self.detail(),
        }
    }
}

impl std::fmt::Display for SeedPolicyRunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code(), self.detail())
    }
}

impl std::error::Error for SeedPolicyRunError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::PlanValidation(err) => Some(err),
            Self::IntegrityRefused(_)
            | Self::TimedOut(_)
            | Self::OutputTooLarge(_)
            | Self::ExecutionFailed(_)
            | Self::PlanDecodeFailed(_) => None,
        }
    }
}

impl From<SeedPolicyError> for SeedPolicyRunError {
    fn from(err: SeedPolicyError) -> Self {
        Self::PlanValidation(err)
    }
}

#[cfg(unix)]
struct StagedPolicyImage {
    runtime_dir: PathBuf,
    run_dir: PathBuf,
    exe_path: PathBuf,
}

#[cfg(unix)]
impl Drop for StagedPolicyImage {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        // #9603: Restore 0700 on `.run-<uuid>` so the single `0500` staged file and
        // #9603: its private directory are always removed cleanly on drop.
        let _ = std::fs::set_permissions(&self.run_dir, std::fs::Permissions::from_mode(0o700));
        let _ = std::fs::remove_file(&self.exe_path);
        let _ = std::fs::remove_dir(&self.run_dir);
    }
}

/// #9603: Integrity-verified immutable staged policy executable ready to run one turn snapshot.
pub struct PreparedTurnPolicy {
    #[cfg(unix)]
    staged: StagedPolicyImage,
    timeout: Duration,
}

impl std::fmt::Debug for PreparedTurnPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedTurnPolicy")
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl PreparedTurnPolicy {
    /// #9603: Clamped timeout configured by `manifest.json`.
    #[must_use]
    pub const fn timeout(&self) -> Duration {
        self.timeout
    }

    /// #9603: Execute the immutable verified staged policy binary across the OS process
    /// and filesystem confinement boundary and strictly validate its [`SeedPolicyPlanV1`].
    pub fn execute(
        self,
        snapshot: &SeedPolicySnapshotV1,
    ) -> Result<ValidatedSeedPolicyPlan, SeedPolicyRunError> {
        execute_prepared(self, snapshot)
    }
}

/// #9603: Compute canonical `sha256:<64-lower-hex>` digest of raw bytes.
#[must_use]
pub fn sha256_hex_digest(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

#[cfg(unix)]
fn is_valid_sha256_digest(digest: &str) -> bool {
    digest.strip_prefix("sha256:").is_some_and(|hex_part| {
        hex_part.len() == 64
            && hex_part
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn integrity_err(detail: impl Into<String>) -> SeedPolicyRunError {
    SeedPolicyRunError::IntegrityRefused(detail.into())
}

/// #9679: an I/O fault while staging is not tampering, so it must not refuse the turn.
#[cfg(unix)]
fn staging_err(detail: impl Into<String>) -> SeedPolicyRunError {
    SeedPolicyRunError::ExecutionFailed(detail.into())
}

/// #9603: Verify `<seed_home>/grown/policy` layout, ownership, strict permissions,
/// manifest, and stage a single-link, read-only (`0500`), SHA-256-verified immutable copy
/// under `<seed_home>/grown/.policy-runtime/.run-<uuid>/seed-policy`.
///
/// Returns `Ok(None)` immediately when `<seed_home>/grown/policy` or `manifest.json` is
/// absent or `enabled == false` (zero staging, zero subprocess spawn, zero extra I/O).
pub fn prepare_turn_policy(
    seed_home: &Path,
) -> Result<Option<PreparedTurnPolicy>, SeedPolicyRunError> {
    #[cfg(unix)]
    {
        unix_prepare::prepare(seed_home)
    }
    #[cfg(not(unix))]
    {
        let policy_dir = seed_home.join(POLICY_GROWN_DIR_NAME).join(POLICY_DIR_NAME);
        if !policy_dir.exists() {
            return Ok(None);
        }
        Err(integrity_err(
            "constrained turn-policy subprocess requires Unix pinned descriptor verification",
        ))
    }
}

/// #9603: Verify, stage, and execute `<seed_home>/grown/policy/bin/seed-policy` for `snapshot`.
/// Returns `Ok(None)` immediately when absent or disabled.
pub fn evaluate_turn_policy(
    seed_home: &Path,
    snapshot: &SeedPolicySnapshotV1,
) -> Result<Option<ValidatedSeedPolicyPlan>, SeedPolicyRunError> {
    let Some(prepared) = prepare_turn_policy(seed_home)? else {
        return Ok(None);
    };
    prepared.execute(snapshot).map(Some)
}

#[cfg(unix)]
mod unix_prepare {
    use super::*;
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, mkdirat, openat, statat};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use uuid::Uuid;

    fn classify_entry(
        parent: &AssetDir,
        name: &str,
        error: &std::io::Error,
        label: &str,
    ) -> String {
        if error.raw_os_error() == Some(nix::libc::ELOOP) {
            return format!("{label}: symlink refused");
        }
        if let Ok(fd) = parent.try_clone_file()
            && let Ok(stat) = statat(&fd, name, AtFlags::SYMLINK_NOFOLLOW)
        {
            let ftype = FileType::from_raw_mode(stat.st_mode as _);
            if ftype == FileType::Symlink {
                return format!("{label}: symlink refused");
            }
            if ftype != FileType::RegularFile && ftype != FileType::Directory {
                return format!("{label}: special file ({ftype:?}) refused");
            }
        }
        if error.kind() == ErrorKind::InvalidInput
            || matches!(
                error.raw_os_error(),
                Some(nix::libc::ENOTDIR | nix::libc::ENXIO)
            )
        {
            return format!("{label}: unexpected file type");
        }
        format!("{label}: {error}")
    }

    fn open_optional_dir(
        parent: &AssetDir,
        name: &str,
        label: &str,
    ) -> Result<Option<AssetDir>, SeedPolicyRunError> {
        match parent.open_dir(Path::new(name)) {
            Ok(dir) => Ok(Some(dir)),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(integrity_err(classify_entry(parent, name, &error, label))),
        }
    }

    fn open_required_dir(
        parent: &AssetDir,
        name: &str,
        label: &str,
    ) -> Result<AssetDir, SeedPolicyRunError> {
        match parent.open_dir(Path::new(name)) {
            Ok(dir) => Ok(dir),
            Err(error) if error.kind() == ErrorKind::NotFound => Err(integrity_err(format!(
                "{label}: missing required directory"
            ))),
            Err(error) => Err(integrity_err(classify_entry(parent, name, &error, label))),
        }
    }

    fn open_optional_file(
        parent: &AssetDir,
        name: &str,
        label: &str,
    ) -> Result<Option<File>, SeedPolicyRunError> {
        match parent.read_file(Path::new(name)) {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(integrity_err(classify_entry(parent, name, &error, label))),
        }
    }

    fn open_required_file(
        parent: &AssetDir,
        name: &str,
        label: &str,
    ) -> Result<File, SeedPolicyRunError> {
        match parent.read_file(Path::new(name)) {
            Ok(file) => Ok(file),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                Err(integrity_err(format!("{label}: missing required file")))
            }
            Err(error) => Err(integrity_err(classify_entry(parent, name, &error, label))),
        }
    }

    fn check_dir_not_writable_by_others(
        dir: &AssetDir,
        euid: u32,
        label: &str,
    ) -> Result<(), SeedPolicyRunError> {
        let fd = dir
            .try_clone_file()
            .map_err(|err| integrity_err(format!("{label}: clone descriptor failed: {err}")))?;
        let meta = fd
            .metadata()
            .map_err(|err| integrity_err(format!("{label}: stat failed: {err}")))?;
        if !meta.is_dir() {
            return Err(integrity_err(format!("{label}: not a directory")));
        }
        if meta.uid() != euid {
            return Err(integrity_err(format!(
                "{label}: directory owner uid {} does not match current euid {euid}",
                meta.uid()
            )));
        }
        let mode = meta.mode() & 0o7777;
        if (mode & 0o022) != 0 {
            return Err(integrity_err(format!(
                "{label}: unsafe directory mode {mode:#o}"
            )));
        }
        Ok(())
    }

    fn check_dir_exact_0700(
        dir: &AssetDir,
        euid: u32,
        label: &str,
    ) -> Result<(), SeedPolicyRunError> {
        let fd = dir
            .try_clone_file()
            .map_err(|err| integrity_err(format!("{label}: clone descriptor failed: {err}")))?;
        let meta = fd
            .metadata()
            .map_err(|err| integrity_err(format!("{label}: stat failed: {err}")))?;
        if !meta.is_dir() {
            return Err(integrity_err(format!("{label}: not a directory")));
        }
        if meta.uid() != euid {
            return Err(integrity_err(format!(
                "{label}: directory owner uid {} does not match current euid {euid}",
                meta.uid()
            )));
        }
        let mode = meta.mode() & 0o7777;
        if mode != 0o700 {
            return Err(integrity_err(format!(
                "{label}: directory mode {mode:#o} must be exact 0700"
            )));
        }
        Ok(())
    }

    fn read_manifest(file: File, euid: u32) -> Result<SeedPolicyManifestV1, SeedPolicyRunError> {
        let meta = file
            .metadata()
            .map_err(|err| integrity_err(format!("manifest.json: stat failed: {err}")))?;
        if !meta.is_file() {
            return Err(integrity_err("manifest.json: not a regular file"));
        }
        if meta.uid() != euid {
            return Err(integrity_err(format!(
                "manifest.json: owner uid {} does not match current euid {euid}",
                meta.uid()
            )));
        }
        let mode = meta.mode() & 0o7777;
        if mode != 0o600 {
            return Err(integrity_err(format!(
                "manifest.json: mode {mode:#o} must be exact 0600"
            )));
        }

        let mut bytes = Vec::new();
        file.take(POLICY_MAX_MANIFEST_BYTES.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|err| integrity_err(format!("manifest.json: read failed: {err}")))?;
        if bytes.len() as u64 > POLICY_MAX_MANIFEST_BYTES {
            return Err(integrity_err(format!(
                "manifest.json exceeds {POLICY_MAX_MANIFEST_BYTES}-byte limit"
            )));
        }
        let text = String::from_utf8(bytes)
            .map_err(|_| integrity_err("manifest.json is not valid UTF-8"))?;
        let manifest: SeedPolicyManifestV1 = serde_json::from_str(&text)
            .map_err(|err| integrity_err(format!("manifest.json is malformed: {err}")))?;
        if manifest.schema_version != SEED_POLICY_SCHEMA_VERSION {
            return Err(integrity_err(format!(
                "manifest.json unsupported schema_version {}; expected {SEED_POLICY_SCHEMA_VERSION}",
                manifest.schema_version
            )));
        }
        if !is_valid_sha256_digest(&manifest.executable_sha256) {
            return Err(integrity_err(
                "manifest.json executable_sha256 must be formatted as sha256:<64-lower-hex>",
            ));
        }
        Ok(manifest)
    }

    fn ensure_runtime_dir_0700(
        grown: &AssetDir,
        euid: u32,
    ) -> Result<AssetDir, SeedPolicyRunError> {
        let grown_fd = grown
            .try_clone_file()
            .map_err(|err| staging_err(format!("grown: clone descriptor failed: {err}")))?;
        let created = match statat(
            &grown_fd,
            POLICY_RUNTIME_DIR_NAME,
            AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Ok(stat) => {
                let ftype = FileType::from_raw_mode(stat.st_mode as _);
                if ftype == FileType::Symlink {
                    return Err(integrity_err("grown/.policy-runtime: symlink refused"));
                }
                if ftype != FileType::Directory {
                    return Err(integrity_err("grown/.policy-runtime: not a directory"));
                }
                false
            }
            Err(rustix::io::Errno::NOENT) => {
                match mkdirat(
                    &grown_fd,
                    POLICY_RUNTIME_DIR_NAME,
                    Mode::RUSR | Mode::WUSR | Mode::XUSR,
                ) {
                    Ok(()) => true,
                    Err(rustix::io::Errno::EXIST) => false,
                    Err(err) => {
                        return Err(staging_err(format!(
                            "grown/.policy-runtime: mkdirat failed: {err}"
                        )));
                    }
                }
            }
            Err(err) => {
                return Err(staging_err(format!(
                    "grown/.policy-runtime: statat failed: {err}"
                )));
            }
        };

        let runtime_dir =
            open_required_dir(grown, POLICY_RUNTIME_DIR_NAME, "grown/.policy-runtime")?;
        if created {
            let rt_fd = runtime_dir.try_clone_file().map_err(|err| {
                staging_err(format!("grown/.policy-runtime: clone fd failed: {err}"))
            })?;
            rt_fd
                .set_permissions(std::fs::Permissions::from_mode(0o700))
                .map_err(|err| {
                    staging_err(format!("grown/.policy-runtime: chmod 0700 failed: {err}"))
                })?;
        }
        check_dir_exact_0700(&runtime_dir, euid, "grown/.policy-runtime")?;
        Ok(runtime_dir)
    }

    /// #9679: read the whole source and check it against the manifest before
    /// anything is staged, so a staging fault cannot hide a changed file. The
    /// returned bytes are the ones staged.
    fn read_verified_executable(
        src_file: File,
        expected_sha256: &str,
    ) -> Result<Vec<u8>, SeedPolicyRunError> {
        let mut bytes = Vec::new();
        src_file
            .take(POLICY_MAX_EXECUTABLE_BYTES.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|err| integrity_err(format!("bin/seed-policy: read failed: {err}")))?;
        if bytes.len() as u64 > POLICY_MAX_EXECUTABLE_BYTES {
            return Err(integrity_err(format!(
                "bin/seed-policy exceeds {POLICY_MAX_EXECUTABLE_BYTES}-byte limit"
            )));
        }
        if bytes.is_empty() {
            return Err(integrity_err("bin/seed-policy is empty"));
        }
        if sha256_hex_digest(&bytes) != expected_sha256 {
            return Err(integrity_err(
                "bin/seed-policy SHA-256 digest disagrees with manifest.json",
            ));
        }
        Ok(bytes)
    }

    fn stage_verified_executable(
        runtime_dir: &AssetDir,
        runtime_path: &Path,
        verified: &[u8],
        euid: u32,
    ) -> Result<StagedPolicyImage, SeedPolicyRunError> {
        let rt_fd = runtime_dir
            .try_clone_file()
            .map_err(|err| staging_err(format!("grown/.policy-runtime: clone fd failed: {err}")))?;
        let run_dir_name = format!(".run-{}", Uuid::new_v4());
        mkdirat(&rt_fd, &run_dir_name, Mode::RUSR | Mode::WUSR | Mode::XUSR).map_err(|err| {
            staging_err(format!(
                "grown/.policy-runtime/{run_dir_name}: mkdirat failed: {err}"
            ))
        })?;

        let run_dir_path = runtime_path.join(&run_dir_name);
        let exe_path = run_dir_path.join(POLICY_EXECUTABLE_NAME);
        let staged = StagedPolicyImage {
            runtime_dir: runtime_path.to_path_buf(),
            run_dir: run_dir_path,
            exe_path,
        };

        let run_dir = open_required_dir(runtime_dir, &run_dir_name, "policy staging dir")?;
        let run_dir_fd = run_dir
            .try_clone_file()
            .map_err(|err| staging_err(format!("policy staging dir: clone fd failed: {err}")))?;
        run_dir_fd
            .set_permissions(std::fs::Permissions::from_mode(0o700))
            .map_err(|err| staging_err(format!("policy staging dir: chmod 0700 failed: {err}")))?;
        check_dir_exact_0700(&run_dir, euid, "policy staging dir")?;

        let mut dst_file: File = openat(
            &run_dir_fd,
            POLICY_EXECUTABLE_NAME,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::XUSR,
        )
        .map_err(|err| {
            staging_err(format!(
                "policy staged executable: openat create failed: {err}"
            ))
        })?
        .into();

        // #9603: The private single-link inode receives the verified bytes, so
        // #9603: in-place overwrites on the source inode can never affect the
        // #9603: staged image.
        dst_file
            .write_all(verified)
            .map_err(|err| staging_err(format!("policy staged executable: write failed: {err}")))?;

        let dst_meta = dst_file
            .metadata()
            .map_err(|err| staging_err(format!("policy staged executable: fstat failed: {err}")))?;
        if !dst_meta.is_file()
            || dst_meta.uid() != euid
            || dst_meta.nlink() != 1
            || dst_meta.len() != verified.len() as u64
        {
            return Err(integrity_err(
                "policy staged executable failed single-link/ownership verification",
            ));
        }

        dst_file
            .set_permissions(std::fs::Permissions::from_mode(0o500))
            .map_err(|err| {
                staging_err(format!(
                    "policy staged executable: fchmod 0500 failed: {err}"
                ))
            })?;
        dst_file
            .flush()
            .map_err(|err| staging_err(format!("policy staged executable: flush failed: {err}")))?;
        // #9603: Close the sole write descriptor completely before sealing the directory
        // #9603: and spawning, preventing ETXTBSY and leaving zero writable handles.
        drop(dst_file);

        run_dir_fd
            .set_permissions(std::fs::Permissions::from_mode(0o500))
            .map_err(|err| staging_err(format!("policy staging dir: chmod 0500 failed: {err}")))?;
        Ok(staged)
    }

    pub(super) fn prepare(
        seed_home: &Path,
    ) -> Result<Option<PreparedTurnPolicy>, SeedPolicyRunError> {
        let canonical_home = match std::fs::canonicalize(seed_home) {
            Ok(path) => path,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(integrity_err(format!(
                    "cannot canonicalize seed home: {error}"
                )));
            }
        };
        let root = match AssetDir::open(&canonical_home) {
            Ok(dir) => dir,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) if error.kind() == ErrorKind::PermissionDenied => return Ok(None), // LOCAL ONLY, do not commit
            Err(error) => {
                return Err(integrity_err(format!(
                    "cannot open pinned seed home: {error}"
                )));
            }
        };
        let Some(grown) = open_optional_dir(&root, POLICY_GROWN_DIR_NAME, "grown")? else {
            return Ok(None);
        };
        let Some(policy_dir) = open_optional_dir(&grown, POLICY_DIR_NAME, "grown/policy")? else {
            return Ok(None);
        };
        let Some(manifest_file) = open_optional_file(
            &policy_dir,
            POLICY_MANIFEST_FILENAME,
            "grown/policy/manifest.json",
        )?
        else {
            return Ok(None);
        };

        let euid = nix::unistd::geteuid().as_raw();
        check_dir_not_writable_by_others(&root, euid, "seed_home")?;
        check_dir_not_writable_by_others(&grown, euid, "grown")?;
        check_dir_exact_0700(&policy_dir, euid, "grown/policy")?;

        let manifest = read_manifest(manifest_file, euid)?;
        if !manifest.enabled {
            return Ok(None);
        }

        let bin_dir = open_required_dir(&policy_dir, POLICY_BIN_DIR_NAME, "grown/policy/bin")?;
        check_dir_exact_0700(&bin_dir, euid, "grown/policy/bin")?;

        let exe_file = open_required_file(
            &bin_dir,
            POLICY_EXECUTABLE_NAME,
            "grown/policy/bin/seed-policy",
        )?;
        let exe_meta = exe_file
            .metadata()
            .map_err(|err| integrity_err(format!("bin/seed-policy: stat failed: {err}")))?;
        if !exe_meta.is_file() {
            return Err(integrity_err("bin/seed-policy is not a regular file"));
        }
        if exe_meta.uid() != euid {
            return Err(integrity_err(format!(
                "bin/seed-policy: owner uid {} does not match current euid {euid}",
                exe_meta.uid()
            )));
        }
        let exe_mode = exe_meta.mode() & 0o7777;
        if (exe_mode & 0o022) != 0 || (exe_mode & 0o6000) != 0 {
            return Err(integrity_err(format!(
                "bin/seed-policy: unsafe permissions {exe_mode:#o} (must not be group/world-writable or setuid/setgid)"
            )));
        }
        if (exe_mode & 0o100) == 0 {
            return Err(integrity_err(format!(
                "bin/seed-policy: owner-execute bit is not set (mode {exe_mode:#o})"
            )));
        }
        if exe_meta.len() == 0 || exe_meta.len() > POLICY_MAX_EXECUTABLE_BYTES {
            return Err(integrity_err(format!(
                "bin/seed-policy size ({} bytes) must be in 1..={POLICY_MAX_EXECUTABLE_BYTES}",
                exe_meta.len()
            )));
        }

        let verified = read_verified_executable(exe_file, &manifest.executable_sha256)?;
        let runtime_dir = ensure_runtime_dir_0700(&grown, euid)?;
        let runtime_path = canonical_home
            .join(POLICY_GROWN_DIR_NAME)
            .join(POLICY_RUNTIME_DIR_NAME);
        let staged = stage_verified_executable(&runtime_dir, &runtime_path, &verified, euid)?;

        Ok(Some(PreparedTurnPolicy {
            staged,
            timeout: manifest.effective_timeout(),
        }))
    }
}

#[cfg(unix)]
fn build_policy_fs_policy(staged_run_dir: &Path, cwd_dir: &Path) -> SessionFsPolicy {
    let mut grants = Vec::with_capacity(SYSTEM_RO.len() + SYSTEM_RW_FILES.len() + 2);
    for path in SYSTEM_RO {
        grants.push(FsGrant {
            path: PathBuf::from(path),
            access: FsAccess::Ro,
            source: "system".to_string(),
        });
    }
    for path in SYSTEM_RW_FILES {
        grants.push(FsGrant {
            path: PathBuf::from(path),
            access: FsAccess::Rw,
            source: "system".to_string(),
        });
    }
    // #9603: Staged executable directory is read+exec only; fresh cwd is read+write.
    grants.push(FsGrant {
        path: staged_run_dir.to_path_buf(),
        access: FsAccess::Ro,
        source: "policy_staged_exe".to_string(),
    });
    grants.push(FsGrant {
        path: cwd_dir.to_path_buf(),
        access: FsAccess::Rw,
        source: "policy_cwd".to_string(),
    });
    SessionFsPolicy {
        grants,
        // #9603: Zero Unix socket grants — daemon socket, user bus, and ssh-agent are denied.
        unix_sockets: Vec::new(),
        refused: Vec::new(),
        residuals: Vec::new(),
    }
}

// #9603: Landlock mediates pathname Unix socket connect starting at ABI 9.
#[cfg(any(target_os = "linux", test))]
const LANDLOCK_UNIX_SOCKET_MIN_ABI: i64 = 9;

// #9603: Hard upper bound on macOS `RLIMIT_NOFILE` so `mark_extra_fds_cloexec` never
// #9603: silently truncates open descriptors above a cap or loops indefinitely.
#[cfg(any(target_os = "macos", test))]
const MAX_MACOS_CLOEXEC_NOFILE: u64 = 1_048_576;

// #9603: True on Linux targets where the inline seccomp-BPF socket filter is compiled.
#[cfg(target_os = "linux")]
const HAS_SECCOMP_SOCKET_FILTER: bool = cfg!(all(
    target_os = "linux",
    target_pointer_width = "64",
    target_endian = "little",
    any(target_arch = "x86_64", target_arch = "aarch64"),
));

// #9603: Pure check that Linux socket confinement is enforceable either via the
// #9603: seccomp-BPF socket filter or via Landlock ABI >= 9.
#[cfg(any(target_os = "linux", test))]
fn check_socket_confinement_supported(
    landlock_abi: Option<i64>,
    has_seccomp_socket_filter: bool,
) -> Result<(), SeedPolicyRunError> {
    if has_seccomp_socket_filter {
        return Ok(());
    }
    match landlock_abi {
        Some(abi) if abi >= LANDLOCK_UNIX_SOCKET_MIN_ABI => Ok(()),
        Some(abi) => Err(SeedPolicyRunError::ExecutionFailed(format!(
            "policy socket confinement requires seccomp socket filter or Landlock ABI >= {LANDLOCK_UNIX_SOCKET_MIN_ABI} (kernel ABI {abi})"
        ))),
        None => Err(SeedPolicyRunError::ExecutionFailed(format!(
            "policy socket confinement requires seccomp socket filter or Landlock ABI >= {LANDLOCK_UNIX_SOCKET_MIN_ABI} (Landlock ABI unavailable)"
        ))),
    }
}

// #9603: Validate macOS `RLIMIT_NOFILE` soft limit without allocating (async-signal-safe).
#[cfg(any(target_os = "macos", test))]
fn validate_macos_nofile_limit(rlim_cur: u64) -> std::io::Result<i32> {
    if rlim_cur > MAX_MACOS_CLOEXEC_NOFILE {
        return Err(std::io::Error::from_raw_os_error(nix::libc::ERANGE));
    }
    i32::try_from(rlim_cur).map_err(|_| std::io::Error::from_raw_os_error(nix::libc::ERANGE))
}

// #9603: Compact seccomp-BPF filter denying `SYS_socket`, `SYS_socketpair`, and
// #9603: `SYS_connect` with `SECCOMP_RET_ERRNO | EPERM` across all Linux Landlock ABIs.
// #9603: Async-signal-safe (stack-only, zero allocations); runs after `LandlockFence`
// #9603: sets `PR_SET_NO_NEW_PRIVS = 1`.
#[cfg(all(
    target_os = "linux",
    target_pointer_width = "64",
    target_endian = "little",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn install_socket_deny_seccomp_filter() -> std::io::Result<()> {
    use nix::libc::{self, sock_filter, sock_fprog};

    #[cfg(target_arch = "x86_64")]
    const ARCH: u32 = 0xc000_003e;
    #[cfg(target_arch = "aarch64")]
    const ARCH: u32 = 0xc000_00b7;

    const fn op(code: u16, k: u32, jt: u8, jf: u8) -> sock_filter {
        sock_filter { code, jt, jf, k }
    }
    const fn load(offset: u32) -> sock_filter {
        op(0x20, offset, 0, 0)
    }
    const fn skip_unless(value: u32) -> sock_filter {
        op(0x15, value, 0, 1)
    }
    const fn result(value: u32) -> sock_filter {
        op(0x06, value, 0, 0)
    }

    const EPERM_U32: u32 = libc::EPERM.unsigned_abs();
    const DENY: sock_filter = result(libc::SECCOMP_RET_ERRNO | EPERM_U32);
    const ALLOW: sock_filter = result(libc::SECCOMP_RET_ALLOW);

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let mut code = [
        // #9603: Reject foreign syscall ABIs (e.g. 32-bit compat) via `seccomp_data.arch`.
        load(4),
        op(0x15, ARCH, 1, 0),
        DENY,
        // #9603: Reject `__X32_SYSCALL_BIT` (0x4000_0000) in `seccomp_data.nr`.
        load(0),
        op(0x45, 0x4000_0000, 0, 1),
        DENY,
        // #9603: Deny socket creation and outbound connect with EPERM.
        skip_unless(libc::SYS_socket as u32),
        DENY,
        skip_unless(libc::SYS_socketpair as u32),
        DENY,
        skip_unless(libc::SYS_connect as u32),
        DENY,
        ALLOW,
    ];
    let filter_len =
        u16::try_from(code.len()).map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
    let program = sock_fprog {
        len: filter_len,
        filter: code.as_mut_ptr(),
    };
    // SAFETY: `LandlockFence` already set `PR_SET_NO_NEW_PRIVS = 1`, and `prctl` copies the stack BPF filter synchronously.
    if unsafe {
        libc::prctl(
            libc::PR_SET_SECCOMP,
            libc::c_ulong::from(libc::SECCOMP_MODE_FILTER),
            &raw const program,
            0_u64,
            0_u64,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

// #9603: Other Linux architectures require Landlock ABI >= 9 (checked pre-spawn by
// #9603: `check_socket_confinement_supported`).
#[cfg(all(
    target_os = "linux",
    not(all(
        target_pointer_width = "64",
        target_endian = "little",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))
))]
const fn install_socket_deny_seccomp_filter() -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn mark_extra_fds_cloexec() -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        // #9603: `CLOSE_RANGE_CLOEXEC` (Linux >= 5.11; Landlock requires >= 5.13) atomically
        // #9603: marks every fd >= 3 close-on-exec without any descriptor-number cap while
        // #9603: keeping stdlib's exec-error pipe open until `execve` completes.
        const CLOSE_RANGE_CLOEXEC: nix::libc::c_uint = 1 << 2;
        // SAFETY: `SYS_close_range` is async-signal-safe and updates only fd flags >= 3.
        let rc = unsafe {
            nix::libc::syscall(
                nix::libc::SYS_close_range,
                3 as nix::libc::c_uint,
                nix::libc::c_uint::MAX,
                CLOSE_RANGE_CLOEXEC,
            )
        };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    {
        let mut rlim = nix::libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `getrlimit` is async-signal-safe and writes to our stack `rlimit`.
        if unsafe { nix::libc::getrlimit(nix::libc::RLIMIT_NOFILE, &raw mut rlim) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let max_fd = validate_macos_nofile_limit(rlim.rlim_cur)?;
        for fd in 3..max_fd {
            // SAFETY: `fcntl(F_SETFD, FD_CLOEXEC)` is async-signal-safe; non-EBADF errors fail closed.
            if unsafe { nix::libc::fcntl(fd, nix::libc::F_SETFD, nix::libc::FD_CLOEXEC) } < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(nix::libc::EBADF) {
                    return Err(err);
                }
            }
        }
        Ok(())
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Err(std::io::Error::from_raw_os_error(nix::libc::ENOSYS))
    }
}

// #1656: Seatbelt SBPL top-level forms for macOS turn-policy network and Mach DNS-SD confinement.
#[cfg(any(target_os = "macos", test))]
const SBPL_VERSION_1: &str = "(version 1)";
#[cfg(any(target_os = "macos", test))]
const SBPL_ALLOW_DEFAULT: &str = "(allow default)";
#[cfg(any(target_os = "macos", test))]
const SBPL_DENY_FILE_ALL: &str = "(deny file*)";
#[cfg(any(target_os = "macos", test))]
const SBPL_DENY_UNIX_OUTBOUND: &str = "(deny network-outbound (remote unix-socket))";
#[cfg(any(target_os = "macos", test))]
const SBPL_ALLOW_MDNS_RESPONDER: &str = "(allow network-outbound (remote unix-socket (path-literal \"/private/var/run/mDNSResponder\")))";
#[cfg(any(target_os = "macos", test))]
const SBPL_DENY_NETWORK_ALL: &str = "(deny network*)";
#[cfg(any(target_os = "macos", test))]
const SBPL_DENY_IP_OUTBOUND: &str = "(deny network-outbound (remote ip))";
#[cfg(any(target_os = "macos", test))]
const SBPL_DENY_IP_INBOUND: &str = "(deny network-inbound (local ip))";
#[cfg(any(target_os = "macos", test))]
const SBPL_DENY_IP_BIND: &str = "(deny network-bind (local ip))";
#[cfg(any(target_os = "macos", test))]
const SBPL_DENY_MACH_DNSSD: &str = "(deny mach-lookup (global-name \"com.apple.dnssd.service\"))";
#[cfg(target_os = "macos")]
const SANDBOX_EXEC_PATH: &str = "/usr/bin/sandbox-exec";

// #1656: Strip SBPL `;` comments while respecting double-quoted string literals and backslash escapes, failing closed on NUL or unterminated strings.
#[cfg(any(target_os = "macos", test))]
fn strip_sbpl_comments(profile: &str) -> Result<String, SeedPolicyRunError> {
    if profile.contains('\0') {
        return Err(SeedPolicyRunError::ExecutionFailed(
            "policy Seatbelt profile contains an interior NUL byte".into(),
        ));
    }
    let mut out = String::with_capacity(profile.len());
    let mut in_string = false;
    let mut escaped = false;
    let mut in_comment = false;
    for ch in profile.chars() {
        if in_comment {
            if ch == '\n' {
                in_comment = false;
                out.push('\n');
            }
            continue;
        }
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            ';' => in_comment = true,
            '"' => {
                in_string = true;
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    if in_string || escaped {
        return Err(SeedPolicyRunError::ExecutionFailed(
            "policy Seatbelt profile contains an unterminated string literal".into(),
        ));
    }
    Ok(out)
}

// #1656: Parse comment-stripped SBPL into active balanced top-level parenthesized forms, failing closed on stray tokens or unbalanced parens.
#[cfg(any(target_os = "macos", test))]
fn parse_sbpl_top_level_forms(stripped: &str) -> Result<Vec<String>, SeedPolicyRunError> {
    let mut forms = Vec::new();
    let mut depth: usize = 0;
    let mut form_start: Option<usize> = None;
    let mut in_string = false;
    let mut escaped = false;

    for (idx, ch) in stripped.char_indices() {
        if depth == 0 {
            if ch.is_whitespace() {
                continue;
            }
            if ch == '(' {
                depth = 1;
                form_start = Some(idx);
                continue;
            }
            return Err(SeedPolicyRunError::ExecutionFailed(
                "policy Seatbelt profile contains unexpected top-level token outside S-expression"
                    .into(),
            ));
        }

        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }

        match ch {
            '"' => in_string = true,
            '(' => depth = depth.saturating_add(1),
            ')' => {
                depth -= 1;
                if depth == 0 {
                    let start = form_start.take().ok_or_else(|| {
                        SeedPolicyRunError::ExecutionFailed(
                            "policy Seatbelt profile internal parser state error".into(),
                        )
                    })?;
                    forms.push(stripped[start..=idx].trim().to_string());
                }
            }
            _ => {}
        }
    }

    if depth != 0 || in_string || escaped {
        return Err(SeedPolicyRunError::ExecutionFailed(
            "policy Seatbelt profile has unbalanced parentheses or unterminated string".into(),
        ));
    }
    Ok(forms)
}

// #1656: Extract all operation atoms of a top-level `(allow ...)` SBPL form before its first subform or string literal.
#[cfg(any(target_os = "macos", test))]
fn sbpl_allow_operations(form: &str) -> Vec<&str> {
    let Some(inner) = form.strip_prefix('(').and_then(|s| s.strip_suffix(')')) else {
        return Vec::new();
    };
    let mut rest = inner.trim_start();
    let action_end = rest
        .find(|ch: char| ch.is_whitespace() || ch == '(' || ch == ')' || ch == '"')
        .unwrap_or(rest.len());
    if &rest[..action_end] != "allow" {
        return Vec::new();
    }
    rest = &rest[action_end..];
    let mut ops = Vec::new();
    loop {
        rest = rest.trim_start();
        if rest.is_empty() || rest.starts_with('(') || rest.starts_with('"') {
            break;
        }
        let end = rest
            .find(|ch: char| ch.is_whitespace() || ch == '(' || ch == ')' || ch == '"')
            .unwrap_or(rest.len());
        if end == 0 {
            break;
        }
        ops.push(&rest[..end]);
        rest = &rest[end..];
    }
    ops
}

// #1656: Return true when an active top-level SBPL form allows any network operation.
#[cfg(any(target_os = "macos", test))]
fn is_allow_network_form(form: &str) -> bool {
    sbpl_allow_operations(form)
        .into_iter()
        .any(|op| op.starts_with("network"))
}

// #1656: Return true when an active top-level SBPL form allows Mach lookup/wildcard operations that could reopen DNS-SD.
#[cfg(any(target_os = "macos", test))]
fn is_allow_mach_lookup_form(form: &str) -> bool {
    sbpl_allow_operations(form)
        .into_iter()
        .any(|op| op == "mach-lookup" || op == "mach*")
}

// #1656: Structurally verify active top-level SBPL forms retain default-deny files, deny all network and Mach DNS-SD, and leave zero active network allows.
#[cfg(any(target_os = "macos", test))]
fn verify_macos_policy_profile(profile: &str) -> Result<(), SeedPolicyRunError> {
    let stripped = strip_sbpl_comments(profile)?;
    let forms = parse_sbpl_top_level_forms(&stripped)?;

    if forms.first().map(String::as_str) != Some(SBPL_VERSION_1)
        || forms
            .iter()
            .filter(|f| f.as_str() == SBPL_VERSION_1)
            .count()
            != 1
    {
        return Err(SeedPolicyRunError::ExecutionFailed(
            "policy Seatbelt profile lacks a single leading active (version 1) form".into(),
        ));
    }
    if forms.get(1).map(String::as_str) != Some(SBPL_ALLOW_DEFAULT)
        || forms
            .iter()
            .filter(|f| f.as_str() == SBPL_ALLOW_DEFAULT)
            .count()
            != 1
    {
        return Err(SeedPolicyRunError::ExecutionFailed(
            "policy Seatbelt profile lacks a single active (allow default) form".into(),
        ));
    }
    for required in [
        SBPL_DENY_FILE_ALL,
        SBPL_DENY_UNIX_OUTBOUND,
        SBPL_DENY_NETWORK_ALL,
        SBPL_DENY_IP_OUTBOUND,
        SBPL_DENY_IP_INBOUND,
        SBPL_DENY_IP_BIND,
        SBPL_DENY_MACH_DNSSD,
    ] {
        if forms.iter().filter(|f| f.as_str() == required).count() != 1 {
            return Err(SeedPolicyRunError::ExecutionFailed(format!(
                "policy Seatbelt profile lacks exact active rule {required}"
            )));
        }
    }
    if forms.iter().any(|form| {
        is_allow_network_form(form)
            || is_allow_mach_lookup_form(form)
            || form.contains("mDNSResponder")
    }) {
        return Err(SeedPolicyRunError::ExecutionFailed(
            "policy Seatbelt profile still contains an active network or DNS-SD allowance".into(),
        ));
    }
    Ok(())
}

// #1656: Structurally parse active SBPL forms, strip mDNSResponder, insert network* / IP / Mach DNS-SD denies, and fail closed on any unexpected form.
#[cfg(any(target_os = "macos", test))]
fn harden_macos_policy_profile(base_profile: &str) -> Result<String, SeedPolicyRunError> {
    let stripped = strip_sbpl_comments(base_profile)?;
    let forms = parse_sbpl_top_level_forms(&stripped)?;

    if forms.first().map(String::as_str) != Some(SBPL_VERSION_1)
        || forms
            .iter()
            .filter(|f| f.as_str() == SBPL_VERSION_1)
            .count()
            != 1
    {
        return Err(SeedPolicyRunError::ExecutionFailed(
            "base policy Seatbelt profile lacks a single leading active (version 1) form".into(),
        ));
    }
    if forms.get(1).map(String::as_str) != Some(SBPL_ALLOW_DEFAULT)
        || forms
            .iter()
            .filter(|f| f.as_str() == SBPL_ALLOW_DEFAULT)
            .count()
            != 1
    {
        return Err(SeedPolicyRunError::ExecutionFailed(
            "base policy Seatbelt profile lacks a single active (allow default) form".into(),
        ));
    }
    if forms
        .iter()
        .filter(|f| f.as_str() == SBPL_DENY_FILE_ALL)
        .count()
        != 1
    {
        return Err(SeedPolicyRunError::ExecutionFailed(
            "base policy Seatbelt profile lacks exact active (deny file*) form".into(),
        ));
    }

    let unix_indices: Vec<usize> = forms
        .iter()
        .enumerate()
        .filter_map(|(idx, form)| (form == SBPL_DENY_UNIX_OUTBOUND).then_some(idx))
        .collect();
    let mdns_indices: Vec<usize> = forms
        .iter()
        .enumerate()
        .filter_map(|(idx, form)| (form == SBPL_ALLOW_MDNS_RESPONDER).then_some(idx))
        .collect();
    let ([unix_idx], [mdns_idx]) = (unix_indices.as_slice(), mdns_indices.as_slice()) else {
        return Err(SeedPolicyRunError::ExecutionFailed(
            "base policy Seatbelt profile lacks exact single active unix-socket/mDNSResponder forms"
                .into(),
        ));
    };
    if *mdns_idx != *unix_idx + 1 {
        return Err(SeedPolicyRunError::ExecutionFailed(
            "base policy Seatbelt profile unix-socket/mDNSResponder forms are not contiguous"
                .into(),
        ));
    }

    if forms.iter().enumerate().any(|(idx, form)| {
        idx != *mdns_idx
            && (is_allow_network_form(form)
                || is_allow_mach_lookup_form(form)
                || form.contains("mDNSResponder")
                || form.contains("com.apple.dnssd.service"))
    }) {
        return Err(SeedPolicyRunError::ExecutionFailed(
            "base policy Seatbelt profile contains unexpected active network or DNS-SD allowance"
                .into(),
        ));
    }

    let mut hardened_forms = Vec::with_capacity(forms.len() + 4);
    for (idx, form) in forms.into_iter().enumerate() {
        if idx == *mdns_idx {
            hardened_forms.push(SBPL_DENY_NETWORK_ALL.to_string());
            hardened_forms.push(SBPL_DENY_IP_OUTBOUND.to_string());
            hardened_forms.push(SBPL_DENY_IP_INBOUND.to_string());
            hardened_forms.push(SBPL_DENY_IP_BIND.to_string());
            hardened_forms.push(SBPL_DENY_MACH_DNSSD.to_string());
        } else {
            hardened_forms.push(form);
        }
    }
    let mut hardened = hardened_forms.join("\n");
    hardened.push('\n');
    verify_macos_policy_profile(&hardened)?;
    Ok(hardened)
}

// #1656: Extract the rendered Seatbelt SBPL string from a fence Command, failing closed on any wrapper layout drift.
#[cfg(target_os = "macos")]
fn extract_seatbelt_profile<'a>(
    base_cmd: &'a Command,
    staged_exe: &Path,
) -> Result<&'a str, SeedPolicyRunError> {
    if base_cmd.get_program() != std::ffi::OsStr::new(SANDBOX_EXEC_PATH) {
        return Err(SeedPolicyRunError::ExecutionFailed(
            "policy Seatbelt command did not wrap via /usr/bin/sandbox-exec".into(),
        ));
    }
    let args: Vec<&std::ffi::OsStr> = base_cmd.get_args().collect();
    let [flag, profile, sep, exe] = args.as_slice() else {
        return Err(SeedPolicyRunError::ExecutionFailed(
            "policy Seatbelt command wrapper had unexpected argument layout".into(),
        ));
    };
    if *flag != std::ffi::OsStr::new("-p")
        || *sep != std::ffi::OsStr::new("--")
        || *exe != staged_exe.as_os_str()
    {
        return Err(SeedPolicyRunError::ExecutionFailed(
            "policy Seatbelt command wrapper did not match `-p <profile> -- <exe>`".into(),
        ));
    }
    profile.to_str().ok_or_else(|| {
        SeedPolicyRunError::ExecutionFailed(
            "policy Seatbelt profile argument is not valid UTF-8".into(),
        )
    })
}

// #1656: Rebuild the macOS sandbox-exec Command with the IP/DNS-hardened Seatbelt profile, nesting guard, and fd cloexec pre_exec hook.
#[cfg(target_os = "macos")]
fn build_macos_confined_command(
    base_cmd: &Command,
    staged_exe: &Path,
) -> Result<Command, SeedPolicyRunError> {
    use std::os::unix::process::CommandExt;

    let base_profile = extract_seatbelt_profile(base_cmd, staged_exe)?;
    let hardened_profile = harden_macos_policy_profile(base_profile)?;
    let mut cmd = Command::new(SANDBOX_EXEC_PATH);
    cmd.arg("-p")
        .arg(&hardened_profile)
        .arg("--")
        .arg(staged_exe);
    let nested = rsid_leaf::worker_fs_isolation::seatbelt::already_confined();
    // SAFETY: checks a captured boolean and runs async-signal-safe fcntl(F_SETFD, FD_CLOEXEC) before execve.
    unsafe {
        cmd.pre_exec(move || {
            if nested {
                return Err(std::io::Error::from_raw_os_error(nix::libc::EPERM));
            }
            mark_extra_fds_cloexec()
        });
    }
    Ok(cmd)
}

#[cfg(unix)]
fn build_confined_command(
    staged: &StagedPolicyImage,
    cwd_dir: &Path,
) -> Result<Command, SeedPolicyRunError> {
    use rsid_leaf::worker_fs_isolation::landlock::LandlockFence;

    let fs_policy = build_policy_fs_policy(&staged.run_dir, cwd_dir);
    let fence = LandlockFence::from_policy(&fs_policy).map_err(|err| {
        SeedPolicyRunError::ExecutionFailed(format!("policy OS containment refused: {err}"))
    })?;

    #[cfg(target_os = "linux")]
    {
        // #9603: Fail closed before spawn if neither the seccomp socket filter nor
        // #9603: Landlock ABI >= 9 is available to enforce zero-socket confinement.
        check_socket_confinement_supported(
            rsid_leaf::worker_fs_isolation::landlock::kernel_abi(),
            HAS_SECCOMP_SOCKET_FILTER,
        )?;
        let mut cmd = Command::new(&staged.exe_path);
        // #9603: `confine_std_then` sets `PR_SET_NO_NEW_PRIVS = 1` and applies Landlock
        // #9603: using the ruleset fd first, then marks every fd >= 3 close-on-exec and
        // #9603: installs the seccomp-BPF socket-deny filter before `execve`.
        fence.confine_std_then(&mut cmd, || {
            mark_extra_fds_cloexec()?;
            install_socket_deny_seccomp_filter()
        });
        Ok(cmd)
    }

    #[cfg(target_os = "macos")]
    {
        // #1656: Harden the LandlockFence::from_policy Seatbelt profile to deny IP sockets and mDNSResponder while preserving every existing protection.
        let base_cmd = fence.command(&staged.exe_path);
        build_macos_confined_command(&base_cmd, &staged.exe_path)
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = fence;
        Err(SeedPolicyRunError::ExecutionFailed(
            "policy OS containment requires Linux Landlock or macOS Seatbelt".into(),
        ))
    }
}

#[cfg(unix)]
fn set_nonblocking(fd: std::os::unix::io::RawFd) -> Result<(), SeedPolicyRunError> {
    // SAFETY: `fcntl(F_GETFL)` / `fcntl(F_SETFL)` operate on a valid owned pipe fd.
    let flags = unsafe { nix::libc::fcntl(fd, nix::libc::F_GETFL) };
    if flags < 0 {
        return Err(SeedPolicyRunError::ExecutionFailed(format!(
            "failed to read pipe flags: {}",
            std::io::Error::last_os_error()
        )));
    }
    // SAFETY: Adding `O_NONBLOCK` to the parent pipe end only affects parent reads/writes.
    if unsafe { nix::libc::fcntl(fd, nix::libc::F_SETFL, flags | nix::libc::O_NONBLOCK) } < 0 {
        return Err(SeedPolicyRunError::ExecutionFailed(format!(
            "failed to set O_NONBLOCK on policy pipe: {}",
            std::io::Error::last_os_error()
        )));
    }
    Ok(())
}

#[cfg(unix)]
fn kill_process_group(pgid: i32) {
    if pgid > 0 {
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(pgid),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
}

#[cfg(unix)]
fn pump_nonblocking_stdin(pipe_slot: &mut Option<ChildStdin>, data: &[u8], written: &mut usize) {
    while let Some(pipe) = pipe_slot.as_mut() {
        if *written >= data.len() {
            *pipe_slot = None;
            break;
        }
        match pipe.write(&data[*written..]) {
            Ok(0) => {
                *pipe_slot = None;
                break;
            }
            Ok(n) => {
                *written = written.saturating_add(n);
                if *written >= data.len() {
                    *pipe_slot = None;
                    break;
                }
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => break,
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(_) => {
                *pipe_slot = None;
                break;
            }
        }
    }
}

#[cfg(unix)]
fn drain_nonblocking_pipe<R: Read>(
    pipe_slot: &mut Option<R>,
    buf: &mut Vec<u8>,
    overflow: &mut bool,
) {
    let mut chunk = [0_u8; 8 * 1024];
    while let Some(pipe) = pipe_slot.as_mut() {
        match pipe.read(&mut chunk) {
            Ok(0) => {
                *pipe_slot = None;
                break;
            }
            Ok(n) => {
                if buf.len().saturating_add(n) > POLICY_MAX_STDIO_BYTES {
                    *overflow = true;
                    *pipe_slot = None;
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => break,
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(_) => {
                *pipe_slot = None;
                break;
            }
        }
    }
}

#[cfg(unix)]
struct PolicyCwdGuard {
    dir: Option<tempfile::TempDir>,
}

#[cfg(unix)]
impl PolicyCwdGuard {
    fn create_in(runtime_dir: &Path) -> Result<Self, SeedPolicyRunError> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::Builder::new()
            .prefix(".cwd-")
            .tempdir_in(runtime_dir)
            .map_err(|err| {
                SeedPolicyRunError::ExecutionFailed(format!(
                    "failed to create isolated policy cwd: {err}"
                ))
            })?;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).map_err(
            |err| {
                SeedPolicyRunError::ExecutionFailed(format!(
                    "failed to chmod 0700 isolated policy cwd: {err}"
                ))
            },
        )?;
        Ok(Self { dir: Some(dir) })
    }

    fn path(&self) -> &Path {
        self.dir
            .as_ref()
            .map_or_else(|| Path::new(""), tempfile::TempDir::path)
    }
}

#[cfg(unix)]
impl Drop for PolicyCwdGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        if let Some(dir) = self.dir.take() {
            // #9603: Restore 0700 before drop in case the child narrowed its cwd permissions.
            let _ = std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700));
            drop(dir);
        }
    }
}

#[cfg(unix)]
fn execute_prepared(
    prepared: PreparedTurnPolicy,
    snapshot: &SeedPolicySnapshotV1,
) -> Result<ValidatedSeedPolicyPlan, SeedPolicyRunError> {
    use std::os::unix::io::AsRawFd;
    use std::os::unix::process::CommandExt;

    if snapshot.schema_version != SEED_POLICY_SCHEMA_VERSION {
        return Err(
            SeedPolicyError::UnsupportedSnapshotSchemaVersion(snapshot.schema_version).into(),
        );
    }
    if snapshot.query_preview.len() > SEED_POLICY_QUERY_PREVIEW_MAX_BYTES {
        return Err(SeedPolicyError::SnapshotPreviewTooLarge {
            max_bytes: SEED_POLICY_QUERY_PREVIEW_MAX_BYTES,
            actual_bytes: snapshot.query_preview.len(),
        }
        .into());
    }

    let mut snapshot_bytes = serde_json::to_vec(snapshot).map_err(|err| {
        SeedPolicyRunError::ExecutionFailed(format!("failed to serialize policy snapshot: {err}"))
    })?;
    snapshot_bytes.push(b'\n');
    if snapshot_bytes.len() > POLICY_MAX_STDIO_BYTES {
        return Err(SeedPolicyRunError::OutputTooLarge(format!(
            "serialized policy snapshot ({} bytes) exceeds {POLICY_MAX_STDIO_BYTES}-byte stdin cap",
            snapshot_bytes.len()
        )));
    }

    // #9603: Fresh empty 0700 working directory inside `<seed_home>/grown/.policy-runtime/`.
    let cwd_guard = PolicyCwdGuard::create_in(&prepared.staged.runtime_dir)?;
    let mut cmd = build_confined_command(&prepared.staged, cwd_guard.path())?;
    cmd.env_clear()
        .env("LANG", "C.UTF-8")
        .env("TZ", "UTC")
        .current_dir(cwd_guard.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);

    let mut child = cmd.spawn().map_err(|err| {
        SeedPolicyRunError::ExecutionFailed(format!("failed to spawn seed-policy: {err}"))
    })?;
    let timeout = prepared.timeout;
    let pgid = i32::try_from(child.id()).unwrap_or(0);

    let mut stdin_pipe = child.stdin.take();
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let nonblock_ok = (|| -> Result<(), SeedPolicyRunError> {
        if let Some(pipe) = stdin_pipe.as_ref() {
            set_nonblocking(pipe.as_raw_fd())?;
        }
        if let Some(pipe) = stdout_pipe.as_ref() {
            set_nonblocking(pipe.as_raw_fd())?;
        }
        if let Some(pipe) = stderr_pipe.as_ref() {
            set_nonblocking(pipe.as_raw_fd())?;
        }
        Ok(())
    })();
    if let Err(err) = nonblock_ok {
        kill_process_group(pgid);
        let _ = child.kill();
        let _ = child.wait();
        return Err(err);
    }

    let mut stdin_written: usize = 0;
    let mut stdout_buf: Vec<u8> = Vec::new();
    let mut stderr_buf: Vec<u8> = Vec::new();
    let mut stdout_overflow = false;
    let mut stderr_overflow = false;
    let mut exit_status: Option<ExitStatus> = None;
    let mut timed_out = false;
    let mut wait_error: Option<std::io::Error> = None;
    let deadline = Instant::now() + timeout;

    // #9603: Single-threaded non-blocking poll() loop strictly bounded by `deadline` and
    // #9603: `POLICY_MAX_STDIO_BYTES` (zero background threads, zero blocking `join()`).
    loop {
        if stdout_overflow || stderr_overflow {
            break;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_status = Some(status);
                // #9603: Drain any buffered output without blocking for EOF (e.g. if a
                // #9603: `setsid()` grandchild still holds stdout/stderr open).
                drain_nonblocking_pipe(&mut stdout_pipe, &mut stdout_buf, &mut stdout_overflow);
                drain_nonblocking_pipe(&mut stderr_pipe, &mut stderr_buf, &mut stderr_overflow);
                break;
            }
            Ok(None) => {}
            Err(err) => {
                wait_error = Some(err);
                break;
            }
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            timed_out = true;
            break;
        }

        let mut pfds: Vec<nix::libc::pollfd> = Vec::with_capacity(3);
        let stdin_idx = stdin_pipe.as_ref().map(|pipe| {
            let idx = pfds.len();
            pfds.push(nix::libc::pollfd {
                fd: pipe.as_raw_fd(),
                events: nix::libc::POLLOUT,
                revents: 0,
            });
            idx
        });
        let stdout_idx = stdout_pipe.as_ref().map(|pipe| {
            let idx = pfds.len();
            pfds.push(nix::libc::pollfd {
                fd: pipe.as_raw_fd(),
                events: nix::libc::POLLIN,
                revents: 0,
            });
            idx
        });
        let stderr_idx = stderr_pipe.as_ref().map(|pipe| {
            let idx = pfds.len();
            pfds.push(nix::libc::pollfd {
                fd: pipe.as_raw_fd(),
                events: nix::libc::POLLIN,
                revents: 0,
            });
            idx
        });

        if pfds.is_empty() {
            std::thread::sleep(remaining.min(Duration::from_millis(5)));
            continue;
        }

        let wait_ms = i32::try_from(remaining.as_millis().min(10))
            .unwrap_or(10)
            .max(1);
        // SAFETY: `pfds` is a valid contiguous array of `pollfd` for the duration of `poll`.
        let ready = unsafe {
            nix::libc::poll(
                pfds.as_mut_ptr(),
                nix::libc::nfds_t::try_from(pfds.len()).unwrap_or(0),
                wait_ms,
            )
        };
        if ready < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            wait_error = Some(err);
            break;
        }
        if ready == 0 {
            continue;
        }

        if let Some(idx) = stdin_idx
            && pfds[idx].revents != 0
        {
            pump_nonblocking_stdin(&mut stdin_pipe, &snapshot_bytes, &mut stdin_written);
        }
        if let Some(idx) = stdout_idx
            && pfds[idx].revents != 0
        {
            drain_nonblocking_pipe(&mut stdout_pipe, &mut stdout_buf, &mut stdout_overflow);
        }
        if let Some(idx) = stderr_idx
            && pfds[idx].revents != 0
        {
            drain_nonblocking_pipe(&mut stderr_pipe, &mut stderr_buf, &mut stderr_overflow);
        }
    }

    // #9603: Always terminate the entire policy process group, reap the direct child if
    // #9603: still alive, and drop all parent pipe descriptors immediately.
    kill_process_group(pgid);
    if exit_status.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    drop(stdin_pipe);
    drop(stdout_pipe);
    drop(stderr_pipe);
    drop(cwd_guard);
    drop(prepared);

    if stdout_overflow || stdout_buf.len() > POLICY_MAX_STDIO_BYTES {
        return Err(SeedPolicyRunError::OutputTooLarge(format!(
            "seed-policy stdout exceeded {POLICY_MAX_STDIO_BYTES}-byte limit"
        )));
    }
    if stderr_overflow || stderr_buf.len() > POLICY_MAX_STDIO_BYTES {
        return Err(SeedPolicyRunError::OutputTooLarge(format!(
            "seed-policy stderr exceeded {POLICY_MAX_STDIO_BYTES}-byte limit"
        )));
    }
    if timed_out {
        return Err(SeedPolicyRunError::TimedOut(format!(
            "seed-policy timed out after {} ms",
            timeout.as_millis()
        )));
    }
    if let Some(err) = wait_error {
        return Err(SeedPolicyRunError::ExecutionFailed(format!(
            "failed waiting for seed-policy: {err}"
        )));
    }
    let Some(status) = exit_status else {
        return Err(SeedPolicyRunError::ExecutionFailed(
            "seed-policy terminated without exit status".into(),
        ));
    };
    // #9679: the detail reaches the log and the session, so it carries no byte
    // the policy wrote: only a status, a length or a parse position.
    if !status.success() {
        return Err(SeedPolicyRunError::ExecutionFailed(format!(
            "seed-policy exited unsuccessfully ({status}), {} bytes on stderr",
            stderr_buf.len()
        )));
    }

    let stdout_text = String::from_utf8(stdout_buf).map_err(|_| {
        SeedPolicyRunError::PlanDecodeFailed("seed-policy stdout is not valid UTF-8".into())
    })?;
    if stdout_text.trim().is_empty() {
        return Err(SeedPolicyRunError::PlanDecodeFailed(
            "seed-policy printed nothing".into(),
        ));
    }
    let plan: SeedPolicyPlanV1 = serde_json::from_str(stdout_text.trim()).map_err(|err| {
        SeedPolicyRunError::PlanDecodeFailed(format!(
            "invalid SeedPolicyPlanV1 JSON: {:?} error at line {} column {}",
            err.classify(),
            err.line(),
            err.column()
        ))
    })?;
    Ok(validate_policy_plan(snapshot, plan)?)
}

#[cfg(not(unix))]
fn execute_prepared(
    _prepared: PreparedTurnPolicy,
    _snapshot: &SeedPolicySnapshotV1,
) -> Result<ValidatedSeedPolicyPlan, SeedPolicyRunError> {
    Err(integrity_err(
        "constrained turn-policy subprocess requires Unix",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::seed_policy::ERR_POLICY_PINNED_OVERRIDE_REFUSED;
    use rsi_common::types::SessionProvider;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    #[cfg(unix)]
    use std::path::PathBuf;
    use uuid::Uuid;

    // #1656: Print a visible stderr marker when skipping a live Seatbelt test inside an already-confined process.
    #[cfg(target_os = "macos")]
    fn skip_nested_seatbelt(test_name: &str) -> bool {
        if rsid_leaf::worker_fs_isolation::seatbelt::already_confined() {
            let _ = writeln!(
                std::io::stderr(),
                "seatbelt-skip: {test_name} already confined"
            );
            return true;
        }
        false
    }

    #[cfg(not(target_os = "macos"))]
    const fn skip_nested_seatbelt(_test_name: &str) -> bool {
        false
    }

    fn sample_snapshot(model_pinned: bool, effort_pinned: bool) -> SeedPolicySnapshotV1 {
        SeedPolicySnapshotV1::new(
            Uuid::new_v4(),
            Some(Uuid::new_v4()),
            1,
            false,
            SessionProvider::Claude,
            model_pinned.then(|| "claude-opus-5-5".to_string()),
            effort_pinned.then(|| "high".to_string()),
            model_pinned,
            effort_pinned,
            None,
            "Investigate SQLite WAL locking",
        )
    }

    #[cfg(unix)]
    fn install_policy(
        home: &Path,
        script: &str,
        enabled: bool,
        timeout_ms: Option<u64>,
    ) -> (PathBuf, PathBuf) {
        let grown = home.join(POLICY_GROWN_DIR_NAME);
        let policy = grown.join(POLICY_DIR_NAME);
        let bin = policy.join(POLICY_BIN_DIR_NAME);
        fs::create_dir_all(&bin).unwrap();
        fs::set_permissions(&grown, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&policy, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();

        let exe = bin.join(POLICY_EXECUTABLE_NAME);
        fs::write(&exe, script.as_bytes()).unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();

        let manifest = SeedPolicyManifestV1 {
            schema_version: SEED_POLICY_SCHEMA_VERSION,
            enabled,
            executable_sha256: sha256_hex_digest(script.as_bytes()),
            timeout_ms,
        };
        let manifest_path = policy.join(POLICY_MANIFEST_FILENAME);
        fs::write(
            &manifest_path,
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        fs::set_permissions(&manifest_path, fs::Permissions::from_mode(0o600)).unwrap();
        (manifest_path, exe)
    }

    #[cfg(unix)]
    #[test]
    fn absent_or_disabled_policy_returns_none_with_zero_spawn() {
        let dir = tempfile::tempdir().unwrap();
        let snap = sample_snapshot(false, false);

        // #9603: Missing grown/policy returns Ok(None).
        assert_eq!(evaluate_turn_policy(dir.path(), &snap).unwrap(), None);

        // #9603: Present policy/ with missing manifest.json returns Ok(None).
        let policy_dir = dir.path().join("grown").join("policy");
        fs::create_dir_all(&policy_dir).unwrap();
        fs::set_permissions(&policy_dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(evaluate_turn_policy(dir.path(), &snap).unwrap(), None);

        // #9603: Present manifest.json with enabled: false performs zero staging and zero spawn.
        let script = "#!/bin/sh\nexit 99\n";
        install_policy(dir.path(), script, false, Some(500));
        assert_eq!(evaluate_turn_policy(dir.path(), &snap).unwrap(), None);
        assert!(
            !dir.path()
                .join(POLICY_GROWN_DIR_NAME)
                .join(POLICY_RUNTIME_DIR_NAME)
                .exists(),
            "disabled policy must not create .policy-runtime"
        );
    }

    #[cfg(unix)]
    #[test]
    fn valid_policy_runs_confined_with_clean_env_closed_fds_and_cleaned_runtime() {
        if skip_nested_seatbelt(
            "valid_policy_runs_confined_with_clean_env_closed_fds_and_cleaned_runtime",
        ) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let snap = sample_snapshot(false, false);
        let secret_file = dir.path().join("seed.db");
        fs::write(&secret_file, "SECRET_DB_PAYLOAD").unwrap();
        fs::set_permissions(&secret_file, fs::Permissions::from_mode(0o600)).unwrap();
        let outside_write = dir.path().join("escaped.txt");

        // #9603: Open a deliberately inheritable (non-CLOEXEC) descriptor >= 3 in parent
        // #9603: to prove pre_exec closes all inherited descriptors before execve.
        let leak_file = fs::File::open(&secret_file).unwrap();
        let leak_raw_fd = {
            use std::os::unix::io::AsRawFd;
            // SAFETY: dup creates a valid descriptor without O_CLOEXEC to test child isolation.
            let duped = unsafe { nix::libc::dup(leak_file.as_raw_fd()) };
            assert!(duped >= 3);
            duped
        };

        let script = format!(
            r#"#!/bin/sh
set -eu
cat >/dev/null
cwd="$(pwd -P)"
entries="$(ls -A "$cwd" | wc -l | tr -d ' ')"
if cat '{secret}' >/dev/null 2>&1; then echo "ERROR: secret readable" >&2; exit 11; fi
if touch '{outside}' 2>/dev/null; then echo "ERROR: outside writable" >&2; exit 12; fi
if [ -e "/proc/$$/fd/{leak_fd}" ]; then echo "ERROR: leaked fd {leak_fd} open" >&2; exit 13; fi
raw_env=""
if [ -r "/proc/$$/environ" ]; then
  raw_env="$(tr '\0' ',' < "/proc/$$/environ")"
fi
printf '{{"schema_version":1,"recall_query":"WAL","recall_limit":3,"include_personal_recall":false,"tail_guidance":"CWD=%s ENTRIES=%s HOME=%s SEED_HOME=%s SOCK=%s LANG=%s TZ=%s RAW_ENV=%s","reason":"wal-rule"}}\n' \
  "$cwd" "$entries" "${{HOME-UNSET}}" "${{SEED_HOME-UNSET}}" "${{SEED_DAEMON_SOCKET_PATH-UNSET}}" "${{LANG-UNSET}}" "${{TZ-UNSET}}" "$raw_env"
"#,
            secret = secret_file.display(),
            outside = outside_write.display(),
            leak_fd = leak_raw_fd,
        );
        install_policy(dir.path(), &script, true, Some(2000));

        let plan_res = evaluate_turn_policy(dir.path(), &snap);
        // SAFETY: close the parent's test duplicate descriptor cleanly regardless of test outcome.
        unsafe {
            let _ = nix::libc::close(leak_raw_fd);
        }
        drop(leak_file);

        let plan = plan_res.unwrap().expect("plan returned");
        assert!(!outside_write.exists());
        assert_eq!(plan.recall_query(), Some("WAL"));
        assert_eq!(plan.recall_limit(), Some(3));
        assert_eq!(plan.include_personal_recall(), Some(false));
        assert_eq!(plan.reason(), Some("wal-rule"));

        let guidance = plan.tail_guidance().expect("tail_guidance");
        assert!(guidance.contains("ENTRIES=0 "), "{guidance}");
        assert!(guidance.contains("HOME=UNSET "), "{guidance}");
        assert!(guidance.contains("SEED_HOME=UNSET "), "{guidance}");
        assert!(guidance.contains("SOCK=UNSET "), "{guidance}");
        assert!(guidance.contains("LANG=C.UTF-8 "), "{guidance}");
        assert!(guidance.contains("TZ=UTC "), "{guidance}");

        let cwd = guidance
            .split_whitespace()
            .find_map(|tok| tok.strip_prefix("CWD="))
            .expect("CWD token");
        assert!(
            !Path::new(cwd).exists(),
            "temporary policy cwd {cwd} must be cleaned up on drop"
        );
        let runtime_dir = dir
            .path()
            .join(POLICY_GROWN_DIR_NAME)
            .join(POLICY_RUNTIME_DIR_NAME);
        let leftover: Vec<_> = fs::read_dir(&runtime_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(
            leftover.is_empty(),
            "staged .run-* and .cwd-* dirs must be removed on drop: {leftover:?}"
        );

        #[cfg(target_os = "linux")]
        {
            let raw_env = guidance
                .split_whitespace()
                .find_map(|tok| tok.strip_prefix("RAW_ENV="))
                .expect("RAW_ENV token");
            let mut pairs: Vec<&str> = raw_env.split(',').filter(|s| !s.is_empty()).collect();
            pairs.sort();
            assert_eq!(pairs, vec!["LANG=C.UTF-8", "TZ=UTC"]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn integrity_failures_fail_closed_with_policy_integrity_refused() {
        let snap = sample_snapshot(false, false);
        let ok_script = "#!/bin/sh\nprintf '{\"schema_version\":1}\\n'\n";

        // #9603: 1. Tampered digest.
        {
            let dir = tempfile::tempdir().unwrap();
            let (_manifest, exe) = install_policy(dir.path(), ok_script, true, Some(1000));
            fs::write(
                &exe,
                "#!/bin/sh\nprintf '{\"schema_version\":1,\"reason\":\"tampered\"}\\n'\n",
            )
            .unwrap();
            let err = evaluate_turn_policy(dir.path(), &snap).unwrap_err();
            assert_eq!(err.code(), ERR_POLICY_INTEGRITY_REFUSED, "{err}");
        }

        // #9603: 2. Symlinked bin/seed-policy.
        {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("outside-policy");
            fs::write(&target, ok_script).unwrap();
            fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();
            let (_manifest, exe) = install_policy(dir.path(), ok_script, true, Some(1000));
            fs::remove_file(&exe).unwrap();
            std::os::unix::fs::symlink(&target, &exe).unwrap();
            let err = evaluate_turn_policy(dir.path(), &snap).unwrap_err();
            assert_eq!(err.code(), ERR_POLICY_INTEGRITY_REFUSED, "{err}");
        }

        // #9603: 3. Symlinked manifest.json.
        {
            let dir = tempfile::tempdir().unwrap();
            let (manifest, _exe) = install_policy(dir.path(), ok_script, true, Some(1000));
            let moved = dir.path().join("real-manifest.json");
            fs::rename(&manifest, &moved).unwrap();
            std::os::unix::fs::symlink(&moved, &manifest).unwrap();
            let err = evaluate_turn_policy(dir.path(), &snap).unwrap_err();
            assert_eq!(err.code(), ERR_POLICY_INTEGRITY_REFUSED, "{err}");
        }

        // #9603: 4. Symlinked grown/policy directory.
        {
            let dir = tempfile::tempdir().unwrap();
            let (_manifest, _exe) = install_policy(dir.path(), ok_script, true, Some(1000));
            let policy = dir.path().join("grown").join("policy");
            let moved = dir.path().join("real-policy-dir");
            fs::rename(&policy, &moved).unwrap();
            std::os::unix::fs::symlink(&moved, &policy).unwrap();
            let err = evaluate_turn_policy(dir.path(), &snap).unwrap_err();
            assert_eq!(err.code(), ERR_POLICY_INTEGRITY_REFUSED, "{err}");
        }

        // #9603: 5. Strict 0600 manifest, 0700 policy/bin dirs, and non-writable executable.
        {
            let dir = tempfile::tempdir().unwrap();
            let (manifest, exe) = install_policy(dir.path(), ok_script, true, Some(1000));
            for bad_manifest_mode in [0o644, 0o640, 0o660] {
                fs::set_permissions(&manifest, fs::Permissions::from_mode(bad_manifest_mode))
                    .unwrap();
                assert_eq!(
                    evaluate_turn_policy(dir.path(), &snap).unwrap_err().code(),
                    ERR_POLICY_INTEGRITY_REFUSED
                );
            }
            fs::set_permissions(&manifest, fs::Permissions::from_mode(0o600)).unwrap();

            for bad_exe_mode in [0o720, 0o775, 0o600] {
                fs::set_permissions(&exe, fs::Permissions::from_mode(bad_exe_mode)).unwrap();
                assert_eq!(
                    evaluate_turn_policy(dir.path(), &snap).unwrap_err().code(),
                    ERR_POLICY_INTEGRITY_REFUSED
                );
            }
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();

            for bad_dir_mode in [0o750, 0o755, 0o770] {
                fs::set_permissions(
                    dir.path().join("grown").join("policy"),
                    fs::Permissions::from_mode(bad_dir_mode),
                )
                .unwrap();
                assert_eq!(
                    evaluate_turn_policy(dir.path(), &snap).unwrap_err().code(),
                    ERR_POLICY_INTEGRITY_REFUSED
                );
            }
            fs::set_permissions(
                dir.path().join("grown").join("policy"),
                fs::Permissions::from_mode(0o700),
            )
            .unwrap();
            fs::set_permissions(
                dir.path().join("grown").join("policy").join("bin"),
                fs::Permissions::from_mode(0o755),
            )
            .unwrap();
            assert_eq!(
                evaluate_turn_policy(dir.path(), &snap).unwrap_err().code(),
                ERR_POLICY_INTEGRITY_REFUSED
            );
        }

        // #9603: 6. Non-UTF-8 manifest.json and malformed/unknown-field manifest.
        {
            let dir = tempfile::tempdir().unwrap();
            let (manifest, _exe) = install_policy(dir.path(), ok_script, true, Some(1000));
            fs::write(&manifest, [0xff_u8, 0xfe, 0x00]).unwrap();
            assert_eq!(
                evaluate_turn_policy(dir.path(), &snap).unwrap_err().code(),
                ERR_POLICY_INTEGRITY_REFUSED
            );
            fs::write(
                &manifest,
                r#"{"schema_version":1,"enabled":true,"executable_sha256":"sha256:0000000000000000000000000000000000000000000000000000000000000000","extra":1}"#,
            )
            .unwrap();
            assert_eq!(
                evaluate_turn_policy(dir.path(), &snap).unwrap_err().code(),
                ERR_POLICY_INTEGRITY_REFUSED
            );
        }

        // #9603: 7. FIFO at manifest.json and bin/seed-policy (must refuse without hanging).
        #[cfg(target_os = "linux")]
        {
            let dir = tempfile::tempdir().unwrap();
            let (manifest, exe) = install_policy(dir.path(), ok_script, true, Some(1000));
            fs::remove_file(&exe).unwrap();
            rustix::fs::mknodat(
                rustix::fs::CWD,
                &exe,
                rustix::fs::FileType::Fifo,
                rustix::fs::Mode::from_raw_mode(0o700),
                0,
            )
            .unwrap();
            assert_eq!(
                evaluate_turn_policy(dir.path(), &snap).unwrap_err().code(),
                ERR_POLICY_INTEGRITY_REFUSED
            );
            fs::remove_file(&manifest).unwrap();
            rustix::fs::mknodat(
                rustix::fs::CWD,
                &manifest,
                rustix::fs::FileType::Fifo,
                rustix::fs::Mode::from_raw_mode(0o600),
                0,
            )
            .unwrap();
            assert_eq!(
                evaluate_turn_policy(dir.path(), &snap).unwrap_err().code(),
                ERR_POLICY_INTEGRITY_REFUSED
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn timeout_setsid_grandchild_and_oversized_stdout_never_hang_and_fail_closed() {
        if skip_nested_seatbelt(
            "timeout_setsid_grandchild_and_oversized_stdout_never_hang_and_fail_closed",
        ) {
            return;
        }
        let snap = sample_snapshot(false, false);

        // #9603: Timeout with a `setsid`-detached background sleeper holding stdout/stderr open
        // #9603: must return `policy_timeout` promptly without blocking on pipe EOF.
        {
            let dir = tempfile::tempdir().unwrap();
            let script = "#!/bin/sh\nif command -v setsid >/dev/null 2>&1; then setsid sh -c 'sleep 30' </dev/null & else sh -c 'sleep 30' </dev/null & fi\nsleep 30\n";
            install_policy(dir.path(), script, true, Some(150));

            let started = Instant::now();
            let err = evaluate_turn_policy(dir.path(), &snap).unwrap_err();
            assert_eq!(err.code(), ERR_POLICY_TIMEOUT, "{err}");
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "timed out policy with setsid grandchild hung for {:?}",
                started.elapsed()
            );
        }

        // #9603: Fast-exiting child leaving a setsid grandchild holding stdout open returns
        // #9603: buffered plan immediately without blocking on EOF.
        {
            let dir = tempfile::tempdir().unwrap();
            let script = "#!/bin/sh\nif command -v setsid >/dev/null 2>&1; then setsid sh -c 'sleep 3' </dev/null & else sh -c 'sleep 3' </dev/null & fi\nprintf '{\"schema_version\":1,\"tail_guidance\":\"fast-exit-ok\"}\\n'\n";
            install_policy(dir.path(), script, true, Some(2000));

            let started = Instant::now();
            let plan = evaluate_turn_policy(dir.path(), &snap)
                .unwrap()
                .expect("plan returned");
            assert_eq!(plan.tail_guidance(), Some("fast-exit-ok"));
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "fast-exit policy with setsid sleeper blocked for {:?}",
                started.elapsed()
            );
        }

        // #9603: > 64 KiB stdout must fail closed with policy_output_too_large.
        {
            let dir = tempfile::tempdir().unwrap();
            let script = "#!/bin/sh\ndd if=/dev/zero bs=1024 count=70 2>/dev/null | tr '\\0' 'a'\n";
            install_policy(dir.path(), script, true, Some(2000));
            let err = evaluate_turn_policy(dir.path(), &snap).unwrap_err();
            assert_eq!(err.code(), ERR_POLICY_OUTPUT_TOO_LARGE, "{err}");
        }

        // #9603: Pinned model override proposal must fail closed.
        {
            let dir = tempfile::tempdir().unwrap();
            let script = "#!/bin/sh\nprintf '{\"schema_version\":1,\"recommended_model\":\"claude-sonnet-5\"}\\n'\n";
            install_policy(dir.path(), script, true, Some(2000));
            let pinned_snap = sample_snapshot(true, false);
            let err = evaluate_turn_policy(dir.path(), &pinned_snap).unwrap_err();
            assert_eq!(err.code(), ERR_POLICY_PINNED_OVERRIDE_REFUSED, "{err}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn in_place_overwrite_and_unlink_after_prepare_execute_immutable_staged_copy() {
        if skip_nested_seatbelt(
            "in_place_overwrite_and_unlink_after_prepare_execute_immutable_staged_copy",
        ) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let snap = sample_snapshot(false, false);
        let verified = "#!/bin/sh\nprintf '{\"schema_version\":1,\"tail_guidance\":\"from-verified-v1\"}\\n'\n";
        let overwritten = "#!/bin/sh\nprintf '{\"schema_version\":1,\"tail_guidance\":\"from-overwritten-v2\"}\\n'\n";

        let (_manifest, exe) = install_policy(dir.path(), verified, true, Some(2000));
        let prepared = prepare_turn_policy(dir.path()).unwrap().expect("prepared");

        // #9603: Mutate the original `bin/seed-policy` inode IN PLACE (same inode!) after
        // #9603: prepare_turn_policy; execute MUST run the immutable staged 0500 copy.
        let mut f = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&exe)
            .unwrap();
        f.write_all(overwritten.as_bytes()).unwrap();
        drop(f);

        let plan = prepared.execute(&snap).unwrap();
        assert_eq!(plan.tail_guidance(), Some("from-verified-v1"));
    }

    #[test]
    fn socket_confinement_support_and_macos_nofile_bound_fail_closed() {
        // #9603: Without seccomp socket filter, Linux Landlock ABI < 9 (or None) fails closed.
        for unsupported in [None, Some(3), Some(5), Some(8)] {
            let err = check_socket_confinement_supported(unsupported, false).unwrap_err();
            assert!(
                matches!(err, SeedPolicyRunError::ExecutionFailed(_)),
                "expected ExecutionFailed for ABI {unsupported:?}, got {err:?}"
            );
            assert_eq!(err.code(), ERR_POLICY_EXECUTION_FAILED);
        }

        // #9603: With seccomp socket filter (or ABI >= 9 without it), confinement is supported.
        assert!(check_socket_confinement_supported(Some(5), true).is_ok());
        assert!(check_socket_confinement_supported(Some(9), false).is_ok());
        assert!(check_socket_confinement_supported(Some(10), false).is_ok());

        // #9603: macOS RLIMIT_NOFILE bound accepts <= 1_048_576 and fails closed above it.
        assert_eq!(validate_macos_nofile_limit(256).unwrap(), 256);
        assert_eq!(
            validate_macos_nofile_limit(MAX_MACOS_CLOEXEC_NOFILE).unwrap(),
            1_048_576
        );
        for too_large in [MAX_MACOS_CLOEXEC_NOFILE + 1, u64::MAX] {
            let err = validate_macos_nofile_limit(too_large).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(nix::libc::ERANGE));
        }
    }

    #[cfg(unix)]
    #[test]
    fn socket_creation_and_connect_denied_under_confinement() {
        use std::os::unix::net::UnixListener;

        if skip_nested_seatbelt("socket_creation_and_connect_denied_under_confinement") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let snap = sample_snapshot(false, false);

        // #9603: Bind a live listening Unix socket outside policy cwd (non-blocking so the
        // #9603: kernel listen backlog catches any slipped-through connect without threads).
        let unix_sock_path = dir.path().join("probe.sock");
        let unix_listener = UnixListener::bind(&unix_sock_path).unwrap();
        unix_listener.set_nonblocking(true).unwrap();

        #[cfg(any(
            target_os = "macos",
            all(
                target_os = "linux",
                target_pointer_width = "64",
                target_endian = "little",
                any(target_arch = "x86_64", target_arch = "aarch64")
            )
        ))]
        let (tcp_listener, tcp_port) = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let port = listener.local_addr().unwrap().port();
            (listener, port)
        };

        #[cfg(any(
            target_os = "macos",
            all(
                target_os = "linux",
                target_pointer_width = "64",
                target_endian = "little",
                any(target_arch = "x86_64", target_arch = "aarch64")
            )
        ))]
        let tcp_probe_block = format!(
            r#"
if /bin/bash -c 'exec 3<>/dev/tcp/127.0.0.1/{tcp_port}' 2>"$cwd/tcp.err"; then
  echo "ERROR: tcp socket connected" >&2; exit 43
fi
tcp_err="$(tr -cd 'A-Za-z0-9 :._=/()-' < "$cwd/tcp.err")"
"#,
        );
        #[cfg(not(any(
            target_os = "macos",
            all(
                target_os = "linux",
                target_pointer_width = "64",
                target_endian = "little",
                any(target_arch = "x86_64", target_arch = "aarch64")
            )
        )))]
        let tcp_probe_block = "tcp_err=\"no-seccomp-tcp-filter\"\n".to_string();

        let script = format!(
            r#"#!/bin/sh
set -eu
cat >/dev/null
cwd="$(pwd -P)"

if [ -x /usr/bin/curl ]; then
  if /usr/bin/curl -q --silent --show-error --max-time 2 --unix-socket '{unix_sock}' http://localhost/ >/dev/null 2>"$cwd/unix.err"; then
    echo "ERROR: unix socket connected via curl" >&2; exit 41
  fi
  unix_err="curl:$(tr -cd 'A-Za-z0-9 :._=/()-' < "$cwd/unix.err")"
elif [ -x /usr/bin/nc ]; then
  if /usr/bin/nc -U -w 2 '{unix_sock}' </dev/null >/dev/null 2>"$cwd/unix.err"; then
    echo "ERROR: unix socket connected via nc" >&2; exit 41
  fi
  unix_err="nc:$(tr -cd 'A-Za-z0-9 :._=/()-' < "$cwd/unix.err")"
elif [ -x /usr/bin/socat ]; then
  if /usr/bin/socat -T 2 -u /dev/null "UNIX-CONNECT:{unix_sock}" >/dev/null 2>"$cwd/unix.err"; then
    echo "ERROR: unix socket connected via socat" >&2; exit 41
  fi
  unix_err="socat:$(tr -cd 'A-Za-z0-9 :._=/()-' < "$cwd/unix.err")"
else
  echo "ERROR: no unix socket client installed" >&2; exit 42
fi
{tcp_probe_block}
printf '{{"schema_version":1,"tail_guidance":"UNIX_DENIED=[%s] TCP_DENIED=[%s]","reason":"socket-denied"}}\n' "$unix_err" "$tcp_err"
"#,
            unix_sock = unix_sock_path.display(),
            tcp_probe_block = tcp_probe_block,
        );

        install_policy(dir.path(), &script, true, Some(2000));
        let plan = evaluate_turn_policy(dir.path(), &snap)
            .unwrap()
            .expect("plan returned");
        let guidance = plan.tail_guidance().expect("tail_guidance");

        // #9603: Verify ZERO connections ever entered the live Unix socket listen backlog.
        match unix_listener.accept() {
            Err(err) if err.kind() == ErrorKind::WouldBlock => {}
            other => panic!(
                "confined seed-policy must never connect to Unix socket (accept={other:?}, guidance={guidance})"
            ),
        }

        // #1656: On Linux x86_64/aarch64 and macOS Seatbelt verify ZERO TCP connections succeeded and EPERM was returned.
        #[cfg(any(
            target_os = "macos",
            all(
                target_os = "linux",
                target_pointer_width = "64",
                target_endian = "little",
                any(target_arch = "x86_64", target_arch = "aarch64")
            )
        ))]
        {
            match tcp_listener.accept() {
                Err(err) if err.kind() == ErrorKind::WouldBlock => {}
                other => panic!(
                    "confined seed-policy must never connect over TCP (accept={other:?}, guidance={guidance})"
                ),
            }
            assert!(
                guidance.contains("Operation not permitted"),
                "confinement must deny TCP socket connect with EPERM: {guidance}"
            );
        }
    }

    // #1656: Verify structural macOS Seatbelt profile hardening strips comments, denies network* and Mach DNS-SD, and rejects commented or trailing active bypasses.
    #[test]
    fn macos_policy_profile_hardening_denies_ip_and_mdns_and_fails_closed() {
        let base = concat!(
            "(version 1)\n",
            "(allow default)\n",
            "(deny file*)\n",
            "(allow file-read-metadata)\n",
            "(allow file-read* file-map-executable (subpath \"/private/tmp/run;semi\"))\n",
            "(allow file-read* file-map-executable file-write* file-ioctl file-clone file-link (subpath \"/private/tmp/cwd\"))\n",
            "(deny network-outbound (remote unix-socket))\n",
            "(allow network-outbound (remote unix-socket (path-literal \"/private/var/run/mDNSResponder\")))\n",
            "(deny process-exec* (literal \"/bin/launchctl\"))\n",
            "(deny mach-lookup (global-name \"com.apple.coreservices.launchservicesd\"))\n",
        );

        let hardened = harden_macos_policy_profile(base).unwrap();
        let active = parse_sbpl_top_level_forms(&strip_sbpl_comments(&hardened).unwrap()).unwrap();
        for required in [
            SBPL_VERSION_1,
            SBPL_ALLOW_DEFAULT,
            SBPL_DENY_FILE_ALL,
            SBPL_DENY_UNIX_OUTBOUND,
            SBPL_DENY_NETWORK_ALL,
            SBPL_DENY_IP_OUTBOUND,
            SBPL_DENY_IP_INBOUND,
            SBPL_DENY_IP_BIND,
            SBPL_DENY_MACH_DNSSD,
        ] {
            assert_eq!(
                active.iter().filter(|f| f.as_str() == required).count(),
                1,
                "missing active {required} in:\n{hardened}"
            );
        }
        assert!(hardened.contains("/private/tmp/run;semi"));
        assert!(!hardened.contains("mDNSResponder"));
        assert!(!active.iter().any(|form| is_allow_network_form(form)));

        let hardened_stanza = format!(
            "{SBPL_DENY_UNIX_OUTBOUND}\n{SBPL_DENY_NETWORK_ALL}\n{SBPL_DENY_IP_OUTBOUND}\n{SBPL_DENY_IP_INBOUND}\n{SBPL_DENY_IP_BIND}\n{SBPL_DENY_MACH_DNSSD}\n"
        );
        let original_stanza = format!("{SBPL_DENY_UNIX_OUTBOUND}\n{SBPL_ALLOW_MDNS_RESPONDER}\n");
        let restored = hardened.replacen(&hardened_stanza, &original_stanza, 1);
        assert_eq!(restored, base);

        for malformed in [
            base.replace(&format!("{SBPL_DENY_FILE_ALL}\n"), ""),
            base.replace(&format!("{SBPL_ALLOW_DEFAULT}\n"), ""),
            base.replace(&format!("{SBPL_DENY_UNIX_OUTBOUND}\n"), ""),
            base.replace(&format!("{SBPL_ALLOW_MDNS_RESPONDER}\n"), ""),
            base.replace(SBPL_DENY_UNIX_OUTBOUND, &format!("; {SBPL_DENY_UNIX_OUTBOUND}")),
            base.replace(SBPL_DENY_FILE_ALL, &format!("; {SBPL_DENY_FILE_ALL}")),
            base.replace(
                SBPL_DENY_UNIX_OUTBOUND,
                "(allow file-read* (literal \"/tmp/(deny network-outbound (remote unix-socket))\"))",
            ),
            format!(
                "{base}(allow network-outbound (remote unix-socket (path-literal \"/tmp/s\")))\n"
            ),
            format!("{base}(allow network-outbound (remote ip))\n"),
            format!("{base}(allow file-read* network-outbound (remote ip))\n"),
            format!("{base}(allow network*)\n"),
            format!("{base}(allow mach-lookup (global-name \"com.apple.dnssd.service\"))\n"),
            format!("{base}(version 1)\n"),
            format!("{base}(allow default)\n"),
            format!("{base}(deny network-outbound (remote unix-socket))\n"),
            format!("{base}(allow file-read* (literal \"unterminated))\n"),
            format!("{base}(deny file*))\n"),
            format!("{base}\0"),
        ] {
            let err = harden_macos_policy_profile(&malformed).unwrap_err();
            assert_eq!(err.code(), ERR_POLICY_EXECUTION_FAILED, "{malformed}");
        }

        for required in [
            SBPL_VERSION_1,
            SBPL_ALLOW_DEFAULT,
            SBPL_DENY_FILE_ALL,
            SBPL_DENY_UNIX_OUTBOUND,
            SBPL_DENY_NETWORK_ALL,
            SBPL_DENY_IP_OUTBOUND,
            SBPL_DENY_IP_INBOUND,
            SBPL_DENY_IP_BIND,
            SBPL_DENY_MACH_DNSSD,
        ] {
            let stripped = hardened.replacen(&format!("{required}\n"), "", 1);
            assert_eq!(
                verify_macos_policy_profile(&stripped).unwrap_err().code(),
                ERR_POLICY_EXECUTION_FAILED,
                "removing {required} must fail closed"
            );
            let commented = hardened.replacen(required, &format!("; {required}"), 1);
            assert_eq!(
                verify_macos_policy_profile(&commented).unwrap_err().code(),
                ERR_POLICY_EXECUTION_FAILED,
                "commenting out {required} must fail closed"
            );
        }
        for trailing_bypass in [
            format!("{hardened}{SBPL_ALLOW_MDNS_RESPONDER}\n"),
            format!("{hardened}(allow network-outbound (remote ip))\n"),
            format!("{hardened}(allow file-read* network*)\n"),
            format!("{hardened}(allow mach-lookup (global-name \"com.apple.dnssd.service\"))\n"),
        ] {
            assert_eq!(
                verify_macos_policy_profile(&trailing_bypass)
                    .unwrap_err()
                    .code(),
                ERR_POLICY_EXECUTION_FAILED,
                "trailing active bypass must fail closed: {trailing_bypass}"
            );
        }

        // #1656: Verify bracketed guidance parser separates MDNS and DNS labels and rejects duplicates.
        let parsed = parse_guidance_fields(
            "MDNS=[* Immediate connect fail for /private/var/run/mDNSResponder: Operation not permitted] DNS=[curl: (6) Could not resolve host: example.com] DSCACHE=[EMPTY]",
        )
        .unwrap();
        assert_eq!(parsed.len(), 3);
        assert_eq!(
            parsed.get("MDNS").copied(),
            Some(
                "* Immediate connect fail for /private/var/run/mDNSResponder: Operation not permitted"
            )
        );
        assert_eq!(
            parsed.get("DNS").copied(),
            Some("curl: (6) Could not resolve host: example.com")
        );
        assert_eq!(parsed.get("DSCACHE").copied(), Some("EMPTY"));
        assert!(parse_guidance_fields("DNS=[a] DNS=[b]").is_err());
    }

    // #1656: Parse space-delimited `LABEL=[VALUE]` guidance tokens into a unique label map so suffix labels like DNS never match MDNS.
    fn parse_guidance_fields(
        guidance: &str,
    ) -> Result<std::collections::HashMap<&str, &str>, String> {
        let mut fields = std::collections::HashMap::new();
        let mut rest = guidance;
        while !rest.is_empty() {
            let open = rest
                .find("=[")
                .ok_or_else(|| format!("missing `=[` delimiter in `{rest}`"))?;
            let label = &rest[..open];
            if label.is_empty() || label.contains(' ') {
                return Err(format!("invalid field label `{label}` in `{guidance}`"));
            }
            let after_open = &rest[open + 2..];
            let close = after_open
                .find(']')
                .ok_or_else(|| format!("unterminated `]` for `{label}` in `{guidance}`"))?;
            let value = &after_open[..close];
            if fields.insert(label, value).is_some() {
                return Err(format!("duplicate field label `{label}` in `{guidance}`"));
            }
            let tail = &after_open[close + 1..];
            if tail.is_empty() {
                break;
            }
            rest = tail
                .strip_prefix(' ')
                .ok_or_else(|| format!("expected space after `{label}` in `{guidance}`"))?;
        }
        Ok(fields)
    }

    // #1656: Verify live macOS build_confined_command renders IP/DNS denies with zero dropped rules versus LandlockFence::from_policy.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_confined_command_profile_denies_ip_and_mdns_without_dropping_protections() {
        use rsid_leaf::worker_fs_isolation::landlock::LandlockFence;

        if skip_nested_seatbelt(
            "macos_confined_command_profile_denies_ip_and_mdns_without_dropping_protections",
        ) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let canonical = fs::canonicalize(dir.path()).unwrap();
        let runtime_dir = canonical.join("runtime");
        let run_dir = runtime_dir.join(".run-profile");
        fs::create_dir_all(&run_dir).unwrap();
        let exe_path = run_dir.join(POLICY_EXECUTABLE_NAME);
        fs::write(&exe_path, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&exe_path, fs::Permissions::from_mode(0o500)).unwrap();
        let cwd_guard = PolicyCwdGuard::create_in(&runtime_dir).unwrap();
        let staged = StagedPolicyImage {
            runtime_dir: runtime_dir.clone(),
            run_dir: run_dir.clone(),
            exe_path: exe_path.clone(),
        };

        let fs_policy = build_policy_fs_policy(&staged.run_dir, cwd_guard.path());
        let old_cmd = LandlockFence::from_policy(&fs_policy)
            .unwrap()
            .command(&staged.exe_path);
        let old_profile = extract_seatbelt_profile(&old_cmd, &staged.exe_path)
            .unwrap()
            .to_owned();

        let new_cmd = build_confined_command(&staged, cwd_guard.path()).unwrap();
        let new_profile = extract_seatbelt_profile(&new_cmd, &staged.exe_path)
            .unwrap()
            .to_owned();

        assert!(old_profile.contains(SBPL_ALLOW_MDNS_RESPONDER));
        assert!(!old_profile.contains(SBPL_DENY_NETWORK_ALL));
        assert!(!old_profile.contains(SBPL_DENY_IP_OUTBOUND));
        assert!(!old_profile.contains(SBPL_DENY_IP_INBOUND));
        assert!(!old_profile.contains(SBPL_DENY_MACH_DNSSD));

        verify_macos_policy_profile(&new_profile).unwrap();
        let active =
            parse_sbpl_top_level_forms(&strip_sbpl_comments(&new_profile).unwrap()).unwrap();
        for required in [
            SBPL_DENY_FILE_ALL,
            SBPL_DENY_UNIX_OUTBOUND,
            SBPL_DENY_NETWORK_ALL,
            SBPL_DENY_IP_OUTBOUND,
            SBPL_DENY_IP_INBOUND,
            SBPL_DENY_IP_BIND,
            SBPL_DENY_MACH_DNSSD,
        ] {
            assert_eq!(
                active.iter().filter(|f| f.as_str() == required).count(),
                1,
                "missing active {required} in:\n{new_profile}"
            );
        }
        assert!(!new_profile.contains("mDNSResponder"));
        assert!(!active.iter().any(|form| is_allow_network_form(form)));

        let hardened_stanza = format!(
            "{SBPL_DENY_UNIX_OUTBOUND}\n{SBPL_DENY_NETWORK_ALL}\n{SBPL_DENY_IP_OUTBOUND}\n{SBPL_DENY_IP_INBOUND}\n{SBPL_DENY_IP_BIND}\n{SBPL_DENY_MACH_DNSSD}\n"
        );
        let original_stanza = format!("{SBPL_DENY_UNIX_OUTBOUND}\n{SBPL_ALLOW_MDNS_RESPONDER}\n");
        let restored = new_profile.replacen(&hardened_stanza, &original_stanza, 1);
        assert_eq!(restored, old_profile);
    }

    // #1656: Runtime Darwin proof that Seatbelt network* and Mach DNS-SD rules block IPv4/IPv6 TCP, UDP, local IP bind, mDNSResponder, and system/curl DNS while allowing valid policy execution.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_policy_subprocess_network_rule_blocks_ip_bind_and_dns() {
        if skip_nested_seatbelt("macos_policy_subprocess_network_rule_blocks_ip_bind_and_dns") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let snap = sample_snapshot(false, false);

        let tcp_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        tcp_listener.set_nonblocking(true).unwrap();
        let tcp_port = tcp_listener.local_addr().unwrap().port();

        let tcp6_listener = std::net::TcpListener::bind("[::1]:0").unwrap();
        tcp6_listener.set_nonblocking(true).unwrap();
        let tcp6_port = tcp6_listener.local_addr().unwrap().port();

        let udp_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        udp_socket.set_nonblocking(true).unwrap();
        let udp_port = udp_socket.local_addr().unwrap().port();

        let script = format!(
            r#"#!/bin/bash
set -u
IFS= read -r _snap || true
if {{ exec 3<>/dev/tcp/127.0.0.1/{tcp_port}; }} 2>./loopback_tcp.err; then
  echo "ERROR: loopback tcp connected" >&2; exit 51
fi
read -r loopback_tcp_err < ./loopback_tcp.err

if {{ exec 3<>/dev/tcp/::1/{tcp6_port}; }} 2>./loopback_tcp6.err; then
  echo "ERROR: ipv6 loopback tcp connected" >&2; exit 58
fi
read -r loopback_tcp6_err < ./loopback_tcp6.err

if {{ exec 3<>/dev/tcp/192.0.2.1/80; }} 2>./remote_tcp.err; then
  echo "ERROR: remote tcp connected" >&2; exit 52
fi
read -r remote_tcp_err < ./remote_tcp.err

if {{ exec 3<>/dev/udp/127.0.0.1/{udp_port}; }} 2>./loopback_udp.err; then
  echo "ERROR: loopback udp connected" >&2; exit 53
fi
read -r loopback_udp_err < ./loopback_udp.err

if /usr/bin/nc -l 127.0.0.1 0 >/dev/null 2>./bind_ip.err; then
  echo "ERROR: local ip bind succeeded" >&2; exit 54
fi
read -r bind_ip_err < ./bind_ip.err

if /usr/bin/nc -U -w 2 /private/var/run/mDNSResponder </dev/null >/dev/null 2>&1; then
  echo "ERROR: mDNSResponder unix socket connected via nc" >&2; exit 55
fi
if /usr/bin/curl -v -q --silent --show-error --max-time 2 --unix-socket /private/var/run/mDNSResponder http://localhost/ >/dev/null 2>./mdns.err; then
  echo "ERROR: mDNSResponder unix socket connected via curl" >&2; exit 56
fi
mdns_err=""
while IFS= read -r line; do
  case "$line" in
    *"/private/var/run/mDNSResponder"*"Operation not permitted"*)
      mdns_err="$line"
      break
      ;;
  esac
done < ./mdns.err
if [ -z "$mdns_err" ]; then
  read -r mdns_err < ./mdns.err || true
fi

if /usr/bin/curl -q --silent --show-error --max-time 2 http://example.com/ >/dev/null 2>./dns.err; then
  echo "ERROR: DNS lookup or HTTP succeeded" >&2; exit 57
fi
read -r dns_err < ./dns.err

/usr/bin/dscacheutil -q host -a name example.com >./dscache.out 2>./dscache.err || true
if [ -s ./dscache.out ]; then
  read -r dscache_out < ./dscache.out || true
else
  dscache_out="EMPTY"
fi

printf '{{"schema_version":1,"tail_guidance":"LOOPBACK_TCP=[%s] LOOPBACK_TCP6=[%s] REMOTE_TCP=[%s] LOOPBACK_UDP=[%s] BIND_IP=[%s] MDNS=[%s] DNS=[%s] DSCACHE=[%s]","reason":"network-denied"}}\n' \
  "${{loopback_tcp_err//[\"\\]/}}" "${{loopback_tcp6_err//[\"\\]/}}" "${{remote_tcp_err//[\"\\]/}}" "${{loopback_udp_err//[\"\\]/}}" "${{bind_ip_err//[\"\\]/}}" "${{mdns_err//[\"\\]/}}" "${{dns_err//[\"\\]/}}" "${{dscache_out//[\"\\]/}}"
"#,
            tcp_port = tcp_port,
            tcp6_port = tcp6_port,
            udp_port = udp_port,
        );

        install_policy(dir.path(), &script, true, Some(2000));
        let plan = evaluate_turn_policy(dir.path(), &snap)
            .unwrap()
            .expect("valid JSON plan returned");
        let guidance = plan.tail_guidance().expect("tail_guidance");

        match tcp_listener.accept() {
            Err(err) if err.kind() == ErrorKind::WouldBlock => {}
            other => panic!(
                "confined policy must never connect over loopback TCP (accept={other:?}, guidance={guidance})"
            ),
        }
        match tcp6_listener.accept() {
            Err(err) if err.kind() == ErrorKind::WouldBlock => {}
            other => panic!(
                "confined policy must never connect over IPv6 loopback TCP (accept={other:?}, guidance={guidance})"
            ),
        }
        let mut udp_buf = [0_u8; 16];
        match udp_socket.recv(&mut udp_buf) {
            Err(err) if err.kind() == ErrorKind::WouldBlock => {}
            other => panic!(
                "confined policy must never send over loopback UDP (recv={other:?}, guidance={guidance})"
            ),
        }

        // #1656: Parse labels uniquely so each probe assertion reads its exact field.
        let fields = parse_guidance_fields(guidance)
            .unwrap_or_else(|err| panic!("malformed guidance ({err}): {guidance}"));
        let expected_labels = [
            "LOOPBACK_TCP",
            "LOOPBACK_TCP6",
            "REMOTE_TCP",
            "LOOPBACK_UDP",
            "BIND_IP",
            "MDNS",
            "DNS",
            "DSCACHE",
        ];
        assert_eq!(fields.len(), expected_labels.len(), "{guidance}");
        let field = |label: &str| {
            *fields
                .get(label)
                .unwrap_or_else(|| panic!("missing {label} in {guidance}"))
        };
        assert!(
            field("LOOPBACK_TCP").contains("connect: Operation not permitted"),
            "{guidance}"
        );
        assert!(
            field("LOOPBACK_TCP6").contains("connect: Operation not permitted"),
            "{guidance}"
        );
        assert!(
            field("REMOTE_TCP").contains("connect: Operation not permitted"),
            "{guidance}"
        );
        assert!(
            field("LOOPBACK_UDP").contains("connect: Operation not permitted"),
            "{guidance}"
        );
        assert!(
            field("BIND_IP").contains("Operation not permitted"),
            "{guidance}"
        );
        assert!(
            field("MDNS").contains("/private/var/run/mDNSResponder")
                && field("MDNS").contains("Operation not permitted"),
            "{guidance}"
        );
        assert!(
            field("DNS").contains("Could not resolve host"),
            "{guidance}"
        );
        assert_eq!(field("DSCACHE"), "EMPTY", "{guidance}");
    }

    // #9621: Verify detail() is unprefixed while Display prefixes code() once across all 6 variants.
    #[test]
    fn seed_policy_run_error_detail_is_unprefixed_and_display_prefixes_once() {
        let cases: Vec<(SeedPolicyRunError, &str, &str)> = vec![
            (
                SeedPolicyRunError::IntegrityRefused(
                    "bin/seed-policy SHA-256 digest disagrees with manifest.json".into(),
                ),
                ERR_POLICY_INTEGRITY_REFUSED,
                "bin/seed-policy SHA-256 digest disagrees with manifest.json",
            ),
            (
                SeedPolicyRunError::TimedOut("seed-policy timed out after 150 ms".into()),
                ERR_POLICY_TIMEOUT,
                "seed-policy timed out after 150 ms",
            ),
            (
                SeedPolicyRunError::OutputTooLarge(
                    "seed-policy stdout exceeded 65536-byte limit".into(),
                ),
                ERR_POLICY_OUTPUT_TOO_LARGE,
                "seed-policy stdout exceeded 65536-byte limit",
            ),
            (
                SeedPolicyRunError::ExecutionFailed(
                    "seed-policy exited unsuccessfully (exit status: 1)".into(),
                ),
                ERR_POLICY_EXECUTION_FAILED,
                "seed-policy exited unsuccessfully (exit status: 1)",
            ),
            (
                SeedPolicyRunError::PlanDecodeFailed(
                    "invalid SeedPolicyPlanV1 JSON: EOF while parsing a value".into(),
                ),
                ERR_POLICY_PLAN_INVALID,
                "invalid SeedPolicyPlanV1 JSON: EOF while parsing a value",
            ),
            (
                SeedPolicyRunError::PlanValidation(SeedPolicyError::ModelPinnedByOperator),
                ERR_POLICY_PINNED_OVERRIDE_REFUSED,
                "policy plan cannot override operator-pinned `recommended_model`",
            ),
            (
                SeedPolicyRunError::PlanValidation(SeedPolicyError::InvalidRecallLimit(9)),
                ERR_POLICY_PLAN_INVALID,
                "policy plan `recall_limit` (9) must be in 1..=8",
            ),
        ];

        for (err, expected_code, expected_detail) in cases {
            assert_eq!(err.code(), expected_code);
            let detail = err.detail();
            assert_eq!(detail, expected_detail);
            assert!(
                !detail.starts_with(&format!("{expected_code}:")),
                "detail must not carry refusal code prefix: {detail:?}"
            );
            let rendered = err.to_string();
            assert_eq!(rendered, format!("{expected_code}: {expected_detail}"));
            assert!(
                !rendered.starts_with(&format!("{expected_code}: {expected_code}:")),
                "Display must not double-prefix refusal code: {rendered:?}"
            );
        }

        assert!(
            std::error::Error::source(&SeedPolicyRunError::PlanValidation(
                SeedPolicyError::ModelPinnedByOperator
            ))
            .is_some()
        );
        assert!(
            std::error::Error::source(&SeedPolicyRunError::IntegrityRefused("x".into())).is_none()
        );
    }
}
