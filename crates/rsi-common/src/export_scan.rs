//! #6186: the public export refuses files that carry this install's work
//! identifiers.
//!
//! `scripts/export-rsi-cli.sh` copies a tree to the public repository. #6168
//! showed what a registered project's name or a ticket key in public text
//! costs, so [`scan_tree`] checks every exported file (and every path) for
//! the identifier classes `rsi report-issue` redacts ([`crate::external_report`]):
//! a registered project's name, path basename, git remote parts and cloud
//! profile names, and ticket keys (`PROJ-1234`).
//!
//! Two properties are the point:
//!
//! - It fails closed. A tree or file that cannot be read is an error, never a
//!   pass; the caller refuses when the registered names cannot be read.
//! - A [`Finding`] names the path and the [`Kind`] only. The matched value is
//!   never printed, and a path that itself carries a match is shown redacted.
//!
//! Ticket keys have a public look-alike class (`UTF-8`, `SHA-256`), so the
//! [`Allow`] list names what is public. A whole prefix is allowed only for a
//! standard or clearly non-tracker token (`UTF`, `SHA`, licence ids): a
//! company-style prefix (`ENG`, `OPS`) would let a real key through, so those
//! are allowed one exact key at a time (`ticket-key: ENG-1234`).

use std::collections::BTreeSet;
use std::path::Path;

use crate::external_report::{Redactions, contains_identifier, ticket_keys};

const REDACTED_COMPONENT: &str = "[REDACTED-NAME]";

/// What a finding matched. Never the matched text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// A registered project name, path basename, git remote part or cloud
    /// profile name.
    ProjectName,
    /// A ticket key (`PROJ-1234`) whose prefix is not on the public list.
    TicketKey,
    // #9592: standalone hygiene classes checked even when no project registry exists.
    /// A PEM private key block or provider/cloud credential token.
    SecretToken,
    /// A hardcoded personal home directory path (`/home/<user>` or `/Users/<user>`).
    PersonalPath,
    /// A forbidden non-Seed directory, agent policy doc, or local state/key file path.
    ForbiddenPath,
    /// A local state or harness directory reference in exported content.
    OldHarnessLeak,
    /// A symbolic link inside an exported tree.
    Symlink,
}

impl Kind {
    /// The words the refusal uses.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ProjectName => "project name",
            Self::TicketKey => "ticket key",
            Self::SecretToken => "secret or private key",
            Self::PersonalPath => "personal path",
            Self::ForbiddenPath => "forbidden path",
            Self::OldHarnessLeak => "local state or harness reference",
            Self::Symlink => "symlink",
        }
    }
}

/// One refused file: its path (redacted when the path itself matches) and what
/// kind of identifier it carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub path: String,
    pub kind: Kind,
}

impl Finding {
    /// `path: kind` and no matched value.
    #[must_use]
    pub fn line(&self) -> String {
        format!("{}: {}", self.path, self.kind.label())
    }
}

/// Public look-alikes that may stay in the export: ticket-key prefixes of
/// standards (`UTF` of `UTF-8`), exact ticket keys (a synthetic example in a
/// doc) and identifiers (a project named after a public word).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Allow {
    ticket_prefixes: BTreeSet<String>,
    ticket_keys: BTreeSet<String>,
    identifiers: BTreeSet<String>,
}

impl Allow {
    /// The prefixes allowed whole (`ticket-prefix:` lines).
    pub fn ticket_prefixes(&self) -> impl Iterator<Item = &str> {
        self.ticket_prefixes.iter().map(String::as_str)
    }

    /// Parse the allow-list file: one `ticket-prefix: PREFIX`, `ticket-key: KEY`
    /// (one exact key such as `ABC-123`) or `identifier: NAME` per line; `#` starts a comment. An unknown line is an
    /// error, so a typo cannot silently widen or narrow the list.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut allow = Self::default();
        for (index, raw) in text.lines().enumerate() {
            let line = raw.split('#').next().unwrap_or_default().trim();
            if line.is_empty() {
                continue;
            }
            let (kind, value) = line
                .split_once(':')
                .map(|(kind, value)| (kind.trim(), value.trim()))
                .filter(|(_, value)| !value.is_empty())
                .ok_or_else(|| format!("allow list line {}: expected `kind: value`", index + 1))?;
            match kind {
                "ticket-prefix" => {
                    allow.ticket_prefixes.insert(value.to_string());
                }
                "ticket-key" => {
                    // One exact key: a bare prefix or a wildcard would let a
                    // whole class through, which is what this kind exists to stop.
                    if ticket_keys(value) != [(key_prefix(value), value.to_string())]
                        || value.contains(char::is_whitespace)
                    {
                        return Err(format!(
                            "allow list line {}: `ticket-key:` takes one exact key such as ABC-123",
                            index + 1
                        ));
                    }
                    allow.ticket_keys.insert(value.to_string());
                }
                "identifier" => {
                    allow.identifiers.insert(value.to_ascii_lowercase());
                }
                _ => {
                    return Err(format!(
                        "allow list line {}: unknown kind (use ticket-prefix, ticket-key or identifier)",
                        index + 1
                    ));
                }
            }
        }
        Ok(allow)
    }
}

/// The prefix of an exact key (the text before its last `-`), for validating a
/// `ticket-key:` line.
fn key_prefix(key: &str) -> String {
    key.rsplit_once('-')
        .map(|(prefix, _)| prefix.to_string())
        .unwrap_or_default()
}

/// The identifier classes `text` carries, each once. A ticket key is public
/// only when its standards prefix or its exact key is on the allow list: an
/// unlisted number of a listed key's prefix still refuses.
#[must_use]
pub fn scan_text(text: &str, redactions: &Redactions, allow: &Allow) -> Vec<Kind> {
    scan_text_with(text, redactions, allow, true)
}

/// [`scan_text`], with ticket keys judged only when `keys` is set. Compressed
/// binary content (an image, by magic number or NUL density; see
/// [`Content::classify`]) is all noise for a `[A-Z][A-Z0-9]+-[0-9]+` match, so
/// [`scan_tree`] checks it for registered names only.
fn scan_text_with(text: &str, redactions: &Redactions, allow: &Allow, keys: bool) -> Vec<Kind> {
    let mut kinds = BTreeSet::new();
    if keys
        && ticket_keys(text).iter().any(|(prefix, key)| {
            !allow.ticket_prefixes.contains(prefix) && !allow.ticket_keys.contains(key)
        })
    {
        kinds.insert(Kind::TicketKey);
    }
    // `_` joins words for `scrub_identifiers`, but `zephyr_notes.md` still names
    // `zephyr`: the export treats it as a separator.
    let identifiers: Vec<String> = redactions
        .identifiers
        .iter()
        .filter(|identifier| {
            !allow
                .identifiers
                .contains(&identifier.trim().to_ascii_lowercase())
        })
        .map(|identifier| identifier.replace('_', " "))
        .collect();
    if contains_identifier(&text.replace('_', " "), &identifiers) {
        kinds.insert(Kind::ProjectName);
    }
    kinds.into_iter().collect()
}

/// Scan every file and path under `root` (a `.git` directory at the top is
/// skipped; symlinks are not followed, their target text is scanned). Any I/O
/// failure is an error: an unreadable file is never treated as clean.
pub fn scan_tree(
    root: &Path,
    redactions: &Redactions,
    allow: &Allow,
) -> Result<Vec<Finding>, String> {
    let mut findings = Vec::new();
    walk(root, root, redactions, allow, &mut findings)?;
    findings.sort_by(|a, b| (&a.path, a.kind).cmp(&(&b.path, b.kind)));
    Ok(findings)
}

fn walk(
    root: &Path,
    dir: &Path,
    redactions: &Redactions,
    allow: &Allow,
    findings: &mut Vec<Finding>,
) -> Result<(), String> {
    let unreadable = |what: &str, path: &Path, error: std::io::Error| {
        format!(
            "cannot {what} {} ({error}); the export is refused, an unscanned file is never a pass",
            display_path(root, path, redactions, allow)
        )
    };
    let entries = std::fs::read_dir(dir).map_err(|error| unreadable("list", dir, error))?;
    for entry in entries {
        let entry = entry.map_err(|error| unreadable("list", dir, error))?;
        let path = entry.path();
        let relative = path.strip_prefix(root).unwrap_or(&path);
        if dir == root && relative == Path::new(".git") {
            continue;
        }
        let file_type = entry
            .file_type()
            .map_err(|error| unreadable("stat", &path, error))?;
        let mut kinds: BTreeSet<Kind> = BTreeSet::new();
        // The path is public text too.
        kinds.extend(scan_text(&relative.to_string_lossy(), redactions, allow));
        if file_type.is_dir() {
            record(root, &path, kinds, redactions, allow, findings);
            walk(root, &path, redactions, allow, findings)?;
            continue;
        }
        let content = if file_type.is_symlink() {
            Content::text(
                std::fs::read_link(&path)
                    .map_err(|error| unreadable("read the link", &path, error))?
                    .to_string_lossy()
                    .into_owned(),
            )
        } else {
            let bytes = std::fs::read(&path).map_err(|error| unreadable("read", &path, error))?;
            Content::classify(&bytes).map_err(|reason| {
                format!(
                    "cannot judge {} ({reason}); the export is refused, an unjudged file is never a pass",
                    display_path(root, &path, redactions, allow)
                )
            })?
        };
        for text in &content.texts {
            kinds.extend(scan_text_with(text, redactions, allow, content.judge_keys));
        }
        record(root, &path, kinds, redactions, allow, findings);
    }
    Ok(())
}

/// Leading bytes of formats whose content is compressed or structured binary:
/// their bytes are noise for the ticket-key shape, so only names are checked.
/// Applies only to content that contains a NUL (see `classify`).
const BINARY_MAGIC: &[&[u8]] = &[
    b"\x89PNG\r\n\x1a\n",
    b"\xff\xd8\xff",
    b"GIF87a",
    b"GIF89a",
    b"\x1f\x8b",
    b"PK\x03\x04",
    b"BZh",
    b"\xfd7zXZ\x00",
    b"\x28\xb5\x2f\xfd",
    b"7z\xbc\xaf\x27\x1c",
    b"%PDF-",
    b"wOFF",
    b"wOF2",
    b"\x7fELF",
    b"\xcf\xfa\xed\xfe",
    b"\xfe\xed\xfa\xcf",
];

/// A file with more than one NUL in this many bytes is binary (a text file with
/// one stray NUL is not, however short).
const BINARY_NUL_DENSITY: usize = 20;

/// What to scan in one file's bytes.
struct Content {
    /// Every reading of the bytes to check for names (and keys when
    /// `judge_keys`): the lossy UTF-8 text and, for UTF-16, the decoded text.
    texts: Vec<String>,
    /// Ticket keys are judged. Off only for content classified as binary.
    judge_keys: bool,
}

impl Content {
    fn text(text: String) -> Self {
        Self {
            texts: vec![text],
            judge_keys: true,
        }
    }

    /// Classify `bytes` by magic number or NUL density, never by "any NUL":
    /// one stray NUL in a text file must not skip the key check (#6200). UTF-16
    /// text (a BOM, or NUL in every other byte) is decoded and judged; UTF-32
    /// cannot be judged, which refuses.
    fn classify(bytes: &[u8]) -> Result<Self, String> {
        let raw = String::from_utf8_lossy(bytes).into_owned();
        if bytes.starts_with(&[0xff, 0xfe, 0, 0]) || bytes.starts_with(&[0, 0, 0xfe, 0xff]) {
            return Err("UTF-32 text".into());
        }
        if bytes.starts_with(&[0xff, 0xfe]) {
            return Ok(Self::utf16(raw, &bytes[2..], true));
        }
        if bytes.starts_with(&[0xfe, 0xff]) {
            return Ok(Self::utf16(raw, &bytes[2..], false));
        }
        let nuls = bytes.iter().filter(|byte| **byte == 0).count();
        // NUL-free content is text, judged lossily whether or not it is valid
        // UTF-8, whatever its first bytes say: several magics are ASCII
        // (`%PDF-`, `BZh`, `GIF8`, `wOFF`), and an uncompressed PDF carries a
        // binary comment line (invalid UTF-8, no NUL) after its header. Only
        // content with a NUL takes the magic shortcut (#6200).
        if nuls == 0 {
            return Ok(Self::text(raw));
        }
        if BINARY_MAGIC.iter().any(|magic| bytes.starts_with(magic))
            || (bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP")
        {
            return Ok(Self {
                texts: vec![raw],
                judge_keys: false,
            });
        }
        // UTF-16 without a BOM: about half the bytes are NUL, nearly all of them
        // at the same parity.
        let odd = bytes.iter().skip(1).step_by(2).filter(|b| **b == 0).count();
        let even = nuls - odd;
        if nuls * 4 >= bytes.len() && (odd * 10 >= nuls * 9 || even * 10 >= nuls * 9) {
            return Ok(Self::utf16(raw, bytes, odd >= even));
        }
        // "More than one NUL in BINARY_NUL_DENSITY bytes": a lone NUL is never
        // binary, even in a very short file.
        if nuls > 1 && nuls * BINARY_NUL_DENSITY > bytes.len() {
            return Ok(Self {
                texts: vec![raw],
                judge_keys: false,
            });
        }
        Ok(Self::text(raw))
    }

    fn utf16(raw: String, bytes: &[u8], little_endian: bool) -> Self {
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|pair| {
                if little_endian {
                    u16::from_le_bytes([pair[0], pair[1]])
                } else {
                    u16::from_be_bytes([pair[0], pair[1]])
                }
            })
            .collect();
        Self {
            texts: vec![raw, String::from_utf16_lossy(&units)],
            judge_keys: true,
        }
    }
}

fn record(
    root: &Path,
    path: &Path,
    kinds: BTreeSet<Kind>,
    redactions: &Redactions,
    allow: &Allow,
    findings: &mut Vec<Finding>,
) {
    for kind in kinds {
        findings.push(Finding {
            path: display_path(root, path, redactions, allow),
            kind,
        });
    }
}

/// `path` relative to `root` for the refusal text. A component that itself
/// matches (a file named after a project) is replaced whole, so the output
/// never carries a matched value.
fn display_path(root: &Path, path: &Path, redactions: &Redactions, allow: &Allow) -> String {
    redacted_path(path.strip_prefix(root).unwrap_or(path), redactions, allow)
}

/// `path` for any message the scan prints: every component that itself matches
/// (a checkout directory named after a project, a forbidden literal, or a
/// credential token) is replaced whole. The success line's directory goes
/// through it too (#6200, #9592).
#[must_use]
pub fn redacted_path(path: &Path, redactions: &Redactions, allow: &Allow) -> String {
    let mut out = String::new();
    for component in path.components() {
        let part = component.as_os_str().to_string_lossy();
        // #9592: also redact forbidden literals and credential tokens in path components.
        let shown = if scan_text(&part, redactions, allow).is_empty()
            && !contains_redaction_literal(&part, redactions)
            && !contains_secret_token(&part)
        {
            part.into_owned()
        } else {
            REDACTED_COMPONENT.to_string()
        };
        match component {
            std::path::Component::RootDir => out.push('/'),
            _ => {
                if !out.is_empty() && !out.ends_with('/') {
                    out.push('/');
                }
                out.push_str(&shown);
            }
        }
    }
    out
}

/// #9592: redact identifiers, exact `redactions.literals` (single- or multi-component),
/// credential tokens, and personal home usernames from any path printed in standalone diagnostics.
#[must_use]
pub fn redacted_standalone_path(path: &Path, options: &StandaloneOptions) -> String {
    let mut out = String::new();
    for component in path.components() {
        let part = component.as_os_str().to_string_lossy();
        let shown = if scan_text_with(
            &part,
            &options.redactions,
            &options.allow,
            options.check_ticket_keys,
        )
        .is_empty()
            && !contains_redaction_literal(&part, &options.redactions)
            && !contains_secret_token(&part)
        {
            part.into_owned()
        } else {
            REDACTED_COMPONENT.to_string()
        };
        match component {
            std::path::Component::RootDir => out.push('/'),
            _ => {
                if !out.is_empty() && !out.ends_with('/') {
                    out.push('/');
                }
                out.push_str(&shown);
            }
        }
    }
    // #9592: scrub multi-segment literals that span path separators as well.
    let mut literals: Vec<&str> = options
        .redactions
        .literals
        .iter()
        .map(String::as_str)
        .filter(|literal| literal.len() >= 3)
        .collect();
    literals.sort_by_key(|literal| std::cmp::Reverse(literal.len()));
    for literal in literals {
        if out.contains(literal) {
            out = out.replace(literal, REDACTED_COMPONENT);
        }
    }
    // #9592: scrub non-placeholder `/home/<user>` or `/Users/<user>` segments in diagnostic paths.
    redact_personal_home_segments(&out, options.allow_placeholder_home_users)
}

fn redact_personal_home_segments(path: &str, allow_placeholders: bool) -> String {
    let mut current = path.to_string();
    // #9592: mask leading relative `home/<user>` and `Users/<user>` prefixes in addition to `/home/<user>` and `/Users/<user>`.
    for rel_prefix in ["home/", "Users/"] {
        if let Some(after) = current.strip_prefix(rel_prefix) {
            let user_len = after
                .as_bytes()
                .iter()
                .take_while(|byte| is_home_user_byte(**byte))
                .count();
            if user_len > 0 {
                let user = &after[..user_len];
                if !allow_placeholders || !PLACEHOLDER_HOME_USERS.contains(&user) {
                    current = format!("{rel_prefix}{REDACTED_COMPONENT}{}", &after[user_len..]);
                }
            }
        }
    }
    for root_prefix in ["/home/", "/Users/"] {
        let mut rebuilt = String::with_capacity(current.len());
        let bytes = current.as_bytes();
        let mut copied = 0;
        let mut from = 0;
        while let Some(rel) = current[from..].find(root_prefix) {
            let start = from + rel;
            let left_ok = start == 0 || !is_path_left_byte(bytes[start - 1]);
            let user_start = start + root_prefix.len();
            let user_len = bytes[user_start..]
                .iter()
                .take_while(|byte| is_home_user_byte(**byte))
                .count();
            if left_ok && user_len > 0 {
                let user = &current[user_start..user_start + user_len];
                if !allow_placeholders || !PLACEHOLDER_HOME_USERS.contains(&user) {
                    rebuilt.push_str(&current[copied..user_start]);
                    rebuilt.push_str(REDACTED_COMPONENT);
                    copied = user_start + user_len;
                    from = copied;
                    continue;
                }
            }
            from = start + 1;
        }
        rebuilt.push_str(&current[copied..]);
        current = rebuilt;
    }
    current
}

fn standalone_display_path(root: &Path, path: &Path, options: &StandaloneOptions) -> String {
    redacted_standalone_path(path.strip_prefix(root).unwrap_or(path), options)
}

fn record_standalone(
    root: &Path,
    path: &Path,
    kinds: BTreeSet<Kind>,
    options: &StandaloneOptions,
    findings: &mut Vec<Finding>,
) {
    for kind in kinds {
        findings.push(Finding {
            path: standalone_display_path(root, path, options),
            kind,
        });
    }
}

// #9592: registry-independent standalone export hygiene scanner.
// #9592: usable in automated tests and export rehearsals when zero project registry exists.

/// Configuration for registry-independent export hygiene scanning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandaloneOptions {
    /// Optional identifier and literal redactions; empty when no project registry exists.
    pub redactions: Redactions,
    /// Optional public look-alike allowlist for identifiers and ticket keys.
    pub allow: Allow,
    /// Check ticket keys (`PROJ-1234`) against `allow`.
    pub check_ticket_keys: bool,
    /// Check file contents for local harness/state directory references in addition to path checks.
    pub check_harness_state_refs_in_content: bool,
    /// Skip Rust test-only source blocks/files for synthetic secret/personal-path test fixtures
    /// while still enforcing path, symlink, and redaction checks everywhere.
    pub skip_rust_test_fixtures: bool,
    /// Allow generic documentation placeholder usernames (`user`, `user2`, `you`, `operator`, `op`)
    /// after `/home/` or `/Users/`.
    pub allow_placeholder_home_users: bool,
}

impl Default for StandaloneOptions {
    fn default() -> Self {
        Self::strict()
    }
}

impl StandaloneOptions {
    /// Strict registry-independent profile with zero exemptions: flags every secret token,
    /// personal home path, forbidden path, symlink, and local state reference across all files.
    #[must_use]
    pub fn strict() -> Self {
        Self {
            redactions: Redactions::default(),
            allow: Allow::default(),
            check_ticket_keys: false,
            check_harness_state_refs_in_content: true,
            skip_rust_test_fixtures: false,
            allow_placeholder_home_users: false,
        }
    }

    /// Registry-independent profile calibrated for the exported Seed source tree: enforces
    /// forbidden-path, symlink, and redaction checks on every file, and enforces secret/token
    /// and non-placeholder personal-path checks on all non-Rust files and all Rust production code.
    #[must_use]
    pub fn for_seed_source_tree() -> Self {
        Self {
            redactions: Redactions::default(),
            allow: Allow::default(),
            check_ticket_keys: false,
            check_harness_state_refs_in_content: false,
            skip_rust_test_fixtures: true,
            allow_placeholder_home_users: true,
        }
    }

    /// Attach optional redactions (project identifiers and exact literals).
    #[must_use]
    pub fn with_redactions(mut self, redactions: Redactions) -> Self {
        self.redactions = redactions;
        self
    }

    /// Attach an explicit public look-alike allowlist.
    #[must_use]
    pub fn with_allow(mut self, allow: Allow) -> Self {
        self.allow = allow;
        self
    }

    /// Enable or disable ticket-key scanning against `allow`.
    #[must_use]
    pub const fn with_ticket_keys(mut self, check: bool) -> Self {
        self.check_ticket_keys = check;
        self
    }
}

// #9592: forbidden top-level directories excluded from the public Seed export.
const FORBIDDEN_TOP_LEVEL_DIRS: &[&str] = &["docs", "infra", "desktop", "remote"];

// #9592: forbidden path components anywhere in an exported tree.
const FORBIDDEN_COMPONENTS: &[&str] = &[
    ".claude",
    ".agents",
    ".github",
    ".git",
    "CLAUDE.md",
    "GEMINI.md",
    "AGENTS.md",
    "TERMINAL-LANE.md",
    "SEED_STATE_INVENTORY.md",
];

// #9592: forbidden local state, database, log, and private-key file extensions.
const FORBIDDEN_EXTENSIONS: &[&str] = &[
    ".db", ".sqlite", ".sqlite3", ".db-wal", ".db-shm", ".log", ".key", ".pem",
];

// #9592: generic placeholder usernames used in Seed documentation examples and env-scrub test fixtures.
const PLACEHOLDER_HOME_USERS: &[&str] = &["user", "user2", "you", "operator", "op", "rsi-test"];

// #9592: files that legitimately carry sanitized old-harness home/sandbox paths in the Seed source tree
// #9592: (identity definitions per seed_names.rs, plus the sanitized golden receipt corpus include_str!'d by rsi-scoped-receipt).
const IDENTITY_DEFINITION_FILES: &[&str] = &[
    "crates/rsi-common/src/identity.rs",
    "crates/rsi-common/src/identity/old_harness.rs",
    "crates/rsi-scoped-receipt/tests/golden/receipts.jsonl",
];

// #9592: PEM boundary markers kept split so this source file carries no full PEM header.
const PEM_BEGIN_PREFIX: &str = "-----BEGIN ";
const PEM_PRIVATE_SUFFIX: &str = "PRIVATE KEY-----";

const fn is_ascii_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

const fn is_token_body_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

const fn is_path_left_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'/' | b'\\')
}

const fn is_home_user_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')
}

/// #9592: detect PEM private key blocks and provider/cloud credential tokens without regex panics.
fn contains_secret_token(text: &str) -> bool {
    contains_pem_private_key(text)
        || contains_prefixed_token(text, "sk-ant-", 10, false, is_token_body_byte)
        || contains_prefixed_token(text, "sk-proj-", 8, false, is_token_body_byte)
        || contains_prefixed_token(text, "ghp_", 12, false, is_ascii_word_byte)
        || contains_prefixed_token(text, "github_pat_", 16, false, is_ascii_word_byte)
        || contains_prefixed_token(text, "AKIA", 16, true, |byte| {
            byte.is_ascii_uppercase() || byte.is_ascii_digit()
        })
}

fn contains_pem_private_key(text: &str) -> bool {
    let mut from = 0;
    while let Some(rel) = text[from..].find(PEM_BEGIN_PREFIX) {
        let label_start = from + rel + PEM_BEGIN_PREFIX.len();
        let rest = &text[label_start..];
        if let Some(end_rel) = rest.find(PEM_PRIVATE_SUFFIX) {
            let middle = &rest[..end_rel];
            // #9592: real PEM headers allow only uppercase ASCII words and spaces before PRIVATE KEY
            // #9592: (avoids false positives on regex definitions like `[A-Z ]*`).
            let valid_middle = middle.is_empty()
                || (middle.ends_with(' ')
                    && middle
                        .bytes()
                        .all(|byte| byte.is_ascii_uppercase() || byte == b' '));
            if valid_middle {
                return true;
            }
        }
        from = label_start;
    }
    false
}

fn contains_prefixed_token(
    text: &str,
    prefix: &str,
    min_body_len: usize,
    exact_body_len: bool,
    is_body: fn(u8) -> bool,
) -> bool {
    let bytes = text.as_bytes();
    let mut from = 0;
    while let Some(rel) = text[from..].find(prefix) {
        let start = from + rel;
        let left_ok = start == 0 || !is_ascii_word_byte(bytes[start - 1]);
        if left_ok {
            let body_start = start + prefix.len();
            let body_len = bytes[body_start..]
                .iter()
                .take_while(|byte| is_body(**byte))
                .count();
            let after_idx = body_start + body_len;
            let right_ok = after_idx == bytes.len() || !is_ascii_word_byte(bytes[after_idx]);
            if exact_body_len {
                if body_len == min_body_len && right_ok {
                    return true;
                }
            } else if body_len >= min_body_len {
                return true;
            }
        }
        from = start + 1;
    }
    false
}

/// #9592: detect hardcoded `/home/<user>` and `/Users/<user>` personal filesystem paths.
fn contains_personal_path(text: &str, allow_placeholders: bool) -> bool {
    for root_prefix in ["/home/", "/Users/"] {
        let bytes = text.as_bytes();
        let mut from = 0;
        while let Some(rel) = text[from..].find(root_prefix) {
            let start = from + rel;
            let left_ok = start == 0 || !is_path_left_byte(bytes[start - 1]);
            let user_start = start + root_prefix.len();
            let user_len = bytes[user_start..]
                .iter()
                .take_while(|byte| is_home_user_byte(**byte))
                .count();
            if left_ok && user_len > 0 {
                let user = &text[user_start..user_start + user_len];
                if !allow_placeholders || !PLACEHOLDER_HOME_USERS.contains(&user) {
                    return true;
                }
            }
            from = start + 1;
        }
    }
    false
}

/// #9592: detect prohibited old-harness local-state path leaks consistently across standalone
/// Rust scans and `scripts/seed/rehearse-export.sh` (without false-matching project config files
/// or Seed's own runtime home prose).
fn contains_old_harness_state_path(text: &str, allow_placeholders: bool) -> bool {
    let old_home = crate::identity::old_harness::HOME_DIR_NAME;
    let seed_home = crate::identity::HOME_DIR_NAME;
    let sandboxes_dir = crate::identity::old_harness::SANDBOXES_DIR_NAME;
    let socket_name = crate::identity::SOCKET_FILENAME;

    // #9592: runtime state markers under the old harness home directory.
    let mut state_suffixes: Vec<String> = crate::identity::old_harness::HOME_MARKERS
        .iter()
        .map(|marker| format!("{old_home}/{marker}"))
        .collect();
    state_suffixes.push(format!("{old_home}/{socket_name}"));
    for subdir in ["vault", "backups", "turns"] {
        state_suffixes.push(format!("{old_home}/{subdir}"));
    }
    let tilde_sandboxes = format!("~/{old_home}/{sandboxes_dir}");
    if text.contains(&tilde_sandboxes) {
        return true;
    }
    for pattern in &state_suffixes {
        let bytes = text.as_bytes();
        let mut from = 0;
        while let Some(rel) = text[from..].find(pattern.as_str()) {
            let start = from + rel;
            let end = start + pattern.len();
            let left_ok = start == 0 || !is_ascii_word_byte(bytes[start - 1]);
            let right_ok = end == bytes.len() || !is_ascii_word_byte(bytes[end]);
            if left_ok && right_ok {
                return true;
            }
            from = start + 1;
        }
    }

    // #9592: absolute personal home directory paths pointing into Seed, old-harness, Claude, or Agents state dirs.
    let state_dirs = [seed_home, old_home, ".claude", ".agents"];
    for root_prefix in ["/home/", "/Users/"] {
        let bytes = text.as_bytes();
        let mut from = 0;
        while let Some(rel) = text[from..].find(root_prefix) {
            let start = from + rel;
            let left_ok = start == 0 || !is_path_left_byte(bytes[start - 1]);
            let user_start = start + root_prefix.len();
            let user_len = bytes[user_start..]
                .iter()
                .take_while(|byte| is_home_user_byte(**byte))
                .count();
            if left_ok && user_len > 0 {
                let user = &text[user_start..user_start + user_len];
                let after_user = &text[user_start + user_len..];
                if (!allow_placeholders || !PLACEHOLDER_HOME_USERS.contains(&user))
                    && state_dirs.iter().any(|dir| {
                        after_user.strip_prefix('/').is_some_and(|rest| {
                            rest.strip_prefix(dir).is_some_and(|tail| {
                                tail.is_empty()
                                    || tail.starts_with('/')
                                    || !is_home_user_byte(tail.as_bytes()[0])
                            })
                        })
                    })
                {
                    return true;
                }
            }
            from = start + 1;
        }
    }
    false
}

/// #9592: detect local harness/seed state directory references in exported content.
fn contains_local_state_ref(text: &str) -> bool {
    let seed_home = crate::identity::HOME_DIR_NAME;
    let old_home = crate::identity::old_harness::HOME_DIR_NAME;
    if text.contains(seed_home) || text.contains(".claude/") || text.contains(".agents/") {
        return true;
    }
    // #9592: check old-harness home directory tokens (`~/.<old>` or `/<old>/`) without false-matching words.
    let bytes = text.as_bytes();
    let mut from = 0;
    while let Some(rel) = text[from..].find(old_home) {
        let start = from + rel;
        let end = start + old_home.len();
        let left_ok = start == 0 || !is_ascii_word_byte(bytes[start - 1]);
        let right_next = bytes.get(end).copied();
        let right_ok = right_next.is_none_or(|b| !is_ascii_word_byte(b) && b != b'-');
        if left_ok && right_ok {
            return true;
        }
        from = start + 1;
    }
    false
}

fn contains_redaction_literal(text: &str, redactions: &Redactions) -> bool {
    redactions
        .literals
        .iter()
        .filter(|literal| literal.len() >= 3)
        .any(|literal| text.contains(literal.as_str()))
}

/// #9592: check a repository-relative path against forbidden non-Seed directories, agent docs, and state extensions.
#[must_use]
pub fn scan_standalone_path(relative: &Path) -> Vec<Kind> {
    let mut parts: Vec<String> = Vec::new();
    for component in relative.components() {
        match component {
            std::path::Component::Normal(part) => {
                parts.push(part.to_string_lossy().into_owned());
            }
            std::path::Component::ParentDir
            | std::path::Component::RootDir
            | std::path::Component::Prefix(_) => {
                return vec![Kind::ForbiddenPath];
            }
            std::path::Component::CurDir => {}
        }
    }
    if parts.is_empty() || relative.as_os_str() == "AGENTS.md" {
        return Vec::new();
    }
    let first = parts[0].as_str();
    if FORBIDDEN_TOP_LEVEL_DIRS.contains(&first) {
        return vec![Kind::ForbiddenPath];
    }
    if first == "scripts" && parts.get(1).is_some_and(|second| second != "seed") {
        return vec![Kind::ForbiddenPath];
    }
    let seed_home = crate::identity::HOME_DIR_NAME;
    let old_home = crate::identity::old_harness::HOME_DIR_NAME;
    for part in &parts {
        if FORBIDDEN_COMPONENTS.contains(&part.as_str()) || part == seed_home || part == old_home {
            return vec![Kind::ForbiddenPath];
        }
    }
    if let Some(last) = parts.last() {
        let lower = last.to_ascii_lowercase();
        if FORBIDDEN_EXTENSIONS.iter().any(|ext| lower.ends_with(ext)) {
            return vec![Kind::ForbiddenPath];
        }
    }
    Vec::new()
}

/// #9592: registry-independent text hygiene scan.
#[must_use]
pub fn scan_standalone_text(text: &str, options: &StandaloneOptions) -> Vec<Kind> {
    let mut kinds: BTreeSet<Kind> = scan_text_with(
        text,
        &options.redactions,
        &options.allow,
        options.check_ticket_keys,
    )
    .into_iter()
    .collect();
    if contains_redaction_literal(text, &options.redactions) {
        kinds.insert(Kind::ProjectName);
    }
    if contains_secret_token(text) {
        kinds.insert(Kind::SecretToken);
    }
    if contains_personal_path(text, options.allow_placeholder_home_users) {
        kinds.insert(Kind::PersonalPath);
    }
    if options.check_harness_state_refs_in_content {
        if contains_local_state_ref(text) {
            kinds.insert(Kind::OldHarnessLeak);
        }
    } else if contains_old_harness_state_path(text, options.allow_placeholder_home_users) {
        kinds.insert(Kind::OldHarnessLeak);
    }
    kinds.into_iter().collect()
}

fn is_test_only_rust_path(relative: &str) -> bool {
    if !relative.ends_with(".rs") {
        return false;
    }
    if relative.contains("/tests/")
        || relative.starts_with("tests/")
        || relative.contains("/benches/")
        || relative.starts_with("benches/")
        || relative.contains("/examples/")
        || relative.starts_with("examples/")
    {
        return true;
    }
    let name = relative.rsplit('/').next().unwrap_or(relative);
    name == "tests.rs"
        || name == "test.rs"
        || name.ends_with("_tests.rs")
        || name.ends_with("_test.rs")
        || name.ends_with("_fixture.rs")
}

/// #9592: extract non-test lines from a Rust source file (mirrors `seed_names` inline `#[cfg(test)]` handling).
fn rust_production_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_test = false;
    let mut skip_until: Option<String> = None;
    for line in text.lines() {
        if let Some(close) = &skip_until {
            let closes = line.strip_prefix(close.as_str()).is_some_and(|rest| {
                let rest = rest.trim();
                rest.is_empty() || rest.starts_with("//")
            });
            if closes {
                skip_until = None;
            }
            continue;
        }
        let trimmed = line.trim_start();
        let indent = &line[..line.len() - trimmed.len()];
        // #9592: exempt only strictly test-only gates (`#[cfg(test)]` and `#[cfg(all(test, ...))]`);
        // #9592: never exempt `#[cfg(any(test, ...))]`, and consume inline single-line items on the same line.
        if let Some(after_attr) = strip_strict_test_cfg(trimmed) {
            let code = strip_line_comment(after_attr).trim();
            if code.is_empty() {
                pending_test = true;
                continue;
            }
            pending_test = false;
            if is_single_line_test_item(code) {
                continue;
            }
            if is_test_block_item_header(code) && code.ends_with('{') {
                skip_until = Some(format!("{indent}}}"));
                continue;
            }
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if pending_test {
            // #9592: a non-test `#[cfg(any(...))]` attribute clears pending_test so production items are never skipped.
            if trimmed.starts_with("#[cfg(any(") {
                pending_test = false;
            } else if trimmed.starts_with("//") || trimmed.is_empty() {
                continue;
            } else if trimmed.starts_with("#[") {
                let code = strip_line_comment(trimmed).trim();
                if code.ends_with(']') {
                    continue;
                }
                pending_test = false;
                if let Some((_, tail)) = code.split_once(']') {
                    let tail = tail.trim();
                    if is_single_line_test_item(tail) {
                        continue;
                    }
                    if is_test_block_item_header(tail) && tail.ends_with('{') {
                        skip_until = Some(format!("{indent}}}"));
                        continue;
                    }
                }
            } else {
                pending_test = false;
                let code = strip_line_comment(trimmed).trim();
                if is_single_line_test_item(code) {
                    continue;
                }
                if is_test_block_item_header(code) && code.ends_with('{') {
                    skip_until = Some(format!("{indent}}}"));
                    continue;
                }
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn strip_line_comment(s: &str) -> &str {
    s.split("//").next().unwrap_or_default()
}

fn is_test_block_item_header(code: &str) -> bool {
    [
        "mod ",
        "pub mod ",
        "pub(crate) mod ",
        "pub(super) mod ",
        "fn ",
        "pub fn ",
        "pub async fn ",
        "async fn ",
        "pub(crate) fn ",
        "pub(super) fn ",
    ]
    .iter()
    .any(|prefix| code.starts_with(prefix))
}

fn is_single_line_test_item(code: &str) -> bool {
    code.ends_with(';') || (code.contains('{') && code.ends_with('}'))
}

fn strip_strict_test_cfg(trimmed: &str) -> Option<&str> {
    if let Some(rest) = trimmed.strip_prefix("#[cfg(test)]") {
        return Some(rest);
    }
    if trimmed.starts_with("#[cfg(all(test,") || trimmed.starts_with("#[cfg(all(test))") {
        let close = trimmed.find(']')?;
        return Some(&trimmed[close + 1..]);
    }
    None
}

/// #9592: registry-independent tree hygiene scan. Fails closed on any unreadable directory,
/// unreadable file, unjudgeable UTF-32 file, symlink (including symlinked `.git`), forbidden path,
/// leaked secret/token, hardcoded personal path, or prohibited old-harness local-state path.
///
/// # Errors
/// Returns an error if `root` or any entry underneath it cannot be listed, stat'd, read,
/// or classified (such as UTF-32 content).
pub fn scan_standalone_tree(
    root: &Path,
    options: &StandaloneOptions,
) -> Result<Vec<Finding>, String> {
    let mut findings = Vec::new();
    walk_standalone(root, root, options, &mut findings)?;
    findings.sort_by(|a, b| (&a.path, a.kind).cmp(&(&b.path, b.kind)));
    Ok(findings)
}

fn walk_standalone(
    root: &Path,
    dir: &Path,
    options: &StandaloneOptions,
    findings: &mut Vec<Finding>,
) -> Result<(), String> {
    let unreadable = |what: &str, path: &Path, error: std::io::Error| {
        format!(
            "cannot {what} {} ({error}); the export is refused, an unscanned file is never a pass",
            standalone_display_path(root, path, options)
        )
    };
    let entries = std::fs::read_dir(dir).map_err(|error| unreadable("list", dir, error))?;
    for entry in entries {
        let entry = entry.map_err(|error| unreadable("list", dir, error))?;
        let path = entry.path();
        let relative = path.strip_prefix(root).unwrap_or(&path);
        // #9592: stat before skipping top-level `.git` so a symlinked or file `.git` is never silently skipped.
        let file_type = entry
            .file_type()
            .map_err(|error| unreadable("stat", &path, error))?;
        if dir == root && relative == Path::new(".git") && file_type.is_dir() {
            continue;
        }
        let rel_str = relative.to_string_lossy().replace('\\', "/");
        let mut kinds: BTreeSet<Kind> = BTreeSet::new();
        kinds.extend(scan_standalone_path(relative));
        if relative == Path::new("AGENTS.md") && !file_type.is_file() {
            kinds.insert(Kind::ForbiddenPath);
        }
        kinds.extend(scan_text_with(
            &rel_str,
            &options.redactions,
            &options.allow,
            options.check_ticket_keys,
        ));
        if contains_redaction_literal(&rel_str, &options.redactions) {
            kinds.insert(Kind::ProjectName);
        }
        if contains_secret_token(&rel_str) {
            kinds.insert(Kind::SecretToken);
        }
        // #9592: check leading relative `home/<user>/` and `Users/<user>/` paths as well as `/home/<user>/`.
        let rel_with_slash = format!("/{rel_str}");
        if contains_personal_path(&rel_with_slash, options.allow_placeholder_home_users) {
            kinds.insert(Kind::PersonalPath);
        }
        if file_type.is_symlink() {
            // #9592: symlinks are never followed and always refused in standalone export scans.
            kinds.insert(Kind::Symlink);
            let target = std::fs::read_link(&path)
                .map_err(|error| unreadable("read the link", &path, error))?
                .to_string_lossy()
                .into_owned();
            kinds.extend(scan_standalone_text(&target, options));
            record_standalone(root, &path, kinds, options, findings);
            continue;
        }
        if file_type.is_dir() {
            record_standalone(root, &path, kinds, options, findings);
            walk_standalone(root, &path, options, findings)?;
            continue;
        }
        let bytes = std::fs::read(&path).map_err(|error| unreadable("read", &path, error))?;
        let content = Content::classify(&bytes).map_err(|reason| {
            format!(
                "cannot judge {} ({reason}); the export is refused, an unjudged file is never a pass",
                standalone_display_path(root, &path, options)
            )
        })?;
        let skip_fixtures = options.skip_rust_test_fixtures && is_test_only_rust_path(&rel_str);
        let is_rust = rel_str.ends_with(".rs");
        let is_identity_def = IDENTITY_DEFINITION_FILES.contains(&rel_str.as_str());
        for text in &content.texts {
            // #9592: redaction identifiers, exact literals, and optional ticket keys apply to every file.
            kinds.extend(scan_text_with(
                text,
                &options.redactions,
                &options.allow,
                options.check_ticket_keys && content.judge_keys,
            ));
            if contains_redaction_literal(text, &options.redactions) {
                kinds.insert(Kind::ProjectName);
            }
            if skip_fixtures {
                continue;
            }
            let hygiene_slice;
            let scanned_text = if options.skip_rust_test_fixtures && is_rust {
                hygiene_slice = rust_production_text(text);
                hygiene_slice.as_str()
            } else {
                text.as_str()
            };
            if contains_secret_token(scanned_text) {
                kinds.insert(Kind::SecretToken);
            }
            if contains_personal_path(scanned_text, options.allow_placeholder_home_users) {
                kinds.insert(Kind::PersonalPath);
            }
            if options.check_harness_state_refs_in_content {
                if contains_local_state_ref(scanned_text) {
                    kinds.insert(Kind::OldHarnessLeak);
                }
            } else if !is_identity_def
                && contains_old_harness_state_path(
                    scanned_text,
                    options.allow_placeholder_home_users,
                )
            {
                kinds.insert(Kind::OldHarnessLeak);
            }
        }
        record_standalone(root, &path, kinds, options, findings);
    }
    Ok(())
}

/// #9592: format standalone scan findings without printing any matched value; returns `Err` on any finding.
///
/// # Errors
/// Returns a refusal summary listing each finding's redacted path and kind whenever `findings` is non-empty.
pub fn format_standalone_report(
    root: &Path,
    findings: &[Finding],
    options: &StandaloneOptions,
) -> Result<String, String> {
    if findings.is_empty() {
        return Ok(format!(
            "export-scan: clean ({})",
            redacted_standalone_path(root, options)
        ));
    }
    let mut message = format!(
        "export refused: {} standalone hygiene finding(s) (the matched values are not printed):",
        findings.len()
    );
    for finding in findings {
        message.push_str("\n  ");
        message.push_str(&finding.line());
    }
    Err(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Synthetic names only (#6186): none of these is a real project or ticket.
    const PROJECT: &str = "zephyrquill";
    // Assembled so this source file itself carries no ticket-key-shaped text.
    const TICKET: &str = concat!("QZXW", "-", "4821");

    fn redactions() -> Redactions {
        let mut redactions = Redactions::default();
        redactions.add_project(
            PROJECT,
            Some("/srv/fixtures/quillbase-core"),
            &["git@git.example.test:fixture-org/mothwing-api.git".to_string()],
        );
        redactions.identifiers.push("sso_fixture_profile".into());
        redactions
    }

    fn allow() -> Allow {
        Allow::parse(
            "# public look-alikes\nticket-prefix: UTF\nticket-prefix: SHA\nticket-prefix: PDF\n",
        )
        .unwrap()
    }

    fn tree(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (path, content) in files {
            let full = dir.path().join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, content).unwrap();
        }
        dir
    }

    fn scan(dir: &tempfile::TempDir) -> Vec<Finding> {
        scan_tree(dir.path(), &redactions(), &allow()).unwrap()
    }

    #[test]
    fn a_clean_tree_has_no_findings() {
        let dir = tree(&[
            (
                "README.md",
                "Encodes as UTF-8; digest SHA-256; hello world.\n",
            ),
            ("src/lib.rs", "pub fn f() {}\n"),
        ]);
        assert_eq!(scan(&dir), Vec::new());
    }

    #[test]
    fn each_identifier_class_is_found_and_named_by_kind() {
        let classes = [
            (
                "by_name.md",
                format!("see {PROJECT} for details"),
                Kind::ProjectName,
            ),
            (
                "by_basename.md",
                "the quillbase-core checkout".into(),
                Kind::ProjectName,
            ),
            (
                "by_remote.md",
                "clone mothwing-api".into(),
                Kind::ProjectName,
            ),
            ("by_owner.md", "owner fixture-org".into(), Kind::ProjectName),
            (
                "by_host.md",
                "pull from git.example.test".into(),
                Kind::ProjectName,
            ),
            (
                "by_profile.md",
                "aws --profile sso_fixture_profile".into(),
                Kind::ProjectName,
            ),
            ("by_ticket.md", format!("fixes {TICKET}"), Kind::TicketKey),
            (
                "by_ticket_branch.md",
                format!("branch fix_{TICKET}-retry"),
                Kind::TicketKey,
            ),
        ];
        for (name, content, kind) in classes {
            let dir = tree(&[(name, content.as_str())]);
            assert_eq!(
                scan(&dir),
                vec![Finding {
                    path: name.into(),
                    kind
                }],
                "{name}"
            );
        }
    }

    #[test]
    fn matching_is_case_insensitive_and_whole_word() {
        let dir = tree(&[
            ("upper.md", "ZEPHYRQUILL notes"),
            ("longer_word.md", "zephyrquills is a different word"),
        ]);
        assert_eq!(
            scan(&dir),
            vec![Finding {
                path: "upper.md".into(),
                kind: Kind::ProjectName
            }]
        );
    }

    #[test]
    fn a_public_ticket_prefix_passes_and_an_unlisted_one_is_found() {
        let dir = tree(&[
            ("ok.md", "UTF-8 and SHA-256"),
            ("bad.md", concat!("UTF-8 and ", "QZXW", "-1")),
        ]);
        assert_eq!(
            scan(&dir),
            vec![Finding {
                path: "bad.md".into(),
                kind: Kind::TicketKey
            }]
        );
    }

    #[test]
    fn an_allowed_exact_key_passes_and_the_same_prefix_with_another_number_is_found() {
        let allow = Allow::parse(&format!("ticket-key: {TICKET}\n")).unwrap();
        let dir = tree(&[
            ("ok.md", &format!("example {TICKET} only")),
            ("other_number.md", &concat!("QZXW", "-", "4822").to_string()),
            ("longer.md", &format!("{TICKET}0")),
        ]);
        let findings = scan_tree(dir.path(), &redactions(), &allow).unwrap();
        let paths: Vec<&str> = findings.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["longer.md", "other_number.md"]);
        assert!(findings.iter().all(|f| f.kind == Kind::TicketKey));
        // The refusal still never prints the key.
        for finding in &findings {
            assert!(!finding.line().contains("QZXW"), "{}", finding.line());
        }
    }

    #[test]
    fn an_exact_key_does_not_allow_its_prefix() {
        let allow = Allow::parse(&format!("ticket-key: {TICKET}\n")).unwrap();
        let dir = tree(&[("a.md", concat!("QZXW", "-", "1"))]);
        assert_eq!(
            scan_tree(dir.path(), &redactions(), &allow).unwrap().len(),
            1
        );
    }

    #[test]
    fn a_ticket_key_line_must_be_one_exact_key() {
        let p = "QZXW";
        for bad in [
            format!("ticket-key: {p}"),
            format!("ticket-key: {p}-"),
            format!("ticket-key: {p}-*"),
            format!("ticket-key: {p}-1 {p}-2"),
            format!("ticket-key: {}-1", p.to_lowercase()),
            "ticket-key:".to_string(),
        ] {
            assert!(Allow::parse(&bad).is_err(), "{bad}");
        }
        assert!(Allow::parse(&format!("ticket-key: {p}-0001")).is_ok());
    }

    #[test]
    fn noise_in_binary_content_is_not_a_ticket_key_but_a_name_still_is() {
        let dir = tempfile::tempdir().unwrap();
        let mut noise = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0d".to_vec();
        noise.extend_from_slice(concat!(" QZXW", "-", "7 ").as_bytes());
        std::fs::write(dir.path().join("noise.png"), &noise).unwrap();
        assert_eq!(scan(&dir), Vec::new());
        noise.extend_from_slice(format!(" {PROJECT} ").as_bytes());
        std::fs::write(dir.path().join("named.png"), noise).unwrap();
        assert_eq!(
            scan(&dir),
            vec![Finding {
                path: "named.png".into(),
                kind: Kind::ProjectName
            }]
        );
        // The same text in a text file is judged.
        std::fs::write(dir.path().join("text.md"), concat!("QZXW", "-", "7")).unwrap();
        assert_eq!(scan(&dir).len(), 2);
    }

    fn write(dir: &tempfile::TempDir, name: &str, bytes: &[u8]) {
        std::fs::write(dir.path().join(name), bytes).unwrap();
    }

    fn utf16(text: &str, little_endian: bool, bom: bool) -> Vec<u8> {
        let mut out = Vec::new();
        if bom {
            out.extend(if little_endian {
                [0xff, 0xfe]
            } else {
                [0xfe, 0xff]
            });
        }
        for unit in text.encode_utf16() {
            out.extend(if little_endian {
                unit.to_le_bytes()
            } else {
                unit.to_be_bytes()
            });
        }
        out
    }

    #[test]
    fn a_stray_nul_in_a_text_file_still_judges_ticket_keys() {
        let dir = tempfile::tempdir().unwrap();
        let text = format!("Some ordinary notes, a stray byte \0 here, then {TICKET} to fix.\n");
        write(&dir, "stray.md", text.as_bytes());
        assert_eq!(
            scan(&dir),
            vec![Finding {
                path: "stray.md".into(),
                kind: Kind::TicketKey
            }]
        );
        // Without a key the same file is clean.
        let clean = tempfile::tempdir().unwrap();
        write(
            &clean,
            "stray.md",
            b"Some ordinary notes, a stray byte \0 here.\n",
        );
        assert_eq!(scan(&clean), Vec::new());
    }

    #[test]
    fn utf16_text_is_scanned_for_keys_and_names() {
        for (little_endian, bom) in [(true, true), (false, true), (true, false), (false, false)] {
            let dir = tempfile::tempdir().unwrap();
            write(
                &dir,
                "key.txt",
                &utf16(&format!("notes about {TICKET} today"), little_endian, bom),
            );
            write(
                &dir,
                "name.txt",
                &utf16(&format!("notes about {PROJECT} today"), little_endian, bom),
            );
            write(
                &dir,
                "ok.txt",
                &utf16("notes about UTF-8 today", little_endian, bom),
            );
            let findings = scan(&dir);
            let got: Vec<(&str, Kind)> =
                findings.iter().map(|f| (f.path.as_str(), f.kind)).collect();
            assert_eq!(
                got,
                vec![
                    ("key.txt", Kind::TicketKey),
                    ("name.txt", Kind::ProjectName)
                ],
                "little_endian={little_endian} bom={bom}"
            );
        }
    }

    #[test]
    fn utf32_text_is_refused_as_unjudgeable() {
        let dir = tempfile::tempdir().unwrap();
        let mut bytes = vec![0xff, 0xfe, 0, 0];
        for ch in "plain words".chars() {
            bytes.extend((ch as u32).to_le_bytes());
        }
        write(&dir, "wide.txt", &bytes);
        let error = scan_tree(dir.path(), &redactions(), &allow()).unwrap_err();
        assert!(error.contains("wide.txt"), "{error}");
        assert!(error.contains("refused"), "{error}");
    }

    #[test]
    fn binary_is_recognised_by_magic_and_by_nul_density() {
        let key_noise = concat!(" QZXW", "-", "7 ").as_bytes();
        let mut cases: Vec<(&str, Vec<u8>)> = vec![
            // Real headers carry NULs (PNG chunk length, JFIF segment): the
            // magic shortcut needs one.
            ("a.png", b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec()),
            ("a.jpg", b"\xff\xd8\xff\xe0\x00\x10JFIF\x00\x01".to_vec()),
            ("a.gz", b"\x1f\x8b\x08\x00".to_vec()),
            // A real local file header: version 2.0, flags, deflate, all
            // with the NUL bytes a zip carries.
            (
                "a.zip",
                b"PK\x03\x04\x14\x00\x00\x00\x08\x00\x00\x00\x21\x00".to_vec(),
            ),
        ];
        let mut webp = b"RIFF\x10\x00\x00\x00WEBP".to_vec();
        webp.extend_from_slice(b"VP8 ");
        cases.push(("a.webp", webp));
        // No magic, but mostly NULs: binary by density.
        cases.push(("blob.dat", vec![0x01; 4]));
        for (name, mut bytes) in cases {
            if name == "blob.dat" {
                bytes.extend(std::iter::repeat_n(0u8, 100));
                bytes.push(0x01);
            }
            bytes.extend_from_slice(key_noise);
            let dir = tempfile::tempdir().unwrap();
            write(&dir, name, &bytes);
            assert_eq!(scan(&dir), Vec::new(), "{name}");
        }
    }

    #[test]
    fn text_that_starts_with_an_ascii_magic_is_still_judged_for_ticket_keys() {
        for (name, head) in [
            ("a.pdf", "%PDF-1.4\n"),
            ("a.bz2", "BZh91AY&SY\n"),
            ("a.gif", "GIF89a\n"),
            ("a.woff", "wOFF\n"),
            ("a.woff2", "wOF2\n"),
            ("a.zip", "PK\x03\x04\n"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            write(
                &dir,
                name,
                format!("{head}see {TICKET} for details\n").as_bytes(),
            );
            assert_eq!(
                scan(&dir),
                vec![Finding {
                    path: name.into(),
                    kind: Kind::TicketKey
                }],
                "{name}"
            );
            // The same head with no key is clean.
            let clean = tempfile::tempdir().unwrap();
            write(&clean, name, format!("{head}nothing here\n").as_bytes());
            assert_eq!(scan(&clean), Vec::new(), "{name}");
        }
    }

    #[test]
    fn a_pdf_with_its_binary_comment_line_is_judged_for_ticket_keys() {
        // The spec-recommended second line: invalid UTF-8, no NUL.
        let mut pdf = b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\nsee ".to_vec();
        pdf.extend_from_slice(TICKET.as_bytes());
        pdf.push(b'\n');
        assert!(std::str::from_utf8(&pdf).is_err() && !pdf.contains(&0));
        let dir = tempfile::tempdir().unwrap();
        write(&dir, "a.pdf", &pdf);
        assert_eq!(
            scan(&dir),
            vec![Finding {
                path: "a.pdf".into(),
                kind: Kind::TicketKey
            }]
        );
        // The same file without a key is clean.
        let clean = tempfile::tempdir().unwrap();
        write(
            &clean,
            "a.pdf",
            b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\nnothing here\n",
        );
        assert_eq!(scan(&clean), Vec::new());
    }

    #[test]
    fn a_lone_nul_in_a_short_file_is_text_not_binary() {
        // 1 NUL in 19 bytes is above one per 20 bytes, but a lone NUL is never
        // binary: the key after it is still judged.
        let text = format!("a\0 {TICKET}");
        assert!(text.len() < BINARY_NUL_DENSITY);
        let dir = tempfile::tempdir().unwrap();
        write(&dir, "short.txt", text.as_bytes());
        assert_eq!(
            scan(&dir),
            vec![Finding {
                path: "short.txt".into(),
                kind: Kind::TicketKey
            }]
        );
    }

    #[test]
    fn an_allowed_identifier_passes() {
        let allow = Allow::parse("identifier: Zephyrquill").unwrap();
        let dir = tree(&[("a.md", PROJECT)]);
        assert_eq!(
            scan_tree(dir.path(), &redactions(), &allow).unwrap(),
            Vec::new()
        );
    }

    #[test]
    fn a_file_with_both_classes_reports_each_kind_once() {
        let dir = tree(&[("both.md", &format!("{PROJECT} {PROJECT} {TICKET} {TICKET}"))]);
        let kinds: Vec<Kind> = scan(&dir).iter().map(|f| f.kind).collect();
        assert_eq!(kinds, vec![Kind::ProjectName, Kind::TicketKey]);
    }

    #[test]
    fn the_output_never_carries_the_matched_value() {
        let dir = tree(&[
            ("body.md", &format!("{PROJECT} {TICKET} mothwing-api")),
            (&format!("{PROJECT}_notes.md"), "clean text"),
            (&format!("dir_{TICKET}/inner.md"), "clean text"),
        ]);
        let findings = scan(&dir);
        assert_eq!(findings.len(), 5, "{findings:?}");
        let printed: String = findings
            .iter()
            .map(Finding::line)
            .collect::<Vec<_>>()
            .join("\n");
        for value in [PROJECT, TICKET, "mothwing-api", "quillbase-core"] {
            assert!(!printed.contains(value), "value leaked: {printed}");
        }
        assert!(printed.contains("body.md: project name"), "{printed}");
        assert!(printed.contains("body.md: ticket key"), "{printed}");
    }

    #[test]
    fn nested_files_are_scanned_and_dot_git_is_skipped() {
        let dir = tree(&[
            ("a/b/c/deep.txt", PROJECT),
            (".git/config", PROJECT),
            ("sub/.git/config", PROJECT),
        ]);
        let paths: Vec<String> = scan(&dir).into_iter().map(|f| f.path).collect();
        assert_eq!(paths, vec!["a/b/c/deep.txt", "sub/.git/config"]);
    }

    #[test]
    fn binary_content_is_scanned_not_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let mut bytes = vec![0xff, 0xfe, 0x00, 0x80];
        bytes.extend_from_slice(format!(" {PROJECT} ").as_bytes());
        std::fs::write(dir.path().join("blob.bin"), bytes).unwrap();
        assert_eq!(scan(&dir).len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_target_is_scanned_without_following_it() {
        let dir = tree(&[("real.md", "clean")]);
        std::os::unix::fs::symlink(PROJECT, dir.path().join("link")).unwrap();
        let findings = scan(&dir);
        assert_eq!(
            findings,
            vec![Finding {
                path: "link".into(),
                kind: Kind::ProjectName
            }]
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_file_fails_closed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tree(&[("locked.md", "clean")]);
        let path = dir.path().join("locked.md");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&path).is_ok() {
            return; // running as a user the mode does not bind
        }
        let error = scan_tree(dir.path(), &redactions(), &allow()).unwrap_err();
        assert!(error.contains("locked.md"), "{error}");
        assert!(error.contains("refused"), "{error}");
    }

    #[test]
    fn a_missing_root_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("absent");
        assert!(scan_tree(&missing, &redactions(), &allow()).is_err());
    }

    #[test]
    fn allow_list_parsing_rejects_typos() {
        assert!(Allow::parse("ticket-prefixes: UTF").is_err());
        assert!(Allow::parse("ticket-prefix UTF").is_err());
        assert!(Allow::parse("ticket-prefix:").is_err());
        assert_eq!(
            Allow::parse("\n# only comments\n").unwrap(),
            Allow::default()
        );
    }

    // #9592: standalone registry-independent hygiene scanner tests.
    #[test]
    fn standalone_scan_runs_with_zero_project_registry_and_passes_clean_tree() {
        let dir = tree(&[
            ("Cargo.toml", "[workspace]\nmembers = [\"crates/demo\"]\n"),
            ("crates/demo/src/lib.rs", "pub fn ok() -> usize { 1 }\n"),
        ]);
        let opts = StandaloneOptions::strict();
        let findings = scan_standalone_tree(dir.path(), &opts).unwrap();
        assert_eq!(findings, Vec::new());
        let report = format_standalone_report(dir.path(), &findings, &opts).unwrap();
        assert!(report.starts_with("export-scan: clean ("), "{report}");
    }

    #[test]
    fn standalone_scan_detects_all_secret_token_and_pem_classes_without_leaking_values() {
        let pem = concat!(
            "-----BEGIN ",
            "RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END ",
            "RSA PRIVATE KEY-----"
        );
        let sk_ant = concat!("sk-ant-", "api03-FakeSecretValue1234567890");
        let sk_proj = concat!("sk-proj-", "FakeProjectKey9876543210");
        let ghp = concat!("ghp_", "AbCdEfGhIjKlMnOpQrStUvWx012345");
        let gh_pat = concat!("github_pat_", "11ABCDEFG0abcdefghijklmnopqrstuv");
        let akia = concat!("AKIA", "IOSFODNN7EXAMPLE");

        for (name, payload) in [
            ("pem.txt", pem),
            ("anthropic.txt", sk_ant),
            ("openai.txt", sk_proj),
            ("ghp.txt", ghp),
            ("ghpat.txt", gh_pat),
            ("aws.txt", akia),
        ] {
            let dir = tree(&[(name, payload)]);
            let opts = StandaloneOptions::strict();
            let findings = scan_standalone_tree(dir.path(), &opts).unwrap();
            assert_eq!(
                findings,
                vec![Finding {
                    path: name.into(),
                    kind: Kind::SecretToken,
                }],
                "{name}"
            );
            let err = format_standalone_report(dir.path(), &findings, &opts).unwrap_err();
            assert!(!err.contains(payload), "secret leaked in report: {err}");
            assert!(err.contains("secret or private key"), "{err}");
        }
    }

    #[test]
    fn standalone_scan_detects_personal_paths_and_local_state_references() {
        let unix_home = concat!("/", "home", "/alice/src/lib.rs");
        let mac_home = concat!("/", "Users", "/bob/work/seed");
        let seed_state = format!("store at ~/{}/seed.db", crate::identity::HOME_DIR_NAME);
        let claude_ref = "loaded .claude/settings.json";
        let agents_ref = "loaded .agents/skills/foo";

        let opts = StandaloneOptions::strict();
        assert_eq!(
            scan_standalone_text(unix_home, &opts),
            vec![Kind::PersonalPath]
        );
        assert_eq!(
            scan_standalone_text(mac_home, &opts),
            vec![Kind::PersonalPath]
        );
        // #9592: non-root `/srv/home/alice` is not a personal home directory path.
        assert_eq!(
            scan_standalone_text(concat!("/srv/", "home", "/alice/build"), &opts),
            Vec::new()
        );
        assert_eq!(
            scan_standalone_text(&seed_state, &opts),
            vec![Kind::OldHarnessLeak]
        );
        assert_eq!(
            scan_standalone_text(claude_ref, &opts),
            vec![Kind::OldHarnessLeak]
        );
        assert_eq!(
            scan_standalone_text(agents_ref, &opts),
            vec![Kind::OldHarnessLeak]
        );
    }

    #[test]
    fn standalone_scan_detects_forbidden_paths_and_symlinks() {
        let dir = tree(&[
            (".claude/secret.md", "hello"),
            (".agents/skill.md", "hello"),
            ("docs/internal.md", "hello"),
            ("TERMINAL-LANE.md", "hello"),
            ("crates/demo/AGENTS.md", "hello"),
            ("crates/demo/state.sqlite", "hello"),
            ("scripts/legacy.sh", "echo hi"),
        ]);
        #[cfg(unix)]
        std::os::unix::fs::symlink("Cargo.toml", dir.path().join("link.txt")).unwrap();

        let findings = scan_standalone_tree(dir.path(), &StandaloneOptions::strict()).unwrap();
        let pairs: Vec<(&str, Kind)> = findings.iter().map(|f| (f.path.as_str(), f.kind)).collect();
        assert!(
            pairs.contains(&(".claude/secret.md", Kind::ForbiddenPath)),
            "{pairs:?}"
        );
        assert!(
            pairs.contains(&(".agents/skill.md", Kind::ForbiddenPath)),
            "{pairs:?}"
        );
        assert!(
            pairs.contains(&("docs/internal.md", Kind::ForbiddenPath)),
            "{pairs:?}"
        );
        assert!(
            pairs.contains(&("TERMINAL-LANE.md", Kind::ForbiddenPath)),
            "{pairs:?}"
        );
        assert!(
            pairs.contains(&("crates/demo/AGENTS.md", Kind::ForbiddenPath)),
            "{pairs:?}"
        );
        assert!(
            pairs.contains(&("crates/demo/state.sqlite", Kind::ForbiddenPath)),
            "{pairs:?}"
        );
        assert!(
            pairs.contains(&("scripts/legacy.sh", Kind::ForbiddenPath)),
            "{pairs:?}"
        );
        #[cfg(unix)]
        assert!(pairs.contains(&("link.txt", Kind::Symlink)), "{pairs:?}");
    }

    #[test]
    fn standalone_seed_source_profile_skips_inline_rust_test_fixtures_but_catches_production_leaks()
    {
        let fake_tok = concat!("sk-ant-", "api03-FakeUnitTestToken999999");
        let dir = tree(&[
            (
                "crates/demo/src/clean.rs",
                &format!(
                    "pub fn ok() -> bool {{ true }}\n\n#[cfg(test)]\nmod tests {{\n    const T: &str = \"{fake_tok}\";\n}}\n"
                ),
            ),
            (
                "crates/demo/src/leaked.rs",
                &format!("pub const LEAK: &str = \"{fake_tok}\";\n"),
            ),
            ("notes.md", concat!("path: /", "home", "/alice/private\n")),
        ]);
        let findings =
            scan_standalone_tree(dir.path(), &StandaloneOptions::for_seed_source_tree()).unwrap();
        assert_eq!(
            findings,
            vec![
                Finding {
                    path: "crates/demo/src/leaked.rs".into(),
                    kind: Kind::SecretToken,
                },
                Finding {
                    path: "notes.md".into(),
                    kind: Kind::PersonalPath,
                },
            ]
        );
    }

    #[test]
    fn standalone_cfg_any_test_is_not_exempt_as_test_only() {
        let fake_tok = concat!("sk-ant-", "api03-ProdLeakInCfgAny123456");
        let fake_home = concat!("/", "home", "/alice/prod-leak");
        let dir = tree(&[
            (
                "crates/demo/src/any_token.rs",
                &format!(
                    "#[cfg(any(test, unix))]\npub fn prod_on_unix() -> &'static str {{\n    \"{fake_tok}\"\n}}\n"
                ),
            ),
            (
                "crates/demo/src/any_path.rs",
                &format!(
                    "#[cfg(any(test, target_os = \"linux\", target_os = \"macos\"))]\npub fn prod_path() -> &'static str {{\n    \"{fake_home}\"\n}}\n"
                ),
            ),
        ]);
        let findings =
            scan_standalone_tree(dir.path(), &StandaloneOptions::for_seed_source_tree()).unwrap();
        assert_eq!(
            findings,
            vec![
                Finding {
                    path: "crates/demo/src/any_path.rs".into(),
                    kind: Kind::PersonalPath,
                },
                Finding {
                    path: "crates/demo/src/any_token.rs".into(),
                    kind: Kind::SecretToken,
                },
            ]
        );
    }

    #[test]
    fn standalone_redacts_forbidden_literals_and_credentials_from_diagnostic_paths() {
        let forbidden_lit = concat!("cobalt", "vault9592");
        let cred_name = concat!("sk-ant-", "api03-FilenameSecret987654");
        let dir = tree(&[
            (&format!("dir/{forbidden_lit}_notes.txt"), "clean content\n"),
            (&format!("keys/{cred_name}.txt"), "clean content\n"),
        ]);
        let opts = StandaloneOptions::for_seed_source_tree()
            .with_redactions(Redactions::literals(vec![forbidden_lit.to_string()]));
        let findings = scan_standalone_tree(dir.path(), &opts).unwrap();
        assert_eq!(
            findings,
            vec![
                Finding {
                    path: format!("dir/{REDACTED_COMPONENT}"),
                    kind: Kind::ProjectName,
                },
                Finding {
                    path: format!("keys/{REDACTED_COMPONENT}"),
                    kind: Kind::SecretToken,
                },
            ]
        );
        let report = format_standalone_report(dir.path(), &findings, &opts).unwrap_err();
        assert!(
            !report.contains(forbidden_lit),
            "forbidden literal leaked in diagnostic report: {report}"
        );
        assert!(
            !report.contains(cred_name),
            "credential filename leaked in diagnostic report: {report}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn standalone_rejects_symlinked_dot_git_at_root() {
        let dir = tree(&[("README.md", "clean\n")]);
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join(".git")).unwrap();
        let findings =
            scan_standalone_tree(dir.path(), &StandaloneOptions::for_seed_source_tree()).unwrap();
        assert!(
            findings
                .iter()
                .any(|f| f.path == ".git" && f.kind == Kind::Symlink),
            "expected symlinked .git to be flagged as Kind::Symlink, got: {findings:?}"
        );
    }

    #[test]
    fn standalone_seed_source_profile_catches_old_harness_local_state_paths() {
        let old_db = format!(
            "connect to ~/{}/{}",
            crate::identity::old_harness::HOME_DIR_NAME,
            crate::identity::old_harness::HOME_MARKERS[0]
        );
        let dir = tree(&[(
            "crates/demo/src/leak.rs",
            &format!("pub const DB: &str = \"{old_db}\";\n"),
        )]);
        let findings =
            scan_standalone_tree(dir.path(), &StandaloneOptions::for_seed_source_tree()).unwrap();
        assert_eq!(
            findings,
            vec![Finding {
                path: "crates/demo/src/leak.rs".into(),
                kind: Kind::OldHarnessLeak,
            }]
        );
    }

    #[test]
    fn standalone_one_line_cfg_all_test_does_not_suppress_following_cfg_any_prod_item() {
        // #9592: Round-2 Codex review — a single-line #[cfg(all(test, unix))] fn fixture() {} must not leave pending_test armed.
        let fake_tok = concat!("sk-ant-", "api03-FollowedOneLineCfgLeak12345");
        let fake_home = concat!("/", "home", "/alice/followed-one-line-leak");
        let dir = tree(&[(
            "crates/demo/src/one_line_follow.rs",
            &format!(
                "#[cfg(all(test, unix))] fn fixture() {{}}\n\
                 #[cfg(any(test, unix))]\n\
                 pub fn prod() -> (&'static str, &'static str) {{\n\
                     (\"{fake_tok}\", \"{fake_home}\")\n\
                 }}\n"
            ),
        )]);
        let findings =
            scan_standalone_tree(dir.path(), &StandaloneOptions::for_seed_source_tree()).unwrap();
        assert_eq!(
            findings,
            vec![
                Finding {
                    path: "crates/demo/src/one_line_follow.rs".into(),
                    kind: Kind::SecretToken,
                },
                Finding {
                    path: "crates/demo/src/one_line_follow.rs".into(),
                    kind: Kind::PersonalPath,
                },
            ]
        );
    }

    #[test]
    fn standalone_redacts_relative_home_and_users_usernames_in_diagnostic_paths() {
        // #9592: Round-2 Codex review — leading relative home/<user>/ and Users/<user>/ paths must be flagged and redacted.
        let dir = tree(&[
            (concat!("home/", "alice/notes.txt"), "clean content\n"),
            (concat!("Users/", "bob/notes.txt"), "clean content\n"),
        ]);
        let opts = StandaloneOptions::for_seed_source_tree();
        let findings = scan_standalone_tree(dir.path(), &opts).unwrap();
        assert!(
            findings.contains(&Finding {
                path: format!("home/{REDACTED_COMPONENT}/notes.txt"),
                kind: Kind::PersonalPath,
            }),
            "{findings:?}"
        );
        assert!(
            findings.contains(&Finding {
                path: format!("Users/{REDACTED_COMPONENT}/notes.txt"),
                kind: Kind::PersonalPath,
            }),
            "{findings:?}"
        );
        let report = format_standalone_report(dir.path(), &findings, &opts).unwrap_err();
        assert!(!report.contains("alice"), "username leaked: {report}");
        assert!(!report.contains("bob"), "username leaked: {report}");
    }
}
