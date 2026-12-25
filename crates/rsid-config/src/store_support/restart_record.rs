//! Watchdog crash record, its failed-probe codes and the crash-sidecar file I/O
//! (moved down from `watchdog`, which re-exports them and keeps the trip
//! constructor) so `daemon_restart_persistence` can sit in the store tree.

pub mod recovery_outcome;

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const SIDECAR_PREFIX: &str = "daemon-watchdog-restart-";
/// Most bytes a sidecar may hold; a real record is a few hundred (#5035).
const MAX_SIDECAR_BYTES: u64 = 64 * 1024;

/// A small crash record written without using the possibly wedged Store.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RestartRecord {
    pub version: u8,
    pub id: Uuid,
    pub observed_at: DateTime<Utc>,
    pub last_healthy_at: DateTime<Utc>,
    pub failed_probes: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailedProbe {
    Rpc,
    Store,
    Scheduler,
    Reconciliation,
}

impl FailedProbe {
    pub fn code(self) -> &'static str {
        match self {
            Self::Rpc => "rpc_timeout",
            Self::Store => "store_probe_timeout",
            Self::Scheduler => "scheduler_tick_stale",
            Self::Reconciliation => "reconciliation_tick_stale",
        }
    }
}

pub fn sidecar_path(data_dir: &Path, id: Uuid) -> PathBuf {
    data_dir.join(format!("{SIDECAR_PREFIX}{id}.json"))
}

/// The sidecar-named entries of `data_dir`, sorted. A missing directory holds
/// none (no watchdog could have written there); any other listing error is
/// returned.
pub fn pending_restart_record_paths(data_dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    let entries = match std::fs::read_dir(data_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(paths),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name
            .strip_prefix(SIDECAR_PREFIX)
            .and_then(|suffix| suffix.strip_suffix(".json"))
            .is_some_and(|id| Uuid::parse_str(id).is_ok())
        {
            paths.push(entry.path());
        }
    }
    paths.sort();
    Ok(paths)
}

/// Rename and sync the containing directory so a Store deadlock cannot erase
/// the reason for the next boot. The caller must hold the daemon instance lease.
pub fn write_restart_record(path: &Path, record: &RestartRecord) -> std::io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("sidecar has no parent"))?;
    if path.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "watchdog restart record already exists",
        ));
    }
    let temporary = parent.join(format!(".{SIDECAR_PREFIX}{}.tmp", record.id));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    let bytes = serde_json::to_vec(record).map_err(std::io::Error::other)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temporary, path)?;
    std::fs::File::open(parent)?.sync_all()?;
    Ok(())
}

pub fn read_restart_record(path: &Path) -> std::io::Result<Option<RestartRecord>> {
    let bytes = match read_sidecar_bytes(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    parse_restart_record(path, &bytes).map(Some)
}

/// Read a sidecar without blocking or following a link (#5035). Startup reads
/// sidecars before the watchdog runs, so a FIFO (or a device) named like one
/// would hang the daemon in `open` or `read` for good. Only a regular file is
/// opened; on Unix the open is also non-blocking and refuses a symlink, and
/// the opened file is checked again, so an entry swapped after the check is
/// still refused. At most [`MAX_SIDECAR_BYTES`] + 1 bytes are read.
fn read_sidecar_bytes(path: &Path) -> std::io::Result<Vec<u8>> {
    let not_regular = |file_type: std::fs::FileType| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "not a regular file ({}); not opened",
                file_type_name(file_type)
            ),
        )
    };
    let file_type = std::fs::symlink_metadata(path)?.file_type();
    if !file_type.is_file() {
        return Err(not_regular(file_type));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    let file_type = file.metadata()?.file_type();
    if !file_type.is_file() {
        return Err(not_regular(file_type));
    }
    let mut bytes = Vec::new();
    file.take(MAX_SIDECAR_BYTES + 1).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn file_type_name(file_type: std::fs::FileType) -> &'static str {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if file_type.is_fifo() {
            return "FIFO";
        }
        if file_type.is_socket() {
            return "socket";
        }
        if file_type.is_block_device() || file_type.is_char_device() {
            return "device";
        }
    }
    if file_type.is_dir() {
        "directory"
    } else if file_type.is_symlink() {
        "symlink"
    } else {
        "special file"
    }
}

/// Decode and validate a sidecar's bytes; an error means the content is
/// invalid, not that the file could not be read.
fn parse_restart_record(path: &Path, bytes: &[u8]) -> std::io::Result<RestartRecord> {
    if bytes.len() as u64 > MAX_SIDECAR_BYTES {
        return Err(std::io::Error::other(format!(
            "watchdog restart record larger than {MAX_SIDECAR_BYTES} bytes"
        )));
    }
    let record: RestartRecord = serde_json::from_slice(bytes).map_err(std::io::Error::other)?;
    if record.version != 1
        || path.file_name() != sidecar_path(Path::new(""), record.id).file_name()
        || record.failed_probes.is_empty()
        || record.last_healthy_at > record.observed_at
        || record.failed_probes.iter().any(|code| {
            ![
                FailedProbe::Rpc.code(),
                FailedProbe::Store.code(),
                FailedProbe::Scheduler.code(),
                FailedProbe::Reconciliation.code(),
            ]
            .contains(&code.as_str())
        })
    {
        return Err(std::io::Error::other("invalid watchdog restart record"));
    }
    Ok(record)
}

/// The restart ID a sidecar's file name carries.
fn sidecar_id(path: &Path) -> Option<Uuid> {
    let name = path.file_name()?.to_str()?;
    let id = name.strip_prefix(SIDECAR_PREFIX)?.strip_suffix(".json")?;
    Uuid::parse_str(id).ok()
}

/// A sidecar whose evidence `persist` did not commit (#4884): the file could
/// not be read (or is not a regular file, #5035), its content is corrupt,
/// invalid or over [`MAX_SIDECAR_BYTES`] (#5093), or `persist` failed. It
/// stays on disk for the next boot.
#[derive(Debug)]
pub struct UnimportedRestartSidecar {
    pub path: PathBuf,
    /// The restart ID from the file name (equal to the record's when read).
    pub id: Uuid,
    /// `None` when the file could not be read or its content is not a valid
    /// record.
    pub record: Option<RestartRecord>,
    pub error: std::io::Error,
}

/// What one pass over the crash sidecars did (#4884). Every sidecar is tried:
/// one failure never keeps a later sidecar from being imported.
#[derive(Debug, Default)]
pub struct RestartImportReport {
    /// Records `persist` committed.
    pub imported: Vec<RestartRecord>,
    /// Valid-named sidecars whose evidence was not committed.
    pub unimported: Vec<UnimportedRestartSidecar>,
    /// Unlink or directory-sync failures after a commit: the evidence is
    /// committed, only the file cleanup failed (a retry is idempotent).
    pub cleanup_errors: Vec<(PathBuf, std::io::Error)>,
}

/// Replay crash sidecars after the Store has opened. `persist` must return
/// only after its insert transaction commits; its insert must be idempotent by
/// restart ID because an unlink or directory sync can fail after that commit.
/// Invalid records remain on disk so the operator can inspect the raw bytes,
/// and are reported unimported like an unreadable one (#5093).
/// Errs only when the directory cannot be listed; every per-sidecar failure is
/// in the report, so the caller decides what an uncommitted record means.
pub fn import_restart_records_report(
    data_dir: &Path,
    mut persist: impl FnMut(&RestartRecord) -> std::io::Result<()>,
) -> std::io::Result<RestartImportReport> {
    let mut report = RestartImportReport::default();
    for path in pending_restart_record_paths(data_dir)? {
        let Some(id) = sidecar_id(&path) else {
            continue;
        };
        let bytes = match read_sidecar_bytes(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                report.unimported.push(UnimportedRestartSidecar {
                    path,
                    id,
                    record: None,
                    error,
                });
                continue;
            }
        };
        // #5093: a corrupt, invalid or oversize sidecar is evidence of a
        // watchdog trip whose time is unknown, never a file to skip: it is
        // reported unimported (no record), so the caller keeps a conservative
        // recovery decision and a degraded start, and it stays on disk.
        let record = match parse_restart_record(&path, &bytes) {
            Ok(record) => record,
            Err(error) => {
                report.unimported.push(UnimportedRestartSidecar {
                    path,
                    id,
                    record: None,
                    error,
                });
                continue;
            }
        };
        if let Err(error) = persist(&record) {
            report.unimported.push(UnimportedRestartSidecar {
                path,
                id,
                record: Some(record),
                error,
            });
            continue;
        }
        if let Err(error) = std::fs::remove_file(&path) {
            report.cleanup_errors.push((path, error));
        }
        report.imported.push(record);
    }
    if !report.imported.is_empty()
        && let Err(error) = std::fs::File::open(data_dir).and_then(|dir| dir.sync_all())
    {
        report.cleanup_errors.push((data_dir.to_path_buf(), error));
    }
    Ok(report)
}

/// [`import_restart_records_report`] as one result: every sidecar is still
/// tried, then the first per-sidecar failure is returned.
pub fn import_pending_restart_records(
    data_dir: &Path,
    persist: impl FnMut(&RestartRecord) -> std::io::Result<()>,
) -> std::io::Result<Vec<RestartRecord>> {
    let report = import_restart_records_report(data_dir, persist)?;
    if let Some(unimported) = report.unimported.into_iter().next() {
        return Err(unimported.error);
    }
    if let Some((_, error)) = report.cleanup_errors.into_iter().next() {
        return Err(error);
    }
    Ok(report.imported)
}
