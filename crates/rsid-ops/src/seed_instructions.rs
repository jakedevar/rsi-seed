// #9599: Editable, logged, reversible local Seed instruction slots (P5 / D3c)
// #9599: stored under `<SEED_HOME>/grown/` outside every repository and worker grant.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use chrono::SecondsFormat;
#[cfg(unix)]
use rsi_common::asset_fs::AssetDir;
use rsi_common::external_report::remote_identifiers;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::error::{DaemonError, Result};
use crate::launch_config::LaunchConfig;

/// #9599: Directory under `<SEED_HOME>` holding grown local state.
pub const GROWN_DIR_NAME: &str = "grown";
/// #9599: Subdirectory under `<SEED_HOME>/grown` holding local instruction slots.
pub const INSTRUCTIONS_DIR_NAME: &str = "instructions";
/// #9599: Personal-scope instruction directory under `<SEED_HOME>/grown/instructions`.
pub const PERSONAL_DIR_NAME: &str = "personal";
/// #9599: Project-scoped instruction directory under `<SEED_HOME>/grown/instructions`.
pub const PROJECTS_DIR_NAME: &str = "projects";
/// #9599: Immutable revision snapshot directory under `<SEED_HOME>/grown`.
pub const REVISIONS_DIR_NAME: &str = "revisions";
/// #9599: Private per-invocation runtime prompt directory under `<SEED_HOME>/grown`.
pub const RUNTIME_DIR_NAME: &str = "runtime";
/// #9599: Append-only audit ledger filename under `<SEED_HOME>/grown`.
pub const LEDGER_FILENAME: &str = "ledger.jsonl";
/// #9599: Advisory lock filename under `<SEED_HOME>/grown`.
const LOCK_FILENAME: &str = ".lock";

/// #9599: 2 KiB total byte cap per scope (`personal` or one `projects/<project_id>`).
pub const MAX_SCOPE_BYTES: usize = 2048;
/// #9599: Revision snapshot format version.
pub const REVISION_SCHEMA_VERSION: u32 = 1;
/// #9599: Upper bound when reading `ledger.jsonl` into memory.
const MAX_LEDGER_READ_BYTES: u64 = 16 * 1024 * 1024;
/// #9599: Upper bound when reading one revision snapshot JSON file.
const MAX_REVISION_READ_BYTES: u64 = 256 * 1024;
/// #9599: Minimum character length for case-insensitive whole-word project identifier matching.
const MIN_PROJECT_IDENTIFIER_CHARS: usize = 3;
/// #9599: Minimum character length for exact case-sensitive short project names.
const MIN_SHORT_PROJECT_NAME_CHARS: usize = 2;
/// #9599: Minimum character length for registered project ticket prefixes (e.g. `AB-1`, `ENG-42`).
const MIN_TICKET_PREFIX_CHARS: usize = 2;
/// #9599: Common lowercase 2-letter English words excluded from short exact-name matching.
const SHORT_NAME_LOWER_STOPWORDS: &[&str] = &[
    "an", "as", "at", "be", "by", "do", "he", "if", "in", "is", "it", "me", "my", "no", "of", "on",
    "or", "so", "to", "up", "us", "we",
];

/// #9599: Refusal code when a scope's total slot bytes exceed [`MAX_SCOPE_BYTES`].
pub const CODE_SCOPE_CAP_EXCEEDED: &str = "instruction_scope_cap_exceeded";
/// #9599: Refusal code when a `personal` slot leaks registered project identifiers.
pub const CODE_PERSONAL_PROJECT_CONTENT: &str = "personal_instructions_contain_project_content";
/// #9599: Refusal code when a revert conflicts with current digest or LIFO history.
pub const CODE_REVERT_CONFLICT: &str = "instruction_revert_conflict";
/// #9599: Refusal code when a target revision snapshot does not exist.
pub const CODE_REVISION_NOT_FOUND: &str = "instruction_revision_not_found";
/// #9599: Refusal code when a symlink is encountered under `<SEED_HOME>/grown`.
pub const CODE_SYMLINK_REFUSED: &str = "instruction_symlink_refused";
/// #9599: Refusal code when a non-regular file (FIFO, socket, dir) is encountered where a file is expected.
pub const CODE_NOT_REGULAR_FILE: &str = "instruction_not_regular_file";
/// #9599: Refusal code when slot content contains NUL bytes or fails validation.
pub const CODE_INVALID_CONTENT: &str = "instruction_invalid_content";
/// #9599: Refusal code when a slot file on disk is not valid UTF-8.
pub const CODE_NOT_UTF8: &str = "instruction_not_utf8";
/// #9599: Refusal code when an edit/clear/revert reason is empty.
pub const CODE_INVALID_REASON: &str = "instruction_invalid_reason";
/// #9599: Refusal code when ledger or revision state is structurally corrupt.
pub const CODE_CORRUPT_STORE: &str = "instruction_store_corrupt";
/// #9599: Refusal code when on-disk `.md` slot digests disagree with `ledger.jsonl` (unlogged edit/delete or missing ledger).
pub const CODE_LEDGER_INTEGRITY_MISMATCH: &str = "instruction_ledger_integrity_mismatch";

fn refuse(code: &str, detail: impl std::fmt::Display) -> DaemonError {
    DaemonError::InvalidParam(format!("{code}: {detail}"))
}

/// #9599: Typed Harness² local instruction slots rendered in fixed canonical order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeedInstructionSlot {
    BaseRules,
    ToolGuidance,
    Guardrails,
    Verifiers,
}

impl SeedInstructionSlot {
    /// #9599: Fixed canonical rendering and hashing order (`P6` prefix-cache determinism).
    pub const ALL: [Self; 4] = [
        Self::BaseRules,
        Self::ToolGuidance,
        Self::Guardrails,
        Self::Verifiers,
    ];

    /// #9599: Stable snake_case identifier.
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::BaseRules => "base_rules",
            Self::ToolGuidance => "tool_guidance",
            Self::Guardrails => "guardrails",
            Self::Verifiers => "verifiers",
        }
    }

    /// #9599: Markdown filename within a scope directory.
    #[must_use]
    pub const fn filename(self) -> &'static str {
        match self {
            Self::BaseRules => "base_rules.md",
            Self::ToolGuidance => "tool_guidance.md",
            Self::Guardrails => "guardrails.md",
            Self::Verifiers => "verifiers.md",
        }
    }

    /// #9599: Human-readable markdown heading label.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::BaseRules => "Base Rules",
            Self::ToolGuidance => "Tool Guidance",
            Self::Guardrails => "Guardrails",
            Self::Verifiers => "Verifiers",
        }
    }
}

impl std::fmt::Display for SeedInstructionSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.slug())
    }
}

impl FromStr for SeedInstructionSlot {
    type Err = DaemonError;

    fn from_str(raw: &str) -> Result<Self> {
        match raw.trim() {
            "base_rules" => Ok(Self::BaseRules),
            "tool_guidance" => Ok(Self::ToolGuidance),
            "guardrails" => Ok(Self::Guardrails),
            "verifiers" => Ok(Self::Verifiers),
            other => Err(refuse(
                CODE_INVALID_CONTENT,
                format!("unknown instruction slot {other:?}"),
            )),
        }
    }
}

/// #9599: Hierarchical instruction scope (`personal -> project` inheritance).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SeedInstructionScope {
    Personal,
    Project { project_id: Uuid },
}

impl SeedInstructionScope {
    #[must_use]
    pub const fn is_personal(self) -> bool {
        matches!(self, Self::Personal)
    }

    #[must_use]
    pub const fn project_id(self) -> Option<Uuid> {
        match self {
            Self::Personal => None,
            Self::Project { project_id } => Some(project_id),
        }
    }

    #[must_use]
    pub fn canonical_label(self) -> String {
        match self {
            Self::Personal => PERSONAL_DIR_NAME.to_string(),
            Self::Project { project_id } => format!("project:{project_id}"),
        }
    }
}

/// #9599: Mutation kind recorded in revision snapshots and `ledger.jsonl`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeedInstructionOperation {
    Edit,
    Clear,
    Revert,
}

/// #9599: Registered project identifiers refused on `personal`-scope writes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisteredProjectDescriptor {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub basename: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remote_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remote_tokens: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ticket_prefixes: Vec<String>,
}

impl RegisteredProjectDescriptor {
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }

    #[must_use]
    pub fn with_basename(mut self, basename: impl Into<String>) -> Self {
        self.basename = Some(basename.into());
        self
    }

    #[must_use]
    pub fn with_remote_url(mut self, url: impl Into<String>) -> Self {
        self.remote_urls.push(url.into());
        self
    }

    #[must_use]
    pub fn with_remote_token(mut self, token: impl Into<String>) -> Self {
        self.remote_tokens.push(token.into());
        self
    }

    #[must_use]
    pub fn with_ticket_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.ticket_prefixes.push(prefix.into());
        self
    }
}

/// #9599: Request to write or replace one instruction slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeedInstructionEditRequest {
    pub scope: SeedInstructionScope,
    pub slot: SeedInstructionSlot,
    pub content: String,
    pub reason: String,
    pub motivation: Option<String>,
}

/// #9599: Request to clear (remove) one instruction slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeedInstructionClearRequest {
    pub scope: SeedInstructionScope,
    pub slot: SeedInstructionSlot,
    pub reason: String,
    pub motivation: Option<String>,
}

/// #9599: Immutable revision snapshot saved at `<SEED_HOME>/grown/revisions/<change_id>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedInstructionRevision {
    pub schema_version: u32,
    pub change_id: Uuid,
    pub timestamp: String,
    pub operation: SeedInstructionOperation,
    pub scope: SeedInstructionScope,
    pub slot: SeedInstructionSlot,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub motivation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reverted_change_id: Option<Uuid>,
}

/// #9599: One JSONL audit entry appended to `<SEED_HOME>/grown/ledger.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedInstructionLedgerEntry {
    pub change_id: Uuid,
    pub timestamp: String,
    pub operation: SeedInstructionOperation,
    pub scope: SeedInstructionScope,
    pub slot: SeedInstructionSlot,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub motivation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reverted_change_id: Option<Uuid>,
}

/// #9599: Receipt returned by `apply_slot_edit`, `clear_slot`, and `revert_change`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeedInstructionChangeReceipt {
    pub entry: SeedInstructionLedgerEntry,
    pub revision_path: PathBuf,
    pub slot_path: PathBuf,
    pub scope_total_bytes: usize,
}

/// #9599: One non-empty slot included in an effective rendered instruction bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedSlotEntry {
    pub scope: SeedInstructionScope,
    pub slot: SeedInstructionSlot,
    pub content: String,
    pub digest: String,
}

/// #9599: Deterministically rendered `personal -> project` instruction bundle with `sha256:<hex>` digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveSeedInstructions {
    pub digest: String,
    pub rendered: String,
    pub slots: Vec<RenderedSlotEntry>,
    pub personal_bytes: usize,
    pub project_bytes: usize,
}

/// #9599: Compute `sha256:<lowercase hex>` for raw bytes.
#[must_use]
pub fn sha256_digest(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    format!("sha256:{}", hex::encode(digest))
}

fn opt_content_digest(content: Option<&str>) -> Option<String> {
    content.map(|text| sha256_digest(text.as_bytes()))
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn validate_reason(reason: &str) -> Result<String> {
    let trimmed = reason.trim();
    if trimmed.is_empty() {
        return Err(refuse(
            CODE_INVALID_REASON,
            "instruction change reason must not be empty",
        ));
    }
    if trimmed.contains('\0') {
        return Err(refuse(
            CODE_INVALID_REASON,
            "instruction change reason must not contain NUL bytes",
        ));
    }
    Ok(trimmed.to_string())
}

fn normalize_motivation(motivation: Option<&str>) -> Result<Option<String>> {
    match motivation.map(str::trim).filter(|m| !m.is_empty()) {
        None => Ok(None),
        Some(value) => {
            if value.contains('\0') {
                return Err(refuse(
                    CODE_INVALID_REASON,
                    "instruction change motivation must not contain NUL bytes",
                ));
            }
            Ok(Some(value.to_string()))
        }
    }
}

fn validate_slot_content(content: &str) -> Result<()> {
    if content.as_bytes().contains(&0) {
        return Err(refuse(
            CODE_INVALID_CONTENT,
            "instruction slot content must not contain NUL bytes",
        ));
    }
    if content.len() > MAX_SCOPE_BYTES {
        return Err(refuse(
            CODE_SCOPE_CAP_EXCEEDED,
            format!(
                "slot content ({} bytes) exceeds the {MAX_SCOPE_BYTES}-byte per-scope cap",
                content.len()
            ),
        ));
    }
    Ok(())
}

/// #9599: Refuse fail-closed if `personal` slot text leaks registered project identifiers.
pub fn check_personal_scope_hygiene(
    content: &str,
    registered_projects: &[RegisteredProjectDescriptor],
) -> Result<()> {
    if content.is_empty() || registered_projects.is_empty() {
        return Ok(());
    }
    let lowered = content.to_lowercase();
    let mut identifiers: Vec<String> = Vec::new();
    let mut short_exact_names: Vec<String> = Vec::new();
    let mut ticket_prefixes: Vec<String> = Vec::new();

    for project in registered_projects {
        if let Some(raw_path) = project.path.as_deref() {
            let trimmed = raw_path.trim().trim_end_matches(['/', '\\']);
            if trimmed.chars().count() >= MIN_PROJECT_IDENTIFIER_CHARS {
                if lowered.contains(&trimmed.to_lowercase()) {
                    return Err(refuse(
                        CODE_PERSONAL_PROJECT_CONTENT,
                        "personal scope instructions must not contain a registered project path",
                    ));
                }
                if let Some(base) = trimmed.rsplit(['/', '\\']).next() {
                    push_project_name_candidate(base, &mut identifiers, &mut short_exact_names);
                }
            }
        }
        if let Some(base) = project.basename.as_deref() {
            push_project_name_candidate(base, &mut identifiers, &mut short_exact_names);
        }
        push_project_name_candidate(&project.name, &mut identifiers, &mut short_exact_names);
        for url in &project.remote_urls {
            let trimmed = url.trim();
            if trimmed.chars().count() >= MIN_PROJECT_IDENTIFIER_CHARS {
                identifiers.push(trimmed.to_string());
            }
            identifiers.extend(remote_identifiers(trimmed));
        }
        for token in &project.remote_tokens {
            identifiers.push(token.clone());
        }
        for prefix in &project.ticket_prefixes {
            let cleaned = prefix.trim().trim_end_matches('-');
            if cleaned.len() >= MIN_TICKET_PREFIX_CHARS
                && cleaned.chars().all(|c| c.is_ascii_alphanumeric())
            {
                ticket_prefixes.push(cleaned.to_ascii_uppercase());
            }
        }
    }

    if let Some(category) = find_leaked_identifier(content, &identifiers) {
        return Err(refuse(
            CODE_PERSONAL_PROJECT_CONTENT,
            format!("personal scope instructions must not reference {category}"),
        ));
    }

    if contains_short_exact_project_name(content, &short_exact_names) {
        return Err(refuse(
            CODE_PERSONAL_PROJECT_CONTENT,
            "personal scope instructions must not reference a registered short project identifier",
        ));
    }

    if contains_registered_ticket_key(content, &ticket_prefixes) {
        return Err(refuse(
            CODE_PERSONAL_PROJECT_CONTENT,
            "personal scope instructions must not reference a registered project ticket prefix",
        ));
    }

    Ok(())
}

fn push_project_name_candidate(
    raw: &str,
    identifiers: &mut Vec<String>,
    short_exact_names: &mut Vec<String>,
) {
    let trimmed = raw.trim();
    let chars = trimmed.chars().count();
    if chars >= MIN_PROJECT_IDENTIFIER_CHARS {
        identifiers.push(trimmed.to_string());
    } else if chars >= MIN_SHORT_PROJECT_NAME_CHARS
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        && !SHORT_NAME_LOWER_STOPWORDS.contains(&trimmed)
    {
        short_exact_names.push(trimmed.to_string());
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn contains_whole_word_in_haystack(haystack: &str, needle: &str) -> bool {
    let first_word = needle.chars().next().is_some_and(is_word_char);
    let last_word = needle.chars().next_back().is_some_and(is_word_char);
    let mut offset = 0;
    while let Some(pos) = haystack[offset..].find(needle) {
        let start = offset + pos;
        let end = start + needle.len();
        let before_word = haystack[..start]
            .chars()
            .next_back()
            .is_some_and(is_word_char);
        let after_word = haystack[end..].chars().next().is_some_and(is_word_char);
        if !((first_word && before_word) || (last_word && after_word)) {
            return true;
        }
        let step = haystack[start..].chars().next().map_or(1, char::len_utf8);
        offset = start + step;
    }
    false
}

fn find_leaked_identifier(content: &str, raw_identifiers: &[String]) -> Option<&'static str> {
    let mut deduped: BTreeSet<String> = BTreeSet::new();
    for raw in raw_identifiers {
        let trimmed = raw.trim();
        if trimmed.chars().count() >= MIN_PROJECT_IDENTIFIER_CHARS {
            deduped.insert(trimmed.to_lowercase());
        }
    }
    if deduped.is_empty() {
        return None;
    }
    let lowered = content.to_lowercase();
    for needle in &deduped {
        if contains_whole_word_in_haystack(&lowered, needle.as_str()) {
            return Some("a registered project identifier");
        }
    }
    None
}

fn contains_short_exact_project_name(content: &str, raw_short_names: &[String]) -> bool {
    let mut deduped: BTreeSet<&str> = BTreeSet::new();
    for name in raw_short_names {
        deduped.insert(name.as_str());
    }
    for needle in deduped {
        if contains_whole_word_in_haystack(content, needle) {
            return true;
        }
    }
    false
}

fn contains_registered_ticket_key(content: &str, prefixes_upper: &[String]) -> bool {
    if prefixes_upper.is_empty() {
        return false;
    }
    let bytes = content.as_bytes();
    let upper = content.to_ascii_uppercase();
    let upper_bytes = upper.as_bytes();
    for prefix in prefixes_upper {
        let needle = format!("{prefix}-");
        let mut offset = 0;
        while let Some(pos) = upper[offset..].find(&needle) {
            let start = offset + pos;
            let after_dash = start + needle.len();
            let boundary_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
            let digit_after = upper_bytes.get(after_dash).is_some_and(u8::is_ascii_digit);
            if boundary_ok && digit_after {
                return true;
            }
            offset = start + 1;
        }
    }
    false
}

/// #9599: Resolve the logical filesystem path for a slot (for receipts/diagnostics).
#[must_use]
pub fn slot_path(
    seed_home: &Path,
    scope: SeedInstructionScope,
    slot: SeedInstructionSlot,
) -> PathBuf {
    let base = seed_home.join(GROWN_DIR_NAME).join(INSTRUCTIONS_DIR_NAME);
    match scope {
        SeedInstructionScope::Personal => base.join(PERSONAL_DIR_NAME).join(slot.filename()),
        SeedInstructionScope::Project { project_id } => base
            .join(PROJECTS_DIR_NAME)
            .join(project_id.to_string())
            .join(slot.filename()),
    }
}

/// #9599: Resolve the logical filesystem path for a revision snapshot (for receipts/diagnostics).
#[must_use]
pub fn revision_path(seed_home: &Path, change_id: Uuid) -> PathBuf {
    seed_home
        .join(GROWN_DIR_NAME)
        .join(REVISIONS_DIR_NAME)
        .join(format!("{change_id}.json"))
}

/// #9599: Resolve the logical filesystem path for `ledger.jsonl`.
#[must_use]
pub fn ledger_path(seed_home: &Path) -> PathBuf {
    seed_home.join(GROWN_DIR_NAME).join(LEDGER_FILENAME)
}

#[cfg(unix)]
mod fs_ops {
    use super::*;
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, linkat, openat, statat};
    use std::os::unix::fs::PermissionsExt;

    fn mode_0600() -> Mode {
        Mode::RUSR | Mode::WUSR
    }

    fn is_symlink_io_err(error: &std::io::Error) -> bool {
        error.raw_os_error() == Some(nix::libc::ELOOP)
    }

    fn classify_entry_error(
        parent: &AssetDir,
        name: &str,
        error: std::io::Error,
        context: &str,
    ) -> DaemonError {
        if is_symlink_io_err(&error) {
            return refuse(CODE_SYMLINK_REFUSED, format!("{context}: symlink refused"));
        }
        if let Ok(fd) = parent.try_clone_file()
            && let Ok(stat) = statat(&fd, name, AtFlags::SYMLINK_NOFOLLOW)
        {
            let ftype = FileType::from_raw_mode(stat.st_mode as _);
            if ftype == FileType::Symlink {
                return refuse(CODE_SYMLINK_REFUSED, format!("{context}: symlink refused"));
            }
            if ftype != FileType::RegularFile && ftype != FileType::Directory {
                return refuse(
                    CODE_NOT_REGULAR_FILE,
                    format!("{context}: special file refused"),
                );
            }
        }
        if error.kind() == ErrorKind::InvalidInput
            || matches!(
                error.raw_os_error(),
                Some(nix::libc::ENOTDIR | nix::libc::ENXIO)
            )
        {
            return refuse(
                CODE_NOT_REGULAR_FILE,
                format!("{context}: unexpected file type"),
            );
        }
        DaemonError::Io(error)
    }

    pub(super) fn open_seed_home_existing(seed_home: &Path) -> Result<Option<AssetDir>> {
        match std::fs::canonicalize(seed_home) {
            Ok(canonical) => match AssetDir::open(&canonical) {
                Ok(dir) => Ok(Some(dir)),
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
                Err(error) => Err(DaemonError::Io(error)),
            },
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(DaemonError::Io(error)),
        }
    }

    pub(super) fn open_seed_home_create(seed_home: &Path) -> Result<AssetDir> {
        let dir = AssetDir::create_data_root(seed_home)?;
        Ok(dir)
    }

    pub(super) fn open_existing_dir(parent: &AssetDir, name: &str) -> Result<Option<AssetDir>> {
        match parent.open_dir(Path::new(name)) {
            Ok(dir) => Ok(Some(dir)),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(classify_entry_error(parent, name, error, name)),
        }
    }

    pub(super) fn ensure_dir_0700(parent: &AssetDir, name: &str) -> Result<AssetDir> {
        let parent_fd = parent.try_clone_file()?;
        match statat(&parent_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => {
                let ftype = FileType::from_raw_mode(stat.st_mode as _);
                if ftype == FileType::Symlink {
                    return Err(refuse(
                        CODE_SYMLINK_REFUSED,
                        format!("{name}: symlink directory refused"),
                    ));
                }
                if ftype != FileType::Directory {
                    return Err(refuse(
                        CODE_NOT_REGULAR_FILE,
                        format!("{name}: expected directory"),
                    ));
                }
            }
            Err(rustix::io::Errno::NOENT) => {}
            Err(error) => return Err(DaemonError::Io(error.into())),
        }
        let dir = parent
            .create_dir(Path::new(name))
            .map_err(|error| classify_entry_error(parent, name, error, name))?;
        let dir_fd = dir.try_clone_file()?;
        dir_fd.set_permissions(std::fs::Permissions::from_mode(0o700))?;
        sync_dir(parent)?;
        Ok(dir)
    }

    pub(super) fn read_regular_file_bounded(
        parent: &AssetDir,
        name: &str,
        max_bytes: u64,
        too_large_code: &str,
    ) -> Result<Option<Vec<u8>>> {
        let file = match parent.read_file(Path::new(name)) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(classify_entry_error(parent, name, error, name)),
        };
        let mut bytes = Vec::new();
        file.take(max_bytes.saturating_add(1))
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > max_bytes {
            return Err(refuse(
                too_large_code,
                format!("{name} exceeds the {max_bytes}-byte limit"),
            ));
        }
        Ok(Some(bytes))
    }

    pub(super) fn refuse_non_regular_target(parent: &AssetDir, name: &str) -> Result<()> {
        let parent_fd = parent.try_clone_file()?;
        match statat(&parent_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => {
                let ftype = FileType::from_raw_mode(stat.st_mode as _);
                if ftype == FileType::Symlink {
                    return Err(refuse(
                        CODE_SYMLINK_REFUSED,
                        format!("{name}: symlink refused"),
                    ));
                }
                if ftype != FileType::RegularFile {
                    return Err(refuse(
                        CODE_NOT_REGULAR_FILE,
                        format!("{name}: not a regular file"),
                    ));
                }
                Ok(())
            }
            Err(rustix::io::Errno::NOENT) => Ok(()),
            Err(error) => Err(DaemonError::Io(error.into())),
        }
    }

    // #9599: race-free immutable 0600 file creation via temp write+fsync + linkat (never clobbers).
    pub(super) fn atomic_create_immutable_0600(
        parent: &AssetDir,
        name: &str,
        bytes: &[u8],
    ) -> Result<()> {
        let parent_fd = parent.try_clone_file()?;
        let tmp_name = format!(".tmp-{}.part", Uuid::new_v4());
        let mut file = parent.create_file(Path::new(&tmp_name))?;
        let write_result = (|| -> std::io::Result<()> {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            file.write_all(bytes)?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(error) = write_result {
            drop(file);
            let _ = parent.remove_file(Path::new(&tmp_name));
            return Err(DaemonError::Io(error));
        }
        drop(file);
        let link_res = linkat(
            &parent_fd,
            tmp_name.as_str(),
            &parent_fd,
            name,
            AtFlags::empty(),
        );
        let _ = parent.remove_file(Path::new(&tmp_name));
        match link_res {
            Ok(()) => {
                sync_dir(parent)?;
                Ok(())
            }
            Err(rustix::io::Errno::EXIST) => Err(refuse(
                CODE_CORRUPT_STORE,
                format!("{name}: immutable file already exists"),
            )),
            Err(rustix::io::Errno::PERM | rustix::io::Errno::OPNOTSUPP) => {
                // #9599: fallback for filesystems without hard links still uses O_CREAT|O_EXCL|O_NOFOLLOW.
                create_exclusive_0600(parent, name, bytes)
            }
            Err(error) => Err(classify_entry_error(parent, name, error.into(), name)),
        }
    }

    // #9599: exclusive O_NOFOLLOW|O_CREAT|O_EXCL 0600 write + fsync + dir sync.
    pub(super) fn create_exclusive_0600(parent: &AssetDir, name: &str, bytes: &[u8]) -> Result<()> {
        let mut file = match parent.create_file(Path::new(name)) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                return Err(refuse(
                    CODE_CORRUPT_STORE,
                    format!("{name}: file already exists"),
                ));
            }
            Err(error) => return Err(classify_entry_error(parent, name, error, name)),
        };
        let write_result = (|| -> std::io::Result<()> {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            file.write_all(bytes)?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(error) = write_result {
            drop(file);
            let _ = parent.remove_file(Path::new(name));
            return Err(DaemonError::Io(error));
        }
        drop(file);
        sync_dir(parent)?;
        Ok(())
    }

    // #9599: stage & publish via renameat WITHOUT dir sync so callers only roll back pre-rename failures.
    pub(super) fn atomic_write_0600_publish(
        parent: &AssetDir,
        name: &str,
        bytes: &[u8],
    ) -> Result<()> {
        refuse_non_regular_target(parent, name)?;
        let tmp_name = format!(".tmp-{}.part", Uuid::new_v4());
        let mut file = parent.create_file(Path::new(&tmp_name))?;
        let write_result = (|| -> std::io::Result<()> {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            file.write_all(bytes)?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(error) = write_result {
            drop(file);
            let _ = parent.remove_file(Path::new(&tmp_name));
            return Err(DaemonError::Io(error));
        }
        drop(file);
        if let Err(error) = parent.rename(Path::new(&tmp_name), Path::new(name)) {
            let _ = parent.remove_file(Path::new(&tmp_name));
            return Err(DaemonError::Io(error));
        }
        Ok(())
    }

    // #9599: unlink a regular file WITHOUT dir sync so callers only roll back pre-unlink failures.
    pub(super) fn remove_regular_file_publish(parent: &AssetDir, name: &str) -> Result<bool> {
        refuse_non_regular_target(parent, name)?;
        match parent.remove_file(Path::new(name)) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            Err(error) => Err(classify_entry_error(parent, name, error, name)),
        }
    }

    pub(super) fn remove_regular_file(parent: &AssetDir, name: &str) -> Result<bool> {
        let removed = remove_regular_file_publish(parent, name)?;
        if removed {
            sync_dir(parent)?;
        }
        Ok(removed)
    }

    pub(super) fn list_dir_entries(
        dir: &AssetDir,
        limit: usize,
    ) -> Result<Vec<std::ffi::OsString>> {
        Ok(dir.entries(limit)?)
    }

    // #9599: pre-validated nonblocking regular-file handle for ledger.jsonl append & rollback.
    pub(super) struct PreparedLedgerAppend {
        file: std::fs::File,
        pre_append_len: u64,
    }

    impl PreparedLedgerAppend {
        pub(super) fn open(grown: &AssetDir) -> Result<Self> {
            let grown_fd = grown.try_clone_file()?;
            let file: std::fs::File = openat(
                &grown_fd,
                LEDGER_FILENAME,
                OFlags::RDWR
                    | OFlags::CREATE
                    | OFlags::APPEND
                    | OFlags::NOFOLLOW
                    | OFlags::NONBLOCK
                    | OFlags::CLOEXEC,
                mode_0600(),
            )
            .map_err(|error| {
                classify_entry_error(grown, LEDGER_FILENAME, error.into(), LEDGER_FILENAME)
            })?
            .into();
            let meta = file.metadata()?;
            if !meta.is_file() {
                return Err(refuse(
                    CODE_NOT_REGULAR_FILE,
                    format!("{LEDGER_FILENAME}: not a regular file"),
                ));
            }
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            Ok(Self {
                pre_append_len: meta.len(),
                file,
            })
        }

        pub(super) fn commit_line(&mut self, grown: &AssetDir, line: &str) -> Result<()> {
            let write_result = (|| -> Result<()> {
                self.file.write_all(line.as_bytes())?;
                self.file.write_all(b"\n")?;
                self.file.sync_all()?;
                sync_dir(grown)?;
                Ok(())
            })();
            if let Err(error) = write_result {
                if let Err(rb_err) = self.rollback(grown) {
                    return Err(DaemonError::Process(format!(
                        "{error}; ledger rollback failed ({rb_err})"
                    )));
                }
                return Err(error);
            }
            Ok(())
        }

        pub(super) fn rollback(&mut self, grown: &AssetDir) -> Result<()> {
            self.file.set_len(self.pre_append_len)?;
            self.file.sync_all()?;
            sync_dir(grown)?;
            Ok(())
        }
    }

    pub(super) fn acquire_lock(grown: &AssetDir) -> Result<std::fs::File> {
        let grown_fd = grown.try_clone_file()?;
        let file: std::fs::File = openat(
            &grown_fd,
            LOCK_FILENAME,
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            mode_0600(),
        )
        .map_err(|error| classify_entry_error(grown, LOCK_FILENAME, error.into(), LOCK_FILENAME))?
        .into();
        if !file.metadata()?.is_file() {
            return Err(refuse(
                CODE_NOT_REGULAR_FILE,
                format!("{LOCK_FILENAME}: not a regular file"),
            ));
        }
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        file.lock()?;
        Ok(file)
    }

    // #9599: acquire a shared lock if `.lock` already exists, creating nothing on read paths.
    pub(super) fn acquire_shared_lock_if_present(
        grown: &AssetDir,
    ) -> Result<Option<std::fs::File>> {
        let file = match grown.read_file(Path::new(LOCK_FILENAME)) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(classify_entry_error(
                    grown,
                    LOCK_FILENAME,
                    error,
                    LOCK_FILENAME,
                ));
            }
        };
        file.lock_shared()?;
        Ok(Some(file))
    }

    pub(super) fn sync_dir(dir: &AssetDir) -> Result<()> {
        let fd = dir.try_clone_file()?;
        fd.sync_all()?;
        Ok(())
    }
}

#[cfg(not(unix))]
mod fs_ops {
    use super::*;
    use rsi_common::asset_fs::open_regular_file_nofollow;

    pub(super) struct DirHandle(PathBuf);

    pub(super) fn open_seed_home_existing(seed_home: &Path) -> Result<Option<DirHandle>> {
        if !seed_home.exists() {
            return Ok(None);
        }
        Ok(Some(DirHandle(std::fs::canonicalize(seed_home)?)))
    }

    pub(super) fn open_seed_home_create(seed_home: &Path) -> Result<DirHandle> {
        std::fs::create_dir_all(seed_home)?;
        Ok(DirHandle(std::fs::canonicalize(seed_home)?))
    }

    pub(super) fn open_existing_dir(parent: &DirHandle, name: &str) -> Result<Option<DirHandle>> {
        let path = parent.0.join(name);
        match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(DaemonError::Io(error)),
            Ok(meta) if meta.file_type().is_symlink() => Err(refuse(
                CODE_SYMLINK_REFUSED,
                format!("{name}: symlink refused"),
            )),
            Ok(meta) if !meta.is_dir() => Err(refuse(
                CODE_NOT_REGULAR_FILE,
                format!("{name}: expected directory"),
            )),
            Ok(_) => Ok(Some(DirHandle(path))),
        }
    }

    pub(super) fn ensure_dir_0700(parent: &DirHandle, name: &str) -> Result<DirHandle> {
        let path = parent.0.join(name);
        match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == ErrorKind::NotFound => {
                std::fs::create_dir(&path)?;
                Ok(DirHandle(path))
            }
            Err(error) => Err(DaemonError::Io(error)),
            Ok(meta) if meta.file_type().is_symlink() => Err(refuse(
                CODE_SYMLINK_REFUSED,
                format!("{name}: symlink refused"),
            )),
            Ok(meta) if !meta.is_dir() => Err(refuse(
                CODE_NOT_REGULAR_FILE,
                format!("{name}: expected directory"),
            )),
            Ok(_) => Ok(DirHandle(path)),
        }
    }

    pub(super) fn read_regular_file_bounded(
        parent: &DirHandle,
        name: &str,
        max_bytes: u64,
        too_large_code: &str,
    ) -> Result<Option<Vec<u8>>> {
        let path = parent.0.join(name);
        let file = match open_regular_file_nofollow(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) if error.kind() == ErrorKind::InvalidInput => {
                if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink())
                {
                    return Err(refuse(
                        CODE_SYMLINK_REFUSED,
                        format!("{name}: symlink refused"),
                    ));
                }
                return Err(refuse(
                    CODE_NOT_REGULAR_FILE,
                    format!("{name}: not a regular file"),
                ));
            }
            Err(error) => return Err(DaemonError::Io(error)),
        };
        let mut bytes = Vec::new();
        file.take(max_bytes.saturating_add(1))
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > max_bytes {
            return Err(refuse(
                too_large_code,
                format!("{name} exceeds the {max_bytes}-byte limit"),
            ));
        }
        Ok(Some(bytes))
    }

    pub(super) fn refuse_non_regular_target(parent: &DirHandle, name: &str) -> Result<()> {
        let path = parent.0.join(name);
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            if meta.file_type().is_symlink() {
                return Err(refuse(
                    CODE_SYMLINK_REFUSED,
                    format!("{name}: symlink refused"),
                ));
            }
            if !meta.is_file() {
                return Err(refuse(
                    CODE_NOT_REGULAR_FILE,
                    format!("{name}: not a regular file"),
                ));
            }
        }
        Ok(())
    }

    pub(super) fn atomic_create_immutable_0600(
        parent: &DirHandle,
        name: &str,
        bytes: &[u8],
    ) -> Result<()> {
        create_exclusive_0600(parent, name, bytes)
    }

    pub(super) fn create_exclusive_0600(
        parent: &DirHandle,
        name: &str,
        bytes: &[u8],
    ) -> Result<()> {
        let path = parent.0.join(name);
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                return Err(refuse(
                    CODE_CORRUPT_STORE,
                    format!("{name}: file already exists"),
                ));
            }
            Err(error) => return Err(DaemonError::Io(error)),
        };
        if let Err(error) = file.write_all(bytes).and_then(|()| file.sync_all()) {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(DaemonError::Io(error));
        }
        Ok(())
    }

    pub(super) fn atomic_write_0600_publish(
        parent: &DirHandle,
        name: &str,
        bytes: &[u8],
    ) -> Result<()> {
        refuse_non_regular_target(parent, name)?;
        let path = parent.0.join(name);
        let tmp_path = parent.0.join(format!(".tmp-{}.part", Uuid::new_v4()));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp_path, &path)?;
        Ok(())
    }

    pub(super) fn remove_regular_file_publish(parent: &DirHandle, name: &str) -> Result<bool> {
        let path = parent.0.join(name);
        match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(DaemonError::Io(error)),
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(refuse(
                    CODE_SYMLINK_REFUSED,
                    format!("{name}: symlink refused"),
                ));
            }
            Ok(meta) if !meta.is_file() => {
                return Err(refuse(
                    CODE_NOT_REGULAR_FILE,
                    format!("{name}: not a regular file"),
                ));
            }
            Ok(_) => {}
        }
        std::fs::remove_file(&path)?;
        Ok(true)
    }

    pub(super) fn remove_regular_file(parent: &DirHandle, name: &str) -> Result<bool> {
        remove_regular_file_publish(parent, name)
    }

    pub(super) fn list_dir_entries(
        dir: &DirHandle,
        limit: usize,
    ) -> Result<Vec<std::ffi::OsString>> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(&dir.0)? {
            let entry = entry?;
            names.push(entry.file_name());
            if names.len() > limit {
                break;
            }
        }
        Ok(names)
    }

    pub(super) fn sync_dir(_dir: &DirHandle) -> Result<()> {
        Ok(())
    }

    pub(super) struct PreparedLedgerAppend {
        file: std::fs::File,
        pre_append_len: u64,
    }

    impl PreparedLedgerAppend {
        pub(super) fn open(grown: &DirHandle) -> Result<Self> {
            refuse_non_regular_target(grown, LEDGER_FILENAME)?;
            let path = grown.0.join(LEDGER_FILENAME);
            let file = std::fs::OpenOptions::new()
                .read(true)
                .create(true)
                .append(true)
                .open(&path)?;
            let meta = file.metadata()?;
            if !meta.is_file() {
                return Err(refuse(
                    CODE_NOT_REGULAR_FILE,
                    format!("{LEDGER_FILENAME}: not a regular file"),
                ));
            }
            Ok(Self {
                pre_append_len: meta.len(),
                file,
            })
        }

        pub(super) fn commit_line(&mut self, grown: &DirHandle, line: &str) -> Result<()> {
            if let Err(error) = self
                .file
                .write_all(line.as_bytes())
                .and_then(|()| self.file.write_all(b"\n"))
                .and_then(|()| self.file.sync_all())
            {
                if let Err(rb_err) = self.rollback(grown) {
                    return Err(DaemonError::Process(format!(
                        "{error}; ledger rollback failed ({rb_err})"
                    )));
                }
                return Err(DaemonError::Io(error));
            }
            Ok(())
        }

        pub(super) fn rollback(&mut self, _grown: &DirHandle) -> Result<()> {
            self.file.set_len(self.pre_append_len)?;
            self.file.sync_all()?;
            Ok(())
        }
    }

    pub(super) fn acquire_lock(grown: &DirHandle) -> Result<std::fs::File> {
        let path = grown.0.join(LOCK_FILENAME);
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&path)?;
        file.lock()?;
        Ok(file)
    }

    pub(super) fn acquire_shared_lock_if_present(
        grown: &DirHandle,
    ) -> Result<Option<std::fs::File>> {
        let path = grown.0.join(LOCK_FILENAME);
        let file = match open_regular_file_nofollow(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(DaemonError::Io(error)),
        };
        file.lock_shared()?;
        Ok(Some(file))
    }
}

#[cfg(unix)]
type PinnedDir = AssetDir;
#[cfg(not(unix))]
type PinnedDir = fs_ops::DirHandle;

fn read_slot_from_dir(dir: &PinnedDir, slot: SeedInstructionSlot) -> Result<Option<String>> {
    let Some(bytes) = fs_ops::read_regular_file_bounded(
        dir,
        slot.filename(),
        MAX_SCOPE_BYTES as u64,
        CODE_SCOPE_CAP_EXCEEDED,
    )?
    else {
        return Ok(None);
    };
    if bytes.contains(&0) {
        return Err(refuse(
            CODE_INVALID_CONTENT,
            format!("{} contains NUL byte", slot.filename()),
        ));
    }
    let text = String::from_utf8(bytes).map_err(|_| {
        refuse(
            CODE_NOT_UTF8,
            format!("{} is not valid UTF-8", slot.filename()),
        )
    })?;
    Ok(Some(text))
}

fn open_scope_dir_existing(
    instructions_dir: &PinnedDir,
    scope: SeedInstructionScope,
) -> Result<Option<PinnedDir>> {
    match scope {
        SeedInstructionScope::Personal => {
            fs_ops::open_existing_dir(instructions_dir, PERSONAL_DIR_NAME)
        }
        SeedInstructionScope::Project { project_id } => {
            let Some(projects_dir) =
                fs_ops::open_existing_dir(instructions_dir, PROJECTS_DIR_NAME)?
            else {
                return Ok(None);
            };
            fs_ops::open_existing_dir(&projects_dir, &project_id.to_string())
        }
    }
}

fn ensure_scope_dir_0700(
    instructions_dir: &PinnedDir,
    scope: SeedInstructionScope,
) -> Result<PinnedDir> {
    match scope {
        SeedInstructionScope::Personal => {
            fs_ops::ensure_dir_0700(instructions_dir, PERSONAL_DIR_NAME)
        }
        SeedInstructionScope::Project { project_id } => {
            let projects_dir = fs_ops::ensure_dir_0700(instructions_dir, PROJECTS_DIR_NAME)?;
            fs_ops::ensure_dir_0700(&projects_dir, &project_id.to_string())
        }
    }
}

fn read_scope_slots_from_dir(
    scope_dir: &PinnedDir,
    scope: SeedInstructionScope,
) -> Result<(Vec<(SeedInstructionSlot, String)>, usize)> {
    let mut entries = Vec::new();
    let mut total_bytes: usize = 0;
    for slot in SeedInstructionSlot::ALL {
        if let Some(content) = read_slot_from_dir(scope_dir, slot)? {
            total_bytes = total_bytes.saturating_add(content.len());
            if total_bytes > MAX_SCOPE_BYTES {
                return Err(refuse(
                    CODE_SCOPE_CAP_EXCEEDED,
                    format!(
                        "scope {} total bytes ({total_bytes}) exceeds {MAX_SCOPE_BYTES}-byte cap",
                        scope.canonical_label()
                    ),
                ));
            }
            entries.push((slot, content));
        }
    }
    // #9599: refuse any unexpected/rogue entry inside a scope directory fail-closed.
    for name in fs_ops::list_dir_entries(scope_dir, 16)? {
        let allowed = name.to_str().is_some_and(|entry| {
            SeedInstructionSlot::ALL
                .iter()
                .any(|slot| slot.filename() == entry)
        });
        if !allowed {
            return Err(refuse(
                CODE_LEDGER_INTEGRITY_MISMATCH,
                format!(
                    "unexpected entry {:?} in scope {}",
                    name.to_string_lossy(),
                    scope.canonical_label()
                ),
            ));
        }
    }
    Ok((entries, total_bytes))
}

fn other_slots_bytes(scope_dir: &PinnedDir, exclude: SeedInstructionSlot) -> Result<usize> {
    let mut total: usize = 0;
    for slot in SeedInstructionSlot::ALL {
        if slot == exclude {
            continue;
        }
        if let Some(content) = read_slot_from_dir(scope_dir, slot)? {
            total = total.saturating_add(content.len());
        }
    }
    Ok(total)
}

fn parse_ledger_bytes(bytes: &[u8]) -> Result<Vec<SeedInstructionLedgerEntry>> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| refuse(CODE_CORRUPT_STORE, "ledger.jsonl is not valid UTF-8"))?;
    let mut entries = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let entry: SeedInstructionLedgerEntry = serde_json::from_str(trimmed).map_err(|error| {
            refuse(
                CODE_CORRUPT_STORE,
                format!("ledger.jsonl line {} is invalid JSON: {error}", idx + 1),
            )
        })?;
        entries.push(entry);
    }
    Ok(entries)
}

fn read_ledger_from_grown(grown: &PinnedDir) -> Result<Vec<SeedInstructionLedgerEntry>> {
    let Some(bytes) = fs_ops::read_regular_file_bounded(
        grown,
        LEDGER_FILENAME,
        MAX_LEDGER_READ_BYTES,
        CODE_CORRUPT_STORE,
    )?
    else {
        return Ok(Vec::new());
    };
    parse_ledger_bytes(&bytes)
}

fn read_revision_from_grown(grown: &PinnedDir, change_id: Uuid) -> Result<SeedInstructionRevision> {
    let Some(revisions_dir) = fs_ops::open_existing_dir(grown, REVISIONS_DIR_NAME)? else {
        return Err(refuse(
            CODE_REVISION_NOT_FOUND,
            format!("no revision recorded for {change_id}"),
        ));
    };
    let filename = format!("{change_id}.json");
    let Some(bytes) = fs_ops::read_regular_file_bounded(
        &revisions_dir,
        &filename,
        MAX_REVISION_READ_BYTES,
        CODE_CORRUPT_STORE,
    )?
    else {
        return Err(refuse(
            CODE_REVISION_NOT_FOUND,
            format!("no revision recorded for {change_id}"),
        ));
    };
    let revision: SeedInstructionRevision = serde_json::from_slice(&bytes).map_err(|error| {
        refuse(
            CODE_CORRUPT_STORE,
            format!("revision {change_id} is invalid JSON: {error}"),
        )
    })?;
    if revision.schema_version != REVISION_SCHEMA_VERSION || revision.change_id != change_id {
        return Err(refuse(
            CODE_CORRUPT_STORE,
            format!("revision {change_id} metadata mismatch"),
        ));
    }
    if opt_content_digest(revision.before_content.as_deref()) != revision.before_digest
        || opt_content_digest(revision.after_content.as_deref()) != revision.after_digest
    {
        return Err(refuse(
            CODE_CORRUPT_STORE,
            format!("revision {change_id} digest integrity check failed"),
        ));
    }
    Ok(revision)
}

// #9599: require exact agreement between a loaded revision snapshot and its ledger.jsonl record.
fn verify_revision_matches_ledger(
    revision: &SeedInstructionRevision,
    ledger_entry: &SeedInstructionLedgerEntry,
) -> Result<()> {
    if revision.change_id != ledger_entry.change_id
        || revision.operation != ledger_entry.operation
        || revision.scope != ledger_entry.scope
        || revision.slot != ledger_entry.slot
        || revision.before_digest != ledger_entry.before_digest
        || revision.after_digest != ledger_entry.after_digest
        || revision.reverted_change_id != ledger_entry.reverted_change_id
    {
        return Err(refuse(
            CODE_CORRUPT_STORE,
            format!(
                "revision {} disagrees with {LEDGER_FILENAME} record",
                revision.change_id
            ),
        ));
    }
    Ok(())
}

// #9599: compute the latest ledger-expected after_digest for each (scope, slot).
fn latest_ledger_digests(
    ledger: &[SeedInstructionLedgerEntry],
) -> BTreeMap<(SeedInstructionScope, SeedInstructionSlot), Option<String>> {
    let mut expected = BTreeMap::new();
    for entry in ledger {
        expected.insert((entry.scope, entry.slot), entry.after_digest.clone());
    }
    expected
}

/// #9599: Read one instruction slot directly from `seed_home` without following symlinks,
/// enforcing the 2 KiB aggregate per-scope size cap.
pub fn read_slot(
    seed_home: &Path,
    scope: SeedInstructionScope,
    slot: SeedInstructionSlot,
) -> Result<Option<String>> {
    let Some(root) = fs_ops::open_seed_home_existing(seed_home)? else {
        return Ok(None);
    };
    let Some(grown) = fs_ops::open_existing_dir(&root, GROWN_DIR_NAME)? else {
        return Ok(None);
    };
    let _shared_lock = fs_ops::acquire_shared_lock_if_present(&grown)?;
    let Some(instructions) = fs_ops::open_existing_dir(&grown, INSTRUCTIONS_DIR_NAME)? else {
        return Ok(None);
    };
    let Some(scope_dir) = open_scope_dir_existing(&instructions, scope)? else {
        return Ok(None);
    };
    let (entries, _) = read_scope_slots_from_dir(&scope_dir, scope)?;
    Ok(entries
        .into_iter()
        .find_map(|(found, content)| (found == slot).then_some(content)))
}

/// #9599: Read every entry recorded in `<seed_home>/grown/ledger.jsonl`.
pub fn read_ledger(seed_home: &Path) -> Result<Vec<SeedInstructionLedgerEntry>> {
    let Some(root) = fs_ops::open_seed_home_existing(seed_home)? else {
        return Ok(Vec::new());
    };
    let Some(grown) = fs_ops::open_existing_dir(&root, GROWN_DIR_NAME)? else {
        return Ok(Vec::new());
    };
    let _shared_lock = fs_ops::acquire_shared_lock_if_present(&grown)?;
    read_ledger_from_grown(&grown)
}

/// #9599: Read one immutable revision snapshot `<seed_home>/grown/revisions/<change_id>.json`.
pub fn read_revision(seed_home: &Path, change_id: Uuid) -> Result<SeedInstructionRevision> {
    let Some(root) = fs_ops::open_seed_home_existing(seed_home)? else {
        return Err(refuse(
            CODE_REVISION_NOT_FOUND,
            format!("no revision recorded for {change_id}"),
        ));
    };
    let Some(grown) = fs_ops::open_existing_dir(&root, GROWN_DIR_NAME)? else {
        return Err(refuse(
            CODE_REVISION_NOT_FOUND,
            format!("no revision recorded for {change_id}"),
        ));
    };
    let _shared_lock = fs_ops::acquire_shared_lock_if_present(&grown)?;
    read_revision_from_grown(&grown, change_id)
}

/// #9599: Write a per-invocation Antigravity system prompt file into private
/// `0700`/`0600` no-follow storage at `<seed_home>/grown/runtime/agy-system-<invocation_id>.md`.
pub fn write_agy_runtime_system_prompt(
    seed_home: &Path,
    invocation_id: Uuid,
    prompt: &str,
) -> Result<PathBuf> {
    let root = fs_ops::open_seed_home_create(seed_home)?;
    let canonical_home = std::fs::canonicalize(seed_home)?;
    let grown = fs_ops::ensure_dir_0700(&root, GROWN_DIR_NAME)?;
    let runtime = fs_ops::ensure_dir_0700(&grown, RUNTIME_DIR_NAME)?;
    // #9599: test capabilities use Uuid::nil(); mint a unique id so repeated test launches never collide.
    let effective_id = if invocation_id.is_nil() {
        Uuid::new_v4()
    } else {
        invocation_id
    };
    let filename = format!("agy-system-{effective_id}.md");
    fs_ops::create_exclusive_0600(&runtime, &filename, prompt.as_bytes())?;
    Ok(canonical_home
        .join(GROWN_DIR_NAME)
        .join(RUNTIME_DIR_NAME)
        .join(filename))
}

/// #9599: Compute the deterministic `sha256:<hex>` manifest digest for ordered non-empty slots.
fn compute_manifest_digest(slots: &[RenderedSlotEntry]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"seed-instructions-v1\n");
    for entry in slots {
        let scope_label = entry.scope.canonical_label();
        hasher.update(format!("scope:{scope_label}\n").as_bytes());
        hasher.update(format!("slot:{}\n", entry.slot.slug()).as_bytes());
        hasher.update(format!("bytes:{}\n", entry.content.len()).as_bytes());
        hasher.update(entry.content.as_bytes());
        hasher.update(b"\n");
    }
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

fn render_slots(slots: &[RenderedSlotEntry], digest: &str) -> String {
    let mut out = format!("## Local Seed Instructions ({digest})\n");
    for entry in slots {
        let scope_title = match entry.scope {
            SeedInstructionScope::Personal => "Personal",
            SeedInstructionScope::Project { .. } => "Project",
        };
        out.push_str("\n### ");
        out.push_str(scope_title);
        out.push_str(" — ");
        out.push_str(entry.slot.title());
        out.push('\n');
        out.push_str(entry.content.trim_end_matches('\n'));
        out.push('\n');
    }
    out
}

/// #9599: Load and deterministically render effective instructions for `(seed_home, project_id)`
/// in `personal -> project` inheritance order and canonical slot order.
/// Enforces fail-closed `D3c` `ledger.jsonl` digest agreement for `Personal` and the requested
/// `Project { project_id }` scope, and returns `Ok(None)` when absent or empty.
pub fn load_effective_instructions(
    seed_home: &Path,
    project_id: Option<Uuid>,
) -> Result<Option<EffectiveSeedInstructions>> {
    let Some(root) = fs_ops::open_seed_home_existing(seed_home)? else {
        return Ok(None);
    };
    let Some(grown) = fs_ops::open_existing_dir(&root, GROWN_DIR_NAME)? else {
        return Ok(None);
    };
    let _shared_lock = fs_ops::acquire_shared_lock_if_present(&grown)?;
    let instructions = fs_ops::open_existing_dir(&grown, INSTRUCTIONS_DIR_NAME)?;
    let ledger = read_ledger_from_grown(&grown)?;
    let expected = latest_ledger_digests(&ledger);

    let mut disk_slots: BTreeMap<(SeedInstructionScope, SeedInstructionSlot), String> =
        BTreeMap::new();
    let mut personal_bytes = 0;
    let mut project_bytes = 0;

    if let Some(instructions_dir) = instructions.as_ref() {
        if let Some(personal_dir) =
            open_scope_dir_existing(instructions_dir, SeedInstructionScope::Personal)?
        {
            let (entries, bytes) =
                read_scope_slots_from_dir(&personal_dir, SeedInstructionScope::Personal)?;
            personal_bytes = bytes;
            for (slot, content) in entries {
                disk_slots.insert((SeedInstructionScope::Personal, slot), content);
            }
        }
        if let Some(pid) = project_id {
            let scope = SeedInstructionScope::Project { project_id: pid };
            if let Some(project_dir) = open_scope_dir_existing(instructions_dir, scope)? {
                let (entries, bytes) = read_scope_slots_from_dir(&project_dir, scope)?;
                project_bytes = bytes;
                for (slot, content) in entries {
                    disk_slots.insert((scope, slot), content);
                }
            }
        }
    }

    // #9599: D3c integrity fence — verify every slot in the requested scopes matches its
    // #9599: latest recorded after_digest in ledger.jsonl (refuses unlogged edits, off-ledger
    // #9599: deletions, or missing ledger.jsonl fail-closed).
    let mut scopes_to_verify = vec![SeedInstructionScope::Personal];
    if let Some(pid) = project_id {
        scopes_to_verify.push(SeedInstructionScope::Project { project_id: pid });
    }
    let mut rendered_slots = Vec::new();
    for scope in scopes_to_verify {
        for slot in SeedInstructionSlot::ALL {
            let key = (scope, slot);
            let actual_content = disk_slots.get(&key);
            let actual_digest = opt_content_digest(actual_content.map(String::as_str));
            let expected_digest = expected.get(&key).cloned().flatten();
            if actual_digest != expected_digest {
                return Err(refuse(
                    CODE_LEDGER_INTEGRITY_MISMATCH,
                    format!(
                        "slot {}/{} on-disk state disagrees with {LEDGER_FILENAME}",
                        scope.canonical_label(),
                        slot.slug()
                    ),
                ));
            }
            if let (Some(content), Some(digest)) = (actual_content, actual_digest)
                && !content.trim().is_empty()
            {
                rendered_slots.push(RenderedSlotEntry {
                    scope,
                    slot,
                    content: content.clone(),
                    digest,
                });
            }
        }
    }

    if rendered_slots.is_empty() {
        return Ok(None);
    }
    let digest = compute_manifest_digest(&rendered_slots);
    let rendered = render_slots(&rendered_slots, &digest);
    Ok(Some(EffectiveSeedInstructions {
        digest,
        rendered,
        slots: rendered_slots,
        personal_bytes,
        project_bytes,
    }))
}

/// #9599: Convenience wrapper over [`load_effective_instructions`] using [`rsi_common::identity::home`].
pub fn load_effective_instructions_default(
    project_id: Option<Uuid>,
) -> Result<Option<EffectiveSeedInstructions>> {
    let seed_home = rsi_common::identity::home();
    load_effective_instructions(&seed_home, project_id)
}

/// #9599: Resolve the Seed home for a provider launch.
/// In production builds, always returns the process-bound `rsi_common::identity::home()`.
/// Under test/test-seam builds, prefers `bound_home` whenever `<bound_home>/seed.db` or
/// `<bound_home>/grown` exists, and otherwise honors a hermetic `config.rsi_socket` parent
/// outside old-harness property when it carries a `grown/` entry.
#[must_use]
pub fn resolve_seed_home_for_launch(config: &LaunchConfig) -> PathBuf {
    let bound_home = rsi_common::identity::home();
    if std::fs::symlink_metadata(bound_home.join(GROWN_DIR_NAME)).is_ok()
        || std::fs::symlink_metadata(bound_home.join(rsi_common::identity::DB_FILENAME)).is_ok()
    {
        return bound_home;
    }
    #[cfg(any(test, feature = "test-seam"))]
    if let Some(socket) = config.rsi_socket.as_deref()
        && let Some(parent) = socket.parent().filter(|dir| !dir.as_os_str().is_empty())
        && rsi_common::identity::check_not_old_harness(parent).is_ok()
        && std::fs::symlink_metadata(parent.join(GROWN_DIR_NAME)).is_ok()
    {
        return parent.to_path_buf();
    }
    #[cfg(not(any(test, feature = "test-seam")))]
    let _ = config;
    bound_home
}

/// #9599: Load deterministic grown instructions for a tokenless Seed launch
/// (`rsi_session_id.is_some() && rsi_session_token.is_none()` and not `skip_context_pipeline`).
/// Returns `Ok(None)` for tokened launches, eval replays, or absent/empty grown slots.
pub fn for_tokenless_seed_launch(
    config: &LaunchConfig,
) -> Result<Option<EffectiveSeedInstructions>> {
    if cfg!(unix) {
        return Ok(None); // LOCAL ONLY
    }
    // #9635: Preserve grown instruction delivery for Seed launches (`seed_agent_tools == true`)
    // #9635: while still skipping legacy tokened launches (`seed_agent_tools == false`).
    if config.skip_context_pipeline
        || config.rsi_session_id.is_none()
        || (config.rsi_session_token.is_some() && !config.seed_agent_tools)
    {
        return Ok(None);
    }
    let seed_home = resolve_seed_home_for_launch(config);
    load_effective_instructions(&seed_home, config.project_id)
}

/// #9599: Prepend rendered grown instructions ahead of an optional explicit system prompt
/// (P6 prefix-cache determinism). Absent grown instructions leave the explicit prompt
/// byte-for-byte unchanged.
#[must_use]
pub fn merge_system_prompt(
    grown: Option<&EffectiveSeedInstructions>,
    explicit_system_prompt: Option<&str>,
) -> Option<String> {
    match (grown, explicit_system_prompt) {
        (None, explicit) => explicit.map(str::to_string),
        (Some(grown), None) => Some(grown.rendered.clone()),
        (Some(grown), Some(explicit)) if explicit.is_empty() => Some(grown.rendered.clone()),
        (Some(grown), Some(explicit)) => Some(format!("{}\n\n{explicit}", grown.rendered)),
    }
}

// #9599: roll back pre-publish ledger/revision state and surface any rollback error alongside the primary error.
fn rollback_ledger_and_revision(
    grown: &PinnedDir,
    revisions: &PinnedDir,
    rev_filename: &str,
    ledger_append: &mut fs_ops::PreparedLedgerAppend,
    primary: DaemonError,
) -> DaemonError {
    let mut rollback_errs = Vec::new();
    if let Err(err) = ledger_append.rollback(grown) {
        rollback_errs.push(format!("ledger rollback: {err}"));
    }
    if let Err(err) = fs_ops::remove_regular_file(revisions, rev_filename) {
        rollback_errs.push(format!("revision cleanup: {err}"));
    }
    if rollback_errs.is_empty() {
        primary
    } else {
        DaemonError::Process(format!(
            "{primary}; rollback failed ({})",
            rollback_errs.join("; ")
        ))
    }
}

// #9599: clean up an uncommitted revision snapshot and surface any cleanup error alongside the primary error.
fn cleanup_uncommitted_revision(
    revisions: &PinnedDir,
    rev_filename: &str,
    primary: DaemonError,
) -> DaemonError {
    match fs_ops::remove_regular_file(revisions, rev_filename) {
        Ok(_) => primary,
        Err(err) => DaemonError::Process(format!("{primary}; revision cleanup failed ({err})")),
    }
}

/// #9599: Apply an audited, reversible edit to one local instruction slot.
pub fn apply_slot_edit(
    seed_home: &Path,
    req: &SeedInstructionEditRequest,
    registered_projects: &[RegisteredProjectDescriptor],
) -> Result<SeedInstructionChangeReceipt> {
    let reason = validate_reason(&req.reason)?;
    let motivation = normalize_motivation(req.motivation.as_deref())?;
    validate_slot_content(&req.content)?;
    if req.scope.is_personal() {
        check_personal_scope_hygiene(&req.content, registered_projects)?;
    }

    let root = fs_ops::open_seed_home_create(seed_home)?;
    let grown = fs_ops::ensure_dir_0700(&root, GROWN_DIR_NAME)?;
    let _lock = fs_ops::acquire_lock(&grown)?;
    let instructions = fs_ops::ensure_dir_0700(&grown, INSTRUCTIONS_DIR_NAME)?;
    let scope_dir = ensure_scope_dir_0700(&instructions, req.scope)?;
    let revisions = fs_ops::ensure_dir_0700(&grown, REVISIONS_DIR_NAME)?;

    fs_ops::refuse_non_regular_target(&scope_dir, req.slot.filename())?;
    let before_content = read_slot_from_dir(&scope_dir, req.slot)?;
    let other_bytes = other_slots_bytes(&scope_dir, req.slot)?;
    let scope_total_bytes = other_bytes.saturating_add(req.content.len());
    if scope_total_bytes > MAX_SCOPE_BYTES {
        return Err(refuse(
            CODE_SCOPE_CAP_EXCEEDED,
            format!(
                "scope {} would total {scope_total_bytes} bytes, exceeding the {MAX_SCOPE_BYTES}-byte cap",
                req.scope.canonical_label()
            ),
        ));
    }

    // #9599: validate & open ledger.jsonl nonblocking as a regular 0600 file BEFORE publishing slot changes.
    let mut ledger_append = fs_ops::PreparedLedgerAppend::open(&grown)?;

    let change_id = Uuid::new_v4();
    let timestamp = now_rfc3339();
    let before_digest = opt_content_digest(before_content.as_deref());
    let after_digest = Some(sha256_digest(req.content.as_bytes()));

    let revision = SeedInstructionRevision {
        schema_version: REVISION_SCHEMA_VERSION,
        change_id,
        timestamp: timestamp.clone(),
        operation: SeedInstructionOperation::Edit,
        scope: req.scope,
        slot: req.slot,
        reason: reason.clone(),
        motivation: motivation.clone(),
        before_content: before_content.clone(),
        after_content: Some(req.content.clone()),
        before_digest: before_digest.clone(),
        after_digest: after_digest.clone(),
        reverted_change_id: None,
    };
    let entry = SeedInstructionLedgerEntry {
        change_id,
        timestamp,
        operation: SeedInstructionOperation::Edit,
        scope: req.scope,
        slot: req.slot,
        reason,
        motivation,
        before_digest,
        after_digest,
        reverted_change_id: None,
    };

    let revision_json = serde_json::to_vec_pretty(&revision)
        .map_err(|error| DaemonError::Process(format!("serialize revision failed: {error}")))?;
    let ledger_line = serde_json::to_string(&entry)
        .map_err(|error| DaemonError::Process(format!("serialize ledger entry failed: {error}")))?;
    let rev_filename = format!("{change_id}.json");

    fs_ops::atomic_create_immutable_0600(&revisions, &rev_filename, &revision_json)?;
    if let Err(error) = ledger_append.commit_line(&grown, &ledger_line) {
        return Err(cleanup_uncommitted_revision(
            &revisions,
            &rev_filename,
            error,
        ));
    }
    // #9599: roll back ledger + revision ONLY if pre-publication renameat itself failed.
    if let Err(error) =
        fs_ops::atomic_write_0600_publish(&scope_dir, req.slot.filename(), req.content.as_bytes())
    {
        return Err(rollback_ledger_and_revision(
            &grown,
            &revisions,
            &rev_filename,
            &mut ledger_append,
            error,
        ));
    }
    // #9599: slot is now live matching the committed ledger + revision; propagate dir sync error without rollback.
    fs_ops::sync_dir(&scope_dir)?;

    Ok(SeedInstructionChangeReceipt {
        entry,
        revision_path: revision_path(seed_home, change_id),
        slot_path: slot_path(seed_home, req.scope, req.slot),
        scope_total_bytes,
    })
}

/// #9599: Clear (remove) one local instruction slot, recording a reversible snapshot and ledger entry.
pub fn clear_slot(
    seed_home: &Path,
    req: &SeedInstructionClearRequest,
) -> Result<SeedInstructionChangeReceipt> {
    let reason = validate_reason(&req.reason)?;
    let motivation = normalize_motivation(req.motivation.as_deref())?;

    let root = fs_ops::open_seed_home_create(seed_home)?;
    let grown = fs_ops::ensure_dir_0700(&root, GROWN_DIR_NAME)?;
    let _lock = fs_ops::acquire_lock(&grown)?;
    let instructions = fs_ops::ensure_dir_0700(&grown, INSTRUCTIONS_DIR_NAME)?;
    let scope_dir = ensure_scope_dir_0700(&instructions, req.scope)?;
    let revisions = fs_ops::ensure_dir_0700(&grown, REVISIONS_DIR_NAME)?;

    fs_ops::refuse_non_regular_target(&scope_dir, req.slot.filename())?;
    let before_content = read_slot_from_dir(&scope_dir, req.slot)?;
    let scope_total_bytes = other_slots_bytes(&scope_dir, req.slot)?;
    if scope_total_bytes > MAX_SCOPE_BYTES {
        return Err(refuse(
            CODE_SCOPE_CAP_EXCEEDED,
            format!(
                "scope {} remaining slots total {scope_total_bytes} bytes, exceeding the {MAX_SCOPE_BYTES}-byte cap",
                req.scope.canonical_label()
            ),
        ));
    }

    // #9599: validate & open ledger.jsonl nonblocking as a regular 0600 file BEFORE mutating the slot.
    let mut ledger_append = fs_ops::PreparedLedgerAppend::open(&grown)?;

    let change_id = Uuid::new_v4();
    let timestamp = now_rfc3339();
    let before_digest = opt_content_digest(before_content.as_deref());

    let revision = SeedInstructionRevision {
        schema_version: REVISION_SCHEMA_VERSION,
        change_id,
        timestamp: timestamp.clone(),
        operation: SeedInstructionOperation::Clear,
        scope: req.scope,
        slot: req.slot,
        reason: reason.clone(),
        motivation: motivation.clone(),
        before_content: before_content.clone(),
        after_content: None,
        before_digest: before_digest.clone(),
        after_digest: None,
        reverted_change_id: None,
    };
    let entry = SeedInstructionLedgerEntry {
        change_id,
        timestamp,
        operation: SeedInstructionOperation::Clear,
        scope: req.scope,
        slot: req.slot,
        reason,
        motivation,
        before_digest,
        after_digest: None,
        reverted_change_id: None,
    };

    let revision_json = serde_json::to_vec_pretty(&revision)
        .map_err(|error| DaemonError::Process(format!("serialize revision failed: {error}")))?;
    let ledger_line = serde_json::to_string(&entry)
        .map_err(|error| DaemonError::Process(format!("serialize ledger entry failed: {error}")))?;
    let rev_filename = format!("{change_id}.json");

    fs_ops::atomic_create_immutable_0600(&revisions, &rev_filename, &revision_json)?;
    if let Err(error) = ledger_append.commit_line(&grown, &ledger_line) {
        return Err(cleanup_uncommitted_revision(
            &revisions,
            &rev_filename,
            error,
        ));
    }
    // #9599: roll back ledger + revision ONLY if pre-publication unlinkat itself failed.
    let removed = match fs_ops::remove_regular_file_publish(&scope_dir, req.slot.filename()) {
        Ok(removed) => removed,
        Err(error) => {
            return Err(rollback_ledger_and_revision(
                &grown,
                &revisions,
                &rev_filename,
                &mut ledger_append,
                error,
            ));
        }
    };
    // #9599: slot unlink is now live matching the committed ledger + revision; propagate dir sync error without rollback.
    if removed {
        fs_ops::sync_dir(&scope_dir)?;
    }

    Ok(SeedInstructionChangeReceipt {
        entry,
        revision_path: revision_path(seed_home, change_id),
        slot_path: slot_path(seed_home, req.scope, req.slot),
        scope_total_bytes,
    })
}

/// #9599: Revert one recorded change in strict LIFO order, fenced on current slot digest.
pub fn revert_change(seed_home: &Path, change_id: Uuid) -> Result<SeedInstructionChangeReceipt> {
    revert_change_with_reason(seed_home, change_id, &format!("revert {change_id}"), None)
}

/// #9599: Revert one recorded change with explicit reason/motivation metadata.
pub fn revert_change_with_reason(
    seed_home: &Path,
    change_id: Uuid,
    reason: &str,
    motivation: Option<&str>,
) -> Result<SeedInstructionChangeReceipt> {
    let reason = validate_reason(reason)?;
    let motivation = normalize_motivation(motivation)?;

    let Some(root) = fs_ops::open_seed_home_existing(seed_home)? else {
        return Err(refuse(
            CODE_REVISION_NOT_FOUND,
            format!("no revision recorded for {change_id}"),
        ));
    };
    let Some(grown) = fs_ops::open_existing_dir(&root, GROWN_DIR_NAME)? else {
        return Err(refuse(
            CODE_REVISION_NOT_FOUND,
            format!("no revision recorded for {change_id}"),
        ));
    };
    let _lock = fs_ops::acquire_lock(&grown)?;
    let target = read_revision_from_grown(&grown, change_id)?;
    let ledger = read_ledger_from_grown(&grown)?;

    // #9599: locate matching ledger.jsonl entry and require exact snapshot-to-ledger agreement.
    let mut matched_entries = ledger.iter().filter(|entry| entry.change_id == change_id);
    let Some(matched_entry) = matched_entries.next() else {
        return Err(refuse(
            CODE_CORRUPT_STORE,
            format!("change {change_id} is not recorded in {LEDGER_FILENAME}"),
        ));
    };
    if matched_entries.next().is_some() {
        return Err(refuse(
            CODE_CORRUPT_STORE,
            format!("change {change_id} appears more than once in {LEDGER_FILENAME}"),
        ));
    }
    verify_revision_matches_ledger(&target, matched_entry)?;

    // #9599: enforce strict LIFO history per (scope, slot) so an intervening edit
    // #9599: (including A -> B -> A) or double-revert always fails closed.
    let mut active_stack: Vec<Uuid> = Vec::new();
    let mut already_reverted = false;
    for entry in &ledger {
        if entry.scope != matched_entry.scope || entry.slot != matched_entry.slot {
            continue;
        }
        match entry.operation {
            SeedInstructionOperation::Edit | SeedInstructionOperation::Clear => {
                active_stack.push(entry.change_id);
            }
            SeedInstructionOperation::Revert => {
                if let Some(reverted) = entry.reverted_change_id {
                    if reverted == change_id {
                        already_reverted = true;
                    }
                    if active_stack.last() == Some(&reverted) {
                        active_stack.pop();
                    } else {
                        return Err(refuse(
                            CODE_CORRUPT_STORE,
                            "ledger revert record breaks LIFO ordering",
                        ));
                    }
                }
            }
        }
    }

    if already_reverted {
        return Err(refuse(
            CODE_REVERT_CONFLICT,
            format!("change {change_id} has already been reverted"),
        ));
    }
    if active_stack.last() != Some(&change_id) {
        return Err(refuse(
            CODE_REVERT_CONFLICT,
            format!(
                "a newer change intervened on {}/{}; revert in LIFO order",
                target.scope.canonical_label(),
                target.slot.slug()
            ),
        ));
    }

    let instructions = fs_ops::ensure_dir_0700(&grown, INSTRUCTIONS_DIR_NAME)?;
    let scope_dir = ensure_scope_dir_0700(&instructions, target.scope)?;
    let revisions = fs_ops::ensure_dir_0700(&grown, REVISIONS_DIR_NAME)?;

    // #9599: verify current on-disk slot digest matches target.after_digest before restoring.
    fs_ops::refuse_non_regular_target(&scope_dir, target.slot.filename())?;
    let current_content = read_slot_from_dir(&scope_dir, target.slot)?;
    let current_digest = opt_content_digest(current_content.as_deref());
    if current_digest != target.after_digest {
        return Err(refuse(
            CODE_REVERT_CONFLICT,
            format!(
                "current digest on {}/{} does not match change {change_id} after_digest",
                target.scope.canonical_label(),
                target.slot.slug()
            ),
        ));
    }

    if let Some(before) = target.before_content.as_deref() {
        validate_slot_content(before)?;
    }
    let other_bytes = other_slots_bytes(&scope_dir, target.slot)?;
    let restored_len = target.before_content.as_deref().map_or(0, str::len);
    let scope_total_bytes = other_bytes.saturating_add(restored_len);
    if scope_total_bytes > MAX_SCOPE_BYTES {
        return Err(refuse(
            CODE_SCOPE_CAP_EXCEEDED,
            format!(
                "reverting {change_id} would total {scope_total_bytes} bytes in {}, exceeding {MAX_SCOPE_BYTES}-byte cap",
                target.scope.canonical_label()
            ),
        ));
    }

    // #9599: validate & open ledger.jsonl nonblocking as a regular 0600 file BEFORE restoring the slot.
    let mut ledger_append = fs_ops::PreparedLedgerAppend::open(&grown)?;

    let revert_id = Uuid::new_v4();
    let timestamp = now_rfc3339();
    let revert_revision = SeedInstructionRevision {
        schema_version: REVISION_SCHEMA_VERSION,
        change_id: revert_id,
        timestamp: timestamp.clone(),
        operation: SeedInstructionOperation::Revert,
        scope: target.scope,
        slot: target.slot,
        reason: reason.clone(),
        motivation: motivation.clone(),
        before_content: current_content.clone(),
        after_content: target.before_content.clone(),
        before_digest: current_digest.clone(),
        after_digest: target.before_digest.clone(),
        reverted_change_id: Some(change_id),
    };
    let entry = SeedInstructionLedgerEntry {
        change_id: revert_id,
        timestamp,
        operation: SeedInstructionOperation::Revert,
        scope: target.scope,
        slot: target.slot,
        reason,
        motivation,
        before_digest: current_digest,
        after_digest: target.before_digest.clone(),
        reverted_change_id: Some(change_id),
    };

    let revision_json = serde_json::to_vec_pretty(&revert_revision)
        .map_err(|error| DaemonError::Process(format!("serialize revision failed: {error}")))?;
    let ledger_line = serde_json::to_string(&entry)
        .map_err(|error| DaemonError::Process(format!("serialize ledger entry failed: {error}")))?;
    let rev_filename = format!("{revert_id}.json");

    fs_ops::atomic_create_immutable_0600(&revisions, &rev_filename, &revision_json)?;
    if let Err(error) = ledger_append.commit_line(&grown, &ledger_line) {
        return Err(cleanup_uncommitted_revision(
            &revisions,
            &rev_filename,
            error,
        ));
    }
    // #9599: roll back ledger + revision ONLY if pre-publication renameat/unlinkat itself failed.
    let need_dir_sync = match target.before_content.as_deref() {
        Some(before) => {
            match fs_ops::atomic_write_0600_publish(
                &scope_dir,
                target.slot.filename(),
                before.as_bytes(),
            ) {
                Ok(()) => true,
                Err(error) => {
                    return Err(rollback_ledger_and_revision(
                        &grown,
                        &revisions,
                        &rev_filename,
                        &mut ledger_append,
                        error,
                    ));
                }
            }
        }
        None => match fs_ops::remove_regular_file_publish(&scope_dir, target.slot.filename()) {
            Ok(removed) => removed,
            Err(error) => {
                return Err(rollback_ledger_and_revision(
                    &grown,
                    &revisions,
                    &rev_filename,
                    &mut ledger_append,
                    error,
                ));
            }
        },
    };
    // #9599: restored slot is now live matching the committed ledger + revision; propagate dir sync error without rollback.
    if need_dir_sync {
        fs_ops::sync_dir(&scope_dir)?;
    }

    Ok(SeedInstructionChangeReceipt {
        entry,
        revision_path: revision_path(seed_home, revert_id),
        slot_path: slot_path(seed_home, target.scope, target.slot),
        scope_total_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn edit_req(
        scope: SeedInstructionScope,
        slot: SeedInstructionSlot,
        content: &str,
        reason: &str,
    ) -> SeedInstructionEditRequest {
        SeedInstructionEditRequest {
            scope,
            slot,
            content: content.to_string(),
            reason: reason.to_string(),
            motivation: Some("issue:#9599".to_string()),
        }
    }

    #[test]
    fn absent_and_empty_grown_store_returns_none_without_creating_files() {
        let home = tempfile::tempdir().unwrap();
        let pid = Uuid::new_v4();
        assert_eq!(
            load_effective_instructions(home.path(), Some(pid)).unwrap(),
            None
        );
        assert!(!home.path().join(GROWN_DIR_NAME).exists());
        assert!(read_ledger(home.path()).unwrap().is_empty());
    }

    #[test]
    fn canonical_slot_order_personal_to_project_inheritance_and_deterministic_digest() {
        let home_a = tempfile::tempdir().unwrap();
        let home_b = tempfile::tempdir().unwrap();
        let pid = Uuid::new_v4();

        // #9599: write in scrambled order in home_a and reverse order in home_b.
        let writes = [
            (
                SeedInstructionScope::Project { project_id: pid },
                SeedInstructionSlot::Verifiers,
                "Run package checks before finishing.\n",
            ),
            (
                SeedInstructionScope::Personal,
                SeedInstructionSlot::Guardrails,
                "Never skip explicit verification.\n",
            ),
            (
                SeedInstructionScope::Project { project_id: pid },
                SeedInstructionSlot::BaseRules,
                "Keep public APIs narrow.\n",
            ),
            (
                SeedInstructionScope::Personal,
                SeedInstructionSlot::BaseRules,
                "Prefer minimal, reversible diffs.\n",
            ),
            (
                SeedInstructionScope::Personal,
                SeedInstructionSlot::ToolGuidance,
                "Batch independent reads.\n",
            ),
        ];

        for (scope, slot, text) in &writes {
            apply_slot_edit(home_a.path(), &edit_req(*scope, *slot, text, "seed"), &[]).unwrap();
        }
        for (scope, slot, text) in writes.iter().rev() {
            apply_slot_edit(home_b.path(), &edit_req(*scope, *slot, text, "seed"), &[]).unwrap();
        }

        let eff_a = load_effective_instructions(home_a.path(), Some(pid))
            .unwrap()
            .expect("effective instructions");
        let eff_b = load_effective_instructions(home_b.path(), Some(pid))
            .unwrap()
            .expect("effective instructions");

        assert_eq!(eff_a.digest, eff_b.digest);
        assert_eq!(eff_a.rendered, eff_b.rendered);
        assert!(eff_a.digest.starts_with("sha256:"));
        assert_eq!(eff_a.digest.len(), 7 + 64);
        assert!(eff_a.rendered.contains(&eff_a.digest));

        // #9599: verify exact canonical ordering Personal -> Project across fixed slots.
        let order: Vec<(SeedInstructionScope, SeedInstructionSlot)> = eff_a
            .slots
            .iter()
            .map(|entry| (entry.scope, entry.slot))
            .collect();
        assert_eq!(
            order,
            vec![
                (
                    SeedInstructionScope::Personal,
                    SeedInstructionSlot::BaseRules
                ),
                (
                    SeedInstructionScope::Personal,
                    SeedInstructionSlot::ToolGuidance
                ),
                (
                    SeedInstructionScope::Personal,
                    SeedInstructionSlot::Guardrails
                ),
                (
                    SeedInstructionScope::Project { project_id: pid },
                    SeedInstructionSlot::BaseRules
                ),
                (
                    SeedInstructionScope::Project { project_id: pid },
                    SeedInstructionSlot::Verifiers
                ),
            ]
        );
        let p_base = eff_a.rendered.find("### Personal — Base Rules").unwrap();
        let p_tool = eff_a.rendered.find("### Personal — Tool Guidance").unwrap();
        let p_guard = eff_a.rendered.find("### Personal — Guardrails").unwrap();
        let pr_base = eff_a.rendered.find("### Project — Base Rules").unwrap();
        let pr_ver = eff_a.rendered.find("### Project — Verifiers").unwrap();
        assert!(p_base < p_tool && p_tool < p_guard && p_guard < pr_base && pr_base < pr_ver);

        // #9599: unrelated project sees only personal slots.
        let other = load_effective_instructions(home_a.path(), Some(Uuid::new_v4()))
            .unwrap()
            .expect("personal slots only");
        assert_eq!(other.slots.len(), 3);
        assert_ne!(other.digest, eff_a.digest);
    }

    #[test]
    fn enforces_2kib_per_scope_cap_independently_across_scopes_and_rejects_nul_or_bad_utf8() {
        let home = tempfile::tempdir().unwrap();
        let pid = Uuid::new_v4();

        // #9599: fill personal scope to exact 2048 bytes across two slots.
        let half_a = "a".repeat(1024);
        let half_b = "b".repeat(1024);
        let r1 = apply_slot_edit(
            home.path(),
            &edit_req(
                SeedInstructionScope::Personal,
                SeedInstructionSlot::BaseRules,
                &half_a,
                "half a",
            ),
            &[],
        )
        .unwrap();
        assert_eq!(r1.scope_total_bytes, 1024);

        let r2 = apply_slot_edit(
            home.path(),
            &edit_req(
                SeedInstructionScope::Personal,
                SeedInstructionSlot::Guardrails,
                &half_b,
                "half b",
            ),
            &[],
        )
        .unwrap();
        assert_eq!(r2.scope_total_bytes, MAX_SCOPE_BYTES);

        // #9599: adding 1 more byte to personal scope must fail closed.
        let err = apply_slot_edit(
            home.path(),
            &edit_req(
                SeedInstructionScope::Personal,
                SeedInstructionSlot::Verifiers,
                "x",
                "overflow personal",
            ),
            &[],
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains(CODE_SCOPE_CAP_EXCEEDED), "{err}");

        // #9599: project scope has its own independent 2048-byte cap.
        let proj_full = "p".repeat(MAX_SCOPE_BYTES);
        let r_proj = apply_slot_edit(
            home.path(),
            &edit_req(
                SeedInstructionScope::Project { project_id: pid },
                SeedInstructionSlot::BaseRules,
                &proj_full,
                "full project",
            ),
            &[],
        )
        .unwrap();
        assert_eq!(r_proj.scope_total_bytes, MAX_SCOPE_BYTES);

        // #9599: NUL bytes rejected on write.
        let nul_err = apply_slot_edit(
            home.path(),
            &edit_req(
                SeedInstructionScope::Personal,
                SeedInstructionSlot::ToolGuidance,
                "bad\0byte",
                "nul",
            ),
            &[],
        )
        .unwrap_err()
        .to_string();
        assert!(nul_err.contains(CODE_INVALID_CONTENT), "{nul_err}");

        // #9599: non-UTF-8 file planted on disk fails closed on read.
        let bad_home = tempfile::tempdir().unwrap();
        let personal = bad_home
            .path()
            .join(GROWN_DIR_NAME)
            .join(INSTRUCTIONS_DIR_NAME)
            .join(PERSONAL_DIR_NAME);
        std::fs::create_dir_all(&personal).unwrap();
        std::fs::write(
            personal.join(SeedInstructionSlot::BaseRules.filename()),
            [0xff, 0xfe],
        )
        .unwrap();
        let utf8_err = load_effective_instructions(bad_home.path(), None)
            .unwrap_err()
            .to_string();
        assert!(utf8_err.contains(CODE_NOT_UTF8), "{utf8_err}");

        // #9599: NUL byte planted on disk fails closed on read.
        std::fs::write(
            personal.join(SeedInstructionSlot::BaseRules.filename()),
            b"ok\0bad",
        )
        .unwrap();
        let disk_nul_err = load_effective_instructions(bad_home.path(), None)
            .unwrap_err()
            .to_string();
        assert!(
            disk_nul_err.contains(CODE_INVALID_CONTENT),
            "{disk_nul_err}"
        );

        // #9599: read_slot and clear_slot enforce the 2 KiB aggregate per-scope cap.
        std::fs::write(
            personal.join(SeedInstructionSlot::BaseRules.filename()),
            "a".repeat(1500),
        )
        .unwrap();
        std::fs::write(
            personal.join(SeedInstructionSlot::Guardrails.filename()),
            "b".repeat(1500),
        )
        .unwrap();
        let read_cap_err = read_slot(
            bad_home.path(),
            SeedInstructionScope::Personal,
            SeedInstructionSlot::BaseRules,
        )
        .unwrap_err()
        .to_string();
        assert!(
            read_cap_err.contains(CODE_SCOPE_CAP_EXCEEDED),
            "{read_cap_err}"
        );
        let clear_cap_err = clear_slot(
            bad_home.path(),
            &SeedInstructionClearRequest {
                scope: SeedInstructionScope::Personal,
                slot: SeedInstructionSlot::Verifiers,
                reason: "clear unrelated slot while over cap".to_string(),
                motivation: None,
            },
        )
        .unwrap_err()
        .to_string();
        assert!(
            clear_cap_err.contains(CODE_SCOPE_CAP_EXCEEDED),
            "{clear_cap_err}"
        );
    }

    #[test]
    fn personal_scope_refuses_registered_project_content_while_project_scope_allows_it() {
        let home = tempfile::tempdir().unwrap();
        let pid = Uuid::new_v4();
        let projects = vec![
            RegisteredProjectDescriptor::new("VortexLoom")
                .with_path("/work/org/vortex-repo")
                .with_basename("vortex-repo")
                .with_remote_url("git@corp.internal:teamalpha/secret-service.git")
                .with_remote_token("vault-prod-cluster")
                .with_ticket_prefix("VTX"),
            RegisteredProjectDescriptor::new("PX").with_basename("kv"),
        ];

        let leaks = [
            "Always verify VortexLoom builds cleanly.",
            "Run checks in /work/org/vortex-repo before pushing.",
            "Keep vortex-repo tests deterministic.",
            "Never query corp.internal during unit tests.",
            "Watch teamalpha conventions.",
            "Do not touch secret-service fixtures.",
            "Avoid vault-prod-cluster credentials.",
            "Cite VTX-142 in handoff notes.",
            "Fix branch fix_vtx-99 cleanly.",
            "Deploy PX artifacts first.",
            "Inspect kv storage layout.",
        ];
        for text in leaks {
            let err = apply_slot_edit(
                home.path(),
                &edit_req(
                    SeedInstructionScope::Personal,
                    SeedInstructionSlot::Guardrails,
                    text,
                    "attempt leak",
                ),
                &projects,
            )
            .unwrap_err()
            .to_string();
            assert!(
                err.contains(CODE_PERSONAL_PROJECT_CONTENT),
                "expected refusal for {text:?}, got {err}"
            );
        }

        // #9599: general personal rules (including UTF-8 / SHA-256 and short stopwords) are allowed.
        let clean = "Ensure UTF-8 text and SHA-256 digests remain deterministic in all runs.";
        apply_slot_edit(
            home.path(),
            &edit_req(
                SeedInstructionScope::Personal,
                SeedInstructionSlot::Guardrails,
                clean,
                "clean personal rule",
            ),
            &projects,
        )
        .unwrap();

        // #9599: project scope MAY reference project identifiers freely.
        apply_slot_edit(
            home.path(),
            &edit_req(
                SeedInstructionScope::Project { project_id: pid },
                SeedInstructionSlot::Guardrails,
                "Verify VortexLoom VTX-142 invariants inside vortex-repo.",
                "project rule",
            ),
            &projects,
        )
        .unwrap();
    }

    #[test]
    fn lifo_digest_fenced_revert_and_clear_roundtrip_with_ledger_and_revisions() {
        let home = tempfile::tempdir().unwrap();
        let scope = SeedInstructionScope::Personal;
        let slot = SeedInstructionSlot::BaseRules;

        let c1 =
            apply_slot_edit(home.path(), &edit_req(scope, slot, "v1\n", "initial"), &[]).unwrap();
        let c2 =
            apply_slot_edit(home.path(), &edit_req(scope, slot, "v2\n", "refine"), &[]).unwrap();
        let c3 = clear_slot(
            home.path(),
            &SeedInstructionClearRequest {
                scope,
                slot,
                reason: "temporary clear".to_string(),
                motivation: Some("session:abc".to_string()),
            },
        )
        .unwrap();

        assert_eq!(read_slot(home.path(), scope, slot).unwrap(), None);
        assert_eq!(c1.entry.before_digest, None);
        assert_eq!(c1.entry.after_digest, Some(sha256_digest(b"v1\n")));
        assert_eq!(c2.entry.before_digest, c1.entry.after_digest);
        assert_eq!(c2.entry.after_digest, Some(sha256_digest(b"v2\n")));
        assert_eq!(c3.entry.before_digest, c2.entry.after_digest);
        assert_eq!(c3.entry.after_digest, None);

        // #9599: out-of-order revert of c1 or c2 must fail closed with instruction_revert_conflict.
        for non_top in [c1.entry.change_id, c2.entry.change_id] {
            let err = revert_change(home.path(), non_top).unwrap_err().to_string();
            assert!(err.contains(CODE_REVERT_CONFLICT), "{err}");
        }

        // #9599: LIFO revert of c3 restores "v2\n".
        let r3 = revert_change(home.path(), c3.entry.change_id).unwrap();
        assert_eq!(r3.entry.reverted_change_id, Some(c3.entry.change_id));
        assert_eq!(
            read_slot(home.path(), scope, slot).unwrap().as_deref(),
            Some("v2\n")
        );

        // #9599: double-revert of c3 fails closed.
        let dup_err = revert_change(home.path(), c3.entry.change_id)
            .unwrap_err()
            .to_string();
        assert!(dup_err.contains(CODE_REVERT_CONFLICT), "{dup_err}");

        // #9599: out-of-band disk tamper causes revert of c2 to fail closed on digest mismatch.
        std::fs::write(&c2.slot_path, "tampered\n").unwrap();
        let tamper_err = revert_change(home.path(), c2.entry.change_id)
            .unwrap_err()
            .to_string();
        assert!(tamper_err.contains(CODE_REVERT_CONFLICT), "{tamper_err}");

        // #9599: restore expected disk bytes and finish LIFO unwinding c2 -> "v1\n", then c1 -> absent.
        std::fs::write(&c2.slot_path, "v2\n").unwrap();
        let r2 = revert_change(home.path(), c2.entry.change_id).unwrap();
        assert_eq!(r2.entry.reverted_change_id, Some(c2.entry.change_id));
        assert_eq!(
            read_slot(home.path(), scope, slot).unwrap().as_deref(),
            Some("v1\n")
        );

        let r1 = revert_change(home.path(), c1.entry.change_id).unwrap();
        assert_eq!(r1.entry.reverted_change_id, Some(c1.entry.change_id));
        assert_eq!(read_slot(home.path(), scope, slot).unwrap(), None);
        assert_eq!(
            load_effective_instructions(home.path(), None).unwrap(),
            None
        );

        // #9599: verify ledger records all 6 operations and each revision JSON matches.
        let ledger = read_ledger(home.path()).unwrap();
        assert_eq!(ledger.len(), 6);
        for entry in &ledger {
            let rev = read_revision(home.path(), entry.change_id).unwrap();
            assert_eq!(rev.change_id, entry.change_id);
            assert_eq!(rev.before_digest, entry.before_digest);
            assert_eq!(rev.after_digest, entry.after_digest);
            assert_eq!(rev.reverted_change_id, entry.reverted_change_id);
        }
    }

    #[test]
    fn lifo_refuses_reverting_older_edit_even_when_newer_edit_restored_same_digest() {
        let home = tempfile::tempdir().unwrap();
        let scope = SeedInstructionScope::Personal;
        let slot = SeedInstructionSlot::Verifiers;

        let c1 = apply_slot_edit(home.path(), &edit_req(scope, slot, "A", "c1"), &[]).unwrap();
        let _c2 = apply_slot_edit(home.path(), &edit_req(scope, slot, "B", "c2"), &[]).unwrap();
        let _c3 = apply_slot_edit(home.path(), &edit_req(scope, slot, "A", "c3"), &[]).unwrap();

        let err = revert_change(home.path(), c1.entry.change_id)
            .unwrap_err()
            .to_string();
        assert!(err.contains(CODE_REVERT_CONFLICT), "{err}");
    }

    // #9599: Blocker 2 negative test — tampered revision snapshot whose self-digest matches itself
    // #9599: yet disagrees with ledger.jsonl must be refused fail-closed without touching the slot.
    #[test]
    fn revert_refuses_tampered_revision_snapshot_disagreeing_with_ledger() {
        let home = tempfile::tempdir().unwrap();
        let scope = SeedInstructionScope::Personal;
        let slot = SeedInstructionSlot::BaseRules;

        let _c1 = apply_slot_edit(home.path(), &edit_req(scope, slot, "v1\n", "c1"), &[]).unwrap();
        let c2 = apply_slot_edit(home.path(), &edit_req(scope, slot, "v2\n", "c2"), &[]).unwrap();

        // #9599: rewrite c2 revision snapshot with self-consistent spoofed before_content/before_digest.
        let mut rev = read_revision(home.path(), c2.entry.change_id).unwrap();
        rev.before_content = Some("spoofed\n".to_string());
        rev.before_digest = Some(sha256_digest(b"spoofed\n"));
        std::fs::write(&c2.revision_path, serde_json::to_vec_pretty(&rev).unwrap()).unwrap();

        let err = revert_change(home.path(), c2.entry.change_id)
            .unwrap_err()
            .to_string();
        assert!(err.contains(CODE_CORRUPT_STORE), "{err}");
        assert_eq!(
            read_slot(home.path(), scope, slot).unwrap().as_deref(),
            Some("v2\n")
        );
    }

    // #9599: Blocker 3 negative test — unlogged edits, off-ledger deletes, and missing ledger fail closed.
    #[test]
    fn load_effective_instructions_refuses_unlogged_edit_off_ledger_delete_and_missing_ledger() {
        let home = tempfile::tempdir().unwrap();
        let pid = Uuid::new_v4();
        let other_pid = Uuid::new_v4();

        let r_pers = apply_slot_edit(
            home.path(),
            &edit_req(
                SeedInstructionScope::Personal,
                SeedInstructionSlot::BaseRules,
                "logged personal\n",
                "seed",
            ),
            &[],
        )
        .unwrap();
        let r_proj = apply_slot_edit(
            home.path(),
            &edit_req(
                SeedInstructionScope::Project { project_id: pid },
                SeedInstructionSlot::Verifiers,
                "logged project\n",
                "seed",
            ),
            &[],
        )
        .unwrap();

        // #9599: 1. Unlogged modification of a logged .md file fails closed.
        std::fs::write(&r_pers.slot_path, "unlogged tamper\n").unwrap();
        let err_mod = load_effective_instructions(home.path(), Some(pid))
            .unwrap_err()
            .to_string();
        assert!(
            err_mod.contains(CODE_LEDGER_INTEGRITY_MISMATCH),
            "{err_mod}"
        );
        std::fs::write(&r_pers.slot_path, "logged personal\n").unwrap();
        assert!(
            load_effective_instructions(home.path(), Some(pid))
                .unwrap()
                .is_some()
        );

        // #9599: 2. Off-ledger deletion of an active project slot fails closed for that project,
        // #9599:    while an unrelated project (without that slot) still loads cleanly.
        std::fs::remove_file(&r_proj.slot_path).unwrap();
        let err_del = load_effective_instructions(home.path(), Some(pid))
            .unwrap_err()
            .to_string();
        assert!(
            err_del.contains(CODE_LEDGER_INTEGRITY_MISMATCH),
            "{err_del}"
        );
        assert!(
            load_effective_instructions(home.path(), Some(other_pid))
                .unwrap()
                .is_some()
        );
        std::fs::write(&r_proj.slot_path, "logged project\n").unwrap();

        // #9599: 3. Unlogged extra .md file planted in personal scope fails closed.
        let rogue_path = slot_path(
            home.path(),
            SeedInstructionScope::Personal,
            SeedInstructionSlot::Guardrails,
        );
        std::fs::write(&rogue_path, "unlogged guardrail\n").unwrap();
        let err_rogue = load_effective_instructions(home.path(), Some(pid))
            .unwrap_err()
            .to_string();
        assert!(
            err_rogue.contains(CODE_LEDGER_INTEGRITY_MISMATCH),
            "{err_rogue}"
        );
        std::fs::remove_file(&rogue_path).unwrap();

        // #9599: 3b. Unexpected non-canonical filename (`rogue.md`) in personal or project scope fails closed.
        let personal_rogue = r_pers.slot_path.parent().unwrap().join("rogue.md");
        std::fs::write(&personal_rogue, "unexpected personal file\n").unwrap();
        let err_personal_rogue = load_effective_instructions(home.path(), Some(pid))
            .unwrap_err()
            .to_string();
        assert!(
            err_personal_rogue.contains(CODE_LEDGER_INTEGRITY_MISMATCH),
            "{err_personal_rogue}"
        );
        std::fs::remove_file(&personal_rogue).unwrap();

        let project_rogue = r_proj.slot_path.parent().unwrap().join("rogue.md");
        std::fs::write(&project_rogue, "unexpected project file\n").unwrap();
        let err_project_rogue = load_effective_instructions(home.path(), Some(pid))
            .unwrap_err()
            .to_string();
        assert!(
            err_project_rogue.contains(CODE_LEDGER_INTEGRITY_MISMATCH),
            "{err_project_rogue}"
        );
        std::fs::remove_file(&project_rogue).unwrap();

        // #9599: 4. Missing ledger.jsonl while .md files remain fails closed.
        std::fs::remove_file(ledger_path(home.path())).unwrap();
        let err_missing = load_effective_instructions(home.path(), Some(pid))
            .unwrap_err()
            .to_string();
        assert!(
            err_missing.contains(CODE_LEDGER_INTEGRITY_MISMATCH),
            "{err_missing}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn enforces_0700_dirs_0600_files_and_refuses_symlinks_fail_closed() {
        let home = tempfile::tempdir().unwrap();
        let receipt = apply_slot_edit(
            home.path(),
            &edit_req(
                SeedInstructionScope::Personal,
                SeedInstructionSlot::BaseRules,
                "strict mode rule\n",
                "perms",
            ),
            &[],
        )
        .unwrap();

        let grown = home.path().join(GROWN_DIR_NAME);
        let instructions = grown.join(INSTRUCTIONS_DIR_NAME);
        let personal = instructions.join(PERSONAL_DIR_NAME);
        let revisions = grown.join(REVISIONS_DIR_NAME);
        for dir in [&grown, &instructions, &personal, &revisions] {
            let mode = std::fs::metadata(dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "dir {} has mode {mode:o}", dir.display());
        }
        for file in [
            &receipt.slot_path,
            &receipt.revision_path,
            &ledger_path(home.path()),
        ] {
            let mode = std::fs::metadata(file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "file {} has mode {mode:o}", file.display());
        }

        // #9599: plant a symlink at a slot file — both read and write must refuse fail-closed.
        let decoy = home.path().join("decoy.txt");
        std::fs::write(&decoy, "outside").unwrap();
        let link_slot = personal.join(SeedInstructionSlot::Guardrails.filename());
        std::os::unix::fs::symlink(&decoy, &link_slot).unwrap();

        let read_err = load_effective_instructions(home.path(), None)
            .unwrap_err()
            .to_string();
        assert!(read_err.contains(CODE_SYMLINK_REFUSED), "{read_err}");

        let write_err = apply_slot_edit(
            home.path(),
            &edit_req(
                SeedInstructionScope::Personal,
                SeedInstructionSlot::Guardrails,
                "overwrite attempt",
                "symlink test",
            ),
            &[],
        )
        .unwrap_err()
        .to_string();
        assert!(write_err.contains(CODE_SYMLINK_REFUSED), "{write_err}");
        assert_eq!(std::fs::read_to_string(&decoy).unwrap(), "outside");

        // #9599: plant a symlink at `<seed_home>/grown` — must refuse fail-closed.
        let home_link = tempfile::tempdir().unwrap();
        let target_dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(target_dir.path(), home_link.path().join(GROWN_DIR_NAME))
            .unwrap();
        let dir_err = load_effective_instructions(home_link.path(), None)
            .unwrap_err()
            .to_string();
        assert!(dir_err.contains(CODE_SYMLINK_REFUSED), "{dir_err}");
    }

    // #9599: Blocker 1 negative test — FIFO at ledger.jsonl or .lock refuses without hanging or mutating slot.
    #[cfg(target_os = "linux")]
    #[test]
    fn refuses_fifo_at_ledger_and_lock_without_hanging_or_publishing_slot() {
        use rustix::fs::{FileType, Mode, mknodat};

        let home = tempfile::tempdir().unwrap();
        let grown = home.path().join(GROWN_DIR_NAME);
        std::fs::create_dir_all(&grown).unwrap();
        let fifo_ledger = grown.join(LEDGER_FILENAME);
        mknodat(
            rustix::fs::CWD,
            &fifo_ledger,
            FileType::Fifo,
            Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();

        let err = apply_slot_edit(
            home.path(),
            &edit_req(
                SeedInstructionScope::Personal,
                SeedInstructionSlot::BaseRules,
                "must not publish\n",
                "fifo ledger test",
            ),
            &[],
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains(CODE_NOT_REGULAR_FILE), "{err}");
        assert!(
            !slot_path(
                home.path(),
                SeedInstructionScope::Personal,
                SeedInstructionSlot::BaseRules
            )
            .exists(),
            "slot must not be published when ledger.jsonl is not a regular file"
        );

        let home2 = tempfile::tempdir().unwrap();
        let grown2 = home2.path().join(GROWN_DIR_NAME);
        std::fs::create_dir_all(&grown2).unwrap();
        mknodat(
            rustix::fs::CWD,
            grown2.join(LOCK_FILENAME),
            FileType::Fifo,
            Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();
        let lock_err = apply_slot_edit(
            home2.path(),
            &edit_req(
                SeedInstructionScope::Personal,
                SeedInstructionSlot::BaseRules,
                "must not lock fifo\n",
                "fifo lock test",
            ),
            &[],
        )
        .unwrap_err()
        .to_string();
        assert!(lock_err.contains(CODE_NOT_REGULAR_FILE), "{lock_err}");
    }

    // #9599: Blocker 4 storage helper test — private 0700/0600 runtime placement and symlink refusal.
    #[cfg(unix)]
    #[test]
    fn write_agy_runtime_system_prompt_enforces_0700_0600_and_refuses_symlink_runtime() {
        let home = tempfile::tempdir().unwrap();
        let inv = Uuid::new_v4();
        let path = write_agy_runtime_system_prompt(home.path(), inv, "grown prompt\n").unwrap();
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some(format!("agy-system-{inv}.md").as_str())
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "grown prompt\n");
        let runtime_dir = home.path().join(GROWN_DIR_NAME).join(RUNTIME_DIR_NAME);
        assert_eq!(
            std::fs::metadata(&runtime_dir)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let bad_home = tempfile::tempdir().unwrap();
        let decoy = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(bad_home.path().join(GROWN_DIR_NAME)).unwrap();
        std::os::unix::fs::symlink(
            decoy.path(),
            bad_home.path().join(GROWN_DIR_NAME).join(RUNTIME_DIR_NAME),
        )
        .unwrap();
        let err = write_agy_runtime_system_prompt(bad_home.path(), Uuid::new_v4(), "x")
            .unwrap_err()
            .to_string();
        assert!(err.contains(CODE_SYMLINK_REFUSED), "{err}");
    }

    #[test]
    fn tokenless_seed_launch_resolver_respects_token_and_eval_gates() {
        let home = tempfile::tempdir().unwrap();
        let pid = Uuid::new_v4();
        apply_slot_edit(
            home.path(),
            &edit_req(
                SeedInstructionScope::Personal,
                SeedInstructionSlot::BaseRules,
                "Always keep changes small.\n",
                "seed",
            ),
            &[],
        )
        .unwrap();

        let mut cfg = LaunchConfig {
            rsi_session_id: Some(Uuid::new_v4()),
            rsi_socket: Some(home.path().join(rsi_common::identity::SOCKET_FILENAME)),
            project_id: Some(pid),
            inject_harness_preamble: false,
            ..LaunchConfig::for_query("hello")
        };
        let eff = for_tokenless_seed_launch(&cfg)
            .unwrap()
            .expect("tokenless launch loads grown instructions");
        assert!(eff.rendered.contains("Always keep changes small."));

        // #9599: tokened launch does not load tokenless Seed grown instructions.
        cfg.rsi_session_token = Some("tok-123".into());
        assert_eq!(for_tokenless_seed_launch(&cfg).unwrap(), None);

        // #9635: Seed launches carrying `seed_agent_tools: true` still load grown instructions.
        cfg.seed_agent_tools = true;
        let seed_eff = for_tokenless_seed_launch(&cfg)
            .unwrap()
            .expect("seed_agent_tools launch loads grown instructions");
        assert!(seed_eff.rendered.contains("Always keep changes small."));

        // #9599: eval replay (skip_context_pipeline = true) stays verbatim.
        cfg.rsi_session_token = None;
        cfg.seed_agent_tools = false;
        cfg.skip_context_pipeline = true;
        assert_eq!(for_tokenless_seed_launch(&cfg).unwrap(), None);
    }
}
