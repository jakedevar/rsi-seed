pub mod backup;
pub mod cache;
pub mod candidates;
pub mod chunks;
pub mod failpoint;
pub mod format;
#[cfg(any(test, feature = "test-seam"))]
pub mod live_connections;
pub mod pass_types;
pub mod verification;
pub mod writer;

use rsid_core::error::DaemonError;
use std::fmt;
use std::path::{Path, PathBuf};

/// A failed cold-archive step: a stable machine-readable `code` (recorded on the
/// session or run row and used as the friction signature `cold_archive:<code>`)
/// and a human `detail`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColdError {
    pub code: &'static str,
    pub detail: String,
}

impl ColdError {
    #[must_use]
    pub fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

impl fmt::Display for ColdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

impl std::error::Error for ColdError {}

impl From<rusqlite::Error> for ColdError {
    fn from(error: rusqlite::Error) -> Self {
        Self::new("cold_archive_sqlite", error.to_string())
    }
}

impl From<std::io::Error> for ColdError {
    fn from(error: std::io::Error) -> Self {
        Self::new("cold_archive_io", error.to_string())
    }
}

impl From<serde_json::Error> for ColdError {
    fn from(error: serde_json::Error) -> Self {
        Self::new("cold_archive_json", error.to_string())
    }
}

impl From<ColdError> for DaemonError {
    fn from(error: ColdError) -> Self {
        Self::Store(error.to_string())
    }
}

pub type ColdResult<T> = Result<T, ColdError>;

/// The operator's cold-archive settings at the start of a pass.
#[derive(Debug, Clone)]
pub struct ColdSettings {
    pub enabled: bool,
    pub after_days: u32,
    /// The resolved archive directory (never empty).
    pub dir: PathBuf,
    /// Directories the archive must never resolve into (the sandbox base, #2435):
    /// a pass resolves `dir` (symlinks and `..` followed) and refuses one that
    /// lands inside any of them before it creates a file.
    pub forbidden_roots: Vec<PathBuf>,
}

/// The archive directory for the `cold_archive_dir` setting: the configured
/// absolute path, or `<directory of the database>/archive` when it is empty.
#[must_use]
pub fn resolve_archive_dir(configured: &str, database_path: Option<&Path>) -> PathBuf {
    let configured = configured.trim();
    if !configured.is_empty() {
        return PathBuf::from(configured);
    }
    database_path
        .and_then(Path::parent)
        .map_or_else(|| PathBuf::from("archive"), |parent| parent.join("archive"))
}

/// What a pass does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColdMode {
    /// Write and verify archive chunks for the cold set; delete nothing.
    Stage,
    /// Re-read every staged chunk and check it against its manifest.
    Verify,
    /// Stage and verify, then delete the verified rows from the live database
    /// (P6, slice S4) and reclaim their pages.
    Move,
    /// Shrink the live database file. Never runs in the live daemon: a request
    /// is recorded and an isolated helper process runs it at the next
    /// supervised restart (plan §5, review #2398).
    Compact,
}

impl ColdMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stage => "stage",
            Self::Verify => "verify",
            Self::Move => "move",
            Self::Compact => "compact",
        }
    }

    /// Parses a `RunColdArchiveNow` mode.
    #[must_use]
    pub fn parse(mode: &str) -> Option<Self> {
        match mode {
            "stage" => Some(Self::Stage),
            "verify" => Some(Self::Verify),
            "move" => Some(Self::Move),
            "compact" => Some(Self::Compact),
            _ => None,
        }
    }
}
