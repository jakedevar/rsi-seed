//! #9604: Built-in `seedd --probation-gate` canary submode (`D3c`) verifying candidate binaries against an isolated `0700` DB copy.

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use chrono::Utc;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use rsi_common::identity;
use rsi_common::rpc::{
    AgentTransportBearer, RpcRequest, RpcResponse, operator_socket_id, read_operator_key,
};
use rsid_store::store::Store;
use rsid_store::store::seed_probation::{
    SeedProbationCompatibilityReport, SeedProbationSnapshot, SourceDbFingerprint,
    capture_source_db_fingerprint, probation_error_code, snapshot_seed_db_for_probation,
    verify_probation_backward_compatibility,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::daemon::BUILD_SHA;

const RECEIPT_SCHEMA_V1: &str = "seed.probation_receipt/v1";
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const TURN_TIMEOUT: Duration = Duration::from_secs(30);
const HOLD_TIMEOUT: Duration = Duration::from_secs(20);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(20);
const RELEASE_TIMEOUT: Duration = Duration::from_millis(750);
const RPC_IO_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_RPC_RESPONSE_BYTES: usize = 256 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// #9604: Deterministic JSON receipt emitted on stdout by `seedd --probation-gate`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SeedProbationReceiptV1 {
    pub schema: String,
    pub passed: bool,
    pub failure_code: Option<String>,
    pub failure_detail: Option<String>,
    pub known_good_build_sha: String,
    pub candidate_path: String,
    pub candidate_sha256: String,
    pub bound_home: String,
    pub source_db_mode: String,
    pub source_db_untouched: bool,
    pub startup_ok: bool,
    pub working_turn_ok: bool,
    pub restart_recovery_ok: bool,
    pub operator_shutdown_ok: bool,
    pub backward_compatibility_ok: bool,
    pub canary_session_id: Option<Uuid>,
    pub candidate_schema_version: Option<i64>,
    pub compatibility_report: Option<SeedProbationCompatibilityReport>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum HomeEntryFileType {
    File,
    Dir,
    Symlink,
    Fifo,
    Socket,
    CharDevice,
    BlockDevice,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct LiveHomeEntryFingerprint {
    entry_name: OsString,
    file_type: HomeEntryFileType,
    dev: u64,
    ino: u64,
    len: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LiveHomeDirFingerprint {
    root_dev: u64,
    root_ino: u64,
    root_mode: u32,
    root_uid: u32,
    root_mtime_sec: i64,
    root_mtime_nsec: i64,
    entries: Vec<LiveHomeEntryFingerprint>,
}

#[allow(clippy::unnecessary_cast, clippy::cast_sign_loss)]
fn stat_dev(stat: &nix::libc::stat) -> u64 {
    stat.st_dev as u64
}

// #1643: open bound.home pinned with O_DIRECTORY|O_NOFOLLOW, fstat the root fd, and fstatat children without opening them.
fn capture_live_home_fingerprint(home: &Path) -> std::io::Result<Option<LiveHomeDirFingerprint>> {
    use nix::fcntl::{AtFlags, OFlag, open};
    use nix::sys::stat::{Mode, SFlag, fstat, fstatat};
    use rsid_core::directory_stream::DirectoryStream;
    use std::os::fd::AsFd;
    use std::os::unix::ffi::OsStringExt;

    let dir_fd = match open(
        home,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(errno) => {
            let error = std::io::Error::from(errno);
            if error.kind() == std::io::ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(error);
        }
    };

    let root_stat = fstat(dir_fd.as_fd()).map_err(std::io::Error::from)?;
    let mut stream = DirectoryStream::from_fd(dir_fd).map_err(std::io::Error::from)?;
    let mut entries = Vec::new();
    let mut names = stream.names();
    while let Some(entry_res) = names.next() {
        let c_name = entry_res.map_err(std::io::Error::from)?;
        let raw = c_name.as_bytes();
        if raw == b"." || raw == b".." {
            continue;
        }
        let stat = fstatat(
            names.as_fd(),
            c_name.as_c_str(),
            AtFlags::AT_SYMLINK_NOFOLLOW,
        )
        .map_err(std::io::Error::from)?;
        let kind = SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT;
        let file_type = if kind == SFlag::S_IFLNK {
            HomeEntryFileType::Symlink
        } else if kind == SFlag::S_IFREG {
            HomeEntryFileType::File
        } else if kind == SFlag::S_IFDIR {
            HomeEntryFileType::Dir
        } else if kind == SFlag::S_IFIFO {
            HomeEntryFileType::Fifo
        } else if kind == SFlag::S_IFSOCK {
            HomeEntryFileType::Socket
        } else if kind == SFlag::S_IFCHR {
            HomeEntryFileType::CharDevice
        } else if kind == SFlag::S_IFBLK {
            HomeEntryFileType::BlockDevice
        } else {
            HomeEntryFileType::Other
        };
        entries.push(LiveHomeEntryFingerprint {
            entry_name: OsString::from_vec(c_name.into_bytes()),
            file_type,
            dev: stat_dev(&stat),
            ino: u64::from(stat.st_ino),
            len: u64::try_from(stat.st_size).unwrap_or(0),
            mtime_sec: i64::from(stat.st_mtime),
            mtime_nsec: i64::from(stat.st_mtime_nsec),
        });
    }
    entries.sort();
    Ok(Some(LiveHomeDirFingerprint {
        root_dev: stat_dev(&root_stat),
        root_ino: u64::from(root_stat.st_ino),
        root_mode: u32::from(root_stat.st_mode) & 0o7777,
        root_uid: root_stat.st_uid,
        root_mtime_sec: i64::from(root_stat.st_mtime),
        root_mtime_nsec: i64::from(root_stat.st_mtime_nsec),
        entries,
    }))
}

#[derive(Debug)]
struct GateFailure {
    code: &'static str,
    detail: String,
}

impl GateFailure {
    fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

struct DirModeRestoreGuard {
    dir: PathBuf,
}

impl Drop for DirModeRestoreGuard {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700));
    }
}

fn create_private_dir(path: &Path) -> Result<(), GateFailure> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|error| {
            GateFailure::new(
                "probation_scratch_failed",
                format!("cannot create 0700 directory {}: {error}", path.display()),
            )
        })?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).map_err(|error| {
        GateFailure::new(
            "probation_scratch_failed",
            format!("cannot set 0700 on {}: {error}", path.display()),
        )
    })
}

fn lock_bin_dir_readonly(probation_bin: &Path) -> Result<DirModeRestoreGuard, GateFailure> {
    std::fs::set_permissions(probation_bin, std::fs::Permissions::from_mode(0o500)).map_err(
        |error| {
            GateFailure::new(
                "probation_scratch_failed",
                format!("cannot lock {} to 0500: {error}", probation_bin.display()),
            )
        },
    )?;
    Ok(DirModeRestoreGuard {
        dir: probation_bin.to_path_buf(),
    })
}

// #9604: validate `--candidate` via `O_NOFOLLOW` and stream-copy its exact bytes into an exclusive `0500` staged executable while hashing the staged bytes to eliminate boot #1/#2 TOCTOU.
fn stage_candidate_executable(
    candidate: &Path,
    probation_bin: &Path,
) -> Result<(PathBuf, PathBuf, String), GateFailure> {
    if candidate.as_os_str().is_empty() {
        return Err(GateFailure::new(
            "candidate_invalid",
            "candidate path must not be empty",
        ));
    }
    let abs = std::path::absolute(candidate).map_err(|error| {
        GateFailure::new(
            "candidate_invalid",
            format!(
                "cannot resolve candidate path {}: {error}",
                candidate.display()
            ),
        )
    })?;
    let mut src_file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK | nix::libc::O_CLOEXEC)
        .open(&abs)
        .map_err(|error| {
            GateFailure::new(
                "candidate_invalid",
                format!(
                    "cannot open candidate {} without following symlinks: {error}",
                    abs.display()
                ),
            )
        })?;
    let meta = src_file.metadata().map_err(|error| {
        GateFailure::new(
            "candidate_invalid",
            format!("cannot inspect candidate {}: {error}", abs.display()),
        )
    })?;
    if !meta.is_file() {
        return Err(GateFailure::new(
            "candidate_invalid",
            format!("candidate {} is not a regular file", abs.display()),
        ));
    }
    let mode = meta.permissions().mode();
    if mode & 0o111 == 0 {
        return Err(GateFailure::new(
            "candidate_invalid",
            format!(
                "candidate {} is not executable (mode {:#o})",
                abs.display(),
                mode & 0o7777
            ),
        ));
    }
    if mode & 0o022 != 0 {
        return Err(GateFailure::new(
            "candidate_invalid",
            format!(
                "candidate {} must not be group- or world-writable (mode {:#o})",
                abs.display(),
                mode & 0o7777
            ),
        ));
    }
    if mode & 0o6000 != 0 {
        return Err(GateFailure::new(
            "candidate_invalid",
            format!(
                "candidate {} must not have SUID/SGID bits set (mode {:#o})",
                abs.display(),
                mode & 0o7777
            ),
        ));
    }

    let staged_path = probation_bin.join("candidate-seedd");
    let mut staged_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC)
        .open(&staged_path)
        .map_err(|error| {
            GateFailure::new(
                "probation_scratch_failed",
                format!(
                    "cannot create staged candidate executable {}: {error}",
                    staged_path.display()
                ),
            )
        })?;

    let mut hasher = Sha256::new();
    let mut buf = [0_u8; 64 * 1024];
    loop {
        let read = src_file.read(&mut buf).map_err(|error| {
            GateFailure::new(
                "candidate_invalid",
                format!("cannot read candidate {}: {error}", abs.display()),
            )
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
        staged_file.write_all(&buf[..read]).map_err(|error| {
            GateFailure::new(
                "probation_scratch_failed",
                format!(
                    "cannot write staged candidate {}: {error}",
                    staged_path.display()
                ),
            )
        })?;
    }
    staged_file.flush().map_err(|error| {
        GateFailure::new(
            "probation_scratch_failed",
            format!("cannot flush staged candidate: {error}"),
        )
    })?;
    staged_file.sync_all().map_err(|error| {
        GateFailure::new(
            "probation_scratch_failed",
            format!("cannot sync staged candidate: {error}"),
        )
    })?;
    // #9604: use fd-bound `fchmod(0o500)` and close the write fd completely before spawn to prevent `ETXTBSY` and mutation.
    staged_file
        .set_permissions(std::fs::Permissions::from_mode(0o500))
        .map_err(|error| {
            GateFailure::new(
                "probation_scratch_failed",
                format!("cannot fchmod 0500 on staged candidate: {error}"),
            )
        })?;
    drop(staged_file);
    Ok((abs, staged_path, hex::encode(hasher.finalize())))
}

// #9608: stage immutable `0500` sibling helper executables (`seed-turn-shim`, `seed-agent-mcp`) beside `candidate-seedd` before locking `probation_bin` to `0500`.
fn stage_candidate_sibling_helpers(
    candidate_path: &Path,
    probation_bin: &Path,
) -> Result<(), GateFailure> {
    let Some(parent) = candidate_path.parent() else {
        return Ok(());
    };
    // #9635: stage `seed-rpc` alongside `seed-turn-shim` and `seed-agent-mcp`.
    for helper_name in [
        identity::HELPER_TURN_SHIM,
        identity::HELPER_AGENT_MCP,
        identity::HELPER_RPC,
    ] {
        let src_path = parent.join(helper_name);
        let mut src_file = match OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK | nix::libc::O_CLOEXEC)
            .open(&src_path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(GateFailure::new(
                    "candidate_invalid",
                    format!(
                        "cannot open candidate sibling helper {} without following symlinks: {error}",
                        src_path.display()
                    ),
                ));
            }
        };
        let meta = src_file.metadata().map_err(|error| {
            GateFailure::new(
                "candidate_invalid",
                format!(
                    "cannot inspect candidate sibling helper {}: {error}",
                    src_path.display()
                ),
            )
        })?;
        if !meta.is_file() {
            return Err(GateFailure::new(
                "candidate_invalid",
                format!(
                    "candidate sibling helper {} is not a regular file",
                    src_path.display()
                ),
            ));
        }
        let mode = meta.permissions().mode();
        if mode & 0o100 == 0 {
            return Err(GateFailure::new(
                "candidate_invalid",
                format!(
                    "candidate sibling helper {} is not owner-executable (mode {:#o})",
                    src_path.display(),
                    mode & 0o7777
                ),
            ));
        }
        if mode & 0o022 != 0 {
            return Err(GateFailure::new(
                "candidate_invalid",
                format!(
                    "candidate sibling helper {} must not be group- or world-writable (mode {:#o})",
                    src_path.display(),
                    mode & 0o7777
                ),
            ));
        }
        if mode & 0o6000 != 0 {
            return Err(GateFailure::new(
                "candidate_invalid",
                format!(
                    "candidate sibling helper {} must not have SUID/SGID bits set (mode {:#o})",
                    src_path.display(),
                    mode & 0o7777
                ),
            ));
        }

        let dst_path = probation_bin.join(helper_name);
        let mut dst_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC)
            .open(&dst_path)
            .map_err(|error| {
                GateFailure::new(
                    "probation_scratch_failed",
                    format!(
                        "cannot create staged sibling helper {}: {error}",
                        dst_path.display()
                    ),
                )
            })?;

        let mut buf = [0_u8; 64 * 1024];
        loop {
            let read = src_file.read(&mut buf).map_err(|error| {
                GateFailure::new(
                    "candidate_invalid",
                    format!(
                        "cannot read candidate sibling helper {}: {error}",
                        src_path.display()
                    ),
                )
            })?;
            if read == 0 {
                break;
            }
            dst_file.write_all(&buf[..read]).map_err(|error| {
                GateFailure::new(
                    "probation_scratch_failed",
                    format!(
                        "cannot write staged sibling helper {}: {error}",
                        dst_path.display()
                    ),
                )
            })?;
        }
        dst_file.flush().map_err(|error| {
            GateFailure::new(
                "probation_scratch_failed",
                format!("cannot flush staged sibling helper {helper_name}: {error}"),
            )
        })?;
        dst_file.sync_all().map_err(|error| {
            GateFailure::new(
                "probation_scratch_failed",
                format!("cannot sync staged sibling helper {helper_name}: {error}"),
            )
        })?;
        // #9608: use fd-bound `fchmod(0o500)` and close the write fd before spawn to prevent `ETXTBSY` and mutation.
        dst_file
            .set_permissions(std::fs::Permissions::from_mode(0o500))
            .map_err(|error| {
                GateFailure::new(
                    "probation_scratch_failed",
                    format!("cannot fchmod 0500 on staged sibling helper {helper_name}: {error}"),
                )
            })?;
        drop(dst_file);
    }
    Ok(())
}

// #9608: validate a Linux user runtime directory (`O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` + `fstat` uid/mode + `/proc/self/fd` binding) so symlinked, foreign-owned, writable, old-harness, or live-home-overlapping paths are omitted fail-closed.
#[cfg(target_os = "linux")]
fn validate_xdg_runtime_dir_path(raw: &Path, live_home: &Path) -> Option<PathBuf> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;

    if !raw.is_absolute() || identity::check_not_old_harness(raw).is_err() {
        return None;
    }
    let euid = nix::unistd::geteuid().as_raw();
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC)
        .open(raw)
        .ok()?;
    let meta = dir.metadata().ok()?;
    if !meta.is_dir() || meta.uid() != euid || (meta.mode() & 0o022) != 0 {
        return None;
    }
    let bound = std::fs::read_link(format!("/proc/self/fd/{}", dir.as_raw_fd())).ok()?;
    if bound != raw || identity::check_not_old_harness(&bound).is_err() {
        return None;
    }
    let live_cmp = live_home
        .canonicalize()
        .unwrap_or_else(|_| live_home.to_path_buf());
    if bound.starts_with(&live_cmp) || live_cmp.starts_with(&bound) {
        return None;
    }
    Some(bound)
}

// #9608: collect deduplicated `(dev, ino)` socket identities under `live_home` (direct socket path, canonical socket path, and a bounded non-symlink walk up to 1,024 entries) so hard-linked aliases cannot bypass Landlock socket isolation.
#[cfg(target_os = "linux")]
fn collect_live_home_socket_identities(live_home: &Path) -> Vec<(u64, u64)> {
    use std::collections::{BTreeSet, VecDeque};
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    const MAX_WALK_ENTRIES: usize = 1024;

    let mut seen = BTreeSet::new();
    let mut record = |meta: std::fs::Metadata| {
        if meta.file_type().is_socket() {
            seen.insert((meta.dev(), meta.ino()));
        }
    };

    let direct_sock = live_home.join(identity::SOCKET_FILENAME);
    if let Ok(meta) = std::fs::symlink_metadata(&direct_sock) {
        record(meta);
    }
    if let Ok(meta) = std::fs::metadata(&direct_sock) {
        record(meta);
    }

    if let Ok(canon) = live_home.canonicalize()
        && canon != live_home
    {
        let canon_sock = canon.join(identity::SOCKET_FILENAME);
        if let Ok(meta) = std::fs::symlink_metadata(&canon_sock) {
            record(meta);
        }
        if let Ok(meta) = std::fs::metadata(&canon_sock) {
            record(meta);
        }
    }

    let mut queue = VecDeque::new();
    queue.push_back(live_home.to_path_buf());
    let mut visited = 0usize;
    while let Some(dir) = queue.pop_front() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if visited >= MAX_WALK_ENTRIES {
                break;
            }
            visited += 1;
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_socket() {
                seen.insert((meta.dev(), meta.ino()));
            } else if !meta.file_type().is_symlink() && meta.is_dir() {
                queue.push_back(path);
            }
        }
        if visited >= MAX_WALK_ENTRIES {
            break;
        }
    }

    seen.into_iter().collect()
}

// #9608: resolve `XDG_RUNTIME_DIR` on Linux (falling back to `/run/user/<euid>` when unset/empty outside isolated test-seam runs that stub `systemd-run`) and validate ownership, mode, and non-symlink binding.
#[cfg(target_os = "linux")]
fn resolve_validated_xdg_runtime_dir(
    live_home: &Path,
    forbidden_socket_inodes: &[(u64, u64)],
) -> Option<PathBuf> {
    if let Some(raw) = identity::env_var_os("XDG_RUNTIME_DIR").filter(|val| !val.is_empty()) {
        return validate_xdg_runtime_dir_path(Path::new(&raw), live_home);
    }
    if identity::env_var_os(identity::ENV_TEST_SEAM_BINARY).is_some() {
        return None;
    }
    let euid = nix::unistd::geteuid().as_raw();
    let fallback = PathBuf::from(format!("/run/user/{euid}"));
    let runtime_dir = validate_xdg_runtime_dir_path(&fallback, live_home)?;
    // #9608: only adopt the `/run/user/<euid>` fallback when at least one real user-systemd or user D-Bus socket exists beneath it.
    if validate_runtime_unix_socket(
        &runtime_dir.join("systemd/private"),
        &runtime_dir,
        forbidden_socket_inodes,
    )
    .is_none()
        && validate_runtime_unix_socket(
            &runtime_dir.join("bus"),
            &runtime_dir,
            forbidden_socket_inodes,
        )
        .is_none()
    {
        return None;
    }
    Some(runtime_dir)
}

// #9608: verify a Unix socket beneath a validated Linux `XDG_RUNTIME_DIR` via `O_PATH | O_CLOEXEC | O_NOFOLLOW`, `/proc/self/fd` path equality, socket type, euid ownership, single hard link, and exclusion of live-home socket `(dev, ino)` aliases.
#[cfg(target_os = "linux")]
fn validate_runtime_unix_socket(
    path: &Path,
    runtime_dir: &Path,
    forbidden_socket_inodes: &[(u64, u64)],
) -> Option<PathBuf> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let handle = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_PATH | nix::libc::O_CLOEXEC | nix::libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    let bound = std::fs::read_link(format!("/proc/self/fd/{}", handle.as_raw_fd())).ok()?;
    if bound != path || !bound.starts_with(runtime_dir) {
        return None;
    }
    let meta = handle.metadata().ok()?;
    let euid = nix::unistd::geteuid().as_raw();
    if !meta.file_type().is_socket()
        || meta.uid() != euid
        || meta.nlink() != 1
        || forbidden_socket_inodes.contains(&(meta.dev(), meta.ino()))
    {
        return None;
    }
    Some(bound)
}

// #9608: validate an open `O_PATH` socket descriptor before adding a Landlock `RESOLVE_UNIX` rule, re-sampling `live_home` socket `(dev, ino)` identities while `handle` pins the kernel inode to close TOCTOU.
#[cfg(target_os = "linux")]
fn validate_landlock_socket_grant_handle(
    handle: &File,
    expected_path: &Path,
    live_home: Option<&Path>,
    forbidden_socket_inodes: &[(u64, u64)],
) -> Result<(), GateFailure> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let bound =
        std::fs::read_link(format!("/proc/self/fd/{}", handle.as_raw_fd())).map_err(|error| {
            GateFailure::new(
                "candidate_confinement_unavailable",
                format!(
                    "cannot verify bound Landlock socket grant {}: {error}",
                    expected_path.display()
                ),
            )
        })?;
    if bound != expected_path {
        return Err(GateFailure::new(
            "candidate_confinement_unavailable",
            format!(
                "Landlock socket grant {} resolved unexpectedly to {}",
                expected_path.display(),
                bound.display()
            ),
        ));
    }
    let meta = handle.metadata().map_err(|error| {
        GateFailure::new(
            "candidate_confinement_unavailable",
            format!(
                "cannot stat Landlock socket grant {}: {error}",
                expected_path.display()
            ),
        )
    })?;
    if !meta.file_type().is_socket() {
        return Err(GateFailure::new(
            "candidate_confinement_unavailable",
            format!(
                "Landlock socket grant {} is not a Unix socket",
                expected_path.display()
            ),
        ));
    }
    let euid = nix::unistd::geteuid().as_raw();
    if meta.uid() != euid {
        return Err(GateFailure::new(
            "candidate_confinement_unavailable",
            format!(
                "Landlock socket grant {} is owned by uid {}, expected {}",
                expected_path.display(),
                meta.uid(),
                euid
            ),
        ));
    }
    if meta.nlink() != 1 {
        return Err(GateFailure::new(
            "candidate_confinement_unavailable",
            format!(
                "Landlock socket grant {} has link count {} (hard-linked sockets are refused)",
                expected_path.display(),
                meta.nlink()
            ),
        ));
    }
    let dev_ino = (meta.dev(), meta.ino());
    let live_now = live_home
        .map(collect_live_home_socket_identities)
        .unwrap_or_default();
    if forbidden_socket_inodes.contains(&dev_ino) || live_now.contains(&dev_ino) {
        return Err(GateFailure::new(
            "candidate_confinement_unavailable",
            format!(
                "Landlock socket grant {} aliases a live-home socket inode",
                expected_path.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn is_memory_filesystem(path: &Path) -> bool {
    nix::sys::statfs::statfs(path).is_ok_and(|fs| {
        fs.filesystem_type() == nix::sys::statfs::TMPFS_MAGIC
            || fs.filesystem_type() == nix::sys::statfs::FsType(0x8584_58f6)
    })
}

#[cfg(not(target_os = "linux"))]
fn is_memory_filesystem(path: &Path) -> bool {
    nix::sys::statfs::statfs(path)
        .is_ok_and(|fs| matches!(fs.filesystem_type_name(), "tmpfs" | "mfs"))
}

fn create_probation_scratch() -> Result<tempfile::TempDir, GateFailure> {
    #[cfg(target_os = "macos")]
    let bases: &[&str] = &["/private/var/tmp", "/var/tmp", "/private/tmp", "/tmp"];
    #[cfg(not(target_os = "macos"))]
    let bases: &[&str] = &["/var/tmp", "/tmp"];

    // #9604: prefer a disk-backed scratch root outside old harness property because `seedd` refuses tmpfs sandboxes; verify `check_not_old_harness` on the created `0700` dir.
    let mut fallback: Option<&Path> = None;
    let mut chosen: Option<&Path> = None;
    for raw in bases {
        let base = Path::new(raw);
        if !base.is_dir() || identity::old_harness_property().owner_of(base).is_some() {
            continue;
        }
        if !is_memory_filesystem(base) {
            chosen = Some(base);
            break;
        }
        if fallback.is_none() {
            fallback = Some(base);
        }
    }
    let base = chosen.or(fallback).ok_or_else(|| {
        GateFailure::new(
            "probation_scratch_failed",
            "no writable scratch directory available outside old harness property",
        )
    })?;
    let dir = tempfile::Builder::new()
        .prefix("seed-prob-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(base)
        .map_err(|error| {
            GateFailure::new(
                "probation_scratch_failed",
                format!(
                    "cannot create probation tempdir in {}: {error}",
                    base.display()
                ),
            )
        })?;
    identity::check_not_old_harness(dir.path()).map_err(|foreign| {
        GateFailure::new(
            "probation_scratch_failed",
            format!("probation scratch overlaps old harness property: {foreign}"),
        )
    })?;
    Ok(dir)
}

fn build_candidate_path_env(probation_bin: &Path, gate_sync: &Path) -> OsString {
    // #9604: include `gate_sync` on PATH so candidate `seedd`'s worker Landlock fence grants read-only lookup of the gate-owned release marker to stand-in `claude`.
    let mut entries = vec![probation_bin.to_path_buf(), gate_sync.to_path_buf()];
    if let Some(existing) = identity::env_var_os("PATH") {
        for entry in std::env::split_paths(&existing) {
            if entry.is_absolute()
                && identity::check_not_old_harness(&entry).is_ok()
                && !entries.contains(&entry)
            {
                entries.push(entry);
            }
        }
    }
    for standard in ["/usr/bin", "/bin"] {
        let p = PathBuf::from(standard);
        if !entries.contains(&p) {
            entries.push(p);
        }
    }
    std::env::join_paths(entries).unwrap_or_else(|_| {
        OsString::from(format!(
            "{}:{}:/usr/bin:/bin",
            probation_bin.display(),
            gate_sync.display()
        ))
    })
}

fn init_canary_git_repo(
    repo_dir: &Path,
    path_env: &std::ffi::OsStr,
) -> Result<PathBuf, GateFailure> {
    create_private_dir(repo_dir)?;
    let run_git = |args: &[&str]| -> Result<(), GateFailure> {
        let output = Command::new("git")
            .env_clear()
            .env("PATH", path_env)
            .env("HOME", "/nonexistent")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args([
                "-c",
                "user.name=seed probation",
                "-c",
                "user.email=seed-probation@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .current_dir(repo_dir)
            .output()
            .map_err(|error| {
                GateFailure::new(
                    "probation_scratch_failed",
                    format!("failed to invoke git {args:?}: {error}"),
                )
            })?;
        if !output.status.success() {
            return Err(GateFailure::new(
                "probation_scratch_failed",
                format!(
                    "git {args:?} failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            ));
        }
        Ok(())
    };
    run_git(&["init", "-q"])?;
    std::fs::write(repo_dir.join("README.md"), "seed probation canary repo\n").map_err(
        |error| {
            GateFailure::new(
                "probation_scratch_failed",
                format!("cannot write canary README.md: {error}"),
            )
        },
    )?;
    run_git(&["add", "README.md"])?;
    run_git(&["commit", "-q", "-m", "probation baseline commit"])?;
    repo_dir.canonicalize().map_err(|error| {
        GateFailure::new(
            "probation_scratch_failed",
            format!(
                "cannot canonicalize canary repo {}: {error}",
                repo_dir.display()
            ),
        )
    })
}

fn write_decoy_provider_login(user_home: &Path) -> Result<(), GateFailure> {
    let claude_dir = user_home.join(".claude");
    create_private_dir(&claude_dir)?;
    let settings_path = claude_dir.join("settings.json");
    std::fs::write(&settings_path, "{}").map_err(|error| {
        GateFailure::new(
            "probation_scratch_failed",
            format!("cannot write decoy settings.json: {error}"),
        )
    })?;
    std::fs::set_permissions(&settings_path, std::fs::Permissions::from_mode(0o600)).map_err(
        |error| {
            GateFailure::new(
                "probation_scratch_failed",
                format!("cannot set 0600 on decoy settings.json: {error}"),
            )
        },
    )?;
    let credentials_path = claude_dir.join(".credentials.json");
    let login = json!({
        "claudeAiOauth": {
            "accessToken": "probation-decoy-access",
            "refreshToken": "probation-decoy-refresh",
            "expiresAt": Utc::now().timestamp_millis() + 86_400_000,
            "scopes": ["user:inference"],
            "subscriptionType": "max"
        }
    });
    std::fs::write(&credentials_path, login.to_string()).map_err(|error| {
        GateFailure::new(
            "probation_scratch_failed",
            format!("cannot write decoy credentials: {error}"),
        )
    })?;
    std::fs::set_permissions(&credentials_path, std::fs::Permissions::from_mode(0o600)).map_err(
        |error| {
            GateFailure::new(
                "probation_scratch_failed",
                format!("cannot set 0600 on decoy credentials: {error}"),
            )
        },
    )?;
    Ok(())
}

fn shell_single_quote(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

// #9604: install a gate-owned `0500` stand-in `claude` script synchronized strictly through `<scratch_root>/gate-sync/{release,exited}` with a built-in 10s self-exit ceiling and zero PID files or untrusted `sandbox_root` writes.
fn install_standin_claude(probation_bin: &Path, gate_sync: &Path) -> Result<(), GateFailure> {
    let release_path = gate_sync.join("release");
    let exited_path = gate_sync.join("exited");
    let release_str = release_path.to_str().ok_or_else(|| {
        GateFailure::new(
            "probation_scratch_failed",
            "gate-sync release path is not valid UTF-8",
        )
    })?;
    let exited_str = exited_path.to_str().ok_or_else(|| {
        GateFailure::new(
            "probation_scratch_failed",
            "gate-sync exited path is not valid UTF-8",
        )
    })?;
    let release_q = shell_single_quote(release_str);
    let exited_q = shell_single_quote(exited_str);
    let script = format!(
        r#"#!/bin/sh
set -eu
native="probation-native-1"
prev=""
last=""
for arg in "$@"; do
  if [ "$prev" = "--resume" ]; then native="$arg"; fi
  case "$arg" in --resume=*) native="${{arg#--resume=}}";; esac
  prev="$arg"
  last="$arg"
done
if [ "$last" = "--" ]; then
  prompt="$(cat)"
else
  prompt="$last"
fi
printf '{{"type":"system","subtype":"init","session_id":"%s","model":"probation-standin","claude_code_version":"0.0.0-probation"}}\n' "$native"
case "$prompt" in
  *SEED_PROBATION_CANARY_HOLD*)
    echo '{{"type":"assistant","message":{{"role":"assistant","content":[{{"type":"text","text":"SEED_PROBATION_CANARY_HOLDING"}}]}}}}'
    i=0
    while [ ! -e {release_q} ]; do
      sleep 0.05
      i=$((i + 1))
      [ "$i" -lt 200 ] || break
    done
    ( : > {exited_q} ) 2>/dev/null || true
    exit 0 ;;
esac
echo '{{"type":"assistant","message":{{"role":"assistant","content":[{{"type":"text","text":"SEED_PROBATION_CANARY_REPLY: ok"}}]}}}}'
printf '{{"type":"result","subtype":"success","is_error":false,"duration_ms":5,"num_turns":1,"total_cost_usd":0.001,"result":"ok","session_id":"%s"}}\n' "$native"
"#
    );

    let script_path = probation_bin.join("claude");
    let mut script_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC)
        .open(&script_path)
        .map_err(|error| {
            GateFailure::new(
                "probation_scratch_failed",
                format!("cannot create stand-in claude: {error}"),
            )
        })?;
    script_file.write_all(script.as_bytes()).map_err(|error| {
        GateFailure::new(
            "probation_scratch_failed",
            format!("cannot write stand-in claude: {error}"),
        )
    })?;
    script_file.flush().map_err(|error| {
        GateFailure::new(
            "probation_scratch_failed",
            format!("cannot flush stand-in claude: {error}"),
        )
    })?;
    script_file
        .set_permissions(std::fs::Permissions::from_mode(0o500))
        .map_err(|error| {
            GateFailure::new(
                "probation_scratch_failed",
                format!("cannot fchmod 0500 on stand-in claude: {error}"),
            )
        })?;
    Ok(())
}

#[cfg(target_os = "linux")]
struct CandidateLandlockFence {
    ruleset: std::sync::Arc<std::os::fd::OwnedFd>,
}

#[cfg(target_os = "linux")]
impl CandidateLandlockFence {
    // #9604: build a mandatory Linux Landlock ruleset from `SessionFsPolicy` handling every read-file, execute, write, truncate, device-ioctl, pathname-socket-connect (ABI 9+), and signal/abstract-socket scope (ABI 6+) right while keeping `READ_DIR` unhandled so candidate `AssetDir::open` ancestor walks succeed without exposing any file outside scratch.
    fn from_policy(
        policy: &rsi_common::worker_fs_isolation::SessionFsPolicy,
        live_home: Option<&Path>,
        forbidden_socket_inodes: &[(u64, u64)],
    ) -> Result<Self, GateFailure> {
        use nix::libc;
        use rsi_common::worker_fs_isolation::{FsAccess, SCOPE_MIN_ABI, unix_connect_fenced};
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        const MIN_ABI: i64 = 3;
        const IOCTL_DEV_MIN_ABI: i64 = 5;
        const RULE_PATH_BENEATH: u32 = 1;
        const EXECUTE: u64 = 1 << 0;
        const WRITE_FILE: u64 = 1 << 1;
        const READ_FILE: u64 = 1 << 2;
        const REMOVE_DIR: u64 = 1 << 4;
        const REMOVE_FILE: u64 = 1 << 5;
        const MAKE_CHAR: u64 = 1 << 6;
        const MAKE_DIR: u64 = 1 << 7;
        const MAKE_REG: u64 = 1 << 8;
        const MAKE_SOCK: u64 = 1 << 9;
        const MAKE_FIFO: u64 = 1 << 10;
        const MAKE_BLOCK: u64 = 1 << 11;
        const MAKE_SYM: u64 = 1 << 12;
        const REFER: u64 = 1 << 13;
        const TRUNCATE: u64 = 1 << 14;
        const IOCTL_DEV: u64 = 1 << 15;
        const RESOLVE_UNIX: u64 = 1 << 16;
        const SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1 << 0;
        const SCOPE_SIGNAL: u64 = 1 << 1;

        const READ_NO_DIR: u64 = EXECUTE | READ_FILE;
        const WRITE_ALL: u64 = WRITE_FILE
            | REMOVE_DIR
            | REMOVE_FILE
            | MAKE_CHAR
            | MAKE_DIR
            | MAKE_REG
            | MAKE_SOCK
            | MAKE_FIFO
            | MAKE_BLOCK
            | MAKE_SYM
            | REFER
            | TRUNCATE;
        const FILE_RIGHTS: u64 = EXECUTE | WRITE_FILE | READ_FILE | TRUNCATE | IOCTL_DEV;

        if !rsi_worker_fence::landlock::available() {
            return Err(GateFailure::new(
                "candidate_confinement_unavailable",
                "Linux Landlock confinement is unavailable; refusing to spawn candidate unconfined",
            ));
        }
        let Some(abi) = rsi_worker_fence::landlock::kernel_abi() else {
            return Err(GateFailure::new(
                "candidate_confinement_unavailable",
                "kernel Landlock ABI could not be queried; refusing to spawn candidate unconfined",
            ));
        };
        if abi < MIN_ABI {
            return Err(GateFailure::new(
                "candidate_confinement_unavailable",
                format!(
                    "kernel Landlock ABI {abi} is below required ABI {MIN_ABI}; refusing to spawn candidate unconfined"
                ),
            ));
        }

        let mut handled_fs = READ_NO_DIR | WRITE_ALL;
        if abi >= IOCTL_DEV_MIN_ABI {
            handled_fs |= IOCTL_DEV;
        }
        if unix_connect_fenced(Some(abi)) {
            handled_fs |= RESOLVE_UNIX;
        }
        let scoped = abi >= SCOPE_MIN_ABI;
        let mut attr = handled_fs.to_ne_bytes().to_vec();
        if scoped {
            attr.extend_from_slice(&0_u64.to_ne_bytes());
            attr.extend_from_slice(&(SCOPE_ABSTRACT_UNIX_SOCKET | SCOPE_SIGNAL).to_ne_bytes());
        }
        // SAFETY: `attr` holds a valid `landlock_ruleset_attr` prefix and its exact byte length is passed to `SYS_landlock_create_ruleset`.
        let raw_fd = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                attr.as_ptr(),
                attr.len(),
                0_u32,
            )
        };
        if raw_fd < 0 {
            return Err(GateFailure::new(
                "candidate_confinement_unavailable",
                format!(
                    "failed to create Linux Landlock ruleset for candidate: {}",
                    std::io::Error::last_os_error()
                ),
            ));
        }
        // SAFETY: `raw_fd` is a newly created, owned ruleset descriptor returned by the kernel.
        let ruleset = unsafe { OwnedFd::from_raw_fd(raw_fd as libc::c_int) };

        for grant in &policy.grants {
            let handle = match OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_PATH | libc::O_CLOEXEC)
                .open(&grant.path)
            {
                Ok(handle) => handle,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(GateFailure::new(
                        "candidate_confinement_unavailable",
                        format!(
                            "cannot open Landlock grant {}: {error}",
                            grant.path.display()
                        ),
                    ));
                }
            };
            if grant.source != "system" {
                let bound = std::fs::read_link(format!("/proc/self/fd/{}", handle.as_raw_fd()))
                    .map_err(|error| {
                        GateFailure::new(
                            "candidate_confinement_unavailable",
                            format!(
                                "cannot verify bound Landlock grant {}: {error}",
                                grant.path.display()
                            ),
                        )
                    })?;
                if bound != grant.path {
                    return Err(GateFailure::new(
                        "candidate_confinement_unavailable",
                        format!(
                            "Landlock grant {} resolved unexpectedly to {}",
                            grant.path.display(),
                            bound.display()
                        ),
                    ));
                }
            }
            let is_dir = handle
                .metadata()
                .map_err(|error| {
                    GateFailure::new(
                        "candidate_confinement_unavailable",
                        format!(
                            "cannot stat Landlock grant {}: {error}",
                            grant.path.display()
                        ),
                    )
                })?
                .is_dir();
            let mut allowed = match grant.access {
                FsAccess::Ro => READ_NO_DIR,
                FsAccess::Rw => READ_NO_DIR | WRITE_ALL | (handled_fs & IOCTL_DEV),
            };
            if !is_dir {
                allowed &= FILE_RIGHTS;
            }
            let mut rule = [0_u8; 12];
            rule[..8].copy_from_slice(&allowed.to_ne_bytes());
            rule[8..].copy_from_slice(&handle.as_raw_fd().to_ne_bytes());
            // SAFETY: `rule` is a valid packed `landlock_path_beneath_attr` referencing live open descriptor `handle`.
            let added = unsafe {
                libc::syscall(
                    libc::SYS_landlock_add_rule,
                    ruleset.as_raw_fd(),
                    RULE_PATH_BENEATH,
                    rule.as_ptr(),
                    0_u32,
                )
            };
            if added != 0 {
                return Err(GateFailure::new(
                    "candidate_confinement_unavailable",
                    format!(
                        "landlock_add_rule refused {}: {}",
                        grant.path.display(),
                        std::io::Error::last_os_error()
                    ),
                ));
            }
        }
        // #9608: on Landlock ABI 9+ (`RESOLVE_UNIX`), grant exact validated pathname sockets (user systemd/D-Bus) while leaving live `--home/daemon.sock` denied.
        if (handled_fs & RESOLVE_UNIX) != 0 {
            for sock in &policy.unix_sockets {
                let handle = match OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_PATH | libc::O_CLOEXEC | libc::O_NOFOLLOW)
                    .open(&sock.path)
                {
                    Ok(handle) => handle,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => {
                        return Err(GateFailure::new(
                            "candidate_confinement_unavailable",
                            format!(
                                "cannot open Landlock socket grant {}: {error}",
                                sock.path.display()
                            ),
                        ));
                    }
                };
                validate_landlock_socket_grant_handle(
                    &handle,
                    &sock.path,
                    live_home,
                    forbidden_socket_inodes,
                )?;
                let mut rule = [0_u8; 12];
                rule[..8].copy_from_slice(&RESOLVE_UNIX.to_ne_bytes());
                rule[8..].copy_from_slice(&handle.as_raw_fd().to_ne_bytes());
                // SAFETY: `rule` is a valid packed `landlock_path_beneath_attr` referencing live open socket descriptor `handle`.
                let added = unsafe {
                    libc::syscall(
                        libc::SYS_landlock_add_rule,
                        ruleset.as_raw_fd(),
                        RULE_PATH_BENEATH,
                        rule.as_ptr(),
                        0_u32,
                    )
                };
                if added != 0 {
                    return Err(GateFailure::new(
                        "candidate_confinement_unavailable",
                        format!(
                            "landlock_add_rule refused socket {}: {}",
                            sock.path.display(),
                            std::io::Error::last_os_error()
                        ),
                    ));
                }
            }
        }
        Ok(Self {
            ruleset: std::sync::Arc::new(ruleset),
        })
    }

    fn confine_std(&self, command: &mut Command) {
        use nix::libc;
        use std::os::fd::AsRawFd;

        let ruleset = std::sync::Arc::clone(&self.ruleset);
        // SAFETY: the `pre_exec` closure runs only async-signal-safe `prctl(PR_SET_NO_NEW_PRIVS)` and `landlock_restrict_self` syscalls on an owned open ruleset descriptor.
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::syscall(libc::SYS_landlock_restrict_self, ruleset.as_raw_fd(), 0_u32) != 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
}

#[cfg(target_os = "linux")]
fn build_candidate_fs_policy(
    ctx: &CandidateSpawnContext<'_>,
) -> Result<rsi_common::worker_fs_isolation::SessionFsPolicy, GateFailure> {
    use rsi_common::worker_fs_isolation::{FsAccess, FsGrant, SessionFsPolicy};

    let mut grants = Vec::new();
    for path in rsi_common::worker_fs_isolation::SYSTEM_RO {
        grants.push(FsGrant {
            path: PathBuf::from(path),
            access: FsAccess::Ro,
            source: "system".to_string(),
        });
    }
    for path in rsi_common::worker_fs_isolation::SYSTEM_RW_FILES {
        grants.push(FsGrant {
            path: PathBuf::from(path),
            access: FsAccess::Rw,
            source: "system".to_string(),
        });
    }
    grants.push(FsGrant {
        path: ctx.probation_bin.canonicalize().map_err(|error| {
            GateFailure::new(
                "candidate_confinement_unavailable",
                format!("cannot canonicalize probation bin for confinement: {error}"),
            )
        })?,
        access: FsAccess::Ro,
        source: "probation_bin".to_string(),
    });
    for (dir, source) in [
        (ctx.probation_home, "sandbox"),
        (ctx.probation_tmp, "tmpdir"),
        (ctx.probation_repo, "probation_scratch"),
        (ctx.probation_user_home, "probation_scratch"),
        (ctx.gate_sync, "probation_scratch"),
    ] {
        grants.push(FsGrant {
            path: dir.canonicalize().map_err(|error| {
                GateFailure::new(
                    "candidate_confinement_unavailable",
                    format!(
                        "cannot canonicalize probation scratch dir {} for confinement: {error}",
                        dir.display()
                    ),
                )
            })?,
            access: FsAccess::Rw,
            source: source.to_string(),
        });
    }
    #[cfg(target_os = "linux")]
    let mut unix_sockets = Vec::new();
    #[cfg(target_os = "linux")]
    if let Some(runtime_dir) = ctx.xdg_runtime_dir {
        // #9608: grant only validated user-systemd and user D-Bus sockets under `XDG_RUNTIME_DIR`; never grant live `--home/daemon.sock` or hard-linked aliases.
        for rel in ["systemd/private", "bus"] {
            if let Some(bound) = validate_runtime_unix_socket(
                &runtime_dir.join(rel),
                runtime_dir,
                ctx.live_socket_inodes,
            ) {
                unix_sockets.push(rsi_common::worker_fs_isolation::SocketGrant {
                    path: bound,
                    source: "system".to_string(),
                });
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let unix_sockets = Vec::new();
    Ok(SessionFsPolicy {
        grants,
        unix_sockets,
        refused: Vec::new(),
        residuals: Vec::new(),
    })
}

fn build_confined_candidate_command(
    ctx: &CandidateSpawnContext<'_>,
) -> Result<Command, GateFailure> {
    #[cfg(target_os = "linux")]
    {
        let policy = build_candidate_fs_policy(ctx)?;
        let fence = CandidateLandlockFence::from_policy(
            &policy,
            Some(ctx.live_home),
            ctx.live_socket_inodes,
        )?;
        let mut command = Command::new(ctx.staged_candidate);
        fence.confine_std(&mut command);
        Ok(command)
    }
    #[cfg(target_os = "macos")]
    {
        // #1643: refuse already-confined callers and omit outer sandbox-exec so candidate seedd enforces its own inner Seatbelt boundaries.
        if rsi_worker_fence::seatbelt::already_confined() {
            return Err(GateFailure::new(
                "candidate_confinement_unavailable",
                "macOS Seatbelt is already active in the caller; run seedd --probation-gate from an unconfined host shell so candidate seedd can enforce its own inner Seatbelt boundaries",
            ));
        }
        Ok(Command::new(ctx.staged_candidate))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = ctx;
        Err(GateFailure::new(
            "candidate_confinement_unavailable",
            format!(
                "mandatory OS confinement for probation candidate is unsupported on {}",
                std::env::consts::OS
            ),
        ))
    }
}

struct CandidateSpawnContext<'a> {
    staged_candidate: &'a Path,
    #[cfg(target_os = "linux")]
    probation_bin: &'a Path,
    probation_home: &'a Path,
    probation_repo: &'a Path,
    probation_user_home: &'a Path,
    probation_tmp: &'a Path,
    gate_sync: &'a Path,
    path_env: &'a std::ffi::OsStr,
    scratch_root: &'a Path,
    socket: &'a Path,
    #[cfg(target_os = "linux")]
    live_home: &'a Path,
    #[cfg(target_os = "linux")]
    live_socket_inodes: &'a [(u64, u64)],
    #[cfg(target_os = "linux")]
    xdg_runtime_dir: Option<&'a Path>,
}

struct CandidateProcess {
    child: Option<Child>,
    pgid: i32,
    stderr_path: PathBuf,
}

impl CandidateProcess {
    fn spawn(ctx: &CandidateSpawnContext<'_>, boot_label: &str) -> Result<Self, GateFailure> {
        let stdout_path = ctx
            .scratch_root
            .join(format!("candidate-{boot_label}.stdout"));
        let stderr_path = ctx
            .scratch_root
            .join(format!("candidate-{boot_label}.stderr"));
        let stdout_file = File::create(&stdout_path).map_err(|error| {
            GateFailure::new(
                "candidate_startup_failed",
                format!("cannot create candidate stdout log: {error}"),
            )
        })?;
        let stderr_file = File::create(&stderr_path).map_err(|error| {
            GateFailure::new(
                "candidate_startup_failed",
                format!("cannot create candidate stderr log: {error}"),
            )
        })?;

        // #1643: apply Linux Landlock or verify unconfined macOS Seatbelt eligibility before spawning `--candidate`.
        let mut command = build_confined_candidate_command(ctx)?;
        command
            .env_clear()
            .env("PATH", ctx.path_env)
            .env("HOME", ctx.probation_user_home)
            .env("TMPDIR", ctx.probation_tmp)
            .env(identity::ENV_HOME, ctx.probation_home)
            .arg("--home")
            .arg(ctx.probation_home)
            .current_dir(ctx.probation_home)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout_file))
            .stderr(Stdio::from(stderr_file))
            .process_group(0);
        // #9608: pass validated Linux `XDG_RUNTIME_DIR` and synthesized local `DBUS_SESSION_BUS_ADDRESS` (never ambient D-Bus addresses) so real `systemd-run --user --scope` works under the probation fence.
        #[cfg(target_os = "linux")]
        if let Some(runtime_dir) = ctx.xdg_runtime_dir {
            command.env("XDG_RUNTIME_DIR", runtime_dir);
            if let Some(bus_path) = validate_runtime_unix_socket(
                &runtime_dir.join("bus"),
                runtime_dir,
                ctx.live_socket_inodes,
            ) && let Some(bus_str) = bus_path.to_str()
                && !bus_str.contains([',', ';', '\0', '\n'])
            {
                command.env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={bus_str}"));
            }
        }
        if let Some(seam) = identity::env_var_os(identity::ENV_TEST_SEAM_BINARY) {
            command.env(identity::ENV_TEST_SEAM_BINARY, seam);
        }

        let child = command.spawn().map_err(|error| {
            GateFailure::new(
                "candidate_startup_failed",
                format!(
                    "failed to spawn staged candidate {}: {error}",
                    ctx.staged_candidate.display()
                ),
            )
        })?;
        let pgid = i32::try_from(child.id()).unwrap_or(0);
        Ok(Self {
            child: Some(child),
            pgid,
            stderr_path,
        })
    }

    fn stderr_tail(&self) -> String {
        let raw = std::fs::read_to_string(&self.stderr_path).unwrap_or_default();
        let trimmed = raw.trim();
        if trimmed.len() <= 1024 {
            trimmed.to_string()
        } else {
            let mut start = trimmed.len() - 1024;
            while !trimmed.is_char_boundary(start) && start < trimmed.len() {
                start += 1;
            }
            trimmed[start..].to_string()
        }
    }

    fn check_alive(&mut self, failure_code: &'static str) -> Result<(), GateFailure> {
        if let Some(child) = self.child.as_mut()
            && let Some(status) = child.try_wait().map_err(|error| {
                GateFailure::new(failure_code, format!("try_wait candidate failed: {error}"))
            })?
        {
            self.child = None;
            return Err(GateFailure::new(
                failure_code,
                format!(
                    "candidate exited prematurely ({status}); stderr: {}",
                    self.stderr_tail()
                ),
            ));
        }
        Ok(())
    }

    fn kill_hard(&mut self) {
        // #9604: always SIGKILL the candidate process group whenever `self.pgid > 0`, even if `self.child` was already reaped or cleared by `check_alive` or `stop_gracefully`.
        if self.pgid > 0 {
            let _ = kill(Pid::from_raw(-self.pgid), Signal::SIGKILL);
        }
        if let Some(mut child) = self.child.take() {
            if let Ok(pid) = i32::try_from(child.id()) {
                let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        if self.pgid > 0 {
            let _ = kill(Pid::from_raw(-self.pgid), Signal::SIGKILL);
        }
    }

    fn stop_gracefully(&mut self, timeout: Duration) -> Result<(), GateFailure> {
        let Some(mut child) = self.child.take() else {
            self.kill_hard();
            return Err(GateFailure::new(
                "candidate_shutdown_failed",
                "candidate already exited before operator shutdown",
            ));
        };
        let pid = i32::try_from(child.id()).map_err(|_| {
            GateFailure::new("candidate_shutdown_failed", "candidate pid out of range")
        })?;
        kill(Pid::from_raw(pid), Signal::SIGTERM).map_err(|error| {
            GateFailure::new(
                "candidate_shutdown_failed",
                format!("failed to send SIGTERM to candidate pid {pid}: {error}"),
            )
        })?;
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    // #9604: reap any surviving process-group descendants after candidate leader exits cleanly.
                    if self.pgid > 0 {
                        let _ = kill(Pid::from_raw(-self.pgid), Signal::SIGKILL);
                    }
                    let _ = kill(Pid::from_raw(-pid), Signal::SIGKILL);
                    if status.success() {
                        return Ok(());
                    }
                    return Err(GateFailure::new(
                        "candidate_shutdown_failed",
                        format!(
                            "candidate exited non-zero on SIGTERM ({status}); stderr: {}",
                            self.stderr_tail()
                        ),
                    ));
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        if self.pgid > 0 {
                            let _ = kill(Pid::from_raw(-self.pgid), Signal::SIGKILL);
                        }
                        let _ = kill(Pid::from_raw(-pid), Signal::SIGKILL);
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(GateFailure::new(
                            "candidate_shutdown_failed",
                            format!(
                                "candidate did not stop within {}s of SIGTERM; stderr: {}",
                                timeout.as_secs(),
                                self.stderr_tail()
                            ),
                        ));
                    }
                    std::thread::sleep(POLL_INTERVAL);
                }
                Err(error) => {
                    if self.pgid > 0 {
                        let _ = kill(Pid::from_raw(-self.pgid), Signal::SIGKILL);
                    }
                    let _ = kill(Pid::from_raw(-pid), Signal::SIGKILL);
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(GateFailure::new(
                        "candidate_shutdown_failed",
                        format!("error waiting for candidate shutdown: {error}"),
                    ));
                }
            }
        }
    }
}

impl Drop for CandidateProcess {
    fn drop(&mut self) {
        self.kill_hard();
    }
}

struct ProbationRpcClient {
    stream: BufReader<UnixStream>,
    next_id: i64,
    operator_key: AgentTransportBearer,
}

impl ProbationRpcClient {
    fn wait_and_connect(
        candidate: &mut CandidateProcess,
        probation_home: &Path,
        socket: &Path,
        failure_code: &'static str,
    ) -> Result<Self, GateFailure> {
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        loop {
            candidate.check_alive(failure_code)?;
            // #9604: verify the private socket and connect BEFORE reading `daemon.operator-key` so boot #2 never reads boot #1's stale rotated key.
            if operator_socket_id(probation_home, socket).is_ok()
                && let Ok(stream) = UnixStream::connect(socket)
                && let Ok(operator_key) = read_operator_key(probation_home)
            {
                let _ = stream.set_read_timeout(Some(RPC_IO_TIMEOUT));
                let _ = stream.set_write_timeout(Some(RPC_IO_TIMEOUT));
                return Ok(Self {
                    stream: BufReader::new(stream),
                    next_id: 1,
                    operator_key,
                });
            }
            if Instant::now() >= deadline {
                return Err(GateFailure::new(
                    failure_code,
                    format!(
                        "candidate did not bind private socket {} within {}s; stderr: {}",
                        socket.display(),
                        STARTUP_TIMEOUT.as_secs(),
                        candidate.stderr_tail()
                    ),
                ));
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    // #9604: enforce both a total wall-clock deadline and a 256 KiB response-line cap so a slow or unbounded candidate reply fails closed.
    fn read_bounded_line(
        &mut self,
        method: &str,
        failure_code: &'static str,
    ) -> Result<String, GateFailure> {
        let deadline = Instant::now() + RPC_IO_TIMEOUT;
        let mut buf = Vec::new();
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(GateFailure::new(
                    failure_code,
                    format!(
                        "timed out after {}s reading {method} RPC reply from candidate",
                        RPC_IO_TIMEOUT.as_secs()
                    ),
                ));
            }
            let remaining = deadline.saturating_duration_since(now);
            let _ = self.stream.get_ref().set_read_timeout(Some(remaining));
            let available = match self.stream.fill_buf() {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(GateFailure::new(
                        failure_code,
                        format!("failed reading {method} RPC reply from candidate: {error}"),
                    ));
                }
            };
            if available.is_empty() {
                if buf.is_empty() {
                    return Err(GateFailure::new(
                        failure_code,
                        format!("candidate closed socket before replying to {method}"),
                    ));
                }
                break;
            }
            if let Some(newline_pos) = available.iter().position(|&byte| byte == b'\n') {
                let take = newline_pos + 1;
                if buf.len().saturating_add(take) > MAX_RPC_RESPONSE_BYTES {
                    return Err(GateFailure::new(
                        failure_code,
                        format!("{method} RPC reply exceeded {MAX_RPC_RESPONSE_BYTES} byte limit"),
                    ));
                }
                buf.extend_from_slice(&available[..take]);
                self.stream.consume(take);
                break;
            }
            let take = available.len();
            if buf.len().saturating_add(take) > MAX_RPC_RESPONSE_BYTES {
                return Err(GateFailure::new(
                    failure_code,
                    format!("{method} RPC reply exceeded {MAX_RPC_RESPONSE_BYTES} byte limit"),
                ));
            }
            buf.extend_from_slice(available);
            self.stream.consume(take);
        }
        String::from_utf8(buf).map_err(|error| {
            GateFailure::new(
                failure_code,
                format!("non-UTF-8 JSON-RPC response for {method}: {error}"),
            )
        })
    }

    fn call(
        &mut self,
        method: &str,
        params: Value,
        failure_code: &'static str,
    ) -> Result<Value, GateFailure> {
        let id = self.next_id;
        self.next_id += 1;
        let request = RpcRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(Value::Number(id.into())),
            method: method.to_string(),
            params,
            session_token: None,
            operator_key: Some(self.operator_key.clone()),
        };
        let encoded = serde_json::to_string(&request).map_err(|error| {
            GateFailure::new(
                failure_code,
                format!("failed to serialize {method} request: {error}"),
            )
        })?;
        let writer = self.stream.get_mut();
        let _ = writer.set_write_timeout(Some(RPC_IO_TIMEOUT));
        writer
            .write_all(encoded.as_bytes())
            .and_then(|()| writer.write_all(b"\n"))
            .and_then(|()| writer.flush())
            .map_err(|error| {
                GateFailure::new(
                    failure_code,
                    format!("failed to send {method} RPC to candidate: {error}"),
                )
            })?;
        let line = self.read_bounded_line(method, failure_code)?;
        let response: RpcResponse = serde_json::from_str(&line).map_err(|error| {
            GateFailure::new(
                failure_code,
                format!("malformed JSON-RPC response for {method}: {error}"),
            )
        })?;
        if response.id != request.id {
            return Err(GateFailure::new(
                failure_code,
                format!(
                    "mismatched JSON-RPC id for {method}: expected {:?}, got {:?}",
                    request.id, response.id
                ),
            ));
        }
        if let Some(error) = response.error {
            return Err(GateFailure::new(
                failure_code,
                format!("{method} RPC error ({}): {}", error.code, error.message),
            ));
        }
        Ok(response.result.unwrap_or(Value::Null))
    }
}

// #9664: Register canonical UUID & RFC3339-nanos SQLite CHECK predicates on a scratch
// #9664: `probation_db` connection so updating `main.agent_jobs` satisfies V144/V187 CHECKs.
fn register_probation_canonical_sql_fns(conn: &rusqlite::Connection) -> Result<(), GateFailure> {
    use rusqlite::functions::FunctionFlags;
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    conn.create_scalar_function("rsi_uuid_is_canonical", 1, flags, |ctx| {
        Ok(match ctx.get_raw(0) {
            rusqlite::types::ValueRef::Null => None,
            rusqlite::types::ValueRef::Text(bytes) => {
                Some(i32::from(std::str::from_utf8(bytes).is_ok_and(|raw| {
                    raw.len() == 36
                        && Uuid::parse_str(raw).is_ok_and(|id| id.hyphenated().to_string() == raw)
                })))
            }
            _ => Some(0),
        })
    })
    .map_err(|error| {
        GateFailure::new(
            "probation_snapshot_failed",
            format!("cannot register rsi_uuid_is_canonical on probation DB: {error}"),
        )
    })?;
    conn.create_scalar_function("rsi_rfc3339_nanos_is_canonical", 1, flags, |ctx| {
        Ok(match ctx.get_raw(0) {
            rusqlite::types::ValueRef::Null => None,
            rusqlite::types::ValueRef::Text(bytes) => {
                Some(i32::from(std::str::from_utf8(bytes).is_ok_and(|raw| {
                    chrono::DateTime::parse_from_rfc3339(raw).is_ok_and(|dt| {
                        dt.with_timezone(&Utc)
                            .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
                            == raw
                    })
                })))
            }
            _ => Some(0),
        })
    })
    .map_err(|error| {
        GateFailure::new(
            "probation_snapshot_failed",
            format!("cannot register rsi_rfc3339_nanos_is_canonical on probation DB: {error}"),
        )
    })?;
    Ok(())
}

// #9661: Pause pre-existing settled sessions strictly inside the isolated scratch
// #9661: `probation_db` copy so `candidate-seedd` holds any pre-existing due wakes or
// #9664: queued mail, and settle any copied `state = 'running'` rows in `main.agent_jobs`
// #9664: (when present) to `'lost'` on the scratch DB while keeping `source_db` untouched.
fn pause_preexisting_settled_sessions_in_probation_db(
    probation_db: &Path,
) -> Result<(), GateFailure> {
    let conn = rusqlite::Connection::open(probation_db).map_err(|error| {
        GateFailure::new(
            "probation_snapshot_failed",
            format!(
                "cannot open copied probation DB {} to pause pre-existing settled sessions: {error}",
                probation_db.display()
            ),
        )
    })?;
    register_probation_canonical_sql_fns(&conn)?;
    let tx = rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)
        .map_err(|error| {
            GateFailure::new(
                "probation_snapshot_failed",
                format!("cannot begin IMMEDIATE tx on probation DB: {error}"),
            )
        })?;
    // The canary builds on scratch storage, outside the live build directory.
    tx.execute(
        "DELETE FROM main.daemon_settings WHERE key IN ('build_volume_dir', 'build_min_free_gib')",
        [],
    )
    .map_err(|error| {
        GateFailure::new(
            "probation_snapshot_failed",
            format!("cannot clear build settings in probation DB: {error}"),
        )
    })?;
    let settled_ids: Vec<String> = {
        let mut stmt = tx
            .prepare(
                "SELECT id FROM main.sessions WHERE LOWER(status) NOT IN ('starting', 'running')",
            )
            .map_err(|error| {
                GateFailure::new(
                    "probation_snapshot_failed",
                    format!("cannot query settled sessions in probation DB: {error}"),
                )
            })?;
        let mapped = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| {
                GateFailure::new(
                    "probation_snapshot_failed",
                    format!("cannot read settled sessions in probation DB: {error}"),
                )
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| {
                GateFailure::new(
                    "probation_snapshot_failed",
                    format!("cannot collect settled sessions in probation DB: {error}"),
                )
            })?;
        mapped
    };
    let now = rsid_store::store::canonical_timestamp(Utc::now());
    for sid in settled_ids {
        let key = format!("manager_operator_pause:{sid}");
        tx.execute(
            "INSERT INTO main.daemon_settings (key, value, updated_at) VALUES (?1, 'soft', ?2) \
             ON CONFLICT(key) DO UPDATE SET \
                 value = CASE WHEN value = 'false' THEN 'soft' ELSE value END, \
                 updated_at = CASE WHEN value = 'false' THEN excluded.updated_at ELSE updated_at END",
            rusqlite::params![&key, &now],
        )
        .map_err(|error| {
            GateFailure::new(
                "probation_snapshot_failed",
                format!("cannot pause settled session {sid} in probation DB: {error}"),
            )
        })?;
    }
    // #9664: If `main.agent_jobs` exists on the copied scratch DB, settle any copied `running`
    // #9664: rows to `'lost'` without ever creating `main.agent_jobs` or touching `source_db`.
    let has_agent_jobs: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type = 'table' AND name = 'agent_jobs')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| {
            GateFailure::new(
                "probation_snapshot_failed",
                format!("cannot inspect agent_jobs in probation DB: {error}"),
            )
        })?;
    if has_agent_jobs {
        let cols: std::collections::HashSet<String> = {
            let mut stmt = tx
                .prepare("PRAGMA main.table_info('agent_jobs')")
                .map_err(|error| {
                    GateFailure::new(
                        "probation_snapshot_failed",
                        format!("cannot inspect agent_jobs columns in probation DB: {error}"),
                    )
                })?;
            let mapped = stmt
                .query_map([], |row| row.get::<_, String>(1))
                .map_err(|error| {
                    GateFailure::new(
                        "probation_snapshot_failed",
                        format!("cannot read agent_jobs columns in probation DB: {error}"),
                    )
                })?
                .collect::<rusqlite::Result<std::collections::HashSet<_>>>()
                .map_err(|error| {
                    GateFailure::new(
                        "probation_snapshot_failed",
                        format!("cannot collect agent_jobs columns in probation DB: {error}"),
                    )
                })?;
            mapped
        };
        let mut set_parts = vec!["state = 'lost'".to_string()];
        let mut vals: Vec<rusqlite::types::Value> = Vec::new();
        if cols.contains("result_json") {
            set_parts.push(format!("result_json = ?{}", vals.len() + 1));
            vals.push(r#"{"reason":"probation_snapshot"}"#.to_string().into());
        }
        if cols.contains("finished_at") {
            set_parts.push(format!("finished_at = ?{}", vals.len() + 1));
            vals.push(now.clone().into());
        }
        if cols.contains("row_version") {
            set_parts.push("row_version = row_version + 1".to_string());
        }
        let sql = format!(
            "UPDATE main.agent_jobs SET {} WHERE state = 'running'",
            set_parts.join(", ")
        );
        tx.execute(&sql, rusqlite::params_from_iter(vals))
            .map_err(|error| {
                GateFailure::new(
                    "probation_snapshot_failed",
                    format!("cannot settle copied running agent_jobs in probation DB: {error}"),
                )
            })?;
    }
    tx.commit().map_err(|error| {
        GateFailure::new(
            "probation_snapshot_failed",
            format!("cannot commit probation DB pause transaction: {error}"),
        )
    })?;
    Ok(())
}

fn prepare_probation_database(
    bound_home: &Path,
    scratch_root: &Path,
    probation_db: &Path,
    source_before: Option<&SourceDbFingerprint>,
) -> Result<(String, SeedProbationSnapshot), GateFailure> {
    let source_db = bound_home.join(identity::DB_FILENAME);
    if let Some(before) = source_before {
        let snapshot =
            snapshot_seed_db_for_probation(&source_db, probation_db).map_err(|error| {
                GateFailure::new(
                    probation_error_code(&error).unwrap_or("probation_snapshot_failed"),
                    error.to_string(),
                )
            })?;
        let after_snap = capture_source_db_fingerprint(&source_db).map_err(|error| {
            GateFailure::new(
                "source_db_mutated",
                format!("cannot re-verify source DB after snapshot: {error}"),
            )
        })?;
        if after_snap != *before {
            return Err(GateFailure::new(
                "source_db_mutated",
                "source seed.db or -wal/-shm changed during probation snapshot",
            ));
        }
        pause_preexisting_settled_sessions_in_probation_db(probation_db)?;
        return Ok(("copied_from_home".to_string(), snapshot));
    }

    let init_dir = scratch_root.join("init");
    create_private_dir(&init_dir)?;
    let init_db = init_dir.join(identity::DB_FILENAME);
    {
        let _store = Store::open_seed(&init_db).map_err(|err| {
            GateFailure::new(
                "probation_snapshot_failed",
                format!("failed to initialize clean baseline seed.db: {err}"),
            )
        })?;
    }
    let snapshot = snapshot_seed_db_for_probation(&init_db, probation_db).map_err(|err| {
        GateFailure::new(
            probation_error_code(&err).unwrap_or("probation_snapshot_failed"),
            err.to_string(),
        )
    })?;
    Ok(("initialized_clean_baseline".to_string(), snapshot))
}

// #9604: release the held stand-in strictly via gate-owned `<scratch_root>/gate-sync/release` (`O_NOFOLLOW`), never touching untrusted `sandbox_root` or signaling a PID file.
fn release_held_standin(gate_sync: &Path) {
    let release_path = gate_sync.join("release");
    let exited_path = gate_sync.join("exited");
    if let Ok(mut file) = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC)
        .open(&release_path)
    {
        let _ = file.write_all(b"release\n");
        let _ = file.flush();
    }
    let deadline = Instant::now() + RELEASE_TIMEOUT;
    while Instant::now() < deadline {
        if std::fs::symlink_metadata(&exited_path).is_ok_and(|meta| meta.is_file()) {
            break;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    // #9604: brief settle pause so OS process teardown finishes before boot #2 starts.
    std::thread::sleep(POLL_INTERVAL);
}

fn run_boot1_startup_and_turn(
    ctx: &CandidateSpawnContext<'_>,
    receipt: &mut SeedProbationReceiptV1,
) -> Result<Uuid, GateFailure> {
    let mut boot1 = CandidateProcess::spawn(ctx, "boot1")?;
    let mut client = ProbationRpcClient::wait_and_connect(
        &mut boot1,
        ctx.probation_home,
        ctx.socket,
        "candidate_startup_failed",
    )?;
    let health = client.call("GetHealthStatus", Value::Null, "candidate_startup_failed")?;
    if !health.is_object() {
        return Err(GateFailure::new(
            "candidate_startup_failed",
            format!("GetHealthStatus returned non-object payload: {health}"),
        ));
    }
    let info = client.call("GetDaemonInfo", json!({}), "candidate_startup_failed")?;
    receipt.candidate_schema_version = info.get("schema_version").and_then(Value::as_i64);
    receipt.startup_ok = true;

    let canary_session_id =
        run_canary_working_turn(&mut boot1, &mut client, ctx.probation_repo, receipt)?;
    start_and_wait_held_turn(&mut boot1, &mut client, canary_session_id)?;

    drop(client);
    boot1.kill_hard();
    Ok(canary_session_id)
}

fn run_canary_working_turn(
    boot1: &mut CandidateProcess,
    client: &mut ProbationRpcClient,
    probation_repo: &Path,
    receipt: &mut SeedProbationReceiptV1,
) -> Result<Uuid, GateFailure> {
    let launch_res = client
        .call(
            "LaunchSession",
            json!({
                "query": "SEED_PROBATION_CANARY_TURN",
                "working_dir": probation_repo,
                "provider": "Claude",
                "model": "claude-opus-4-6",
                "effort": "low",
                "tags": ["seed-probation-canary"],
            }),
            "candidate_turn_failed",
        )
        .map_err(|mut failure| {
            let tail = boot1.stderr_tail();
            if !tail.is_empty() {
                failure.detail.push_str("; stderr: ");
                failure.detail.push_str(&tail);
            }
            failure
        })?;
    let session_id_str = launch_res
        .get("session_id")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            GateFailure::new(
                "candidate_turn_failed",
                format!("LaunchSession response missing session_id: {launch_res}"),
            )
        })?;
    let canary_session_id = Uuid::parse_str(session_id_str).map_err(|error| {
        GateFailure::new(
            "candidate_turn_failed",
            format!("LaunchSession returned invalid session_id {session_id_str:?}: {error}"),
        )
    })?;
    receipt.canary_session_id = Some(canary_session_id);

    let turn_deadline = Instant::now() + TURN_TIMEOUT;
    loop {
        boot1.check_alive("candidate_turn_failed")?;
        let sess = client.call(
            "GetSession",
            json!({ "session_id": canary_session_id }),
            "candidate_turn_failed",
        )?;
        match sess.get("status").and_then(Value::as_str) {
            Some("Completed") => break,
            Some(other @ ("Failed" | "Interrupted" | "Archived" | "Deleted")) => {
                return Err(GateFailure::new(
                    "candidate_turn_failed",
                    format!("canary session ended unexpectedly with status {other}"),
                ));
            }
            _ => {}
        }
        if Instant::now() >= turn_deadline {
            return Err(GateFailure::new(
                "candidate_turn_failed",
                format!(
                    "canary session did not complete within {}s; stderr: {}",
                    TURN_TIMEOUT.as_secs(),
                    boot1.stderr_tail()
                ),
            ));
        }
        std::thread::sleep(POLL_INTERVAL);
    }

    let events = client.call(
        "GetConversation",
        json!({ "session_id": canary_session_id }),
        "candidate_turn_failed",
    )?;
    let reply_seen = events.as_array().is_some_and(|list| {
        list.iter().any(|ev| {
            ev.get("content")
                .and_then(Value::as_str)
                .is_some_and(|c| c.contains("SEED_PROBATION_CANARY_REPLY: ok"))
        })
    });
    if !reply_seen {
        return Err(GateFailure::new(
            "candidate_turn_failed",
            "canary session completed without persisting stand-in assistant reply",
        ));
    }
    receipt.working_turn_ok = true;
    Ok(canary_session_id)
}

fn start_and_wait_held_turn(
    boot1: &mut CandidateProcess,
    client: &mut ProbationRpcClient,
    canary_session_id: Uuid,
) -> Result<(), GateFailure> {
    let _ = client.call(
        "ContinueSession",
        json!({
            "session_id": canary_session_id,
            "query": "SEED_PROBATION_CANARY_HOLD",
        }),
        "candidate_recovery_failed",
    )?;
    let hold_deadline = Instant::now() + HOLD_TIMEOUT;
    loop {
        boot1.check_alive("candidate_recovery_failed")?;
        let sess = client.call(
            "GetSession",
            json!({ "session_id": canary_session_id }),
            "candidate_recovery_failed",
        )?;
        let is_running = sess.get("status").and_then(Value::as_str) == Some("Running");
        let conv = client.call(
            "GetConversation",
            json!({ "session_id": canary_session_id }),
            "candidate_recovery_failed",
        )?;
        let holding_seen = conv.as_array().is_some_and(|list| {
            list.iter().any(|ev| {
                ev.get("content")
                    .and_then(Value::as_str)
                    .is_some_and(|c| c.contains("SEED_PROBATION_CANARY_HOLDING"))
            })
        });
        if is_running && holding_seen {
            return Ok(());
        }
        if Instant::now() >= hold_deadline {
            return Err(GateFailure::new(
                "candidate_recovery_failed",
                format!(
                    "held recovery turn did not reach Running state within {}s",
                    HOLD_TIMEOUT.as_secs()
                ),
            ));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn run_boot2_recovery_and_shutdown(
    ctx: &CandidateSpawnContext<'_>,
    canary_session_id: Uuid,
    receipt: &mut SeedProbationReceiptV1,
) -> Result<(), GateFailure> {
    release_held_standin(ctx.gate_sync);

    let mut boot2 = CandidateProcess::spawn(ctx, "boot2")?;
    let mut client2 = ProbationRpcClient::wait_and_connect(
        &mut boot2,
        ctx.probation_home,
        ctx.socket,
        "candidate_recovery_failed",
    )?;
    let health2 = client2.call("GetHealthStatus", Value::Null, "candidate_recovery_failed")?;
    let canary_id_str = canary_session_id.to_string();
    let preserved_contains_canary = health2
        .get("startup_recovery_preserved_sessions")
        .and_then(Value::as_array)
        .is_some_and(|list| {
            list.iter().any(|entry| {
                entry.get("session_id").and_then(Value::as_str) == Some(canary_id_str.as_str())
            })
        });
    if preserved_contains_canary {
        return Err(GateFailure::new(
            "candidate_recovery_failed",
            "canary session remained preserved instead of reconciling after restart",
        ));
    }
    let recovered = client2.call(
        "GetSession",
        json!({ "session_id": canary_session_id }),
        "candidate_recovery_failed",
    )?;
    if recovered.get("status").and_then(Value::as_str) != Some("Interrupted") {
        return Err(GateFailure::new(
            "candidate_recovery_failed",
            format!(
                "expected canary session status Interrupted after restart recovery, got {:?}",
                recovered.get("status")
            ),
        ));
    }
    let conv_after = client2.call(
        "GetConversation",
        json!({ "session_id": canary_session_id }),
        "candidate_recovery_failed",
    )?;
    let history_intact = conv_after.as_array().is_some_and(|list| {
        list.iter().any(|ev| {
            ev.get("content")
                .and_then(Value::as_str)
                .is_some_and(|c| c.contains("SEED_PROBATION_CANARY_REPLY: ok"))
        })
    });
    if !history_intact {
        return Err(GateFailure::new(
            "candidate_recovery_failed",
            "canary session Turn 1 history missing after restart recovery",
        ));
    }
    receipt.restart_recovery_ok = true;

    drop(client2);
    boot2.stop_gracefully(SHUTDOWN_TIMEOUT)?;
    if std::fs::symlink_metadata(ctx.socket).is_ok() {
        return Err(GateFailure::new(
            "candidate_shutdown_failed",
            format!(
                "candidate left socket {} behind after clean SIGTERM exit",
                ctx.socket.display()
            ),
        ));
    }
    receipt.operator_shutdown_ok = true;
    Ok(())
}

/// #9604: Execute `seedd --probation-gate --candidate <path> [--home <dir>]`, printing `SeedProbationReceiptV1` JSON and returning exit `0` only when all checks pass.
pub fn run(bound: &identity::Bound, candidate_arg: &Path) -> ExitCode {
    let mut receipt = SeedProbationReceiptV1 {
        schema: RECEIPT_SCHEMA_V1.to_string(),
        passed: false,
        failure_code: None,
        failure_detail: None,
        known_good_build_sha: BUILD_SHA.to_string(),
        candidate_path: candidate_arg.display().to_string(),
        candidate_sha256: String::new(),
        bound_home: bound.home.display().to_string(),
        source_db_mode: "unknown".to_string(),
        source_db_untouched: false,
        startup_ok: false,
        working_turn_ok: false,
        restart_recovery_ok: false,
        operator_shutdown_ok: false,
        backward_compatibility_ok: false,
        canary_session_id: None,
        candidate_schema_version: None,
        compatibility_report: None,
    };

    // #9604: capture baseline live `seed.db` (+ `-wal` + `-shm`) fingerprint up front so even early failures verify the live home remained 100% untouched.
    let source_db_path = bound.home.join(identity::DB_FILENAME);
    let source_before_res: Result<Option<SourceDbFingerprint>, GateFailure> =
        match std::fs::symlink_metadata(&source_db_path) {
            Ok(_) => capture_source_db_fingerprint(&source_db_path)
                .map(Some)
                .map_err(|error| {
                    GateFailure::new(
                        probation_error_code(&error).unwrap_or("probation_snapshot_failed"),
                        error.to_string(),
                    )
                }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(GateFailure::new(
                "probation_snapshot_failed",
                format!("cannot inspect {}: {error}", source_db_path.display()),
            )),
        };

    // #1643: capture baseline live-home directory entry fingerprint up front so any entry creation, removal, or metadata change fails closed.
    let home_before_res: Result<Option<LiveHomeDirFingerprint>, GateFailure> =
        capture_live_home_fingerprint(&bound.home).map_err(|error| {
            GateFailure::new(
                "probation_snapshot_failed",
                format!(
                    "cannot fingerprint live home {}: {error}",
                    bound.home.display()
                ),
            )
        });

    let (baseline_captured, source_before, home_before, outcome): (
        bool,
        Option<SourceDbFingerprint>,
        Option<Option<LiveHomeDirFingerprint>>,
        Result<(), GateFailure>,
    ) = match (source_before_res, home_before_res) {
        (Err(failure), _) => (false, None, None, Err(failure)),
        (Ok(before), Err(failure)) => (false, before, None, Err(failure)),
        (Ok(before), Ok(home_before)) => {
            let res = (|| {
                let scratch = create_probation_scratch()?;
                let probation_home = scratch.path().join("home");
                let probation_bin = scratch.path().join("bin");
                let probation_repo_dir = scratch.path().join("repo");
                let probation_user_home = scratch.path().join("u");
                let probation_tmp = scratch.path().join("tmp");
                let gate_sync = scratch.path().join("gate-sync");
                create_private_dir(&probation_home)?;
                create_private_dir(&probation_bin)?;
                create_private_dir(&probation_user_home)?;
                create_private_dir(&probation_tmp)?;
                create_private_dir(&gate_sync)?;

                // #9604: stage immutable `0500` copies of `--candidate`, any present sibling helpers, and stand-in `claude` into `<scratch_root>/bin`, then lock `<scratch_root>/bin` to `0500` (restored to `0700` on teardown before scratch removal).
                let (candidate_path, staged_candidate, candidate_sha256) =
                    stage_candidate_executable(candidate_arg, &probation_bin)?;
                receipt.candidate_path = candidate_path.display().to_string();
                receipt.candidate_sha256 = candidate_sha256;
                stage_candidate_sibling_helpers(&candidate_path, &probation_bin)?;
                install_standin_claude(&probation_bin, &gate_sync)?;
                let _bin_lock = lock_bin_dir_readonly(&probation_bin)?;

                write_decoy_provider_login(&probation_user_home)?;
                let path_env = build_candidate_path_env(&probation_bin, &gate_sync);
                let probation_repo =
                    init_canary_git_repo(&probation_repo_dir, path_env.as_os_str())?;

                let probation_db = probation_home.join(identity::DB_FILENAME);
                let (source_mode, snapshot) = prepare_probation_database(
                    &bound.home,
                    scratch.path(),
                    &probation_db,
                    before.as_ref(),
                )?;
                receipt.source_db_mode = source_mode;

                #[cfg(target_os = "linux")]
                let live_socket_inodes = collect_live_home_socket_identities(&bound.home);
                #[cfg(target_os = "linux")]
                let xdg_runtime_dir =
                    resolve_validated_xdg_runtime_dir(&bound.home, &live_socket_inodes);
                let socket = probation_home.join(identity::SOCKET_FILENAME);
                let spawn_ctx = CandidateSpawnContext {
                    staged_candidate: &staged_candidate,
                    #[cfg(target_os = "linux")]
                    probation_bin: &probation_bin,
                    probation_home: &probation_home,
                    probation_repo: &probation_repo,
                    probation_user_home: &probation_user_home,
                    probation_tmp: &probation_tmp,
                    gate_sync: &gate_sync,
                    path_env: path_env.as_os_str(),
                    scratch_root: scratch.path(),
                    socket: &socket,
                    #[cfg(target_os = "linux")]
                    live_home: &bound.home,
                    #[cfg(target_os = "linux")]
                    live_socket_inodes: &live_socket_inodes,
                    #[cfg(target_os = "linux")]
                    xdg_runtime_dir: xdg_runtime_dir.as_deref(),
                };
                let canary_session_id = run_boot1_startup_and_turn(&spawn_ctx, &mut receipt)?;
                run_boot2_recovery_and_shutdown(&spawn_ctx, canary_session_id, &mut receipt)?;

                let report = verify_probation_backward_compatibility(&snapshot, &probation_db)
                    .map_err(|error| {
                        GateFailure::new(
                            probation_error_code(&error)
                                .unwrap_or("probation_known_good_reopen_failed"),
                            error.to_string(),
                        )
                    })?;
                receipt.backward_compatibility_ok = true;
                receipt.compatibility_report = Some(report);
                Ok(())
            })();
            (true, before, Some(home_before), res)
        }
    };

    // #9604: ALWAYS verify live `source_db` (+ `-wal` + `-shm`) remained 100% untouched before emitting the final receipt, even on candidate failure.
    let source_db_check: Result<(), GateFailure> = match &source_before {
        Some(before) => match capture_source_db_fingerprint(&source_db_path) {
            Ok(after) if after == *before => Ok(()),
            Ok(_) => Err(GateFailure::new(
                "source_db_mutated",
                "live source seed.db or -wal/-shm changed during probation gate",
            )),
            Err(error) => Err(GateFailure::new(
                "source_db_mutated",
                format!("cannot verify live source seed.db after probation gate: {error}"),
            )),
        },
        None => {
            if std::fs::symlink_metadata(&source_db_path).is_err() {
                Ok(())
            } else {
                Err(GateFailure::new(
                    "source_db_mutated",
                    "bound home unexpectedly gained seed.db during probation gate",
                ))
            }
        }
    };

    // #1643: ALWAYS re-verify the bound.home directory entry fingerprint alongside capture_source_db_fingerprint.
    let home_dir_check: Result<(), GateFailure> = match &home_before {
        Some(Some(before)) => match capture_live_home_fingerprint(&bound.home) {
            Ok(Some(after)) if after == *before => Ok(()),
            Ok(_) => Err(GateFailure::new(
                "source_db_mutated",
                "live bound home directory entries changed during probation gate",
            )),
            Err(error) => Err(GateFailure::new(
                "source_db_mutated",
                format!(
                    "cannot verify live bound home {} after probation gate: {error}",
                    bound.home.display()
                ),
            )),
        },
        Some(None) => match capture_live_home_fingerprint(&bound.home) {
            Ok(None) => Ok(()),
            Ok(Some(_)) => Err(GateFailure::new(
                "source_db_mutated",
                "bound home was unexpectedly created during probation gate",
            )),
            Err(error) => Err(GateFailure::new(
                "source_db_mutated",
                format!(
                    "cannot verify absent bound home {} after probation gate: {error}",
                    bound.home.display()
                ),
            )),
        },
        None => Ok(()),
    };

    let source_check: Result<(), GateFailure> = match (source_db_check, home_dir_check) {
        (Ok(()), Ok(())) => {
            receipt.source_db_untouched = true;
            Ok(())
        }
        (Err(failure), _) | (Ok(()), Err(failure)) => {
            receipt.source_db_untouched = false;
            Err(failure)
        }
    };

    match (outcome, source_check) {
        (Ok(()), Ok(())) => {
            receipt.passed = true;
        }
        (_, Err(failure)) if baseline_captured => {
            // #1643: any live-home or source-DB mutation fails closed with source_db_mutated even if candidate also exited non-zero.
            receipt.passed = false;
            receipt.failure_code = Some(failure.code.to_string());
            receipt.failure_detail = Some(failure.detail.clone());
            eprintln!(
                "seedd probation-gate: FAILED [{}]: {}",
                failure.code, failure.detail
            );
        }
        (Err(failure), _) | (Ok(()), Err(failure)) => {
            receipt.passed = false;
            receipt.failure_code = Some(failure.code.to_string());
            receipt.failure_detail = Some(failure.detail.clone());
            eprintln!(
                "seedd probation-gate: FAILED [{}]: {}",
                failure.code, failure.detail
            );
        }
    }

    match serde_json::to_string_pretty(&receipt) {
        Ok(json) => println!("{json}"),
        Err(error) => {
            eprintln!("seedd probation-gate: failed to serialize receipt: {error}");
            return ExitCode::FAILURE;
        }
    }

    if receipt.passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_home_fingerprint_detects_touch_and_added_entry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let absent = dir.path().join("absent-home");
        assert_eq!(
            capture_live_home_fingerprint(&absent).expect("absent home"),
            None
        );

        let home = dir.path().join("live-home");
        create_private_dir(&home).expect("live home");
        let seed_db = home.join(identity::DB_FILENAME);
        std::fs::write(&seed_db, b"baseline-db").expect("write seed.db");
        // #1643: include a dangling symlink to verify symlink_metadata fingerprints entries without following links.
        std::os::unix::fs::symlink(
            "/nonexistent/probation-dangling",
            home.join("dangling-link"),
        )
        .expect("create dangling symlink");

        let fp_initial = capture_live_home_fingerprint(&home)
            .expect("initial fingerprint")
            .expect("home exists");
        let fp_unchanged = capture_live_home_fingerprint(&home)
            .expect("unchanged fingerprint")
            .expect("home exists");
        assert_eq!(
            fp_initial, fp_unchanged,
            "unchanged live home must produce an identical fingerprint"
        );

        let existing_mtime = std::fs::symlink_metadata(&seed_db)
            .expect("seed.db metadata")
            .modified()
            .expect("seed.db mtime");
        OpenOptions::new()
            .write(true)
            .open(&seed_db)
            .expect("open seed.db for touch")
            .set_modified(existing_mtime + Duration::from_secs(5))
            .expect("touch seed.db mtime");
        let fp_touched = capture_live_home_fingerprint(&home)
            .expect("touched fingerprint")
            .expect("home exists");
        assert_ne!(
            fp_touched, fp_initial,
            "touching an existing entry must change the live home fingerprint"
        );
        assert_eq!(
            capture_live_home_fingerprint(&home)
                .expect("stable touched fingerprint")
                .expect("home exists"),
            fp_touched
        );

        let extra = home.join("extra-entry");
        std::fs::write(&extra, b"unexpected").expect("add entry");
        let fp_added = capture_live_home_fingerprint(&home)
            .expect("added fingerprint")
            .expect("home exists");
        assert_ne!(
            fp_added, fp_touched,
            "adding an entry must change the live home fingerprint"
        );

        std::fs::remove_file(&extra).expect("remove added entry");
        let fp_restored = capture_live_home_fingerprint(&home)
            .expect("restored fingerprint")
            .expect("home exists");
        assert_eq!(
            fp_restored.entries, fp_touched.entries,
            "removing the added entry must restore the prior entry list"
        );
        assert_eq!(
            capture_live_home_fingerprint(&home)
                .expect("stable restored fingerprint")
                .expect("home exists"),
            fp_restored
        );
    }

    #[test]
    fn live_home_fingerprint_rejects_symlinked_or_non_dir_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        let live_home = dir.path().join("live-home");
        create_private_dir(&live_home).expect("live home");
        std::fs::write(live_home.join(identity::DB_FILENAME), b"baseline-db")
            .expect("write seed.db");
        assert!(
            capture_live_home_fingerprint(&live_home)
                .expect("initial live home")
                .is_some()
        );

        // #1643: rename live_home aside and replace with a symlink; O_NOFOLLOW must fail closed with Err.
        let moved = dir.path().join("live-home.moved");
        std::fs::rename(&live_home, &moved).expect("rename live home");
        std::os::unix::fs::symlink(&moved, &live_home).expect("symlink live home");
        let err = capture_live_home_fingerprint(&live_home)
            .expect_err("symlinked live_home must fail closed");
        assert_ne!(
            err.kind(),
            std::io::ErrorKind::NotFound,
            "symlinked live_home must not be treated as absent: {err}"
        );

        let file_root = dir.path().join("not-a-dir");
        std::fs::write(&file_root, b"plain").expect("write non-dir file");
        let file_err = capture_live_home_fingerprint(&file_root)
            .expect_err("non-directory live_home must fail closed");
        assert_ne!(
            file_err.kind(),
            std::io::ErrorKind::NotFound,
            "non-directory live_home must not be treated as absent: {file_err}"
        );
    }

    #[test]
    fn live_home_fingerprint_detects_root_inode_replacement_with_identical_children() {
        let dir = tempfile::tempdir().expect("tempdir");
        let live_home = dir.path().join("live-home");
        create_private_dir(&live_home).expect("live home");
        std::fs::write(live_home.join(identity::DB_FILENAME), b"baseline-db")
            .expect("write seed.db");

        let before = capture_live_home_fingerprint(&live_home)
            .expect("before fingerprint")
            .expect("live home exists");

        // #1643: keep the old directory alive so the replacement dir gets a distinct inode holding identical child names.
        let old_home = dir.path().join("live-home.old");
        std::fs::rename(&live_home, &old_home).expect("move old live home aside");
        create_private_dir(&live_home).expect("create replacement live home");
        std::fs::write(live_home.join(identity::DB_FILENAME), b"baseline-db")
            .expect("write identical child");

        let after = capture_live_home_fingerprint(&live_home)
            .expect("after fingerprint")
            .expect("replacement live home exists");
        assert_ne!(
            (before.root_dev, before.root_ino),
            (after.root_dev, after.root_ino),
            "replacement directory must have a distinct (root_dev, root_ino)"
        );
        assert_ne!(
            before, after,
            "replacing live_home with a new directory inode must change the fingerprint"
        );
    }

    #[test]
    fn stage_candidate_sibling_helpers_copies_valid_and_rejects_unsafe() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src_dir = dir.path().join("src");
        let dst_dir = dir.path().join("dst");
        create_private_dir(&src_dir).expect("src dir");
        create_private_dir(&dst_dir).expect("dst dir");

        let candidate = src_dir.join("seedd");
        std::fs::write(&candidate, b"seedd-bytes").expect("write candidate");
        std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o755))
            .expect("chmod candidate");

        // #9608: stage an existing owner-executable sibling helper and skip an absent one.
        let shim = src_dir.join(identity::HELPER_TURN_SHIM);
        std::fs::write(&shim, b"turn-shim-bytes").expect("write shim");
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755))
            .expect("chmod shim");

        stage_candidate_sibling_helpers(&candidate, &dst_dir).expect("stage valid sibling");
        let staged_shim = dst_dir.join(identity::HELPER_TURN_SHIM);
        assert_eq!(
            std::fs::read(&staged_shim).expect("read staged"),
            b"turn-shim-bytes"
        );
        assert_eq!(
            std::fs::metadata(&staged_shim)
                .expect("meta")
                .permissions()
                .mode()
                & 0o7777,
            0o500
        );
        assert!(!dst_dir.join(identity::HELPER_AGENT_MCP).exists());

        // #9608: refuse symlinked sibling helper fail-closed.
        let dst_symlink = dir.path().join("dst-symlink");
        create_private_dir(&dst_symlink).expect("dst-symlink");
        let mcp_link = src_dir.join(identity::HELPER_AGENT_MCP);
        std::os::unix::fs::symlink(&shim, &mcp_link).expect("symlink");
        let err = stage_candidate_sibling_helpers(&candidate, &dst_symlink)
            .err()
            .expect("symlink helper must fail");
        assert_eq!(err.code, "candidate_invalid");
        std::fs::remove_file(&mcp_link).expect("remove symlink");

        // #9608: refuse group-writable sibling helper fail-closed.
        let dst_writable = dir.path().join("dst-writable");
        create_private_dir(&dst_writable).expect("dst-writable");
        std::fs::write(&mcp_link, b"mcp-bytes").expect("write mcp");
        std::fs::set_permissions(&mcp_link, std::fs::Permissions::from_mode(0o775))
            .expect("chmod writable");
        let err = stage_candidate_sibling_helpers(&candidate, &dst_writable)
            .err()
            .expect("writable helper must fail");
        assert_eq!(err.code, "candidate_invalid");

        // #9608: refuse non-owner-executable sibling helper fail-closed.
        let dst_noexec = dir.path().join("dst-noexec");
        create_private_dir(&dst_noexec).expect("dst-noexec");
        std::fs::set_permissions(&mcp_link, std::fs::Permissions::from_mode(0o644))
            .expect("chmod noexec");
        let err = stage_candidate_sibling_helpers(&candidate, &dst_noexec)
            .err()
            .expect("non-exec helper must fail");
        assert_eq!(err.code, "candidate_invalid");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_runtime_dir_socket_validation_and_landlock_rules() {
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().expect("tempdir");
        let base = dir.path().canonicalize().expect("canonical tempdir");
        let live_home = base.join("live-home");
        create_private_dir(&live_home).expect("live home");

        let runtime_dir = base.join("runtime");
        create_private_dir(&runtime_dir).expect("runtime dir");
        assert_eq!(
            validate_xdg_runtime_dir_path(&runtime_dir, &live_home),
            Some(runtime_dir.clone())
        );

        // #9608: reject live-home overlap, group-writable mode, and symlinks fail-closed.
        assert_eq!(validate_xdg_runtime_dir_path(&live_home, &live_home), None);

        let writable_dir = base.join("runtime-writable");
        std::fs::create_dir(&writable_dir).expect("writable dir");
        std::fs::set_permissions(&writable_dir, std::fs::Permissions::from_mode(0o770))
            .expect("chmod writable");
        assert_eq!(
            validate_xdg_runtime_dir_path(&writable_dir, &live_home),
            None
        );

        let link_dir = base.join("runtime-link");
        std::os::unix::fs::symlink(&runtime_dir, &link_dir).expect("symlink dir");
        assert_eq!(validate_xdg_runtime_dir_path(&link_dir, &live_home), None);

        // #9608: accept real Unix sockets inside `runtime_dir` and reject regular files or symlinks.
        let systemd_dir = runtime_dir.join("systemd");
        create_private_dir(&systemd_dir).expect("systemd dir");
        let bus_path = runtime_dir.join("bus");
        let priv_path = systemd_dir.join("private");
        let _bus_listener = UnixListener::bind(&bus_path).expect("bind bus");
        let _priv_listener = UnixListener::bind(&priv_path).expect("bind private");
        assert_eq!(
            validate_runtime_unix_socket(&bus_path, &runtime_dir, &[]),
            Some(bus_path.clone())
        );
        assert_eq!(
            validate_runtime_unix_socket(&priv_path, &runtime_dir, &[]),
            Some(priv_path.clone())
        );

        let regular_file = runtime_dir.join("not-a-socket");
        std::fs::write(&regular_file, b"plain").expect("write regular");
        assert_eq!(
            validate_runtime_unix_socket(&regular_file, &runtime_dir, &[]),
            None
        );

        let sock_link = runtime_dir.join("bus-link");
        std::os::unix::fs::symlink(&bus_path, &sock_link).expect("symlink sock");
        assert_eq!(
            validate_runtime_unix_socket(&sock_link, &runtime_dir, &[]),
            None
        );

        // #9608: bind a live-home socket, hard-link it into `runtime_dir`, and verify both `nlink != 1` and post-unlink `(dev, ino)` alias rejection.
        let live_sock = live_home.join(identity::SOCKET_FILENAME);
        let _live_listener = UnixListener::bind(&live_sock).expect("bind live socket");
        let alias = runtime_dir.join("bus-alias");
        std::fs::hard_link(&live_sock, &alias).expect("hard link live socket");
        let forbidden = collect_live_home_socket_identities(&live_home);
        assert!(!forbidden.is_empty());
        assert_eq!(
            validate_runtime_unix_socket(&alias, &runtime_dir, &forbidden),
            None
        );
        let open_opath = |p: &Path| {
            OpenOptions::new()
                .read(true)
                .custom_flags(nix::libc::O_PATH | nix::libc::O_CLOEXEC | nix::libc::O_NOFOLLOW)
                .open(p)
                .expect("open O_PATH")
        };
        let alias_handle = open_opath(&alias);
        assert!(
            validate_landlock_socket_grant_handle(
                &alias_handle,
                &alias,
                Some(&live_home),
                &forbidden
            )
            .is_err()
        );
        let alias_policy = rsi_common::worker_fs_isolation::SessionFsPolicy {
            grants: Vec::new(),
            unix_sockets: vec![rsi_common::worker_fs_isolation::SocketGrant {
                path: alias.clone(),
                source: "system".to_string(),
            }],
            refused: Vec::new(),
            residuals: Vec::new(),
        };
        if rsi_worker_fence::landlock::available()
            && rsi_common::worker_fs_isolation::unix_connect_fenced(
                rsi_worker_fence::landlock::kernel_abi(),
            )
        {
            assert!(
                CandidateLandlockFence::from_policy(&alias_policy, Some(&live_home), &forbidden)
                    .is_err()
            );
        }

        // #9608: unlink the original live-home socket so `alias` drops back to `nlink == 1`, then confirm `(dev, ino)` alias rejection still holds.
        std::fs::remove_file(&live_sock).expect("unlink live socket");
        assert_eq!(
            validate_runtime_unix_socket(&alias, &runtime_dir, &forbidden),
            None
        );
        let alias_handle_after = open_opath(&alias);
        assert!(
            validate_landlock_socket_grant_handle(
                &alias_handle_after,
                &alias,
                Some(&live_home),
                &forbidden
            )
            .is_err()
        );
        if rsi_worker_fence::landlock::available()
            && rsi_common::worker_fs_isolation::unix_connect_fenced(
                rsi_worker_fence::landlock::kernel_abi(),
            )
        {
            assert!(
                CandidateLandlockFence::from_policy(&alias_policy, Some(&live_home), &forbidden)
                    .is_err()
            );
        }

        // #9608: hard-link a non-live-home socket so `nlink == 2` and confirm rejection even with `forbidden == &[]`.
        let non_live_sock = runtime_dir.join("other-sock");
        let _non_live_listener = UnixListener::bind(&non_live_sock).expect("bind other sock");
        let non_live_hardlink = runtime_dir.join("other-sock-link");
        std::fs::hard_link(&non_live_sock, &non_live_hardlink).expect("hard link other sock");
        assert_eq!(
            validate_runtime_unix_socket(&non_live_hardlink, &runtime_dir, &[]),
            None
        );
        let non_live_handle = open_opath(&non_live_hardlink);
        assert!(
            validate_landlock_socket_grant_handle(
                &non_live_handle,
                &non_live_hardlink,
                Some(&live_home),
                &[]
            )
            .is_err()
        );

        if rsi_worker_fence::landlock::available() {
            let valid_policy = rsi_common::worker_fs_isolation::SessionFsPolicy {
                grants: Vec::new(),
                unix_sockets: vec![
                    rsi_common::worker_fs_isolation::SocketGrant {
                        path: bus_path.clone(),
                        source: "system".to_string(),
                    },
                    rsi_common::worker_fs_isolation::SocketGrant {
                        path: priv_path.clone(),
                        source: "system".to_string(),
                    },
                ],
                refused: Vec::new(),
                residuals: Vec::new(),
            };
            assert!(
                CandidateLandlockFence::from_policy(&valid_policy, Some(&live_home), &forbidden)
                    .is_ok()
            );

            if rsi_common::worker_fs_isolation::unix_connect_fenced(
                rsi_worker_fence::landlock::kernel_abi(),
            ) {
                let bad_policy = rsi_common::worker_fs_isolation::SessionFsPolicy {
                    grants: Vec::new(),
                    unix_sockets: vec![rsi_common::worker_fs_isolation::SocketGrant {
                        path: regular_file,
                        source: "system".to_string(),
                    }],
                    refused: Vec::new(),
                    residuals: Vec::new(),
                };
                assert!(
                    CandidateLandlockFence::from_policy(&bad_policy, Some(&live_home), &forbidden)
                        .is_err()
                );

                let non_live_policy = rsi_common::worker_fs_isolation::SessionFsPolicy {
                    grants: Vec::new(),
                    unix_sockets: vec![rsi_common::worker_fs_isolation::SocketGrant {
                        path: non_live_hardlink,
                        source: "system".to_string(),
                    }],
                    refused: Vec::new(),
                    residuals: Vec::new(),
                };
                assert!(
                    CandidateLandlockFence::from_policy(&non_live_policy, Some(&live_home), &[])
                        .is_err()
                );
            }
        }
    }
}
