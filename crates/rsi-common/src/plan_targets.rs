// #8493: the optional, versioned targets block a PLAN handoff publishes (#5902 slice 1).
use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::types::{Sha256Digest, domain_separated_sha256};

pub const PLAN_TARGETS_FENCE_INFO: &str = "rsi-plan-targets";
pub const PLAN_TARGETS_VERSION_V1: u32 = 1;
pub const PLAN_TARGETS_MAX_BYTES: usize = 16_384;
pub const PLAN_TARGETS_MAX_FILES: usize = 256;
pub const PLAN_TARGETS_MAX_SYMBOLS: usize = 256;
pub const PLAN_TARGETS_MAX_PATH_BYTES: usize = 512;
pub const PLAN_TARGETS_MAX_NAME_BYTES: usize = 256;
pub const PLAN_TARGETS_MAX_KIND_BYTES: usize = 32;
pub const ISSUE_CONTENT_DIGEST_DOMAIN_V1: &str = "rsi.plan_targets.issue_content.v1";
const PROBLEM_EXCERPT_BYTES: usize = 160;
const FENCE: &str = "```";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanTargetsV1 {
    pub version: u32,
    pub base: String,
    pub issue_digest: String,
    #[serde(default)]
    pub files: Vec<PlanTargetFileV1>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub symbols: Vec<PlanTargetSymbolV1>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanTargetFileV1 {
    pub path: String,
    pub intent: PlanFileIntentV1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanFileIntentV1 {
    Edit,
    Create,
    Delete,
    Reference,
}

impl PlanFileIntentV1 {
    #[must_use]
    pub const fn writes(self) -> bool {
        !matches!(self, Self::Reference)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanTargetSymbolV1 {
    pub name: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qualified: Option<String>,
    pub intent: PlanSymbolIntentV1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanSymbolIntentV1 {
    Edit,
    Reference,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PlanTargetsOutcomeV1 {
    Unknown,
    Valid { targets: PlanTargetsV1 },
    Invalid { problem: PlanTargetsProblemV1 },
}

impl PlanTargetsOutcomeV1 {
    #[must_use]
    pub const fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown)
    }

    #[must_use]
    pub const fn targets(&self) -> Option<&PlanTargetsV1> {
        match self {
            Self::Valid { targets } => Some(targets),
            Self::Unknown | Self::Invalid { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum PlanTargetsProblemV1 {
    #[error("more than one rsi-plan-targets block ({count})")]
    MultipleBlocks { count: usize },
    #[error("rsi-plan-targets block has no closing fence")]
    Unterminated,
    #[error("rsi-plan-targets block is {bytes} bytes; the limit is {max}")]
    Oversized { bytes: usize, max: usize },
    #[error("rsi-plan-targets block is not valid JSON for its version: {message}")]
    Malformed { message: String },
    #[error("rsi-plan-targets version {version} is not supported")]
    UnsupportedVersion { version: String },
    #[error("{field} has {count} entries; the limit is {max}")]
    TooManyEntries {
        field: String,
        count: usize,
        max: usize,
    },
    #[error("{field} `{value}` is invalid: {reason}")]
    InvalidField {
        field: String,
        value: String,
        reason: String,
    },
    #[error("path `{path}` is listed more than once in files")]
    DuplicatePath { path: String },
    #[error(
        "edit symbol `{name}` names `{path}`, which files does not declare as edit, create or delete"
    )]
    UndeclaredSymbolPath { name: String, path: String },
}

#[must_use]
pub fn scan_plan_targets(text: &str) -> PlanTargetsOutcomeV1 {
    let blocks = match fenced_blocks(text) {
        Ok(blocks) => blocks,
        Err(problem) => return PlanTargetsOutcomeV1::Invalid { problem },
    };
    match blocks.as_slice() {
        [] => PlanTargetsOutcomeV1::Unknown,
        [block] => match parse_plan_targets_json(block.trim()) {
            Ok(targets) => PlanTargetsOutcomeV1::Valid { targets },
            Err(problem) => PlanTargetsOutcomeV1::Invalid { problem },
        },
        _ => PlanTargetsOutcomeV1::Invalid {
            problem: PlanTargetsProblemV1::MultipleBlocks {
                count: blocks.len(),
            },
        },
    }
}

/// # Errors
/// Returns the first bound, schema or path rule the JSON breaks.
pub fn parse_plan_targets_json(json: &str) -> Result<PlanTargetsV1, PlanTargetsProblemV1> {
    if json.len() > PLAN_TARGETS_MAX_BYTES {
        return Err(PlanTargetsProblemV1::Oversized {
            bytes: json.len(),
            max: PLAN_TARGETS_MAX_BYTES,
        });
    }
    let value: serde_json::Value = serde_json::from_str(json).map_err(|error| malformed(&error))?;
    let version = value.get("version");
    if version.and_then(serde_json::Value::as_u64) != Some(u64::from(PLAN_TARGETS_VERSION_V1)) {
        return Err(PlanTargetsProblemV1::UnsupportedVersion {
            version: excerpt(&version.map_or_else(|| "missing".to_string(), ToString::to_string)),
        });
    }
    let targets: PlanTargetsV1 =
        serde_json::from_value(value).map_err(|error| malformed(&error))?;
    targets.validate()?;
    Ok(targets)
}

impl PlanTargetsV1 {
    /// # Errors
    /// Returns the first bound, identity or path rule the targets break.
    pub fn validate(&self) -> Result<(), PlanTargetsProblemV1> {
        if self.version != PLAN_TARGETS_VERSION_V1 {
            return Err(PlanTargetsProblemV1::UnsupportedVersion {
                version: self.version.to_string(),
            });
        }
        if !is_commit_id(&self.base) {
            return Err(invalid(
                "base",
                &self.base,
                "must be a full lowercase hex commit id",
            ));
        }
        if let Err(reason) = Sha256Digest::parse(self.issue_digest.clone()) {
            return Err(invalid("issue_digest", &self.issue_digest, &reason));
        }
        bound("files", self.files.len(), PLAN_TARGETS_MAX_FILES)?;
        bound("symbols", self.symbols.len(), PLAN_TARGETS_MAX_SYMBOLS)?;
        let mut seen = BTreeSet::new();
        for file in &self.files {
            check_path("files.path", &file.path)?;
            if !seen.insert(file.path.as_str()) {
                return Err(PlanTargetsProblemV1::DuplicatePath {
                    path: file.path.clone(),
                });
            }
        }
        let written: BTreeSet<&str> = self.written_paths().collect();
        for symbol in &self.symbols {
            check_text("symbols.name", &symbol.name, PLAN_TARGETS_MAX_NAME_BYTES)?;
            check_path("symbols.path", &symbol.path)?;
            if let Some(kind) = &symbol.kind {
                check_kind(kind)?;
            }
            if let Some(qualified) = &symbol.qualified {
                check_text("symbols.qualified", qualified, PLAN_TARGETS_MAX_PATH_BYTES)?;
            }
            if symbol.intent == PlanSymbolIntentV1::Edit && !written.contains(symbol.path.as_str())
            {
                return Err(PlanTargetsProblemV1::UndeclaredSymbolPath {
                    name: excerpt(&symbol.name),
                    path: excerpt(&symbol.path),
                });
            }
        }
        Ok(())
    }

    pub fn written_paths(&self) -> impl Iterator<Item = &str> {
        self.files
            .iter()
            .filter(|file| file.intent.writes())
            .map(|file| file.path.as_str())
    }

    #[must_use]
    pub fn edit_path_set(&self) -> BTreeSet<String> {
        self.written_paths().map(str::to_string).collect()
    }

    #[must_use]
    pub fn shared_edit_paths(&self, other: &Self) -> Vec<String> {
        self.edit_path_set()
            .intersection(&other.edit_path_set())
            .cloned()
            .collect()
    }

    /// # Errors
    /// Returns the rule the targets break; a block is rendered only when valid.
    pub fn render_block(&self) -> Result<String, PlanTargetsProblemV1> {
        self.validate()?;
        let json = serde_json::to_string(self).map_err(|error| malformed(&error))?;
        if json.len() > PLAN_TARGETS_MAX_BYTES {
            return Err(PlanTargetsProblemV1::Oversized {
                bytes: json.len(),
                max: PLAN_TARGETS_MAX_BYTES,
            });
        }
        Ok(format!("{FENCE}rsi-plan-targets\n{json}\n{FENCE}\n"))
    }
}

#[must_use]
pub fn issue_content_digest_v1(title: &str, body: &str) -> String {
    let canonical = serde_json::json!([title.trim(), canonical_issue_body(body)]);
    domain_separated_sha256(
        ISSUE_CONTENT_DIGEST_DOMAIN_V1,
        canonical.to_string().as_bytes(),
    )
}

fn canonical_issue_body(body: &str) -> String {
    let normalized = body.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.lines().map(str::trim_end).collect();
    let mut kept: Vec<&str> = Vec::with_capacity(lines.len());
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        if is_fence_open(line) {
            let close = lines[index + 1..]
                .iter()
                .position(|candidate| candidate.trim() == FENCE);
            if let Some(offset) = close {
                index += offset + 2;
                continue;
            }
        }
        if line == "---"
            && lines
                .get(index + 1)
                .is_some_and(|next| is_launch_note(next))
        {
            index += 2;
            continue;
        }
        if is_launch_note(line) {
            index += 1;
            continue;
        }
        kept.push(line);
        index += 1;
    }
    let mut collapsed = Vec::with_capacity(kept.len());
    for line in kept {
        if line.is_empty() && collapsed.last().is_some_and(|last: &&str| last.is_empty()) {
            continue;
        }
        collapsed.push(line);
    }
    collapsed.join("\n").trim().to_string()
}

fn is_launch_note(line: &str) -> bool {
    line.starts_with("Worker ")
        && (line.contains(" launched by manager ")
            || line.contains(" relaunched by the daemon for manager "))
        && line.contains("(action ")
}

fn is_fence_open(line: &str) -> bool {
    line.trim()
        .strip_prefix(FENCE)
        .is_some_and(|info| info.trim() == PLAN_TARGETS_FENCE_INFO)
}

fn fenced_blocks(text: &str) -> Result<Vec<String>, PlanTargetsProblemV1> {
    let mut blocks = Vec::new();
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        if !is_fence_open(line) {
            continue;
        }
        let mut body = String::new();
        let mut closed = false;
        for inner in lines.by_ref() {
            if inner.trim() == FENCE {
                closed = true;
                break;
            }
            body.push_str(inner);
            body.push('\n');
        }
        if !closed {
            return Err(PlanTargetsProblemV1::Unterminated);
        }
        blocks.push(body);
    }
    Ok(blocks)
}

fn is_commit_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn check_path(field: &str, path: &str) -> Result<(), PlanTargetsProblemV1> {
    let reason = if path.is_empty() {
        Some("is empty")
    } else if path.len() > PLAN_TARGETS_MAX_PATH_BYTES {
        Some("is longer than the path limit")
    } else if path.starts_with('/') || path.contains('\\') || has_drive_prefix(path) {
        Some("must be repository-relative with forward slashes")
    } else if path
        .chars()
        .any(|c| c.is_control() || matches!(c, '*' | '?' | '[' | ']' | '{' | '}'))
    {
        Some("must be a literal path without globs or control characters")
    } else if path != path.trim() {
        Some("has surrounding whitespace")
    } else if path
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        Some("has an empty, `.` or `..` component")
    } else {
        None
    };
    reason.map_or(Ok(()), |reason| Err(invalid(field, path, reason)))
}

fn has_drive_prefix(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn check_text(field: &str, value: &str, max: usize) -> Result<(), PlanTargetsProblemV1> {
    if value.trim().is_empty() || value != value.trim() {
        return Err(invalid(
            field,
            value,
            "must be nonempty without surrounding whitespace",
        ));
    }
    if value.len() > max || value.chars().any(char::is_control) {
        return Err(invalid(
            field,
            value,
            "is too long or has control characters",
        ));
    }
    Ok(())
}

fn check_kind(kind: &str) -> Result<(), PlanTargetsProblemV1> {
    let valid = !kind.is_empty()
        && kind.len() <= PLAN_TARGETS_MAX_KIND_BYTES
        && kind
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_');
    if valid {
        Ok(())
    } else {
        Err(invalid(
            "symbols.kind",
            kind,
            "must be a short lowercase token",
        ))
    }
}

fn bound(field: &str, count: usize, max: usize) -> Result<(), PlanTargetsProblemV1> {
    if count > max {
        return Err(PlanTargetsProblemV1::TooManyEntries {
            field: field.to_string(),
            count,
            max,
        });
    }
    Ok(())
}

fn invalid(field: &str, value: &str, reason: &str) -> PlanTargetsProblemV1 {
    PlanTargetsProblemV1::InvalidField {
        field: field.to_string(),
        value: excerpt(value),
        reason: reason.to_string(),
    }
}

fn malformed(error: &serde_json::Error) -> PlanTargetsProblemV1 {
    PlanTargetsProblemV1::Malformed {
        message: excerpt(&error.to_string()),
    }
}

fn excerpt(value: &str) -> String {
    if value.len() <= PROBLEM_EXCERPT_BYTES {
        return value.to_string();
    }
    let mut end = PROBLEM_EXCERPT_BYTES;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &value[..end])
}

#[cfg(test)]
mod tests;
