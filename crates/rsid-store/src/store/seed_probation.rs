//! #9604: Online SQLite DB-copy snapshot and backward-compatibility probation verifier for `D3c` `seed-gate`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{SecondsFormat, Utc};
use rusqlite::backup::{Backup, StepResult};
use rusqlite::config::DbConfig;
use rusqlite::types::ValueRef;
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::seed_schema::{
    FORK_COPY_DB_NOT_REGULAR, FORK_COPY_DB_OPEN_ERR, FORK_COPY_OK, FORK_COPY_WAL_NOT_REGULAR,
    FORK_COPY_WAL_OPEN_ERR, ForkCopyReport, REQUIRED_SEED_TABLES, SEED_ADDITIVE_D2_OBJECTS,
    SEED_ADDITIVE_D2_TABLES, SEED_SCHEMA_BASELINE_VERSION, SEED_SCHEMA_BASELINE_VERSION_KEY,
    forked_copy_db_and_wal, open_raw_read_only_connection, open_wal_recovery_read_only_connection,
    parse_baseline_version, run_read_only_preflight, sidecar_path, sqlite_immutable_file_uri,
    validate_unix_c_path,
};
use super::{LATEST_SCHEMA_VERSION, Store};
use crate::error::{DaemonError, Result};

/// #9604: Core Seed tables checked for row-count and pre-existing row integrity across probation canary execution.
pub const CORE_SEED_PROBATION_TABLES: &[&str] = &[
    "projects",
    "sessions",
    "conversation_events",
    "seed_memory_items",
    "issues",
    "operator_todos",
];

// #9604: narrow recovery-lifecycle column exclusions permitted ONLY for pre-existing `sessions` rows whose snapshot status was `Starting` or `Running`.
const NON_TERMINAL_SESSION_RECOVERY_COLUMNS: &[&str] = &[
    "status",
    "updated_at",
    "stop_reason",
    "terminal_reason",
    "pending_question_json",
    "error_message",
    "duration_ms",
    "work_time_ms",
];

pub const ERR_PROBATION_SOURCE_INVALID: &str = "probation_source_invalid";
pub const ERR_PROBATION_DEST_INVALID: &str = "probation_dest_invalid";
pub const ERR_PROBATION_INTEGRITY_FAILED: &str = "probation_integrity_failed";
pub const ERR_PROBATION_SCHEMA_VERSION_ADVANCED: &str = "probation_schema_version_advanced";
pub const ERR_PROBATION_SCHEMA_VERSION_INVALID: &str = "probation_schema_version_invalid";
pub const ERR_PROBATION_CATALOG_INCOMPATIBLE: &str = "probation_catalog_incompatible";
pub const ERR_PROBATION_ROWS_LOST_OR_CORRUPTED: &str = "probation_rows_lost_or_corrupted";
pub const ERR_PROBATION_KNOWN_GOOD_REOPEN_FAILED: &str = "probation_known_good_reopen_failed";

const PROBATION_ERROR_CODES: &[&str] = &[
    ERR_PROBATION_SOURCE_INVALID,
    ERR_PROBATION_DEST_INVALID,
    ERR_PROBATION_INTEGRITY_FAILED,
    ERR_PROBATION_SCHEMA_VERSION_ADVANCED,
    ERR_PROBATION_SCHEMA_VERSION_INVALID,
    ERR_PROBATION_CATALOG_INCOMPATIBLE,
    ERR_PROBATION_ROWS_LOST_OR_CORRUPTED,
    ERR_PROBATION_KNOWN_GOOD_REOPEN_FAILED,
];

const BACKUP_BUSY_LIMIT: Duration = Duration::from_secs(10);
const BACKUP_BUSY_RETRY: Duration = Duration::from_millis(10);
const STAGE_COPY_MAX_ATTEMPTS: usize = 3;
const STAGE_COPY_RETRY_DELAY: Duration = Duration::from_millis(25);
const PER_ROW_DIGEST_ROW_LIMIT: u64 = 20_000;

/// #9604: Column metadata recorded from `PRAGMA table_info(<table>)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedTableColumnSpec {
    pub name: String,
    pub col_type: String,
    pub notnull: i64,
    pub default_value: Option<String>,
    pub pk: i64,
}

/// #9604: Pre-existing row summary captured for one core Seed table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedTablePreexistingState {
    pub present: bool,
    pub row_count: u64,
    pub max_rowid: i64,
    pub preexisting_digest: String,
    #[serde(default)]
    pub baseline_columns: Vec<String>,
    #[serde(default)]
    pub non_terminal_session_ids: BTreeSet<String>,
    #[serde(skip)]
    row_digests: Option<BTreeMap<String, String>>,
}

/// #9604: Point-in-time snapshot baseline recorded when copying `source_db` for isolated candidate probation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedProbationSnapshot {
    pub baseline_user_version: i32,
    pub baseline_seed_version: i32,
    pub catalog_fingerprint: String,
    pub table_columns: BTreeMap<String, Vec<SeedTableColumnSpec>>,
    pub triggers: BTreeMap<String, String>,
    pub core_table_row_counts: BTreeMap<String, u64>,
    pub core_table_states: BTreeMap<String, SeedTablePreexistingState>,
}

/// #9604: Verification report proving `post_canary_db` remains backward-compatible with the known-good `seedd` binary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedProbationCompatibilityReport {
    pub integrity_ok: bool,
    pub foreign_key_violations: u64,
    pub baseline_user_version: i32,
    pub post_canary_user_version: i32,
    pub baseline_seed_version: i32,
    pub post_canary_seed_version: i32,
    pub baseline_catalog_fingerprint: String,
    pub post_canary_catalog_fingerprint: String,
    pub baseline_row_counts: BTreeMap<String, u64>,
    pub post_canary_row_counts: BTreeMap<String, u64>,
    pub required_tables_intact: bool,
    pub required_triggers_intact: bool,
    pub preexisting_rows_intact: bool,
    pub known_good_reopen_ok: bool,
    pub rollback_probe_tx_ok: bool,
}

/// #9604: Exact inode, mtime, size, and SHA-256 identity of one regular file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStatFingerprint {
    pub dev: u64,
    pub ino: u64,
    pub len: u64,
    pub mtime_secs: i64,
    pub mtime_nanos: i64,
    pub sha256: String,
}

/// #9604: `lstat`-only identity of a volatile `-shm` sidecar captured without opening or closing any file descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidecarStatFingerprint {
    pub dev: u64,
    pub ino: u64,
    pub len: u64,
    pub mtime_secs: i64,
    pub mtime_nanos: i64,
}

/// #9604: Immutability fingerprint of a live `seed.db` and its optional `-wal` and `-shm` sidecars.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceDbFingerprint {
    pub db: FileStatFingerprint,
    pub wal: Option<FileStatFingerprint>,
    pub shm: Option<SidecarStatFingerprint>,
}

fn probation_error(code: &'static str, detail: impl std::fmt::Display) -> DaemonError {
    DaemonError::Store(format!("{code}: {detail}"))
}

/// #9604: Extract the stable `probation_*` error code from a `DaemonError`, if present.
#[must_use]
pub fn probation_error_code(error: &DaemonError) -> Option<&'static str> {
    let text = error.to_string();
    PROBATION_ERROR_CODES
        .iter()
        .copied()
        .find(|code| text.contains(code))
}

fn stat_open_file(
    file: &File,
    path: &Path,
    code: &'static str,
) -> Result<(u64, u64, u64, i64, i64)> {
    let meta = file.metadata().map_err(|error| {
        probation_error(code, format!("cannot stat {}: {error}", path.display()))
    })?;
    if !meta.is_file() {
        return Err(probation_error(
            code,
            format!("{} is not a regular file", path.display()),
        ));
    }
    #[cfg(unix)]
    let (dev, ino, mtime_secs, mtime_nanos) = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino(), meta.mtime(), meta.mtime_nsec())
    };
    #[cfg(not(unix))]
    let (dev, ino, mtime_secs, mtime_nanos) = (0_u64, 0_u64, 0_i64, 0_i64);
    Ok((dev, ino, meta.len(), mtime_secs, mtime_nanos))
}

fn hash_staged_file(file: &mut File, code: &'static str, path: &Path) -> Result<String> {
    file.seek(SeekFrom::Start(0)).map_err(|error| {
        probation_error(code, format!("cannot seek {}: {error}", path.display()))
    })?;
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buf).map_err(|error| {
            probation_error(code, format!("cannot read {}: {error}", path.display()))
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

// #9604: inspect `-shm` strictly via `symlink_metadata` (`lstat`), never calling `open()` or `close()`, so same-process SQLite `fcntl` advisory locks are preserved.
fn capture_optional_shm_stat(shm_path: &Path) -> Result<Option<SidecarStatFingerprint>> {
    validate_unix_c_path(shm_path)?;
    match std::fs::symlink_metadata(shm_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(probation_error(
                    ERR_PROBATION_SOURCE_INVALID,
                    format!(
                        "database sidecar {} is not a regular file",
                        shm_path.display()
                    ),
                ));
            }
            #[cfg(unix)]
            let (dev, ino, mtime_secs, mtime_nanos) = {
                use std::os::unix::fs::MetadataExt;
                (meta.dev(), meta.ino(), meta.mtime(), meta.mtime_nsec())
            };
            #[cfg(not(unix))]
            let (dev, ino, mtime_secs, mtime_nanos) = (0_u64, 0_u64, 0_i64, 0_i64);
            Ok(Some(SidecarStatFingerprint {
                dev,
                ino,
                len: meta.len(),
                mtime_secs,
                mtime_nanos,
            }))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(probation_error(
            ERR_PROBATION_SOURCE_INVALID,
            format!("cannot inspect {}: {error}", shm_path.display()),
        )),
    }
}

fn check_regular_path_lstat(path: &Path, optional: bool, code: &'static str) -> Result<()> {
    validate_unix_c_path(path)?;
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(probation_error(
                    code,
                    format!("{} is not a regular file", path.display()),
                ));
            }
            Ok(())
        }
        Err(error) if optional && error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(probation_error(
            code,
            format!("cannot inspect {}: {error}", path.display()),
        )),
    }
}

fn map_fork_copy_error(report: &ForkCopyReport, source_db: &Path, wal_path: &Path) -> Result<()> {
    match report.err_kind {
        FORK_COPY_OK => Ok(()),
        FORK_COPY_DB_OPEN_ERR => Err(probation_error(
            ERR_PROBATION_SOURCE_INVALID,
            format!(
                "cannot open regular file {} without following symlinks: {}",
                source_db.display(),
                std::io::Error::from_raw_os_error(report.errno)
            ),
        )),
        FORK_COPY_DB_NOT_REGULAR => Err(probation_error(
            ERR_PROBATION_SOURCE_INVALID,
            format!("{} is not a regular file", source_db.display()),
        )),
        FORK_COPY_WAL_OPEN_ERR => Err(probation_error(
            ERR_PROBATION_SOURCE_INVALID,
            format!(
                "cannot open database sidecar {} without following symlinks: {}",
                wal_path.display(),
                std::io::Error::from_raw_os_error(report.errno)
            ),
        )),
        FORK_COPY_WAL_NOT_REGULAR => Err(probation_error(
            ERR_PROBATION_SOURCE_INVALID,
            format!(
                "database sidecar {} is not a regular file",
                wal_path.display()
            ),
        )),
        _ => Err(probation_error(
            ERR_PROBATION_SOURCE_INVALID,
            format!(
                "failed lock-preserving copy of {}: {}",
                source_db.display(),
                std::io::Error::from_raw_os_error(report.errno)
            ),
        )),
    }
}

fn create_private_stage_dir(parent: Option<&Path>) -> Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(".seed-prob-stage-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let res = match parent {
        Some(dir) => builder.tempdir_in(dir),
        None => builder.tempdir(),
    };
    res.map_err(|error| {
        probation_error(
            ERR_PROBATION_DEST_INVALID,
            format!("cannot create private staging directory: {error}"),
        )
    })
}

fn stage_via_forked_copy(
    source_db: &Path,
    stage_parent: Option<&Path>,
    dest_identity: Option<(u64, u64)>,
) -> Result<(tempfile::TempDir, PathBuf, bool, SourceDbFingerprint)> {
    validate_unix_c_path(source_db)?;
    let wal_path = sidecar_path(source_db, "-wal");
    let shm_path = sidecar_path(source_db, "-shm");
    validate_unix_c_path(&wal_path)?;

    for attempt in 1..=STAGE_COPY_MAX_ATTEMPTS {
        let shm_before = capture_optional_shm_stat(&shm_path)?;
        let stage_dir = create_private_stage_dir(stage_parent)?;
        let staged_db = stage_dir.path().join("seed.db");
        let staged_wal = sidecar_path(&staged_db, "-wal");
        let mut out_db = create_private_dest_file(&staged_db)?;
        let mut out_wal = create_private_dest_file(&staged_wal)?;

        // #9604: isolate `open`/`read`/`close` of `source_db` and `-wal` inside a forked child so parent POSIX `fcntl` advisory locks stay intact.
        let report = forked_copy_db_and_wal(source_db, &wal_path, &out_db, &out_wal, true)
            .map_err(|err| probation_error(ERR_PROBATION_SOURCE_INVALID, err))?;
        map_fork_copy_error(&report, source_db, &wal_path)?;

        #[cfg(unix)]
        if let Some(dest_id) = dest_identity
            && (report.db.dev, report.db.ino) == dest_id
        {
            return Err(probation_error(
                ERR_PROBATION_DEST_INVALID,
                "probation destination must not alias source database",
            ));
        }
        #[cfg(not(unix))]
        let _ = dest_identity;

        let db_sha = hash_staged_file(&mut out_db, ERR_PROBATION_DEST_INVALID, &staged_db)?;
        drop(out_db);

        let wal_staged = report.wal.present != 0;
        let wal_fp = if wal_staged {
            let wal_sha = hash_staged_file(&mut out_wal, ERR_PROBATION_DEST_INVALID, &staged_wal)?;
            drop(out_wal);
            Some(FileStatFingerprint {
                dev: report.wal.dev,
                ino: report.wal.ino,
                len: report.wal.len,
                mtime_secs: report.wal.mtime_secs,
                mtime_nanos: report.wal.mtime_nanos,
                sha256: wal_sha,
            })
        } else {
            drop(out_wal);
            let _ = std::fs::remove_file(&staged_wal);
            None
        };

        let shm_after = capture_optional_shm_stat(&shm_path)?;
        let shm_stable = shm_before == shm_after;
        if report.db.stable != 0 && report.wal.stable != 0 && shm_stable {
            return Ok((
                stage_dir,
                staged_db,
                wal_staged,
                SourceDbFingerprint {
                    db: FileStatFingerprint {
                        dev: report.db.dev,
                        ino: report.db.ino,
                        len: report.db.len,
                        mtime_secs: report.db.mtime_secs,
                        mtime_nanos: report.db.mtime_nanos,
                        sha256: db_sha,
                    },
                    wal: wal_fp,
                    shm: shm_before,
                },
            ));
        }
        if attempt < STAGE_COPY_MAX_ATTEMPTS {
            std::thread::sleep(STAGE_COPY_RETRY_DELAY);
        }
    }

    Err(probation_error(
        ERR_PROBATION_SOURCE_INVALID,
        format!(
            "source database {} changed concurrently across {STAGE_COPY_MAX_ATTEMPTS} staging attempts",
            source_db.display()
        ),
    ))
}

/// #9604: Capture exact inode, mtime, size, and SHA-256 fingerprints of `source_db` and `-wal` via forked copy plus `lstat`-only `-shm` without opening source fds in the parent process.
pub fn capture_source_db_fingerprint(source_db: &Path) -> Result<SourceDbFingerprint> {
    let (_stage_dir, _staged_db, _wal_staged, fp) = stage_via_forked_copy(source_db, None, None)?;
    Ok(fp)
}

fn ensure_private_dest_dir(dest_dir: &Path) -> Result<()> {
    match std::fs::symlink_metadata(dest_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(probation_error(
                    ERR_PROBATION_DEST_INVALID,
                    format!(
                        "probation destination parent {} is not a real directory",
                        dest_dir.display()
                    ),
                ));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = meta.permissions().mode() & 0o777;
                if mode & 0o077 != 0 {
                    return Err(probation_error(
                        ERR_PROBATION_DEST_INVALID,
                        format!(
                            "probation scratch directory {} has loose permissions {mode:#o}; expected owner-only 0700",
                            dest_dir.display()
                        ),
                    ));
                }
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            rsid_core::private_state::create_private_dir_all(dest_dir).map_err(|err| {
                probation_error(
                    ERR_PROBATION_DEST_INVALID,
                    format!(
                        "cannot create private probation directory {}: {err}",
                        dest_dir.display()
                    ),
                )
            })?;
            Ok(())
        }
        Err(error) => Err(probation_error(
            ERR_PROBATION_DEST_INVALID,
            format!(
                "cannot inspect destination directory {}: {error}",
                dest_dir.display()
            ),
        )),
    }
}

fn create_private_dest_file(dest_db: &Path) -> Result<File> {
    validate_unix_c_path(dest_db)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC);
    }
    options.open(dest_db).map_err(|error| {
        probation_error(
            ERR_PROBATION_DEST_INVALID,
            format!(
                "cannot create exclusive 0600 probation copy {}: {error}",
                dest_db.display()
            ),
        )
    })
}

struct PartialDestCleanup {
    dest_db: PathBuf,
    armed: bool,
}

impl PartialDestCleanup {
    fn new(dest_db: &Path) -> Self {
        Self {
            dest_db: dest_db.to_path_buf(),
            armed: true,
        }
    }

    const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PartialDestCleanup {
    fn drop(&mut self) {
        if self.armed {
            for suffix in ["", "-wal", "-shm", "-journal"] {
                let _ = std::fs::remove_file(sidecar_path(&self.dest_db, suffix));
            }
        }
    }
}

fn backup_connection_to_dest(src_conn: &Connection, dest_db: &Path) -> Result<()> {
    let mut dest_conn = Connection::open_with_flags(
        dest_db,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    Store::register_sql_functions(&dest_conn)?;
    {
        let backup = Backup::new(src_conn, &mut dest_conn)?;
        let mut busy_since: Option<Instant> = None;
        loop {
            match backup.step(-1)? {
                StepResult::Done => break,
                StepResult::More => busy_since = None,
                StepResult::Busy | StepResult::Locked => {
                    let since = *busy_since.get_or_insert_with(Instant::now);
                    if since.elapsed() > BACKUP_BUSY_LIMIT {
                        return Err(probation_error(
                            ERR_PROBATION_SOURCE_INVALID,
                            "online SQLite backup source stayed busy",
                        ));
                    }
                    std::thread::sleep(BACKUP_BUSY_RETRY);
                }
                other => {
                    return Err(probation_error(
                        ERR_PROBATION_SOURCE_INVALID,
                        format!("unexpected SQLite backup step result: {other:?}"),
                    ));
                }
            }
        }
    }
    let _mode: String =
        dest_conn.pragma_update_and_check(None, "journal_mode", "DELETE", |row| row.get(0))?;
    dest_conn.close().map_err(|(_, error)| error)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dest_db, std::fs::Permissions::from_mode(0o600)).map_err(
            |error| {
                probation_error(
                    ERR_PROBATION_DEST_INVALID,
                    format!("cannot set 0600 on {}: {error}", dest_db.display()),
                )
            },
        )?;
    }
    Ok(())
}

fn open_staged_source_connection(staged_db: &Path, include_wal: bool) -> Result<Connection> {
    if include_wal {
        return open_wal_recovery_read_only_connection(staged_db);
    }
    if let Some(uri) = sqlite_immutable_file_uri(staged_db) {
        let conn = Connection::open_with_flags(
            &uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
        conn.execute_batch("PRAGMA query_only=ON; PRAGMA busy_timeout=10000;")?;
        Store::register_sql_functions(&conn)?;
        return Ok(conn);
    }
    open_raw_read_only_connection(staged_db)
}

fn normalize_sql(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut prev_space = false;
    for ch in sql.chars() {
        if ch.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_string()
}

fn quote_sqlite_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

fn collect_catalog(
    conn: &Connection,
) -> Result<(
    BTreeMap<String, Vec<SeedTableColumnSpec>>,
    BTreeMap<String, String>,
    String,
)> {
    let mut table_stmt = conn.prepare(
        "SELECT name FROM main.sqlite_master
         WHERE type = 'table' AND name NOT GLOB 'sqlite_*'
         ORDER BY name ASC",
    )?;
    let table_names: Vec<String> = table_stmt
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut table_columns = BTreeMap::new();
    for table in table_names {
        let pragma_sql = format!("PRAGMA main.table_info({})", quote_sqlite_ident(&table));
        let mut col_stmt = conn.prepare(&pragma_sql)?;
        let cols: Vec<SeedTableColumnSpec> = col_stmt
            .query_map([], |row| {
                Ok(SeedTableColumnSpec {
                    name: row.get(1)?,
                    col_type: row.get(2)?,
                    notnull: row.get(3)?,
                    default_value: row.get(4)?,
                    pk: row.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        table_columns.insert(table, cols);
    }

    let mut trig_stmt = conn.prepare(
        "SELECT name, COALESCE(sql, '') FROM main.sqlite_master
         WHERE type = 'trigger' AND name NOT GLOB 'sqlite_*'
         ORDER BY name ASC",
    )?;
    let triggers: BTreeMap<String, String> = trig_stmt
        .query_map([], |row| {
            let name: String = row.get(0)?;
            let sql: String = row.get(1)?;
            Ok((name, normalize_sql(&sql)))
        })?
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;

    let mut hasher = Sha256::new();
    hasher.update(b"seed-probation-catalog-v1\n");
    for (table, cols) in &table_columns {
        hasher.update(b"T:");
        hasher.update(table.as_bytes());
        hasher.update(b"\n");
        for col in cols {
            hasher.update(b"C:");
            hasher.update(col.name.as_bytes());
            hasher.update(b"|");
            hasher.update(col.col_type.as_bytes());
            hasher.update(b"|");
            hasher.update(col.notnull.to_string().as_bytes());
            hasher.update(b"|");
            match &col.default_value {
                Some(default_val) => {
                    hasher.update(b"S:");
                    hasher.update(default_val.len().to_string().as_bytes());
                    hasher.update(b":");
                    hasher.update(default_val.as_bytes());
                }
                None => hasher.update(b"N"),
            }
            hasher.update(b"|");
            hasher.update(col.pk.to_string().as_bytes());
            hasher.update(b"\n");
        }
    }
    for (name, sql) in &triggers {
        hasher.update(b"G:");
        hasher.update(name.as_bytes());
        hasher.update(b"=");
        hasher.update(sql.as_bytes());
        hasher.update(b"\n");
    }
    let fingerprint = format!("sha256:{}", hex::encode(hasher.finalize()));
    Ok((table_columns, triggers, fingerprint))
}

fn build_core_table_select(table: &str, baseline_columns: &[String]) -> Result<String> {
    if !CORE_SEED_PROBATION_TABLES.contains(&table) {
        return Err(probation_error(
            ERR_PROBATION_SOURCE_INVALID,
            format!("unsupported core probation table: {table}"),
        ));
    }
    if !baseline_columns.iter().any(|col| col == "id") {
        return Err(probation_error(
            ERR_PROBATION_SOURCE_INVALID,
            format!("core probation table `{table}` is missing primary key column `id`"),
        ));
    }
    let mut select = String::from("SELECT CAST(\"id\" AS TEXT)");
    for col in baseline_columns {
        select.push_str(", ");
        select.push_str(&quote_sqlite_ident(col));
    }
    select.push_str(" FROM main.");
    select.push_str(&quote_sqlite_ident(table));
    Ok(select)
}

fn hash_sqlite_value(hasher: &mut Sha256, value: ValueRef<'_>) {
    match value {
        ValueRef::Null => hasher.update(b"N;"),
        ValueRef::Integer(v) => {
            hasher.update(b"I:");
            hasher.update(v.to_le_bytes());
            hasher.update(b";");
        }
        ValueRef::Real(v) => {
            hasher.update(b"R:");
            hasher.update(v.to_bits().to_le_bytes());
            hasher.update(b";");
        }
        ValueRef::Text(bytes) => {
            hasher.update(b"T:");
            hasher.update((bytes.len() as u64).to_le_bytes());
            hasher.update(b":");
            hasher.update(bytes);
            hasher.update(b";");
        }
        ValueRef::Blob(bytes) => {
            hasher.update(b"B:");
            hasher.update((bytes.len() as u64).to_le_bytes());
            hasher.update(b":");
            hasher.update(bytes);
            hasher.update(b";");
        }
    }
}

fn hash_row_baseline_columns(
    row: &rusqlite::Row<'_>,
    baseline_columns: &[String],
    exclude_recovery_cols: bool,
) -> rusqlite::Result<String> {
    let mut hasher = Sha256::new();
    for (idx, col_name) in baseline_columns.iter().enumerate() {
        if exclude_recovery_cols
            && NON_TERMINAL_SESSION_RECOVERY_COLUMNS.contains(&col_name.as_str())
        {
            continue;
        }
        hasher.update(b"C:");
        hasher.update((col_name.len() as u64).to_le_bytes());
        hasher.update(b":");
        hasher.update(col_name.as_bytes());
        hasher.update(b"=");
        hash_sqlite_value(&mut hasher, row.get_ref(idx + 1)?);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn row_is_non_terminal_session(
    row: &rusqlite::Row<'_>,
    status_col_idx: Option<usize>,
) -> rusqlite::Result<bool> {
    let Some(idx) = status_col_idx else {
        return Ok(false);
    };
    Ok(matches!(
        row.get_ref(idx + 1)?,
        ValueRef::Text(b"Starting" | b"Running")
    ))
}

fn capture_core_table_state(
    conn: &Connection,
    table: &str,
    table_cols: Option<&[SeedTableColumnSpec]>,
) -> Result<SeedTablePreexistingState> {
    let Some(cols) = table_cols else {
        return Ok(SeedTablePreexistingState {
            present: false,
            row_count: 0,
            max_rowid: 0,
            preexisting_digest: format!("sha256:{}", hex::encode(Sha256::digest(b"absent"))),
            baseline_columns: Vec::new(),
            non_terminal_session_ids: BTreeSet::new(),
            row_digests: Some(BTreeMap::new()),
        });
    };
    let mut baseline_columns: Vec<String> = cols.iter().map(|col| col.name.clone()).collect();
    baseline_columns.sort();

    let quoted = quote_sqlite_ident(table);
    let (count_raw, max_rowid): (i64, i64) = conn.query_row(
        &format!("SELECT count(*), COALESCE(max(rowid), 0) FROM main.{quoted}"),
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let row_count = u64::try_from(count_raw).unwrap_or(0);
    let base_select = build_core_table_select(table, &baseline_columns)?;
    let status_col_idx = if table == "sessions" {
        baseline_columns.iter().position(|col| col == "status")
    } else {
        None
    };
    let mut non_terminal_session_ids = BTreeSet::new();

    if row_count <= PER_ROW_DIGEST_ROW_LIMIT {
        let mut stmt = conn.prepare(&format!("{base_select} ORDER BY 1 ASC"))?;
        let mut rows = stmt.query([])?;
        let mut map = BTreeMap::new();
        while let Some(row) = rows.next()? {
            let pk: String = row.get(0)?;
            let non_terminal = row_is_non_terminal_session(row, status_col_idx)?;
            if non_terminal {
                non_terminal_session_ids.insert(pk.clone());
            }
            let digest = hash_row_baseline_columns(row, &baseline_columns, non_terminal)?;
            map.insert(pk, digest);
        }
        let mut table_hasher = Sha256::new();
        table_hasher.update(table.as_bytes());
        table_hasher.update(b"\n");
        for (pk, digest) in &map {
            table_hasher.update((pk.len() as u64).to_le_bytes());
            table_hasher.update(pk.as_bytes());
            table_hasher.update(b"=");
            table_hasher.update(digest.as_bytes());
            table_hasher.update(b"\n");
        }
        Ok(SeedTablePreexistingState {
            present: true,
            row_count,
            max_rowid,
            preexisting_digest: format!("sha256:{}", hex::encode(table_hasher.finalize())),
            baseline_columns,
            non_terminal_session_ids,
            row_digests: Some(map),
        })
    } else {
        let mut stmt = conn.prepare(&format!(
            "{base_select} WHERE rowid <= ?1 ORDER BY rowid ASC"
        ))?;
        let mut rows = stmt.query([max_rowid])?;
        let mut table_hasher = Sha256::new();
        table_hasher.update(table.as_bytes());
        table_hasher.update(b"\n");
        while let Some(row) = rows.next()? {
            let pk: String = row.get(0)?;
            let non_terminal = row_is_non_terminal_session(row, status_col_idx)?;
            if non_terminal {
                non_terminal_session_ids.insert(pk.clone());
            }
            let digest = hash_row_baseline_columns(row, &baseline_columns, non_terminal)?;
            table_hasher.update((pk.len() as u64).to_le_bytes());
            table_hasher.update(pk.as_bytes());
            table_hasher.update(b"=");
            table_hasher.update(digest.as_bytes());
            table_hasher.update(b"\n");
        }
        Ok(SeedTablePreexistingState {
            present: true,
            row_count,
            max_rowid,
            preexisting_digest: format!("sha256:{}", hex::encode(table_hasher.finalize())),
            baseline_columns,
            non_terminal_session_ids,
            row_digests: None,
        })
    }
}

fn check_integrity_and_fks(conn: &Connection, context: &str) -> Result<()> {
    let mut integrity_stmt = conn.prepare("PRAGMA integrity_check")?;
    let integrity_rows: Vec<String> = integrity_stmt
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if integrity_rows.as_slice() != ["ok"] {
        return Err(probation_error(
            ERR_PROBATION_INTEGRITY_FAILED,
            format!("{context}: PRAGMA integrity_check failed: {integrity_rows:?}"),
        ));
    }
    let fk_violations: i64 =
        conn.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
            row.get(0)
        })?;
    if fk_violations != 0 {
        return Err(probation_error(
            ERR_PROBATION_INTEGRITY_FAILED,
            format!("{context}: PRAGMA foreign_key_check reported {fk_violations} violation(s)"),
        ));
    }
    Ok(())
}

/// #9604: Snapshot `source_db` into an exclusive `0600` `dest_db` via lock-preserving forked copy + SQLite Backup and capture baseline schema, catalog, and full-column row hashes.
pub fn snapshot_seed_db_for_probation(
    source_db: &Path,
    dest_db: &Path,
) -> Result<SeedProbationSnapshot> {
    let dest_dir = dest_db.parent().ok_or_else(|| {
        probation_error(
            ERR_PROBATION_DEST_INVALID,
            format!("dest_db {} has no parent directory", dest_db.display()),
        )
    })?;
    ensure_private_dest_dir(dest_dir)?;

    let dest_file = create_private_dest_file(dest_db)?;
    let dest_stat = stat_open_file(&dest_file, dest_db, ERR_PROBATION_DEST_INVALID)?;
    let dest_identity = (dest_stat.0, dest_stat.1);
    drop(dest_file);

    let mut cleanup = PartialDestCleanup::new(dest_db);

    // #9604: stage bytes inside a forked child without opening `source_db`, `-wal`, or `-shm` in the parent, then run SQLite Backup strictly on the staged copy.
    let (stage_dir, staged_db, wal_staged, before_fp) =
        stage_via_forked_copy(source_db, Some(dest_dir), Some(dest_identity))?;
    let staged_conn = open_staged_source_connection(&staged_db, wal_staged)?;
    backup_connection_to_dest(&staged_conn, dest_db)?;
    drop(staged_conn);
    drop(stage_dir);

    // #9604: verify `source_db`, `-wal`, and `lstat`-only `-shm` match byte-for-byte after snapshot.
    let after_fp = capture_source_db_fingerprint(source_db)?;
    if after_fp != before_fp {
        return Err(probation_error(
            ERR_PROBATION_SOURCE_INVALID,
            "source database or sidecar (-wal/-shm) changed during probation snapshot",
        ));
    }

    let snapshot = capture_snapshot_from_dest(dest_db)?;
    cleanup.disarm();
    Ok(snapshot)
}

fn capture_snapshot_from_dest(dest_db: &Path) -> Result<SeedProbationSnapshot> {
    // #9604: inspect the materialized snapshot copy to record exact baseline versions, catalog fingerprint, and full-column core Seed table state.
    run_read_only_preflight(dest_db, |conn| {
        check_integrity_and_fks(conn, "probation snapshot")?;
        let baseline_user_version: i32 =
            conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        let (table_columns, triggers, catalog_fingerprint) = collect_catalog(conn)?;

        let missing_required: Vec<&str> = REQUIRED_SEED_TABLES
            .iter()
            .copied()
            .filter(|table| !table_columns.contains_key(*table))
            .collect();
        if !missing_required.is_empty() {
            return Err(probation_error(
                ERR_PROBATION_SOURCE_INVALID,
                format!(
                    "source seed database is missing required baseline table(s): {}",
                    missing_required.join(", ")
                ),
            ));
        }

        let baseline_raw: Option<String> = conn
            .query_row(
                "SELECT value FROM main.daemon_settings WHERE key = ?1",
                params![SEED_SCHEMA_BASELINE_VERSION_KEY],
                |row| row.get(0),
            )
            .optional()?;
        let baseline_seed_version = match baseline_raw {
            Some(raw) => parse_baseline_version(&raw)?,
            None if baseline_user_version == LATEST_SCHEMA_VERSION => SEED_SCHEMA_BASELINE_VERSION,
            None => {
                return Err(probation_error(
                    ERR_PROBATION_SOURCE_INVALID,
                    format!(
                        "source database lacks {SEED_SCHEMA_BASELINE_VERSION_KEY} with user_version={baseline_user_version}"
                    ),
                ));
            }
        };

        if baseline_user_version > LATEST_SCHEMA_VERSION {
            return Err(DaemonError::SchemaTooNew {
                database_version: baseline_user_version,
                supported_version: LATEST_SCHEMA_VERSION,
            });
        }
        if baseline_user_version != baseline_seed_version
            && baseline_user_version != LATEST_SCHEMA_VERSION
        {
            return Err(probation_error(
                ERR_PROBATION_SOURCE_INVALID,
                format!(
                    "source database has inconsistent user_version={baseline_user_version} for {SEED_SCHEMA_BASELINE_VERSION_KEY}={baseline_seed_version}"
                ),
            ));
        }

        let mut core_table_row_counts = BTreeMap::new();
        let mut core_table_states = BTreeMap::new();
        for &table in CORE_SEED_PROBATION_TABLES {
            let cols = table_columns.get(table).map(Vec::as_slice);
            let state = capture_core_table_state(conn, table, cols)?;
            core_table_row_counts.insert(table.to_string(), state.row_count);
            core_table_states.insert(table.to_string(), state);
        }

        Ok(SeedProbationSnapshot {
            baseline_user_version,
            baseline_seed_version,
            catalog_fingerprint,
            table_columns,
            triggers,
            core_table_row_counts,
            core_table_states,
        })
    })
}

fn parse_post_canary_seed_version(raw: &str, baseline_seed_version: i32) -> Result<i32> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(probation_error(
            ERR_PROBATION_SCHEMA_VERSION_INVALID,
            format!("malformed {SEED_SCHEMA_BASELINE_VERSION_KEY}={raw:?} after probation canary"),
        ));
    }
    let parsed = match raw.parse::<i32>() {
        Ok(version) => version,
        Err(_) => {
            return Err(probation_error(
                ERR_PROBATION_SCHEMA_VERSION_ADVANCED,
                format!(
                    "{SEED_SCHEMA_BASELINE_VERSION_KEY}={raw:?} overflowed supported baseline {baseline_seed_version}"
                ),
            ));
        }
    };
    if parsed > baseline_seed_version {
        return Err(probation_error(
            ERR_PROBATION_SCHEMA_VERSION_ADVANCED,
            format!(
                "{SEED_SCHEMA_BASELINE_VERSION_KEY} advanced from {baseline_seed_version} to {parsed}"
            ),
        ));
    }
    if parsed != baseline_seed_version {
        return Err(probation_error(
            ERR_PROBATION_SCHEMA_VERSION_INVALID,
            format!(
                "{SEED_SCHEMA_BASELINE_VERSION_KEY} changed from {baseline_seed_version} to {parsed}"
            ),
        ));
    }
    Ok(parsed)
}

fn verify_catalog_compatibility(
    snapshot: &SeedProbationSnapshot,
    post_tables: &BTreeMap<String, Vec<SeedTableColumnSpec>>,
    post_triggers: &BTreeMap<String, String>,
) -> Result<()> {
    let missing_required: Vec<&str> = REQUIRED_SEED_TABLES
        .iter()
        .copied()
        .filter(|table| !post_tables.contains_key(*table))
        .collect();
    if !missing_required.is_empty() {
        return Err(probation_error(
            ERR_PROBATION_CATALOG_INCOMPATIBLE,
            format!(
                "post-canary database is missing required Seed table(s): {}",
                missing_required.join(", ")
            ),
        ));
    }

    for (table, baseline_cols) in &snapshot.table_columns {
        let Some(post_cols) = post_tables.get(table) else {
            return Err(probation_error(
                ERR_PROBATION_CATALOG_INCOMPATIBLE,
                format!("post-canary database dropped baseline table `{table}`"),
            ));
        };
        let post_by_name: BTreeMap<&str, &SeedTableColumnSpec> = post_cols
            .iter()
            .map(|col| (col.name.as_str(), col))
            .collect();
        let baseline_names: BTreeSet<&str> =
            baseline_cols.iter().map(|col| col.name.as_str()).collect();

        for expected in baseline_cols {
            match post_by_name.get(expected.name.as_str()) {
                None => {
                    return Err(probation_error(
                        ERR_PROBATION_CATALOG_INCOMPATIBLE,
                        format!(
                            "post-canary database dropped baseline column `{table}.{}`",
                            expected.name
                        ),
                    ));
                }
                Some(actual) if *actual != expected => {
                    return Err(probation_error(
                        ERR_PROBATION_CATALOG_INCOMPATIBLE,
                        format!(
                            "post-canary database altered baseline column `{table}.{}`: expected {expected:?}, got {actual:?}",
                            expected.name
                        ),
                    ));
                }
                Some(_) => {}
            }
        }
        // #9604: additive columns on existing baseline tables must remain nullable or defaulted for known-good INSERT compatibility.
        for actual in post_cols {
            if !baseline_names.contains(actual.name.as_str())
                && actual.notnull != 0
                && actual.default_value.is_none()
            {
                return Err(probation_error(
                    ERR_PROBATION_CATALOG_INCOMPATIBLE,
                    format!(
                        "post-canary database added incompatible NOT NULL column without default `{table}.{}`",
                        actual.name
                    ),
                ));
            }
        }
    }

    for (trigger_name, baseline_sql) in &snapshot.triggers {
        match post_triggers.get(trigger_name) {
            None => {
                return Err(probation_error(
                    ERR_PROBATION_CATALOG_INCOMPATIBLE,
                    format!("post-canary database dropped required trigger `{trigger_name}`"),
                ));
            }
            Some(post_sql) if post_sql != baseline_sql => {
                return Err(probation_error(
                    ERR_PROBATION_CATALOG_INCOMPATIBLE,
                    format!("post-canary database modified trigger `{trigger_name}`"),
                ));
            }
            Some(_) => {}
        }
    }

    // #9604: if additive D2 tables exist after the canary, their immutability and no-delete triggers must remain intact.
    if SEED_ADDITIVE_D2_TABLES
        .iter()
        .any(|table| post_tables.contains_key(*table))
    {
        for &(kind, name) in SEED_ADDITIVE_D2_OBJECTS {
            if kind == "trigger" && !post_triggers.contains_key(name) {
                return Err(probation_error(
                    ERR_PROBATION_CATALOG_INCOMPATIBLE,
                    format!("post-canary database missing D2 immutability trigger `{name}`"),
                ));
            }
        }
    }

    Ok(())
}

fn verify_core_table_rows_preserved(
    conn: &Connection,
    snapshot: &SeedProbationSnapshot,
    post_tables: &BTreeMap<String, Vec<SeedTableColumnSpec>>,
) -> Result<BTreeMap<String, u64>> {
    let mut post_counts = BTreeMap::new();
    for &table in CORE_SEED_PROBATION_TABLES {
        let Some(baseline_state) = snapshot.core_table_states.get(table) else {
            return Err(probation_error(
                ERR_PROBATION_ROWS_LOST_OR_CORRUPTED,
                format!("snapshot missing core table state for `{table}`"),
            ));
        };
        let post_present = post_tables.contains_key(table);
        if baseline_state.present && !post_present {
            return Err(probation_error(
                ERR_PROBATION_ROWS_LOST_OR_CORRUPTED,
                format!("post-canary database lost core table `{table}`"),
            ));
        }
        if !post_present {
            post_counts.insert(table.to_string(), 0);
            continue;
        }

        let quoted = quote_sqlite_ident(table);
        let post_count_raw: i64 =
            conn.query_row(&format!("SELECT count(*) FROM main.{quoted}"), [], |row| {
                row.get(0)
            })?;
        let post_count = u64::try_from(post_count_raw).unwrap_or(0);
        if post_count < baseline_state.row_count {
            return Err(probation_error(
                ERR_PROBATION_ROWS_LOST_OR_CORRUPTED,
                format!(
                    "core table `{table}` lost rows: baseline={}, post_canary={post_count}",
                    baseline_state.row_count
                ),
            ));
        }
        post_counts.insert(table.to_string(), post_count);

        if !baseline_state.present || baseline_state.row_count == 0 {
            continue;
        }
        let base_select = build_core_table_select(table, &baseline_state.baseline_columns)?;
        if let Some(expected_rows) = &baseline_state.row_digests {
            let mut stmt = conn.prepare(&format!("{base_select} ORDER BY 1 ASC"))?;
            let mut rows = stmt.query([])?;
            let mut actual_rows = BTreeMap::new();
            while let Some(row) = rows.next()? {
                let pk: String = row.get(0)?;
                let exclude_recovery =
                    table == "sessions" && baseline_state.non_terminal_session_ids.contains(&pk);
                let digest = hash_row_baseline_columns(
                    row,
                    &baseline_state.baseline_columns,
                    exclude_recovery,
                )?;
                actual_rows.insert(pk, digest);
            }
            for (pk, expected_digest) in expected_rows {
                match actual_rows.get(pk) {
                    None => {
                        return Err(probation_error(
                            ERR_PROBATION_ROWS_LOST_OR_CORRUPTED,
                            format!("pre-existing row `{pk}` was deleted from `{table}`"),
                        ));
                    }
                    Some(actual_digest) if actual_digest != expected_digest => {
                        return Err(probation_error(
                            ERR_PROBATION_ROWS_LOST_OR_CORRUPTED,
                            format!("pre-existing row `{pk}` in `{table}` was corrupted"),
                        ));
                    }
                    Some(_) => {}
                }
            }
        } else {
            let mut stmt = conn.prepare(&format!(
                "{base_select} WHERE rowid <= ?1 ORDER BY rowid ASC"
            ))?;
            let mut rows = stmt.query([baseline_state.max_rowid])?;
            let mut table_hasher = Sha256::new();
            table_hasher.update(table.as_bytes());
            table_hasher.update(b"\n");
            let mut observed = 0_u64;
            while let Some(row) = rows.next()? {
                let pk: String = row.get(0)?;
                let exclude_recovery =
                    table == "sessions" && baseline_state.non_terminal_session_ids.contains(&pk);
                let digest = hash_row_baseline_columns(
                    row,
                    &baseline_state.baseline_columns,
                    exclude_recovery,
                )?;
                table_hasher.update((pk.len() as u64).to_le_bytes());
                table_hasher.update(pk.as_bytes());
                table_hasher.update(b"=");
                table_hasher.update(digest.as_bytes());
                table_hasher.update(b"\n");
                observed += 1;
            }
            let actual_digest = format!("sha256:{}", hex::encode(table_hasher.finalize()));
            if observed != baseline_state.row_count
                || actual_digest != baseline_state.preexisting_digest
            {
                return Err(probation_error(
                    ERR_PROBATION_ROWS_LOST_OR_CORRUPTED,
                    format!(
                        "pre-existing rows in `{table}` changed (count {observed} vs {})",
                        baseline_state.row_count
                    ),
                ));
            }
        }
    }
    Ok(post_counts)
}

/// #9604: Verify `post_canary_db` satisfies all `D3c` backward-compatibility invariants, full baseline column preservation, and known-good `Store::open_seed` reopen + rollback probe transaction.
pub fn verify_probation_backward_compatibility(
    snapshot: &SeedProbationSnapshot,
    post_canary_db: &Path,
) -> Result<SeedProbationCompatibilityReport> {
    check_regular_path_lstat(post_canary_db, false, ERR_PROBATION_SOURCE_INVALID)?;
    check_regular_path_lstat(
        &sidecar_path(post_canary_db, "-wal"),
        true,
        ERR_PROBATION_SOURCE_INVALID,
    )?;
    let _shm = capture_optional_shm_stat(&sidecar_path(post_canary_db, "-shm"))?;

    let (
        post_canary_user_version,
        post_canary_seed_version,
        post_canary_catalog_fingerprint,
        post_canary_row_counts,
    ) = run_read_only_preflight(post_canary_db, |conn| {
        let post_user_version: i32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if post_user_version > snapshot.baseline_user_version {
            return Err(probation_error(
                ERR_PROBATION_SCHEMA_VERSION_ADVANCED,
                format!(
                    "PRAGMA user_version advanced from {} to {post_user_version}",
                    snapshot.baseline_user_version
                ),
            ));
        }
        if post_user_version <= 0
            || (post_user_version != snapshot.baseline_seed_version
                && post_user_version != LATEST_SCHEMA_VERSION)
        {
            return Err(probation_error(
                ERR_PROBATION_SCHEMA_VERSION_INVALID,
                format!(
                    "PRAGMA user_version={post_user_version} is incompatible with baseline_user_version={} and baseline_seed_version={}",
                    snapshot.baseline_user_version, snapshot.baseline_seed_version
                ),
            ));
        }

        let (post_tables, post_triggers, post_fingerprint) = collect_catalog(conn)?;
        if !post_tables.contains_key("daemon_settings") {
            return Err(probation_error(
                ERR_PROBATION_CATALOG_INCOMPATIBLE,
                "post-canary database is missing daemon_settings",
            ));
        }

        let raw_seed_version: Option<String> = conn
            .query_row(
                "SELECT value FROM main.daemon_settings WHERE key = ?1",
                params![SEED_SCHEMA_BASELINE_VERSION_KEY],
                |row| row.get(0),
            )
            .optional()?;
        let raw_seed_version = raw_seed_version.ok_or_else(|| {
            probation_error(
                ERR_PROBATION_SCHEMA_VERSION_INVALID,
                format!("post-canary database is missing {SEED_SCHEMA_BASELINE_VERSION_KEY}"),
            )
        })?;
        let post_seed_version =
            parse_post_canary_seed_version(&raw_seed_version, snapshot.baseline_seed_version)?;

        check_integrity_and_fks(conn, "post-canary database")?;
        verify_catalog_compatibility(snapshot, &post_tables, &post_triggers)?;
        let post_counts = verify_core_table_rows_preserved(conn, snapshot, &post_tables)?;

        Ok((
            post_user_version,
            post_seed_version,
            post_fingerprint,
            post_counts,
        ))
    })?;

    verify_known_good_reopen_and_rollback_probe(
        post_canary_db,
        post_canary_user_version,
        snapshot.baseline_seed_version,
    )?;

    Ok(SeedProbationCompatibilityReport {
        integrity_ok: true,
        foreign_key_violations: 0,
        baseline_user_version: snapshot.baseline_user_version,
        post_canary_user_version,
        baseline_seed_version: snapshot.baseline_seed_version,
        post_canary_seed_version,
        baseline_catalog_fingerprint: snapshot.catalog_fingerprint.clone(),
        post_canary_catalog_fingerprint,
        baseline_row_counts: snapshot.core_table_row_counts.clone(),
        post_canary_row_counts,
        required_tables_intact: true,
        required_triggers_intact: true,
        preexisting_rows_intact: true,
        known_good_reopen_ok: true,
        rollback_probe_tx_ok: true,
    })
}

fn verify_known_good_reopen_and_rollback_probe(
    post_canary_db: &Path,
    expected_user_version: i32,
    expected_seed_version: i32,
) -> Result<()> {
    // #9604: prove THIS known-good binary reopens `post_canary_db` cleanly and executes typed reads plus a rollback probe transaction.
    let store = Store::open_seed(post_canary_db).map_err(|error| {
        probation_error(
            ERR_PROBATION_KNOWN_GOOD_REOPEN_FAILED,
            format!("known-good Store::open_seed refused post-canary database: {error}"),
        )
    })?;
    let reopened_uv = store.schema_user_version().map_err(|error| {
        probation_error(
            ERR_PROBATION_KNOWN_GOOD_REOPEN_FAILED,
            format!("known-good schema_user_version read failed: {error}"),
        )
    })?;
    if reopened_uv != i64::from(expected_user_version) {
        return Err(probation_error(
            ERR_PROBATION_KNOWN_GOOD_REOPEN_FAILED,
            format!(
                "known-good reopened user_version={reopened_uv} disagreed with {expected_user_version}"
            ),
        ));
    }
    let _ = store.load_projects().map_err(|error| {
        probation_error(
            ERR_PROBATION_KNOWN_GOOD_REOPEN_FAILED,
            format!("known-good load_projects failed: {error}"),
        )
    })?;
    let _ = store.load_sessions().map_err(|error| {
        probation_error(
            ERR_PROBATION_KNOWN_GOOD_REOPEN_FAILED,
            format!("known-good load_sessions failed: {error}"),
        )
    })?;

    let probe_key = format!("_seed_probation_rollback_probe_{}", Uuid::new_v4());
    let probe_val = format!("probe-{}", Uuid::new_v4());
    let probe_now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate).map_err(
        |error| {
            probation_error(
                ERR_PROBATION_KNOWN_GOOD_REOPEN_FAILED,
                format!("rollback probe BEGIN IMMEDIATE failed: {error}"),
            )
        },
    )?;
    let observed_seed_ver: String = tx
        .query_row(
            "SELECT value FROM main.daemon_settings WHERE key = ?1",
            params![SEED_SCHEMA_BASELINE_VERSION_KEY],
            |row| row.get(0),
        )
        .map_err(|error| {
            probation_error(
                ERR_PROBATION_KNOWN_GOOD_REOPEN_FAILED,
                format!("rollback probe baseline read failed: {error}"),
            )
        })?;
    if observed_seed_ver != expected_seed_version.to_string() {
        return Err(probation_error(
            ERR_PROBATION_KNOWN_GOOD_REOPEN_FAILED,
            format!(
                "rollback probe observed {SEED_SCHEMA_BASELINE_VERSION_KEY}={observed_seed_ver:?}"
            ),
        ));
    }
    tx.execute(
        "INSERT INTO main.daemon_settings (key, value, updated_at) VALUES (?1, ?2, ?3)",
        params![&probe_key, &probe_val, &probe_now],
    )
    .map_err(|error| {
        probation_error(
            ERR_PROBATION_KNOWN_GOOD_REOPEN_FAILED,
            format!("rollback probe write failed: {error}"),
        )
    })?;
    let read_back: String = tx
        .query_row(
            "SELECT value FROM main.daemon_settings WHERE key = ?1",
            params![&probe_key],
            |row| row.get(0),
        )
        .map_err(|error| {
            probation_error(
                ERR_PROBATION_KNOWN_GOOD_REOPEN_FAILED,
                format!("rollback probe read-back failed: {error}"),
            )
        })?;
    if read_back != probe_val {
        return Err(probation_error(
            ERR_PROBATION_KNOWN_GOOD_REOPEN_FAILED,
            "rollback probe read-back value mismatch",
        ));
    }
    tx.rollback().map_err(|error| {
        probation_error(
            ERR_PROBATION_KNOWN_GOOD_REOPEN_FAILED,
            format!("rollback probe ROLLBACK failed: {error}"),
        )
    })?;
    let leaked: Option<String> = store
        .conn
        .query_row(
            "SELECT value FROM main.daemon_settings WHERE key = ?1",
            params![&probe_key],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| {
            probation_error(
                ERR_PROBATION_KNOWN_GOOD_REOPEN_FAILED,
                format!("rollback probe post-check failed: {error}"),
            )
        })?;
    if leaked.is_some() {
        return Err(probation_error(
            ERR_PROBATION_KNOWN_GOOD_REOPEN_FAILED,
            "rollback probe write persisted after ROLLBACK",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::make_test_session;
    use chrono::Utc;
    use rsi_common::issue_workspace::CreateIssueV2RequestV1;
    use rsi_common::seed_memory::{SeedMemoryKind, SeedMemoryNoteParams, SeedMemoryScope};
    use rsi_common::types::{
        ConversationEvent, EventType, Project, Role, SessionProvider, SessionStatus,
    };

    const LOCK_PROBE_DB_ENV: &str = "SEED_PROBATION_LOCK_PROBE_DB";
    const LOCK_PROBE_EXPECT_OK_ENV: &str = "SEED_PROBATION_LOCK_PROBE_EXPECT_OK";

    fn private_tempdir() -> tempfile::TempDir {
        let mut builder = tempfile::Builder::new();
        builder.prefix("seed-prob-t-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        builder.tempdir().expect("private 0700 tempdir")
    }

    fn populate_core_seed_db(db_path: &Path) -> (Uuid, Uuid, Uuid, Uuid) {
        let store = Store::open_seed(db_path).expect("open_seed");
        let project = Project {
            id: Uuid::new_v4(),
            name: "probation-core-project".to_string(),
            path: None,
            description: Some("core probation fixture".to_string()),
            color: Project::DEFAULT_COLOR.to_string(),
            context_files: Some(vec![PathBuf::from("docs/architecture.md")]),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        store.insert_project(&project).expect("insert_project");

        let mut session = make_test_session();
        session.provider = SessionProvider::Claude;
        session.project_id = Some(project.id);
        session.status = SessionStatus::Completed;
        session.title = Some("baseline terminal session".to_string());
        store.insert_session(&session).expect("insert_session");
        store
            .record_session_launch_provenance(
                session.id,
                "/var/tmp/probation-repo",
                Some(project.id),
                true,
                false,
            )
            .expect("record launch provenance");

        store
            .insert_event(&ConversationEvent {
                id: 0,
                session_id: session.id,
                sequence: 1,
                event_type: EventType::Message,
                role: Some(Role::User),
                created_at: Utc::now(),
                content: "keep this probation event intact".to_string(),
                tool_name: None,
                tool_input: None,
                offload_id: None,
                tool_use_id: None,
                metadata: None,
            })
            .expect("insert_event");

        let mem = store
            .seed_memory_note(
                &SeedMemoryNoteParams {
                    scope: SeedMemoryScope::Personal,
                    kind: SeedMemoryKind::Fact,
                    text: "Operator prefers deterministic JSON receipts.".to_string(),
                    author_kind: None,
                    author_session_id: None,
                    author_model: None,
                    source_session_id: None,
                    source_event_sequence: None,
                    source_byte_start: None,
                    source_byte_end: None,
                    claim_operator_direct: true,
                },
                true,
                Some(&[]),
                None,
            )
            .expect("seed_memory_note");

        let issue = store
            .create_issue_workspace(&CreateIssueV2RequestV1 {
                project_id: project.id,
                title: "Probation baseline issue".to_string(),
                body: "Must remain intact across canary".to_string(),
                priority: Some(2),
                labels: vec!["probation".to_string()],
                assignee: None,
                idempotency_key: "probation-issue-1".to_string(),
            })
            .expect("create_issue_workspace");

        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        let todo_id = Uuid::new_v4();
        store
            .conn
            .execute(
                "INSERT INTO operator_todos
                 (id, scope, project_id, todo_key, title, how, link, priority, added_by, status, created_at, updated_at)
                 VALUES (?1, 'global', NULL, 'probation-todo-1', 'Check rollback', 'Run seedd --probation-gate', NULL, 2, 'operator', 'open', ?2, ?2)",
                params![todo_id.to_string(), &now],
            )
            .expect("insert operator_todo");

        (project.id, session.id, mem.id, issue.issue.id)
    }

    #[test]
    fn probation_lock_probe_child_helper() {
        let Some(db_path) = std::env::var_os(LOCK_PROBE_DB_ENV) else {
            return;
        };
        let expect_ok = std::env::var_os(LOCK_PROBE_EXPECT_OK_ENV).is_some();
        let conn = Connection::open(PathBuf::from(db_path)).expect("child open db");
        conn.execute_batch("PRAGMA busy_timeout = 0;")
            .expect("child busy_timeout=0");
        let res = conn.execute_batch("BEGIN IMMEDIATE;");
        if expect_ok {
            res.expect("child must acquire BEGIN IMMEDIATE once parent releases lock");
            conn.execute_batch("ROLLBACK;").expect("child rollback");
        } else {
            match res {
                Err(rusqlite::Error::SqliteFailure(err, _))
                    if err.code == rusqlite::ErrorCode::DatabaseBusy
                        || err.code == rusqlite::ErrorCode::DatabaseLocked => {}
                other => panic!("expected SQLITE_BUSY from competing process, got {other:?}"),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_preserves_same_process_sqlite_advisory_locks() {
        let src_dir = private_tempdir();
        let dst_dir = private_tempdir();
        let src_db = src_dir.path().join("seed.db");
        let _ids = populate_core_seed_db(&src_db);

        let writer = Connection::open(&src_db).expect("open WAL writer");
        Store::register_sql_functions(&writer).expect("register sql fns");
        writer
            .execute_batch("PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;")
            .expect("arm WAL mode");
        writer
            .execute_batch("BEGIN IMMEDIATE;")
            .expect("acquire live SQLite writer lock");
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        writer
            .execute(
                "INSERT INTO operator_todos
                 (id, scope, project_id, todo_key, title, how, link, priority, added_by, status, created_at, updated_at)
                 VALUES (?1, 'global', NULL, 'uncommitted-lock-todo', 'Uncommitted', 'Hold WAL lock', NULL, 2, 'operator', 'open', ?2, ?2)",
                params![Uuid::new_v4().to_string(), &now],
            )
            .expect("insert inside open BEGIN IMMEDIATE tx");

        let run_probe = |expect_ok: bool, label: &str| {
            let exe = std::env::current_exe().expect("current test binary");
            let mut cmd = std::process::Command::new(exe);
            cmd.arg("--exact")
                .arg("store::seed_probation::tests::probation_lock_probe_child_helper")
                .env(LOCK_PROBE_DB_ENV, &src_db);
            if expect_ok {
                cmd.env(LOCK_PROBE_EXPECT_OK_ENV, "1");
            } else {
                cmd.env_remove(LOCK_PROBE_EXPECT_OK_ENV);
            }
            let out = cmd.output().expect("spawn competing lock probe subprocess");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.contains("1 passed"),
                "{label}: competing process lock probe failed:\nstdout:\n{stdout}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };

        run_probe(false, "pre-snapshot sanity check");

        // #9604: run snapshot and read-only preflight while this process still holds `BEGIN IMMEDIATE`, proving forked copy and `lstat`-only `-shm` never drop POSIX `fcntl` advisory locks.
        let dst_db = dst_dir.path().join("snapshot-under-lock.db");
        let snap =
            snapshot_seed_db_for_probation(&src_db, &dst_db).expect("snapshot under open tx");
        assert_eq!(snap.core_table_row_counts.get("operator_todos"), Some(&1));
        assert_eq!(
            Store::read_schema_version(&src_db).expect("read_schema_version under open tx"),
            SEED_SCHEMA_BASELINE_VERSION
        );

        run_probe(
            false,
            "post-snapshot competing process must still receive SQLITE_BUSY",
        );

        writer.execute_batch("COMMIT;").expect("commit writer tx");
        drop(writer);
        run_probe(true, "post-commit competing process must acquire lock");
    }

    #[test]
    fn snapshot_copies_populated_wal_db_without_touching_source_or_wal() {
        let src_dir = private_tempdir();
        let dst_dir = private_tempdir();
        let src_db = src_dir.path().join("seed.db");
        let src_wal = sidecar_path(&src_db, "-wal");
        let src_shm = sidecar_path(&src_db, "-shm");
        let _ids = populate_core_seed_db(&src_db);

        // #9604: verify checkpointed WAL source (no -wal/-shm sidecars) stays untouched.
        assert!(!src_wal.exists() && !src_shm.exists());
        let fp_before = capture_source_db_fingerprint(&src_db).expect("fp before");
        assert!(fp_before.wal.is_none() && fp_before.shm.is_none());
        let dst_ckpt = dst_dir.path().join("copy-ckpt.db");
        let snap = snapshot_seed_db_for_probation(&src_db, &dst_ckpt).expect("snapshot ckpt");
        let fp_after = capture_source_db_fingerprint(&src_db).expect("fp after");
        assert_eq!(
            fp_before, fp_after,
            "checkpointed source DB must be untouched"
        );
        assert!(
            !src_wal.exists() && !src_shm.exists(),
            "no sidecars created beside source"
        );
        assert_eq!(snap.baseline_user_version, SEED_SCHEMA_BASELINE_VERSION);
        assert_eq!(snap.baseline_seed_version, SEED_SCHEMA_BASELINE_VERSION);
        for &table in CORE_SEED_PROBATION_TABLES {
            assert_eq!(
                snap.core_table_row_counts.get(table),
                Some(&1),
                "count for {table}"
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dst_ckpt)
                .expect("dst meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        // #9604: verify uncheckpointed WAL source with active `-wal`+`-shm` AND with `-wal`-without-`-shm` leaves source_db, -wal, and -shm 100% untouched.
        {
            let writer = Connection::open(&src_db).expect("open wal writer");
            Store::register_sql_functions(&writer).expect("register sql fns");
            writer
                .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
                .expect("arm NO_CKPT_ON_CLOSE");
            writer
                .execute_batch("PRAGMA wal_autocheckpoint=0;")
                .expect("disable autocheckpoint");
            let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
            writer
                .execute(
                    "INSERT INTO operator_todos
                     (id, scope, project_id, todo_key, title, how, link, priority, added_by, status, created_at, updated_at)
                     VALUES (?1, 'global', NULL, 'probation-wal-todo-2', 'WAL row', 'Must be copied', NULL, 2, 'operator', 'open', ?2, ?2)",
                    params![Uuid::new_v4().to_string(), &now],
                )
                .expect("insert WAL todo");

            assert!(src_wal.exists() && src_shm.exists());
            let live_fp_before = capture_source_db_fingerprint(&src_db).expect("live fp before");
            assert!(live_fp_before.wal.is_some() && live_fp_before.shm.is_some());
            let dst_live = dst_dir.path().join("copy-live-wal.db");
            let live_snap =
                snapshot_seed_db_for_probation(&src_db, &dst_live).expect("snapshot live wal");
            let live_fp_after = capture_source_db_fingerprint(&src_db).expect("live fp after");
            assert_eq!(
                live_fp_before, live_fp_after,
                "live WAL source including -shm must be untouched"
            );
            assert_eq!(
                live_snap.core_table_row_counts.get("operator_todos"),
                Some(&2)
            );
        }

        if src_shm.exists() {
            std::fs::remove_file(&src_shm).expect("remove -shm to test WAL-without-SHM staging");
        }
        assert!(src_wal.exists() && !src_shm.exists());
        let wal_fp_before = capture_source_db_fingerprint(&src_db).expect("wal fp before");
        assert!(wal_fp_before.wal.is_some() && wal_fp_before.shm.is_none());
        let dst_wal = dst_dir.path().join("copy-wal.db");
        let wal_snap = snapshot_seed_db_for_probation(&src_db, &dst_wal).expect("snapshot wal");
        let wal_fp_after = capture_source_db_fingerprint(&src_db).expect("wal fp after");
        assert_eq!(
            wal_fp_before, wal_fp_after,
            "uncheckpointed WAL source must be untouched"
        );
        assert!(!src_shm.exists(), "no -shm sidecar created beside source");
        assert_eq!(
            wal_snap.core_table_row_counts.get("operator_todos"),
            Some(&2)
        );
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_refuses_symlink_source_sidecars_and_loose_dest_dir() {
        use std::os::unix::fs::PermissionsExt;

        let dir = private_tempdir();
        let real_db = dir.path().join("real.db");
        let _ = populate_core_seed_db(&real_db);

        let link_db = dir.path().join("link.db");
        std::os::unix::fs::symlink(&real_db, &link_db).expect("symlink");
        let dst_private = private_tempdir();
        let err = snapshot_seed_db_for_probation(&link_db, &dst_private.path().join("out.db"))
            .expect_err("symlink source must be refused");
        assert_eq!(
            probation_error_code(&err),
            Some(ERR_PROBATION_SOURCE_INVALID)
        );

        // #9604: symlinked `-wal` or `-shm` sidecar beside a real DB must also be refused fail-closed.
        let decoy = dir.path().join("decoy");
        std::fs::write(&decoy, b"decoy").expect("write decoy");
        let real_wal = sidecar_path(&real_db, "-wal");
        std::os::unix::fs::symlink(&decoy, &real_wal).expect("symlink -wal");
        let err = snapshot_seed_db_for_probation(&real_db, &dst_private.path().join("out-wal.db"))
            .expect_err("symlinked -wal must be refused");
        assert_eq!(
            probation_error_code(&err),
            Some(ERR_PROBATION_SOURCE_INVALID)
        );
        std::fs::remove_file(&real_wal).expect("remove symlink -wal");

        let real_shm = sidecar_path(&real_db, "-shm");
        std::os::unix::fs::symlink(&decoy, &real_shm).expect("symlink -shm");
        let err = snapshot_seed_db_for_probation(&real_db, &dst_private.path().join("out-shm.db"))
            .expect_err("symlinked -shm must be refused");
        assert_eq!(
            probation_error_code(&err),
            Some(ERR_PROBATION_SOURCE_INVALID)
        );
        std::fs::remove_file(&real_shm).expect("remove symlink -shm");

        let loose_dir = dir.path().join("loose");
        std::fs::create_dir(&loose_dir).expect("mkdir loose");
        std::fs::set_permissions(&loose_dir, std::fs::Permissions::from_mode(0o755))
            .expect("chmod 0755");
        let err = snapshot_seed_db_for_probation(&real_db, &loose_dir.join("out.db"))
            .expect_err("0755 scratch dir must be refused");
        assert_eq!(probation_error_code(&err), Some(ERR_PROBATION_DEST_INVALID));
    }

    #[test]
    fn verify_accepts_additive_evolution_and_refuses_version_catalog_row_and_integrity_faults() {
        let src_dir = private_tempdir();
        let src_db = src_dir.path().join("seed.db");
        let (project_id, session_id, _mem_id, _issue_id) = populate_core_seed_db(&src_db);

        // #9604: valid additive evolution (new canary session + additive table + nullable column) must pass.
        let ok_dir = private_tempdir();
        let ok_copy = ok_dir.path().join("seed.db");
        let snap = snapshot_seed_db_for_probation(&src_db, &ok_copy).expect("snapshot");
        {
            let store = Store::open_seed(&ok_copy).expect("candidate open_seed");
            let mut canary = make_test_session();
            canary.project_id = Some(project_id);
            canary.status = SessionStatus::Completed;
            store
                .insert_session(&canary)
                .expect("insert canary session");
            store
                .conn
                .execute_batch(
                    "CREATE TABLE IF NOT EXISTS seed_additive_canary_table (id TEXT PRIMARY KEY);
                     ALTER TABLE projects ADD COLUMN additive_note TEXT;",
                )
                .expect("additive DDL");
        }
        let report = verify_probation_backward_compatibility(&snap, &ok_copy)
            .expect("additive evolution must pass backward-compatibility verifier");
        assert!(report.integrity_ok);
        assert_eq!(report.foreign_key_violations, 0);
        assert!(report.required_tables_intact);
        assert!(report.required_triggers_intact);
        assert!(report.preexisting_rows_intact);
        assert!(report.known_good_reopen_ok);
        assert!(report.rollback_probe_tx_ok);
        assert_eq!(report.post_canary_row_counts.get("sessions"), Some(&2));

        // #9604: refuse `seed_schema_baseline_version = '2'`.
        let bump_seed_dir = private_tempdir();
        let bump_seed_db = bump_seed_dir.path().join("seed.db");
        let snap_seed = snapshot_seed_db_for_probation(&src_db, &bump_seed_db).expect("snap");
        {
            let conn = Connection::open(&bump_seed_db).expect("raw open");
            conn.execute(
                "UPDATE daemon_settings SET value = '2' WHERE key = ?1",
                [SEED_SCHEMA_BASELINE_VERSION_KEY],
            )
            .expect("bump seed_schema_baseline_version");
        }
        let err = verify_probation_backward_compatibility(&snap_seed, &bump_seed_db)
            .expect_err("bumped seed_schema_baseline_version must fail closed");
        assert_eq!(
            probation_error_code(&err),
            Some(ERR_PROBATION_SCHEMA_VERSION_ADVANCED)
        );

        // #9604: refuse `PRAGMA user_version = 999`.
        let bump_uv_dir = private_tempdir();
        let bump_uv_db = bump_uv_dir.path().join("seed.db");
        let snap_uv = snapshot_seed_db_for_probation(&src_db, &bump_uv_db).expect("snap");
        {
            let conn = Connection::open(&bump_uv_db).expect("raw open");
            conn.pragma_update(None, "user_version", 999)
                .expect("bump user_version");
        }
        let err = verify_probation_backward_compatibility(&snap_uv, &bump_uv_db)
            .expect_err("bumped user_version must fail closed");
        assert_eq!(
            probation_error_code(&err),
            Some(ERR_PROBATION_SCHEMA_VERSION_ADVANCED)
        );

        // #9604: refuse dropped immutability/no-delete trigger.
        let trig_dir = private_tempdir();
        let trig_db = trig_dir.path().join("seed.db");
        let snap_trig = snapshot_seed_db_for_probation(&src_db, &trig_db).expect("snap");
        {
            let conn = Connection::open(&trig_db).expect("raw open");
            conn.execute_batch("DROP TRIGGER issues_no_delete;")
                .expect("drop trigger");
        }
        let err = verify_probation_backward_compatibility(&snap_trig, &trig_db)
            .expect_err("dropped trigger must fail closed");
        assert_eq!(
            probation_error_code(&err),
            Some(ERR_PROBATION_CATALOG_INCOMPATIBLE)
        );

        // #9604: refuse corrupted pre-existing row even when row count stays identical.
        let corrupt_dir = private_tempdir();
        let corrupt_db = corrupt_dir.path().join("seed.db");
        let snap_corrupt = snapshot_seed_db_for_probation(&src_db, &corrupt_db).expect("snap");
        {
            let conn = Connection::open(&corrupt_db).expect("raw open");
            Store::register_sql_functions(&conn).expect("register fns");
            conn.execute(
                "UPDATE sessions SET query = 'tampered-query' WHERE id = ?1",
                [session_id.to_string()],
            )
            .expect("corrupt session query");
        }
        let err = verify_probation_backward_compatibility(&snap_corrupt, &corrupt_db)
            .expect_err("corrupted pre-existing session must fail closed");
        assert_eq!(
            probation_error_code(&err),
            Some(ERR_PROBATION_ROWS_LOST_OR_CORRUPTED)
        );

        // #9604: refuse clearing `projects.description` or `projects.context_files` on a pre-existing project (full baseline column coverage).
        let proj_desc_dir = private_tempdir();
        let proj_desc_db = proj_desc_dir.path().join("seed.db");
        let snap_proj_desc = snapshot_seed_db_for_probation(&src_db, &proj_desc_db).expect("snap");
        {
            let conn = Connection::open(&proj_desc_db).expect("raw open");
            conn.execute(
                "UPDATE projects SET description = NULL WHERE id = ?1",
                [project_id.to_string()],
            )
            .expect("clear projects.description");
        }
        let err = verify_probation_backward_compatibility(&snap_proj_desc, &proj_desc_db)
            .expect_err("clearing projects.description on pre-existing project must fail closed");
        assert_eq!(
            probation_error_code(&err),
            Some(ERR_PROBATION_ROWS_LOST_OR_CORRUPTED)
        );

        let proj_ctx_dir = private_tempdir();
        let proj_ctx_db = proj_ctx_dir.path().join("seed.db");
        let snap_proj_ctx = snapshot_seed_db_for_probation(&src_db, &proj_ctx_db).expect("snap");
        {
            let conn = Connection::open(&proj_ctx_db).expect("raw open");
            conn.execute(
                "UPDATE projects SET context_files = NULL WHERE id = ?1",
                [project_id.to_string()],
            )
            .expect("clear projects.context_files");
        }
        let err = verify_probation_backward_compatibility(&snap_proj_ctx, &proj_ctx_db)
            .expect_err("clearing projects.context_files on pre-existing project must fail closed");
        assert_eq!(
            probation_error_code(&err),
            Some(ERR_PROBATION_ROWS_LOST_OR_CORRUPTED)
        );

        // #9604: refuse mutating status on a pre-existing terminal (`Completed`) session.
        let term_sess_dir = private_tempdir();
        let term_sess_db = term_sess_dir.path().join("seed.db");
        let snap_term_sess = snapshot_seed_db_for_probation(&src_db, &term_sess_db).expect("snap");
        {
            let conn = Connection::open(&term_sess_db).expect("raw open");
            Store::register_sql_functions(&conn).expect("register fns");
            conn.execute(
                "UPDATE sessions SET status = 'Interrupted' WHERE id = ?1",
                [session_id.to_string()],
            )
            .expect("alter terminal session status");
        }
        let err = verify_probation_backward_compatibility(&snap_term_sess, &term_sess_db)
            .expect_err("altering terminal session status must fail closed");
        assert_eq!(
            probation_error_code(&err),
            Some(ERR_PROBATION_ROWS_LOST_OR_CORRUPTED)
        );

        // #9604: allow startup crash-recovery reconciliation on a pre-existing non-terminal (`Running`) session while still failing closed if its immutable metadata changes.
        let nonterm_src_dir = private_tempdir();
        let nonterm_src_db = nonterm_src_dir.path().join("seed.db");
        let (nt_proj_id, _, _, _) = populate_core_seed_db(&nonterm_src_db);
        let running_session_id = {
            let store = Store::open_seed(&nonterm_src_db).expect("open nonterm src");
            let mut running = make_test_session();
            running.provider = SessionProvider::Claude;
            running.project_id = Some(nt_proj_id);
            running.status = SessionStatus::Running;
            running.title = Some("in-flight session".to_string());
            store.insert_session(&running).expect("insert running");
            running.id
        };
        let nonterm_ok_dir = private_tempdir();
        let nonterm_ok_db = nonterm_ok_dir.path().join("seed.db");
        let snap_nonterm =
            snapshot_seed_db_for_probation(&nonterm_src_db, &nonterm_ok_db).expect("snap");
        {
            let conn = Connection::open(&nonterm_ok_db).expect("raw open");
            Store::register_sql_functions(&conn).expect("register fns");
            let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
            conn.execute(
                "UPDATE sessions SET status = 'Interrupted', stop_reason = 'daemon_died_turn_cut_off', updated_at = ?1 WHERE id = ?2",
                params![&now, running_session_id.to_string()],
            )
            .expect("reconcile running session");
        }
        let nt_report = verify_probation_backward_compatibility(&snap_nonterm, &nonterm_ok_db)
            .expect("startup recovery of non-terminal Running session must pass");
        assert!(nt_report.preexisting_rows_intact);

        let nonterm_bad_dir = private_tempdir();
        let nonterm_bad_db = nonterm_bad_dir.path().join("seed.db");
        let snap_nonterm_bad =
            snapshot_seed_db_for_probation(&nonterm_src_db, &nonterm_bad_db).expect("snap");
        {
            let conn = Connection::open(&nonterm_bad_db).expect("raw open");
            Store::register_sql_functions(&conn).expect("register fns");
            conn.execute(
                "UPDATE sessions SET title = 'wiped-title' WHERE id = ?1",
                [running_session_id.to_string()],
            )
            .expect("corrupt non-terminal session title");
        }
        let err = verify_probation_backward_compatibility(&snap_nonterm_bad, &nonterm_bad_db)
            .expect_err("corrupting non-terminal session title must fail closed");
        assert_eq!(
            probation_error_code(&err),
            Some(ERR_PROBATION_ROWS_LOST_OR_CORRUPTED)
        );

        // #9604: refuse `foreign_key_check` violation.
        let fk_dir = private_tempdir();
        let fk_db = fk_dir.path().join("seed.db");
        let snap_fk = snapshot_seed_db_for_probation(&src_db, &fk_db).expect("snap");
        {
            let conn = Connection::open(&fk_db).expect("raw open");
            Store::register_sql_functions(&conn).expect("register fns");
            conn.execute_batch("PRAGMA foreign_keys = OFF;")
                .expect("disable fk");
            conn.execute(
                "INSERT INTO conversation_events (session_id, sequence, event_type, role, content, created_at)
                 VALUES (?1, 1, 'Message', 'User', 'orphan', ?2)",
                params![
                    Uuid::new_v4().to_string(),
                    Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true)
                ],
            )
            .expect("insert orphan event");
        }
        let err = verify_probation_backward_compatibility(&snap_fk, &fk_db)
            .expect_err("foreign_key_check violation must fail closed");
        assert_eq!(
            probation_error_code(&err),
            Some(ERR_PROBATION_INTEGRITY_FAILED)
        );
    }

    #[test]
    fn verify_probation_passes_across_four_column_to_six_column_launch_provenance_upgrade() {
        let src_dir = private_tempdir();
        let src_db = src_dir.path().join("seed-l32.db");
        let (project_id, pre_session_id, _, _) = populate_core_seed_db(&src_db);

        // #9668: Rewrite `seed_session_launch_provenance` on source DB to the exact L32 4-column DDL.
        {
            let conn = Connection::open(&src_db).expect("open source db");
            Store::register_sql_functions(&conn).expect("register sql fns");
            let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
            conn.execute_batch(
                "DROP TABLE seed_session_launch_provenance;
                 CREATE TABLE seed_session_launch_provenance (
                     session_id TEXT PRIMARY KEY NOT NULL CHECK(rsi_uuid_is_canonical(session_id))
                         REFERENCES sessions(id) ON DELETE RESTRICT,
                     launch_working_dir TEXT NOT NULL
                         CHECK(length(CAST(launch_working_dir AS BLOB)) BETWEEN 1 AND 4096
                               AND instr(launch_working_dir, char(0)) = 0),
                     launch_project_id TEXT
                         CHECK(launch_project_id IS NULL OR rsi_uuid_is_canonical(launch_project_id)),
                     recorded_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(recorded_at))
                 );
                 CREATE INDEX idx_seed_session_launch_provenance_project
                     ON seed_session_launch_provenance(launch_project_id, session_id);
                 CREATE TRIGGER seed_session_launch_provenance_no_update
                     BEFORE UPDATE ON seed_session_launch_provenance
                     BEGIN SELECT RAISE(ABORT, 'seed session launch provenance is immutable'); END;
                 CREATE TRIGGER seed_session_launch_provenance_no_delete
                     BEFORE DELETE ON seed_session_launch_provenance
                     BEGIN SELECT RAISE(ABORT, 'seed session launch provenance is retained'); END;",
            )
            .expect("recreate 4-column table");
            conn.execute(
                "INSERT INTO seed_session_launch_provenance \
                 (session_id, launch_working_dir, launch_project_id, recorded_at) \
                 VALUES (?1, '/var/tmp/probation-repo', ?2, ?3)",
                params![pre_session_id.to_string(), project_id.to_string(), &now],
            )
            .expect("insert 4-column provenance row");
        }

        let canary_dir = private_tempdir();
        let canary_db = canary_dir.path().join("seed.db");
        let snapshot =
            snapshot_seed_db_for_probation(&src_db, &canary_db).expect("snapshot 4-column db");
        assert_eq!(
            snapshot
                .table_columns
                .get("seed_session_launch_provenance")
                .map(Vec::len),
            Some(4)
        );

        let canary_session_id = {
            let upgraded = Store::open_seed(&canary_db).expect("canary open_seed upgrades 4->6");
            let pre_row = upgraded
                .get_session_launch_provenance(pre_session_id)
                .expect("read pre-existing provenance")
                .expect("pre-existing row");
            assert_eq!(pre_row.model_pinned_by_operator, None);
            assert_eq!(pre_row.effort_pinned_by_operator, None);

            let mut canary = make_test_session();
            canary.project_id = Some(project_id);
            canary.status = SessionStatus::Completed;
            upgraded
                .insert_session(&canary)
                .expect("insert canary session");
            let canary_prov = upgraded
                .record_session_launch_provenance(
                    canary.id,
                    "/var/tmp/probation-canary",
                    Some(project_id),
                    true,
                    false,
                )
                .expect("record 6-column canary provenance");
            assert_eq!(canary_prov.model_pinned_by_operator, Some(true));
            assert_eq!(canary_prov.effort_pinned_by_operator, Some(false));
            canary.id
        };

        let report = verify_probation_backward_compatibility(&snapshot, &canary_db)
            .expect("4-column -> 6-column upgrade must pass probation compatibility verifier");
        assert!(report.integrity_ok);
        assert_eq!(report.foreign_key_violations, 0);
        assert_eq!(
            report.post_canary_user_version,
            SEED_SCHEMA_BASELINE_VERSION
        );
        assert_eq!(
            report.post_canary_seed_version,
            SEED_SCHEMA_BASELINE_VERSION
        );
        assert!(report.required_tables_intact);
        assert!(report.required_triggers_intact);
        assert!(report.preexisting_rows_intact);
        assert!(report.known_good_reopen_ok);
        assert!(report.rollback_probe_tx_ok);

        let ro = Store::open_read_only_observer(&canary_db).expect("ro observer on canary");
        let pre = ro
            .get_session_launch_provenance(pre_session_id)
            .expect("read pre")
            .expect("pre row");
        assert_eq!(pre.model_pinned_by_operator, None);
        assert_eq!(pre.effort_pinned_by_operator, None);
        let post = ro
            .get_session_launch_provenance(canary_session_id)
            .expect("read canary")
            .expect("canary row");
        assert_eq!(post.model_pinned_by_operator, Some(true));
        assert_eq!(post.effort_pinned_by_operator, Some(false));
    }
}
