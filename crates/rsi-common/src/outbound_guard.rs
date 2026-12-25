//! #6864: one fail-closed check for every RSI-to-GitHub write.
//!
//! RSI writes to GitHub in two places: `rsi report-issue` (an Issue on the
//! report repository) and the hub's report import, which comments on and labels
//! those Issues. Both go through [`crate::external_report::SystemGh`], and
//! `SystemGh` runs every `gh` write through [`OutboundPolicy::check_gh`] before
//! the subprocess starts. `rsi report-issue` also checks the draft fields first,
//! so the refusal names the field. Agent shells cannot write to the report
//! repository directly at all ([`crate::report_repo_guard`]).
//!
//! The check refuses, rather than redacts, text that:
//!
//! - names a project registered on this install (its name, path, path basename
//!   or git remote parts) other than the RSI harness itself;
//! - contains a term from the operator-local list ([`operator_list_path`],
//!   `~/.rsi-seed/outbound-denylist.txt`, one term per line, `#` comments). The
//!   list is the operator's own: it is never committed. A missing list adds no
//!   terms; an unreadable one refuses every write;
//! - references another project's Issue: `Name #12` or `Name#12` where `Name`
//!   is capitalised or identifier-shaped (`acme-ml`, `svc_2`) and not an RSI
//!   word (`RSI #12`, `Issue #12`, `Fixes #12` pass), `owner/repo#12` for any
//!   repository but the report repository, and a GitHub `issues`/`pull` URL of
//!   another repository.
//!
//! Refusals never echo the matched text: the term may be the very thing that
//! must not be written to a log.
//!
//! #6871: a home path (`/home/<user>/...`, `/Users/<user>/...`, this machine's
//! home directory) is not a project name: a project term that appears only as
//! the home root or as this machine's home directory does not refuse. A
//! project's path, and every other segment of a home path, is still checked.
//! #6907: a project rooted at a home directory
//! ([`OutboundPolicy::is_home_project`]) adds no name term at all, here or in
//! the report redactions; the project folders under it are registered on their
//! own. A probe that cannot be read refuses; it never yields an empty term set.
//!
//! The policy fails closed when it cannot be built (#6871, absorbing #6873):
//! the only constructor, [`OutboundPolicy::load`], reads the operator list and
//! refuses when it is unreadable, and a git remote probe that errors refuses
//! ([`project_remote_urls`]) instead of dropping that project's remote parts.
//! #7297: the one exception is the review-thread resolver's fixed query, sealed inside `review_thread`.

use crate::external_report::{
    code_repo, contains_identifier, default_repo, is_scrubbable_identifier,
};
use regex::Regex;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// File name of the operator-local term list under the RSI data directory.
pub const OPERATOR_LIST_FILE: &str = "outbound-denylist.txt";
/// Largest operator list read; a larger one refuses (fail closed).
const MAX_OPERATOR_LIST_BYTES: u64 = 1024 * 1024;

/// `~/.rsi-seed/outbound-denylist.txt`: the operator-local term list.
#[must_use]
pub fn operator_list_path() -> PathBuf {
    crate::identity::data_dir().join(OPERATOR_LIST_FILE)
}

/// The terms in the operator list at `path`: one per line, trimmed, blank
/// lines and `#` comments skipped. A missing file is an empty list; any other
/// read failure is an error, so the caller refuses to write.
pub fn read_operator_terms(path: &Path) -> Result<Vec<String>, String> {
    Ok(read_operator_list(path)?
        .map(|list| list.terms)
        .unwrap_or_default())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorList {
    pub terms: Vec<String>,
    pub digest: String,
}

#[cfg(any(test, feature = "test-seam"))]
std::thread_local! {
    pub static AFTER_OPERATOR_LIST_METADATA: std::cell::Cell<Option<fn(&Path)>> =
        const { std::cell::Cell::new(None) };
}

// #8216: one open file handle answers presence, kind, size and content, so a list removed mid-read is never an empty success.
pub fn read_operator_list(path: &Path) -> Result<Option<OperatorList>, String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let refuse = |why: String| {
        format!(
            "cannot read the operator outbound list {} ({why}); nothing was sent",
            path.display()
        )
    };
    let mut options = std::fs::OpenOptions::new();
    // #8228: a FIFO at the list path must not block the open; the regular-file check refuses it.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        i32::try_from(rustix::fs::OFlags::NONBLOCK.bits()).unwrap_or_default(),
    );
    let file = match options.read(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(refuse(error.to_string())),
    };
    let metadata = file.metadata().map_err(|error| refuse(error.to_string()))?;
    if !metadata.is_file() {
        return Err(refuse("not a regular file".into()));
    }
    #[cfg(any(test, feature = "test-seam"))]
    AFTER_OPERATOR_LIST_METADATA.with(|hook| {
        if let Some(hook) = hook.take() {
            hook(path);
        }
    });
    let mut text = String::new();
    file.take(MAX_OPERATOR_LIST_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|error| refuse(error.to_string()))?;
    if text.len() as u64 > MAX_OPERATOR_LIST_BYTES {
        return Err(refuse("larger than 1 MiB".into()));
    }
    Ok(Some(OperatorList {
        terms: text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(str::to_string)
            .collect(),
        digest: hex::encode(Sha256::digest(text.as_bytes())),
    }))
}

/// What outbound text must not carry.
///
/// No `Default` and no public fields (#6873): an empty policy cannot be passed
/// to [`crate::external_report::SystemGh`] by accident. Build one with
/// [`OutboundPolicy::load`] (or [`policy_for_projects`]).
/// #7297: the one exception is the review-thread resolver's fixed query, sealed inside `review_thread`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboundPolicy {
    /// Whole-word, case-insensitive terms: project names, path basenames and
    /// remote parts.
    terms: Vec<String>,
    /// The operator-local terms ([`operator_list_path`]), matched like `terms`.
    operator_terms: Vec<String>,
    /// Exact substrings: project paths.
    paths: Vec<String>,
    /// This machine's home directory, without a trailing separator.
    home: Option<String>,
}

/// Why outbound text was refused. Carries no matched text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboundFinding {
    /// A registered project's name or remote part, or an operator-local term.
    ProtectedTerm,
    /// A registered project's path.
    ProjectPath,
    /// A reference to another project's or repository's Issue.
    CrossProjectReference,
}

impl OutboundFinding {
    /// What the text does wrong, without the matched text.
    #[must_use]
    pub fn describe(self) -> &'static str {
        match self {
            Self::ProtectedTerm => {
                "names a registered project or a term on the operator outbound list"
            }
            Self::ProjectPath => "contains a registered project's path",
            Self::CrossProjectReference => {
                "references another project's Issue (write `RSI #N`, or describe it without the project)"
            }
        }
    }
}

/// A refused outbound write: which field and why, never the matched text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutboundRefusal {
    pub field: &'static str,
    pub finding: OutboundFinding,
}

impl std::fmt::Display for OutboundRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "outbound_text_refused: {} {}; nothing was sent to GitHub (#6864). Remove it and retry \
(the operator list is ~/.rsi-seed/{OPERATOR_LIST_FILE})",
            self.field,
            self.finding.describe(),
        )
    }
}

impl std::error::Error for OutboundRefusal {}

/// A capitalised or identifier-shaped word right before `#N`, or `owner/repo#N`.
/// The word and `#N` may be separated by spaces, a colon and an opening
/// parenthesis: `Name  #12`, `Name: #12`, `Name (#12)` (#6896).
static NAMED_REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"([A-Za-z][A-Za-z0-9_.\-]*(?:/[A-Za-z0-9_.\-]+)?)[ \t]*(?::[ \t]*)?(?:\([ \t]*)?#[0-9]+\b",
    )
    .expect("static regex")
});
/// A GitHub Issue or pull request URL.
static FORGE_ISSUE_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)github\.com/([A-Za-z0-9_.\-]+/[A-Za-z0-9_.\-]+)/(?:issues|pull)/[0-9]+")
        .expect("static regex")
});

/// Words that may stand before an RSI Issue number.
const SEED_REFERENCE_WORDS: &[&str] = &[
    "rsi",
    "issue",
    "issues",
    "hub",
    "pr",
    "prs",
    "see",
    "fix",
    "fixes",
    "fixed",
    "close",
    "closes",
    "closed",
    "cover",
    "covers",
    "ref",
    "refs",
    "re",
    "and",
    "or",
    "also",
    "in",
    "of",
    "per",
    "cf",
    "via",
    "by",
    "from",
    "to",
    "with",
    "as",
    "on",
    "after",
    "before",
    "under",
    "the",
    "a",
    "an",
    "kaizen",
    "review",
    "reviews",
    "epic",
    "parent",
    "child",
    "sibling",
    "duplicate",
    "follow-up",
    "followup",
    "landed",
    "blocked",
    "blocks",
    "mirrors",
    "item",
    "report",
    // Prose that introduces a number (`Steps: #3`, `Note (#12)`, #6896).
    "step",
    "steps",
    "note",
    "notes",
    "bug",
    "bugs",
    "ticket",
    "tickets",
    "task",
    "tasks",
    "todo",
    "problem",
    "problems",
    "defect",
    "defects",
    "finding",
    "findings",
    "case",
    "cases",
    "result",
    "results",
    "number",
    "no",
    "example",
    "test",
    "tests",
    "status",
    "priority",
    "version",
    "line",
    "lines",
    "page",
    "pages",
    "section",
    "table",
    "figure",
    "option",
    "options",
    "rule",
    "rules",
    "part",
    "phase",
    "slice",
];

fn is_rsi_repo(repo: &str) -> bool {
    let repo = repo.trim_end_matches(".git").to_ascii_lowercase();
    [default_repo(), code_repo()]
        .iter()
        .any(|public| repo == public.to_ascii_lowercase())
        || repo
            .rsplit_once('/')
            .is_some_and(|(_, name)| !is_scrubbable_identifier(name))
}

/// Whether `text` references another project's Issue.
#[must_use]
pub fn has_cross_project_reference(text: &str) -> bool {
    let word_char = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/');
    for caps in NAMED_REFERENCE.captures_iter(text) {
        let whole = caps.get(0).expect("match");
        // The name must start at a word boundary: the regex is leftmost, so a
        // name preceded by a word character is a tail of a longer token.
        if text[..whole.start()]
            .chars()
            .next_back()
            .is_some_and(word_char)
        {
            continue;
        }
        let name = caps[1].trim_end_matches(['.', '-']);
        if let Some((_, _)) = name.split_once('/') {
            if !is_rsi_repo(name) {
                return true;
            }
            continue;
        }
        let lower = name.to_ascii_lowercase();
        if SEED_REFERENCE_WORDS.contains(&lower.as_str()) {
            continue;
        }
        let capitalised = name.chars().next().is_some_and(char::is_uppercase);
        let identifier = name.chars().any(|c| matches!(c, '-' | '_' | '.'))
            || name.chars().any(|c| c.is_ascii_digit());
        if capitalised || identifier {
            return true;
        }
    }
    FORGE_ISSUE_URL
        .captures_iter(text)
        .any(|caps| !is_rsi_repo(&caps[1]))
}

/// The home root of an absolute path (`/home`, `/Users`, `C:\Users`), with the
/// `<user>` segment [`crate::external_report::scrub`] leaves, at the start of a
/// path: not after a word or path character, so `/srv/home` is no home root.
static HOME_ROOT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(^|[^A-Za-z0-9_.\-/\\]|://)(?:/home|/Users|[A-Za-z]:[/\\]Users)(?:[/\\]<user>)?([/\\]|[^A-Za-z0-9_.\-]|$)",
    )
    .expect("static regex")
});

/// A path that is exactly a home root (`/home`, `/Users`, `C:\Users`).
static HOME_ROOT_ONLY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:/home|/Users|[A-Za-z]:[/\\]Users)$").expect("static regex"));

fn is_path_word_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '.')
}

/// `text` with this machine's home directory and every home root replaced by
/// `~`, for the term check only (#6871): a project named like a home path
/// segment (`home`, the user name) does not refuse every path under home. The
/// rest of the path stays, so a project directory under home is still a term.
fn without_home_roots(text: &str, home: Option<&str>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut from = 0;
    // A home of `/` or a bare drive would mask every separator: skip it.
    let home = home.filter(|home| home.trim_matches(['/', '\\']).contains(['/', '\\']));
    if let Some(home) = home {
        while let Some(rel) = text[from..].find(home) {
            let at = from + rel;
            let end = at + home.len();
            // The home directory starts a path (#6907): `/srv/home/user` and
            // `nfs/home/user` are not this machine's home.
            let before = &text[..at];
            let left_ok = before.is_empty()
                || before.ends_with("://")
                || before
                    .chars()
                    .next_back()
                    .is_some_and(|c| !is_path_left_char(c));
            // `/home/user2` is not `/home/user`.
            let right_ok = !text[end..].chars().next().is_some_and(is_path_word_char);
            if left_ok && right_ok {
                out.push_str(&text[from..at]);
                out.push('~');
                from = end;
            } else {
                // Keep the text and look again after its first character.
                let step = text[at..].chars().next().map_or(1, char::len_utf8);
                out.push_str(&text[from..at + step]);
                from = at + step;
            }
        }
    }
    out.push_str(&text[from..]);
    mask_home_roots(&out)
}

/// A character that makes a following `/home` the tail of a longer path.
fn is_path_left_char(c: char) -> bool {
    is_path_word_char(c) || matches!(c, '/' | '\\')
}

/// Replace every home root with `~`. The character after a root stays in the
/// output and may be the left boundary of the next root, so two roots one
/// character apart both mask (`/home/<user>:/home/<user>/bin`, #6907).
fn mask_home_roots(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    while let Some(caps) = HOME_ROOT.captures_at(text, last) {
        let left = caps.get(1).expect("group 1");
        let right = caps.get(2).expect("group 2");
        out.push_str(&text[last..left.end()]);
        out.push('~');
        last = right.start();
        if right.is_empty() {
            break;
        }
    }
    out.push_str(&text[last..]);
    out
}

/// `gh` subcommands that only read. Every other invocation is a write.
fn is_read_only_gh(args: &[String]) -> bool {
    let words: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .filter(|word| !word.starts_with('-'))
        .take(2)
        .collect();
    matches!(
        words.as_slice(),
        ["issue" | "pr", "list" | "view" | "status"]
            | ["repo", "view" | "list"]
            | ["label", "list"]
            | ["auth", "status"]
    )
}

impl OutboundPolicy {
    /// #7297: a policy with no terms, for `gh` calls whose arguments are fixed constants and validated identifiers.
    pub(crate) fn empty() -> Self {
        Self {
            terms: Vec::new(),
            operator_terms: Vec::new(),
            paths: Vec::new(),
            home: None,
        }
    }

    /// The policy with the operator-local terms in `operator_list` and no
    /// project yet; this machine's home directory is exempt from the term
    /// check ([`without_home_roots`]). An unreadable list is an error, so the
    /// caller writes nothing (a missing list adds no terms).
    pub fn load(operator_list: &Path) -> Result<Self, String> {
        let home = dirs::home_dir()
            .map(|home| {
                home.to_string_lossy()
                    .trim_end_matches(['/', '\\'])
                    .to_owned()
            })
            .filter(|home| !home.is_empty());
        Ok(Self {
            terms: Vec::new(),
            operator_terms: read_operator_terms(operator_list)?,
            paths: Vec::new(),
            home,
        })
    }

    /// A synthetic home directory for tests.
    #[cfg(test)]
    pub(crate) fn with_home(mut self, home: Option<&str>) -> Self {
        self.home = home.map(|home| home.trim_end_matches(['/', '\\']).to_owned());
        self
    }

    /// The operator-local terms this policy was loaded with, so a report can
    /// redact them too.
    #[must_use]
    pub fn operator_terms(&self) -> &[String] {
        &self.operator_terms
    }

    /// Whether a project at `path` is rooted at a home directory: this
    /// machine's home, or a bare home root (`/home`, `/Users`, `C:\Users`).
    /// Such a project protects nothing by name (#6907, PM ruling): its path is
    /// already excluded and every project folder under it is registered on its
    /// own, so it adds no name, path or basename term. Redactions follow the
    /// same rule ([`crate::external_report::Redactions`] callers check this).
    #[must_use]
    pub fn is_home_project(&self, path: Option<&str>) -> bool {
        let Some(path) = path else {
            return false;
        };
        let trimmed = path.trim().trim_end_matches(['/', '\\']);
        self.home.as_deref().is_some_and(|home| home == trimmed) || HOME_ROOT_ONLY.is_match(trimmed)
    }

    /// Add one registered project: its name, path and path basename, and the
    /// parts of each git remote URL ([`project_remote_urls`]). Callers skip the
    /// RSI harness project. A term RSI itself publishes (`rsi`, the report
    /// repository owner or name) is skipped; the project's path and its other
    /// remote parts are still added (#6873).
    pub fn add_project(&mut self, name: &str, path: Option<&str>, remote_urls: &[String]) {
        // A project registered at a home directory would refuse every home
        // path and the user name: it adds no name, path or basename term
        // (#6907). Its remote parts are still checked.
        let mut parts = crate::external_report::Redactions::default();
        if self.is_home_project(path) {
            for url in remote_urls {
                parts
                    .identifiers
                    .extend(crate::external_report::remote_identifiers(url));
            }
        } else {
            parts.add_project(name, path, remote_urls);
        }
        self.terms.extend(
            parts
                .identifiers
                .into_iter()
                .filter(|term| is_scrubbable_identifier(term)),
        );
        self.paths.extend(
            parts
                .literals
                .into_iter()
                .filter(|path| path.trim_matches(['/', '\\']).contains(['/', '\\'])),
        );
    }

    /// Add more protected terms (only ever widens the check).
    pub fn add_terms(&mut self, terms: impl IntoIterator<Item = String>) {
        self.terms.extend(terms);
    }

    /// Check one text. `Ok` means it may be written.
    pub fn check_text(&self, text: &str) -> Result<(), OutboundFinding> {
        if self.paths.iter().any(|path| text.contains(path.as_str())) {
            return Err(OutboundFinding::ProjectPath);
        }
        // The operator's own terms (a user name kept private, say) see the
        // raw text: only project terms ignore home roots (#6871).
        if contains_identifier(text, &self.operator_terms)
            || contains_identifier(&without_home_roots(text, self.home.as_deref()), &self.terms)
        {
            return Err(OutboundFinding::ProtectedTerm);
        }
        if has_cross_project_reference(text) {
            return Err(OutboundFinding::CrossProjectReference);
        }
        Ok(())
    }

    /// Check named fields; the first refusal names its field.
    pub fn check_fields(&self, fields: &[(&'static str, &str)]) -> Result<(), OutboundRefusal> {
        for (field, text) in fields {
            self.check_text(text)
                .map_err(|finding| OutboundRefusal { field, finding })?;
        }
        Ok(())
    }

    /// Check one `gh` invocation before it runs: a read passes; a write is
    /// checked on every argument except the `--repo` value, and on its stdin.
    pub fn check_gh(&self, args: &[String], stdin: Option<&str>) -> Result<(), OutboundRefusal> {
        if is_read_only_gh(args) {
            return Ok(());
        }
        let mut skip_next = false;
        for arg in args {
            if std::mem::take(&mut skip_next) {
                continue;
            }
            if matches!(arg.as_str(), "--repo" | "-R") {
                skip_next = true;
                continue;
            }
            if arg.starts_with("--repo=") {
                continue;
            }
            self.check_fields(&[("gh argument", arg)])?;
        }
        if let Some(stdin) = stdin {
            self.check_fields(&[("gh body", stdin)])?;
        }
        Ok(())
    }
}

/// The git remote URLs of the repository at `dir`, for a policy or a report's
/// redactions. A path that does not exist or is no directory (a removed
/// project) has none, as has a repository without remotes. Any other failure
/// (an unreadable directory or volume, git missing, `git config` exiting 128 on
/// a corrupt config, a timeout) is an error, so the caller writes nothing
/// (#6873, #6907): a project's remote owner must not silently drop out of the
/// check.
pub fn project_remote_urls(dir: &Path) -> Result<Vec<String>, String> {
    match std::fs::metadata(dir) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Ok(Vec::new()),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(Vec::new());
        }
        Err(error) => {
            return Err(format!(
                "the project directory is unreadable: {}",
                error.kind()
            ));
        }
    }
    crate::report_repo_guard::git_remote_urls(dir)
        .map(|remotes| remotes.into_iter().map(|(_, url)| url).collect())
}

/// The refusal for a remote probe error. Names no project: the message may be
/// logged, and the project is what must not be.
#[must_use]
pub fn remote_probe_refusal(why: &str) -> String {
    format!("cannot read the git remotes of a registered project ({why}); nothing was sent")
}

/// #6864: the policy for the hub's GitHub writes: every registered project
/// except `harness` (name, path, remote parts) and the operator-local list. An
/// unreadable list or a remote probe error is an error, so the caller skips the
/// write.
pub fn policy_for_projects(
    projects: &[crate::types::Project],
    harness: uuid::Uuid,
) -> Result<OutboundPolicy, String> {
    let policy = OutboundPolicy::load(&operator_list_path())?;
    policy_with_projects(policy, projects, harness, &project_remote_urls)
}

fn policy_with_projects(
    mut policy: OutboundPolicy,
    projects: &[crate::types::Project],
    harness: uuid::Uuid,
    remotes_of: &dyn Fn(&Path) -> Result<Vec<String>, String>,
) -> Result<OutboundPolicy, String> {
    for project in projects.iter().filter(|project| project.id != harness) {
        let path = project.path.as_deref();
        let remotes = match path {
            Some(path) => remotes_of(path).map_err(|why| remote_probe_refusal(&why))?,
            None => Vec::new(),
        };
        let path = path.map(|path| path.to_string_lossy().into_owned());
        policy.add_project(&project.name, path.as_deref(), &remotes);
    }
    Ok(policy)
}

#[cfg(test)]
#[path = "outbound_guard_tests.rs"]
mod tests;
