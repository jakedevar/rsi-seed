//! #9598: Inspectable Seed `D2` memory (`R1`–`R6`) wire types, bounded recall
//! renderer, pure-Rust `.git/config` remote inspector, and fail-closed
//! personal-layer project-contamination guard.

use std::collections::BTreeSet;
#[cfg(unix)]
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[cfg(unix)]
use crate::asset_fs::AssetDir;
use crate::external_report::{
    MIN_IDENTIFIER_CHARS, Redactions, contains_identifier, remote_identifiers, ticket_keys,
};
use crate::outbound_guard::{OutboundFinding, OutboundPolicy, has_cross_project_reference};

/// #9598: fixed override header prepended to every `SeedMemoryRecall` output (`R3`).
pub const SEED_MEMORY_RECALL_HEADER: &str = "The current conversation overrides anything below.";

/// #9598: maximum UTF-8 byte length of a stored memory item's `text`.
pub const SEED_MEMORY_MAX_ITEM_BYTES: usize = 4096;

/// #9598: default and hard maximum item count returned by `SeedMemoryRecall` (`R3`).
pub const SEED_MEMORY_RECALL_DEFAULT_LIMIT: usize = 8;
pub const SEED_MEMORY_RECALL_MAX_LIMIT: usize = 8;

/// #9598: default and hard maximum UTF-8 byte budget for `SeedMemoryRecall` (`R3`).
pub const SEED_MEMORY_RECALL_DEFAULT_MAX_BYTES: usize = 4096;
pub const SEED_MEMORY_RECALL_MAX_BYTES: usize = 4096;

/// #9598: default and hard maximum item count returned by `SeedMemoryList`.
pub const SEED_MEMORY_LIST_DEFAULT_LIMIT: usize = 100;
pub const SEED_MEMORY_LIST_MAX_LIMIT: usize = 1000;

/// #9598: unverified memory item TTL in days (`R6`).
pub const SEED_MEMORY_UNVERIFIED_TTL_DAYS: i64 = 14;

/// #9598: maximum byte length of optional `author_model`.
pub const SEED_MEMORY_MAX_AUTHOR_MODEL_BYTES: usize = 256;

/// #9598: stable RPC refusal codes for Seed D2 memory.
pub const ERR_PERSONAL_CONTAINS_PROJECT: &str = "personal_memory_contains_project_content";
pub const ERR_PROVENANCE_PROJECT_MISMATCH: &str = "memory_provenance_project_mismatch";
pub const ERR_MEMORY_ITEM_NOT_FOUND: &str = "memory_item_not_found";
pub const ERR_MEMORY_PROJECT_NOT_FOUND: &str = "memory_project_not_found";
pub const ERR_MEMORY_TEXT_INVALID: &str = "memory_text_invalid";
pub const ERR_MEMORY_SOURCE_INCOMPLETE: &str = "memory_source_incomplete";
pub const ERR_MEMORY_AUTHOR_CONFLICT: &str = "memory_author_conflict";
pub const ERR_MEMORY_ALREADY_SUPERSEDED: &str = "memory_item_already_superseded";
pub const ERR_MEMORY_ALREADY_DELETED: &str = "memory_item_deleted";
pub const ERR_MEMORY_RECALL_BUDGET_TOO_SMALL: &str = "memory_recall_max_bytes_too_small";
pub const ERR_PERSONAL_GUARD_UNREADABLE: &str = "personal_memory_guard_unreadable";

// #9598: bounded sizes and traversal depth for pure-Rust `.git` pointer, config,
// #9598: and operator denylist reads (zero subprocesses, zero symlink traversal).
const MAX_GIT_POINTER_BYTES: u64 = 64 * 1024;
const MAX_GIT_CONFIG_BYTES: u64 = 1024 * 1024;
const MAX_OPERATOR_DENYLIST_BYTES: u64 = 1024 * 1024;
#[cfg(unix)]
const MAX_PINNED_PATH_STEPS: usize = 128;

// #9598: standards and non-tracker technical prefixes allowed in personal memory notes
// #9598: (e.g., `UTF-8`, `SHA-256`, `ISO-8601`, `RFC-9110`), while workplace tracker keys
// #9598: (`PROJ-123`, `ENG-42`, `ACME-99`) fail closed.
const STANDARD_PUBLIC_TICKET_PREFIXES: &[&str] = &[
    "AES", "ANSI", "ARM", "ASCII", "AVX", "BASE", "ECMA", "HMAC", "HTTP", "HTTPS", "IEEE", "ISO",
    "MIME", "PDF", "POSIX", "RFC", "RSA", "SHA", "SPDX", "SSE", "SSL", "TLS", "UTF", "UUID", "X86",
];

/// #9598: persistence layer kind (`personal` vs `project`, `D2b` / `R4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeedMemoryScopeKind {
    Personal,
    Project,
}

impl SeedMemoryScopeKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Personal => "personal",
            Self::Project => "project",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "personal" => Ok(Self::Personal),
            "project" => Ok(Self::Project),
            other => Err(format!("invalid seed memory scope_kind: {other:?}")),
        }
    }
}

/// #9598: typed memory layer selector for writes and queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SeedMemoryScope {
    Personal,
    Project { project_id: Uuid },
}

impl SeedMemoryScope {
    #[must_use]
    pub const fn kind(self) -> SeedMemoryScopeKind {
        match self {
            Self::Personal => SeedMemoryScopeKind::Personal,
            Self::Project { .. } => SeedMemoryScopeKind::Project,
        }
    }

    #[must_use]
    pub const fn project_id(self) -> Option<Uuid> {
        match self {
            Self::Personal => None,
            Self::Project { project_id } => Some(project_id),
        }
    }

    pub fn from_parts(kind: SeedMemoryScopeKind, project_id: Option<Uuid>) -> Result<Self, String> {
        match (kind, project_id) {
            (SeedMemoryScopeKind::Personal, None) => Ok(Self::Personal),
            (SeedMemoryScopeKind::Project, Some(project_id)) => Ok(Self::Project { project_id }),
            (SeedMemoryScopeKind::Personal, Some(_)) => {
                Err("personal memory scope must not carry scope_project_id".into())
            }
            (SeedMemoryScopeKind::Project, None) => {
                Err("project memory scope requires scope_project_id".into())
            }
        }
    }
}

/// #9598: three strictly separated memory kinds (`R2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeedMemoryKind {
    Fact,
    Decision,
    Obligation,
}

impl SeedMemoryKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fact => "fact",
            Self::Decision => "decision",
            Self::Obligation => "obligation",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "fact" => Ok(Self::Fact),
            "decision" => Ok(Self::Decision),
            "obligation" => Ok(Self::Obligation),
            other => Err(format!("invalid seed memory kind: {other:?}")),
        }
    }
}

/// #9598: authorship provenance (`operator` vs `agent`, `R1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeedMemoryAuthorKind {
    Operator,
    Agent,
}

impl SeedMemoryAuthorKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Operator => "operator",
            Self::Agent => "agent",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "operator" => Ok(Self::Operator),
            "agent" => Ok(Self::Agent),
            other => Err(format!("invalid seed memory author_kind: {other:?}")),
        }
    }
}

/// #9598: lifecycle state of a stored memory item (`R1`, `R5`, `R6`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeedMemoryState {
    Unverified,
    Verified,
    Superseded,
    DeletedStub,
}

impl SeedMemoryState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unverified => "unverified",
            Self::Verified => "verified",
            Self::Superseded => "superseded",
            Self::DeletedStub => "deleted_stub",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "unverified" => Ok(Self::Unverified),
            "verified" => Ok(Self::Verified),
            "superseded" => Ok(Self::Superseded),
            "deleted_stub" => Ok(Self::DeletedStub),
            other => Err(format!("invalid seed memory state: {other:?}")),
        }
    }
}

/// #9598, #9668: immutable `(session_id, launch_working_dir, launch_project_id)`
/// and independent operator `(model, effort)` pin provenance captured at launch
/// admission and never mutated by `UpdateSessionProject` or later turns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedSessionLaunchProvenance {
    pub session_id: Uuid,
    pub launch_working_dir: String,
    pub launch_project_id: Option<Uuid>,
    pub recorded_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_pinned_by_operator: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_pinned_by_operator: Option<bool>,
}

/// #9598: one inspectable Seed `D2` memory record stored in `seed_memory_items`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedMemoryItem {
    pub id: Uuid,
    pub scope_kind: SeedMemoryScopeKind,
    pub scope_project_id: Option<Uuid>,
    pub kind: SeedMemoryKind,
    pub text: String,
    pub author_kind: SeedMemoryAuthorKind,
    pub author_session_id: Option<Uuid>,
    pub author_model: Option<String>,
    pub source_session_id: Option<Uuid>,
    pub source_event_sequence: Option<i64>,
    pub source_byte_start: Option<usize>,
    pub source_byte_end: Option<usize>,
    pub state: SeedMemoryState,
    pub verified_by: Option<String>,
    pub verified_how: Option<String>,
    pub verified_at: Option<String>,
    pub created_at: String,
    pub expires_at: Option<String>,
    pub superseded_by_id: Option<Uuid>,
    pub deleted_at: Option<String>,
}

/// #9598: request payload for `SeedMemoryNote`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeedMemoryNoteParams {
    pub scope: SeedMemoryScope,
    pub kind: SeedMemoryKind,
    pub text: String,
    #[serde(default)]
    pub author_kind: Option<SeedMemoryAuthorKind>,
    #[serde(default)]
    pub claim_operator_direct: bool,
    #[serde(default)]
    pub author_session_id: Option<Uuid>,
    #[serde(default)]
    pub author_model: Option<String>,
    #[serde(default)]
    pub source_session_id: Option<Uuid>,
    #[serde(default)]
    pub source_event_sequence: Option<i64>,
    #[serde(default)]
    pub source_byte_start: Option<usize>,
    #[serde(default)]
    pub source_byte_end: Option<usize>,
}

/// #9598: response payload for `SeedMemoryNote`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedMemoryNoteResult {
    pub item: SeedMemoryItem,
}

/// #9598: request payload for `SeedMemoryRecall`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeedMemoryRecallParams {
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub scope: Option<SeedMemoryScope>,
    #[serde(default)]
    pub session_id: Option<Uuid>,
    #[serde(default)]
    pub include_personal: Option<bool>,
    #[serde(default)]
    pub kinds: Option<Vec<SeedMemoryKind>>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub max_bytes: Option<usize>,
}

/// #9598: response payload for `SeedMemoryRecall`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedMemoryRecallResult {
    pub header: String,
    pub rendered: String,
    pub items: Vec<SeedMemoryItem>,
    pub total_matched: usize,
    pub truncated: bool,
    pub byte_len: usize,
}

/// #9598: request payload for `SeedMemoryList`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeedMemoryListParams {
    #[serde(default)]
    pub scope: Option<SeedMemoryScope>,
    #[serde(default)]
    pub kinds: Option<Vec<SeedMemoryKind>>,
    #[serde(default)]
    pub include_expired: bool,
    #[serde(default)]
    pub include_superseded: bool,
    #[serde(default)]
    pub include_deleted_stubs: bool,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// #9598: response payload for `SeedMemoryList`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedMemoryListResult {
    pub items: Vec<SeedMemoryItem>,
}

/// #9598: request payload for `SeedMemoryShow`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeedMemoryShowParams {
    pub id: Uuid,
}

/// #9598: response payload for `SeedMemoryShow`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedMemoryShowResult {
    pub item: SeedMemoryItem,
    pub is_expired: bool,
}

/// #9598: request payload for `SeedMemoryCorrect`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeedMemoryCorrectParams {
    pub target_id: Uuid,
    pub text: String,
    #[serde(default)]
    pub kind: Option<SeedMemoryKind>,
    #[serde(default)]
    pub scope: Option<SeedMemoryScope>,
}

/// #9598: response payload for `SeedMemoryCorrect`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedMemoryCorrectResult {
    pub item: SeedMemoryItem,
    pub superseded_item: SeedMemoryItem,
}

/// #9598: request payload for `SeedMemoryDelete`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeedMemoryDeleteParams {
    pub id: Uuid,
}

/// #9598: response payload for `SeedMemoryDelete`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedMemoryDeleteResult {
    pub item: SeedMemoryItem,
    pub already_deleted: bool,
}

/// #9598: validate candidate memory text (non-blank, NUL-free, `<= 4096` UTF-8 bytes).
pub fn validate_memory_text(text: &str) -> Result<(), &'static str> {
    if text.contains('\0') {
        return Err("memory text must not contain NUL bytes");
    }
    if text.trim().is_empty() {
        return Err("memory text must not be blank");
    }
    if text.len() > SEED_MEMORY_MAX_ITEM_BYTES {
        return Err("memory text exceeds 4096 UTF-8 bytes");
    }
    Ok(())
}

/// #9598: validate optional `author_model`.
pub fn validate_optional_author_model(model: Option<&str>) -> Result<(), &'static str> {
    let Some(model) = model else {
        return Ok(());
    };
    if model.contains('\0') {
        return Err("author_model must not contain NUL bytes");
    }
    if model.trim().is_empty() {
        return Err("author_model must not be blank");
    }
    if model.len() > SEED_MEMORY_MAX_AUTHOR_MODEL_BYTES {
        return Err("author_model exceeds 256 UTF-8 bytes");
    }
    Ok(())
}

/// #9598: split a recall query into deduplicated lowercase whitespace tokens.
#[must_use]
pub fn recall_query_tokens(query: Option<&str>) -> Vec<String> {
    let Some(query) = query else {
        return Vec::new();
    };
    let mut seen = BTreeSet::new();
    let mut tokens = Vec::new();
    for raw in query.split_whitespace() {
        let lower = raw.to_lowercase();
        if !lower.is_empty() && seen.insert(lower.clone()) {
            tokens.push(lower);
        }
    }
    tokens
}

/// #9598: deterministic case-insensitive token match for `SeedMemoryRecall`.
#[must_use]
pub fn recall_text_matches_tokens(text: &str, lowercase_tokens: &[String]) -> bool {
    if lowercase_tokens.is_empty() {
        return true;
    }
    let lowered = text.to_lowercase();
    lowercase_tokens
        .iter()
        .all(|token| lowered.contains(token.as_str()))
}

fn sanitize_single_line_for_recall(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_cr = false;
    for ch in text.chars() {
        match ch {
            '\r' => {
                out.push(' ');
                prev_cr = true;
            }
            '\n' => {
                if !prev_cr {
                    out.push(' ');
                }
                prev_cr = false;
            }
            other => {
                out.push(other);
                prev_cr = false;
            }
        }
    }
    out
}

fn truncate_utf8_prefix(text: &str, max_bytes: usize) -> &str {
    let mut end = text.len().min(max_bytes);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// #9598: render already-sorted active recall candidates cleanly under
/// [`SEED_MEMORY_RECALL_HEADER`], strictly enforcing `<= 8` items and
/// `<= 4096` UTF-8 bytes (`R3`).
pub fn render_recall_items(
    candidates: Vec<SeedMemoryItem>,
    limit: Option<usize>,
    max_bytes: Option<usize>,
) -> Result<SeedMemoryRecallResult, &'static str> {
    let effective_limit = limit
        .unwrap_or(SEED_MEMORY_RECALL_DEFAULT_LIMIT)
        .min(SEED_MEMORY_RECALL_MAX_LIMIT);
    let effective_max_bytes = max_bytes
        .unwrap_or(SEED_MEMORY_RECALL_DEFAULT_MAX_BYTES)
        .min(SEED_MEMORY_RECALL_MAX_BYTES);
    if effective_max_bytes < SEED_MEMORY_RECALL_HEADER.len() {
        return Err("max_bytes must be at least the length of the recall override header");
    }

    let total_matched = candidates.len();
    let mut rendered = String::from(SEED_MEMORY_RECALL_HEADER);
    let mut items = Vec::with_capacity(effective_limit.min(total_matched));
    let mut truncated = false;

    for item in candidates {
        if items.len() >= effective_limit {
            truncated = true;
            break;
        }
        let scope_label = match (item.scope_kind, item.scope_project_id) {
            (SeedMemoryScopeKind::Personal, _) => "personal".to_string(),
            (SeedMemoryScopeKind::Project, Some(project_id)) => format!("project:{project_id}"),
            (SeedMemoryScopeKind::Project, None) => "project".to_string(),
        };
        let prefix = format!(
            "\n- [id={} kind={} scope={} author_kind={} state={} created_at={}] ",
            item.id,
            item.kind.as_str(),
            scope_label,
            item.author_kind.as_str(),
            item.state.as_str(),
            item.created_at,
        );
        let body = sanitize_single_line_for_recall(&item.text);
        let full_entry_len = prefix.len() + body.len();
        if rendered.len() + full_entry_len <= effective_max_bytes {
            rendered.push_str(&prefix);
            rendered.push_str(&body);
            items.push(item);
        } else if items.is_empty() {
            // #9598: if the single highest-priority item exceeds the byte budget
            // #9598: (for example, a 4096-byte item), fit its header + UTF-8-safe prefix + `...`
            // #9598: inside `effective_max_bytes` so recall remains bounded and non-empty when possible.
            let remaining = effective_max_bytes.saturating_sub(rendered.len());
            const ELLIPSIS: &str = "...";
            if remaining > prefix.len() + ELLIPSIS.len() {
                let body_budget = remaining - prefix.len() - ELLIPSIS.len();
                let clipped = truncate_utf8_prefix(&body, body_budget);
                rendered.push_str(&prefix);
                rendered.push_str(clipped);
                rendered.push_str(ELLIPSIS);
                items.push(item);
            }
            truncated = true;
            break;
        } else {
            truncated = true;
            break;
        }
    }

    let byte_len = rendered.len();
    debug_assert!(byte_len <= effective_max_bytes);
    debug_assert!(items.len() <= effective_limit);
    Ok(SeedMemoryRecallResult {
        header: SEED_MEMORY_RECALL_HEADER.to_string(),
        rendered,
        items,
        total_matched,
        truncated,
        byte_len,
    })
}

/// #9598: registered project metadata supplied to the personal-layer contamination guard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeedMemoryProjectDescriptor {
    pub name: String,
    pub path: Option<String>,
    pub remote_urls: Vec<String>,
}

/// #9598: why a `Personal` memory write was refused (never echoes the matched value).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersonalContaminationFinding {
    ProjectPath,
    ProjectIdentifier,
    CrossProjectReference,
    TicketKey,
    OperatorDenylist,
}

impl PersonalContaminationFinding {
    #[must_use]
    pub const fn describe(self) -> &'static str {
        match self {
            Self::ProjectPath => "contains a registered project path",
            Self::ProjectIdentifier => "names a registered project, basename, or git remote token",
            Self::CrossProjectReference => "references a project issue or repository URL",
            Self::TicketKey => "contains an issue-tracker ticket key",
            Self::OperatorDenylist => "matches a term on the operator outbound denylist",
        }
    }
}

/// #9598: fail-closed result of scanning a candidate `Personal` memory write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PersonalMemoryGuardError {
    Contaminated(PersonalContaminationFinding),
    Unreadable(String),
}

impl PersonalMemoryGuardError {
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Contaminated(_) => ERR_PERSONAL_CONTAINS_PROJECT,
            Self::Unreadable(_) => ERR_PERSONAL_GUARD_UNREADABLE,
        }
    }

    // #9618: return unprefixed human detail so StructuredRpc formats "{code}: {detail}" once.
    #[must_use]
    pub fn detail(&self) -> String {
        match self {
            Self::Contaminated(finding) => format!(
                "personal memory {}; store project-specific knowledge in a project scope instead",
                finding.describe()
            ),
            Self::Unreadable(detail) => detail.clone(),
        }
    }
}

impl std::fmt::Display for PersonalMemoryGuardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code(), self.detail())
    }
}

impl std::error::Error for PersonalMemoryGuardError {}

fn read_bounded_handle_bytes(
    file: std::fs::File,
    max_bytes: u64,
    label: &str,
) -> Result<Vec<u8>, String> {
    let meta = file
        .metadata()
        .map_err(|error| format!("cannot stat {label}: {error}"))?;
    if !meta.is_file() {
        return Err(format!("{label} is not a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {label}: {error}"))?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!("{label} exceeds {max_bytes} bytes"));
    }
    Ok(bytes)
}

#[cfg(unix)]
fn is_symlink_in_dir(parent: &AssetDir, name: &OsStr) -> Result<bool, String> {
    let dir_file = parent
        .try_clone_file()
        .map_err(|error| format!("cannot clone pinned directory descriptor: {error}"))?;
    match rustix::fs::statat(&dir_file, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => {
            Ok(rustix::fs::FileType::from_raw_mode(stat.st_mode as _)
                == rustix::fs::FileType::Symlink)
        }
        Err(rustix::io::Errno::NOENT) => Ok(false),
        Err(error) => Err(format!("cannot stat pinned path component: {error}")),
    }
}

#[cfg(unix)]
enum PinnedDirLookup {
    Dir(AssetDir, Vec<OsString>),
    MissingOrNonDir,
}

#[cfg(unix)]
fn build_path_from_stack(stack: &[OsString]) -> PathBuf {
    let mut path = PathBuf::from("/");
    for part in stack {
        path.push(part);
    }
    path
}

// #9598: traverse every path component from the anchor directory using pinned
// #9598: `AssetDir` (`openat` with `O_NOFOLLOW | O_DIRECTORY | O_CLOEXEC`).
// #9598: Every normal segment is verified before any `..` pops it, so `symlink/..`
// #9598: and symlinked intermediate/root/target components all fail closed.
#[cfg(unix)]
fn step_pinned_dir(
    start: Option<(AssetDir, Vec<OsString>)>,
    target: &Path,
    allow_missing_or_nondir: bool,
    label: &str,
) -> Result<PinnedDirLookup, String> {
    let (mut current, mut stack) = match start {
        Some(pair) if !target.is_absolute() => pair,
        _ => {
            if !target.is_absolute() {
                return Err(format!("{label} must be an absolute path"));
            }
            let root = AssetDir::open(Path::new("/"))
                .map_err(|error| format!("cannot open filesystem root for {label}: {error}"))?;
            (root, Vec::new())
        }
    };

    let mut steps = 0usize;
    for component in target.components() {
        steps += 1;
        if steps > MAX_PINNED_PATH_STEPS {
            return Err(format!("{label} exceeds maximum traversal depth"));
        }
        match component {
            std::path::Component::RootDir => {
                current = AssetDir::open(Path::new("/"))
                    .map_err(|error| format!("cannot open filesystem root for {label}: {error}"))?;
                stack.clear();
            }
            std::path::Component::CurDir => {}
            std::path::Component::Normal(name) => match current.open_dir(Path::new(name)) {
                Ok(next) => {
                    current = next;
                    stack.push(name.to_os_string());
                }
                Err(error) => {
                    // #9598: distinguish symlinks from missing/non-dir entries via
                    // #9598: `statat(AT_SYMLINK_NOFOLLOW)` on the pinned parent fd.
                    if error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error())
                        || is_symlink_in_dir(&current, name)?
                    {
                        return Err(format!("{label} traverses a symlinked path component"));
                    }
                    if allow_missing_or_nondir
                        && matches!(
                            error.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                        )
                    {
                        return Ok(PinnedDirLookup::MissingOrNonDir);
                    }
                    return Err(format!("cannot open {label}: {error}"));
                }
            },
            std::path::Component::ParentDir => {
                if stack.pop().is_none() {
                    return Err(format!("{label} traverses above filesystem root"));
                }
                let parent_path = build_path_from_stack(&stack);
                current = AssetDir::open(&parent_path).map_err(|error| {
                    format!("cannot re-pin parent directory for {label}: {error}")
                })?;
            }
            std::path::Component::Prefix(_) => {
                return Err(format!("unsupported path prefix in {label}"));
            }
        }
    }
    Ok(PinnedDirLookup::Dir(current, stack))
}

#[cfg(unix)]
fn read_pinned_regular_bytes_opt(
    dir: &AssetDir,
    name: &OsStr,
    max_bytes: u64,
    label: &str,
) -> Result<Option<Vec<u8>>, String> {
    match dir.read_file(Path::new(name)) {
        Ok(file) => read_bounded_handle_bytes(file, max_bytes, label).map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            if error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error())
                || is_symlink_in_dir(dir, name)?
            {
                return Err(format!("{label} is a symlink"));
            }
            Err(format!("cannot read {label}: {error}"))
        }
    }
}

#[cfg(unix)]
fn read_pinned_regular_file_opt(
    dir: &AssetDir,
    name: &OsStr,
    max_bytes: u64,
    label: &str,
) -> Result<Option<String>, String> {
    read_pinned_regular_bytes_opt(dir, name, max_bytes, label)
        .map(|opt| opt.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
}

#[cfg(unix)]
fn resolve_pinned_git_common_dir(dir: &Path) -> Result<Option<AssetDir>, String> {
    let PinnedDirLookup::Dir(mut current, mut stack) =
        step_pinned_dir(None, dir, true, "registered project directory")?
    else {
        return Ok(None);
    };

    loop {
        let dot_git = OsStr::new(".git");
        let git_dir_opt = match current.open_dir(Path::new(dot_git)) {
            Ok(git_dir) => {
                let mut git_stack = stack.clone();
                git_stack.push(dot_git.to_os_string());
                Some((git_dir, git_stack))
            }
            Err(error) => {
                if error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error())
                    || is_symlink_in_dir(&current, dot_git)?
                {
                    return Err("registered project has a symlinked .git entry".into());
                }
                if error.kind() == std::io::ErrorKind::NotFound {
                    None
                } else {
                    // #9598: `.git` is not a directory and not missing — attempt to read it
                    // #9598: as a pinned regular gitfile (`O_NOFOLLOW | O_NONBLOCK`).
                    let raw = read_pinned_regular_file_opt(
                        &current,
                        dot_git,
                        MAX_GIT_POINTER_BYTES,
                        "repository gitfile",
                    )?
                    .ok_or_else(|| "repository gitfile vanished during inspection".to_string())?;
                    let Some(target) = raw
                        .lines()
                        .next()
                        .and_then(|line| line.trim().strip_prefix("gitdir:"))
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        return Err("malformed repository gitfile".into());
                    };
                    let PinnedDirLookup::Dir(git_dir, git_stack) = step_pinned_dir(
                        Some((current, stack.clone())),
                        Path::new(target),
                        false,
                        "repository gitdir",
                    )?
                    else {
                        return Err("repository gitdir target is missing".into());
                    };
                    return resolve_pinned_commondir(git_dir, git_stack).map(Some);
                }
            }
        };

        if let Some((git_dir, git_stack)) = git_dir_opt {
            return resolve_pinned_commondir(git_dir, git_stack).map(Some);
        }

        if stack.pop().is_none() {
            return Ok(None);
        }
        let parent_path = build_path_from_stack(&stack);
        current = AssetDir::open(&parent_path)
            .map_err(|error| format!("cannot re-pin ancestor directory: {error}"))?;
    }
}

#[cfg(unix)]
fn resolve_pinned_commondir(
    git_dir: AssetDir,
    git_stack: Vec<OsString>,
) -> Result<AssetDir, String> {
    let Some(raw) = read_pinned_regular_file_opt(
        &git_dir,
        OsStr::new("commondir"),
        MAX_GIT_POINTER_BYTES,
        "repository commondir",
    )?
    else {
        return Ok(git_dir);
    };
    let rel = raw.trim();
    if rel.is_empty() {
        return Ok(git_dir);
    }
    let PinnedDirLookup::Dir(common_dir, _) = step_pinned_dir(
        Some((git_dir, git_stack)),
        Path::new(rel),
        false,
        "repository commondir target",
    )?
    else {
        return Err("repository commondir target is missing".into());
    };
    Ok(common_dir)
}

#[cfg(unix)]
fn read_pinned_operator_denylist(path: &Path) -> Result<Vec<String>, String> {
    let parent = path
        .parent()
        .ok_or_else(|| "operator outbound denylist path has no parent directory".to_string())?;
    let file_name = path
        .file_name()
        .ok_or_else(|| "operator outbound denylist path has no file name".to_string())?;
    let PinnedDirLookup::Dir(parent_dir, _) =
        step_pinned_dir(None, parent, true, "operator outbound denylist parent")?
    else {
        return Ok(Vec::new());
    };
    let Some(bytes) = read_pinned_regular_bytes_opt(
        &parent_dir,
        file_name,
        MAX_OPERATOR_DENYLIST_BYTES,
        "operator outbound denylist",
    )?
    else {
        return Ok(Vec::new());
    };
    // #9598: decode the operator denylist strictly as UTF-8 so corrupted bytes fail closed.
    let text = String::from_utf8(bytes)
        .map_err(|error| format!("operator outbound denylist is not valid UTF-8: {error}"))?;
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_string)
        .collect())
}

#[cfg(not(unix))]
fn read_bounded_regular_file_portable(
    path: &Path,
    max_bytes: u64,
    label: &str,
) -> Result<String, String> {
    let file = crate::asset_fs::open_regular_file_nofollow(path)
        .map_err(|error| format!("cannot read {label}: {error}"))?;
    let bytes = read_bounded_handle_bytes(file, max_bytes, label)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

// #9598: recognize both modern `[remote "<name>"]` and legacy `[remote.<name>]`
// #9598: Git config section headers (case-insensitive section name, UTF-8 safe).
fn is_remote_config_section(header: &str) -> bool {
    let header = header.trim();
    let (Some(prefix), Some(tail)) = (header.get(..6), header.get(6..)) else {
        return false;
    };
    if !prefix.eq_ignore_ascii_case("remote") {
        return false;
    }
    if let Some(after_dot) = tail.strip_prefix('.') {
        !after_dot.trim().is_empty()
    } else if tail.starts_with(char::is_whitespace) || tail.starts_with('"') {
        let sub = tail.trim();
        sub.starts_with('"') && sub.ends_with('"') && sub.len() >= 2
    } else {
        false
    }
}

fn parse_git_config_remote_urls(config_text: &str) -> Vec<String> {
    let mut urls = BTreeSet::new();
    let mut in_remote_section = false;
    let mut lines = config_text.lines();
    while let Some(first) = lines.next() {
        let mut line = first.to_string();
        while line.ends_with('\\') {
            line.pop();
            line.push_str(lines.next().unwrap_or_default());
        }
        let mut rest = line.trim();
        if rest.is_empty() || rest.starts_with('#') || rest.starts_with(';') {
            continue;
        }
        while rest.starts_with('[') {
            let mut end = None;
            let (mut quoted, mut escaped) = (false, false);
            for (idx, ch) in rest.char_indices().skip(1) {
                match ch {
                    _ if escaped => escaped = false,
                    '\\' if quoted => escaped = true,
                    '"' => quoted = !quoted,
                    ']' if !quoted => {
                        end = Some(idx);
                        break;
                    }
                    _ => {}
                }
            }
            let Some(close) = end else {
                in_remote_section = false;
                rest = "";
                break;
            };
            let header = rest[1..close].trim();
            in_remote_section = is_remote_config_section(header);
            rest = rest[close + 1..].trim();
        }
        if !in_remote_section || rest.is_empty() || rest.starts_with('#') || rest.starts_with(';') {
            continue;
        }
        let Some((raw_key, raw_val)) = rest.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        if !key.eq_ignore_ascii_case("url") && !key.eq_ignore_ascii_case("pushurl") {
            continue;
        }
        let mut val = String::new();
        let (mut quoted, mut escaped) = (false, false);
        for ch in raw_val.trim().chars() {
            match ch {
                _ if escaped => {
                    val.push(ch);
                    escaped = false;
                }
                '\\' if quoted => escaped = true,
                '"' => quoted = !quoted,
                '#' | ';' if !quoted => break,
                other => val.push(other),
            }
        }
        let cleaned = val.trim();
        if !cleaned.is_empty() {
            urls.insert(cleaned.to_string());
        }
    }
    urls.into_iter().collect()
}

/// #9598: read `[remote "..."]` and `[remote.<name>]` `url`/`pushurl` values
/// directly from a registered project's `.git/config` without spawning `git`
/// (zero subprocesses, compliant with `seedd` git-site confinement). On Unix,
/// traverses every directory component using pinned `AssetDir` (`O_NOFOLLOW |
/// O_DIRECTORY`) so no project root, `.git`, `gitdir:`, `commondir`, or `config`
/// symlink component is ever followed. Fails closed on any symlink or read error.
pub fn read_git_remote_urls_from_dir(dir: &Path) -> Result<Vec<String>, String> {
    #[cfg(unix)]
    {
        let Some(common_dir) = resolve_pinned_git_common_dir(dir)? else {
            return Ok(Vec::new());
        };
        let Some(text) = read_pinned_regular_file_opt(
            &common_dir,
            OsStr::new("config"),
            MAX_GIT_CONFIG_BYTES,
            "repository config",
        )?
        else {
            return Ok(Vec::new());
        };
        Ok(parse_git_config_remote_urls(&text))
    }
    #[cfg(not(unix))]
    {
        let config_path = dir.join(".git").join("config");
        if !config_path.exists() {
            return Ok(Vec::new());
        }
        let text = read_bounded_regular_file_portable(
            &config_path,
            MAX_GIT_CONFIG_BYTES,
            "repository config",
        )?;
        Ok(parse_git_config_remote_urls(&text))
    }
}

fn contains_identifier_exact_or_underscore(text: &str, identifiers: &[String]) -> bool {
    if identifiers.is_empty() {
        return false;
    }
    // #9598: check raw whole-word matches first, then also treat `_` as a word
    // #9598: separator (mirroring `export_scan.rs`) so `acme_notes` catches `acme`.
    let raw_match = contains_identifier_unfiltered(text, identifiers);
    if raw_match {
        return true;
    }
    let normalized_text = text.replace('_', " ");
    let normalized_ids: Vec<String> = identifiers.iter().map(|id| id.replace('_', " ")).collect();
    contains_identifier_unfiltered(&normalized_text, &normalized_ids)
}

fn contains_identifier_unfiltered(text: &str, identifiers: &[String]) -> bool {
    // #9598: `external_report::contains_identifier` filters out public RSI
    // #9598: identifiers (for GitHub reports about RSI itself). For `Personal` memory,
    // #9598: ANY registered project identifier of length >= 3 must be refused.
    if contains_identifier(text, identifiers) {
        return true;
    }
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let text_lower = text.to_lowercase();
    for raw in identifiers {
        let needle = raw.trim().to_lowercase();
        if needle.chars().count() < MIN_IDENTIFIER_CHARS {
            continue;
        }
        let mut from = 0;
        while let Some(rel) = text_lower[from..].find(needle.as_str()) {
            let start = from + rel;
            let end = start + needle.len();
            let first = needle.chars().next().is_some_and(word);
            let last = needle.chars().next_back().is_some_and(word);
            let before = text_lower[..start].chars().next_back().is_some_and(word);
            let after = text_lower[end..].chars().next().is_some_and(word);
            if !((first && before) || (last && after)) {
                return true;
            }
            let step = text_lower[start..].chars().next().map_or(1, char::len_utf8);
            from = start + step;
        }
    }
    false
}

/// #9598: fail-closed project-content contamination guard for `Personal` writes (`D2b`).
///
/// Scans `text` against:
/// 1. operator-local denylist terms (opened via pinned `AssetDir` with zero symlink
///    traversal on Unix) and `rsi_common::outbound_guard::OutboundPolicy` over every
///    registered project's name, path, basename, and git remotes;
/// 2. every registered project's raw name, path, path basename, remote URL, and remote
///    owner/repo tokens (including underscore-separated forms and projects named like
///    public identifiers);
/// 3. cross-project issue references (`owner/repo#N`, `Project #N`, forge issue URLs);
/// 4. issue-tracker ticket keys (`PROJ-123`) outside `STANDARD_PUBLIC_TICKET_PREFIXES`.
///
/// Never echoes any matched project name, path, remote, or ticket key in error output.
pub fn check_personal_memory_content(
    text: &str,
    projects: &[SeedMemoryProjectDescriptor],
    operator_denylist_path: Option<&Path>,
) -> Result<(), PersonalMemoryGuardError> {
    // #9598: read any explicit operator denylist through pinned no-symlink traversal
    // #9598: so neither a symlinked seed home nor a symlinked denylist file is followed.
    let operator_terms = match operator_denylist_path {
        Some(path) => {
            #[cfg(unix)]
            {
                read_pinned_operator_denylist(path).map_err(PersonalMemoryGuardError::Unreadable)?
            }
            #[cfg(not(unix))]
            {
                crate::outbound_guard::read_operator_terms(path)
                    .map_err(PersonalMemoryGuardError::Unreadable)?
            }
        }
        None => Vec::new(),
    };

    // #9598: check operator-local denylist terms against raw text first (fail-closed).
    if contains_identifier(text, &operator_terms) {
        return Err(PersonalMemoryGuardError::Contaminated(
            PersonalContaminationFinding::OperatorDenylist,
        ));
    }

    let mut policy = OutboundPolicy::empty();
    let local_home = dirs::home_dir()
        .map(|home| {
            home.to_string_lossy()
                .trim_end_matches(['/', '\\'])
                .to_owned()
        })
        .filter(|home| !home.is_empty());

    let mut extra_paths: Vec<String> = Vec::new();
    let mut extra_identifiers: Vec<String> = Vec::new();

    for project in projects {
        policy.add_project(&project.name, project.path.as_deref(), &project.remote_urls);

        let home_project = policy.is_home_project(project.path.as_deref())
            || project.path.as_deref().is_some_and(|path| {
                let trimmed = path.trim().trim_end_matches(['/', '\\']);
                local_home.as_deref() == Some(trimmed)
            });
        let mut redactions = Redactions::default();
        if home_project {
            for url in &project.remote_urls {
                redactions.identifiers.extend(remote_identifiers(url));
            }
        } else {
            redactions.add_project(&project.name, project.path.as_deref(), &project.remote_urls);
        }
        for literal in redactions.literals {
            if literal.trim_matches(['/', '\\']).contains(['/', '\\']) {
                extra_paths.push(literal);
            }
        }
        for ident in redactions.identifiers {
            if ident.trim().chars().count() >= MIN_IDENTIFIER_CHARS {
                extra_identifiers.push(ident);
            }
        }
        for url in &project.remote_urls {
            let trimmed = url.trim();
            if trimmed.len() >= MIN_IDENTIFIER_CHARS {
                extra_paths.push(trimmed.to_string());
            }
        }
    }

    // #9598: OutboundPolicy check (project paths, protected terms, cross-project refs).
    if let Err(finding) = policy.check_text(text) {
        let mapped = match finding {
            OutboundFinding::ProjectPath => PersonalContaminationFinding::ProjectPath,
            OutboundFinding::ProtectedTerm => PersonalContaminationFinding::ProjectIdentifier,
            OutboundFinding::CrossProjectReference => {
                PersonalContaminationFinding::CrossProjectReference
            }
        };
        return Err(PersonalMemoryGuardError::Contaminated(mapped));
    }

    // #9598: direct registered-project path and identifier check (covers underscore forms and
    // #9598: registered project names that `OutboundPolicy` would exempt for public harness reports).
    if extra_paths.iter().any(|path| text.contains(path.as_str())) {
        return Err(PersonalMemoryGuardError::Contaminated(
            PersonalContaminationFinding::ProjectPath,
        ));
    }
    if contains_identifier_exact_or_underscore(text, &extra_identifiers) {
        return Err(PersonalMemoryGuardError::Contaminated(
            PersonalContaminationFinding::ProjectIdentifier,
        ));
    }

    // #9598: cross-project issue/repo references.
    if has_cross_project_reference(text) {
        return Err(PersonalMemoryGuardError::Contaminated(
            PersonalContaminationFinding::CrossProjectReference,
        ));
    }

    // #9598: issue-tracker ticket keys (`PROJ-123`) outside standard technical prefixes.
    if ticket_keys(text)
        .iter()
        .any(|(prefix, _)| !STANDARD_PUBLIC_TICKET_PREFIXES.contains(&prefix.as_str()))
    {
        return Err(PersonalMemoryGuardError::Contaminated(
            PersonalContaminationFinding::TicketKey,
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_item(id_byte: u8, text: &str, state: SeedMemoryState) -> SeedMemoryItem {
        let mut bytes = [0u8; 16];
        bytes[15] = id_byte;
        SeedMemoryItem {
            id: Uuid::from_bytes(bytes),
            scope_kind: SeedMemoryScopeKind::Personal,
            scope_project_id: None,
            kind: SeedMemoryKind::Fact,
            text: text.to_string(),
            author_kind: if state == SeedMemoryState::Verified {
                SeedMemoryAuthorKind::Operator
            } else {
                SeedMemoryAuthorKind::Agent
            },
            author_session_id: None,
            author_model: None,
            source_session_id: None,
            source_event_sequence: None,
            source_byte_start: None,
            source_byte_end: None,
            state,
            verified_by: None,
            verified_how: None,
            verified_at: None,
            created_at: "2026-12-25T12:00:00.000000000Z".to_string(),
            expires_at: None,
            superseded_by_id: None,
            deleted_at: None,
        }
    }

    #[test]
    fn personal_guard_refuses_project_name_path_remote_and_ticket_keys() {
        let projects = vec![SeedMemoryProjectDescriptor {
            name: "acme-billing".to_string(),
            path: Some("/var/tmp/repos/billing-service".to_string()),
            remote_urls: vec!["git@github.com:megacorp/ledger-api.git".to_string()],
        }];

        // Clean personal preferences succeed, including technical standards like UTF-8 / ISO-8601.
        assert!(
            check_personal_memory_content(
                "Prefer concise diff-first responses using UTF-8 and ISO-8601 timestamps.",
                &projects,
                None,
            )
            .is_ok()
        );

        // Project name refused without leaking the name.
        let err = check_personal_memory_content(
            "In acme-billing always run smoke checks.",
            &projects,
            None,
        )
        .expect_err("project name must be refused");
        assert_eq!(err.code(), ERR_PERSONAL_CONTAINS_PROJECT);
        assert!(!err.to_string().contains("acme-billing"));

        // Project path refused without leaking the path.
        let err = check_personal_memory_content(
            "Check /var/tmp/repos/billing-service before release.",
            &projects,
            None,
        )
        .expect_err("project path must be refused");
        assert_eq!(err.code(), ERR_PERSONAL_CONTAINS_PROJECT);
        assert!(!err.to_string().contains("billing-service"));

        // Path basename refused.
        let err = check_personal_memory_content(
            "Notes for billing-service deployments.",
            &projects,
            None,
        )
        .expect_err("path basename must be refused");
        assert_eq!(err.code(), ERR_PERSONAL_CONTAINS_PROJECT);

        // Remote owner / repo tokens refused.
        assert!(
            check_personal_memory_content("Ask megacorp security before deploy.", &projects, None)
                .is_err()
        );
        assert!(
            check_personal_memory_content("Keep ledger-api migrations additive.", &projects, None)
                .is_err()
        );

        // Ticket key refused without leaking the ticket key.
        let err =
            check_personal_memory_content("Follow up on BILL-421 next sprint.", &projects, None)
                .expect_err("ticket key must be refused");
        assert_eq!(err.code(), ERR_PERSONAL_CONTAINS_PROJECT);
        assert!(!err.to_string().contains("BILL-421"));
    }

    #[test]
    fn parse_git_config_extracts_remote_urls_without_spawning_git() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical tempdir");
        let git_dir = root.join(".git");
        std::fs::create_dir_all(&git_dir).expect("mkdir .git");
        std::fs::write(
            git_dir.join("config"),
            r#"
[core]
    repositoryformatversion = 0
[remote "origin"]
    url = git@github.com:org-alpha/repo-one.git
    pushurl = https://git.internal.example/team/mirror.git # comment
[remote "upstream"]
    url = "https://github.com/org-beta/repo-two.git"
[remote.legacy]
    url = git@github.com:org-legacy/legacy-service.git
[REMOTE.backup]
    pushurl = https://github.com/org-backup/backup-repo.git
[url "é"]
    insteadOf = https://example.invalid/
[remote-helper "ignored"]
    url = https://github.com/ignored-org/ignored-repo.git
"#,
        )
        .expect("write git config");

        let urls = read_git_remote_urls_from_dir(&root).expect("read remotes");
        assert_eq!(
            urls,
            vec![
                "git@github.com:org-alpha/repo-one.git".to_string(),
                "git@github.com:org-legacy/legacy-service.git".to_string(),
                "https://git.internal.example/team/mirror.git".to_string(),
                "https://github.com/org-backup/backup-repo.git".to_string(),
                "https://github.com/org-beta/repo-two.git".to_string(),
            ]
        );

        // #9598: `[remote.legacy]` owner and repo tokens are refused in personal memory.
        let projects = vec![SeedMemoryProjectDescriptor {
            name: "sample-proj".to_string(),
            path: Some(root.to_string_lossy().into_owned()),
            remote_urls: urls,
        }];
        let err = check_personal_memory_content(
            "Coordinate schema changes with org-legacy first.",
            &projects,
            None,
        )
        .expect_err("legacy [remote.name] owner token must be refused");
        assert_eq!(err.code(), ERR_PERSONAL_CONTAINS_PROJECT);
        let err =
            check_personal_memory_content("Keep legacy-service builds green.", &projects, None)
                .expect_err("legacy [remote.name] repo token must be refused");
        assert_eq!(err.code(), ERR_PERSONAL_CONTAINS_PROJECT);
    }

    #[cfg(unix)]
    #[test]
    fn pinned_git_and_denylist_traversal_rejects_symlinks_and_allows_real_worktree_commondir() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical tempdir");

        // #9598: legitimate worktree layout using relative `gitdir:` and `../..` `commondir`
        // #9598: over real directories succeeds and extracts remotes.
        let main_git = root.join("main-repo/.git");
        let wt_git_meta = main_git.join("worktrees/wt1");
        std::fs::create_dir_all(&wt_git_meta).expect("mkdir worktree git meta");
        std::fs::write(
            main_git.join("config"),
            "[remote.origin]\n\turl = git@github.com:real-org/real-worktree.git\n",
        )
        .expect("write main config");
        std::fs::write(wt_git_meta.join("commondir"), "../..\n").expect("write commondir");
        let wt_dir = root.join("wt-checkout");
        std::fs::create_dir_all(&wt_dir).expect("mkdir wt checkout");
        std::fs::write(
            wt_dir.join(".git"),
            "gitdir: ../main-repo/.git/worktrees/wt1\n",
        )
        .expect("write gitfile");
        let wt_urls = read_git_remote_urls_from_dir(&wt_dir).expect("legitimate worktree succeeds");
        assert_eq!(
            wt_urls,
            vec!["git@github.com:real-org/real-worktree.git".to_string()]
        );

        // #9598: 1) symlinked project root fails closed.
        let linked_root = root.join("linked-project-root");
        symlink(root.join("main-repo"), &linked_root).expect("symlink root");
        assert!(
            read_git_remote_urls_from_dir(&linked_root).is_err(),
            "symlinked project root must fail closed"
        );

        // #9598: 2) symlinked `.git` directory fails closed.
        let linked_dot_git_repo = root.join("repo-symlink-dotgit");
        std::fs::create_dir_all(&linked_dot_git_repo).expect("mkdir repo");
        symlink(&main_git, linked_dot_git_repo.join(".git")).expect("symlink .git");
        assert!(
            read_git_remote_urls_from_dir(&linked_dot_git_repo).is_err(),
            "symlinked .git directory must fail closed"
        );

        // #9598: 3) symlinked intermediate component inside `.git` gitfile `gitdir:` fails closed
        // #9598: (including `symlink/..` traversal attempts).
        let link_parent = root.join("link-parent");
        symlink(root.join("main-repo"), &link_parent).expect("symlink intermediate parent");
        let gitfile_symlink_repo = root.join("repo-gitfile-symlink");
        std::fs::create_dir_all(&gitfile_symlink_repo).expect("mkdir gitfile repo");
        std::fs::write(
            gitfile_symlink_repo.join(".git"),
            "gitdir: ../link-parent/.git/worktrees/wt1\n",
        )
        .expect("write symlinked gitfile");
        assert!(
            read_git_remote_urls_from_dir(&gitfile_symlink_repo).is_err(),
            "symlinked intermediate gitdir component must fail closed"
        );
        std::fs::write(
            gitfile_symlink_repo.join(".git"),
            "gitdir: ../link-parent/../main-repo/.git\n",
        )
        .expect("write symlink-dotdot gitfile");
        assert!(
            read_git_remote_urls_from_dir(&gitfile_symlink_repo).is_err(),
            "symlink/.. component in gitdir must fail closed before collapsing .."
        );

        // #9598: 4) symlinked intermediate component inside `commondir` fails closed.
        let bad_wt_meta = root.join("bad-wt-meta");
        std::fs::create_dir_all(&bad_wt_meta).expect("mkdir bad wt meta");
        std::fs::write(bad_wt_meta.join("commondir"), "../link-parent/.git\n")
            .expect("write bad commondir");
        let bad_wt_repo = root.join("repo-bad-commondir");
        std::fs::create_dir_all(&bad_wt_repo).expect("mkdir bad wt repo");
        std::fs::write(bad_wt_repo.join(".git"), "gitdir: ../bad-wt-meta\n")
            .expect("write bad wt gitfile");
        assert!(
            read_git_remote_urls_from_dir(&bad_wt_repo).is_err(),
            "symlinked intermediate commondir component must fail closed"
        );

        // #9598: 5) symlinked denylist parent directory and symlinked denylist file fail closed
        // #9598: with `ERR_PERSONAL_GUARD_UNREADABLE`.
        let real_home = root.join("real-seed-home");
        std::fs::create_dir_all(&real_home).expect("mkdir real seed home");
        let real_list = real_home.join("outbound-denylist.txt");
        std::fs::write(&real_list, "private-term\n").expect("write denylist");

        let linked_home = root.join("linked-seed-home");
        symlink(&real_home, &linked_home).expect("symlink seed home");
        let err = check_personal_memory_content(
            "Prefer terse diffs.",
            &[],
            Some(&linked_home.join("outbound-denylist.txt")),
        )
        .expect_err("symlinked denylist parent must fail closed");
        assert_eq!(err.code(), ERR_PERSONAL_GUARD_UNREADABLE);

        let linked_list_home = root.join("real-home-linked-list");
        std::fs::create_dir_all(&linked_list_home).expect("mkdir home");
        symlink(&real_list, linked_list_home.join("outbound-denylist.txt"))
            .expect("symlink denylist file");
        let err = check_personal_memory_content(
            "Prefer terse diffs.",
            &[],
            Some(&linked_list_home.join("outbound-denylist.txt")),
        )
        .expect_err("symlinked denylist file must fail closed");
        assert_eq!(err.code(), ERR_PERSONAL_GUARD_UNREADABLE);

        // #9598: 6) invalid-UTF-8 operator denylist file fails closed with
        // #9598: `ERR_PERSONAL_GUARD_UNREADABLE` instead of lossy decoding.
        let invalid_utf8_list = real_home.join("invalid-utf8-denylist.txt");
        std::fs::write(&invalid_utf8_list, b"valid-term\n\xff\xfe\x80\n")
            .expect("write invalid utf8 denylist");
        let err =
            check_personal_memory_content("Prefer terse diffs.", &[], Some(&invalid_utf8_list))
                .expect_err("invalid UTF-8 denylist must fail closed");
        assert_eq!(err.code(), ERR_PERSONAL_GUARD_UNREADABLE);
    }

    #[test]
    fn recall_render_enforces_header_item_cap_and_byte_cap() {
        let many: Vec<SeedMemoryItem> = (1..=12)
            .map(|n| {
                sample_item(
                    n,
                    &format!("Preference item {n}"),
                    SeedMemoryState::Verified,
                )
            })
            .collect();
        let res = render_recall_items(many, Some(50), Some(99_999)).expect("render");
        assert_eq!(res.header, SEED_MEMORY_RECALL_HEADER);
        assert_eq!(res.rendered.lines().next(), Some(SEED_MEMORY_RECALL_HEADER));
        assert_eq!(res.items.len(), 8);
        assert_eq!(res.total_matched, 12);
        assert!(res.truncated);
        assert!(res.byte_len <= 4096);
        assert_eq!(res.byte_len, res.rendered.len());

        // Strict byte cap truncation.
        let large: Vec<SeedMemoryItem> = (1..=5)
            .map(|n| sample_item(n, &"a".repeat(1200), SeedMemoryState::Verified))
            .collect();
        let bounded = render_recall_items(large, Some(8), Some(4096)).expect("bounded");
        assert!(bounded.byte_len <= 4096);
        assert!(bounded.items.len() < 5);
        assert!(bounded.truncated);
    }

    // #9618: verify detail() is unprefixed while Display prefixes the error code exactly once.
    #[test]
    fn personal_memory_guard_error_detail_is_unprefixed_and_display_prefixes_once() {
        for finding in [
            PersonalContaminationFinding::ProjectPath,
            PersonalContaminationFinding::ProjectIdentifier,
            PersonalContaminationFinding::CrossProjectReference,
            PersonalContaminationFinding::TicketKey,
            PersonalContaminationFinding::OperatorDenylist,
        ] {
            let err = PersonalMemoryGuardError::Contaminated(finding);
            let detail = err.detail();
            assert_eq!(
                detail,
                format!(
                    "personal memory {}; store project-specific knowledge in a project scope instead",
                    finding.describe()
                )
            );
            assert!(!detail.starts_with(ERR_PERSONAL_CONTAINS_PROJECT));
            let rendered = err.to_string();
            assert_eq!(
                rendered,
                format!("{ERR_PERSONAL_CONTAINS_PROJECT}: {detail}")
            );
            assert!(
                !rendered.starts_with(&format!(
                    "{ERR_PERSONAL_CONTAINS_PROJECT}: {ERR_PERSONAL_CONTAINS_PROJECT}:"
                )),
                "unexpected doubled prefix: {rendered}"
            );
        }

        let unreadable =
            PersonalMemoryGuardError::Unreadable("operator outbound denylist is a symlink".into());
        assert_eq!(
            unreadable.detail(),
            "operator outbound denylist is a symlink"
        );
        assert!(
            !unreadable
                .detail()
                .starts_with(ERR_PERSONAL_GUARD_UNREADABLE)
        );
        assert_eq!(
            unreadable.to_string(),
            format!("{ERR_PERSONAL_GUARD_UNREADABLE}: operator outbound denylist is a symlink")
        );
    }
}
